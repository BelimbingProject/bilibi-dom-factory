//! Proves `factory/production_execution.sales_orders` accepts versions 1 and 2
//! of `commerce/sales.order_confirmed`, `commerce/sales.order_status_changed`,
//! `commerce/sales.delivery_delivered`, and `commerce/sales.return_received`,
//! including tax-inclusive version 2 payloads, pre-upgrade version 1 gap
//! replay (`Events::replay`), version 2 structured lot deliveries, and refusal
//! of unsupported future versions.
use crate::{
    dec, delivery_payload, plan_commit, publish_event, verify, wait_delivery_settled,
    wait_event_ack, wip_events_for_order, Actor, Error,
};
use bilibi_agent_api::plans::Plans;
use bilibi_database::Db;
use bilibi_events::{Events, ReplayFrom};
use bilibi_factory_inventory::Decimal;
use bilibi_factory_production_execution::{
    sales_orders::SUBSCRIBER as SALES_ORDER_SUBSCRIBER, ProductionExecution,
};
use serde_json::{json, Value};
use std::time::Duration;

pub(crate) async fn verify_active(
    app: &'static bilibi_web::App,
    db: &mut Db,
    admin: &Actor,
) -> Result<(), Error> {
    let events = app.services.get::<Events>(bilibi_events::SERVICE)?;
    let states = {
        let client = db.get_mut().await?;
        events.subscriber_states(&mut *client, &admin.scope).await?
    };
    db.release();
    let state = states
        .iter()
        .find(|s| s.subscriber == SALES_ORDER_SUBSCRIBER)
        .ok_or("sales_orders subscriber missing from subscriber_states")?;
    if !state.switched_off.is_empty() {
        return Err(format!(
            "{SALES_ORDER_SUBSCRIBER} is switched off: {:?}",
            state.switched_off
        )
        .into());
    }
    verify(
        "Commerce v2 publisher keeps factory/production_execution.sales_orders active (not switched off)",
        state.mounted && state.switched_off.is_empty(),
    )?;
    Ok(())
}

async fn event_version_for_key(db: &mut Db, key: &str) -> Result<i32, Error> {
    let version = {
        let client = db.get().await?;
        client
            .query_one(
                "SELECT version FROM base_events WHERE tenant_id = 1 AND event_key = $1",
                &[&key],
            )
            .await?
            .get::<_, i32>(0)
    };
    db.release();
    Ok(version)
}

async fn insert_missed_event(
    db: &mut Db,
    name: &str,
    version: i32,
    subject: &str,
    key: &str,
    payload: Value,
) -> Result<i64, Error> {
    let id = {
        let client = db.get().await?;
        client
            .query_one(
                "INSERT INTO base_events
                 (tenant_id, publisher, name, version, subject, event_key, payload, trace_id)
                 VALUES (1, 'commerce/sales', $1, $2, $3, $4, $5, 'walkthrough-sales-versions')
                 RETURNING id",
                &[&name, &version, &subject, &key, &payload],
            )
            .await?
            .get::<_, i64>(0)
    };
    db.release();
    Ok(id)
}

