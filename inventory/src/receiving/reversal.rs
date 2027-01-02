//! Receipt reversals, acknowledgement, and exception state updates.
use super::{
    fetch_on, invalid, read_row,
    resolve::{receipt_evidence, shipment_ref, Blocker, PortFacts},
    returns, PurchaseReceipt, PurchaseReceiptKind, PurchaseReceiptStatus, COLUMNS, TABLE,
};
use crate::{
    ledger,
    ledger_request::{Observation, PostingRequest, StockLine, TransactionKind},
    Decimal, Error, Inventory,
};
use bilibi_database::{Change, Error as DbError, MutationTransaction};
use bilibi_tenancy::Scope;
use rust_decimal::prelude::FromStr;
use serde_json::json;
use std::{collections::BTreeMap, time::SystemTime};

pub(super) async fn settle_reversal(
    tx: &mut MutationTransaction<'_>,
    inventory: &Inventory,
    scope: &Scope,
    row: &PurchaseReceipt,
    persist_exception: bool,
) -> std::result::Result<PurchaseReceipt, Blocker> {
    let outcome = execute_reversal(tx, inventory, scope, row).await;
    match outcome {
        Ok(saved) => Ok(saved),
        Err(Blocker::Exception { code, message, .. }) if persist_exception => {
            record_exception(tx, scope.tenant(), row, code, &message, None)
                .await
                .map_err(Blocker::Fatal)
        }
        Err(other) => Err(other),
    }
}

