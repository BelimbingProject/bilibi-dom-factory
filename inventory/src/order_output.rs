//! Recorded production across every run, in the traveller's unit.
use crate::{access, Error, Inventory, PostingAuthority};
use bilibi_database::Db;
use bilibi_tenancy::Scope;

impl Inventory {
    /// Recorded and outstanding quantities for an order target. Prefer the
    /// product's finished yield so intermediate outputs don't count as product.
    pub async fn order_output(
        &self,
        db: &Db,
        scope: &Scope,
        company: i64,
        order: (&str, Option<i64>),
        target: (&str, &str),
        authority: &'static PostingAuthority,
    ) -> Result<(String, String), Error> {
        if !self.posting_authority_registered(authority) {
            return Err(Error::UnregisteredPostingAuthority);
        }
        crate::connection!(db, client);
        access::readable(client, scope, company).await?;
        let row = client.query_one(
            "WITH finished AS (
                SELECT item_id FROM factory_inventory_finished_yields
                WHERE tenant_id=$1 AND company_id=$2 AND product_id=$5
             ), made AS (
                SELECT COALESCE(sum(e.native_quantity),0) AS qty
                FROM factory_inventory_transactions t
                JOIN factory_inventory_transaction_entries e
                  ON (e.tenant_id,e.company_id,e.transaction_id)=(t.tenant_id,t.company_id,t.id)
                JOIN factory_inventory_materials m
                  ON (m.tenant_id,m.company_id,m.id)=(e.tenant_id,e.company_id,e.material_id)
                JOIN factory_inventory_units u
                  ON (u.tenant_id,u.company_id,u.id)=(e.tenant_id,e.company_id,e.native_unit_id)
                WHERE t.tenant_id=$1 AND t.company_id=$2 AND t.posting_authority=$3
                  AND t.order_or_batch_ref=$4 AND t.operation_execution_ref IS NOT NULL
                  AND t.kind IN ('output','transform') AND e.role='stock' AND e.native_quantity>0
                  AND u.code=$6 AND COALESCE(e.output_role,'') NOT IN ('trim','waste')
                  AND (NOT EXISTS (SELECT FROM finished) OR m.item_id IN (SELECT item_id FROM finished))
             )
             SELECT trim_scale(qty)::text, trim_scale(greatest($7::text::numeric-qty,0))::text FROM made",
            &[&scope.tenant(), &company, &authority.module(), &order.0, &order.1, &target.1, &target.0],
        ).await?;
        Ok((row.get(0), row.get(1)))
    }
}
