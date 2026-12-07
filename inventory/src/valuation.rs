//! Cost-basis settlements on receipt, production output and transform output
//! stock entries, material and location WACD valuation reads, cost ledger
//! queries, and their [`Inventory`] facade methods.
use crate::{
    access, ledger_request::invalid, materials, settings, CostBasisRequest, CostEntry,
    CostEntryFilter, CostEntryKind, CostSource, Decimal, Error, Inventory, Location,
    LocationValuation, MaterialValuation, MaterialValuationDetail, Unit,
};
use bilibi_database::{Change, Db, MutationTransaction};
use bilibi_settings::Settings;
use bilibi_tenancy::Scope;
use serde_json::json;
use tokio_postgres::{GenericClient, Row};

pub(crate) const COST_ENTRY_COLUMNS: &str = "
 c.id, c.company_id, c.transaction_id, c.transaction_entry_id, t.kind AS transaction_kind,
 c.closing_id, m.item_id, i.sku, COALESCE(cl.material_title, i.title) AS title, c.location_id, l.code AS location_code,
 u.id AS unit_id, u.code AS unit_code, COALESCE(cl.native_unit_name, u.name) AS unit_name,
 COALESCE(cl.native_unit_retired, u.retired_at IS NOT NULL) AS unit_retired,
 c.currency_code, c.entry_kind, c.cost_source,
 c.native_quantity::numeric(36,12)::text AS native_quantity,
 c.unit_cost::numeric(36,12)::text AS unit_cost,
 c.extended_cost::numeric(48,12)::text AS extended_cost,
 c.request_id, c.actor_type, c.actor_id, c.evidence, c.reason, c.recorded_at
";

pub(crate) const COST_ENTRY_FROM: &str = "
 factory_inventory_cost_entries c
 JOIN factory_inventory_transactions t ON t.company_id=c.company_id AND t.id=c.transaction_id
 JOIN factory_inventory_materials m ON m.company_id=c.company_id AND m.id=c.material_id
 JOIN commerce_inventory_items i ON i.company_id=m.company_id AND i.id=m.item_id
 JOIN factory_inventory_locations l ON l.company_id=c.company_id AND l.id=c.location_id
 JOIN factory_inventory_units u ON u.company_id=c.company_id AND u.id=c.native_unit_id
 LEFT JOIN factory_inventory_closing_lines cl ON cl.tenant_id=c.tenant_id AND cl.company_id=c.company_id AND cl.closing_id=c.closing_id AND cl.material_id=c.material_id
";

fn valid_iso_date(value: &str) -> Result<String, Error> {
    let trimmed = value.trim();
    trimmed
        .parse::<jiff::civil::Date>()
        .map(|date| date.to_string())
        .map_err(|_| invalid("date", "must be a valid calendar date (YYYY-MM-DD)"))
}

pub(crate) fn read_cost_entry(row: &Row) -> Result<CostEntry, Error> {
    let company_id: i64 = row.get("company_id");
    let entry_kind = CostEntryKind::parse(row.get("entry_kind"))
        .ok_or(Error::Access(bilibi_database::Error::Internal))?;
    let cost_source = CostSource::parse(row.get("cost_source"))
        .ok_or(Error::Access(bilibi_database::Error::Internal))?;
    Ok(CostEntry {
        id: row.get("id"),
        company_id,
        transaction_id: row.get("transaction_id"),
        transaction_entry_id: row.get("transaction_entry_id"),
        transaction_kind: row.get("transaction_kind"),
        closing_id: row.get("closing_id"),
        item_id: row.get("item_id"),
        sku: row.get("sku"),
        title: row.get("title"),
        location_id: row.get("location_id"),
        location_code: row.get("location_code"),
        native_unit: Unit {
            id: row.get("unit_id"),
            company_id,
            code: row.get("unit_code"),
            name: row.get("unit_name"),
            retired: row.get("unit_retired"),
        },
        currency_code: row.get("currency_code"),
        entry_kind,
        cost_source,
        effective_date: row.get("effective_date"),
        native_quantity: row.get("native_quantity"),
        unit_cost: row.get("unit_cost"),
        extended_cost: row.get("extended_cost"),
        request_id: row.get("request_id"),
        actor_type: row.get("actor_type"),
        actor_id: row.get("actor_id"),
        evidence: row.get("evidence"),
        reason: row.get("reason"),
        recorded_at: row.get("recorded_at"),
    })
}

