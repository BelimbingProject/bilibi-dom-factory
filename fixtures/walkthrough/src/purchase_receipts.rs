//! Supply Chain receiving subscriber proof: automatic stocked receipts,
//! lot-tracked identities, purchasing port lookup, reversals, idempotency,
//! receiving exceptions and full AI/page parity.
//! Run on a freshly migrated disposable database with `BILIBI_FACTORY_FIXTURE=disposable`.
//! Set `BIND_ADDR=127.0.0.1:3025` and `APP_ORIGIN=http://localhost:3025` to serve
//! the live app for browser checks after assertions complete.
use bilibi_agent_api::plans::{PlanAuthority, PlanIdentity, PlannedOperation, Plans};
use bilibi_authz::{
    grants::Grants, CapabilityDefinition, RoleDefinition, VocabularyContribution, VOCABULARY,
};
use bilibi_database::Error as DbError;
use bilibi_database_pool::Pool;
use bilibi_events::Recorded;
use bilibi_factory_inventory::{
    Decimal, IdentityKind, Inventory, MaterialTyping, NewItem, NewLocation, NewUnit,
    PostingRequest, PurchaseReceiptKind, PurchaseReceiptStatus, ResolvePurchaseReceipt, StockLine,
    RECEIVING_SUBSCRIBER, RECEIVING_WORKER,
};
use bilibi_ports::{answer, request, Port, PortClient, PortFuture, PortProvider, PORTS};
use bilibi_tenancy::{ProofFuture, Scope};
use bilibi_ui::page::{LiveInput, LiveRequest, PageRequest, PageService};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};
use tokio_postgres::Transaction;

bilibi_walkthrough_fixture::inventory::submit! {
    bilibi_walkthrough_fixture::registry::Module {
        id: "supply_chain/receiving",
        layer: bilibi_walkthrough_fixture::registry::Layer::Domains,
        dependencies: &["base/events"],
        migrations: &[],
        services: &[],
    }
}
bilibi_walkthrough_fixture::inventory::submit! {
    bilibi_walkthrough_fixture::registry::Contribution::new(
        bilibi_events::EVENTS,
        "supply_chain/receiving.goods_received",
        bilibi_walkthrough_fixture::registry::Provenance {
            module: "supply_chain/receiving",
            source: file!(),
            line: line!(),
        },
        &bilibi_events::EventType { version: 1 },
    )
}
bilibi_walkthrough_fixture::inventory::submit! {
    bilibi_walkthrough_fixture::registry::Contribution::new(
        bilibi_events::EVENTS,
        "supply_chain/receiving.receipt_reversed",
        bilibi_walkthrough_fixture::registry::Provenance {
            module: "supply_chain/receiving",
            source: file!(),
            line: line!(),
        },
        &bilibi_events::EventType { version: 1 },
    )
}

bilibi_walkthrough_fixture::inventory::submit! {
    bilibi_walkthrough_fixture::registry::Module {
        id: "supply_chain/purchasing",
        layer: bilibi_walkthrough_fixture::registry::Layer::Domains,
        dependencies: &["base/authz", "base/events", "base/ports"],
        migrations: &[],
        services: &[],
    }
}
bilibi_walkthrough_fixture::inventory::submit! {
    bilibi_walkthrough_fixture::registry::Contribution::new(
        bilibi_events::EVENTS,
        "supply_chain/purchasing.goods_returned",
        bilibi_walkthrough_fixture::registry::Provenance {
            module: "supply_chain/purchasing",
            source: file!(),
            line: line!(),
        },
        &bilibi_events::EventType { version: 1 },
    )
}
bilibi_walkthrough_fixture::inventory::submit! {
    bilibi_walkthrough_fixture::registry::Contribution::new(
        VOCABULARY,
        "supply_chain.purchasing.walkthrough",
        bilibi_walkthrough_fixture::registry::Provenance {
            module: "supply_chain/purchasing",
            source: file!(),
            line: line!(),
        },
        &VocabularyContribution {
            domains: &["supply-chain"],
            verbs: &[],
            capabilities: &[CapabilityDefinition::tenant("supply-chain.purchasing.view")],
            roles: &[
                RoleDefinition {
                    code: "tenant_owner",
                    name: "Tenant Owner",
                    description: "Contributed system role; reconciled explicitly",
                    grant_all: false,
                    capabilities: &["supply-chain.purchasing.view"],
                },
                RoleDefinition::staff(&["supply-chain.purchasing.view"]),
            ],
            system_principals: &[],
        },
    )
}

#[derive(Clone)]
struct MockOrderLine {
    external_item_ref: Option<String>,
    unit: String,
    unit_price: String,
    currency_code: String,
}

static ORDER_LINES: OnceLock<Mutex<HashMap<(i64, i64), MockOrderLine>>> = OnceLock::new();

fn order_lines() -> &'static Mutex<HashMap<(i64, i64), MockOrderLine>> {
    ORDER_LINES.get_or_init(|| Mutex::new(HashMap::new()))
}

struct MockOrderLinePort;
impl PortProvider for MockOrderLinePort {
    fn call<'a>(
        &'a self,
        _client: PortClient<'a>,
        scope: &'a Scope,
        body: Value,
    ) -> PortFuture<'a> {
        Box::pin(async move {
            let req: Value = request(body)?;
            let company_id = req
                .get("company_id")
                .and_then(Value::as_i64)
                .ok_or(DbError::NotFound)?;
            let line_id = req
                .get("line_id")
                .and_then(Value::as_i64)
                .ok_or(DbError::NotFound)?;
            if scope.principal().is_none() && scope.user() <= 0 {
                return Err(DbError::Forbidden);
            }
            let found = order_lines()
                .lock()
                .expect("order lines lock")
                .get(&(company_id, line_id))
                .cloned()
                .ok_or(DbError::NotFound)?;
            answer(&json!({
                "id": line_id,
                "external_item_ref": found.external_item_ref,
                "unit": found.unit,
                "unit_price": found.unit_price,
                "currency_code": found.currency_code,
            }))
        })
    }
}

