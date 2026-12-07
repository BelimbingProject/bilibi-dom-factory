//! Lot-tracked landed cost split, FX exception retry via AI plan,
//! idempotency, 1:1 Finance event ledger reconciliation, freeze trigger,
//! and page rendering checks.

use crate::support::{
    check, landed_cost_payload, open_page, publish_event, receipt_event_payload, run_plan,
    wait_landed_cost_settled, wait_receipt_posted, Actor, Error,
};
use bilibi_agent_api::plans::Plans;
use bilibi_currency::{Currencies, Date, RateInput};
use bilibi_events::Recorded;
use bilibi_factory_inventory::{
    Decimal, Inventory, LandedCostEventStatus, PostingRequest, StockLine,
};
use bilibi_tenancy::Scope;
use bilibi_ui::page::PageService;
use serde_json::json;
use std::{collections::HashMap, str::FromStr, sync::Arc};

pub struct ScenarioCtx<'a> {
    pub app: &'static bilibi_web::App,
    pub db: &'a mut bilibi_database::Db,
    pub boundary: &'a Arc<bilibi_database::MutationBoundary>,
    pub events: &'a Arc<bilibi_events::Events>,
    pub inventory: &'a Arc<Inventory>,
    pub currencies: &'a Arc<Currencies>,
    pub plans: &'a Arc<Plans>,
    pub actor: &'a Actor,
    pub kg_unit_id: i64,
    pub recv_loc_id: i64,
    pub steel_item_id: i64,
    pub lot_item_id: i64,
    pub prev_ym: &'a str,
    pub today_str: &'a str,
    pub today_ts: &'a str,
    pub frozen_lc_id: i64,
}

