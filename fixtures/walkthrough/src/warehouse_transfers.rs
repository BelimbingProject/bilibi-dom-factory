//! Supply Chain warehouse transfer order subscriber proof:
//! partial ship -> receipt -> second ship -> close with variance (lot identity,
//! WACD valuation, and PR #64 cost events at each step), idempotency, held
//! exceptions (unknown location, unknown lot, insufficient stock) and retry,
//! AI parity, and /factory/stock?tab=transfer_exceptions page rendering.
//!
//! Run on a freshly migrated disposable database with `BILIBI_FACTORY_FIXTURE=disposable`.
//! Set `BIND_ADDR=127.0.0.1:3026` and `APP_ORIGIN=http://localhost:3026` to serve
//! the live app for browser checks after assertions complete.
use bilibi_agent_api::plans::{PlanAuthority, PlanIdentity, PlannedOperation, Plans};
use bilibi_authz::{
    grants::Grants, CapabilityDefinition, RoleDefinition, VocabularyContribution, VOCABULARY,
};
use bilibi_database_pool::Pool;
use bilibi_events::Recorded;
use bilibi_factory_inventory::{
    Decimal, IdentityKind, Inventory, InventoryRole, MaterialTyping, NewIdentity, NewItem,
    NewLocation, NewUnit, Observation, PostingRequest, StockLine, WarehouseTransfer,
    WarehouseTransferKind, WarehouseTransferStatus, COST_POSTED_EVENT, COST_REVERSED_EVENT,
    TRANSFER_SUBSCRIBER, TRANSFER_WORKER,
};
use bilibi_tenancy::{ProofFuture, Scope};
use bilibi_ui::page::{LiveInput, LiveRequest, PageRequest, PageService};
use serde_json::{json, Value};
use std::{collections::HashMap, str::FromStr, sync::Arc, time::Duration};
use tokio_postgres::Transaction;

mod desks;

bilibi_walkthrough_fixture::inventory::submit! {
    bilibi_walkthrough_fixture::registry::Module {
        id: "supply_chain/warehouse",
        layer: bilibi_walkthrough_fixture::registry::Layer::Domains,
        dependencies: &["base/events"],
        migrations: &[],
        services: &[],
    }
}
bilibi_walkthrough_fixture::inventory::submit! {
    bilibi_walkthrough_fixture::registry::Contribution::new(
        bilibi_events::EVENTS,
        "supply_chain/warehouse.shipment_shipped",
        bilibi_walkthrough_fixture::registry::Provenance {
            module: "supply_chain/warehouse",
            source: file!(),
            line: line!(),
        },
        &bilibi_events::EventType { version: 1 },
    )
}
bilibi_walkthrough_fixture::inventory::submit! {
    bilibi_walkthrough_fixture::registry::Contribution::new(
        bilibi_events::EVENTS,
        "supply_chain/warehouse.receipt_received",
        bilibi_walkthrough_fixture::registry::Provenance {
            module: "supply_chain/warehouse",
            source: file!(),
            line: line!(),
        },
        &bilibi_events::EventType { version: 1 },
    )
}
bilibi_walkthrough_fixture::inventory::submit! {
    bilibi_walkthrough_fixture::registry::Contribution::new(
        bilibi_events::EVENTS,
        "supply_chain/warehouse.order_closed",
        bilibi_walkthrough_fixture::registry::Provenance {
            module: "supply_chain/warehouse",
            source: file!(),
            line: line!(),
        },
        &bilibi_events::EventType { version: 1 },
    )
}

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();
bilibi_walkthrough_fixture::inventory::submit! {
    bilibi_walkthrough_fixture::registry::Contribution::new(
        VOCABULARY,
        "factory.warehouse.transfer.roles",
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
            roles: &[
                RoleDefinition {
                    code: "manager",
                    name: "manager",
                    description: "Walkthrough fixture role",
                    grant_all: false,
                    capabilities: &[
                        "factory.inventory.configuration.view",
                        "factory.inventory.configuration.manage",
                        "factory.inventory.valuation.manage",
                        "factory.inventory.catalog.manage",
                        "factory.inventory.stock.post",
                        "factory.inventory.valuation.view",
                        "commerce.inventory.item.create",
                        "commerce.inventory.item.update",
                        "commerce.inventory.item.view",
                        "commerce.inventory.item.list",
                    ],
                },
                RoleDefinition {
                    code: "viewer",
                    name: "viewer",
                    description: "Transfer operator without valuation.manage",
                    grant_all: false,
                    capabilities: &[
                        "factory.inventory.configuration.view",
                        "factory.inventory.configuration.manage",
                        "factory.inventory.stock.post",
                    ],
                },
            ],
        },
    )
}

type Error = Box<dyn std::error::Error>;

fn ts(iso: &str) -> std::time::SystemTime {
    iso.parse::<jiff::Timestamp>().expect("timestamp").into()
}

fn dec(s: &str) -> Decimal {
    Decimal::from_str(s).expect("decimal")
}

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
        .begin(client, scope.mutation_context("walkthrough.publish_event"))
        .await?;
    let recorded = events
        .record(
            &mut tx,
            bilibi_events::NewEvent {
                name,
                subject,
                key,
                payload: payload.clone(),
            },
        )
        .await?;
    tx.commit().await?;
    Ok(recorded)
}

