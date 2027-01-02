//! Inventory cost adjustments and reversals from Supply Chain landed costs.
//!
//! Supply Chain Receiving publishes `supply_chain/receiving.landed_cost_posted`
//! and `supply_chain/receiving.landed_cost_reversed` (version 1), one event
//! per allocated receipt line. This module subscribes by event name without
//! naming Supply Chain crates or reading Supply Chain tables, consumes each
//! event idempotently by event id and event key, revalues on-hand receipt
//! quantity into WACD while posting any already-issued share to `variance`,
//! posts landed costs targeting closed periods into the open period, and parks
//! unresolvable events as visible exceptions for operator or agent retry.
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
mod posting;
mod resolve;
mod reversal;
mod settlement;

pub(crate) use posting::worker_service;

pub const LANDED_COST_POSTED_EVENT: &str = "supply_chain/receiving.landed_cost_posted";
pub const LANDED_COST_REVERSED_EVENT: &str = "supply_chain/receiving.landed_cost_reversed";
pub const SUBSCRIBER: &str = "factory/inventory.landed_costs";
pub const WORKER_ID: &str = "factory/inventory/landed-cost";
pub(crate) const WORKER_SERVICE: &str = "factory/inventory.landed_cost";
pub(crate) const TABLE: &str = "factory_inventory_landed_costs";

inventory::submit! { Contribution::new(SUBSCRIBERS, SUBSCRIBER, Provenance { module: "factory/inventory", source: file!(), line: line!() }, &Subscriber {
    events: &[
        On { event: LANDED_COST_POSTED_EVENT, versions: &[1] },
        On { event: LANDED_COST_REVERSED_EVENT, versions: &[1] },
    ],
    handler: &LandedCosts,
}) }
inventory::submit! { Contribution::new(WORKERS, WORKER_ID, Provenance { module: "factory/inventory", source: file!(), line: line!() }, &QueueWorker {
    max_attempts: 100,
    validate: landed_cost_arguments,
}) }
inventory::submit! { Contribution::new(HANDLERS, WORKER_ID, Provenance { module: "factory/inventory", source: file!(), line: line!() }, &HandlerBinding {
    service: WORKER_SERVICE,
    capability: contributions::CONFIGURATION_MANAGE,
}) }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LandedCostEventKind {
    Allocation,
    Reversal,
}

impl LandedCostEventKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Allocation => "allocation",
            Self::Reversal => "reversal",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "allocation" => Some(Self::Allocation),
            "reversal" => Some(Self::Reversal),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LandedCostEventStatus {
    Pending,
    Posted,
    Exception,
    Acknowledged,
    Cancelled,
}

