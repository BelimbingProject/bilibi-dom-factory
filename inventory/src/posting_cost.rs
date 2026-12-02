//! Real-time Weighted Average Date (WACD) cost planning and insertion for
//! operational stock movements inside `ledger::post`, plus closed-period
//! protection against back-dated physical movements.
use crate::{
    ledger_request::{invalid, TransactionKind},
    CostSource, Decimal, Error, Material, PostingRequest,
};
use bilibi_database::{Change, MutationTransaction};
use bilibi_tenancy::Scope;
use serde_json::json;
use std::{collections::BTreeMap, time::SystemTime};
use tokio_postgres::GenericClient;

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
}

/// Stock entry input passed from `ledger::post` to [`plan_posting_costs`].
pub(crate) struct StockEntryPlan<'a> {
    pub position: usize,
    pub material_id: i64,
    pub location_id: i64,
    pub identity_id: Option<i64>,
    pub native_unit_id: i64,
    pub native_quantity: &'a str,
    pub unit_cost: Option<Decimal>,
    pub extended_cost: Option<Decimal>,
}

pub(crate) struct PostingCostInput<'a> {
    pub company: i64,
    pub kind: TransactionKind,
    pub request: &'a PostingRequest,
    pub stock_entries: &'a [StockEntryPlan<'a>],
    pub materials_map: &'a BTreeMap<i64, (i64, Material)>,
    pub effective_at: SystemTime,
    pub effective_date: &'a str,
}

pub(crate) struct PostingCostWrite<'a> {
    pub tenant: i64,
    pub company: i64,
    pub transaction_id: i64,
    pub actor: i64,
    pub effective_date: &'a str,
    pub needs_revaluation: bool,
    pub evidence: &'a str,
    pub reason: Option<&'a str>,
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
                       t.effective_date < $4::text::date
                       OR (
                         t.effective_date = $4::text::date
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
                       t.effective_date < $4::text::date
                       OR (
                         t.effective_date = $4::text::date
                         AND (t.kind IN ('receipt', 'output') OR t.effective_at <= $5::timestamptz)
                       )
                     )
                 ), 0) AS v_date,
                 COALESCE((
                   SELECT c.unit_cost
                   FROM factory_inventory_cost_entries c
                   JOIN factory_inventory_transactions t ON t.company_id=c.company_id AND t.id=c.transaction_id
                   WHERE c.tenant_id=$1 AND c.company_id=$2 AND c.material_id=$3
                     AND (
                       t.effective_date < $4::text::date
                       OR (
                         t.effective_date = $4::text::date
                         AND (t.kind IN ('receipt', 'output') OR t.effective_at <= $5::timestamptz)
                       )
                     )
                   ORDER BY t.effective_date DESC, c.id DESC
                   LIMIT 1
                 ), 0) AS last_uc_date,
                 COALESCE((
                   SELECT c.unit_cost
                   FROM factory_inventory_cost_entries c
                   WHERE c.tenant_id=$1 AND c.company_id=$2 AND c.material_id=$3
                   ORDER BY c.effective_date DESC, c.id DESC
                   LIMIT 1
                 ), 0) AS last_uc_all
             )
             SELECT
               GREATEST(0::numeric, q_date)::numeric(36,12)::text,
               (CASE WHEN q_date <= 0 THEN 0::numeric ELSE GREATEST(0::numeric, v_date) END)::numeric(48,12)::text,
               (CASE
                 WHEN q_date > 0 AND v_date >= 0 THEN round(v_date / q_date, 12)
                 WHEN last_uc_date > 0 THEN last_uc_date
                 ELSE last_uc_all
               END)::numeric(36,12)::text
             FROM dated",
            &[
                &tenant,
                &company,
                &material_id,
                &effective_date,
                &effective_at,
            ],
        )
        .await?;
    Ok((row.get(0), row.get(1), row.get(2)))
}

