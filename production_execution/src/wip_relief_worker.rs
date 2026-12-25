//! Queue worker and read helpers for custom-job Work in Progress relief.
use crate::{
    contributions::{FLOOR_VIEW, MANAGE},
    model::WipRelief,
    orders,
    wip_relief::reconcile_sales_line_on,
    Error, ProductionExecution, Result,
};
use bilibi_database::{Change, Db, Error as DbError, MutationTransaction};
use bilibi_factory_inventory::OrderCostSummary;
use bilibi_module_registry::{Contribution, Provenance};
use bilibi_queue::{
    Execution as QueueExecution, Handler, HandlerBinding, HandlerFuture, HandlerService, Outcome,
    Worker as QueueWorker, HANDLERS, WORKERS,
};
use bilibi_tenancy::Scope;
use serde_json::{json, Value};
use std::sync::Arc;
use tokio_postgres::GenericClient;

pub const WORKER_ID: &str = "factory/production_execution/wip-relief";
pub(crate) const WORKER_SERVICE: &str = "factory/production_execution.wip_relief";

macro_rules! provenance {
    () => {
        Provenance {
            module: "factory/production_execution",
            source: file!(),
            line: line!(),
        }
    };
}

inventory::submit! {
    Contribution::new(WORKERS, WORKER_ID, provenance!(), &QueueWorker {
        max_attempts: 100,
        validate: validate_worker_args,
    })
}

inventory::submit! {
    Contribution::new(HANDLERS, WORKER_ID, provenance!(), &HandlerBinding {
        service: WORKER_SERVICE,
        capability: MANAGE,
    })
}

fn validate_worker_args(args: Value) -> bilibi_database::Result<Value> {
    let Some(obj) = args.as_object() else {
        return Err(DbError::Invalid);
    };
    let delivery_ok = obj.len() == 1
        && obj
            .get("sales_delivery_id")
            .and_then(Value::as_i64)
            .is_some_and(|id| id > 0);
    let cancel_ok = obj.len() == 2
        && obj
            .get("company_id")
            .and_then(Value::as_i64)
            .is_some_and(|id| id > 0)
        && obj
            .get("cancelled_sales_order_id")
            .and_then(Value::as_i64)
            .is_some_and(|id| id > 0);
    if delivery_ok || cancel_ok {
        Ok(args)
    } else {
        Err(DbError::Invalid)
    }
}

pub(crate) fn worker_service(owner: Arc<ProductionExecution>) -> Arc<HandlerService> {
    Arc::new(HandlerService(Arc::new(WipWorker(owner))))
}

struct WipWorker(Arc<ProductionExecution>);

impl Handler for WipWorker {
    fn perform<'a>(
        &'a self,
        db: &'a mut Db,
        execution: &'a QueueExecution,
        args: Value,
    ) -> HandlerFuture<'a> {
        Box::pin(async move {
            let Some(scope) = execution.scope() else {
                return Outcome::Cancel("actor_refused");
            };
            let client = match db.get_mut().await {
                Ok(client) => client,
                Err(_) => return Outcome::Retry("wip_relief_unavailable"),
            };
            let mut tx = match execution
                .begin(client, "factory.production_execution.settle_wip_relief")
                .await
            {
                Ok(tx) => tx,
                Err(DbError::Unauthorized | DbError::Forbidden) => {
                    return Outcome::Cancel("actor_refused");
                }
                Err(DbError::Conflict) => return Outcome::Cancel("claim_lost"),
                Err(_) => return Outcome::Retry("wip_relief_unavailable"),
            };
            let outcome = if let Some(delivery_id) = args
                .get("sales_delivery_id")
                .and_then(Value::as_i64)
                .filter(|id| *id > 0)
            {
                self.0
                    .settle_sales_delivery_on(&mut tx, scope, delivery_id)
                    .await
            } else if let (Some(company_id), Some(sales_order_id)) = (
                args.get("company_id").and_then(Value::as_i64),
                args.get("cancelled_sales_order_id").and_then(Value::as_i64),
            ) {
                self.0
                    .settle_cancelled_sales_order_on(&mut tx, scope, company_id, sales_order_id)
                    .await
            } else {
                let _ = tx.rollback().await;
                return Outcome::Cancel("invalid_arguments");
            };
            match outcome {
                Ok(()) => match tx.commit().await {
                    Ok(()) => Outcome::Completed,
                    Err(_) => Outcome::Retry("wip_relief_unavailable"),
                },
                Err(Error::Access(DbError::Unauthorized | DbError::Forbidden)) => {
                    let _ = tx.rollback().await;
                    Outcome::Cancel("actor_refused")
                }
                Err(Error::Access(DbError::NotFound)) => {
                    let _ = tx.rollback().await;
                    Outcome::Cancel("company_missing")
                }
                Err(_) => {
                    let _ = tx.rollback().await;
                    Outcome::Retry("wip_relief_unavailable")
                }
            }
        })
    }
}

