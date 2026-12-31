//! Sales return subscriber proof: dedicated return location, delivery cost
//! and WACD valuation, lot-tracked return identities, damaged/inspection
//! exceptions, idempotency, AI contracts, and `/factory/stock?tab=return_exceptions`.
use bilibi_agent_api::plans::{PlanAuthority, PlanIdentity, PlannedOperation, Plans};
use bilibi_authz::{
    grants::Grants, CapabilityDefinition, RoleDefinition, VocabularyContribution, VOCABULARY,
};
use bilibi_events::Recorded;
use bilibi_factory_inventory::{
    Decimal, IdentityKind, Inventory, MaterialTyping, NewIdentity, NewItem, NewLocation, NewUnit,
    PostingRequest, ResolveSalesReturn, StockLine, DELIVERY_SUBSCRIBER, DELIVERY_WORKER,
    SALES_RETURN_SUBSCRIBER, SALES_RETURN_WORKER,
};
use bilibi_factory_product_definition::{NewDefinition, ProductDefinition};
use bilibi_tenancy::{ProofFuture, Scope};
use bilibi_ui::page::{LiveInput, LiveRequest, PageRequest, PageService};
use serde_json::{json, Value};
use std::{collections::HashMap, time::Duration};
use tokio_postgres::Transaction;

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
bilibi_walkthrough_fixture::inventory::submit! {
    bilibi_walkthrough_fixture::registry::Contribution::new(
        bilibi_events::EVENTS,
        "commerce/sales.return_received",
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
#[path = "sales_return_undo.rs"]
mod undo;

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();
bilibi_walkthrough_fixture::inventory::submit! { bilibi_walkthrough_fixture::registry::Contribution::new(VOCABULARY,"factory.sales_return.roles",bilibi_walkthrough_fixture::registry::Provenance {module:"base/authz",source:file!(),line:line!()}, &VocabularyContribution {
    domains:&[],verbs:&[],capabilities:&[] as &[CapabilityDefinition],system_principals:&[],
    roles:&[RoleDefinition {code:"manager",name:"manager",description:"Walkthrough fixture role",grant_all:false,capabilities:&[
        "factory.inventory.configuration.view","factory.inventory.configuration.manage", "factory.inventory.valuation.manage",
        "factory.inventory.catalog.manage",
        "factory.inventory.stock.post",
        "factory.inventory.valuation.view",
        "commerce.inventory.item.create","commerce.inventory.item.view","products.view",
        "factory.product-definition.configuration.view","factory.product-definition.configuration.manage",
    ]}],
}) }

type Error = Box<dyn std::error::Error>;

struct FixtureAuthority {
    authentication: std::sync::Arc<bilibi_tenancy::Authentication>,
    tenant: i64,
    user: i64,
    company: Option<i64>,
}

impl PlanAuthority for FixtureAuthority {
    fn verify<'a>(&'a self, tx: &'a Transaction<'_>) -> ProofFuture<'a, PlanIdentity> {
        Box::pin(async move {
            Ok(PlanIdentity {
                scope: self
                    .authentication
                    .authenticate_session(
                        tx,
                        self.tenant,
                        self.user,
                        None,
                        self.company,
                        String::new(),
                    )
                    .await?,
                credential_binding: format!("sales-returns:{}", self.user),
            })
        })
    }
}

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

async fn write_op(
    db: &mut bilibi_database::Db,
    app: &bilibi_web::App,
    scope: &Scope,
    key: &str,
    input: Value,
) -> Result<Value, Error> {
    let plans = app.services.get::<Plans>("base/agent_api.plans")?;
    let authentication = app
        .services
        .get::<bilibi_tenancy::Authentication>("base/tenancy.authentication")?;
    let authority = FixtureAuthority {
        authentication,
        tenant: scope.tenant(),
        user: scope.user(),
        company: scope.chosen_company().map(|id| id.get()),
    };
    let ops = [PlannedOperation {
        key: key.into(),
        input,
    }];
    let preview = plans.preview(db, &authority, &ops).await?;
    if preview["valid"] != true {
        return Err(format!("preview invalid for {key}: {preview}").into());
    }
    let committed = plans.commit(db, scope, &authority, &ops).await?;
    Ok(committed["results"][0]["result"]["result"].clone())
}