fn validate_cost_basis(request: &CostBasisRequest) -> Result<CostBasisRequest, Error> {
    let mut r = request.clone();
    if r.request_id.trim().is_empty() {
        return Err(invalid("request_id", "can't be blank"));
    }
    if r.request_id.chars().count() > 255 {
        return Err(invalid("request_id", "should be at most 255 character(s)"));
    }
    if r.transaction_entry_id <= 0 {
        return Err(invalid("transaction_entry_id", "must be greater than 0"));
    }
    if r.evidence.trim().is_empty() {
        return Err(invalid("evidence", "can't be blank"));
    }
    if r.evidence.chars().count() > 10_000 {
        return Err(invalid("evidence", "should be at most 10000 character(s)"));
    }
    r.reason = r
        .reason
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    if r.reason
        .as_ref()
        .is_some_and(|s| s.chars().count() > 10_000)
    {
        return Err(invalid("reason", "should be at most 10000 character(s)"));
    }
    if r.unit_cost.is_none() && r.extended_cost.is_none() {
        return Err(invalid(
            "unit_cost",
            "must be provided when settled total cost is blank",
        ));
    }
    if r.unit_cost.is_some() && r.extended_cost.is_some() {
        return Err(invalid(
            "extended_cost",
            "cannot be provided when settled unit cost is given",
        ));
    }
    for (name, slot) in [
        ("unit_cost", &mut r.unit_cost),
        ("extended_cost", &mut r.extended_cost),
    ] {
        if let Some(cost) = slot {
            *cost = cost.normalize();
            if *cost < Decimal::ZERO {
                return Err(invalid(name, "must be greater than or equal to 0"));
            }
            if cost.scale() > 12 {
                return Err(invalid(name, "has more than 12 decimal places"));
            }
            if *cost >= Decimal::from(1_000_000_000_000_000_i64) {
                return Err(invalid(name, "is too large"));
            }
        }
    }
    Ok(r)
}