async fn explicit_inflow_cost(
    client: &(impl GenericClient + Sync),
    native_quantity: &str,
    unit_cost: Option<Decimal>,
    extended_cost: Option<Decimal>,
) -> Result<(String, String), Error> {
    let row = client
        .query_one(
            "WITH calc AS (
               SELECT CASE
                 WHEN $3::numeric IS NOT NULL THEN round($3::numeric, 12)
                 WHEN $2::numeric IS NOT NULL THEN round(abs($1::text::numeric) * $2::numeric, 12)
                 ELSE 0::numeric
               END AS ext
             )
             SELECT
               round(ext / abs($1::text::numeric), 12)::numeric(36,12)::text,
               ext::numeric(48,12)::text
             FROM calc",
            &[&native_quantity, &unit_cost, &extended_cost],
        )
        .await?;
    Ok((row.get(0), row.get(1)))
}

async fn draw_from_pool(
    client: &(impl GenericClient + Sync),
    pool: &mut (String, String, String),
    native_quantity: &str,
) -> Result<(String, String), Error> {
    let row = client
        .query_one(
            "WITH d AS (
               SELECT
                 $1::text::numeric AS cur_q,
                 $2::text::numeric AS cur_v,
                 $3::text::numeric AS uc,
                 $4::text::numeric AS q
             ), calc AS (
               SELECT
                 cur_q, cur_v, uc, q,
                 CASE
                   WHEN cur_q + q <= 0 THEN -cur_v
                   ELSE GREATEST(-cur_v, LEAST(0::numeric, round(q * uc, 12)))
                 END AS ext
               FROM d
             )
             SELECT
               uc::numeric(36,12)::text,
               ext::numeric(48,12)::text,
               (cur_q + q)::numeric(36,12)::text,
               (CASE WHEN cur_q + q <= 0 THEN 0::numeric ELSE GREATEST(0::numeric, cur_v + ext) END)::numeric(48,12)::text
             FROM calc",
            &[&pool.0, &pool.1, &pool.2, &native_quantity],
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
        )
        .await?;
        pools.insert(material_id, pool);
    }

    let mut planned = Vec::with_capacity(input.stock_entries.len());
    match input.kind {
        TransactionKind::Receipt | TransactionKind::Output => {
            for entry in input.stock_entries {
                let (uc, ec) = explicit_inflow_cost(
                    tx.sql(),
                    entry.native_quantity,
                    entry.unit_cost,
                    entry.extended_cost,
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
                let ec: String = tx
                    .sql()
                    .query_one(
                        "SELECT ($1::integer * round(abs($2::text::numeric) * $3::text::numeric, 12))::numeric(48,12)::text",
                        &[&sign, &entry.native_quantity, &uc],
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
                });
            }
        }
        TransactionKind::Consumption => {
            for entry in input.stock_entries {
                let pool = pools.get_mut(&entry.material_id).expect("material pool");
                let (uc, ec) = draw_from_pool(tx.sql(), pool, entry.native_quantity).await?;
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
                });
            }
        }
        TransactionKind::Transform => {
            plan_transform_costs(
                tx,
                input.stock_entries,
                &currencies,
                &mut pools,
                &mut planned,
            )
            .await?;
        }
        TransactionKind::Correction => {
            plan_correction_costs(
                tx,
                (tenant, company),
                input.request,
                input.stock_entries,
                &currencies,
                &mut pools,
                &mut planned,
            )
            .await?;
        }
    }
    Ok(planned)
}

