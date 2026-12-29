use super::{
    explicit_inflow_cost, BTreeMap, CostSource, Error, MutationTransaction, PlannedCost,
    StockEntryPlan, StockMoney,
};

pub(super) async fn plan_correction_costs(
    tx: &mut MutationTransaction<'_>,
    stock_entries: &[StockEntryPlan<'_>],
    money: &StockMoney,
    currencies: &BTreeMap<i64, String>,
    pools: &mut BTreeMap<i64, (String, String, String)>,
    planned: &mut Vec<PlannedCost>,
) -> Result<(), Error> {
    let mut ordered: Vec<_> = stock_entries.iter().collect();
    ordered.sort_by_key(|entry| entry.native_quantity.starts_with('-'));
    for entry in ordered {
        let pool = pools.get_mut(&entry.material_id).expect("material pool");
        let explicit_total = entry.extended_cost.map(|total| total.to_string());
        let total = entry.restored_cost.or(explicit_total.as_deref());
        // Only a count can omit both amounts. Snapshot the locked native rate
        // as the count's price so retries and closing keep the same amount.
        let rate = entry.unit_cost.map(|cost| cost.to_string());
        let rate = if rate.is_none() && total.is_none() {
            if pool.2 == "0" {
                return Err(crate::ledger_request::invalid(
                    "unit_cost",
                    "Enter a unit cost for this unpriced item.",
                ));
            }
            Some(pool.2.as_str())
        } else {
            rate.as_deref()
        };
        let (unit_cost, unsigned_ec) = explicit_inflow_cost(
            tx.sql(),
            entry.native_quantity,
            rate,
            total,
            money.scale(&currencies[&entry.material_id]),
        )
        .await?;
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
                       (SELECT raw_ext::numeric(48,12)::text FROM d)
                     FROM next_pool",
                    &[
                        &pool.0,
                        &pool.1,
                        &entry.native_quantity,
                        &unsigned_ec,
                    ],
                )
                .await?;
        pool.0 = row.get(1);
        pool.1 = row.get(2);

        planned.push(PlannedCost {
            entry_position: entry.position,
            material_id: entry.material_id,
            location_id: entry.location_id,
            native_unit_id: entry.native_unit_id,
            currency_code: currencies[&entry.material_id].clone(),
            cost_source: CostSource::Explicit,
            native_quantity: entry.native_quantity.to_owned(),
            unit_cost,
            extended_cost: row.get(0),
            explicit_extended_cost: Some(row.get(3)),
            follows_draws: false,
        });
    }
    planned.sort_by_key(|c| c.entry_position);
    Ok(())
}
