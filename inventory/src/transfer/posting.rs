//! Queue worker for Supply Chain warehouse transfer order events.
use super::{resolve, WarehouseTransferKind, WarehouseTransferStatus, COLUMNS, TABLE};
use crate::{access, Error, Inventory};
use bilibi_database::{Db, Error as DbError};
use bilibi_queue::{Execution, Handler, HandlerFuture, HandlerService, Outcome};
use serde_json::Value;
use std::sync::Arc;

pub(crate) fn worker_service(inventory: Arc<Inventory>) -> Arc<HandlerService> {
    Arc::new(HandlerService(Arc::new(TransferWorker(inventory))))
}

struct TransferWorker(Arc<Inventory>);

impl Handler for TransferWorker {
    fn perform<'a>(
        &'a self,
        db: &'a mut Db,
        execution: &'a Execution,
        args: Value,
    ) -> HandlerFuture<'a> {
        Box::pin(async move {
            let Some(id) = args
                .get("warehouse_transfer_id")
                .and_then(Value::as_i64)
                .filter(|id| *id > 0)
            else {
                return Outcome::Cancel("invalid_warehouse_transfer");
            };
            let Some(scope) = execution.scope() else {
                return Outcome::Cancel("actor_refused");
            };
            let client = match db.get_mut().await {
                Ok(client) => client,
                Err(_) => return Outcome::Retry("transfer_posting_unavailable"),
            };
            let mut tx = match execution
                .begin(client, "factory.inventory.process_warehouse_transfer")
                .await
            {
                Ok(tx) => tx,
                Err(DbError::Unauthorized | DbError::Forbidden) => {
                    return Outcome::Cancel("actor_refused");
                }
                Err(DbError::Conflict) => return Outcome::Cancel("claim_lost"),
                Err(_) => return Outcome::Retry("transfer_posting_unavailable"),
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
                    return Outcome::Cancel("warehouse_transfer_missing");
                }
                Err(_) => {
                    let _ = tx.rollback().await;
                    return Outcome::Retry("transfer_posting_unavailable");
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
                        return Outcome::Cancel("invalid_warehouse_transfer");
                    }
                },
                Ok(None) => {
                    let _ = tx.rollback().await;
                    return Outcome::Cancel("warehouse_transfer_missing");
                }
                Err(_) => {
                    let _ = tx.rollback().await;
                    return Outcome::Retry("transfer_posting_unavailable");
                }
            };

            if matches!(
                row.status,
                WarehouseTransferStatus::Posted | WarehouseTransferStatus::Acknowledged
            ) {
                let _ = tx.rollback().await;
                return Outcome::Completed;
            }

            if row.kind == WarehouseTransferKind::Receipt {
                if let Some(sline_id) = row.shipment_line_id {
                    let waiting = tx
                        .sql()
                        .query_opt(
                            &format!(
                                "SELECT 1 FROM {TABLE} \
                                 WHERE tenant_id=$1 AND company_id=$2 AND shipment_line_id=$3 \
                                   AND kind IN ('shipment','receipt') AND status='pending' AND id < $4 \
                                 LIMIT 1"
                            ),
                            &[&tenant, &company_id, &sline_id, &row.id],
                        )
                        .await;
                    match waiting {
                        Ok(Some(_)) => {
                            let _ = tx.rollback().await;
                            return Outcome::Retry("waiting_for_shipment");
                        }
                        Ok(None) => {}
                        Err(_) => {
                            let _ = tx.rollback().await;
                            return Outcome::Retry("transfer_posting_unavailable");
                        }
                    }
                }
            } else if row.kind == WarehouseTransferKind::Close && row.quantity.is_some() {
                let waiting = tx
                    .sql()
                    .query_opt(
                        &format!(
                            "SELECT 1 FROM {TABLE} \
                             WHERE tenant_id=$1 AND company_id=$2 AND transfer_order_id=$3 \
                               AND kind IN ('shipment','receipt') AND status='pending' \
                             LIMIT 1"
                        ),
                        &[&tenant, &company_id, &row.transfer_order_id],
                    )
                    .await;
                match waiting {
                    Ok(Some(_)) => {
                        let _ = tx.rollback().await;
                        return Outcome::Retry("waiting_for_transfer_events");
                    }
                    Ok(None) => {}
                    Err(_) => {
                        let _ = tx.rollback().await;
                        return Outcome::Retry("transfer_posting_unavailable");
                    }
                }
            }

            match resolve::settle_in_worker(&mut tx, &self.0, scope, &row).await {
                resolve::WorkerOutcome::Settled => match tx.commit().await {
                    Ok(()) => Outcome::Completed,
                    Err(_) => Outcome::Retry("transfer_posting_unavailable"),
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
            Outcome::Cancel("warehouse_transfer_missing")
        }
        Error::Access(DbError::Conflict) => Outcome::Retry("transfer_posting_unavailable"),
        _ => Outcome::Retry("transfer_posting_unavailable"),
    }
}
