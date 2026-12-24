//! Walkthrough proofs for the blocking findings tracked in #49:
//! - Finding 1: Live operation execution requires Started status (UI & API).
//! - Finding 3: Server-side revision validation (properties, hold rules, op codes, output_role).
//! - Finding 4: Cloning a revision ("Draft next") preserves non-string process_config values.
//! - Finding 5: No silent truncation past 100 revisions/units or 500 Core products.
use crate::{core_products, fire_with_permit, mount_page, op, plan_commit, verify, Actor, Error};
use bilibi_agent_api::plans::Plans;
use bilibi_database::Error as DbError;
use bilibi_factory_inventory::{Inventory, NewItem, NewUnit};
use bilibi_factory_product_definition::{NewDefinition, ProductDefinition};
use bilibi_factory_production_execution::{NewOrder, OrderKind, OrderStatus, ProductionExecution};
use bilibi_tenancy::Scope;
use bilibi_ui::page::{LiveInput, LiveRequest, PageService};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    time::{Duration, SystemTime},
};

pub(crate) struct Fix49Ids {
    pub(crate) product_id: i64,
    pub(crate) unit_kg_id: i64,
    pub(crate) raw_a_id: i64,
    pub(crate) fg_item_id: i64,
    pub(crate) loc_main_id: i64,
    pub(crate) resource_id: i64,
}

