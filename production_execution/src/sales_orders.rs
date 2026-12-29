//! Durable Base Events subscriber for Commerce sales orders, deliveries and
//! returns.
//!
//! Subscribes to `commerce/sales.order_confirmed` (v1 and v2),
//! `commerce/sales.order_status_changed` (v1 and v2),
//! `commerce/sales.delivery_delivered` (v1 and v2), and
//! `commerce/sales.return_received` (v1 and v2) without naming Commerce crates
//! or reading Commerce tables.
use crate::{
    contributions::{FLOOR_VIEW, WIP_PRINCIPAL},
    model::StagedSalesOrderLine,
    orders, wip_relief, Error, Order, ProductionExecution, Result, DEFAULT_ORDER_LIMIT,
    MAXIMUM_LIMIT,
};
use bilibi_authz::SystemScope;
use bilibi_database::{Change, Db, Error as DbError};
use bilibi_events::{Event, Handoff, On, Subscribe, Subscriber, SubscriberFuture, SUBSCRIBERS};
use bilibi_module_registry::{Contribution, Provenance};
use bilibi_tenancy::Scope;
use rust_decimal::Decimal;
use serde_json::{json, Value};
use std::str::FromStr;
use tokio_postgres::{GenericClient, Transaction};

pub const ORDER_CONFIRMED_EVENT: &str = "commerce/sales.order_confirmed";
pub const ORDER_STATUS_CHANGED_EVENT: &str = "commerce/sales.order_status_changed";
pub const DELIVERY_DELIVERED_EVENT: &str = "commerce/sales.delivery_delivered";
pub const RETURN_RECEIVED_EVENT: &str = "commerce/sales.return_received";
pub const SUBSCRIBER: &str = "factory/production_execution.sales_orders";

const STAGED_ORDER_KIND: &str = "factory_production_sales_orders";
const STAGED_LINE_KIND: &str = "factory_production_sales_order_lines";
const STAGED_DELIVERY_KIND: &str = "factory_production_sales_deliveries";

inventory::submit! {
    Contribution::new(
        SUBSCRIBERS,
        SUBSCRIBER,
        Provenance {
            module: "factory/production_execution",
            source: file!(),
            line: line!(),
        },
        &Subscriber {
            events: &[
                On {
                    event: ORDER_CONFIRMED_EVENT,
                    versions: &[1, 2],
                },
                On {
                    event: ORDER_STATUS_CHANGED_EVENT,
                    versions: &[1, 2],
                },
                On {
                    event: DELIVERY_DELIVERED_EVENT,
                    versions: &[1, 2],
                },
                On {
                    event: RETURN_RECEIVED_EVENT,
                    versions: &[1, 2],
                },
            ],
            handler: &SalesSubscriber,
        },
    )
}

struct SalesSubscriber;

impl Subscribe for SalesSubscriber {
    fn handle<'a>(
        &'a self,
        tx: &'a Transaction<'_>,
        scope: &'a SystemScope,
        event: &'a Event,
    ) -> SubscriberFuture<'a> {
        Box::pin(async move { accept_event(tx, scope.tenant(), event).await })
    }

    fn handoff(&self, _event: &Event, changes: &[Change]) -> Option<Handoff> {
        let delivery_id = changes.iter().find_map(|change| {
            (change.kind == STAGED_DELIVERY_KIND)
                .then(|| change.new.get("sales_delivery_id").and_then(Value::as_i64))
                .flatten()
                .filter(|id| *id > 0)
        })?;
        Some(Handoff {
            worker: wip_relief::WORKER_ID,
            principal: WIP_PRINCIPAL,
            args: json!({ "sales_delivery_id": delivery_id }),
        })
    }
}

fn req_i64(value: Option<&Value>) -> bilibi_database::Result<i64> {
    value
        .and_then(Value::as_i64)
        .filter(|n| *n > 0)
        .ok_or(DbError::Invalid)
}

fn req_i32(value: Option<&Value>) -> bilibi_database::Result<i32> {
    value
        .and_then(Value::as_i64)
        .and_then(|n| i32::try_from(n).ok())
        .filter(|n| *n > 0)
        .ok_or(DbError::Invalid)
}