async fn publish(
    boundary: &bilibi_database::MutationBoundary,
    db: &mut bilibi_database::Db,
    events: &bilibi_events::Events,
    scope: &Scope,
    name: &'static str,
    subject: &str,
    key: &str,
    payload: &Value,
) -> Result<Recorded, Error> {
    let client = db.get_mut().await?;
    let mut tx = boundary
        .begin(client, scope.mutation_context("commerce.sales.publish"))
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

async fn wait_delivery_posted(db: &mut bilibi_database::Db, key: &str) -> Result<i64, Error> {
    for _ in 0..80 {
        let tx_id: Option<i64> = {
            let client = db.get().await?;
            client
                .query_opt(
                    "SELECT transaction_id FROM factory_inventory_delivery_deductions WHERE event_key=$1",
                    &[&key],
                )
                .await?
                .and_then(|r| r.get(0))
        };
        db.release();
        if let Some(id) = tx_id {
            return Ok(id);
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    Err(format!("delivery {key} not posted").into())
}

/// Waits until the delivery is held for `reason`, and returns its record.
async fn wait_delivery_refused(
    db: &mut bilibi_database::Db,
    key: &str,
    reason: &str,
) -> Result<i64, Error> {
    for _ in 0..80 {
        let refused: Option<i64> = {
            let client = db.get().await?;
            client
                .query_opt(
                    "SELECT id FROM factory_inventory_delivery_deductions WHERE event_key=$1 AND last_error=$2",
                    &[&key, &reason],
                )
                .await?
                .map(|row| row.get(0))
        };
        db.release();
        if let Some(id) = refused {
            return Ok(id);
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    Err(format!("delivery {key} was not held for {reason}").into())
}

async fn wait_return_settled(
    db: &mut bilibi_database::Db,
    key: &str,
) -> Result<(i64, String, Option<i64>), Error> {
    for _ in 0..80 {
        let row = {
            let client = db.get().await?;
            client
                .query_opt(
                    "SELECT id, status, transaction_id FROM factory_inventory_sales_returns WHERE event_key=$1",
                    &[&key],
                )
                .await?
                .map(|r| (r.get::<_, i64>(0), r.get::<_, String>(1), r.get::<_, Option<i64>>(2)))
        };
        db.release();
        if let Some((id, status, tx_id)) = row {
            if status != "pending" {
                return Ok((id, status, tx_id));
            }
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    Err(format!("sales return {key} stayed pending").into())
}

async fn wait_event_ack(db: &mut bilibi_database::Db, key: &str) -> Result<(), Error> {
    for _ in 0..80 {
        let ok = {
            let client = db.get().await?;
            client
                .query_opt(
                    "SELECT d.last_error, d.delivered_at IS NOT NULL FROM base_events_deliveries d JOIN base_events e ON e.id=d.event_id WHERE e.event_key=$1 AND d.subscriber=$2",
                    &[&key, &SALES_RETURN_SUBSCRIBER],
                )
                .await?
                .is_some_and(|r| r.get::<_, Option<String>>(0).is_none() && r.get::<_, bool>(1))
        };
        db.release();
        if ok {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    Err(format!("sales return event {key} not acked").into())
}

fn delivery_payload(delivery_id: i64, order_id: i64, product_id: i64, quantity: &str) -> Value {
    json!({
        "company_id": 1,
        "delivery_id": delivery_id,
        "delivery_number": format!("DEL-{delivery_id}"),
        "revision": 1,
        "status": "delivered",
        "order_id": order_id,
        "order_number": format!("SO-{order_id}"),
        "order_revision": 1,
        "part_index": 1,
        "part_count": 1,
        "lines": [{
            "line_number": 1,
            "order_line_number": 1,
            "product_id": product_id,
            "product_code": "FG-PLAIN",
            "description": "Plain finished good",
            "unit": "each",
            "ordered_quantity": quantity,
            "quantity": quantity
        }]
    })
}

fn return_payload(
    return_id: i64,
    return_number: &str,
    order_id: i64,
    order_number: &str,
    product_id: Option<i64>,
    quantity: &str,
    extra_line: Value,
) -> Value {
    let mut line = json!({
        "line_number": 1,
        "order_line_number": 1,
        "product_id": product_id,
        "product_code": "FG-1",
        "description": "Finished good",
        "unit": "each",
        "ordered_quantity": "4",
        "delivered_quantity": "4",
        "quantity": quantity,
        "unit_price": "20.00",
        "tax_code": "STD",
        "tax_rate": "0",
        "subtotal": "40.00",
        "tax_total": "0.00",
        "total": "40.00"
    });
    if let (Some(dst), Some(src)) = (line.as_object_mut(), extra_line.as_object()) {
        for (k, v) in src {
            dst.insert(k.clone(), v.clone());
        }
    }
    json!({
        "company_id": 1,
        "return_id": return_id,
        "return_number": return_number,
        "revision": 1,
        "status": "received",
        "order_id": order_id,
        "order_number": order_number,
        "order_revision": 1,
        "customer_kind": "company",
        "customer_id": 1,
        "customer_code": "C1",
        "currency_code": "MYR",
        "incoterm_code": null,
        "payment_term_code": null,
        "reference": format!("RMA-{return_number}"),
        "reason": "Customer return",
        "subtotal": "40.00",
        "tax_total": "0.00",
        "total": "40.00",
        "part_index": 1,
        "part_count": 1,
        "lines": [line]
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
    let app = bilibi_web::App::new(&pool, "http://localhost:35595")?;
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
        "subscribers registered",
        events.subscribers().any(|k| k == DELIVERY_SUBSCRIBER)
            && events.subscribers().any(|k| k == SALES_RETURN_SUBSCRIBER),
    )?;
    queue.workers().get(DELIVERY_WORKER)?;
    queue.workers().get(SALES_RETURN_WORKER)?;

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
    let return_loc = inventory
        .create_location(
            db,
            &manager,
            1,
            &NewLocation {
                code: "RETURNS".into(),
                name: "Returns warehouse".into(),
                cost_center: None,
            },
        )
        .await?
        .id;
    let scrap_loc = inventory
        .create_location(
            db,
            &manager,
            1,
            &NewLocation {
                code: "SCRAP".into(),
                name: "Scrap quarantine".into(),
                cost_center: None,
            },
        )
        .await?
        .id;
    inventory
        .configure_delivery_location(db, &manager, 1, Some("MAIN"))
        .await?;

    let plain_item = inventory
        .create_material(
            db,
            &manager,
            1,
            &NewItem {
                sku: "FG-PLAIN".into(),
                title: "Plain finished good".into(),
                status: Some("active".into()),
                currency_code: Some("MYR".into()),
                ..NewItem::default()
            },
            unit_id,
            &MaterialTyping::default(),
        )
        .await?
        .item_id;
    let lot_item = inventory
        .create_material(
            db,
            &manager,
            1,
            &NewItem {
                sku: "FG-LOT".into(),
                title: "Lot-tracked finished good".into(),
                status: Some("active".into()),
                currency_code: Some("MYR".into()),
                ..NewItem::default()
            },
            unit_id,
            &MaterialTyping {
                lot_tracked: true,
                ..MaterialTyping::default()
            },
        )
        .await?
        .item_id;

    let (prod_plain, prod_lot) = {
        let client = db.get().await?;
        let p1 = core_products::goods(
            &**client,
            manager.tenant(),
            "FG-PLAIN",
            "Plain finished good",
        )
        .await?;
        let p2 = core_products::goods(&**client, manager.tenant(), "FG-LOT", "Lot finished good")
            .await?;
        (p1, p2)
    };
    db.release();
    // Only the lot item is manufactured. The shop buys the plain item for resale.
    definitions
        .create_definition(
            db,
            &manager,
            1,
            &NewDefinition {
                product_id: prod_lot,
                item_id: lot_item,
            },
        )
        .await?;

    // Stock 10 FG-PLAIN at MAIN @ 12.50, and 5 FG-LOT at MAIN @ 25.00 in LOT-A.
    inventory
        .record_receipt(
            db,
            &manager,
            1,
            &PostingRequest {
                request_id: "seed-plain".into(),
                evidence: "Seed plain".into(),
                lines: vec![StockLine {
                    item_id: plain_item,
                    location_id: Some(main_loc),
                    quantity: Decimal::from(10),
                    unit_cost: Some(Decimal::new(1250, 2)),
                    observation: bilibi_factory_inventory::Observation::Declared,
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
                request_id: "seed-lot".into(),
                evidence: "Seed lot".into(),
                lines: vec![StockLine {
                    item_id: lot_item,
                    location_id: Some(main_loc),
                    quantity: Decimal::from(5),
                    unit_cost: Some(Decimal::from(25)),
                    identity: Some(NewIdentity {
                        kind: IdentityKind::Lot,
                        code: "LOT-A".into(),
                        dimensions: Default::default(),
                    }),
                    observation: bilibi_factory_inventory::Observation::Declared,
                    ..StockLine::default()
                }],
                ..PostingRequest::default()
            },
        )
        .await?;

    // Grant factory-inventory principal and event delivery.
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
    let worker = tokio::spawn(async move { executor.run(receiver).await });

    // Deliver 4 FG-PLAIN on order 501.
    let del_key = "delivery:501:revision:1:delivered:line:1";
    publish(
        &boundary,
        db,
        &events,
        &admin,
        "commerce/sales.delivery_delivered",
        "delivery:501",
        del_key,
        &json!({
            "company_id": 1,
            "delivery_id": 501,
            "delivery_number": "DEL-501",
            "revision": 1,
            "status": "delivered",
            "order_id": 501,
            "order_number": "SO-501",
            "order_revision": 1,
            "part_index": 1,
            "part_count": 1,
            "lines": [{
                "line_number": 1,
                "order_line_number": 1,
                "product_id": prod_plain,
                "product_code": "FG-PLAIN",
                "description": "Plain finished good",
                "unit": "each",
                "ordered_quantity": "4",
                "quantity": "4"
            }]
        }),
    )
    .await?;
    let del_tx = wait_delivery_posted(db, del_key).await?;
    check("delivery deducted 4 bought-in goods by SKU", del_tx > 0)?;

    // 1. Return without return_location_code -> held as exception (never goes to MAIN).
    let ret1_key = "return:601:revision:1:received:line:1";
    publish(
        &boundary,
        db,
        &events,
        &admin,
        "commerce/sales.return_received",
        "return:601",
        ret1_key,
        &return_payload(
            601,
            "RET-601",
            501,
            "SO-501",
            Some(prod_plain),
            "2",
            json!({"product_code": "FG-PLAIN"}),
        ),
    )
    .await?;
    let (ret1_id, status1, tx1) = wait_return_settled(db, ret1_key).await?;
    check(
        "missing return location holds as exception",
        status1 == "exception" && tx1.is_none(),
    )?;
    let main_pos = inventory
        .get_stock_position(db, &manager, 1, plain_item, main_loc)
        .await?;
    check(
        "MAIN sellable stock untouched while exception",
        inventory
            .same_quantity(db, &manager, 1, &main_pos.quantity, "6")
            .await?,
    )?;

    // 2. Configure Sales return location = RETURNS and retry -> stocks RETURNS at delivery cost 12.50!
    write_op(
        db,
        &app,
        &manager,
        "factory.inventory.return_location.configure",
        json!({"company_id": 1, "location_code": "RETURNS"}),
    )
    .await?;
    let retried = write_op(
        db,
        &app,
        &manager,
        "factory.inventory.sales_return.retry",
        json!({"company_id": 1, "sales_return_id": ret1_id}),
    )
    .await?;
    check(
        "retry stocked return",
        retried["record"]["status"] == "posted",
    )?;
    let ret_pos = inventory
        .get_stock_position(db, &manager, 1, plain_item, return_loc)
        .await?;
    check(
        "RETURNS stock is 2",
        inventory
            .same_quantity(db, &manager, 1, &ret_pos.quantity, "2")
            .await?,
    )?;
    let tx1_id = retried["record"]["transaction_id"].as_i64().unwrap();
    {
        let c = db.get().await?;
        let row = c
            .query_one(
                "SELECT ce.unit_cost::text, ce.extended_cost::text, e.payload->>'counterpart_role', e.payload->>'movement_kind' \
                 FROM factory_inventory_cost_entries ce \
                 JOIN base_events e ON e.event_key = ('cost_entry:' || ce.id::text) \
                 WHERE ce.transaction_id=$1",
                &[&tx1_id],
            )
            .await?;
        check(
            "valued at delivery deduction cost 12.50 -> 25.00 with COGS counterpart",
            row.get::<_, String>(0).starts_with("12.5")
                && row.get::<_, String>(1).starts_with("25")
                && row.get::<_, String>(2) == "cost_of_goods_sold"
                && row.get::<_, String>(3) == "sales_return",
        )?;
    }
    db.release();

    // 3. Duplicate event idempotency -> no second row or movement.
    publish(
        &boundary,
        db,
        &events,
        &admin,
        "commerce/sales.return_received",
        "return:601",
        "return:601:revision:1:received:line:1:dup",
        &return_payload(
            601,
            "RET-601",
            501,
            "SO-501",
            Some(prod_plain),
            "2",
            json!({"product_code": "FG-PLAIN"}),
        ),
    )
    .await?;
    wait_event_ack(db, "return:601:revision:1:received:line:1:dup").await?;
    let ret_pos2 = inventory
        .get_stock_position(db, &manager, 1, plain_item, return_loc)
        .await?;
    check(
        "duplicate return idempotent",
        inventory
            .same_quantity(db, &manager, 1, &ret_pos2.quantity, "2")
            .await?,
    )?;

    // 4. Service line (product_id null) -> acked cleanly.
    let svc_key = "return:602:revision:1:received:line:1";
    publish(
        &boundary,
        db,
        &events,
        &admin,
        "commerce/sales.return_received",
        "return:602",
        svc_key,
        &return_payload(602, "RET-602", 501, "SO-501", None, "1", json!({})),
    )
    .await?;
    wait_event_ack(db, svc_key).await?;
    check("service return line acknowledged", true)?;

    // 5. A bought-in sale from before this upgrade has no deduction: its return
    // is held, and neither retry nor location choice restocks it or posts COGS.
    let old_key = "return:603:revision:1:received:line:1";
    let cost_entries = "SELECT count(*) FROM factory_inventory_cost_entries";
    let before: i64 = db.get().await?.query_one(cost_entries, &[]).await?.get(0);
    db.release();
    publish(
        &boundary,
        db,
        &events,
        &admin,
        "commerce/sales.return_received",
        "return:603",
        old_key,
        &return_payload(
            603,
            "RET-603",
            502,
            "SO-502",
            Some(prod_plain),
            "1",
            json!({"product_code": "FG-PLAIN"}),
        ),
    )
    .await?;
    let (old_id, old_status, old_tx) = wait_return_settled(db, old_key).await?;
    let held = inventory.get_sales_return(db, &manager, 1, old_id).await?;
    check(
        "return of a never-deducted sale is held with what to do",
        old_status == "exception"
            && old_tx.is_none()
            && held.exception_code.as_deref() == Some("not_deducted")
            && held
                .exception_message
                .as_deref()
                .is_some_and(|m| m.contains("dismiss this return")),
    )?;
    let forced = inventory
        .retry_sales_return(
            db,
            &manager,
            1,
            old_id,
            &ResolveSalesReturn {
                item_id: Some(plain_item),
                location_id: Some(return_loc),
                ..ResolveSalesReturn::default()
            },
        )
        .await;
    check(
        "retry cannot restock a never-deducted sale",
        forced.is_err(),
    )?;
    let after: i64 = db.get().await?.query_one(cost_entries, &[]).await?.get(0);
    db.release();
    let main_pos = inventory
        .get_stock_position(db, &manager, 1, plain_item, main_loc)
        .await?;
    let ret_pos = inventory
        .get_stock_position(db, &manager, 1, plain_item, return_loc)
        .await?;
    check(
        "never-deducted return leaves stock and COGS unchanged",
        before == after
            && inventory
                .same_quantity(db, &manager, 1, &main_pos.quantity, "6")
                .await?
            && inventory
                .same_quantity(db, &manager, 1, &ret_pos.quantity, "2")
                .await?,
    )?;
    inventory
        .acknowledge_sales_return(db, &manager, 1, old_id, "Sold before stock was deducted")
        .await?;

    // 5b. Lot-tracked material WITH delivery deduction (LOT-A deducted automatically) -> return reverses into LOT-A!
    let lot_del_key = "delivery:503:revision:1:delivered:line:1";
    publish(
        &boundary,
        db,
        &events,
        &admin,
        "commerce/sales.delivery_delivered",
        "delivery:503",
        lot_del_key,
        &json!({
            "company_id": 1,
            "delivery_id": 503,
            "delivery_number": "DEL-503",
            "revision": 1,
            "status": "delivered",
            "order_id": 503,
            "order_number": "SO-503",
            "order_revision": 1,
            "part_index": 1,
            "part_count": 1,
            "lines": [{
                "line_number": 1,
                "order_line_number": 1,
                "product_id": prod_lot,
                "product_code": "FG-LOT",
                "description": "Lot finished good",
                "unit": "each",
                "ordered_quantity": "3",
                "quantity": "3"
            }]
        }),
    )
    .await?;
    let lot_del_tx = wait_delivery_posted(db, lot_del_key).await?;
    check("lot-tracked delivery deducted 3 from LOT-A", lot_del_tx > 0)?;
    let lot_ret_key = "return:605:revision:1:received:line:1";
    publish(
        &boundary,
        db,
        &events,
        &admin,
        "commerce/sales.return_received",
        "return:605",
        lot_ret_key,
        &return_payload(
            605,
            "RET-605",
            503,
            "SO-503",
            Some(prod_lot),
            "1",
            json!({}),
        ),
    )
    .await?;
    let (_, lot_ret_status, lot_ret_tx) = wait_return_settled(db, lot_ret_key).await?;
    check(
        "return against lot-deducted order settles automatically",
        lot_ret_status == "posted" && lot_ret_tx.is_some(),
    )?;
    {
        let c = db.get().await?;
        let r = c
            .query_one(
                "SELECT sr.resolved_lot_code, sr.delivery_transaction_id, t.kind \
                 FROM factory_inventory_sales_returns sr \
                 JOIN factory_inventory_transactions t ON t.id = sr.transaction_id \
                 WHERE sr.event_key = $1",
                &[&lot_ret_key],
            )
            .await?;
        check(
            "return traces LOT-A back to delivery deduction via correction",
            r.get::<_, Option<String>>(0).as_deref() == Some("LOT-A")
                && r.get::<_, Option<i64>>(1) == Some(lot_del_tx)
                && r.get::<_, String>(2) == "correction",
        )?;
    }
    db.release();

    // 5c. Delivery mixing LOT-A and unidentified stock -> LOT-A never takes back more than it gave.
    inventory
        .record_receipt(
            db,
            &manager,
            1,
            &PostingRequest {
                request_id: "seed-lot-unidentified".into(),
                evidence: "Seed unidentified".into(),
                lines: vec![StockLine {
                    item_id: lot_item,
                    location_id: Some(main_loc),
                    quantity: Decimal::from(5),
                    unit_cost: Some(Decimal::from(25)),
                    observation: bilibi_factory_inventory::Observation::Declared,
                    ..StockLine::default()
                }],
                ..PostingRequest::default()
            },
        )
        .await?;
    let mixed_del_key = "delivery:504:revision:1:delivered:line:1";
    publish(
        &boundary,
        db,
        &events,
        &admin,
        "commerce/sales.delivery_delivered",
        "delivery:504",
        mixed_del_key,
        &json!({
            "company_id": 1,
            "delivery_id": 504,
            "delivery_number": "DEL-504",
            "revision": 1,
            "status": "delivered",
            "order_id": 504,
            "order_number": "SO-504",
            "order_revision": 1,
            "part_index": 1,
            "part_count": 1,
            "lines": [{
                "line_number": 1,
                "order_line_number": 1,
                "product_id": prod_lot,
                "product_code": "FG-LOT",
                "description": "Lot finished good",
                "unit": "each",
                "ordered_quantity": "4",
                "quantity": "4"
            }]
        }),
    )
    .await?;
    wait_delivery_posted(db, mixed_del_key).await?;
    for (return_id, number, quantity, lot) in [
        (606, "RET-606", "1", "LOT-A"),
        (607, "RET-607", "2", "RET-RET-607-1"),
        (608, "RET-608", "1", "LOT-A"),
    ] {
        let key = format!("return:{return_id}:revision:1:received:line:1");
        publish(
            &boundary,
            db,
            &events,
            &admin,
            "commerce/sales.return_received",
            &format!("return:{return_id}"),
            &key,
            &return_payload(
                return_id,
                number,
                504,
                "SO-504",
                Some(prod_lot),
                quantity,
                json!({}),
            ),
        )
        .await?;
        let (_, status, _) = wait_return_settled(db, &key).await?;
        let resolved: Option<String> = db
            .get()
            .await?
            .query_one(
                "SELECT resolved_lot_code FROM factory_inventory_sales_returns WHERE event_key=$1",
                &[&key],
            )
            .await?
            .get(0);
        db.release();
        check(
            &format!("mixed delivery return of {quantity} goes to {lot}"),
            status == "posted" && resolved.as_deref() == Some(lot),
        )?;
    }

    // 6. Damaged goods flag holds as exception, then resolves into SCRAP.
    let dmg_key = "return:604:revision:1:received:line:1";
    publish(
        &boundary,
        db,
        &events,
        &admin,
        "commerce/sales.return_received",
        "return:604",
        dmg_key,
        &return_payload(
            604,
            "RET-604",
            501,
            "SO-501",
            Some(prod_plain),
            "1",
            json!({"product_code": "FG-PLAIN", "damaged": true}),
        ),
    )
    .await?;
    let (dmg_id, dmg_status, _) = wait_return_settled(db, dmg_key).await?;
    check("damaged flag holds as exception", dmg_status == "exception")?;
    let resolved = write_op(
        db,
        &app,
        &manager,
        "factory.inventory.sales_return.retry",
        json!({"company_id": 1, "sales_return_id": dmg_id, "location_id": scrap_loc}),
    )
    .await?;
    check(
        "damaged return resolved to SCRAP",
        resolved["record"]["status"] == "posted",
    )?;
    let scrap_pos = inventory
        .get_stock_position(db, &manager, 1, plain_item, scrap_loc)
        .await?;
    check(
        "SCRAP stock is 1",
        inventory
            .same_quantity(db, &manager, 1, &scrap_pos.quantity, "1")
            .await?,
    )?;

    // 6b. Order 506 has 1 posted and 100 still unposted: only 1 may come back.
    for (delivery_id, quantity) in [(506, "1"), (507, "100")] {
        let key = format!("delivery:{delivery_id}:revision:1:delivered:line:1");
        publish(
            &boundary,
            db,
            &events,
            &admin,
            "commerce/sales.delivery_delivered",
            &format!("delivery:{delivery_id}"),
            &key,
            &delivery_payload(delivery_id, 506, prod_plain, quantity),
        )
        .await?;
        if quantity == "1" {
            wait_delivery_posted(db, &key).await?;
        } else {
            wait_delivery_refused(db, &key, "insufficient_stock").await?;
        }
    }
    let mut partial = Vec::new();
    for (return_id, quantity, expected) in [
        (610, "2", "exception"),
        (611, "1", "posted"),
        (612, "1", "exception"),
    ] {
        let key = format!("return:{return_id}:revision:1:received:line:1");
        publish(
            &boundary,
            db,
            &events,
            &admin,
            "commerce/sales.return_received",
            &format!("return:{return_id}"),
            &key,
            &return_payload(
                return_id,
                &format!("RET-{return_id}"),
                506,
                "SO-506",
                Some(prod_plain),
                quantity,
                json!({"product_code": "FG-PLAIN"}),
            ),
        )
        .await?;
        let (id, status, _) = wait_return_settled(db, &key).await?;
        check(
            &format!("partly deducted order: return of {quantity} is {expected}"),
            status == expected,
        )?;
        partial.push(id);
    }
    let other_item = inventory
        .retry_sales_return(
            db,
            &manager,
            1,
            partial[2],
            &ResolveSalesReturn {
                item_id: Some(lot_item),
                ..ResolveSalesReturn::default()
            },
        )
        .await;
    check(
        "reviewer cannot choose an item not deducted",
        other_item.is_err(),
    )?;
    let ret_pos = inventory
        .get_stock_position(db, &manager, 1, plain_item, return_loc)
        .await?;
    check(
        "RETURNS gained only the deducted unit",
        inventory
            .same_quantity(db, &manager, 1, &ret_pos.quantity, "3")
            .await?,
    )?;

    // 6c. One order delivered two items for a product: the reviewer is told which.
    let defined_item = inventory
        .create_material(
            db,
            &manager,
            1,
            &NewItem {
                sku: "FG-DEFINED".into(),
                title: "Defined finished good".into(),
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
                request_id: "seed-defined".into(),
                evidence: "Seed defined".into(),
                lines: vec![StockLine {
                    item_id: defined_item,
                    location_id: Some(main_loc),
                    quantity: Decimal::from(1),
                    unit_cost: Some(Decimal::from(20)),
                    observation: bilibi_factory_inventory::Observation::Declared,
                    ..StockLine::default()
                }],
                ..PostingRequest::default()
            },
        )
        .await?;
    for delivery_id in [508, 509] {
        if delivery_id == 509 {
            definitions
                .create_definition(
                    db,
                    &manager,
                    1,
                    &NewDefinition {
                        product_id: prod_plain,
                        item_id: defined_item,
                    },
                )
                .await?;
        }
        let key = format!("delivery:{delivery_id}:revision:1:delivered:line:1");
        publish(
            &boundary,
            db,
            &events,
            &admin,
            "commerce/sales.delivery_delivered",
            &format!("delivery:{delivery_id}"),
            &key,
            &delivery_payload(delivery_id, 508, prod_plain, "1"),
        )
        .await?;
        wait_delivery_posted(db, &key).await?;
    }
    let two_key = "return:613:revision:1:received:line:1";
    publish(
        &boundary,
        db,
        &events,
        &admin,
        "commerce/sales.return_received",
        "return:613",
        two_key,
        &return_payload(
            613,
            "RET-613",
            508,
            "SO-508",
            Some(prod_plain),
            "1",
            json!({"product_code": "FG-PLAIN"}),
        ),
    )
    .await?;
    let (two_id, _, _) = wait_return_settled(db, two_key).await?;
    let two = inventory.get_sales_return(db, &manager, 1, two_id).await?;
    check(
        "two delivered items are named for the reviewer",
        two.exception_code.as_deref() == Some("item_unresolved")
            && two
                .exception_message
                .as_deref()
                .is_some_and(|m| m.contains("FG-DEFINED, FG-PLAIN")),
    )?;
    let chosen = inventory
        .retry_sales_return(
            db,
            &manager,
            1,
            two_id,
            &ResolveSalesReturn {
                item_id: Some(defined_item),
                ..ResolveSalesReturn::default()
            },
        )
        .await?;
    check(
        "reviewer chooses a delivered item",
        chosen.resolved_item_id == Some(defined_item) && chosen.transaction_id.is_some(),
    )?;

    // 7. Page /factory/stock?tab=return_exceptions renders cleanly.
    let page = app
        .services
        .get::<PageService<Scope, bilibi_database::Error>>("factory/inventory.pages")?;
    let path = HashMap::new();
    let query = HashMap::from([("tab".into(), "return_exceptions".into())]);
    let mut state = page
        .0
        .mount(PageRequest {
            db,
            operation: "stock",
            scope: Some(&manager),
            path: &path,
            query: &query,
            body: &[],
            framed: true,
        })
        .await?
        .ok_or("stock page not live")?;
    let html = state
        .update(LiveRequest {
            db,
            scope: &manager,
            credential: "",
            input: LiveInput::Refresh,
        })
        .await?
        .html;
    check(
        "return_exceptions tab renders Sales return location",
        html.contains("Sales return location") && html.contains("RETURNS"),
    )?;

    // 8. Full undo of sales issued from several lots.
    undo::run(
        db,
        &undo::Shop {
            boundary: &boundary,
            events: &events,
            inventory: &inventory,
            admin: &admin,
            manager: &manager,
            unit_id,
            main_loc,
            return_loc,
        },
    )
    .await?;

    let pack = inventory
        .create_unit(
            db,
            &manager,
            1,
            &NewUnit {
                code: "pack".into(),
                name: "Pack".into(),
            },
        )
        .await?
        .id;
    let case_unit = inventory
        .create_unit(
            db,
            &manager,
            1,
            &NewUnit {
                code: "undo-case".into(),
                name: "Case".into(),
            },
        )
        .await?
        .id;
    for (split, order_id, return_id, sku) in [
        (true, 550, 650, "FG-SPLIT-PACK"),
        (false, 552, 652, "FG-SINGLE"),
    ] {
        let (factor, lot_quantity, seed_rate) = if split {
            (
                Decimal::new(333_333_333_333, 12),
                Decimal::new(166_666_666_667, 12),
                Decimal::ZERO,
            )
        } else {
            (Decimal::from(2), Decimal::ONE, Decimal::from(2))
        };
        let (return_unit, returned_quantity, expected_native, first_cost, last_cost, average_cost) =
            if split {
                ("pack", "1", "0.166666666667", "0.01", "0.00", "0.03")
            } else {
                ("undo-case", "0.5", "1", "2", "2", "2")
            };
        let item = inventory
            .create_material(
                db,
                &manager,
                1,
                &NewItem {
                    sku: sku.into(),
                    title: "Lot-tracked return fixture".into(),
                    status: Some("active".into()),
                    currency_code: Some("MYR".into()),
                    ..NewItem::default()
                },
                unit_id,
                &MaterialTyping {
                    lot_tracked: true,
                    ..MaterialTyping::default()
                },
            )
            .await?
            .item_id;
        let product = {
            let client = db.get().await?;
            core_products::goods(
                &**client,
                manager.tenant(),
                sku,
                "Lot-tracked return fixture",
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
                    product_id: product,
                    item_id: item,
                },
            )
            .await?;
        inventory
            .define_conversion(db, &manager, 1, item, pack, factor)
            .await?;
        if !split {
            inventory
                .define_conversion(db, &manager, 1, item, case_unit, Decimal::from(4))
                .await?;
        }
        inventory
            .record_receipt(
                db,
                &manager,
                1,
                &PostingRequest {
                    request_id: format!("seed-two-lots-{order_id}"),
                    evidence: "Seed two lots".into(),
                    lines: ["LOT-B", "LOT-C"]
                        .into_iter()
                        .map(|code| StockLine {
                            item_id: item,
                            location_id: Some(main_loc),
                            quantity: lot_quantity,
                            observation: bilibi_factory_inventory::Observation::Declared,
                            unit_cost: Some(seed_rate),
                            identity: Some(NewIdentity {
                                kind: IdentityKind::Lot,
                                code: code.into(),
                                dimensions: Default::default(),
                            }),
                            ..StockLine::default()
                        })
                        .collect(),
                    ..PostingRequest::default()
                },
            )
            .await?;

        let delayed_return_id = if split {
            None
        } else {
            let key = format!("return:{return_id}:revision:1:received:line:1");
            publish(
                &boundary,
                db,
                &events,
                &admin,
                "commerce/sales.return_received",
                &format!("return:{return_id}"),
                &key,
                &return_payload(
                    return_id,
                    &format!("RET-{return_id}"),
                    order_id,
                    &format!("SO-{order_id}"),
                    Some(product),
                    returned_quantity,
                    json!({"unit": return_unit, "product_code": sku}),
                ),
            )
            .await?;
            let (id, status, movement) = wait_return_settled(db, &key).await?;
            check(
                "return waits for its delivery deduction",
                status == "exception" && movement.is_none(),
            )?;
            Some(id)
        };
        let allocations = if split {
            vec![
                (
                    order_id,
                    "0.5",
                    json!([{"lot_code":"LOT-B","quantity":"0.5"}]),
                ),
                (
                    order_id + 1,
                    "0.5",
                    json!([{"lot_code":"LOT-C","quantity":"0.5"}]),
                ),
            ]
        } else {
            vec![(
                order_id,
                "1",
                json!([
                    {"lot_code":"LOT-B","quantity":"0.5"},
                    {"lot_code":"LOT-C","quantity":"0.5"}
                ]),
            )]
        };
        let mut issues = Vec::new();
        let part_count = allocations.len();
        for (part, (delivery_id, quantity, lots)) in allocations.into_iter().enumerate() {
            let key = format!("delivery:{delivery_id}:revision:1:delivered:line:1");
            let mut delivery = delivery_payload(delivery_id, order_id, product, quantity);
            delivery["part_index"] = json!(part + 1);
            delivery["part_count"] = json!(part_count);
            delivery["lines"][0]["unit"] = json!("pack");
            delivery["lines"][0]["product_code"] = json!(sku);
            delivery["lines"][0]["lots"] = lots;
            publish(
                &boundary,
                db,
                &events,
                &admin,
                "commerce/sales.delivery_delivered",
                &format!("delivery:{delivery_id}"),
                &key,
                &delivery,
            )
            .await?;
            issues.push(wait_delivery_posted(db, &key).await?);
        }
        if split {
            inventory
                .record_receipt(
                    db,
                    &manager,
                    1,
                    &PostingRequest {
                        request_id: "revalue-two-lots".into(),
                        evidence: "Same-day receipt revalues earlier issues".into(),
                        lines: vec![StockLine {
                            item_id: item,
                            location_id: Some(main_loc),
                            quantity: Decimal::new(1, 12),
                            extended_cost: Some(Decimal::new(1, 2)),
                            identity: Some(NewIdentity {
                                kind: IdentityKind::Lot,
                                code: "LOT-D".into(),
                                dimensions: Default::default(),
                            }),
                            ..StockLine::default()
                        }],
                        ..PostingRequest::default()
                    },
                )
                .await?;
            inventory
                .define_conversion(db, &manager, 1, item, pack, Decimal::ONE)
                .await?;
        }

        for (return_id, quantity, expected_status) in [
            (return_id, returned_quantity, "posted"),
            (return_id + 1, "0.0001", "exception"),
        ] {
            let id = if let Some(id) = delayed_return_id.filter(|_| expected_status == "posted") {
                inventory
                    .retry_sales_return(db, &manager, 1, id, &ResolveSalesReturn::default())
                    .await?;
                id
            } else {
                let key = format!("return:{return_id}:revision:1:received:line:1");
                publish(
                    &boundary,
                    db,
                    &events,
                    &admin,
                    "commerce/sales.return_received",
                    &format!("return:{return_id}"),
                    &key,
                    &return_payload(
                        return_id,
                        &format!("RET-{return_id}"),
                        order_id,
                        &format!("SO-{order_id}"),
                        Some(product),
                        quantity,
                        json!({"unit": return_unit, "product_code": sku}),
                    ),
                )
                .await?;
                let (id, status, _) = wait_return_settled(db, &key).await?;
                check(
                    "return respects the original deduction cap",
                    status == expected_status,
                )?;
                id
            };
            if expected_status != "posted" {
                continue;
            }

            // The same-day receipt adds one cent to the pool. Replay charges it
            // to the first half-pack. At the common rate each half-pack rounds to a cent.
            let restored: bool = db.get().await?.query_one(
                "WITH actual AS (
                     SELECT i.code, t.corrects_transaction_id AS parent, e.location_id,
                            e.recorded_quantity, e.native_quantity, e.recorded_unit_id,
                            v.version, c.extended_cost
                     FROM factory_inventory_transactions t
                     JOIN factory_inventory_transaction_entries e ON e.transaction_id=t.id AND e.role='stock'
                     LEFT JOIN factory_inventory_identities i ON i.id=e.identity_id
                     LEFT JOIN factory_inventory_unit_conversions v ON v.id=e.conversion_id
                     LEFT JOIN factory_inventory_cost_entries c
                       ON c.transaction_entry_id=e.id AND c.entry_kind='posting'
                     WHERE t.sales_return_id=$1
                 ), expected AS (
                     SELECT 'LOT-B' AS code, $2::bigint AS parent, $4::bigint AS location_id,
                            0.5 AS recorded_quantity, $6::text::numeric AS native_quantity,
                            $5::bigint AS recorded_unit_id, 1 AS version, $7::text::numeric AS extended_cost
                     UNION ALL SELECT 'LOT-C', $3, $4, 0.5, $6::text::numeric, $5, 1, $8::text::numeric
                 )
                 SELECT NOT EXISTS (TABLE actual EXCEPT ALL TABLE expected)
                    AND NOT EXISTS (TABLE expected EXCEPT ALL TABLE actual)
                    AND (SELECT count(*)=$9 AND bool_and(t.kind='correction' AND t.effective_at=GREATEST(
                             sr.occurred_at, (SELECT max(src.effective_at)
                             FROM factory_inventory_transactions src WHERE src.id IN ($2,$3))))
                         FROM factory_inventory_transactions t
                         JOIN factory_inventory_sales_returns sr ON sr.id=t.sales_return_id
                         WHERE sr.id=$1)
                    AND (SELECT identity_id IS NULL AND resolved_lot_code IS NULL
                                AND delivery_transaction_id IS NOT DISTINCT FROM
                                    CASE WHEN $2=$3 THEN $2 ELSE NULL END
                                AND resolved_unit_cost=$10::text::numeric
                         FROM factory_inventory_sales_returns WHERE id=$1)",
                &[
                    &id, &issues[0], &issues[issues.len() - 1], &return_loc, &pack,
                    &expected_native, &first_cost, &last_cost, &(part_count as i64), &average_cost,
                ],
            ).await?.get(0);
            db.release();
            check(
                "full undo restores exactly both lots with their booked costs and source deliveries",
                restored,
            )?;
            if split {
                // Recreate pre-016 rows only in this disposable fixture. The
                // trigger change rolls back with the data if setup fails.
                let tx = db.get_mut().await?.transaction().await?;
                tx.batch_execute("ALTER TABLE factory_inventory_transactions DISABLE TRIGGER factory_inventory_transactions_append_only").await?;
                let mut expected: Vec<i64> = tx
                    .query(
                        "UPDATE factory_inventory_transactions SET sales_return_id=NULL
                         WHERE tenant_id=1 AND company_id=1 AND sales_return_id=$1 RETURNING id",
                        &[&id],
                    )
                    .await?
                    .iter()
                    .map(|row| row.get(0))
                    .collect();
                tx.batch_execute("ALTER TABLE factory_inventory_transactions ENABLE TRIGGER factory_inventory_transactions_append_only").await?;
                tx.commit().await?;
                db.release();
                expected.sort_unstable();
                let legacy = inventory.get_sales_return(db, &manager, 1, id).await?;
                check(
                    "legacy split return lists both corrections",
                    expected.len() == 2 && legacy.transaction_ids == expected,
                )?;
            }
        }
    }

    let _ = shutdown.send(true);
    let _ = worker.await;
    Ok(())
}
