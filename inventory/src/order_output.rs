//! Recorded production across every run, in the traveller's unit.
use crate::{access, Error, Inventory, PostingAuthority};
use bilibi_database::Db;
use bilibi_tenancy::Scope;
use serde_json::{json, Value};

/// Root wastage consumption linked to one production run transaction, with the
/// optional run stock entry it adjusts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OrderOutputWastage {
    pub execution_transaction_id: i64,
    pub wastage_transaction_id: i64,
    pub source_entry_id: Option<i64>,
}

const ORDER_OUTPUT_SQL: &str = "
WITH RECURSIVE finished AS (
  SELECT item_id
  FROM factory_inventory_finished_yields
  WHERE tenant_id=$1 AND company_id=$2 AND product_id=$5
),
runs AS (
  SELECT id
  FROM factory_inventory_transactions
  WHERE tenant_id=$1 AND company_id=$2 AND posting_authority=$3
    AND order_or_batch_ref=$4 AND operation_execution_ref IS NOT NULL
    AND kind IN ('output','transform')
),
original AS (
  SELECT e.id, e.transaction_id AS run_id, e.material_id, e.location_id, e.identity_id,
         e.native_unit_id, e.native_quantity,
         CASE WHEN e.native_quantity < 0 THEN 'input'
              WHEN e.output_role = 'trim' THEN 'trim'
              WHEN e.output_role = 'waste' THEN 'waste'
              ELSE 'product' END AS own_side
  FROM runs r
  JOIN factory_inventory_transaction_entries e
    ON (e.tenant_id, e.company_id, e.transaction_id) = ($1, $2, r.id)
  WHERE e.role = 'stock'
),
run_corrections(run_id, tx_id) AS (
  SELECT r.id, t.id
  FROM runs r
  JOIN factory_inventory_transactions t
    ON t.tenant_id=$1 AND t.company_id=$2 AND t.kind='correction' AND t.corrects_transaction_id=r.id
  UNION
  SELECT c.run_id, t.id
  FROM run_corrections c
  JOIN factory_inventory_transactions t
    ON t.tenant_id=$1 AND t.company_id=$2 AND t.kind='correction' AND t.corrects_transaction_id=c.tx_id
),
wastage_roots(run_id, tx_id, source_entry_id) AS (
  SELECT DISTINCT ON (t.id) r.id, t.id, wl.source_entry_id
  FROM jsonb_to_recordset($8::jsonb) wl(run_tx_id bigint, wastage_tx_id bigint, source_entry_id bigint)
  JOIN runs r ON r.id = wl.run_tx_id
  JOIN factory_inventory_transactions t
    ON t.tenant_id=$1 AND t.company_id=$2 AND t.id=wl.wastage_tx_id
   AND t.kind='consumption' AND t.posting_authority=$3 AND t.order_or_batch_ref=$4
  ORDER BY t.id, wl.source_entry_id NULLS LAST
),
wastage_txs(run_id, tx_id, source_entry_id) AS (
  SELECT run_id, tx_id, source_entry_id FROM wastage_roots
  UNION
  SELECT w.run_id, t.id, w.source_entry_id
  FROM wastage_txs w
  JOIN factory_inventory_transactions t
    ON t.tenant_id=$1 AND t.company_id=$2 AND t.kind='correction' AND t.corrects_transaction_id=w.tx_id
),
adjustments AS (
  SELECT rc.run_id, e.material_id, e.location_id, e.identity_id,
         e.native_unit_id, e.native_quantity, NULL::bigint AS source_entry_id
  FROM run_corrections rc
  JOIN factory_inventory_transaction_entries e
    ON (e.tenant_id, e.company_id, e.transaction_id) = ($1, $2, rc.tx_id)
  WHERE e.role = 'stock'
  UNION ALL
  SELECT wt.run_id, e.material_id, e.location_id, e.identity_id,
         e.native_unit_id, e.native_quantity, wt.source_entry_id
  FROM wastage_txs wt
  JOIN factory_inventory_transaction_entries e
    ON (e.tenant_id, e.company_id, e.transaction_id) = ($1, $2, wt.tx_id)
  WHERE e.role = 'stock'
),
sided AS (
  SELECT o.material_id, o.native_unit_id, o.native_quantity, o.own_side AS side
  FROM original o
  UNION ALL
  SELECT a.material_id, a.native_unit_id, a.native_quantity,
         COALESCE(
           (SELECT o.own_side
            FROM original o
            WHERE o.run_id = a.run_id
              AND o.material_id = a.material_id
              AND o.identity_id IS NOT DISTINCT FROM a.identity_id
              AND (a.source_entry_id IS NULL OR o.id = a.source_entry_id)
            ORDER BY (o.location_id = a.location_id) DESC, o.id
            LIMIT 1),
           CASE WHEN a.native_quantity < 0 THEN 'input' ELSE 'product' END
         ) AS side
  FROM adjustments a
),
made AS (
  SELECT COALESCE(sum(s.native_quantity), 0) AS qty
  FROM sided s
  JOIN factory_inventory_materials m
    ON (m.tenant_id, m.company_id, m.id) = ($1, $2, s.material_id)
  JOIN factory_inventory_units u
    ON (u.tenant_id, u.company_id, u.id) = ($1, $2, s.native_unit_id)
  WHERE s.side = 'product'
    AND u.code = $6
    AND (NOT EXISTS (SELECT FROM finished) OR m.item_id IN (SELECT item_id FROM finished))
)
SELECT trim_scale(qty)::text, trim_scale(greatest($7::text::numeric - qty, 0))::text FROM made
";

impl Inventory {
    /// Recorded and outstanding quantities for an order target, net of signed
    /// correction chains and output-side wastage. Prefer the product's finished
    /// yield so intermediate outputs don't count as product.
    #[expect(
        clippy::too_many_arguments,
        reason = "order progress takes tenant context, order target, wastage links, and posting authority"
    )]
    pub async fn order_output(
        &self,
        db: &Db,
        scope: &Scope,
        company: i64,
        order: (&str, Option<i64>),
        target: (&str, &str),
        wastage: &[OrderOutputWastage],
        authority: &'static PostingAuthority,
    ) -> Result<(String, String), Error> {
        if !self.posting_authority_registered(authority) {
            return Err(Error::UnregisteredPostingAuthority);
        }
        crate::connection!(db, client);
        access::readable(client, scope, company).await?;
        let wastage = Value::Array(
            wastage
                .iter()
                .map(|w| {
                    json!({
                        "run_tx_id": w.execution_transaction_id,
                        "wastage_tx_id": w.wastage_transaction_id,
                        "source_entry_id": w.source_entry_id,
                    })
                })
                .collect(),
        );
        let row = client
            .query_one(
                ORDER_OUTPUT_SQL,
                &[
                    &scope.tenant(),
                    &company,
                    &authority.module(),
                    &order.0,
                    &order.1,
                    &target.1,
                    &target.0,
                    &wastage,
                ],
            )
            .await?;
        Ok((row.get(0), row.get(1)))
    }
}
