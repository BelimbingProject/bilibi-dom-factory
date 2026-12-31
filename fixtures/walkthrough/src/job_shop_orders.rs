//! Custom make-to-order job-shop walkthrough: opening a production order
//! straight from a confirmed Sales Order line (or standalone description) with
//! zero catalogue setup (`Core::Product`, `ProductDefinition`, `Formula`,
//! `Routing`), drawing raw material and returning identified offcut remnants at
//! exact WACD, recording worker hours on `/factory/orders/{id}`, showing live
//! material cost so far (hidden from viewers lacking Inventory view access),
//! and relieving Work in Progress to `cost_of_goods_sold` proportionally across
//! partial deliveries/returns (with exact ADR 48 remainder on final delivery)
//! and completely on `end_order` (including cancelled customer orders and jobs
//! ending short of full delivery).
//!
//! Run on a freshly migrated disposable PostgreSQL 18 database; set
//! `BILIBI_JOB_SHOP_SERVE=yes` to keep the composed app running for browser
//! inspection.
mod run_time;
use bilibi_agent_api::{
    plans::{PlanAuthority, PlanIdentity, PlannedOperation, Plans},
    Registry,
};
use bilibi_authz::{
    grants::Grants, CapabilityDefinition, RoleDefinition, VocabularyContribution, VOCABULARY,
};
use bilibi_database::Error as DbError;
use bilibi_events::{EventType, Events, NewEvent, EVENTS};
use bilibi_factory_inventory::{
    Decimal, IdentityKind, Inventory, MaterialTyping, NewIdentity, NewItem, NewLocation, NewUnit,
    Observation, OrderCostSummary, PostingRequest, StockLine,
};
use bilibi_factory_production_execution::{
    sales_orders::SUBSCRIBER as SALES_ORDER_SUBSCRIBER,
    wip_relief::{WIP_COST_POSTED_EVENT, WORKER_ID as WIP_RELIEF_WORKER},
    OrderStatus, ProductionExecution,
};
use bilibi_tenancy::{ProofFuture, Scope};
use bilibi_ui::page::{LiveBody, LiveInput, LiveRequest, LiveState, PageRequest, PageService};
use bilibi_walkthrough_fixture::registry::{Contribution, Layer, Module, Provenance};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, HashMap},
    str::FromStr,
    time::Duration,
};
use tokio_postgres::Transaction;

#[path = "core_products.rs"]
mod core_products;

bilibi_walkthrough_fixture::inventory::submit! {
    Module {
        id: "commerce/sales",
        layer: Layer::Domains,
        dependencies: &["base/events"],
        migrations: &[],
        services: &[],
    }
}
bilibi_walkthrough_fixture::inventory::submit! {
    Contribution::new(
        EVENTS,
        "commerce/sales.order_confirmed",
        Provenance { module: "commerce/sales", source: file!(), line: line!() },
        &EventType { version: 2 },
    )
}
bilibi_walkthrough_fixture::inventory::submit! {
    Contribution::new(
        EVENTS,
        "commerce/sales.order_status_changed",
        Provenance { module: "commerce/sales", source: file!(), line: line!() },
        &EventType { version: 2 },
    )
}
bilibi_walkthrough_fixture::inventory::submit! {
    Contribution::new(
        EVENTS,
        "commerce/sales.delivery_delivered",
        Provenance { module: "commerce/sales", source: file!(), line: line!() },
        &EventType { version: 1 },
    )
}
bilibi_walkthrough_fixture::inventory::submit! {
    Contribution::new(
        EVENTS,
        "commerce/sales.return_received",
        Provenance { module: "commerce/sales", source: file!(), line: line!() },
        &EventType { version: 2 },
    )
}

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();
bilibi_walkthrough_fixture::inventory::submit! {
    Contribution::new(
        VOCABULARY,
        "factory.job_shop_orders.roles",
        Provenance { module: "base/authz", source: file!(), line: line!() },
        &VocabularyContribution {
            domains: &[],
            verbs: &[],
            capabilities: &[] as &[CapabilityDefinition],
            system_principals: &[],
            roles: &[
                RoleDefinition {
                    code: "manager",
                    name: "manager",
                    description: "Walkthrough workshop manager",
                    grant_all: false,
                    capabilities: &[
                        "base.records.view",
                        "products.view",
                        "commerce.inventory.item.create",
                        "commerce.inventory.item.list",
                        "commerce.inventory.item.view",
                        "factory.inventory.configuration.view",
                        "factory.inventory.configuration.manage", "factory.inventory.valuation.manage",
                        "factory.inventory.catalog.manage",
                        "factory.inventory.stock.post",
                        "factory.inventory.valuation.view",
                        "factory.inventory.production.post",
                        "factory.production-execution.operation.complete",
                        "factory.product-definition.configuration.view",
                        "factory.product-definition.configuration.manage",
                        "factory.production-execution.floor.view",
                        "factory.production-execution.configuration.view",
                        "factory.production-execution.configuration.manage",
                        "factory.production-execution.labour.record",
                        "factory.production-execution.labour.manage",
                    ],
                },
                RoleDefinition {
                    code: "viewer",
                    name: "viewer",
                    description: "Walkthrough floor operator without Inventory cost view",
                    grant_all: false,
                    capabilities: &[
                        "factory.production-execution.floor.view",
                        "factory.production-execution.labour.record",
                    ],
                },
            ],
        },
    )
}

#[path = "job_shop_orders/follow_ups.rs"]
mod follow_ups;
#[path = "job_shop_orders/sales_versions.rs"]
mod sales_versions;

type Error = Box<dyn std::error::Error>;
type State = Box<dyn LiveState<Scope, DbError>>;

struct Actor {
    scope: Scope,
    token: String,
    browser: BrowserAuth,
}

struct BrowserAuth {
    app: &'static bilibi_web::App,
    token: String,
}

impl PlanAuthority for BrowserAuth {
    fn verify<'a>(&'a self, tx: &'a Transaction<'_>) -> ProofFuture<'a, PlanIdentity> {
        Box::pin(async move {
            let scope = self.app.security.sessions.hold(tx, &self.token).await?;
            Ok(PlanIdentity {
                scope,
                credential_binding: format!("browser:{}", self.token),
            })
        })
    }
}

fn verify(label: &str, ok: bool) -> Result<(), Error> {
    if !ok {
        return Err(format!("{label}: unexpected runtime result").into());
    }
    println!("{label}: verified");
    Ok(())
}

fn dec(s: &str) -> Decimal {
    Decimal::from_str(s).expect("valid decimal")
}

async fn login(
    db: &mut bilibi_database::Db,
    app: &'static bilibi_web::App,
    email: &str,
) -> Result<Actor, Error> {
    let l = app
        .user
        .login(db, email, bilibi_walkthrough_fixture::PASSWORD)
        .await?;
    let scope = app.security.guard(db, &l.token).await?;
    Ok(Actor {
        scope,
        token: l.token.clone(),
        browser: BrowserAuth {
            app,
            token: l.token,
        },
    })
}

async fn mount_page(
    db: &mut bilibi_database::Db,
    pages: &PageService<Scope, DbError>,
    who: &Actor,
    operation: &'static str,
    path: HashMap<String, String>,
    query: HashMap<String, String>,
) -> Result<State, Error> {
    let mut state = pages
        .0
        .mount(PageRequest {
            db,
            operation,
            scope: Some(&who.scope),
            path: &path,
            query: &query,
            body: &[],
            framed: false,
        })
        .await?
        .ok_or_else(|| format!("{operation} did not mount a live state"))?;
    state
        .update(LiveRequest {
            db,
            scope: &who.scope,
            credential: &who.token,
            input: LiveInput::Refresh,
        })
        .await?;
    Ok(state)
}