fn req_str(value: Option<&Value>, max_chars: usize) -> bilibi_database::Result<String> {
    let text = value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.contains('\0') && s.chars().count() <= max_chars)
        .ok_or(DbError::Invalid)?;
    Ok(text.to_owned())
}

fn opt_str(value: Option<&Value>, max_chars: usize) -> bilibi_database::Result<Option<String>> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(v) => {
            let s = v.as_str().ok_or(DbError::Invalid)?.trim();
            if s.is_empty() {
                return Ok(None);
            }
            if s.contains('\0') || s.chars().count() > max_chars {
                return Err(DbError::Invalid);
            }
            Ok(Some(s.to_owned()))
        }
    }
}

fn req_positive_decimal(value: Option<&Value>) -> bilibi_database::Result<Decimal> {
    let text = value.and_then(Value::as_str).ok_or(DbError::Invalid)?;
    Decimal::from_str(text.trim())
        .ok()
        .filter(|d| *d > Decimal::ZERO)
        .ok_or(DbError::Invalid)
}

async fn accept_event(
    sql: &Transaction<'_>,
    tenant: i64,
    event: &Event,
) -> bilibi_database::Result<Vec<Change>> {
    if event.id <= 0
        || !matches!(event.version, 1 | 2)
        || event.key.is_empty()
        || event.key.len() > 200
    {
        return Err(DbError::Invalid);
    }
    match event.name.as_str() {
        ORDER_CONFIRMED_EVENT => accept_confirmed(sql, tenant, event).await,
        ORDER_STATUS_CHANGED_EVENT => accept_status_changed(sql, tenant, event).await,
        DELIVERY_DELIVERED_EVENT => accept_delivery(sql, tenant, event, "delivery").await,
        RETURN_RECEIVED_EVENT => accept_delivery(sql, tenant, event, "return").await,
        _ => Err(DbError::Invalid),
    }
}