async fn plan_transform_costs(
    tx: &mut MutationTransaction<'_>,
    stock_entries: &[StockEntryPlan<'_>],
    currencies: &BTreeMap<i64, String>,
    pools: &mut BTreeMap<i64, (String, String, String)>,
    planned: &mut Vec<PlannedCost>,
) -> Result<(), Error> {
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
        let (uc, ec) = draw_from_pool(tx.sql(), pool, entry.native_quantity).await?;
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
        });
    }

    let outputs: Vec<&StockEntryPlan<'_>> = stock_entries
        .iter()
        .filter(|e| !e.native_quantity.starts_with('-'))
        .collect();
    let mut explicit_exts = Vec::new();
    let mut derived_indices = Vec::new();
    for (idx, entry) in outputs.iter().enumerate() {
        let cur = &currencies[&entry.material_id];
        if entry.unit_cost.is_some() || entry.extended_cost.is_some() {
            let (uc, ec) = explicit_inflow_cost(
                tx.sql(),
                entry.native_quantity,
                entry.unit_cost,
                entry.extended_cost,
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
            });
        } else if single_input_currency && input_currency.as_deref() == Some(cur.as_str()) {
            derived_indices.push(idx);
        } else {
            planned.push(PlannedCost {
                entry_position: entry.position,
                material_id: entry.material_id,
                location_id: entry.location_id,
                native_unit_id: entry.native_unit_id,
                currency_code: cur.clone(),
                cost_source: CostSource::Explicit,
                native_quantity: entry.native_quantity.to_owned(),
                unit_cost: "0.000000000000".into(),
                extended_cost: "0.000000000000".into(),
                explicit_extended_cost: None,
            });
        }
    }

    if !derived_indices.is_empty() {
        let derived_qtys: Vec<&str> = derived_indices
            .iter()
            .map(|&idx| outputs[idx].native_quantity)
            .collect();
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
                     round(a.pool * sum(n.qty) OVER (ORDER BY n.idx) / a.tot_q, 12) AS cumulative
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
                &[&input_exts, &explicit_exts, &derived_qtys],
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
            });
        }
    }
    planned.sort_by_key(|c| c.entry_position);
    Ok(())
}