pub(crate) async fn run(
    app: &'static bilibi_web::App,
    db: &mut Db,
    admin: &Actor,
    manager: &Actor,
    bar_item_id: i64,
    rack_location_id: i64,
) -> Result<(), Error> {
    println!(
        "== 12. Commerce sales event versions 1 and 2 (live v2 tax-inclusive + pre-upgrade v1/v2 gap replay)"
    );
    let events = app.services.get::<Events>(bilibi_events::SERVICE)?;
    let pe = app
        .services
        .get::<ProductionExecution>(bilibi_factory_production_execution::SERVICE)?;
    let boundary = app
        .services
        .get::<bilibi_database::MutationBoundary>("base/database.mutations")?;
    let plans = app.services.get::<Plans>("base/agent_api.plans")?;

    // Part A: Live version 2 tax-inclusive order_confirmed, v1 delivery_delivered,
    // version 2 return_received, and version 2 order_status_changed (cancelled).
    publish_event(
        &boundary,
        db,
        &events,
        &manager.scope,
        "commerce/sales.order_confirmed",
        "order:21",
        "order:21:revision:2:confirmed:line:1",
        json!({
            "company_id": 1,
            "order_id": 21,
            "order_number": "21",
            "revision": 2,
            "order_status": "confirmed",
            "customer_kind": "company",
            "customer_id": 1,
            "customer_code": "CUST-21",
            "currency_code": "MYR",
            "shipping": { "eta": "2027-01-20" },
            "subtotal": "1000.00",
            "tax_total": "60.00",
            "total": "1060.00",
            "part_index": 1,
            "part_count": 1,
            "lines": [{
                "line_number": 1,
                "product_id": null,
                "product_code": null,
                "description": "Custom flange adapter (tax-inclusive v2)",
                "unit": "pcs",
                "quantity": "10",
                "unit_price": "106.00",
                "price_includes_tax": true,
                "tax_code": "SST6",
                "tax_rate": "6",
                "subtotal": "1000.00",
                "tax_total": "60.00",
                "total": "1060.00"
            }]
        }),
    )
    .await?;
    wait_event_ack(db, "order:21:revision:2:confirmed:line:1").await?;
    verify(
        "Live order_confirmed recorded and delivered at version 2",
        event_version_for_key(db, "order:21:revision:2:confirmed:line:1").await? == 2,
    )?;

    let mo_21 = plan_commit(
        db,
        &plans,
        manager,
        "factory.production_execution.order.create",
        json!({
            "company_id": 1,
            "code": "MO-21-1",
            "sales_order_id": 21,
            "sales_order_line_number": 1
        }),
    )
    .await?;
    let mo_21_id = mo_21["order"]["id"].as_i64().ok_or("missing MO-21-1 id")?;
    pe.release_order(db, &manager.scope, 1, mo_21_id, None)
        .await?;
    pe.start_order(db, &manager.scope, 1, mo_21_id, None)
        .await?;
    let now_21 = jiff::Timestamp::now().to_string();
    plan_commit(
        db,
        &plans,
        manager,
        "factory.production_execution.operation.complete",
        json!({
            "company_id": 1,
            "order_id": mo_21_id,
            "request_id": "mo-21-1-turn",
            "operation_code": "TURN",
            "started_at": now_21,
            "completed_at": now_21,
            "evidence": "Draw 500 mm (MYR 100.00)",
            "inputs": [{
                "item_id": bar_item_id,
                "location_id": rack_location_id,
                "quantity": "500",
                "observation": "measured"
            }],
            "outputs": []
        }),
    )
    .await?;

    publish_event(
        &boundary,
        db,
        &events,
        &manager.scope,
        "commerce/sales.delivery_delivered",
        "delivery:601",
        "delivery:601:revision:2:delivered:line:1",
        delivery_payload(601, "601", 21, "21", "10", "4", "pcs"),
    )
    .await?;
    wait_delivery_settled(db, "delivery:601:revision:2:delivered:line:1").await?;
    verify(
        "Live delivery_delivered recorded and settled at version 1",
        event_version_for_key(db, "delivery:601:revision:2:delivered:line:1").await? == 1,
    )?;

    publish_event(
        &boundary,
        db,
        &events,
        &manager.scope,
        "commerce/sales.return_received",
        "return:701",
        "return:701:revision:2:received:line:1",
        json!({
            "company_id": 1,
            "return_id": 701,
            "return_number": "RMA-701",
            "revision": 2,
            "status": "received",
            "order_id": 21,
            "order_number": "21",
            "order_revision": 2,
            "part_index": 1,
            "part_count": 1,
            "lines": [{
                "line_number": 1,
                "order_line_number": 1,
                "product_id": null,
                "description": "Custom flange adapter (tax-inclusive v2)",
                "unit": "pcs",
                "ordered_quantity": "10",
                "delivered_quantity": "4",
                "quantity": "1",
                "unit_price": "106.00",
                "price_includes_tax": true,
                "tax_code": "SST6",
                "tax_rate": "6",
                "subtotal": "100.00",
                "tax_total": "6.00",
                "total": "106.00"
            }]
        }),
    )
    .await?;
    wait_delivery_settled(db, "return:701:revision:2:received:line:1").await?;
    verify(
        "Live return_received recorded and settled at version 2",
        event_version_for_key(db, "return:701:revision:2:received:line:1").await? == 2,
    )?;

    // Republish each final line with a new key. Only the first publication
    // should reach the WIP worker, so wait for acknowledgement on the copies.
    for (name, subject, action) in [
        (
            "commerce/sales.delivery_delivered",
            "delivery:601",
            "delivered",
        ),
        ("commerce/sales.return_received", "return:701", "received"),
    ] {
        let original = format!("{subject}:revision:2:{action}:line:1");
        let mut payload: Value = db
            .get()
            .await?
            .query_one(
                "SELECT payload FROM base_events WHERE tenant_id = 1 AND event_key = $1",
                &[&original],
            )
            .await?
            .get(0);
        db.release();
        payload["revision"] = json!(3);
        let key = format!("{subject}:revision:3:{action}:line:1");
        publish_event(
            &boundary,
            db,
            &events,
            &manager.scope,
            name,
            subject,
            &key,
            payload,
        )
        .await?;
        wait_event_ack(db, &key).await?;
    }

    publish_event(
        &boundary,
        db,
        &events,
        &manager.scope,
        "commerce/sales.order_status_changed",
        "order:21",
        "order:21:revision:3:status:line:1",
        json!({
            "company_id": 1,
            "order_id": 21,
            "order_number": "21",
            "revision": 3,
            "order_status": "cancelled",
            "part_index": 1,
            "part_count": 1,
            "lines": [{
                "line_number": 1,
                "unit": "pcs",
                "quantity": "10",
                "unit_price": "106.00",
                "price_includes_tax": true
            }]
        }),
    )
    .await?;
    wait_event_ack(db, "order:21:revision:3:status:line:1").await?;
    verify(
        "Live order_status_changed recorded and delivered at version 2",
        event_version_for_key(db, "order:21:revision:3:status:line:1").await? == 2,
    )?;

    let staged_21 = pe
        .list_staged_sales_order_lines(db, &manager.scope, 1, Some(21), None, true, Some(10))
        .await?;
    verify(
        "Republished delivery and return leave cancelled order #21 at 3 delivered",
        staged_21.len() == 1
            && staged_21[0].sales_order_status == "cancelled"
            && staged_21[0].delivered_quantity == "3",
    )?;
    pe.end_order(db, &manager.scope, 1, mo_21_id, None).await?;
    let mo_21_amounts: Vec<_> = wip_events_for_order(db, mo_21_id)
        .await?
        .into_iter()
        .map(|e| dec(e["amount"].as_str().unwrap_or("0")))
        .collect();
    verify(
        "Version 2 flow relieves -40.00, reverses +10.00 on return, and relieves -70.00 on end_order",
        mo_21_amounts == vec![dec("-40.00"), dec("10.00"), dec("-70.00")],
    )?;

    // Part B: Historical version 1 events (without price_includes_tax) and
    // version 2 delivery_delivered (with structured lots) recovered via Events::replay.
    let v1_confirm_id = insert_missed_event(
        db,
        "commerce/sales.order_confirmed",
        1,
        "order:22",
        "order:22:revision:1:confirmed:line:1",
        json!({
            "company_id": 1,
            "order_id": 22,
            "order_number": "22",
            "revision": 1,
            "customer_kind": "company",
            "customer_id": 1,
            "customer_code": "CUST-22-V1",
            "currency_code": "MYR",
            "shipping": { "eta": "2027-01-25" },
            "part_index": 1,
            "part_count": 1,
            "lines": [{
                "line_number": 1,
                "product_id": null,
                "product_code": null,
                "description": "Pre-upgrade version 1 custom shaft",
                "unit": "pcs",
                "quantity": "10",
                "unit_price": "95.00"
            }]
        }),
    )
    .await?;

    let (gap_detected, review_ok) = {
        let client = db.get_mut().await?;
        let states = events.subscriber_states(&mut *client, &admin.scope).await?;
        let sub = states
            .iter()
            .find(|s| s.subscriber == SALES_ORDER_SUBSCRIBER)
            .ok_or("missing sales_orders state")?;
        let review = events
            .replay_review(
                &**client,
                &admin.scope,
                SALES_ORDER_SUBSCRIBER,
                ReplayFrom::Event(v1_confirm_id),
                100,
            )
            .await?;
        (
            sub.missed == 1 && sub.gap_from() == Some(v1_confirm_id),
            review.created == 1 && review.pending == 1,
        )
    };
    db.release();
    verify(
        "Events::subscriber_states and replay_review detect missed version 1 order_confirmed gap",
        gap_detected && review_ok,
    )?;

    let replayed_confirm = events
        .replay(
            db,
            &admin.scope,
            SALES_ORDER_SUBSCRIBER,
            ReplayFrom::Event(v1_confirm_id),
            100,
        )
        .await?;
    verify(
        "Events::replay enqueues missed version 1 order_confirmed",
        replayed_confirm.created == 1 && replayed_confirm.pending == 1,
    )?;
    wait_event_ack(db, "order:22:revision:1:confirmed:line:1").await?;

    let mo_22 = plan_commit(
        db,
        &plans,
        manager,
        "factory.production_execution.order.create",
        json!({
            "company_id": 1,
            "code": "MO-22-1",
            "sales_order_id": 22,
            "sales_order_line_number": 1
        }),
    )
    .await?;
    let mo_22_id = mo_22["order"]["id"].as_i64().ok_or("missing MO-22-1 id")?;
    pe.release_order(db, &manager.scope, 1, mo_22_id, None)
        .await?;
    pe.start_order(db, &manager.scope, 1, mo_22_id, None)
        .await?;
    let now_22 = jiff::Timestamp::now().to_string();
    plan_commit(
        db,
        &plans,
        manager,
        "factory.production_execution.operation.complete",
        json!({
            "company_id": 1,
            "order_id": mo_22_id,
            "request_id": "mo-22-1-turn",
            "operation_code": "TURN",
            "started_at": now_22,
            "completed_at": now_22,
            "evidence": "Draw 400 mm (MYR 80.00)",
            "inputs": [{
                "item_id": bar_item_id,
                "location_id": rack_location_id,
                "quantity": "400",
                "observation": "measured"
            }],
            "outputs": []
        }),
    )
    .await?;

    // Replay version 2 delivery_delivered (5/10 pcs -> -40.00)
    let v2_delivery_id = insert_missed_event(
        db,
        "commerce/sales.delivery_delivered",
        2,
        "delivery:602",
        "delivery:602:revision:2:delivered:line:1",
        json!({
            "company_id": 1,
            "delivery_id": 602,
            "delivery_number": "602",
            "revision": 2,
            "status": "delivered",
            "order_id": 22,
            "order_number": "22",
            "order_revision": 1,
            "part_index": 1,
            "part_count": 1,
            "lines": [{
                "line_number": 1,
                "order_line_number": 1,
                "product_id": null,
                "description": "Pre-upgrade version 1 custom shaft",
                "ordered_quantity": "10",
                "quantity": "5",
                "unit": "pcs",
                "lot_code": "LOT-V2-01",
                "lots": [{"lot_code": "LOT-V2-01", "quantity": "5"}]
            }]
        }),
    )
    .await?;
    events
        .replay(
            db,
            &admin.scope,
            SALES_ORDER_SUBSCRIBER,
            ReplayFrom::Event(v2_delivery_id),
            100,
        )
        .await?;
    wait_delivery_settled(db, "delivery:602:revision:2:delivered:line:1").await?;

    // Replay version 1 return_received (2/10 pcs -> +16.00)
    let v1_return_id = insert_missed_event(
        db,
        "commerce/sales.return_received",
        1,
        "return:702",
        "return:702:revision:2:received:line:1",
        json!({
            "company_id": 1,
            "return_id": 702,
            "return_number": "RMA-702",
            "revision": 2,
            "status": "received",
            "order_id": 22,
            "order_number": "22",
            "order_revision": 1,
            "part_index": 1,
            "part_count": 1,
            "lines": [{
                "line_number": 1,
                "order_line_number": 1,
                "product_id": null,
                "ordered_quantity": "10",
                "quantity": "2",
                "unit": "pcs"
            }]
        }),
    )
    .await?;
    events
        .replay(
            db,
            &admin.scope,
            SALES_ORDER_SUBSCRIBER,
            ReplayFrom::Event(v1_return_id),
            100,
        )
        .await?;
    wait_delivery_settled(db, "return:702:revision:2:received:line:1").await?;

    // Replay version 1 order_status_changed (cancelled)
    let v1_cancel_id = insert_missed_event(
        db,
        "commerce/sales.order_status_changed",
        1,
        "order:22",
        "order:22:revision:2:status:line:1",
        json!({
            "company_id": 1,
            "order_id": 22,
            "order_number": "22",
            "order_status": "cancelled"
        }),
    )
    .await?;
    events
        .replay(
            db,
            &admin.scope,
            SALES_ORDER_SUBSCRIBER,
            ReplayFrom::Event(v1_cancel_id),
            100,
        )
        .await?;
    wait_event_ack(db, "order:22:revision:2:status:line:1").await?;

    let staged_22 = pe
        .list_staged_sales_order_lines(db, &manager.scope, 1, Some(22), None, true, Some(10))
        .await?;
    verify(
        "Replayed v1 order_confirmed + v2 delivery_delivered + v1 return_received + v1 order_status_changed converge cleanly",
        staged_22.len() == 1
            && staged_22[0].sales_order_status == "cancelled"
            && staged_22[0].delivered_quantity == "3",
    )?;
    pe.end_order(db, &manager.scope, 1, mo_22_id, None).await?;
    let mo_22_amounts: Vec<_> = wip_events_for_order(db, mo_22_id)
        .await?
        .into_iter()
        .map(|e| dec(e["amount"].as_str().unwrap_or("0")))
        .collect();
    verify(
        "Replayed v1/v2 mix relieves -40.00, reverses +16.00, and relieves remaining -56.00 on end_order",
        mo_22_amounts == vec![dec("-40.00"), dec("16.00"), dec("-56.00")]
            && mo_22_amounts.iter().copied().sum::<Decimal>() == dec("-80.00"),
    )?;

    let late_confirm_id = insert_missed_event(
        db,
        "commerce/sales.order_confirmed",
        2,
        "order:23",
        "order:23:revision:1:confirmed:line:1",
        json!({
            "company_id": 1,
            "order_id": 23,
            "order_number": "23",
            "revision": 1,
            "customer_kind": "company",
            "customer_id": 1,
            "customer_code": "CUST-23",
            "currency_code": "MYR",
            "part_index": 1,
            "part_count": 1,
            "lines": [{"line_number": 1, "unit": "pcs", "quantity": "10"}]
        }),
    )
    .await?;
    publish_event(
        &boundary,
        db,
        &events,
        &manager.scope,
        "commerce/sales.order_status_changed",
        "order:23",
        "order:23:revision:2:status:line:1",
        json!({
            "company_id": 1,
            "order_id": 23,
            "order_number": "23",
            "revision": 2,
            "order_status": "cancelled"
        }),
    )
    .await?;
    wait_event_ack(db, "order:23:revision:2:status:line:1").await?;
    events
        .replay(
            db,
            &admin.scope,
            SALES_ORDER_SUBSCRIBER,
            ReplayFrom::Event(late_confirm_id),
            100,
        )
        .await?;
    wait_event_ack(db, "order:23:revision:1:confirmed:line:1").await?;
    let all_23 = pe
        .list_staged_sales_order_lines(db, &manager.scope, 1, Some(23), None, true, Some(10))
        .await?;
    let open_23 = pe
        .list_staged_sales_order_lines(db, &manager.scope, 1, Some(23), None, false, Some(10))
        .await?;
    verify(
        "Cancellation received before its replayed order_confirmed keeps order #23 cancelled",
        all_23.len() == 1
            && all_23[0].sales_order_status == "cancelled"
            && all_23[0].customer_code.as_deref() == Some("CUST-23")
            && open_23.is_empty(),
    )?;

    // Part C: Unsupported version 3 is refused with unsupported_event_version
    let v3_id = insert_missed_event(
        db,
        "commerce/sales.order_confirmed",
        3,
        "order:999",
        "order:999:revision:1:confirmed:line:1",
        json!({
            "company_id": 1,
            "order_id": 999,
            "order_number": "999",
            "revision": 1,
            "part_count": 1,
            "lines": [{"line_number": 1, "unit": "pcs", "quantity": "1"}]
        }),
    )
    .await?;
    events
        .replay(
            db,
            &admin.scope,
            SALES_ORDER_SUBSCRIBER,
            ReplayFrom::Event(v3_id),
            10,
        )
        .await?;
    let mut saw_v3_refusal = false;
    for _ in 0..80 {
        let last_err = {
            let client = db.get().await?;
            client
                .query_opt(
                    "SELECT last_error FROM base_events_deliveries WHERE event_id = $1 AND subscriber = $2",
                    &[&v3_id, &SALES_ORDER_SUBSCRIBER],
                )
                .await?
                .and_then(|r| r.get::<_, Option<String>>(0))
        };
        db.release();
        if last_err.as_deref() == Some("unsupported_event_version") {
            saw_v3_refusal = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    {
        let client = db.get().await?;
        client
            .execute(
                "DELETE FROM base_events_deliveries WHERE event_id = $1",
                &[&v3_id],
            )
            .await?;
        client
            .execute("DELETE FROM base_events WHERE id = $1", &[&v3_id])
            .await?;
    }
    db.release();
    verify(
        "Unsupported version 3 event is refused with unsupported_event_version",
        saw_v3_refusal,
    )?;

    let clean_after = {
        let client = db.get_mut().await?;
        let states = events.subscriber_states(&mut *client, &admin.scope).await?;
        states
            .into_iter()
            .find(|s| s.subscriber == SALES_ORDER_SUBSCRIBER)
            .is_some_and(|s| s.missed == 0 && s.pending == 0 && s.failing == 0)
    };
    db.release();
    verify(
        "sales_orders subscriber has zero missed, pending, or failing deliveries after replay",
        clean_after,
    )?;

    Ok(())
}