pub(crate) async fn record_cost_basis_on(
    tx: &mut MutationTransaction<'_>,
    settings: &Settings,
    events: &bilibi_events::Events,
    scope: &Scope,
    company: i64,
    request: &CostBasisRequest,
) -> Result<CostEntry, Error> {
    access::writable(tx.sql(), scope, company).await?;
    let request = validate_cost_basis(request)?;
    let timezone = settings::valuation_timezone(tx.sql(), settings, scope, company).await?;
    let tenant = scope.tenant();
    let actor = scope.actor().user();
    let fingerprint: String = tx
        .sql()
        .query_one(
            "SELECT encode(sha256(convert_to($1::jsonb::text,'UTF8')),'hex')",
            &[&json!({"kind":"cost_basis","actor_id":actor,"request":request})],
        )
        .await?
        .get(0);
    if let Some(existing) = tx
        .sql()
        .query_opt(
            &format!("SELECT {COST_ENTRY_COLUMNS}, (t.effective_at AT TIME ZONE $4)::date::text AS effective_date FROM {COST_ENTRY_FROM} WHERE c.tenant_id=$1 AND c.company_id=$2 AND c.request_id=$3"),
            &[&tenant, &company, &request.request_id, &timezone],
        )
        .await?
    {
        let stored_fp: String = tx
            .sql()
            .query_one(
                "SELECT request_fingerprint FROM factory_inventory_cost_entries WHERE tenant_id=$1 AND company_id=$2 AND request_id=$3",
                &[&tenant, &company, &request.request_id],
            )
            .await?
            .get(0);
        if stored_fp != fingerprint {
            return Err(Error::RequestIdConflict);
        }
        return read_cost_entry(&existing);
    }

    crate::revaluation::lock_all_materials(tx.sql(), tenant, company).await?;
    let target = tx
        .sql()
        .query_opt(
            "SELECT e.id, e.transaction_id, e.role, e.material_id, e.location_id, e.native_unit_id,
                    e.native_quantity::text AS native_qty, e.native_quantity > 0 AS positive,
                    t.kind AS tx_kind, (t.effective_at AT TIME ZONE $4)::date::text AS eff_date,
                    i.currency_code,
                    CASE WHEN t.kind <> 'transform' THEN ARRAY[e.material_id] ELSE ARRAY(
                      SELECT DISTINCT o.material_id FROM factory_inventory_transaction_entries o
                      WHERE o.tenant_id=$1 AND o.company_id=$2 AND o.transaction_id=e.transaction_id
                        AND o.role='stock' AND o.native_quantity > 0
                    ) END AS seed_materials
             FROM factory_inventory_transaction_entries e
             JOIN factory_inventory_transactions t ON t.company_id=e.company_id AND t.id=e.transaction_id
             JOIN factory_inventory_materials m ON m.company_id=e.company_id AND m.id=e.material_id
             JOIN commerce_inventory_items i ON i.company_id=m.company_id AND i.id=m.item_id
             WHERE e.tenant_id=$1 AND e.company_id=$2 AND e.id=$3
             FOR UPDATE OF m",
            &[&tenant, &company, &request.transaction_entry_id, &timezone],
        )
        .await?
        .ok_or(Error::TransactionEntryNotFound)?;
    let role: String = target.get("role");
    let positive: bool = target.get("positive");
    let tx_kind: String = target.get("tx_kind");
    if role != "stock"
        || !positive
        || !["receipt", "output", "transform"].contains(&tx_kind.as_str())
    {
        return Err(Error::InvalidCostBasisTarget);
    }

    let eff_date: String = target.get("eff_date");
    let period_closed: bool = tx
        .sql()
        .query_one(
            "SELECT EXISTS(SELECT 1 FROM factory_inventory_closings WHERE tenant_id=$1 AND company_id=$2 AND $3::text::date <= period_end)",
            &[&tenant, &company, &eff_date],
        )
        .await?
        .get(0);
    if period_closed && request.reason.is_none() {
        return Err(invalid(
            "reason",
            "is required when revising cost basis in a closed period",
        ));
    }

    let native_qty: String = target.get("native_qty");
    let calc = tx
        .sql()
        .query_one(
            "WITH cur AS (
               SELECT COALESCE(sum(extended_cost), 0) AS basis
               FROM factory_inventory_cost_entries
               WHERE tenant_id=$1 AND company_id=$2 AND transaction_entry_id=$3
                 AND entry_kind <> 'landed_cost' AND counterpart_role IS NULL
             ), tgt AS (
               SELECT CASE
                 WHEN $6::numeric IS NOT NULL THEN round($6::numeric, 12)
                 ELSE round($4::text::numeric * $5::numeric, 12)
               END AS ext
             )
             SELECT
               round(tgt.ext / $4::text::numeric, 12)::numeric(36,12)::text AS target_uc,
               (tgt.ext - cur.basis)::numeric(48,12)::text AS delta,
               (tgt.ext - cur.basis) = 0 AS unchanged
             FROM cur CROSS JOIN tgt",
            &[
                &tenant,
                &company,
                &request.transaction_entry_id,
                &native_qty,
                &request.unit_cost,
                &request.extended_cost,
            ],
        )
        .await?;
    let unchanged: bool = calc.get("unchanged");
    if unchanged {
        return Err(invalid(
            "extended_cost",
            "matches the entry's current cost basis",
        ));
    }
    let target_uc: String = calc.get("target_uc");
    let delta: String = calc.get("delta");
    let tx_id: i64 = target.get("transaction_id");
    let material_id: i64 = target.get("material_id");
    let seed_materials: Vec<i64> = target.get("seed_materials");
    let location_id: i64 = target.get("location_id");
    let native_unit_id: i64 = target.get("native_unit_id");
    let currency_code: String = target.get("currency_code");
    let entry_id = request.transaction_entry_id;
    let replay_timezone = timezone.clone();
    let (id, cost_entry_ids) = tx
        .mutate(move |sql| {
            Box::pin(async move {
                let row = sql
                    .query_one(
                        "INSERT INTO factory_inventory_cost_entries(tenant_id,company_id,transaction_id,transaction_entry_id,closing_id,material_id,location_id,native_unit_id,currency_code,entry_kind,cost_source,native_quantity,unit_cost,extended_cost,request_id,request_fingerprint,actor_type,actor_id,evidence,reason,recorded_at) VALUES($1,$2,$3,$4,NULL,$5,$6,$7,$8,'cost_basis','explicit',0,$9::text::numeric,$10::text::numeric,$11,$12,'user',$13,$14,$15,clock_timestamp()) RETURNING id,to_jsonb(factory_inventory_cost_entries) AS saved",
                        &[
                            &tenant,
                            &company,
                            &tx_id,
                            &entry_id,
                            &material_id,
                            &location_id,
                            &native_unit_id,
                            &currency_code,
                            &target_uc,
                            &delta,
                            &request.request_id,
                            &fingerprint,
                            &actor,
                            &request.evidence,
                            &request.reason,
                        ],
                    )
                    .await?;
                let id: i64 = row.get("id");
                let mut cost_entry_ids = vec![id];
                let mut changes = vec![Change {
                    kind: "factory_inventory_cost_entries".into(),
                    id,
                    old: json!({}),
                    new: row.get("saved"),
                }];
                if !period_closed {
                    let rev_evidence = format!("Open-period WACD revaluation from cost basis #{id}");
                    let rev_ids = crate::revaluation::propagate_open_wacd(
                        sql,
                        &crate::revaluation::RevaluationScope {
                            tenant,
                            company,
                            actor,
                            timezone: &replay_timezone,
                            seed_materials: &seed_materials,
                            evidence: &rev_evidence,
                            reason: request.reason.as_deref(),
                        },
                        &mut changes,
                    )
                    .await?;
                    cost_entry_ids.extend(rev_ids);
                }
                Ok(((id, cost_entry_ids), changes))
            })
        })
        .await?;
    crate::accounting_events::emit_for_cost_entries(
        tx,
        events,
        tenant,
        company,
        &timezone,
        &cost_entry_ids,
    )
    .await?;
    let row = tx
        .sql()
        .query_one(
            &format!("SELECT {COST_ENTRY_COLUMNS}, (COALESCE(c.effective_at, t.effective_at) AT TIME ZONE $4)::date::text AS effective_date FROM {COST_ENTRY_FROM} WHERE c.tenant_id=$1 AND c.company_id=$2 AND c.id=$3"),
            &[&tenant, &company, &id, &timezone],
        )
        .await?;
    read_cost_entry(&row)
}

