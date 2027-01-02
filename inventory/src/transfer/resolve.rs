//! Shared resolution and ledger posting orchestrator for Supply Chain
//! warehouse transfer events, used by both the queue worker and manual/agent retries.
use super::{
    fetch_on, invalid, lookup, ResolveWarehouseTransfer, WarehouseTransfer, WarehouseTransferKind,
    WarehouseTransferStatus, TABLE,
};
use crate::{
    ledger,
    ledger_request::{Observation, PostingRequest, StockLine, TransactionKind},
    posting_cost, Decimal, Error, Inventory,
};
use bilibi_database::{Change, Error as DbError, MutationTransaction};
use bilibi_tenancy::Scope;
use rust_decimal::prelude::FromStr;
use serde_json::json;
use std::{collections::BTreeMap, time::SystemTime};

pub(super) enum Blocker {
    Retry(&'static str),
    Exception {
        code: &'static str,
        field: &'static str,
        message: String,
    },
    Fatal(Error),
}

impl From<Error> for Blocker {
    fn from(error: Error) -> Self {
        match error {
            Error::Access(DbError::Conflict) => Self::Fatal(Error::Access(DbError::Conflict)),
            Error::Access(DbError::Unauthorized | DbError::Forbidden) => Self::Fatal(error),
            Error::CompanyArchived | Error::CompanyNotFound => Self::Fatal(error),
            Error::MaterialRetired => Self::Exception {
                code: "material_retired",
                field: "item_id",
                message: error.to_string(),
            },
            Error::LocationNotFound => Self::Exception {
                code: "location_unresolved",
                field: "from_location_id",
                message: error.to_string(),
            },
            Error::ConversionNotFound => Self::Exception {
                code: "unit_unresolved",
                field: "unit_id",
                message: error.to_string(),
            },
            Error::IdentityNotFound => Self::Exception {
                code: "lot_unresolved",
                field: "lot_code",
                message: error.to_string(),
            },
            Error::InsufficientStock
            | Error::InsufficientIdentityStock
            | Error::InsufficientUnidentifiedStock => Self::Exception {
                code: "insufficient_stock",
                field: "warehouse_transfer",
                message: error.to_string(),
            },
            Error::PeriodClosed(_) => Self::Exception {
                code: "period_closed",
                field: "effective_at",
                message: error.to_string(),
            },
            Error::PostingNeedsRecalculation(_)
            | Error::PriorPeriodOpen(_)
            | Error::PriorPeriodNeedsRecalculation(_) => Self::Exception {
                code: "recalculation_required",
                field: "effective_at",
                message: error.to_string(),
            },
            Error::Invalid(ref fields) => Self::Exception {
                code: "posting_refused",
                field: fields
                    .first()
                    .map(|f| f.field)
                    .unwrap_or("warehouse_transfer"),
                message: error.to_string(),
            },
            other => Self::Fatal(other),
        }
    }
}

impl From<tokio_postgres::Error> for Blocker {
    fn from(error: tokio_postgres::Error) -> Self {
        Self::Fatal(Error::from(error))
    }
}

impl From<DbError> for Blocker {
    fn from(error: DbError) -> Self {
        Self::Fatal(Error::Access(error))
    }
}

pub(crate) enum WorkerOutcome {
    Settled,
    Retry(&'static str),
    Error(Error),
}

pub(crate) async fn settle_in_worker(
    tx: &mut MutationTransaction<'_>,
    inventory: &Inventory,
    scope: &Scope,
    row: &WarehouseTransfer,
) -> WorkerOutcome {
    let resolution = ResolveWarehouseTransfer::default();
    match try_settle(tx, inventory, scope, row, &resolution, true).await {
        Ok(_) => WorkerOutcome::Settled,
        Err(Blocker::Retry(reason)) => WorkerOutcome::Retry(reason),
        Err(Blocker::Fatal(error)) => WorkerOutcome::Error(error),
        Err(Blocker::Exception { code, message, .. }) => {
            match record_exception(tx, scope.tenant(), row, code, &message).await {
                Ok(_) => WorkerOutcome::Settled,
                Err(error) => WorkerOutcome::Error(error),
            }
        }
    }
}

pub(crate) async fn retry(
    tx: &mut MutationTransaction<'_>,
    inventory: &Inventory,
    scope: &Scope,
    row: &WarehouseTransfer,
    resolution: &ResolveWarehouseTransfer,
) -> Result<WarehouseTransfer, Error> {
    match try_settle(tx, inventory, scope, row, resolution, false).await {
        Ok(saved) => Ok(saved),
        Err(Blocker::Retry(reason)) => Err(invalid("warehouse_transfer", reason)),
        Err(Blocker::Exception { field, message, .. }) => Err(invalid(field, message)),
        Err(Blocker::Fatal(error)) => Err(error),
    }
}

async fn try_settle(
    tx: &mut MutationTransaction<'_>,
    inventory: &Inventory,
    scope: &Scope,
    row: &WarehouseTransfer,
    resolution: &ResolveWarehouseTransfer,
    persist_exception: bool,
) -> Result<WarehouseTransfer, Blocker> {
    let outcome = match row.kind {
        WarehouseTransferKind::Shipment => {
            execute_leg(tx, inventory, scope, row, resolution, true).await
        }
        WarehouseTransferKind::Receipt => {
            execute_leg(tx, inventory, scope, row, resolution, false).await
        }
        WarehouseTransferKind::Close => execute_close(tx, inventory, scope, row, resolution).await,
    };
    match outcome {
        Ok(saved) => Ok(saved),
        Err(Blocker::Exception { code, message, .. }) if persist_exception => {
            record_exception(tx, scope.tenant(), row, code, &message)
                .await
                .map_err(Blocker::Fatal)
        }
        Err(other) => Err(other),
    }
}

fn effective_timestamp(row: &WarehouseTransfer) -> Option<SystemTime> {
    if row.status == WarehouseTransferStatus::Exception {
        None
    } else {
        Some(row.occurred_at.min(SystemTime::now()))
    }
}

fn stock_blocker(
    error: Error,
    sku: &str,
    from_code: &str,
    lot_code: Option<&str>,
    lot_tracked: bool,
) -> Blocker {
    match error {
        Error::InsufficientStock => Blocker::Exception {
            code: "insufficient_stock",
            field: "warehouse_transfer",
            message: format!("Insufficient stock for {sku} at {from_code}."),
        },
        Error::InsufficientIdentityStock => {
            let lot = lot_code.unwrap_or("selected lot");
            Blocker::Exception {
                code: "insufficient_stock",
                field: "lot_code",
                message: format!("Insufficient stock for {sku} lot {lot} at {from_code}."),
            }
        }
        Error::InsufficientUnidentifiedStock => {
            let hint = if lot_tracked {
                " Material is lot-tracked; specify a lot code."
            } else {
                ""
            };
            Blocker::Exception {
                code: "insufficient_stock",
                field: "warehouse_transfer",
                message: format!("Insufficient unidentified stock for {sku} at {from_code}.{hint}"),
            }
        }
        other => Blocker::from(other),
    }
}

async fn execute_leg(
    tx: &mut MutationTransaction<'_>,
    inventory: &Inventory,
    scope: &Scope,
    row: &WarehouseTransfer,
    resolution: &ResolveWarehouseTransfer,
    is_shipment: bool,
) -> Result<WarehouseTransfer, Blocker> {
    let tenant = scope.tenant();
    let company_id = row.company_id;
    let (from_event_code, to_event_code) = if is_shipment {
        (&row.source_location_code, &row.in_transit_location_code)
    } else {
        (
            &row.in_transit_location_code,
            &row.destination_location_code,
        )
    };

    let (item_id, sku, material_id, material) =
        lookup::resolve_material(tx, scope, row, resolution).await?;
    let (from_location_id, from_code) = lookup::resolve_location(
        tx,
        tenant,
        company_id,
        resolution.from_location_id,
        row.resolved_from_location_id,
        from_event_code,
        "from_location_id",
    )
    .await?;
    let (to_location_id, to_code) = lookup::resolve_location(
        tx,
        tenant,
        company_id,
        resolution.to_location_id,
        row.resolved_to_location_id,
        to_event_code,
        "to_location_id",
    )
    .await?;
    if from_location_id == to_location_id {
        return Err(Blocker::Exception {
            code: "location_conflict",
            field: "to_location_id",
            message: format!("Destination location {to_code} must differ from source {from_code}."),
        });
    }
    let unit_code = row
        .unit_code
        .as_deref()
        .ok_or_else(|| Blocker::Fatal(invalid("unit_code", "can't be blank")))?;
    let unit_id = lookup::resolve_unit(
        tx,
        tenant,
        company_id,
        material_id,
        unit_code,
        resolution,
        row,
    )
    .await?;
    let conversion_version = if is_shipment {
        None
    } else {
        lookup::shipped_conversion_version(tx, tenant, row, material_id, unit_id).await?
    };
    let (identity_id, resolved_lot_code) =
        lookup::resolve_lot(tx, tenant, company_id, material_id, &sku, row, resolution).await?;
    let qty_text = row
        .quantity
        .as_deref()
        .ok_or_else(|| Blocker::Fatal(invalid("quantity", "can't be blank")))?;
    let quantity = Decimal::from_str(qty_text.trim())
        .map_err(|_| Blocker::Fatal(invalid("quantity", "must be a positive decimal")))?;

    let mut context = BTreeMap::new();
    let shipment_ref = if is_shipment {
        format!(
            "transfer-{}-ship-{}",
            row.transfer_number,
            row.shipment_number.unwrap_or(0)
        )
    } else {
        format!(
            "transfer-{}-rcpt-{}",
            row.transfer_number,
            row.receipt_number.unwrap_or(0)
        )
    };
    context.insert("shipment".into(), shipment_ref);
    context.insert("destination".into(), to_code.clone());

    let request = PostingRequest {
        request_id: row.event_key.clone(),
        evidence: leg_evidence(row, is_shipment),
        effective_at: effective_timestamp(row),
        context,
        lines: vec![StockLine {
            item_id,
            from_location_id: Some(from_location_id),
            to_location_id: Some(to_location_id),
            quantity,
            unit_id,
            conversion_version,
            observation: Observation::Declared,
            identity_id,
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
        TransactionKind::Transfer,
        &request,
        None,
        None,
    )
    .await
    .map_err(|err| {
        stock_blocker(
            err,
            &sku,
            &from_code,
            resolved_lot_code.as_deref(),
            material.lot_tracked,
        )
    })?;

    mark_posted(
        tx,
        tenant,
        row,
        posted.id,
        identity_id,
        Some(item_id),
        Some(from_location_id),
        Some(to_location_id),
        unit_id,
        resolved_lot_code,
    )
    .await
    .map_err(Blocker::Fatal)
}

async fn execute_close(
    tx: &mut MutationTransaction<'_>,
    inventory: &Inventory,
    scope: &Scope,
    row: &WarehouseTransfer,
    resolution: &ResolveWarehouseTransfer,
) -> Result<WarehouseTransfer, Blocker> {
    let tenant = scope.tenant();
    let company_id = row.company_id;
    let Some(qty_text) = row.quantity.as_deref() else {
        return mark_acknowledged(tx, tenant, row)
            .await
            .map_err(Blocker::Fatal);
    };
    let quantity = Decimal::from_str(qty_text.trim())
        .map_err(|_| Blocker::Fatal(invalid("quantity", "must be a positive decimal")))?;
    let shipment_line_id = row
        .shipment_line_id
        .ok_or_else(|| Blocker::Fatal(invalid("shipment_line_id", "can't be blank")))?;

    let Some(orig_shipment) =
        lookup::lookup_shipment_row(tx, tenant, company_id, shipment_line_id).await?
    else {
        return Err(Blocker::Exception {
            code: "original_shipment_missing",
            field: "warehouse_transfer",
            message: format!(
                "Original shipment #{} (shipment line #{shipment_line_id}) was not found in Inventory.",
                row.shipment_number.unwrap_or(0)
            ),
        });
    };
    let shipment_tx_id = match orig_shipment.status {
        WarehouseTransferStatus::Pending => {
            return Err(Blocker::Retry("waiting_for_shipment"));
        }
        WarehouseTransferStatus::Exception => {
            return Err(Blocker::Exception {
                code: "shipment_not_posted",
                field: "warehouse_transfer",
                message: format!(
                    "Shipment #{} line {} is still an exception and has not moved stock into transit.",
                    orig_shipment.shipment_number.unwrap_or(0),
                    orig_shipment.line_number
                ),
            });
        }
        WarehouseTransferStatus::Posted => Some(
            orig_shipment
                .transaction_id
                .ok_or_else(|| Blocker::Fatal(Error::TransactionNotFound))?,
        ),
        WarehouseTransferStatus::Acknowledged => None,
    };

    let (item_id, sku, material_id, material) =
        lookup::resolve_material(tx, scope, row, resolution).await?;
    let (in_transit_location_id, in_transit_code) = lookup::resolve_location(
        tx,
        tenant,
        company_id,
        resolution.from_location_id,
        row.resolved_from_location_id,
        &row.in_transit_location_code,
        "from_location_id",
    )
    .await?;
    let unit_code = row
        .unit_code
        .as_deref()
        .ok_or_else(|| Blocker::Fatal(invalid("unit_code", "can't be blank")))?;
    let unit_id = lookup::resolve_unit(
        tx,
        tenant,
        company_id,
        material_id,
        unit_code,
        resolution,
        row,
    )
    .await?;
    let conversion_version =
        lookup::shipped_conversion_version(tx, tenant, row, material_id, unit_id).await?;
    let (identity_id, resolved_lot_code) =
        lookup::resolve_lot(tx, tenant, company_id, material_id, &sku, row, resolution).await?;

    let effective_at = effective_timestamp(row);
    let reason = row
        .reason
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Transit variance")
        .to_owned();

    let posted = if let Some(shipment_tx_id) = shipment_tx_id {
        let wacd_unit_cost = posting_cost::material_wacd_unit_cost(
            tx.sql(),
            &inventory.settings,
            scope,
            company_id,
            material_id,
            effective_at,
        )
        .await?;
        let mut context = BTreeMap::new();
        context.insert(
            "shipment".into(),
            format!("transfer-{}", row.transfer_number),
        );
        context.insert("destination".into(), in_transit_code.clone());
        let request = PostingRequest {
            request_id: row.event_key.clone(),
            evidence: close_evidence(row),
            effective_at,
            context,
            reason: Some(reason),
            corrects_transaction_id: Some(shipment_tx_id),
            lines: vec![StockLine {
                item_id,
                location_id: Some(in_transit_location_id),
                quantity: -quantity,
                unit_id,
                conversion_version,
                observation: Observation::Counted,
                identity_id,
                unit_cost: Some(wacd_unit_cost),
                ..StockLine::default()
            }],
            ..PostingRequest::default()
        };
        ledger::post(
            tx,
            &inventory.settings,
            &inventory.events,
            &inventory.currencies,
            scope,
            company_id,
            TransactionKind::Correction,
            &request,
            None,
            Some(ledger::PostingOrigin::TransferClose),
        )
        .await
    } else {
        // When the shipment event was acknowledged manually, write off via
        // ordinary consumption without `shipment` context so accounting keeps
        // counterpart_role = `variance`.
        let mut context = BTreeMap::new();
        context.insert("destination".into(), in_transit_code.clone());
        let request = PostingRequest {
            request_id: row.event_key.clone(),
            evidence: format!("{} ({})", close_evidence(row), reason),
            effective_at,
            context,
            lines: vec![StockLine {
                item_id,
                location_id: Some(in_transit_location_id),
                quantity,
                unit_id,
                conversion_version,
                observation: Observation::Declared,
                identity_id,
                ..StockLine::default()
            }],
            ..PostingRequest::default()
        };
        ledger::post(
            tx,
            &inventory.settings,
            &inventory.events,
            &inventory.currencies,
            scope,
            company_id,
            TransactionKind::Consumption,
            &request,
            None,
            None,
        )
        .await
    }
    .map_err(|err| {
        stock_blocker(
            err,
            &sku,
            &in_transit_code,
            resolved_lot_code.as_deref(),
            material.lot_tracked,
        )
    })?;

    mark_posted(
        tx,
        tenant,
        row,
        posted.id,
        identity_id,
        Some(item_id),
        Some(in_transit_location_id),
        None,
        unit_id,
        resolved_lot_code,
    )
    .await
    .map_err(Blocker::Fatal)
}

fn leg_evidence(row: &WarehouseTransfer, is_shipment: bool) -> String {
    if is_shipment {
        let mut text = format!(
            "Transfer order #{} · Shipment #{} · Line {}",
            row.transfer_number,
            row.shipment_number.unwrap_or(0),
            row.line_number
        );
        if let Some(carrier) = row.carrier_reference.as_deref() {
            text.push_str(&format!(" · Carrier {carrier}"));
        }
        text
    } else {
        format!(
            "Transfer order #{} · Receipt #{} · Line {}",
            row.transfer_number,
            row.receipt_number.unwrap_or(0),
            row.line_number
        )
    }
}

fn close_evidence(row: &WarehouseTransfer) -> String {
    format!(
        "Transfer order #{} · Shipment #{} · Transit variance",
        row.transfer_number,
        row.shipment_number.unwrap_or(0),
    )
}

#[allow(clippy::too_many_arguments)]
async fn mark_posted(
    tx: &mut MutationTransaction<'_>,
    tenant: i64,
    row: &WarehouseTransfer,
    transaction_id: i64,
    identity_id: Option<i64>,
    resolved_item_id: Option<i64>,
    resolved_from_location_id: Option<i64>,
    resolved_to_location_id: Option<i64>,
    resolved_unit_id: Option<i64>,
    resolved_lot_code: Option<String>,
) -> Result<WarehouseTransfer, Error> {
    let company_id = row.company_id;
    let id = row.id;
    let old = json!({
        "status": row.status.as_str(),
        "transaction_id": row.transaction_id,
        "exception_code": row.exception_code,
    });
    tx.mutate(move |sql| {
        Box::pin(async move {
            let affected = sql
                .execute(
                    "UPDATE factory_inventory_warehouse_transfers \
                     SET status='posted', transaction_id=$4, identity_id=$5, \
                         resolved_item_id=$6, resolved_from_location_id=$7, \
                         resolved_to_location_id=$8, resolved_unit_id=$9, \
                         resolved_lot_code=$10, exception_code=NULL, \
                         exception_message=NULL, updated_at=now() \
                     WHERE tenant_id=$1 AND company_id=$2 AND id=$3 \
                       AND status IN ('pending','exception')",
                    &[
                        &tenant,
                        &company_id,
                        &id,
                        &transaction_id,
                        &identity_id,
                        &resolved_item_id,
                        &resolved_from_location_id,
                        &resolved_to_location_id,
                        &resolved_unit_id,
                        &resolved_lot_code,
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
                        "identity_id": identity_id,
                    }),
                }],
            ))
        })
    })
    .await?;
    fetch_on(tx.sql(), tenant, company_id, id, false).await
}

