//! Finished-goods delivery deduction. Exits nonzero when a check fails.
//! Run on a freshly migrated disposable database, with Commerce unmounted:
//! the subscriber is registered, and this binary calls the same accept and
//! post path the subscriber and its worker use.
use bilibi_authz::{
    grants::Grants, CapabilityDefinition, RoleDefinition, VocabularyContribution, VOCABULARY,
};
use bilibi_factory_inventory::{
    Decimal, Inventory, MaterialTyping, NewItem, NewLocation, NewUnit, PostingRequest, StockLine,
    DELIVERY_SUBSCRIBER, DELIVERY_WORKER,
};
use bilibi_factory_product_definition::{NewDefinition, ProductDefinition};
use bilibi_tenancy::Scope;
use serde_json::{json, Value};
use std::time::Duration;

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

async fn accept(
    boundary: &bilibi_database::MutationBoundary,
    db: &mut bilibi_database::Db,
    inventory: &Inventory,
    scope: &Scope,
    payload: &Value,
    key: &str,
) -> Result<Option<i64>, bilibi_factory_inventory::Error> {
    let client = db.get_mut().await.map_err(bilibi_database::Error::from)?;
    let mut tx = boundary
        .begin(
            client,
            scope.mutation_context("factory.inventory.accept_delivered_line"),
        )
        .await?;
    match inventory
        .accept_delivered_line(&mut tx, scope, payload, key)
        .await
    {
        Ok(saved) => {
            tx.commit().await?;
            Ok(saved)
        }
        Err(error) => {
            tx.rollback().await?;
            Err(error)
        }
    }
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

    let missing = accept(
        &boundary,
        db,
        &inventory,
        &manager,
        &delivered(1, "DO-1", 1, Some(product), "4", "each"),
        "delivery:1:revision:1:delivered:line:1",
    )
    .await;
    check(
        "missing location waits",
        missing
            .as_ref()
            .is_err_and(|error| error.to_string().contains("Delivery location")),
    )?;

    inventory
        .configure_delivery_location(db, &manager, 1, Some("MAIN"))
        .await?;
    let deduction = accept(
        &boundary,
        db,
        &inventory,
        &manager,
        &delivered(1, "DO-1", 1, Some(product), "4", "each"),
        "delivery:1:revision:1:delivered:line:1",
    )
    .await?
    .ok_or("expected a deduction")?;
    let posted = inventory
        .post_delivery_deduction(db, &manager, deduction)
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
    let again = inventory
        .post_delivery_deduction(db, &manager, deduction)
        .await?;
    check(
        "posting again keeps the same transaction",
        again.id == posted.id,
    )?;
    check(
        "same event does not deduct again",
        accept(
            &boundary,
            db,
            &inventory,
            &manager,
            &delivered(1, "DO-1", 1, Some(product), "4", "each"),
            "delivery:1:revision:1:delivered:line:1",
        )
        .await?
        .is_none(),
    )?;
    check(
        "a later event for the same line does not deduct again",
        accept(
            &boundary,
            db,
            &inventory,
            &manager,
            &delivered(1, "DO-1", 1, Some(product), "4", "each"),
            "delivery:1:revision:2:delivered:line:1",
        )
        .await?
        .is_none(),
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
    check(
        "a product this company does not make is left unchanged",
        accept(
            &boundary,
            db,
            &inventory,
            &manager,
            &delivered(2, "DO-2", 1, Some(product + 1000), "1", "each"),
            "delivery:2:revision:1:delivered:line:1",
        )
        .await?
        .is_none(),
    )?;
    check(
        "a line with no product is left unchanged",
        accept(
            &boundary,
            db,
            &inventory,
            &manager,
            &delivered(3, "DO-3", 1, None, "1", "hour"),
            "delivery:3:revision:1:delivered:line:1",
        )
        .await?
        .is_none(),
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
    inventory
        .record_finished_yield(db, &manager, 1, product + 1, spare)
        .await?;
    inventory.retire_material(db, &manager, 1, spare).await?;
    check(
        "a retired material is left unchanged",
        accept(
            &boundary,
            db,
            &inventory,
            &manager,
            &delivered(4, "DO-4", 1, Some(product + 1), "1", "each"),
            "delivery:4:revision:1:delivered:line:1",
        )
        .await?
        .is_none(),
    )?;
    let bad_unit = accept(
        &boundary,
        db,
        &inventory,
        &manager,
        &delivered(5, "DO-5", 1, Some(product), "1", "pallet"),
        "delivery:5:revision:1:delivered:line:1",
    )
    .await;
    check(
        "an unknown unit waits",
        bad_unit
            .as_ref()
            .is_err_and(|error| error.to_string().contains("Unit")),
    )?;

    let queued = accept(
        &boundary,
        db,
        &inventory,
        &manager,
        &delivered(6, "DO-6", 1, Some(product), "1", "each"),
        "delivery:6:revision:1:delivered:line:1",
    )
    .await?
    .ok_or("expected a queued deduction")?;
    app.services
        .get::<Grants>("base/authz.grants")?
        .set_system(
            db,
            &admin,
            "factory-inventory",
            "factory.inventory.configuration.manage",
            Some(true),
        )
        .await?;
    let client = db.get_mut().await?;
    let mut tx = boundary
        .begin(
            client,
            manager.mutation_context("factory.inventory.enqueue_delivery_deduction"),
        )
        .await?;
    let principal =
        bilibi_authz::SystemScope::rehydrate(tx.sql(), manager.tenant(), Some("factory-inventory"))
            .await?;
    queue
        .enqueue_system_within(
            &mut tx,
            &principal,
            DELIVERY_WORKER,
            json!({ "deduction_id": queued }),
        )
        .await?;
    tx.commit().await?;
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
    let running = tokio::spawn(async move { executor.run(receiver).await });
    let mut settled = false;
    for _ in 0..80 {
        let transaction_id: Option<i64> = {
            let client = db.get().await?;
            client
                .query_one(
                    "SELECT transaction_id FROM factory_inventory_delivery_deductions WHERE id=$1",
                    &[&queued],
                )
                .await?
                .get(0)
        };
        db.release();
        if transaction_id.is_some() {
            settled = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    let _ = shutdown.send(true);
    running.await??;
    if !settled {
        let client = db.get().await?;
        let rows = client
            .query(
                "SELECT id, state, failure_code FROM base_queue_jobs WHERE worker_id=$1 ORDER BY id DESC LIMIT 5",
                &[&DELIVERY_WORKER],
            )
            .await?;
        for row in &rows {
            println!(
                "job {} {} {}",
                row.get::<_, i64>(0),
                row.get::<_, String>(1),
                row.get::<_, Option<String>>(2).unwrap_or_default()
            );
        }
        return Err("queued deduction was not posted".into());
    }
    let after = inventory
        .get_stock_position(db, &manager, 1, item, location)
        .await?;
    check(
        "worker posted the queued delivery",
        inventory
            .same_quantity(db, &manager, 1, &after.quantity, "5")
            .await?,
    )?;
    println!("delivery issues: ok");
    Ok(())
}