fn read_material_valuation(row: &Row) -> MaterialValuation {
    let company_id: i64 = row.get("company_id");
    MaterialValuation {
        item_id: row.get("item_id"),
        company_id,
        sku: row.get("sku"),
        title: row.get("title"),
        native_unit: Unit {
            id: row.get("unit_id"),
            company_id,
            code: row.get("unit_code"),
            name: row.get("unit_name"),
            retired: row.get("unit_retired"),
        },
        currency_code: row.get("currency_code"),
        retired: row.get("retired"),
        on_hand_quantity: row.get("on_hand_quantity"),
        unit_cost: row.get("unit_cost"),
        total_value: row.get("total_value"),
        last_effective_date: row.get("last_effective_date"),
    }
}

pub(crate) async fn get_valuation(
    client: &(impl GenericClient + Sync),
    settings: &Settings,
    scope: &Scope,
    company: i64,
    item_id: i64,
    as_of: Option<&str>,
) -> Result<MaterialValuationDetail, Error> {
    access::readable(client, scope, company).await?;
    get_valuation_authorized(client, settings, scope, company, item_id, as_of).await
}

pub(crate) async fn get_valuation_authorized(
    client: &(impl GenericClient + Sync),
    settings: &Settings,
    scope: &Scope,
    company: i64,
    item_id: i64,
    as_of: Option<&str>,
) -> Result<MaterialValuationDetail, Error> {
    let as_of = as_of.map(valid_iso_date).transpose()?;
    let timezone = settings::valuation_timezone(client, settings, scope, company).await?;
    let (material_id, _) = materials::fetch(client, scope, company, item_id, "").await?;
    let rows = client
        .query(
            "WITH stats AS (
               SELECT
                 m.item_id, m.company_id, m.retired_at IS NOT NULL AS retired,
                 i.sku, i.title, i.currency_code,
                 u.id AS unit_id, u.code AS unit_code, u.name AS unit_name, u.retired_at IS NOT NULL AS unit_retired,
                 COALESCE((
                   SELECT sum(e.native_quantity)
                   FROM factory_inventory_transaction_entries e
                   JOIN factory_inventory_transactions t ON t.company_id=e.company_id AND t.id=e.transaction_id
                   WHERE e.tenant_id=$1 AND e.company_id=$2 AND e.material_id=$3 AND e.role='stock'
                     AND ($4::text IS NULL OR (t.effective_at AT TIME ZONE $5)::date <= $4::text::date)
                 ), 0) AS qty,
                 COALESCE((
                   SELECT sum(c.extended_cost)
                   FROM factory_inventory_cost_entries c
                   JOIN factory_inventory_transactions t ON t.company_id=c.company_id AND t.id=c.transaction_id
                   WHERE c.tenant_id=$1 AND c.company_id=$2 AND c.material_id=$3
                     AND ($4::text IS NULL OR (COALESCE(c.effective_at, t.effective_at) AT TIME ZONE $5)::date <= $4::text::date)
                 ), 0) AS val,
                 COALESCE((
                   SELECT c.unit_cost
                   FROM factory_inventory_cost_entries c
                   JOIN factory_inventory_transactions t ON t.company_id=c.company_id AND t.id=c.transaction_id
                   WHERE c.tenant_id=$1 AND c.company_id=$2 AND c.material_id=$3
                     AND c.entry_kind <> 'landed_cost' AND c.counterpart_role IS NULL
                     AND ($4::text IS NULL OR (COALESCE(c.effective_at, t.effective_at) AT TIME ZONE $5)::date <= $4::text::date)
                   ORDER BY (COALESCE(c.effective_at, t.effective_at) AT TIME ZONE $5)::date DESC, c.id DESC LIMIT 1
                 ), 0) AS last_uc,
                 (
                   SELECT max((t.effective_at AT TIME ZONE $5)::date)::text
                   FROM factory_inventory_transaction_entries e
                   JOIN factory_inventory_transactions t ON t.company_id=e.company_id AND t.id=e.transaction_id
                   WHERE e.tenant_id=$1 AND e.company_id=$2 AND e.material_id=$3 AND e.role='stock'
                     AND ($4::text IS NULL OR (t.effective_at AT TIME ZONE $5)::date <= $4::text::date)
                 ) AS last_effective_date
               FROM factory_inventory_materials m
               JOIN commerce_inventory_items i ON i.company_id=m.company_id AND i.id=m.item_id
               JOIN factory_inventory_units u ON u.company_id=m.company_id AND u.id=m.native_unit_id
               WHERE m.tenant_id=$1 AND m.company_id=$2 AND m.id=$3
             ), summary AS (
             SELECT
               company_id, item_id, sku, title, currency_code, retired,
               unit_id, unit_code, unit_name, unit_retired,
               qty::numeric(36,12)::text AS on_hand_quantity,
               (CASE WHEN qty > 0 THEN round(GREATEST(0::numeric, val) / qty, 12) ELSE last_uc END)::numeric(36,12)::text AS unit_cost,
               (CASE WHEN qty <= 0 THEN 0::numeric ELSE GREATEST(0::numeric, val) END)::numeric(48,12)::text AS total_value,
               last_effective_date
             FROM stats
             ), loc_qty AS (
               SELECT
                 l.id, l.code, l.name, l.cost_center,
                 COALESCE((
                   SELECT sum(e.native_quantity)
                   FROM factory_inventory_transaction_entries e
                   JOIN factory_inventory_transactions t ON t.company_id=e.company_id AND t.id=e.transaction_id
                   WHERE e.tenant_id=$1 AND e.company_id=$2 AND e.material_id=$3 AND e.location_id=l.id AND e.role='stock'
                     AND ($4::text IS NULL OR (t.effective_at AT TIME ZONE $5)::date <= $4::text::date)
                 ), 0) AS qty
               FROM factory_inventory_locations l
               WHERE l.tenant_id=$1 AND l.company_id=$2
             ), stocked AS (
               SELECT
                 id, code, name, cost_center, qty,
                 sum(qty) OVER (ORDER BY code, id) AS cumulative_qty,
                 sum(qty) OVER () AS tot_qty
               FROM loc_qty
               WHERE qty > 0
             ), shares AS (
               SELECT
                 id, code, name, cost_center, qty,
                 round((SELECT total_value::numeric FROM summary) * cumulative_qty / tot_qty, 12) AS cumulative
               FROM stocked
             ), valued AS (
               SELECT
                 id, code, name, cost_center, qty,
                 cumulative - lag(cumulative, 1, 0::numeric) OVER (ORDER BY code, id) AS val
               FROM shares
             )
             SELECT summary.*, valued.id AS location_id, valued.code, valued.name, valued.cost_center,
                    valued.qty::numeric(36,12)::text AS qty,
                    valued.val::numeric(48,12)::text AS val
             FROM summary LEFT JOIN valued ON true
             ORDER BY valued.code, valued.id",
            &[&scope.tenant(), &company, &material_id, &as_of, &timezone],
        )
        .await?;
    let summary = read_material_valuation(rows.first().ok_or(bilibi_database::Error::NotFound)?);
    let locations = rows
        .iter()
        .filter_map(|r| {
            Some(LocationValuation {
                location: Location {
                    id: r.get::<_, Option<i64>>("location_id")?,
                    company_id: company,
                    code: r.get("code"),
                    name: r.get("name"),
                    cost_center: r.get("cost_center"),
                },
                on_hand_quantity: r.get("qty"),
                total_value: r.get("val"),
            })
        })
        .collect();
    Ok(MaterialValuationDetail {
        summary,
        as_of_date: as_of,
        timezone,
        locations,
    })
}

