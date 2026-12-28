//! Save a unit through the browser and through an approved device grant.
mod agent_http;

use agent_http::{connect, curl};
use bilibi_agent_api::Registry;
use bilibi_authz::{
    grants::{Direct, Grants},
    CapabilityDefinition, RoleDefinition, VocabularyContribution, VOCABULARY,
};
use bilibi_database::Error as DbError;
use bilibi_tenancy::Scope;
use bilibi_ui::page::{LiveBody, LiveInput, LiveRequest, LiveState, PageRequest, PageService};
use bilibi_walkthrough_fixture::registry::{Contribution, Provenance};
use serde_json::{json, Value};
use std::collections::HashMap;

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();
bilibi_walkthrough_fixture::inventory::submit! { Contribution::new(VOCABULARY, "factory.page-parity.roles", Provenance { module: "base/authz", source: file!(), line: line!() }, &VocabularyContribution {
    domains: &[], verbs: &[], capabilities: &[] as &[CapabilityDefinition], system_principals: &[],
    roles: &[
        RoleDefinition {
            code: "manager", name: "manager", description: "Walkthrough fixture role", grant_all: false,
            capabilities: &["factory.inventory.configuration.view", "factory.inventory.configuration.manage", "factory.inventory.catalog.manage", "factory.inventory.stock.post", "factory.inventory.valuation.view"],
        },
        RoleDefinition {
            code: "viewer", name: "viewer", description: "Walkthrough fixture role", grant_all: false,
            capabilities: &["factory.inventory.configuration.view"],
        },
    ],
}) }

type Error = Box<dyn std::error::Error>;
type State = Box<dyn LiveState<Scope, DbError>>;
const PAGES: &str = "factory/inventory.pages";
const CREATE: &str = "factory.inventory.unit.create";

struct Actor {
    scope: Scope,
    token: String,
}

fn verify(label: &str, ok: bool) -> Result<(), Error> {
    if !ok {
        return Err(format!("{label}: unexpected runtime result").into());
    }
    println!("{label}: verified");
    Ok(())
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
        token: login.token,
    })
}

async fn count(db: &bilibi_database::Db, sql: &str) -> Result<i64, Error> {
    Ok(db.get().await?.query_one(sql, &[]).await?.get(0))
}

