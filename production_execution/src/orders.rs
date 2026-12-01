//! Private persistence for orders, executions and hold overrides. Every
//! statement carries tenant and company predicates.
use crate::{
    model::{
        Approver, Execution, HoldOverride, Order, OrderKind, OrderListFilter, OrderPage,
        OrderStatus, Source,
    },
    Error, Result,
};
use bilibi_database::{Change, MutationTransaction};
use bilibi_tenancy::Scope;
use tokio_postgres::{GenericClient, Row};

const ORDER_COLUMNS: &str =
    "id,company_id,code,kind,status,version,product_id,formula_version,routing_version,demand_ref,released_at,started_at,ended_at";
const ORDER_AUDIT_PROJECTION: &str = "(to_jsonb(factory_production_orders) - 'traveller') || jsonb_build_object('traveller', jsonb_build_object('line_count', jsonb_array_length(traveller->'operations'), 'fingerprint', encode(sha256(convert_to(traveller::text,'UTF8')),'hex')))";
pub(crate) const EXECUTION_COLUMNS: &str = "id,company_id,order_id,request_id,request_fingerprint,source,operation_code,resource_id,operator_type,operator_id,started_at,completed_at,inputs,outputs,variance,evidence,inventory_transaction_id,formula_version,routing_version";

fn source(name: &str) -> Result<Source> {
    match name {
        "live" => Ok(Source::Live),
        "import" => Ok(Source::Import),
        _ => Err(bilibi_database::Error::Invalid.into()),
    }
}

fn order(row: &Row) -> Result<Order> {
    Ok(Order {
        id: row.get("id"),
        company_id: row.get("company_id"),
        code: row.get("code"),
        kind: OrderKind::parse(row.get("kind")).ok_or(bilibi_database::Error::Invalid)?,
        status: OrderStatus::parse(row.get("status")).ok_or(bilibi_database::Error::Invalid)?,
        version: row.get("version"),
        product_id: row.get("product_id"),
        formula_version: row.get("formula_version"),
        routing_version: row.get("routing_version"),
        demand_ref: row.get("demand_ref"),
        released_at: row.get("released_at"),
        started_at: row.get("started_at"),
        ended_at: row.get("ended_at"),
    })
}

/// The stored execution, with the fingerprint of the request that made it.
pub(crate) fn execution(row: &Row) -> Result<(Execution, String)> {
    let variance: Option<serde_json::Value> = row.get("variance");
    Ok((
        Execution {
            id: row.get("id"),
            company_id: row.get("company_id"),
            order_id: row.get("order_id"),
            request_id: row.get("request_id"),
            source: source(row.get("source"))?,
            operation_code: row.get("operation_code"),
            resource_id: row.get("resource_id"),
            operator_type: row.get("operator_type"),
            operator_id: row.get("operator_id"),
            started_at: row.get("started_at"),
            completed_at: row.get("completed_at"),
            inputs: serde_json::from_value(row.get("inputs"))?,
            outputs: serde_json::from_value(row.get("outputs"))?,
            variance: variance.map(serde_json::from_value).transpose()?,
            evidence: row.get("evidence"),
            inventory_transaction_id: row.get("inventory_transaction_id"),
            formula_version: row.get("formula_version"),
            routing_version: row.get("routing_version"),
        },
        row.get("request_fingerprint"),
    ))
}

fn hold_override(row: &Row) -> Result<HoldOverride> {
    Ok(HoldOverride {
        id: row.get("id"),
        execution_id: row.get("execution_id"),
        inventory_transaction_id: row.get("inventory_transaction_id"),
        source_transaction_id: row.get("source_transaction_id"),
        identity_id: row.get("identity_id"),
        item_id: row.get("item_id"),
        source: source(row.get("source"))?,
        actor_type: row.get("actor_type"),
        actor_id: row.get("actor_id"),
        acting_for_user_id: row.get("acting_for_user_id"),
        recorded_by_type: row.get("recorded_by_type"),
        recorded_by_id: row.get("recorded_by_id"),
        recorded_by_acting_for_user_id: row.get("recorded_by_acting_for_user_id"),
        reason: row.get("reason"),
        evidence: row.get("evidence"),
        occurred_at: row.get("occurred_at"),
    })
}

pub(crate) async fn get_order(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    company: i64,
    id: i64,
) -> Result<Order> {
    let sql = format!(
        "SELECT {ORDER_COLUMNS} FROM factory_production_orders WHERE tenant_id=$1 AND company_id=$2 AND id=$3"
    );
    let row = client
        .query_opt(&sql, &[&scope.tenant(), &company, &id])
        .await?
        .ok_or(Error::OrderNotFound)?;
    order(&row)
}