pub(super) async fn mark_acknowledged(
    tx: &mut MutationTransaction<'_>,
    tenant: i64,
    row: &WarehouseTransfer,
) -> Result<WarehouseTransfer, Error> {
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
                    "UPDATE factory_inventory_warehouse_transfers \
                     SET status='acknowledged', exception_code=NULL, exception_message=NULL, updated_at=now() \
                     WHERE tenant_id=$1 AND company_id=$2 AND id=$3 AND status IN ('pending','exception')",
                    &[&tenant, &company_id, &id],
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
                    new: json!({ "status": "acknowledged" }),
                }],
            ))
        })
    })
    .await?;
    fetch_on(tx.sql(), tenant, company_id, id, false).await
}

pub(super) async fn acknowledge_exception(
    tx: &mut MutationTransaction<'_>,
    tenant: i64,
    row: &WarehouseTransfer,
    reason: &str,
) -> Result<WarehouseTransfer, Error> {
    let company_id = row.company_id;
    let id = row.id;
    let reason_owned = reason.to_owned();
    let old = json!({
        "status": row.status.as_str(),
        "exception_code": row.exception_code,
        "exception_message": row.exception_message,
    });
    tx.mutate(move |sql| {
        Box::pin(async move {
            let affected = sql
                .execute(
                    "UPDATE factory_inventory_warehouse_transfers \
                     SET status='acknowledged', exception_message=$4, updated_at=now() \
                     WHERE tenant_id=$1 AND company_id=$2 AND id=$3 AND status='exception'",
                    &[&tenant, &company_id, &id, &reason_owned],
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
                        "exception_message": reason_owned,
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
    row: &WarehouseTransfer,
    code: &'static str,
    message: &str,
) -> Result<WarehouseTransfer, Error> {
    let company_id = row.company_id;
    let id = row.id;
    let code_owned = code.to_owned();
    let msg_owned = message.to_owned();
    let old = json!({
        "status": row.status.as_str(),
        "exception_code": row.exception_code,
        "exception_message": row.exception_message,
    });
    tx.mutate(move |sql| {
        Box::pin(async move {
            let affected = sql
                .execute(
                    "UPDATE factory_inventory_warehouse_transfers \
                     SET status='exception', exception_code=$4, exception_message=$5, updated_at=now() \
                     WHERE tenant_id=$1 AND company_id=$2 AND id=$3 \
                       AND status IN ('pending','exception')",
                    &[&tenant, &company_id, &id, &code_owned, &msg_owned],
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
