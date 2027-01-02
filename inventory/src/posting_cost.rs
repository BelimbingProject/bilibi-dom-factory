//! Real-time Weighted Average Date (WACD) cost planning and insertion for
//! operational stock movements inside `ledger::post`, plus closed-period
//! protection against back-dated physical movements.
use crate::{
    ledger_request::TransactionKind, money::StockMoney, CostSource, Decimal, Error, Material,
};
use bilibi_database::{Change, MutationTransaction};
use bilibi_tenancy::Scope;
use serde_json::json;
use std::{collections::BTreeMap, time::SystemTime};
use tokio_postgres::GenericClient;

mod correction;
mod offcuts;

/// One stock entry's planned `posting` cost row inside `ledger::post`.
#[derive(Clone, Debug)]
pub(crate) struct PlannedCost {
    pub entry_position: usize,
    pub material_id: i64,
    pub location_id: i64,
    pub native_unit_id: i64,
    pub currency_code: String,
    pub cost_source: CostSource,
    pub native_quantity: String,
    pub unit_cost: String,
    pub extended_cost: String,
    pub explicit_extended_cost: Option<String>,
    /// Priced from the job's draws, so a revised draw cost reprices it.
    pub follows_draws: bool,
}

/// Stock entry input passed from `ledger::post` to [`plan_posting_costs`].
pub(crate) struct StockEntryPlan<'a> {
    pub position: usize,
    pub material_id: i64,
    pub location_id: i64,
    pub native_unit_id: i64,
    pub native_quantity: &'a str,
    pub unit_cost: Option<Decimal>,
    pub extended_cost: Option<Decimal>,
    pub restored_cost: Option<&'a str>,
}

pub(crate) struct PostingCostInput<'a> {
    pub company: i64,
    pub kind: TransactionKind,
    pub stock_entries: &'a [StockEntryPlan<'a>],
    pub materials_map: &'a BTreeMap<i64, (i64, Material)>,
    pub effective_at: SystemTime,
    pub timezone: &'a str,
    pub effective_date: &'a str,
    pub money: &'a StockMoney,
    /// The transaction this posting corrects.
    pub corrects: Option<i64>,
    pub custom_order: Option<&'a str>,
}

pub(crate) struct PostingCostWrite<'a> {
    pub tenant: i64,
    pub company: i64,
    pub transaction_id: i64,
    pub actor: i64,
    pub timezone: &'a str,
    pub needs_revaluation: bool,
    pub evidence: &'a str,
    pub reason: Option<&'a str>,
    pub money: &'a StockMoney,
}

/// Refuses an operational movement dated on or before any closed monthly period.
pub(crate) async fn ensure_period_open(
    client: &(impl GenericClient + Sync),
    tenant: i64,
    company: i64,
    effective_date: &str,
) -> Result<(), Error> {
    if let Some(row) = client
        .query_opt(
            "SELECT period_year,period_month FROM factory_inventory_closings WHERE tenant_id=$1 AND company_id=$2 AND $3::text::date <= period_end ORDER BY period_year ASC, period_month ASC LIMIT 1",
            &[&tenant, &company, &effective_date],
        )
        .await?
    {
        let (year, month): (i32, i32) = (row.get(0), row.get(1));
        return Err(Error::PeriodClosed(format!("{year:04}-{month:02}")));
    }
    Ok(())
}

/// An exception retry keeps `requested_at` while its company-local day is in
/// an open period, and posts now once that period is closed so the retry is not
/// dead-ended. Returns whether the date moved, so the caller can note it in the
/// posting evidence. Other attempts keep the normal closed-period refusal.
pub(crate) async fn open_period_or_now(
    client: &(impl GenericClient + Sync),
    settings: &bilibi_settings::Settings,
    scope: &Scope,
    company: i64,
    requested_at: SystemTime,
    from_exception: bool,
) -> Result<(SystemTime, bool), Error> {
    if !from_exception {
        return Ok((requested_at, false));
    }
    let timezone = crate::settings::valuation_timezone(client, settings, scope, company).await?;
    let requested_date: String = client
        .query_one(
            "SELECT ($1::timestamptz AT TIME ZONE $2)::date::text",
            &[&requested_at, &timezone],
        )
        .await?
        .get(0);
    match ensure_period_open(client, scope.tenant(), company, &requested_date).await {
        Ok(()) => Ok((requested_at, false)),
        Err(Error::PeriodClosed(_)) => Ok((SystemTime::now(), true)),
        Err(error) => Err(error),
    }
}

