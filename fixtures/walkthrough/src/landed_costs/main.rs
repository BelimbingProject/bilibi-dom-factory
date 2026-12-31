//! Supply Chain landed cost subscriber proof: WACD revaluation for on-hand
//! stock, variance adjustment for already-issued stock, reversals (including
//! after full stock depletion), lot-tracked split, closed-period roll-forward
//! into the open period, currency conversion, exceptions, 1:1 event ledger
//! reconciliation, and page rendering.
//! Run on a freshly migrated disposable database with `BILIBI_FACTORY_FIXTURE=disposable`.

mod scenarios;
mod support;
mod variance;

use bilibi_agent_api::plans::Plans;
use bilibi_authz::{
    grants::Grants, CapabilityDefinition, RoleDefinition, VocabularyContribution, VOCABULARY,
};
use bilibi_currency::Currencies;
use bilibi_factory_inventory::{
    ClosePeriodRequest, CostEntryFilter, CostEntryKind, Decimal, Inventory, LandedCostEventKind,
    LandedCostEventStatus, MaterialTyping, NewItem, NewLocation, NewUnit, PostingRequest,
    StockLine,
};
use scenarios::{run_lot_and_fx_scenarios, verify_reconciliation_and_pages, ScenarioCtx};
use std::str::FromStr;
use support::{
    check, landed_cost_payload, login_actor, publish_event, receipt_event_payload, spawn_jobs,
    stop_jobs, wait_landed_cost_settled, wait_receipt_posted, Error,
};