impl Inventory {
    pub(crate) async fn list_entries_on(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        company: i64,
        filter: &CostEntryFilter,
        page: Option<(&str, i64)>,
    ) -> Result<(Vec<CostEntry>, u64), Error> {
        let limit = crate::limit(filter.limit)?;
        access::readable(client, scope, company).await?;
        let timezone = settings::valuation_timezone(client, &self.settings, scope, company).await?;
        let from = filter
            .from_date
            .as_deref()
            .map(valid_iso_date)
            .transpose()?;
        let to = filter.to_date.as_deref().map(valid_iso_date).transpose()?;
        if let (Some(f), Some(t)) = (&from, &to) {
            if f > t {
                return Err(invalid("from_date", "cannot be later than to_date"));
            }
        }
        let kind = filter.entry_kind.map(CostEntryKind::name);
        let (search, offset) = page.unwrap_or(("", 0));
        let search = search.trim().to_lowercase();
        let tenant = scope.tenant();
        let predicate = "WHERE c.tenant_id=$1 AND c.company_id=$2
                       AND ($3::bigint IS NULL OR m.item_id=$3)
                       AND ($4::bigint IS NULL OR c.transaction_id=$4)
                       AND ($5::bigint IS NULL OR c.closing_id=$5)
                       AND ($6::text IS NULL OR c.entry_kind=$6)
                       AND ($7::text IS NULL OR (COALESCE(c.effective_at, t.effective_at) AT TIME ZONE $10)::date >= $7::text::date)
                       AND ($8::text IS NULL OR (COALESCE(c.effective_at, t.effective_at) AT TIME ZONE $10)::date <= $8::text::date)
                       AND ($9 = '' OR strpos(lower(i.sku), $9) > 0 OR strpos(lower(COALESCE(cl.material_title, i.title)), $9) > 0
                         OR strpos(lower(l.code), $9) > 0 OR strpos(lower(c.evidence), $9) > 0)";
        let args: [&(dyn tokio_postgres::types::ToSql + Sync); 10] = [
            &tenant,
            &company,
            &filter.item_id,
            &filter.transaction_id,
            &filter.closing_id,
            &kind,
            &from,
            &to,
            &search,
            &timezone,
        ];
        let total: i64 = if page.is_some() {
            client
                .query_one(
                    &format!("SELECT count(*) FROM {COST_ENTRY_FROM} {predicate}"),
                    &args,
                )
                .await?
                .get(0)
        } else {
            0
        };
        let offset = offset.min(total.saturating_sub(1).max(0) / limit * limit);
        let rows = client
            .query(
                &format!("SELECT {COST_ENTRY_COLUMNS}, (COALESCE(c.effective_at, t.effective_at) AT TIME ZONE $10)::date::text AS effective_date FROM {COST_ENTRY_FROM} {predicate} ORDER BY c.id DESC LIMIT $11 OFFSET $12"),
                &[&args[..], &[&limit, &offset]].concat(),
            )
            .await?;
        Ok((
            rows.iter().map(read_cost_entry).collect::<Result<_, _>>()?,
            total as u64,
        ))
    }

