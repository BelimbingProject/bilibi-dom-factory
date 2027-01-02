//! Stock additions and reversal corrections from Supply Chain goods receipts.
//!
//! Supply Chain Receiving publishes `supply_chain/receiving.goods_received` and
//! `supply_chain/receiving.receipt_reversed` (version 1), one event per receipt
//! line. This module subscribes by event name and enriches missing item, unit or
//! cost facts through the optional `supply_chain/purchasing.order_line` port.
//! Unresolved lines land in `factory_inventory_purchase_receipts` as visible
//! exceptions rather than being dropped or guessed.
use crate::{
    access, agent_operations, contributions, settings, Decimal, Error, FieldError, Inventory,
    Material,
};
use bilibi_authz::SystemScope;
use bilibi_database::{Change, Db, MutationTransaction};
use bilibi_events::{Event, Handoff, On, Subscribe, Subscriber, SubscriberFuture, SUBSCRIBERS};
use bilibi_module_registry::{Contribution, Provenance};
use bilibi_queue::{HandlerBinding, Worker as QueueWorker, HANDLERS, WORKERS};
use bilibi_tenancy::Scope;
use serde_json::{json, Value};
use std::time::SystemTime;
use tokio_postgres::{Row, Transaction};

mod accept;
mod lookup;
mod posting;
mod resolve;
mod returns;
mod reversal;

pub(crate) use posting::worker_service;

pub const GOODS_RECEIVED_EVENT: &str = "supply_chain/receiving.goods_received";
pub const RECEIPT_REVERSED_EVENT: &str = "supply_chain/receiving.receipt_reversed";
const GOODS_RETURNED_EVENT: &str = "supply_chain/purchasing.goods_returned";
pub const SUBSCRIBER: &str = "factory/inventory.purchase_receipts";
pub const WORKER_ID: &str = "factory/inventory/purchase-receipt";
pub(crate) const WORKER_SERVICE: &str = "factory/inventory.purchase_receipt";
pub(crate) const TABLE: &str = "factory_inventory_purchase_receipts";

inventory::submit! { Contribution::new(SUBSCRIBERS, SUBSCRIBER, Provenance { module: "factory/inventory", source: file!(), line: line!() }, &Subscriber {
    events: &[
        On { event: GOODS_RECEIVED_EVENT, versions: &[1] },
        On { event: RECEIPT_REVERSED_EVENT, versions: &[1] },
    ],
    handler: &PurchaseReceipts,
}) }
// A publisher without goods_returned switches off its whole subscription.
// Keep Receiving live when Purchasing is still on an earlier release.
inventory::submit! { Contribution::new(SUBSCRIBERS, "factory/inventory.purchase_returns", Provenance { module: "factory/inventory", source: file!(), line: line!() }, &Subscriber {
    events: &[On { event: GOODS_RETURNED_EVENT, versions: &[1] }],
    handler: &PurchaseReceipts,
}) }
inventory::submit! { Contribution::new(WORKERS, WORKER_ID, Provenance { module: "factory/inventory", source: file!(), line: line!() }, &QueueWorker {
    max_attempts: 100,
    validate: receipt_arguments,
}) }
inventory::submit! { Contribution::new(HANDLERS, WORKER_ID, Provenance { module: "factory/inventory", source: file!(), line: line!() }, &HandlerBinding {
    service: WORKER_SERVICE,
    capability: contributions::CONFIGURATION_MANAGE,
}) }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PurchaseReceiptKind {
    Receipt,
    Reversal,
    Return,
}

impl PurchaseReceiptKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Receipt => "receipt",
            Self::Reversal => "reversal",
            Self::Return => "return",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "receipt" => Some(Self::Receipt),
            "reversal" => Some(Self::Reversal),
            "return" => Some(Self::Return),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PurchaseReceiptStatus {
    Pending,
    Posted,
    Exception,
    Acknowledged,
    Cancelled,
}

