//! Delivery deductions for manufactured and bought-in goods.
//! On a fresh disposable database, publish delivery events (v2) and run the
//! subscriber and its worker without mounting Commerce.
use bilibi_authz::{
    grants::Grants, CapabilityDefinition, RoleDefinition, VocabularyContribution, VOCABULARY,
};
use bilibi_database_pool::Pool;
use bilibi_events::Recorded;
use bilibi_factory_inventory::{
    Decimal, IdentityKind, Inventory, MaterialTyping, NewIdentity, NewItem, NewLocation, NewUnit,
    PostingRequest, StockLine, DELIVERY_SUBSCRIBER, DELIVERY_WORKER,
};
use bilibi_factory_product_definition::{NewDefinition, ProductDefinition};
use bilibi_tenancy::Scope;
use bilibi_ui::page::{LiveInput, LiveRequest, PageRequest, PageService};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::str::FromStr;
use std::time::Duration;

bilibi_walkthrough_fixture::inventory::submit! {
    bilibi_walkthrough_fixture::registry::Module {
        id: "commerce/sales",
        layer: bilibi_walkthrough_fixture::registry::Layer::Domains,
        dependencies: &["base/events"],
        migrations: &[],
        services: &[],
    }
}
bilibi_walkthrough_fixture::inventory::submit! {
    bilibi_walkthrough_fixture::registry::Contribution::new(
        bilibi_events::EVENTS,
        "commerce/sales.delivery_delivered",
        bilibi_walkthrough_fixture::registry::Provenance {
            module: "commerce/sales",
            source: file!(),
            line: line!(),
        },
        &bilibi_events::EventType { version: 2 },
    )
}

#[path = "core_products.rs"]
mod core_products;
mod retail_delivery;

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();
bilibi_walkthrough_fixture::inventory::submit! { bilibi_walkthrough_fixture::registry::Contribution::new(VOCABULARY,"factory.delivery.roles",bilibi_walkthrough_fixture::registry::Provenance {module:"base/authz",source:file!(),line:line!()}, &VocabularyContribution {
    domains:&[],verbs:&[],capabilities:&[] as &[CapabilityDefinition],system_principals:&[],
    roles:&[RoleDefinition {code:"manager",name:"manager",description:"Walkthrough fixture role",grant_all:false,capabilities:&[
        "factory.inventory.configuration.view","factory.inventory.configuration.manage",
        "factory.inventory.catalog.manage",
        "factory.inventory.stock.post",
        "factory.inventory.valuation.view",
        "commerce.inventory.item.create","commerce.inventory.item.view","products.view",
        "factory.product-definition.configuration.view","factory.product-definition.configuration.manage",
    ]}],
}) }

type Error = Box<dyn std::error::Error>;

