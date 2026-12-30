use crate::{fire_with_permit, mount_page, op, plan_commit, verify, Actor, Error};
use bilibi_agent_api::{plans::Plans, Registry};
use bilibi_database::Error as DbError;
use bilibi_factory_inventory::{Decimal, Inventory, Observation, PostingRequest, StockLine};
use bilibi_factory_production_execution::{OrderKind, OrderStatus, ProductionExecution};
use bilibi_tenancy::Scope;
use bilibi_ui::page::PageService;
use serde_json::json;
use std::{
    collections::HashMap,
    time::{Duration, SystemTime},
};

pub(crate) struct OrderProofIds {
    pub(crate) product_id: i64,
    pub(crate) unit_kg_id: i64,
    pub(crate) raw_b_id: i64,
    pub(crate) other_id: i64,
    pub(crate) raw_a_id: i64,
    pub(crate) fg_item_id: i64,
    pub(crate) loc_main_id: i64,
    pub(crate) resource_id: i64,
}

pub(crate) async fn prove_orders(
    db: &mut bilibi_database::Db,
    app: &'static bilibi_web::App,
    pe: &ProductionExecution,
    pe_pages: &PageService<Scope, DbError>,
    registry: &Registry,
    plans: &Plans,
    manager: &Actor,
    ids: &OrderProofIds,
) -> Result<(i64, i64), Error> {
    // 4. Production Order Lifecycle UI via PageService + PageContracts.
    let mut orders_page = mount_page(
        db,
        pe_pages,
        manager,
        "orders",
        HashMap::new(),
        HashMap::new(),
    )
    .await?;
    let opened = fire_with_permit(
        db,
        app,
        "factory/production_execution.pages",
        &mut orders_page,
        manager,
        json!({"type": "open_create"}),
    )
    .await?;
    verify(
        "create order modal opens",
        opened.html.contains("New production order"),
    )?;
    let _ = fire_with_permit(
        db,
        app,
        "factory/production_execution.pages",
        &mut orders_page,
        manager,
        json!({
            "type": "change_create",
            "order[code]": "PO-2026-001",
            "order[kind]": "order",
            "order[product_id]": ids.product_id.to_string(),
        }),
    )
    .await?;
    let created = fire_with_permit(
        db,
        app,
        "factory/production_execution.pages",
        &mut orders_page,
        manager,
        json!({
            "type": "create_order",
            "order[code]": "PO-2026-001",
            "order[kind]": "order",
            "order[product_id]": ids.product_id.to_string(),
            "order[formula_version]": "2",
            "order[routing_version]": "2",
            "order[demand_ref]": "SO-1001",
            "order[target_quantity]": "20",
            "order[target_unit_id]": ids.unit_kg_id.to_string(),
            "order[due_on]": "2026-12-15",
        }),
    )
    .await?;
    let redirect = created.redirect.clone().unwrap_or_default();
    verify(
        "create order redirects to order detail with flash",
        redirect.starts_with("/factory/orders/")
            && created
                .flash
                .as_ref()
                .is_some_and(|(_, m)| m == "Production order created."),
    )?;
    let order_id: i64 = redirect.rsplit('/').next().unwrap().parse()?;
    let (traveller_order, traveller) = pe
        .get_order_traveller(db, &manager.scope, 1, order_id)
        .await?;
    verify(
        "public get_order_traveller returns frozen plan and routing steps",
        traveller_order.id == order_id
            && traveller.quantity.as_deref() == Some("20")
            && traveller.unit.as_deref() == Some("kg")
            && traveller.due_on.as_deref() == Some("2026-12-15")
            && !traveller.operations.is_empty(),
    )?;

    // Illegal transitions refused on Created order
    let bad_start = plans
        .preview(
            db,
            &manager.browser,
            &[op(
                "factory.production_execution.order.start",
                json!({"company_id": 1, "order_id": order_id}),
            )],
        )
        .await?;
    verify(
        "cannot start a Created order before release",
        bad_start["valid"] == false,
    )?;

    // Open Order Detail page -> Release -> Start -> Record Execution -> End
    let mut detail = mount_page(
        db,
        pe_pages,
        manager,
        "order",
        HashMap::from([("id".into(), order_id.to_string())]),
        HashMap::new(),
    )
    .await?;
    let req_rel = fire_with_permit(
        db,
        app,
        "factory/production_execution.pages",
        &mut detail,
        manager,
        json!({"type": "request_release"}),
    )
    .await?;
    verify(
        "release renders ConfirmDialog",
        req_rel.html.contains("Release this production order?"),
    )?;
    let rel = fire_with_permit(
        db,
        app,
        "factory/production_execution.pages",
        &mut detail,
        manager,
        json!({"type": "confirm_release"}),
    )
    .await?;
    verify(
        "order transitioned Created -> Released",
        rel.html.contains("Production order released.")
            && pe.get_order(db, &manager.scope, 1, order_id).await?.status == OrderStatus::Released,
    )?;

    // Stale version conflict check via agent plan
    let stale = plans
        .preview(
            db,
            &manager.browser,
            &[op(
                "factory.production_execution.order.start",
                json!({"company_id": 1, "order_id": order_id, "version": 1}),
            )],
        )
        .await?;
    verify("stale version transition refused", stale["valid"] == false)?;

    let _ = fire_with_permit(
        db,
        app,
        "factory/production_execution.pages",
        &mut detail,
        manager,
        json!({"type": "request_start"}),
    )
    .await?;
    let started = fire_with_permit(
        db,
        app,
        "factory/production_execution.pages",
        &mut detail,
        manager,
        json!({"type": "confirm_start"}),
    )
    .await?;
    verify(
        "order transitioned Released -> Started",
        started.html.contains("Production order started.")
            && pe.get_order(db, &manager.scope, 1, order_id).await?.status == OrderStatus::Started,
    )?;

    // Record operation execution through UI modal -> PageContracts -> operation.complete
    let opened_exec = fire_with_permit(
        db,
        app,
        "factory/production_execution.pages",
        &mut detail,
        manager,
        json!({"type": "open_execution"}),
    )
    .await?;
    verify(
        "record execution modal opens on Started order",
        opened_exec.html.contains("Record operation execution"),
    )?;
    let instant = crate::run_time::now(db, app, &manager.scope).await?;
    let mut event = async |payload| {
        fire_with_permit(
            db,
            app,
            "factory/production_execution.pages",
            &mut detail,
            manager,
            payload,
        )
        .await
    };
    event(json!({"type":"exec_change_head","exec[evidence]":"Shift A run #1"})).await?;
    let blank = event(json!({"type":"save_execution"})).await?;
    verify(
        "a reference alone cannot post a batch",
        blank.html.contains("Enter a valid start")
            && blank.html.contains("Enter a valid completion")
            && blank.html.contains("choose a stock location")
            && blank.html.contains("quantity must be greater"),
    )?;
    event(json!({"type":"exec_change_head", "exec[started_at]":instant, "exec[completed_at]":instant, "exec[location_id]":ids.other_id.to_string()})).await?;
    for (row, item, quantity) in [(0, ids.raw_a_id, "10"), (1, ids.raw_b_id, "2")] {
        event(json!({"type":"exec_change_input","ein[row]":row.to_string(),"ein[item_id]":item.to_string(),"ein[quantity]":quantity,"ein[location_id]":ids.other_id.to_string()})).await?;
    }
    event(json!({"type":"exec_change_output","eout[row]":"0","eout[item_id]":ids.fg_item_id.to_string(),"eout[quantity]":"12","eout[location_id]":ids.other_id.to_string()})).await?;
    let short = event(json!({"type":"save_execution"})).await?;
    verify(
        "shortage identifies draw, place and quantity",
        short
            .html
            .contains("Input 1 · Base Compound (RM-BASE) at Annex (ANNEX) (kg)")
            && short.html.contains("Requested 10, available 0, short 10."),
    )?;
    event(json!({"type":"exec_change_head","exec[location_id]":ids.loc_main_id.to_string()}))
        .await?;
    let saved_exec = fire_with_permit(
        db,
        app,
        "factory/production_execution.pages",
        &mut detail,
        manager,
        json!({"type": "save_execution"}),
    )
    .await?;
    verify(
        "operation execution recorded through UI PageContracts",
        saved_exec.html.contains("Operation execution recorded.")
            && pe
                .list_executions(db, &manager.scope, 1, order_id, None)
                .await?
                .len()
                == 1,
    )?;

    let again = fire_with_permit(
        db,
        app,
        "factory/production_execution.pages",
        &mut detail,
        manager,
        json!({"type":"open_execution"}),
    )
    .await?;
    verify(
        "next run shows actual progress",
        again
            .html
            .contains("Target 20 kg · Recorded 12 kg · Outstanding 8 kg"),
    )?;
    fire_with_permit(
        db,
        app,
        "factory/production_execution.pages",
        &mut detail,
        manager,
        json!({"type":"close_execution"}),
    )
    .await?;

    let inventory = app
        .services
        .get::<Inventory>(bilibi_factory_inventory::SERVICE)?;
    let run = pe
        .list_executions(db, &manager.scope, 1, order_id, None)
        .await?
        .into_iter()
        .next()
        .ok_or("recorded run missing")?;
    let corr_down = inventory
        .record_production_correction(
            db,
            &manager.scope,
            1,
            &PostingRequest {
                request_id: "progress-corr-down".into(),
                evidence: "Output weight recount".into(),
                reason: Some("Recounted output".into()),
                corrects_transaction_id: Some(run.inventory_transaction_id),
                lines: vec![StockLine {
                    item_id: ids.fg_item_id,
                    location_id: Some(ids.loc_main_id),
                    quantity: Decimal::from(-10),
                    observation: Observation::Measured,
                    extended_cost: Some(Decimal::ZERO),
                    ..Default::default()
                }],
                ..Default::default()
            },
            &crate::AUTHORITY,
        )
        .await?;
    let after_corr_down = fire_with_permit(
        db,
        app,
        "factory/production_execution.pages",
        &mut detail,
        manager,
        json!({"type":"open_execution"}),
    )
    .await?;
    verify(
        "progress nets signed output correction",
        after_corr_down
            .html
            .contains("Target 20 kg · Recorded 2 kg · Outstanding 18 kg"),
    )?;
    fire_with_permit(
        db,
        app,
        "factory/production_execution.pages",
        &mut detail,
        manager,
        json!({"type":"close_execution"}),
    )
    .await?;

    let _corr_chain = inventory
        .record_production_correction(
            db,
            &manager.scope,
            1,
            &PostingRequest {
                request_id: "progress-corr-chain".into(),
                evidence: "Second recount on correction".into(),
                reason: Some("Adjustment of previous correction".into()),
                corrects_transaction_id: Some(corr_down.id),
                lines: vec![
                    StockLine {
                        item_id: ids.fg_item_id,
                        location_id: Some(ids.loc_main_id),
                        quantity: Decimal::from(4),
                        observation: Observation::Measured,
                        extended_cost: Some(Decimal::ZERO),
                        ..Default::default()
                    },
                    StockLine {
                        item_id: ids.raw_a_id,
                        location_id: Some(ids.loc_main_id),
                        quantity: Decimal::from(1),
                        observation: Observation::Measured,
                        extended_cost: Some(Decimal::ZERO),
                        ..Default::default()
                    },
                ],
                ..Default::default()
            },
            &crate::AUTHORITY,
        )
        .await?;
    let after_corr_chain = fire_with_permit(
        db,
        app,
        "factory/production_execution.pages",
        &mut detail,
        manager,
        json!({"type":"open_execution"}),
    )
    .await?;
    verify(
        "progress follows correction chains and ignores input corrections",
        after_corr_chain
            .html
            .contains("Target 20 kg · Recorded 6 kg · Outstanding 14 kg"),
    )?;
    fire_with_permit(
        db,
        app,
        "factory/production_execution.pages",
        &mut detail,
        manager,
        json!({"type":"close_execution"}),
    )
    .await?;

    let waste_reason = pe
        .create_wastage_reason(
            db,
            &manager.scope,
            1,
            &json!({"code": "SCRAP-OUT", "label": "Scrap loss"}),
        )
        .await?;
    let reason_id = waste_reason["id"].as_i64().ok_or("wastage reason id")?;
    let run_tx = inventory
        .get_transaction(db, &manager.scope, 1, run.inventory_transaction_id)
        .await?;
    let fg_entry_id = run_tx
        .entries
        .iter()
        .find(|e| e.role == "stock" && e.item_id == Some(ids.fg_item_id))
        .map(|e| e.id)
        .ok_or("missing output stock entry")?;
    let waste_out = pe
        .record_wastage(
            db,
            &manager.scope,
            1,
            run.id,
            &json!({
                "request_id": "progress-waste-out",
                "reason_id": reason_id,
                "item_id": ids.fg_item_id,
                "location_id": ids.loc_main_id,
                "source_entry_id": fg_entry_id,
                "quantity": "3",
                "observation": "measured"
            }),
        )
        .await?;
    let after_waste = fire_with_permit(
        db,
        app,
        "factory/production_execution.pages",
        &mut detail,
        manager,
        json!({"type":"open_execution"}),
    )
    .await?;
    verify(
        "progress deducts output-side wastage",
        after_waste
            .html
            .contains("Target 20 kg · Recorded 3 kg · Outstanding 17 kg"),
    )?;
    fire_with_permit(
        db,
        app,
        "factory/production_execution.pages",
        &mut detail,
        manager,
        json!({"type":"close_execution"}),
    )
    .await?;

    let _waste_corr = pe
        .correct_wastage(
            db,
            &manager.scope,
            1,
            waste_out["id"].as_i64().ok_or("wastage id")?,
            &json!({
                "request_id": "progress-waste-out-corr",
                "quantity": "1",
                "extended_cost": "0",
                "correction_reason": "Reweighed scrap"
            }),
        )
        .await?;
    let _waste_in = pe
        .record_wastage(
            db,
            &manager.scope,
            1,
            run.id,
            &json!({
                "request_id": "progress-waste-in",
                "reason_id": reason_id,
                "item_id": ids.raw_a_id,
                "location_id": ids.loc_main_id,
                "quantity": "1",
                "observation": "measured"
            }),
        )
        .await?;
    let after_waste_corr = fire_with_permit(
        db,
        app,
        "factory/production_execution.pages",
        &mut detail,
        manager,
        json!({"type":"open_execution"}),
    )
    .await?;
    verify(
        "progress nets wastage corrections without double-counting and ignores input wastage",
        after_waste_corr
            .html
            .contains("Target 20 kg · Recorded 5 kg · Outstanding 15 kg"),
    )?;
    fire_with_permit(
        db,
        app,
        "factory/production_execution.pages",
        &mut detail,
        manager,
        json!({"type":"close_execution"}),
    )
    .await?;
    // End / Close order
    let req_end = fire_with_permit(
        db,
        app,
        "factory/production_execution.pages",
        &mut detail,
        manager,
        json!({"type": "request_end"}),
    )
    .await?;
    verify(
        "end renders ConfirmDialog",
        req_end
            .html
            .contains("End and close this production order?"),
    )?;
    let ended = fire_with_permit(
        db,
        app,
        "factory/production_execution.pages",
        &mut detail,
        manager,
        json!({"type": "confirm_end"}),
    )
    .await?;
    verify(
        "order transitioned Started -> Ended",
        ended.html.contains("Production order ended and closed.")
            && ended.html.contains("Status history")
            && ended.html.contains("order-history-")
            && pe.get_order(db, &manager.scope, 1, order_id).await?.status == OrderStatus::Ended,
    )?;
    let workflow = app
        .services
        .get::<bilibi_workflow::Engine>(bilibi_workflow::SERVICE)?;
    let ui_history = workflow
        .history(
            db,
            &manager.scope,
            "factory.production_order",
            order_id,
            None,
            50,
        )
        .await?;
    let ui_outbox: i64 = db
        .get()
        .await?
        .query_one(
            "SELECT count(*) FROM base_workflow_transition_outbox o JOIN base_workflow_status_history h ON h.id=o.history_id JOIN base_workflow_bindings b ON b.id=h.binding_id WHERE b.tenant_id=1 AND b.subject_type='factory.production_order' AND b.subject_id=$1",
            &[&order_id],
        )
        .await?
        .get(0);
    verify(
        "UI order lifecycle records Workflow history, TAT, and outbox rows",
        ui_history.entries.len() == 3
            && ui_history.entries[0].from_status == "created"
            && ui_history.entries[0].status == "released"
            && ui_history.entries[0].tat.is_none()
            && ui_history.entries[1].from_status == "released"
            && ui_history.entries[1].status == "started"
            && ui_history.entries[1].tat.is_some()
            && ui_history.entries[2].from_status == "started"
            && ui_history.entries[2].status == "ended"
            && ui_history.entries[2].tat.is_some()
            && ui_outbox == 3,
    )?;

    // Live completion on Ended order refused
    let now = SystemTime::now();
    let ended_complete = plans
        .preview(
            db,
            &manager.browser,
            &[op(
                "factory.production_execution.operation.complete",
                json!({
                    "company_id": 1,
                    "order_id": order_id,
                    "request_id": "after-end-1",
                    "operation_code": "FORM",
                    "resource_id": ids.resource_id,
                    "started_at": jiff::Timestamp::try_from(now - Duration::from_secs(120))?.to_string(),
                    "completed_at": jiff::Timestamp::try_from(now - Duration::from_secs(60))?.to_string(),
                    "evidence": "Late run",
                    "inputs": [{"item_id": ids.raw_a_id, "location_id": ids.loc_main_id, "quantity": "1", "observation": "measured"}],
                    "outputs": [{"item_id": ids.fg_item_id, "location_id": ids.loc_main_id, "quantity": "1", "observation": "measured"}]
                }),
            )],
        )
        .await?;
    verify(
        "live completion on Ended order refused",
        ended_complete["valid"] == false,
    )?;

    // 5. Full agent-only lifecycle (create -> release -> start -> end) + filtered order.list
    let ai_order = plan_commit(
        db,
        plans,
        manager,
        &[op(
            "factory.production_execution.order.create",
            json!({
                "company_id": 1,
                "code": "PO-2026-002",
                "kind": "batch",
                "product_id": ids.product_id,
                "formula_version": 2,
                "routing_version": 2,
                "demand_ref": "BATCH-42",
                "work_plan":{"target_quantity":"20","target_unit_id":ids.unit_kg_id}
            }),
        )],
    )
    .await?;
    let ai_order_id = ai_order["order"]["id"].as_i64().unwrap();
    plan_commit(
        db,
        plans,
        manager,
        &[op(
            "factory.production_execution.order.release",
            json!({"company_id": 1, "order_id": ai_order_id, "version": 1}),
        )],
    )
    .await?;
    plan_commit(
        db,
        plans,
        manager,
        &[op(
            "factory.production_execution.order.start",
            json!({"company_id": 1, "order_id": ai_order_id, "version": 2}),
        )],
    )
    .await?;
    let started_list = registry
        .read(
            db,
            &manager.scope,
            "factory.production_execution.order.list",
            &json!({"company_id": 1, "status": "started", "kind": "batch"}),
        )
        .await?;
    verify(
        "agent order.list filters by status and kind",
        started_list["result"]
            .as_array()
            .is_some_and(|rows| rows.len() == 1 && rows[0]["id"] == ai_order_id),
    )?;
    let page_0 = registry
        .read(
            db,
            &manager.scope,
            "factory.production_execution.order.list",
            &json!({"company_id": 1, "limit": 1, "offset": 0}),
        )
        .await?;
    let page_1 = registry
        .read(
            db,
            &manager.scope,
            "factory.production_execution.order.list",
            &json!({"company_id": 1, "limit": 1, "offset": 1}),
        )
        .await?;
    let id_0 = page_0["result"][0]["id"].as_i64();
    let id_1 = page_1["result"][0]["id"].as_i64();
    verify(
        "agent order.list pages with limit and offset",
        id_0.is_some() && id_1.is_some() && id_0 != id_1,
    )?;

    // Create one Created order ready for interactive Chrome walkthrough
    let _ = pe
        .create_order(
            db,
            &manager.scope,
            1,
            &bilibi_factory_production_execution::NewOrder {
                code: "PO-2026-003".into(),
                kind: OrderKind::Order,
                product_id: Some(ids.product_id),
                formula_version: Some(2),
                routing_version: Some(2),
                demand_ref: Some("DEMO-RUN".into()),
                ..Default::default()
            },
        )
        .await?;
    Ok((order_id, ai_order_id))
}