impl PurchaseReceiptStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Posted => "posted",
            Self::Exception => "exception",
            Self::Acknowledged => "acknowledged",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "pending" => Some(Self::Pending),
            "posted" => Some(Self::Posted),
            "exception" => Some(Self::Exception),
            "acknowledged" => Some(Self::Acknowledged),
            "cancelled" => Some(Self::Cancelled),
            _ => None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct PurchaseReceipt {
    pub id: i64,
    pub company_id: i64,
    pub event_key: String,
    pub kind: PurchaseReceiptKind,
    pub status: PurchaseReceiptStatus,
    pub posting_id: Option<i64>,
    pub posted_at: SystemTime,
    pub receipt_id: i64,
    pub receipt_number: i64,
    pub receipt_line_id: i64,
    pub line_number: Option<i32>,
    pub order_id: i64,
    pub order_number: Option<i64>,
    pub order_line_id: i64,
    pub order_line_number: Option<i32>,
    pub supplier_id: Option<i64>,
    pub reverses_receipt_id: Option<i64>,
    pub reason: Option<String>,
    pub received_on: Option<String>,
    pub supplier_reference: Option<String>,
    pub notes: Option<String>,
    pub description: String,
    pub unit_code: String,
    pub ordered_quantity: Option<String>,
    pub received_quantity: String,
    pub rejected_quantity: String,
    pub rejection_reason: Option<String>,
    pub event_item_id: Option<i64>,
    pub event_item_ref: Option<String>,
    pub event_location_code: Option<String>,
    pub event_lot_code: Option<String>,
    pub event_unit_cost: Option<String>,
    pub event_currency_code: Option<String>,
    pub resolved_item_id: Option<i64>,
    pub resolved_location_id: Option<i64>,
    pub resolved_unit_id: Option<i64>,
    pub resolved_lot_code: Option<String>,
    pub resolved_unit_cost: Option<String>,
    pub exception_code: Option<String>,
    pub exception_message: Option<String>,
    pub transaction_id: Option<i64>,
    pub identity_id: Option<i64>,
    pub reverses_purchase_receipt_id: Option<i64>,
    pub created_at: SystemTime,
    pub updated_at: SystemTime,
}

impl PurchaseReceipt {
    pub(crate) fn document(&self) -> String {
        let kind = match self.kind {
            PurchaseReceiptKind::Receipt => "Receipt",
            PurchaseReceiptKind::Reversal => "Reversal",
            PurchaseReceiptKind::Return => "Purchase return",
        };
        let number = self.receipt_number;
        match self.line_number {
            Some(line) => format!("{kind} #{number} · Line {line}"),
            None => format!("{kind} #{number}"),
        }
    }

    pub(crate) fn moves_stock(&self) -> bool {
        self.kind == PurchaseReceiptKind::Receipt
            && self
                .received_quantity
                .trim()
                .parse::<Decimal>()
                .is_ok_and(|quantity| quantity > Decimal::ZERO)
    }
}

#[derive(Clone, Debug, Default)]
pub struct ResolvePurchaseReceipt {
    pub item_id: Option<i64>,
    pub location_id: Option<i64>,
    pub unit_id: Option<i64>,
    pub lot_code: Option<String>,
    pub unit_cost: Option<Decimal>,
}

fn receipt_arguments(args: Value) -> bilibi_database::Result<Value> {
    if args.as_object().is_some_and(|object| {
        object.len() == 1
            && object
                .get("purchase_receipt_id")
                .and_then(Value::as_i64)
                .is_some_and(|id| id > 0)
    }) {
        Ok(args)
    } else {
        Err(bilibi_database::Error::Invalid)
    }
}

struct PurchaseReceipts;

impl Subscribe for PurchaseReceipts {
    fn handle<'a>(
        &'a self,
        tx: &'a Transaction<'_>,
        scope: &'a SystemScope,
        event: &'a Event,
    ) -> SubscriberFuture<'a> {
        Box::pin(async move {
            let inventory =
                agent_operations::inventory().map_err(|_| bilibi_database::Error::Internal)?;
            inventory
                .accept_receiving_event(tx, scope.tenant(), event)
                .await
                .map_err(database_error)
        })
    }

    fn handoff(&self, _event: &Event, changes: &[Change]) -> Option<Handoff> {
        let id = changes.iter().find_map(|change| {
            (change.kind == TABLE)
                .then(|| {
                    change
                        .new
                        .get("purchase_receipt_id")
                        .and_then(Value::as_i64)
                })
                .flatten()
                .filter(|id| *id > 0)
        })?;
        Some(Handoff {
            worker: WORKER_ID,
            principal: contributions::DELIVERY_PRINCIPAL,
            args: json!({ "purchase_receipt_id": id }),
        })
    }
}

