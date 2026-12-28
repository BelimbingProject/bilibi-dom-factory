//! Posts one recorded delivery deduction. The subscriber only records the row;
//! this worker runs afterwards so the ledger lock is not held inside the
//! event transaction.
use super::{Inventory, DEDUCTION};
use crate::{access, Error};
use bilibi_database::{Change, Db, Error as DbError};
use bilibi_queue::{Execution, Handler, HandlerFuture, HandlerService, Outcome};
use bilibi_tenancy::Scope;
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
                Err(DbError::Unauthorized | DbError::Forbidden) => {
                    return Outcome::Cancel("actor_refused");
                }
                Err(DbError::Conflict) => return Outcome::Cancel("claim_lost"),
                Err(_) => return Outcome::Retry("delivery_posting_unavailable"),
            };
            match self
                .0
                .settle_deduction(&mut tx, scope, id, None, None)
                .await
            {
                Ok(_) => match tx.commit().await {
                    Ok(()) => Outcome::Completed,
                    Err(_) => Outcome::Retry("delivery_posting_unavailable"),
                },
                Err(error) => {
                    let _ = tx.rollback().await;
                    if let Some(code) = deduction_error_code(&error) {
                        record_worker_error(db, execution, scope, id, code, &error).await;
                        // A location save can wake this line while its original job
                        // still waits. Only the original owns continuing retries.
                        if args.get("once").is_some() {
                            return Outcome::Completed;
                        }
                        // Keep Queue's initial backoff, then wait at its hourly
                        // ceiling without consuming another attempt.
                        if execution.attempt >= 12
                            && matches!(worker_outcome(&error), Outcome::Retry(_))
                        {
                            return match defer(db, execution).await {
                                Ok(()) => Outcome::Completed,
                                Err(_) => Outcome::Retry("delivery_posting_unavailable"),
                            };
                        }
                    }
                    worker_outcome(&error)
                }
            }
        })
    }
}

async fn defer(db: &mut Db, execution: &Execution) -> bilibi_database::Result<()> {
    let client = db.get_mut().await?;
    let tx = execution
        .begin(client, "factory.inventory.wait_for_delivery_stock")
        .await?;
    execution
        .defer_until(
            &tx,
            std::time::SystemTime::now() + std::time::Duration::from_secs(3600),
        )
        .await?;
    tx.commit().await
}

async fn record_worker_error(
    db: &mut Db,
    execution: &Execution,
    scope: &Scope,
    deduction_id: i64,
    code: &'static str,
    error: &Error,
) {
    let tenant = scope.tenant();
    let message: String = error.to_string().chars().take(500).collect();
    let company_id = match db.get().await {
        Ok(client) => {
            match client
                .query_opt(
                    "SELECT company_id, last_error, error_message, transaction_id FROM factory_inventory_delivery_deductions WHERE tenant_id=$1 AND id=$2",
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
                    row.get::<_, i64>("company_id")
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
    if access::writable(tx.sql(), scope, company_id).await.is_err() {
        let _ = tx.rollback().await;
        return;
    }
    let row = match tx
        .sql()
        .query_opt(
            "SELECT last_error, error_message, transaction_id FROM factory_inventory_delivery_deductions WHERE tenant_id=$1 AND company_id=$2 AND id=$3 FOR UPDATE",
            &[&tenant, &company_id, &deduction_id],
        )
        .await
    {
        Ok(Some(row)) if row.get::<_, Option<i64>>("transaction_id").is_none() => row,
        _ => {
            let _ = tx.rollback().await;
            return;
        }
    };
    let prev_error: Option<String> = row.get("last_error");
    let prev_message: Option<String> = row.get("error_message");
    if prev_error.as_deref() == Some(code) && prev_message.as_deref() == Some(message.as_str()) {
        let _ = tx.rollback().await;
        return;
    }
    let code_owned = code.to_owned();
    let result = tx
        .mutate(move |sql| {
            Box::pin(async move {
                let rows = sql
                    .execute(
                        "UPDATE factory_inventory_delivery_deductions \
                         SET last_error=$3,error_message=$4,updated_at=now() \
                         WHERE tenant_id=$1 AND company_id=$2 AND id=$5 AND transaction_id IS NULL \
                           AND (last_error IS DISTINCT FROM $3 OR error_message IS DISTINCT FROM $4)",
                        &[&tenant, &company_id, &code_owned, &message, &deduction_id],
                    )
                    .await?;
                if rows != 1 {
                    return Err(DbError::Conflict);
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

fn deduction_error_code(error: &Error) -> Option<&'static str> {
    match error {
        Error::InsufficientStock => Some("insufficient_stock"),
        Error::InsufficientIdentityStock => Some("insufficient_identity_stock"),
        Error::InsufficientUnidentifiedStock => Some("insufficient_unidentified_stock"),
        Error::IdentityNotFound => Some("identity_not_found"),
        Error::LocationNotFound => Some("location_not_found"),
        Error::MaterialRetired => Some("material_retired"),
        Error::ConversionNotFound => Some("conversion_not_found"),
        Error::UnitRetired => Some("unit_retired"),
        Error::PeriodClosed(_) => Some("period_closed"),
        Error::PostingNeedsRecalculation(_)
        | Error::PriorPeriodOpen(_)
        | Error::PriorPeriodNeedsRecalculation(_) => Some("recalculation_required"),
        Error::RequestIdConflict => Some("request_id_conflict"),
        Error::Invalid(fields)
            if fields
                .iter()
                .any(|field| field.field == "delivery_location") =>
        {
            Some("delivery_location")
        }
        Error::Invalid(fields) if fields.iter().any(|field| field.field == "unit") => Some("unit"),
        _ => None,
    }
}

fn worker_outcome(error: &Error) -> Outcome {
    match error {
        Error::CompanyArchived => Outcome::Retry("company_archived"),
        Error::InsufficientStock
        | Error::InsufficientIdentityStock
        | Error::InsufficientUnidentifiedStock
        | Error::IdentityNotFound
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
        Error::Access(DbError::Unauthorized | DbError::Forbidden) => {
            Outcome::Cancel("actor_refused")
        }
        Error::Access(DbError::NotFound)
        | Error::TransactionNotFound
        | Error::CompanyNotFound
        | Error::MaterialNotFound
        | Error::ItemNotFound => Outcome::Cancel("delivery_missing"),
        Error::Access(DbError::Conflict) => Outcome::Retry("delivery_posting_unavailable"),
        _ => Outcome::Retry("delivery_posting_unavailable"),
    }
}
