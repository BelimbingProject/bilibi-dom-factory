//! Stock receipts from Commerce sales returns (`commerce/sales.return_received` v1 and v2).
//!
//! Commerce records `commerce/sales.return_received` (versions 1 and 2) when a sales
//! return is marked received, one event per line. This module subscribes by
//! event name without depending on Commerce crates or tables, and puts
//! returned goods in the company's configured Sales return location.
use crate::{
    access, agent_operations, contributions, settings, Decimal, Error, FieldError, Inventory,
};
use bilibi_authz::SystemScope;
use bilibi_database::{Change, Db, MutationTransaction};
use bilibi_events::{Event, Handoff, On, Subscribe, Subscriber, SubscriberFuture, SUBSCRIBERS};
use bilibi_module_registry::{Contribution, Provenance};
use bilibi_queue::{HandlerBinding, Worker as QueueWorker, HANDLERS, WORKERS};
use bilibi_tenancy::Scope;
use serde_json::{json, Value};
use std::time::SystemTime;
use tokio_postgres::{GenericClient, Row, Transaction};

mod accept;
mod lookup;
mod posting;
mod resolve;

pub(crate) use posting::worker_service;
pub(crate) const LATER_CORRECTION: &str =
    "t.request_id = sr.event_key || ':' || t.corrects_transaction_id";

pub const EVENT: &str = "commerce/sales.return_received";
pub const SUBSCRIBER: &str = "factory/inventory.sales_returns";
pub const WORKER_ID: &str = "factory/inventory/sales-return";
pub(crate) const WORKER_SERVICE: &str = "factory/inventory.sales_return";
pub(crate) const TABLE: &str = "factory_inventory_sales_returns";

inventory::submit! { Contribution::new(SUBSCRIBERS, SUBSCRIBER, Provenance { module: "factory/inventory", source: file!(), line: line!() }, &Subscriber {
    events: &[On { event: EVENT, versions: &[1, 2] }],
    handler: &SalesReturns,
}) }
inventory::submit! { Contribution::new(WORKERS, WORKER_ID, Provenance { module: "factory/inventory", source: file!(), line: line!() }, &QueueWorker {
    max_attempts: 100,
    validate: return_arguments,
}) }
inventory::submit! { Contribution::new(HANDLERS, WORKER_ID, Provenance { module: "factory/inventory", source: file!(), line: line!() }, &HandlerBinding {
    service: WORKER_SERVICE,
    capability: contributions::CONFIGURATION_MANAGE,
}) }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SalesReturnStatus {
    Pending,
    Posted,
    Exception,
    Acknowledged,
}

