//! Posts one recorded delivery deduction. The subscriber only records the row;
//! this worker runs afterwards so the ledger lock is not held inside the
//! event transaction.
use super::{Inventory, DEDUCTION};
use crate::Error;
use bilibi_database::{Change, Db};
use bilibi_queue::{Execution, Handler, HandlerFuture, HandlerService, Outcome};
use serde_json::{json, Value};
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
            match self.0.settle_deduction(&mut tx, scope, id, false).await {
                Ok(_) => match tx.commit().await {
                    Ok(()) => Outcome::Completed,
                    Err(_) => Outcome::Retry("delivery_posting_unavailable"),
                },
                Err(error) => {
                    let _ = tx.rollback().await;
                    if !matches!(
                        error,
                        Error::Access(
                            bilibi_database::Error::Unauthorized
                                | bilibi_database::Error::Forbidden
                        )
                    ) {
                        record_worker_error(db, execution, scope.tenant(), id, &error).await;
                    }
                    worker_outcome(error)
                }
            }
        })
    }
}

async fn record_worker_error(
    db: &mut Db,
    execution: &Execution,
    tenant: i64,
    deduction_id: i64,
    error: &Error,
) {
    let code = deduction_error_code(error);
    let message: String = error.to_string().chars().take(500).collect();
    let (prev_error, prev_message) = match db.get().await {
        Ok(client) => {
            match client
                .query_opt(
                    "SELECT last_error, error_message, transaction_id FROM factory_inventory_delivery_deductions WHERE tenant_id=$1 AND id=$2",
                    &[&tenant, &deduction_id],
                )
                .await
            {
                Ok(Some(row)) if row.get::<_, Option<i64>>("transaction_id").is_none() => {
                    let prev_err: Option<String> = row.get("last_error");
                    let prev_msg: Option<String> = row.get("error_message");
                    if prev_err.as_deref() == Some(code)
                        && prev_msg.as_deref() == Some(message.as_str())
                    {
                        return;
                    }
                    (prev_err, prev_msg)
                }
                _ => return,
            }
        }
        Err(_) => return,
    };
    let Ok(client) = db.get_mut().await else {
        return;
    };
    let Ok(mut tx) = execution
        .begin(client, "factory.inventory.record_delivery_error")
        .await
    else {
        return;
    };
    let code_owned = code.to_owned();
    let result = tx
        .mutate(move |sql| {
            Box::pin(async move {
                let rows = sql
                    .execute(
                        "UPDATE factory_inventory_delivery_deductions \
                         SET last_error=$3,error_message=$4,updated_at=now() \
                         WHERE tenant_id=$1 AND id=$2 AND transaction_id IS NULL \
                           AND (last_error IS DISTINCT FROM $3 OR error_message IS DISTINCT FROM $4)",
                        &[&tenant, &deduction_id, &code_owned, &message],
                    )
                    .await?;
                if rows != 1 {
                    return Err(bilibi_database::Error::Conflict);
                }
                Ok((
                    (),
                    vec![Change {
                        kind: DEDUCTION.into(),
                        id: deduction_id,
                        old: json!({
                            "last_error": prev_error,
                            "error_message": prev_message,
                        }),
                        new: json!({
                            "last_error": code_owned,
                            "error_message": message,
                        }),
                    }],
                ))
            })
        })
        .await;
    match result {
        Ok(()) => {
            let _ = tx.commit().await;
        }
        Err(_) => {
            let _ = tx.rollback().await;
        }
    }
}

fn deduction_error_code(error: &Error) -> &'static str {
    match error {
        Error::InsufficientStock => "insufficient_stock",
        Error::InsufficientUnidentifiedStock => "insufficient_unidentified_stock",
        Error::CompanyArchived => "company_archived",
        Error::LocationNotFound => "location_not_found",
        Error::MaterialRetired => "material_retired",
        Error::ConversionNotFound => "conversion_not_found",
        Error::UnitRetired => "unit_retired",
        Error::PeriodClosed(_) => "period_closed",
        Error::PostingNeedsRecalculation(_)
        | Error::PriorPeriodOpen(_)
        | Error::PriorPeriodNeedsRecalculation(_) => "recalculation_required",
        Error::RequestIdConflict => "request_id_conflict",
        Error::Invalid(fields)
            if fields
                .iter()
                .any(|field| field.field == "delivery_location") =>
        {
            "delivery_location"
        }
        Error::Invalid(fields) if fields.iter().any(|field| field.field == "unit") => "unit",
        _ => "delivery_posting_unavailable",
    }
}

fn worker_outcome(error: Error) -> Outcome {
    match error {
        Error::InsufficientStock
        | Error::InsufficientUnidentifiedStock
        | Error::CompanyArchived
        | Error::LocationNotFound
        | Error::ConversionNotFound
        | Error::UnitRetired
        | Error::PeriodClosed(_)
        | Error::PostingNeedsRecalculation(_)
        | Error::PriorPeriodOpen(_)
        | Error::PriorPeriodNeedsRecalculation(_) => Outcome::Retry("delivery_stock_unavailable"),
        Error::Invalid(fields)
            if fields
                .iter()
                .any(|field| field.field == "delivery_location" || field.field == "unit") =>
        {
            Outcome::Retry("delivery_stock_unavailable")
        }
        Error::MaterialRetired => Outcome::Cancel("material_retired"),
        Error::RequestIdConflict => Outcome::Cancel("delivery_request_conflict"),
        Error::Access(bilibi_database::Error::Unauthorized | bilibi_database::Error::Forbidden) => {
            Outcome::Cancel("actor_refused")
        }
        Error::Access(bilibi_database::Error::NotFound)
        | Error::TransactionNotFound
        | Error::CompanyNotFound
        | Error::MaterialNotFound
        | Error::ItemNotFound => Outcome::Cancel("delivery_missing"),
        Error::Access(bilibi_database::Error::Conflict) => {
            Outcome::Retry("delivery_posting_unavailable")
        }
        _ => Outcome::Retry("delivery_posting_unavailable"),
    }
}