fn database_error(error: Error) -> bilibi_database::Error {
    match error {
        Error::Access(error) => error,
        Error::CompanyNotFound => bilibi_database::Error::NotFound,
        Error::CompanyArchived => bilibi_database::Error::Conflict,
        _ => bilibi_database::Error::Invalid,
    }
}

pub(crate) const COLUMNS: &str = "id,company_id,event_key,kind,status,posting_id,posted_at,\
    receipt_id,receipt_number,receipt_line_id,line_number,order_id,order_number,order_line_id,\
    order_line_number,supplier_id,reverses_receipt_id,reason,to_char(received_on,'YYYY-MM-DD') AS received_on,\
    supplier_reference,notes,description,unit_code,ordered_quantity::text AS ordered_quantity,\
    received_quantity::text AS received_quantity,rejected_quantity::text AS rejected_quantity,\
    rejection_reason,event_item_id,event_item_ref,event_location_code,event_lot_code,\
    event_unit_cost::text AS event_unit_cost,event_currency_code,resolved_item_id,\
    resolved_location_id,resolved_unit_id,resolved_lot_code,resolved_unit_cost::text AS resolved_unit_cost,\
    exception_code,exception_message,transaction_id,identity_id,reverses_purchase_receipt_id,\
    created_at,updated_at";

pub(crate) fn read_row(row: &Row) -> Result<PurchaseReceipt, Error> {
    let kind_str: &str = row.get("kind");
    let status_str: &str = row.get("status");
    Ok(PurchaseReceipt {
        id: row.get("id"),
        company_id: row.get("company_id"),
        event_key: row.get("event_key"),
        kind: PurchaseReceiptKind::parse(kind_str).ok_or(bilibi_database::Error::Invalid)?,
        status: PurchaseReceiptStatus::parse(status_str).ok_or(bilibi_database::Error::Invalid)?,
        posting_id: row.get("posting_id"),
        posted_at: row.get("posted_at"),
        receipt_id: row.get("receipt_id"),
        receipt_number: row.get("receipt_number"),
        receipt_line_id: row.get("receipt_line_id"),
        line_number: row.get("line_number"),
        order_id: row.get("order_id"),
        order_number: row.get("order_number"),
        order_line_id: row.get("order_line_id"),
        order_line_number: row.get("order_line_number"),
        supplier_id: row.get("supplier_id"),
        reverses_receipt_id: row.get("reverses_receipt_id"),
        reason: row.get("reason"),
        received_on: row.get("received_on"),
        supplier_reference: row.get("supplier_reference"),
        notes: row.get("notes"),
        description: row.get("description"),
        unit_code: row.get("unit_code"),
        ordered_quantity: row.get("ordered_quantity"),
        received_quantity: row.get("received_quantity"),
        rejected_quantity: row.get("rejected_quantity"),
        rejection_reason: row.get("rejection_reason"),
        event_item_id: row.get("event_item_id"),
        event_item_ref: row.get("event_item_ref"),
        event_location_code: row.get("event_location_code"),
        event_lot_code: row.get("event_lot_code"),
        event_unit_cost: row.get("event_unit_cost"),
        event_currency_code: row.get("event_currency_code"),
        resolved_item_id: row.get("resolved_item_id"),
        resolved_location_id: row.get("resolved_location_id"),
        resolved_unit_id: row.get("resolved_unit_id"),
        resolved_lot_code: row.get("resolved_lot_code"),
        resolved_unit_cost: row.get("resolved_unit_cost"),
        exception_code: row.get("exception_code"),
        exception_message: row.get("exception_message"),
        transaction_id: row.get("transaction_id"),
        identity_id: row.get("identity_id"),
        reverses_purchase_receipt_id: row.get("reverses_purchase_receipt_id"),
        created_at: row.get("created_at"),
        updated_at: row.get("updated_at"),
    })
}

