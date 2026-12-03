use super::{
    draw_from_pool, explicit_inflow_cost, invalid, BTreeMap, CostSource, Error,
    MutationTransaction, PlannedCost, PostingRequest, StockEntryPlan,
};

pub(super) async fn plan_correction_costs(
    tx: &mut MutationTransaction<'_>,
    (tenant, company): (i64, i64),
    request: &PostingRequest,
    stock_entries: &[StockEntryPlan<'_>],
    currencies: &BTreeMap<i64, String>,
    pools: &mut BTreeMap<i64, (String, String, String)>,
    planned: &mut Vec<PlannedCost>,
) -> Result<(), Error> {
    let materials: Vec<_> = stock_entries
        .iter()
        .map(|entry| entry.material_id)
        .collect();
    let quantities: Vec<_> = stock_entries
        .iter()
        .map(|entry| entry.native_quantity)
        .collect();
    let priced: Vec<_> = stock_entries
        .iter()
        .map(|entry| entry.unit_cost.is_some() || entry.extended_cost.is_some())
        .collect();
    let rates: Vec<_> = materials.iter().map(|id| pools[id].2.as_str()).collect();
    let relocations: BTreeMap<usize, (String, String)> = tx.sql().query(
        "SELECT q.line_number, rates[q.line_number],
                (round(q.cumulative * rates[q.line_number]::numeric, 12)
                 - round(q.previous_quantity * rates[q.line_number]::numeric, 12))::numeric(48,12)::text
         FROM (SELECT $4::text[] AS rates) r
         CROSS JOIN LATERAL factory_inventory_relocation_quantities($1, $2::text[]::numeric[], $3) q",
        &[&materials, &quantities, &priced, &rates],
    ).await?.iter().map(|row| (row.get::<_, i64>(0) as usize - 1, (row.get(1), row.get(2)))).collect();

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

    let mut ordered: Vec<_> = stock_entries.iter().enumerate().collect();
    ordered.sort_by_key(|(_, entry)| entry.native_quantity.starts_with('-'));
    for (position, entry) in ordered {
        if let Some((unit_cost, extended_cost)) = relocations.get(&position) {
            planned.push(PlannedCost {
                entry_position: entry.position,
                material_id: entry.material_id,
                location_id: entry.location_id,
                native_unit_id: entry.native_unit_id,
                currency_code: currencies[&entry.material_id].clone(),
                cost_source: CostSource::CorrectionProRata,
                native_quantity: entry.native_quantity.to_owned(),
                unit_cost: unit_cost.clone(),
                extended_cost: extended_cost.clone(),
                explicit_extended_cost: None,
            });
            continue;
        }
        let root_entry = tx
            .sql()
            .query_opt(
                "SELECT root_entry_qty > 0 AS positive,
                        root_rate::numeric(36,12)::text AS root_uc,
                        COALESCE(ambiguous, false) AS ambiguous
                 FROM factory_inventory_correction_roots($1, $2, $3, $4, $5, $6)
                 LEFT JOIN LATERAL factory_inventory_correction_root_rate($1, root_entries)
                   ON NOT $7",
                &[
                    &company,
                    &root_id,
                    &entry.material_id,
                    &entry.location_id,
                    &entry.identity_id,
                    &root_kind,
                    &priced[position],
                ],
            )
            .await?;
        if root_entry
            .as_ref()
            .is_some_and(|row| row.get::<_, bool>("ambiguous"))
        {
            return Err(Error::AmbiguousCorrectionCost);
        }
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