/// Effective-date WACD unit cost (per native unit) of `material_id` at
/// `requested_effective_at` (or current time when `None`).
pub(crate) async fn material_wacd_unit_cost(
    client: &(impl GenericClient + Sync),
    settings: &bilibi_settings::Settings,
    scope: &Scope,
    company: i64,
    material_id: i64,
    requested_effective_at: Option<SystemTime>,
) -> Result<Decimal, Error> {
    let tenant = scope.tenant();
    let timezone = crate::settings::valuation_timezone(client, settings, scope, company).await?;
    let eff_row = client
        .query_one(
            "WITH eff AS (SELECT LEAST(COALESCE($1::timestamptz, clock_timestamp()), clock_timestamp()) AS ts) SELECT ts, (ts AT TIME ZONE $2)::date::text FROM eff",
            &[&requested_effective_at, &timezone],
        )
        .await?;
    let (effective_at, effective_date): (SystemTime, String) = (eff_row.get(0), eff_row.get(1));
    let (_, _, uc_str) = material_pool(
        client,
        tenant,
        company,
        material_id,
        &effective_date,
        effective_at,
        &timezone,
    )
    .await?;
    uc_str
        .trim()
        .parse::<Decimal>()
        .map(|d| d.normalize())
        .map_err(|_| bilibi_database::Error::Internal.into())
}

/// Effective-date WACD pool `(qty, val, unit_cost)` of `material_id` in
/// PostgreSQL as of `(effective_date, effective_at)` — never all-time remaining
/// stock, so a back-dated draw evaluates exhaustion and unit cost against the
/// historical pool at its effective date.
async fn material_pool(
    client: &(impl GenericClient + Sync),
    tenant: i64,
    company: i64,
    material_id: i64,
    effective_date: &str,
    effective_at: SystemTime,
    timezone: &str,
) -> Result<(String, String, String), Error> {
    let row = client
        .query_one(
            "WITH dated AS (
               SELECT
                 COALESCE((
                   SELECT sum(e.native_quantity)
                   FROM factory_inventory_transaction_entries e
                   JOIN factory_inventory_transactions t ON t.company_id=e.company_id AND t.id=e.transaction_id
                   WHERE e.tenant_id=$1 AND e.company_id=$2 AND e.material_id=$3 AND e.role='stock'
                     AND (
                       (t.effective_at AT TIME ZONE $6)::date < $4::text::date
                       OR (
                         (t.effective_at AT TIME ZONE $6)::date = $4::text::date
                         AND (t.kind IN ('receipt', 'output') OR t.effective_at <= $5::timestamptz)
                       )
                     )
                 ), 0) AS q_date,
                 COALESCE((
                   SELECT sum(c.extended_cost)
                   FROM factory_inventory_cost_entries c
                   JOIN factory_inventory_transactions t ON t.company_id=c.company_id AND t.id=c.transaction_id
                   WHERE c.tenant_id=$1 AND c.company_id=$2 AND c.material_id=$3
                     AND (
                       (COALESCE(c.effective_at, t.effective_at) AT TIME ZONE $6)::date < $4::text::date
                       OR (
                         (COALESCE(c.effective_at, t.effective_at) AT TIME ZONE $6)::date = $4::text::date
                         AND ((c.counterpart_role IS NULL AND t.kind IN ('receipt', 'output')) OR COALESCE(c.effective_at, t.effective_at) <= $5::timestamptz)
                       )
                     )
                 ), 0) AS v_date,
                 COALESCE((
                   SELECT c.unit_cost
                   FROM factory_inventory_cost_entries c
                   JOIN factory_inventory_transactions t ON t.company_id=c.company_id AND t.id=c.transaction_id
                   WHERE c.tenant_id=$1 AND c.company_id=$2 AND c.material_id=$3
                     AND c.entry_kind <> 'landed_cost' AND c.counterpart_role IS NULL
                     AND (
                       (COALESCE(c.effective_at, t.effective_at) AT TIME ZONE $6)::date < $4::text::date
                       OR (
                         (COALESCE(c.effective_at, t.effective_at) AT TIME ZONE $6)::date = $4::text::date
                         AND (t.kind IN ('receipt', 'output') OR COALESCE(c.effective_at, t.effective_at) <= $5::timestamptz)
                       )
                     )
                   ORDER BY (COALESCE(c.effective_at, t.effective_at) AT TIME ZONE $6)::date DESC, c.id DESC
                   LIMIT 1
                 ), 0) AS last_uc_date,
                 COALESCE((
                   SELECT c.unit_cost
                   FROM factory_inventory_cost_entries c
                   JOIN factory_inventory_transactions t ON t.company_id=c.company_id AND t.id=c.transaction_id
                   WHERE c.tenant_id=$1 AND c.company_id=$2 AND c.material_id=$3
                     AND c.entry_kind <> 'landed_cost' AND c.counterpart_role IS NULL
                   ORDER BY (COALESCE(c.effective_at, t.effective_at) AT TIME ZONE $6)::date DESC, c.id DESC
                   LIMIT 1
                 ), 0) AS last_uc_all
             )
             SELECT
               GREATEST(0::numeric, q_date)::numeric(36,12)::text,
               (CASE WHEN q_date <= 0 THEN 0::numeric ELSE GREATEST(0::numeric, v_date) END)::numeric(48,12)::text,
               trim_scale((CASE
                 WHEN q_date > 0 AND v_date >= 0 THEN round(v_date / q_date, 12)
                 WHEN last_uc_date > 0 THEN last_uc_date
                 ELSE last_uc_all
               END)::numeric(36,12))::text
             FROM dated",
            &[
                &tenant,
                &company,
                &material_id,
                &effective_date,
                &effective_at,
                &timezone,
            ],
        )
        .await?;
    Ok((row.get(0), row.get(1), row.get(2)))
}