pub(crate) async fn get_on(
    client: &(impl tokio_postgres::GenericClient + Sync),
    scope: &Scope,
    company_id: i64,
    id: i64,
) -> Result<PurchaseReceipt, Error> {
    access::valuation(client, scope, company_id).await?;
    fetch_on(client, scope.tenant(), company_id, id, false).await
}

pub(crate) async fn fetch_on(
    client: &(impl tokio_postgres::GenericClient + Sync),
    tenant: i64,
    company_id: i64,
    id: i64,
    lock: bool,
) -> Result<PurchaseReceipt, Error> {
    let sql = format!(
        "SELECT {COLUMNS} FROM {TABLE} WHERE tenant_id=$1 AND company_id=$2 AND id=$3{}",
        if lock { " FOR UPDATE" } else { "" }
    );
    let row = client
        .query_opt(&sql, &[&tenant, &company_id, &id])
        .await?
        .ok_or(Error::TransactionNotFound)?;
    read_row(&row)
}

const RECEIPT_MATCH: &str = "tenant_id=$1 AND company_id=$2 AND ($3::text IS NULL OR status=$3) AND ($4 = '' OR strpos(lower(receipt_number::text), $4) > 0 OR strpos(lower(order_number::text), $4) > 0 OR strpos(lower(description), $4) > 0 OR strpos(lower(COALESCE(event_item_ref,'')), $4) > 0 OR strpos(lower(COALESCE(exception_message,'')), $4) > 0 OR strpos(lower(COALESCE(supplier_reference,'')), $4) > 0)";

// A search result must not reveal a price or private note by matching it.
const RECEIPT_MATCH_UNPRICED: &str = "tenant_id=$1 AND company_id=$2 AND ($3::text IS NULL OR status=$3) AND ($4 = '' OR strpos(receipt_number::text,$4)>0 OR strpos(order_number::text,$4)>0 OR strpos(lower(description),$4)>0 OR strpos(lower(event_item_ref),$4)>0)";

pub(crate) async fn list_on(
    client: &(impl tokio_postgres::GenericClient + Sync),
    scope: &Scope,
    company_id: i64,
    status: Option<&str>,
    requested_limit: Option<i64>,
) -> Result<Vec<PurchaseReceipt>, Error> {
    let limit = crate::limit(requested_limit)?;
    Ok(list_page(client, scope, company_id, status, "", limit, 0)
        .await?
        .0)
}

/// One page of receipt lines, newest first. `search` matches the receipt
/// number, order number, description, item reference, supplier reference or
/// exception message. The count is every match, not only this page.
pub(crate) async fn list_page(
    client: &(impl tokio_postgres::GenericClient + Sync),
    scope: &Scope,
    company_id: i64,
    status: Option<&str>,
    search: &str,
    limit: i64,
    offset: i64,
) -> Result<(Vec<PurchaseReceipt>, u64), Error> {
    access::valuation(client, scope, company_id).await?;
    receipt_rows(
        client,
        scope,
        company_id,
        status,
        search,
        (limit, offset),
        true,
    )
    .await
}

fn receipt_filter(
    status: Option<&str>,
    search: &str,
    priced: bool,
) -> Result<(&'static str, Option<&'static str>, String), Error> {
    let status = match status.map(str::trim).filter(|value| !value.is_empty()) {
        None => None,
        Some(value) => Some(
            PurchaseReceiptStatus::parse(value)
                .ok_or_else(|| invalid("status", "is invalid"))?
                .as_str(),
        ),
    };
    Ok((
        if priced {
            RECEIPT_MATCH
        } else {
            RECEIPT_MATCH_UNPRICED
        },
        status,
        crate::needle(search),
    ))
}

async fn receipt_count(
    client: &(impl tokio_postgres::GenericClient + Sync),
    scope: &Scope,
    company_id: i64,
    status: Option<&str>,
    search: &str,
    priced: bool,
) -> Result<u64, Error> {
    let (filter, status, search) = receipt_filter(status, search, priced)?;
    let total: i64 = client
        .query_one(
            &format!("SELECT count(*) FROM {TABLE} WHERE {filter}"),
            &[&scope.tenant(), &company_id, &status, &search],
        )
        .await?
        .get(0);
    Ok(total.max(0) as u64)
}

