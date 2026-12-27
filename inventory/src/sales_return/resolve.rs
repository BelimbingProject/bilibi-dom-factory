//! Resolution and ledger posting orchestrator for Commerce sales returns,
//! used by both the queue worker and manual/agent retries.
use super::{
    fetch_on, invalid,
    lookup::{
        lookup_deducted, lookup_delivery_facts, resolve_cost, resolve_location, resolve_material,
        resolve_posting_plan, resolve_unit, within_deducted, PostingPlan,
    },
    restore, ResolveSalesReturn, SalesReturn, TABLE,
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

pub(super) enum Blocker {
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
                field: "location_id",
                message: error.to_string(),
            },
            Error::ConversionNotFound => Self::Exception {
                code: "unit_unresolved",
                field: "unit_id",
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
                field: fields.first().map(|f| f.field).unwrap_or("sales_return"),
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
    Error(Error),
}

pub(crate) async fn settle_in_worker(
    tx: &mut MutationTransaction<'_>,
    inventory: &Inventory,
    scope: &Scope,
    row: &SalesReturn,
) -> WorkerOutcome {
    let resolution = ResolveSalesReturn::default();
    match try_settle(tx, inventory, scope, row, &resolution).await {
        Ok(_) => WorkerOutcome::Settled,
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
    row: &SalesReturn,
    resolution: &ResolveSalesReturn,
) -> Result<SalesReturn, Error> {
    match try_settle(tx, inventory, scope, row, resolution).await {
        Ok(saved) => Ok(saved),
        Err(Blocker::Exception { field, message, .. }) => Err(invalid(field, message)),
        Err(Blocker::Fatal(error)) => Err(error),
    }
}

pub(crate) async fn mark_acknowledged(
    tx: &mut MutationTransaction<'_>,
    tenant: i64,
    row: &SalesReturn,
    reason: Option<&str>,
) -> Result<SalesReturn, Error> {
    let company_id = row.company_id;
    let id = row.id;
    let old = json!({
        "status": row.status.as_str(),
        "exception_code": row.exception_code,
    });
    let reason_owned = reason.map(str::to_owned);
    tx.mutate(move |sql| {
        Box::pin(async move {
            let affected = sql
                .execute(
                    "UPDATE factory_inventory_sales_returns \
                     SET status='acknowledged', \
                         exception_code=NULL, \
                         exception_message=COALESCE($4, exception_message), \
                         updated_at=now() \
                     WHERE tenant_id=$1 AND company_id=$2 AND id=$3 \
                       AND status IN ('pending','exception')",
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
                        "reason": reason_owned,
                    }),
                }],
            ))
        })
    })
    .await?;
    fetch_on(tx.sql(), tenant, company_id, id, false).await
}

