//! Price a custom job's unpriced returns after planning its actual draws.
//! Supplied prices take precedence. Never use another material's draw.
//! The replay applies the same rule to revised draw costs in
//! `factory_inventory_return_amounts` (migration 021); change both together.
use super::{BTreeMap, Error, PlannedCost, PostingCostInput};
use crate::ledger_request::TransactionKind;
use bilibi_database::MutationTransaction;
use serde_json::json;

fn exceeds_draws() -> Error {
    crate::ledger_request::invalid(
        "outputs",
        "Reduce the return to the quantity left on this job or record the missing draw first.",
    )
}

fn missing_draw() -> Error {
    crate::ledger_request::invalid(
        "outputs",
        "Record a draw of this material on this job first or enter the output's cost.",
    )
}

/// The share of a return that comes from the job's draws. A custom job's
/// output-only return without a supplied cost is refused when the job never
/// drew its material, instead of booking at zero.
pub(super) fn returned_amount(
    kind: TransactionKind,
    custom_job: bool,
    has_supplied_cost: bool,
    returns: &BTreeMap<usize, String>,
    position: usize,
) -> Result<Option<&str>, Error> {
    if let Some(amount) = returns.get(&position) {
        return Ok(Some(amount));
    }
    if kind == TransactionKind::Output && custom_job && !has_supplied_cost {
        return Err(missing_draw());
    }
    Ok(None)
}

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
            return Err(exceeds_draws());
        };
        amounts.insert(pos as usize, amount);
    }
    Ok(amounts)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unpriced_custom_job_output_needs_a_draw_or_a_cost() {
        let no_returns = BTreeMap::new();
        let error = returned_amount(TransactionKind::Output, true, false, &no_returns, 1)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains(
                "Record a draw of this material on this job first or enter the output's cost."
            ),
            "{error}"
        );
        assert!(
            returned_amount(TransactionKind::Output, true, true, &no_returns, 1)
                .unwrap()
                .is_none()
        );
        assert!(
            returned_amount(TransactionKind::Output, false, false, &no_returns, 1)
                .unwrap()
                .is_none()
        );
        assert!(
            returned_amount(TransactionKind::Receipt, true, false, &no_returns, 1)
                .unwrap()
                .is_none()
        );
        let returns = BTreeMap::from([(1usize, "10.00".to_owned())]);
        assert_eq!(
            returned_amount(TransactionKind::Output, true, false, &returns, 1).unwrap(),
            Some("10.00")
        );
    }
}