pub async fn run_lot_and_fx_scenarios(ctx: &mut ScenarioCtx<'_>) -> Result<(), Error> {
    let manager = &ctx.actor.scope;

    // 5. Lot-tracked material split: two lots of 10 KG each, draw 5 KG from LOT-A, apply +40.00 LC to LOT-A.
    let rcpt_lot_a = "posting:20:line:1";
    let rcpt_lot_b = "posting:21:line:1";
    publish_event(
        ctx.boundary,
        ctx.db,
        ctx.events,
        manager,
        "supply_chain/receiving.goods_received",
        "goods_receipt:2",
        rcpt_lot_a,
        &receipt_event_payload(
            2,
            2,
            2,
            2,
            21,
            "RESIN-LC",
            "10",
            "20",
            Some("LOT-A"),
            ctx.today_ts,
            ctx.today_str,
        ),
    )
    .await?;
    publish_event(
        ctx.boundary,
        ctx.db,
        ctx.events,
        manager,
        "supply_chain/receiving.goods_received",
        "goods_receipt:3",
        rcpt_lot_b,
        &receipt_event_payload(
            3,
            3,
            3,
            3,
            31,
            "RESIN-LC",
            "10",
            "20",
            Some("LOT-B"),
            ctx.today_ts,
            ctx.today_str,
        ),
    )
    .await?;
    wait_receipt_posted(ctx.db, ctx.inventory, manager, rcpt_lot_a).await?;
    wait_receipt_posted(ctx.db, ctx.inventory, manager, rcpt_lot_b).await?;
    let lot_a = ctx
        .inventory
        .list_purchase_receipts(ctx.db, manager, 1, None, Some(50))
        .await?
        .into_iter()
        .find(|r| r.event_key == rcpt_lot_a)
        .expect("LOT-A receipt");
    ctx.inventory
        .record_consumption(
            ctx.db,
            manager,
            1,
            &PostingRequest {
                request_id: "consume-5-lot-a".into(),
                evidence: "Consume 5 KG from LOT-A".into(),
                lines: vec![StockLine {
                    item_id: ctx.lot_item_id,
                    location_id: Some(ctx.recv_loc_id),
                    quantity: Decimal::from(5),
                    identity_id: lot_a.identity_id,
                    ..StockLine::default()
                }],
                ..PostingRequest::default()
            },
        )
        .await?;
    let lc_lot_key = "landed_cost_posting:104:receipt_line:21";
    publish_event(
        ctx.boundary,
        ctx.db,
        ctx.events,
        manager,
        "supply_chain/receiving.landed_cost_posted",
        "order:2",
        lc_lot_key,
        &landed_cost_payload(
            104,
            5,
            5,
            "allocation",
            None,
            None,
            ctx.today_str,
            "MYR",
            2,
            2,
            2,
            2,
            21,
            "10",
            "40.00",
            "4.0000",
            ctx.today_ts,
        ),
    )
    .await?;
    let lc5 = wait_landed_cost_settled(ctx.db, ctx.inventory, manager, lc_lot_key).await?;
    check(
        "lot-tracked landed cost splits by lot on-hand (5/10 = 20 WACD / 20 variance)",
        lc5.status == LandedCostEventStatus::Posted
            && Decimal::from_str(lc5.on_hand_amount.as_deref().unwrap_or("0"))?
                == Decimal::from(20)
            && Decimal::from_str(lc5.issued_amount.as_deref().unwrap_or("0"))? == Decimal::from(20),
    )?;

    // 6. Foreign currency landed cost: fails with `no_exchange_rate` exception, then resolves after adding rate.
    let lc_fx_key = "landed_cost_posting:105:receipt_line:31";
    publish_event(
        ctx.boundary,
        ctx.db,
        ctx.events,
        manager,
        "supply_chain/receiving.landed_cost_posted",
        "order:3",
        lc_fx_key,
        &landed_cost_payload(
            105,
            6,
            6,
            "allocation",
            None,
            None,
            ctx.today_str,
            "USD",
            3,
            3,
            3,
            3,
            31,
            "10",
            "10.00",
            "1.0000",
            ctx.today_ts,
        ),
    )
    .await?;
    let lc6 = wait_landed_cost_settled(ctx.db, ctx.inventory, manager, lc_fx_key).await?;
    check(
        "missing exchange rate parks in exception",
        lc6.status == LandedCostEventStatus::Exception
            && lc6.exception_code.as_deref() == Some("no_exchange_rate"),
    )?;

    // Leave another exception for UI/dismiss check (`lc7`), then add USD->MYR rate and retry `lc6` via AI plan!
    let lc_dismiss_key = "landed_cost_posting:106:receipt_line:31";
    publish_event(
        ctx.boundary,
        ctx.db,
        ctx.events,
        manager,
        "supply_chain/receiving.landed_cost_posted",
        "order:3",
        lc_dismiss_key,
        &landed_cost_payload(
            106,
            7,
            7,
            "allocation",
            None,
            None,
            ctx.today_str,
            "EUR",
            3,
            3,
            3,
            3,
            31,
            "10",
            "5.00",
            "0.5000",
            ctx.today_ts,
        ),
    )
    .await?;
    let lc7 = wait_landed_cost_settled(ctx.db, ctx.inventory, manager, lc_dismiss_key).await?;
    check(
        "EUR exception parked for UI/dismissal",
        lc7.status == LandedCostEventStatus::Exception,
    )?;

    let eff_date_parsed: Date = ctx.today_str.parse()?;
    {
        let client = ctx.db.get_mut().await?;
        let mut tx = ctx
            .boundary
            .begin(client, manager.mutation_context("walkthrough.set_rate"))
            .await?;
        let saved = ctx
            .currencies
            .set_rate(
                &mut tx,
                manager,
                &RateInput {
                    from: "USD".into(),
                    to: "MYR".into(),
                    effective_on: eff_date_parsed,
                    rate: Decimal::from(4),
                    source_note: Some("Walkthrough landed cost FX rate".into()),
                    version: None,
                },
            )
            .await?;
        if saved.is_err() {
            return Err("failed to save USD->MYR exchange rate".into());
        }
        tx.commit().await?;
    }
    ctx.db.release();
    run_plan(
        ctx.plans,
        ctx.db,
        ctx.actor,
        "factory.inventory.landed_cost.retry",
        json!({
            "company_id": 1,
            "landed_cost_event_id": lc6.id,
        }),
    )
    .await?;
    let lc6_posted = ctx
        .inventory
        .get_landed_cost(ctx.db, manager, 1, lc6.id)
        .await?;
    check(
        "USD landed cost retried via agent plan converts 10 USD -> 40 MYR into WACD",
        lc6_posted.status == LandedCostEventStatus::Posted
            && Decimal::from_str(lc6_posted.settled_amount.as_deref().unwrap_or("0"))?
                == Decimal::from(40)
            && lc6_posted.settled_currency_code.as_deref() == Some("MYR"),
    )?;

    // Idempotency check: re-emitting `lc_lot_key` is a no-op.
    let dup = publish_event(
        ctx.boundary,
        ctx.db,
        ctx.events,
        manager,
        "supply_chain/receiving.landed_cost_posted",
        "order:2",
        lc_lot_key,
        &landed_cost_payload(
            104,
            5,
            5,
            "allocation",
            None,
            None,
            ctx.today_str,
            "MYR",
            2,
            2,
            2,
            2,
            21,
            "10",
            "40.00",
            "4.0000",
            ctx.today_ts,
        ),
    )
    .await?;
    check(
        "duplicate landed cost event idempotent",
        matches!(dup, Recorded::Existing(_)),
    )?;

    Ok(())
}