async fn record_exception(
    tx: &mut MutationTransaction<'_>,
    tenant: i64,
    row: &SalesReturn,
    code: &str,
    message: &str,
) -> Result<SalesReturn, Error> {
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
                    "UPDATE factory_inventory_sales_returns \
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

async fn try_settle(
    tx: &mut MutationTransaction<'_>,
    inventory: &Inventory,
    scope: &Scope,
    row: &SalesReturn,
    resolution: &ResolveSalesReturn,
) -> std::result::Result<SalesReturn, Blocker> {
    let tenant = scope.tenant();
    let company_id = row.company_id;

    let deducted =
        lookup_deducted(tx.sql(), tenant, company_id, row.order_id, row.product_id).await?;
    if deducted.items.is_empty() {
        return Err(not_deducted(row));
    }

    if resolution.location_id.is_none() && row.resolved_location_id.is_none() {
        match row.event_condition.as_deref() {
            Some("damaged") => {
                return Err(Blocker::Exception {
                    code: "damaged_goods",
                    field: "location_id",
                    message: "Goods are marked damaged, so choose a quarantine or scrap location, or dismiss.".into(),
                });
            }
            Some("for_inspection") => {
                return Err(Blocker::Exception {
                    code: "inspection_required",
                    field: "location_id",
                    message:
                        "Goods need inspection, so choose a location after inspecting, or dismiss."
                            .into(),
                });
            }
            _ => {}
        }
    }

    let (item_id, item_sku, material_id, material) =
        resolve_material(tx, scope, row, resolution, &deducted.items).await?;
    let location_id = resolve_location(tx, inventory, scope, row, resolution).await?;
    let unit_id = resolve_unit(
        tx,
        tenant,
        company_id,
        material_id,
        &row.unit_code,
        resolution,
    )
    .await?;

    let delivery_facts = lookup_delivery_facts(
        tx,
        tenant,
        company_id,
        row.order_id,
        row.product_id,
        item_id,
    )
    .await?;
    let full_undo = restore::is_full_undo(
        tx,
        tenant,
        row,
        resolution,
        (material_id, &material),
        item_id,
        unit_id,
    )
    .await?;
    if !full_undo
        && !within_deducted(
            tx,
            row,
            material_id,
            item_id,
            unit_id,
            &delivery_facts,
            None,
            tenant,
        )
        .await?
    {
        return Err(not_deducted(row));
    }
    let effective_at = row.occurred_at.min(SystemTime::now());
    let unit_cost = resolve_cost(
        tx,
        inventory,
        scope,
        company_id,
        material_id,
        row,
        resolution,
        &delivery_facts,
        effective_at,
    )
    .await?;
    let mut context = BTreeMap::new();
    context.insert("shipment".into(), shipment_ref(row));
    let correction_reason = row
        .reason
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Sales return received");
    if full_undo {
        let restored = restore::post(
            tx,
            inventory,
            scope,
            company_id,
            &delivery_facts,
            PostingRequest {
                request_id: row.event_key.clone(),
                evidence: return_evidence(row),
                effective_at: Some(effective_at),
                context,
                reason: Some(correction_reason.to_owned()),
                ..PostingRequest::default()
            },
            &StockLine {
                item_id,
                location_id: Some(location_id),
                observation: Observation::Declared,
                unit_cost: Some(unit_cost),
                ..StockLine::default()
            },
            resolution.unit_cost.is_some() || row.resolved_unit_cost.is_some(),
        )
        .await?;
        return mark_posted(
            tx,
            tenant,
            row,
            Settled {
                transaction_id: restored.transaction_id,
                // Several lots came back, so the return names none of them.
                identity_id: None,
                lot_code: None,
                delivery_transaction_id: Some(restored.delivery_transaction_id),
                item_id,
                item_sku,
                location_id,
                unit_id,
                unit_cost: restored.unit_cost,
            },
        )
        .await;
    }
    let plan = resolve_posting_plan(
        tx,
        tenant,
        company_id,
        material_id,
        &material,
        row,
        resolution,
        &delivery_facts,
        item_id,
        unit_id,
    )
    .await?;

    let quantity = Decimal::from_str(row.quantity.trim())
        .map_err(|_| Blocker::Fatal(invalid("quantity", "must be a positive decimal")))?;
    let (
        kind,
        corrects_transaction_id,
        reason,
        identity_id,
        identity,
        resolved_lot_code,
        delivery_tx_id,
    ) = match plan {
        PostingPlan::Receipt {
            new_identity,
            resolved_lot_code,
        } => (
            TransactionKind::Receipt,
            None,
            None,
            None,
            new_identity,
            resolved_lot_code,
            None,
        ),
        PostingPlan::Correction {
            delivery_tx_id,
            identity_id,
            resolved_lot_code,
        } => (
            TransactionKind::Correction,
            Some(delivery_tx_id),
            Some(correction_reason.to_owned()),
            identity_id,
            None,
            resolved_lot_code,
            Some(delivery_tx_id),
        ),
    };

    let request = PostingRequest {
        request_id: row.event_key.clone(),
        evidence: return_evidence(row),
        effective_at: Some(effective_at),
        context,
        reason,
        corrects_transaction_id,
        lines: vec![StockLine {
            item_id,
            location_id: Some(location_id),
            quantity,
            unit_id,
            observation: Observation::Declared,
            identity_id,
            identity,
            unit_cost: Some(unit_cost),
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
        kind,
        &request,
        None,
        None,
    )
    .await?;

    let saved_identity_id = posted
        .entries
        .iter()
        .find(|entry| entry.role == "stock")
        .and_then(|entry| entry.identity_id);
    mark_posted(
        tx,
        tenant,
        row,
        Settled {
            transaction_id: posted.id,
            identity_id: saved_identity_id,
            lot_code: resolved_lot_code,
            delivery_transaction_id: delivery_tx_id,
            item_id,
            item_sku,
            location_id,
            unit_id,
            unit_cost: unit_cost.to_string(),
        },
    )
    .await
}

/// How a return was settled, as its record keeps it.
struct Settled {
    transaction_id: i64,
    identity_id: Option<i64>,
    lot_code: Option<String>,
    delivery_transaction_id: Option<i64>,
    item_id: i64,
    item_sku: String,
    location_id: i64,
    unit_id: Option<i64>,
    unit_cost: String,
}

async fn mark_posted(
    tx: &mut MutationTransaction<'_>,
    tenant: i64,
    row: &SalesReturn,
    settled: Settled,
) -> std::result::Result<SalesReturn, Blocker> {
    let (company_id, id) = (row.company_id, row.id);
    let old = json!({
        "status": row.status.as_str(),
        "transaction_id": row.transaction_id,
        "exception_code": row.exception_code,
    });
    tx.mutate(move |sql| {
        Box::pin(async move {
            let affected = sql
                .execute(
                    "UPDATE factory_inventory_sales_returns \
                     SET status='posted', transaction_id=$4, identity_id=$5, \
                         delivery_transaction_id=$6, \
                         resolved_item_id=$7, resolved_location_id=$8, resolved_unit_id=$9, \
                         resolved_lot_code=$10, resolved_unit_cost=$11::text::numeric, \
                         exception_code=NULL, exception_message=NULL, updated_at=now() \
                     WHERE tenant_id=$1 AND company_id=$2 AND id=$3 \
                       AND status IN ('pending','exception')",
                    &[
                        &tenant,
                        &company_id,
                        &id,
                        &settled.transaction_id,
                        &settled.identity_id,
                        &settled.delivery_transaction_id,
                        &settled.item_id,
                        &settled.location_id,
                        &settled.unit_id,
                        &settled.lot_code,
                        &settled.unit_cost,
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
                        "transaction_id": settled.transaction_id,
                        "identity_id": settled.identity_id,
                        "sku": settled.item_sku,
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

fn not_deducted(row: &SalesReturn) -> Blocker {
    Blocker::Exception {
        code: "not_deducted",
        field: "sales_return",
        message: format!(
            "This return is more than what is left of the stock deducted for this product on order {}, so nothing is restocked. If a delivery of this order has not posted yet, fix it and retry after it posts. If not, dismiss this return, and record a count if the goods are back on the shelf.",
            row.order_number
        ),
    }
}

fn shipment_ref(row: &SalesReturn) -> String {
    let candidate = format!("return:{}", row.return_number.trim());
    if !row.return_number.trim().is_empty()
        && candidate.chars().count() <= 255
        && !candidate.chars().any(char::is_control)
    {
        candidate
    } else {
        format!("return:{}", row.return_id)
    }
}

fn return_evidence(row: &SalesReturn) -> String {
    match row.reference.as_deref() {
        Some(reference) if !reference.trim().is_empty() => format!(
            "Sales return #{}, order #{}, line {}, ref {}.",
            row.return_number,
            row.order_number,
            row.order_line_number,
            reference.trim()
        ),
        _ => format!(
            "Sales return #{}, order #{}, line {}.",
            row.return_number, row.order_number, row.order_line_number
        ),
    }
}
