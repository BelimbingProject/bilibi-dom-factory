//! Runtime proof and browser host for the guided visual Formula & Routing
//! editor (`factory/product_definition`) and the full Production Order
//! lifecycle UI (`factory/production_execution`), including full AI agent
//! operation parity (`Plans::preview` / `Plans::commit` and `PageContracts`).
//! Run on a freshly migrated disposable PostgreSQL 18 database.
use bilibi_agent_api::{
    plans::{PlanAuthority, PlanIdentity, PlannedOperation, Plans},
    Registry, SearchOptions,
};
use bilibi_authz::{
    grants::Grants, CapabilityDefinition, RoleDefinition, VocabularyContribution, VOCABULARY,
};
use bilibi_database::Error as DbError;
use bilibi_factory_inventory::{
    Decimal, Inventory, MaterialTyping, NewItem, NewLocation, NewUnit, Observation,
    PostingAuthority, PostingRequest, StockLine, POSTING_AUTHORITIES,
};
use bilibi_factory_production_execution::ProductionExecution;
use bilibi_tenancy::{ProofFuture, Scope};
use bilibi_ui::page::{LiveBody, LiveInput, LiveRequest, LiveState, PageRequest, PageService};
use bilibi_walkthrough_fixture::registry::{Contribution, Layer, Module, Provenance};
use serde_json::{json, Value};
use std::collections::HashMap;
use tokio_postgres::Transaction;

#[path = "../core_products.rs"]
mod core_products;
mod fixes_49;
mod orders;
#[path = "../run_time.rs"]
mod run_time;

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();
bilibi_walkthrough_fixture::inventory::submit! { Contribution::new(VOCABULARY, "factory.lifecycle.roles", Provenance { module: "base/authz", source: file!(), line: line!() }, &VocabularyContribution {
    domains: &[], verbs: &[], capabilities: &[] as &[CapabilityDefinition], system_principals: &[],
    roles: &[
        RoleDefinition {
            code: "manager", name: "manager", description: "Walkthrough fixture role", grant_all: false,
            capabilities: &[
                "products.view", "products.manage",
                "factory.inventory.configuration.view", "factory.inventory.configuration.manage", "factory.inventory.valuation.manage",
                "factory.inventory.catalog.manage",
                "factory.inventory.stock.post",
                "factory.inventory.valuation.view",
                "factory.inventory.production.post",
                "factory.production-execution.operation.complete",
                "commerce.inventory.item.create", "commerce.inventory.item.list", "commerce.inventory.item.view",
                "factory.product-definition.configuration.view", "factory.product-definition.configuration.manage",
                "factory.production-execution.floor.view", "factory.production-execution.configuration.view",
                "factory.production-execution.configuration.manage",
                "factory.production-execution.wastage.record", "factory.production-execution.wastage.correct",
            ],
        },
        RoleDefinition {
            code: "viewer", name: "viewer", description: "Walkthrough fixture role", grant_all: false,
            capabilities: &[
                "products.view",
                "commerce.inventory.item.list", "commerce.inventory.item.view",
                "factory.inventory.configuration.view",
                "factory.product-definition.configuration.view",
                "factory.production-execution.floor.view",
            ],
        },
    ],
}) }

const MODULE: &str = "factory/walkthrough";
bilibi_walkthrough_fixture::inventory::submit! { Module { id: MODULE, layer: Layer::Domains, dependencies: &["factory/inventory"], migrations: &[], services: &[] } }
pub(crate) static AUTHORITY: PostingAuthority = PostingAuthority::declare(MODULE);
bilibi_walkthrough_fixture::inventory::submit! { Contribution::new(POSTING_AUTHORITIES, MODULE, Provenance { module: MODULE, source: file!(), line: line!() }, &AUTHORITY) }

pub(crate) type Error = Box<dyn std::error::Error>;
pub(crate) type State = Box<dyn LiveState<Scope, DbError>>;

pub(crate) struct Browser {
    app: &'static bilibi_web::App,
    token: String,
}
impl PlanAuthority for Browser {
    fn verify<'a>(&'a self, tx: &'a Transaction<'_>) -> ProofFuture<'a, PlanIdentity> {
        Box::pin(async move {
            Ok(PlanIdentity {
                scope: self.app.security.sessions.hold(tx, &self.token).await?,
                credential_binding: format!("browser:{}", self.token),
            })
        })
    }
}

pub(crate) struct Actor {
    pub(crate) scope: Scope,
    pub(crate) token: String,
    pub(crate) browser: Browser,
}

