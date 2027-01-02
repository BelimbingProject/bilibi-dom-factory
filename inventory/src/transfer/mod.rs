//! Stock transfers and transit variance adjustments from Supply Chain
//! warehouse transfer orders.
//!
//! Supply Chain Warehouse publishes `supply_chain/warehouse.shipment_shipped`,
//! `supply_chain/warehouse.receipt_received`, and
//! `supply_chain/warehouse.order_closed` (version 1). This module subscribes
//! by event name without naming Supply Chain crates or reading Supply Chain
//! tables, consumes each event idempotently by event id and event key, moves
//! stock through the in-transit location while preserving lot identity and WACD
//! valuation, and holds any unresolvable event as an exception for retry.
use crate::{access, agent_operations, contributions, Error, FieldError, Inventory};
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

pub(crate) use posting::worker_service;

pub const SHIPMENT_SHIPPED_EVENT: &str = "supply_chain/warehouse.shipment_shipped";
pub const RECEIPT_RECEIVED_EVENT: &str = "supply_chain/warehouse.receipt_received";
pub const ORDER_CLOSED_EVENT: &str = "supply_chain/warehouse.order_closed";
pub const SUBSCRIBER: &str = "factory/inventory.warehouse_transfers";
pub const WORKER_ID: &str = "factory/inventory/warehouse-transfer";
pub(crate) const WORKER_SERVICE: &str = "factory/inventory.warehouse_transfer";
pub(crate) const TABLE: &str = "factory_inventory_warehouse_transfers";

inventory::submit! { Contribution::new(SUBSCRIBERS, SUBSCRIBER, Provenance { module: "factory/inventory", source: file!(), line: line!() }, &Subscriber {
    events: &[
        On { event: SHIPMENT_SHIPPED_EVENT, versions: &[1] },
        On { event: RECEIPT_RECEIVED_EVENT, versions: &[1] },
        On { event: ORDER_CLOSED_EVENT, versions: &[1] },
    ],
    handler: &WarehouseTransfers,
}) }
inventory::submit! { Contribution::new(WORKERS, WORKER_ID, Provenance { module: "factory/inventory", source: file!(), line: line!() }, &QueueWorker {
    max_attempts: 100,
    validate: transfer_arguments,
}) }
inventory::submit! { Contribution::new(HANDLERS, WORKER_ID, Provenance { module: "factory/inventory", source: file!(), line: line!() }, &HandlerBinding {
    service: WORKER_SERVICE,
    capability: contributions::CONFIGURATION_MANAGE,
}) }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WarehouseTransferKind {
    Shipment,
    Receipt,
    Close,
}

impl WarehouseTransferKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Shipment => "shipment",
            Self::Receipt => "receipt",
            Self::Close => "close",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "shipment" => Some(Self::Shipment),
            "receipt" => Some(Self::Receipt),
            "close" => Some(Self::Close),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WarehouseTransferStatus {
    Pending,
    Posted,
    Exception,
    Acknowledged,
}

impl WarehouseTransferStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Posted => "posted",
            Self::Exception => "exception",
            Self::Acknowledged => "acknowledged",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "pending" => Some(Self::Pending),
            "posted" => Some(Self::Posted),
            "exception" => Some(Self::Exception),
            "acknowledged" => Some(Self::Acknowledged),
            _ => None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct WarehouseTransfer {
    pub id: i64,
    pub company_id: i64,
    pub event_id: i64,
    pub event_key: String,
    pub event_name: String,
    pub kind: WarehouseTransferKind,
    pub status: WarehouseTransferStatus,
    pub occurred_at: SystemTime,
    pub transfer_order_id: i64,
    pub transfer_number: i64,
    pub shipment_id: Option<i64>,
    pub shipment_number: Option<i32>,
    pub shipment_line_id: Option<i64>,
    pub receipt_id: Option<i64>,
    pub receipt_number: Option<i32>,
    pub receipt_line_id: Option<i64>,
    pub transfer_order_line_id: Option<i64>,
    pub order_line_number: Option<i32>,
    pub line_number: i32,
    pub source_location_code: String,
    pub in_transit_location_code: String,
    pub destination_location_code: String,
    pub carrier_reference: Option<String>,
    pub reason: Option<String>,
    pub notes: Option<String>,
    pub item_ref: Option<String>,
    pub description: Option<String>,
    pub unit_code: Option<String>,
    pub lot_code: Option<String>,
    pub quantity: Option<String>,
    pub resolved_item_id: Option<i64>,
    pub resolved_from_location_id: Option<i64>,
    pub resolved_to_location_id: Option<i64>,
    pub resolved_unit_id: Option<i64>,
    pub resolved_lot_code: Option<String>,
    pub exception_code: Option<String>,
    pub exception_message: Option<String>,
    pub transaction_id: Option<i64>,
    pub identity_id: Option<i64>,
    pub created_at: SystemTime,
    pub updated_at: SystemTime,
}

