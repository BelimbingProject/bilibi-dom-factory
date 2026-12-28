//! Cost-basis settlements on receipt, production output and transform output
//! stock entries.
use crate::{
    access,
    ledger_request::invalid,
    money::StockMoney,
    settings,
    valuation::{read_cost_entry, COST_ENTRY_COLUMNS, COST_ENTRY_FROM},
    CostBasisRequest, CostEntry, Decimal, Error, Inventory,
};
use bilibi_currency::Currencies;
use bilibi_database::{Change, Db, MutationTransaction};
use bilibi_settings::Settings;
use bilibi_tenancy::Scope;
use serde_json::json;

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

async fn record_cost_basis_on(
    tx: &mut MutationTransaction<'_>,
    settings: &Settings,
    events: &crate::accounting_events::CostOutbox,
    currencies: &Currencies,
    scope: &Scope,
    company: i64,
    request: &CostBasisRequest,
) -> Result<CostEntry, Error> {
    access::valuation_writable(tx.sql(), scope, company).await?;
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
    let currency_code: String = target.get("currency_code");
    let money = StockMoney::load(tx.sql(), currencies, scope, company).await?;
    if let Some(total) = request.extended_cost {
        money.check_total(&currency_code, "extended_cost", total)?;
    }
    let scale = money.scale(&currency_code);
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
                 ELSE round($4::text::numeric * $5::numeric, $7::int)
               END AS ext
             ), change AS (
               -- The replay's rule: a basis booked finer stays unless the total
               -- moves by more than half a unit, and then by whole units.
               SELECT factory_inventory_stock_value(tgt.ext, cur.basis, $7::int) - cur.basis AS delta
               FROM cur CROSS JOIN tgt
             )
             SELECT
               COALESCE(round($5::numeric, 12), round(tgt.ext / $4::text::numeric, 12))::numeric(36,12)::text AS target_uc,
               change.delta::numeric(48,12)::text AS delta,
               change.delta = 0 AS unchanged
             FROM tgt CROSS JOIN change",
            &[
                &tenant,
                &company,
                &request.transaction_entry_id,
                &native_qty,
                &request.unit_cost,
                &request.extended_cost,
                &scale,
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
                            money: &money,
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

impl Inventory {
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
        record_cost_basis_on(
            tx,
            &self.settings,
            &self.events,
            &self.currencies,
            scope,
            company_id,
            request,
        )
        .await
    }
}
