//! XP1 live-facade walkthrough: production orders, live and imported
//! operation completion posted atomically through the Inventory posting
//! authority, material hold rules and overrides. Run once on a freshly
//! migrated disposable database; it checks each runtime outcome and exits
//! nonzero on an unexpected one. No unit-test harness, product seeds, or
//! production entry point.
use bilibi_audit::RequestInfo;
use bilibi_authz::{
    grants::Grants, CapabilityDefinition, RoleDefinition, SystemAuthentication,
    SystemPrincipalDefinition, SystemScope, VocabularyContribution, VOCABULARY,
};
use bilibi_factory_inventory::{
    Decimal, IdentityKind, Inventory, MaterialTyping, NewIdentity, NewItem, NewLocation, NewUnit,
    PostingRequest, StockLine, UnitVariance, Variance,
};
use bilibi_factory_product_definition::{
    NewDefinition, NewResource, NewResourceType, ProductDefinition,
};
use bilibi_factory_production_execution::{
    Approver, Completion, HoldOverrideRequest, NewOrder, OrderKind, ProductionExecution, Source,
    WorkInstruction, WorkPlan,
};
use bilibi_tenancy::Scope;
use serde_json::json;
use std::{
    collections::BTreeMap,
    fmt::Debug,
    time::{Duration, SystemTime},
};

#[path = "core_products.rs"]
mod core_products;

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();
bilibi_walkthrough_fixture::inventory::submit! { bilibi_walkthrough_fixture::registry::Contribution::new(VOCABULARY,"factory.xp1.roles",bilibi_walkthrough_fixture::registry::Provenance {module:"base/authz",source:file!(),line:line!()}, &VocabularyContribution {
    domains:&[],verbs:&[],capabilities:&[] as &[CapabilityDefinition],system_principals:&[SystemPrincipalDefinition {name:"factory-import-fixture",capabilities:&["factory.production-execution.import"]}],
    roles:&[
        RoleDefinition {code:"manager",name:"manager",description:"Walkthrough fixture role",grant_all:false,capabilities:&["factory.production-execution.floor.view","factory.production-execution.configuration.view","factory.production-execution.configuration.manage","factory.product-definition.configuration.view","factory.product-definition.configuration.manage","products.view","factory.inventory.configuration.view","factory.inventory.configuration.manage", "factory.inventory.valuation.manage", "factory.inventory.catalog.manage", "factory.inventory.stock.post", "factory.inventory.valuation.view", "factory.inventory.production.post", "factory.production-execution.operation.complete","commerce.inventory.item.create","commerce.inventory.item.view"]},
        RoleDefinition {code:"viewer",name:"viewer",description:"Walkthrough fixture role",grant_all:false,capabilities:&["factory.production-execution.floor.view"]},
    ],
}) }

