//! Material and location WACD valuation reads, cost ledger queries, and
//! their [`Inventory`] facade methods.
use crate::{
    access, ledger_request::invalid, materials, money::StockMoney, settings, CostEntry,
    CostEntryFilter, CostEntryKind, CostSource, Decimal, Error, Inventory, Location,
    LocationValuation, MaterialValuation, MaterialValuationDetail, Unit,
};
use bilibi_currency::Currencies;
use bilibi_database::Db;
use bilibi_settings::Settings;
use bilibi_tenancy::Scope;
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

/// Each location's share of the material's value, in the currency's units and
/// adding up to the value shown for the material.
fn share_value(
    money: &StockMoney,
    summary: &MaterialValuation,
    locations: &mut [LocationValuation],
) -> Result<(), Error> {
    if locations.is_empty() {
        return Ok(());
    }
    let figure = |text: &str| {
        text.parse::<Decimal>()
            .map_err(|_| Error::from(bilibi_database::Error::Internal))
    };
    let quantities = locations
        .iter()
        .map(|location| figure(&location.on_hand_quantity))
        .collect::<Result<Vec<_>, _>>()?;
    let code = &summary.currency_code;
    let shares = money
        .split(
            code,
            money.round(code, figure(&summary.total_value)?),
            &quantities,
        )
        .ok_or(bilibi_database::Error::Internal)?;
    for (location, share) in locations.iter_mut().zip(shares) {
        location.total_value = share.to_string();
    }
    Ok(())
}

pub(crate) async fn get_valuation(
    client: &(impl GenericClient + Sync),
    settings: &Settings,
    currencies: &Currencies,
    scope: &Scope,
    company: i64,
    item_id: i64,
    as_of: Option<&str>,
) -> Result<MaterialValuationDetail, Error> {
    access::valuation(client, scope, company).await?;
    get_valuation_authorized(client, settings, currencies, scope, company, item_id, as_of).await
}

pub(crate) async fn get_valuation_authorized(
    client: &(impl GenericClient + Sync),
    settings: &Settings,
    currencies: &Currencies,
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
               SELECT id, code, name, cost_center, qty FROM loc_qty WHERE qty > 0
             )
             SELECT summary.*, stocked.id AS location_id, stocked.code, stocked.name, stocked.cost_center,
                    stocked.qty::numeric(36,12)::text AS qty
             FROM summary LEFT JOIN stocked ON true
             ORDER BY stocked.code, stocked.id",
            &[&scope.tenant(), &company, &material_id, &as_of, &timezone],
        )
        .await?;
    let summary = read_material_valuation(rows.first().ok_or(bilibi_database::Error::NotFound)?);
    let mut locations: Vec<LocationValuation> = rows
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
                total_value: String::new(),
            })
        })
        .collect();
    let currency = [summary.currency_code.clone()];
    let money = StockMoney::of(client, currencies, scope, currency).await?;
    share_value(&money, &summary, &mut locations)?;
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
        access::valuation(client, scope, company).await?;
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
        access::valuation(client, scope, company).await?;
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
        get_valuation(
            client,
            &self.settings,
            &self.currencies,
            scope,
            company_id,
            item_id,
            as_of,
        )
        .await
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
}