impl ProductionExecution {
    async fn settle_sales_delivery_on(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        sales_delivery_id: i64,
    ) -> Result<()> {
        let tenant = scope.tenant();
        let row = tx
            .sql()
            .query_opt(
                "SELECT company_id, kind, document_id, document_number,
                        sales_order_id, sales_order_line_number, settled_at IS NOT NULL AS settled
                 FROM factory_production_sales_deliveries
                 WHERE tenant_id = $1 AND id = $2
                 FOR UPDATE",
                &[&tenant, &sales_delivery_id],
            )
            .await?;
        let Some(row) = row else {
            return Ok(());
        };
        let company_id: i64 = row.get("company_id");
        bilibi_company::authorize_work_target(tx.sql(), scope, company_id, MANAGE).await?;
        bilibi_company::require_writable(tx.sql(), scope, company_id, true).await?;
        if row.get::<_, bool>("settled") {
            return Ok(());
        }
        let kind: String = row.get("kind");
        let document_id: i64 = row.get("document_id");
        let document_number: String = row.get("document_number");
        let sales_order_id: i64 = row.get("sales_order_id");
        let line_number: i32 = row.get("sales_order_line_number");
        let reason = if kind == "return" {
            "return"
        } else {
            "delivery"
        };

        reconcile_sales_line_on(
            tx,
            &self.completer.inventory,
            &self.completer.events,
            &self.completer.currencies,
            scope,
            company_id,
            sales_order_id,
            line_number,
            reason,
            Some((sales_delivery_id, &kind, document_id, &document_number)),
        )
        .await?;

        tx.mutate(move |sql| {
            Box::pin(async move {
                sql.execute(
                    "UPDATE factory_production_sales_deliveries
                     SET settled_at = now()
                     WHERE tenant_id = $1 AND company_id = $2 AND id = $3",
                    &[&tenant, &company_id, &sales_delivery_id],
                )
                .await?;
                Ok((
                    (),
                    vec![Change {
                        kind: "factory_production_sales_deliveries".into(),
                        id: sales_delivery_id,
                        old: json!({ "settled": false }),
                        new: json!({ "settled": true }),
                    }],
                ))
            })
        })
        .await?;
        Ok(())
    }

    async fn settle_cancelled_sales_order_on(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        company_id: i64,
        sales_order_id: i64,
    ) -> Result<()> {
        bilibi_company::authorize_work_target(tx.sql(), scope, company_id, MANAGE).await?;
        bilibi_company::require_writable(tx.sql(), scope, company_id, true).await?;
        let line_rows = tx
            .sql()
            .query(
                "SELECT DISTINCT sales_order_line_number
                 FROM factory_production_orders
                 WHERE tenant_id = $1 AND company_id = $2
                   AND sales_order_id = $3 AND sales_order_line_number IS NOT NULL
                 ORDER BY sales_order_line_number ASC",
                &[&scope.tenant(), &company_id, &sales_order_id],
            )
            .await?;
        let lines: Vec<i32> = line_rows.into_iter().map(|r| r.get(0)).collect();
        for line_number in lines {
            reconcile_sales_line_on(
                tx,
                &self.completer.inventory,
                &self.completer.events,
                &self.completer.currencies,
                scope,
                company_id,
                sales_order_id,
                line_number,
                "order_cancelled",
                None,
            )
            .await?;
        }
        Ok(())
    }

    /// Per-currency material cost and unabsorbed Work in Progress for `order_id`.
    /// Requires `factory.production-execution.floor.view`,
    /// `factory.inventory.configuration.view`, and a live company.
    pub async fn order_cost_summary(
        &self,
        db: &Db,
        scope: &Scope,
        company_id: i64,
        order_id: i64,
    ) -> Result<Vec<OrderCostSummary>> {
        let client = self.read_client(db, scope, company_id).await?;
        self.order_cost_summary_on(&**client, scope, company_id, order_id)
            .await
    }

    pub(crate) async fn order_cost_summary_on(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        company_id: i64,
        order_id: i64,
    ) -> Result<Vec<OrderCostSummary>> {
        bilibi_company::authorize_work_target(client, scope, company_id, FLOOR_VIEW).await?;
        let order = orders::get_order(client, scope, company_id, order_id).await?;
        Ok(self
            .completer
            .inventory
            .order_cost_summary_on(client, scope, company_id, &order.code)
            .await?)
    }

    /// Immutable Work in Progress relief entries recorded for `order_id`,
    /// oldest first. Requires `floor.view` and a live company.
    pub async fn list_order_wip_reliefs(
        &self,
        db: &Db,
        scope: &Scope,
        company_id: i64,
        order_id: i64,
    ) -> Result<Vec<WipRelief>> {
        let client = self.read_client(db, scope, company_id).await?;
        self.list_order_wip_reliefs_on(&**client, scope, company_id, order_id)
            .await
    }

    pub(crate) async fn list_order_wip_reliefs_on(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        company_id: i64,
        order_id: i64,
    ) -> Result<Vec<WipRelief>> {
        bilibi_company::authorize_work_target(client, scope, company_id, FLOOR_VIEW).await?;
        bilibi_company::require_live(client, scope, company_id).await?;
        orders::get_order(client, scope, company_id, order_id).await?;
        let rows = client
            .query(
                "SELECT id, order_id, order_code, sales_order_id, sales_order_line_number,
                        reason, currency_code, trim_scale(relieved_amount)::text AS relieved_amount,
                        effective_date::text AS effective_date, period, recorded_at
                 FROM factory_production_wip_reliefs
                 WHERE tenant_id = $1 AND company_id = $2 AND order_id = $3
                 ORDER BY id ASC",
                &[&scope.tenant(), &company_id, &order_id],
            )
            .await?;
        Ok(rows
            .into_iter()
            .map(|r| WipRelief {
                id: r.get("id"),
                order_id: r.get("order_id"),
                order_code: r.get("order_code"),
                sales_order_id: r.get("sales_order_id"),
                sales_order_line_number: r.get("sales_order_line_number"),
                reason: r.get("reason"),
                currency_code: r.get("currency_code"),
                relieved_amount: r.get("relieved_amount"),
                effective_date: r.get("effective_date"),
                period: r.get("period"),
                recorded_at: r.get("recorded_at"),
            })
            .collect())
    }
}
