//! Private persistence for orders, executions, hold overrides, and the
//! Workflow order subject adapter. Direct queries carry tenant and company
//! predicates; `OrderSubject` scopes SQL by tenant and `id` and authorizes the
//! order's `company_id` from `Subject.facts`.
use crate::{
    model::{
        Approver, Execution, HoldOverride, Order, OrderKind, OrderListFilter, OrderPage,
        OrderStatus, Source,
    },
    Error, Result,
};
use bilibi_database::Change;
use bilibi_tenancy::Scope;
use bilibi_workflow::{Load, OwnerFuture, SubjectAdapter};
use tokio_postgres::{GenericClient, Row, Transaction};

pub(crate) const ORDER_SUBJECT: &str = "factory.production_order";
pub(crate) const ORDER_FLOW: &str = "factory.production_order";

pub(crate) const ORDER_COLUMNS: &str = "id,company_id,code,kind,status,version,product_id,formula_version,routing_version,description,sales_order_id,sales_order_line_number,sales_order_number,demand_ref,origin,accepted,acceptance_revision,released_at,started_at,ended_at";
const ORDER_AUDIT_PROJECTION: &str = "(to_jsonb(factory_production_orders) - 'traveller') || jsonb_build_object('traveller', jsonb_build_object('line_count', jsonb_array_length(traveller->'operations'), 'fingerprint', encode(sha256(convert_to(traveller::text,'UTF8')),'hex')))";
pub(crate) const EXECUTION_COLUMNS: &str = "id,company_id,order_id,request_id,request_fingerprint,source,operation_code,resource_id,operator_type,operator_id,started_at,completed_at,inputs,outputs,variance,evidence,inventory_transaction_id,formula_version,routing_version";

fn source(name: &str) -> Result<Source> {
    match name {
        "live" => Ok(Source::Live),
        "import" => Ok(Source::Import),
        _ => Err(bilibi_database::Error::Invalid.into()),
    }
}