/// `(unit cost, total)` of a typed cost: a total as given (already checked
/// against its currency), or quantity x unit cost rounded to `scale`.
async fn explicit_inflow_cost(
    client: &(impl GenericClient + Sync),
    native_quantity: &str,
    unit_cost: Option<&str>,
    extended_cost: Option<&str>,
    scale: i32,
) -> Result<(String, String), Error> {
    let row = client
        .query_one(
            "WITH calc AS (
               SELECT CASE
                 WHEN $3::text::numeric IS NOT NULL THEN $3::text::numeric
                 WHEN $2::text::numeric IS NOT NULL THEN round(abs($1::text::numeric) * $2::text::numeric, $4::int)
                 ELSE 0::numeric
               END AS ext
             )
             SELECT
               COALESCE(round($2::text::numeric, 12), round(ext / abs($1::text::numeric), 12))::numeric(36,12)::text,
               ext::numeric(48,12)::text
             FROM calc",
            &[&native_quantity, &unit_cost, &extended_cost, &scale],
        )
        .await?;
    Ok((row.get(0), row.get(1)))
}

async fn draw_from_pool(
    client: &(impl GenericClient + Sync),
    pool: &mut (String, String, String),
    native_quantity: &str,
    scale: i32,
) -> Result<(String, String), Error> {
    let row = client
        .query_one(
            "WITH d AS (
               SELECT
                 $1::text::numeric AS cur_q,
                 $2::text::numeric AS cur_v,
                 $3::text::numeric AS carried_uc,
                 $4::text::numeric AS q
             ), rated AS (
               SELECT
                 cur_q, cur_v, q,
                 CASE WHEN cur_q > 0 THEN round(cur_v / cur_q, 12) ELSE carried_uc END AS uc
               FROM d
             ), calc AS (
               SELECT
                 cur_q, cur_v, uc, q,
                 CASE
                   WHEN cur_q + q <= 0 THEN -cur_v
                   ELSE GREATEST(-cur_v, LEAST(0::numeric, round(q * uc, $5::int)))
                 END AS ext
               FROM rated
             )
             SELECT
               uc::numeric(36,12)::text,
               ext::numeric(48,12)::text,
               (cur_q + q)::numeric(36,12)::text,
               (CASE WHEN cur_q + q <= 0 THEN 0::numeric ELSE GREATEST(0::numeric, cur_v + ext) END)::numeric(48,12)::text
             FROM calc",
            &[&pool.0, &pool.1, &pool.2, &native_quantity, &scale],
        )
        .await?;
    let (uc, ext): (String, String) = (row.get(0), row.get(1));
    pool.0 = row.get(2);
    pool.1 = row.get(3);
    Ok((uc, ext))
}