    pub(crate) async fn list_valuations_on(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        company: i64,
        as_of: Option<&str>,
        limit: i64,
        page: Option<(&str, i64)>,
    ) -> Result<(Vec<MaterialValuation>, u64), Error> {
        access::readable(client, scope, company).await?;
        let timezone = settings::valuation_timezone(client, &self.settings, scope, company).await?;
        let as_of = as_of.map(valid_iso_date).transpose()?;
        let (search, offset) = page.unwrap_or(("", 0));
        let search = search.trim().to_lowercase();
        let predicate = "FROM factory_inventory_materials m
            JOIN commerce_inventory_items i ON i.company_id=m.company_id AND i.id=m.item_id
            JOIN factory_inventory_units u ON u.company_id=m.company_id AND u.id=m.native_unit_id
            WHERE m.tenant_id=$1 AND m.company_id=$2
              AND ($3 = '' OR strpos(lower(i.sku), $3) > 0 OR strpos(lower(i.title), $3) > 0)
              AND EXISTS(SELECT 1 FROM factory_inventory_transaction_entries e
                JOIN factory_inventory_transactions t ON t.company_id=e.company_id AND t.id=e.transaction_id
                WHERE e.tenant_id=m.tenant_id AND e.company_id=m.company_id AND e.material_id=m.id AND e.role='stock'
                  AND ($4::text IS NULL OR (t.effective_at AT TIME ZONE $5)::date <= $4::text::date))";
        let tenant = scope.tenant();
        let total: i64 = if page.is_some() {
            client
                .query_one(
                    &format!("SELECT count(*) {predicate}"),
                    &[&tenant, &company, &search, &as_of, &timezone],
                )
                .await?
                .get(0)
        } else {
            0
        };
        let offset = offset.min(total.saturating_sub(1).max(0) / limit * limit);
        let rows = client
            .query(
                &format!("WITH stats AS (
                   SELECT
                     m.id AS material_id,
                     m.item_id,
                     m.company_id,
                     m.retired_at IS NOT NULL AS retired,
                     i.sku,
                     i.title,
                     i.currency_code,
                     u.id AS unit_id,
                     u.code AS unit_code,
                     u.name AS unit_name,
                     u.retired_at IS NOT NULL AS unit_retired,
                     COALESCE((
                       SELECT sum(e.native_quantity)
                       FROM factory_inventory_transaction_entries e
                       JOIN factory_inventory_transactions t ON t.company_id=e.company_id AND t.id=e.transaction_id
                       WHERE e.tenant_id=$1 AND e.company_id=$2 AND e.material_id=m.id AND e.role='stock'
                         AND ($4::text IS NULL OR (t.effective_at AT TIME ZONE $5)::date <= $4::text::date)
                     ), 0) AS qty,
                     COALESCE((
                       SELECT sum(c.extended_cost)
                       FROM factory_inventory_cost_entries c
                       JOIN factory_inventory_transactions t ON t.company_id=c.company_id AND t.id=c.transaction_id
                       WHERE c.tenant_id=$1 AND c.company_id=$2 AND c.material_id=m.id
                         AND ($4::text IS NULL OR (COALESCE(c.effective_at, t.effective_at) AT TIME ZONE $5)::date <= $4::text::date)
                     ), 0) AS val,
                     COALESCE((
                       SELECT c.unit_cost
                       FROM factory_inventory_cost_entries c
                       JOIN factory_inventory_transactions t ON t.company_id=c.company_id AND t.id=c.transaction_id
                       WHERE c.tenant_id=$1 AND c.company_id=$2 AND c.material_id=m.id
                         AND c.entry_kind <> 'landed_cost' AND c.counterpart_role IS NULL
                         AND ($4::text IS NULL OR (COALESCE(c.effective_at, t.effective_at) AT TIME ZONE $5)::date <= $4::text::date)
                       ORDER BY (COALESCE(c.effective_at, t.effective_at) AT TIME ZONE $5)::date DESC, c.id DESC LIMIT 1
                     ), 0) AS last_uc,
                     (
                       SELECT max((t.effective_at AT TIME ZONE $5)::date)::text
                       FROM factory_inventory_transaction_entries e
                       JOIN factory_inventory_transactions t ON t.company_id=e.company_id AND t.id=e.transaction_id
                       WHERE e.tenant_id=$1 AND e.company_id=$2 AND e.material_id=m.id AND e.role='stock'
                         AND ($4::text IS NULL OR (t.effective_at AT TIME ZONE $5)::date <= $4::text::date)
                     ) AS last_effective_date
                   {predicate}
                   ORDER BY i.sku, m.id
                   LIMIT $6 OFFSET $7
                 )
                 SELECT
                   company_id, item_id, sku, title, currency_code, retired,
                   unit_id, unit_code, unit_name, unit_retired,
                   qty::numeric(36,12)::text AS on_hand_quantity,
                   (CASE WHEN qty > 0 THEN round(GREATEST(0::numeric, val) / qty, 12) ELSE last_uc END)::numeric(36,12)::text AS unit_cost,
                   (CASE WHEN qty <= 0 THEN 0::numeric ELSE GREATEST(0::numeric, val) END)::numeric(48,12)::text AS total_value,
                   last_effective_date FROM stats ORDER BY sku, material_id"),
                &[&tenant, &company, &search, &as_of, &timezone, &limit, &offset],
            )
            .await?;
        Ok((
            rows.iter().map(read_material_valuation).collect(),
            total as u64,
        ))
    }