pub async fn verify_reconciliation_and_pages(ctx: &mut ScenarioCtx<'_>) -> Result<(), Error> {
    // 7. Verify 1:1 reconciliation between factory_inventory_cost_entries and base_events (`factory/inventory.cost_posted`).
    {
        let client = ctx.db.get().await?;
        let rec = client
            .query_one(
                "WITH ledger_tot AS (
                   SELECT material_id, COALESCE(sum(extended_cost), 0)::numeric(48,12) AS tot
                   FROM factory_inventory_cost_entries
                   WHERE company_id = 1
                   GROUP BY material_id
                 ), event_tot AS (
                   SELECT m.id AS material_id,
                          COALESCE(sum((e.payload->>'amount')::numeric), 0)::numeric(48,12) AS tot
                   FROM base_events e
                   JOIN factory_inventory_materials m
                     ON m.company_id = 1 AND m.item_id = (e.payload->>'item_id')::bigint
                   WHERE e.name IN ('factory/inventory.cost_posted', 'factory/inventory.cost_reversed')
                     AND (e.payload->>'company_id')::bigint = 1
                   GROUP BY m.id
                 )
                 SELECT bool_and(COALESCE(l.tot, 0) = COALESCE(ev.tot, 0)) AS ok,
                        count(*) FILTER (WHERE EXISTS (
                          SELECT 1 FROM base_events e
                          WHERE e.name = 'factory/inventory.cost_posted'
                            AND e.payload->>'cost_source' = 'landed_cost'
                        )) AS has_lc_events
                 FROM ledger_tot l FULL OUTER JOIN event_tot ev USING (material_id)",
                &[],
            )
            .await?;
        let ok: bool = rec.get("ok");
        let has_lc_events: i64 = rec.get("has_lc_events");
        check(
            "1:1 reconciliation between cost ledger and Finance inventory cost events",
            ok && has_lc_events > 0,
        )?;

        let upd = client
            .execute(
                "UPDATE factory_inventory_landed_costs SET status='pending' WHERE id=$1",
                &[&ctx.frozen_lc_id],
            )
            .await;
        check("settled landed cost frozen by SQL trigger", upd.is_err())?;
    }
    ctx.db.release();

    // 8. Page rendering checks.
    let pages = ctx
        .app
        .services
        .get::<PageService<Scope, bilibi_database::Error>>("factory/inventory.pages")?;
    let stock_html = open_page(
        ctx.db,
        &pages,
        &ctx.actor.scope,
        "stock",
        &HashMap::from([("tab".into(), "landed_cost_exceptions".into())]),
    )
    .await?;
    check(
        "stock landed cost exceptions tab renders open exception",
        stock_html.contains("landed-cost-exceptions-table") && stock_html.contains("LC #7"),
    )?;
    let val_html = open_page(
        ctx.db,
        &pages,
        &ctx.actor.scope,
        "valuation",
        &HashMap::from([("tab".into(), "ledger".into())]),
    )
    .await?;
    check(
        "valuation ledger tab renders landed cost entries",
        val_html.contains("Landed cost"),
    )?;

    Ok(())
}