async fn receipt_rows(
    client: &(impl tokio_postgres::GenericClient + Sync),
    scope: &Scope,
    company_id: i64,
    status: Option<&str>,
    search: &str,
    (limit, offset): (i64, i64),
    priced: bool,
) -> Result<(Vec<PurchaseReceipt>, u64), Error> {
    let limit = limit.clamp(1, crate::MAXIMUM_LIMIT);
    let offset = offset.max(0);
    let (filter, status, search) = receipt_filter(status, search, priced)?;
    let tenant = scope.tenant();
    let total: i64 = client
        .query_one(
            &format!("SELECT count(*) FROM {TABLE} WHERE {filter}"),
            &[&tenant, &company_id, &status, &search],
        )
        .await?
        .get(0);
    let rows = client
        .query(
            &format!(
                "SELECT {COLUMNS} FROM {TABLE} WHERE {filter} ORDER BY id DESC LIMIT $5 OFFSET $6"
            ),
            &[&tenant, &company_id, &status, &search, &limit, &offset],
        )
        .await?;
    let mut rows = rows.iter().map(read_row).collect::<Result<Vec<_>, _>>()?;
    if !priced {
        for row in &mut rows {
            row.event_unit_cost = None;
            row.resolved_unit_cost = None;
            row.event_currency_code = None;
            row.supplier_reference = None;
            row.notes = None;
            row.reason = None;
            row.rejection_reason = None;
            row.exception_message = (row.status == PurchaseReceiptStatus::Exception).then(|| {
                receipt_reason(
                    row.exception_code.as_deref().unwrap_or_default(),
                    row.event_item_ref.as_deref(),
                )
            });
        }
    }
    Ok((rows, total.max(0) as u64))
}

/// For readers without valuation access, name the order code without quoting
/// the raw error. The catalogue may have changed since the last attempt.
pub(crate) fn receipt_reason(code: &str, sku: Option<&str>) -> String {
    match (code, sku) {
        ("item_unresolved", Some(sku)) => format!("No material matched SKU {sku}."),
        ("item_unresolved", None) => "No material matched the order line.".into(),
        ("material_not_found", Some(sku)) => format!("Item {sku} was not a stocked material."),
        ("material_retired", Some(sku)) => format!("Material {sku} was retired."),
        _ => receipt_action(code).to_owned(),
    }
}

pub(crate) fn receipt_action(code: &str) -> &'static str {
    match code {
        "location_unresolved" => "Check the receiving location.",
        "material_retired" | "item_unresolved" | "material_unresolved" => {
            "Check the material code."
        }
        "unit_unresolved" => "Check the unit on the receipt.",
        "lot_conflict" | "lot_invalid" | "lot_not_tracked" => "Check the lot code.",
        "return_unmatched" => "Check the receipts for this purchase return.",
        "return_ambiguous" => "Ask Finance to match the return to the receipts.",
        "insufficient_stock" => "Check the stock left from this receipt.",
        _ => "Ask Finance to check the receipt.",
    }
}

pub(crate) async fn retry_on(
    tx: &mut MutationTransaction<'_>,
    inventory: &Inventory,
    scope: &Scope,
    company_id: i64,
    id: i64,
    resolution: &ResolvePurchaseReceipt,
) -> Result<PurchaseReceipt, Error> {
    access::priced_exception_writable(tx.sql(), scope, company_id).await?;
    let row = fetch_on(tx.sql(), scope.tenant(), company_id, id, true).await?;
    if row.moves_stock() {
        access::stock_writable(tx.sql(), scope, company_id).await?;
    }
    if !matches!(
        row.status,
        PurchaseReceiptStatus::Exception | PurchaseReceiptStatus::Pending
    ) {
        return Err(invalid(
            "purchase_receipt",
            "has already been settled and cannot be retried",
        ));
    }
    resolve::retry(tx, inventory, scope, &row, resolution).await
}