bilibi_walkthrough_fixture::inventory::submit! {
    bilibi_walkthrough_fixture::registry::Contribution::new(
        PORTS,
        "supply_chain/purchasing.order_line",
        bilibi_walkthrough_fixture::registry::Provenance {
            module: "supply_chain/purchasing",
            source: file!(),
            line: line!(),
        },
        &Port { provider: &MockOrderLinePort },
    )
}

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();
bilibi_walkthrough_fixture::inventory::submit! {
    bilibi_walkthrough_fixture::registry::Contribution::new(
        VOCABULARY,
        "factory.receiving.roles",
        bilibi_walkthrough_fixture::registry::Provenance {
            module: "base/authz",
            source: file!(),
            line: line!(),
        },
        &VocabularyContribution {
            domains: &[],
            verbs: &[],
            capabilities: &[] as &[CapabilityDefinition],
            system_principals: &[],
            roles: &[RoleDefinition {
                code: "manager",
                name: "manager",
                description: "Walkthrough fixture role",
                grant_all: false,
                capabilities: &[
                    "factory.inventory.configuration.view",
                    "factory.inventory.configuration.manage", "factory.inventory.valuation.manage",
                    "factory.inventory.catalog.manage",
                    "factory.inventory.stock.post",
                    "factory.inventory.valuation.view",
                    "commerce.inventory.item.create",
                    "commerce.inventory.item.update",
                    "commerce.inventory.item.view",
                    "commerce.inventory.item.list",
                    "supply-chain.purchasing.view",
                ],
            }],
        },
    )
}

type Error = Box<dyn std::error::Error>;

fn check(label: &str, correct: bool) -> Result<(), Error> {
    if !correct {
        return Err(format!("{label}: unexpected result").into());
    }
    println!("{label}: verified");
    Ok(())
}