    /// Lists materials with stock movement by the valuation cut-off, including depleted materials.
    pub async fn list_material_valuations(
        &self,
        db: &Db,
        scope: &Scope,
        company_id: i64,
        as_of: Option<&str>,
        limit: Option<i64>,
    ) -> Result<Vec<MaterialValuation>, Error> {
        let client = db.get().await.map_err(bilibi_database::Error::from)?;
        self.list_material_valuations_on(&**client, scope, company_id, as_of, limit)
            .await
    }

    pub async fn list_material_valuations_on(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        company_id: i64,
        as_of: Option<&str>,
        limit: Option<i64>,
    ) -> Result<Vec<MaterialValuation>, Error> {
        Ok(self
            .list_valuations_on(client, scope, company_id, as_of, crate::limit(limit)?, None)
            .await?
            .0)
    }

    /// Reads one material's company-wide WACD valuation and its per-location
    /// balances, optionally as of a calendar date (`YYYY-MM-DD`).
    pub async fn get_material_valuation(
        &self,
        db: &Db,
        scope: &Scope,
        company_id: i64,
        item_id: i64,
        as_of: Option<&str>,
    ) -> Result<MaterialValuationDetail, Error> {
        let client = db.get().await.map_err(bilibi_database::Error::from)?;
        self.get_material_valuation_on(&**client, scope, company_id, item_id, as_of)
            .await
    }