#[derive(Clone, Debug, Default)]
pub struct ResolveWarehouseTransfer {
    pub item_id: Option<i64>,
    pub from_location_id: Option<i64>,
    pub to_location_id: Option<i64>,
    pub unit_id: Option<i64>,
    pub lot_code: Option<String>,
}

fn transfer_arguments(args: Value) -> bilibi_database::Result<Value> {
    if args.as_object().is_some_and(|object| {
        object.len() == 1
            && object
                .get("warehouse_transfer_id")
                .and_then(Value::as_i64)
                .is_some_and(|id| id > 0)
    }) {
        Ok(args)
    } else {
        Err(bilibi_database::Error::Invalid)
    }
}

struct WarehouseTransfers;

impl Subscribe for WarehouseTransfers {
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
                .accept_transfer_event(tx, scope.tenant(), event)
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
                        .get("warehouse_transfer_id")
                        .and_then(Value::as_i64)
                })
                .flatten()
                .filter(|id| *id > 0)
        })?;
        Some(Handoff {
            worker: WORKER_ID,
            principal: contributions::DELIVERY_PRINCIPAL,
            args: json!({ "warehouse_transfer_id": id }),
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

pub(crate) const COLUMNS: &str = "id,company_id,event_id,event_key,event_name,kind,status,\
    occurred_at,transfer_order_id,transfer_number,shipment_id,shipment_number,shipment_line_id,\
    receipt_id,receipt_number,receipt_line_id,transfer_order_line_id,order_line_number,\
    line_number,source_location_code,in_transit_location_code,destination_location_code,\
    carrier_reference,reason,notes,item_ref,description,unit_code,lot_code,\
    quantity::text AS quantity,resolved_item_id,resolved_from_location_id,\
    resolved_to_location_id,resolved_unit_id,resolved_lot_code,exception_code,exception_message,\
    transaction_id,identity_id,created_at,updated_at";

pub(crate) fn read_row(row: &Row) -> Result<WarehouseTransfer, Error> {
    let kind_str: &str = row.get("kind");
    let status_str: &str = row.get("status");
    Ok(WarehouseTransfer {
        id: row.get("id"),
        company_id: row.get("company_id"),
        event_id: row.get("event_id"),
        event_key: row.get("event_key"),
        event_name: row.get("event_name"),
        kind: WarehouseTransferKind::parse(kind_str).ok_or(bilibi_database::Error::Invalid)?,
        status: WarehouseTransferStatus::parse(status_str)
            .ok_or(bilibi_database::Error::Invalid)?,
        occurred_at: row.get("occurred_at"),
        transfer_order_id: row.get("transfer_order_id"),
        transfer_number: row.get("transfer_number"),
        shipment_id: row.get("shipment_id"),
        shipment_number: row.get("shipment_number"),
        shipment_line_id: row.get("shipment_line_id"),
        receipt_id: row.get("receipt_id"),
        receipt_number: row.get("receipt_number"),
        receipt_line_id: row.get("receipt_line_id"),
        transfer_order_line_id: row.get("transfer_order_line_id"),
        order_line_number: row.get("order_line_number"),
        line_number: row.get("line_number"),
        source_location_code: row.get("source_location_code"),
        in_transit_location_code: row.get("in_transit_location_code"),
        destination_location_code: row.get("destination_location_code"),
        carrier_reference: row.get("carrier_reference"),
        reason: row.get("reason"),
        notes: row.get("notes"),
        item_ref: row.get("item_ref"),
        description: row.get("description"),
        unit_code: row.get("unit_code"),
        lot_code: row.get("lot_code"),
        quantity: row.get("quantity"),
        resolved_item_id: row.get("resolved_item_id"),
        resolved_from_location_id: row.get("resolved_from_location_id"),
        resolved_to_location_id: row.get("resolved_to_location_id"),
        resolved_unit_id: row.get("resolved_unit_id"),
        resolved_lot_code: row.get("resolved_lot_code"),
        exception_code: row.get("exception_code"),
        exception_message: row.get("exception_message"),
        transaction_id: row.get("transaction_id"),
        identity_id: row.get("identity_id"),
        created_at: row.get("created_at"),
        updated_at: row.get("updated_at"),
    })
}

pub(crate) async fn fetch_on(
    client: &(impl tokio_postgres::GenericClient + Sync),
    tenant: i64,
    company_id: i64,
    id: i64,
    lock: bool,
) -> Result<WarehouseTransfer, Error> {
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

pub(crate) async fn get_on(
    client: &(impl tokio_postgres::GenericClient + Sync),
    scope: &Scope,
    company_id: i64,
    id: i64,
) -> Result<WarehouseTransfer, Error> {
    access::readable(client, scope, company_id).await?;
    fetch_on(client, scope.tenant(), company_id, id, false).await
}

const TRANSFER_MATCH: &str = "tenant_id=$1 AND company_id=$2 AND ($3::text IS NULL OR status=$3) AND ($4 = '' OR strpos(lower(transfer_number::text), $4) > 0 OR strpos(lower(COALESCE(item_ref,'')), $4) > 0 OR strpos(lower(COALESCE(lot_code,'')), $4) > 0 OR strpos(lower(source_location_code), $4) > 0 OR strpos(lower(in_transit_location_code), $4) > 0 OR strpos(lower(destination_location_code), $4) > 0 OR strpos(lower(COALESCE(exception_message,'')), $4) > 0)";

pub(crate) async fn list_on(
    client: &(impl tokio_postgres::GenericClient + Sync),
    scope: &Scope,
    company_id: i64,
    status: Option<&str>,
    requested_limit: Option<i64>,
) -> Result<Vec<WarehouseTransfer>, Error> {
    let limit = crate::limit(requested_limit)?;
    Ok(list_page(client, scope, company_id, status, "", limit, 0)
        .await?
        .0)
}

/// The number of warehouse transfer events matching a status and search.
pub(crate) async fn count_on(
    client: &(impl tokio_postgres::GenericClient + Sync),
    scope: &Scope,
    company_id: i64,
    status: Option<&str>,
    search: &str,
) -> Result<u64, Error> {
    access::readable(client, scope, company_id).await?;
    let status = match status.map(str::trim).filter(|value| !value.is_empty()) {
        None => None,
        Some(value) => Some(
            WarehouseTransferStatus::parse(value)
                .ok_or_else(|| invalid("status", "is invalid"))?
                .as_str(),
        ),
    };
    let search = crate::needle(search);
    let total: i64 = client
        .query_one(
            &format!("SELECT count(*) FROM {TABLE} WHERE {TRANSFER_MATCH}"),
            &[&scope.tenant(), &company_id, &status, &search],
        )
        .await?
        .get(0);
    Ok(total.max(0) as u64)
}

/// One page of warehouse transfer events, newest first. The count is every match.
pub(crate) async fn list_page(
    client: &(impl tokio_postgres::GenericClient + Sync),
    scope: &Scope,
    company_id: i64,
    status: Option<&str>,
    search: &str,
    limit: i64,
    offset: i64,
) -> Result<(Vec<WarehouseTransfer>, u64), Error> {
    access::readable(client, scope, company_id).await?;
    let limit = limit.clamp(1, crate::MAXIMUM_LIMIT);
    let offset = offset.max(0);
    let status = match status.map(str::trim).filter(|value| !value.is_empty()) {
        None => None,
        Some(value) => Some(
            WarehouseTransferStatus::parse(value)
                .ok_or_else(|| invalid("status", "is invalid"))?
                .as_str(),
        ),
    };
    let search = crate::needle(search);
    let tenant = scope.tenant();
    let total: i64 = client
        .query_one(
            &format!("SELECT count(*) FROM {TABLE} WHERE {TRANSFER_MATCH}"),
            &[&tenant, &company_id, &status, &search],
        )
        .await?
        .get(0);
    let rows = client
        .query(
            &format!(
                "SELECT {COLUMNS} FROM {TABLE} WHERE {TRANSFER_MATCH} ORDER BY id DESC LIMIT $5 OFFSET $6"
            ),
            &[&tenant, &company_id, &status, &search, &limit, &offset],
        )
        .await?;
    Ok((
        rows.iter().map(read_row).collect::<Result<Vec<_>, _>>()?,
        total.max(0) as u64,
    ))
}

pub(crate) async fn retry_on(
    tx: &mut MutationTransaction<'_>,
    inventory: &Inventory,
    scope: &Scope,
    company_id: i64,
    id: i64,
    resolution: &ResolveWarehouseTransfer,
) -> Result<WarehouseTransfer, Error> {
    access::writable(tx.sql(), scope, company_id).await?;
    access::stock_writable(tx.sql(), scope, company_id).await?;
    let row = fetch_on(tx.sql(), scope.tenant(), company_id, id, true).await?;
    if !matches!(
        row.status,
        WarehouseTransferStatus::Exception | WarehouseTransferStatus::Pending
    ) {
        return Err(invalid(
            "warehouse_transfer",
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
) -> Result<WarehouseTransfer, Error> {
    access::writable(tx.sql(), scope, company_id).await?;
    let reason = reason.trim();
    if reason.is_empty() {
        return Err(invalid("reason", "can't be blank"));
    }
    if reason.chars().count() > 500 {
        return Err(invalid("reason", "should be at most 500 character(s)"));
    }
    let row = fetch_on(tx.sql(), scope.tenant(), company_id, id, true).await?;
    if row.status != WarehouseTransferStatus::Exception {
        return Err(invalid(
            "warehouse_transfer",
            "is not an exception and cannot be dismissed",
        ));
    }
    resolve::acknowledge_exception(tx, scope.tenant(), &row, reason).await
}

impl Inventory {
    /// One page of warehouse transfer events. `search` matches the transfer
    /// number, item reference, lot code, location codes or exception text.
    /// The count is every match.
    pub async fn list_warehouse_transfers_page(
        &self,
        db: &Db,
        scope: &Scope,
        company_id: i64,
        status: Option<&str>,
        search: &str,
        limit: i64,
        offset: i64,
    ) -> Result<(Vec<WarehouseTransfer>, u64), Error> {
        let client = db.get().await.map_err(bilibi_database::Error::from)?;
        list_page(&**client, scope, company_id, status, search, limit, offset).await
    }

    /// The number of warehouse transfer events matching a status and search,
    /// without reading any rows, for the Stock tab counts.
    pub(crate) async fn warehouse_transfers_count(
        &self,
        db: &Db,
        scope: &Scope,
        company_id: i64,
        status: Option<&str>,
        search: &str,
    ) -> Result<u64, Error> {
        let client = db.get().await.map_err(bilibi_database::Error::from)?;
        count_on(&**client, scope, company_id, status, search).await
    }

    /// Lists incoming Supply Chain warehouse transfer events (newest first), optionally filtered by status.
    pub async fn list_warehouse_transfers(
        &self,
        db: &Db,
        scope: &Scope,
        company_id: i64,
        status: Option<&str>,
        limit: Option<i64>,
    ) -> Result<Vec<WarehouseTransfer>, Error> {
        let client = db.get().await.map_err(bilibi_database::Error::from)?;
        list_on(&**client, scope, company_id, status, limit).await
    }

    /// Reads one incoming warehouse transfer event record.
    pub async fn get_warehouse_transfer(
        &self,
        db: &Db,
        scope: &Scope,
        company_id: i64,
        id: i64,
    ) -> Result<WarehouseTransfer, Error> {
        let client = db.get().await.map_err(bilibi_database::Error::from)?;
        get_on(&**client, scope, company_id, id).await
    }

    /// Retries a pending or exception warehouse transfer event with optional resolution overrides.
    pub async fn retry_warehouse_transfer(
        &self,
        db: &mut Db,
        scope: &Scope,
        company_id: i64,
        id: i64,
        resolution: &ResolveWarehouseTransfer,
    ) -> Result<WarehouseTransfer, Error> {
        let client = db.get_mut().await.map_err(bilibi_database::Error::from)?;
        let mut tx = self
            .mutations
            .begin(
                client,
                scope.mutation_context("factory.inventory.retry_warehouse_transfer"),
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

    /// Dismisses a warehouse transfer exception with an audit reason without posting stock.
    pub async fn acknowledge_warehouse_transfer(
        &self,
        db: &mut Db,
        scope: &Scope,
        company_id: i64,
        id: i64,
        reason: &str,
    ) -> Result<WarehouseTransfer, Error> {
        let client = db.get_mut().await.map_err(bilibi_database::Error::from)?;
        let mut tx = self
            .mutations
            .begin(
                client,
                scope.mutation_context("factory.inventory.acknowledge_warehouse_transfer"),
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

    async fn accept_transfer_event(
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