struct Browser {
    app: &'static bilibi_web::App,
    token: String,
}
impl PlanAuthority for Browser {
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

struct Actor {
    scope: Scope,
    browser: Browser,
}

async fn login_actor(
    db: &mut bilibi_database::Db,
    app: &'static bilibi_web::App,
    email: &str,
) -> Result<Actor, Error> {
    let login = app
        .user
        .login(db, email, bilibi_walkthrough_fixture::PASSWORD)
        .await?;
    Ok(Actor {
        scope: app.security.guard(db, &login.token).await?,
        browser: Browser {
            app,
            token: login.token,
        },
    })
}

async fn login(
    db: &mut bilibi_database::Db,
    app: &bilibi_web::App,
    email: &str,
) -> Result<Scope, Error> {
    let login = app
        .user
        .login(db, email, bilibi_walkthrough_fixture::PASSWORD)
        .await?;
    Ok(app.security.guard(db, &login.token).await?)
}

fn spawn_jobs(
    app: &bilibi_web::App,
    pool: &Pool,
) -> (
    tokio::sync::watch::Sender<bool>,
    tokio::task::JoinHandle<bilibi_database::Result<()>>,
) {
    let (shutdown, receiver) = tokio::sync::watch::channel(false);
    let executor = bilibi_queue::Executor::from_services(
        &app.services,
        pool,
        bilibi_queue::Config {
            concurrency: 2,
            poll_interval: Duration::from_millis(50),
            lease_seconds: 30,
            max_runtime: Duration::from_secs(60),
        },
    )
    .expect("queue executor");
    let running = tokio::spawn(async move { executor.run(receiver).await });
    (shutdown, running)
}

async fn stop_jobs(
    shutdown: tokio::sync::watch::Sender<bool>,
    running: tokio::task::JoinHandle<bilibi_database::Result<()>>,
) -> Result<(), Error> {
    let _ = shutdown.send(true);
    running.await??;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn receipt_payload(
    receipt_id: i64,
    receipt_number: i64,
    kind: &str,
    reverses_receipt_id: Option<i64>,
    reason: Option<&str>,
    order_id: i64,
    order_line_id: i64,
    line_number: i32,
    unit: &str,
    received_qty: &str,
    rejected_qty: &str,
    extra: Value,
) -> Value {
    let mut line = json!({
        "id": receipt_id * 10 + i64::from(line_number),
        "line_number": line_number,
        "order_line_id": order_line_id,
        "order_line_number": line_number,
        "description": format!("Purchased item line {line_number}"),
        "unit": unit,
        "ordered_quantity": "100",
        "received_quantity": received_qty,
        "rejected_quantity": rejected_qty,
        "rejection_reason": if rejected_qty == "0" { Value::Null } else { json!("Damaged") },
    });
    if let (Some(target), Some(src)) = (line.as_object_mut(), extra.as_object()) {
        for (k, v) in src {
            target.insert(k.clone(), v.clone());
        }
    }
    json!({
        "company_id": 1,
        "posting_id": receipt_id * 100,
        "posted_at": "2026-12-01T08:00:00Z",
        "receipt_id": receipt_id,
        "receipt_number": receipt_number,
        "kind": kind,
        "order_id": order_id,
        "order_number": order_id + 500,
        "supplier_id": 1,
        "reverses_receipt_id": reverses_receipt_id,
        "reason": reason,
        "received_on": "2026-12-01",
        "supplier_reference": format!("DO-{receipt_number}"),
        "notes": null,
        "part_index": line_number,
        "part_count": 1,
        "line": line,
    })
}

async fn publish_event(
    boundary: &bilibi_database::MutationBoundary,
    db: &mut bilibi_database::Db,
    events: &bilibi_events::Events,
    scope: &Scope,
    name: &str,
    subject: &str,
    key: &str,
    payload: &Value,
) -> Result<Recorded, Error> {
    let client = db.get_mut().await?;
    let mut tx = boundary
        .begin(
            client,
            scope.mutation_context("supply_chain.receiving.post"),
        )
        .await?;
    match events
        .record(
            &mut tx,
            bilibi_events::NewEvent {
                name,
                subject,
                key,
                payload: payload.clone(),
            },
        )
        .await
    {
        Ok(recorded) => {
            tx.commit().await?;
            Ok(recorded)
        }
        Err(error) => {
            tx.rollback().await?;
            Err(error.into())
        }
    }
}

async fn wait_settled(
    db: &mut bilibi_database::Db,
    inventory: &Inventory,
    scope: &Scope,
    event_key: &str,
) -> Result<bilibi_factory_inventory::PurchaseReceipt, Error> {
    for _ in 0..80 {
        let rows = inventory
            .list_purchase_receipts(db, scope, 1, None, Some(200))
            .await?;
        if let Some(found) = rows.into_iter().find(|r| r.event_key == event_key) {
            if found.status != PurchaseReceiptStatus::Pending {
                return Ok(found);
            }
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    Err(format!("purchase receipt {event_key} stayed pending").into())
}

async fn review_and_commit(
    plans: &Arc<Plans>,
    db: &mut bilibi_database::Db,
    who: &Actor,
    operation: &str,
    input: Value,
) -> Result<Value, Error> {
    let ops = [PlannedOperation {
        key: operation.into(),
        input,
    }];
    let review = plans.preview(db, &who.browser, &ops).await?;
    if review["valid"] != true {
        return Err(format!("plan preview for {operation} refused: {review}").into());
    }
    let committed = plans.commit(db, &who.scope, &who.browser, &ops).await?;
    Ok(committed["results"][0]["result"]["result"].clone())
}

async fn open_page(
    db: &mut bilibi_database::Db,
    page: &PageService<Scope, bilibi_database::Error>,
    scope: &Scope,
    operation: &'static str,
    path: &HashMap<String, String>,
    query: &HashMap<String, String>,
) -> Result<String, Error> {
    let mut state = page
        .0
        .mount(PageRequest {
            db,
            operation,
            scope: Some(scope),
            path,
            query,
            body: &[],
            framed: false,
        })
        .await?
        .ok_or("page not live")?;
    let body = state
        .update(LiveRequest {
            db,
            scope,
            credential: "",
            input: LiveInput::Refresh,
        })
        .await?;
    Ok(body.html)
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
    let origin = std::env::var("APP_ORIGIN").unwrap_or_else(|_| "http://localhost:35593".into());
    let app: &'static bilibi_web::App = Box::leak(Box::new(bilibi_web::App::new(&pool, &origin)?));
    let modules = bilibi_web::modules()?;
    bilibi_database::seeds::run(db, &modules, app.services.catalog()?, &app.services).await?;
    app.step_up.set_enforced(false);
    app.services
        .get::<Grants>("base/authz.grants")?
        .reconcile(db)
        .await?;

    let inventory = app
        .services
        .get::<Inventory>(bilibi_factory_inventory::SERVICE)?;
    let events = app
        .services
        .get::<bilibi_events::Events>(bilibi_events::SERVICE)?;
    let queue = app
        .services
        .get::<bilibi_queue::Queue>(bilibi_queue::SERVICE)?;
    let boundary = app
        .services
        .get::<bilibi_database::MutationBoundary>("base/database.mutations")?;
    let plans = app.services.get::<Plans>("base/agent_api.plans")?;

    check(
        "receiving subscriber registered",
        events.subscribers().any(|key| key == RECEIVING_SUBSCRIBER),
    )?;
    queue.workers().get(RECEIVING_WORKER)?;
    println!("receiving worker registered: verified");

    let manager_actor = login_actor(db, app, "manager@example.test").await?;
    let manager = manager_actor.scope.clone();
    let admin = login(db, app, "admin@example.test").await?;

    let kg = inventory
        .create_unit(
            db,
            &manager,
            1,
            &NewUnit {
                code: "KG".into(),
                name: "Kilogram".into(),
            },
        )
        .await?
        .id;
    let ea = inventory
        .create_unit(
            db,
            &manager,
            1,
            &NewUnit {
                code: "EA".into(),
                name: "Each".into(),
            },
        )
        .await?
        .id;
    let bx = inventory
        .create_unit(
            db,
            &manager,
            1,
            &NewUnit {
                code: "BOX".into(),
                name: "Box".into(),
            },
        )
        .await?
        .id;

    let main_loc = inventory
        .create_location(
            db,
            &manager,
            1,
            &NewLocation {
                code: "MAIN".into(),
                name: "Main warehouse".into(),
                cost_center: None,
            },
        )
        .await?
        .id;
    check(
        "the only stock location is the default",
        inventory
            .receiving_location(db, &manager, 1)
            .await?
            .as_deref()
            == Some("MAIN"),
    )?;
    let dock_loc = inventory
        .create_location(
            db,
            &manager,
            1,
            &NewLocation {
                code: "DOCK".into(),
                name: "Receiving dock".into(),
                cost_center: None,
            },
        )
        .await?
        .id;

    let lot_sup = inventory
        .create_material(
            db,
            &manager,
            1,
            &NewItem {
                sku: "LOT-SUP".into(),
                title: "Supplier Lot Material".into(),
                status: Some("active".into()),
                currency_code: Some("MYR".into()),
                ..NewItem::default()
            },
            kg,
            &MaterialTyping {
                lot_tracked: true,
                ..MaterialTyping::default()
            },
        )
        .await?;
    check("lot_tracked saved on create", lot_sup.lot_tracked)?;

    let lot_auto = inventory
        .create_material(
            db,
            &manager,
            1,
            &NewItem {
                sku: "LOT-AUTO".into(),
                title: "Auto Lot Material".into(),
                status: Some("active".into()),
                currency_code: Some("MYR".into()),
                ..NewItem::default()
            },
            ea,
            &MaterialTyping::default(),
        )
        .await?;
    check("lot_tracked defaults to false", !lot_auto.lot_tracked)?;
    let lot_auto = inventory
        .set_material_lot_tracked(db, &manager, 1, lot_auto.item_id, true)
        .await?;
    check("set_material_lot_tracked toggles on", lot_auto.lot_tracked)?;
    inventory
        .define_conversion(db, &manager, 1, lot_auto.item_id, bx, Decimal::from(12))
        .await?;

    let bulk = inventory
        .create_material(
            db,
            &manager,
            1,
            &NewItem {
                sku: "BULK-1".into(),
                title: "Bulk Material".into(),
                status: Some("active".into()),
                currency_code: Some("MYR".into()),
                ..NewItem::default()
            },
            kg,
            &MaterialTyping::default(),
        )
        .await?;

    let _usd_mat = inventory
        .create_material(
            db,
            &manager,
            1,
            &NewItem {
                sku: "USD-MAT".into(),
                title: "USD Material".into(),
                status: Some("active".into()),
                currency_code: Some("USD".into()),
                ..NewItem::default()
            },
            ea,
            &MaterialTyping::default(),
        )
        .await?;

    // Grant system permissions for event delivery and inventory posting.
    let grants = app.services.get::<Grants>("base/authz.grants")?;
    grants
        .set_system(
            db,
            &admin,
            "domain-events",
            "events.delivery.deliver",
            Some(true),
        )
        .await?;
    grants
        .set_system(
            db,
            &admin,
            "factory-inventory",
            "factory.inventory.configuration.manage",
            Some(true),
        )
        .await?;

    // Seed mock purchasing order lines for the port.
    {
        let mut lines = order_lines().lock().expect("lock");
        lines.insert(
            (1, 201),
            MockOrderLine {
                external_item_ref: Some("LOT-AUTO".into()),
                unit: "BOX".into(),
                unit_price: "24.00".into(),
                currency_code: "MYR".into(),
            },
        );
        lines.insert(
            (1, 202),
            MockOrderLine {
                external_item_ref: Some("USD-MAT".into()),
                unit: "EA".into(),
                unit_price: "10.00".into(),
                currency_code: "MYR".into(),
            },
        );
    }

    let (shutdown, running) = spawn_jobs(app, &pool);

    // 1. Missing location lands in exceptions, then configure default location & retry via agent plans.
    let key_1 = "posting:100:line:1";
    let p1 = receipt_payload(
        1,
        1,
        "receipt",
        None,
        None,
        10,
        101,
        1,
        "KG",
        "25",
        "0",
        json!({
            "sku": "LOT-SUP",
            "lot_code": "SUP-LOT-01",
            "unit_cost": "4.00",
            "currency_code": "MYR",
        }),
    );
    check(
        "first receipt event recorded",
        matches!(
            publish_event(
                &boundary,
                db,
                &events,
                &manager,
                "supply_chain/receiving.goods_received",
                "order:10",
                key_1,
                &p1,
            )
            .await?,
            Recorded::New(_)
        ),
    )?;
    let r1 = wait_settled(db, &inventory, &manager, key_1).await?;
    check(
        "missing location lands in exception",
        r1.status == PurchaseReceiptStatus::Exception
            && r1.exception_code.as_deref() == Some("location_unresolved"),
    )?;

    review_and_commit(
        &plans,
        db,
        &manager_actor,
        "factory.inventory.receiving_location.configure",
        json!({"company_id": 1, "location_code": "MAIN"}),
    )
    .await?;
    check(
        "default receiving location saved",
        inventory
            .receiving_location(db, &manager, 1)
            .await?
            .as_deref()
            == Some("MAIN"),
    )?;

    for _ in 0..80 {
        if inventory
            .get_purchase_receipt(db, &manager, 1, r1.id)
            .await?
            .transaction_id
            .is_some()
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let r1_after = inventory
        .get_purchase_receipt(db, &manager, 1, r1.id)
        .await?;
    check(
        "saving the location alone releases the receipt",
        r1_after.status == PurchaseReceiptStatus::Posted,
    )?;
    let tx1_id = r1_after.transaction_id.expect("tx1");
    let id1_id = r1_after.identity_id.expect("lot id1");
    let ident1 = inventory.get_identity(db, &manager, 1, id1_id).await?;
    check(
        "supplier lot identity created",
        ident1.kind == IdentityKind::Lot && ident1.code == "SUP-LOT-01",
    )?;
    let pos1 = inventory
        .get_stock_position(db, &manager, 1, lot_sup.item_id, main_loc)
        .await?;
    check(
        "supplier lot stock added at MAIN",
        inventory
            .same_quantity(db, &manager, 1, &pos1.quantity, "25")
            .await?,
    )?;

    // 2. Purchasing port lookup + conversion + auto-generated lot code + extended cost.
    let key_2 = "posting:200:line:1";
    let p2 = receipt_payload(
        2,
        2,
        "receipt",
        None,
        None,
        11,
        201,
        1,
        "BOX",
        "5",
        "0",
        json!({}),
    );
    publish_event(
        &boundary,
        db,
        &events,
        &manager,
        "supply_chain/receiving.goods_received",
        "order:11",
        key_2,
        &p2,
    )
    .await?;
    let r2 = wait_settled(db, &inventory, &manager, key_2).await?;
    check(
        "port-enriched receipt posted",
        r2.status == PurchaseReceiptStatus::Posted,
    )?;
    check(
        "auto-generated lot follows numbering rule",
        r2.resolved_lot_code.as_deref() == Some("LOT-2-1"),
    )?;
    let tx2 = inventory
        .get_transaction(db, &manager, 1, r2.transaction_id.expect("tx2"))
        .await?;
    let entry2 = tx2
        .entries
        .iter()
        .find(|e| e.role == "stock")
        .expect("stock");
    check(
        "converted native quantity is 60 EA and extended cost is 120",
        inventory
            .same_quantity(db, &manager, 1, &entry2.native_quantity, "60")
            .await?
            && inventory
                .same_quantity(
                    db,
                    &manager,
                    1,
                    entry2.extended_cost.as_deref().unwrap_or("0"),
                    "120",
                )
                .await?,
    )?;

    // 3. Non-lot-tracked item with explicit event location_code DOCK -> unidentified stock at DOCK.
    let key_3 = "posting:300:line:1";
    let p3 = receipt_payload(
        3,
        3,
        "receipt",
        None,
        None,
        12,
        301,
        1,
        "KG",
        "10",
        "0",
        json!({
            "sku": "BULK-1",
            "location_code": "DOCK",
            "unit_cost": "3.50",
            "currency_code": "MYR",
        }),
    );
    publish_event(
        &boundary,
        db,
        &events,
        &manager,
        "supply_chain/receiving.goods_received",
        "order:12",
        key_3,
        &p3,
    )
    .await?;
    let r3 = wait_settled(db, &inventory, &manager, key_3).await?;
    check(
        "non-lot-tracked item posted without lot at DOCK",
        r3.status == PurchaseReceiptStatus::Posted
            && r3.identity_id.is_none()
            && r3.resolved_location_id == Some(dock_loc),
    )?;

    // 4. Idempotency: re-publishing exact same key is Recorded::Existing and leaves stock unchanged.
    check(
        "duplicate event key ignored",
        matches!(
            publish_event(
                &boundary,
                db,
                &events,
                &manager,
                "supply_chain/receiving.goods_received",
                "order:12",
                key_3,
                &p3,
            )
            .await?,
            Recorded::Existing(_)
        ),
    )?;
    let pos3 = inventory
        .get_stock_position(db, &manager, 1, bulk.item_id, dock_loc)
        .await?;
    check(
        "duplicate leaves stock at 10",
        inventory
            .same_quantity(db, &manager, 1, &pos3.quantity, "10")
            .await?,
    )?;

    // 5. Rejected-only receipt line -> acknowledged without posting stock.
    let key_4 = "posting:400:line:1";
    let p4 = receipt_payload(
        4,
        4,
        "receipt",
        None,
        None,
        13,
        401,
        1,
        "KG",
        "0",
        "4",
        json!({"sku": "BULK-1"}),
    );
    publish_event(
        &boundary,
        db,
        &events,
        &manager,
        "supply_chain/receiving.goods_received",
        "order:13",
        key_4,
        &p4,
    )
    .await?;
    let r4 = wait_settled(db, &inventory, &manager, key_4).await?;
    check(
        "rejected-only line acknowledged",
        r4.status == PurchaseReceiptStatus::Acknowledged && r4.transaction_id.is_none(),
    )?;

    // 6. Receipt reversal -> Correction against tx1_id & SUP-LOT-01, zeroes stock.
    let key_5 = "posting:500:line:1";
    let p5 = receipt_payload(
        5,
        5,
        "reversal",
        Some(1),
        Some("Wrong delivery batch"),
        10,
        101,
        1,
        "KG",
        "25",
        "0",
        json!({}),
    );
    publish_event(
        &boundary,
        db,
        &events,
        &manager,
        "supply_chain/receiving.receipt_reversed",
        "order:10",
        key_5,
        &p5,
    )
    .await?;
    let r5 = wait_settled(db, &inventory, &manager, key_5).await?;
    check(
        "reversal posted correction",
        r5.status == PurchaseReceiptStatus::Posted
            && r5.kind == PurchaseReceiptKind::Reversal
            && r5.reverses_purchase_receipt_id == Some(r1.id),
    )?;
    let rev_tx = inventory
        .get_transaction(db, &manager, 1, r5.transaction_id.expect("rev tx"))
        .await?;
    check(
        "reversal corrects original receipt transaction",
        rev_tx.kind == "correction" && rev_tx.corrects_transaction_id == Some(tx1_id),
    )?;
    let pos1_after = inventory
        .get_stock_position(db, &manager, 1, lot_sup.item_id, main_loc)
        .await?;
    check(
        "reversed stock is zero",
        inventory
            .same_quantity(db, &manager, 1, &pos1_after.quantity, "0")
            .await?,
    )?;
    check(
        "reversed lot is depleted",
        inventory
            .get_identity_positions(db, &manager, 1, id1_id)
            .await?
            .is_empty(),
    )?;

    // 7. Reversal after partial consumption -> lands in exception (insufficient_stock) rather than going negative.
    let id2_id = r2.identity_id.expect("lot2");
    inventory
        .record_consumption(
            db,
            &manager,
            1,
            &PostingRequest {
                request_id: "consume-partial-lot-auto".into(),
                evidence: "Shop floor draw".into(),
                lines: vec![StockLine {
                    item_id: lot_auto.item_id,
                    location_id: Some(main_loc),
                    quantity: Decimal::from(10),
                    identity_id: Some(id2_id),
                    observation: bilibi_factory_inventory::Observation::Declared,
                    ..StockLine::default()
                }],
                ..PostingRequest::default()
            },
        )
        .await?;
    let key_6 = "posting:600:line:1";
    let p6 = receipt_payload(
        6,
        6,
        "reversal",
        Some(2),
        Some("Late return"),
        11,
        201,
        1,
        "BOX",
        "5",
        "0",
        json!({}),
    );
    publish_event(
        &boundary,
        db,
        &events,
        &manager,
        "supply_chain/receiving.receipt_reversed",
        "order:11",
        key_6,
        &p6,
    )
    .await?;
    let r6 = wait_settled(db, &inventory, &manager, key_6).await?;
    check(
        "consumed stock reversal lands in insufficient_stock exception",
        r6.status == PurchaseReceiptStatus::Exception
            && r6.exception_code.as_deref() == Some("insufficient_stock"),
    )?;
    let pos2_still = inventory
        .get_stock_position(db, &manager, 1, lot_auto.item_id, main_loc)
        .await?;
    check(
        "stock never went negative",
        inventory
            .same_quantity(db, &manager, 1, &pos2_still.quantity, "50")
            .await?,
    )?;

    // 8. Currency mismatch exception -> resolved with explicit unit_cost in item currency.
    let key_7 = "posting:700:line:1";
    let p7 = receipt_payload(
        7,
        7,
        "receipt",
        None,
        None,
        14,
        202,
        1,
        "EA",
        "3",
        "0",
        json!({}),
    );
    publish_event(
        &boundary,
        db,
        &events,
        &manager,
        "supply_chain/receiving.goods_received",
        "order:14",
        key_7,
        &p7,
    )
    .await?;
    let r7 = wait_settled(db, &inventory, &manager, key_7).await?;
    check(
        "currency mismatch lands in exception",
        r7.status == PurchaseReceiptStatus::Exception
            && r7.exception_code.as_deref() == Some("currency_mismatch"),
    )?;
    let resolved_7 = inventory
        .retry_purchase_receipt(
            db,
            &manager,
            1,
            r7.id,
            &ResolvePurchaseReceipt {
                unit_cost: Some(Decimal::from(3)),
                ..ResolvePurchaseReceipt::default()
            },
        )
        .await?;
    check(
        "currency mismatch resolved with explicit USD cost",
        resolved_7.status == PurchaseReceiptStatus::Posted,
    )?;

    // 9. Unknown item exception + reversal cancels unposted exception; plus another open exception for UI inspection.
    let key_8 = "posting:800:line:1";
    let p8 = receipt_payload(
        8,
        8,
        "receipt",
        None,
        None,
        15,
        801,
        1,
        "KG",
        "7",
        "0",
        json!({"sku": "UNKNOWN-SKU"}),
    );
    publish_event(
        &boundary,
        db,
        &events,
        &manager,
        "supply_chain/receiving.goods_received",
        "order:15",
        key_8,
        &p8,
    )
    .await?;
    let r8 = wait_settled(db, &inventory, &manager, key_8).await?;
    check(
        "unknown SKU lands in item_unresolved exception",
        r8.status == PurchaseReceiptStatus::Exception
            && r8.exception_code.as_deref() == Some("item_unresolved"),
    )?;
    let key_9 = "posting:900:line:1";
    let p9 = receipt_payload(
        9,
        9,
        "reversal",
        Some(8),
        Some("Cancelled wrong PO receipt"),
        15,
        801,
        1,
        "KG",
        "7",
        "0",
        json!({}),
    );
    publish_event(
        &boundary,
        db,
        &events,
        &manager,
        "supply_chain/receiving.receipt_reversed",
        "order:15",
        key_9,
        &p9,
    )
    .await?;
    let r9 = wait_settled(db, &inventory, &manager, key_9).await?;
    let r8_cancelled = inventory
        .get_purchase_receipt(db, &manager, 1, r8.id)
        .await?;
    check(
        "reversal cancels unposted exception",
        r9.status == PurchaseReceiptStatus::Acknowledged
            && r8_cancelled.status == PurchaseReceiptStatus::Cancelled,
    )?;

    // Leave one unresolved unknown-SKU exception for browser check too.
    let key_10 = "posting:1000:line:1";
    let p10 = receipt_payload(
        10,
        10,
        "receipt",
        None,
        None,
        16,
        1001,
        1,
        "KG",
        "12",
        "0",
        json!({"sku": "PENDING-MAP-SKU"}),
    );
    publish_event(
        &boundary,
        db,
        &events,
        &manager,
        "supply_chain/receiving.goods_received",
        "order:16",
        key_10,
        &p10,
    )
    .await?;
    let r10 = wait_settled(db, &inventory, &manager, key_10).await?;
    check(
        "open unknown-SKU exception ready for UI",
        r10.status == PurchaseReceiptStatus::Exception,
    )?;

    // 10. SQL immutability check on settled row.
    {
        let client = db.get().await?;
        let update_res = client
            .execute(
                "UPDATE factory_inventory_purchase_receipts SET status='pending' WHERE id=$1",
                &[&r1.id],
            )
            .await;
        check(
            "settled purchase receipt update refused by SQL trigger",
            update_res.is_err(),
        )?;
        let delete_res = client
            .execute(
                "DELETE FROM factory_inventory_purchase_receipts WHERE id=$1",
                &[&r1.id],
            )
            .await;
        check(
            "purchase receipt delete refused by SQL trigger",
            delete_res.is_err(),
        )?;
    }
    db.release();

    // Two 1.5 kg receipts at 0.33 must clear a single 0.99 bill. Undo
    // the first allocation and replace it while the second is still posted.
    for (id, original, unit, quantity, expected) in [
        (91, None, "KG", "1.5", "0.50"),
        (92, None, "kg", "1.5", "0.49"),
        (93, Some(91), "KG", "1.5", "-0.50"),
        (94, None, "KG", "1.5", "0.50"),
        (95, None, "KG", "1.5", "0.50"),
        (96, Some(92), "kg", "1.5", "-0.49"),
        (97, None, "KG", "0.01", "0.00"),
    ] {
        let (kind, name) = if original.is_some() {
            ("reversal", "supply_chain/receiving.receipt_reversed")
        } else {
            ("receipt", "supply_chain/receiving.goods_received")
        };
        let key = format!("posting:{}:line:1", id * 100);
        let payload = receipt_payload(
            id,
            id,
            kind,
            original,
            original.map(|_| "Replace receipt"),
            91,
            9101,
            1,
            unit,
            quantity,
            "0",
            json!({"sku":"BULK-1","location_code":"DOCK","unit_cost":"0.33","currency_code":"MYR"}),
        );
        publish_event(
            &boundary, db, &events, &manager, name, "order:91", &key, &payload,
        )
        .await?;
        let receipt = wait_settled(db, &inventory, &manager, &key).await?;
        let movement = inventory
            .get_transaction(
                db,
                &manager,
                1,
                receipt.transaction_id.ok_or("missing split receipt")?,
            )
            .await?;
        let cost = movement
            .entries
            .iter()
            .find(|e| e.role == "stock")
            .and_then(|e| e.extended_cost.as_deref())
            .ok_or("missing receipt cost")?;
        check(
            &format!("receipt {id} posts {expected}"),
            cost.parse::<Decimal>()? == expected.parse::<Decimal>()?,
        )?;
    }

    // A fully returned receipt leaves no rounding balance for its replacement.
    for id in [101, 102] {
        let key = format!("posting:{}:line:1", id * 100);
        let payload = receipt_payload(
            id,
            id,
            "receipt",
            None,
            None,
            101,
            10101,
            1,
            "KG",
            "1.5",
            "0",
            json!({"sku":"BULK-1","location_code":"DOCK","unit_cost":"0.33","currency_code":"MYR"}),
        );
        publish_event(
            &boundary,
            db,
            &events,
            &manager,
            "supply_chain/receiving.goods_received",
            "order:101",
            &key,
            &payload,
        )
        .await?;
        let receipt = wait_settled(db, &inventory, &manager, &key).await?;
        let movement = inventory
            .get_transaction(
                db,
                &manager,
                1,
                receipt.transaction_id.ok_or("missing replacement")?,
            )
            .await?;
        let amount = movement
            .entries
            .iter()
            .find(|e| e.role == "stock")
            .and_then(|e| e.extended_cost.as_deref())
            .ok_or("missing replacement cost")?;
        check(
            "replacement starts at the original price",
            amount.parse::<Decimal>()? == Decimal::new(50, 2),
        )?;
        if id == 101 {
            let key = "goods-returned:101:line:101";
            publish_event(
                &boundary,
                db,
                &events,
                &manager,
                "supply_chain/purchasing.goods_returned",
                "order:101",
                key,
                &json!({"company_id":1,"order_id":101,"order_line_id":10101,"return_id":101,
                "return_number":101,"return_line_id":101,"quantity":"1.5","unit":"KG"}),
            )
            .await?;
            let returned = wait_settled(db, &inventory, &manager, key).await?;
            check("full return posted", returned.transaction_id.is_some())?;
        }
    }

    // One returned box takes twelve pieces out of the original lot. The
    // remaining 38 pieces cannot cover another four boxes.
    for (id, quantity, posted) in [(1, "1", true), (2, "4", false)] {
        let key = format!("goods-returned:{id}:line:{id}");
        let payload = json!({"company_id":1,"order_id":11,"order_line_id":201,
            "return_id":id,"return_number":id,"return_line_id":id,"quantity":quantity,"unit":"box"});
        let name = "supply_chain/purchasing.goods_returned";
        publish_event(
            &boundary, db, &events, &manager, name, "order:11", &key, &payload,
        )
        .await?;
        let returned = wait_settled(db, &inventory, &manager, &key).await?;
        if posted {
            let movement = inventory
                .get_transaction(
                    db,
                    &manager,
                    1,
                    returned
                        .transaction_id
                        .ok_or("missing purchase return correction")?,
                )
                .await?;
            check(
                "purchase return corrects the original receipt and lot",
                movement.corrects_transaction_id == r2.transaction_id
                    && returned.identity_id == Some(id2_id)
                    && returned.resolved_location_id == Some(main_loc),
            )?;
            let count: i64 = db.get().await?.query_one(
                "SELECT count(*) FROM base_events WHERE tenant_id=$1 AND name='factory/inventory.cost_reversed'
                 AND payload->>'transaction_id'=$2 AND payload->>'counterpart_role'='goods_received_not_invoiced'
                 AND (payload->>'amount')::numeric=-24 AND (payload->>'quantity')::numeric=-12",
                &[&manager.tenant(),&movement.id.to_string()]).await?.get(0);
            check(
                "one box reverses 24 against goods received not invoiced",
                count == 1,
            )?;
            check(
                "purchase return replay is idempotent",
                matches!(
                    publish_event(
                        &boundary, db, &events, &manager, name, "order:11", &key, &payload
                    )
                    .await?,
                    Recorded::Existing(_)
                ),
            )?;
        } else {
            check(
                "used stock holds the entire purchase return",
                returned.exception_code.as_deref() == Some("insufficient_stock")
                    && returned.transaction_id.is_none(),
            )?;
        }
        let position = inventory
            .get_stock_position(db, &manager, 1, lot_auto.item_id, main_loc)
            .await?;
        check(
            "38 pieces remain",
            inventory
                .same_quantity(db, &manager, 1, &position.quantity, "38")
                .await?,
        )?;
    }

    let early = "goods-returned:3:line:3";
    publish_event(
        &boundary,
        db,
        &events,
        &manager,
        "supply_chain/purchasing.goods_returned",
        "order:98",
        early,
        &json!({"company_id":1,"order_id":98,"order_line_id":9801,"return_id":3,
        "return_number":3,"return_line_id":3,"quantity":"1.2345","unit":"KG"}),
    )
    .await?;
    let held = wait_settled(db, &inventory, &manager, early).await?;
    check(
        "a return cannot draw from another order",
        held.exception_code.as_deref() == Some("return_unmatched"),
    )?;
    let receipt = receipt_payload(
        98,
        98,
        "receipt",
        None,
        None,
        98,
        9801,
        1,
        "KG",
        "2",
        "0",
        json!({"sku":"BULK-1","location_code":"DOCK","unit_cost":"5","currency_code":"MYR"}),
    );
    publish_event(
        &boundary,
        db,
        &events,
        &manager,
        "supply_chain/receiving.goods_received",
        "order:98",
        "posting:9800:line:1",
        &receipt,
    )
    .await?;
    for _ in 0..80 {
        if inventory
            .get_purchase_receipt(db, &manager, 1, held.id)
            .await?
            .transaction_id
            .is_some()
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let retried = inventory
        .get_purchase_receipt(db, &manager, 1, held.id)
        .await?;
    let movement = inventory
        .get_transaction(
            db,
            &manager,
            1,
            retried.transaction_id.ok_or("early return still held")?,
        )
        .await?;
    let stock = movement
        .entries
        .iter()
        .find(|e| e.role == "stock")
        .ok_or("missing correction")?;
    check(
        "late receipt releases the exact fractional return at receipt cost",
        stock.native_quantity.parse::<Decimal>()? == Decimal::new(-12345, 4)
            && stock
                .extended_cost
                .as_deref()
                .ok_or("missing cost")?
                .parse::<Decimal>()?
                == Decimal::new(-617, 2),
    )?;

    // 11. Page checks.
    let pages = app
        .services
        .get::<PageService<Scope, bilibi_database::Error>>("factory/inventory.pages")?;
    let mut query = HashMap::new();
    query.insert("tab".into(), "exceptions".into());
    let none = HashMap::new();
    let stock_html = open_page(db, &pages, &manager, "stock", &none, &query).await?;
    check(
        "stock exceptions tab renders open exceptions",
        stock_html.contains("receiving-exceptions-table")
            && stock_html.contains("PENDING-MAP-SKU")
            && stock_html.contains("search=PENDING-MAP-SKU")
            && stock_html.contains("Retry stock posting")
            && stock_html.contains("Purchase return #2"),
    )?;
    let receipt = HashMap::from([
        ("company_id".into(), "1".into()),
        ("id".into(), "10".into()),
        ("panel".into(), "receipt-panel".into()),
    ]);
    let warning = open_page(db, &pages, &manager, "receipt-warning", &receipt, &none).await?;
    let details = open_page(db, &pages, &manager, "receipt-stock", &receipt, &none).await?;
    check(
        "the receipt points to the failed line and offers the missing material and a retry",
        warning.contains("Line 1 not added to stock")
            && warning.contains("#receipt-stock-details")
            && details.contains("No material matched SKU PENDING-MAP-SKU.")
            && details.contains("search=PENDING-MAP-SKU")
            && details.contains("Retry stock posting")
            && details.contains(&format!("retry-exception-{}", r10.id)),
    )?;
    // The panel on Purchasing's return page: posted, held, and a return that
    // Inventory never heard of.
    for (return_id, expected) in [
        (1, "Taken out of stock at "),
        (
            2,
            "1 line not taken out of stock · Check the stock left from this receipt.",
        ),
        (999, ""),
    ] {
        let path = HashMap::from([
            ("company_id".into(), "1".into()),
            ("id".into(), return_id.to_string()),
            ("panel".into(), "return-panel".into()),
        ]);
        let html = open_page(db, &pages, &manager, "return-stock", &path, &none).await?;
        check(
            "the return panel says what happened to the stock, under the host's ID",
            html.contains("id=\"return-panel\"")
                && html.contains(expected)
                && html.contains("data-card") != expected.is_empty(),
        )?;
    }
    let materials_html = open_page(db, &pages, &manager, "materials", &none, &none).await?;
    check(
        "materials page renders Lot tracked column",
        materials_html.contains("Lot tracked"),
    )?;

    stop_jobs(shutdown, running).await?;

    if let Ok(bind_addr) = std::env::var("BIND_ADDR") {
        println!("serving walkthrough app at {origin} (bound to {bind_addr})");
        let listener = tokio::net::TcpListener::bind(&bind_addr).await?;
        axum::serve(listener, bilibi_web::staff_router(app.clone())).await?;
    }

    println!("purchase receipts: ok");
    Ok(())
}