impl SalesReturnStatus {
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
pub struct SalesReturn {
    pub id: i64,
    pub company_id: i64,
    pub event_key: String,
    pub occurred_at: SystemTime,
    pub return_id: i64,
    pub return_number: String,
    pub revision: i64,
    pub line_number: i32,
    pub order_id: i64,
    pub order_number: String,
    pub order_line_number: i32,
    pub product_id: i64,
    pub reference: Option<String>,
    pub reason: Option<String>,
    pub description: String,
    pub unit_code: String,
    pub quantity: String,
    pub event_location_code: Option<String>,
    pub event_lot_code: Option<String>,
    pub event_condition: Option<String>,
    pub resolved_item_id: Option<i64>,
    pub resolved_location_id: Option<i64>,
    pub resolved_unit_id: Option<i64>,
    pub resolved_lot_code: Option<String>,
    pub resolved_unit_cost: Option<String>,
    pub status: SalesReturnStatus,
    pub exception_code: Option<String>,
    pub exception_message: Option<String>,
    pub transaction_id: Option<i64>,
    pub transaction_ids: Vec<i64>,
    pub identity_id: Option<i64>,
    pub delivery_transaction_id: Option<i64>,
    pub created_at: SystemTime,
    pub updated_at: SystemTime,
}

#[derive(Clone, Debug, Default)]
pub struct ResolveSalesReturn {
    pub item_id: Option<i64>,
    pub location_id: Option<i64>,
    pub unit_id: Option<i64>,
    pub lot_code: Option<String>,
    pub unit_cost: Option<Decimal>,
}

fn return_arguments(args: Value) -> bilibi_database::Result<Value> {
    if args.as_object().is_some_and(|object| {
        object.len() == 1
            && object
                .get("sales_return_id")
                .and_then(Value::as_i64)
                .is_some_and(|id| id > 0)
    }) {
        Ok(args)
    } else {
        Err(bilibi_database::Error::Invalid)
    }
}

struct SalesReturns;

impl Subscribe for SalesReturns {
    fn handle<'a>(
        &'a self,
        tx: &'a Transaction<'_>,
        scope: &'a SystemScope,
        event: &'a Event,
    ) -> SubscriberFuture<'a> {
        Box::pin(async move {
            let inventory =
                agent_operations::inventory().map_err(|_| bilibi_database::Error::Internal)?;
            accept::accept_event(inventory, tx, scope, event)
                .await
                .map_err(database_error)
        })
    }

    fn handoff(&self, _event: &Event, changes: &[Change]) -> Option<Handoff> {
        let id = changes.iter().find_map(|change| {
            (change.kind == TABLE)
                .then(|| change.new.get("sales_return_id").and_then(Value::as_i64))
                .flatten()
                .filter(|id| *id > 0)
        })?;
        Some(Handoff {
            worker: WORKER_ID,
            principal: contributions::DELIVERY_PRINCIPAL,
            args: json!({ "sales_return_id": id }),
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

pub(crate) const COLUMNS: &str = "id,company_id,event_key,occurred_at,\
    return_id,return_number,revision,line_number,order_id,order_number,order_line_number,\
    product_id,reference,reason,description,unit_code,quantity::text AS quantity,\
    event_location_code,event_lot_code,event_condition,\
    resolved_item_id,resolved_location_id,resolved_unit_id,resolved_lot_code,\
    resolved_unit_cost::text AS resolved_unit_cost,\
    status,exception_code,exception_message,transaction_id,identity_id,delivery_transaction_id,\
    created_at,updated_at, ARRAY(SELECT t.id FROM factory_inventory_transactions t \
        WHERE t.tenant_id=factory_inventory_sales_returns.tenant_id \
          AND t.company_id=factory_inventory_sales_returns.company_id \
          AND (t.sales_return_id=factory_inventory_sales_returns.id \
               OR t.id=factory_inventory_sales_returns.transaction_id \
               OR t.request_id = factory_inventory_sales_returns.event_key || ':' || t.corrects_transaction_id) \
        ORDER BY t.id) AS transaction_ids";

pub(crate) fn read_row(row: &Row) -> Result<SalesReturn, Error> {
    let status_str: &str = row.get("status");
    Ok(SalesReturn {
        id: row.get("id"),
        company_id: row.get("company_id"),
        event_key: row.get("event_key"),
        occurred_at: row.get("occurred_at"),
        return_id: row.get("return_id"),
        return_number: row.get("return_number"),
        revision: row.get("revision"),
        line_number: row.get("line_number"),
        order_id: row.get("order_id"),
        order_number: row.get("order_number"),
        order_line_number: row.get("order_line_number"),
        product_id: row.get("product_id"),
        reference: row.get("reference"),
        reason: row.get("reason"),
        description: row.get("description"),
        unit_code: row.get("unit_code"),
        quantity: row.get("quantity"),
        event_location_code: row.get("event_location_code"),
        event_lot_code: row.get("event_lot_code"),
        event_condition: row.get("event_condition"),
        resolved_item_id: row.get("resolved_item_id"),
        resolved_location_id: row.get("resolved_location_id"),
        resolved_unit_id: row.get("resolved_unit_id"),
        resolved_lot_code: row.get("resolved_lot_code"),
        resolved_unit_cost: row.get("resolved_unit_cost"),
        status: SalesReturnStatus::parse(status_str).ok_or(bilibi_database::Error::Invalid)?,
        exception_code: row.get("exception_code"),
        exception_message: row.get("exception_message"),
        transaction_id: row.get("transaction_id"),
        transaction_ids: row.get("transaction_ids"),
        identity_id: row.get("identity_id"),
        delivery_transaction_id: row.get("delivery_transaction_id"),
        created_at: row.get("created_at"),
        updated_at: row.get("updated_at"),
    })
}

pub(crate) async fn fetch_on(
    sql: &(impl GenericClient + Sync),
    tenant: i64,
    company_id: i64,
    id: i64,
    for_update: bool,
) -> Result<SalesReturn, Error> {
    let lock = if for_update { " FOR UPDATE" } else { "" };
    let row = sql
        .query_opt(
            &format!(
                "SELECT {COLUMNS} FROM {TABLE} WHERE tenant_id=$1 AND company_id=$2 AND id=$3{lock}"
            ),
            &[&tenant, &company_id, &id],
        )
        .await?
        .ok_or(Error::TransactionNotFound)?;
    read_row(&row)
}

const RETURN_MATCH: &str = "tenant_id=$1 AND company_id=$2 AND ($3::text IS NULL OR status=$3) AND ($4 = '' OR strpos(lower(return_number), $4) > 0 OR strpos(lower(order_number), $4) > 0 OR strpos(lower(description), $4) > 0 OR strpos(lower(COALESCE(exception_message,'')), $4) > 0 OR strpos(lower(COALESCE(reference,'')), $4) > 0)";

pub(crate) async fn list_on(
    sql: &(impl GenericClient + Sync),
    scope: &Scope,
    company_id: i64,
    status: Option<&str>,
    limit: Option<i64>,
) -> Result<Vec<SalesReturn>, Error> {
    let limit = crate::limit(limit)?;
    Ok(list_page(sql, scope, company_id, status, "", limit, 0)
        .await?
        .0)
}

/// The number of sales return lines matching a status and search.
pub(crate) async fn count_on(
    sql: &(impl GenericClient + Sync),
    scope: &Scope,
    company_id: i64,
    status: Option<&str>,
    search: &str,
) -> Result<u64, Error> {
    access::valuation(sql, scope, company_id).await?;
    if let Some(status) = status {
        if SalesReturnStatus::parse(status).is_none() {
            return Err(invalid("status", "is not a sales return status"));
        }
    }
    let search = crate::needle(search);
    let total: i64 = sql
        .query_one(
            &format!("SELECT count(*) FROM {TABLE} WHERE {RETURN_MATCH}"),
            &[&scope.tenant(), &company_id, &status, &search],
        )
        .await?
        .get(0);
    Ok(total.max(0) as u64)
}

/// One page of sales return lines, newest first. The count is every match.
pub(crate) async fn list_page(
    sql: &(impl GenericClient + Sync),
    scope: &Scope,
    company_id: i64,
    status: Option<&str>,
    search: &str,
    limit: i64,
    offset: i64,
) -> Result<(Vec<SalesReturn>, u64), Error> {
    access::valuation(sql, scope, company_id).await?;
    let limit = limit.clamp(1, crate::MAXIMUM_LIMIT);
    let offset = offset.max(0);
    if let Some(status) = status {
        if SalesReturnStatus::parse(status).is_none() {
            return Err(invalid("status", "is not a sales return status"));
        }
    }
    let search = crate::needle(search);
    let tenant = scope.tenant();
    let total: i64 = sql
        .query_one(
            &format!("SELECT count(*) FROM {TABLE} WHERE {RETURN_MATCH}"),
            &[&tenant, &company_id, &status, &search],
        )
        .await?
        .get(0);
    let rows = sql
        .query(
            &format!(
                "SELECT {COLUMNS} FROM {TABLE} WHERE {RETURN_MATCH} ORDER BY id DESC LIMIT $5 OFFSET $6"
            ),
            &[&tenant, &company_id, &status, &search, &limit, &offset],
        )
        .await?;
    Ok((
        rows.iter().map(read_row).collect::<Result<Vec<_>, _>>()?,
        total.max(0) as u64,
    ))
}

pub(crate) async fn get_on(
    sql: &(impl GenericClient + Sync),
    scope: &Scope,
    company_id: i64,
    id: i64,
) -> Result<SalesReturn, Error> {
    access::valuation(sql, scope, company_id).await?;
    fetch_on(sql, scope.tenant(), company_id, id, false).await
}

pub(crate) fn invalid(field: &'static str, message: impl Into<String>) -> Error {
    Error::Invalid(vec![FieldError {
        field,
        message: message.into(),
    }])
}

impl Inventory {
    pub async fn return_location(
        &self,
        db: &Db,
        scope: &Scope,
        company_id: i64,
    ) -> Result<Option<String>, Error> {
        crate::connection!(db, client);
        access::readable(client, scope, company_id).await?;
        settings::read_location_setting(
            client,
            &self.settings,
            scope,
            company_id,
            contributions::RETURN_LOCATION_KEY,
        )
        .await
    }

    pub async fn configure_return_location(
        &self,
        db: &mut Db,
        scope: &Scope,
        company_id: i64,
        code: Option<&str>,
    ) -> Result<Option<String>, Error> {
        crate::audited!(
            self,
            db,
            scope,
            "factory.inventory.configure_return_location",
            |tx| {
                settings::configure_location_setting_on(
                    &mut tx,
                    &self.settings,
                    scope,
                    company_id,
                    contributions::RETURN_LOCATION_KEY,
                    code,
                )
                .await
            }
        )
    }

    /// One page of sales return lines. `search` matches the return number,
    /// order number, description, reference or exception text. The count is
    /// every match.
    pub async fn list_sales_returns_page(
        &self,
        db: &Db,
        scope: &Scope,
        company_id: i64,
        status: Option<&str>,
        search: &str,
        limit: i64,
        offset: i64,
    ) -> Result<(Vec<SalesReturn>, u64), Error> {
        crate::connection!(db, client);
        list_page(client, scope, company_id, status, search, limit, offset).await
    }

    /// The number of sales return lines matching a status and search,
    /// without reading any rows, for the Stock tab counts.
    pub(crate) async fn sales_returns_count(
        &self,
        db: &Db,
        scope: &Scope,
        company_id: i64,
        status: Option<&str>,
        search: &str,
    ) -> Result<u64, Error> {
        crate::connection!(db, client);
        count_on(client, scope, company_id, status, search).await
    }

    pub async fn list_sales_returns(
        &self,
        db: &Db,
        scope: &Scope,
        company_id: i64,
        status: Option<&str>,
        limit: Option<i64>,
    ) -> Result<Vec<SalesReturn>, Error> {
        crate::connection!(db, client);
        list_on(client, scope, company_id, status, limit).await
    }

    pub async fn get_sales_return(
        &self,
        db: &Db,
        scope: &Scope,
        company_id: i64,
        id: i64,
    ) -> Result<SalesReturn, Error> {
        crate::connection!(db, client);
        get_on(client, scope, company_id, id).await
    }

    pub async fn retry_sales_return(
        &self,
        db: &mut Db,
        scope: &Scope,
        company_id: i64,
        id: i64,
        resolution: &ResolveSalesReturn,
    ) -> Result<SalesReturn, Error> {
        crate::audited!(
            self,
            db,
            scope,
            "factory.inventory.retry_sales_return",
            |tx| {
                self.retry_sales_return_on(&mut tx, scope, company_id, id, resolution)
                    .await
            }
        )
    }

    pub(crate) async fn retry_sales_return_on(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        company_id: i64,
        id: i64,
        resolution: &ResolveSalesReturn,
    ) -> Result<SalesReturn, Error> {
        access::priced_exception_writable(tx.sql(), scope, company_id).await?;
        access::stock_writable(tx.sql(), scope, company_id).await?;
        let row = fetch_on(tx.sql(), scope.tenant(), company_id, id, true).await?;
        if row.status == SalesReturnStatus::Posted || row.status == SalesReturnStatus::Acknowledged
        {
            return Ok(row);
        }
        resolve::retry(tx, self, scope, &row, resolution).await
    }

    pub async fn acknowledge_sales_return(
        &self,
        db: &mut Db,
        scope: &Scope,
        company_id: i64,
        id: i64,
        reason: &str,
    ) -> Result<SalesReturn, Error> {
        crate::audited!(
            self,
            db,
            scope,
            "factory.inventory.acknowledge_sales_return",
            |tx| {
                self.acknowledge_sales_return_on(&mut tx, scope, company_id, id, reason)
                    .await
            }
        )
    }

    pub(crate) async fn acknowledge_sales_return_on(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        company_id: i64,
        id: i64,
        reason: &str,
    ) -> Result<SalesReturn, Error> {
        access::priced_exception_writable(tx.sql(), scope, company_id).await?;
        let row = fetch_on(tx.sql(), scope.tenant(), company_id, id, true).await?;
        if row.status != SalesReturnStatus::Exception {
            return Err(invalid(
                "sales_return",
                "only exception sales returns can be dismissed",
            ));
        }
        let trimmed = reason.trim();
        if trimmed.is_empty() {
            return Err(invalid("reason", "can't be blank"));
        }
        if trimmed.chars().count() > 500 {
            return Err(invalid("reason", "should be at most 500 character(s)"));
        }
        resolve::mark_acknowledged(tx, scope.tenant(), &row, Some(trimmed)).await
    }
}
