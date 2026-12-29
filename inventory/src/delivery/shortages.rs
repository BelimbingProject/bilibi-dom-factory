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
    pub(crate) async fn issue_location_code(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        company: i64,
    ) -> Result<Option<String>, Error> {
        access::readable(client, scope, company).await?;
        settings::read_location_setting(
            client,
            &self.settings,
            scope,
            company,
            contributions::DELIVERY_LOCATION_KEY,
        )
        .await
    }

    pub(crate) async fn delivery_shortages(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        company: i64,
        limit: i64,
        offset: i64,
    ) -> Result<(Vec<Shortage>, i64), Error> {
        access::readable(client, scope, company).await?;
        let filter = "d.tenant_id=$1 AND d.company_id=$2 AND d.transaction_id IS NULL";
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
                let last_error = row
                    .get::<_, Option<String>>("last_error")
                    .unwrap_or_default();
                let action = if location.is_none() && last_error != "delivery_date_missing" {
                    "Choose an issue location."
                } else {
                    next_step(&last_error)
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

pub(crate) fn next_step(code: &str) -> &'static str {
    match code {
        "delivery_location" | "location_not_found" => "Check the issue location.",
        "unit" | "unit_retired" | "conversion_not_found" => {
            "Check the delivery unit against the material unit."
        }
        "identity_not_found" => "Check the lot or serial number against the receipt.",
        "insufficient_identity_stock" => "Check the lot or serial balance at delivery.",
        "insufficient_unidentified_stock" => "Check which serial numbers belong on the delivery.",
        "insufficient_stock" => "Post the missing goods receipt to clear this shortage.",
        "material_retired" => "Check the retired material.",
        "period_closed" | "recalculation_required" => "Ask Finance to check the stock period.",
        "delivery_date_missing" => "Enter the original delivery date.",
        "request_id_conflict" => "Check for a duplicate delivery.",
        _ => "Check the delivery and retry.",
    }
}