async fn execute_reversal(
    tx: &mut MutationTransaction<'_>,
    inventory: &Inventory,
    scope: &Scope,
    row: &PurchaseReceipt,
) -> std::result::Result<PurchaseReceipt, Blocker> {
    let tenant = scope.tenant();
    let company_id = row.company_id;
    let received_qty = Decimal::from_str(row.received_quantity.trim())
        .map_err(|_| Blocker::Fatal(invalid("received_quantity", "must be a decimal")))?;

    let returning = row.kind == PurchaseReceiptKind::Return;
    let (orig, prior) = if returning {
        returns::source(tx, tenant, row, received_qty).await?
    } else {
        let reverses_receipt_id = row
            .reverses_receipt_id
            .ok_or_else(|| Blocker::Fatal(invalid("reverses_receipt_id", "can't be blank")))?;

        let orig_row = tx
        .sql()
        .query_opt(
            &format!(
                "SELECT {COLUMNS} FROM {TABLE} \
                 WHERE tenant_id=$1 AND company_id=$2 AND receipt_id=$3 AND line_number=$4 AND kind='receipt' \
                 FOR UPDATE"
            ),
            &[&tenant, &company_id, &reverses_receipt_id, &row.line_number],
        )
        .await?;

        let Some(orig_raw) = orig_row else {
            if received_qty <= Decimal::ZERO {
                return mark_acknowledged(tx, tenant, row, None)
                    .await
                    .map_err(Blocker::Fatal);
            }
            return Err(Blocker::Exception {
                code: "original_receipt_missing",
                field: "purchase_receipt",
                message: format!(
                "Original goods receipt #{reverses_receipt_id} line {} was not found in Inventory.",
                row.line_number.expect("Receiving document")
            ),
            });
        };
        (read_row(&orig_raw)?, Decimal::ZERO)
    };

    match orig.status {
        PurchaseReceiptStatus::Pending => Err(Blocker::Retry("waiting_for_original_receipt")),
        PurchaseReceiptStatus::Acknowledged | PurchaseReceiptStatus::Cancelled => {
            mark_acknowledged(tx, tenant, row, Some(orig.id))
                .await
                .map_err(Blocker::Fatal)
        }
        PurchaseReceiptStatus::Exception => {
            cancel_unposted_exception(tx, tenant, &orig, row.receipt_number).await?;
            mark_acknowledged(tx, tenant, row, Some(orig.id))
                .await
                .map_err(Blocker::Fatal)
        }
        PurchaseReceiptStatus::Posted => {
            if received_qty <= Decimal::ZERO {
                return mark_acknowledged(tx, tenant, row, Some(orig.id))
                    .await
                    .map_err(Blocker::Fatal);
            }
            let already_reversed = !returning
                && tx
                    .sql()
                    .query_opt(
                        &format!(
                            "SELECT 1 FROM {TABLE} \
                         WHERE tenant_id=$1 AND company_id=$2 \
                           AND reverses_purchase_receipt_id=$3 AND status='posted' AND id <> $4 \
                         LIMIT 1"
                        ),
                        &[&tenant, &company_id, &orig.id, &row.id],
                    )
                    .await?
                    .is_some();
            if already_reversed {
                return Err(Blocker::Exception {
                    code: "already_reversed",
                    field: "purchase_receipt",
                    message: format!(
                        "Check the posted return or reversal for receipt #{} line {}.",
                        orig.receipt_number,
                        orig.line_number.expect("Receiving document")
                    ),
                });
            }
            let orig_tx_id = orig
                .transaction_id
                .ok_or_else(|| Blocker::Fatal(Error::TransactionNotFound))?;
            let orig_tx = ledger::read(tx.sql(), tenant, company_id, orig_tx_id, true).await?;
            let stock_entry = orig_tx
                .entries
                .iter()
                .find(|entry| entry.role == "stock")
                .ok_or_else(|| Blocker::Fatal(Error::TransactionEntryNotFound))?;
            let item_id = stock_entry
                .item_id
                .ok_or_else(|| Blocker::Fatal(Error::ItemNotFound))?;
            let location_id = stock_entry
                .location_id
                .ok_or_else(|| Blocker::Fatal(Error::LocationNotFound))?;
            let recorded_qty = stock_entry
                .recorded_quantity
                .ok_or_else(|| Blocker::Fatal(invalid("quantity", "missing recorded quantity")))?;
            let (quantity, unit_cost, extended_cost) = if returning {
                let cost = returns::cost(
                    tx,
                    inventory,
                    scope,
                    &orig,
                    stock_entry,
                    prior,
                    received_qty,
                )
                .await?;
                (received_qty, None, Some(cost))
            } else {
                let (rate, total) = reversal_cost(stock_entry);
                (recorded_qty, rate, total)
            };

            let reason = row
                .reason
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .unwrap_or(if returning {
                    "Goods returned to supplier"
                } else {
                    "Purchase receipt reversed"
                })
                .to_owned();
            let (effective_at, dated_now) = crate::posting_cost::open_period_or_now(
                tx.sql(),
                &inventory.settings,
                scope,
                company_id,
                row.posted_at.min(SystemTime::now()),
                row.status == PurchaseReceiptStatus::Exception,
            )
            .await
            .map_err(Blocker::from)?;
            let mut evidence = format!(
                "{} #{} of {}",
                if returning {
                    "Purchase return"
                } else {
                    "Reversal receipt"
                },
                row.receipt_number,
                receipt_evidence(&orig)
            );
            if dated_now {
                evidence.push_str(" Dated when recorded because its period was closed.");
            }
            let mut context = BTreeMap::new();
            context.insert(
                "shipment".into(),
                shipment_ref(if returning { &orig } else { row }),
            );
            let request = PostingRequest {
                request_id: row.event_key.clone(),
                evidence,
                effective_at: Some(effective_at),
                context,
                reason: Some(reason),
                corrects_transaction_id: Some(orig_tx_id),
                lines: vec![StockLine {
                    item_id,
                    location_id: Some(location_id),
                    quantity: -quantity,
                    unit_id: stock_entry.recorded_unit_id,
                    conversion_version: stock_entry.conversion_version,
                    observation: Observation::Declared,
                    identity_id: stock_entry.identity_id,
                    unit_cost,
                    extended_cost,
                    ..StockLine::default()
                }],
                ..PostingRequest::default()
            };

            let posted = ledger::post(
                tx,
                &inventory.settings,
                &inventory.events,
                &inventory.currencies,
                scope,
                company_id,
                TransactionKind::Correction,
                &request,
                None,
                None,
            )
            .await
            .map_err(|error| match error {
                Error::InsufficientStock
                | Error::InsufficientIdentityStock
                | Error::InsufficientUnidentifiedStock
                    if returning =>
                {
                    Blocker::Exception {
                        code: "insufficient_stock",
                        field: "purchase_receipt",
                        message: format!(
                            "Check whether enough stock remains from receipt #{}.",
                            orig.receipt_number
                        ),
                    }
                }
                other => Blocker::from(other),
            })?;

            let transaction_id = posted.id;
            let id = row.id;
            let orig_id = orig.id;
            let identity_id = stock_entry.identity_id;
            let unit_id = stock_entry.recorded_unit_id;
            let old = json!({
                "status": row.status.as_str(),
                "transaction_id": row.transaction_id,
                "exception_code": row.exception_code,
            });
            tx.mutate(move |sql| {
                Box::pin(async move {
                    let affected = sql
                        .execute(
                            "UPDATE factory_inventory_purchase_receipts \
                             SET status='posted', transaction_id=$4, identity_id=$5, \
                                 resolved_item_id=$6, resolved_location_id=$7, resolved_unit_id=$8, \
                                 reverses_purchase_receipt_id=$9, exception_code=NULL, \
                                 exception_message=NULL, updated_at=now() \
                             WHERE tenant_id=$1 AND company_id=$2 AND id=$3 \
                               AND status IN ('pending','exception')",
                            &[
                                &tenant,
                                &company_id,
                                &id,
                                &transaction_id,
                                &identity_id,
                                &item_id,
                                &location_id,
                                &unit_id,
                                &orig_id,
                            ],
                        )
                        .await?;
                    if affected != 1 {
                        return Err(DbError::Conflict);
                    }
                    Ok((
                        (),
                        vec![Change {
                            kind: TABLE.into(),
                            id,
                            old,
                            new: json!({
                                "status": "posted",
                                "transaction_id": transaction_id,
                                "reverses_purchase_receipt_id": orig_id,
                            }),
                        }],
                    ))
                })
            })
            .await?;

            fetch_on(tx.sql(), tenant, company_id, id, false)
                .await
                .map_err(Blocker::Fatal)
        }
    }
}

