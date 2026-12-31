//! H6 runtime proof through real authenticated registry/plans and optional
//! HTTP/MCP edges. No unit-test harness or production data. Run once against
//! a freshly migrated disposable database; plan codes and tokens stay private.
use bilibi_agent::{
    AgentAccess, AuthorizeParams, ClientRegistration, CodeExchange, Decision, CLIENT_ID,
};
use bilibi_agent_api::{
    plans::{PlanAuthority, PlanIdentity, PlannedOperation, Plans},
    Registry, SearchOptions,
};
use bilibi_authz::{
    grants::Grants, CapabilityDefinition, RoleDefinition, VocabularyContribution, VOCABULARY,
};
use bilibi_factory_inventory::{
    Inventory, MaterialTyping, NewItem, NewLocation, NewUnit, PostingRequest, StockLine,
};
use bilibi_factory_product_definition::{NewResource, NewResourceType, ProductDefinition};
use bilibi_tenancy::{ProofFuture, Scope};
use bilibi_walkthrough_fixture::registry::{Contribution, Provenance};
use serde_json::{json, Value};
use std::time::{Duration, SystemTime};
use tokio_postgres::Transaction;

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();
bilibi_walkthrough_fixture::inventory::submit! { Contribution::new(VOCABULARY,"factory.h6.roles",Provenance {module:"base/authz",source:file!(),line:line!()}, &VocabularyContribution {
    domains:&[],verbs:&[],capabilities:&[] as &[CapabilityDefinition],system_principals:&[],
    roles:&[
        RoleDefinition {code:"manager",name:"manager",description:"Walkthrough fixture role",grant_all:false,capabilities:&["factory.production-execution.floor.view","factory.production-execution.configuration.view","factory.production-execution.configuration.manage","factory.product-definition.configuration.view","factory.product-definition.configuration.manage","products.view","products.manage","factory.inventory.configuration.view","factory.inventory.configuration.manage", "factory.inventory.valuation.manage", "factory.inventory.catalog.manage", "factory.inventory.stock.post", "factory.inventory.valuation.view", "factory.inventory.production.post", "factory.production-execution.operation.complete","commerce.inventory.item.create","commerce.inventory.item.view"]},
        RoleDefinition {code:"viewer",name:"viewer",description:"Walkthrough fixture role",grant_all:false,capabilities:&["factory.production-execution.floor.view"]},
    ],
}) }
type Error = Box<dyn std::error::Error>;
const CREATE: &str = "factory.production_execution.order.create";
const GET: &str = "factory.production_execution.order.get";
const COMPLETE: &str = "factory.production_execution.operation.complete";
const OVERRIDES: &str = "factory.production_execution.hold_override.list";
const OVERRIDE: &str = "factory.production-execution.material-hold.override";
struct Browser {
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
struct Actor {
    scope: Scope,
    browser: Browser,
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
    Ok(Actor {
        scope: app.security.guard(db, &login.token).await?,
        browser: Browser {
            app,
            token: login.token,
        },
    })
}
fn verify(label: &str, correct: bool) -> Result<(), Error> {
    if !correct {
        return Err(format!("{label}: unexpected runtime result").into());
    }
    println!("{label}: verified");
    Ok(())
}
fn op(key: &str, input: Value) -> PlannedOperation {
    PlannedOperation {
        key: key.into(),
        input,
    }
}
async fn preview(
    db: &mut bilibi_database::Db,
    plans: &Plans,
    who: &Actor,
    ops: &[PlannedOperation],
) -> Result<Value, Error> {
    let review = plans.preview(db, &who.browser, ops).await?;
    if review["valid"] != true {
        return Err(format!("unexpected invalid review: {}", review["results"]).into());
    }
    Ok(review)
}
async fn commit(
    db: &mut bilibi_database::Db,
    plans: &Plans,
    who: &Actor,
    _review: &Value,
    ops: &[PlannedOperation],
) -> bilibi_agent_api::Result<Value> {
    plans.commit(db, &who.scope, &who.browser, ops).await
}
async fn run(
    db: &mut bilibi_database::Db,
    plans: &Plans,
    who: &Actor,
    ops: &[PlannedOperation],
) -> Result<Value, Error> {
    let review = preview(db, plans, who, ops).await?;
    Ok(commit(db, plans, who, &review, ops).await?["results"][0]["result"]["result"].clone())
}
async fn read(
    registry: &Registry,
    db: &mut bilibi_database::Db,
    who: &Actor,
    key: &str,
    input: Value,
) -> bilibi_agent_api::Result<Value> {
    Ok(registry.read(db, &who.scope, key, &input).await?["result"].clone())
}
async fn counts(db: &bilibi_database::Db) -> Result<Vec<i64>, Error> {
    let client = db.get().await?;
    let mut counts = Vec::new();
    for table in [
        "factory_production_orders",
        "factory_operation_executions",
        "factory_inventory_transactions",
        "factory_inventory_transaction_entries",
        "factory_inventory_identities",
        "factory_material_hold_overrides",
        "base_audit_mutations",
    ] {
        counts.push(
            client
                .query_one(&format!("SELECT count(*) FROM {table}"), &[])
                .await?
                .get(0),
        );
    }
    Ok(counts)
}
async fn denials(db: &bilibi_database::Db, capability: &str) -> Result<i64, Error> {
    Ok(db
        .get()
        .await?
        .query_one(
            "SELECT count(*) FROM authz_decision_log WHERE tenant_id=1 AND user_id=1 AND capability=$1 AND NOT allowed",
            &[&capability],
        )
        .await?
        .get(0))
}
async fn reject(
    db: &mut bilibi_database::Db,
    plans: &Plans,
    who: &Actor,
    key: &str,
    input: Value,
    reason: &str,
) -> Result<(), Error> {
    let review = plans.preview(db, &who.browser, &[op(key, input)]).await?;
    verify(
        reason,
        review["valid"] == false
            && review["plan_code"].is_null()
            && review["results"].to_string().contains(reason),
    )
}
#[tokio::main]
async fn main() -> Result<(), Error> {
    if std::env::var("BILIBI_FACTORY_FIXTURE").as_deref() != Ok("disposable") {
        return Err("set BILIBI_FACTORY_FIXTURE=disposable".into());
    }
    let pool = bilibi_database_pool::pool(&std::env::var("DATABASE_URL")?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    if counts(db).await?[0] != 0 {
        return Err("use a freshly migrated disposable database".into());
    }
    bilibi_walkthrough_fixture::install(db).await?;
    bilibi_walkthrough_fixture::set_instance_role(db, "development").await?;
    let app: &'static bilibi_web::App = Box::leak(Box::new(bilibi_web::App::new(
        &pool,
        "http://localhost:35762",
    )?));
    let modules = bilibi_web::modules()?;
    bilibi_database::seeds::run(db, &modules, app.services.catalog()?, &app.services).await?;
    // Grants ask for Base Step-up and no fixture account enrolls an
    // authenticator: turn enforcement off, as `BILIBI_ENV=development` does.
    app.step_up.set_enforced(false);
    let grants = app.services.get::<Grants>("base/authz.grants")?;
    grants.reconcile(db).await?;
    let registry = app.services.get::<Registry>("base/agent_api.registry")?;
    let plans = app.services.get::<Plans>("base/agent_api.plans")?;
    let inventory = app
        .services
        .get::<Inventory>(bilibi_factory_inventory::SERVICE)?;
    let pd = app
        .services
        .get::<ProductDefinition>(bilibi_factory_product_definition::SERVICE)?;
    let manager = actor(db, app, "manager@example.test").await?;
    let other = actor(db, app, "manager@other.example.test").await?;
    let admin = actor(db, app, "admin@example.test").await?;
    let person = app
        .services
        .get::<bilibi_person::PersonService>(bilibi_person::SERVICE)?
        .create(
            db,
            &admin.scope,
            &bilibi_person::PersonInput {
                name: "Factory proof viewer".into(),
                kind: bilibi_person::PersonKind::Human,
                email: None,
                phone: None,
            },
        )
        .await?;
    app.user.link_person(db, &admin.scope, 2, person.id).await?;
    app.user.set_desk(db, &admin.scope, 1, 2, true).await?;
    let viewer = actor(db, app, "viewer@example.test").await?;

    let client = db.get().await?;
    let found = registry
        .search(
            &**client,
            &manager.scope,
            "production",
            SearchOptions {
                limit: 50,
                ..Default::default()
            },
        )
        .await?;
    verify(
        "discovery finds the reviewed completion",
        found.iter().any(|v| v["key"] == COMPLETE),
    )?;
    let described = registry
        .describe(&**client, &manager.scope, COMPLETE)
        .await?;
    verify(
        "completion is a safe write",
        described["safe_write"] == true && described["disposition"] == "plan",
    )?;
    verify(
        "the production guide is available",
        registry
            .guide(&**client, &viewer.scope, "factory.production_execution")
            .await?["body"]
            .as_str()
            .is_some(),
    )?;

    let native_unit = inventory
        .create_unit(
            db,
            &manager.scope,
            1,
            &NewUnit {
                code: "native".into(),
                name: "native".into(),
            },
        )
        .await?
        .id;
    let location = inventory
        .create_location(
            db,
            &manager.scope,
            1,
            &NewLocation {
                code: "H6".into(),
                name: "Operation location".into(),
                cost_center: None,
            },
        )
        .await?
        .id;
    let mut items = Vec::new();
    for code in ["H6-INPUT", "H6-OUTPUT"] {
        items.push(
            inventory
                .create_material(
                    db,
                    &manager.scope,
                    1,
                    &NewItem {
                        sku: code.into(),
                        title: code.into(),
                        status: Some("active".into()),
                        currency_code: Some("MYR".into()),
                        ..Default::default()
                    },
                    native_unit,
                    &MaterialTyping::default(),
                )
                .await?
                .item_id,
        );
    }
    let resource_type = pd
        .create_resource_type(
            db,
            &manager.scope,
            1,
            &NewResourceType {
                code: "h6".into(),
                name: "Operation resources".into(),
                property_definitions: vec![],
            },
        )
        .await?;
    let resource = pd
        .create_resource(
            db,
            &manager.scope,
            1,
            &NewResource {
                code: "h6".into(),
                name: "Operation resource".into(),
                resource_type_id: resource_type.id,
                properties: Default::default(),
            },
        )
        .await?
        .id;
    // One plan creates the Core product and links its definition: the second
    // step's product_id is {"$ref":"1.id"}, resolved when the plan saves.
    let linked = [
        op(
            "core.product.create",
            json!({"code":"H6","name":"Operation definition","kind":"goods","base_unit":"unit"}),
        ),
        op(
            "factory.product_definition.definition.create",
            json!({"company_id":1,"product_id":{"$ref":"1.id"},"item_id":items[1]}),
        ),
    ];
    preview(db, &plans, &manager, &linked).await?;
    let linked = commit(db, &plans, &manager, &json!({}), &linked).await?;
    let product = linked["results"][0]["result"]["result"]["id"]
        .as_i64()
        .ok_or("new product id")?;
    verify(
        "a definition links the product an earlier plan step creates",
        linked["results"][1]["result"]["result"]["definition"]["product_id"].as_i64()
            == Some(product),
    )?;
    pd.publish_formula(db, &manager.scope,1,product,&json!({"lines":[
        {"item_id":items[0],"unit_id":native_unit,"role":"input","quantity":"3","material_hold_rule":{"hours":2}},
        {"item_id":items[1],"unit_id":native_unit,"role":"output","quantity":"3"}]})).await?;
    let mut routing = json!({"operations":[{"code":"operate","sequence":1,
        "inputs":[items[0]],"outputs":[items[1]],"allowed_resource_ids":[resource]}]});
    pd.publish_routing(db, &manager.scope, 1, product, &routing)
        .await?;
    let receipt = inventory
        .record_receipt(
            db,
            &manager.scope,
            1,
            &PostingRequest {
                request_id: "h6-source".into(),
                evidence: "source observation".into(),
                effective_at: Some(SystemTime::now() - Duration::from_secs(3600)),
                lines: vec![StockLine {
                    item_id: items[0],
                    location_id: Some(location),
                    quantity: "30".parse()?,
                    identity: Some(serde_json::from_value(
                        json!({"kind":"lot","code":"H6-SOURCE"}),
                    )?),
                    ..Default::default()
                }],
                ..Default::default()
            },
        )
        .await?;
    let identity = receipt
        .entries
        .iter()
        .find_map(|e| e.identity_id)
        .ok_or("source identity")?;
    // The Z suffix denotes UTC, independent of the PostgreSQL session zone.
    let times = db.get().await?.query_one("SELECT to_char((now()-interval '30 minutes') AT TIME ZONE 'UTC','YYYY-MM-DD\"T\"HH24:MI:SS.US\"Z\"'),to_char((now()-interval '1 minute') AT TIME ZONE 'UTC','YYYY-MM-DD\"T\"HH24:MI:SS.US\"Z\"')",&[]).await?;
    let (started, completed): (String, String) = (times.get(0), times.get(1));
    let order_input = json!({"company_id":1,"code":"H6-ORDER","kind":"order","product_id":product,"formula_version":1,"routing_version":1,"demand_ref":"source ref",
        "work_plan":{"target_quantity":"3.00","target_unit_id":native_unit,"due_on":"2030-01-15",
        "instructions":[{"operation":"operate","instructions":"Check the first unit."}]}});
    let ops = [op(CREATE, order_input.clone())];
    let before = counts(db).await?;
    let review = preview(db, &plans, &manager, &ops).await?;
    verify(
        "order preview leaves business and audit rows unchanged",
        before == counts(db).await?,
    )?;
    verify(
        "direct write refused",
        read(&registry, db, &manager, CREATE, order_input.clone())
            .await
            .is_err(),
    )?;
    reject(
        db,
        &plans,
        &viewer,
        CREATE,
        order_input.clone(),
        "missing_capability",
    )
    .await?;
    let done = commit(db, &plans, &manager, &review, &ops).await?;
    let created = &done["results"][0]["result"]["result"]["order"];
    let order = created["id"].as_i64().ok_or("order id")?;
    routing["operations"][0]["code"] = json!("revised");
    pd.publish_routing(db, &manager.scope, 1, product, &routing)
        .await?;
    let lookup = json!({"company_id":1,"order_id":order});
    let detail = read(&registry, db, &viewer, GET, lookup.clone()).await?;
    let plan = &detail["work_plan"];
    verify(
        "a floor viewer reads the original instructions after a routing change without seeing costs",
        plan == &created["work_plan"]
            && plan["quantity"] == "3.00"
            && plan["unit"] == "native"
            && plan["due_on"] == "2030-01-15"
            && plan["operations"] == json!([{"sequence":1,"code":"operate","instructions":"Check the first unit."}])
            && detail.get("material_costs").is_none()
            && detail.get("wip_reliefs").is_none(),
    )?;
    let valued = read(&registry, db, &manager, GET, lookup.clone()).await?;
    verify(
        "a valuation reader gets the same instructions alongside costs",
        &valued["work_plan"] == plan
            && valued["material_costs"].is_array()
            && valued["wip_reliefs"].is_array(),
    )?;
    verify(
        "another tenant cannot read the saved instructions",
        read(&registry, db, &other, GET, lookup).await.is_err(),
    )?;
    let custom_input = json!({
        "company_id":1,"code":"H6-CUSTOM","description":"Custom job",
        "work_plan":{"steps":[{"code":"prepare","instructions":"Check the quantity."},{"code":"finish"}]}
    });
    let custom = run(db, &plans, &manager, &[op(CREATE, custom_input)]).await?;
    let detail = read(
        &registry,
        db,
        &viewer,
        GET,
        json!({"company_id":1,"order_id":custom["order"]["id"]}),
    )
    .await?;
    verify(
        "an unstarted custom job keeps its steps in order",
        detail["work_plan"] == custom["order"]["work_plan"]
            && detail["work_plan"]["operations"][0]["instructions"] == "Check the quantity."
            && detail["work_plan"]["operations"][1]["code"] == "finish",
    )?;
    verify(
        "single-use plan",
        commit(db, &plans, &manager, &review, &ops).await.is_err(),
    )?;
    reject(
        db,
        &plans,
        &manager,
        CREATE,
        order_input.clone(),
        "has already been taken",
    )
    .await?;
    let mut bad = order_input.clone();
    bad["code"] = json!("BAD");
    bad["formula_version"] = json!(99);
    reject(db, &plans, &manager, CREATE, bad, "revision").await?;
    let base = json!({"company_id":1,"order_id":order,"request_id":"h6-live","operation_code":"operate","resource_id":resource,
        "started_at":started,"completed_at":completed,"evidence":"operation observation",
        "inputs":[{"item_id":items[0],"location_id":location,"identity_id":identity,"quantity":"3","observation":"measured"}],
        "outputs":[{"item_id":items[1],"location_id":location,"quantity":"3","observation":"counted","identity":{"kind":"lot","code":"H6-OUTPUT"}}]});
    reject(
        db,
        &plans,
        &manager,
        COMPLETE,
        base.clone(),
        "Order is not started",
    )
    .await?;
    let rel_ops = [op(
        "factory.production_execution.order.release",
        json!({"company_id": 1, "order_id": order, "version": 1}),
    )];
    let rel_review = preview(db, &plans, &manager, &rel_ops).await?;
    commit(db, &plans, &manager, &rel_review, &rel_ops).await?;
    reject(
        db,
        &plans,
        &manager,
        COMPLETE,
        base.clone(),
        "Order is not started",
    )
    .await?;
    let start_ops = [op(
        "factory.production_execution.order.start",
        json!({"company_id": 1, "order_id": order, "version": 2}),
    )];
    let start_review = preview(db, &plans, &manager, &start_ops).await?;
    commit(db, &plans, &manager, &start_review, &start_ops).await?;
    let workflow = app
        .services
        .get::<bilibi_workflow::Engine>(bilibi_workflow::SERVICE)?;
    let wf_history = workflow
        .history(
            db,
            &manager.scope,
            "factory.production_order",
            order,
            None,
            50,
        )
        .await?;
    verify(
        "agent release and start append Workflow history and outbox rows",
        wf_history.entries.len() == 2
            && wf_history.entries[0].from_status == "created"
            && wf_history.entries[0].status == "released"
            && wf_history.entries[1].from_status == "released"
            && wf_history.entries[1].status == "started"
            && db
                .get()
                .await?
                .query_one(
                    "SELECT count(*) FROM base_workflow_transition_outbox o JOIN base_workflow_status_history h ON h.id=o.history_id JOIN base_workflow_bindings b ON b.id=h.binding_id WHERE b.tenant_id=1 AND b.subject_type='factory.production_order' AND b.subject_id=$1",
                    &[&order],
                )
                .await?
                .get::<_, i64>(0)
                == 2,
    )?;
    reject(
        db,
        &plans,
        &manager,
        COMPLETE,
        base.clone(),
        "Material held",
    )
    .await?;
    let mut live = base.clone();
    live["hold_override"] = json!({"reason":"authorized early use"});
    let before = counts(db).await?;
    let denied = denials(db, OVERRIDE).await?;
    reject(
        db,
        &plans,
        &manager,
        COMPLETE,
        live.clone(),
        "missing_capability",
    )
    .await?;
    verify(
        "refused hold override keeps its authorization decision, not business/audit effects",
        denials(db, OVERRIDE).await? == denied + 1 && before == counts(db).await?,
    )?;
    grants
        .set_direct(
            db,
            &admin.scope,
            manager.scope.user(),
            OVERRIDE,
            Some(bilibi_authz::grants::Direct::Allow(
                bilibi_authz::Reach::All,
            )),
        )
        .await?;
    let ops = [op(COMPLETE, live.clone())];
    let before = counts(db).await?;
    let review = preview(db, &plans, &manager, &ops).await?;
    let repeat = preview(db, &plans, &manager, &ops).await?;
    verify(
        "live hold and generated identity reviews are stable and leave no business/audit rows",
        review["results"] == repeat["results"] && before == counts(db).await?,
    )?;
    let done = commit(db, &plans, &manager, &review, &ops).await?;
    let result = &done["results"][0]["result"]["result"];
    let execution = result["execution"]["id"].as_i64().ok_or("execution id")?;
    verify(
        "completion records the signed-in operator and preserves the supplied times",
        result["execution"]["source"] == "live"
            && result["execution"]["operator_type"] == "user"
            && result["execution"]["operator_id"] == manager.scope.user()
            && result["execution"]["started_at"] == started.parse::<jiff::Timestamp>()?.to_string()
            && result["execution"]["completed_at"]
                == completed.parse::<jiff::Timestamp>()?.to_string(),
    )?;
    let output_identity = result["entries"]
        .as_array()
        .and_then(|es| {
            es.iter()
                .find(|e| e["item_id"] == items[1] && e["role"] == "stock")
        })
        .and_then(|e| e["identity_id"].as_i64())
        .ok_or("output identity id")?;
    verify(
        "commit returns a resolvable generated identity",
        inventory
            .get_identity(db, &manager.scope, 1, output_identity)
            .await?
            .code
            == "H6-OUTPUT",
    )?;
    let holds = read(
        &registry,
        db,
        &viewer,
        OVERRIDES,
        json!({"company_id":1,"execution_id":execution}),
    )
    .await?;
    verify(
        "hold read records the signed-in approver and assigns the approval time",
        holds[0]["actor_id"] == manager.scope.user()
            && holds[0]["recorded_by_id"] == manager.scope.user()
            && holds[0]["source_transaction_id"] == receipt.id
            && holds[0]["evidence"].is_null()
            && holds[0]["occurred_at"]
                .as_str()
                .ok_or("hold approval time")?
                .parse::<jiff::Timestamp>()?
                > completed.parse::<jiff::Timestamp>()?,
    )?;
    grants
        .set_direct(
            db,
            &admin.scope,
            manager.scope.user(),
            OVERRIDE,
            Some(bilibi_authz::grants::Direct::Deny),
        )
        .await?;
    let before = counts(db).await?;
    let replay = run(db, &plans, &manager, &ops).await?;
    verify(
        "historical hold retry needs no new override grant and posts nothing",
        replay["replay"] == true && before == counts(db).await?,
    )?;
    let mut conflict = live.clone();
    conflict["evidence"] = json!("different");
    reject(
        db,
        &plans,
        &manager,
        COMPLETE,
        conflict,
        "This was already sent with different details. Reload and try again.",
    )
    .await?;
    grants
        .set_direct(
            db,
            &admin.scope,
            manager.scope.user(),
            OVERRIDE,
            Some(bilibi_authz::grants::Direct::Allow(
                bilibi_authz::Reach::All,
            )),
        )
        .await?;
    let mut next = live.clone();
    next["request_id"] = json!("h6-next");
    next["outputs"][0]["identity"]["code"] = json!("H6-NEXT");
    let next = [op(COMPLETE, next)];
    let review = preview(db, &plans, &manager, &next).await?;
    grants
        .set_direct(
            db,
            &admin.scope,
            manager.scope.user(),
            OVERRIDE,
            Some(bilibi_authz::grants::Direct::Deny),
        )
        .await?;
    let before = counts(db).await?;
    verify(
        "revoked hold override grant refuses commit with no partial effects",
        commit(db, &plans, &manager, &review, &next).await.is_err() && before == counts(db).await?,
    )?;
    grants
        .set_direct(
            db,
            &admin.scope,
            manager.scope.user(),
            OVERRIDE,
            Some(bilibi_authz::grants::Direct::Allow(
                bilibi_authz::Reach::All,
            )),
        )
        .await?;

    // Real individually feasible completions that overdraw together:
    // 1. Multi-step simulated preview catches cumulative overdraw with zero writes.
    // 2. When stock drops between a valid review and commit, the second operation
    //    failure rolls back every business and audit row and leaves the plan usable.
    let mut both = Vec::new();
    for suffix in ["a", "b"] {
        let mut input = base.clone();
        input["request_id"] = json!(format!("h6-atomic-{suffix}"));
        input["inputs"][0]["quantity"] = json!("20");
        input["outputs"][0]["quantity"] = json!("20");
        input["outputs"][0]["identity"]["code"] = json!(format!("H6-ATOMIC-{suffix}"));
        input["hold_override"] = json!({"reason":"authorized draw"});
        both.push(op(COMPLETE, input));
    }
    let before_preview = counts(db).await?;
    let overdrawn = plans.preview(db, &manager.browser, &both).await?;
    verify(
        "simulated preview catches cumulative overdraw without writing rows",
        overdrawn["valid"] == false
            && overdrawn["results"][0]["valid"] == true
            && overdrawn["results"][1]["valid"] == false
            && overdrawn["results"][1]
                .to_string()
                .contains("Insufficient stock")
            && before_preview == counts(db).await?,
    )?;
    // Replenish so the two-step preview passes, then draw stock back down before commit.
    inventory
        .record_correction(
            db,
            &manager.scope,
            1,
            &PostingRequest {
                request_id: "h6-replenish-for-preview".into(),
                evidence: "source quantity correction".into(),
                effective_at: Some(SystemTime::now() - Duration::from_secs(120)),
                reason: Some("additional quantity for multi-step preview".into()),
                corrects_transaction_id: Some(receipt.id),
                lines: vec![StockLine {
                    item_id: items[0],
                    location_id: Some(location),
                    quantity: "30".parse()?,
                    extended_cost: Some("0".parse()?),
                    identity_id: Some(identity),
                    ..Default::default()
                }],
                ..Default::default()
            },
        )
        .await?;
    let review = preview(db, &plans, &manager, &both).await?;
    inventory
        .record_correction(
            db,
            &manager.scope,
            1,
            &PostingRequest {
                request_id: "h6-draw-before-commit".into(),
                evidence: "source quantity correction".into(),
                effective_at: Some(SystemTime::now() - Duration::from_secs(120)),
                reason: Some("reduce stock before commit to trigger second-op failure".into()),
                corrects_transaction_id: Some(receipt.id),
                lines: vec![StockLine {
                    item_id: items[0],
                    location_id: Some(location),
                    quantity: "-30".parse()?,
                    extended_cost: Some("0".parse()?),
                    identity_id: Some(identity),
                    ..Default::default()
                }],
                ..Default::default()
            },
        )
        .await?;
    let before = counts(db).await?;
    verify(
        "second operation failure rolls back every business and audit row",
        commit(db, &plans, &manager, &review, &both).await.is_err() && before == counts(db).await?,
    )?;
    // The same code was not consumed by failure (now both lines can be drawn).
    inventory
        .record_correction(
            db,
            &manager.scope,
            1,
            &PostingRequest {
                request_id: "h6-replenish".into(),
                evidence: "source quantity correction".into(),
                effective_at: Some(SystemTime::now() - Duration::from_secs(120)),
                reason: Some("additional quantity on the source observation".into()),
                corrects_transaction_id: Some(receipt.id),
                lines: vec![StockLine {
                    item_id: items[0],
                    location_id: Some(location),
                    quantity: "30".parse()?,
                    extended_cost: Some("0".parse()?),
                    identity_id: Some(identity),
                    ..Default::default()
                }],
                ..Default::default()
            },
        )
        .await?;
    verify(
        "failed plan code remains usable after replenishment",
        commit(db, &plans, &manager, &review, &both).await.is_ok(),
    )?;
    let mut malformed = base.clone();
    malformed["posting_authority"] = json!("factory/production_execution");
    reject(
        db,
        &plans,
        &manager,
        COMPLETE,
        malformed,
        "posting_authority",
    )
    .await?;
    let mut malformed = base.clone();
    malformed["hold_override"] = json!({"reason":"x","recorded_by_id":42});
    reject(db, &plans, &manager, COMPLETE, malformed, "recorded_by_id").await?;
    for (parent, key, value) in [
        ("", "source", json!("import")),
        ("", "operator_type", json!("user")),
        ("", "operator_id", json!(42)),
        ("/hold_override", "evidence", json!("x")),
        ("/hold_override", "occurred_at", json!(started)),
        ("/hold_override", "approver", json!({"kind":"user","id":42})),
        ("/inputs/0", "unit_id", json!(native_unit)),
        ("/inputs/0", "conversion_version", json!(1)),
        ("/inputs/0", "evidence", json!("x")),
        ("/outputs/0", "identity_id", json!(identity)),
        ("/outputs/0/identity", "dimensions", json!({})),
        ("/variance", "units", json!([])),
    ] {
        let mut extra = base.clone();
        extra["hold_override"] = json!({"reason":"x"});
        extra["variance"] = json!({"shared":{"evidence":"x","reconciliation_basis":"x"}});
        extra.pointer_mut(parent).ok_or("completion field")?[key] = value;
        reject(db, &plans, &manager, COMPLETE, extra, key).await?;
    }
    let mut malformed = base.clone();
    malformed["inputs"][0]["quantity"] = json!(6.5);
    reject(db, &plans, &manager, COMPLETE, malformed, "quantity").await?;
    let mut historical = base.clone();
    historical["request_id"] = json!("h6-pre-epoch");
    historical["started_at"] = json!("1969-12-31T23:59:59Z");
    historical["inputs"] = json!([]);
    historical["outputs"][0]["identity"]["code"] = json!("H6-HISTORICAL");
    let before = counts(db).await?;
    reject(
        db,
        &plans,
        &manager,
        COMPLETE,
        historical,
        "Invalid execution",
    )
    .await?;
    verify(
        "unserializable historical time refuses without effects or panic",
        before == counts(db).await?,
    )?;
    verify(
        "another tenant cannot read hold evidence",
        read(
            &registry,
            db,
            &other,
            OVERRIDES,
            json!({"company_id":1,"execution_id":execution}),
        )
        .await
        .is_err(),
    )?;
    let before = counts(db).await?;
    let review = plans.preview(db, &other.browser, &[op(CREATE,json!({"company_id":1,"code":"CROSS","kind":"order","product_id":product,"formula_version":1,"routing_version":1}))]).await?;
    verify(
        "another tenant's write is rejected without disclosing record existence or effects",
        review["valid"] == false
            && review["plan_code"].is_null()
            && matches!(
                review["results"][0]["error"]["code"].as_str(),
                Some("not_found" | "rejected")
            )
            && before == counts(db).await?,
    )?;
    let client = db.get().await?;
    let rows = client.query_one("SELECT (SELECT count(*) FROM factory_operation_executions),(SELECT count(*) FROM base_audit_mutations WHERE auditable_type='factory_operation_executions')",&[]).await?;
    verify(
        "every execution has exactly one audit row",
        rows.get::<_, i64>(0) == rows.get::<_, i64>(1),
    )?;
    if let Ok(api) = std::env::var("BILIBI_FACTORY_API") {
        over_http(db, app, &manager, &api, order_input, base).await?;
    }
    println!(
        "production operations walkthrough complete; counts orders/executions/postings/entries/identities/overrides/audit={:?}",
        counts(db).await?
    );
    Ok(())
}

