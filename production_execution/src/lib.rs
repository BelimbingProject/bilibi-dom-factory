//! Bilimbi.Factory.ProductionExecution: production orders (defined with exact
//! formula/routing revisions or custom make-to-order jobs), completed operation
//! executions posted atomically through Inventory's production postings,
//! material hold overrides, shop-floor capture, correction chains, traces,
//! yield, and custom-job Work in Progress relief.
use bilibi_database::{Db, MutationBoundary};
use bilibi_factory_inventory::Inventory;
use bilibi_factory_product_definition::ProductDefinition;
use bilibi_module_registry::{Layer, Module, Service};
use bilibi_tenancy::Scope;
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc,
};

mod agent_operations;
mod capture;
mod capture_agent;
mod codes;
mod completion;
mod completion_holds;
mod contributions;
mod error;
mod fault_agent;
mod fault_alerts;
mod fault_signals;
mod fault_technicians;
mod faults;
mod formula_variance;
mod history;
mod import;
mod labour;
mod measurements;
mod model;
mod order_acceptance;
mod order_lifecycle;
mod orders;
mod outcomes;
mod records;
pub mod sales_orders;
mod traveller;
mod traveller_layout;
mod traveller_pdf;
mod wastage;
mod web;
pub mod wip_relief;
mod wip_relief_worker;

pub use error::Error;
pub use fault_signals::{Outcome, Sensor, Signal, SignalPage};
pub use fault_technicians::ResourceTechnician;
pub use faults::{Assignment, Fault, FaultFilter, FaultPage, FaultStatus, NewFault};
pub use import::Importer;
pub use model::{
    AcceptanceWithdrawal, Approver, Completion, Execution, ExecutionPage, HoldOverride,
    HoldOverrideRequest, NewAcceptance, NewOrder, Order, OrderAcceptance, OrderKind,
    OrderListFilter, OrderPage, OrderStatus, Source, StagedSalesOrderLine, WipRelief,
    WithdrawnAcceptance,
};
pub use outcomes::{ProductionTrace, RunYield, TraceOrder, TraceRun, UnitYield, YieldBalance};
pub use traveller::{Traveller, TravellerStep, WorkInstruction, WorkPlan, WorkStep};
pub use wip_relief::WIP_COST_POSTED_EVENT;

const PAGES: &str = "factory/production_execution.pages";
pub const SERVICE: &str = "factory/production_execution.production_execution";
const FAULT_WIDGET: &str = "factory/production_execution.fault-widget";
type Result<T> = std::result::Result<T, Error>;

const DEFAULT_ORDER_LIMIT: i64 = 50;
const DEFAULT_LIMIT: i64 = 100;
const MAXIMUM_LIMIT: i64 = 500;

// Shared only inside this module: Inventory accepts this contributed address.
static AUTHORITY: bilibi_factory_inventory::PostingAuthority =
    bilibi_factory_inventory::PostingAuthority::declare("factory/production_execution")
        .with_import_capability(contributions::IMPORT)
        .with_wip_cost_worker(wip_relief::WORKER_ID, contributions::WIP_PRINCIPAL);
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
    notices: Arc<bilibi_notifications::NotificationBoundary>,
    users: Arc<bilibi_user::UserService>,
    public: Arc<bilibi_public::Public>,
    fault_changes: tokio::sync::broadcast::Sender<bilibi_ui::page::Change>,
    fault_revision: Arc<AtomicU64>,
}

impl ProductionExecution {
    pub(crate) fn subscribe_faults(&self) -> bilibi_ui::page::Subscription {
        bilibi_ui::page::Subscription {
            receiver: self.fault_changes.subscribe(),
        }
    }

    pub(crate) fn fault_revision(&self) -> u64 {
        self.fault_revision.load(Ordering::Relaxed)
    }

    pub(crate) fn notify_faults_after_commit(
        &self,
        tx: &mut bilibi_database::MutationTransaction<'_>,
        tenant: i64,
    ) {
        let sender = self.fault_changes.clone();
        let revision = self.fault_revision.clone();
        tx.after_commit(move || {
            revision.fetch_add(1, Ordering::Relaxed);
            let _ = sender.send(bilibi_ui::page::Change { tenant, user: None });
        });
    }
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