pub(crate) fn order(row: &Row) -> Result<Order> {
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
        description: row.get("description"),
        sales_order_id: row.get("sales_order_id"),
        sales_order_line_number: row.get("sales_order_line_number"),
        sales_order_number: row.get("sales_order_number"),
        demand_ref: row.get("demand_ref"),
        origin: source(row.get("origin"))?,
        accepted: row.get("accepted"),
        acceptance_revision: row.get("acceptance_revision"),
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

/// The company that owns `id` in this tenant, or `None` when the order is not
/// here. Company 0 is never returned. A desk is not required.
pub(crate) async fn company_of(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    id: i64,
) -> Result<Option<i64>> {
    if id < 1 {
        return Ok(None);
    }
    Ok(client
        .query_opt(
            "SELECT company_id FROM factory_production_orders \
             WHERE tenant_id=$1 AND id=$2 AND company_id > 0",
            &[&scope.tenant(), &id],
        )
        .await?
        .map(|row| row.get(0)))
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

/// Reads the order as it stands and locks it until the transaction ends.
pub(crate) async fn lock_order(
    client: &Transaction<'_>,
    scope: &Scope,
    company: i64,
    id: i64,
) -> Result<Order> {
    let sql = format!(
        "SELECT {ORDER_COLUMNS} FROM factory_production_orders WHERE tenant_id=$1 AND company_id=$2 AND id=$3 FOR UPDATE"
    );
    let row = client
        .query_opt(&sql, &[&scope.tenant(), &company, &id])
        .await?
        .ok_or(Error::OrderNotFound)?;
    order(&row)
}

/// Sets the acceptance state of an order the caller locked. It moves the
/// order's version too, so a screen or request read before it is stale.
pub(crate) async fn set_acceptance(
    client: &Transaction<'_>,
    tenant: i64,
    id: i64,
    accepted: bool,
    revision: i32,
) -> bilibi_database::Result<Change> {
    let old = client
        .query_one(
            &format!(
                "SELECT {ORDER_AUDIT_PROJECTION} AS old_row FROM factory_production_orders WHERE tenant_id=$1 AND id=$2"
            ),
            &[&tenant, &id],
        )
        .await?;
    let saved = client
        .query_one(
            &format!(
                "UPDATE factory_production_orders
                 SET accepted=$3, acceptance_revision=$4, version=version+1, updated_at=clock_timestamp()
                 WHERE tenant_id=$1 AND id=$2
                 RETURNING {ORDER_AUDIT_PROJECTION} AS saved"
            ),
            &[&tenant, &id, &accepted, &revision],
        )
        .await?;
    Ok(Change {
        kind: "factory_production_orders".into(),
        id,
        old: old.get("old_row"),
        new: saved.get("saved"),
    })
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

pub(crate) async fn list_orders_for_sales_order(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    company: i64,
    sales_order_id: i64,
) -> Result<Vec<Order>> {
    let sql = format!(
        "SELECT {ORDER_COLUMNS} FROM factory_production_orders
         WHERE tenant_id = $1 AND company_id = $2 AND sales_order_id = $3
         ORDER BY sales_order_line_number ASC, id DESC"
    );
    client
        .query(&sql, &[&scope.tenant(), &company, &sales_order_id])
        .await?
        .iter()
        .map(order)
        .collect()
}

pub(crate) async fn list_orders_filtered(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    companies: &[i64],
    filter: &OrderListFilter,
    limit: i64,
) -> Result<OrderPage> {
    if companies.is_empty() {
        return Ok(OrderPage {
            orders: Vec::new(),
            total: 0,
        });
    }
    let companies = companies.to_vec();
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
    let predicate = "FROM factory_production_orders
             WHERE tenant_id=$1 AND company_id = ANY($2)
               AND ($3::text IS NULL OR status=$3)
               AND ($4::text IS NULL OR kind=$4)
               AND ($5::text IS NULL
                    OR code ILIKE $5 ESCAPE '\\'
                    OR COALESCE(description,'') ILIKE $5 ESCAPE '\\'
                    OR COALESCE(demand_ref,'') ILIKE $5 ESCAPE '\\'
                    OR COALESCE(sales_order_number,'') ILIKE $5 ESCAPE '\\')";
    let total: i64 = client
        .query_one(
            &format!("SELECT count(*) {predicate}"),
            &[&scope.tenant(), &companies, &status, &kind, &search],
        )
        .await?
        .get(0);
    let sql = format!("SELECT {ORDER_COLUMNS} {predicate} ORDER BY id DESC LIMIT $6 OFFSET $7");
    let orders = client
        .query(
            &sql,
            &[
                &scope.tenant(),
                &companies,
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

fn map_company_write_error(error: bilibi_company::WriteError) -> bilibi_database::Error {
    match error {
        bilibi_company::WriteError::NotFound => bilibi_database::Error::NotFound,
        bilibi_company::WriteError::Archived => bilibi_database::Error::Forbidden,
        bilibi_company::WriteError::Access(error) => error,
        _ => bilibi_database::Error::Invalid,
    }
}

pub(crate) struct OrderSubject;
pub(crate) static ORDER_SUBJECT_ADAPTER: OrderSubject = OrderSubject;

impl SubjectAdapter for OrderSubject {
    fn load<'a>(
        &'a self,
        tx: &'a Transaction<'_>,
        scope: &'a Scope,
        id: i64,
        mode: Load,
    ) -> OwnerFuture<'a, bilibi_workflow::Subject> {
        Box::pin(async move {
            let lock = match mode {
                Load::Read => "",
                Load::Lock => " FOR UPDATE",
            };
            let sql = format!(
                "SELECT company_id, status, version, origin FROM factory_production_orders WHERE tenant_id=$1 AND id=$2{lock}"
            );
            let row = tx
                .query_opt(&sql, &[&scope.tenant(), &id])
                .await?
                .ok_or(bilibi_database::Error::NotFound)?;
            let company_id: i64 = row.get("company_id");
            let version: i32 = row.get("version");
            let origin: String = row.get("origin");
            Ok(bilibi_workflow::Subject {
                id,
                tenant: scope.tenant(),
                status: row.get("status"),
                version: i64::from(version),
                facts: serde_json::json!({ "company_id": company_id, "origin": origin }),
            })
        })
    }

    fn authorize<'a>(
        &'a self,
        tx: &'a Transaction<'_>,
        scope: &'a Scope,
        subject: &'a bilibi_workflow::Subject,
        operation: bilibi_workflow::Operation,
    ) -> OwnerFuture<'a, ()> {
        Box::pin(async move {
            let company_id = subject
                .facts
                .get("company_id")
                .and_then(serde_json::Value::as_i64)
                .ok_or(bilibi_database::Error::Internal)?;
            match operation {
                bilibi_workflow::Operation::Read => {
                    bilibi_company::authorize_work_target(
                        tx,
                        scope,
                        company_id,
                        crate::contributions::FLOOR_VIEW,
                    )
                    .await?;
                    Ok(())
                }
                bilibi_workflow::Operation::Adopt => {
                    let (first, second) = if scope.principal().is_some() {
                        (crate::contributions::IMPORT, crate::contributions::MANAGE)
                    } else {
                        (crate::contributions::MANAGE, crate::contributions::IMPORT)
                    };
                    match bilibi_company::authorize_work_target(tx, scope, company_id, first).await
                    {
                        Ok(_) => {}
                        Err(bilibi_database::Error::Forbidden) => {
                            bilibi_company::authorize_work_target(tx, scope, company_id, second)
                                .await?;
                        }
                        Err(error) => return Err(error),
                    }
                    bilibi_company::require_writable(tx, scope, company_id, false)
                        .await
                        .map_err(map_company_write_error)?;
                    Ok(())
                }
                bilibi_workflow::Operation::Transition => {
                    bilibi_company::authorize_work_target(
                        tx,
                        scope,
                        company_id,
                        crate::contributions::MANAGE,
                    )
                    .await?;
                    bilibi_company::require_writable(tx, scope, company_id, false)
                        .await
                        .map_err(map_company_write_error)?;
                    let origin = subject
                        .facts
                        .get("origin")
                        .and_then(serde_json::Value::as_str)
                        .ok_or(bilibi_database::Error::Internal)?;
                    if scope.principal().is_some()
                        && origin == "import"
                        && matches!(subject.status.as_str(), "created" | "released")
                    {
                        return Err(bilibi_database::Error::Forbidden);
                    }
                    Ok(())
                }
                _ => Err(bilibi_database::Error::Forbidden),
            }
        })
    }

    fn persist<'a>(
        &'a self,
        tx: &'a Transaction<'_>,
        scope: &'a Scope,
        subject: &'a bilibi_workflow::Subject,
        to: &'a str,
        _request: &'a bilibi_workflow::Request,
    ) -> OwnerFuture<'a, Vec<Change>> {
        Box::pin(async move {
            let lock_sql = format!(
                "SELECT status, version, origin, accepted, {ORDER_AUDIT_PROJECTION} AS old_row
                 FROM factory_production_orders
                 WHERE tenant_id=$1 AND id=$2
                 FOR UPDATE"
            );
            let row = tx
                .query_opt(&lock_sql, &[&scope.tenant(), &subject.id])
                .await?
                .ok_or(bilibi_database::Error::NotFound)?;
            let current: String = row.get("status");
            let version: i32 = row.get("version");
            let origin: String = row.get("origin");
            let accepted: bool = row.get("accepted");
            if current != subject.status || i64::from(version) != subject.version {
                return Err(bilibi_database::Error::Conflict);
            }
            if scope.principal().is_some()
                && origin == "import"
                && matches!(to, "released" | "started")
            {
                return Err(bilibi_database::Error::Forbidden);
            }
            if to == "released" && origin == "import" && !accepted {
                return Err(bilibi_database::Error::Invalid);
            }
            let timestamp_col = match to {
                "released" => "released_at = clock_timestamp()",
                "started" => "started_at = clock_timestamp()",
                "ended" => "ended_at = clock_timestamp()",
                _ => return Err(bilibi_database::Error::Invalid),
            };
            let old_row: serde_json::Value = row.get("old_row");
            let update_sql = format!(
                "UPDATE factory_production_orders
                 SET status=$3, version=version+1, {timestamp_col}, updated_at=clock_timestamp()
                 WHERE tenant_id=$1 AND id=$2
                 RETURNING {ORDER_AUDIT_PROJECTION} AS saved"
            );
            let updated = tx
                .query_one(&update_sql, &[&scope.tenant(), &subject.id, &to])
                .await?;
            Ok(vec![Change {
                kind: "factory_production_orders".into(),
                id: subject.id,
                old: old_row,
                new: updated.get("saved"),
            }])
        })
    }
}