async fn plan_correction_costs(
    tx: &mut MutationTransaction<'_>,
    (tenant, company): (i64, i64),
    request: &PostingRequest,
    stock_entries: &[StockEntryPlan<'_>],
    currencies: &BTreeMap<i64, String>,
    pools: &mut BTreeMap<i64, (String, String, String)>,
    planned: &mut Vec<PlannedCost>,
) -> Result<(), Error> {
    let corrects_id = request.corrects_transaction_id.unwrap_or_default();
    let root = tx
        .sql()
        .query_one(
            "WITH RECURSIVE r(id, kind, corrects_transaction_id) AS (
               SELECT id, kind, corrects_transaction_id FROM factory_inventory_transactions
               WHERE tenant_id=$1 AND company_id=$2 AND id=$3
               UNION ALL
               SELECT t.id, t.kind, t.corrects_transaction_id
               FROM factory_inventory_transactions t JOIN r ON t.id = r.corrects_transaction_id
               WHERE t.tenant_id=$1 AND t.company_id=$2
             )
             SELECT id, kind FROM r WHERE corrects_transaction_id IS NULL LIMIT 1",
            &[&tenant, &company, &corrects_id],
        )
        .await?;
    let (root_id, root_kind): (i64, String) = (root.get(0), root.get(1));

    let ordered: Vec<&StockEntryPlan<'_>> = stock_entries
        .iter()
        .filter(|e| !e.native_quantity.starts_with('-'))
        .chain(
            stock_entries
                .iter()
                .filter(|e| e.native_quantity.starts_with('-')),
        )
        .collect();
    for entry in ordered {
        let root_entry = tx
            .sql()
            .query_opt(
                "SELECT e.id, e.native_quantity > 0 AS positive,
                        round(abs(COALESCE((SELECT sum(c.extended_cost) FROM factory_inventory_cost_entries c WHERE c.company_id=e.company_id AND c.transaction_entry_id=e.id), 0) / e.native_quantity), 12)::numeric(36,12)::text AS root_uc
                 FROM factory_inventory_transaction_entries e
                 WHERE e.tenant_id=$1 AND e.company_id=$2 AND e.transaction_id=$3 AND e.material_id=$4 AND e.role='stock'
                 ORDER BY (e.identity_id IS NOT DISTINCT FROM $5) DESC, (e.location_id = $6) DESC, e.id
                 LIMIT 1",
                &[
                    &tenant,
                    &company,
                    &root_id,
                    &entry.material_id,
                    &entry.identity_id,
                    &entry.location_id,
                ],
            )
            .await?;
        let inflow_root = root_kind == "receipt"
            || root_kind == "output"
            || (root_kind == "transform"
                && root_entry
                    .as_ref()
                    .is_some_and(|row| row.get::<_, bool>("positive")));
        if !inflow_root && (entry.unit_cost.is_some() || entry.extended_cost.is_some()) {
            return Err(invalid(
                "lines",
                "cost is derived from weighted average stock and not accepted on this correction",
            ));
        }
        let cur = currencies[&entry.material_id].clone();
        if inflow_root {
            let pool = pools.get_mut(&entry.material_id).expect("material pool");
            let (source, base_uc, unsigned_ec) = if entry.unit_cost.is_some()
                || entry.extended_cost.is_some()
            {
                let (uc, ec) = explicit_inflow_cost(
                    tx.sql(),
                    entry.native_quantity,
                    entry.unit_cost,
                    entry.extended_cost,
                )
                .await?;
                (CostSource::Explicit, uc, ec)
            } else {
                let uc = root_entry
                    .as_ref()
                    .map(|r| r.get::<_, String>("root_uc"))
                    .unwrap_or_else(|| pool.2.clone());
                let ec: String = tx
                        .sql()
                        .query_one(
                            "SELECT round(abs($1::text::numeric) * $2::text::numeric, 12)::numeric(48,12)::text",
                            &[&entry.native_quantity, &uc],
                        )
                        .await?
                        .get(0);
                (CostSource::CorrectionProRata, uc, ec)
            };
            let row = tx
                .sql()
                .query_one(
                    "WITH d AS (
                       SELECT
                         $1::text::numeric AS cur_q,
                         $2::text::numeric AS cur_v,
                         $3::text::numeric AS q,
                         (CASE WHEN $3::text::numeric < 0 THEN -1 ELSE 1 END) * $4::text::numeric AS raw_ext
                     ), calc AS (
                       SELECT
                         cur_q, cur_v, q,
                         CASE
                           WHEN cur_q + q <= 0 THEN -cur_v
                           WHEN cur_v + raw_ext < 0 THEN -cur_v
                           ELSE raw_ext
                         END AS ext
                       FROM d
                     ), next_pool AS (
                       SELECT
                         ext,
                         cur_q + q AS next_q,
                         CASE WHEN cur_q + q <= 0 THEN 0::numeric ELSE GREATEST(0::numeric, cur_v + ext) END AS next_v
                       FROM calc
                     )
                     SELECT
                       ext::numeric(48,12)::text,
                       next_q::numeric(36,12)::text,
                       next_v::numeric(48,12)::text,
                       (CASE WHEN next_q > 0 THEN round(next_v / next_q, 12) ELSE $5::text::numeric END)::numeric(36,12)::text,
                       (SELECT raw_ext::numeric(48,12)::text FROM d)
                     FROM next_pool",
                    &[
                        &pool.0,
                        &pool.1,
                        &entry.native_quantity,
                        &unsigned_ec,
                        &pool.2,
                    ],
                )
                .await?;
            pool.0 = row.get(1);
            pool.1 = row.get(2);
            pool.2 = row.get(3);
            planned.push(PlannedCost {
                entry_position: entry.position,
                material_id: entry.material_id,
                location_id: entry.location_id,
                native_unit_id: entry.native_unit_id,
                currency_code: cur,
                cost_source: source,
                native_quantity: entry.native_quantity.to_owned(),
                unit_cost: base_uc,
                extended_cost: row.get(0),
                explicit_extended_cost: (source == CostSource::Explicit).then(|| row.get(4)),
            });
        } else {
            let pool = pools.get_mut(&entry.material_id).expect("material pool");
            let root_uc = root_entry.as_ref().map(|r| r.get::<_, String>("root_uc"));
            let (uc, ec) = if entry.native_quantity.starts_with('-') && root_uc.is_none() {
                draw_from_pool(tx.sql(), pool, entry.native_quantity).await?
            } else {
                let uc = root_uc.unwrap_or_else(|| pool.2.clone());
                let row = tx
                    .sql()
                    .query_one(
                        "WITH d AS (
                           SELECT
                             $1::text::numeric AS cur_q,
                             $2::text::numeric AS cur_v,
                             $3::text::numeric AS q,
                             round($3::text::numeric * $4::text::numeric, 12) AS raw_ext
                         ), calc AS (
                           SELECT
                             cur_q, cur_v, q,
                             CASE
                               WHEN q < 0 AND cur_q + q <= 0 THEN -cur_v
                               WHEN q < 0 AND cur_v + raw_ext < 0 THEN -cur_v
                               ELSE raw_ext
                             END AS ext
                           FROM d
                         ), next_pool AS (
                           SELECT
                             ext,
                             cur_q + q AS next_q,
                             CASE WHEN cur_q + q <= 0 THEN 0::numeric ELSE GREATEST(0::numeric, cur_v + ext) END AS next_v
                           FROM calc
                         )
                         SELECT
                           ext::numeric(48,12)::text,
                           next_q::numeric(36,12)::text,
                           next_v::numeric(48,12)::text,
                           (CASE WHEN next_q > 0 THEN round(next_v / next_q, 12) ELSE $4::text::numeric END)::numeric(36,12)::text
                         FROM next_pool",
                        &[&pool.0, &pool.1, &entry.native_quantity, &uc],
                    )
                    .await?;
                pool.0 = row.get(1);
                pool.1 = row.get(2);
                pool.2 = row.get(3);
                (uc, row.get(0))
            };
            planned.push(PlannedCost {
                entry_position: entry.position,
                material_id: entry.material_id,
                location_id: entry.location_id,
                native_unit_id: entry.native_unit_id,
                currency_code: cur,
                cost_source: CostSource::WacdIssue,
                native_quantity: entry.native_quantity.to_owned(),
                unit_cost: uc,
                extended_cost: ec,
                explicit_extended_cost: None,
            });
        }
    }
    planned.sort_by_key(|c| c.entry_position);
    Ok(())
}