async fn accept_confirmed(
    sql: &Transaction<'_>,
    tenant: i64,
    event: &Event,
) -> bilibi_database::Result<Vec<Change>> {
    let p = &event.payload;
    let company_id = req_i64(p.get("company_id"))?;
    let sales_order_id = req_i64(p.get("order_id"))?;
    let sales_order_number = req_str(p.get("order_number"), 64)?;
    let revision = req_i32(p.get("revision"))?;
    let customer_kind = opt_str(p.get("customer_kind"), 24)?;
    let customer_id = p
        .get("customer_id")
        .and_then(Value::as_i64)
        .filter(|id| *id > 0);
    let customer_code = opt_str(p.get("customer_code"), 64)?;
    let currency_code = opt_str(p.get("currency_code"), 3)?;
    let eta = p
        .get("shipping")
        .and_then(|s| s.get("eta"))
        .or_else(|| p.get("eta"))
        .and_then(Value::as_str)
        .map(str::trim)
        .and_then(|raw| raw.parse::<jiff::civil::Date>().ok())
        .map(|d| d.to_string());
    let part_count = req_i32(p.get("part_count"))?;
    let lines = p
        .get("lines")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
        .ok_or(DbError::Invalid)?;

    bilibi_company::require_writable_in(sql, tenant, company_id, true)
        .await
        .map_err(|_| DbError::Conflict)?;

    if sql
        .query_opt(
            "SELECT id FROM factory_production_sales_order_lines
             WHERE tenant_id = $1 AND (event_id = $2 OR event_key = $3)
             LIMIT 1",
            &[&tenant, &event.id, &event.key],
        )
        .await?
        .is_some()
    {
        return Ok(Vec::new());
    }

    let order_row = sql
        .query_one(
            "INSERT INTO factory_production_sales_orders
             (tenant_id, company_id, sales_order_id, sales_order_number, sales_order_revision,
              status, customer_kind, customer_id, customer_code, currency_code, eta, part_count)
             VALUES ($1, $2, $3, $4, $5, 'confirmed', $6, $7, $8, $9, $10, $11)
             ON CONFLICT (tenant_id, company_id, sales_order_id) DO UPDATE SET
               sales_order_number = EXCLUDED.sales_order_number,
               sales_order_revision = GREATEST(factory_production_sales_orders.sales_order_revision, EXCLUDED.sales_order_revision),
               customer_kind = COALESCE(EXCLUDED.customer_kind, factory_production_sales_orders.customer_kind),
               customer_id = COALESCE(EXCLUDED.customer_id, factory_production_sales_orders.customer_id),
               customer_code = COALESCE(EXCLUDED.customer_code, factory_production_sales_orders.customer_code),
               currency_code = COALESCE(EXCLUDED.currency_code, factory_production_sales_orders.currency_code),
               eta = COALESCE(EXCLUDED.eta, factory_production_sales_orders.eta),
               part_count = GREATEST(factory_production_sales_orders.part_count, EXCLUDED.part_count),
               updated_at = now()
             RETURNING id",
            &[
                &tenant,
                &company_id,
                &sales_order_id,
                &sales_order_number,
                &revision,
                &customer_kind,
                &customer_id,
                &customer_code,
                &currency_code,
                &eta,
                &part_count,
            ],
        )
        .await?;
    let staged_order_id: i64 = order_row.try_get(0)?;
    let mut changes = Vec::new();

    for line in lines {
        let line_number = req_i32(line.get("line_number"))?;
        let product_id = line
            .get("product_id")
            .and_then(Value::as_i64)
            .filter(|id| *id > 0);
        let product_code = opt_str(line.get("product_code"), 100)?;
        let description = opt_str(line.get("description"), 2_000)?;
        let unit = req_str(line.get("unit"), 80)?;
        let qty = req_positive_decimal(line.get("quantity"))?;

        let inserted = sql
            .query_opt(
                "INSERT INTO factory_production_sales_order_lines
                 (tenant_id, company_id, staged_sales_order_id, sales_order_id, line_number,
                  event_id, event_key, product_id, product_code, description, unit, ordered_quantity)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)
                 ON CONFLICT (tenant_id, company_id, sales_order_id, line_number) DO NOTHING
                 RETURNING id",
                &[
                    &tenant,
                    &company_id,
                    &staged_order_id,
                    &sales_order_id,
                    &line_number,
                    &event.id,
                    &event.key,
                    &product_id,
                    &product_code,
                    &description,
                    &unit,
                    &qty,
                ],
            )
            .await?;
        if let Some(row) = inserted {
            let line_id: i64 = row.try_get(0)?;
            changes.push(Change {
                kind: STAGED_LINE_KIND.into(),
                id: line_id,
                old: json!({}),
                new: json!({
                    "staged_sales_order_id": staged_order_id,
                    "sales_order_id": sales_order_id,
                    "sales_order_number": sales_order_number,
                    "line_number": line_number,
                    "product_id": product_id,
                    "description": description,
                    "unit": unit,
                    "ordered_quantity": qty.to_string(),
                }),
            });
        }
    }
    Ok(changes)
}

async fn accept_status_changed(
    sql: &Transaction<'_>,
    tenant: i64,
    event: &Event,
) -> bilibi_database::Result<Vec<Change>> {
    let p = &event.payload;
    let status = p
        .get("order_status")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if status != "cancelled" {
        return Ok(Vec::new());
    }
    let company_id = req_i64(p.get("company_id"))?;
    let sales_order_id = req_i64(p.get("order_id"))?;
    let sales_order_number = req_str(p.get("order_number"), 64)?;
    bilibi_company::require_writable_in(sql, tenant, company_id, true)
        .await
        .map_err(|_| DbError::Conflict)?;

    let cancelled = sql
        .query_opt(
            "INSERT INTO factory_production_sales_orders
             (tenant_id, company_id, sales_order_id, sales_order_number, sales_order_revision,
              status, part_count, cancelled_at)
             VALUES ($1, $2, $3, $4, 1, 'cancelled', 1, now())
             ON CONFLICT (tenant_id, company_id, sales_order_id) DO UPDATE SET
               status = 'cancelled', cancelled_at = now(), updated_at = now()
             WHERE factory_production_sales_orders.status <> 'cancelled'
             RETURNING id, (xmax = 0) AS inserted",
            &[&tenant, &company_id, &sales_order_id, &sales_order_number],
        )
        .await?;
    let Some(row) = cancelled else {
        return Ok(Vec::new());
    };
    let id: i64 = row.try_get(0)?;
    let inserted: bool = row.try_get(1)?;
    Ok(vec![Change {
        kind: STAGED_ORDER_KIND.into(),
        id,
        old: if inserted {
            json!({})
        } else {
            json!({ "status": "confirmed" })
        },
        new: json!({ "status": "cancelled" }),
    }])
}