macro_rules! provenance {
    () => {
        bilibi_module_registry::Provenance {
            module: "factory/production_execution",
            source: file!(),
            line: line!(),
        }
    };
}

const fn status(code: &'static str, label: &'static str, position: i32) -> bilibi_workflow::Status {
    bilibi_workflow::Status {
        code,
        label,
        position,
        active: true,
        settings: "{}",
    }
}

const fn edge(
    from: &'static str,
    to: &'static str,
    label: &'static str,
    position: i32,
) -> bilibi_workflow::Edge {
    bilibi_workflow::Edge {
        from,
        to,
        label,
        capability: Some(crate::contributions::MANAGE),
        guard: None,
        action: None,
        position,
        active: true,
        sla_seconds: None,
        metadata: "{}",
    }
}

inventory::submit! {
    bilibi_module_registry::Contribution::new(
        bilibi_workflow::CONTRIBUTIONS,
        "factory/production_execution.order.subject",
        provenance!(),
        &bilibi_workflow::Contribution::Subject {
            key: ORDER_SUBJECT,
            aliases: &[],
            adapter: &ORDER_SUBJECT_ADAPTER,
        },
    )
}

inventory::submit! {
    bilibi_module_registry::Contribution::new(
        bilibi_workflow::CONTRIBUTIONS,
        "factory/production_execution.order.flow",
        provenance!(),
        &bilibi_workflow::Contribution::Flow(bilibi_workflow::Flow {
            code: ORDER_FLOW,
            label: "Production order",
            subject: ORDER_SUBJECT,
            active: true,
            statuses: &[
                status("created", "Created", 0),
                status("released", "Released", 1),
                status("started", "Started", 2),
                status("ended", "Ended", 3),
            ],
            edges: &[
                edge("created", "released", "Release", 0),
                edge("released", "started", "Start", 1),
                edge("started", "ended", "End", 2),
            ],
        }),
    )
}