/// Inserts planned `posting` cost entries inside `ledger::post`'s `tx.mutate`
/// closure and appends their audit `Change` records.
pub(crate) async fn insert_posting_costs(
    sql: &tokio_postgres::Transaction<'_>,
    meta: &PostingCostWrite<'_>,
    entry_ids: &[i64],
    planned_costs: &[PlannedCost],
    changes: &mut Vec<Change>,
) -> Result<(), bilibi_database::Error> {
    for cost in planned_costs {
        let entry_id = entry_ids[cost.entry_position];
        let row = sql
            .query_one(
                "INSERT INTO factory_inventory_cost_entries(tenant_id,company_id,transaction_id,transaction_entry_id,closing_id,material_id,location_id,native_unit_id,currency_code,entry_kind,cost_source,effective_date,native_quantity,unit_cost,extended_cost,explicit_extended_cost,request_id,request_fingerprint,actor_type,actor_id,evidence,reason,recorded_at) VALUES($1,$2,$3,$4,NULL,$5,$6,$7,$8,'posting',$9,$10::text::date,$11::text::numeric,$12::text::numeric,$13::text::numeric,$14::text::numeric,NULL,NULL,'user',$15,$16,$17,clock_timestamp()) RETURNING id,to_jsonb(factory_inventory_cost_entries) AS saved",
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
                    &meta.effective_date,
                    &cost.native_quantity,
                    &cost.unit_cost,
                    &cost.extended_cost,
                    &cost.explicit_extended_cost,
                    &meta.actor,
                    &meta.evidence,
                    &meta.reason,
                ],
            )
            .await?;
        changes.push(Change {
            kind: "factory_inventory_cost_entries".into(),
            id: row.get("id"),
            old: json!({}),
            new: row.get("saved"),
        });
    }
    if meta.needs_revaluation {
        let mut seed_materials: Vec<i64> = planned_costs.iter().map(|c| c.material_id).collect();
        seed_materials.sort_unstable();
        seed_materials.dedup();
        let rev_evidence = format!("WACD revaluation from transaction #{}", meta.transaction_id);
        crate::revaluation::propagate_open_wacd(
            sql,
            &crate::revaluation::RevaluationScope {
                tenant: meta.tenant,
                company: meta.company,
                actor: meta.actor,
                seed_materials: &seed_materials,
                evidence: &rev_evidence,
                reason: meta.reason,
            },
            changes,
        )
        .await?;
    }
    Ok(())
}
