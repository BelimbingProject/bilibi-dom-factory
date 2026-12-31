//! Queue worker for Supply Chain purchase receipts and reversals.
use super::{resolve, PurchaseReceiptStatus, COLUMNS, TABLE};
use crate::{access, Error, Inventory};
use bilibi_database::{Db, Error as DbError};
use bilibi_queue::{Execution, Handler, HandlerFuture, HandlerService, Outcome};
use serde_json::Value;
use std::sync::Arc;

pub(crate) fn worker_service(inventory: Arc<Inventory>) -> Arc<HandlerService> {
    Arc::new(HandlerService(Arc::new(ReceivingWorker(inventory))))
}

struct ReceivingWorker(Arc<Inventory>);

impl Handler for ReceivingWorker {
    fn perform<'a>(
        &'a self,
        db: &'a mut Db,
        execution: &'a Execution,
        args: Value,
    ) -> HandlerFuture<'a> {
        Box::pin(async move {
            let Some(id) = args
                .get("purchase_receipt_id")
                .and_then(Value::as_i64)
                .filter(|id| *id > 0)
            else {
                return Outcome::Cancel("invalid_purchase_receipt");
            };
            let Some(scope) = execution.scope() else {
                return Outcome::Cancel("actor_refused");
            };
            let client = match db.get_mut().await {
                Ok(client) => client,
                Err(_) => return Outcome::Retry("receiving_posting_unavailable"),
            };
            let mut tx = match execution
                .begin(client, "factory.inventory.process_purchase_receipt")
                .await
            {
                Ok(tx) => tx,
                Err(DbError::Unauthorized | DbError::Forbidden) => {
                    return Outcome::Cancel("actor_refused");
                }
                Err(DbError::Conflict) => return Outcome::Cancel("claim_lost"),
                Err(_) => return Outcome::Retry("receiving_posting_unavailable"),
            };

            let tenant = scope.tenant();
            let company_id: i64 = match tx
                .sql()
                .query_opt(
                    &format!("SELECT company_id FROM {TABLE} WHERE tenant_id=$1 AND id=$2"),
                    &[&tenant, &id],
                )
                .await
            {
                Ok(Some(row)) => row.get(0),
                Ok(None) => {
                    let _ = tx.rollback().await;
                    return Outcome::Cancel("purchase_receipt_missing");
                }
                Err(_) => {
                    let _ = tx.rollback().await;
                    return Outcome::Retry("receiving_posting_unavailable");
                }
            };

            if let Err(error) = access::writable(tx.sql(), scope, company_id).await {
                let _ = tx.rollback().await;
                return worker_outcome(error);
            }

            let row = match tx
                .sql()
                .query_opt(
                    &format!(
                        "SELECT {COLUMNS} FROM {TABLE} WHERE tenant_id=$1 AND company_id=$2 AND id=$3 FOR UPDATE"
                    ),
                    &[&tenant, &company_id, &id],
                )
                .await
            {
                Ok(Some(row)) => match super::read_row(&row) {
                    Ok(parsed) => parsed,
                    Err(_) => {
                        let _ = tx.rollback().await;
                        return Outcome::Cancel("invalid_purchase_receipt");
                    }
                },
                Ok(None) => {
                    let _ = tx.rollback().await;
                    return Outcome::Cancel("purchase_receipt_missing");
                }
                Err(_) => {
                    let _ = tx.rollback().await;
                    return Outcome::Retry("receiving_posting_unavailable");
                }
            };

            if matches!(
                row.status,
                PurchaseReceiptStatus::Posted
                    | PurchaseReceiptStatus::Acknowledged
                    | PurchaseReceiptStatus::Cancelled
            ) {
                let _ = tx.rollback().await;
                return Outcome::Completed;
            }

            match resolve::settle_in_worker(&mut tx, &self.0, scope, &row).await {
                resolve::WorkerOutcome::Settled => match tx.commit().await {
                    Ok(()) => {
                        // Wake the receipt and Stock only after the new outcome is visible.
                        let _ = self
                            .0
                            .receipt_updates
                            .send(bilibi_ui::page::Change { tenant, user: None });
                        Outcome::Completed
                    }
                    Err(_) => Outcome::Retry("receiving_posting_unavailable"),
                },
                resolve::WorkerOutcome::Retry(reason) => {
                    let _ = tx.rollback().await;
                    Outcome::Retry(reason)
                }
                resolve::WorkerOutcome::Error(error) => {
                    let _ = tx.rollback().await;
                    worker_outcome(error)
                }
            }
        })
    }
}

fn worker_outcome(error: Error) -> Outcome {
    match error {
        Error::CompanyArchived => Outcome::Retry("company_archived"),
        Error::Access(DbError::Unauthorized | DbError::Forbidden) => {
            Outcome::Cancel("actor_refused")
        }
        Error::Access(DbError::NotFound) | Error::CompanyNotFound => {
            Outcome::Cancel("purchase_receipt_missing")
        }
        Error::Access(DbError::Conflict) => Outcome::Retry("receiving_posting_unavailable"),
        _ => Outcome::Retry("receiving_posting_unavailable"),
    }
}
