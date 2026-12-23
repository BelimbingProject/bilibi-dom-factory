//! Variance revaluation, back-dated outflow, cost-basis exclusion, and
//! closed-period recalculation guard scenarios for the landed-cost walkthrough.

use crate::scenarios::ScenarioCtx;
use crate::support::{
    check, landed_cost_payload, publish_event, receipt_event_payload, run_plan,
    wait_landed_cost_settled, wait_receipt_posted, Error,
};
use bilibi_factory_inventory::{
    ClosePeriodRequest, CostBasisRequest, Decimal, LandedCostEventStatus, MaterialTyping, NewItem,
    PostingRequest, StockLine,
};
use serde_json::{json, Value};
use std::{str::FromStr, time::SystemTime};

pub async fn run_variance_and_regression_scenarios(ctx: &mut ScenarioCtx<'_>) -> Result<(), Error> {
    let manager = &ctx.actor.scope;

    // 7. Full-consumption -> landed cost -> variance: WACD stays unchanged and closing matches live.
    let full_mat = ctx
        .inventory
        .create_material(
            ctx.db,
            manager,
            1,
            &NewItem {
                sku: "FULL-LC".into(),
                title: "Full consumption plate".into(),
                status: Some("active".into()),
                currency_code: Some("MYR".into()),
                ..NewItem::default()
            },
            ctx.kg_unit_id,
            &MaterialTyping::default(),
        )
        .await?;
    let rcpt_full_key = "posting:40:line:1";
    publish_event(
        ctx.boundary,
        ctx.db,
        ctx.events,
        manager,
        "supply_chain/receiving.goods_received",
        "goods_receipt:4",
        rcpt_full_key,
        &receipt_event_payload(
            4,
            4,
            4,
            4,
            41,
            "FULL-LC",
            "10",
            "10",
            None,
            ctx.today_ts,
            ctx.today_str,
        ),
    )
    .await?;
    wait_receipt_posted(ctx.db, ctx.inventory, manager, rcpt_full_key).await?;
    ctx.inventory
        .record_consumption(
            ctx.db,
            manager,
            1,
            &PostingRequest {
                request_id: "consume-all-full-lc".into(),
                evidence: "Consume 10 KG before landed cost arrives".into(),
                lines: vec![StockLine {
                    item_id: full_mat.item_id,
                    location_id: Some(ctx.recv_loc_id),
                    quantity: Decimal::from(10),
                    ..StockLine::default()
                }],
                ..PostingRequest::default()
            },
        )
        .await?;
    let lc_full_key = "landed_cost_posting:107:receipt_line:41";
    publish_event(
        ctx.boundary,
        ctx.db,
        ctx.events,
        manager,
        "supply_chain/receiving.landed_cost_posted",
        "order:4",
        lc_full_key,
        &landed_cost_payload(
            107,
            8,
            8,
            "allocation",
            None,
            None,
            ctx.today_str,
            "MYR",
            4,
            4,
            4,
            4,
            41,
            "10",
            "30.00",
            "3.0000",
            ctx.today_ts,
        ),
    )
    .await?;
    let lc_full = wait_landed_cost_settled(ctx.db, ctx.inventory, manager, lc_full_key).await?;
    let val_full = ctx
        .inventory
        .get_material_valuation(ctx.db, manager, 1, full_mat.item_id, None)
        .await?;
    check(
        "full-consumption -> landed cost keeps WACD at 10.00 and total_value at 0",
        lc_full.status == LandedCostEventStatus::Posted
            && Decimal::from_str(lc_full.on_hand_amount.as_deref().unwrap_or("1"))?
                == Decimal::ZERO
            && Decimal::from_str(lc_full.issued_amount.as_deref().unwrap_or("0"))?
                == Decimal::from(30)
            && Decimal::from_str(&val_full.summary.on_hand_quantity)? == Decimal::ZERO
            && Decimal::from_str(&val_full.summary.total_value)? == Decimal::ZERO
            && Decimal::from_str(&val_full.summary.unit_cost)? == Decimal::from(10),
    )?;

    let full_closing_matches = {
        let client = ctx.db.get().await?;
        let calc: Value = client
            .query_one(
                "SELECT factory_inventory_calculate_period_wacd(1, 1, date_trunc('month', now() AT TIME ZONE 'UTC')::date, (date_trunc('month', now() AT TIME ZONE 'UTC') + interval '1 month - 1 day')::date, 'UTC', '{\"MYR\": 2}')",
                &[],
            )
            .await?
            .get(0);
        let line = calc["lines"]
            .as_array()
            .and_then(|arr| {
                arr.iter()
                    .find(|l| l["item_id"].as_i64() == Some(full_mat.item_id))
            })
            .cloned()
            .unwrap_or(Value::Null);
        let uc_ok = line["closing_unit_cost"]
            .as_str()
            .and_then(|s| Decimal::from_str(s).ok())
            == Some(Decimal::from(10));
        let val_ok = line["closing_value"]
            .as_str()
            .and_then(|s| Decimal::from_str(s).ok())
            == Some(Decimal::ZERO);
        let adj_empty = calc["adjustments"].as_array().is_some_and(|arr| {
            !arr.iter()
                .any(|a| a["item_id"].as_i64() == Some(full_mat.item_id))
        });
        uc_ok && val_ok && adj_empty
    };
    ctx.db.release();
    check(
        "full-consumption -> landed cost closing WACD matches live valuation",
        full_closing_matches,
    )?;

    // 8. Back-dated outflow before already-posted landed cost (partial then full depletion).
    let bd_mat = ctx
        .inventory
        .create_material(
            ctx.db,
            manager,
            1,
            &NewItem {
                sku: "BACKDATE-LC".into(),
                title: "Backdate copper".into(),
                status: Some("active".into()),
                currency_code: Some("MYR".into()),
                ..NewItem::default()
            },
            ctx.kg_unit_id,
            &MaterialTyping::default(),
        )
        .await?;
    let (rcpt_bd_ts_str, rcpt_bd_date, out_bd_ts1, out_bd_ts2): (
        String,
        String,
        SystemTime,
        SystemTime,
    ) = {
        let client = ctx.db.get().await?;
        let row = client
            .query_one(
                "WITH bounds AS (
                   SELECT GREATEST(
                     date_trunc('month', now() AT TIME ZONE 'UTC') AT TIME ZONE 'UTC',
                     now() - interval '2 hours'
                   ) AS t_rcpt,
                   now() AS t_now
                 )
                 SELECT
                   to_char(t_rcpt AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.US\"Z\"') AS rcpt_str,
                   (t_rcpt AT TIME ZONE 'UTC')::date::text AS rcpt_date,
                   t_rcpt + ((t_now - t_rcpt) * 0.25) AS t_out1,
                   t_rcpt + ((t_now - t_rcpt) * 0.50) AS t_out2
                 FROM bounds",
                &[],
            )
            .await?;
        (
            row.get("rcpt_str"),
            row.get("rcpt_date"),
            row.get("t_out1"),
            row.get("t_out2"),
        )
    };
    ctx.db.release();

    let rcpt_bd_key = "posting:50:line:1";
    publish_event(
        ctx.boundary,
        ctx.db,
        ctx.events,
        manager,
        "supply_chain/receiving.goods_received",
        "goods_receipt:5",
        rcpt_bd_key,
        &receipt_event_payload(
            5,
            5,
            5,
            5,
            51,
            "BACKDATE-LC",
            "10",
            "10",
            None,
            &rcpt_bd_ts_str,
            &rcpt_bd_date,
        ),
    )
    .await?;
    wait_receipt_posted(ctx.db, ctx.inventory, manager, rcpt_bd_key).await?;
    let lc_bd_key = "landed_cost_posting:108:receipt_line:51";
    publish_event(
        ctx.boundary,
        ctx.db,
        ctx.events,
        manager,
        "supply_chain/receiving.landed_cost_posted",
        "order:5",
        lc_bd_key,
        &landed_cost_payload(
            108,
            9,
            9,
            "allocation",
            None,
            None,
            ctx.today_str,
            "MYR",
            5,
            5,
            5,
            5,
            51,
            "10",
            "30.00",
            "3.0000",
            ctx.today_ts,
        ),
    )
    .await?;
    let lc_bd = wait_landed_cost_settled(ctx.db, ctx.inventory, manager, lc_bd_key).await?;
    check(
        "landed cost before backdated outflow settles at 30 on-hand",
        lc_bd.status == LandedCostEventStatus::Posted
            && Decimal::from_str(lc_bd.on_hand_amount.as_deref().unwrap_or("0"))?
                == Decimal::from(30),
    )?;

    ctx.inventory
        .record_consumption(
            ctx.db,
            manager,
            1,
            &PostingRequest {
                request_id: "backdate-consume-6".into(),
                evidence: "Back-dated partial consumption before landed cost".into(),
                effective_at: Some(out_bd_ts1),
                lines: vec![StockLine {
                    item_id: bd_mat.item_id,
                    location_id: Some(ctx.recv_loc_id),
                    quantity: Decimal::from(6),
                    ..StockLine::default()
                }],
                ..PostingRequest::default()
            },
        )
        .await?;
    let val_bd_partial = ctx
        .inventory
        .get_material_valuation(ctx.db, manager, 1, bd_mat.item_id, None)
        .await?;
    check(
        "backdated partial outflow revalues landed cost to 4 KG @ 13.00 = 52.00",
        Decimal::from_str(&val_bd_partial.summary.on_hand_quantity)? == Decimal::from(4)
            && Decimal::from_str(&val_bd_partial.summary.total_value)? == Decimal::from(52)
            && Decimal::from_str(&val_bd_partial.summary.unit_cost)? == Decimal::from(13),
    )?;

    ctx.inventory
        .record_consumption(
            ctx.db,
            manager,
            1,
            &PostingRequest {
                request_id: "backdate-consume-4".into(),
                evidence: "Back-dated final consumption before landed cost".into(),
                effective_at: Some(out_bd_ts2),
                lines: vec![StockLine {
                    item_id: bd_mat.item_id,
                    location_id: Some(ctx.recv_loc_id),
                    quantity: Decimal::from(4),
                    ..StockLine::default()
                }],
                ..PostingRequest::default()
            },
        )
        .await?;
    let val_bd_zero = ctx
        .inventory
        .get_material_valuation(ctx.db, manager, 1, bd_mat.item_id, None)
        .await?;
    check(
        "backdated full outflow clears landed cost to 0 value and 10.00 unit cost",
        Decimal::from_str(&val_bd_zero.summary.on_hand_quantity)? == Decimal::ZERO
            && Decimal::from_str(&val_bd_zero.summary.total_value)? == Decimal::ZERO
            && Decimal::from_str(&val_bd_zero.summary.unit_cost)? == Decimal::from(10),
    )?;

    let post_bd_rcpt = ctx
        .inventory
        .record_receipt(
            ctx.db,
            manager,
            1,
            &PostingRequest {
                request_id: "after-backdate-rcpt".into(),
                evidence: "Receipt after backdated outflow".into(),
                lines: vec![StockLine {
                    item_id: bd_mat.item_id,
                    location_id: Some(ctx.recv_loc_id),
                    quantity: Decimal::from(10),
                    unit_cost: Some(Decimal::from(10)),
                    ..StockLine::default()
                }],
                ..PostingRequest::default()
            },
        )
        .await?;
    let val_bd_after = ctx
        .inventory
        .get_material_valuation(ctx.db, manager, 1, bd_mat.item_id, None)
        .await?;
    let (bd_cogs_ok, bd_closing_ok) = {
        let client = ctx.db.get().await?;
        let cogs_sum: String = client
            .query_one(
                "SELECT COALESCE(sum(extended_cost), 0)::numeric(48,12)::text FROM factory_inventory_cost_entries WHERE company_id=1 AND landed_cost_event_id=$1 AND counterpart_role='cost_of_goods_sold'",
                &[&lc_bd.id],
            )
            .await?
            .get(0);
        let calc: Value = client
            .query_one(
                "SELECT factory_inventory_calculate_period_wacd(1, 1, date_trunc('month', now() AT TIME ZONE 'UTC')::date, (date_trunc('month', now() AT TIME ZONE 'UTC') + interval '1 month - 1 day')::date, 'UTC', '{\"MYR\": 2}')",
                &[],
            )
            .await?
            .get(0);
        let line = calc["lines"]
            .as_array()
            .and_then(|arr| {
                arr.iter()
                    .find(|l| l["item_id"].as_i64() == Some(bd_mat.item_id))
            })
            .cloned()
            .unwrap_or(Value::Null);
        let closing_val_ok = line["closing_value"]
            .as_str()
            .and_then(|s| Decimal::from_str(s).ok())
            == Some(Decimal::from(100));
        let closing_uc_ok = line["closing_unit_cost"]
            .as_str()
            .and_then(|s| Decimal::from_str(s).ok())
            == Some(Decimal::from(10));
        let adj_empty = calc["adjustments"].as_array().is_some_and(|arr| {
            !arr.iter()
                .any(|a| a["item_id"].as_i64() == Some(bd_mat.item_id))
        });
        (
            Decimal::from_str(&cogs_sum)? == Decimal::from(-30),
            closing_val_ok && closing_uc_ok && adj_empty,
        )
    };
    ctx.db.release();
    check(
        "subsequent receipt after backdated outflow has no orphaned landed cost and closing matches",
        Decimal::from_str(&val_bd_after.summary.total_value)? == Decimal::from(100)
            && Decimal::from_str(&val_bd_after.summary.unit_cost)? == Decimal::from(10)
            && bd_cogs_ok
            && bd_closing_ok,
    )?;

    // 9. Finding 1 regression: record_cost_basis and ledger::read exclude landed_cost rows.
    let rcpt_entry_id = post_bd_rcpt
        .entries
        .iter()
        .find(|e| e.role == "stock")
        .expect("stock entry")
        .id;
    let lc_bd2_key = "landed_cost_posting:109:receipt_line:51";
    publish_event(
        ctx.boundary,
        ctx.db,
        ctx.events,
        manager,
        "supply_chain/receiving.landed_cost_posted",
        "order:5",
        lc_bd2_key,
        &landed_cost_payload(
            109,
            10,
            10,
            "allocation",
            None,
            None,
            ctx.today_str,
            "MYR",
            5,
            5,
            5,
            5,
            51,
            "10",
            "20.00",
            "2.0000",
            ctx.today_ts,
        ),
    )
    .await?;
    let lc_bd2 = wait_landed_cost_settled(ctx.db, ctx.inventory, manager, lc_bd2_key).await?;
    check(
        "second landed cost on receipt 51 posted",
        lc_bd2.status == LandedCostEventStatus::Posted,
    )?;
    let rcpt5_tx_id = lc_bd2.transaction_id.expect("rcpt5 tx");
    let rcpt5_entry_id = ctx
        .inventory
        .get_transaction(ctx.db, manager, 1, rcpt5_tx_id)
        .await?
        .entries
        .into_iter()
        .find(|e| e.role == "stock")
        .expect("rcpt5 stock entry")
        .id;
    let basis_adj = ctx
        .inventory
        .record_cost_basis(
            ctx.db,
            manager,
            1,
            &CostBasisRequest {
                request_id: "rcpt5-goods-basis-after-lc".into(),
                transaction_entry_id: rcpt5_entry_id,
                unit_cost: Some(Decimal::from(12)),
                extended_cost: None,
                evidence: "Supplier invoice settled goods cost after landed cost".into(),
                reason: None,
            },
        )
        .await?;
    let rcpt5_read = ctx
        .inventory
        .get_transaction(ctx.db, manager, 1, rcpt5_tx_id)
        .await?;
    let rcpt5_ext = rcpt5_read
        .entries
        .iter()
        .find(|e| e.id == rcpt5_entry_id)
        .and_then(|e| e.extended_cost.as_deref())
        .unwrap_or("0");
    check(
        "record_cost_basis and get_transaction exclude landed_cost rows (delta +20, goods 120)",
        rcpt_entry_id > 0
            && Decimal::from_str(&basis_adj.extended_cost)? == Decimal::from(20)
            && Decimal::from_str(rcpt5_ext)? == Decimal::from(120),
    )?;

    // 10. Finding 4 regression: landed cost on un-recalculated closed period blocks even with no later tx.
    let steel_closed_rcpt = ctx
        .inventory
        .list_purchase_receipts(ctx.db, manager, 1, None, Some(50))
        .await?
        .into_iter()
        .find(|r| r.event_key == "posting:10:line:1")
        .expect("steel closed receipt");
    let steel_closed_tx = steel_closed_rcpt.transaction_id.expect("tx");
    let steel_closed_entry = ctx
        .inventory
        .get_transaction(ctx.db, manager, 1, steel_closed_tx)
        .await?
        .entries
        .into_iter()
        .find(|e| e.role == "stock")
        .expect("steel stock entry")
        .id;
    ctx.inventory
        .record_cost_basis(
            ctx.db,
            manager,
            1,
            &CostBasisRequest {
                request_id: "steel-closed-basis-revision".into(),
                transaction_entry_id: steel_closed_entry,
                unit_cost: Some(Decimal::from(11)),
                extended_cost: None,
                evidence: "Prior month goods invoice adjustment".into(),
                reason: Some("Late supplier invoice".into()),
            },
        )
        .await?;
    let lc_guard_key = "landed_cost_posting:110:receipt_line:11";
    publish_event(
        ctx.boundary,
        ctx.db,
        ctx.events,
        manager,
        "supply_chain/receiving.landed_cost_posted",
        "order:1",
        lc_guard_key,
        &landed_cost_payload(
            110,
            11,
            11,
            "allocation",
            None,
            None,
            ctx.today_str,
            "MYR",
            1,
            1,
            1,
            1,
            11,
            "10",
            "10.00",
            "1.0000",
            ctx.today_ts,
        ),
    )
    .await?;
    let lc_guard = wait_landed_cost_settled(ctx.db, ctx.inventory, manager, lc_guard_key).await?;
    check(
        "landed cost with no later tx refuses un-recalculated closed period",
        lc_guard.status == LandedCostEventStatus::Exception
            && lc_guard.exception_code.as_deref() == Some("recalculation_required")
            && ctx.steel_item_id > 0,
    )?;

    let (prev_y, prev_m) = ctx.prev_ym.split_once('-').expect("YYYY-MM");
    let (prev_year, prev_month): (i32, i32) = (prev_y.parse()?, prev_m.parse()?);
    let recalc_preview = ctx
        .inventory
        .preview_period_closing(ctx.db, manager, 1, prev_year, prev_month)
        .await?;
    ctx.inventory
        .close_period(
            ctx.db,
            manager,
            1,
            &ClosePeriodRequest {
                request_id: "recalc-prev-month-for-lc".into(),
                period_year: prev_year,
                period_month: prev_month,
                preview_digest: recalc_preview.preview_digest,
                note: Some("Recalculate prior month before landed cost retry".into()),
            },
        )
        .await?;
    run_plan(
        ctx.plans,
        ctx.db,
        ctx.actor,
        "factory.inventory.landed_cost.retry",
        json!({
            "company_id": 1,
            "landed_cost_event_id": lc_guard.id,
        }),
    )
    .await?;
    let lc_guard_posted = ctx
        .inventory
        .get_landed_cost(ctx.db, manager, 1, lc_guard.id)
        .await?;
    check(
        "landed cost retries cleanly once closed period is recalculated",
        lc_guard_posted.status == LandedCostEventStatus::Posted,
    )?;

    Ok(())
}