fn curl(api: &str, token: &str, path: &str, body: &Value) -> Result<Value, Error> {
    let output = std::process::Command::new("curl")
        .args([
            "-sS",
            "--max-time",
            "30",
            "-X",
            "POST",
            "-H",
            &format!("Authorization: Bearer {token}"),
            "-H",
            "Content-Type: application/json",
            "-H",
            "Accept: application/json, text/event-stream",
            "-d",
            &body.to_string(),
            "-w",
            "\n%{http_code}",
        ])
        .arg(format!("{api}{path}"))
        .output()?;
    let text = String::from_utf8(output.stdout)?;
    let (body, status) = text.rsplit_once('\n').ok_or("no HTTP status")?;
    let mut result: Value = serde_json::from_str(body)?;
    result["http_status"] = json!(status);
    Ok(result)
}
async fn over_http(
    db: &mut bilibi_database::Db,
    app: &'static bilibi_web::App,
    manager: &Actor,
    api: &str,
    mut order: Value,
    mut completion: Value,
) -> Result<(), Error> {
    let mut consume_line = completion["inputs"][0].clone();
    consume_line["quantity"] = json!("1");
    let access = app.services.get::<AgentAccess>("core/agent.grants")?;
    let start = access.start_device(db, CLIENT_ID, "H6 walkthrough").await?;
    access
        .decide(db, &manager.scope, &start.user_code, Decision::Approve)
        .await?;
    bilibi_walkthrough_fixture::checking()
        .await?
        .execute(
            "UPDATE core_agent_devices SET next_poll_at=now() WHERE status='approved'",
            &[],
        )
        .await?;
    let token = access
        .exchange(db, CLIENT_ID, &start.device_code)
        .await?
        .access_token;
    order["code"] = json!("H6-HTTP");
    let ops = json!([{"key":CREATE,"input":order}]);
    let direct = curl(
        api,
        &token,
        &format!("/api/v1/operations/{CREATE}/call"),
        &json!({"input":ops[0]["input"]}),
    )?;
    verify(
        "HTTP refuses direct production writes",
        direct["http_status"] != "200",
    )?;
    let review = curl(api, &token, "/api/v1/plans", &json!({"operations":ops}))?;
    verify(
        "HTTP reviews order creation",
        review["http_status"] == "200" && review["valid"] == true,
    )?;
    let done = curl(
        api,
        &token,
        "/api/v1/plans/commit",
        &json!({"operations":ops,"plan_code":review["plan_code"]}),
    )?;
    verify("HTTP commits order creation", done["http_status"] == "200")?;
    completion["order_id"] = done["results"][0]["result"]["result"]["order"]["id"].clone();
    for key in [
        "factory.production_execution.order.release",
        "factory.production_execution.order.start",
    ] {
        let ops = json!([{"key":key,"input":{"company_id":1,"order_id":completion["order_id"]}}]);
        let review = curl(api, &token, "/api/v1/plans", &json!({"operations":ops}))?;
        verify(
            key,
            review["http_status"] == "200" && review["valid"] == true,
        )?;
        let done = curl(
            api,
            &token,
            "/api/v1/plans/commit",
            &json!({"operations":ops,"plan_code":review["plan_code"]}),
        )?;
        verify(key, done["http_status"] == "200")?;
    }
    completion["request_id"] = json!("h6-http-complete");
    completion["inputs"] = json!([]);
    completion["outputs"][0]["identity"]["code"] = json!("H6-HTTP-OUTPUT");
    let ops = json!([{"key":COMPLETE,"input":completion}]);
    let review = curl(api, &token, "/api/v1/plans", &json!({"operations":ops}))?;
    verify(
        "HTTP reviews output-only completion",
        review["valid"] == true,
    )?;
    let done = curl(
        api,
        &token,
        "/api/v1/plans/commit",
        &json!({"operations":ops,"plan_code":review["plan_code"]}),
    )?;
    verify(
        "HTTP commits output-only completion",
        done["http_status"] == "200"
            && done["results"][0]["result"]["result"]["posting_kind"] == "output",
    )?;
    let execution = done["results"][0]["result"]["result"]["execution"]["id"].clone();
    // MCP has a distinct resource audience and a public, dynamically registered
    // PKCE client, not the HTTP API's native-device token (Platform Agent Access).
    let registration = access
        .register_client(
            db,
            &serde_json::from_value::<ClientRegistration>(json!({
                "client_name": "H6 proof", "redirect_uris": ["https://proof.example.test/callback"],
                "token_endpoint_auth_method": "none"
            }))?,
        )
        .await?;
    let client_id = registration["client_id"]
        .as_str()
        .ok_or("registered client ID")?;
    let metadata = std::process::Command::new("curl")
        .args([
            "-fsS",
            "--max-time",
            "30",
            &format!("{api}/.well-known/oauth-protected-resource/mcp"),
        ])
        .output()?;
    let metadata: Value = serde_json::from_slice(&metadata.stdout)?;
    let resource = metadata["resource"].as_str().ok_or("MCP resource")?;
    // RFC7636 example verifier is public proof-fixture data, not a credential.
    let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
    let params = AuthorizeParams {
        client_id: client_id.into(),
        redirect_uri: "https://proof.example.test/callback".into(),
        response_type: "code".into(),
        resource: resource.into(),
        scope: None,
        code_challenge: bilibi_agent::code_challenge(verifier),
        code_challenge_method: "S256".into(),
        state: None,
    };
    let code = access
        .authorize(db, &manager.scope, &params, resource)
        .await?;
    let token = access
        .exchange_code(
            db,
            &CodeExchange {
                code,
                client_id: params.client_id,
                redirect_uri: params.redirect_uri,
                code_verifier: verifier.into(),
                resource: resource.into(),
            },
            resource,
        )
        .await?
        .access_token;
    let mcp = |name: &str, arguments: Value| {
        curl(
            api,
            &token,
            "/mcp",
            &json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":name,"arguments":arguments}}),
        )
    };
    let result = mcp("search", json!({"query":"production"}))?;
    verify(
        "MCP discovers the same production operations",
        result["http_status"] == "200" && result.to_string().contains(COMPLETE),
    )?;
    let result = mcp(
        "read",
        json!({"key":OVERRIDES,"input":{"company_id":1,"execution_id":execution}}),
    )?;
    verify(
        "MCP reads hold evidence",
        result["http_status"] == "200" && result["result"]["isError"] != true,
    )?;
    // OAuth recorder is an agent acting for the approving person. Consume a
    // small held quantity through MCP and inspect the immutable evidence.
    let mut input = ops[0]["input"].clone();
    input["request_id"] = json!("h6-mcp-consume");
    input["outputs"] = json!([]);
    input["inputs"] = json!([consume_line]);
    input["hold_override"] = json!({"reason":"MCP authorized draw"});
    let ops = json!([{"key":COMPLETE,"input":input}]);
    let review = mcp("plan", json!({"operations":ops}))?;
    let payload = mcp_payload(&review)?;
    verify(
        "MCP reviews consumption-only completion",
        payload["valid"] == true,
    )?;
    let done = mcp(
        "commit",
        json!({"operations":ops,"plan_code":payload["plan_code"]}),
    )?;
    let done = mcp_payload(&done)?;
    let result = &done["results"][0]["result"]["result"];
    verify(
        "MCP commits consumption-only with agent recorder",
        result["posting_kind"] == "consumption"
            && result["execution"]["source"] == "live"
            && result["execution"]["operator_type"] == "user"
            && result["execution"]["operator_id"] == manager.scope.user()
            && result["hold_overrides"][0]["recorded_by_type"] == "agent"
            && result["hold_overrides"][0]["recorded_by_acting_for_user_id"]
                == manager.scope.user(),
    )?;
    println!("HTTP and MCP production reach complete (credentials and plan codes withheld)");
    Ok(())
}
fn mcp_payload(value: &Value) -> Result<Value, Error> {
    if value["result"]["isError"] == true {
        return Err(format!("MCP error: {}", value["result"]["content"]).into());
    }
    Ok(serde_json::from_str(
        value["result"]["content"][0]["text"]
            .as_str()
            .ok_or("MCP text")?,
    )?)
}