async fn refresh_html(
    db: &mut bilibi_database::Db,
    state: &mut State,
    who: &Actor,
) -> Result<String, Error> {
    Ok(state
        .update(LiveRequest {
            db,
            scope: &who.scope,
            credential: &who.token,
            input: LiveInput::Refresh,
        })
        .await?
        .html
        .as_str()
        .to_owned())
}

async fn fire(
    db: &mut bilibi_database::Db,
    app: &'static bilibi_web::App,
    state: &mut State,
    who: &Actor,
    payload: Value,
) -> Result<LiveBody, Error> {
    let name = payload["type"].as_str().unwrap_or("").to_owned();
    let contracts = app
        .services
        .get::<bilibi_agent_api::page::PageContracts>(bilibi_agent_api::page::SERVICE)?;
    let event = bilibi_database::page_write::Event {
        service: "factory/production_execution.pages",
        permit: contracts.permit("factory/production_execution.pages", &name),
        name,
    };
    Ok(bilibi_database::page_write::during(event, async {
        state
            .update(LiveRequest {
                db,
                scope: &who.scope,
                credential: &who.token,
                input: LiveInput::Event(&payload),
            })
            .await
    })
    .await?)
}

async fn plan_commit(
    db: &mut bilibi_database::Db,
    plans: &Plans,
    who: &Actor,
    key: &str,
    input: Value,
) -> Result<Value, Error> {
    let ops = [PlannedOperation {
        key: key.into(),
        input,
    }];
    let preview = plans.preview(db, &who.browser, &ops).await?;
    if preview["valid"] != true {
        return Err(format!("preview invalid for {key}: {preview}").into());
    }
    let committed = plans.commit(db, &who.scope, &who.browser, &ops).await?;
    Ok(committed["results"][0]["result"]["result"].clone())
}

async fn publish_event(
    boundary: &bilibi_database::MutationBoundary,
    db: &mut bilibi_database::Db,
    events: &Events,
    scope: &Scope,
    name: &'static str,
    subject: &str,
    key: &str,
    payload: Value,
) -> Result<(), Error> {
    let client = db.get_mut().await?;
    let mut tx = boundary
        .begin(client, scope.mutation_context("commerce.sales.publish"))
        .await?;
    events
        .record(
            &mut tx,
            NewEvent {
                name,
                subject,
                key,
                payload,
            },
        )
        .await?;
    tx.commit().await?;
    Ok(())
}