async fn actor(
    db: &mut bilibi_database::Db,
    app: &'static bilibi_web::App,
    email: &str,
) -> Result<Actor, Error> {
    let login = app
        .user
        .login(db, email, bilibi_walkthrough_fixture::PASSWORD)
        .await?;
    let scope = app.security.guard(db, &login.token).await?;
    Ok(Actor {
        scope,
        token: login.token.clone(),
        browser: Browser {
            app,
            token: login.token,
        },
    })
}

pub(crate) fn verify(label: &str, ok: bool) -> Result<(), Error> {
    if !ok {
        return Err(format!("{label}: unexpected runtime result").into());
    }
    println!("{label}: verified");
    Ok(())
}

pub(crate) fn op(key: &str, input: Value) -> PlannedOperation {
    PlannedOperation {
        key: key.into(),
        input,
    }
}

pub(crate) async fn plan_commit(
    db: &mut bilibi_database::Db,
    plans: &Plans,
    who: &Actor,
    ops: &[PlannedOperation],
) -> Result<Value, Error> {
    let review = plans.preview(db, &who.browser, ops).await?;
    if review["valid"] != true {
        return Err(format!("expected valid plan preview, got: {}", review["results"]).into());
    }
    let committed = plans.commit(db, &who.scope, &who.browser, ops).await?;
    Ok(committed["results"][0]["result"]["result"].clone())
}

async fn fire(
    db: &mut bilibi_database::Db,
    state: &mut State,
    who: &Actor,
    payload: Value,
) -> Result<LiveBody, Error> {
    Ok(state
        .update(LiveRequest {
            db,
            scope: &who.scope,
            credential: &who.token,
            input: LiveInput::Event(&payload),
        })
        .await?)
}

pub(crate) async fn fire_with_permit(
    db: &mut bilibi_database::Db,
    app: &bilibi_web::App,
    service: &'static str,
    state: &mut State,
    who: &Actor,
    payload: Value,
) -> Result<LiveBody, Error> {
    let name = payload["type"].as_str().unwrap_or("").to_owned();
    let pages = app
        .services
        .get::<bilibi_agent_api::page::PageContracts>(bilibi_agent_api::page::SERVICE)?;
    let event = bilibi_database::page_write::Event {
        service,
        permit: pages.permit(service, &name),
        name,
    };
    bilibi_database::page_write::during(event, fire(db, state, who, payload)).await
}