    pub async fn get_material_valuation_on(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        company_id: i64,
        item_id: i64,
        as_of: Option<&str>,
    ) -> Result<MaterialValuationDetail, Error> {
        get_valuation(client, &self.settings, scope, company_id, item_id, as_of).await
    }

    /// Lists append-only cost ledger entries, newest ID first.
    pub async fn list_cost_entries(
        &self,
        db: &Db,
        scope: &Scope,
        company_id: i64,
        filter: &CostEntryFilter,
    ) -> Result<Vec<CostEntry>, Error> {
        let client = db.get().await.map_err(bilibi_database::Error::from)?;
        self.list_cost_entries_on(&**client, scope, company_id, filter)
            .await
    }

    pub async fn list_cost_entries_on(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        company_id: i64,
        filter: &CostEntryFilter,
    ) -> Result<Vec<CostEntry>, Error> {
        Ok(self
            .list_entries_on(client, scope, company_id, filter, None)
            .await?
            .0)
    }

    /// Settles or revises the inflow cost basis of a receipt, production
    /// output or transform output stock entry without mutating earlier rows.
    pub async fn record_cost_basis(
        &self,
        db: &mut Db,
        scope: &Scope,
        company_id: i64,
        request: &CostBasisRequest,
    ) -> Result<CostEntry, Error> {
        let client = db.get_mut().await.map_err(bilibi_database::Error::from)?;
        let mut tx = self
            .mutations
            .begin(
                client,
                scope.mutation_context("factory.inventory.record_cost_basis"),
            )
            .await?;
        match self
            .record_cost_basis_on(&mut tx, scope, company_id, request)
            .await
        {
            Ok(saved) => {
                tx.commit().await?;
                Ok(saved)
            }
            Err(error) => {
                tx.rollback().await?;
                Err(error)
            }
        }
    }

    /// [`Inventory::record_cost_basis`] on the caller's open transaction.
    pub async fn record_cost_basis_on(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        company_id: i64,
        request: &CostBasisRequest,
    ) -> Result<CostEntry, Error> {
        record_cost_basis_on(tx, &self.settings, &self.events, scope, company_id, request).await
    }
}