    pub async fn get_order(
        &self,
        db: &bilibi_database::Db,
        scope: &Scope,
        company: i64,
        order_id: i64,
    ) -> Result<Order> {
        let client = self.read_client(db, scope, company).await?;
        orders::get_order(&**client, scope, company, order_id).await
    }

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

    pub async fn get_order_traveller(
        &self,
        db: &bilibi_database::Db,
        scope: &Scope,
        company: i64,
        order_id: i64,
    ) -> Result<(Order, Traveller)> {
        let client = db.get().await.map_err(bilibi_database::Error::from)?;
        self.get_order_traveller_on(client, scope, company, order_id)
            .await
    }

    async fn get_order_traveller_on(
        &self,
        client: &tokio_postgres::Client,
        scope: &Scope,
        company: i64,
        order_id: i64,
    ) -> Result<(Order, Traveller)> {
        bilibi_company::authorize_work_target(client, scope, company, contributions::FLOOR_VIEW)
            .await?;
        orders::get_traveller(client, scope, company, order_id).await
    }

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

    /// One page of an order's executions, most recently completed first, with
    /// the full count and every run's id and operation code.
    pub(crate) async fn list_execution_window(
        &self,
        db: &bilibi_database::Db,
        scope: &Scope,
        company: i64,
        order_id: i64,
        limit: i64,
        offset: i64,
    ) -> Result<orders::ExecutionWindow> {
        if !(1..=MAXIMUM_LIMIT).contains(&limit) || offset < 0 {
            return Err(bilibi_database::Error::Invalid.into());
        }
        let client = db.get().await.map_err(bilibi_database::Error::from)?;
        self.list_execution_window_on(client, scope, company, order_id, limit, offset)
            .await
    }