pub(crate) async fn mount_page(
    db: &mut bilibi_database::Db,
    page: &PageService<Scope, DbError>,
    who: &Actor,
    operation: &'static str,
    path: HashMap<String, String>,
    query: HashMap<String, String>,
) -> Result<State, Error> {
    let mut state = page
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
        .ok_or("page not live")?;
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

#[tokio::main]
async fn main() -> Result<(), Error> {
    if std::env::var("BILIBI_FACTORY_FIXTURE").as_deref() != Ok("disposable") {
        return Err("set BILIBI_FACTORY_FIXTURE=disposable".into());
    }
    let origin = std::env::var("APP_ORIGIN").unwrap_or_else(|_| "http://localhost:35595".into());
    let pool = bilibi_database_pool::pool(&std::env::var("DATABASE_URL")?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    bilibi_walkthrough_fixture::install(db).await?;
    bilibi_walkthrough_fixture::set_instance_role(db, "development").await?;
    db.get()
        .await?
        .batch_execute(
            "INSERT INTO persons(id,tenant_id,name,code,kind,email) VALUES(4,1,'Lee Viewer','factory_viewer','human','lee@example.test') ON CONFLICT DO NOTHING;
             UPDATE users SET person_id=4 WHERE tenant_id=1 AND id=2 AND person_id IS NULL;
             INSERT INTO user_desks(tenant_id,user_id,company_id) SELECT 1,id,1 FROM users WHERE tenant_id=1 AND id=2 ON CONFLICT DO NOTHING;",
        )
        .await?;
    let app: &'static bilibi_web::App = Box::leak(Box::new(bilibi_web::App::new(&pool, &origin)?));
    let modules = bilibi_web::modules()?;
    bilibi_database::seeds::run(db, &modules, app.services.catalog()?, &app.services).await?;
    app.step_up.set_enforced(false);
    app.services
        .get::<Grants>("base/authz.grants")?
        .reconcile(db)
        .await?;

    let manager = actor(db, app, "manager@example.test").await?;
    let viewer = actor(db, app, "viewer@example.test").await?;
    let inventory = app
        .services
        .get::<Inventory>(bilibi_factory_inventory::SERVICE)?;
    let pe = app
        .services
        .get::<ProductionExecution>(bilibi_factory_production_execution::SERVICE)?;
    let registry = app.services.get::<Registry>("base/agent_api.registry")?;
    let plans = app.services.get::<Plans>("base/agent_api.plans")?;
    let pd_pages = app
        .services
        .get::<PageService<Scope, DbError>>("factory/product_definition.pages")?;
    let pe_pages = app
        .services
        .get::<PageService<Scope, DbError>>("factory/production_execution.pages")?;

    // 1. Seed minimal inventory prerequisites (units, location, items, stock).
    let unit_kg = inventory
        .create_unit(
            db,
            &manager.scope,
            1,
            &NewUnit {
                code: "kg".into(),
                name: "Kilogram".into(),
            },
        )
        .await?;
    let unit_ea = inventory
        .create_unit(
            db,
            &manager.scope,
            1,
            &NewUnit {
                code: "ea".into(),
                name: "Each".into(),
            },
        )
        .await?;
    let loc_main = inventory
        .create_location(
            db,
            &manager.scope,
            1,
            &NewLocation {
                code: "WH-MAIN".into(),
                name: "Main Warehouse".into(),
                cost_center: None,
            },
        )
        .await?;
    let other = inventory
        .create_location(
            db,
            &manager.scope,
            1,
            &NewLocation {
                code: "ANNEX".into(),
                name: "Annex".into(),
                cost_center: None,
            },
        )
        .await?;
    let raw_a = inventory
        .create_item(
            db,
            &manager.scope,
            1,
            &NewItem {
                sku: "RM-BASE".into(),
                title: "Base Compound".into(),
                status: Some("active".into()),
                currency_code: Some("MYR".into()),
                ..Default::default()
            },
        )
        .await?;
    let raw_b = inventory
        .create_item(
            db,
            &manager.scope,
            1,
            &NewItem {
                sku: "RM-ADD".into(),
                title: "Additive Agent".into(),
                status: Some("active".into()),
                currency_code: Some("MYR".into()),
                ..Default::default()
            },
        )
        .await?;
    let fg_item = inventory
        .create_item(
            db,
            &manager.scope,
            1,
            &NewItem {
                sku: "FG-SHEET".into(),
                title: "Finished Sheet".into(),
                status: Some("active".into()),
                currency_code: Some("MYR".into()),
                ..Default::default()
            },
        )
        .await?;
    let fg_demo_item = inventory
        .create_item(
            db,
            &manager.scope,
            1,
            &NewItem {
                sku: "FG-DEMO".into(),
                title: "Demo Composite".into(),
                status: Some("active".into()),
                currency_code: Some("MYR".into()),
                ..Default::default()
            },
        )
        .await?;
    for (item_id, u) in [
        (raw_a.id, unit_kg.id),
        (raw_b.id, unit_kg.id),
        (fg_item.id, unit_kg.id),
        (fg_demo_item.id, unit_kg.id),
    ] {
        inventory
            .register_material(
                db,
                &manager.scope,
                1,
                item_id,
                u,
                &MaterialTyping::default(),
            )
            .await?;
    }
    inventory
        .record_receipt(
            db,
            &manager.scope,
            1,
            &PostingRequest {
                request_id: "seed-raw-stock".into(),
                evidence: "Initial fixture stock receipt".into(),
                effective_at: Some(
                    std::time::SystemTime::now() - std::time::Duration::from_secs(3600),
                ),
                lines: vec![
                    StockLine {
                        item_id: raw_a.id,
                        location_id: Some(loc_main.id),
                        quantity: Decimal::from(500),
                        observation: Observation::Measured,
                        ..Default::default()
                    },
                    StockLine {
                        item_id: raw_b.id,
                        location_id: Some(loc_main.id),
                        quantity: Decimal::from(200),
                        observation: Observation::Measured,
                        ..Default::default()
                    },
                ],
                ..Default::default()
            },
        )
        .await?;

    let client = bilibi_walkthrough_fixture::checking().await?;
    let product_id = core_products::goods(&**client, 1, "PROD-SHEET", "Finished Sheet").await?;
    let demo_product_id =
        core_products::goods(&**client, 1, "PROD-DEMO", "Guided Editor Demo").await?;

    // 2. Verify Product Definition agent operation discovery & AI parity.
    let found = {
        let client = db.get().await?;
        registry
            .search(
                &**client,
                &manager.scope,
                "formula",
                SearchOptions::default(),
            )
            .await?
    };
    verify(
        "agent discovery finds factory.product_definition.formula.publish",
        found
            .iter()
            .any(|o| o["key"] == "factory.product_definition.formula.publish"),
    )?;
    let rtype = plan_commit(
        db,
        &plans,
        &manager,
        &[op(
            "factory.product_definition.resource_type.create",
            json!({"company_id": 1, "code": "LINE", "name": "Production Line", "property_definitions": []}),
        )],
    )
    .await?;
    let rtype_id = rtype["resource_type"]["id"].as_i64().unwrap();
    let res = plan_commit(
        db,
        &plans,
        &manager,
        &[op(
            "factory.product_definition.resource.create",
            json!({"company_id": 1, "code": "LINE-01", "name": "Line 1", "resource_type_id": rtype_id, "properties": {}}),
        )],
    )
    .await?;
    let resource_id = res["resource"]["id"].as_i64().unwrap();
    verify("agent created resource type and resource", resource_id > 0)?;

    plan_commit(
        db,
        &plans,
        &manager,
        &[op(
            "factory.product_definition.definition.create",
            json!({"company_id": 1, "product_id": product_id, "item_id": fg_item.id}),
        )],
    )
    .await?;

    let bad_prop = plans
        .preview(
            db,
            &manager.browser,
            &[op(
                "factory.product_definition.formula.publish",
                json!({
                    "company_id": 1,
                    "product_id": product_id,
                    "lines": [
                        {"item_id": raw_a.id, "unit_id": unit_kg.id, "role": "input", "quantity": "10"},
                        {"item_id": fg_item.id, "unit_id": unit_ea.id, "role": "output", "quantity": "1", "output_role": "primary"}
                    ],
                    "process_config": {
                        "properties": {
                            "thickness": {"label": "Thickness", "value": "0.5", "unit": "mm", "min": "1.0", "max": "0.2"}
                        }
                    }
                }),
            )],
        )
        .await?;
    verify(
        "invalid BOM property min > max refused",
        bad_prop["valid"] == false,
    )?;

    let f1 = plan_commit(
        db,
        &plans,
        &manager,
        &[op(
            "factory.product_definition.formula.publish",
            json!({
                "company_id": 1,
                "product_id": product_id,
                "lines": [
                    {"item_id": raw_a.id, "unit_id": unit_kg.id, "role": "input", "quantity": "12.5"},
                    {"item_id": raw_b.id, "unit_id": unit_kg.id, "role": "input", "quantity": "2.5"},
                    {"item_id": fg_item.id, "unit_id": unit_kg.id, "role": "output", "quantity": "15.0", "output_role": "primary"}
                ],
                "process_config": {
                    "process_family": "extrusion",
                    "properties": {
                        "solid_content": {"label": "Solid content", "value": "55", "unit": "%", "min": "53", "max": "57"},
                        "width": {"label": "Width", "value": "1250", "unit": "mm", "min": "1245", "max": "1255"},
                        "thickness": {"label": "Thickness", "value": "0.05", "unit": "mm"},
                        "target_yield": {"label": "Yield", "value": "94", "unit": "%"}
                    }
                }
            }),
        )],
    )
    .await?;
    verify(
        "agent published formula v1 with BOM properties",
        f1["formula_revision"]["version"] == 1,
    )?;

    let r1 = plan_commit(
        db,
        &plans,
        &manager,
        &[op(
            "factory.product_definition.routing.publish",
            json!({
                "company_id": 1,
                "product_id": product_id,
                "operations": [
                    {"code": "FORM", "sequence": 10, "inputs": [raw_a.id, raw_b.id], "outputs": [fg_item.id], "allowed_resource_ids": [resource_id]}
                ]
            }),
        )],
    )
    .await?;
    verify(
        "agent published routing v1",
        r1["routing_revision"]["version"] == 1,
    )?;

    // 3. Drive guided visual Formula & Routing editor via ProductPanel PageService (PageContracts).
    let mut panel = mount_page(
        db,
        &pd_pages,
        &manager,
        "product-panel",
        HashMap::from([("product_id".into(), product_id.to_string())]),
        HashMap::new(),
    )
    .await?;
    let body = fire_with_permit(
        db,
        app,
        "factory/product_definition.pages",
        &mut panel,
        &manager,
        json!({"type": "formula_clone", "id": "1"}),
    )
    .await?;
    verify(
        "guided formula editor clones v1 into structured inputs",
        body.html.contains("New formula revision (from v1)")
            && body.html.contains("solid_content")
            && !body.html.contains("Lines (JSON)"),
    )?;
    let _ = fire_with_permit(
        db,
        app,
        "factory/product_definition.pages",
        &mut panel,
        &manager,
        json!({"type": "formula_change_input", "fin[row]": "0", "fin[item_id]": raw_a.id.to_string(), "fin[unit_id]": unit_kg.id.to_string(), "fin[quantity]": "13.0", "fin[hold_hours]": ""}),
    )
    .await?;
    let _ = fire_with_permit(
        db,
        app,
        "factory/product_definition.pages",
        &mut panel,
        &manager,
        json!({"type": "formula_change_output", "fout[row]": "0", "fout[item_id]": fg_item.id.to_string(), "fout[unit_id]": unit_kg.id.to_string(), "fout[quantity]": "15.5", "fout[output_role]": "primary"}),
    )
    .await?;
    let pub_f = fire_with_permit(
        db,
        app,
        "factory/product_definition.pages",
        &mut panel,
        &manager,
        json!({"type": "publish_formula"}),
    )
    .await?;
    verify(
        "guided formula editor publishes v2 through PageContracts",
        pub_f.html.contains("Formula revision published.") && pub_f.html.contains("v2"),
    )?;
    let _ = fire_with_permit(
        db,
        app,
        "factory/product_definition.pages",
        &mut panel,
        &manager,
        json!({"type": "routing_clone", "id": "1"}),
    )
    .await?;
    let pub_r = fire_with_permit(
        db,
        app,
        "factory/product_definition.pages",
        &mut panel,
        &manager,
        json!({"type": "publish_routing"}),
    )
    .await?;
    verify(
        "guided routing editor publishes v2 through PageContracts",
        pub_r.html.contains("Routing revision published.") && pub_r.html.contains("v2"),
    )?;

    let mut viewer_panel = mount_page(
        db,
        &pd_pages,
        &viewer,
        "product-panel",
        HashMap::from([("product_id".into(), product_id.to_string())]),
        HashMap::new(),
    )
    .await?;
    let denied = fire_with_permit(
        db,
        app,
        "factory/product_definition.pages",
        &mut viewer_panel,
        &viewer,
        json!({"type": "formula_open"}),
    )
    .await?;
    verify(
        "viewer denied formula edit",
        denied.html.contains("You do not have permission"),
    )?;

    let (order_id, ai_order_id) = orders::prove_orders(
        db,
        app,
        &pe,
        &pe_pages,
        &registry,
        &plans,
        &manager,
        &orders::OrderProofIds {
            product_id,
            unit_kg_id: unit_kg.id,
            raw_b_id: raw_b.id,
            other_id: other.id,
            raw_a_id: raw_a.id,
            fg_item_id: fg_item.id,
            loc_main_id: loc_main.id,
            resource_id,
        },
    )
    .await?;

    let pd = app
        .services
        .get::<bilibi_factory_product_definition::ProductDefinition>(
            bilibi_factory_product_definition::SERVICE,
        )?;
    fixes_49::prove_fixes_49(
        db,
        app,
        &inventory,
        &pd,
        &pe,
        &pd_pages,
        &pe_pages,
        &plans,
        &manager,
        &fixes_49::Fix49Ids {
            product_id,
            unit_kg_id: unit_kg.id,
            raw_a_id: raw_a.id,
            fg_item_id: fg_item.id,
            loc_main_id: loc_main.id,
            resource_id,
        },
    )
    .await?;

    println!("lifecycle-and-editor proof complete (product={product_id}, demo_product={demo_product_id}, order_ended={order_id}, order_started={ai_order_id})");

    if std::env::var("BILIBI_LIFECYCLE_SERVE").as_deref() == Ok("yes") {
        let bind = std::env::var("BIND_ADDR").unwrap_or_else(|_| "127.0.0.1:35595".into());
        let listener = tokio::net::TcpListener::bind(&bind).await?;
        println!("Serving Factory lifecycle & editor at {origin} (product /products/{product_id}, demo /products/{demo_product_id}, orders /factory/orders)");
        axum::serve(listener, bilibi_web::staff_router(app.clone())).await?;
    }
    Ok(())
}
