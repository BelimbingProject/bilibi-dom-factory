//! Bilimbi.Factory.ProductionExecution: production orders with exact
//! formula/routing revisions, completed operation executions posted
//! atomically through Inventory's production postings, and material hold
//! overrides, shop-floor capture, correction chains, traces and yield.
use bilibi_database::{Db, MutationBoundary};
use bilibi_factory_inventory::Inventory;
use bilibi_factory_product_definition::ProductDefinition;
use bilibi_module_registry::{Layer, Module, Service};
use bilibi_tenancy::Scope;
use std::sync::Arc;

mod agent_operations;
mod capture;
mod capture_agent;
mod codes;
mod completion;
mod contributions;
mod error;
mod formula_variance;
mod import;
mod labour;
mod measurements;
mod model;
mod orders;
mod outcomes;
mod traveller;
mod traveller_layout;
mod traveller_pdf;
mod wastage;
mod web;
pub use error::Error;
pub use import::Importer;
pub use model::{
    Approver, Completion, Execution, ExecutionPage, HoldOverride, HoldOverrideRequest, NewOrder,
    Order, OrderKind, OrderListFilter, OrderPage, OrderStatus, Source,
};
pub use outcomes::{ProductionTrace, RunYield, TraceOrder, TraceRun, UnitYield, YieldBalance};
pub use traveller::{Traveller, TravellerStep, WorkInstruction, WorkPlan};

const PAGES: &str = "factory/production_execution.pages";
pub const SERVICE: &str = "factory/production_execution.production_execution";
type Result<T> = std::result::Result<T, Error>;

const DEFAULT_ORDER_LIMIT: i64 = 50;
const DEFAULT_LIMIT: i64 = 100;
const MAXIMUM_LIMIT: i64 = 500;

// Shared only inside this module: Inventory accepts this contributed address.
static AUTHORITY: bilibi_factory_inventory::PostingAuthority =
    bilibi_factory_inventory::PostingAuthority::declare("factory/production_execution")
        .with_import_capability(contributions::IMPORT);
inventory::submit! { bilibi_module_registry::Contribution::new(
    bilibi_factory_inventory::POSTING_AUTHORITIES,"factory/production_execution",
    bilibi_module_registry::Provenance {module:"factory/production_execution",source:file!(),line:line!()},
    &AUTHORITY
) }

pub struct ProductionExecution {
    mutations: Arc<MutationBoundary>,
    product_definition: Arc<ProductDefinition>,
    workflow: Arc<bilibi_workflow::Engine>,
    completer: completion::Completer,
    traveller_layouts: traveller_pdf::TravellerLayouts,
}

