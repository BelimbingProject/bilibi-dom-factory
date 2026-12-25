//! The same stock item backs a delivery and a received sales return.
use crate::{contributions::DELIVERY_PRINCIPAL, Error, Inventory};
use bilibi_authz::{SystemAuthentication, SystemScope};
use tokio_postgres::Transaction;

pub(crate) struct SalesMaterial {
    pub(crate) item_id: i64,
    pub(crate) retired: bool,
}

impl Inventory {
    pub(crate) async fn sales_material(
        &self,
        sql: &Transaction<'_>,
        event_scope: &SystemScope,
        company: i64,
        product_id: i64,
        product_code: Option<&str>,
    ) -> Result<Option<SalesMaterial>, Error> {
        let tenant = event_scope.tenant();
        let code = product_code.map(str::trim).filter(|s| !s.is_empty());
        let sku = code.map(str::to_uppercase);

        // Choose the item before checking its material. A missing or retired
        // material on an explicit yield must never redirect a sale to a SKU.
        let Some(row) = sql
            .query_opt(
                "WITH defined AS (
                   SELECT item_id FROM factory_inventory_finished_yields
                   WHERE tenant_id=$1 AND company_id=$2 AND product_id=$3
                 )
                 SELECT m.item_id, m.retired_at IS NOT NULL AS retired,
                        NOT EXISTS (SELECT FROM defined) AS by_sku
                 FROM factory_inventory_materials m
                 WHERE m.tenant_id=$1 AND m.company_id=$2 AND m.item_id=COALESCE(
                   (SELECT item_id FROM defined),
                   (SELECT i.id FROM commerce_inventory_items i
                    WHERE i.tenant_id=$1 AND i.company_id=$2 AND i.sku=$4
                      AND NOT EXISTS (
                        SELECT FROM factory_inventory_finished_yields y
                        WHERE y.tenant_id=i.tenant_id AND y.company_id=i.company_id AND y.item_id=i.id
                      ))
                 )",
                &[&tenant, &company, &product_id, &sku],
            )
            .await?
        else {
            return Ok(None);
        };

        if row.get::<_, bool>("by_sku") {
            // Commerce sends the stable product code but no goods/service
            // kind. Check both through Core with Inventory's own read grant.
            let system = SystemScope::rehydrate(sql, tenant, Some(DELIVERY_PRINCIPAL)).await?;
            let scope = self.authentication.for_system(sql, &system).await?;
            match self.products.get(sql, &scope, product_id).await {
                Ok(product) if product.kind == "goods" && Some(product.code.as_str()) == code => {}
                Ok(_) | Err(bilibi_database::Error::NotFound) => return Ok(None),
                Err(error) => return Err(error.into()),
            }
        }

        Ok(Some(SalesMaterial {
            item_id: row.get("item_id"),
            retired: row.get("retired"),
        }))
    }
}