async fn accept_delivery(
    sql: &Transaction<'_>,
    tenant: i64,
    event: &Event,
    kind: &'static str,
) -> bilibi_database::Result<Vec<Change>> {
    let p = &event.payload;
    let company_id = req_i64(p.get("company_id"))?;
    let (doc_id_key, doc_num_key, expected_status) = if kind == "delivery" {
        ("delivery_id", "delivery_number", "delivered")
    } else {
        ("return_id", "return_number", "received")
    };
    if p.get("status").and_then(Value::as_str) != Some(expected_status) {
        return Err(DbError::Invalid);
    }
    let document_id = req_i64(p.get(doc_id_key))?;
    let document_number = req_str(p.get(doc_num_key), 100)?;
    let sales_order_id = req_i64(p.get("order_id"))?;
    let sales_order_number = req_str(p.get("order_number"), 100)?;
    let lines = p
        .get("lines")
        .and_then(Value::as_array)
        .filter(|a| a.len() == 1)
        .ok_or(DbError::Invalid)?;
    let line = &lines[0];
    let line_number = req_i32(line.get("line_number"))?;
    let sales_order_line_number = req_i32(line.get("order_line_number"))?;
    let product_id = line
        .get("product_id")
        .and_then(Value::as_i64)
        .filter(|id| *id > 0);
    let ordered_quantity = match line.get("ordered_quantity") {
        None | Some(Value::Null) => None,
        other => Some(req_positive_decimal(other)?),
    };
    let qty = req_positive_decimal(line.get("quantity"))?;
    let signed = if kind == "delivery" { qty } else { -qty };

    bilibi_company::require_writable_in(sql, tenant, company_id, true)
        .await
        .map_err(|_| DbError::Conflict)?;

    let row = sql
        .query_opt(
            "INSERT INTO factory_production_sales_deliveries
             (tenant_id, company_id, kind, document_id, document_number, line_number,
              sales_order_id, sales_order_number, sales_order_line_number, product_id,
              ordered_quantity, signed_quantity, event_id, event_key)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14)
             ON CONFLICT DO NOTHING
             RETURNING id",
            &[
                &tenant,
                &company_id,
                &kind,
                &document_id,
                &document_number,
                &line_number,
                &sales_order_id,
                &sales_order_number,
                &sales_order_line_number,
                &product_id,
                &ordered_quantity,
                &signed,
                &event.id,
                &event.key,
            ],
        )
        .await?;
    let Some(row) = row else {
        return Ok(Vec::new());
    };
    let id: i64 = row.try_get(0)?;
    Ok(vec![Change {
        kind: STAGED_DELIVERY_KIND.into(),
        id,
        old: json!({}),
        new: json!({
            "sales_delivery_id": id,
            "kind": kind,
            "company_id": company_id,
            "document_id": document_id,
            "sales_order_id": sales_order_id,
            "sales_order_line_number": sales_order_line_number,
            "signed_quantity": signed.to_string(),
        }),
    }])
}

pub(crate) struct ResolvedSalesLine {
    pub(crate) sales_order_number: String,
    pub(crate) status: String,
    pub(crate) eta: Option<String>,
    pub(crate) product_id: Option<i64>,
    pub(crate) description: Option<String>,
    pub(crate) unit: String,
    pub(crate) ordered_quantity: String,
}

/// One page of confirmed sales order lines and the matching total.
#[derive(Clone, Debug)]
pub(crate) struct StagedSalesLinePage {
    pub(crate) lines: Vec<StagedSalesOrderLine>,
    pub(crate) total: i64,
}