    async fn list_execution_window_on(
        &self,
        client: &tokio_postgres::Client,
        scope: &Scope,
        company: i64,
        order_id: i64,
        limit: i64,
        offset: i64,
    ) -> Result<orders::ExecutionWindow> {
        bilibi_company::authorize_work_target(client, scope, company, contributions::FLOOR_VIEW)
            .await?;
        orders::get_order(client, scope, company, order_id).await?;
        orders::list_execution_window(client, scope, company, order_id, limit, offset).await
    }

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
    dependencies: &["base/agent_api","base/artifacts","base/branding","base/dashboard","base/events","base/grid","base/integration","base/notifications","base/party_ids","base/public","base/principal_directory","base/queue","base/records","base/settings","base/templates","base/authz","base/database","base/datetime","base/locale","base/menu","base/module_registry","base/tenancy","base/ui","base/workflow","core/company","core/currency","core/product","core/user","factory/inventory","factory/product_definition"],
    migrations: &[("factory-production-execution-001-orders-executions",include_str!("../migrations/001-orders-executions.sql")),
        ("factory-production-execution-002-shop-floor-capture",include_str!("../migrations/002-shop-floor-capture.sql")),
        ("factory-production-execution-003-execution-range-index",include_str!("../migrations/003-execution-range-index.sql")),
        ("factory-production-execution-004-traveller-before",include_str!("../migrations/003-traveller-before.sql")),
        ("factory-production-execution-004-traveller",include_str!("../migrations/003-traveller.sql")),
        ("factory-production-execution-004-traveller-after",include_str!("../migrations/003-traveller-after.sql")),
        ("factory-production-execution-005-order-lifecycle",include_str!("../migrations/005-order-lifecycle.sql")),
        ("factory-production-execution-006-order-origin",include_str!("../migrations/006-order-origin.sql")),
        ("factory-production-execution-007-custom-orders",include_str!("../migrations/007-custom-orders.sql")),
        ("factory-production-execution-008-sales-line-replays",include_str!("../migrations/008-sales-line-replays.sql")),
        ("factory-production-execution-009-sales-event-date",include_str!("../migrations/009-sales-event-date.sql")),
        ("factory-production-execution-010-wastage-source",include_str!("../migrations/010-wastage-source.sql")),
        ("factory-production-execution-011-order-acceptance",include_str!("../migrations/011-order-acceptance.sql")),
        ("factory-production-execution-012-faults",include_str!("../migrations/012-faults.sql"))],
    services: &[Service { id:SERVICE, factory: |services| {
        let mutations: Arc<MutationBoundary> = services.get("base/database.mutations")?;
        let inventory: Arc<Inventory> = services.get(bilibi_factory_inventory::SERVICE)?;
        let product_definition: Arc<ProductDefinition> = services.get(bilibi_factory_product_definition::SERVICE)?;
        let workflow: Arc<bilibi_workflow::Engine> = services.get(bilibi_workflow::SERVICE)?;
        let events: Arc<bilibi_events::Events> = services.get(bilibi_events::SERVICE)?;
        let currencies: Arc<bilibi_currency::Currencies> = services.get(bilibi_currency::SERVICE)?;
        let products: Arc<bilibi_product::Products> = services.get(bilibi_product::SERVICE)?;
        let owner = Arc::new(ProductionExecution {
            mutations: mutations.clone(),
            product_definition: product_definition.clone(),
            workflow,
            completer: completion::Completer { mutations, inventory, product_definition, events, currencies },
            traveller_layouts: traveller_pdf::TravellerLayouts {
                branding: services.get(bilibi_branding::SERVICE)?,
                templates: services.get(bilibi_templates::SERVICE)?,
                settings: services.get("base/settings.store")?,
                products,
            },
            notices: services.get("base/notifications.sink")?,
            users: services.get("core/user.accounts")?,
            public: services.get(bilibi_public::SERVICE)?,
            fault_changes: tokio::sync::broadcast::channel(256).0,
            fault_revision: Arc::new(AtomicU64::new(0)),
        });
        services
            .get::<bilibi_notifications::NotificationBoundary>("base/notifications.sink")?
            .register_todos(Arc::new(fault_alerts::Todos))?;
        agent_operations::bind(owner.clone())?;
        Ok(owner)
    } }, Service { id: wip_relief::WORKER_SERVICE, factory: |services| {
        Ok(wip_relief::worker_service(services.get(SERVICE)?))
    } }, Service { id: traveller_pdf::SERVICE, factory: |services| {
        Ok(Arc::new(bilibi_ui::download::DownloadService::<Scope, bilibi_database::Error>(
            Arc::new(traveller_pdf::TravellerDownload {
                production: services.get(SERVICE)?,
                artifacts: services.get("base/artifacts.store")?,
                display: services.get("base/datetime.display")?,
                locales: services.get("base/locale.locales")?,
            })
        )))
    } }, Service { id:fault_signals::WEBHOOK_SERVICE, factory: |services| {
        Ok(Arc::new(bilibi_integration::webhooks::WebhookService(Arc::new(fault_signals::SignalWebhook {
            owner: services.get(SERVICE)?,
        }))))
    } }, Service { id:FAULT_WIDGET, factory: |services| Ok(Arc::new(bilibi_ui::page::PageService::<Scope, bilibi_database::Error>(Arc::new(web::FaultWidget {
        execution: services.get(SERVICE)?,
        product_definition: services.get(bilibi_factory_product_definition::SERVICE)?,
        directory: services.get("base/principal_directory.directory")?,
        display: services.get("base/datetime.display")?,
        locales: services.get("base/locale.locales")?,
    })))) }, Service { id:PAGES, factory: |services| Ok(Arc::new(bilibi_ui::page::PageService::<Scope, bilibi_database::Error>(Arc::new(web::Pages {
        execution: services.get(SERVICE)?,
        inventory: services.get(bilibi_factory_inventory::SERVICE)?,
        product_definition: services.get(bilibi_factory_product_definition::SERVICE)?,
        products: services.get(bilibi_product::SERVICE)?,
        contracts: services.get(bilibi_agent_api::page::SERVICE)?,
        panels: web::record_panels()?,
        fault_panels: web::fault_panels()?,
        directory: services.get("base/principal_directory.directory")?,
        display: services.get("base/datetime.display")?,
        locales: services.get("base/locale.locales")?,
    })))) }],
} }
