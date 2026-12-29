//! A retry requests the original automatic posting, without letting the
//! requester supply a price, quantity, lot or different destination.
use crate::{access, contributions, delivery, receiving, settings, Error, Inventory};
use bilibi_authz::SystemScope;
use bilibi_database::MutationTransaction;
use bilibi_tenancy::Scope;
use serde_json::json;

impl Inventory {
    pub(crate) async fn save_stock_location(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        company: i64,
        key: &str,
        code: Option<&str>,
    ) -> Result<Option<String>, Error> {
        let saved =
            settings::configure_location_setting_on(tx, &self.settings, scope, company, key, code)
                .await?;
        if saved.is_some() {
            self.retry_held(
                tx,
                scope,
                company,
                key == contributions::DELIVERY_LOCATION_KEY,
                key == contributions::RECEIVING_LOCATION_KEY,
            )
            .await?;
        }
        Ok(saved)
    }

    pub(crate) async fn retry_held(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        company: i64,
        deliveries: bool,
        receipts: bool,
    ) -> Result<(), Error> {
        access::writable(tx.sql(), scope, company).await?;
        let rows = tx
            .sql()
            .query(
                "SELECT true AS delivery,id FROM factory_inventory_delivery_deductions
             WHERE tenant_id=$1 AND company_id=$2 AND $3 AND transaction_id IS NULL
             UNION ALL
             SELECT false,id FROM factory_inventory_purchase_receipts
             WHERE tenant_id=$1 AND company_id=$2 AND $4 AND status='exception'
               AND exception_code='location_unresolved'
             ORDER BY delivery,id",
                &[&scope.tenant(), &company, &deliveries, &receipts],
            )
            .await?;
        if rows.is_empty() {
            return Ok(());
        }
        let system = SystemScope::rehydrate(
            tx.sql(),
            scope.tenant(),
            Some(contributions::DELIVERY_PRINCIPAL),
        )
        .await?;
        for row in rows {
            self.queue_retry(tx, &system, row.get(0), row.get(1))
                .await?;
        }
        Ok(())
    }

    pub(crate) async fn retry_stock_line(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        company: i64,
        delivery: bool,
        id: i64,
    ) -> Result<(), Error> {
        access::stock_writable(tx.sql(), scope, company).await?;
        let sql = if delivery {
            "SELECT id FROM factory_inventory_delivery_deductions
             WHERE tenant_id=$1 AND company_id=$2 AND id=$3 AND transaction_id IS NULL FOR UPDATE"
        } else {
            "SELECT id FROM factory_inventory_purchase_receipts
             WHERE tenant_id=$1 AND company_id=$2 AND id=$3 AND kind='receipt' AND status='exception' FOR UPDATE"
        };
        if tx
            .sql()
            .query_opt(sql, &[&scope.tenant(), &company, &id])
            .await?
            .is_none()
        {
            return Err(crate::ledger_request::invalid(
                "id",
                "Refresh Stock to see the latest movements.",
            ));
        }
        let system = SystemScope::rehydrate(
            tx.sql(),
            scope.tenant(),
            Some(contributions::DELIVERY_PRINCIPAL),
        )
        .await?;
        self.queue_retry(tx, &system, delivery, id).await
    }

    pub(crate) async fn queue_retry(
        &self,
        tx: &mut MutationTransaction<'_>,
        system: &SystemScope,
        delivery: bool,
        id: i64,
    ) -> Result<(), Error> {
        let (worker, args) = if delivery {
            (delivery::WORKER_ID, json!({"deduction_id":id,"once":true}))
        } else {
            (receiving::WORKER_ID, json!({"purchase_receipt_id":id}))
        };
        self.events
            .queue
            .enqueue_system_within(tx, system, worker, args)
            .await?;
        Ok(())
    }
}