const STAGED_LINE_FROM: &str = "FROM factory_production_sales_order_lines l
 JOIN factory_production_sales_orders o
   ON o.tenant_id = l.tenant_id
  AND o.company_id = l.company_id
  AND o.id = l.staged_sales_order_id
 WHERE l.tenant_id = $1
   AND l.company_id = $2
   AND ($3::bigint IS NULL OR l.sales_order_id = $3)
   AND ($4::boolean OR o.status <> 'cancelled')
   AND ($5::text IS NULL
        OR o.sales_order_number ILIKE $5 ESCAPE '\\'
        OR COALESCE(o.customer_code, '') ILIKE $5 ESCAPE '\\'
        OR COALESCE(l.product_code, '') ILIKE $5 ESCAPE '\\'
        OR COALESCE(l.description, '') ILIKE $5 ESCAPE '\\')
   AND (NOT $6::boolean OR NOT EXISTS (
        SELECT 1 FROM factory_production_orders po
        WHERE po.tenant_id = l.tenant_id
          AND po.company_id = l.company_id
          AND po.sales_order_id = l.sales_order_id
          AND po.sales_order_line_number = l.line_number
   ))";

fn staged_search_pattern(search: Option<&str>) -> Option<String> {
    search.map(str::trim).filter(|s| !s.is_empty()).map(|s| {
        format!(
            "%{}%",
            s.replace('\\', "\\\\")
                .replace('%', "\\%")
                .replace('_', "\\_")
        )
    })
}

pub(crate) async fn lookup_staged_line(
    client: &(impl GenericClient + Sync),
    tenant: i64,
    company_id: i64,
    sales_order_id: i64,
    line_number: i32,
) -> Result<Option<ResolvedSalesLine>> {
    let row = client
        .query_opt(
            "SELECT o.sales_order_number, o.status, o.eta,
                    l.product_id, l.description, l.unit,
                    trim_scale(l.ordered_quantity)::text AS ordered_quantity
             FROM factory_production_sales_order_lines l
             JOIN factory_production_sales_orders o
               ON o.tenant_id = l.tenant_id AND o.company_id = l.company_id AND o.id = l.staged_sales_order_id
             WHERE l.tenant_id = $1 AND l.company_id = $2
               AND l.sales_order_id = $3 AND l.line_number = $4",
            &[&tenant, &company_id, &sales_order_id, &line_number],
        )
        .await?;
    Ok(row.map(|r| ResolvedSalesLine {
        sales_order_number: r.get("sales_order_number"),
        status: r.get("status"),
        eta: r.get("eta"),
        product_id: r.get("product_id"),
        description: r.get("description"),
        unit: r.get("unit"),
        ordered_quantity: r.get("ordered_quantity"),
    }))
}

impl ProductionExecution {
    /// Lists confirmed customer sales order lines staged from `commerce/sales`
    /// events, newest sales orders first. Requires `floor.view` and a live
    /// company.
    #[allow(clippy::too_many_arguments)]
    pub async fn list_staged_sales_order_lines(
        &self,
        db: &Db,
        scope: &Scope,
        company_id: i64,
        sales_order_id: Option<i64>,
        search: Option<&str>,
        include_cancelled: bool,
        limit: Option<i64>,
    ) -> Result<Vec<StagedSalesOrderLine>> {
        let client = self.read_client(db, scope, company_id).await?;
        self.list_staged_sales_order_lines_on(
            &**client,
            scope,
            company_id,
            sales_order_id,
            search,
            include_cancelled,
            false,
            limit,
            0,
        )
        .await
    }