async fn mount(
    db: &mut bilibi_database::Db,
    page: &PageService<Scope, DbError>,
    who: &Actor,
    operation: &'static str,
) -> Result<State, Error> {
    let path = HashMap::new();
    let query = HashMap::new();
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
        .ok_or_else(|| format!("{operation} page is not live"))?;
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

async fn fire(
    db: &mut bilibi_database::Db,
    app: &bilibi_web::App,
    state: &mut State,
    who: &Actor,
    payload: Value,
) -> Result<LiveBody, Error> {
    let name = payload["type"].as_str().unwrap_or("").to_owned();
    let pages = app
        .services
        .get::<bilibi_agent_api::page::PageContracts>(bilibi_agent_api::page::SERVICE)?;
    let event = bilibi_database::page_write::Event {
        service: PAGES,
        permit: pages.permit(PAGES, &name),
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

async fn saved_unit(
    db: &bilibi_database::Db,
    code: &str,
    name: &str,
    action: &str,
    connection: Option<i64>,
) -> Result<bool, Error> {
    let rows = db
        .get()
        .await?
        .query(
            "SELECT u.tenant_id, u.company_id, u.code, u.name, m.new_values,
                m.old_values = '{}'::jsonb, m.event, m.actor_type, m.actor_id,
                a.actor_type, a.actor_id, a.payload->'agent_connection'
         FROM factory_inventory_units u
         JOIN base_audit_mutations m ON m.tenant_id=u.tenant_id
           AND m.auditable_type='factory_inventory_units' AND m.auditable_id=u.id::text
         JOIN base_audit_actions a ON a.tenant_id=m.tenant_id AND a.trace_id=m.trace_id
         WHERE u.code=$1 AND a.event=$2",
            &[&code, &action],
        )
        .await?;
    let [row] = rows.as_slice() else {
        return Ok(false);
    };
    let new_values: Value = row.get(4);
    let recorded_connection: Option<Value> = row.get(11);
    Ok(row.get::<_, i64>(0) == 1
        && row.get::<_, i64>(1) == 1
        && row.get::<_, String>(2) == code
        && row.get::<_, String>(3) == name
        && new_values["company_id"] == 1
        && new_values["code"] == code
        && new_values["name"] == name
        && row.get::<_, bool>(5)
        && row.get::<_, String>(6) == "created"
        && row.get::<_, String>(7) == "user"
        && row.get::<_, i64>(8) == 1
        && row.get::<_, String>(9) == "user"
        && row.get::<_, i64>(10) == 1
        && recorded_connection == Some(json!(connection)))
}

fn plan(code: &str, name: &str) -> Value {
    json!({"operations":[{"key":CREATE, "input":{"company_id":1, "code":code, "name":name}}]})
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
    db.get()
        .await?
        .batch_execute(
            "INSERT INTO persons(id,tenant_id,name,code,kind,email) VALUES(4,1,'Lee Viewer','factory_viewer','human','lee@example.test') ON CONFLICT DO NOTHING;
             UPDATE users SET person_id=4 WHERE tenant_id=1 AND id=2 AND person_id IS NULL;
             INSERT INTO user_desks(tenant_id,user_id,company_id) SELECT 1,id,1 FROM users WHERE tenant_id=1 AND id=2 ON CONFLICT DO NOTHING;",
        )
        .await?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let origin = format!("http://{}", listener.local_addr()?);
    let app: &'static bilibi_web::App = Box::leak(Box::new(bilibi_web::App::new(&pool, &origin)?));
    // Grants ask for Base Step-up and no fixture account enrolls an
    // authenticator. Factory itself declares no step-up.
    app.step_up.set_enforced(false);
    let grants = app.services.get::<Grants>("base/authz.grants")?;
    grants.reconcile(db).await?;
    tokio::spawn(async move { axum::serve(listener, bilibi_web::staff_router(app.clone())).await });
    let registry = app.services.get::<Registry>("base/agent_api.registry")?;
    let pages = app.services.get::<PageService<Scope, DbError>>(PAGES)?;
    let manager = actor(db, app, "manager@example.test").await?;
    let viewer = actor(db, app, "viewer@example.test").await?;
    let admin = actor(db, app, "admin@example.test").await?;
    if count(db, "SELECT count(*) FROM factory_inventory_units").await? != 0 {
        return Err("use a fresh disposable database".into());
    }

    let step_up = registry
        .operations
        .get(CREATE)
        .ok_or("unit create is not registered")?
        .definition
        .step_up;
    println!("{CREATE} step_up count: {}", step_up.len());
    verify("unit create declares no step-up", step_up.is_empty())?;

    let mut state = mount(db, &pages, &manager, "units").await?;
    fire(db, app, &mut state, &manager, json!({"type": "new"})).await?;
    let page_code = "PAGEU";
    let page_name = " Page unit ";
    let agent_code = "PLANU";
    let agent_name = " Plan unit ";
    let saved = fire(
        db,
        app,
        &mut state,
        &manager,
        json!({"type": "save_unit", "unit[code]": page_code, "unit[name]": page_name}),
    )
    .await?;
    verify(
        "the units page saved a unit",
        saved.html.contains("Unit saved.") && saved.html.contains("PAGEU"),
    )?;

    let (manager_token, connection) =
        connect(db, app, &manager.scope, "Factory parity manager").await?;
    let operations = plan(agent_code, agent_name);
    let review = curl(
        &origin,
        &manager_token,
        "POST",
        "/api/v1/plans",
        Some(&operations),
    )?;
    verify(
        "the manager can review without saving a unit",
        review["http_status"] == "200"
            && review["valid"] == true
            && count(db, "SELECT count(*) FROM factory_inventory_units").await? == 1,
    )?;
    let committed = curl(
        &origin,
        &manager_token,
        "POST",
        "/api/v1/plans/commit",
        Some(&operations),
    )?;
    verify(
        "the manager can commit with the device grant",
        committed["http_status"] == "200",
    )?;

    verify(
        "the browser saved the submitted unit and attributed the audit to the manager",
        saved_unit(db, page_code, page_name, CREATE, None).await?,
    )?;
    verify(
        "the agent saved the submitted unit and attributed the audit to the manager and connection",
        saved_unit(db, agent_code, agent_name, CREATE, Some(connection)).await?,
    )?;
    verify(
        "two units, two audit rows",
        count(db, "SELECT count(*) FROM factory_inventory_units").await? == 2
            && count(
                db,
                "SELECT count(*) FROM base_audit_mutations WHERE auditable_type='factory_inventory_units'",
            )
            .await?
                == 2,
    )?;

    let units_before = count(db, "SELECT count(*) FROM factory_inventory_units").await?;
    let audits_before = count(
        db,
        "SELECT count(*) FROM base_audit_mutations WHERE auditable_type='factory_inventory_units'",
    )
    .await?;
    let mut viewer_page = mount(db, &pages, &viewer, "units").await?;
    let denied = fire(
        db,
        app,
        &mut viewer_page,
        &viewer,
        json!({"type": "save_unit", "unit[code]": "VIEWU", "unit[name]": "Viewer unit"}),
    )
    .await?;
    verify(
        "a viewer page write is refused",
        denied
            .html
            .contains("You do not have permission to manage units.")
            && !denied.html.contains("Unit saved."),
    )?;
    let (viewer_token, _) = connect(db, app, &viewer.scope, "Factory parity viewer").await?;
    let operations = plan("VIEWU", "Viewer unit");
    let review = curl(
        &origin,
        &viewer_token,
        "POST",
        "/api/v1/plans",
        Some(&operations),
    )?;
    verify(
        "the viewer review is refused for missing manage permission",
        review["http_status"] == "200"
            && review["valid"] == false
            && review["results"][0]["error"]["code"] == "missing_capability"
            && review["plan_code"].is_null(),
    )?;
    let committed = curl(
        &origin,
        &viewer_token,
        "POST",
        "/api/v1/plans/commit",
        Some(&operations),
    )?;
    verify(
        "the viewer commit is refused for missing manage permission",
        committed["error"] == "plan_rejected"
            && committed["results"][0]["error"]["code"] == "missing_capability",
    )?;
    verify(
        "a viewer wrote nothing",
        count(db, "SELECT count(*) FROM factory_inventory_units").await? == units_before
            && count(
                db,
                "SELECT count(*) FROM base_audit_mutations WHERE auditable_type='factory_inventory_units'",
            )
            .await?
                == audits_before
            && count(
                db,
                "SELECT count(*) FROM factory_inventory_units WHERE code='VIEWU'",
            )
            .await?
                == 0,
    )?;
    let settings_plan = |currency| {
        json!({"operations":[{
            "key":"factory.inventory.item_settings.configure",
            "input":{"company_id":1,"statuses":["Ready"],"default_currency_code":currency}
        }]})
    };
    let valid_settings = settings_plan("USD");
    let settings_review = curl(
        &origin,
        &manager_token,
        "POST",
        "/api/v1/plans",
        Some(&valid_settings),
    )?;
    verify(
        "the manager can review item settings",
        settings_review["http_status"] == "200"
            && settings_review["valid"] == true
            && settings_review["plan_code"].is_null(),
    )?;
    let configured = curl(
        &origin,
        &manager_token,
        "POST",
        "/api/v1/plans/commit",
        Some(&valid_settings),
    )?;
    verify(
        "the manager can save item setting overrides",
        configured["http_status"] == "200",
    )?;
    let invalid_settings = settings_plan("");
    let invalid_review = curl(
        &origin,
        &manager_token,
        "POST",
        "/api/v1/plans",
        Some(&invalid_settings),
    )?;
    verify(
        "empty currency review shows currency error and no code",
        invalid_review["http_status"] == "200"
            && invalid_review["valid"] == false
            && invalid_review["plan_code"].is_null()
            && invalid_review["results"][0]["error"]["code"] == "invalid_input"
            && invalid_review["results"][0]["error"]["fields"]
                .to_string()
                .to_lowercase()
                .contains("currency"),
    )?;
    let invalid = curl(
        &origin,
        &manager_token,
        "POST",
        "/api/v1/plans/commit",
        Some(&invalid_settings),
    )?;
    verify(
        "empty currency is refused",
        invalid["http_status"] == "422"
            && invalid["results"][0]["error"]["code"] == "invalid_input",
    )?;
    let settings = curl(
        &origin,
        &viewer_token,
        "POST",
        "/api/v1/operations/factory.inventory.item_settings.read/call",
        Some(&json!({"input":{"company_id":1}})),
    )?;
    let expected = json!({"statuses":["Ready"],"default_currency_code":"USD"});
    verify(
        "the viewer can read effective settings and unchanged company overrides",
        settings["http_status"] == "200"
            && settings["result"]["effective"] == expected
            && settings["result"]["overrides"] == expected,
    )?;

    // Browser material_types rejects unknown property-definition keys just like AI Connect.
    let mut types_page = mount(db, &pages, &manager, "material_types").await?;
    fire(db, app, &mut types_page, &manager, json!({"type": "new"})).await?;
    let bad_type = fire(
        db,
        app,
        &mut types_page,
        &manager,
        json!({
            "type": "save_type",
            "type[code]": "BADTYPE",
            "type[name]": "Bad type",
            "type[property_definitions]": r#"[{"key":"grade","label":"Grade","value_type":"string","requred":true}]"#
        }),
    )
    .await?;
    verify(
        "browser material types reject unknown property-definition keys",
        !bad_type.html.contains("Material type saved.")
            && count(
                db,
                "SELECT count(*) FROM factory_inventory_material_types WHERE code='BADTYPE'",
            )
            .await?
                == 0,
    )?;

    // Catalog edit reads (material_type.get, material.get) expose full definitions/properties
    // while list reads stay narrow.
    let type_plan = json!({"operations":[{
        "key": "factory.inventory.material_type.create",
        "input": {
            "company_id": 1,
            "code": "STEEL",
            "name": "Steel",
            "property_definitions": [{"key":"grade","label":"Grade","value_type":"string","required":true}]
        }
    }]});
    let type_saved = curl(
        &origin,
        &manager_token,
        "POST",
        "/api/v1/plans/commit",
        Some(&type_plan),
    )?;
    verify(
        "material type created through AI Connect",
        type_saved["http_status"] == "200",
    )?;
    let type_id = type_saved["results"][0]["result"]["result"]["record"]["id"]
        .as_i64()
        .ok_or("material type id")?;
    let types_listed = curl(
        &origin,
        &viewer_token,
        "POST",
        "/api/v1/operations/factory.inventory.material_type.list/call",
        Some(&json!({"input":{"company_id":1}})),
    )?;
    verify(
        "material_type.list stays narrow",
        types_listed["http_status"] == "200"
            && types_listed["result"][0]["property_definition_count"] == 1
            && types_listed["result"][0]
                .get("property_definitions")
                .is_none(),
    )?;
    let type_detail = curl(
        &origin,
        &viewer_token,
        "POST",
        "/api/v1/operations/factory.inventory.material_type.get/call",
        Some(&json!({"input":{"company_id":1,"material_type_id":type_id}})),
    )?;
    verify(
        "material_type.get returns property definitions",
        type_detail["http_status"] == "200"
            && type_detail["result"]["property_definitions"][0]["key"] == "grade"
            && type_detail["result"]["property_definitions"][0]["required"] == true,
    )?;

    for capability in [
        "commerce.inventory.item.create",
        "commerce.inventory.item.update",
    ] {
        grants
            .set_direct(
                db,
                &admin.scope,
                manager.scope.user(),
                capability,
                Some(Direct::Allow(bilibi_authz::Reach::All)),
            )
            .await?;
    }
    let page_unit_id: i64 = db
        .get()
        .await?
        .query_one(
            "SELECT id FROM factory_inventory_units WHERE code=$1",
            &[&page_code],
        )
        .await?
        .get(0);
    let mat_plan = json!({"operations":[{
        "key": "factory.inventory.material.create",
        "input": {
            "company_id": 1,
            "sku": "PARITY-MAT-1",
            "title": "Parity plate",
            "native_unit_id": page_unit_id,
            "material_type_id": type_id,
            "properties": {"grade": "A36"}
        }
    }]});
    let mat_saved = curl(
        &origin,
        &manager_token,
        "POST",
        "/api/v1/plans/commit",
        Some(&mat_plan),
    )?;
    verify(
        "material created through AI Connect",
        mat_saved["http_status"] == "200",
    )?;
    let item_id = mat_saved["results"][0]["result"]["result"]["record"]["item_id"]
        .as_i64()
        .ok_or("material item id")?;
    let mats_listed = curl(
        &origin,
        &viewer_token,
        "POST",
        "/api/v1/operations/factory.inventory.material.list/call",
        Some(&json!({"input":{"company_id":1}})),
    )?;
    verify(
        "material.list stays narrow",
        mats_listed["http_status"] == "200" && mats_listed["result"][0].get("properties").is_none(),
    )?;
    let mat_detail = curl(
        &origin,
        &viewer_token,
        "POST",
        "/api/v1/operations/factory.inventory.material.get/call",
        Some(&json!({"input":{"company_id":1,"item_id":item_id}})),
    )?;
    verify(
        "material.get returns recorded properties",
        mat_detail["http_status"] == "200"
            && mat_detail["result"]["properties"] == json!({"grade": "A36"}),
    )?;
    // With no status vocabulary configured, a material created without a
    // status takes the neutral default instead of being refused.
    let clear_statuses = json!({"operations":[{
        "key": "factory.inventory.item_settings.configure",
        "input": {"company_id": 1, "default_currency_code": "USD"}
    }]});
    let cleared = curl(
        &origin,
        &manager_token,
        "POST",
        "/api/v1/plans/commit",
        Some(&clear_statuses),
    )?;
    verify("item statuses cleared", cleared["http_status"] == "200")?;
    let default_mat = json!({"operations":[{
        "key": "factory.inventory.material.create",
        "input": {
            "company_id": 1,
            "sku": "PARITY-MAT-2",
            "title": "Default status plate",
            "native_unit_id": page_unit_id,
            "material_type_id": null,
            "properties": {}
        }
    }]});
    let default_saved = curl(
        &origin,
        &manager_token,
        "POST",
        "/api/v1/plans/commit",
        Some(&default_mat),
    )?;
    let default_item = default_saved["results"][0]["result"]["result"]["record"]["item_id"]
        .as_i64()
        .ok_or("default material item id")?;
    let default_status: String = db
        .get()
        .await?
        .query_one(
            "SELECT status FROM commerce_inventory_items WHERE id=$1",
            &[&default_item],
        )
        .await?
        .get(0);
    verify(
        "a material created without a status takes the neutral default",
        default_status == "ACTIVE",
    )?;
    let restore_statuses = json!({"operations":[{
        "key": "factory.inventory.item_settings.configure",
        "input": {"company_id": 1, "statuses": ["Ready"], "default_currency_code": "USD"}
    }]});
    let restored = curl(
        &origin,
        &manager_token,
        "POST",
        "/api/v1/plans/commit",
        Some(&restore_statuses),
    )?;
    verify("item statuses restored", restored["http_status"] == "200")?;
    let mat_update = json!({"operations":[{
        "key": "factory.inventory.material.update",
        "input": {
            "company_id": 1,
            "item_id": item_id,
            "title": "Parity plate updated",
            "properties": mat_detail["result"]["properties"]
        }
    }]});
    let mat_updated = curl(
        &origin,
        &manager_token,
        "POST",
        "/api/v1/plans/commit",
        Some(&mat_update),
    )?;
    verify(
        "material.update keeps recorded properties read from material.get",
        mat_updated["http_status"] == "200"
            && mat_updated["results"][0]["result"]["result"]["record"]["properties"]
                == json!({"grade": "A36"}),
    )?;

    // Conversions page keeps the versions card clean and publishes conversions in a modal.
    let agent_unit_id: i64 = db
        .get()
        .await?
        .query_one(
            "SELECT id FROM factory_inventory_units WHERE code=$1",
            &[&agent_code],
        )
        .await?
        .get(0);
    let mut conv_page = mount(db, &pages, &manager, "conversions").await?;
    let selected = fire(
        db,
        app,
        &mut conv_page,
        &manager,
        json!({"type": "select", "id": item_id.to_string()}),
    )
    .await?;
    verify(
        "conversions page shows + Publish conversion in section heading and no inline form",
        selected.html.contains("conversion-versions-heading")
            && selected.html.contains("conversion-publish-open")
            && !selected.html.contains("conversion-publish-modal")
            && !selected.html.contains("conversion-form"),
    )?;
    let opened = fire(
        db,
        app,
        &mut conv_page,
        &manager,
        json!({"type": "open_publish"}),
    )
    .await?;
    verify(
        "open_publish opens the publish conversion modal",
        opened.html.contains("conversion-publish-modal")
            && opened.html.contains("conversion-form")
            && opened.html.contains("conversion-publish-cancel"),
    )?;
    let invalid_conv = fire(
        db,
        app,
        &mut conv_page,
        &manager,
        json!({
            "type": "save_conversion",
            "conversion[unit_id]": agent_unit_id.to_string(),
            "conversion[factor]": "0"
        }),
    )
    .await?;
    verify(
        "invalid conversion keeps modal open with error summary and preserves draft",
        invalid_conv.html.contains("conversion-publish-modal")
            && invalid_conv.html.contains("conversion-error-summary")
            && invalid_conv.html.contains("Factor must be greater than 0")
            && invalid_conv.html.contains(r#"value="0""#),
    )?;
    let cancelled = fire(
        db,
        app,
        &mut conv_page,
        &manager,
        json!({"type": "close_publish"}),
    )
    .await?;
    verify(
        "close_publish closes the publish conversion modal",
        !cancelled.html.contains("conversion-publish-modal"),
    )?;
    fire(
        db,
        app,
        &mut conv_page,
        &manager,
        json!({"type": "open_publish"}),
    )
    .await?;
    let published = fire(
        db,
        app,
        &mut conv_page,
        &manager,
        json!({
            "type": "save_conversion",
            "conversion[unit_id]": agent_unit_id.to_string(),
            "conversion[factor]": "12.5"
        }),
    )
    .await?;
    verify(
        "valid conversion publish closes modal, saves version, and updates table",
        !published.html.contains("conversion-publish-modal")
            && published.html.contains("Conversion version saved.")
            && published.html.contains("12.5"),
    )?;

    let ledger_guide = registry
        .guides
        .get("factory.inventory")
        .ok_or("inventory guide missing")?;
    verify(
        "ledger guide omits unrelated receipt measurement expansion",
        !ledger_guide.definition.body.contains("weighing_point_ref")
            && !ledger_guide.definition.body.contains("receipt_measurement"),
    )?;

    let operations = plan("REVOKEDU", "Revoked unit");
    let review = curl(
        &origin,
        &manager_token,
        "POST",
        "/api/v1/plans",
        Some(&operations),
    )?;
    verify(
        "the manager can review before revocation",
        review["http_status"] == "200" && review["valid"] == true,
    )?;
    grants
        .set_direct(
            db,
            &admin.scope,
            manager.scope.user(),
            "factory.inventory.catalog.manage",
            Some(Direct::Deny),
        )
        .await?;
    let committed = curl(
        &origin,
        &manager_token,
        "POST",
        "/api/v1/plans/commit",
        Some(&operations),
    )?;
    verify(
        "the same reviewed operations are refused after the grant is revoked",
        committed["http_status"] == "422"
            && committed["error"] == "plan_rejected"
            && committed["results"][0]["error"]["code"] == "missing_capability",
    )?;
    verify(
        "the revoked commit added neither a unit nor a unit audit row",
        count(db, "SELECT count(*) FROM factory_inventory_units").await? == units_before
            && count(db, "SELECT count(*) FROM base_audit_mutations WHERE auditable_type='factory_inventory_units'").await? == audits_before,
    )?;
    println!("page parity: verified");
    Ok(())
}