fn check(label: &str, correct: bool) -> Result<(), Error> {
    if !correct {
        return Err(format!("{label}: unexpected result").into());
    }
    println!("{label}: verified");
    Ok(())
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

fn line(item: i64, location: i64, quantity: i64, cost: i64) -> StockLine {
    StockLine {
        item_id: item,
        location_id: Some(location),
        quantity: Decimal::from(quantity),
        unit_cost: Some(Decimal::from(cost)),
        observation: bilibi_factory_inventory::Observation::Declared,
        ..StockLine::default()
    }
}

fn delivered(
    delivery: i64,
    number: &str,
    line_number: i64,
    product: Option<i64>,
    quantity: &str,
    unit: &str,
) -> Value {
    json!({
        "company_id": 1,
        "delivery_id": delivery,
        "delivery_number": number,
        "revision": 1,
        "status": "delivered",
        "order_id": 70,
        "order_number": "SO-70",
        "order_revision": 1,
        "part_index": 1,
        "part_count": 1,
        "lines": [{
            "line_number": line_number,
            "order_line_number": line_number,
            "product_id": product,
            "product_code": "FG-1",
            "description": "Finished good",
            "unit": unit,
            "ordered_quantity": quantity,
            "quantity": quantity
        }]
    })
}

async fn publish(
    boundary: &bilibi_database::MutationBoundary,
    db: &mut bilibi_database::Db,
    events: &bilibi_events::Events,
    scope: &Scope,
    subject: &str,
    key: &str,
    payload: &Value,
) -> Result<Recorded, Error> {
    let client = db.get_mut().await?;
    let mut tx = boundary
        .begin(
            client,
            scope.mutation_context("commerce.sales.record_delivery_delivered"),
        )
        .await?;
    match events
        .record(
            &mut tx,
            bilibi_events::NewEvent {
                name: "commerce/sales.delivery_delivered",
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

async fn delivery_row(
    db: &mut bilibi_database::Db,
    key: &str,
) -> Result<Option<(Option<String>, bool)>, Error> {
    let found = {
        let client = db.get().await?;
        client
            .query_opt(
                "SELECT d.last_error, d.delivered_at IS NOT NULL FROM base_events_deliveries d JOIN base_events e ON e.id=d.event_id WHERE e.event_key=$1 AND d.subscriber=$2",
                &[&key, &DELIVERY_SUBSCRIBER],
            )
            .await?
            .map(|row| (row.get(0), row.get(1)))
    };
    db.release();
    Ok(found)
}

async fn posted_transaction(db: &mut bilibi_database::Db, key: &str) -> Result<Option<i64>, Error> {
    let id = {
        let client = db.get().await?;
        client
            .query_opt(
                "SELECT transaction_id FROM factory_inventory_delivery_deductions WHERE event_key=$1",
                &[&key],
            )
            .await?
            .and_then(|row| row.get(0))
    };
    db.release();
    Ok(id)
}

async fn deduction_error(
    db: &mut bilibi_database::Db,
    key: &str,
) -> Result<Option<(Option<String>, Option<i64>)>, Error> {
    let found = {
        let client = db.get().await?;
        client
            .query_opt(
                "SELECT last_error, transaction_id FROM factory_inventory_delivery_deductions WHERE event_key=$1",
                &[&key],
            )
            .await?
            .map(|row| (row.get(0), row.get(1)))
    };
    db.release();
    Ok(found)
}

async fn wait_error(db: &mut bilibi_database::Db, key: &str, expected: &str) -> Result<(), Error> {
    for _ in 0..80 {
        if let Some((Some(code), None)) = deduction_error(db, key).await? {
            if code == expected {
                return Ok(());
            }
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    Err(format!("delivery {key} did not record {expected}").into())
}

async fn wait_job_cancelled(db: &mut bilibi_database::Db, deduction_id: i64) -> Result<(), Error> {
    for _ in 0..80 {
        let state: Option<String> = {
            let client = db.get().await?;
            client
                .query_opt(
                    "SELECT state FROM base_queue_jobs WHERE worker_id=$1 AND (args->>'deduction_id')::bigint=$2 ORDER BY id DESC LIMIT 1",
                    &[&DELIVERY_WORKER, &deduction_id],
                )
                .await?
                .map(|row| row.get(0))
        };
        db.release();
        if state.as_deref() == Some("cancelled") {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    Err(format!("delivery deduction {deduction_id} job was not cancelled").into())
}

async fn wait_ack(db: &mut bilibi_database::Db, key: &str) -> Result<(), Error> {
    for _ in 0..80 {
        let Some((error, delivered)) = delivery_row(db, key).await? else {
            tokio::time::sleep(Duration::from_millis(250)).await;
            continue;
        };
        if delivered && error.is_none() {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    Err(format!("delivery {key} was not acknowledged").into())
}

async fn wait_posted(db: &mut bilibi_database::Db, key: &str) -> Result<i64, Error> {
    for _ in 0..80 {
        if let Some(id) = posted_transaction(db, key).await? {
            return Ok(id);
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    Err(format!("delivery {key} was not posted").into())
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
            framed: true,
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
    let app = bilibi_web::App::new(&pool, "http://localhost:35592")?;
    app.step_up.set_enforced(false);
    app.services
        .get::<Grants>("base/authz.grants")?
        .reconcile(db)
        .await?;
    let inventory = app
        .services
        .get::<Inventory>(bilibi_factory_inventory::SERVICE)?;
    let definitions = app
        .services
        .get::<ProductDefinition>(bilibi_factory_product_definition::SERVICE)?;
    let events = app
        .services
        .get::<bilibi_events::Events>(bilibi_events::SERVICE)?;
    let queue = app
        .services
        .get::<bilibi_queue::Queue>(bilibi_queue::SERVICE)?;
    let boundary = app
        .services
        .get::<bilibi_database::MutationBoundary>("base/database.mutations")?;
    check(
        "subscriber registered",
        events.subscribers().any(|key| key == DELIVERY_SUBSCRIBER),
    )?;
    queue.workers().get(DELIVERY_WORKER)?;
    println!("worker registered: verified");

    let manager = login(db, &app, "manager@example.test").await?;
    let admin = login(db, &app, "admin@example.test").await?;
    let unit_id = inventory
        .create_unit(
            db,
            &manager,
            1,
            &NewUnit {
                code: "each".into(),
                name: "Each".into(),
            },
        )
        .await?
        .id;
    let location = inventory
        .create_location(
            db,
            &manager,
            1,
            &NewLocation {
                code: "MAIN".into(),
                name: "Main store".into(),
                cost_center: None,
            },
        )
        .await?
        .id;
    let item = inventory
        .create_material(
            db,
            &manager,
            1,
            &NewItem {
                sku: "FG-1".into(),
                title: "Finished good".into(),
                status: Some("active".into()),
                currency_code: Some("MYR".into()),
                ..NewItem::default()
            },
            unit_id,
            &MaterialTyping::default(),
        )
        .await?
        .item_id;
    inventory
        .record_receipt(
            db,
            &manager,
            1,
            &PostingRequest {
                request_id: "fg-opening".into(),
                evidence: "opening stock".into(),
                effective_at: Some("2025-12-31T15:00:00Z".parse::<jiff::Timestamp>()?.into()),
                lines: vec![line(item, location, 10, 2)],
                ..PostingRequest::default()
            },
        )
        .await?;
    let product = {
        let client = db.get().await?;
        core_products::goods(&**client, manager.tenant(), "FG-1", "Finished good").await?
    };
    db.release();
    let defined = definitions
        .create_definition(
            db,
            &manager,
            1,
            &NewDefinition {
                product_id: product,
                item_id: item,
            },
        )
        .await?;
    check("definition yields the item", defined.item_id == item)?;
    let yields: i64 = {
        let client = db.get().await?;
        client
            .query_one(
                "SELECT count(*) FROM factory_inventory_finished_yields WHERE company_id=1 AND product_id=$1 AND item_id=$2",
                &[&product, &item],
            )
            .await?
            .get(0)
    };
    db.release();
    check("yield row recorded with the definition", yields == 1)?;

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
    let first = "delivery:1:revision:1:delivered:line:1";
    check(
        "delivery event recorded",
        matches!(
            publish(
                &boundary,
                db,
                &events,
                &manager,
                "delivery:1",
                first,
                &delivered(1, "DO-1", 1, Some(product), "4", "each"),
            )
            .await?,
            Recorded::New(_)
        ),
    )?;
    // Simulate an event queued just before midnight in Kuala Lumpur.
    db.get()
        .await?
        .execute(
            "UPDATE base_events SET recorded_at='2025-12-31 23:59:00+08' WHERE event_key=$1",
            &[&first],
        )
        .await?;
    db.release();
    let (shutdown, running) = spawn_jobs(&app, &pool);
    wait_error(db, first, "delivery_location").await?;
    stop_jobs(shutdown, running).await?;
    check(
        "missing location waits",
        posted_transaction(db, first).await?.is_none(),
    )?;
    inventory
        .configure_delivery_location(db, &manager, 1, Some("MAIN"))
        .await?;
    let (shutdown, running) = spawn_jobs(&app, &pool);
    let transaction = wait_posted(db, first).await?;
    let posted = inventory
        .get_transaction(db, &manager, 1, transaction)
        .await?;
    check("consumption", posted.kind == "consumption")?;
    let recorded_at: std::time::SystemTime = db
        .get()
        .await?
        .query_one(
            "SELECT recorded_at FROM base_events WHERE event_key=$1",
            &[&first],
        )
        .await?
        .get(0);
    db.release();
    check(
        "retry uses the delivery instant",
        posted.effective_at == recorded_at,
    )?;
    check(
        "request id is the event key",
        posted.request_id == "delivery:1:revision:1:delivered:line:1",
    )?;
    check(
        "shipment is the delivery number",
        posted.context.get("shipment").map(String::as_str) == Some("DO-1"),
    )?;
    check(
        "evidence names the delivery and the order",
        posted.evidence.contains("DO-1")
            && posted.evidence.contains("(1)")
            && posted.evidence.contains("SO-70"),
    )?;
    let cost = posted
        .entries
        .iter()
        .find(|entry| entry.role == "stock")
        .and_then(|entry| entry.extended_cost.as_deref())
        .unwrap_or("0");
    check(
        "issue carries weighted average cost",
        inventory.same_quantity(db, &manager, 1, cost, "-8").await?,
    )?;
    let on_hand = inventory
        .get_stock_position(db, &manager, 1, item, location)
        .await?;
    check(
        "stock fell by the delivered quantity",
        inventory
            .same_quantity(db, &manager, 1, &on_hand.quantity, "6")
            .await?,
    )?;
    check(
        "same event is the one already recorded",
        matches!(
            publish(
                &boundary,
                db,
                &events,
                &manager,
                "delivery:1",
                first,
                &delivered(1, "DO-1", 1, Some(product), "4", "each"),
            )
            .await?,
            Recorded::Existing(_)
        ),
    )?;
    check(
        "posting again keeps the same transaction",
        posted_transaction(db, first).await? == Some(posted.id),
    )?;
    let later = "delivery:1:revision:2:delivered:line:1";
    publish(
        &boundary,
        db,
        &events,
        &manager,
        "delivery:1",
        later,
        &delivered(1, "DO-1", 1, Some(product), "4", "each"),
    )
    .await?;
    wait_ack(db, later).await?;
    check(
        "a later event for the same line does not deduct again",
        posted_transaction(db, later).await?.is_none(),
    )?;
    let still = inventory
        .get_stock_position(db, &manager, 1, item, location)
        .await?;
    check(
        "duplicates leave stock where it was",
        inventory
            .same_quantity(db, &manager, 1, &still.quantity, "6")
            .await?,
    )?;
    retail_delivery::run(db, &app, &manager, unit_id, location).await?;
    let unknown = "delivery:2:revision:1:delivered:line:1";
    publish(
        &boundary,
        db,
        &events,
        &manager,
        "delivery:2",
        unknown,
        &delivered(2, "DO-2", 1, Some(product + 1000), "1", "each"),
    )
    .await?;
    wait_ack(db, unknown).await?;
    check(
        "an unknown product cannot claim another product's finished stock",
        deduction_error(db, unknown).await?.is_none(),
    )?;
    let untracked = "delivery:3:revision:1:delivered:line:1";
    publish(
        &boundary,
        db,
        &events,
        &manager,
        "delivery:3",
        untracked,
        &delivered(3, "DO-3", 1, None, "1", "hour"),
    )
    .await?;
    wait_ack(db, untracked).await?;
    check(
        "a line with no product is left unchanged",
        deduction_error(db, untracked).await?.is_none(),
    )?;
    let spare = inventory
        .create_material(
            db,
            &manager,
            1,
            &NewItem {
                sku: "FG-RETIRED".into(),
                title: "Retired finished good".into(),
                status: Some("active".into()),
                currency_code: Some("MYR".into()),
                ..NewItem::default()
            },
            unit_id,
            &MaterialTyping::default(),
        )
        .await?
        .item_id;
    let retired_product = {
        let client = db.get().await?;
        core_products::goods(
            &**client,
            manager.tenant(),
            "FG-RETIRED",
            "Retired finished good",
        )
        .await?
    };
    db.release();
    definitions
        .create_definition(
            db,
            &manager,
            1,
            &NewDefinition {
                product_id: retired_product,
                item_id: spare,
            },
        )
        .await?;
    inventory.retire_material(db, &manager, 1, spare).await?;
    let retired = "delivery:4:revision:1:delivered:line:1";
    publish(
        &boundary,
        db,
        &events,
        &manager,
        "delivery:4",
        retired,
        &delivered(4, "DO-4", 1, Some(retired_product), "1", "each"),
    )
    .await?;
    wait_ack(db, retired).await?;
    check(
        "a retired material is left unchanged",
        deduction_error(db, retired).await?.is_none(),
    )?;
    let bad_unit = "delivery:5:revision:1:delivered:line:1";
    publish(
        &boundary,
        db,
        &events,
        &manager,
        "delivery:5",
        bad_unit,
        &delivered(5, "DO-5", 1, Some(product), "1", "pallet"),
    )
    .await?;
    wait_error(db, bad_unit, "unit").await?;
    check(
        "an unknown unit waits",
        posted_transaction(db, bad_unit).await?.is_none(),
    )?;
    let second = "delivery:6:revision:1:delivered:line:1";
    publish(
        &boundary,
        db,
        &events,
        &manager,
        "delivery:6",
        second,
        &delivered(6, "DO-6", 1, Some(product), "1", "each"),
    )
    .await?;
    wait_posted(db, second).await?;
    let after = inventory
        .get_stock_position(db, &manager, 1, item, location)
        .await?;
    check(
        "worker posted the handed-off delivery",
        inventory
            .same_quantity(db, &manager, 1, &after.quantity, "5")
            .await?,
    )?;

    // Retry after unknown unit (revision:2 with valid unit is NOT blocked by revision:1).
    let fixed_unit = "delivery:5:revision:2:delivered:line:1";
    publish(
        &boundary,
        db,
        &events,
        &manager,
        "delivery:5",
        fixed_unit,
        &delivered(5, "DO-5", 1, Some(product), "1", "each"),
    )
    .await?;
    wait_posted(db, fixed_unit).await?;
    let after_unit_retry = inventory
        .get_stock_position(db, &manager, 1, item, location)
        .await?;
    check(
        "retry event after unknown unit deducts stock",
        inventory
            .same_quantity(db, &manager, 1, &after_unit_retry.quantity, "4")
            .await?,
    )?;
    stop_jobs(shutdown, running).await?;

    // Auto-retry once unit and conversion are defined for an earlier waiting delivery.
    let waiting_unit = "delivery:8:revision:1:delivered:line:1";
    publish(
        &boundary,
        db,
        &events,
        &manager,
        "delivery:8",
        waiting_unit,
        &delivered(8, "DO-8", 1, Some(product), "1", "box"),
    )
    .await?;
    let (shutdown, running) = spawn_jobs(&app, &pool);
    wait_error(db, waiting_unit, "unit").await?;
    stop_jobs(shutdown, running).await?;
    let box_unit = inventory
        .create_unit(
            db,
            &manager,
            1,
            &NewUnit {
                code: "box".into(),
                name: "Box".into(),
            },
        )
        .await?
        .id;
    inventory
        .define_conversion(db, &manager, 1, item, box_unit, Decimal::from(2))
        .await?;
    let (shutdown, running) = spawn_jobs(&app, &pool);
    wait_posted(db, waiting_unit).await?;
    let after_conv = inventory
        .get_stock_position(db, &manager, 1, item, location)
        .await?;
    check(
        "converted unit auto-retries and deducts native quantity",
        inventory
            .same_quantity(db, &manager, 1, &after_conv.quantity, "2")
            .await?,
    )?;
    stop_jobs(shutdown, running).await?;

    // Short stock at an empty location leaves deduction unposted, then location fix + retry event deducts once.
    let _empty_loc = inventory
        .create_location(
            db,
            &manager,
            1,
            &NewLocation {
                code: "EMPTY".into(),
                name: "Empty store".into(),
                cost_center: None,
            },
        )
        .await?
        .id;
    inventory
        .configure_delivery_location(db, &manager, 1, Some("EMPTY"))
        .await?;
    let d7_first = "delivery:7:revision:1:delivered:line:1";
    publish(
        &boundary,
        db,
        &events,
        &manager,
        "delivery:7",
        d7_first,
        &delivered(7, "DO-7", 1, Some(product), "2", "each"),
    )
    .await?;
    let (shutdown, running) = spawn_jobs(&app, &pool);
    wait_error(db, d7_first, "insufficient_stock").await?;
    stop_jobs(shutdown, running).await?;
    let stock = app
        .services
        .get::<PageService<Scope, bilibi_database::Error>>("factory/inventory.pages")?;
    let shortages = HashMap::from([
        ("company".into(), "1".into()),
        ("tab".into(), "shortages".into()),
    ]);
    let registry = app
        .services
        .get::<bilibi_agent_api::Registry>("base/agent_api.registry")?;
    let key = "factory.inventory.delivery_shortage.list";
    let input = json!({"company_id":1});
    let report = registry.read(db, &manager, key, &input).await?;
    let row = &report["result"]["rows"][0];
    check(
        "agent sees the requested quantity and next step at the issue location",
        row["delivery_number"] == "DO-7"
            && row["sku"] == "FG-1"
            && row["quantity"] == "2"
            && row["location_code"] == "EMPTY"
            && row["last_error"] == "insufficient_stock"
            && row["action"]
                .as_str()
                .is_some_and(|s| s.contains("Post the missing goods receipt")),
    )?;
    let html = open_page(db, &stock, &manager, "stock", &shortages).await?;
    check(
        "short delivery identifies the line, stock and next step",
        [
            "DO-7, line 1",
            "FG-1",
            "2 each",
            "EMPTY",
            "Post the missing goods receipt",
        ]
        .iter()
        .all(|text| html.contains(text)),
    )?;
    check(
        "delivery:7 recorded with no deduction (short stock at EMPTY)",
        posted_transaction(db, d7_first).await?.is_none(),
    )?;
    inventory
        .configure_delivery_location(db, &manager, 1, Some("MAIN"))
        .await?;
    let d7_retry = "delivery:7:revision:2:delivered:line:1";
    publish(
        &boundary,
        db,
        &events,
        &manager,
        "delivery:7",
        d7_retry,
        &delivered(7, "DO-7", 1, Some(product), "2", "each"),
    )
    .await?;
    let (shutdown, running) = spawn_jobs(&app, &pool);
    let d7_tx = wait_posted(db, d7_retry).await?;
    check(
        "settled delivery leaves shortages",
        !open_page(db, &stock, &manager, "stock", &shortages)
            .await?
            .contains("DO-7, line 1"),
    )?;
    check(
        "agent no longer sees settled delivery",
        registry.read(db, &manager, key, &input).await?["result"]["total"] == 0,
    )?;
    let after_d7 = inventory
        .get_stock_position(db, &manager, 1, item, location)
        .await?;
    check(
        "retry event after fixing location deducts stock",
        inventory
            .same_quantity(db, &manager, 1, &after_d7.quantity, "0")
            .await?,
    )?;
    let d7_dup = "delivery:7:revision:3:delivered:line:1";
    publish(
        &boundary,
        db,
        &events,
        &manager,
        "delivery:7",
        d7_dup,
        &delivered(7, "DO-7", 1, Some(product), "2", "each"),
    )
    .await?;
    wait_ack(db, d7_dup).await?;
    check(
        "posted deduction still blocks duplicate revision:3",
        posted_transaction(db, d7_dup).await?.is_none()
            && posted_transaction(db, d7_retry).await? == Some(d7_tx),
    )?;
    stop_jobs(shutdown, running).await?;

    // Oldest-lot-first (FIFO) deduction when delivery carries no lot, plus explicit lot overrides and serialized-unit protection.
    inventory
        .record_receipt(
            db,
            &manager,
            1,
            &PostingRequest {
                request_id: "fg-lot-1".into(),
                evidence: "lot 1 finished goods".into(),
                lines: vec![StockLine {
                    item_id: item,
                    location_id: Some(location),
                    quantity: Decimal::from(3),
                    unit_cost: Some(Decimal::from(10)),
                    observation: bilibi_factory_inventory::Observation::Declared,
                    identity: Some(NewIdentity {
                        kind: IdentityKind::Lot,
                        code: "LOT-FG-1".into(),
                        dimensions: Default::default(),
                    }),
                    ..StockLine::default()
                }],
                ..PostingRequest::default()
            },
        )
        .await?;
    inventory
        .record_receipt(
            db,
            &manager,
            1,
            &PostingRequest {
                request_id: "fg-lot-2".into(),
                evidence: "lot 2 finished goods".into(),
                lines: vec![StockLine {
                    item_id: item,
                    location_id: Some(location),
                    quantity: Decimal::from(4),
                    unit_cost: Some(Decimal::from(12)),
                    observation: bilibi_factory_inventory::Observation::Declared,
                    identity: Some(NewIdentity {
                        kind: IdentityKind::Lot,
                        code: "LOT-FG-2".into(),
                        dimensions: Default::default(),
                    }),
                    ..StockLine::default()
                }],
                ..PostingRequest::default()
            },
        )
        .await?;
    // Deliver 2 boxes (= 4 each) with no lot specified -> oldest lot LOT-FG-1 (3) depleted first, then 1 from LOT-FG-2.
    let d9_fifo = "delivery:9:revision:1:delivered:line:1";
    publish(
        &boundary,
        db,
        &events,
        &manager,
        "delivery:9",
        d9_fifo,
        &delivered(9, "DO-9", 1, Some(product), "2", "box"),
    )
    .await?;
    let (shutdown, running) = spawn_jobs(&app, &pool);
    let d9_tx = wait_posted(db, d9_fifo).await?;
    stop_jobs(shutdown, running).await?;
    let after_d9_fifo = inventory
        .get_stock_position(db, &manager, 1, item, location)
        .await?;
    check(
        "unspecified lot delivery deducts converted quantity across oldest lots first",
        inventory
            .same_quantity(db, &manager, 1, &after_d9_fifo.quantity, "3")
            .await?,
    )?;
    {
        let client = db.get().await?;
        let lot_bals = client
            .query(
                "SELECT i.code, COALESCE(sum(e.native_quantity), 0)::text \
                 FROM factory_inventory_identities i \
                 LEFT JOIN factory_inventory_transaction_entries e \
                   ON e.company_id = i.company_id AND e.identity_id = i.id AND e.role = 'stock' \
                 WHERE i.company_id = 1 AND i.code IN ('LOT-FG-1', 'LOT-FG-2') \
                 GROUP BY i.code ORDER BY i.code",
                &[],
            )
            .await?;
        check(
            "oldest lot LOT-FG-1 depleted to 0 and LOT-FG-2 holds remaining 3",
            lot_bals.len() == 2
                && Decimal::from_str(&lot_bals[0].get::<_, String>(1))? == Decimal::ZERO
                && Decimal::from_str(&lot_bals[1].get::<_, String>(1))? == Decimal::from(3),
        )?;
        let cogs_rows = client
            .query(
                "SELECT e.payload->>'lot_code', e.payload->>'counterpart_role', e.payload->>'movement_kind' \
                 FROM factory_inventory_cost_entries ce \
                 JOIN base_events e ON e.event_key = ('cost_entry:' || ce.id::text) \
                 WHERE ce.transaction_id = $1 ORDER BY ce.id ASC",
                &[&d9_tx],
            )
            .await?;
        check(
            "COGS cost_posted events emitted for LOT-FG-1 and LOT-FG-2",
            cogs_rows.len() == 2
                && cogs_rows[0].get::<_, Option<String>>(0).as_deref() == Some("LOT-FG-1")
                && cogs_rows[1].get::<_, Option<String>>(0).as_deref() == Some("LOT-FG-2")
                && cogs_rows.iter().all(|r| {
                    r.get::<_, String>(1) == "cost_of_goods_sold"
                        && r.get::<_, String>(2) == "delivery_issue"
                }),
        )?;
    }
    db.release();

    // Receive newer LOT-FG-3 (4 each), then deliver citing LOT-FG-3 explicitly (leaving older LOT-FG-2 untouched).
    inventory
        .record_receipt(
            db,
            &manager,
            1,
            &PostingRequest {
                request_id: "fg-lot-3".into(),
                evidence: "lot 3 finished goods".into(),
                lines: vec![StockLine {
                    item_id: item,
                    location_id: Some(location),
                    quantity: Decimal::from(4),
                    unit_cost: Some(Decimal::from(15)),
                    observation: bilibi_factory_inventory::Observation::Declared,
                    identity: Some(NewIdentity {
                        kind: IdentityKind::Lot,
                        code: "LOT-FG-3".into(),
                        dimensions: Default::default(),
                    }),
                    ..StockLine::default()
                }],
                ..PostingRequest::default()
            },
        )
        .await?;
    let mut d91_payload = delivered(91, "DO-91", 1, Some(product), "2", "each");
    d91_payload["lines"][0]["lot_code"] = json!("LOT-FG-3");
    let d91_key = "delivery:91:revision:1:delivered:line:1";
    publish(
        &boundary,
        db,
        &events,
        &manager,
        "delivery:91",
        d91_key,
        &d91_payload,
    )
    .await?;
    let mut d92_payload = delivered(92, "DO-92", 1, Some(product), "2", "each");
    d92_payload["lines"][0]["lots"] = json!([
        { "lot_code": "LOT-FG-3", "quantity": "1" },
        { "lot_code": "LOT-FG-2", "quantity": "1" }
    ]);
    let d92_key = "delivery:92:revision:1:delivered:line:1";
    publish(
        &boundary,
        db,
        &events,
        &manager,
        "delivery:92",
        d92_key,
        &d92_payload,
    )
    .await?;
    let (shutdown, running) = spawn_jobs(&app, &pool);
    wait_posted(db, d91_key).await?;
    wait_posted(db, d92_key).await?;
    stop_jobs(shutdown, running).await?;
    {
        let client = db.get().await?;
        let lot_bals = client
            .query(
                "SELECT i.code, COALESCE(sum(e.native_quantity), 0)::text \
                 FROM factory_inventory_identities i \
                 LEFT JOIN factory_inventory_transaction_entries e \
                   ON e.company_id = i.company_id AND e.identity_id = i.id AND e.role = 'stock' \
                 WHERE i.company_id = 1 AND i.code IN ('LOT-FG-2', 'LOT-FG-3') \
                 GROUP BY i.code ORDER BY i.code",
                &[],
            )
            .await?;
        check(
            "explicit lot_code and multi-lot lots deduct exact named lots",
            lot_bals.len() == 2
                && Decimal::from_str(&lot_bals[0].get::<_, String>(1))? == Decimal::from(2)
                && Decimal::from_str(&lot_bals[1].get::<_, String>(1))? == Decimal::from(1),
        )?;
    }
    db.release();
    let listed = inventory
        .list_delivery_deductions(db, &manager, 1, false, Some(5))
        .await?;
    check(
        "list_delivery_deductions exposes explicit lots",
        listed
            .iter()
            .any(|d| d.delivery_id == 92 && d.lots.len() == 2 && d.lots[0].lot_code == "LOT-FG-3"),
    )?;

    // The named lot arrives after the sale. Let the original worker retry.
    let mut d93_payload = delivered(93, "DO-93", 1, Some(product), "1", "each");
    d93_payload["lines"][0]["lot_code"] = json!("LOT-FG-PENDING");
    let d93_first = "delivery:93:revision:1:delivered:line:1";
    publish(
        &boundary,
        db,
        &events,
        &manager,
        "delivery:93",
        d93_first,
        &d93_payload,
    )
    .await?;
    let (shutdown, running) = spawn_jobs(&app, &pool);
    wait_error(db, d93_first, "identity_not_found").await?;
    stop_jobs(shutdown, running).await?;
    let missing = registry.read(db, &manager, key, &input).await?;
    check(
        "agent can identify the missing lot",
        missing["result"]["rows"][0]["lots"][0]["lot_code"] == "LOT-FG-PENDING",
    )?;
    let receipt = inventory
        .record_receipt(
            db,
            &manager,
            1,
            &PostingRequest {
                request_id: "fg-lot-pending".into(),
                evidence: "pending lot received".into(),
                lines: vec![StockLine {
                    item_id: item,
                    location_id: Some(location),
                    quantity: Decimal::from(2),
                    unit_cost: Some(Decimal::from(14)),
                    observation: bilibi_factory_inventory::Observation::Declared,
                    identity: Some(NewIdentity {
                        kind: IdentityKind::Lot,
                        code: "LOT-FG-PENDING".into(),
                        dimensions: Default::default(),
                    }),
                    ..StockLine::default()
                }],
                ..PostingRequest::default()
            },
        )
        .await?;
    let (shutdown, running) = spawn_jobs(&app, &pool);
    let issue = wait_posted(db, d93_first).await?;
    let issue = inventory.get_transaction(db, &manager, 1, issue).await?;
    check(
        "a waiting sale posts at the lot receipt without a second delivery event",
        issue.effective_at == receipt.effective_at
            && issue.evidence.contains("Dated when stock arrived."),
    )?;
    stop_jobs(shutdown, running).await?;
    let after_d9 = inventory
        .get_stock_position(db, &manager, 1, item, location)
        .await?;
    check(
        "named lot settles once received",
        inventory
            .same_quantity(db, &manager, 1, &after_d9.quantity, "4")
            .await?,
    )?;

    // Stock held only in a serialized unit identity (kind='unit') still refuses an unnamed draw.
    let unit_item = inventory
        .create_material(
            db,
            &manager,
            1,
            &NewItem {
                sku: "FG-UNIT".into(),
                title: "Serialized unit good".into(),
                status: Some("active".into()),
                currency_code: Some("MYR".into()),
                ..NewItem::default()
            },
            unit_id,
            &MaterialTyping::default(),
        )
        .await?
        .item_id;
    let unit_product = {
        let client = db.get().await?;
        core_products::goods(
            &**client,
            manager.tenant(),
            "FG-UNIT",
            "Serialized unit good",
        )
        .await?
    };
    db.release();
    definitions
        .create_definition(
            db,
            &manager,
            1,
            &NewDefinition {
                product_id: unit_product,
                item_id: unit_item,
            },
        )
        .await?;
    inventory
        .record_receipt(
            db,
            &manager,
            1,
            &PostingRequest {
                request_id: "fg-serialized-unit".into(),
                evidence: "serialized unit stock".into(),
                lines: vec![StockLine {
                    item_id: unit_item,
                    location_id: Some(location),
                    quantity: Decimal::from(1),
                    unit_cost: Some(Decimal::from(20)),
                    observation: bilibi_factory_inventory::Observation::Declared,
                    identity: Some(NewIdentity {
                        kind: IdentityKind::Unit,
                        code: "UNIT-FG-1".into(),
                        dimensions: Default::default(),
                    }),
                    ..StockLine::default()
                }],
                ..PostingRequest::default()
            },
        )
        .await?;
    let d94_unnamed = "delivery:94:revision:1:delivered:line:1";
    publish(
        &boundary,
        db,
        &events,
        &manager,
        "delivery:94",
        d94_unnamed,
        &delivered(94, "DO-94", 1, Some(unit_product), "1", "each"),
    )
    .await?;
    let (shutdown, running) = spawn_jobs(&app, &pool);
    wait_error(db, d94_unnamed, "insufficient_unidentified_stock").await?;
    stop_jobs(shutdown, running).await?;
    check(
        "unidentified stock points to serial numbers",
        open_page(db, &stock, &manager, "stock", &shortages)
            .await?
            .contains("serial numbers belong"),
    )?;
    let mut d94_named_payload = delivered(94, "DO-94", 1, Some(unit_product), "1", "each");
    d94_named_payload["lines"][0]["lot_code"] = json!("UNIT-FG-1");
    let d94_named = "delivery:94:revision:2:delivered:line:1";
    publish(
        &boundary,
        db,
        &events,
        &manager,
        "delivery:94",
        d94_named,
        &d94_named_payload,
    )
    .await?;
    let (shutdown, running) = spawn_jobs(&app, &pool);
    wait_posted(db, d94_named).await?;
    stop_jobs(shutdown, running).await?;

    // Cancelled worker (actor_refused) leaves deduction pending and retryable via retry_delivery_deduction.
    grants
        .set_system(
            db,
            &admin,
            "factory-inventory",
            "factory.inventory.configuration.manage",
            Some(false),
        )
        .await?;
    let d10_first = "delivery:10:revision:1:delivered:line:1";
    let mut d10_payload = delivered(10, "DO-10", 1, Some(product), "1", "each");
    d10_payload["lines"][0]["lots"] = json!([{ "lot_code": "LOT-FG-2", "quantity": "0.5" }]);
    publish(
        &boundary,
        db,
        &events,
        &manager,
        "delivery:10",
        d10_first,
        &d10_payload,
    )
    .await?;
    let (shutdown, running) = spawn_jobs(&app, &pool);
    wait_ack(db, d10_first).await?;
    let pending = inventory
        .list_delivery_deductions(db, &manager, 1, true, None)
        .await?;
    check(
        "unposted delivery appears in pending delivery deductions",
        pending.len() == 1 && pending[0].delivery_id == 10 && pending[0].transaction_id.is_none(),
    )?;
    let pending_id = pending[0].id;
    wait_job_cancelled(db, pending_id).await?;
    stop_jobs(shutdown, running).await?;
    grants
        .set_system(
            db,
            &admin,
            "factory-inventory",
            "factory.inventory.configuration.manage",
            Some(true),
        )
        .await?;
    let day = "2026-01-01".parse::<jiff::civil::Date>()?;
    check(
        "a retry cannot replace a known delivery date",
        inventory
            .retry_delivery_deduction(db, &manager, 1, pending_id, Some(day))
            .await
            .is_err(),
    )?;
    // Simulate a pending line whose source event was unavailable to migration 017.
    db.get()
        .await?
        .execute(
            "UPDATE factory_inventory_delivery_deductions SET delivered_at=NULL,
         last_error='delivery_date_missing' WHERE tenant_id=$1 AND id=$2",
            &[&manager.tenant(), &pending_id],
        )
        .await?;
    db.release();
    let report = registry.read(db, &manager, key, &input).await?;
    let row = &report["result"]["rows"][0];
    check(
        "Stock and agents can find the undated line",
        row["deduction_id"] == pending_id
            && row["last_error"] == "delivery_date_missing"
            && open_page(db, &stock, &manager, "stock", &shortages)
                .await?
                .contains("retry_delivery"),
    )?;
    check(
        "a retry cannot invent a missing delivery date",
        inventory
            .retry_delivery_deduction(db, &manager, 1, pending_id, None)
            .await
            .is_err(),
    )?;
    let retried_tx = inventory
        .retry_delivery_deduction(db, &manager, 1, pending_id, Some(day))
        .await?;
    check(
        "manual retry posts cancelled delivery deduction",
        retried_tx.kind == "consumption"
            && posted_transaction(db, d10_first).await? == Some(retried_tx.id),
    )?;
    check(
        "a partly named lot drawn again posts one stock entry",
        retried_tx
            .entries
            .iter()
            .filter(|e| e.role == "stock")
            .count()
            == 1,
    )?;
    check(
        "pending delivery deductions list is empty after retry",
        inventory
            .list_delivery_deductions(db, &manager, 1, true, None)
            .await?
            .is_empty(),
    )?;
    let double_retry = inventory
        .retry_delivery_deduction(db, &manager, 1, pending_id, None)
        .await;
    check(
        "retrying an already-settled delivery deduction is refused",
        double_retry.is_err(),
    )?;
    let after_d10 = inventory
        .get_stock_position(db, &manager, 1, item, location)
        .await?;
    check(
        "stock after manual retry is exact",
        inventory
            .same_quantity(db, &manager, 1, &after_d10.quantity, "3")
            .await?,
    )?;

    // Database immutability backstop: posted row cannot be updated or deleted.
    {
        let client = db.get().await?;
        let del_err = client
            .execute(
                "DELETE FROM factory_inventory_delivery_deductions WHERE id=$1",
                &[&pending_id],
            )
            .await
            .is_err();
        let upd_err = client
            .execute(
                "UPDATE factory_inventory_delivery_deductions SET event_key='tampered' WHERE id=$1",
                &[&pending_id],
            )
            .await
            .is_err();
        check(
            "posted delivery deduction is frozen by database trigger",
            del_err && upd_err,
        )?;
    }
    db.release();
    let operator = login(db, &app, "ai@agent.my").await?;
    let settings = app
        .services
        .get::<PageService<Scope, bilibi_database::Error>>("base/settings_editor.pages")?;
    let mut query = HashMap::new();
    query.insert("company".into(), "tenant".into());
    query.insert("area".into(), "Factory".into());
    let settings_html = open_page(db, &settings, &operator, "global", &query).await?;
    check(
        "finished-goods issue location setting is open",
        settings_html.contains("Finished goods issue location"),
    )?;
    let stock_html = open_page(db, &stock, &manager, "stock", &HashMap::new()).await?;
    check("stock page is open", stock_html.contains("stock-index"))?;
    println!("delivery issues: ok");
    Ok(())
}