async fn wait_event_ack(db: &mut bilibi_database::Db, key: &str) -> Result<(), Error> {
    for _ in 0..80 {
        let ok = {
            let client = db.get().await?;
            client
                .query_opt(
                    "SELECT d.last_error, d.delivered_at IS NOT NULL
                     FROM base_events_deliveries d
                     JOIN base_events e ON e.id = d.event_id
                     WHERE e.event_key = $1 AND d.subscriber = $2",
                    &[&key, &SALES_ORDER_SUBSCRIBER],
                )
                .await?
                .is_some_and(|r| r.get::<_, Option<String>>(0).is_none() && r.get::<_, bool>(1))
        };
        db.release();
        if ok {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    Err(format!("event {key} was not acknowledged by {SALES_ORDER_SUBSCRIBER}").into())
}

async fn wait_delivery_settled(db: &mut bilibi_database::Db, event_key: &str) -> Result<(), Error> {
    for _ in 0..80 {
        let settled = {
            let client = db.get().await?;
            client
                .query_opt(
                    "SELECT settled_at IS NOT NULL
                     FROM factory_production_sales_deliveries
                     WHERE event_key = $1",
                    &[&event_key],
                )
                .await?
                .is_some_and(|r| r.get::<_, bool>(0))
        };
        db.release();
        if settled {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    Err(format!("sales delivery {event_key} did not settle").into())
}

async fn wip_events_for_order(
    db: &mut bilibi_database::Db,
    order_id: i64,
) -> Result<Vec<Value>, Error> {
    let rows = {
        let client = db.get().await?;
        client
            .query(
                "SELECT payload
                 FROM base_events
                 WHERE tenant_id = 1
                   AND name = $1
                   AND (payload->>'order_id')::bigint = $2
                 ORDER BY id ASC",
                &[&WIP_COST_POSTED_EVENT, &order_id],
            )
            .await?
    };
    db.release();
    Ok(rows.into_iter().map(|r| r.get::<_, Value>(0)).collect())
}

fn sales_order_confirmed_payload(
    order_id: i64,
    order_number: &str,
    customer_code: &str,
    description: &str,
    qty: &str,
    unit: &str,
    eta: Option<&str>,
) -> Value {
    json!({
        "company_id": 1,
        "order_id": order_id,
        "order_number": order_number,
        "revision": 1,
        "status": "confirmed",
        "customer_kind": "company",
        "customer_id": 1,
        "customer_code": customer_code,
        "currency_code": "MYR",
        "shipping": { "eta": eta },
        "part_index": 1,
        "part_count": 1,
        "lines": [{
            "line_number": 1,
            "product_id": null,
            "product_code": null,
            "description": description,
            "quantity": qty,
            "unit": unit,
            "unit_price": "150.00",
            "price_includes_tax": false,
        }]
    })
}

fn delivery_payload(
    delivery_id: i64,
    delivery_number: &str,
    order_id: i64,
    order_number: &str,
    ordered_qty: &str,
    delivered_qty: &str,
    unit: &str,
) -> Value {
    json!({
        "company_id": 1,
        "delivery_id": delivery_id,
        "delivery_number": delivery_number,
        "revision": 1,
        "status": "delivered",
        "order_id": order_id,
        "order_number": order_number,
        "order_revision": 1,
        "part_index": 1,
        "part_count": 1,
        "lines": [{
            "line_number": 1,
            "order_line_number": 1,
            "product_id": null,
            "description": "Custom machined part",
            "ordered_quantity": ordered_qty,
            "quantity": delivered_qty,
            "unit": unit,
        }]
    })
}

#[tokio::main]
async fn main() -> Result<(), Error> {
    if std::env::var("BILIBI_FACTORY_FIXTURE").as_deref() != Ok("disposable") {
        return Err("set BILIBI_FACTORY_FIXTURE=disposable".into());
    }
    let pool = bilibi_database_pool::pool(&std::env::var("DATABASE_URL")?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    bilibi_walkthrough_fixture::install(db).await?;
    bilibi_walkthrough_fixture::set_instance_role(db, "development").await?;
    let origin = std::env::var("APP_ORIGIN").unwrap_or_else(|_| "http://localhost:35598".into());
    std::env::set_var("BILIBI_ENV", "development");
    let app: &'static bilibi_web::App = Box::leak(Box::new(bilibi_web::App::new(&pool, &origin)?));
    let modules = bilibi_web::modules()?;
    bilibi_database::seeds::run(db, &modules, app.services.catalog()?, &app.services).await?;
    app.step_up.set_enforced(false);
    app.services
        .get::<Grants>("base/authz.grants")?
        .reconcile(db)
        .await?;

    // Link manager (user 3) and viewer (user 2) to desks at company 1 so worker
    // time and company work authorization succeed cleanly.
    {
        let c = db.get().await?;
        c.query_one(
            "SELECT setval(pg_get_serial_sequence('persons','id'), (SELECT max(id) FROM persons))",
            &[],
        )
        .await?;
        for user_id in [2_i64, 3, 4] {
            c.execute(
                "WITH p AS (
                   INSERT INTO persons(tenant_id, name, kind, code)
                   SELECT tenant_id, name, 'human', 'job_shop_worker_' || id::text
                   FROM users WHERE tenant_id = 1 AND id = $1
                   RETURNING id, tenant_id
                 ), u AS (
                   UPDATE users u SET person_id = p.id FROM p
                   WHERE u.tenant_id = p.tenant_id AND u.id = $1 AND u.person_id IS NULL
                   RETURNING u.tenant_id, u.id
                 )
                 INSERT INTO user_desks(tenant_id, user_id, company_id)
                 SELECT tenant_id, id, 1 FROM u
                 ON CONFLICT DO NOTHING",
                &[&user_id],
            )
            .await?;
        }
    }
    db.release();

    let inventory = app
        .services
        .get::<Inventory>(bilibi_factory_inventory::SERVICE)?;
    let pe = app
        .services
        .get::<ProductionExecution>(bilibi_factory_production_execution::SERVICE)?;
    let pe_pages = app
        .services
        .get::<PageService<Scope, DbError>>("factory/production_execution.pages")?;
    let events = app.services.get::<Events>(bilibi_events::SERVICE)?;
    let queue = app
        .services
        .get::<bilibi_queue::Queue>(bilibi_queue::SERVICE)?;
    let boundary = app
        .services
        .get::<bilibi_database::MutationBoundary>("base/database.mutations")?;
    let registry = app.services.get::<Registry>("base/agent_api.registry")?;
    let plans = app.services.get::<Plans>("base/agent_api.plans")?;

    verify(
        "sales-order subscriber and WIP relief worker registered",
        events.subscribers().any(|k| k == SALES_ORDER_SUBSCRIBER)
            && queue.workers().get(WIP_RELIEF_WORKER).is_ok(),
    )?;

    let manager = login(db, app, "manager@example.test").await?;
    let viewer = login(db, app, "viewer@example.test").await?;
    let admin = login(db, app, "admin@example.test").await?;
    sales_versions::verify_active(app, db, &admin).await?;

    let grants = app.services.get::<Grants>("base/authz.grants")?;
    grants
        .set_system(
            db,
            &admin.scope,
            "domain-events",
            "events.delivery.deliver",
            Some(true),
        )
        .await?;
    grants
        .set_system(
            db,
            &admin.scope,
            "factory-production-execution",
            "factory.production-execution.configuration.manage",
            Some(true),
        )
        .await?;
    let (shutdown, receiver) = tokio::sync::watch::channel(false);
    let executor = bilibi_queue::Executor::from_services(
        &app.services,
        &pool,
        bilibi_queue::Config {
            concurrency: 2,
            poll_interval: Duration::from_millis(50),
            lease_seconds: 30,
            max_runtime: Duration::from_secs(60),
        },
    )?;
    let queue_worker = tokio::spawn(async move { executor.run(receiver).await });

    println!("== 1. Raw material receipt (3,000 mm alloy bar @ MYR 0.20/mm = MYR 600.00)");
    let unit_mm = inventory
        .create_unit(
            db,
            &manager.scope,
            1,
            &NewUnit {
                code: "mm".into(),
                name: "Millimetre".into(),
            },
        )
        .await?;
    let unit_pcs = inventory
        .create_unit(
            db,
            &manager.scope,
            1,
            &NewUnit {
                code: "pcs".into(),
                name: "Piece".into(),
            },
        )
        .await?;
    let loc_rack = inventory
        .create_location(
            db,
            &manager.scope,
            1,
            &NewLocation {
                code: "RACK".into(),
                name: "Bar rack".into(),
                cost_center: None,
            },
        )
        .await?;
    let loc_offcuts = inventory
        .create_location(
            db,
            &manager.scope,
            1,
            &NewLocation {
                code: "OFFCUTS".into(),
                name: "Offcut rack".into(),
                cost_center: None,
            },
        )
        .await?;
    let bar_material = inventory
        .create_material(
            db,
            &manager.scope,
            1,
            &NewItem {
                sku: "EN24-80MM".into(),
                title: "EN24 alloy bar 80 mm".into(),
                status: Some("active".into()),
                currency_code: Some("MYR".into()),
                ..NewItem::default()
            },
            unit_mm.id,
            &MaterialTyping::default(),
        )
        .await?;
    let _role_mach = pe
        .create_labour_role(
            db,
            &manager.scope,
            1,
            &json!({"code": "MACH", "label": "Machining"}),
        )
        .await?;

    let receipt = inventory
        .record_receipt(
            db,
            &manager.scope,
            1,
            &PostingRequest {
                request_id: "rcpt-en24-bar-01".into(),
                evidence: "Supplier delivery GRN-001".into(),
                lines: vec![StockLine {
                    item_id: bar_material.item_id,
                    location_id: Some(loc_rack.id),
                    quantity: dec("3000"),
                    observation: Observation::Measured,
                    unit_cost: Some(dec("0.20")),
                    identity: Some(NewIdentity {
                        kind: IdentityKind::Unit,
                        code: "BAR-EN24-01".into(),
                        dimensions: BTreeMap::new(),
                    }),
                    ..StockLine::default()
                }],
                ..PostingRequest::default()
            },
        )
        .await?;
    let bar_identity_id = receipt
        .entries
        .iter()
        .find(|e| e.role == "stock")
        .and_then(|e| e.identity_id)
        .ok_or("missing bar identity")?;
    let initial_val = inventory
        .get_material_valuation(db, &manager.scope, 1, bar_material.item_id, None)
        .await?;
    verify(
        "Row 1: 3,000 mm bar on hand valued at MYR 600.00 (0.20/mm)",
        dec(&initial_val.summary.on_hand_quantity) == dec("3000")
            && dec(&initial_val.summary.total_value) == dec("600.00"),
    )?;
    {
        let c = db.get().await?;
        let rcpt_event: Value = c
            .query_one(
                "SELECT payload FROM base_events
                 WHERE tenant_id = 1 AND name = 'factory/inventory.cost_posted'
                   AND (payload->>'transaction_id')::bigint = $1",
                &[&receipt.id],
            )
            .await?
            .get(0);
        verify(
            "Row 1: factory/inventory.cost_posted v1 debits raw_material +600.00 / credits GRNI",
            rcpt_event["account_role"] == "raw_material"
                && rcpt_event["counterpart_role"] == "goods_received_not_invoiced"
                && dec(rcpt_event["amount"].as_str().unwrap_or("0")) == dec("600.00"),
        )?;
    }
    db.release();

    println!(
        "== 2. Confirmed custom Sales Order #7 -> one-click custom job with zero catalogue setup"
    );
    publish_event(
        &boundary,
        db,
        &events,
        &manager.scope,
        "commerce/sales.order_confirmed",
        "sales_order:1:7",
        "sales.order_confirmed:7:v1",
        sales_order_confirmed_payload(
            7,
            "7",
            "CUST-07",
            "Custom gear 24T M2.0 per drawing #D-881",
            "12",
            "pcs",
            Some("2026-12-30"),
        ),
    )
    .await?;
    wait_event_ack(db, "sales.order_confirmed:7:v1").await?;

    let staged_read = registry
        .read(
            db,
            &manager.scope,
            "factory.production_execution.sales_order.list",
            &json!({"company_id": 1, "open_only": true}),
        )
        .await?;
    verify(
        "Row 2: sales_order.list exposes confirmed custom order #7 line 1",
        staged_read["result"]
            .as_array()
            .is_some_and(|rows| rows.len() == 1 && rows[0]["sales_order_id"] == 7),
    )?;

    // Verify Sales Order record embed renders on /commerce/sales-orders/7
    let mut so_panel = mount_page(
        db,
        &pe_pages,
        &manager,
        "sales-order-panel",
        HashMap::from([("id".into(), "7".into()), ("company_id".into(), "1".into())]),
        HashMap::new(),
    )
    .await?;
    let so_panel_html = refresh_html(db, &mut so_panel, &manager).await?;
    verify(
        "Row 2: Sales Order embed renders custom line and one-click Create production order",
        so_panel_html.contains("Custom gear 24T M2.0 per drawing #D-881")
            && so_panel_html.contains("Create production order"),
    )?;

    // Open job straight from /factory/orders?tab=sales_orders in one click
    let mut list_page = mount_page(
        db,
        &pe_pages,
        &manager,
        "orders",
        HashMap::new(),
        HashMap::from([("tab".into(), "sales_orders".into())]),
    )
    .await?;
    let sales_tab_html = refresh_html(db, &mut list_page, &manager).await?;
    verify(
        "Row 2: Confirmed sales orders tab renders #7 line 1 with Create order button",
        sales_tab_html.contains("#7")
            && sales_tab_html.contains("CUST-07")
            && sales_tab_html.contains("Custom gear 24T M2.0 per drawing #D-881")
            && sales_tab_html.contains("Create order"),
    )?;
    let opened_job = fire(
        db,
        app,
        &mut list_page,
        &manager,
        json!({"type": "open_sales_line_order", "sales_line": "7:1"}),
    )
    .await?;
    let redirect = opened_job.redirect.clone().unwrap_or_default();
    verify(
        "Row 2: one-click open_sales_line_order creates MO-7-1 and redirects without extra prompts",
        redirect.starts_with("/factory/orders/")
            && opened_job
                .flash
                .as_ref()
                .is_some_and(|(_, msg)| msg == "Production order created."),
    )?;
    let mo_7_1_id: i64 = redirect.rsplit('/').next().unwrap().parse()?;
    let (mo_7_1, mo_7_1_traveller) = pe
        .get_order_traveller(db, &manager.scope, 1, mo_7_1_id)
        .await?;
    verify(
        "Row 2: custom job holds sales line link, description, target qty/unit, due date, and null product/formula/routing",
        mo_7_1.code == "MO-7-1"
            && mo_7_1.is_custom()
            && mo_7_1.product_id.is_none()
            && mo_7_1.formula_version.is_none()
            && mo_7_1.routing_version.is_none()
            && mo_7_1.description.as_deref() == Some("Custom gear 24T M2.0 per drawing #D-881")
            && mo_7_1.sales_order_id == Some(7)
            && mo_7_1.sales_order_line_number == Some(1)
            && mo_7_1.sales_order_number.as_deref() == Some("7")
            && mo_7_1_traveller.quantity.as_deref() == Some("12")
            && mo_7_1_traveller.unit.as_deref() == Some("pcs")
            && mo_7_1_traveller.due_on.as_deref() == Some("2026-12-30"),
    )?;
    {
        let c = db.get().await?;
        let catalogue_counts: (i64, i64, i64, i64) = {
            let r = c
                .query_one(
                    "SELECT
                       (SELECT count(*) FROM core_products),
                       (SELECT count(*) FROM factory_product_definitions),
                       (SELECT count(*) FROM factory_formula_revisions),
                       (SELECT count(*) FROM factory_routing_revisions)",
                    &[],
                )
                .await?;
            (r.get(0), r.get(1), r.get(2), r.get(3))
        };
        verify(
            "Row 2: zero Core::Product, zero ProductDefinition, zero Formula, zero Routing rows created",
            catalogue_counts == (0, 0, 0, 0),
        )?;
    }
    db.release();

    // Verify base/records declaration resolves & searches custom production orders
    let resolved_ref = registry
        .read(
            db,
            &manager.scope,
            "base.records.resolve",
            &json!({
                "references": [{"kind": "factory_production_orders", "id": mo_7_1_id.to_string()}]
            }),
        )
        .await?;
    let searched_ref = registry
        .read(
            db,
            &manager.scope,
            "base.records.search",
            &json!({"kinds": ["factory_production_orders"], "text": "D-881"}),
        )
        .await?;
    verify(
        "Row 2: base/records resolves and searches custom job by drawing description",
        resolved_ref["result"]["references"][0]["label"] == "MO-7-1"
            && resolved_ref["result"]["references"][0]["path"]
                == format!("/factory/orders/{mo_7_1_id}")
            && searched_ref["result"]["hits"]
                .as_array()
                .is_some_and(|hits| hits.iter().any(|h| h["label"] == "MO-7-1")),
    )?;

    println!("== 3 & 4. Sawing offcut return (3,000 mm -> 1,800 mm remnant) & 6h 30m worker time");
    pe.release_order(db, &manager.scope, 1, mo_7_1_id, Some(1))
        .await?;
    pe.start_order(db, &manager.scope, 1, mo_7_1_id, Some(2))
        .await?;

    let mut detail = mount_page(
        db,
        &pe_pages,
        &manager,
        "order",
        HashMap::from([("id".into(), mo_7_1_id.to_string())]),
        HashMap::new(),
    )
    .await?;
    let _ = fire(
        db,
        app,
        &mut detail,
        &manager,
        json!({"type": "open_execution"}),
    )
    .await?;
    let instant = run_time::now(db, app, &manager.scope).await?;
    let _ = fire(
        db,
        app,
        &mut detail,
        &manager,
        json!({
            "type": "exec_change_head",
            "exec[operation_code]": "SAW",
            "exec[started_at]": instant,
            "exec[completed_at]": instant,
            "exec[resource_id]": "",
            "exec[evidence]": "Cut 12 blanks from BAR-EN24-01",
        }),
    )
    .await?;
    let _ = fire(
        db,
        app,
        &mut detail,
        &manager,
        json!({
            "type": "exec_change_input",
            "ein[row]": "0",
            "ein[item_id]": bar_material.item_id.to_string(),
            "ein[location_id]": loc_rack.id.to_string(),
            "ein[quantity]": "3000",
            "ein[identity_id]": bar_identity_id.to_string(),
        }),
    )
    .await?;
    let _ = fire(
        db,
        app,
        &mut detail,
        &manager,
        json!({"type": "exec_add_output"}),
    )
    .await?;
    let _ = fire(
        db,
        app,
        &mut detail,
        &manager,
        json!({
            "type": "exec_change_output",
            "eout[row]": "0",
            "eout[item_id]": bar_material.item_id.to_string(),
            "eout[location_id]": loc_offcuts.id.to_string(),
            "eout[quantity]": "1800",
            "eout[output_role]": "offcut",
            "eout[new_identity_kind]": "unit",
            "eout[new_identity_code]": "BAR-EN24-01-REM",
        }),
    )
    .await?;
    let _ = fire(
        db,
        app,
        &mut detail,
        &manager,
        json!({
            "type": "exec_change_extra",
            "extra[variance_evidence]": "1,200 mm cut into 12 blanks + kerf",
            "extra[variance_basis]": "measured",
        }),
    )
    .await?;
    let saved_saw = fire(
        db,
        app,
        &mut detail,
        &manager,
        json!({"type": "save_execution"}),
    )
    .await?;
    verify(
        "Row 3: unrouted resource-less SAW transform recorded via UI PageContracts",
        saved_saw.html.contains("Operation execution recorded."),
    )?;

    // Record 6h 30m finished time + clock in/out directly from /factory/orders/{id}
    let _ = fire(
        db,
        app,
        &mut detail,
        &manager,
        json!({"type": "open_record_time"}),
    )
    .await?;
    let saved_time = fire(
        db,
        app,
        &mut detail,
        &manager,
        json!({
            "type": "save_labour_entry",
            "time[started_at]": "2026-12-20T08:00",
            "time[stopped_at]": "2026-12-20T14:30",
            "time[note]": "Turning and gear cutting",
        }),
    )
    .await?;
    verify(
        "Row 4: 6h 30m worker time recorded directly on order detail page",
        saved_time.html.contains("Time recorded.") && saved_time.html.contains("6h 30m"),
    )?;
    let _ = fire(
        db,
        app,
        &mut detail,
        &manager,
        json!({"type": "open_clock_in"}),
    )
    .await?;
    let clocked_in = fire(db, app, &mut detail, &manager, json!({"type": "clock_in"})).await?;
    verify(
        "Row 4: inline clock in succeeds",
        clocked_in.html.contains("Clocked in."),
    )?;
    let open_entry_id = pe
        .list_labour(db, &manager.scope, 1, mo_7_1_id)
        .await?
        .into_iter()
        .find(|r| r["stopped_at"].is_null())
        .and_then(|r| r["id"].as_i64())
        .ok_or("missing open clock")?;
    let clocked_out = fire(
        db,
        app,
        &mut detail,
        &manager,
        json!({"type": "clock_out", "id": open_entry_id.to_string()}),
    )
    .await?;
    verify(
        "Row 4: inline clock out succeeds",
        clocked_out.html.contains("Clocked out."),
    )?;

    let rack_pos = inventory
        .get_stock_position(db, &manager.scope, 1, bar_material.item_id, loc_rack.id)
        .await?;
    let offcut_pos = inventory
        .get_stock_position(db, &manager.scope, 1, bar_material.item_id, loc_offcuts.id)
        .await?;
    let after_saw_val = inventory
        .get_material_valuation(db, &manager.scope, 1, bar_material.item_id, None)
        .await?;
    verify(
        "Row 3: 1,800 mm remnant sits in OFFCUTS valued at exact WACD MYR 360.00 (0.20/mm)",
        dec(&rack_pos.quantity) == Decimal::ZERO
            && dec(&offcut_pos.quantity) == dec("1800")
            && dec(&after_saw_val.summary.on_hand_quantity) == dec("1800")
            && dec(&after_saw_val.summary.total_value) == dec("360.00"),
    )?;

    let costs = pe
        .order_cost_summary(db, &manager.scope, 1, mo_7_1_id)
        .await?;
    verify(
        "Row 3: order_cost_summary reports MYR 240.00 material_cost and MYR 240.00 unabsorbed_wip",
        costs
            == vec![OrderCostSummary {
                currency_code: "MYR".into(),
                material_cost: "240.00".into(),
                unabsorbed_wip: "240.00".into(),
            }],
    )?;
    let detail_html = refresh_html(db, &mut detail, &manager).await?;
    verify(
        "Addition (b): /factory/orders/{id} shows Material cost MYR 240.00 and WIP remaining MYR 240.00",
        detail_html.contains("Material cost")
            && detail_html.contains("MYR 240.00")
            && detail_html.contains("WIP relieved to cost")
            && detail_html.contains("MYR 0.00")
            && detail_html.contains("WIP remaining"),
    )?;

    // Verify floor viewer without factory.inventory.valuation.view sees no cost figures
    let mut viewer_detail = mount_page(
        db,
        &pe_pages,
        &viewer,
        "order",
        HashMap::from([("id".into(), mo_7_1_id.to_string())]),
        HashMap::new(),
    )
    .await?;
    let viewer_html = refresh_html(db, &mut viewer_detail, &viewer).await?;
    let viewer_get = registry
        .read(
            db,
            &viewer.scope,
            "factory.production_execution.order.get",
            &json!({"company_id": 1, "order_id": mo_7_1_id}),
        )
        .await?;
    verify(
        "Cost privacy: floor viewer without Inventory view sees order and time but zero cost figures",
        viewer_html.contains("MO-7-1")
            && !viewer_html.contains("Material cost")
            && !viewer_html.contains("240.00")
            && viewer_get["result"]["material_costs"].is_null(),
    )?;

    println!("== 5. Partial delivery 1 (5 of 12 pcs) -> proportional WIP relief MYR 100.00");
    publish_event(
        &boundary,
        db,
        &events,
        &manager.scope,
        "commerce/sales.delivery_delivered",
        "sales_delivery:1:101",
        "sales.delivery_delivered:101:1",
        delivery_payload(101, "101", 7, "7", "12", "5", "pcs"),
    )
    .await?;
    wait_delivery_settled(db, "sales.delivery_delivered:101:1").await?;

    let wip_after_d1 = wip_events_for_order(db, mo_7_1_id).await?;
    verify(
        "Row 5: partial delivery 5/12 emits wip_cost_posted v1 amount -100.00 (debit COGS, credit WIP)",
        wip_after_d1.len() == 1
            && wip_after_d1[0]["account_role"] == "work_in_progress"
            && wip_after_d1[0]["counterpart_role"] == "cost_of_goods_sold"
            && wip_after_d1[0]["reason"] == "delivery"
            && dec(wip_after_d1[0]["amount"].as_str().unwrap_or("0")) == dec("-100.00"),
    )?;
    let html_after_d1 = refresh_html(db, &mut detail, &manager).await?;
    verify(
        "Row 5: /factory/orders/{id} shows MYR 100.00 relieved and MYR 140.00 WIP remaining",
        html_after_d1.contains("MYR 100.00") && html_after_d1.contains("MYR 140.00"),
    )?;

    let viewer_get_relieved = registry
        .read(
            db,
            &viewer.scope,
            "factory.production_execution.order.get",
            &json!({"company_id": 1, "order_id": mo_7_1_id}),
        )
        .await?;
    verify(
        "Cost privacy: floor viewer without Inventory view cannot read WIP relief rows",
        viewer_get_relieved["result"]["wip_reliefs"].is_null()
            && pe
                .list_order_wip_reliefs(db, &viewer.scope, 1, mo_7_1_id)
                .await
                .is_err(),
    )?;

    println!("== 6. Final delivery 2 (7 of 12 pcs) + End order -> exact remainder MYR 140.00, 0.00 remaining");
    publish_event(
        &boundary,
        db,
        &events,
        &manager.scope,
        "commerce/sales.delivery_delivered",
        "sales_delivery:1:102",
        "sales.delivery_delivered:102:1",
        delivery_payload(102, "102", 7, "7", "12", "7", "pcs"),
    )
    .await?;
    wait_delivery_settled(db, "sales.delivery_delivered:102:1").await?;
    pe.end_order(db, &manager.scope, 1, mo_7_1_id, None).await?;

    let wip_after_d2 = wip_events_for_order(db, mo_7_1_id).await?;
    verify(
        "Row 6: final delivery 7/12 emits exact remainder -140.00 and end_order adds no duplicate event",
        wip_after_d2.len() == 2
            && dec(wip_after_d2[1]["amount"].as_str().unwrap_or("0")) == dec("-140.00")
            && pe.get_order(db, &manager.scope, 1, mo_7_1_id).await?.status == OrderStatus::Ended,
    )?;

    println!("== 7. ADR 48 non-divisible penny remainder & sales return reversal (MYR 250.00 across 12 pcs)");
    inventory
        .record_receipt(
            db,
            &manager.scope,
            1,
            &PostingRequest {
                request_id: "rcpt-en24-pool-02".into(),
                evidence: "Supplier delivery GRN-002".into(),
                lines: vec![StockLine {
                    item_id: bar_material.item_id,
                    location_id: Some(loc_rack.id),
                    quantity: dec("5000"),
                    observation: Observation::Measured,
                    unit_cost: Some(dec("0.20")),
                    ..StockLine::default()
                }],
                ..PostingRequest::default()
            },
        )
        .await?;
    publish_event(
        &boundary,
        db,
        &events,
        &manager.scope,
        "commerce/sales.order_confirmed",
        "sales_order:1:8",
        "sales.order_confirmed:8:v1",
        sales_order_confirmed_payload(
            8,
            "8",
            "CUST-08",
            "Helical pinion per drawing #D-902",
            "12",
            "pcs",
            None,
        ),
    )
    .await?;
    wait_event_ack(db, "sales.order_confirmed:8:v1").await?;
    let mo_8_1 = plan_commit(
        db,
        &plans,
        &manager,
        "factory.production_execution.order.create",
        json!({"company_id": 1, "code": "MO-8-1", "sales_order_id": 8, "sales_order_line_number": 1}),
    )
    .await?;
    let mo_8_1_id = mo_8_1["order"]["id"].as_i64().unwrap();
    pe.release_order(db, &manager.scope, 1, mo_8_1_id, None)
        .await?;
    pe.start_order(db, &manager.scope, 1, mo_8_1_id, None)
        .await?;
    let now_str = jiff::Timestamp::now().to_string();
    plan_commit(
        db,
        &plans,
        &manager,
        "factory.production_execution.operation.complete",
        json!({
            "company_id": 1,
            "order_id": mo_8_1_id,
            "request_id": "mo-8-1-cut",
            "operation_code": "CUT",
            "started_at": now_str,
            "completed_at": now_str,
            "evidence": "Draw 1,250 mm (MYR 250.00)",
            "inputs": [{"item_id": bar_material.item_id, "location_id": loc_rack.id, "quantity": "1250", "observation": "measured"}],
            "outputs": []
        }),
    )
    .await?;

    // Deliver 5/12 of 250.00 -> -104.17
    publish_event(
        &boundary,
        db,
        &events,
        &manager.scope,
        "commerce/sales.delivery_delivered",
        "sales_delivery:1:201",
        "sales.delivery_delivered:201:1",
        delivery_payload(201, "201", 8, "8", "12", "5", "pcs"),
    )
    .await?;
    wait_delivery_settled(db, "sales.delivery_delivered:201:1").await?;
    // Sales return 2 pcs -> net delivered 3/12 of 250.00 = 62.50 -> +41.67 reversal
    publish_event(
        &boundary,
        db,
        &events,
        &manager.scope,
        "commerce/sales.return_received",
        "sales_return:1:301",
        "sales.return_received:301:1",
        json!({
            "company_id": 1,
            "return_id": 301,
            "return_number": "RMA-301",
            "revision": 1,
            "status": "received",
            "order_id": 8,
            "order_number": "8",
            "order_revision": 1,
            "part_index": 1,
            "part_count": 1,
            "lines": [{
                "line_number": 1,
                "order_line_number": 1,
                "product_id": null,
                "ordered_quantity": "12",
                "quantity": "2",
                "unit": "pcs",
                "price_includes_tax": false
            }]
        }),
    )
    .await?;
    wait_delivery_settled(db, "sales.return_received:301:1").await?;
    // Final delivery 9 pcs -> net delivered 12/12 -> exact remainder -187.50 (62.50 + 187.50 = 250.00)
    publish_event(
        &boundary,
        db,
        &events,
        &manager.scope,
        "commerce/sales.delivery_delivered",
        "sales_delivery:1:202",
        "sales.delivery_delivered:202:1",
        delivery_payload(202, "202", 8, "8", "12", "9", "pcs"),
    )
    .await?;
    wait_delivery_settled(db, "sales.delivery_delivered:202:1").await?;

    let mo_8_events = wip_events_for_order(db, mo_8_1_id).await?;
    let mo_8_amounts: Vec<Decimal> = mo_8_events
        .iter()
        .map(|e| dec(e["amount"].as_str().unwrap()))
        .collect();
    verify(
        "ADR 48: 5/12 (-104.17), return 2 pcs (+41.67), final 9 pcs (-187.50) sum to exact -250.00",
        mo_8_amounts == vec![dec("-104.17"), dec("41.67"), dec("-187.50")]
            && mo_8_amounts.iter().copied().sum::<Decimal>() == dec("-250.00"),
    )?;

    println!("== 8. Addition (a): Cancelled order AND short-delivered end_order relieve 100% of remaining WIP");
    // Case A1: Sales Order #9 cancelled after partial delivery (3 of 10 pcs on MYR 120.00 WIP)
    publish_event(
        &boundary,
        db,
        &events,
        &manager.scope,
        "commerce/sales.order_confirmed",
        "sales_order:1:9",
        "sales.order_confirmed:9:v1",
        sales_order_confirmed_payload(
            9,
            "9",
            "CUST-09",
            "Custom spline shaft #D-910",
            "10",
            "pcs",
            None,
        ),
    )
    .await?;
    wait_event_ack(db, "sales.order_confirmed:9:v1").await?;
    let mo_9_1 = plan_commit(
        db,
        &plans,
        &manager,
        "factory.production_execution.order.create",
        json!({"company_id": 1, "code": "MO-9-1", "sales_order_id": 9, "sales_order_line_number": 1}),
    )
    .await?;
    let mo_9_1_id = mo_9_1["order"]["id"].as_i64().unwrap();
    pe.release_order(db, &manager.scope, 1, mo_9_1_id, None)
        .await?;
    pe.start_order(db, &manager.scope, 1, mo_9_1_id, None)
        .await?;
    let now_9 = jiff::Timestamp::now().to_string();
    plan_commit(
        db,
        &plans,
        &manager,
        "factory.production_execution.operation.complete",
        json!({
            "company_id": 1,
            "order_id": mo_9_1_id,
            "request_id": "mo-9-1-cut",
            "operation_code": "TURN",
            "started_at": now_9,
            "completed_at": now_9,
            "evidence": "Draw 600 mm (MYR 120.00)",
            "inputs": [{"item_id": bar_material.item_id, "location_id": loc_rack.id, "quantity": "600", "observation": "measured"}],
            "outputs": []
        }),
    )
    .await?;
    publish_event(
        &boundary,
        db,
        &events,
        &manager.scope,
        "commerce/sales.delivery_delivered",
        "sales_delivery:1:401",
        "sales.delivery_delivered:401:1",
        delivery_payload(401, "401", 9, "9", "10", "3", "pcs"),
    )
    .await?;
    wait_delivery_settled(db, "sales.delivery_delivered:401:1").await?;
    publish_event(
        &boundary,
        db,
        &events,
        &manager.scope,
        "commerce/sales.order_status_changed",
        "sales_order:1:9",
        "sales.order_status_changed:9:cancelled",
        json!({
            "company_id": 1,
            "order_id": 9,
            "order_number": "9",
            "order_status": "cancelled"
        }),
    )
    .await?;
    wait_event_ack(db, "sales.order_status_changed:9:cancelled").await?;

    let refused_cancelled = plans
        .preview(
            db,
            &manager.browser,
            &[PlannedOperation {
                key: "factory.production_execution.order.create".into(),
                input: json!({"company_id": 1, "code": "MO-9-2", "sales_order_id": 9, "sales_order_line_number": 1}),
            }],
        )
        .await?;
    verify(
        "Addition (a): cancelled sales order refuses opening another job",
        refused_cancelled["valid"] == false,
    )?;

    plan_commit(
        db,
        &plans,
        &manager,
        "factory.production_execution.order.end",
        json!({"company_id": 1, "order_id": mo_9_1_id}),
    )
    .await?;
    let mo_9_events = wip_events_for_order(db, mo_9_1_id).await?;
    verify(
        "Addition (a): ending MO-9-1 on cancelled SO #9 relieves 100% of remaining MYR 84.00 WIP to COGS",
        mo_9_events.len() == 2
            && dec(mo_9_events[0]["amount"].as_str().unwrap()) == dec("-36.00")
            && mo_9_events[1]["reason"] == "order_ended"
            && dec(mo_9_events[1]["amount"].as_str().unwrap()) == dec("-84.00"),
    )?;

    // Case A2: Active Sales Order #10 ends short at 3/10 pcs (MYR 100.00 WIP -> -30.00 then -70.00 on end_order)
    publish_event(
        &boundary,
        db,
        &events,
        &manager.scope,
        "commerce/sales.order_confirmed",
        "sales_order:1:10",
        "sales.order_confirmed:10:v1",
        sales_order_confirmed_payload(
            10,
            "10",
            "CUST-10",
            "Short-closed custom bush #D-920",
            "10",
            "pcs",
            None,
        ),
    )
    .await?;
    wait_event_ack(db, "sales.order_confirmed:10:v1").await?;
    let mo_10_1 = plan_commit(
        db,
        &plans,
        &manager,
        "factory.production_execution.order.create",
        json!({"company_id": 1, "code": "MO-10-1", "sales_order_id": 10, "sales_order_line_number": 1}),
    )
    .await?;
    let mo_10_1_id = mo_10_1["order"]["id"].as_i64().unwrap();
    pe.release_order(db, &manager.scope, 1, mo_10_1_id, None)
        .await?;
    pe.start_order(db, &manager.scope, 1, mo_10_1_id, None)
        .await?;
    let now_10 = jiff::Timestamp::now().to_string();
    plan_commit(
        db,
        &plans,
        &manager,
        "factory.production_execution.operation.complete",
        json!({
            "company_id": 1,
            "order_id": mo_10_1_id,
            "request_id": "mo-10-1-cut",
            "operation_code": "TURN",
            "started_at": now_10,
            "completed_at": now_10,
            "evidence": "Draw 500 mm (MYR 100.00)",
            "inputs": [{"item_id": bar_material.item_id, "location_id": loc_rack.id, "quantity": "500", "observation": "measured"}],
            "outputs": []
        }),
    )
    .await?;
    publish_event(
        &boundary,
        db,
        &events,
        &manager.scope,
        "commerce/sales.delivery_delivered",
        "sales_delivery:1:501",
        "sales.delivery_delivered:501:1",
        delivery_payload(501, "501", 10, "10", "10", "3", "pcs"),
    )
    .await?;
    wait_delivery_settled(db, "sales.delivery_delivered:501:1").await?;
    pe.end_order(db, &manager.scope, 1, mo_10_1_id, None)
        .await?;

    // Late delivery after end_order must not double-relieve
    publish_event(
        &boundary,
        db,
        &events,
        &manager.scope,
        "commerce/sales.delivery_delivered",
        "sales_delivery:1:502",
        "sales.delivery_delivered:502:1",
        delivery_payload(502, "502", 10, "10", "10", "2", "pcs"),
    )
    .await?;
    wait_delivery_settled(db, "sales.delivery_delivered:502:1").await?;
    let mo_10_events = wip_events_for_order(db, mo_10_1_id).await?;
    verify(
        "Addition (a): short-delivered order.end relieves remaining -70.00 and ignores late delivery",
        mo_10_events.len() == 2
            && dec(mo_10_events[0]["amount"].as_str().unwrap()) == dec("-30.00")
            && mo_10_events[1]["reason"] == "order_ended"
            && dec(mo_10_events[1]["amount"].as_str().unwrap()) == dec("-70.00"),
    )?;

    // Case A3: Standalone custom job via UI modal with planned steps + SQL immutability trigger
    let mut create_page = mount_page(
        db,
        &pe_pages,
        &manager,
        "orders",
        HashMap::new(),
        HashMap::new(),
    )
    .await?;
    let _ = fire(
        db,
        app,
        &mut create_page,
        &manager,
        json!({"type": "open_create"}),
    )
    .await?;
    let created_standalone = fire(
        db,
        app,
        &mut create_page,
        &manager,
        json!({
            "type": "create_order",
            "order[mode]": "custom",
            "order[code]": "MO-JIG-01",
            "order[description]": "Shop fixture plate per sketch #SK-12",
            "order[steps_text]": "MILL: Face and bore datum holes\nDEBURR: Break sharp edges",
        }),
    )
    .await?;
    let jig_id: i64 = created_standalone
        .redirect
        .as_deref()
        .unwrap_or("")
        .rsplit('/')
        .next()
        .unwrap()
        .parse()?;
    let (_, jig_traveller) = pe
        .get_order_traveller(db, &manager.scope, 1, jig_id)
        .await?;
    verify(
        "Standalone custom job freezes ad-hoc planned steps without ProductDefinition",
        jig_traveller.operations.len() == 2
            && jig_traveller.operations[0].code == "MILL"
            && jig_traveller.operations[1].code == "DEBURR",
    )?;
    pe.release_order(db, &manager.scope, 1, jig_id, None)
        .await?;
    pe.start_order(db, &manager.scope, 1, jig_id, None).await?;
    let now_jig = jiff::Timestamp::now().to_string();
    plan_commit(
        db,
        &plans,
        &manager,
        "factory.production_execution.operation.complete",
        json!({
            "company_id": 1,
            "order_id": jig_id,
            "request_id": "mo-jig-01-mill",
            "operation_code": "MILL",
            "started_at": now_jig,
            "completed_at": now_jig,
            "evidence": "Draw 200 mm (MYR 40.00)",
            "inputs": [{"item_id": bar_material.item_id, "location_id": loc_rack.id, "quantity": "200", "observation": "measured"}],
            "outputs": []
        }),
    )
    .await?;
    verify(
        "Standalone custom job holds 0 relieved while open",
        wip_events_for_order(db, jig_id).await?.is_empty(),
    )?;
    pe.end_order(db, &manager.scope, 1, jig_id, None).await?;
    let jig_events = wip_events_for_order(db, jig_id).await?;
    verify(
        "Standalone custom job relieves 100% (-40.00) on end_order",
        jig_events.len() == 1
            && jig_events[0]["reason"] == "order_ended"
            && dec(jig_events[0]["amount"].as_str().unwrap()) == dec("-40.00"),
    )?;

    follow_ups::run(
        app,
        db,
        &manager,
        &follow_ups::Stores {
            length_unit: unit_mm.id,
            piece_unit: unit_pcs.id,
            rack: loc_rack.id,
            offcuts: loc_offcuts.id,
        },
    )
    .await?;
    sales_versions::run(app, db, &admin, &manager, bar_material.item_id, loc_rack.id).await?;

    // Leave one open custom job + one open confirmed sales order line ready for interactive browser proof
    publish_event(
        &boundary,
        db,
        &events,
        &manager.scope,
        "commerce/sales.order_confirmed",
        "sales_order:1:11",
        "sales.order_confirmed:11:v1",
        sales_order_confirmed_payload(
            11,
            "11",
            "CUST-11",
            "Spur gear 36T M2.5 per drawing #D-950",
            "8",
            "pcs",
            Some("2027-01-15"),
        ),
    )
    .await?;
    wait_event_ack(db, "sales.order_confirmed:11:v1").await?;
    publish_event(
        &boundary,
        db,
        &events,
        &manager.scope,
        "commerce/sales.order_confirmed",
        "sales_order:1:12",
        "sales.order_confirmed:12:v1",
        sales_order_confirmed_payload(
            12,
            "12",
            "CUST-12",
            "Replacement bevel gear pair per drawing #D-881-R",
            "4",
            "pcs",
            Some("2027-01-10"),
        ),
    )
    .await?;
    wait_event_ack(db, "sales.order_confirmed:12:v1").await?;
    let mo_live = plan_commit(
        db,
        &plans,
        &manager,
        "factory.production_execution.order.create",
        json!({
            "company_id": 1,
            "code": "MO-2026-042",
            "sales_order_id": 12,
            "sales_order_line_number": 1,
            "description": "Replacement bevel gear pair per drawing #D-881-R",
            "work_plan": {
                "target_quantity": "4",
                "target_unit_code": "pcs",
                "due_on": "2027-01-10",
                "steps": [
                    {"code": "SAW", "instructions": "Cut blanks 65 mm + 3 mm allowance"},
                    {"code": "TURN", "instructions": "Turn OD and bore H7"},
                    {"code": "GEAR-CUT", "instructions": "Cut 24 teeth M2.0"}
                ]
            }
        }),
    )
    .await?;
    let live_id = mo_live["order"]["id"].as_i64().unwrap();
    pe.release_order(db, &manager.scope, 1, live_id, None)
        .await?;
    pe.start_order(db, &manager.scope, 1, live_id, None).await?;
    let now_live = jiff::Timestamp::now().to_string();
    plan_commit(
        db,
        &plans,
        &manager,
        "factory.production_execution.operation.complete",
        json!({
            "company_id": 1,
            "order_id": live_id,
            "request_id": "mo-live-saw",
            "operation_code": "SAW",
            "started_at": now_live,
            "completed_at": now_live,
            "evidence": "Cut 4 gear blanks",
            "inputs": [{"item_id": bar_material.item_id, "location_id": loc_rack.id, "quantity": "400", "observation": "measured"}],
            "outputs": []
        }),
    )
    .await?;

    {
        let c = db.get().await?;
        let update_err = c
            .execute(
                "UPDATE factory_production_wip_reliefs SET relieved_amount = 0",
                &[],
            )
            .await;
        let delete_err = c
            .execute("DELETE FROM factory_production_wip_reliefs", &[])
            .await;
        verify(
            "SQL immutability trigger refuses UPDATE and DELETE on factory_production_wip_reliefs",
            update_err.is_err() && delete_err.is_err(),
        )?;
    }
    db.release();

    if let (Ok(chromium), Ok(pdf_dir)) = (
        std::env::var("FACTORY_TRAVELLER_CHROMIUM"),
        std::env::var("FACTORY_TRAVELLER_PROOF_DIR"),
    ) {
        let settings = app
            .services
            .get::<bilibi_settings::Settings>("base/settings.store")?;
        let client = db.get_mut().await?;
        let mut tx = boundary
            .begin(
                client,
                admin.scope.mutation_context("walkthrough.custom_traveller"),
            )
            .await?;
        settings
            .put(
                &mut tx,
                &admin.scope,
                bilibi_settings::Target::Global,
                "pdf.chromium.binary",
                json!(chromium),
            )
            .await?;
        tx.commit().await?;
        let download = app
            .services
            .get::<bilibi_ui::download::DownloadService<Scope, DbError>>(
                "factory/production_execution.traveller_download",
            )?;
        let folder = std::path::Path::new(&pdf_dir);
        std::fs::create_dir_all(folder)?;
        for (oid, file_name, expected_texts) in [
            (
                mo_7_1_id,
                "custom-zero-steps.pdf",
                vec![
                    "MO-7-1",
                    "Custom gear 24T M2.0 per drawing #D-881",
                    "12 pcs",
                ],
            ),
            (
                live_id,
                "custom-planned-steps.pdf",
                vec![
                    "MO-2026-042",
                    "Replacement bevel gear pair per drawing #D-881-R",
                    "GEAR-CUT",
                    "Cut 24 teeth M2.0",
                ],
            ),
        ] {
            let path = HashMap::from([("id".into(), oid.to_string())]);
            let query = HashMap::new();
            let pdf = download
                .0
                .serve(bilibi_ui::download::DownloadRequest {
                    db,
                    operation: "work-order-traveller",
                    scope: &manager.scope,
                    path: &path,
                    query: &query,
                })
                .await?;
            let out_path = folder.join(file_name);
            std::fs::write(&out_path, &pdf.bytes)?;
            let out = std::process::Command::new("pdftotext")
                .args(["-layout"])
                .arg(&out_path)
                .arg("-")
                .output()?;
            let text = String::from_utf8(out.stdout)?;
            let norm = text.split_whitespace().collect::<Vec<_>>().join(" ");
            verify(
                &format!("Custom traveller PDF {file_name} prints description and steps cleanly"),
                out.status.success() && expected_texts.iter().all(|needle| norm.contains(needle)),
            )?;
        }
    }

    println!(
        "job-shop-orders proof complete (completed_job={mo_7_1_id}, open_job={live_id}, open_sales_order=11)"
    );

    if std::env::var("BILIBI_JOB_SHOP_SERVE").as_deref() == Ok("yes") {
        let bind = std::env::var("BIND_ADDR").unwrap_or_else(|_| "127.0.0.1:35598".into());
        let listener = tokio::net::TcpListener::bind(&bind).await?;
        println!(
            "Serving job-shop-orders at {origin} (/factory/orders, /factory/orders?tab=sales_orders, /factory/orders/{live_id}, /factory/orders/{mo_7_1_id})"
        );
        axum::serve(listener, bilibi_web::staff_router(app.clone())).await?;
    }
    let _ = shutdown.send(true);
    let _ = queue_worker.await;
    Ok(())
}