async fn wait_settled(
    db: &bilibi_database::Db,
    inventory: &Inventory,
    scope: &Scope,
    event_key: &str,
) -> Result<WarehouseTransfer, Error> {
    for _ in 0..80 {
        let rows = inventory
            .list_warehouse_transfers(db, scope, 1, None, Some(500))
            .await?;
        if let Some(found) = rows.into_iter().find(|r| r.event_key == event_key) {
            if found.status != WarehouseTransferStatus::Pending {
                return Ok(found);
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Err(format!("warehouse transfer {event_key} stayed pending").into())
}

async fn cost_events_since(
    db: &bilibi_database::Db,
    tenant: i64,
    after_id: i64,
) -> Result<Vec<(i64, String, String, Value)>, Error> {
    let client = db.get().await?;
    let rows = client
        .query(
            "SELECT id, name, event_key, payload FROM base_events \
             WHERE tenant_id=$1 AND publisher='factory/inventory' AND id > $2 \
             ORDER BY id ASC",
            &[&tenant, &after_id],
        )
        .await?;
    Ok(rows
        .into_iter()
        .map(|r| (r.get(0), r.get(1), r.get(2), r.get(3)))
        .collect())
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
    query: &HashMap<String, String>,
) -> Result<String, Error> {
    let path = HashMap::new();
    let mut state = page
        .0
        .mount(PageRequest {
            db,
            operation,
            scope: Some(scope),
            path: &path,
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

#[allow(clippy::too_many_arguments)]
fn ship_payload(
    order_id: i64,
    transfer_number: i64,
    shipment_id: i64,
    shipment_number: i32,
    shipment_line_id: i64,
    line_number: i32,
    source: &str,
    in_transit: &str,
    destination: &str,
    item_ref: &str,
    unit: &str,
    lot_code: Option<&str>,
    quantity: &str,
) -> Value {
    json!({
        "company_id": 1,
        "transfer_order_id": order_id,
        "transfer_number": transfer_number,
        "shipment_id": shipment_id,
        "shipment_number": shipment_number,
        "shipped_on": "2026-12-06",
        "shipped_at": "2026-12-06T08:00:00.000000Z",
        "source_location_code": source,
        "in_transit_location_code": in_transit,
        "destination_location_code": destination,
        "carrier_reference": format!("TRK-{shipment_id}"),
        "notes": null,
        "part_index": line_number,
        "part_count": 1,
        "line": {
            "id": shipment_line_id,
            "line_number": line_number,
            "transfer_order_line_id": order_id * 100 + 1,
            "order_line_number": 1,
            "item_ref": item_ref,
            "description": format!("Transfer item {item_ref}"),
            "unit": unit,
            "lot_code": lot_code,
            "quantity": quantity,
        }
    })
}

#[allow(clippy::too_many_arguments)]
fn receipt_payload(
    order_id: i64,
    transfer_number: i64,
    receipt_id: i64,
    receipt_number: i32,
    receipt_line_id: i64,
    shipment_id: i64,
    shipment_number: i32,
    shipment_line_id: i64,
    line_number: i32,
    source: &str,
    in_transit: &str,
    destination: &str,
    item_ref: &str,
    unit: &str,
    lot_code: Option<&str>,
    quantity: &str,
) -> Value {
    json!({
        "company_id": 1,
        "transfer_order_id": order_id,
        "transfer_number": transfer_number,
        "receipt_id": receipt_id,
        "receipt_number": receipt_number,
        "received_on": "2026-12-06",
        "received_at": "2026-12-06T09:00:00.000000Z",
        "source_location_code": source,
        "in_transit_location_code": in_transit,
        "destination_location_code": destination,
        "notes": null,
        "part_index": line_number,
        "part_count": 1,
        "line": {
            "id": receipt_line_id,
            "line_number": line_number,
            "transfer_order_line_id": order_id * 100 + 1,
            "order_line_number": 1,
            "shipment_id": shipment_id,
            "shipment_number": shipment_number,
            "shipment_line_id": shipment_line_id,
            "item_ref": item_ref,
            "description": format!("Transfer item {item_ref}"),
            "unit": unit,
            "lot_code": lot_code,
            "quantity": quantity,
        }
    })
}

#[allow(clippy::too_many_arguments)]
fn close_payload(
    order_id: i64,
    transfer_number: i64,
    part_index: i32,
    part_count: i32,
    reason: &str,
    source: &str,
    in_transit: &str,
    destination: &str,
    variance_line: Option<Value>,
) -> Value {
    json!({
        "company_id": 1,
        "transfer_order_id": order_id,
        "transfer_number": transfer_number,
        "closed_at": "2026-12-06T10:00:00.000000Z",
        "reason": reason,
        "source_location_code": source,
        "in_transit_location_code": in_transit,
        "destination_location_code": destination,
        "part_index": part_index,
        "part_count": part_count,
        "variance_line": variance_line,
    })
}

async fn print_positions(
    db: &bilibi_database::Db,
    inv: &Inventory,
    scope: &Scope,
    label: &str,
    item_id: i64,
    locs: &[(&str, i64)],
) -> Result<Vec<(String, String)>, Error> {
    let mut out = Vec::new();
    for (name, loc_id) in locs {
        let pos = inv
            .get_stock_position(db, scope, 1, item_id, *loc_id)
            .await?;
        out.push(((*name).to_owned(), pos.quantity));
    }
    println!("{label} on-hand: {out:?}");
    Ok(out)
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
    desks::assign_viewer_and_manager(db, &[]).await?;
    let origin = std::env::var("APP_ORIGIN").unwrap_or_else(|_| "http://localhost:35594".into());
    let app: &'static bilibi_web::App = Box::leak(Box::new(bilibi_web::App::new(&pool, &origin)?));
    app.step_up.set_enforced(false);
    app.services
        .get::<Grants>("base/authz.grants")?
        .reconcile(db)
        .await?;

    let inventory_arc = app
        .services
        .get::<Inventory>(bilibi_factory_inventory::SERVICE)?;
    let inventory = &*inventory_arc;
    let events_arc = app
        .services
        .get::<bilibi_events::Events>(bilibi_events::SERVICE)?;
    let events = &*events_arc;
    let queue = app
        .services
        .get::<bilibi_queue::Queue>(bilibi_queue::SERVICE)?;
    let boundary_arc = app
        .services
        .get::<bilibi_database::MutationBoundary>("base/database.mutations")?;
    let boundary = &*boundary_arc;
    let plans = &app.services.get::<Plans>("base/agent_api.plans")?;

    check(
        "warehouse transfer subscriber registered",
        events.subscribers().any(|key| key == TRANSFER_SUBSCRIBER),
    )?;
    queue.workers().get(TRANSFER_WORKER)?;
    println!("warehouse transfer worker registered: verified");

    let manager_actor = login_actor(db, app, "manager@example.test").await?;
    let manager = manager_actor.scope.clone();
    let transfer_operator = login_actor(db, app, "viewer@example.test").await?;
    let admin = login(db, app, "admin@example.test").await?;

    // Grant domain-events and factory-inventory system principals in tenant 1.
    grants_setup(app, db, &admin).await?;

    // Setup units, locations, materials, conversion, and initial stock.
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
    let box_unit = inventory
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
    let loc_main = inventory
        .create_location(
            db,
            &manager,
            1,
            &NewLocation {
                code: "WH-MAIN".into(),
                name: "Main Warehouse".into(),
                cost_center: Some("CC-MAIN".into()),
            },
        )
        .await?
        .id;
    let loc_transit = inventory
        .create_location(
            db,
            &manager,
            1,
            &NewLocation {
                code: "WH-TRANSIT".into(),
                name: "In Transit".into(),
                cost_center: Some("CC-TRANSIT".into()),
            },
        )
        .await?
        .id;
    let loc_dest = inventory
        .create_location(
            db,
            &manager,
            1,
            &NewLocation {
                code: "WH-DEST".into(),
                name: "Branch Warehouse".into(),
                cost_center: Some("CC-DEST".into()),
            },
        )
        .await?
        .id;

    let mat_lot = inventory
        .create_material(
            db,
            &manager,
            1,
            &NewItem {
                sku: "MAT-LOT".into(),
                title: "Lot-Tracked Resin".into(),
                status: Some("active".into()),
                currency_code: Some("MYR".into()),
                ..NewItem::default()
            },
            kg,
            &MaterialTyping {
                inventory_role: Some(InventoryRole::RawMaterial),
                ..MaterialTyping::default()
            },
        )
        .await?;
    inventory
        .set_material_lot_tracked(db, &manager, 1, mat_lot.item_id, true)
        .await?;

    let mat_bulk = inventory
        .create_material(
            db,
            &manager,
            1,
            &NewItem {
                sku: "MAT-BULK".into(),
                title: "Bulk Polymer".into(),
                status: Some("active".into()),
                currency_code: Some("MYR".into()),
                ..NewItem::default()
            },
            kg,
            &MaterialTyping {
                inventory_role: Some(InventoryRole::FinishedGoods),
                ..MaterialTyping::default()
            },
        )
        .await?;
    inventory
        .define_conversion(db, &manager, 1, mat_bulk.item_id, box_unit, dec("10"))
        .await?;

    // Receive 100 KG of MAT-LOT (LOT-01) @ 10.00 MYR/KG and 50 KG of MAT-BULK @ 20.00 MYR/KG.
    let rcpt_lot = inventory
        .record_receipt(
            db,
            &manager,
            1,
            &PostingRequest {
                request_id: "wt-init-lot".into(),
                evidence: "Initial receipt LOT-01".into(),
                effective_at: Some(ts("2026-12-06T07:00:00Z")),
                lines: vec![StockLine {
                    item_id: mat_lot.item_id,
                    location_id: Some(loc_main),
                    quantity: dec("100"),
                    observation: Observation::Measured,
                    unit_cost: Some(dec("10.00")),
                    identity: Some(NewIdentity {
                        kind: IdentityKind::Lot,
                        code: "LOT-01".into(),
                        dimensions: Default::default(),
                    }),
                    ..StockLine::default()
                }],
                ..PostingRequest::default()
            },
        )
        .await?;
    let lot_01_id = rcpt_lot
        .entries
        .iter()
        .find(|e| e.role == "stock")
        .and_then(|e| e.identity_id)
        .expect("LOT-01 identity_id");

    inventory
        .record_receipt(
            db,
            &manager,
            1,
            &PostingRequest {
                request_id: "wt-init-bulk".into(),
                evidence: "Initial receipt BULK".into(),
                effective_at: Some(ts("2026-12-06T07:00:00Z")),
                lines: vec![StockLine {
                    item_id: mat_bulk.item_id,
                    location_id: Some(loc_main),
                    quantity: dec("50"),
                    observation: Observation::Measured,
                    unit_cost: Some(dec("20.00")),
                    ..StockLine::default()
                }],
                ..PostingRequest::default()
            },
        )
        .await?;

    let (shutdown, running) = spawn_jobs(app, &pool);
    let locs = [
        ("WH-MAIN", loc_main),
        ("WH-TRANSIT", loc_transit),
        ("WH-DEST", loc_dest),
    ];

    // Step 1: Partial ship #1 (40 KG of MAT-LOT LOT-01: WH-MAIN -> WH-TRANSIT).
    let mut cursor = cost_events_since(db, 1, 0)
        .await?
        .last()
        .map(|e| e.0)
        .unwrap_or(0);
    let key_ship1 = "shipment:101:line:1";
    publish_event(
        boundary,
        db,
        events,
        &manager,
        "supply_chain/warehouse.shipment_shipped",
        "transfer_order:1001",
        key_ship1,
        &ship_payload(
            1001,
            1001,
            101,
            1,
            1011,
            1,
            "WH-MAIN",
            "WH-TRANSIT",
            "WH-DEST",
            "MAT-LOT",
            "KG",
            Some("LOT-01"),
            "40",
        ),
    )
    .await?;
    let s1 = wait_settled(db, inventory, &manager, key_ship1).await?;
    check(
        "partial ship #1 posted",
        s1.status == WarehouseTransferStatus::Posted
            && s1.kind == WarehouseTransferKind::Shipment
            && s1.identity_id == Some(lot_01_id),
    )?;
    let pos_after_s1 = print_positions(
        db,
        inventory,
        &manager,
        "After ship #1",
        mat_lot.item_id,
        &locs,
    )
    .await?;
    check(
        "after ship #1 positions (60/40/0)",
        inventory
            .same_quantity(db, &manager, 1, &pos_after_s1[0].1, "60")
            .await?
            && inventory
                .same_quantity(db, &manager, 1, &pos_after_s1[1].1, "40")
                .await?
            && inventory
                .same_quantity(db, &manager, 1, &pos_after_s1[2].1, "0")
                .await?,
    )?;
    let ev_s1 = cost_events_since(db, 1, cursor).await?;
    println!("Ship #1 cost events ({}): {:?}", ev_s1.len(), ev_s1);
    check(
        "ship #1 produced 2 transfer cost_posted legs (-400/+400)",
        ev_s1.len() == 2
            && ev_s1.iter().all(|(_, name, _, p)| {
                name == COST_POSTED_EVENT
                    && p["movement_kind"] == "transfer"
                    && p["counterpart_role"] == "inventory_transfer"
                    && p["lot_code"] == "LOT-01"
            })
            && ev_s1[0].3["analytical_dimensions"]["location_code"] == "WH-MAIN"
            && dec(ev_s1[0].3["amount"].as_str().unwrap()) == dec("-400")
            && ev_s1[1].3["analytical_dimensions"]["location_code"] == "WH-TRANSIT"
            && dec(ev_s1[1].3["amount"].as_str().unwrap()) == dec("400"),
    )?;
    cursor = ev_s1.last().unwrap().0;

    // Step 2: Receipt #1 (35 KG of MAT-LOT LOT-01: WH-TRANSIT -> WH-DEST).
    let key_rcpt1 = "receipt:201:line:1";
    publish_event(
        boundary,
        db,
        events,
        &manager,
        "supply_chain/warehouse.receipt_received",
        "transfer_order:1001",
        key_rcpt1,
        &receipt_payload(
            1001,
            1001,
            201,
            1,
            2011,
            101,
            1,
            1011,
            1,
            "WH-MAIN",
            "WH-TRANSIT",
            "WH-DEST",
            "MAT-LOT",
            "KG",
            Some("LOT-01"),
            "35",
        ),
    )
    .await?;
    let r1 = wait_settled(db, inventory, &manager, key_rcpt1).await?;
    check(
        "receipt #1 posted",
        r1.status == WarehouseTransferStatus::Posted
            && r1.kind == WarehouseTransferKind::Receipt
            && r1.identity_id == Some(lot_01_id),
    )?;
    let pos_after_r1 = print_positions(
        db,
        inventory,
        &manager,
        "After receipt #1",
        mat_lot.item_id,
        &locs,
    )
    .await?;
    check(
        "after receipt #1 positions (60/5/35)",
        inventory
            .same_quantity(db, &manager, 1, &pos_after_r1[0].1, "60")
            .await?
            && inventory
                .same_quantity(db, &manager, 1, &pos_after_r1[1].1, "5")
                .await?
            && inventory
                .same_quantity(db, &manager, 1, &pos_after_r1[2].1, "35")
                .await?,
    )?;
    let ev_r1 = cost_events_since(db, 1, cursor).await?;
    println!("Receipt #1 cost events ({}): {:?}", ev_r1.len(), ev_r1);
    check(
        "receipt #1 produced 2 transfer cost_posted legs (-350/+350)",
        ev_r1.len() == 2
            && ev_r1[0].3["analytical_dimensions"]["location_code"] == "WH-TRANSIT"
            && dec(ev_r1[0].3["amount"].as_str().unwrap()) == dec("-350")
            && ev_r1[1].3["analytical_dimensions"]["location_code"] == "WH-DEST"
            && dec(ev_r1[1].3["amount"].as_str().unwrap()) == dec("350"),
    )?;
    cursor = ev_r1.last().unwrap().0;

    // Step 3: Second ship #2 (20 KG of MAT-LOT LOT-01).
    let key_ship2 = "shipment:102:line:1";
    publish_event(
        boundary,
        db,
        events,
        &manager,
        "supply_chain/warehouse.shipment_shipped",
        "transfer_order:1001",
        key_ship2,
        &ship_payload(
            1001,
            1001,
            102,
            2,
            1021,
            1,
            "WH-MAIN",
            "WH-TRANSIT",
            "WH-DEST",
            "MAT-LOT",
            "KG",
            Some("LOT-01"),
            "20",
        ),
    )
    .await?;
    let s2 = wait_settled(db, inventory, &manager, key_ship2).await?;
    check(
        "second ship #2 posted",
        s2.status == WarehouseTransferStatus::Posted,
    )?;
    let pos_after_s2 = print_positions(
        db,
        inventory,
        &manager,
        "After ship #2",
        mat_lot.item_id,
        &locs,
    )
    .await?;
    check(
        "after ship #2 positions (40/25/35)",
        inventory
            .same_quantity(db, &manager, 1, &pos_after_s2[0].1, "40")
            .await?
            && inventory
                .same_quantity(db, &manager, 1, &pos_after_s2[1].1, "25")
                .await?
            && inventory
                .same_quantity(db, &manager, 1, &pos_after_s2[2].1, "35")
                .await?,
    )?;
    let ev_s2 = cost_events_since(db, 1, cursor).await?;
    println!("Ship #2 cost events ({}): {:?}", ev_s2.len(), ev_s2);
    check(
        "ship #2 produced 2 transfer cost_posted legs (-200/+200)",
        ev_s2.len() == 2
            && dec(ev_s2[0].3["amount"].as_str().unwrap()) == dec("-200")
            && dec(ev_s2[1].3["amount"].as_str().unwrap()) == dec("200"),
    )?;
    cursor = ev_s2.last().unwrap().0;

    // Step 4: Close with variance (25 KG left in transit across shipment lines 1011 (5) and 1021 (20)) with reason.
    let key_close1 = "close:1001:part:1";
    let key_close2 = "close:1001:part:2";
    publish_event(
        boundary,
        db,
        events,
        &manager,
        "supply_chain/warehouse.order_closed",
        "transfer_order:1001",
        key_close1,
        &close_payload(
            1001,
            1001,
            1,
            2,
            "Damaged in transit",
            "WH-MAIN",
            "WH-TRANSIT",
            "WH-DEST",
            Some(json!({
                "shipment_id": 101,
                "shipment_number": 1,
                "shipment_line_id": 1011,
                "transfer_order_line_id": 100101,
                "order_line_number": 1,
                "item_ref": "MAT-LOT",
                "description": "Transfer item MAT-LOT",
                "unit": "KG",
                "lot_code": "LOT-01",
                "variance_quantity": "5",
            })),
        ),
    )
    .await?;
    publish_event(
        boundary,
        db,
        events,
        &manager,
        "supply_chain/warehouse.order_closed",
        "transfer_order:1001",
        key_close2,
        &close_payload(
            1001,
            1001,
            2,
            2,
            "Damaged in transit",
            "WH-MAIN",
            "WH-TRANSIT",
            "WH-DEST",
            Some(json!({
                "shipment_id": 102,
                "shipment_number": 2,
                "shipment_line_id": 1021,
                "transfer_order_line_id": 100101,
                "order_line_number": 1,
                "item_ref": "MAT-LOT",
                "description": "Transfer item MAT-LOT",
                "unit": "KG",
                "lot_code": "LOT-01",
                "variance_quantity": "20",
            })),
        ),
    )
    .await?;
    let c1 = wait_settled(db, inventory, &manager, key_close1).await?;
    let c2 = wait_settled(db, inventory, &manager, key_close2).await?;
    check(
        "close variances posted",
        c1.status == WarehouseTransferStatus::Posted
            && c2.status == WarehouseTransferStatus::Posted,
    )?;
    let pos_after_close = print_positions(
        db,
        inventory,
        &manager,
        "After close",
        mat_lot.item_id,
        &locs,
    )
    .await?;
    check(
        "after close positions (40/0/35) and zero in transit",
        inventory
            .same_quantity(db, &manager, 1, &pos_after_close[0].1, "40")
            .await?
            && inventory
                .same_quantity(db, &manager, 1, &pos_after_close[1].1, "0")
                .await?
            && inventory
                .same_quantity(db, &manager, 1, &pos_after_close[2].1, "35")
                .await?,
    )?;
    let lot_positions = inventory
        .get_identity_positions(db, &manager, 1, lot_01_id)
        .await?;
    check(
        "lot LOT-01 only sits at WH-MAIN (40) and WH-DEST (35)",
        lot_positions.len() == 2 && lot_positions.iter().all(|p| p.location.id != loc_transit),
    )?;
    let ev_close = cost_events_since(db, 1, cursor).await?;
    println!(
        "Close variance cost events ({}): {:?}",
        ev_close.len(),
        ev_close
    );
    check(
        "close emitted cost_reversed variance events with reason",
        ev_close.len() == 2
            && ev_close.iter().all(|(_, name, _, p)| {
                name == COST_REVERSED_EVENT
                    && p["movement_kind"] == "count_adjustment"
                    && p["counterpart_role"] == "variance"
                    && p["lot_code"] == "LOT-01"
                    && p["reversal_reason"] == "Damaged in transit"
                    && p["source_reference"]["reason"] == "Damaged in transit"
                    && p["analytical_dimensions"]["location_code"] == "WH-TRANSIT"
            })
            && dec(ev_close[0].3["amount"].as_str().unwrap()) == dec("-50")
            && dec(ev_close[1].3["amount"].as_str().unwrap()) == dec("-200"),
    )?;
    let val_lot = inventory
        .get_material_valuation(db, &manager, 1, mat_lot.item_id, None)
        .await?;
    check(
        "WACD valuation preserved after transit variance (75 KG @ 10 = 750)",
        dec(&val_lot.summary.on_hand_quantity) == dec("75")
            && dec(&val_lot.summary.total_value) == dec("750"),
    )?;
    cursor = ev_close.last().unwrap().0;

    // Step 5: Unit conversion + zero-variance close (MAT-BULK: 2 BOX = 20 KG).
    let key_bulk_ship = "shipment:201:line:1";
    let key_bulk_rcpt = "receipt:301:line:1";
    let key_bulk_close = "close:1002:part:1";
    publish_event(
        boundary,
        db,
        events,
        &manager,
        "supply_chain/warehouse.shipment_shipped",
        "transfer_order:1002",
        key_bulk_ship,
        &ship_payload(
            1002,
            1002,
            201,
            1,
            2011,
            1,
            "WH-MAIN",
            "WH-TRANSIT",
            "WH-DEST",
            "MAT-BULK",
            "BOX",
            None,
            "2",
        ),
    )
    .await?;
    let bs = wait_settled(db, inventory, &manager, key_bulk_ship).await?;
    check(
        "bulk BOX conversion ship posted",
        bs.status == WarehouseTransferStatus::Posted,
    )?;
    publish_event(
        boundary,
        db,
        events,
        &manager,
        "supply_chain/warehouse.receipt_received",
        "transfer_order:1002",
        key_bulk_rcpt,
        &receipt_payload(
            1002,
            1002,
            301,
            1,
            3011,
            201,
            1,
            2011,
            1,
            "WH-MAIN",
            "WH-TRANSIT",
            "WH-DEST",
            "MAT-BULK",
            "BOX",
            None,
            "2",
        ),
    )
    .await?;
    let br = wait_settled(db, inventory, &manager, key_bulk_rcpt).await?;
    check(
        "bulk BOX conversion receipt posted",
        br.status == WarehouseTransferStatus::Posted,
    )?;
    publish_event(
        boundary,
        db,
        events,
        &manager,
        "supply_chain/warehouse.order_closed",
        "transfer_order:1002",
        key_bulk_close,
        &close_payload(
            1002,
            1002,
            1,
            1,
            "Short closed after full receipt",
            "WH-MAIN",
            "WH-TRANSIT",
            "WH-DEST",
            None,
        ),
    )
    .await?;
    let bc = wait_settled(db, inventory, &manager, key_bulk_close).await?;
    check(
        "zero-variance close acknowledged without posting",
        bc.status == WarehouseTransferStatus::Acknowledged && bc.transaction_id.is_none(),
    )?;
    let pos_bulk = print_positions(
        db,
        inventory,
        &manager,
        "After bulk transfer",
        mat_bulk.item_id,
        &locs,
    )
    .await?;
    check(
        "bulk stock moved 2 BOX = 20 KG (30/0/20)",
        inventory
            .same_quantity(db, &manager, 1, &pos_bulk[0].1, "30")
            .await?
            && inventory
                .same_quantity(db, &manager, 1, &pos_bulk[1].1, "0")
                .await?
            && inventory
                .same_quantity(db, &manager, 1, &pos_bulk[2].1, "20")
                .await?,
    )?;

    // Idempotency: re-publishing exact same key is Recorded::Existing and leaves stock unchanged.
    check(
        "duplicate event key ignored",
        matches!(
            publish_event(
                boundary,
                db,
                events,
                &manager,
                "supply_chain/warehouse.shipment_shipped",
                "transfer_order:1002",
                key_bulk_ship,
                &ship_payload(
                    1002,
                    1002,
                    201,
                    1,
                    2011,
                    1,
                    "WH-MAIN",
                    "WH-TRANSIT",
                    "WH-DEST",
                    "MAT-BULK",
                    "BOX",
                    None,
                    "2",
                ),
            )
            .await?,
            Recorded::Existing(_)
        ),
    )?;
    let pos_bulk_dup = inventory
        .get_stock_position(db, &manager, 1, mat_bulk.item_id, loc_main)
        .await?;
    check(
        "duplicate leaves WH-MAIN bulk at 30",
        inventory
            .same_quantity(db, &manager, 1, &pos_bulk_dup.quantity, "30")
            .await?,
    )?;
    let _ = cursor;

    // Step 6: Held events & retries (unknown location, unknown lot, insufficient stock).
    // 6a. Unknown location -> held in exception -> create location -> retry via AI plan.
    let key_bad_loc = "shipment:301:line:1";
    publish_event(
        boundary,
        db,
        events,
        &manager,
        "supply_chain/warehouse.shipment_shipped",
        "transfer_order:1003",
        key_bad_loc,
        &ship_payload(
            1003,
            1003,
            301,
            1,
            3011,
            1,
            "WH-MAIN",
            "WH-NEW-TRANSIT",
            "WH-DEST",
            "MAT-BULK",
            "KG",
            None,
            "5",
        ),
    )
    .await?;
    let held_loc = wait_settled(db, inventory, &manager, key_bad_loc).await?;
    check(
        "unknown in-transit location lands in exception",
        held_loc.status == WarehouseTransferStatus::Exception
            && held_loc.exception_code.as_deref() == Some("location_unresolved"),
    )?;
    inventory
        .create_location(
            db,
            &manager,
            1,
            &NewLocation {
                code: "WH-NEW-TRANSIT".into(),
                name: "New Transit Hub".into(),
                cost_center: None,
            },
        )
        .await?;
    let retried_loc = review_and_commit(
        plans,
        db,
        &manager_actor,
        "factory.inventory.warehouse_transfer.retry",
        json!({
            "company_id": 1,
            "warehouse_transfer_id": held_loc.id,
        }),
    )
    .await?;
    check(
        "AI retry posts transfer after location created",
        retried_loc["record"]["status"] == "posted",
    )?;

    // 6b. Unknown lot -> held in exception -> resolve with existing lot_code via AI plan.
    let key_bad_lot = "shipment:302:line:1";
    publish_event(
        boundary,
        db,
        events,
        &manager,
        "supply_chain/warehouse.shipment_shipped",
        "transfer_order:1004",
        key_bad_lot,
        &ship_payload(
            1004,
            1004,
            302,
            1,
            3021,
            1,
            "WH-MAIN",
            "WH-TRANSIT",
            "WH-DEST",
            "MAT-LOT",
            "KG",
            Some("LOT-MISSING"),
            "4",
        ),
    )
    .await?;
    let held_lot = wait_settled(db, inventory, &manager, key_bad_lot).await?;
    check(
        "unknown lot lands in lot_unresolved exception",
        held_lot.status == WarehouseTransferStatus::Exception
            && held_lot.exception_code.as_deref() == Some("lot_unresolved"),
    )?;
    let retried_lot = review_and_commit(
        plans,
        db,
        &manager_actor,
        "factory.inventory.warehouse_transfer.retry",
        json!({
            "company_id": 1,
            "warehouse_transfer_id": held_lot.id,
            "lot_code": "LOT-01",
        }),
    )
    .await?;
    check(
        "AI retry with lot_code override posts transfer",
        retried_lot["record"]["status"] == "posted"
            && retried_lot["record"]["resolved_lot_code"] == "LOT-01",
    )?;

    // 6c. Insufficient stock -> held without going negative -> receive stock -> retry.
    let key_short = "shipment:303:line:1";
    publish_event(
        boundary,
        db,
        events,
        &manager,
        "supply_chain/warehouse.shipment_shipped",
        "transfer_order:1005",
        key_short,
        &ship_payload(
            1005,
            1005,
            303,
            1,
            3031,
            1,
            "WH-MAIN",
            "WH-TRANSIT",
            "WH-DEST",
            "MAT-BULK",
            "KG",
            None,
            "100",
        ),
    )
    .await?;
    let held_short = wait_settled(db, inventory, &manager, key_short).await?;
    check(
        "insufficient stock lands in exception without negative balance",
        held_short.status == WarehouseTransferStatus::Exception
            && held_short.exception_code.as_deref() == Some("insufficient_stock"),
    )?;
    let main_bulk_still = inventory
        .get_stock_position(db, &manager, 1, mat_bulk.item_id, loc_main)
        .await?;
    check(
        "WH-MAIN bulk stayed positive (25 KG)",
        inventory
            .same_quantity(db, &manager, 1, &main_bulk_still.quantity, "25")
            .await?,
    )?;
    inventory
        .record_receipt(
            db,
            &manager,
            1,
            &PostingRequest {
                request_id: "wt-replenish-bulk".into(),
                evidence: "Replenish bulk stock".into(),
                lines: vec![StockLine {
                    item_id: mat_bulk.item_id,
                    location_id: Some(loc_main),
                    quantity: dec("100"),
                    observation: Observation::Measured,
                    unit_cost: Some(dec("20.00")),
                    ..StockLine::default()
                }],
                ..PostingRequest::default()
            },
        )
        .await?;
    let retried_short = review_and_commit(
        plans,
        db,
        &manager_actor,
        "factory.inventory.warehouse_transfer.retry",
        json!({
            "company_id": 1,
            "warehouse_transfer_id": held_short.id,
        }),
    )
    .await?;
    check(
        "insufficient stock exception posts on retry after stock receipt",
        retried_short["record"]["status"] == "posted",
    )?;

    // 6d. Dismiss an exception via AI plan (acknowledge) + leave one open exception for browser inspection.
    let key_ack = "shipment:304:line:1";
    publish_event(
        boundary,
        db,
        events,
        &manager,
        "supply_chain/warehouse.shipment_shipped",
        "transfer_order:1006",
        key_ack,
        &ship_payload(
            1006,
            1006,
            304,
            1,
            3041,
            1,
            "WH-MAIN",
            "WH-TRANSIT",
            "WH-DEST",
            "UNKNOWN-SKU",
            "KG",
            None,
            "3",
        ),
    )
    .await?;
    let held_ack = wait_settled(db, inventory, &manager, key_ack).await?;
    let acked = review_and_commit(
        plans,
        db,
        &manager_actor,
        "factory.inventory.warehouse_transfer.acknowledge",
        json!({
            "company_id": 1,
            "warehouse_transfer_id": held_ack.id,
            "reason": "Handled manually in legacy ledger",
        }),
    )
    .await?;
    check(
        "AI acknowledge dismisses exception",
        acked["record"]["status"] == "acknowledged",
    )?;

    // 6e. Held close when shipment is absent -> becomes retryable once shipment is applied.
    let transit_before_held_close = inventory
        .get_stock_position(db, &manager, 1, mat_bulk.item_id, loc_transit)
        .await?;
    let key_held_close = "close:1008:part:1";
    publish_event(
        boundary,
        db,
        events,
        &manager,
        "supply_chain/warehouse.order_closed",
        "transfer_order:1008",
        key_held_close,
        &close_payload(
            1008,
            1008,
            1,
            1,
            "Lost before arrival",
            "WH-MAIN",
            "WH-TRANSIT",
            "WH-DEST",
            Some(json!({
                "shipment_id": 306,
                "shipment_number": 1,
                "shipment_line_id": 3061,
                "transfer_order_line_id": 100801,
                "order_line_number": 1,
                "item_ref": "MAT-BULK",
                "description": "Transfer item MAT-BULK",
                "unit": "KG",
                "lot_code": null,
                "variance_quantity": "5",
            })),
        ),
    )
    .await?;
    let held_close = wait_settled(db, inventory, &manager, key_held_close).await?;
    check(
        "close without shipment lands in original_shipment_missing exception",
        held_close.status == WarehouseTransferStatus::Exception
            && held_close.exception_code.as_deref() == Some("original_shipment_missing"),
    )?;
    let transit_during_held_close = inventory
        .get_stock_position(db, &manager, 1, mat_bulk.item_id, loc_transit)
        .await?;
    check(
        "held close does not consume unrelated in-transit stock",
        inventory
            .same_quantity(
                db,
                &manager,
                1,
                &transit_during_held_close.quantity,
                &transit_before_held_close.quantity,
            )
            .await?,
    )?;
    let cursor_held_close = cost_events_since(db, 1, 0)
        .await?
        .last()
        .map(|e| e.0)
        .unwrap_or(0);
    let key_late_ship = "shipment:306:line:1";
    publish_event(
        boundary,
        db,
        events,
        &manager,
        "supply_chain/warehouse.shipment_shipped",
        "transfer_order:1008",
        key_late_ship,
        &ship_payload(
            1008,
            1008,
            306,
            1,
            3061,
            1,
            "WH-MAIN",
            "WH-TRANSIT",
            "WH-DEST",
            "MAT-BULK",
            "KG",
            None,
            "5",
        ),
    )
    .await?;
    let late_ship = wait_settled(db, inventory, &manager, key_late_ship).await?;
    check(
        "late shipment posts into transit",
        late_ship.status == WarehouseTransferStatus::Posted,
    )?;
    let typed_cost_refused = inventory
        .record_correction(
            db,
            &transfer_operator.scope,
            1,
            &PostingRequest {
                request_id: "wt-operator-typed-cost".into(),
                evidence: "Typed cost without valuation.manage".into(),
                reason: Some("Count variance".into()),
                corrects_transaction_id: late_ship.transaction_id,
                lines: vec![StockLine {
                    item_id: mat_bulk.item_id,
                    location_id: Some(loc_transit),
                    quantity: dec("-1"),
                    observation: Observation::Counted,
                    unit_cost: Some(dec("15.00")),
                    ..StockLine::default()
                }],
                ..PostingRequest::default()
            },
        )
        .await;
    check(
        "transfer operator without valuation.manage cannot type a correction cost",
        matches!(
            typed_cost_refused,
            Err(bilibi_factory_inventory::Error::Access(
                bilibi_database::Error::Forbidden
            ))
        ),
    )?;
    let retried_close = review_and_commit(
        plans,
        db,
        &transfer_operator,
        "factory.inventory.warehouse_transfer.retry",
        json!({
            "company_id": 1,
            "warehouse_transfer_id": held_close.id,
        }),
    )
    .await?;
    check(
        "held close posts on retry without valuation.manage after shipment arrives",
        retried_close["record"]["status"] == "posted",
    )?;
    let ev_retried_close = cost_events_since(db, 1, cursor_held_close).await?;
    check(
        "retried close emits cost_reversed variance event",
        ev_retried_close.iter().any(|(_, name, _, p)| {
            name == COST_REVERSED_EVENT
                && p["movement_kind"] == "count_adjustment"
                && p["counterpart_role"] == "variance"
                && p["reversal_reason"] == "Lost before arrival"
        }),
    )?;

    // 6f. Close referencing a manually acknowledged shipment uses consumption fallback.
    let cursor_ack_close = ev_retried_close
        .last()
        .map(|e| e.0)
        .unwrap_or(cursor_held_close);
    let key_ack_close = "close:1006:part:1";
    publish_event(
        boundary,
        db,
        events,
        &manager,
        "supply_chain/warehouse.order_closed",
        "transfer_order:1006",
        key_ack_close,
        &close_payload(
            1006,
            1006,
            1,
            1,
            "Write off acknowledged shipment variance",
            "WH-MAIN",
            "WH-TRANSIT",
            "WH-DEST",
            Some(json!({
                "shipment_id": 304,
                "shipment_number": 1,
                "shipment_line_id": 3041,
                "transfer_order_line_id": 100601,
                "order_line_number": 1,
                "item_ref": "MAT-BULK",
                "description": "Transfer item MAT-BULK",
                "unit": "KG",
                "lot_code": null,
                "variance_quantity": "2",
            })),
        ),
    )
    .await?;
    let ack_close = wait_settled(db, inventory, &manager, key_ack_close).await?;
    check(
        "close for manually acknowledged shipment posts consumption fallback",
        ack_close.status == WarehouseTransferStatus::Posted,
    )?;
    let ev_ack_close = cost_events_since(db, 1, cursor_ack_close).await?;
    check(
        "acknowledged-shipment close emits variance cost_posted event",
        ev_ack_close.len() == 1
            && ev_ack_close[0].1 == COST_POSTED_EVENT
            && ev_ack_close[0].3["counterpart_role"] == "variance",
    )?;

    // 6g. High-precision decimal quantity (> 4 fractional digits) is preserved without rounding.
    let key_precision = "shipment:307:line:1";
    publish_event(
        boundary,
        db,
        events,
        &manager,
        "supply_chain/warehouse.shipment_shipped",
        "transfer_order:1009",
        key_precision,
        &ship_payload(
            1009,
            1009,
            307,
            1,
            3071,
            1,
            "WH-MAIN",
            "WH-TRANSIT",
            "WH-DEST",
            "MAT-BULK",
            "KG",
            None,
            "1.12345",
        ),
    )
    .await?;
    let prec_ship = wait_settled(db, inventory, &manager, key_precision).await?;
    let transit_after_prec = inventory
        .get_stock_position(db, &manager, 1, mat_bulk.item_id, loc_transit)
        .await?;
    check(
        "5-decimal transfer quantity preserved without rounding",
        prec_ship.status == WarehouseTransferStatus::Posted
            && inventory
                .same_quantity(db, &manager, 1, &transit_after_prec.quantity, "99.12345")
                .await?,
    )?;

    // 6h. A conversion redefined while goods are in transit: the receipt and the
    // close move what the shipment moved (3 BOX shipped at 10 KG, then 1 BOX = 12 KG).
    let mat_pack = inventory
        .create_material(
            db,
            &manager,
            1,
            &NewItem {
                sku: "MAT-PACK".into(),
                title: "Packed Polymer".into(),
                status: Some("active".into()),
                currency_code: Some("MYR".into()),
                ..NewItem::default()
            },
            kg,
            &MaterialTyping {
                inventory_role: Some(InventoryRole::FinishedGoods),
                ..MaterialTyping::default()
            },
        )
        .await?;
    inventory
        .define_conversion(db, &manager, 1, mat_pack.item_id, box_unit, dec("10"))
        .await?;
    inventory
        .record_receipt(
            db,
            &manager,
            1,
            &PostingRequest {
                request_id: "wt-init-pack".into(),
                evidence: "Initial receipt PACK".into(),
                effective_at: Some(ts("2026-12-06T07:00:00Z")),
                lines: vec![StockLine {
                    item_id: mat_pack.item_id,
                    location_id: Some(loc_main),
                    quantity: dec("100"),
                    observation: Observation::Measured,
                    unit_cost: Some(dec("5.00")),
                    ..StockLine::default()
                }],
                ..PostingRequest::default()
            },
        )
        .await?;
    let key_pack_ship = "shipment:401:line:1";
    let key_pack_rcpt = "receipt:501:line:1";
    let key_pack_close = "close:1010:part:1";
    publish_event(
        boundary,
        db,
        events,
        &manager,
        "supply_chain/warehouse.shipment_shipped",
        "transfer_order:1010",
        key_pack_ship,
        &ship_payload(
            1010,
            1010,
            401,
            1,
            4011,
            1,
            "WH-MAIN",
            "WH-TRANSIT",
            "WH-DEST",
            "MAT-PACK",
            "BOX",
            None,
            "3",
        ),
    )
    .await?;
    let pack_ship = wait_settled(db, inventory, &manager, key_pack_ship).await?;
    inventory
        .define_conversion(db, &manager, 1, mat_pack.item_id, box_unit, dec("12"))
        .await?;
    publish_event(
        boundary,
        db,
        events,
        &manager,
        "supply_chain/warehouse.receipt_received",
        "transfer_order:1010",
        key_pack_rcpt,
        &receipt_payload(
            1010,
            1010,
            501,
            1,
            5011,
            401,
            1,
            4011,
            1,
            "WH-MAIN",
            "WH-TRANSIT",
            "WH-DEST",
            "MAT-PACK",
            "BOX",
            None,
            "2",
        ),
    )
    .await?;
    let pack_rcpt = wait_settled(db, inventory, &manager, key_pack_rcpt).await?;
    publish_event(
        boundary,
        db,
        events,
        &manager,
        "supply_chain/warehouse.order_closed",
        "transfer_order:1010",
        key_pack_close,
        &close_payload(
            1010,
            1010,
            1,
            1,
            "Lost in transit",
            "WH-MAIN",
            "WH-TRANSIT",
            "WH-DEST",
            Some(json!({
                "shipment_id": 401,
                "shipment_number": 1,
                "shipment_line_id": 4011,
                "transfer_order_line_id": 101001,
                "order_line_number": 1,
                "item_ref": "MAT-PACK",
                "description": "Transfer item MAT-PACK",
                "unit": "BOX",
                "lot_code": null,
                "variance_quantity": "1",
            })),
        ),
    )
    .await?;
    let pack_close = wait_settled(db, inventory, &manager, key_pack_close).await?;
    let pos_pack = print_positions(
        db,
        inventory,
        &manager,
        "After conversion redefined in transit",
        mat_pack.item_id,
        &locs,
    )
    .await?;
    check(
        "receipt and close convert as the shipment did (70/0/20)",
        pack_ship.status == WarehouseTransferStatus::Posted
            && pack_rcpt.status == WarehouseTransferStatus::Posted
            && pack_close.status == WarehouseTransferStatus::Posted
            && inventory
                .same_quantity(db, &manager, 1, &pos_pack[0].1, "70")
                .await?
            && inventory
                .same_quantity(db, &manager, 1, &pos_pack[1].1, "0")
                .await?
            && inventory
                .same_quantity(db, &manager, 1, &pos_pack[2].1, "20")
                .await?,
    )?;

    let key_ui = "shipment:305:line:1";
    publish_event(
        boundary,
        db,
        events,
        &manager,
        "supply_chain/warehouse.shipment_shipped",
        "transfer_order:1007",
        key_ui,
        &ship_payload(
            1007,
            1007,
            305,
            1,
            3051,
            1,
            "WH-MAIN",
            "WH-TRANSIT",
            "WH-DEST",
            "MAT-BULK",
            "KG",
            Some("MISSING-LOT-UI"),
            "2",
        ),
    )
    .await?;
    let held_ui = wait_settled(db, inventory, &manager, key_ui).await?;
    check(
        "open exception ready for browser UI",
        held_ui.status == WarehouseTransferStatus::Exception,
    )?;

    // SQL immutability check on settled row.
    {
        let client = db.get().await?;
        let update_res = client
            .execute(
                "UPDATE factory_inventory_warehouse_transfers SET status='pending' WHERE id=$1",
                &[&s1.id],
            )
            .await;
        check(
            "settled warehouse transfer update refused by SQL trigger",
            update_res.is_err(),
        )?;
        let delete_res = client
            .execute(
                "DELETE FROM factory_inventory_warehouse_transfers WHERE id=$1",
                &[&s1.id],
            )
            .await;
        check(
            "warehouse transfer delete refused by SQL trigger",
            delete_res.is_err(),
        )?;
    }
    db.release();

    // Page rendering check.
    let pages = app
        .services
        .get::<PageService<Scope, bilibi_database::Error>>("factory/inventory.pages")?;
    let mut query = HashMap::new();
    query.insert("tab".into(), "transfer_exceptions".into());
    let stock_html = open_page(db, &pages, &manager, "stock", &query).await?;
    check(
        "stock transfer exceptions tab renders open exception",
        stock_html.contains("transfer-exceptions-table") && stock_html.contains("MISSING-LOT-UI"),
    )?;

    stop_jobs(shutdown, running).await?;

    if let Ok(bind_addr) = std::env::var("BIND_ADDR") {
        println!("serving walkthrough app at {origin} (bound to {bind_addr})");
        let listener = tokio::net::TcpListener::bind(&bind_addr).await?;
        axum::serve(listener, bilibi_web::staff_router(app.clone())).await?;
    }

    println!("warehouse transfers: ok");
    Ok(())
}

async fn grants_setup(
    app: &bilibi_web::App,
    db: &mut bilibi_database::Db,
    admin: &Scope,
) -> Result<(), Error> {
    let grants = app.services.get::<Grants>("base/authz.grants")?;
    grants
        .set_system(
            db,
            admin,
            "domain-events",
            bilibi_events::DELIVER,
            Some(true),
        )
        .await?;
    grants
        .set_system(
            db,
            admin,
            "factory-inventory",
            "factory.inventory.configuration.manage",
            Some(true),
        )
        .await?;
    Ok(())
}