fn reversal_cost(entry: &ledger::Entry) -> (Option<Decimal>, Option<Decimal>) {
    if let Some(ext) = entry
        .extended_cost
        .as_deref()
        .and_then(|s| Decimal::from_str(s.trim()).ok())
        .map(|d| d.abs().normalize())
        .filter(|d| d.scale() <= 12 && *d < Decimal::from(1_000_000_000_000_000_i64))
    {
        return (None, Some(ext));
    }
    if let Some(unit) = entry
        .unit_cost
        .as_deref()
        .and_then(|s| Decimal::from_str(s.trim()).ok())
        .map(|d| d.abs().normalize())
        .filter(|d| d.scale() <= 12 && *d < Decimal::from(1_000_000_000_000_000_i64))
    {
        return (Some(unit), None);
    }
    (Some(Decimal::ZERO), None)
}

async fn cancel_unposted_exception(
    tx: &mut MutationTransaction<'_>,
    tenant: i64,
    orig: &PurchaseReceipt,
    reversal_receipt_number: i64,
) -> Result<(), Error> {
    let company_id = orig.company_id;
    let id = orig.id;
    let message = format!(
        "Cancelled when goods receipt #{} was reversed by receipt #{reversal_receipt_number}.",
        orig.receipt_number
    );
    let old = json!({
        "status": orig.status.as_str(),
        "exception_code": orig.exception_code,
        "exception_message": orig.exception_message,
    });
    tx.mutate(move |sql| {
        Box::pin(async move {
            let affected = sql
                .execute(
                    "UPDATE factory_inventory_purchase_receipts \
                     SET status='cancelled', exception_message=$4, updated_at=now() \
                     WHERE tenant_id=$1 AND company_id=$2 AND id=$3 AND status='exception'",
                    &[&tenant, &company_id, &id, &message],
                )
                .await?;
            if affected != 1 {
                return Err(DbError::Conflict);
            }
            Ok((
                (),
                vec![Change {
                    kind: TABLE.into(),
                    id,
                    old,
                    new: json!({
                        "status": "cancelled",
                        "exception_message": message,
                    }),
                }],
            ))
        })
    })
    .await?;
    Ok(())
}

