//! Purchase and sales record panels only read Factory's event copies. Group
//! posted and outstanding lines separately: a partial posting is not success.
use crate::{access, contributions, delivery, receiving, Error, Inventory};
use bilibi_tenancy::Scope;
use tokio_postgres::GenericClient;

pub(crate) enum StockRecord {
    Delivery,
    Order,
    Receipt,
    Return,
}

impl StockRecord {
    /// A Supply Chain record, whose stock only Factory roles may see.
    pub(crate) fn purchase(&self) -> bool {
        matches!(self, Self::Receipt | Self::Return)
    }
}

pub(crate) struct StockStatus {
    pub posted: i64,
    pub locations: Option<String>,
    pub waiting: i64,
    pub action: Option<&'static str>,
    pub reversed: bool,
}

impl Inventory {
    pub(crate) async fn stock_status(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        company: i64,
        record: &StockRecord,
        id: i64,
    ) -> Result<StockStatus, Error> {
        let purchase = record.purchase();
        if !purchase
            && bilibi_authz::decide_in_company(
                client,
                scope,
                contributions::DELIVERY_VIEW,
                Some(company),
            )
            .await?
            .allowed
        {
            access::readable_for(client, scope, company, contributions::DELIVERY_VIEW).await?;
        } else {
            access::readable(client, scope, company).await?;
        }
        let source = match record {
            StockRecord::Receipt => "SELECT transaction_id,resolved_location_id AS location_id,
                exception_code AS error,kind='reversal' AS reversed
                FROM factory_inventory_purchase_receipts
                WHERE tenant_id=$1 AND company_id=$2 AND receipt_id=$3 AND kind<>'return' AND status IN ('posted','pending','exception')",
            // A return row carries the return's ID in `receipt_id`.
            StockRecord::Return => "SELECT transaction_id,resolved_location_id AS location_id,
                exception_code AS error,false AS reversed
                FROM factory_inventory_purchase_receipts
                WHERE tenant_id=$1 AND company_id=$2 AND receipt_id=$3 AND kind='return' AND status IN ('posted','pending','exception')",
            StockRecord::Delivery => "SELECT transaction_id,location_id,last_error AS error,false AS reversed
                FROM factory_inventory_delivery_deductions WHERE tenant_id=$1 AND company_id=$2 AND delivery_id=$3",
            StockRecord::Order => "SELECT transaction_id,location_id,last_error AS error,false AS reversed
                FROM factory_inventory_delivery_deductions WHERE tenant_id=$1 AND company_id=$2 AND order_id=$3",
        };
        let row = client.query_one(&format!(
            "SELECT count(s.transaction_id),string_agg(DISTINCT l.code, ', ' ORDER BY l.code) FILTER (WHERE s.transaction_id IS NOT NULL),
                count(*) FILTER (WHERE s.transaction_id IS NULL),min(s.error) FILTER (WHERE s.transaction_id IS NULL),
                coalesce(bool_or(s.reversed),false)
             FROM ({source}) s LEFT JOIN factory_inventory_locations l
             ON l.tenant_id=$1 AND l.company_id=$2 AND l.id=s.location_id"
        ), &[&scope.tenant(), &company, &id]).await?;
        let action = row.get::<_, Option<String>>(3).map(|code| {
            if purchase {
                receiving::receipt_action(&code)
            } else {
                delivery::shortages::next_step(&code)
            }
        });
        Ok(StockStatus {
            posted: row.get(0),
            locations: row.get(1),
            waiting: row.get(2),
            action,
            reversed: row.get(4),
        })
    }
}

/// Only facts safe for the receiving desk. In particular, never carry a
/// worker's free-form error, which may quote a price or a private note.
pub(crate) struct ReceiptIssue {
    pub id: i64,
    pub receipt_number: i64,
    pub line: i32,
    pub description: String,
    pub quantity: String,
    pub unit: String,
    pub code: String,
    pub sku: Option<String>,
    pub matched: bool,
}

impl Inventory {
    pub(crate) async fn receipt_issues(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        company: i64,
        receipt: i64,
    ) -> Result<Vec<ReceiptIssue>, Error> {
        access::readable(client, scope, company).await?;
        let rows = client
            .query(
                "SELECT id,receipt_number,line_number,description,received_quantity::text,
                    unit_code,exception_code,event_item_ref,
                    exception_code='item_unresolved' AND event_item_id IS NULL AND EXISTS (
                        SELECT 1 FROM commerce_inventory_items i
                        JOIN factory_inventory_materials m ON m.tenant_id=i.tenant_id
                            AND m.company_id=i.company_id AND m.item_id=i.id
                        WHERE i.tenant_id=$1 AND i.company_id=$2
                            AND i.sku=upper(btrim(r.event_item_ref)) AND m.retired_at IS NULL
                    )
             FROM factory_inventory_purchase_receipts r
             WHERE tenant_id=$1 AND company_id=$2 AND receipt_id=$3
               AND kind='receipt' AND status='exception' AND received_quantity>0
             ORDER BY line_number",
                &[&scope.tenant(), &company, &receipt],
            )
            .await?;
        Ok(rows
            .into_iter()
            .map(|row| ReceiptIssue {
                id: row.get(0),
                receipt_number: row.get(1),
                line: row.get(2),
                description: row.get(3),
                quantity: row.get(4),
                unit: row.get(5),
                code: row.get(6),
                sku: row.get(7),
                matched: row.get(8),
            })
            .collect())
    }
}
