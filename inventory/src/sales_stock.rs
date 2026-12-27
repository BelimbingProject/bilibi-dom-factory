//! The same stock item backs a delivery, a received sales return and the cost
//! of a sales line.
use crate::{contributions::DELIVERY_PRINCIPAL, Error, Inventory};
use bilibi_authz::{SystemAuthentication, SystemScope};
use bilibi_product::Product;
use tokio_postgres::{GenericClient, Transaction};

pub(crate) struct SalesMaterial {
    pub(crate) id: i64,
    pub(crate) item_id: i64,
    pub(crate) retired: bool,
}

/// The item of the product's own definition or, without one, of `sku`, and
/// whether the SKU chose it. The item is chosen before its material is
/// checked: a missing or retired material on an explicit yield must never
/// redirect a sale to a SKU.
async fn stock_item(
    client: &(impl GenericClient + Sync),
    tenant: i64,
    company: i64,
    product_id: i64,
    sku: Option<&str>,
) -> Result<Option<(SalesMaterial, bool)>, Error> {
    Ok(client
        .query_opt(
            "WITH defined AS (
               SELECT item_id FROM factory_inventory_finished_yields
               WHERE tenant_id=$1 AND company_id=$2 AND product_id=$3
             )
             SELECT m.id, m.item_id, m.retired_at IS NOT NULL AS retired,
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
        .map(|row| {
            (
                SalesMaterial {
                    id: row.get("id"),
                    item_id: row.get("item_id"),
                    retired: row.get("retired"),
                },
                row.get("by_sku"),
            )
        }))
}

impl Inventory {
    /// The product when Core says it is goods, read with Inventory's own
    /// grant: a sale names no goods/service kind.
    async fn sold_goods(
        &self,
        client: &(impl GenericClient + Sync),
        tenant: i64,
        product_id: i64,
    ) -> Result<Option<Product>, Error> {
        let system = SystemScope::rehydrate(client, tenant, Some(DELIVERY_PRINCIPAL)).await?;
        let scope = self.authentication.for_system(client, &system).await?;
        match self.products.get(client, &scope, product_id).await {
            Ok(product) if product.kind == "goods" => Ok(Some(product)),
            Ok(_) | Err(bilibi_database::Error::NotFound) => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    /// The stock item behind a line that carries its product's code, which
    /// Core must confirm before a SKU match counts.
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
        let Some((material, by_sku)) =
            stock_item(sql, tenant, company, product_id, sku.as_deref()).await?
        else {
            return Ok(None);
        };
        if by_sku {
            let product = self.sold_goods(sql, tenant, product_id).await?;
            if product.map(|product| product.code).as_deref() != code {
                return Ok(None);
            }
        }
        Ok(Some(material))
    }

    /// The stock item [`Self::sales_material`] finds, for a caller that knows
    /// only the product ID.
    pub(crate) async fn product_material(
        &self,
        client: &(impl GenericClient + Sync),
        tenant: i64,
        company: i64,
        product_id: i64,
    ) -> Result<Option<SalesMaterial>, Error> {
        if let Some((material, _)) = stock_item(client, tenant, company, product_id, None).await? {
            return Ok(Some(material));
        }
        let Some(product) = self.sold_goods(client, tenant, product_id).await? else {
            return Ok(None);
        };
        let sku = product.code.trim().to_uppercase();
        Ok(stock_item(client, tenant, company, product_id, Some(&sku))
            .await?
            .map(|(material, _)| material))
    }
}
