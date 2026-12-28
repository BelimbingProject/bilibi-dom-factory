//! Bought-in stock uses the same delivery worker as manufactured goods.
use super::*;

pub(super) async fn run(
    db: &mut bilibi_database::Db,
    app: &bilibi_web::App,
    manager: &Scope,
    unit: i64,
    location: i64,
) -> Result<(), Error> {
    let inventory = app
        .services
        .get::<Inventory>(bilibi_factory_inventory::SERVICE)?;
    let events = app
        .services
        .get::<bilibi_events::Events>(bilibi_events::SERVICE)?;
    let boundary = app
        .services
        .get::<bilibi_database::MutationBoundary>("base/database.mutations")?;
    let item = inventory
        .create_material(
            db,
            manager,
            1,
            &NewItem {
                sku: "SHOP-1".into(),
                title: "Bought for resale".into(),
                status: Some("active".into()),
                currency_code: Some("MYR".into()),
                ..NewItem::default()
            },
            unit,
            &MaterialTyping {
                lot_tracked: true,
                ..MaterialTyping::default()
            },
        )
        .await?
        .item_id;
    let (goods, service, unrelated) = {
        let client = db.get().await?;
        let tenant = manager.tenant();
        (
            core_products::goods(&**client, tenant, "shop-1", "Bought for resale").await?,
            core_products::insert(&**client, tenant, "SHOP-1", "Service", "service").await?,
            core_products::goods(&**client, tenant, "OTHER", "Other goods").await?,
        )
    };
    db.release();
    for (code, quantity) in [("FIRST", 4), ("SECOND", 3)] {
        inventory
            .record_receipt(
                db,
                manager,
                1,
                &PostingRequest {
                    request_id: format!("purchase-{code}"),
                    evidence: "Supplier receipt".into(),
                    lines: vec![StockLine {
                        identity: Some(NewIdentity {
                            kind: IdentityKind::Lot,
                            code: code.into(),
                            dimensions: Default::default(),
                        }),
                        ..line(item, location, quantity, 5)
                    }],
                    ..PostingRequest::default()
                },
            )
            .await?;
    }

    for (id, company, product, code, label) in [
        (101, 1, service, "SHOP-1", "a service sharing the SKU"),
        (
            102,
            1,
            unrelated,
            "shop-1",
            "a mismatched product id and code",
        ),
        (103, 1, unrelated, "OTHER", "a product with no stock item"),
        (105, 2, goods, "shop-1", "the same goods in another company"),
        (106, 1, goods, "", "a blank product code"),
    ] {
        let mut payload = delivered(id, "DO", 1, Some(product), "1", "each");
        payload["company_id"] = json!(company);
        payload["lines"][0]["product_code"] = json!(code);
        let key = format!("delivery:{id}:revision:1:delivered:line:1");
        publish(
            &boundary,
            db,
            &events,
            manager,
            &format!("delivery:{id}"),
            &key,
            &payload,
        )
        .await?;
        wait_ack(db, &key).await?;
        check(label, deduction_error(db, &key).await?.is_none())?;
    }

    let mut payload = delivered(104, "DO-104", 1, Some(goods), "3", "each");
    payload["lines"][0]["product_code"] = json!("shop-1");
    payload["lines"][0]["lot_code"] = json!("SECOND");
    let key = "delivery:104:revision:1:delivered:line:1";
    publish(
        &boundary,
        db,
        &events,
        manager,
        "delivery:104",
        key,
        &payload,
    )
    .await?;
    let tx = wait_posted(db, key).await?;
    {
        let client = db.get().await?;
        let cost = client.query_one(
            "SELECT e.payload FROM factory_inventory_cost_entries c
             JOIN base_events e ON e.event_key = 'cost_entry:' || c.id::text AND e.tenant_id=c.tenant_id
             WHERE c.transaction_id=$1 AND c.company_id=1 AND c.tenant_id=$2",
            &[&tx, &manager.tenant()],
        ).await?.get::<_, Value>(0);
        check(
            "bought-in goods deduct the chosen lot at receipt cost",
            cost["item_id"] == item
                && cost["lot_code"] == "SECOND"
                && cost["movement_kind"] == "delivery_issue"
                && cost["counterpart_role"] == "cost_of_goods_sold"
                && Decimal::from_str(cost["amount"].as_str().unwrap_or(""))? == Decimal::from(-15),
        )?;
    }
    db.release();
    payload["revision"] = json!(2);
    let duplicate = "delivery:104:revision:2:delivered:line:1";
    publish(
        &boundary,
        db,
        &events,
        manager,
        "delivery:104",
        duplicate,
        &payload,
    )
    .await?;
    wait_ack(db, duplicate).await?;
    let stock = inventory
        .get_stock_position(db, manager, 1, item, location)
        .await?;
    check(
        "repeat delivery left four bought-in goods in stock",
        deduction_error(db, duplicate).await?.is_none()
            && inventory
                .same_quantity(db, manager, 1, &stock.quantity, "4")
                .await?,
    )?;

    // An ordinary sale without a lot selection clears the remaining four.
    let mut last = delivered(107, "DO-107", 1, Some(goods), "4", "each");
    last["lines"][0]["product_code"] = json!("shop-1");
    let key = "delivery:107:revision:1:delivered:line:1";
    publish(&boundary, db, &events, manager, "delivery:107", key, &last).await?;
    wait_posted(db, key).await?;
    let stock = inventory
        .get_stock_position(db, manager, 1, item, location)
        .await?;
    check(
        "selling the last four without a lot selection leaves zero",
        inventory
            .same_quantity(db, manager, 1, &stock.quantity, "0")
            .await?,
    )?;

    let key = "delivery:108:revision:1:delivered:line:1";
    let mut sale = delivered(108, "DO-108", 1, Some(goods), "2", "each");
    sale["lines"][0]["product_code"] = json!("shop-1");
    publish(&boundary, db, &events, manager, "delivery:108", key, &sale).await?;
    wait_error(db, key, "insufficient_stock").await?;
    let mut receipts = Vec::new();
    for n in 1..=3 {
        let receipt = inventory
            .record_receipt(
                db,
                manager,
                1,
                &PostingRequest {
                    request_id: format!("late-purchase-{n}"),
                    evidence: "Supplier receipt".into(),
                    lines: vec![line(item, location, 1, 5)],
                    ..PostingRequest::default()
                },
            )
            .await?;
        receipts.push(receipt.effective_at);
    }
    let issue = wait_posted(db, key).await?;
    let issue = inventory.get_transaction(db, manager, 1, issue).await?;
    let stock = inventory
        .get_stock_position(db, manager, 1, item, location)
        .await?;
    check(
        "a counter sale uses the first sufficient receipt and leaves one in stock",
        issue.effective_at == receipts[1]
            && inventory
                .same_quantity(db, manager, 1, &stock.quantity, "1")
                .await?,
    )
}