pub(crate) async fn get_traveller(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    company: i64,
    id: i64,
) -> Result<(Order, crate::traveller::Traveller)> {
    let sql = format!(
        "SELECT {ORDER_COLUMNS},traveller FROM factory_production_orders WHERE tenant_id=$1 AND company_id=$2 AND id=$3"
    );
    let row = client
        .query_opt(&sql, &[&scope.tenant(), &company, &id])
        .await?
        .ok_or(Error::OrderNotFound)?;
    Ok((order(&row)?, serde_json::from_value(row.get("traveller"))?))
}

pub(crate) async fn list_orders(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    company: i64,
    limit: i64,
) -> Result<Vec<Order>> {
    let sql = format!(
        "SELECT {ORDER_COLUMNS} FROM factory_production_orders WHERE tenant_id=$1 AND company_id=$2 ORDER BY id DESC LIMIT $3"
    );
    client
        .query(&sql, &[&scope.tenant(), &company, &limit])
        .await?
        .iter()
        .map(order)
        .collect()
}

pub(crate) async fn list_orders_filtered(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    company: i64,
    filter: &OrderListFilter,
    limit: i64,
) -> Result<OrderPage> {
    let status = filter.status.map(OrderStatus::name);
    let kind = filter.kind.map(OrderKind::name);
    let search = filter
        .search
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| {
            format!(
                "%{}%",
                s.replace('\\', "\\\\")
                    .replace('%', "\\%")
                    .replace('_', "\\_")
            )
        });
    let offset = filter.offset.max(0);
    let total: i64 = client
        .query_one(
            "SELECT count(*) FROM factory_production_orders
             WHERE tenant_id=$1 AND company_id=$2
               AND ($3::text IS NULL OR status=$3)
               AND ($4::text IS NULL OR kind=$4)
               AND ($5::text IS NULL OR code ILIKE $5 ESCAPE '\\' OR COALESCE(demand_ref,'') ILIKE $5 ESCAPE '\\')",
            &[&scope.tenant(), &company, &status, &kind, &search],
        )
        .await?
        .get(0);
    let sql = format!(
        "SELECT {ORDER_COLUMNS} FROM factory_production_orders
         WHERE tenant_id=$1 AND company_id=$2
           AND ($3::text IS NULL OR status=$3)
           AND ($4::text IS NULL OR kind=$4)
           AND ($5::text IS NULL OR code ILIKE $5 ESCAPE '\\' OR COALESCE(demand_ref,'') ILIKE $5 ESCAPE '\\')
         ORDER BY id DESC LIMIT $6 OFFSET $7"
    );
    let orders = client
        .query(
            &sql,
            &[
                &scope.tenant(),
                &company,
                &status,
                &kind,
                &search,
                &limit,
                &offset,
            ],
        )
        .await?
        .iter()
        .map(order)
        .collect::<Result<Vec<_>>>()?;
    Ok(OrderPage { orders, total })
}

pub(crate) async fn transition_order(
    tx: &mut MutationTransaction<'_>,
    scope: &Scope,
    company: i64,
    order_id: i64,
    expected_from: OrderStatus,
    target: OrderStatus,
    expected_version: Option<i32>,
) -> Result<Order> {
    let lock_sql = format!(
        "SELECT status, version, {ORDER_AUDIT_PROJECTION} AS old_row
         FROM factory_production_orders
         WHERE tenant_id=$1 AND company_id=$2 AND id=$3
         FOR UPDATE"
    );
    let row = tx
        .sql()
        .query_opt(&lock_sql, &[&scope.tenant(), &company, &order_id])
        .await?
        .ok_or(Error::OrderNotFound)?;
    let current = OrderStatus::parse(row.get("status")).ok_or(bilibi_database::Error::Invalid)?;
    let version: i32 = row.get("version");
    if let Some(expected) = expected_version {
        if version != expected {
            return Err(bilibi_database::Error::Conflict.into());
        }
    }
    if current != expected_from {
        return Err(Error::InvalidOrderTransition);
    }
    let old_row: serde_json::Value = row.get("old_row");
    let timestamp_col = match target {
        OrderStatus::Released => "released_at = now()",
        OrderStatus::Started => "started_at = now()",
        OrderStatus::Ended => "ended_at = now()",
        OrderStatus::Created => return Err(Error::InvalidOrderTransition),
    };
    let update_sql = format!(
        "UPDATE factory_production_orders
         SET status=$4, version=version+1, {timestamp_col}, updated_at=now()
         WHERE tenant_id=$1 AND company_id=$2 AND id=$3
         RETURNING {ORDER_AUDIT_PROJECTION} AS saved"
    );
    let tenant = scope.tenant();
    let target_name = target.name();
    tx.mutate(move |sql| {
        Box::pin(async move {
            let updated = sql
                .query_one(&update_sql, &[&tenant, &company, &order_id, &target_name])
                .await?;
            Ok((
                (),
                vec![Change {
                    kind: "factory_production_orders".into(),
                    id: order_id,
                    old: old_row,
                    new: updated.get("saved"),
                }],
            ))
        })
    })
    .await?;
    get_order(tx.sql(), scope, company, order_id).await
}