    /// One page of confirmed sales lines, newest sales orders first, with the
    /// count of every line the same filters match.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn page_staged_sales_order_lines(
        &self,
        db: &Db,
        scope: &Scope,
        company_id: i64,
        search: Option<&str>,
        limit: i64,
        offset: i64,
    ) -> Result<StagedSalesLinePage> {
        let client = self.read_client(db, scope, company_id).await?;
        self.page_staged_sales_order_lines_on(
            &**client, scope, company_id, None, search, false, false, limit, offset,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn list_staged_sales_order_lines_on(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        company_id: i64,
        sales_order_id: Option<i64>,
        search: Option<&str>,
        include_cancelled: bool,
        open_only: bool,
        limit: Option<i64>,
        offset: i64,
    ) -> Result<Vec<StagedSalesOrderLine>> {
        Ok(self
            .page_staged_sales_order_lines_on(
                client,
                scope,
                company_id,
                sales_order_id,
                search,
                include_cancelled,
                open_only,
                limit.unwrap_or(DEFAULT_ORDER_LIMIT),
                offset,
            )
            .await?
            .lines)
    }

    #[allow(clippy::too_many_arguments)]
    async fn page_staged_sales_order_lines_on(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        company_id: i64,
        sales_order_id: Option<i64>,
        search: Option<&str>,
        include_cancelled: bool,
        open_only: bool,
        limit: i64,
        offset: i64,
    ) -> Result<StagedSalesLinePage> {
        bilibi_company::authorize_work_target(client, scope, company_id, FLOOR_VIEW).await?;
        bilibi_company::require_live(client, scope, company_id).await?;
        if sales_order_id.is_some_and(|id| id <= 0) {
            return Err(Error::Invalid {
                field: "Sales order",
                message: "must be a positive integer",
            });
        }
        if offset < 0 {
            return Err(Error::Invalid {
                field: "Page",
                message: "must be zero or greater",
            });
        }
        let cap = limit.clamp(1, MAXIMUM_LIMIT);
        let pattern = staged_search_pattern(search);
        let total: i64 = client
            .query_one(
                &format!("SELECT count(*) {STAGED_LINE_FROM}"),
                &[
                    &scope.tenant(),
                    &company_id,
                    &sales_order_id,
                    &include_cancelled,
                    &pattern,
                    &open_only,
                ],
            )
            .await?
            .get(0);
        let rows = client
            .query(
                &format!(
                    "SELECT
                       o.sales_order_id,
                       o.sales_order_number,
                       o.status AS sales_order_status,
                       o.customer_code,
                       o.eta,
                       l.line_number,
                       l.product_id,
                       l.product_code,
                       l.description,
                       l.unit,
                       trim_scale(l.ordered_quantity)::text AS ordered_quantity,
                       trim_scale(GREATEST(0::numeric, COALESCE((
                         SELECT sum(d.signed_quantity)
                         FROM factory_production_sales_deliveries d
                         WHERE d.tenant_id = l.tenant_id
                           AND d.company_id = l.company_id
                           AND d.sales_order_id = l.sales_order_id
                           AND d.sales_order_line_number = l.line_number
                           AND NOT d.is_replay
                       ), 0::numeric)))::text AS delivered_quantity
                     {STAGED_LINE_FROM}
                     ORDER BY o.sales_order_id DESC, l.line_number ASC
                     LIMIT $7 OFFSET $8"
                ),
                &[
                    &scope.tenant(),
                    &company_id,
                    &sales_order_id,
                    &include_cancelled,
                    &pattern,
                    &open_only,
                    &cap,
                    &offset,
                ],
            )
            .await?;
        let lines = rows
            .into_iter()
            .map(|r| StagedSalesOrderLine {
                sales_order_id: r.get("sales_order_id"),
                sales_order_number: r.get("sales_order_number"),
                sales_order_status: r.get("sales_order_status"),
                customer_code: r.get("customer_code"),
                eta: r.get("eta"),
                line_number: r.get("line_number"),
                product_id: r.get("product_id"),
                product_code: r.get("product_code"),
                description: r.get("description"),
                unit: r.get("unit"),
                ordered_quantity: r.get("ordered_quantity"),
                delivered_quantity: r.get("delivered_quantity"),
            })
            .collect();
        Ok(StagedSalesLinePage { lines, total })
    }

    /// Lists production orders linked to `sales_order_id` in `company_id`.
    pub async fn list_orders_for_sales_order(
        &self,
        db: &Db,
        scope: &Scope,
        company_id: i64,
        sales_order_id: i64,
    ) -> Result<Vec<Order>> {
        let client = self.read_client(db, scope, company_id).await?;
        self.list_orders_for_sales_order_on(&**client, scope, company_id, sales_order_id)
            .await
    }

    pub(crate) async fn list_orders_for_sales_order_on(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        company_id: i64,
        sales_order_id: i64,
    ) -> Result<Vec<Order>> {
        bilibi_company::authorize_work_target(client, scope, company_id, FLOOR_VIEW).await?;
        bilibi_company::require_live(client, scope, company_id).await?;
        orders::list_orders_for_sales_order(client, scope, company_id, sales_order_id).await
    }
}