type Error = Box<dyn std::error::Error>;
fn refusal<T: Debug, E: std::error::Error + 'static>(
    label: &str,
    value: Result<T, E>,
    expected: &str,
) -> Result<(), Error> {
    match value {
        Err(error) => {
            let reason = (&error as &dyn std::error::Error)
                .downcast_ref::<tokio_postgres::Error>()
                .and_then(|error| error.as_db_error())
                .map_or_else(|| error.to_string(), |db| db.message().to_owned());
            if reason.contains(expected) {
                println!("{label}: refused ({reason})");
                return Ok(());
            }
            Err(format!("{label}: expected {expected}, got {reason}").into())
        }
        Ok(value) => Err(format!("{label}: expected {expected}, got {value:?}").into()),
    }
}
fn verify(label: &str, correct: bool) -> Result<(), Error> {
    if !correct {
        return Err(format!("{label}: unexpected runtime result").into());
    }
    println!("{label}: verified");
    Ok(())
}
async fn login(
    db: &mut bilibi_database::Db,
    app: &bilibi_web::App,
    email: &str,
) -> Result<(Scope, String), Error> {
    let login = app
        .user
        .login(db, email, bilibi_walkthrough_fixture::PASSWORD)
        .await?;
    Ok((app.security.guard(db, &login.token).await?, login.token))
}
fn decimal(value: &str) -> Decimal {
    value.parse().expect("decimal")
}
fn line(item: i64, location: i64, quantity: &str) -> StockLine {
    StockLine {
        item_id: item,
        location_id: Some(location),
        quantity: decimal(quantity),
        ..Default::default()
    }
}
fn lot(code: &str) -> Option<NewIdentity> {
    Some(NewIdentity {
        kind: IdentityKind::Lot,
        code: code.into(),
        dimensions: BTreeMap::new(),
    })
}
fn ago(hours: u64) -> SystemTime {
    SystemTime::now() - Duration::from_secs(hours * 3600)
}
fn identity(transaction: &bilibi_factory_inventory::MaterialTransaction, index: usize) -> i64 {
    transaction
        .entries
        .iter()
        .filter(|entry| entry.role == "stock")
        .nth(index)
        .and_then(|entry| entry.identity_id)
        .expect("identified entry")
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
    let app = bilibi_web::App::new(&pool, "http://localhost:35591")?;
    let modules = bilibi_web::modules()?;
    bilibi_database::seeds::run(db, &modules, app.services.catalog()?, &app.services).await?;
    app.services
        .get::<Grants>("base/authz.grants")?
        .reconcile(db)
        .await?;
    let inventory = app
        .services
        .get::<Inventory>(bilibi_factory_inventory::SERVICE)?;
    let pd = app
        .services
        .get::<ProductDefinition>(bilibi_factory_product_definition::SERVICE)?;
    let pe = app
        .services
        .get::<ProductionExecution>(bilibi_factory_production_execution::SERVICE)?;
    // Work follows an explicit desk: the viewer works at company 1 by one.
    db.get()
        .await?
        .batch_execute(
            "INSERT INTO persons(id,tenant_id,name,code,kind,email) VALUES(4,1,'Lee Viewer','factory_viewer','human','lee@example.test') ON CONFLICT DO NOTHING;
             UPDATE users SET person_id=4 WHERE tenant_id=1 AND id=2 AND person_id IS NULL;
             INSERT INTO user_desks(tenant_id,user_id,company_id) SELECT 1,id,1 FROM users WHERE tenant_id=1 AND id=2 ON CONFLICT DO NOTHING;",
        )
        .await?;
    db.get().await?.batch_execute(
        "INSERT INTO persons(id,tenant_id,name,code,kind,email) VALUES(5,1,'Alex Admin','factory_admin','human','admin@example.test') ON CONFLICT DO NOTHING;
         UPDATE users SET person_id=5 WHERE tenant_id=1 AND id=4 AND person_id IS NULL;
         INSERT INTO user_desks(tenant_id,user_id,company_id) SELECT 1,id,1 FROM users WHERE tenant_id=1 AND id=4 ON CONFLICT DO NOTHING;",
    ).await?;
    let (manager, _) = login(db, &app, "manager@example.test").await?;
    let (viewer, _) = login(db, &app, "viewer@example.test").await?;
    let (staff, _) = login(db, &app, "staff@example.test").await?;
    let (admin, admin_token) = login(db, &app, "admin@example.test").await?;
    let (other, _) = login(db, &app, "manager@other.example.test").await?;
    // Observe committed owner writes on a connection outside their transactions.
    let client = bilibi_walkthrough_fixture::checking().await?;
    let count = |table: &'static str| {
        let client = &client;
        async move {
            client
                .query_one(&format!("SELECT count(*) FROM {table}"), &[])
                .await
                .map(|row| row.get::<_, i64>(0))
        }
    };
    if count("factory_production_orders").await? != 0 {
        return Err("use a fresh disposable database".into());
    }

    println!("== catalog and definitions");
    let kg = inventory
        .create_unit(
            db,
            &manager,
            1,
            &NewUnit {
                code: "kg".into(),
                name: "Kilogram".into(),
            },
        )
        .await?;
    let mut locations = Vec::new();
    for code in ["STORE", "FLOOR"] {
        locations.push(
            inventory
                .create_location(
                    db,
                    &manager,
                    1,
                    &NewLocation {
                        code: code.into(),
                        name: code.into(),
                        cost_center: None,
                    },
                )
                .await?
                .id,
        );
    }
    let (store, floor) = (locations[0], locations[1]);
    let mut items = BTreeMap::new();
    for sku in ["XP-HELD", "XP-FREE", "XP-PRODUCT", "XP-TRIM", "XP-RULE"] {
        let material = inventory
            .create_material(
                db,
                &manager,
                1,
                &NewItem {
                    sku: sku.into(),
                    title: sku.into(),
                    status: Some("active".into()),
                    currency_code: Some("MYR".into()),
                    ..Default::default()
                },
                kg.id,
                &MaterialTyping::default(),
            )
            .await?;
        items.insert(sku, material.item_id);
    }
    let (held, free, product_item, trim, rule) = (
        items["XP-HELD"],
        items["XP-FREE"],
        items["XP-PRODUCT"],
        items["XP-TRIM"],
        items["XP-RULE"],
    );
    let kind = pd
        .create_resource_type(
            db,
            &manager,
            1,
            &NewResourceType {
                code: "line".into(),
                name: "Line".into(),
                property_definitions: Vec::new(),
            },
        )
        .await?;
    let mut resources = Vec::new();
    for code in ["R1", "R2"] {
        resources.push(
            pd.create_resource(
                db,
                &manager,
                1,
                &NewResource {
                    code: code.into(),
                    name: code.into(),
                    resource_type_id: kind.id,
                    properties: Default::default(),
                },
            )
            .await?
            .id,
        );
    }
    let (r1, r2) = (resources[0], resources[1]);
    let product = pd
        .create_definition(
            db,
            &manager,
            1,
            &NewDefinition {
                product_id: core_products::goods(&**client, manager.tenant(), "P-1", "Product one")
                    .await?,
                item_id: product_item,
            },
        )
        .await?;
    pd.publish_formula(db,
        &manager,
        1,
        product.product_id,
        &json!({"lines":[
            {"item_id":held,"unit_id":kg.id,"role":"input","quantity":"10","material_hold_rule":{"hours":2}},
            {"item_id":free,"unit_id":kg.id,"role":"input","quantity":"5"},
            {"item_id":product_item,"unit_id":kg.id,"role":"output","quantity":"14"},
            {"item_id":trim,"unit_id":kg.id,"role":"output","quantity":"1"},
            {"item_id":held,"unit_id":kg.id,"role":"output","quantity":"1"}
        ]}),
    )
    .await?;
    pd.publish_routing(db,
        &manager,
        1,
        product.product_id,
        &json!({"operations":[
            {"code":"fails","sequence":3,"inputs":[free],"outputs":[trim],"allowed_resource_ids":[r1]},
            {"code":"blend","sequence":1,"inputs":[held,free],"outputs":[product_item,trim],"allowed_resource_ids":[r1]},
            {"code":"make","sequence":2,"inputs":[],"outputs":[product_item,held],"allowed_resource_ids":[r1,r2]}
        ]}),
    )
    .await?;
    // A second product whose input carries a hold rule without hours, and a
    // third whose routing-level rule only names the item.
    let rule_product_item = items["XP-TRIM"];
    let _ = rule_product_item;
    let bad = pd
        .create_definition(
            db,
            &manager,
            1,
            &NewDefinition {
                product_id: core_products::goods(
                    &**client,
                    manager.tenant(),
                    "P-RULE",
                    "Rule product",
                )
                .await?,
                item_id: rule,
            },
        )
        .await?;
    refusal(
        "an invalid hold rule is refused when publishing a formula",
        pd.publish_formula(
            db,
            &manager,
            1,
            bad.product_id,
            &json!({"lines":[
                {"item_id":free,"unit_id":kg.id,"role":"input","quantity":"1"},
                {"item_id":rule,"unit_id":kg.id,"role":"output","quantity":"1"}
            ],"process_config":{"material_hold_rules":{free.to_string():{"hours":0}}}}),
        )
        .await,
        "Invalid process config",
    )?;

    println!("== stock to produce from");
    let receive = async |db: &mut bilibi_database::Db, id: &str, item, code: &str, at| {
        let request = PostingRequest {
            request_id: id.into(),
            evidence: "walkthrough receipt".into(),
            effective_at: Some(at),
            lines: vec![StockLine {
                identity: lot(code),
                ..line(item, store, "100")
            }],
            ..Default::default()
        };
        inventory.record_receipt(db, &manager, 1, &request).await
    };
    let fresh = identity(
        &receive(db, "rc-held-fresh", held, "HELD-FRESH", ago(1)).await?,
        0,
    );
    let aged = identity(
        &receive(db, "rc-held-aged", held, "HELD-AGED", ago(3)).await?,
        0,
    );
    let aged_2 = identity(
        &receive(db, "rc-held-aged-2", held, "HELD-AGED-2", ago(3)).await?,
        0,
    );
    let aged_3 = identity(
        &receive(db, "rc-held-aged-3", held, "HELD-AGED-3", ago(3)).await?,
        0,
    );
    let free_lot = identity(&receive(db, "rc-free", free, "FREE-1", ago(1)).await?, 0);

    println!("== orders");
    let new_order = NewOrder {
        work_plan: WorkPlan {
            target_quantity: Some("14.25".into()),
            target_unit_id: Some(kg.id),
            due_on: Some("2026-12-02".into()),
            instructions: vec![WorkInstruction {
                operation: "blend".into(),
                instructions: format!(
                    "{}\nFinal checkpoint: verify the final material identification.",
                    "Record the inspection result and compare it with the assembly sheet.\n"
                        .repeat(35)
                ),
            }],
            ..WorkPlan::default()
        },
        code: "ORD-1".into(),
        kind: OrderKind::Order,
        product_id: Some(product.product_id),
        formula_version: Some(1),
        routing_version: Some(1),
        demand_ref: Some("demand-7".into()),
        ..NewOrder::default()
    };
    let order = pe.create_order(db, &manager, 1, &new_order).await?;
    verify(
        "order keeps its exact revisions and demand reference",
        order.code == "ORD-1"
            && order.kind == OrderKind::Order
            && (order.formula_version, order.routing_version) == (Some(1), Some(1))
            && order.demand_ref.as_deref() == Some("demand-7")
            && pe.get_order(db, &viewer, 1, order.id).await? == order,
    )?;
    if let Ok(folder) = std::env::var("FACTORY_TRAVELLER_PROOF_DIR") {
        traveller_proof::run(
            db,
            &app,
            &admin,
            &manager,
            &viewer,
            &other,
            &order,
            std::path::Path::new(&folder),
        )
        .await?;
        return Ok(());
    }
    let batch = pe
        .create_order(
            db,
            &manager,
            1,
            &NewOrder {
                work_plan: Default::default(),
                code: "BATCH-1".into(),
                kind: OrderKind::Batch,
                demand_ref: None,
                ..new_order.clone()
            },
        )
        .await?;
    verify(
        "orders list newest first",
        pe.list_orders(db, &viewer, 1, None)
            .await?
            .iter()
            .map(|o| o.id)
            .collect::<Vec<_>>()
            == [batch.id, order.id],
    )?;
    refusal(
        "duplicate order code",
        pe.create_order(db, &manager, 1, &new_order).await,
        "Code has already been taken",
    )?;
    refusal(
        "blank order code",
        pe.create_order(
            db,
            &manager,
            1,
            &NewOrder {
                work_plan: Default::default(),
                code: " ".into(),
                ..new_order.clone()
            },
        )
        .await,
        "Code can't be blank",
    )?;
    refusal(
        "unpublished revision",
        pe.create_order(
            db,
            &manager,
            1,
            &NewOrder {
                work_plan: Default::default(),
                code: "ORD-X".into(),
                formula_version: Some(9),
                ..new_order.clone()
            },
        )
        .await,
        "Formula revision not found",
    )?;
    refusal(
        "order creation without the manage capability",
        pe.create_order(
            db,
            &viewer,
            1,
            &NewOrder {
                work_plan: Default::default(),
                code: "ORD-V".into(),
                ..new_order.clone()
            },
        )
        .await,
        "Access denied",
    )?;
    refusal(
        "reading without the view capability",
        pe.get_order(db, &staff, 1, order.id).await,
        "Access denied",
    )?;
    refusal(
        "another tenant's company",
        pe.get_order(db, &other, 1, order.id).await,
        "Not found",
    )?;
    refusal(
        "an order that is not there",
        pe.get_order(db, &manager, 1, 9999).await,
        "Order not found",
    )?;

    println!("== live completion");
    let (started, completed) = (ago(1), SystemTime::now() - Duration::from_secs(60));
    let blend = |request_id: &str, held_lot: i64| Completion {
        request_id: request_id.into(),
        operation_code: "blend".into(),
        resource_id: Some(r1),
        operator_type: "user".into(),
        operator_id: 1,
        started_at: started,
        completed_at: completed,
        evidence: "work order 1".into(),
        inputs: vec![
            StockLine {
                identity_id: Some(held_lot),
                ..line(held, store, "10")
            },
            StockLine {
                identity_id: Some(free_lot),
                ..line(free, store, "5")
            },
        ],
        outputs: vec![
            StockLine {
                identity: lot(&format!("P-{request_id}")),
                ..line(product_item, floor, "14")
            },
            StockLine {
                identity: lot(&format!("T-{request_id}")),
                ..line(trim, floor, "1")
            },
        ],
        variance: None,
        hold_override: None,
    };
    refusal(
        "live completion on a Created order is refused",
        pe.complete_operation(
            db,
            &manager,
            1,
            order.id,
            Source::Live,
            &blend("run-1", aged),
        )
        .await,
        "Order is not started",
    )?;
    pe.release_order(db, &manager, 1, order.id, Some(1)).await?;
    refusal(
        "live completion on a Released order is refused",
        pe.complete_operation(
            db,
            &manager,
            1,
            order.id,
            Source::Live,
            &blend("run-1", aged),
        )
        .await,
        "Order is not started",
    )?;
    pe.start_order(db, &manager, 1, order.id, Some(2)).await?;
    let first = pe
        .complete_operation(
            db,
            &manager,
            1,
            order.id,
            Source::Live,
            &blend("run-1", aged),
        )
        .await?;
    let posted = inventory
        .get_transaction(db, &manager, 1, first.inventory_transaction_id)
        .await?;
    verify(
        "a transform posted by Production Execution with the run's context",
        posted.kind == "transform"
            && posted.posting_authority.as_deref() == Some("factory/production_execution")
            && posted.request_id == "pe:run-1"
            && posted
                .context
                .get("operation_execution")
                .map(String::as_str)
                == Some("run-1")
            && posted.context.get("order_or_batch").map(String::as_str) == Some("ORD-1")
            && posted.context.get("work_centre").map(String::as_str) == Some("R1"),
    )?;
    verify(
        "the execution keeps the order's revisions and its inventory transaction",
        first.order_id == order.id
            && first.source == Source::Live
            && (first.formula_version, first.routing_version) == (Some(1), Some(1))
            && first.inputs.len() == 2
            && first.outputs.len() == 2
            && pe.get_execution(db, &viewer, 1, first.id).await?.id == first.id,
    )?;
    verify(
        "the stock moved: 10 of the held material drawn, product at the floor",
        inventory
            .get_stock_position(db, &manager, 1, held, store)
            .await?
            .quantity
            .starts_with("390")
            && inventory
                .get_stock_position(db, &manager, 1, product_item, floor)
                .await?
                .quantity
                .starts_with("14"),
    )?;
    let retried = pe
        .complete_operation(
            db,
            &manager,
            1,
            order.id,
            Source::Live,
            &blend("run-1", aged),
        )
        .await?;
    verify(
        "an identical retry returns the original and posts nothing more",
        retried.id == first.id
            && count("factory_operation_executions").await? == 1
            && inventory
                .list_transactions(db, &manager, 1, Some(product_item), None, None)
                .await?
                .len()
                == 1,
    )?;
    refusal(
        "the same request id with different content",
        pe.complete_operation(
            db,
            &manager,
            1,
            order.id,
            Source::Live,
            &Completion {
                evidence: "changed".into(),
                ..blend("run-1", aged)
            },
        )
        .await,
        "This was already sent with different details. Reload and try again.",
    )?;
    let race = blend("run-race", aged_2);
    let (a, b) = {
        let attempt = || {
            let owner = pe.clone();
            let scope = manager.clone();
            let request = race.clone();
            let order_id = order.id;
            move |mut db| async move {
                owner
                    .complete_operation(&mut db, &scope, 1, order_id, Source::Live, &request)
                    .await
            }
        };
        bilibi_walkthrough_fixture::race(&pool, attempt(), attempt()).await?
    };
    let (a, b) = (a?, b?);
    verify(
        "concurrent identical retries record one execution",
        a.id == b.id && count("factory_operation_executions").await? == 2,
    )?;
    let listed = pe.list_executions(db, &viewer, 1, order.id, None).await?;
    verify(
        "executions list most recently completed first",
        listed.len() == 2 && listed[0].completed_at >= listed[1].completed_at,
    )?;
    let made = pe
        .complete_operation(
            db,
            &manager,
            1,
            order.id,
            Source::Live,
            &Completion {
                request_id: "run-make".into(),
                operation_code: "make".into(),
                resource_id: Some(r2),
                inputs: vec![],
                outputs: vec![StockLine {
                    identity: lot("P-make"),
                    ..line(product_item, floor, "3")
                }],
                ..blend("run-make", aged)
            },
        )
        .await?;
    verify(
        "an outputs-only completion posts an output",
        inventory
            .get_transaction(db, &manager, 1, made.inventory_transaction_id)
            .await?
            .kind
            == "output",
    )?;
    let drawn = pe
        .complete_operation(
            db,
            &manager,
            1,
            order.id,
            Source::Live,
            &Completion {
                request_id: "run-draw".into(),
                outputs: vec![],
                inputs: vec![StockLine {
                    identity_id: Some(free_lot),
                    ..line(free, store, "1")
                }],
                operation_code: "fails".into(),
                ..blend("run-draw", aged)
            },
        )
        .await?;
    verify(
        "an inputs-only completion posts a production consumption",
        inventory
            .get_transaction(db, &manager, 1, drawn.inventory_transaction_id)
            .await?
            .kind
            == "consumption",
    )?;
    let mixed = pe
        .complete_operation(
            db,
            &manager,
            1,
            order.id,
            Source::Live,
            &Completion {
                request_id: "run-variance".into(),
                inputs: vec![
                    StockLine {
                        identity_id: Some(aged_3),
                        ..line(held, store, "10")
                    },
                    StockLine {
                        identity_id: Some(free_lot),
                        ..line(free, store, "5")
                    },
                ],
                outputs: vec![
                    StockLine {
                        identity: lot("P-var"),
                        ..line(product_item, floor, "13")
                    },
                    StockLine {
                        identity: lot("T-var"),
                        ..line(trim, floor, "1")
                    },
                ],
                variance: Some(Variance::Units(vec![UnitVariance {
                    unit_id: kg.id,
                    evidence: "scale drift".into(),
                    reconciliation_basis: "weighed".into(),
                }])),
                ..blend("run-variance", aged)
            },
        )
        .await?;
    let balance = inventory
        .get_transaction_balance(db, &manager, 1, mixed.inventory_transaction_id)
        .await?;
    verify(
        "a short run records its variance through Inventory",
        balance
            .per_unit
            .iter()
            .any(|unit| unit.variance.starts_with('-') || unit.variance.starts_with('1')),
    )?;
    refusal(
        "evidence for a unit with no difference is named beside the real one",
        pe.complete_operation(
            db,
            &manager,
            1,
            order.id,
            Source::Live,
            &Completion {
                request_id: "run-extra-variance".into(),
                inputs: vec![
                    StockLine {
                        identity_id: Some(aged_3),
                        ..line(held, store, "10")
                    },
                    StockLine {
                        identity_id: Some(free_lot),
                        ..line(free, store, "5")
                    },
                ],
                outputs: vec![
                    StockLine {
                        identity: lot("P-extra"),
                        ..line(product_item, floor, "13")
                    },
                    StockLine {
                        identity: lot("T-extra"),
                        ..line(trim, floor, "1")
                    },
                ],
                variance: Some(Variance::Units(vec![
                    UnitVariance {
                        unit_id: kg.id,
                        evidence: "scale drift".into(),
                        reconciliation_basis: "weighed".into(),
                    },
                    UnitVariance {
                        unit_id: 9999,
                        evidence: "unused".into(),
                        reconciliation_basis: "none".into(),
                    },
                ])),
                ..blend("run-extra-variance", aged)
            },
        )
        .await,
        "unit 9999 has no difference",
    )?;
    refusal(
        "an omitted operation item is named against the formula",
        pe.complete_operation(
            db,
            &manager,
            1,
            order.id,
            Source::Live,
            &Completion {
                request_id: "run-omitted".into(),
                inputs: vec![StockLine {
                    identity_id: Some(free_lot),
                    ..line(free, store, "5")
                }],
                outputs: vec![StockLine {
                    identity: lot("P-omitted"),
                    ..line(product_item, floor, "14")
                }],
                ..blend("run-omitted", aged)
            },
        )
        .await,
        &format!("item {held} input: recorded 0, formula 10"),
    )?;
    refusal(
        "a short run without variance evidence",
        pe.complete_operation(
            db,
            &manager,
            1,
            order.id,
            Source::Live,
            &Completion {
                request_id: "run-novariance".into(),
                outputs: vec![StockLine {
                    identity: lot("P-nv"),
                    ..line(product_item, floor, "13")
                }],
                ..blend("run-novariance", aged)
            },
        )
        .await,
        "Variance required",
    )?;

    // A formula that defines a cross-unit conversion explains its native-unit
    // difference: 500 g in and 0.4 kg out needs no hand-written variance.
    let g = inventory
        .create_unit(
            db,
            &manager,
            1,
            &NewUnit {
                code: "g".into(),
                name: "Gram".into(),
            },
        )
        .await?
        .id;
    let grams = inventory
        .define_conversion(db, &manager, 1, free, g, decimal("0.001"))
        .await?;
    let varout = inventory
        .create_material(
            db,
            &manager,
            1,
            &NewItem {
                sku: "XP-VAROUT".into(),
                title: "XP-VAROUT".into(),
                status: Some("active".into()),
                currency_code: Some("MYR".into()),
                ..Default::default()
            },
            kg.id,
            &MaterialTyping::default(),
        )
        .await?
        .item_id;
    let vari = pd
        .create_definition(
            db,
            &manager,
            1,
            &NewDefinition {
                product_id: core_products::goods(
                    &**client,
                    manager.tenant(),
                    "P-VAR",
                    "Variance product",
                )
                .await?,
                item_id: varout,
            },
        )
        .await?;
    pd.publish_formula(
        db,
        &manager,
        1,
        vari.product_id,
        &json!({"lines":[
        {"item_id":free,"unit_id":g,"role":"input","quantity":"500"},
        {"item_id":varout,"unit_id":kg.id,"role":"output","quantity":"0.4"}]}),
    )
    .await?;
    pd.publish_routing(db, &manager, 1, vari.product_id, &json!({"operations":[{"code":"weigh","sequence":1,"inputs":[free],"outputs":[varout],"allowed_resource_ids":[r1]}]})).await?;
    let variance_order = pe
        .create_order(
            db,
            &manager,
            1,
            &NewOrder {
                work_plan: Default::default(),
                code: "ORD-VAR".into(),
                kind: OrderKind::Order,
                product_id: Some(vari.product_id),
                formula_version: Some(1),
                routing_version: Some(1),
                demand_ref: None,
                ..NewOrder::default()
            },
        )
        .await?;
    pe.release_order(db, &manager, 1, variance_order.id, Some(1))
        .await?;
    pe.start_order(db, &manager, 1, variance_order.id, Some(2))
        .await?;
    let weigh = |request_id: &str, quantity: &str, made: &str| Completion {
        request_id: request_id.into(),
        operation_code: "weigh".into(),
        resource_id: Some(r1),
        operator_type: "user".into(),
        operator_id: manager.user(),
        started_at: started,
        completed_at: completed,
        evidence: "formula run".into(),
        inputs: vec![StockLine {
            unit_id: Some(g),
            conversion_version: Some(grams.version),
            identity_id: Some(free_lot),
            ..line(free, store, quantity)
        }],
        outputs: vec![StockLine {
            identity: lot(&format!("VAROUT-{request_id}")),
            ..line(varout, floor, made)
        }],
        variance: None,
        hold_override: None,
    };
    let explained = pe
        .complete_operation(
            db,
            &manager,
            1,
            variance_order.id,
            Source::Live,
            &weigh("run-formula", "500", "0.4"),
        )
        .await?;
    verify(
        "a formula-matching cross-unit run records the formula's variance",
        explained.variance.is_some(),
    )?;
    refusal(
        "a run off the formula is refused with what differs",
        pe.complete_operation(
            db,
            &manager,
            1,
            variance_order.id,
            Source::Live,
            &weigh("run-off-formula", "400", "0.5"),
        )
        .await,
        "recorded 0.4, formula 0.5",
    )?;
    // A new conversion version must not turn an identical retry into a
    // conflict: the derived variance is not part of the retry fingerprint.
    inventory
        .define_conversion(db, &manager, 1, free, g, decimal("0.002"))
        .await?;
    let replayed = pe
        .complete_operation(
            db,
            &manager,
            1,
            variance_order.id,
            Source::Live,
            &weigh("run-formula", "500", "0.4"),
        )
        .await?;
    verify(
        "an identical retry returns the original after a conversion changes",
        replayed.id == explained.id,
    )?;

    println!("== validation and atomicity");
    for (label, completion, reason) in [
        (
            "an operation the routing lacks",
            Completion {
                operation_code: "nope".into(),
                ..blend("v-1", aged)
            },
            "Invalid execution",
        ),
        (
            "a resource the operation does not allow",
            Completion {
                resource_id: Some(r2),
                ..blend("v-2", aged)
            },
            "Invalid execution",
        ),
        (
            "completion in the future",
            Completion {
                completed_at: SystemTime::now() + Duration::from_secs(3600),
                ..blend("v-3", aged)
            },
            "Invalid execution",
        ),
        (
            "start after completion",
            Completion {
                started_at: SystemTime::now(),
                completed_at: ago(1),
                ..blend("v-4", aged)
            },
            "Invalid execution",
        ),
        (
            "variance without both sides",
            Completion {
                inputs: vec![],
                variance: Some(Variance::Shared {
                    evidence: "e".into(),
                    reconciliation_basis: "b".into(),
                }),
                ..blend("v-5", aged)
            },
            "Invalid execution",
        ),
        (
            "nothing consumed or produced",
            Completion {
                inputs: vec![],
                outputs: vec![],
                ..blend("v-6", aged)
            },
            "Invalid execution",
        ),
        (
            "an item the operation does not take",
            Completion {
                inputs: vec![StockLine {
                    identity_id: Some(free_lot),
                    ..line(product_item, store, "1")
                }],
                ..blend("v-7", aged)
            },
            "Invalid lines",
        ),
        (
            "a non-positive quantity",
            Completion {
                outputs: vec![StockLine {
                    identity: lot("P-zero"),
                    ..line(product_item, floor, "0")
                }],
                ..blend("v-8", aged)
            },
            "Invalid lines",
        ),
        (
            "a blank request id",
            Completion {
                request_id: String::new(),
                ..blend("v-9", aged)
            },
            "Invalid execution",
        ),
    ] {
        refusal(
            label,
            pe.complete_operation(db, &manager, 1, order.id, Source::Live, &completion)
                .await,
            reason,
        )?;
    }
    let before = (
        count("factory_operation_executions").await?,
        count("factory_inventory_transactions").await?,
    );
    refusal(
        "Inventory refuses the posting (more than the lot holds)",
        pe.complete_operation(
            db,
            &manager,
            1,
            order.id,
            Source::Live,
            &Completion {
                inputs: vec![
                    StockLine {
                        identity_id: Some(aged),
                        ..line(held, store, "1000")
                    },
                    StockLine {
                        identity_id: Some(free_lot),
                        ..line(free, store, "5")
                    },
                ],
                variance: Some(Variance::Shared {
                    evidence: "walkthrough".into(),
                    reconciliation_basis: "counted".into(),
                }),
                ..blend("fail-stock", aged)
            },
        )
        .await,
        "Insufficient",
    )?;
    verify(
        "nothing was kept, and the request id is reusable",
        (
            count("factory_operation_executions").await?,
            count("factory_inventory_transactions").await?,
        ) == before,
    )?;
    client
        .batch_execute("ALTER TABLE factory_operation_executions ADD CONSTRAINT fixture_refuse CHECK(operation_code <> 'fails' OR operator_id <> 99)")
        .await?;
    refusal(
        "the execution record fails after Inventory posted",
        pe.complete_operation(
            db,
            &manager,
            1,
            order.id,
            Source::Live,
            &Completion {
                request_id: "fail-record".into(),
                operation_code: "fails".into(),
                operator_id: 99,
                inputs: vec![StockLine {
                    identity_id: Some(free_lot),
                    ..line(free, store, "1")
                }],
                outputs: vec![StockLine {
                    identity: lot("T-fail"),
                    ..line(trim, floor, "1")
                }],
                ..blend("fail-record", aged)
            },
        )
        .await,
        "Database unavailable",
    )?;
    client
        .batch_execute("ALTER TABLE factory_operation_executions DROP CONSTRAINT fixture_refuse")
        .await?;
    verify(
        "the posting rolled back with it: no execution, no transaction, no lot",
        (
            count("factory_operation_executions").await?,
            count("factory_inventory_transactions").await?,
        ) == before
            && client
                .query_one(
                    "SELECT count(*) FROM factory_inventory_identities WHERE code='T-fail'",
                    &[],
                )
                .await?
                .get::<_, i64>(0)
                == 0,
    )?;
    refusal(
        "completion without the manage capability",
        pe.complete_operation(
            db,
            &viewer,
            1,
            order.id,
            Source::Live,
            &blend("viewer-run", aged),
        )
        .await,
        "Access denied",
    )?;

    println!("== material holds");
    refusal(
        "a held input without an identity",
        pe.complete_operation(
            db,
            &manager,
            1,
            order.id,
            Source::Live,
            &Completion {
                inputs: vec![
                    line(held, store, "10"),
                    StockLine {
                        identity_id: Some(free_lot),
                        ..line(free, store, "5")
                    },
                ],
                ..blend("hold-1", aged)
            },
        )
        .await,
        "Invalid hold source",
    )?;
    refusal(
        "a held input still inside its hold",
        pe.complete_operation(
            db,
            &manager,
            1,
            order.id,
            Source::Live,
            &blend("hold-2", fresh),
        )
        .await,
        "Material held",
    )?;
    let override_request = |reason: &str| {
        Some(HoldOverrideRequest {
            reason: reason.into(),
            ..Default::default()
        })
    };
    let with_override = |request_id: &str| Completion {
        hold_override: override_request("urgent customer order"),
        ..blend(request_id, fresh)
    };
    refusal(
        "an override without the override capability",
        pe.complete_operation(
            db,
            &manager,
            1,
            order.id,
            Source::Live,
            &with_override("hold-3"),
        )
        .await,
        "Hold override denied",
    )?;
    refusal(
        "a live override carrying import evidence",
        pe.complete_operation(
            db,
            &admin,
            1,
            order.id,
            Source::Live,
            &Completion {
                hold_override: Some(HoldOverrideRequest {
                    reason: "r".into(),
                    evidence: Some("e".into()),
                    ..Default::default()
                }),
                ..blend("hold-4", fresh)
            },
        )
        .await,
        "Invalid hold override",
    )?;
    refusal(
        "a blank override reason",
        pe.complete_operation(
            db,
            &admin,
            1,
            order.id,
            Source::Live,
            &Completion {
                hold_override: override_request("  "),
                ..blend("hold-5", fresh)
            },
        )
        .await,
        "Invalid hold override",
    )?;
    let impersonated_token = {
        let csrf = admin.csrf.clone();
        let staff_id = 1;
        app.user
            .impersonate(db, &admin_token, &csrf, staff_id, &RequestInfo::default())
            .await
            .map_err(|refusal| format!("impersonation: {refusal:?}"))?
    };
    let _ = impersonated_token;
    let impersonated = app.security.guard(db, &admin_token).await?;
    verify(
        "the session is impersonated",
        impersonated.impersonator().is_some(),
    )?;
    refusal(
        "an override under impersonation",
        pe.complete_operation(
            db,
            &impersonated,
            1,
            order.id,
            Source::Live,
            &with_override("hold-6"),
        )
        .await,
        "Override refused under impersonation",
    )?;
    let early = pe
        .complete_operation(
            db,
            &admin,
            1,
            order.id,
            Source::Live,
            &with_override("hold-7"),
        )
        .await?;
    let overrides = pe.list_hold_overrides(db, &viewer, 1, early.id).await?;
    verify(
        "a live override records the user as approver and recorder",
        overrides.len() == 1
            && overrides[0].identity_id == fresh
            && overrides[0].item_id == held
            && overrides[0].source == Source::Live
            && overrides[0].actor_type.as_deref() == Some("user")
            && overrides[0].actor_id == Some(admin.user())
            && overrides[0].recorded_by_id == admin.user()
            && overrides[0].reason == "urgent customer order"
            && overrides[0].evidence.is_none()
            && overrides[0].inventory_transaction_id == early.inventory_transaction_id,
    )?;
    verify(
        "an execution with no override lists none",
        pe.list_hold_overrides(db, &viewer, 1, first.id)
            .await?
            .is_empty(),
    )?;
    refusal(
        "an immutable override",
        client
            .batch_execute("UPDATE factory_material_hold_overrides SET reason='changed'")
            .await,
        "factory_material_hold_overrides are immutable",
    )?;
    refusal(
        "an immutable execution",
        client
            .batch_execute("DELETE FROM factory_operation_executions")
            .await,
        "factory_operation_executions are immutable",
    )?;

    println!("== historical import");
    let historical = |request_id: &str, held_lot: i64| Completion {
        request_id: request_id.into(),
        started_at: ago(72),
        completed_at: ago(48),
        inputs: vec![
            StockLine {
                identity_id: Some(held_lot),
                ..line(held, store, "10")
            },
            StockLine {
                identity_id: Some(free_lot),
                ..line(free, store, "5")
            },
        ],
        outputs: vec![
            StockLine {
                identity: lot(&format!("P-{request_id}")),
                ..line(product_item, floor, "14")
            },
            StockLine {
                identity: lot(&format!("T-{request_id}")),
                ..line(trim, floor, "1")
            },
        ],
        ..blend(request_id, held_lot)
    };
    // The aged lots were received three hours ago: older than the hold at
    // that time of completion would be 48 hours ago, which predates the
    // receipt. The source must not be in the future of the completion.
    refusal(
        "an import without the import capability",
        pe.complete_operation(
            db,
            &manager,
            1,
            order.id,
            Source::Import,
            &historical("imp-1", aged_2),
        )
        .await,
        "Import not authorized",
    )?;
    refusal(
        "an import whose source postdates its completion",
        pe.complete_operation(
            db,
            &admin,
            1,
            order.id,
            Source::Import,
            &historical("imp-2", aged_2),
        )
        .await,
        "Invalid hold source",
    )?;
    let (imp_started, imp_completed, imp_occurred) =
        (ago(1), SystemTime::now() - Duration::from_secs(60), ago(1));
    let import_override = || HoldOverrideRequest {
        reason: "migrated from the paper log".into(),
        evidence: Some("log page 12".into()),
        occurred_at: Some(imp_occurred),
        approver: Some(Approver {
            kind: "user".into(),
            id: 42,
            acting_for_user_id: None,
        }),
    };
    let import_3 = Completion {
        started_at: imp_started,
        completed_at: imp_completed,
        hold_override: Some(import_override()),
        ..historical("imp-3", fresh)
    };
    let imported = pe
        .complete_operation(db, &admin, 1, order.id, Source::Import, &import_3)
        .await?;
    let imported_overrides = pe.list_hold_overrides(db, &viewer, 1, imported.id).await?;
    verify(
        "an import keeps its source approver apart from the recorder",
        imported.source == Source::Import
            && imported_overrides.len() == 1
            && imported_overrides[0].source == Source::Import
            && imported_overrides[0].actor_id == Some(42)
            && imported_overrides[0].recorded_by_id == admin.user()
            && imported_overrides[0].evidence.as_deref() == Some("log page 12"),
    )?;
    refusal(
        "an import override that postdates its completion",
        pe.complete_operation(
            db,
            &admin,
            1,
            order.id,
            Source::Import,
            &Completion {
                hold_override: Some(HoldOverrideRequest {
                    reason: "r".into(),
                    evidence: Some("e".into()),
                    occurred_at: Some(SystemTime::now() + Duration::from_secs(10)),
                    approver: None,
                }),
                completed_at: SystemTime::now() - Duration::from_secs(60),
                started_at: ago(1),
                ..historical("imp-4", fresh)
            },
        )
        .await,
        "Invalid hold override",
    )?;
    let replayed = pe
        .complete_operation(db, &admin, 1, order.id, Source::Import, &import_3)
        .await?;
    verify(
        "an identical import retry returns the original",
        replayed.id == imported.id
            && pe
                .list_hold_overrides(db, &viewer, 1, imported.id)
                .await?
                .len()
                == 1,
    )?;
    refusal(
        "an import retry once the import grant is gone",
        pe.complete_operation(db, &manager, 1, order.id, Source::Import, &import_3)
            .await,
        "Import not authorized",
    )?;

    println!("== import-only system principal");
    // This disposable facade fixture enrolls no authenticator. The Platform
    // explicitly permits fixture-only enforcement control (Step-up README).
    app.step_up.set_enforced(false);
    let grants = app.services.get::<Grants>("base/authz.grants")?;
    let system = SystemScope::rehydrate(&**client, 1, Some("factory-import-fixture")).await?;
    let authentication = app
        .services
        .get::<bilibi_tenancy::Authentication>("base/tenancy.authentication")?;
    let principal = authentication.for_system(&**client, &system).await?;
    let importer = pe.importer(&principal, 1)?;
    let import_order = NewOrder {
        code: "ORD-IMPORT-ONLY".into(),
        ..new_order.clone()
    };
    grants
        .set_system(
            db,
            &admin,
            "factory-import-fixture",
            "factory.production-execution.import",
            Some(false),
        )
        .await?;
    refusal(
        "a denied principal is refused",
        importer.create_order(db, &import_order).await,
        "Access denied",
    )?;
    grants
        .set_system(
            db,
            &admin,
            "factory-import-fixture",
            "factory.production-execution.import",
            Some(true),
        )
        .await?;
    let header = importer.create_order(db, &import_order).await?;
    verify(
        "import-only principal creates and recovers its header",
        importer
            .list_orders(db, Some(500))
            .await?
            .iter()
            .any(|order| order.id == header.id),
    )?;
    refusal(
        "ordinary order creation still requires manage",
        pe.create_order(
            db,
            &principal,
            1,
            &NewOrder {
                work_plan: Default::default(),
                code: "ORD-NORMAL-REFUSED".into(),
                ..new_order.clone()
            },
        )
        .await,
        "Access denied",
    )?;
    refusal(
        "ordinary order reads still require floor view",
        pe.list_orders(db, &principal, 1, None).await,
        "Access denied",
    )?;
    refusal(
        "ordinary inventory reads still require view",
        inventory.get_identity(db, &principal, 1, aged).await,
        "Access denied",
    )?;
    refusal(
        "ordinary definition reads still require view",
        pd.select_revisions(db, &principal, 1, product.product_id, 1, 1)
            .await,
        "Access denied",
    )?;
    let imported_run = Completion {
        inputs: vec![
            StockLine {
                identity_id: Some(aged),
                ..line(held, store, "1")
            },
            StockLine {
                identity_id: Some(free_lot),
                ..line(free, store, "1")
            },
        ],
        outputs: vec![StockLine {
            identity: lot("IMPORT-ONLY-LOT"),
            ..line(product_item, floor, "2")
        }],
        ..blend("import-only-transform", aged)
    };
    refusal(
        "import-only cannot record live work",
        pe.complete_operation(db, &principal, 1, header.id, Source::Live, &imported_run)
            .await,
        "Access denied",
    )?;
    let mutations = app
        .services
        .get::<bilibi_database::MutationBoundary>("base/database.mutations")?;
    let (rolled_back_order, rolled_back_execution) = {
        let client = db.get_mut().await?;
        let mut tx = mutations
            .begin(
                client,
                principal.mutation_context("factory.production_execution.import_order"),
            )
            .await?;
        let pending = importer
            .create_order_in(
                &mut tx,
                &NewOrder {
                    code: "ORD-IMPORT-ROLLBACK".into(),
                    ..import_order.clone()
                },
            )
            .await?;
        let (execution, created) = importer
            .complete_operation_in(&mut tx, pending.id, &imported_run)
            .await?;
        verify("completion joins pending import order", created)?;
        tx.rollback().await?;
        (pending.id, execution.id)
    };
    verify(
        "caller rollback removes import order",
        !importer
            .list_orders(db, Some(500))
            .await?
            .iter()
            .any(|order| order.id == rolled_back_order),
    )?;
    verify(
        "caller rollback removes import completion",
        importer
            .get_execution(db, rolled_back_execution)
            .await
            .is_err(),
    )?;
    let committed_order = {
        let client = db.get_mut().await?;
        let mut tx = mutations
            .begin(
                client,
                principal.mutation_context("factory.production_execution.import_order"),
            )
            .await?;
        let order = importer
            .create_order_in(
                &mut tx,
                &NewOrder {
                    code: "ORD-IMPORT-COMMIT".into(),
                    ..import_order.clone()
                },
            )
            .await?;
        tx.commit().await?;
        order.id
    };
    verify(
        "caller commit saves import order",
        importer
            .list_orders(db, Some(500))
            .await?
            .iter()
            .any(|order| order.id == committed_order),
    )?;
    let imported = {
        let client = db.get_mut().await?;
        let mut tx = mutations
            .begin(
                client,
                principal.mutation_context("factory.production_execution.complete_operation"),
            )
            .await?;
        let (execution, created) = importer
            .complete_operation_in(&mut tx, header.id, &imported_run)
            .await?;
        verify("caller transaction records import completion", created)?;
        let (retry, created) = importer
            .complete_operation_in(&mut tx, header.id, &imported_run)
            .await?;
        verify(
            "caller transaction sees its own retry",
            !created && retry.id == execution.id,
        )?;
        tx.commit().await?;
        execution
    };
    let posted = importer
        .get_transaction(db, imported.inventory_transaction_id)
        .await?;
    let receipt_id = importer
        .get_identity(db, free_lot)
        .await?
        .source_transaction_id;
    let receipt = importer.get_transaction(db, receipt_id).await?;
    verify(
        "import-only history hides costs and preserves receipt and transform entries",
        receipt.kind == "receipt"
            && !receipt.entries.is_empty()
            && !posted.entries.is_empty()
            && receipt.entries.iter().chain(&posted.entries).all(|entry| {
                entry.unit_cost.is_none()
                    && entry.extended_cost.is_none()
                    && entry.currency_code.is_none()
            }),
    )?;
    let output_identity = posted
        .entries
        .iter()
        .find(|entry| entry.native_quantity.starts_with('2') && entry.role == "stock")
        .and_then(|entry| entry.identity_id)
        .ok_or("missing imported lot")?;
    let trace = importer.trace_backward(db, output_identity).await?;
    let receipts = &trace.material.receipts;
    verify(
        "import-only genealogy preserves both source receipts and hides their costs",
        trace.material.root.id == output_identity
            && receipts.len() == 2
            && [aged, free_lot].iter().all(|identity| {
                receipts.iter().any(|receipt| {
                    receipt.kind == "receipt"
                        && receipt.entries.iter().any(|entry| {
                            entry.role == "stock" && entry.identity_id == Some(*identity)
                        })
                })
            })
            && receipts
                .iter()
                .flat_map(|receipt| &receipt.entries)
                .all(|entry| {
                    entry.unit_cost.is_none()
                        && entry.extended_cost.is_none()
                        && entry.currency_code.is_none()
                }),
    )?;
    verify(
        "import-only transforms mature held inputs and creates a lot",
        posted.kind == "transform"
            && importer.get_identity(db, output_identity).await?.code == "IMPORT-ONLY-LOT"
            && importer.get_execution(db, imported.id).await?.id == imported.id,
    )?;
    verify(
        "import-only replay posts nothing twice",
        importer
            .complete_operation(db, header.id, &imported_run)
            .await?
            .id
            == imported.id,
    )?;
    refusal(
        "changed import retry conflicts",
        importer
            .complete_operation(
                db,
                header.id,
                &Completion {
                    evidence: "changed".into(),
                    ..imported_run.clone()
                },
            )
            .await,
        "This was already sent with different details. Reload and try again.",
    )?;
    refusal(
        "import does not grant a hold override",
        importer
            .complete_operation(
                db,
                header.id,
                &Completion {
                    request_id: "import-only-held".into(),
                    inputs: vec![StockLine {
                        identity_id: Some(fresh),
                        ..line(held, store, "1")
                    }],
                    outputs: vec![],
                    hold_override: Some(HoldOverrideRequest {
                        reason: "early".into(),
                        evidence: Some("history".into()),
                        occurred_at: Some(completed),
                        approver: None,
                    }),
                    ..imported_run.clone()
                },
            )
            .await,
        "Hold override denied",
    )?;
    let unit_run = Completion {
        request_id: "import-only-unit".into(),
        operation_code: "make".into(),
        inputs: vec![],
        outputs: vec![StockLine {
            identity: Some(NewIdentity {
                kind: IdentityKind::Unit,
                code: "IMPORT-ONLY-UNIT".into(),
                dimensions: BTreeMap::new(),
            }),
            ..line(product_item, floor, "1")
        }],
        ..imported_run.clone()
    };
    let mut priced = unit_run.clone();
    priced.outputs[0].unit_cost = Some(decimal("7.25"));
    refusal(
        "import-only completion cannot set a unit cost",
        importer.complete_operation(db, header.id, &priced).await,
        "Access denied",
    )?;
    priced.outputs[0].unit_cost = None;
    priced.outputs[0].extended_cost = Some(decimal("7.25"));
    refusal(
        "import-only completion cannot set a total cost",
        importer.complete_operation(db, header.id, &priced).await,
        "Access denied",
    )?;
    let unit_execution = importer
        .complete_operation(db, header.id, &unit_run)
        .await?;
    let unit_post = importer
        .get_transaction(db, unit_execution.inventory_transaction_id)
        .await?;
    verify(
        "import-only output creates an identified unit",
        unit_post.kind == "output"
            && importer
                .get_identity(db, identity(&unit_post, 0))
                .await?
                .kind
                == IdentityKind::Unit,
    )?;
    let priced_output = Completion {
        request_id: "import-priced-output".into(),
        outputs: vec![StockLine {
            identity: lot("IMPORT-PRICED-OUTPUT"),
            extended_cost: Some(decimal("7.25")),
            ..line(product_item, floor, "1")
        }],
        ..unit_run.clone()
    };
    grants
        .set_direct(
            db,
            &admin,
            manager.user(),
            "factory.production-execution.import",
            Some(bilibi_authz::grants::Direct::Allow(
                bilibi_authz::Reach::All,
            )),
        )
        .await?;
    let valuation_importer = pe.importer(&manager, 1)?;
    let priced_execution = valuation_importer
        .complete_operation(db, header.id, &priced_output)
        .await?;
    let priced_history = importer
        .get_transaction(db, priced_execution.inventory_transaction_id)
        .await?;
    verify(
        "import-only history hides the price of an explicitly costed output",
        priced_execution.outputs[0].extended_cost.is_none()
            && priced_history
                .entries
                .iter()
                .all(|entry| entry.extended_cost.is_none()),
    )?;
    let priced_history = valuation_importer
        .get_transaction(db, priced_execution.inventory_transaction_id)
        .await?;
    verify(
        "Valuation view reveals the exact posted import cost",
        priced_history
            .entries
            .iter()
            .any(|entry| entry.extended_cost.as_deref() == Some("7.250000000000")),
    )?;
    grants
        .set_direct(
            db,
            &admin,
            manager.user(),
            "factory.inventory.valuation.manage",
            Some(bilibi_authz::grants::Direct::Deny),
        )
        .await?;
    refusal(
        "priced import retry rechecks the permission to enter costs",
        valuation_importer
            .complete_operation(db, header.id, &priced_output)
            .await,
        "Access denied",
    )?;
    for capability in [
        "factory.inventory.valuation.manage",
        "factory.production-execution.import",
    ] {
        grants
            .set_direct(db, &admin, manager.user(), capability, None)
            .await?;
    }
    let consumed = importer
        .complete_operation(
            db,
            header.id,
            &Completion {
                request_id: "import-only-consumption".into(),
                operation_code: "fails".into(),
                inputs: vec![StockLine {
                    identity_id: Some(free_lot),
                    ..line(free, store, "1")
                }],
                outputs: vec![],
                ..imported_run.clone()
            },
        )
        .await?;
    let consumed_tx = importer
        .get_transaction(db, consumed.inventory_transaction_id)
        .await?;
    verify(
        "import-only consumption posts through its authority",
        consumed_tx.kind == "consumption"
            && consumed_tx.context.get("work_centre").map(String::as_str) == Some("R1"),
    )?;
    let before = (
        count("factory_operation_executions").await?,
        count("factory_inventory_transactions").await?,
        count("factory_inventory_identities").await?,
    );
    refusal(
        "invalid import rolls back execution posting and identity",
        importer
            .complete_operation(
                db,
                header.id,
                &Completion {
                    request_id: "import-only-invalid".into(),
                    outputs: vec![StockLine {
                        identity: lot("IMPORT-ROLLBACK"),
                        location_id: Some(i64::MAX),
                        ..line(product_item, floor, "2")
                    }],
                    ..imported_run.clone()
                },
            )
            .await,
        "Location not found",
    )?;
    verify(
        "invalid import leaves no business rows",
        before
            == (
                count("factory_operation_executions").await?,
                count("factory_inventory_transactions").await?,
                count("factory_inventory_identities").await?,
            ),
    )?;
    refusal(
        "import cannot write ordinary inventory configuration",
        inventory
            .create_location(
                db,
                &principal,
                1,
                &NewLocation {
                    code: "REFUSED".into(),
                    name: "Refused".into(),
                    cost_center: None,
                },
            )
            .await,
        "Access denied",
    )?;
    refusal(
        "import cannot post an ordinary inventory receipt",
        inventory
            .record_receipt(
                db,
                &principal,
                1,
                &PostingRequest {
                    request_id: "import-only-ordinary-receipt".into(),
                    evidence: "fixture".into(),
                    lines: vec![line(free, store, "1")],
                    ..Default::default()
                },
            )
            .await,
        "Access denied",
    )?;
    let foreign_company: i64 = client
        .query_one("SELECT id FROM companies WHERE tenant_id<>1 LIMIT 1", &[])
        .await?
        .get(0);
    refusal(
        "import stays in its tenant",
        pe.importer(&principal, foreign_company)?
            .create_order(
                db,
                &NewOrder {
                    work_plan: Default::default(),
                    code: "FOREIGN-IMPORT".into(),
                    ..new_order.clone()
                },
            )
            .await,
        "Not found",
    )?;
    client.batch_execute("ALTER TABLE factory_operation_executions ADD CONSTRAINT fixture_refuse_import CHECK(request_id <> 'import-only-late-failure')").await?;
    let before_late = (
        count("factory_operation_executions").await?,
        count("factory_inventory_transactions").await?,
        count("factory_inventory_identities").await?,
    );
    refusal(
        "execution failure rolls back an imported output and its unit",
        importer
            .complete_operation(
                db,
                header.id,
                &Completion {
                    request_id: "import-only-late-failure".into(),
                    outputs: vec![StockLine {
                        identity: Some(NewIdentity {
                            kind: IdentityKind::Unit,
                            code: "IMPORT-LATE-ROLLBACK".into(),
                            dimensions: BTreeMap::new(),
                        }),
                        ..line(product_item, floor, "1")
                    }],
                    ..unit_run.clone()
                },
            )
            .await,
        "Database unavailable",
    )?;
    client
        .batch_execute(
            "ALTER TABLE factory_operation_executions DROP CONSTRAINT fixture_refuse_import",
        )
        .await?;
    verify(
        "late import failure leaves no execution transaction or identity",
        before_late
            == (
                count("factory_operation_executions").await?,
                count("factory_inventory_transactions").await?,
                count("factory_inventory_identities").await?,
            ),
    )?;
    client
        .execute(
            "UPDATE companies SET status='archived' WHERE tenant_id=1 AND id=1",
            &[],
        )
        .await?;
    refusal(
        "import cannot create in an archived company",
        importer
            .create_order(
                db,
                &NewOrder {
                    work_plan: Default::default(),
                    code: "ARCHIVED-IMPORT".into(),
                    ..new_order.clone()
                },
            )
            .await,
        "archived",
    )?;
    refusal(
        "import cannot complete in an archived company",
        importer
            .complete_operation(
                db,
                header.id,
                &Completion {
                    request_id: "import-only-archived".into(),
                    ..unit_run.clone()
                },
            )
            .await,
        "archived",
    )?;
    client
        .execute(
            "UPDATE companies SET status='active' WHERE tenant_id=1 AND id=1",
            &[],
        )
        .await?;
    grants
        .set_system(
            db,
            &admin,
            "factory-import-fixture",
            "factory.production-execution.import",
            Some(false),
        )
        .await?;
    refusal(
        "retained import access cannot replay after revocation",
        importer
            .complete_operation(db, header.id, &imported_run)
            .await,
        "Import not authorized",
    )?;
    refusal(
        "retained import access cannot read after revocation",
        importer.get_identity(db, output_identity).await,
        "Access denied",
    )?;
    refusal(
        "retained import access cannot create after revocation",
        importer
            .create_order(
                db,
                &NewOrder {
                    work_plan: Default::default(),
                    code: "AFTER-REVOKE".into(),
                    ..new_order.clone()
                },
            )
            .await,
        "Access denied",
    )?;

    println!("== audit and isolation");
    let audited = client
        .query_one(
            "SELECT count(*) FROM base_audit_mutations WHERE auditable_type='factory_operation_executions'",
            &[],
        )
        .await?
        .get::<_, i64>(0);
    verify(
        "every saved execution is audited",
        audited == count("factory_operation_executions").await?,
    )?;
    refusal(
        "another tenant cannot read an execution",
        pe.get_execution(db, &other, 1, first.id).await,
        "Not found",
    )?;
    // Existing-output imports: keep this proof independent of earlier totals.
    println!("== import correction into an existing output lot");
    let create_output = Completion {
        request_id: "existing-output-create".into(),
        operation_code: "make".into(),
        inputs: vec![],
        outputs: vec![StockLine {
            identity: lot("P-import-correction"),
            ..line(product_item, floor, "1")
        }],
        ..blend("existing-output-create", aged)
    };
    let original = pe
        .complete_operation(db, &admin, 1, order.id, Source::Import, &create_output)
        .await?;
    let original_posting = inventory
        .get_transaction(db, &manager, 1, original.inventory_transaction_id)
        .await?;
    let output_lot = identity(&original_posting, 0);
    let original_identity = inventory.get_identity(db, &manager, 1, output_lot).await?;
    let identities_before = count("factory_inventory_identities").await?;
    let addition = Completion {
        request_id: "existing-output-transform".into(),
        inputs: vec![StockLine {
            identity_id: Some(free_lot),
            ..line(free, store, "2")
        }],
        outputs: vec![StockLine {
            identity_id: Some(output_lot),
            output_role: Some("product".into()),
            ..line(product_item, floor, "2")
        }],
        ..blend("existing-output-transform", aged)
    };
    let (left, right) = {
        let attempt = || {
            let owner = pe.clone();
            let scope = admin.clone();
            let request = addition.clone();
            let order_id = order.id;
            move |mut db| async move {
                owner
                    .complete_operation(&mut db, &scope, 1, order_id, Source::Import, &request)
                    .await
            }
        };
        bilibi_walkthrough_fixture::race(&pool, attempt(), attempt()).await?
    };
    let (added, retried) = (left?, right?);
    let addition_posting = inventory
        .get_transaction(db, &manager, 1, added.inventory_transaction_id)
        .await?;
    let positions = inventory
        .get_identity_positions(db, &manager, 1, output_lot)
        .await?;
    verify(
        "concurrent import corrections add to the existing lot exactly once",
        added.id == retried.id
            && positions.len() == 1
            && positions[0].quantity == "3.000000000000"
            && count("factory_inventory_identities").await? == identities_before
            && inventory.get_identity(db, &manager, 1, output_lot).await? == original_identity
            && addition_posting.kind == "transform"
            && identity(&addition_posting, 1) == output_lot
            && addition_posting.genealogy.len() == 1,
    )?;
    let trace = inventory
        .trace_backward(db, &manager, 1, output_lot)
        .await?;
    verify(
        "the existing lot traces the additional transform input",
        trace.links.iter().any(|link| {
            link.input_identity_id == free_lot
                && link.output_identity_id == output_lot
                && link.transaction_id == addition_posting.id
        }),
    )?;
    let output_only = Completion {
        request_id: "existing-output-only".into(),
        inputs: vec![],
        operation_code: "make".into(),
        outputs: vec![StockLine {
            identity_id: Some(output_lot),
            ..line(product_item, floor, "3")
        }],
        ..addition.clone()
    };
    let output_run = pe
        .complete_operation(db, &admin, 1, order.id, Source::Import, &output_only)
        .await?;
    verify(
        "an output-only import also adds to the existing lot",
        inventory
            .get_identity_positions(db, &manager, 1, output_lot)
            .await?[0]
            .quantity
            == "6.000000000000"
            && inventory
                .get_transaction(db, &manager, 1, output_run.inventory_transaction_id)
                .await?
                .kind
                == "output",
    )?;
    let before_refusals = (
        count("factory_operation_executions").await?,
        count("factory_inventory_transactions").await?,
        count("base_audit_mutations").await?,
    );
    for (label, request, expected) in [
        (
            "a reused request with different output facts",
            Completion {
                evidence: "changed correction".into(),
                ..addition.clone()
            },
            "This was already sent with different details. Reload and try again.",
        ),
        (
            "an output citing another material's identity",
            Completion {
                request_id: "existing-output-wrong-material".into(),
                outputs: vec![StockLine {
                    identity_id: Some(free_lot),
                    ..line(product_item, floor, "2")
                }],
                ..addition.clone()
            },
            "Identity not found",
        ),
        (
            "an output specifying both identity creation and reuse",
            Completion {
                request_id: "existing-output-both".into(),
                outputs: vec![StockLine {
                    identity: lot("P-invalid"),
                    ..addition.outputs[0].clone()
                }],
                ..addition.clone()
            },
            "Invalid identity",
        ),
        (
            "creating a new identity with the existing lot code",
            Completion {
                request_id: "existing-output-duplicate".into(),
                outputs: create_output.outputs.clone(),
                ..create_output.clone()
            },
            "Code has already been taken",
        ),
        (
            "an existing output lot cannot fund an excessive input draw",
            Completion {
                request_id: "existing-output-overdraw".into(),
                inputs: vec![StockLine {
                    identity_id: Some(free_lot),
                    ..line(free, store, "1000")
                }],
                outputs: vec![StockLine {
                    identity_id: Some(output_lot),
                    ..line(product_item, floor, "1000")
                }],
                ..addition.clone()
            },
            "Insufficient",
        ),
    ] {
        refusal(
            label,
            pe.complete_operation(db, &admin, 1, order.id, Source::Import, &request)
                .await,
            expected,
        )?;
    }
    refusal(
        "reuse still requires import authorization on replay",
        pe.complete_operation(db, &manager, 1, order.id, Source::Import, &addition)
            .await,
        "Import not authorized",
    )?;
    verify(
        "refused corrections preserve executions, ledger and mutation audit",
        before_refusals
            == (
                count("factory_operation_executions").await?,
                count("factory_inventory_transactions").await?,
                count("base_audit_mutations").await?,
            ),
    )?;
    client
        .batch_execute("ALTER TABLE factory_operation_executions ADD CONSTRAINT fixture_existing_output_refuse CHECK(request_id <> 'existing-output-rollback')")
        .await?;
    refusal(
        "an execution failure rolls back an addition to an existing lot",
        pe.complete_operation(
            db,
            &admin,
            1,
            order.id,
            Source::Import,
            &Completion {
                request_id: "existing-output-rollback".into(),
                ..addition.clone()
            },
        )
        .await,
        "Database unavailable",
    )?;
    client
        .batch_execute("ALTER TABLE factory_operation_executions DROP CONSTRAINT fixture_existing_output_refuse")
        .await?;
    verify(
        "rollback retains the lot balance and all earlier audit history",
        inventory
            .get_identity_positions(db, &manager, 1, output_lot)
            .await?[0]
            .quantity
            == "6.000000000000"
            && before_refusals
                == (
                    count("factory_operation_executions").await?,
                    count("factory_inventory_transactions").await?,
                    count("base_audit_mutations").await?,
                ),
    )?;
    for (label, request) in [
        (
            "a live output-only completion cannot add to an existing lot",
            Completion {
                request_id: "existing-output-live".into(),
                ..output_only.clone()
            },
        ),
        (
            "a live transform cannot add to an existing lot",
            Completion {
                request_id: "existing-output-live-transform".into(),
                ..addition.clone()
            },
        ),
    ] {
        refusal(
            label,
            pe.complete_operation(db, &manager, 1, order.id, Source::Live, &request)
                .await,
            "Invalid identity",
        )?;
    }
    verify(
        "refused live reuse leaves the lot balance unchanged",
        inventory
            .get_identity_positions(db, &manager, 1, output_lot)
            .await?[0]
            .quantity
            == "6.000000000000",
    )?;
    println!("== hold age of a lot with additions");
    let held_output = |request_id: &str,
                       identity: Option<NewIdentity>,
                       identity_id: Option<i64>,
                       quantity: &str,
                       hours: u64| Completion {
        request_id: request_id.into(),
        operation_code: "make".into(),
        inputs: vec![],
        outputs: vec![StockLine {
            identity,
            identity_id,
            ..line(held, store, quantity)
        }],
        started_at: ago(hours + 1),
        completed_at: ago(hours),
        ..blend(request_id, aged)
    };
    let held_origin = pe
        .complete_operation(
            db,
            &admin,
            1,
            order.id,
            Source::Import,
            &held_output("held-added-create", lot("HELD-ADDED"), None, "20", 6),
        )
        .await?;
    let held_added = identity(
        &inventory
            .get_transaction(db, &manager, 1, held_origin.inventory_transaction_id)
            .await?,
        0,
    );
    pe.complete_operation(
        db,
        &admin,
        1,
        order.id,
        Source::Import,
        &held_output("held-added-old", None, Some(held_added), "5", 5),
    )
    .await?;
    pe.complete_operation(
        db,
        &manager,
        1,
        order.id,
        Source::Live,
        &blend("hold-added-1", held_added),
    )
    .await?;
    verify(
        "a lot whose additions are all past the hold is drawn without an override",
        inventory
            .get_identity_positions(db, &manager, 1, held_added)
            .await?[0]
            .quantity
            == "15.000000000000",
    )?;
    pe.complete_operation(
        db,
        &admin,
        1,
        order.id,
        Source::Import,
        &Completion {
            started_at: completed - Duration::from_secs(900),
            completed_at: completed - Duration::from_secs(600),
            ..held_output("held-added-fresh", None, Some(held_added), "20", 1)
        },
    )
    .await?;
    refusal(
        "an addition inside the hold window holds the whole lot again",
        pe.complete_operation(
            db,
            &manager,
            1,
            order.id,
            Source::Live,
            &blend("hold-added-2", held_added),
        )
        .await,
        "Material held",
    )?;
    let audited = client.query_one("SELECT count(*) FROM base_audit_mutations WHERE (auditable_type='factory_inventory_transactions' AND auditable_id=$1::bigint::text) OR (auditable_type='factory_operation_executions' AND auditable_id=$2::bigint::text) OR (auditable_type='factory_inventory_transaction_entries' AND auditable_id IN (SELECT id::text FROM factory_inventory_transaction_entries WHERE transaction_id=$1)) OR (auditable_type='factory_inventory_genealogy_links' AND auditable_id IN (SELECT id::text FROM factory_inventory_genealogy_links WHERE transaction_id=$1))", &[&addition_posting.id,&added.id]).await?.get::<_,i64>(0);
    verify(
        "the reused-identity execution, posting, entries and genealogy are audited",
        audited
            == 2 + addition_posting.entries.len() as i64 + addition_posting.genealogy.len() as i64,
    )?;
    // Verify Workflow adoption, history, TAT, and transition outbox across created -> released -> started -> ended.
    let workflow = app
        .services
        .get::<bilibi_workflow::Engine>(bilibi_workflow::SERVICE)?;
    let wf_order = pe
        .create_order(
            db,
            &manager,
            1,
            &NewOrder {
                work_plan: Default::default(),
                code: "ORD-WF-LIFECYCLE".into(),
                ..new_order.clone()
            },
        )
        .await?;
    let initial_history = workflow
        .history(
            db,
            &manager,
            "factory.production_order",
            wf_order.id,
            None,
            50,
        )
        .await?;
    verify(
        "newly adopted order starts with empty Workflow history",
        initial_history.entries.is_empty(),
    )?;
    pe.release_order(db, &manager, 1, wf_order.id, Some(1))
        .await?;
    tokio::time::sleep(Duration::from_millis(1100)).await;
    pe.start_order(db, &manager, 1, wf_order.id, Some(2))
        .await?;
    pe.end_order(db, &manager, 1, wf_order.id, Some(3)).await?;
    let wf_history = workflow
        .history(
            db,
            &manager,
            "factory.production_order",
            wf_order.id,
            None,
            50,
        )
        .await?;
    let facade_history = pe.order_history(db, &manager, 1, wf_order.id).await?;
    verify(
        "Workflow Engine::history records created -> released -> started -> ended with TAT",
        wf_history.entries.len() == 3
            && facade_history.len() == 3
            && wf_history.entries[0].from_status == "created"
            && wf_history.entries[0].status == "released"
            && wf_history.entries[0].tat.is_none()
            && wf_history.entries[1].from_status == "released"
            && wf_history.entries[1].status == "started"
            && wf_history.entries[1].tat.is_some_and(|t| t >= 1)
            && wf_history.entries[2].from_status == "started"
            && wf_history.entries[2].status == "ended"
            && wf_history.entries[2].tat.is_some(),
    )?;
    let outbox_rows = client
        .query(
            "SELECT o.history_id, o.event_key
             FROM base_workflow_transition_outbox o
             JOIN base_workflow_status_history h ON h.id = o.history_id
             JOIN base_workflow_bindings b ON b.id = h.binding_id
             WHERE b.tenant_id=1 AND b.subject_type='factory.production_order' AND b.subject_id=$1
             ORDER BY h.id",
            &[&wf_order.id],
        )
        .await?;
    verify(
        "Workflow outbox records one entry per transition",
        outbox_rows.len() == 3
            && outbox_rows
                .iter()
                .zip(wf_history.entries.iter())
                .all(|(row, fact)| {
                    row.get::<_, i64>(0) == fact.id
                        && row.get::<_, String>(1)
                            == format!("workflow.transition.completed:{}", fact.id)
                }),
    )?;
    let import_binding: Option<i64> = client
        .query_opt(
            "SELECT id FROM base_workflow_bindings WHERE tenant_id=1 AND subject_type='factory.production_order' AND subject_id=$1",
            &[&header.id],
        )
        .await?
        .map(|r| r.get(0));
    let rolled_back_binding: Option<i64> = client
        .query_opt(
            "SELECT id FROM base_workflow_bindings WHERE tenant_id=1 AND subject_type='factory.production_order' AND subject_id=$1",
            &[&rolled_back_order],
        )
        .await?
        .map(|r| r.get(0));
    verify(
        "ImportHandle adopts committed orders and rolls back uncommitted bindings",
        import_binding.is_some() && rolled_back_binding.is_none(),
    )?;
    drop(client);
    // The import caller holds the only pool slot during each connection check.
    app.pool.resize(1);
    import_reads::run(
        db,
        &app,
        &admin,
        &manager,
        &principal,
        (product_item, imported.id, output_identity, [aged, free_lot]),
        imported_run.resource_id,
    )
    .await?;
    println!("production execution walkthrough complete");
    Ok(())
}

// Import-only read proof; kept separate from the completion scenarios.
mod import_reads;

mod traveller_proof;
