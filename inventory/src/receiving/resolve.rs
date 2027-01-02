//! Shared resolution and ledger posting orchestrator for Supply Chain goods
//! receipts and reversals, used by both the queue worker and manual/agent retries.
use super::{
    fetch_on, invalid, lookup,
    reversal::{mark_acknowledged, record_exception, settle_reversal},
    PurchaseReceipt, PurchaseReceiptKind, ResolvePurchaseReceipt, TABLE,
};
use crate::{
    ledger,
    ledger_request::{Observation, PostingRequest, StockLine, TransactionKind},
    money::StockMoney,
    Decimal, Error, Inventory,
};
use bilibi_database::{Change, Error as DbError, MutationTransaction};
use bilibi_ports::PortError;
use bilibi_tenancy::Scope;
use rust_decimal::prelude::FromStr;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{collections::BTreeMap, time::SystemTime};

const PURCHASING_ORDER_LINE_PORT: &str = "supply_chain/purchasing.order_line";

#[derive(Serialize)]
struct OrderLinePortRequest {
    company_id: i64,
    line_id: i64,
}

#[derive(Deserialize)]
struct OrderLinePortResponse {
    external_item_ref: Option<String>,
    unit: String,
    unit_price: String,
    currency_code: String,
}

#[derive(Default)]
pub(super) struct PortFacts {
    pub(super) item_ref: Option<String>,
    pub(super) unit_code: Option<String>,
    pub(super) unit_cost: Option<Decimal>,
    pub(super) currency_code: Option<String>,
    pub(super) unavailable: Option<(&'static str, String)>,
}

impl PortFacts {
    pub(super) fn unit_matches(&self, receipt_unit_code: &str) -> bool {
        self.unit_code
            .as_deref()
            .is_some_and(|code| code.trim().eq_ignore_ascii_case(receipt_unit_code.trim()))
    }

    pub(super) fn matching_unit_cost(&self, receipt_unit_code: &str) -> Option<Decimal> {
        self.unit_matches(receipt_unit_code)
            .then_some(self.unit_cost)
            .flatten()
    }

