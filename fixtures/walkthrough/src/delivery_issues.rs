//! Finished-goods delivery deduction. Exits nonzero when a check fails.
//! Run on a freshly migrated disposable database. Commerce is not mounted:
//! this binary publishes `commerce/sales.delivery_delivered` version 1, and
//! the events worker runs the subscriber and its handoff. It also opens the
//! finished-goods issue location setting and the stock page.
use bilibi_authz::{
    grants::Grants, CapabilityDefinition, RoleDefinition, VocabularyContribution, VOCABULARY,
};
use bilibi_database_pool::Pool;
use bilibi_events::Recorded;
use bilibi_factory_inventory::{
    Decimal, Inventory, MaterialTyping, NewItem, NewLocation, NewUnit, PostingRequest, StockLine,
    DELIVERY_SUBSCRIBER, DELIVERY_WORKER,
};
use bilibi_factory_product_definition::{NewDefinition, ProductDefinition};
use bilibi_tenancy::Scope;
use bilibi_ui::page::{LiveInput, LiveRequest, PageRequest, PageService};
use serde_json::{json, Value};
use std::collections::HashMap;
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
        &bilibi_events::EventType { version: 1 },
    )
}

#[path = "core_products.rs"]
mod core_products;

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();
bilibi_walkthrough_fixture::inventory::submit! { bilibi_walkthrough_fixture::registry::Contribution::new(VOCABULARY,"factory.delivery.roles",bilibi_walkthrough_fixture::registry::Provenance {module:"base/authz",source:file!(),line:line!()}, &VocabularyContribution {
    domains:&[],verbs:&[],capabilities:&[] as &[CapabilityDefinition],system_principals:&[],
    roles:&[RoleDefinition {code:"manager",name:"manager",description:"Walkthrough fixture role",grant_all:false,capabilities:&[
        "factory.inventory.configuration.view","factory.inventory.configuration.manage",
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

async fn wait_error(db: &mut bilibi_database::Db, key: &str) -> Result<(), Error> {
    for _ in 0..80 {
        if delivery_row(db, key)
            .await?
            .as_ref()
            .and_then(|row| row.0.as_deref())
            == Some("subscriber_conflict")
        {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    Err(format!("delivery {key} was not refused").into())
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
    let (shutdown, running) = spawn_jobs(&app, &pool);
    wait_error(db, first).await?;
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
        "a product this company does not make is left unchanged",
        posted_transaction(db, unknown).await?.is_none(),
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
        posted_transaction(db, untracked).await?.is_none(),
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
        posted_transaction(db, retired).await?.is_none(),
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
    wait_error(db, bad_unit).await?;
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
    stop_jobs(shutdown, running).await?;
    let operator = login(db, &app, "ai@agent.my").await?;
    let settings = app
        .services
        .get::<PageService<Scope, bilibi_database::Error>>("base/settings_editor.pages")?;
    let mut query = HashMap::new();
    query.insert("company".into(), "tenant".into());
    let settings_html = open_page(db, &settings, &operator, "global", &query).await?;
    check(
        "finished-goods issue location setting is open",
        settings_html.contains("Finished goods issue location"),
    )?;
    let stock = app
        .services
        .get::<PageService<Scope, bilibi_database::Error>>("factory/inventory.pages")?;
    let stock_html = open_page(db, &stock, &manager, "stock", &HashMap::new()).await?;
    check("stock page is open", stock_html.contains("stock-index"))?;
    println!("delivery issues: ok");
    Ok(())
}