async fn assert_preview_refused(
    db: &mut bilibi_database::Db,
    plans: &Plans,
    who: &Actor,
    key: &str,
    input: Value,
    label: &str,
) -> Result<Value, Error> {
    let review = plans.preview(db, &who.browser, &[op(key, input)]).await?;
    verify(label, review["valid"] == false)?;
    Ok(review)
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn prove_fixes_49(
    db: &mut bilibi_database::Db,
    app: &bilibi_web::App,
    inventory: &Inventory,
    pd: &ProductDefinition,
    pe: &ProductionExecution,
    pd_pages: &PageService<Scope, DbError>,
    pe_pages: &PageService<Scope, DbError>,
    plans: &Plans,
    manager: &Actor,
    ids: &Fix49Ids,
) -> Result<(), Error> {
    println!("== #49 Finding 1: Live execution requires Started status");
    let gated_order = pe
        .create_order(
            db,
            &manager.scope,
            1,
            &NewOrder {
                code: "PO-F1-GATE".into(),
                kind: OrderKind::Order,
                product_id: ids.product_id,
                formula_version: 2,
                routing_version: 2,
                demand_ref: Some("F1".into()),
                work_plan: Default::default(),
            },
        )
        .await?;
    let now = SystemTime::now();
    let live_input = |req: &str| {
        json!({
            "company_id": 1,
            "order_id": gated_order.id,
            "request_id": req,
            "operation_code": "FORM",
            "resource_id": ids.resource_id,
            "started_at": jiff::Timestamp::try_from(now - Duration::from_secs(120)).unwrap().to_string(),
            "completed_at": jiff::Timestamp::try_from(now - Duration::from_secs(60)).unwrap().to_string(),
            "evidence": "F1 gate check",
            "inputs": [{"item_id": ids.raw_a_id, "location_id": ids.loc_main_id, "quantity": "1", "observation": "measured"}],
            "outputs": [{"item_id": ids.fg_item_id, "location_id": ids.loc_main_id, "quantity": "1", "observation": "measured"}]
        })
    };
    let mut detail = mount_page(
        db,
        pe_pages,
        manager,
        "order",
        HashMap::from([("id".into(), gated_order.id.to_string())]),
        HashMap::new(),
    )
    .await?;
    let opened_created = fire_with_permit(
        db,
        app,
        "factory/production_execution.pages",
        &mut detail,
        manager,
        json!({"type": "open_execution"}),
    )
    .await?;
    verify(
        "Finding 1: open_execution refused on Created order",
        opened_created
            .html
            .contains("Start the production order before recording an operation execution.")
            && !opened_created.html.contains("Record operation execution"),
    )?;
    let saved_created = fire_with_permit(
        db,
        app,
        "factory/production_execution.pages",
        &mut detail,
        manager,
        json!({"type": "save_execution"}),
    )
    .await?;
    verify(
        "Finding 1: save_execution refused on Created order",
        saved_created
            .html
            .contains("Start the production order before recording an operation execution.")
            && pe
                .list_executions(db, &manager.scope, 1, gated_order.id, None)
                .await?
                .is_empty(),
    )?;
    let rev_created = assert_preview_refused(
        db,
        plans,
        manager,
        "factory.production_execution.operation.complete",
        live_input("f1-created"),
        "Finding 1: AI Connect live completion refused on Created order",
    )
    .await?;
    verify(
        "Finding 1: Created refusal message names not started",
        rev_created.to_string().contains("Order is not started"),
    )?;

    pe.release_order(db, &manager.scope, 1, gated_order.id, Some(1))
        .await?;
    detail
        .update(LiveRequest {
            db,
            scope: &manager.scope,
            credential: &manager.token,
            input: LiveInput::Refresh,
        })
        .await?;
    let opened_released = fire_with_permit(
        db,
        app,
        "factory/production_execution.pages",
        &mut detail,
        manager,
        json!({"type": "open_execution"}),
    )
    .await?;
    verify(
        "Finding 1: open_execution refused on Released order",
        opened_released
            .html
            .contains("Start the production order before recording an operation execution."),
    )?;
    let rev_released = assert_preview_refused(
        db,
        plans,
        manager,
        "factory.production_execution.operation.complete",
        live_input("f1-released"),
        "Finding 1: AI Connect live completion refused on Released order",
    )
    .await?;
    verify(
        "Finding 1: Released refusal message names not started",
        rev_released.to_string().contains("Order is not started")
            && pe
                .list_executions(db, &manager.scope, 1, gated_order.id, None)
                .await?
                .is_empty(),
    )?;

    pe.start_order(db, &manager.scope, 1, gated_order.id, Some(2))
        .await?;
    let committed = plan_commit(
        db,
        plans,
        manager,
        &[op(
            "factory.production_execution.operation.complete",
            live_input("f1-started"),
        )],
    )
    .await?;
    verify(
        "Finding 1: live completion succeeds once Started",
        committed["execution"]["request_id"] == "f1-started",
    )?;
    pe.end_order(db, &manager.scope, 1, gated_order.id, Some(3))
        .await?;
    verify(
        "Finding 1: idempotent retry still succeeds after Ended",
        plan_commit(
            db,
            plans,
            manager,
            &[op(
                "factory.production_execution.operation.complete",
                live_input("f1-started"),
            )],
        )
        .await?["execution"]["request_id"]
            == "f1-started",
    )?;

    println!("== #49 Finding 3: Server-side revision validation");
    let valid_lines = json!([
        {"item_id": ids.raw_a_id, "unit_id": ids.unit_kg_id, "role": "input", "quantity": "10"},
        {"item_id": ids.fg_item_id, "unit_id": ids.unit_kg_id, "role": "output", "quantity": "10", "output_role": "primary"}
    ]);
    for (label, props) in [
        ("null value spec", json!({"thickness": {"value": null}})),
        (
            "null min/max spec",
            json!({"thickness": {"min": null, "max": null}}),
        ),
        ("blank label spec", json!({"thickness": {"label": "   "}})),
        (
            "blank unit with valid value",
            json!({"thickness": {"value": "1", "unit": "   "}}),
        ),
        (
            "padded duplicate keys",
            json!({" solid ": {"value": "55"}, "solid": {"value": "60"}}),
        ),
    ] {
        assert_preview_refused(
            db,
            plans,
            manager,
            "factory.product_definition.formula.publish",
            json!({
                "company_id": 1,
                "product_id": ids.product_id,
                "lines": valid_lines,
                "process_config": {"properties": props}
            }),
            &format!("Finding 3: formula rejects {label}"),
        )
        .await?;
    }
    for (label, rule) in [
        ("zero hours", json!({"hours": 0})),
        ("negative hours", json!({"hours": -5})),
        ("empty rule", json!({})),
    ] {
        assert_preview_refused(
            db,
            plans,
            manager,
            "factory.product_definition.formula.publish",
            json!({
                "company_id": 1,
                "product_id": ids.product_id,
                "lines": [
                    {"item_id": ids.raw_a_id, "unit_id": ids.unit_kg_id, "role": "input", "quantity": "10", "material_hold_rule": rule},
                    {"item_id": ids.fg_item_id, "unit_id": ids.unit_kg_id, "role": "output", "quantity": "10"}
                ]
            }),
            &format!("Finding 3: line material_hold_rule rejects {label}"),
        )
        .await?;
    }
    for (label, rules) in [
        ("string hours", json!({"1": {"hours": "bad"}})),
        ("zero item key", json!({"0": {"hours": 2}})),
        ("empty array rule", json!({"1": []})),
    ] {
        assert_preview_refused(
            db,
            plans,
            manager,
            "factory.product_definition.formula.publish",
            json!({
                "company_id": 1,
                "product_id": ids.product_id,
                "lines": valid_lines,
                "process_config": {"material_hold_rules": rules}
            }),
            &format!("Finding 3: process_config material_hold_rules rejects {label}"),
        )
        .await?;
    }
    for (label, role) in [
        ("blank output_role", "   ".to_owned()),
        ("oversized output_role", "r".repeat(65)),
    ] {
        assert_preview_refused(
            db,
            plans,
            manager,
            "factory.product_definition.formula.publish",
            json!({
                "company_id": 1,
                "product_id": ids.product_id,
                "lines": [
                    {"item_id": ids.raw_a_id, "unit_id": ids.unit_kg_id, "role": "input", "quantity": "10"},
                    {"item_id": ids.fg_item_id, "unit_id": ids.unit_kg_id, "role": "output", "quantity": "10", "output_role": role}
                ]
            }),
            &format!("Finding 3: formula rejects {label}"),
        )
        .await?;
    }
    for (label, ops_json) in [
        (
            "blank op code",
            json!([{"code": "   ", "sequence": 1, "inputs": [ids.raw_a_id], "outputs": [ids.fg_item_id], "allowed_resource_ids": [ids.resource_id]}]),
        ),
        (
            "padded duplicate op codes",
            json!([
                {"code": "MIX", "sequence": 1, "inputs": [ids.raw_a_id], "outputs": [ids.fg_item_id], "allowed_resource_ids": [ids.resource_id]},
                {"code": "MIX ", "sequence": 2, "inputs": [ids.raw_a_id], "outputs": [ids.fg_item_id], "allowed_resource_ids": [ids.resource_id]}
            ]),
        ),
    ] {
        assert_preview_refused(
            db,
            plans,
            manager,
            "factory.product_definition.routing.publish",
            json!({
                "company_id": 1,
                "product_id": ids.product_id,
                "operations": ops_json
            }),
            &format!("Finding 3: routing rejects {label}"),
        )
        .await?;
    }
    let trimmed_f = plan_commit(
        db,
        plans,
        manager,
        &[op(
            "factory.product_definition.formula.publish",
            json!({
                "company_id": 1,
                "product_id": ids.product_id,
                "lines": [
                    {"item_id": ids.raw_a_id, "unit_id": ids.unit_kg_id, "role": "input", "quantity": "10", "material_hold_rule": {"hours": 4}},
                    {"item_id": ids.fg_item_id, "unit_id": ids.unit_kg_id, "role": "output", "quantity": "10", "output_role": " primary "}
                ],
                "process_config": {
                    "properties": {" solid ": {"value": "55"}}
                }
            }),
        )],
    )
    .await?;
    let trimmed_fv = trimmed_f["formula_revision"]["version"].as_i64().unwrap() as i32;
    let saved_f = pd
        .get_formula_revision(db, &manager.scope, 1, ids.product_id, trimmed_fv)
        .await?;
    verify(
        "Finding 3: padded property key and output_role stored trimmed",
        saved_f.process_config["properties"].get("solid").is_some()
            && saved_f.process_config["properties"]
                .get(" solid ")
                .is_none()
            && saved_f
                .lines
                .iter()
                .find(|l| l.role == "output")
                .and_then(|l| l.output_role.as_deref())
                == Some("primary"),
    )?;
    let trimmed_r = plan_commit(
        db,
        plans,
        manager,
        &[op(
            "factory.product_definition.routing.publish",
            json!({
                "company_id": 1,
                "product_id": ids.product_id,
                "operations": [
                    {"code": " FORM ", "sequence": 1, "inputs": [ids.raw_a_id], "outputs": [ids.fg_item_id], "allowed_resource_ids": [ids.resource_id]}
                ]
            }),
        )],
    )
    .await?;
    let trimmed_rv = trimmed_r["routing_revision"]["version"].as_i64().unwrap() as i32;
    let saved_r = pd
        .get_routing_revision(db, &manager.scope, 1, ids.product_id, trimmed_rv)
        .await?;
    verify(
        "Finding 3: padded op.code stored trimmed",
        saved_r.operations[0].code == "FORM",
    )?;

    println!("== #49 Finding 4: Cloning revision preserves typed process_config values");
    let typed_f = plan_commit(
        db,
        plans,
        manager,
        &[op(
            "factory.product_definition.formula.publish",
            json!({
                "company_id": 1,
                "product_id": ids.product_id,
                "lines": valid_lines,
                "process_config": {
                    "process_family": "extrusion",
                    "properties": {
                        "food_grade": true,
                        "density": 1.25,
                        "solid_content": {"value": 55, "min": 50, "max": 60}
                    },
                    "tolerances": {
                        "weight_pct": 0.5,
                        "thickness_mm": {"min": -0.02, "max": 0.02},
                        "strict": false
                    }
                }
            }),
        )],
    )
    .await?;
    let typed_fv = typed_f["formula_revision"]["version"].as_i64().unwrap() as i32;
    let mut panel = mount_page(
        db,
        pd_pages,
        manager,
        "product-panel",
        HashMap::from([("product_id".into(), ids.product_id.to_string())]),
        HashMap::new(),
    )
    .await?;
    let _ = fire_with_permit(
        db,
        app,
        "factory/product_definition.pages",
        &mut panel,
        manager,
        json!({"type": "formula_clone", "id": typed_fv.to_string()}),
    )
    .await?;
    let cloned_pub = fire_with_permit(
        db,
        app,
        "factory/product_definition.pages",
        &mut panel,
        manager,
        json!({"type": "publish_formula"}),
    )
    .await?;
    verify(
        "Finding 4: cloned typed revision publishes cleanly",
        cloned_pub.html.contains("Formula revision published."),
    )?;
    let cloned_rev = pd
        .get_formula_revision(db, &manager.scope, 1, ids.product_id, typed_fv + 1)
        .await?;
    let props = &cloned_rev.process_config["properties"];
    let tols = &cloned_rev.process_config["tolerances"];
    verify(
        "Finding 4: boolean/numeric properties and structured tolerances preserved without stringification",
        props["food_grade"] == Value::Bool(true)
            && props["density"] == json!(1.25)
            && props["solid_content"]["value"] == json!(55)
            && tols["weight_pct"] == json!(0.5)
            && tols["thickness_mm"] == json!({"min": -0.02, "max": 0.02})
            && tols["strict"] == Value::Bool(false),
    )?;

    println!(
        "== #49 Finding 5: No silent truncation past 100 revisions/units or 500 Core products"
    );
    {
        let client = db.get().await?;
        let tenant = manager.scope.tenant();
        // Insert 505 Core products alphabetically before "ZZZ-506" so the target product
        // sits beyond offset 500 in Core's default ORDER BY name, id list.
        client
            .execute(
                "INSERT INTO core_products(tenant_id,code,name,kind,base_unit)
                 SELECT $1, format('AAA-%04s', g), format('AAA Bulk Product %04s', g), 'goods', 'each'
                 FROM generate_series(1, 505) AS g",
                &[&tenant],
            )
            .await?;
        // Insert 105 units alphabetically before "ZZZ-U106" so the target unit sits past 100.
        client
            .execute(
                "INSERT INTO factory_inventory_units(tenant_id,company_id,code,name)
                 SELECT $1, 1, format('AAU-%03s', g), format('AA Unit %03s', g)
                 FROM generate_series(1, 105) AS g",
                &[&tenant],
            )
            .await?;
    }
    let unit_106 = inventory
        .create_unit(
            db,
            &manager.scope,
            1,
            &NewUnit {
                code: "ZZZ-U106".into(),
                name: "ZZZ Unit 106".into(),
            },
        )
        .await?;
    let p506_item = inventory
        .create_item(
            db,
            &manager.scope,
            1,
            &NewItem {
                sku: "ZZZ-ITEM-506".into(),
                title: "ZZZ Item 506".into(),
                status: Some("active".into()),
                currency_code: Some("MYR".into()),
                ..Default::default()
            },
        )
        .await?;
    let p506_id = core_products::goods(
        &**db.get().await?,
        manager.scope.tenant(),
        "ZZZ-506",
        "ZZZ Product Beyond 500",
    )
    .await?;
    pd.create_definition(
        db,
        &manager.scope,
        1,
        &NewDefinition {
            product_id: p506_id,
            item_id: p506_item.id,
        },
    )
    .await?;
    let p506_lines = json!([
        {"item_id": ids.raw_a_id, "unit_id": ids.unit_kg_id, "role": "input", "quantity": "2"},
        {"item_id": p506_item.id, "unit_id": unit_106.id, "role": "output", "quantity": "2"}
    ]);
    let p506_ops = json!([
        {"code": "MAKE", "sequence": 1, "inputs": [ids.raw_a_id], "outputs": [p506_item.id], "allowed_resource_ids": [ids.resource_id]}
    ]);
    {
        let client = db.get().await?;
        let tenant = manager.scope.tenant();
        client
            .execute(
                "INSERT INTO factory_formula_revisions(tenant_id,company_id,product_id,version,lines,process_config)
                 SELECT $1, 1, $2, g, $3::jsonb, '{}'::jsonb
                 FROM generate_series(1, 104) AS g",
                &[&tenant, &p506_id, &p506_lines],
            )
            .await?;
        client
            .execute(
                "INSERT INTO factory_routing_revisions(tenant_id,company_id,product_id,version,operations,process_config)
                 SELECT $1, 1, $2, g, $3::jsonb, '{}'::jsonb
                 FROM generate_series(1, 104) AS g",
                &[&tenant, &p506_id, &p506_ops],
            )
            .await?;
    }
    let f105 = pd
        .publish_formula(
            db,
            &manager.scope,
            1,
            p506_id,
            &json!({"lines": p506_lines}),
        )
        .await?;
    let r105 = pd
        .publish_routing(
            db,
            &manager.scope,
            1,
            p506_id,
            &json!({"operations": p506_ops}),
        )
        .await?;
    verify(
        "Finding 5: published revision v105 for formula and routing",
        f105.version == 105 && r105.version == 105,
    )?;

    let mut panel_506 = mount_page(
        db,
        pd_pages,
        manager,
        "product-panel",
        HashMap::from([("product_id".into(), p506_id.to_string())]),
        HashMap::new(),
    )
    .await?;
    let panel_html = panel_506
        .update(LiveRequest {
            db,
            scope: &manager.scope,
            credential: &manager.token,
            input: LiveInput::Refresh,
        })
        .await?
        .html;
    verify(
        "Finding 5: product panel shows v105 revisions and unit past 100",
        panel_html.contains("v105") && panel_html.contains("ZZZ-U106"),
    )?;
    let clone_105 = fire_with_permit(
        db,
        app,
        "factory/product_definition.pages",
        &mut panel_506,
        manager,
        json!({"type": "formula_clone", "id": "105"}),
    )
    .await?;
    verify(
        "Finding 5: Draft next clones v105 past 100-revision mark",
        clone_105.html.contains("New formula revision (from v105)"),
    )?;

    let order_506 = pe
        .create_order(
            db,
            &manager.scope,
            1,
            &NewOrder {
                code: "PO-BEYOND-500".into(),
                kind: OrderKind::Order,
                product_id: p506_id,
                formula_version: 105,
                routing_version: 105,
                demand_ref: None,
                work_plan: Default::default(),
            },
        )
        .await?;
    verify(
        "Finding 5: order created on product past 500 with v105",
        order_506.status == OrderStatus::Created,
    )?;
    let mut list_page = mount_page(
        db,
        pe_pages,
        manager,
        "orders",
        HashMap::new(),
        HashMap::new(),
    )
    .await?;
    let list_html = list_page
        .update(LiveRequest {
            db,
            scope: &manager.scope,
            credential: &manager.token,
            input: LiveInput::Refresh,
        })
        .await?
        .html;
    verify(
        "Finding 5: /factory/orders shows real name for product past 500",
        list_html.contains("ZZZ-506")
            && list_html.contains("ZZZ Product Beyond 500")
            && !list_html.contains(&format!("Product #{p506_id}")),
    )?;
    let modal_html = fire_with_permit(
        db,
        app,
        "factory/production_execution.pages",
        &mut list_page,
        manager,
        json!({"type": "open_create"}),
    )
    .await?
    .html;
    verify(
        "Finding 5: Create Order modal opens",
        modal_html.contains("New production order"),
    )?;
    let searched = fire_with_permit(
        db,
        app,
        "factory/production_execution.pages",
        &mut list_page,
        manager,
        json!({
            "type": "change_create",
            "order[product_query]": "ZZZ-506",
            "order[unit_query]": "ZZZ-U106",
        }),
    )
    .await?
    .html;
    verify(
        "Finding 5: Create Order search resolves product past 500 and unit past 100",
        searched.contains("ZZZ Product Beyond 500")
            && searched.contains("ZZZ Unit 106")
            && !searched.contains(&format!("Product #{p506_id}")),
    )?;
    let mut detail_506 = mount_page(
        db,
        pe_pages,
        manager,
        "order",
        HashMap::from([("id".into(), order_506.id.to_string())]),
        HashMap::new(),
    )
    .await?;
    let detail_html = detail_506
        .update(LiveRequest {
            db,
            scope: &manager.scope,
            credential: &manager.token,
            input: LiveInput::Refresh,
        })
        .await?
        .html;
    verify(
        "Finding 5: /factory/orders/{id} shows real name for product past 500 and unit past 100",
        detail_html.contains("ZZZ-506")
            && detail_html.contains("ZZZ Product Beyond 500")
            && detail_html.contains("ZZZ-U106")
            && !detail_html.contains(&format!("Product #{p506_id}")),
    )?;
    Ok(())
}