pub(super) async fn mark_acknowledged(
    tx: &mut MutationTransaction<'_>,
    tenant: i64,
    row: &PurchaseReceipt,
    reverses_id: Option<i64>,
) -> Result<PurchaseReceipt, Error> {
    let company_id = row.company_id;
    let id = row.id;
    let old = json!({
        "status": row.status.as_str(),
        "exception_code": row.exception_code,
        "exception_message": row.exception_message,
    });
    tx.mutate(move |sql| {
        Box::pin(async move {
            let affected = sql
                .execute(
                    "UPDATE factory_inventory_purchase_receipts \
                     SET status='acknowledged', reverses_purchase_receipt_id=COALESCE(reverses_purchase_receipt_id,$4), \
                         exception_code=NULL, exception_message=NULL, updated_at=now() \
                     WHERE tenant_id=$1 AND company_id=$2 AND id=$3 AND status IN ('pending','exception')",
                    &[&tenant, &company_id, &id, &reverses_id],
                )
                .await?;
            if affected != 1 {
                return Err(DbError::Conflict);
            }
            Ok((
                (),
                vec![Change {
                    kind: TABLE.into(),
                    id,
                    old,
                    new: json!({
                        "status": "acknowledged",
                        "reverses_purchase_receipt_id": reverses_id,
                    }),
                }],
            ))
        })
    })
    .await?;
    fetch_on(tx.sql(), tenant, company_id, id, false).await
}

pub(super) async fn record_exception(
    tx: &mut MutationTransaction<'_>,
    tenant: i64,
    row: &PurchaseReceipt,
    code: &'static str,
    message: &str,
    port: Option<&PortFacts>,
) -> Result<PurchaseReceipt, Error> {
    let company_id = row.company_id;
    let id = row.id;
    let code_owned = code.to_owned();
    let msg_owned = message.to_owned();
    let port_item_ref = port.and_then(|p| p.item_ref.clone());
    let port_cost = port.and_then(|p| p.matching_unit_cost(&row.unit_code).map(|d| d.to_string()));
    let port_cur = port.and_then(|p| p.matching_currency_code(&row.unit_code).map(str::to_owned));
    let old = json!({
        "status": row.status.as_str(),
        "exception_code": row.exception_code,
        "exception_message": row.exception_message,
    });
    tx.mutate(move |sql| {
        Box::pin(async move {
            let affected = sql
                .execute(
                    "UPDATE factory_inventory_purchase_receipts \
                     SET status='exception', exception_code=$4, exception_message=$5, \
                         event_item_ref=COALESCE(event_item_ref,$6), \
                         event_unit_cost=COALESCE(event_unit_cost,$7::text::numeric), \
                         event_currency_code=COALESCE(event_currency_code,$8), \
                         updated_at=now() \
                     WHERE tenant_id=$1 AND company_id=$2 AND id=$3 \
                       AND status IN ('pending','exception')",
                    &[
                        &tenant,
                        &company_id,
                        &id,
                        &code_owned,
                        &msg_owned,
                        &port_item_ref,
                        &port_cost,
                        &port_cur,
                    ],
                )
                .await?;
            if affected != 1 {
                return Err(DbError::Conflict);
            }
            Ok((
                (),
                vec![Change {
                    kind: TABLE.into(),
                    id,
                    old,
                    new: json!({
                        "status": "exception",
                        "exception_code": code_owned,
                        "exception_message": msg_owned,
                    }),
                }],
            ))
        })
    })
    .await?;
    fetch_on(tx.sql(), tenant, company_id, id, false).await
}