inventory::submit! {
    bilibi_module_registry::Contribution::new(
        bilibi_module_registry::contributions::SEEDS,
        "factory/production_execution.order.flow.seed",
        provenance!(),
        &bilibi_module_registry::contributions::Seed {
            version: "factory-production-order-flow-v1",
            mode: bilibi_module_registry::contributions::SeedMode::Production,
            action: bilibi_module_registry::contributions::SeedAction::Service {
                service: bilibi_workflow::FLOW_SEEDS,
                operation: ORDER_FLOW,
            },
        },
    )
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

/// One page of executions, most recently completed first, plus every run's
/// id and operation code so counts and time links stay complete.
#[derive(Clone, Debug, Default)]
pub(crate) struct ExecutionWindow {
    pub executions: Vec<Execution>,
    pub total: i64,
    pub refs: Vec<(i64, String)>,
}

pub(crate) async fn list_execution_window(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    company: i64,
    order: i64,
    limit: i64,
    offset: i64,
) -> Result<ExecutionWindow> {
    let total: i64 = client
        .query_one(
            "SELECT count(*) FROM factory_operation_executions WHERE tenant_id=$1 AND company_id=$2 AND order_id=$3",
            &[&scope.tenant(), &company, &order],
        )
        .await?
        .get(0);
    let sql = format!(
        "SELECT {EXECUTION_COLUMNS} FROM factory_operation_executions WHERE tenant_id=$1 AND company_id=$2 AND order_id=$3 ORDER BY completed_at DESC,id DESC LIMIT $4 OFFSET $5"
    );
    let executions = client
        .query(&sql, &[&scope.tenant(), &company, &order, &limit, &offset])
        .await?
        .iter()
        .map(|row| Ok(execution(row)?.0))
        .collect::<Result<Vec<_>>>()?;
    let refs = client
        .query(
            "SELECT id, operation_code FROM factory_operation_executions WHERE tenant_id=$1 AND company_id=$2 AND order_id=$3 ORDER BY completed_at DESC, id DESC",
            &[&scope.tenant(), &company, &order],
        )
        .await?
        .iter()
        .map(|row| {
            let id: i64 = row.get(0);
            let code: String = row.get(1);
            (id, code)
        })
        .collect();
    Ok(ExecutionWindow {
        executions,
        total,
        refs,
    })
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
    let sql = format!(
        "SELECT {EXECUTION_COLUMNS} FROM factory_operation_executions WHERE tenant_id=$1 AND company_id=$2 AND completed_at >= $3 AND completed_at < $4 AND (completed_at,id) > ($5,$6) ORDER BY completed_at,id LIMIT $7"
    );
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