pub(crate) async fn acknowledge_on(
    tx: &mut MutationTransaction<'_>,
    scope: &Scope,
    company_id: i64,
    id: i64,
    reason: &str,
) -> Result<PurchaseReceipt, Error> {
    access::priced_exception_writable(tx.sql(), scope, company_id).await?;
    let reason = reason.trim();
    if reason.is_empty() {
        return Err(invalid("reason", "can't be blank"));
    }
    if reason.chars().count() > 500 {
        return Err(invalid("reason", "should be at most 500 character(s)"));
    }
    let row = fetch_on(tx.sql(), scope.tenant(), company_id, id, true).await?;
    if row.status != PurchaseReceiptStatus::Exception {
        return Err(invalid(
            "purchase_receipt",
            "is not an exception and cannot be dismissed",
        ));
    }
    let tenant = scope.tenant();
    let old = json!({
        "status": row.status.as_str(),
        "exception_code": row.exception_code,
        "exception_message": row.exception_message,
    });
    let reason_owned = reason.to_owned();
    tx.mutate(move |sql| {
        Box::pin(async move {
            let affected = sql
                .execute(
                    "UPDATE factory_inventory_purchase_receipts \
                     SET status='acknowledged', exception_message=$4, updated_at=now() \
                     WHERE tenant_id=$1 AND company_id=$2 AND id=$3 AND status='exception'",
                    &[&tenant, &company_id, &id, &reason_owned],
                )
                .await?;
            if affected != 1 {
                return Err(bilibi_database::Error::Conflict);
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

impl Inventory {
    /// Reads the company's effective default purchase receiving location code, if configured.
    pub async fn receiving_location(
        &self,
        db: &Db,
        scope: &Scope,
        company_id: i64,
    ) -> Result<Option<String>, Error> {
        let client = db.get().await.map_err(bilibi_database::Error::from)?;
        access::readable(&**client, scope, company_id).await?;
        settings::read_location_setting(
            &**client,
            &self.settings,
            scope,
            company_id,
            contributions::RECEIVING_LOCATION_KEY,
        )
        .await
    }

    /// Saves the company's default purchase receiving location code. Empty clears it.
    pub async fn configure_receiving_location(
        &self,
        db: &mut Db,
        scope: &Scope,
        company_id: i64,
        code: Option<&str>,
    ) -> Result<Option<String>, Error> {
        let client = db.get_mut().await.map_err(bilibi_database::Error::from)?;
        let mut tx = self
            .mutations
            .begin(
                client,
                scope.mutation_context("factory.inventory.configure_receiving_location"),
            )
            .await?;
        match self
            .save_stock_location(
                &mut tx,
                scope,
                company_id,
                contributions::RECEIVING_LOCATION_KEY,
                code,
            )
            .await
        {
            Ok(saved) => {
                tx.commit().await?;
                Ok(saved)
            }
            Err(error) => {
                tx.rollback().await?;
                Err(error)
            }
        }
    }

    /// Hide prices and private notes from stock posters without valuation access.
    pub(crate) async fn stock_receipts_page(
        &self,
        db: &Db,
        scope: &Scope,
        company: i64,
        status: Option<&str>,
        search: &str,
        page: (i64, i64),
    ) -> Result<(Vec<PurchaseReceipt>, u64), Error> {
        let client = db.get().await.map_err(bilibi_database::Error::from)?;
        access::readable(&**client, scope, company).await?;
        let priced = access::show_costs(&**client, scope).await?;
        if !priced {
            access::readable_for(&**client, scope, company, contributions::STOCK_POST).await?;
        }
        receipt_rows(&**client, scope, company, status, search, page, priced).await
    }

    /// The number of purchase receipt lines matching a status and search,
    /// without reading any rows, for the Stock tab counts.
    pub(crate) async fn stock_receipts_count(
        &self,
        db: &Db,
        scope: &Scope,
        company: i64,
        status: Option<&str>,
        search: &str,
    ) -> Result<u64, Error> {
        let client = db.get().await.map_err(bilibi_database::Error::from)?;
        access::readable(&**client, scope, company).await?;
        let priced = access::show_costs(&**client, scope).await?;
        if !priced {
            access::readable_for(&**client, scope, company, contributions::STOCK_POST).await?;
        }
        receipt_count(&**client, scope, company, status, search, priced).await
    }

    /// One page of purchase receipt lines. `search` matches number, order,
    /// description, item reference, supplier reference or exception text. The
    /// count is every match.
    pub async fn list_purchase_receipts_page(
        &self,
        db: &Db,
        scope: &Scope,
        company_id: i64,
        status: Option<&str>,
        search: &str,
        limit: i64,
        offset: i64,
    ) -> Result<(Vec<PurchaseReceipt>, u64), Error> {
        let client = db.get().await.map_err(bilibi_database::Error::from)?;
        list_page(&**client, scope, company_id, status, search, limit, offset).await
    }

    /// Lists incoming purchase receipt lines (newest first), optionally filtered by status.
    pub async fn list_purchase_receipts(
        &self,
        db: &Db,
        scope: &Scope,
        company_id: i64,
        status: Option<&str>,
        limit: Option<i64>,
    ) -> Result<Vec<PurchaseReceipt>, Error> {
        let client = db.get().await.map_err(bilibi_database::Error::from)?;
        list_on(&**client, scope, company_id, status, limit).await
    }

    /// Reads one purchase receipt line or exception.
    pub async fn get_purchase_receipt(
        &self,
        db: &Db,
        scope: &Scope,
        company_id: i64,
        id: i64,
    ) -> Result<PurchaseReceipt, Error> {
        let client = db.get().await.map_err(bilibi_database::Error::from)?;
        get_on(&**client, scope, company_id, id).await
    }

    /// Retries a pending or exception purchase receipt line with optional resolution overrides.
    pub async fn retry_purchase_receipt(
        &self,
        db: &mut Db,
        scope: &Scope,
        company_id: i64,
        id: i64,
        resolution: &ResolvePurchaseReceipt,
    ) -> Result<PurchaseReceipt, Error> {
        let client = db.get_mut().await.map_err(bilibi_database::Error::from)?;
        let mut tx = self
            .mutations
            .begin(
                client,
                scope.mutation_context("factory.inventory.retry_purchase_receipt"),
            )
            .await?;
        match retry_on(&mut tx, self, scope, company_id, id, resolution).await {
            Ok(saved) => {
                tx.commit().await?;
                Ok(saved)
            }
            Err(error) => {
                tx.rollback().await?;
                Err(error)
            }
        }
    }

    /// Dismisses a receiving exception with an audit reason without posting stock.
    pub async fn acknowledge_purchase_receipt(
        &self,
        db: &mut Db,
        scope: &Scope,
        company_id: i64,
        id: i64,
        reason: &str,
    ) -> Result<PurchaseReceipt, Error> {
        let client = db.get_mut().await.map_err(bilibi_database::Error::from)?;
        let mut tx = self
            .mutations
            .begin(
                client,
                scope.mutation_context("factory.inventory.acknowledge_purchase_receipt"),
            )
            .await?;
        match acknowledge_on(&mut tx, scope, company_id, id, reason).await {
            Ok(saved) => {
                tx.commit().await?;
                Ok(saved)
            }
            Err(error) => {
                tx.rollback().await?;
                Err(error)
            }
        }
    }

    /// Toggles whether an active material requires a lot identity on purchase receipts.
    pub async fn set_material_lot_tracked(
        &self,
        db: &mut Db,
        scope: &Scope,
        company_id: i64,
        item_id: i64,
        lot_tracked: bool,
    ) -> Result<Material, Error> {
        let client = db.get_mut().await.map_err(bilibi_database::Error::from)?;
        let mut tx = self
            .mutations
            .begin(
                client,
                scope.mutation_context("factory.inventory.set_material_lot_tracked"),
            )
            .await?;
        match crate::materials::set_lot_tracked(&mut tx, scope, company_id, item_id, lot_tracked)
            .await
        {
            Ok(saved) => {
                tx.commit().await?;
                Ok(saved)
            }
            Err(error) => {
                tx.rollback().await?;
                Err(error)
            }
        }
    }

    async fn accept_receiving_event(
        &self,
        sql: &Transaction<'_>,
        tenant: i64,
        event: &Event,
    ) -> Result<Vec<Change>, Error> {
        accept::accept_event(sql, tenant, event).await
    }
}

pub(crate) fn invalid(field: &'static str, message: impl Into<String>) -> Error {
    Error::Invalid(vec![FieldError {
        field,
        message: message.into(),
    }])
}