pub(crate) async fn get_execution(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    company: i64,
    id: i64,
) -> Result<Execution> {
    let sql = format!(
        "SELECT {EXECUTION_COLUMNS} FROM factory_operation_executions WHERE tenant_id=$1 AND company_id=$2 AND id=$3"
    );
    let row = client
        .query_opt(&sql, &[&scope.tenant(), &company, &id])
        .await?
        .ok_or(Error::ExecutionNotFound)?;
    Ok(execution(&row)?.0)
}

/// Most recently completed first.
pub(crate) async fn list_executions(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    company: i64,
    order: i64,
    limit: i64,
) -> Result<Vec<Execution>> {
    let sql = format!(
        "SELECT {EXECUTION_COLUMNS} FROM factory_operation_executions WHERE tenant_id=$1 AND company_id=$2 AND order_id=$3 ORDER BY completed_at DESC,id DESC LIMIT $4"
    );
    client
        .query(&sql, &[&scope.tenant(), &company, &order, &limit])
        .await?
        .iter()
        .map(|row| Ok(execution(row)?.0))
        .collect()
}

pub(crate) async fn list_executions_in_range(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    company: i64,
    range: (std::time::SystemTime, std::time::SystemTime),
    after: (std::time::SystemTime, i64),
    limit: i64,
) -> Result<crate::ExecutionPage> {
    let sql = format!("SELECT {EXECUTION_COLUMNS} FROM factory_operation_executions WHERE tenant_id=$1 AND company_id=$2 AND completed_at >= $3 AND completed_at < $4 AND (completed_at,id) > ($5,$6) ORDER BY completed_at,id LIMIT $7");
    let rows = client
        .query(
            &sql,
            &[
                &scope.tenant(),
                &company,
                &range.0,
                &range.1,
                &after.0,
                &after.1,
                &(limit + 1),
            ],
        )
        .await?;
    let more = rows.len() > limit as usize;
    let executions: Vec<_> = rows
        .iter()
        .take(limit as usize)
        .map(|row| execution(row).map(|e| e.0))
        .collect::<Result<_>>()?;
    let next_cursor = if more {
        executions.last().map(|e| {
            format!(
                "{}|{}",
                jiff::Timestamp::try_from(e.completed_at).expect("database timestamp in range"),
                e.id
            )
        })
    } else {
        None
    };
    Ok(crate::ExecutionPage {
        executions,
        next_cursor,
    })
}

pub(crate) async fn recorded(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    company: i64,
    request_id: &str,
) -> Result<bool> {
    Ok(client
        .query_opt(
            "SELECT 1 FROM factory_operation_executions WHERE tenant_id=$1 AND company_id=$2 AND request_id=$3",
            &[&scope.tenant(), &company, &request_id],
        )
        .await?
        .is_some())
}

pub(crate) async fn hold_overrides(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    company: i64,
    execution: i64,
) -> Result<Vec<HoldOverride>> {
    client
        .query(
            "SELECT * FROM factory_material_hold_overrides WHERE tenant_id=$1 AND company_id=$2 AND execution_id=$3 ORDER BY id",
            &[&scope.tenant(), &company, &execution],
        )
        .await?
        .iter()
        .map(hold_override)
        .collect()
}

impl Approver {
    /// A user, or an agent acting for a user.
    pub(crate) fn valid(&self) -> bool {
        self.id > 0
            && ((self.kind == "user" && self.acting_for_user_id.is_none())
                || (self.kind == "agent" && self.acting_for_user_id.is_some_and(|id| id > 0)))
    }
}