/// Plans one `factory_inventory_cost_entries` (`posting`) row for every stock
/// entry of a transaction inside `ledger::post`.
pub(crate) async fn plan_posting_costs(
    tx: &mut MutationTransaction<'_>,
    scope: &Scope,
    input: &PostingCostInput<'_>,
) -> Result<Vec<PlannedCost>, Error> {
    let tenant = scope.tenant();
    let company = input.company;
    let material_ids: Vec<i64> = input.materials_map.values().map(|(id, _)| *id).collect();
    let currencies: BTreeMap<i64, String> = tx
        .sql()
        .query(
            "SELECT m.id, i.currency_code FROM factory_inventory_materials m JOIN commerce_inventory_items i ON i.company_id=m.company_id AND i.id=m.item_id WHERE m.tenant_id=$1 AND m.company_id=$2 AND m.id=ANY($3)",
            &[&tenant, &company, &material_ids],
        )
        .await?
        .iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect();

    let mut pools: BTreeMap<i64, (String, String, String)> = BTreeMap::new();
    for &material_id in &material_ids {
        let pool = material_pool(
            tx.sql(),
            tenant,
            company,
            material_id,
            input.effective_date,
            input.effective_at,
            input.timezone,
        )
        .await?;
        pools.insert(material_id, pool);
    }

    for entry in input.stock_entries {
        let Some(total) = entry.extended_cost else {
            continue;
        };
        let code = &currencies[&entry.material_id];
        if let Err(refusal) = input.money.check_total(code, "extended_cost", total) {
            if !takes_back(tx.sql(), tenant, input, entry.material_id, total).await? {
                return Err(refusal);
            }
        }
    }

    let mut planned = Vec::with_capacity(input.stock_entries.len());
    match input.kind {
        TransactionKind::Receipt | TransactionKind::Output => {
            let returns = offcuts::amounts(tx, tenant, input, &currencies, &[]).await?;
            for entry in input.stock_entries {
                let (uc, ec) = explicit_inflow_cost(
                    tx.sql(),
                    entry.native_quantity,
                    entry.unit_cost.map(|rate| rate.to_string()).as_deref(),
                    entry
                        .restored_cost
                        .or_else(|| returns.get(&entry.position).map(String::as_str))
                        .or(entry
                            .extended_cost
                            .map(|total| total.to_string())
                            .as_deref()),
                    input.money.scale(&currencies[&entry.material_id]),
                )
                .await?;
                planned.push(PlannedCost {
                    entry_position: entry.position,
                    material_id: entry.material_id,
                    location_id: entry.location_id,
                    native_unit_id: entry.native_unit_id,
                    currency_code: currencies[&entry.material_id].clone(),
                    cost_source: CostSource::Explicit,
                    native_quantity: entry.native_quantity.to_owned(),
                    unit_cost: uc,
                    extended_cost: ec,
                    explicit_extended_cost: None,
                    follows_draws: entry.restored_cost.is_none()
                        && returns.contains_key(&entry.position),
                });
            }
        }
        TransactionKind::Transfer => {
            for entry in input.stock_entries {
                let uc = pools[&entry.material_id].2.clone();
                let sign = if entry.native_quantity.starts_with('-') {
                    -1_i32
                } else {
                    1_i32
                };
                let scale = input.money.scale(&currencies[&entry.material_id]);
                let ec: String = tx
                    .sql()
                    .query_one(
                        "SELECT ($1::integer * round(abs($2::text::numeric) * $3::text::numeric, $4::int))::numeric(48,12)::text",
                        &[&sign, &entry.native_quantity, &uc, &scale],
                    )
                    .await?
                    .get(0);
                planned.push(PlannedCost {
                    entry_position: entry.position,
                    material_id: entry.material_id,
                    location_id: entry.location_id,
                    native_unit_id: entry.native_unit_id,
                    currency_code: currencies[&entry.material_id].clone(),
                    cost_source: CostSource::Transfer,
                    native_quantity: entry.native_quantity.to_owned(),
                    unit_cost: uc,
                    extended_cost: ec,
                    explicit_extended_cost: None,
                    follows_draws: false,
                });
            }
        }
        TransactionKind::Consumption => {
            for entry in input.stock_entries {
                let pool = pools.get_mut(&entry.material_id).expect("material pool");
                let scale = input.money.scale(&currencies[&entry.material_id]);
                let (uc, ec) = draw_from_pool(tx.sql(), pool, entry.native_quantity, scale).await?;
                planned.push(PlannedCost {
                    entry_position: entry.position,
                    material_id: entry.material_id,
                    location_id: entry.location_id,
                    native_unit_id: entry.native_unit_id,
                    currency_code: currencies[&entry.material_id].clone(),
                    cost_source: CostSource::WacdIssue,
                    native_quantity: entry.native_quantity.to_owned(),
                    unit_cost: uc,
                    extended_cost: ec,
                    explicit_extended_cost: None,
                    follows_draws: false,
                });
            }
        }
        TransactionKind::Transform => {
            plan_transform_costs(tx, tenant, input, &currencies, &mut pools, &mut planned).await?;
        }
        TransactionKind::Correction => {
            correction::plan_correction_costs(
                tx,
                input.stock_entries,
                input.money,
                &currencies,
                &mut pools,
                &mut planned,
            )
            .await?;
        }
    }
    Ok(planned)
}

