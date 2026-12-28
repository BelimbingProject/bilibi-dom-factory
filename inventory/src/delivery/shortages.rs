//! One live read for Stock and agents. A recorded quantity is the delivery
//! line total, never the shortfall or a suggested receipt quantity.
use super::{lots, DeliveryLot, Inventory};
use crate::{access, contributions, settings, Error};
use bilibi_tenancy::Scope;
use tokio_postgres::GenericClient;

#[derive(serde::Serialize)]
pub(crate) struct Shortage {
    pub deduction_id: i64,
    pub delivery_id: i64,
    pub delivery_number: Option<String>,
    pub line_number: i32,
    pub item_id: i64,
    pub sku: String,
    pub quantity: String,
    pub unit_code: String,
    pub location_code: Option<String>,
    pub lots: Vec<DeliveryLot>,
    pub last_error: String,
    pub action: &'static str,
}

impl Inventory {
    pub(crate) async fn delivery_shortages(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        company: i64,
        limit: i64,
        offset: i64,
    ) -> Result<(Vec<Shortage>, i64), Error> {
        access::readable(client, scope, company).await?;
        let filter = "d.tenant_id=$1 AND d.company_id=$2 AND d.transaction_id IS NULL
            AND d.last_error IN ('insufficient_stock','insufficient_identity_stock',
                                 'insufficient_unidentified_stock','identity_not_found','delivery_date_missing')";
        let total = client
            .query_one(
                &format!(
                    "SELECT count(*) FROM factory_inventory_delivery_deductions d WHERE {filter}"
                ),
                &[&scope.tenant(), &company],
            )
            .await?
            .get(0);
        if total == 0 || limit == 0 {
            return Ok((vec![], total));
        }
        let location = settings::read_location_setting(
            client,
            &self.settings,
            scope,
            company,
            contributions::DELIVERY_LOCATION_KEY,
        )
        .await?;
        let rows = client
            .query(
                &format!(
                    "SELECT d.id, d.delivery_id,d.delivery_number,d.line_number,d.item_id,i.sku,
                        trim_scale(d.quantity)::text AS quantity,d.unit_code,d.lots,d.last_error
                      FROM factory_inventory_delivery_deductions d
                      JOIN commerce_inventory_items i ON i.tenant_id=d.tenant_id
                        AND i.company_id=d.company_id AND i.id=d.item_id
                      WHERE {filter} ORDER BY d.id LIMIT $3 OFFSET $4"
                ),
                &[&scope.tenant(), &company, &limit, &offset],
            )
            .await?;
        let shortages = rows
            .iter()
            .map(|row| {
                let last_error: String = row.get("last_error");
                let action = match last_error.as_str() {
                    "delivery_date_missing" => "Enter the original delivery date.",
                    _ if location.is_none() => "Set the finished goods issue location in Settings.",
                    "identity_not_found" => {
                        "Check the missing lot or serial number against the receipt."
                    }
                    "insufficient_identity_stock" => {
                        "Check the receipt for this lot or serial number."
                    }
                    "insufficient_unidentified_stock" => {
                        "Check which serial numbers belong on the delivery."
                    }
                    _ => "Post the missing goods receipt to clear this shortage.",
                };
                Shortage {
                    deduction_id: row.get("id"),
                    delivery_id: row.get("delivery_id"),
                    delivery_number: row.get("delivery_number"),
                    line_number: row.get("line_number"),
                    item_id: row.get("item_id"),
                    sku: row.get("sku"),
                    quantity: row.get("quantity"),
                    unit_code: row.get("unit_code"),
                    location_code: location.clone(),
                    lots: lots::from_json(row.get("lots")),
                    last_error,
                    action,
                }
            })
            .collect();
        Ok((shortages, total))
    }
}
