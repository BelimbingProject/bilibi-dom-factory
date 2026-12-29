//! Price a custom job's unpriced returns after planning its actual draws.
//! Supplied prices take precedence. Never use another material's draw.
//! The replay applies the same rule to revised draw costs in
//! `factory_inventory_return_amounts` (migration 021); change both together.
use super::{BTreeMap, Error, PlannedCost, PostingCostInput};
use bilibi_database::MutationTransaction;
use serde_json::json;

pub(super) async fn amounts(
    tx: &MutationTransaction<'_>,
    tenant: i64,
    input: &PostingCostInput<'_>,
    currencies: &BTreeMap<i64, String>,
    draws: &[PlannedCost],
) -> Result<BTreeMap<usize, String>, Error> {
    let Some(order) = input.custom_order else {
        return Ok(BTreeMap::new());
    };
    let costs: BTreeMap<_, _> = draws
        .iter()
        .map(|draw| (draw.entry_position, &draw.extended_cost))
        .collect();
    let lines: Vec<_> = input
        .stock_entries
        .iter()
        .map(|entry| {
            json!({
                "pos":entry.position, "material":entry.material_id, "qty":entry.native_quantity,
                "places":input.money.scale(&currencies[&entry.material_id]),
                "rate":entry.unit_cost.map(|cost| cost.to_string()),
                "amount":costs.get(&entry.position).map(|cost| cost.to_string())
                    .or_else(|| entry.extended_cost.map(|cost| cost.to_string())),
            })
        })
        .collect();
    let rows = tx.sql().query(
        "WITH RECURSIVE job(id) AS (
            SELECT id FROM factory_inventory_transactions
            WHERE tenant_id=$1 AND company_id=$2 AND order_or_batch_ref=$3
            UNION
            SELECT t.id FROM factory_inventory_transactions t JOIN job j ON t.corrects_transaction_id=j.id
            WHERE t.tenant_id=$1 AND t.company_id=$2
         ), lines AS (
            SELECT pos,material,qty,places,COALESCE(amount,round(rate*qty,places)) AS cost
            FROM jsonb_to_recordset($4) l(pos int,material bigint,qty numeric,places int,rate numeric,amount numeric)
         ), moves AS (
            SELECT e.material_id AS material, e.native_quantity AS qty,
                   (SELECT sum(c.extended_cost) FROM factory_inventory_cost_entries c
                    WHERE c.tenant_id=$1 AND c.company_id=$2 AND c.transaction_entry_id=e.id
                      AND c.counterpart_role IS NULL) AS cost
            FROM job j JOIN factory_inventory_transaction_entries e ON e.transaction_id=j.id
            WHERE e.tenant_id=$1 AND e.company_id=$2 AND e.role='stock'
              AND e.material_id IN (SELECT material FROM lines WHERE cost IS NULL)
            UNION ALL
            SELECT material,qty,cost FROM lines WHERE cost IS NOT NULL
         ), balances AS (
            SELECT material, -sum(qty) AS available, greatest(0,-sum(cost)) AS value
            FROM moves GROUP BY material HAVING bool_or(qty<0)
         ), returns AS (
            SELECT *, sum(qty) OVER (PARTITION BY material ORDER BY pos) AS used
            FROM lines JOIN balances USING(material) WHERE cost IS NULL
         ), shares AS (
            SELECT *, CASE WHEN used<=available THEN round(value*used/available,places) END AS cumulative
            FROM returns
         )
         SELECT pos,(cumulative-lag(cumulative,1,0::numeric) OVER (PARTITION BY material ORDER BY pos))::text
         FROM shares",
        &[&tenant,&input.company,&order,&serde_json::Value::Array(lines)],
    ).await?;
    let mut amounts = BTreeMap::new();
    for row in rows {
        let pos: i32 = row.get(0);
        let Some(amount) = row.get::<_, Option<String>>(1) else {
            return Err(crate::ledger_request::invalid("outputs",
                "Reduce the return to the quantity left on this job or record the missing draw first."));
        };
        amounts.insert(pos as usize, amount);
    }
    Ok(amounts)
}