/// Whether a correction's total is exactly what one entry of the corrected
/// transaction is booked at, which may be finer than its currency when it was
/// booked before stock values were rounded.
async fn takes_back(
    client: &(impl GenericClient + Sync),
    tenant: i64,
    input: &PostingCostInput<'_>,
    material_id: i64,
    total: Decimal,
) -> Result<bool, Error> {
    let Some(original) = input.corrects else {
        return Ok(false);
    };
    Ok(client
        .query_one(
            "SELECT EXISTS(SELECT 1 FROM factory_inventory_cost_entries WHERE tenant_id=$1 AND company_id=$2 AND transaction_id=$3 AND material_id=$4 AND entry_kind<>'landed_cost' AND counterpart_role IS NULL GROUP BY transaction_entry_id HAVING abs(sum(extended_cost))=$5::numeric)",
            &[&tenant, &input.company, &original, &material_id, &total],
        )
        .await?
        .get(0))
}

async fn plan_transform_costs(
    tx: &mut MutationTransaction<'_>,
    tenant: i64,
    input: &PostingCostInput<'_>,
    currencies: &BTreeMap<i64, String>,
    pools: &mut BTreeMap<i64, (String, String, String)>,
    planned: &mut Vec<PlannedCost>,
) -> Result<(), Error> {
    let stock_entries = input.stock_entries;
    let money = input.money;
    let mut input_exts = Vec::new();
    let mut input_currency: Option<String> = None;
    let mut single_input_currency = true;
    for entry in stock_entries
        .iter()
        .filter(|e| e.native_quantity.starts_with('-'))
    {
        let cur = &currencies[&entry.material_id];
        match &input_currency {
            None => input_currency = Some(cur.clone()),
            Some(existing) if existing != cur => single_input_currency = false,
            _ => {}
        }
        let pool = pools.get_mut(&entry.material_id).expect("material pool");
        let (uc, ec) =
            draw_from_pool(tx.sql(), pool, entry.native_quantity, money.scale(cur)).await?;
        input_exts.push(ec.clone());
        planned.push(PlannedCost {
            entry_position: entry.position,
            material_id: entry.material_id,
            location_id: entry.location_id,
            native_unit_id: entry.native_unit_id,
            currency_code: cur.clone(),
            cost_source: CostSource::WacdIssue,
            native_quantity: entry.native_quantity.to_owned(),
            unit_cost: uc,
            extended_cost: ec,
            explicit_extended_cost: None,
            follows_draws: false,
        });
    }

    let returns = offcuts::amounts(tx, tenant, input, currencies, planned).await?;
    let outputs: Vec<&StockEntryPlan<'_>> = stock_entries
        .iter()
        .filter(|e| !e.native_quantity.starts_with('-'))
        .collect();
    let mut explicit_exts = Vec::new();
    let mut derived_indices = Vec::new();
    for (idx, entry) in outputs.iter().enumerate() {
        let cur = &currencies[&entry.material_id];
        let returned = returns.get(&entry.position);
        if entry.unit_cost.is_some() || entry.extended_cost.is_some() || returned.is_some() {
            let (uc, ec) = explicit_inflow_cost(
                tx.sql(),
                entry.native_quantity,
                entry.unit_cost.map(|rate| rate.to_string()).as_deref(),
                returned.map(String::as_str).or(entry
                    .extended_cost
                    .map(|total| total.to_string())
                    .as_deref()),
                money.scale(cur),
            )
            .await?;
            if single_input_currency && input_currency.as_deref() == Some(cur.as_str()) {
                explicit_exts.push(ec.clone());
            }
            planned.push(PlannedCost {
                entry_position: entry.position,
                material_id: entry.material_id,
                location_id: entry.location_id,
                native_unit_id: entry.native_unit_id,
                currency_code: cur.clone(),
                cost_source: CostSource::Explicit,
                native_quantity: entry.native_quantity.to_owned(),
                unit_cost: uc,
                extended_cost: ec,
                explicit_extended_cost: None,
                follows_draws: returned.is_some(),
            });
        } else if single_input_currency && input_currency.as_deref() == Some(cur.as_str()) {
            derived_indices.push(idx);
        } else {
            return Err(Error::TransformOutputCostRequired);
        }
    }

    if let Some(first) = outputs.first().filter(|_| !derived_indices.is_empty()) {
        if outputs.iter().any(|entry| {
            entry.native_unit_id != first.native_unit_id
                || input_currency.as_ref() != currencies.get(&entry.material_id)
        }) {
            return Err(Error::TransformOutputCostRequired);
        }
        let derived_qtys: Vec<&str> = derived_indices
            .iter()
            .map(|&idx| outputs[idx].native_quantity)
            .collect();
        // Derived outputs share the one input currency.
        let scale = money.scale(input_currency.as_deref().unwrap_or_default());
        let rows = tx
            .sql()
            .query(
                "WITH absorbed AS (
                   SELECT GREATEST(
                     0::numeric,
                     COALESCE((SELECT sum(-v::numeric) FROM unnest($1::text[]) AS v), 0)
                     - COALESCE((SELECT sum(v::numeric) FROM unnest($2::text[]) AS v), 0)
                   ) AS pool,
                   (SELECT sum(q::numeric) FROM unnest($3::text[]) AS q) AS tot_q
                 ), numbered AS (
                   SELECT ord::integer AS idx, q::numeric AS qty
                   FROM unnest($3::text[]) WITH ORDINALITY AS u(q, ord)
                 ), shares AS (
                   SELECT
                     n.idx,
                     n.qty,
                     round(a.pool * sum(n.qty) OVER (ORDER BY n.idx) / a.tot_q, $4::int) AS cumulative
                   FROM numbered n CROSS JOIN absorbed a
                 ), final AS (
                   SELECT
                     idx,
                     qty,
                     cumulative - lag(cumulative, 1, 0::numeric) OVER (ORDER BY idx) AS ext
                   FROM shares
                 )
                 SELECT round(ext / qty, 12)::numeric(36,12)::text, ext::numeric(48,12)::text
                 FROM final ORDER BY idx",
                &[&input_exts, &explicit_exts, &derived_qtys, &scale],
            )
            .await?;
        for (&out_idx, row) in derived_indices.iter().zip(rows.iter()) {
            let entry = outputs[out_idx];
            planned.push(PlannedCost {
                entry_position: entry.position,
                material_id: entry.material_id,
                location_id: entry.location_id,
                native_unit_id: entry.native_unit_id,
                currency_code: currencies[&entry.material_id].clone(),
                cost_source: CostSource::DerivedTransform,
                native_quantity: entry.native_quantity.to_owned(),
                unit_cost: row.get(0),
                extended_cost: row.get(1),
                explicit_extended_cost: None,
                follows_draws: false,
            });
        }
    }
    planned.sort_by_key(|c| c.entry_position);
    Ok(())
}