bilibi_walkthrough_fixture::inventory::submit! {
    bilibi_walkthrough_fixture::registry::Module {
        id: "supply_chain/receiving",
        layer: bilibi_walkthrough_fixture::registry::Layer::Domains,
        dependencies: &["base/events"],
        migrations: &[],
        services: &[],
    }
}
bilibi_walkthrough_fixture::inventory::submit! {
    bilibi_walkthrough_fixture::registry::Contribution::new(
        bilibi_events::EVENTS,
        "supply_chain/receiving.goods_received",
        bilibi_walkthrough_fixture::registry::Provenance {
            module: "supply_chain/receiving",
            source: file!(),
            line: line!(),
        },
        &bilibi_events::EventType { version: 1 },
    )
}
bilibi_walkthrough_fixture::inventory::submit! {
    bilibi_walkthrough_fixture::registry::Contribution::new(
        bilibi_events::EVENTS,
        "supply_chain/receiving.receipt_reversed",
        bilibi_walkthrough_fixture::registry::Provenance {
            module: "supply_chain/receiving",
            source: file!(),
            line: line!(),
        },
        &bilibi_events::EventType { version: 1 },
    )
}
bilibi_walkthrough_fixture::inventory::submit! {
    bilibi_walkthrough_fixture::registry::Contribution::new(
        bilibi_events::EVENTS,
        "supply_chain/receiving.landed_cost_posted",
        bilibi_walkthrough_fixture::registry::Provenance {
            module: "supply_chain/receiving",
            source: file!(),
            line: line!(),
        },
        &bilibi_events::EventType { version: 1 },
    )
}
bilibi_walkthrough_fixture::inventory::submit! {
    bilibi_walkthrough_fixture::registry::Contribution::new(
        bilibi_events::EVENTS,
        "supply_chain/receiving.landed_cost_reversed",
        bilibi_walkthrough_fixture::registry::Provenance {
            module: "supply_chain/receiving",
            source: file!(),
            line: line!(),
        },
        &bilibi_events::EventType { version: 1 },
    )
}

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();
bilibi_walkthrough_fixture::inventory::submit! {
    bilibi_walkthrough_fixture::registry::Contribution::new(
        VOCABULARY,
        "factory.landed_costs.roles",
        bilibi_walkthrough_fixture::registry::Provenance {
            module: "base/authz",
            source: file!(),
            line: line!(),
        },
        &VocabularyContribution {
            domains: &[],
            verbs: &[],
            capabilities: &[] as &[CapabilityDefinition],
            system_principals: &[],
            roles: &[RoleDefinition {
                code: "manager",
                name: "manager",
                description: "Walkthrough fixture role",
                grant_all: false,
                capabilities: &[
                    "factory.inventory.configuration.view",
                    "factory.inventory.configuration.manage", "factory.inventory.valuation.manage",
                    "factory.inventory.catalog.manage",
                    "factory.inventory.stock.post",
                    "factory.inventory.valuation.view",
                    "commerce.inventory.item.create",
                    "commerce.inventory.item.update",
                    "commerce.inventory.item.view",
                    "commerce.inventory.item.list",
                    "admin.currency.manage",
                    "admin.currency.rates.manage",
                ],
            }],
        },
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
    bilibi_walkthrough_fixture::install(db).await?;
    bilibi_walkthrough_fixture::set_instance_role(db, "development").await?;
    let origin = std::env::var("APP_ORIGIN").unwrap_or_else(|_| "http://localhost:34112".into());
    std::env::set_var("APP_ORIGIN", &origin);
    std::env::set_var("BILIBI_ENV", "development");

    let app: &'static bilibi_web::App = Box::leak(Box::new(bilibi_web::App::new(&pool, &origin)?));
    let modules = bilibi_web::modules()?;
    bilibi_database::seeds::run(db, &modules, app.services.catalog()?, &app.services).await?;
    app.step_up.set_enforced(false);
    app.services
        .get::<Grants>("base/authz.grants")?
        .reconcile(db)
        .await?;

    let grants = app.services.get::<Grants>("base/authz.grants")?;
    let actor = login_actor(db, app, "manager@example.test").await?;
    let manager = actor.scope.clone();
    let admin = login_actor(db, app, "admin@example.test").await?.scope;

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

    let inventory: std::sync::Arc<Inventory> =
        app.services.get(bilibi_factory_inventory::SERVICE)?;
    let currencies: std::sync::Arc<Currencies> = app.services.get(bilibi_currency::SERVICE)?;
    let events: std::sync::Arc<bilibi_events::Events> = app.services.get(bilibi_events::SERVICE)?;
    let plans: std::sync::Arc<Plans> = app.services.get("base/agent_api.plans")?;
    let boundary: std::sync::Arc<bilibi_database::MutationBoundary> =
        app.services.get("base/database.mutations")?;

    // 1. Setup unit, location, and materials.
    let kg = inventory
        .create_unit(
            db,
            &manager,
            1,
            &NewUnit {
                code: "KG".into(),
                name: "Kilogram".into(),
            },
        )
        .await?;
    let recv_loc = inventory
        .create_location(
            db,
            &manager,
            1,
            &NewLocation {
                code: "RECEIVING".into(),
                name: "Receiving".into(),
                cost_center: None,
            },
        )
        .await?;

    let steel = inventory
        .create_material(
            db,
            &manager,
            1,
            &NewItem {
                sku: "STEEL-LC".into(),
                title: "Steel coil".into(),
                status: Some("active".into()),
                currency_code: Some("MYR".into()),
                ..NewItem::default()
            },
            kg.id,
            &MaterialTyping::default(),
        )
        .await?;

    let lot_mat = inventory
        .create_material(
            db,
            &manager,
            1,
            &NewItem {
                sku: "RESIN-LC".into(),
                title: "Resin drum".into(),
                status: Some("active".into()),
                currency_code: Some("MYR".into()),
                ..NewItem::default()
            },
            kg.id,
            &MaterialTyping {
                lot_tracked: true,
                ..MaterialTyping::default()
            },
        )
        .await?;

    // Determine today and prior completed calendar month in UTC.
    let (today_str, today_ts, prev_ym, prev_mid_date, prev_mid_ts, first_open_date) = {
        let client = db.get().await?;
        let row = client
            .query_one(
                "SELECT
                   (now() AT TIME ZONE 'UTC')::date::text AS today_str,
                   to_char(now() AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') AS today_ts,
                   to_char((date_trunc('month', now() AT TIME ZONE 'UTC') - interval '1 month')::date, 'YYYY-MM') AS prev_ym,
                   ((date_trunc('month', now() AT TIME ZONE 'UTC') - interval '1 month') + interval '14 days')::date::text AS prev_mid_date,
                   to_char(((date_trunc('month', now() AT TIME ZONE 'UTC') - interval '1 month') + interval '14 days' + interval '12 hours'), 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') AS prev_mid_ts,
                   date_trunc('month', now() AT TIME ZONE 'UTC')::date::text AS first_open_date",
                &[],
            )
            .await?;
        (
            row.get::<_, String>("today_str"),
            row.get::<_, String>("today_ts"),
            row.get::<_, String>("prev_ym"),
            row.get::<_, String>("prev_mid_date"),
            row.get::<_, String>("prev_mid_ts"),
            row.get::<_, String>("first_open_date"),
        )
    };
    db.release();
    let (prev_year, prev_month): (i32, i32) = {
        let (y, m) = prev_ym.split_once('-').expect("YYYY-MM");
        (y.parse()?, m.parse()?)
    };

    // Seed a closed-period receipt on STEEL-LC in the prior month, then close the prior month.
    let (shutdown, running) = spawn_jobs(app, &pool);

    let rcpt_closed_key = "posting:10:line:1";
    publish_event(
        &boundary,
        db,
        &events,
        &manager,
        "supply_chain/receiving.goods_received",
        "goods_receipt:1",
        rcpt_closed_key,
        &receipt_event_payload(
            1,
            1,
            1,
            1,
            11,
            "STEEL-LC",
            "10",
            "10",
            None,
            &prev_mid_ts,
            &prev_mid_date,
        ),
    )
    .await?;
    wait_receipt_posted(db, &inventory, &manager, rcpt_closed_key).await?;

    let closing_preview = inventory
        .preview_period_closing(db, &manager, 1, prev_year, prev_month)
        .await?;
    let closed_period = inventory
        .close_period(
            db,
            &manager,
            1,
            &ClosePeriodRequest {
                request_id: "close-prev-month".into(),
                period_year: prev_year,
                period_month: prev_month,
                preview_digest: closing_preview.preview_digest.clone(),
                note: None,
            },
        )
        .await?;
    check(
        "prior period closed before landed cost",
        !closed_period.summary.needs_recalculation,
    )?;

    // 2. Closed-period landed cost: receipt and effective_on are both in closed month -> open period (`first_open_date`).
    let lc_closed_key = "landed_cost_posting:100:receipt_line:11";
    publish_event(
        &boundary,
        db,
        &events,
        &manager,
        "supply_chain/receiving.landed_cost_posted",
        "order:1",
        lc_closed_key,
        &landed_cost_payload(
            100,
            1,
            1,
            "allocation",
            None,
            None,
            &prev_mid_date,
            "MYR",
            1,
            1,
            1,
            1,
            11,
            "10",
            "20.00",
            "2.0000",
            &today_ts,
        ),
    )
    .await?;
    let lc1 = wait_landed_cost_settled(db, &inventory, &manager, lc_closed_key).await?;
    check(
        "closed-period landed cost posted",
        lc1.status == LandedCostEventStatus::Posted
            && lc1.on_hand_amount.as_deref() == Some("20.000000000000")
            && lc1.issued_amount.as_deref() == Some("0.000000000000"),
    )?;
    let val_steel_1 = inventory
        .get_material_valuation(db, &manager, 1, steel.item_id, None)
        .await?;
    check(
        "WACD rises from 10 to 12 on closed-period landed cost",
        Decimal::from_str(&val_steel_1.summary.unit_cost)? == Decimal::from(12)
            && Decimal::from_str(&val_steel_1.summary.total_value)? == Decimal::from(120),
    )?;
    let closing_after = inventory
        .get_period_closing(db, &manager, 1, closed_period.summary.id)
        .await?;
    check(
        "prior closed period stays current (no needs_recalculation)",
        !closing_after.summary.needs_recalculation,
    )?;

    let lc_entries = inventory
        .list_cost_entries(
            db,
            &manager,
            1,
            &CostEntryFilter {
                item_id: Some(steel.item_id),
                entry_kind: Some(CostEntryKind::LandedCost),
                ..CostEntryFilter::default()
            },
        )
        .await?;
    check(
        "landed cost entry posted in open period on first_open_date",
        lc_entries.len() == 1 && lc_entries[0].effective_date == first_open_date,
    )?;

    // 3. Reverse LC-1 -> WACD returns to 10.00, total_value returns to 100.00.
    let lc_rev_key = "landed_cost_posting:101:receipt_line:11";
    publish_event(
        &boundary,
        db,
        &events,
        &manager,
        "supply_chain/receiving.landed_cost_reversed",
        "order:1",
        lc_rev_key,
        &landed_cost_payload(
            101,
            2,
            2,
            "reversal",
            Some(1),
            Some("Freight invoice cancelled"),
            &today_str,
            "MYR",
            1,
            1,
            1,
            1,
            11,
            "10",
            "20.00",
            "2.0000",
            &today_ts,
        ),
    )
    .await?;
    let lc2 = wait_landed_cost_settled(db, &inventory, &manager, lc_rev_key).await?;
    check(
        "landed cost reversal posted",
        lc2.status == LandedCostEventStatus::Posted
            && lc2.kind == LandedCostEventKind::Reversal
            && lc2.reverses_inventory_landed_cost_id == Some(lc1.id),
    )?;
    let val_steel_2 = inventory
        .get_material_valuation(db, &manager, 1, steel.item_id, None)
        .await?;
    check(
        "reversal restores WACD to 10 and value to 100",
        Decimal::from_str(&val_steel_2.summary.unit_cost)? == Decimal::from(10)
            && Decimal::from_str(&val_steel_2.summary.total_value)? == Decimal::from(100),
    )?;

    // 4. Partial issue before landed cost: issue 4 KG, leaving 6 KG @ 60.00, then post LC +30.00.
    // Expected split: 6/10 -> 18.00 WACD (+3/KG => WACD 13.00, total 78.00), 4/10 -> 12.00 variance.
    inventory
        .record_consumption(
            db,
            &manager,
            1,
            &PostingRequest {
                request_id: "consume-4-steel".into(),
                evidence: "Consume 4 KG before landed cost".into(),
                lines: vec![StockLine {
                    item_id: steel.item_id,
                    location_id: Some(recv_loc.id),
                    quantity: Decimal::from(4),
                    ..StockLine::default()
                }],
                ..PostingRequest::default()
            },
        )
        .await?;
    let lc_partial_key = "landed_cost_posting:102:receipt_line:11";
    publish_event(
        &boundary,
        db,
        &events,
        &manager,
        "supply_chain/receiving.landed_cost_posted",
        "order:1",
        lc_partial_key,
        &landed_cost_payload(
            102,
            3,
            3,
            "allocation",
            None,
            None,
            &today_str,
            "MYR",
            1,
            1,
            1,
            1,
            11,
            "10",
            "30.00",
            "3.0000",
            &today_ts,
        ),
    )
    .await?;
    let lc3 = wait_landed_cost_settled(db, &inventory, &manager, lc_partial_key).await?;
    check(
        "partial issued landed cost splits 18 on-hand / 12 variance",
        lc3.status == LandedCostEventStatus::Posted
            && Decimal::from_str(lc3.on_hand_amount.as_deref().unwrap_or("0"))?
                == Decimal::from(18)
            && Decimal::from_str(lc3.issued_amount.as_deref().unwrap_or("0"))? == Decimal::from(12),
    )?;
    let val_steel_3 = inventory
        .get_material_valuation(db, &manager, 1, steel.item_id, None)
        .await?;
    check(
        "WACD rises to 13 and total_value to 78 for 6 remaining KG",
        Decimal::from_str(&val_steel_3.summary.unit_cost)? == Decimal::from(13)
            && Decimal::from_str(&val_steel_3.summary.total_value)? == Decimal::from(78),
    )?;

    // Consume remaining 6 KG (issued at 13.00 = 78.00), then reverse LC-3 when 0 KG remain.
    let final_issue = inventory
        .record_consumption(
            db,
            &manager,
            1,
            &PostingRequest {
                request_id: "consume-6-steel".into(),
                evidence: "Consume remaining 6 KG at 13 MYR".into(),
                lines: vec![StockLine {
                    item_id: steel.item_id,
                    location_id: Some(recv_loc.id),
                    quantity: Decimal::from(6),
                    ..StockLine::default()
                }],
                ..PostingRequest::default()
            },
        )
        .await?;
    let final_ext = final_issue
        .entries
        .iter()
        .find(|e| e.role == "stock")
        .and_then(|e| e.extended_cost.as_deref())
        .unwrap_or("0");
    check(
        "subsequent issue after landed cost draws at 13.00 MYR/KG (-78.00)",
        Decimal::from_str(final_ext)? == Decimal::from(-78),
    )?;

    let lc_rev_zero_key = "landed_cost_posting:103:receipt_line:11";
    publish_event(
        &boundary,
        db,
        &events,
        &manager,
        "supply_chain/receiving.landed_cost_reversed",
        "order:1",
        lc_rev_zero_key,
        &landed_cost_payload(
            103,
            4,
            4,
            "reversal",
            Some(3),
            Some("Reversal after full depletion"),
            &today_str,
            "MYR",
            1,
            1,
            1,
            1,
            11,
            "10",
            "30.00",
            "3.0000",
            &today_ts,
        ),
    )
    .await?;
    let lc4 = wait_landed_cost_settled(db, &inventory, &manager, lc_rev_zero_key).await?;
    check(
        "reversal at zero on-hand posts 0 on-hand / 30 variance without negative stock value",
        lc4.status == LandedCostEventStatus::Posted
            && Decimal::from_str(lc4.on_hand_amount.as_deref().unwrap_or("1"))? == Decimal::ZERO
            && Decimal::from_str(lc4.issued_amount.as_deref().unwrap_or("0"))? == Decimal::from(30),
    )?;
    let val_steel_4 = inventory
        .get_material_valuation(db, &manager, 1, steel.item_id, None)
        .await?;
    check(
        "depleted steel valuation remains exact zero",
        Decimal::from_str(&val_steel_4.summary.on_hand_quantity)? == Decimal::ZERO
            && Decimal::from_str(&val_steel_4.summary.total_value)? == Decimal::ZERO,
    )?;

    let mut ctx = ScenarioCtx {
        app,
        db,
        boundary: &boundary,
        events: &events,
        inventory: &inventory,
        currencies: &currencies,
        plans: &plans,
        actor: &actor,
        kg_unit_id: kg.id,
        recv_loc_id: recv_loc.id,
        steel_item_id: steel.item_id,
        lot_item_id: lot_mat.item_id,
        prev_ym: &prev_ym,
        today_str: &today_str,
        today_ts: &today_ts,
        frozen_lc_id: lc1.id,
    };
    run_lot_and_fx_scenarios(&mut ctx).await?;
    variance::run_variance_and_regression_scenarios(&mut ctx).await?;
    verify_reconciliation_and_pages(&mut ctx).await?;

    stop_jobs(shutdown, running).await?;

    if let Ok(bind_addr) = std::env::var("BIND_ADDR") {
        println!("serving walkthrough app at {origin} (bound to {bind_addr})");
        let listener = tokio::net::TcpListener::bind(&bind_addr).await?;
        axum::serve(listener, bilibi_web::staff_router(app.clone())).await?;
    }

    println!("landed costs: ok");
    Ok(())
}