impl LandedCostEventStatus {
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
pub struct LandedCostEvent {
    pub id: i64,
    pub company_id: i64,
    pub event_id: i64,
    pub event_key: String,
    pub event_name: String,
    pub kind: LandedCostEventKind,
    pub status: LandedCostEventStatus,
    pub posting_id: i64,
    pub posted_at: SystemTime,
    pub landed_cost_id: i64,
    pub landed_cost_number: i64,
    pub reverses_landed_cost_id: Option<i64>,
    pub reason: Option<String>,
    pub effective_on: String,
    pub currency_code: String,
    pub supplier_id: Option<i64>,
    pub reference: Option<String>,
    pub receipt_id: i64,
    pub receipt_number: Option<i64>,
    pub order_id: i64,
    pub order_number: Option<i64>,
    pub order_line_id: i64,
    pub receipt_line_id: i64,
    pub received_quantity: Option<String>,
    pub allocated_amount: String,
    pub unit_cost_delta: String,
    pub charges: Value,
    pub exception_code: Option<String>,
    pub exception_message: Option<String>,
    pub purchase_receipt_id: Option<i64>,
    pub reverses_inventory_landed_cost_id: Option<i64>,
    pub transaction_id: Option<i64>,
    pub material_id: Option<i64>,
    pub settled_currency_code: Option<String>,
    pub settled_amount: Option<String>,
    pub on_hand_quantity: Option<String>,
    pub issued_quantity: Option<String>,
    pub on_hand_amount: Option<String>,
    pub issued_amount: Option<String>,
    pub effective_at: Option<SystemTime>,
    pub grni_cost_entry_id: Option<i64>,
    pub variance_cost_entry_id: Option<i64>,
    pub created_at: SystemTime,
    pub updated_at: SystemTime,
}

fn landed_cost_arguments(args: Value) -> bilibi_database::Result<Value> {
    if args.as_object().is_some_and(|object| {
        object.len() == 1
            && object
                .get("landed_cost_event_id")
                .and_then(Value::as_i64)
                .is_some_and(|id| id > 0)
    }) {
        Ok(args)
    } else {
        Err(bilibi_database::Error::Invalid)
    }
}

struct LandedCosts;

impl Subscribe for LandedCosts {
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
                .accept_landed_cost_event(tx, scope.tenant(), event)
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
                        .get("landed_cost_event_id")
                        .and_then(Value::as_i64)
                })
                .flatten()
                .filter(|id| *id > 0)
        })?;
        Some(Handoff {
            worker: WORKER_ID,
            principal: contributions::DELIVERY_PRINCIPAL,
            args: json!({ "landed_cost_event_id": id }),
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
    posting_id,posted_at,landed_cost_id,landed_cost_number,reverses_landed_cost_id,reason,\
    to_char(effective_on,'YYYY-MM-DD') AS effective_on,currency_code,supplier_id,reference,\
    receipt_id,receipt_number,order_id,order_number,order_line_id,receipt_line_id,\
    received_quantity::text AS received_quantity,\
    allocated_amount::text AS allocated_amount,\
    unit_cost_delta::text AS unit_cost_delta,charges,\
    exception_code,exception_message,purchase_receipt_id,reverses_inventory_landed_cost_id,\
    transaction_id,material_id,settled_currency_code,\
    settled_amount::text AS settled_amount,\
    on_hand_quantity::text AS on_hand_quantity,\
    issued_quantity::text AS issued_quantity,\
    on_hand_amount::text AS on_hand_amount,\
    issued_amount::text AS issued_amount,\
    effective_at,grni_cost_entry_id,variance_cost_entry_id,created_at,updated_at";

pub(crate) fn read_row(row: &Row) -> Result<LandedCostEvent, Error> {
    let kind_str: &str = row.get("kind");
    let status_str: &str = row.get("status");
    Ok(LandedCostEvent {
        id: row.get("id"),
        company_id: row.get("company_id"),
        event_id: row.get("event_id"),
        event_key: row.get("event_key"),
        event_name: row.get("event_name"),
        kind: LandedCostEventKind::parse(kind_str).ok_or(bilibi_database::Error::Invalid)?,
        status: LandedCostEventStatus::parse(status_str).ok_or(bilibi_database::Error::Invalid)?,
        posting_id: row.get("posting_id"),
        posted_at: row.get("posted_at"),
        landed_cost_id: row.get("landed_cost_id"),
        landed_cost_number: row.get("landed_cost_number"),
        reverses_landed_cost_id: row.get("reverses_landed_cost_id"),
        reason: row.get("reason"),
        effective_on: row.get("effective_on"),
        currency_code: row.get("currency_code"),
        supplier_id: row.get("supplier_id"),
        reference: row.get("reference"),
        receipt_id: row.get("receipt_id"),
        receipt_number: row.get("receipt_number"),
        order_id: row.get("order_id"),
        order_number: row.get("order_number"),
        order_line_id: row.get("order_line_id"),
        receipt_line_id: row.get("receipt_line_id"),
        received_quantity: row.get("received_quantity"),
        allocated_amount: row.get("allocated_amount"),
        unit_cost_delta: row.get("unit_cost_delta"),
        charges: row.get("charges"),
        exception_code: row.get("exception_code"),
        exception_message: row.get("exception_message"),
        purchase_receipt_id: row.get("purchase_receipt_id"),
        reverses_inventory_landed_cost_id: row.get("reverses_inventory_landed_cost_id"),
        transaction_id: row.get("transaction_id"),
        material_id: row.get("material_id"),
        settled_currency_code: row.get("settled_currency_code"),
        settled_amount: row.get("settled_amount"),
        on_hand_quantity: row.get("on_hand_quantity"),
        issued_quantity: row.get("issued_quantity"),
        on_hand_amount: row.get("on_hand_amount"),
        issued_amount: row.get("issued_amount"),
        effective_at: row.get("effective_at"),
        grni_cost_entry_id: row.get("grni_cost_entry_id"),
        variance_cost_entry_id: row.get("variance_cost_entry_id"),
        created_at: row.get("created_at"),
        updated_at: row.get("updated_at"),
    })
}

pub(crate) async fn get_on(
    client: &(impl tokio_postgres::GenericClient + Sync),
    scope: &Scope,
    company_id: i64,
    id: i64,
) -> Result<LandedCostEvent, Error> {
    access::valuation(client, scope, company_id).await?;
    fetch_on(client, scope.tenant(), company_id, id, false).await
}

const LANDED_COST_MATCH: &str = "tenant_id=$1 AND company_id=$2 \
    AND ($3::text IS NULL OR status=$3) \
    AND ($4 = '' OR strpos(lower(landed_cost_number::text), $4) > 0 \
      OR strpos(lower(receipt_id::text), $4) > 0 \
      OR strpos(lower(COALESCE(receipt_number::text,'')), $4) > 0 \
      OR strpos(lower(COALESCE(reference,'')), $4) > 0 \
      OR strpos(lower(COALESCE(exception_message,'')), $4) > 0)";

/// The number of landed cost events matching a status and search.
pub(crate) async fn count_on(
    client: &(impl tokio_postgres::GenericClient + Sync),
    scope: &Scope,
    company_id: i64,
    status: Option<LandedCostEventStatus>,
    search: Option<&str>,
) -> Result<u64, Error> {
    access::valuation(client, scope, company_id).await?;
    let status_text = status.map(LandedCostEventStatus::as_str);
    let search = crate::needle(search.unwrap_or(""));
    let total: i64 = client
        .query_one(
            &format!("SELECT count(*) FROM {TABLE} WHERE {LANDED_COST_MATCH}"),
            &[&scope.tenant(), &company_id, &status_text, &search],
        )
        .await?
        .get(0);
    Ok(total.max(0) as u64)
}

pub(crate) async fn list_on(
    client: &(impl tokio_postgres::GenericClient + Sync),
    scope: &Scope,
    company_id: i64,
    status: Option<LandedCostEventStatus>,
    search: Option<&str>,
    limit: Option<i64>,
    offset: Option<i64>,
) -> Result<(Vec<LandedCostEvent>, u64), Error> {
    access::valuation(client, scope, company_id).await?;
    let limit = crate::limit(limit)?;
    let offset = offset.unwrap_or(0).max(0);
    let status_text = status.map(LandedCostEventStatus::as_str);
    let search = crate::needle(search.unwrap_or(""));
    let tenant = scope.tenant();
    let count: i64 = client
        .query_one(
            &format!("SELECT count(*) FROM {TABLE} WHERE {LANDED_COST_MATCH}"),
            &[&tenant, &company_id, &status_text, &search],
        )
        .await?
        .get(0);
    let rows = client
        .query(
            &format!(
                "SELECT {COLUMNS} FROM {TABLE} WHERE {LANDED_COST_MATCH} \
                 ORDER BY id DESC LIMIT $5 OFFSET $6"
            ),
            &[&tenant, &company_id, &status_text, &search, &limit, &offset],
        )
        .await?;
    let parsed = rows.iter().map(read_row).collect::<Result<Vec<_>, _>>()?;
    Ok((parsed, count.max(0) as u64))
}

pub(crate) async fn fetch_on(
    client: &(impl tokio_postgres::GenericClient + Sync),
    tenant: i64,
    company_id: i64,
    id: i64,
    for_update: bool,
) -> Result<LandedCostEvent, Error> {
    let lock = if for_update { " FOR UPDATE" } else { "" };
    let row = client
        .query_opt(
            &format!(
                "SELECT {COLUMNS} FROM {TABLE} WHERE tenant_id=$1 AND company_id=$2 AND id=$3{lock}"
            ),
            &[&tenant, &company_id, &id],
        )
        .await?
        .ok_or_else(|| invalid("landed_cost_event", "not found"))?;
    read_row(&row)
}

pub(crate) fn invalid(field: &'static str, message: impl Into<String>) -> Error {
    Error::Invalid(vec![FieldError {
        field,
        message: message.into(),
    }])
}

impl Inventory {
    pub(crate) async fn accept_landed_cost_event(
        &self,
        sql: &Transaction<'_>,
        tenant: i64,
        event: &Event,
    ) -> Result<Vec<Change>, Error> {
        accept::accept_event(sql, tenant, event).await
    }

    /// One page of landed cost events. `search` matches the landed cost
    /// number, receipt, reference or exception text. The count is every match.
    pub async fn list_landed_costs_page(
        &self,
        db: &Db,
        scope: &Scope,
        company_id: i64,
        status: Option<LandedCostEventStatus>,
        search: Option<&str>,
        limit: Option<i64>,
        offset: Option<i64>,
    ) -> Result<(Vec<LandedCostEvent>, u64), Error> {
        let client = db.get().await.map_err(bilibi_database::Error::from)?;
        list_on(&**client, scope, company_id, status, search, limit, offset).await
    }

    /// The number of landed cost events matching a status and search,
    /// without reading any rows, for the Stock tab counts.
    pub(crate) async fn landed_costs_count(
        &self,
        db: &Db,
        scope: &Scope,
        company_id: i64,
        status: Option<LandedCostEventStatus>,
        search: Option<&str>,
    ) -> Result<u64, Error> {
        let client = db.get().await.map_err(bilibi_database::Error::from)?;
        count_on(&**client, scope, company_id, status, search).await
    }

    pub async fn list_landed_costs(
        &self,
        db: &Db,
        scope: &Scope,
        company_id: i64,
        status: Option<LandedCostEventStatus>,
        limit: Option<i64>,
    ) -> Result<Vec<LandedCostEvent>, Error> {
        let client = db.get().await.map_err(bilibi_database::Error::from)?;
        self.list_landed_costs_on(&**client, scope, company_id, status, limit)
            .await
    }

    pub async fn list_landed_costs_on(
        &self,
        client: &(impl tokio_postgres::GenericClient + Sync),
        scope: &Scope,
        company_id: i64,
        status: Option<LandedCostEventStatus>,
        limit: Option<i64>,
    ) -> Result<Vec<LandedCostEvent>, Error> {
        Ok(
            list_on(client, scope, company_id, status, None, limit, None)
                .await?
                .0,
        )
    }

    pub async fn get_landed_cost(
        &self,
        db: &Db,
        scope: &Scope,
        company_id: i64,
        id: i64,
    ) -> Result<LandedCostEvent, Error> {
        let client = db.get().await.map_err(bilibi_database::Error::from)?;
        self.get_landed_cost_on(&**client, scope, company_id, id)
            .await
    }

    pub async fn get_landed_cost_on(
        &self,
        client: &(impl tokio_postgres::GenericClient + Sync),
        scope: &Scope,
        company_id: i64,
        id: i64,
    ) -> Result<LandedCostEvent, Error> {
        get_on(client, scope, company_id, id).await
    }

    pub async fn retry_landed_cost(
        &self,
        db: &mut Db,
        scope: &Scope,
        company_id: i64,
        id: i64,
    ) -> Result<LandedCostEvent, Error> {
        let client = db.get_mut().await.map_err(bilibi_database::Error::from)?;
        let mut tx = self
            .mutations
            .begin(
                client,
                scope.mutation_context("factory.inventory.retry_landed_cost"),
            )
            .await?;
        match self
            .retry_landed_cost_on(&mut tx, scope, company_id, id)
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

    pub async fn retry_landed_cost_on(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        company_id: i64,
        id: i64,
    ) -> Result<LandedCostEvent, Error> {
        access::valuation_writable(tx.sql(), scope, company_id).await?;
        let row = fetch_on(tx.sql(), scope.tenant(), company_id, id, true).await?;
        if matches!(
            row.status,
            LandedCostEventStatus::Posted
                | LandedCostEventStatus::Acknowledged
                | LandedCostEventStatus::Cancelled
        ) {
            return Err(invalid("landed_cost_event", "has already been settled"));
        }
        resolve::retry(tx, self, scope, &row).await
    }

    pub async fn acknowledge_landed_cost(
        &self,
        db: &mut Db,
        scope: &Scope,
        company_id: i64,
        id: i64,
        reason: &str,
    ) -> Result<LandedCostEvent, Error> {
        let client = db.get_mut().await.map_err(bilibi_database::Error::from)?;
        let mut tx = self
            .mutations
            .begin(
                client,
                scope.mutation_context("factory.inventory.acknowledge_landed_cost"),
            )
            .await?;
        match self
            .acknowledge_landed_cost_on(&mut tx, scope, company_id, id, reason)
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

    pub async fn acknowledge_landed_cost_on(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        company_id: i64,
        id: i64,
        reason: &str,
    ) -> Result<LandedCostEvent, Error> {
        access::valuation_writable(tx.sql(), scope, company_id).await?;
        let row = fetch_on(tx.sql(), scope.tenant(), company_id, id, true).await?;
        if matches!(
            row.status,
            LandedCostEventStatus::Posted
                | LandedCostEventStatus::Acknowledged
                | LandedCostEventStatus::Cancelled
        ) {
            return Err(invalid("landed_cost_event", "has already been settled"));
        }
        reversal::acknowledge_on(tx, scope.tenant(), &row, reason).await
    }
}
