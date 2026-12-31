//! XD1 live-facade walkthrough. Run once on a freshly migrated disposable DB;
//! no unit-test harness, product seeds, or production entry point.
use bilibi_authz::{
    grants::Grants, CapabilityDefinition, RoleDefinition, VocabularyContribution, VOCABULARY,
};
use bilibi_factory_inventory::{Inventory, MaterialTyping, NewItem, NewUnit, PropertyDefinition};
use bilibi_factory_product_definition::{
    NewDefinition, NewResource, NewResourceType, ProductDefinition, ResourceTypeUpdate,
    ResourceUpdate,
};
use bilibi_tenancy::Scope;
use serde_json::json;
use std::fmt::Debug;

#[path = "core_products.rs"]
mod core_products;

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();
bilibi_walkthrough_fixture::inventory::submit! { bilibi_walkthrough_fixture::registry::Contribution::new(VOCABULARY,"factory.xd1.roles",bilibi_walkthrough_fixture::registry::Provenance {module:"base/authz",source:file!(),line:line!()}, &VocabularyContribution {
    domains:&[],verbs:&[],capabilities:&[] as &[CapabilityDefinition],system_principals:&[],
    roles:&[
        RoleDefinition {code:"manager",name:"manager",description:"Walkthrough fixture role",grant_all:false,capabilities:&["factory.product-definition.configuration.view","factory.product-definition.configuration.manage","products.view","factory.inventory.configuration.view","factory.inventory.configuration.manage", "factory.inventory.valuation.manage", "factory.inventory.catalog.manage", "factory.inventory.stock.post", "factory.inventory.valuation.view","commerce.inventory.item.create","commerce.inventory.item.view"]},
        RoleDefinition {code:"viewer",name:"viewer",description:"Walkthrough fixture role",grant_all:false,capabilities:&["factory.product-definition.configuration.view"]},
    ],
}) }
type Error = Box<dyn std::error::Error>;
fn observe(label: &str, value: impl Debug) {
    println!("{label}: {value:?}");
}
fn refusal<T: Debug, E: std::error::Error>(
    label: &str,
    value: Result<T, E>,
    expected: &str,
) -> Result<(), Error> {
    match value {
        Err(error) if error.to_string().contains(expected) => {
            println!("{label}: refused ({error})");
            Ok(())
        }
        other => Err(format!("{label}: expected {expected}, got {other:?}").into()),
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
) -> Result<Scope, Error> {
    let login = app
        .user
        .login(db, email, bilibi_walkthrough_fixture::PASSWORD)
        .await?;
    Ok(app.security.guard(db, &login.token).await?)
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
    let app = bilibi_web::App::new(&pool, "http://localhost:35591")?;
    // Grants ask for Base Step-up and no fixture account enrolls an
    // authenticator: turn enforcement off, as `BILIBI_ENV=development` does.
    app.step_up.set_enforced(false);
    app.services
        .get::<Grants>("base/authz.grants")?
        .reconcile(db)
        .await?;
    let pd = app
        .services
        .get::<ProductDefinition>(bilibi_factory_product_definition::SERVICE)?;
    let inventory = app
        .services
        .get::<Inventory>(bilibi_factory_inventory::SERVICE)?;
    // Work follows an explicit desk: the viewer works at company 1, and the
    // manager also at company 2 for the cross-company refusals, each by a desk.
    db.get()
        .await?
        .batch_execute(
            "INSERT INTO persons(id,tenant_id,name,code,kind,email) VALUES(4,1,'Lee Viewer','factory_viewer','human','lee@example.test') ON CONFLICT DO NOTHING;
             UPDATE users SET person_id=4 WHERE tenant_id=1 AND id=2 AND person_id IS NULL;
             INSERT INTO user_desks(tenant_id,user_id,company_id) SELECT 1,id,1 FROM users WHERE tenant_id=1 AND id=2 ON CONFLICT DO NOTHING;
             INSERT INTO user_desks(tenant_id,user_id,company_id) SELECT 1,id,2 FROM users WHERE tenant_id=1 AND id=1 ON CONFLICT DO NOTHING;",
        )
        .await?;
    let manager = login(db, &app, "manager@example.test").await?;
    let viewer = login(db, &app, "viewer@example.test").await?;
    let staff = login(db, &app, "staff@example.test").await?;
    let other = login(db, &app, "manager@other.example.test").await?;
    let client = bilibi_walkthrough_fixture::checking().await?;
    if client
        .query_one("SELECT count(*) FROM factory_product_definitions", &[])
        .await?
        .get::<_, i64>(0)
        != 0
    {
        return Err("use a fresh disposable database".into());
    }

    let unit = inventory
        .create_unit(
            db,
            &manager,
            1,
            &NewUnit {
                code: "each".into(),
                name: "Each".into(),
            },
        )
        .await?;
    let spare_unit = inventory
        .create_unit(
            db,
            &manager,
            1,
            &NewUnit {
                code: "alt".into(),
                name: "Alternate".into(),
            },
        )
        .await?;
    let mut item_ids = Vec::new();
    for sku in ["XD-INPUT", "XD-OUTPUT", "XD-EXTRA"] {
        let item = inventory
            .create_item(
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
            )
            .await?;
        item_ids.push(item.id);
    }
    let input = item_ids[0];
    let output = item_ids[1];
    let extra = item_ids[2];
    inventory
        .register_material(db, &manager, 1, input, unit.id, &MaterialTyping::default())
        .await?;
    let tenant = manager.tenant();
    let core = core_products::goods(&**client, tenant, "Mixed-case", "Fixture output").await?;
    let new_definition = NewDefinition {
        product_id: core,
        item_id: output,
    };
    let product = pd
        .create_definition(db, &manager, 1, &new_definition)
        .await?;
    verify(
        "definition names the Core product",
        product.product_id == core,
    )?;
    refusal(
        "duplicate definition",
        pd.create_definition(db, &manager, 1, &new_definition).await,
        "already been taken",
    )?;
    let second = core_products::goods(&**client, tenant, "P-2", "Second").await?;
    refusal(
        "second definition for the same item",
        pd.create_definition(
            db,
            &manager,
            1,
            &NewDefinition {
                product_id: second,
                item_id: output,
            },
        )
        .await,
        "Item id has already been taken",
    )?;
    refusal(
        "missing item",
        pd.create_definition(
            db,
            &manager,
            1,
            &NewDefinition {
                product_id: second,
                item_id: i64::MAX,
            },
        )
        .await,
        "Item not found",
    )?;
    refusal(
        "missing Core product",
        pd.create_definition(
            db,
            &manager,
            1,
            &NewDefinition {
                product_id: i64::MAX,
                item_id: extra,
            },
        )
        .await,
        "Product not found",
    )?;
    let service = core_products::insert(&**client, tenant, "SVC-1", "Service", "service").await?;
    refusal(
        "a service is not made",
        pd.create_definition(
            db,
            &manager,
            1,
            &NewDefinition {
                product_id: service,
                item_id: extra,
            },
        )
        .await,
        "must be goods",
    )?;
    let retired = core_products::goods(&**client, tenant, "P-RET", "Retired").await?;
    client
        .execute(
            "UPDATE core_products SET status='retired' WHERE id=$1",
            &[&retired],
        )
        .await?;
    refusal(
        "a retired product takes no definition",
        pd.create_definition(
            db,
            &manager,
            1,
            &NewDefinition {
                product_id: retired,
                item_id: extra,
            },
        )
        .await,
        "is retired",
    )?;

    let definition = PropertyDefinition {
        key: "capacity".into(),
        label: " Capacity ".into(),
        value_type: "decimal".into(),
        unit: Some(" each ".into()),
        required: true,
    };
    let kind = pd
        .create_resource_type(
            db,
            &manager,
            1,
            &NewResourceType {
                code: " cell ".into(),
                name: "Cell".into(),
                property_definitions: vec![definition],
            },
        )
        .await?;
    verify(
        "type/property normalization",
        kind.code == "CELL"
            && kind.property_definitions[0].label == "Capacity"
            && kind.property_definitions[0].unit.as_deref() == Some("each"),
    )?;
    let new_resource = NewResource {
        code: "Cell-a".into(),
        name: "Cell A".into(),
        resource_type_id: kind.id,
        properties: json!({"capacity":"12.50"}).as_object().unwrap().clone(),
    };
    let resource = pd.create_resource(db, &manager, 1, &new_resource).await?;
    verify(
        "decimal property round trip",
        resource.properties["capacity"] == "12.50",
    )?;
    refusal(
        "duplicate resource",
        pd.create_resource(db, &manager, 1, &new_resource).await,
        "already been taken",
    )?;
    refusal(
        "required property",
        pd.create_resource(
            db,
            &manager,
            1,
            &NewResource {
                code: "missing".into(),
                properties: Default::default(),
                ..new_resource.clone()
            },
        )
        .await,
        "Invalid properties",
    )?;
    refusal(
        "unknown property",
        pd.update_resource(
            db,
            &manager,
            1,
            resource.id,
            &ResourceUpdate {
                properties: Some(
                    json!({"capacity":"1","unknown":1})
                        .as_object()
                        .unwrap()
                        .clone(),
                ),
                ..Default::default()
            },
        )
        .await,
        "Invalid properties",
    )?;
    refusal(
        "definitions freeze in use",
        pd.update_resource_type(
            db,
            &manager,
            1,
            kind.id,
            &ResourceTypeUpdate {
                property_definitions: Some(vec![]),
                ..Default::default()
            },
        )
        .await,
        "Resource type in use",
    )?;
    refusal(
        "active resource blocks type retirement",
        pd.retire_resource_type(db, &manager, 1, kind.id).await,
        "Resource type in use",
    )?;
    let renamed = pd
        .update_resource(
            db,
            &manager,
            1,
            resource.id,
            &ResourceUpdate {
                name: Some("Renamed".into()),
                ..Default::default()
            },
        )
        .await?;
    verify(
        "omitted properties preserved",
        renamed.properties == resource.properties && renamed.name == "Renamed",
    )?;
    pd.update_resource_type(
        db,
        &manager,
        1,
        kind.id,
        &ResourceTypeUpdate {
            name: Some("Renamed type".into()),
            property_definitions: Some(kind.property_definitions.clone()),
            ..Default::default()
        },
    )
    .await?;

    let formula = json!({"lines":[
        {"item_id":input,"unit_id":unit.id,"role":"input","quantity":"2.75","material_hold_rule":{"hours":2}},
        {"item_id":output,"unit_id":unit.id,"role":"output","quantity":1,"output_role":"primary"},
        {"item_id":extra,"unit_id":unit.id,"role":"output","quantity":"0.25"}
    ],"process_config":{"process_family":"fixture","tolerances":{"quantity":"0.1"}}});
    let routing = json!({"operations":[{"code":"finish","sequence":7,"inputs":[input],"outputs":[output],"allowed_resource_ids":[resource.id]}]});
    let f1 = pd
        .publish_formula(db, &manager, 1, product.product_id, &formula)
        .await?;
    let r1 = pd
        .publish_routing(db, &manager, 1, product.product_id, &routing)
        .await?;
    verify(
        "first independent versions",
        f1.version == 1 && r1.version == 1 && f1.lines[0].quantity == "2.75",
    )?;
    let selected = pd
        .select_revisions(db, &viewer, 1, product.product_id, 1, 1)
        .await?;
    verify(
        "subset selection permits unused formula output",
        selected.formula == f1 && selected.routing == r1,
    )?;
    let (a, b) = {
        let product_id = product.product_id;
        let attempt = |request: &serde_json::Value| {
            let owner = pd.clone();
            let scope = manager.clone();
            let request = request.clone();
            move |mut db| async move {
                owner
                    .publish_formula(&mut db, &scope, 1, product_id, &request)
                    .await
            }
        };
        bilibi_walkthrough_fixture::race(&pool, attempt(&formula), attempt(&formula)).await?
    };
    let mut versions = vec![a?.version, b?.version];
    versions.sort();
    verify(
        "concurrent publication versions 2 and 3",
        versions == [2, 3],
    )?;
    verify(
        "old version unchanged",
        pd.get_formula_revision(db, &manager, 1, product.product_id, 1)
            .await?
            == f1,
    )?;
    let r2 = pd
        .publish_routing(db, &manager, 1, product.product_id, &routing)
        .await?;
    verify(
        "formula 1 with routing 2",
        pd.select_revisions(db, &viewer, 1, product.product_id, 1, r2.version)
            .await?
            .routing
            .version
            == 2,
    )?;
    refusal(
        "missing exact version",
        pd.select_revisions(db, &manager, 1, product.product_id, 99, 1)
            .await,
        "Formula revision not found",
    )?;
    refusal(
        "zero version",
        pd.get_routing_revision(db, &manager, 1, product.product_id, 0)
            .await,
        "Routing revision not found",
    )?;
    let mut mismatch = routing.clone();
    mismatch["operations"][0]["inputs"] = json!([extra]);
    let mismatched = pd
        .publish_routing(db, &manager, 1, product.product_id, &mismatch)
        .await?;
    refusal(
        "routing/formula mismatch",
        pd.select_revisions(db, &manager, 1, product.product_id, 1, mismatched.version)
            .await,
        "Routing formula mismatch",
    )?;
    for (label, attrs, reason) in [
        ("empty lines", json!({"lines":[]}), "Invalid lines"),
        (
            "zero quantity",
            json!({"lines":[{"item_id":output,"unit_id":unit.id,"role":"output","quantity":0}]}),
            "Invalid lines",
        ),
        (
            "product output missing",
            json!({"lines":[{"item_id":extra,"unit_id":unit.id,"role":"output","quantity":1}]}),
            "Product output missing",
        ),
        (
            "input output-role",
            json!({"lines":[{"item_id":input,"unit_id":unit.id,"role":"input","quantity":1,"output_role":"bad"}]}),
            "Invalid lines",
        ),
    ] {
        refusal(
            label,
            pd.publish_formula(db, &manager, 1, product.product_id, &attrs)
                .await,
            reason,
        )?;
    }
    let mut bad_config = formula.clone();
    bad_config["process_config"] = json!({"unknown":1});
    refusal(
        "unknown process config",
        pd.publish_formula(db, &manager, 1, product.product_id, &bad_config)
            .await,
        "Invalid process config",
    )?;
    let mut duplicate = routing.clone();
    duplicate["operations"]
        .as_array_mut()
        .unwrap()
        .push(routing["operations"][0].clone());
    refusal(
        "duplicate operation",
        pd.publish_routing(db, &manager, 1, product.product_id, &duplicate)
            .await,
        "Invalid operations",
    )?;
    let mut missing_resource = routing.clone();
    missing_resource["operations"][0]["allowed_resource_ids"] = json!([i64::MAX]);
    refusal(
        "missing resource",
        pd.publish_routing(db, &manager, 1, product.product_id, &missing_resource)
            .await,
        "Resource not found",
    )?;
    verify(
        "failed publication consumes no version",
        pd.publish_formula(db, &manager, 1, product.product_id, &formula)
            .await?
            .version
            == 4,
    )?;
    observe(
        "definitions",
        pd.list_definitions(db, &viewer, 1, None).await?,
    );
    observe("types", pd.list_resource_types(db, &viewer, 1, None).await?);
    observe("resources", pd.list_resources(db, &viewer, 1, None).await?);
    verify(
        "bounded formula list",
        pd.list_formula_revisions(db, &viewer, 1, product.product_id, Some(2))
            .await?
            .iter()
            .map(|f| f.version)
            .collect::<Vec<_>>()
            == [1, 2],
    )?;
    verify(
        "routing list",
        pd.list_routing_revisions(db, &viewer, 1, product.product_id, None)
            .await?
            .len()
            == 3,
    )?;
    let mut seen = Vec::new();
    let mut after = None;
    loop {
        let page = pd
            .list_definitions_after(db, &viewer, 1, after, Some(1))
            .await?;
        let Some(last) = page.last() else { break };
        after = Some(last.product_id);
        seen.extend(page.iter().map(|d| d.product_id));
    }
    verify(
        "paged definitions match the list",
        seen == pd
            .list_definitions(db, &viewer, 1, None)
            .await?
            .iter()
            .map(|d| d.product_id)
            .collect::<Vec<_>>()
            && !seen.is_empty(),
    )?;
    let paged_kind = pd
        .create_resource_type(
            db,
            &manager,
            1,
            &NewResourceType {
                code: "PAGED".into(),
                name: "Paged".into(),
                property_definitions: vec![],
            },
        )
        .await?;
    for n in 0..505 {
        pd.create_resource(
            db,
            &manager,
            1,
            &NewResource {
                code: format!("page-{n:04}"),
                name: format!("Paged {n}"),
                resource_type_id: paged_kind.id,
                properties: Default::default(),
            },
        )
        .await?;
    }
    let mut ids = Vec::new();
    let mut after = None;
    loop {
        let page = pd
            .list_resources_after(db, &viewer, 1, after, Some(100))
            .await?;
        let more = page.len() == 100;
        after = page.last().map(|r| r.id);
        ids.extend(page.iter().map(|r| r.id));
        if !more {
            break;
        }
    }
    verify(
        "paged resources read past the 500 cap in id order",
        ids.len() > 505 && ids.windows(2).all(|w| w[0] < w[1]),
    )?;
    let found = pd
        .search_resources(db, &viewer, 1, "page-0504", &[], 20)
        .await?;
    verify(
        "resource search reaches a code past the first 500",
        found.iter().any(|resource| resource.code == "page-0504"),
    )?;
    refusal(
        "staff paged read",
        pd.list_resources_after(db, &staff, 1, None, None).await,
        "Access denied",
    )?;
    refusal(
        "staff read",
        pd.list_definitions(db, &staff, 1, None).await,
        "Access denied",
    )?;
    refusal(
        "viewer write",
        pd.create_resource_type(db, &viewer, 1, &NewResourceType::default())
            .await,
        "Access denied",
    )?;
    refusal(
        "other tenant",
        pd.get_definition(db, &other, 1, product.product_id).await,
        "Not found",
    )?;
    refusal(
        "other company record",
        pd.get_definition(db, &manager, 2, product.product_id).await,
        "Product definition not found",
    )?;
    refusal(
        "definition of a product not defined",
        pd.get_definition(db, &manager, 1, i64::MAX).await,
        "Product definition not found",
    )?;
    refusal(
        "resource type from other company",
        pd.create_resource(db, &manager, 2, &new_resource).await,
        "Resource type not found",
    )?;

    let admin = login(db, &app, "admin@example.test").await?;
    let grants = app.services.get::<Grants>("base/authz.grants")?;
    let manage = "factory.product-definition.configuration.manage";
    grants
        .set_direct(
            db,
            &admin,
            manager.user(),
            manage,
            Some(bilibi_authz::grants::Direct::Deny),
        )
        .await?;
    refusal(
        "grant revoked after session creation",
        pd.update_resource(db, &manager, 1, resource.id, &ResourceUpdate::default())
            .await,
        "Access denied",
    )?;
    grants
        .set_direct(db, &admin, manager.user(), manage, None)
        .await?;

    // Fault injection only in this disposable fixture: audit rejection must
    // roll the business row back, not merely report a failed audit afterward.
    client.batch_execute("CREATE FUNCTION xd1_refuse_audit() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN IF NEW.auditable_type='factory_resource_types' THEN RAISE EXCEPTION 'fixture audit refusal'; END IF; RETURN NEW; END $$; CREATE TRIGGER xd1_refuse_audit BEFORE INSERT ON base_audit_mutations FOR EACH ROW EXECUTE FUNCTION xd1_refuse_audit()").await?;
    let failed = pd
        .create_resource_type(
            db,
            &manager,
            1,
            &NewResourceType {
                code: "ROLLBACK".into(),
                name: "Rollback proof".into(),
                ..Default::default()
            },
        )
        .await;
    client.batch_execute("DROP TRIGGER xd1_refuse_audit ON base_audit_mutations; DROP FUNCTION xd1_refuse_audit()").await?;
    refusal("audit rejection", failed, "Database unavailable")?;
    verify(
        "audit failure leaves no business row",
        !pd.list_resource_types(db, &viewer, 1, None)
            .await?
            .iter()
            .any(|r| r.code == "ROLLBACK"),
    )?;

    inventory
        .retire_unit(db, &manager, 1, spare_unit.id)
        .await?;
    let mut retired_unit = formula.clone();
    retired_unit["lines"][0]["unit_id"] = json!(spare_unit.id);
    refusal(
        "retired unit publication",
        pd.publish_formula(db, &manager, 1, product.product_id, &retired_unit)
            .await,
        "Unit retired",
    )?;
    inventory.retire_material(db, &manager, 1, input).await?;
    refusal(
        "retired material publication",
        pd.publish_formula(db, &manager, 1, product.product_id, &formula)
            .await,
        "Material retired",
    )?;
    pd.retire_resource(db, &manager, 1, resource.id).await?;
    let mut retired_resource = routing.clone();
    retired_resource["operations"][0]["inputs"] = json!([]);
    refusal(
        "retired resource publication",
        pd.publish_routing(db, &manager, 1, product.product_id, &retired_resource)
            .await,
        "Resource retired",
    )?;
    refusal(
        "retired resource edit",
        pd.update_resource(db, &manager, 1, resource.id, &ResourceUpdate::default())
            .await,
        "Resource retired",
    )?;
    refusal(
        "retired resource still freezes definitions",
        pd.update_resource_type(
            db,
            &manager,
            1,
            kind.id,
            &ResourceTypeUpdate {
                property_definitions: Some(vec![]),
                ..Default::default()
            },
        )
        .await,
        "Resource type in use",
    )?;
    pd.retire_resource_type(db, &manager, 1, kind.id).await?;
    refusal(
        "retired type new resource",
        pd.create_resource(
            db,
            &manager,
            1,
            &NewResource {
                code: "new".into(),
                ..new_resource
            },
        )
        .await,
        "Resource type retired",
    )?;
    verify(
        "history remains selectable after retirement",
        pd.select_revisions(db, &viewer, 1, product.product_id, 1, 2)
            .await?
            .formula
            == f1,
    )?;

    for table in ["factory_formula_revisions", "factory_routing_revisions"] {
        for command in [
            format!("UPDATE {table} SET version=99"),
            format!("DELETE FROM {table}"),
            format!("TRUNCATE {table}"),
        ] {
            let error = client
                .batch_execute(&command)
                .await
                .expect_err("immutable SQL must refuse");
            verify(
                &command,
                error
                    .as_db_error()
                    .is_some_and(|e| e.message() == "Product definition revisions are immutable"),
            )?;
        }
    }
    client
        .execute(
            "UPDATE companies SET status='archived' WHERE tenant_id=1 AND id=1",
            &[],
        )
        .await?;
    refusal(
        "archived company write",
        pd.create_resource_type(
            db,
            &manager,
            1,
            &NewResourceType {
                code: "ARCHIVED".into(),
                name: "Archived".into(),
                ..Default::default()
            },
        )
        .await,
        // An archived company keeps its desks and refuses writes as read-only.
        "This company is archived and read-only",
    )?;
    client
        .execute(
            "UPDATE companies SET status='active' WHERE tenant_id=1 AND id=1",
            &[],
        )
        .await?;
    let rows=client.query("SELECT auditable_type,event,count(*) FROM base_audit_mutations WHERE auditable_type IN ('factory_product_definitions','factory_resources','factory_resource_types','factory_formula_revisions','factory_routing_revisions') GROUP BY 1,2 ORDER BY 1,2",&[]).await?;
    for row in rows {
        println!(
            "audit: {} {} {}",
            row.get::<_, String>(0),
            row.get::<_, String>(1),
            row.get::<_, i64>(2)
        );
    }
    println!("XD1 walkthrough complete");
    Ok(())
}