impl ProductionExecution {
    /// A pooled connection for a read, after the view capability and a live
    /// company are proven.
    async fn read_client<'db>(
        &self,
        db: &'db Db,
        scope: &Scope,
        company: i64,
    ) -> Result<&'db bilibi_database::ClientWrapper> {
        let client = db.get().await.map_err(bilibi_database::Error::from)?;
        bilibi_company::authorize_work_target(&**client, scope, company, contributions::FLOOR_VIEW)
            .await?;
        Ok(client)
    }

    /// Creates an order or batch with exact published definition revisions,
    /// validated through Product Definition and retained on the order and
    /// every execution.
    pub async fn create_order(
        &self,
        db: &mut Db,
        scope: &Scope,
        company: i64,
        new: &NewOrder,
    ) -> Result<Order> {
        let client = db.get_mut().await.map_err(bilibi_database::Error::from)?;
        let mut tx = self
            .mutations
            .begin(
                client,
                scope.mutation_context("factory.production_execution.create_order"),
            )
            .await?;
        match self.create_order_on(&mut tx, scope, company, new).await {
            Ok((order, _)) => {
                tx.commit().await?;
                Ok(order)
            }
            Err(error) => {
                tx.rollback().await?;
                Err(error)
            }
        }
    }

    async fn create_order_on(
        &self,
        tx: &mut bilibi_database::MutationTransaction<'_>,
        scope: &Scope,
        company: i64,
        new: &NewOrder,
    ) -> Result<(Order, traveller::Traveller)> {
        self.create_order_for_on(tx, scope, company, new, Source::Live)
            .await
    }

    async fn create_order_for_on(
        &self,
        tx: &mut bilibi_database::MutationTransaction<'_>,
        scope: &Scope,
        company: i64,
        new: &NewOrder,
        source: Source,
    ) -> Result<(Order, traveller::Traveller)> {
        bilibi_company::authorize_work_target(
            tx.sql(),
            scope,
            company,
            if source == Source::Import {
                contributions::IMPORT
            } else {
                contributions::MANAGE
            },
        )
        .await?;
        bilibi_company::require_writable(tx.sql(), scope, company, true).await?;
        let import = (source == Source::Import)
            .then(|| {
                self.completer
                    .inventory
                    .production_import(scope, company, &AUTHORITY)
            })
            .transpose()?;
        let picked = if let Some(import) = &import {
            self.product_definition
                .select_import_revisions_on(
                    tx.sql(),
                    import,
                    new.product_id,
                    new.formula_version,
                    new.routing_version,
                )
                .await?
        } else {
            self.product_definition
                .select_revisions_on(
                    tx.sql(),
                    scope,
                    company,
                    new.product_id,
                    new.formula_version,
                    new.routing_version,
                )
                .await?
        };
        let field = |field, message| Error::Invalid { field, message };
        if new.code.trim().is_empty() {
            return Err(field("Code", "can't be blank"));
        }
        if new.code.chars().count() > 255 {
            return Err(field("Code", "should be at most 255 character(s)"));
        }
        if new
            .demand_ref
            .as_ref()
            .is_some_and(|reference| reference.chars().count() > 255)
        {
            return Err(field("Demand ref", "should be at most 255 character(s)"));
        }
        if tx
                .sql()
                .query_opt(
                    "SELECT 1 FROM factory_production_orders WHERE tenant_id=$1 AND company_id=$2 AND code=$3",
                    &[&scope.tenant(), &company, &new.code],
                )
                .await?
                .is_some()
            {
                return Err(field("Code", "has already been taken"));
            }
        let traveller = self
            .freeze_traveller(
                tx.sql(),
                scope,
                company,
                import.as_ref(),
                picked,
                &new.work_plan,
            )
            .await?;
        self.traveller_layouts
            .validate(tx.sql(), scope, company, new, &traveller)
            .await?;
        let snapshot = serde_json::to_value(&traveller)?;
        let tenant = scope.tenant();
        let new = new.clone();
        let origin_name = source.name();
        let id = tx
                .mutate(|sql| {
                    Box::pin(async move {
                        let row = sql
                            .query_one(
                                "INSERT INTO factory_production_orders(tenant_id,company_id,code,kind,product_id,formula_version,routing_version,demand_ref,traveller,origin) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10) RETURNING id,
                                    (to_jsonb(factory_production_orders) - 'traveller') ||
                                    jsonb_build_object('traveller', jsonb_build_object(
                                        'line_count', jsonb_array_length(traveller->'operations'),
                                        'fingerprint', encode(sha256(convert_to(traveller::text,'UTF8')),'hex')
                                    )) AS saved",
                                &[&tenant, &company, &new.code, &new.kind.name(), &new.product_id, &new.formula_version, &new.routing_version, &new.demand_ref, &snapshot, &origin_name],
                            )
                            .await?;
                        let id: i64 = row.get("id");
                        Ok((
                            id,
                            vec![bilibi_database::Change {
                                kind: "factory_production_orders".into(),
                                id,
                                old: serde_json::json!({}),
                                new: row.get("saved"),
                            }],
                        ))
                    })
                })
                .await?;
        self.workflow
            .adopt_in(tx, scope, orders::ORDER_SUBJECT, id)
            .await?;
        Ok((
            orders::get_order(tx.sql(), scope, company, id).await?,
            traveller,
        ))
    }

    pub async fn get_order(
        &self,
        db: &bilibi_database::Db,
        scope: &Scope,
        company: i64,
        order_id: i64,
    ) -> Result<Order> {
        let client = db.get().await.map_err(bilibi_database::Error::from)?;
        self.get_order_on(client, scope, company, order_id).await
    }

    async fn get_order_on(
        &self,
        client: &tokio_postgres::Client,
        scope: &Scope,
        company: i64,
        order_id: i64,
    ) -> Result<Order> {
        bilibi_company::authorize_work_target(client, scope, company, contributions::FLOOR_VIEW)
            .await?;
        orders::get_order(client, scope, company, order_id).await
    }

    /// A company's orders and batches, most recently created first (50 by
    /// default, between 1 and 500).
    pub async fn list_orders(
        &self,
        db: &bilibi_database::Db,
        scope: &Scope,
        company: i64,
        limit: Option<i64>,
    ) -> Result<Vec<Order>> {
        let client = db.get().await.map_err(bilibi_database::Error::from)?;
        self.list_orders_on(client, scope, company, limit).await
    }

    async fn list_orders_on(
        &self,
        client: &tokio_postgres::Client,
        scope: &Scope,
        company: i64,
        limit: Option<i64>,
    ) -> Result<Vec<Order>> {
        bilibi_company::authorize_work_target(client, scope, company, contributions::FLOOR_VIEW)
            .await?;
        let limit = limit.unwrap_or(DEFAULT_ORDER_LIMIT).clamp(1, MAXIMUM_LIMIT);
        orders::list_orders(client, scope, company, limit).await
    }

    /// Filtered, paginated company production orders, newest first.
    pub async fn list_orders_filtered(
        &self,
        db: &bilibi_database::Db,
        scope: &Scope,
        companies: &[i64],
        filter: &OrderListFilter,
    ) -> Result<OrderPage> {
        let client = db.get().await.map_err(bilibi_database::Error::from)?;
        self.list_orders_filtered_on(client, scope, companies, filter)
            .await
    }

    pub(crate) async fn list_orders_filtered_on(
        &self,
        client: &tokio_postgres::Client,
        scope: &Scope,
        companies: &[i64],
        filter: &OrderListFilter,
    ) -> Result<OrderPage> {
        if companies.is_empty() {
            return Ok(crate::OrderPage {
                orders: Vec::new(),
                total: 0,
            });
        }
        let reached =
            bilibi_company::work_companies(client, scope, &[contributions::FLOOR_VIEW]).await?;
        let held: std::collections::BTreeSet<i64> =
            reached.iter().map(|company| company.id.get()).collect();
        if let Some(missing) = companies
            .iter()
            .copied()
            .find(|company| !held.contains(company))
        {
            bilibi_company::authorize_work_target(
                client,
                scope,
                missing,
                contributions::FLOOR_VIEW,
            )
            .await?;
        }
        let limit = filter
            .limit
            .unwrap_or(DEFAULT_ORDER_LIMIT)
            .clamp(1, MAXIMUM_LIMIT);
        orders::list_orders_filtered(client, scope, companies, filter, limit).await
    }

    /// Reads a production order and its frozen work traveller snapshot
    /// (issuer, target quantity, unit, due date, and ordered routing steps
    /// with instructions). Requires `factory.production-execution.floor.view`
    /// and a live company.
    pub async fn get_order_traveller(
        &self,
        db: &bilibi_database::Db,
        scope: &Scope,
        company: i64,
        order_id: i64,
    ) -> Result<(Order, traveller::Traveller)> {
        let client = self.read_client(db, scope, company).await?;
        orders::get_traveller(&**client, scope, company, order_id).await
    }

    /// Append-only status transition history and stage turnaround times for an
    /// order, oldest first.
    pub async fn order_history(
        &self,
        db: &mut Db,
        scope: &Scope,
        company: i64,
        order_id: i64,
    ) -> Result<Vec<bilibi_workflow::HistoryFact>> {
        {
            let client = self.read_client(db, scope, company).await?;
            orders::get_order(&**client, scope, company, order_id).await?;
        }
        let page = self
            .workflow
            .history(
                db,
                scope,
                orders::ORDER_SUBJECT,
                order_id,
                None,
                MAXIMUM_LIMIT,
            )
            .await?;
        Ok(page.entries)
    }

    /// Releases a `Created` order to the shop floor (`Created` -> `Released`).
    pub async fn release_order(
        &self,
        db: &mut Db,
        scope: &Scope,
        company: i64,
        order_id: i64,
        expected_version: Option<i32>,
    ) -> Result<Order> {
        self.transition_order(
            db,
            scope,
            company,
            order_id,
            "factory.production_execution.release_order",
            OrderStatus::Created,
            OrderStatus::Released,
            expected_version,
        )
        .await
    }

    /// Starts a `Released` order on the shop floor (`Released` -> `Started`).
    pub async fn start_order(
        &self,
        db: &mut Db,
        scope: &Scope,
        company: i64,
        order_id: i64,
        expected_version: Option<i32>,
    ) -> Result<Order> {
        self.transition_order(
            db,
            scope,
            company,
            order_id,
            "factory.production_execution.start_order",
            OrderStatus::Released,
            OrderStatus::Started,
            expected_version,
        )
        .await
    }

    /// Ends and closes a `Started` order (`Started` -> `Ended`).
    pub async fn end_order(
        &self,
        db: &mut Db,
        scope: &Scope,
        company: i64,
        order_id: i64,
        expected_version: Option<i32>,
    ) -> Result<Order> {
        self.transition_order(
            db,
            scope,
            company,
            order_id,
            "factory.production_execution.end_order",
            OrderStatus::Started,
            OrderStatus::Ended,
            expected_version,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn transition_order(
        &self,
        db: &mut Db,
        scope: &Scope,
        company: i64,
        order_id: i64,
        action: &'static str,
        from: OrderStatus,
        to: OrderStatus,
        expected_version: Option<i32>,
    ) -> Result<Order> {
        let client = db.get_mut().await.map_err(bilibi_database::Error::from)?;
        let mut tx = self
            .mutations
            .begin(client, scope.mutation_context(action))
            .await?;
        match self
            .transition_order_on(
                &mut tx,
                scope,
                company,
                order_id,
                from,
                to,
                expected_version,
            )
            .await
        {
            Ok(order) => {
                tx.commit().await?;
                Ok(order)
            }
            Err(error) => {
                tx.rollback().await?;
                Err(error)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn transition_order_on(
        &self,
        tx: &mut bilibi_database::MutationTransaction<'_>,
        scope: &Scope,
        company: i64,
        order_id: i64,
        from: OrderStatus,
        to: OrderStatus,
        expected_version: Option<i32>,
    ) -> Result<Order> {
        bilibi_company::authorize_work_target(tx.sql(), scope, company, contributions::MANAGE)
            .await?;
        bilibi_company::require_writable(tx.sql(), scope, company, true).await?;
        if order_id <= 0 {
            return Err(Error::OrderNotFound);
        }
        let current = orders::get_order(tx.sql(), scope, company, order_id).await?;
        if expected_version.is_some_and(|v| v <= 0) {
            return Err(bilibi_database::Error::Conflict.into());
        }
        if let Some(expected) = expected_version {
            if current.version != expected {
                return Err(bilibi_database::Error::Conflict.into());
            }
        }
        if current.status != from {
            return Err(Error::InvalidOrderTransition);
        }
        if current.origin == Source::Import
            && from == OrderStatus::Created
            && to == OrderStatus::Released
        {
            return Err(Error::Invalid {
                field: "Order",
                message: "was imported and cannot be released here.",
            });
        }
        let request = bilibi_workflow::Request {
            expected_version: expected_version.map(i64::from),
            ..bilibi_workflow::Request::default()
        };
        if let Err(error) = self
            .workflow
            .transition_in(
                tx,
                scope,
                orders::ORDER_SUBJECT,
                order_id,
                to.name(),
                request,
            )
            .await
        {
            return Err(match error {
                bilibi_database::Error::NotFound => Error::OrderNotFound,
                bilibi_database::Error::Invalid => Error::InvalidOrderTransition,
                other => Error::Access(other),
            });
        }
        orders::get_order(tx.sql(), scope, company, order_id).await
    }

    /// An order's executions (its runs), most recently completed first (100
    /// by default, at most 500).
    pub async fn list_executions(
        &self,
        db: &bilibi_database::Db,
        scope: &Scope,
        company: i64,
        order_id: i64,
        limit: Option<i64>,
    ) -> Result<Vec<Execution>> {
        let client = db.get().await.map_err(bilibi_database::Error::from)?;
        self.list_executions_on(client, scope, company, order_id, limit)
            .await
    }

    async fn list_executions_on(
        &self,
        client: &tokio_postgres::Client,
        scope: &Scope,
        company: i64,
        order_id: i64,
        limit: Option<i64>,
    ) -> Result<Vec<Execution>> {
        let limit = match limit.unwrap_or(DEFAULT_LIMIT) {
            limit @ 1..=MAXIMUM_LIMIT => limit,
            _ => return Err(bilibi_database::Error::Invalid.into()),
        };
        bilibi_company::authorize_work_target(client, scope, company, contributions::FLOOR_VIEW)
            .await?;
        orders::get_order(client, scope, company, order_id).await?;
        orders::list_executions(client, scope, company, order_id, limit).await
    }

    /// Completed executions in the half-open UTC instant range [from, to),
    /// ordered by completion time and immutable ID. Continue with the returned opaque cursor.
    pub async fn list_executions_in_range(
        &self,
        db: &bilibi_database::Db,
        scope: &Scope,
        company: i64,
        from: std::time::SystemTime,
        to: std::time::SystemTime,
        cursor: Option<&str>,
        page_size: Option<i64>,
    ) -> Result<ExecutionPage> {
        let client = db.get().await.map_err(bilibi_database::Error::from)?;
        self.list_executions_in_range_on(client, scope, company, from, to, cursor, page_size)
            .await
    }

    async fn list_executions_in_range_on(
        &self,
        client: &tokio_postgres::Client,
        scope: &Scope,
        company: i64,
        from: std::time::SystemTime,
        to: std::time::SystemTime,
        cursor: Option<&str>,
        page_size: Option<i64>,
    ) -> Result<ExecutionPage> {
        let limit = page_size.unwrap_or(DEFAULT_LIMIT);
        if from >= to || !(1..=MAXIMUM_LIMIT).contains(&limit) {
            return Err(bilibi_database::Error::Invalid.into());
        }
        let (after_time, after_id) = match cursor {
            Some(value) => {
                let (time, id) = value
                    .split_once('|')
                    .ok_or(bilibi_database::Error::Invalid)?;
                let time = time
                    .parse::<jiff::Timestamp>()
                    .map(std::time::SystemTime::from)
                    .map_err(|_| bilibi_database::Error::Invalid)?;
                let id = id
                    .parse::<i64>()
                    .ok()
                    .filter(|id| *id > 0)
                    .ok_or(bilibi_database::Error::Invalid)?;
                if time < from || time >= to {
                    return Err(bilibi_database::Error::Invalid.into());
                }
                (time, id)
            }
            None => (from, 0),
        };
        bilibi_company::authorize_work_target(client, scope, company, contributions::FLOOR_VIEW)
            .await?;
        orders::list_executions_in_range(
            client,
            scope,
            company,
            (from, to),
            (after_time, after_id),
            limit,
        )
        .await
    }

    pub async fn get_execution(
        &self,
        db: &bilibi_database::Db,
        scope: &Scope,
        company: i64,
        execution_id: i64,
    ) -> Result<Execution> {
        let client = db.get().await.map_err(bilibi_database::Error::from)?;
        self.get_execution_on(client, scope, company, execution_id)
            .await
    }

    async fn get_execution_on(
        &self,
        client: &tokio_postgres::Client,
        scope: &Scope,
        company: i64,
        execution_id: i64,
    ) -> Result<Execution> {
        bilibi_company::authorize_work_target(client, scope, company, contributions::FLOOR_VIEW)
            .await?;
        orders::get_execution(client, scope, company, execution_id).await
    }

    /// Completes one routed operation. A live completion and a historical
    /// import validate and post identically, but an import first needs the
    /// `factory.production-execution.import` capability. The execution, its
    /// Inventory material effects and any hold override evidence commit in
    /// one transaction, or none does. An identical retry of a `request_id`
    /// returns the original execution; a different request with the same ID
    /// is refused.
    pub async fn complete_operation(
        &self,
        db: &mut bilibi_database::Db,
        scope: &Scope,
        company: i64,
        order_id: i64,
        source: Source,
        completion: &Completion,
    ) -> Result<Execution> {
        self.completer
            .complete(db, scope, company, order_id, source, completion)
            .await
    }

    /// Immutable material hold override evidence for one execution.
    pub async fn list_hold_overrides(
        &self,
        db: &bilibi_database::Db,
        scope: &Scope,
        company: i64,
        execution_id: i64,
    ) -> Result<Vec<HoldOverride>> {
        let client = db.get().await.map_err(bilibi_database::Error::from)?;
        self.list_hold_overrides_on(client, scope, company, execution_id)
            .await
    }

    async fn list_hold_overrides_on(
        &self,
        client: &tokio_postgres::Client,
        scope: &Scope,
        company: i64,
        execution_id: i64,
    ) -> Result<Vec<HoldOverride>> {
        bilibi_company::authorize_work_target(client, scope, company, contributions::FLOOR_VIEW)
            .await?;
        orders::get_execution(client, scope, company, execution_id).await?;
        orders::hold_overrides(client, scope, company, execution_id).await
    }
}

inventory::submit! { Module {
    id: "factory/production_execution", layer: Layer::Domains,
    dependencies: &["base/agent_api","base/artifacts","base/branding","base/party_ids","base/principal_directory","base/settings","base/templates","base/authz","base/database","base/datetime","base/locale","base/menu","base/module_registry","base/tenancy","base/ui","base/workflow","core/company","core/product","core/user","factory/inventory","factory/product_definition"],
    migrations: &[("factory-production-execution-001-orders-executions",include_str!("../migrations/001-orders-executions.sql")),
        ("factory-production-execution-002-shop-floor-capture",include_str!("../migrations/002-shop-floor-capture.sql")),
        ("factory-production-execution-003-execution-range-index",include_str!("../migrations/003-execution-range-index.sql")),
        ("factory-production-execution-004-traveller-before",include_str!("../migrations/003-traveller-before.sql")),
        ("factory-production-execution-004-traveller",include_str!("../migrations/003-traveller.sql")),
        ("factory-production-execution-004-traveller-after",include_str!("../migrations/003-traveller-after.sql")),
        ("factory-production-execution-005-order-lifecycle",include_str!("../migrations/005-order-lifecycle.sql")),
        ("factory-production-execution-006-order-origin",include_str!("../migrations/006-order-origin.sql"))],
    services: &[Service { id:SERVICE, factory: |services| {
        let mutations: Arc<MutationBoundary> = services.get("base/database.mutations")?;
        let inventory: Arc<Inventory> = services.get(bilibi_factory_inventory::SERVICE)?;
        let product_definition: Arc<ProductDefinition> = services.get(bilibi_factory_product_definition::SERVICE)?;
        let workflow: Arc<bilibi_workflow::Engine> = services.get(bilibi_workflow::SERVICE)?;
        let owner = Arc::new(ProductionExecution {
            mutations: mutations.clone(),
            product_definition: product_definition.clone(),
            workflow,
            completer: completion::Completer { mutations, inventory, product_definition },
            traveller_layouts: traveller_pdf::TravellerLayouts {
                branding: services.get(bilibi_branding::SERVICE)?,
                templates: services.get(bilibi_templates::SERVICE)?,
                settings: services.get("base/settings.store")?,
            },
        });
        agent_operations::bind(owner.clone())?;
        Ok(owner)
    } }, Service { id: traveller_pdf::SERVICE, factory: |services| {
        Ok(Arc::new(bilibi_ui::download::DownloadService::<Scope, bilibi_database::Error>(
            Arc::new(traveller_pdf::TravellerDownload {
                production: services.get(SERVICE)?,
                artifacts: services.get("base/artifacts.store")?,
            })
        )))
    } }, Service { id:PAGES, factory: |services| Ok(Arc::new(bilibi_ui::page::PageService::<Scope, bilibi_database::Error>(Arc::new(web::Pages {
        execution: services.get(SERVICE)?,
        inventory: services.get(bilibi_factory_inventory::SERVICE)?,
        product_definition: services.get(bilibi_factory_product_definition::SERVICE)?,
        products: services.get(bilibi_product::SERVICE)?,
        contracts: services.get(bilibi_agent_api::page::SERVICE)?,
        panels: web::record_panels()?,
        directory: services.get("base/principal_directory.directory")?,
        display: services.get("base/datetime.display")?,
        locales: services.get("base/locale.locales")?,
    })))) }],
} }