/// Inserts planned `posting` cost entries inside `ledger::post`'s `tx.mutate`
/// closure, appends their audit `Change` records, and returns the IDs of all
/// newly inserted cost entries (including any open-period revaluations).
pub(crate) async fn insert_posting_costs(
    sql: &tokio_postgres::Transaction<'_>,
    meta: &PostingCostWrite<'_>,
    entry_ids: &[i64],
    planned_costs: &[PlannedCost],
    changes: &mut Vec<Change>,
) -> Result<Vec<i64>, bilibi_database::Error> {
    let mut cost_entry_ids = Vec::with_capacity(planned_costs.len());
    for cost in planned_costs {
        let entry_id = entry_ids[cost.entry_position];
        let row = sql
            .query_one(
                "INSERT INTO factory_inventory_cost_entries(tenant_id,company_id,transaction_id,transaction_entry_id,closing_id,material_id,location_id,native_unit_id,currency_code,entry_kind,cost_source,native_quantity,unit_cost,extended_cost,explicit_extended_cost,request_id,request_fingerprint,actor_type,actor_id,evidence,reason,recorded_at,follows_draws) VALUES($1,$2,$3,$4,NULL,$5,$6,$7,$8,'posting',$9,$10::text::numeric,$11::text::numeric,$12::text::numeric,$13::text::numeric,NULL,NULL,'user',$14,$15,$16,clock_timestamp(),$17) RETURNING id,to_jsonb(factory_inventory_cost_entries) AS saved",
                &[
                    &meta.tenant,
                    &meta.company,
                    &meta.transaction_id,
                    &entry_id,
                    &cost.material_id,
                    &cost.location_id,
                    &cost.native_unit_id,
                    &cost.currency_code,
                    &cost.cost_source.name(),
                    &cost.native_quantity,
                    &cost.unit_cost,
                    &cost.extended_cost,
                    &cost.explicit_extended_cost,
                    &meta.actor,
                    &meta.evidence,
                    &meta.reason,
                    &cost.follows_draws,
                ],
            )
            .await?;
        let id: i64 = row.get("id");
        cost_entry_ids.push(id);
        changes.push(Change {
            kind: "factory_inventory_cost_entries".into(),
            id,
            old: json!({}),
            new: row.get("saved"),
        });
    }
    if meta.needs_revaluation {
        let mut seed_materials: Vec<i64> = planned_costs.iter().map(|c| c.material_id).collect();
        seed_materials.sort_unstable();
        seed_materials.dedup();
        let rev_evidence = format!("WACD revaluation from transaction #{}", meta.transaction_id);
        let rev_ids = crate::revaluation::propagate_open_wacd(
            sql,
            &crate::revaluation::RevaluationScope {
                tenant: meta.tenant,
                company: meta.company,
                actor: meta.actor,
                timezone: meta.timezone,
                seed_materials: &seed_materials,
                money: meta.money,
                evidence: &rev_evidence,
                reason: meta.reason,
            },
            changes,
        )
        .await?;
        cost_entry_ids.extend(rev_ids);
    }
    Ok(cost_entry_ids)
}
