//! Posts one recorded delivery deduction. The subscriber only records the row;
//! this worker runs afterwards so the ledger lock is not held inside the
//! event transaction.
use super::Inventory;
use crate::Error;
use bilibi_database::Db;
use bilibi_queue::{Execution, Handler, HandlerFuture, HandlerService, Outcome};
use serde_json::Value;
use std::sync::Arc;

pub(crate) fn worker_service(inventory: Arc<Inventory>) -> Arc<HandlerService> {
    Arc::new(HandlerService(Arc::new(DeliveryWorker(inventory))))
}

struct DeliveryWorker(Arc<Inventory>);

impl Handler for DeliveryWorker {
    fn perform<'a>(
        &'a self,
        db: &'a mut Db,
        execution: &'a Execution,
        args: Value,
    ) -> HandlerFuture<'a> {
        Box::pin(async move {
            let Some(id) = args
                .get("deduction_id")
                .and_then(Value::as_i64)
                .filter(|id| *id > 0)
            else {
                return Outcome::Cancel("invalid_deduction");
            };
            let Some(scope) = execution.scope() else {
                return Outcome::Cancel("actor_refused");
            };
            let client = match db.get_mut().await {
                Ok(client) => client,
                Err(_) => return Outcome::Retry("delivery_posting_unavailable"),
            };
            let mut tx = match execution
                .begin(client, "factory.inventory.deliver_finished_goods")
                .await
            {
                Ok(tx) => tx,
                Err(bilibi_database::Error::Unauthorized | bilibi_database::Error::Forbidden) => {
                    return Outcome::Cancel("actor_refused");
                }
                Err(bilibi_database::Error::Conflict) => return Outcome::Cancel("claim_lost"),
                Err(_) => return Outcome::Retry("delivery_posting_unavailable"),
            };
            match self.0.settle_deduction(&mut tx, scope, id).await {
                Ok(_) => match tx.commit().await {
                    Ok(()) => Outcome::Completed,
                    Err(_) => Outcome::Retry("delivery_posting_unavailable"),
                },
                Err(error) => {
                    let _ = tx.rollback().await;
                    worker_outcome(error)
                }
            }
        })
    }
}

fn worker_outcome(error: Error) -> Outcome {
    match error {
        Error::InsufficientStock
        | Error::InsufficientUnidentifiedStock
        | Error::CompanyArchived
        | Error::LocationNotFound
        | Error::PeriodClosed(_)
        | Error::PostingNeedsRecalculation(_)
        | Error::PriorPeriodOpen(_)
        | Error::PriorPeriodNeedsRecalculation(_) => Outcome::Retry("delivery_stock_unavailable"),
        Error::RequestIdConflict => Outcome::Cancel("delivery_request_conflict"),
        Error::Access(bilibi_database::Error::Unauthorized | bilibi_database::Error::Forbidden) => {
            Outcome::Cancel("actor_refused")
        }
        Error::Access(bilibi_database::Error::NotFound)
        | Error::TransactionNotFound
        | Error::CompanyNotFound => Outcome::Cancel("delivery_missing"),
        Error::Access(bilibi_database::Error::Conflict) => {
            Outcome::Retry("delivery_posting_unavailable")
        }
        _ => Outcome::Retry("delivery_posting_unavailable"),
    }
}