    pub(super) fn matching_currency_code(&self, receipt_unit_code: &str) -> Option<&str> {
        self.unit_matches(receipt_unit_code)
            .then_some(self.currency_code.as_deref())
            .flatten()
    }
}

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
                field: "location_id",
                message: error.to_string(),
            },
            Error::ConversionNotFound => Self::Exception {
                code: "unit_unresolved",
                field: "unit_id",
                message: error.to_string(),
            },
            Error::InsufficientStock
            | Error::InsufficientIdentityStock
            | Error::InsufficientUnidentifiedStock => Self::Exception {
                code: "insufficient_stock",
                field: "purchase_receipt",
                message: "Stock from this receipt was already used or moved, so reversing it would go negative.".into(),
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
                field: fields.first().map(|f| f.field).unwrap_or("purchase_receipt"),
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
    row: &PurchaseReceipt,
) -> WorkerOutcome {
    let resolution = ResolvePurchaseReceipt::default();
    match try_settle(tx, inventory, scope, row, &resolution, true).await {
        Ok(_) => WorkerOutcome::Settled,
        Err(Blocker::Retry(reason)) => WorkerOutcome::Retry(reason),
        Err(Blocker::Fatal(error)) => WorkerOutcome::Error(error),
        Err(Blocker::Exception { code, message, .. }) => {
            // Defensive fallback: try_settle records exceptions directly when persist_exception=true.
            match record_exception(tx, scope.tenant(), row, code, &message, None).await {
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
    row: &PurchaseReceipt,
    resolution: &ResolvePurchaseReceipt,
) -> Result<PurchaseReceipt, Error> {
    match try_settle(tx, inventory, scope, row, resolution, false).await {
        Ok(saved) => Ok(saved),
        Err(Blocker::Retry(reason)) => Err(invalid("purchase_receipt", reason)),
        Err(Blocker::Exception { field, message, .. }) => Err(invalid(field, message)),
        Err(Blocker::Fatal(error)) => Err(error),
    }
}

async fn try_settle(
    tx: &mut MutationTransaction<'_>,
    inventory: &Inventory,
    scope: &Scope,
    row: &PurchaseReceipt,
    resolution: &ResolvePurchaseReceipt,
    persist_exception: bool,
) -> std::result::Result<PurchaseReceipt, Blocker> {
    match row.kind {
        PurchaseReceiptKind::Receipt => {
            settle_receipt(tx, inventory, scope, row, resolution, persist_exception).await
        }
        PurchaseReceiptKind::Reversal | PurchaseReceiptKind::Return => {
            settle_reversal(tx, inventory, scope, row, persist_exception).await
        }
    }
}

async fn settle_receipt(
    tx: &mut MutationTransaction<'_>,
    inventory: &Inventory,
    scope: &Scope,
    row: &PurchaseReceipt,
    resolution: &ResolvePurchaseReceipt,
    persist_exception: bool,
) -> std::result::Result<PurchaseReceipt, Blocker> {
    let received_qty = Decimal::from_str(row.received_quantity.trim())
        .map_err(|_| Blocker::Fatal(invalid("received_quantity", "must be a decimal")))?;
    if received_qty <= Decimal::ZERO {
        return mark_acknowledged(tx, scope.tenant(), row, None)
            .await
            .map_err(Blocker::Fatal);
    }

    let port = maybe_fetch_order_line(tx, inventory, scope, row, resolution).await?;
    let outcome = execute_receipt_posting(tx, inventory, scope, row, resolution, &port).await;
    match outcome {
        Ok(saved) => Ok(saved),
        Err(Blocker::Exception { code, message, .. }) if persist_exception => {
            record_exception(tx, scope.tenant(), row, code, &message, Some(&port))
                .await
                .map_err(Blocker::Fatal)
        }
        Err(other) => Err(other),
    }
}

async fn maybe_fetch_order_line(
    tx: &MutationTransaction<'_>,
    inventory: &Inventory,
    scope: &Scope,
    row: &PurchaseReceipt,
    resolution: &ResolvePurchaseReceipt,
) -> std::result::Result<PortFacts, Blocker> {
    let has_item = resolution.item_id.is_some()
        || row.resolved_item_id.is_some()
        || row.event_item_id.is_some()
        || row.event_item_ref.is_some();
    let has_cost = resolution.unit_cost.is_some()
        || row.resolved_unit_cost.is_some()
        || row.event_unit_cost.is_some();
    if has_item && has_cost {
        return Ok(PortFacts::default());
    }
    let req = OrderLinePortRequest {
        company_id: row.company_id,
        line_id: row.order_line_id,
    };
    match inventory
        .ports
        .call::<_, OrderLinePortResponse>(tx.sql(), scope, PURCHASING_ORDER_LINE_PORT, &req)
        .await
    {
        Ok(line) => {
            let item_ref = line
                .external_item_ref
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned);
            let unit_code = Some(line.unit.trim().to_owned()).filter(|value| !value.is_empty());
            let unit_cost = Decimal::from_str(line.unit_price.trim())
                .ok()
                .map(|d| d.normalize())
                .filter(|cost| *cost >= Decimal::ZERO);
            let currency_code = Some(line.currency_code.trim().to_uppercase())
                .filter(|code| code.len() == 3 && code.bytes().all(|b| b.is_ascii_uppercase()));
            Ok(PortFacts {
                item_ref,
                unit_code,
                unit_cost,
                currency_code,
                unavailable: None,
            })
        }
        Err(PortError::Unavailable(_)) => Ok(PortFacts {
            unavailable: Some((
                "purchasing_unavailable",
                "Purchasing order-line lookup is unavailable; assign the item and cost manually to post.".into(),
            )),
            ..PortFacts::default()
        }),
        Err(PortError::Refused(DbError::Forbidden)) => Ok(PortFacts {
            unavailable: Some((
                "purchasing_forbidden",
                "Purchasing read permission is needed to look up the order line, or assign the item and cost manually.".into(),
            )),
            ..PortFacts::default()
        }),
        Err(PortError::Refused(DbError::NotFound)) => Ok(PortFacts {
            unavailable: Some((
                "order_line_not_found",
                format!(
                    "Purchase order #{} line {} was not found; assign the item and cost manually.",
                    row.order_number.expect("Receiving document"), row.order_line_number.expect("Receiving document")
                ),
            )),
            ..PortFacts::default()
        }),
        Err(PortError::Refused(DbError::Conflict)) => Err(Blocker::Retry("purchasing_conflict")),
        Err(error) => Ok(PortFacts {
            unavailable: Some((
                "purchasing_unavailable",
                format!("Could not read purchase order line: {error}"),
            )),
            ..PortFacts::default()
        }),
    }
}

async fn execute_receipt_posting(
    tx: &mut MutationTransaction<'_>,
    inventory: &Inventory,
    scope: &Scope,
    row: &PurchaseReceipt,
    resolution: &ResolvePurchaseReceipt,
    port: &PortFacts,
) -> std::result::Result<PurchaseReceipt, Blocker> {
    let tenant = scope.tenant();
    let company_id = row.company_id;

    let (item_id, item_sku, item_currency, material_id, material) =
        lookup::resolve_material(tx, scope, row, resolution, port).await?;
    let location_id = lookup::resolve_location(tx, inventory, scope, row, resolution).await?;
    let unit_id = lookup::resolve_unit(
        tx,
        tenant,
        company_id,
        material_id,
        &row.unit_code,
        resolution,
        row,
    )
    .await?;
    let money = StockMoney::load(tx.sql(), &inventory.currencies, scope, company_id)
        .await
        .map_err(Blocker::from)?;
    let (unit_cost, extended_cost, saved_unit_cost) = lookup::resolve_cost(
        tx,
        tenant,
        item_id,
        unit_id.unwrap_or(material.native_unit.id),
        row,
        port,
        resolution,
        &item_currency,
        &money,
    )
    .await?;
    let (identity, resolved_lot_code) = lookup::resolve_lot(
        tx,
        tenant,
        company_id,
        material_id,
        &material,
        row,
        resolution,
    )
    .await?;

    let quantity = Decimal::from_str(row.received_quantity.trim())
        .map_err(|_| Blocker::Fatal(invalid("received_quantity", "must be a positive decimal")))?;
    let (effective_at, dated_now) = crate::posting_cost::open_period_or_now(
        tx.sql(),
        &inventory.settings,
        scope,
        company_id,
        row.posted_at.min(SystemTime::now()),
        row.status == super::PurchaseReceiptStatus::Exception,
    )
    .await
    .map_err(Blocker::from)?;
    let mut evidence = receipt_evidence(row);
    if dated_now {
        evidence.push_str(" Dated when recorded because its period was closed.");
    }
    let mut context = BTreeMap::new();
    context.insert("shipment".into(), shipment_ref(row));
    let request = PostingRequest {
        request_id: row.event_key.clone(),
        evidence,
        effective_at: Some(effective_at),
        context,
        lines: vec![StockLine {
            item_id,
            location_id: Some(location_id),
            quantity,
            unit_id,
            observation: Observation::Declared,
            identity,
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
        TransactionKind::Receipt,
        &request,
        None,
        None,
    )
    .await?;

    let identity_id = posted
        .entries
        .iter()
        .find(|entry| entry.role == "stock")
        .and_then(|entry| entry.identity_id);
    let transaction_id = posted.id;
    let saved_port_item_ref = port.item_ref.clone().or_else(|| row.event_item_ref.clone());
    let saved_port_cost = port
        .matching_unit_cost(&row.unit_code)
        .map(|d| d.to_string())
        .or_else(|| row.event_unit_cost.clone());
    let saved_port_cur = port
        .matching_currency_code(&row.unit_code)
        .map(str::to_owned)
        .or_else(|| row.event_currency_code.clone());
    let resolved_cost_str = saved_unit_cost.map(|d| d.to_string());
    let id = row.id;
    let old = json!({
        "status": row.status.as_str(),
        "transaction_id": row.transaction_id,
        "exception_code": row.exception_code,
    });
    let sku_log = item_sku.clone();
    tx.mutate(move |sql| {
        Box::pin(async move {
            let affected = sql
                .execute(
                    "UPDATE factory_inventory_purchase_receipts \
                     SET status='posted', transaction_id=$4, identity_id=$5, \
                         resolved_item_id=$6, resolved_location_id=$7, resolved_unit_id=$8, \
                         resolved_lot_code=$9, resolved_unit_cost=$10::text::numeric, \
                         event_item_ref=COALESCE(event_item_ref,$11), \
                         event_unit_cost=COALESCE(event_unit_cost,$12::text::numeric), \
                         event_currency_code=COALESCE(event_currency_code,$13), \
                         exception_code=NULL, exception_message=NULL, updated_at=now() \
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
                        &resolved_lot_code,
                        &resolved_cost_str,
                        &saved_port_item_ref,
                        &saved_port_cost,
                        &saved_port_cur,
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
                        "sku": sku_log,
                    }),
                }],
            ))
        })
    })
    .await?;

    super::returns::retry_waiting(tx, inventory, tenant, row).await?;
    fetch_on(tx.sql(), tenant, company_id, id, false)
        .await
        .map_err(Blocker::Fatal)
}

pub(super) fn shipment_ref(row: &PurchaseReceipt) -> String {
    match row.supplier_reference.as_deref() {
        Some(reference)
            if !reference.trim().is_empty()
                && reference.chars().count() <= 255
                && !reference.chars().any(char::is_control) =>
        {
            reference.trim().to_owned()
        }
        _ => format!("receipt:{}", row.receipt_number),
    }
}

pub(super) fn receipt_evidence(row: &PurchaseReceipt) -> String {
    match row.supplier_reference.as_deref() {
        Some(reference) if !reference.trim().is_empty() => format!(
            "Goods receipt #{}, PO #{}, line {}, ref {}.",
            row.receipt_number,
            row.order_number.expect("Receiving document"),
            row.order_line_number.expect("Receiving document"),
            reference.trim()
        ),
        _ => format!(
            "Goods receipt #{}, PO #{}, line {}.",
            row.receipt_number,
            row.order_number.expect("Receiving document"),
            row.order_line_number.expect("Receiving document")
        ),
    }
}
