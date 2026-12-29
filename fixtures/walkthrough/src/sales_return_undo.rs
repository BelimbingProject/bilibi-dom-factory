//! A full undo of an order item issued from several lots: every lot takes back
//! what it gave, each correction names the delivery it takes back, and the
//! cost of goods sold for that sale ends at zero. A delivery corrected in the
//! ledger can return only what is still out.
use super::*;

pub(super) struct Shop<'a> {
    pub(super) boundary: &'a bilibi_database::MutationBoundary,
    pub(super) events: &'a bilibi_events::Events,
    pub(super) inventory: &'a Inventory,
    pub(super) admin: &'a Scope,
    pub(super) manager: &'a Scope,
    pub(super) unit_id: i64,
    pub(super) main_loc: i64,
    pub(super) return_loc: i64,
}

impl Shop<'_> {
    /// A lot-tracked item sold under its own SKU: `(item, product)`.
    async fn item(&self, db: &mut bilibi_database::Db, sku: &str) -> Result<(i64, i64), Error> {
        let item = self
            .inventory
            .create_material(
                db,
                self.manager,
                1,
                &NewItem {
                    sku: sku.into(),
                    title: sku.into(),
                    status: Some("active".into()),
                    currency_code: Some("MYR".into()),
                    ..NewItem::default()
                },
                self.unit_id,
                &MaterialTyping {
                    lot_tracked: true,
                    ..MaterialTyping::default()
                },
            )
            .await?
            .item_id;
        let product =
            core_products::goods(&**db.get().await?, self.manager.tenant(), sku, sku).await?;
        db.release();
        Ok((item, product))
    }

    /// Receives `quantity` of a new lot `days_ago`.
    async fn receive(
        &self,
        db: &mut bilibi_database::Db,
        item: i64,
        lot: &str,
        quantity: &str,
        unit_cost: &str,
        days_ago: u64,
    ) -> Result<(), Error> {
        self.inventory
            .record_receipt(
                db,
                self.manager,
                1,
                &PostingRequest {
                    request_id: format!("seed-{lot}"),
                    evidence: format!("Seed {lot}"),
                    effective_at: Some(before(days_ago)),
                    lines: vec![StockLine {
                        item_id: item,
                        location_id: Some(self.main_loc),
                        quantity: quantity.parse()?,
                        unit_cost: Some(unit_cost.parse()?),
                        observation: bilibi_factory_inventory::Observation::Declared,
                        identity: Some(NewIdentity {
                            kind: IdentityKind::Lot,
                            code: lot.into(),
                            dimensions: Default::default(),
                        }),
                        ..StockLine::default()
                    }],
                    ..PostingRequest::default()
                },
            )
            .await?;
        Ok(())
    }

    /// Corrects `quantity` of a lot against an earlier movement and returns
    /// the correction.
    async fn correct(
        &self,
        db: &mut bilibi_database::Db,
        (item, lot, cost): (i64, &str, &str),
        movement: i64,
        quantity: &str,
    ) -> Result<i64, Error> {
        let identity: i64 = db
            .get()
            .await?
            .query_one(
                "SELECT id FROM factory_inventory_identities WHERE code = $1",
                &[&lot],
            )
            .await?
            .get(0);
        db.release();
        Ok(self
            .inventory
            .record_correction(
                db,
                self.manager,
                1,
                &PostingRequest {
                    request_id: format!("correct-{movement}-{lot}-{quantity}"),
                    evidence: "Delivery record was wrong".into(),
                    reason: Some("Delivery record was wrong".into()),
                    corrects_transaction_id: Some(movement),
                    lines: vec![StockLine {
                        item_id: item,
                        location_id: Some(self.main_loc),
                        quantity: quantity.parse()?,
                        unit_cost: Some(cost.parse()?),
                        identity_id: Some(identity),
                        observation: bilibi_factory_inventory::Observation::Declared,
                        ..StockLine::default()
                    }],
                    ..PostingRequest::default()
                },
            )
            .await?
            .id)
    }

    /// What the return's movements booked, as exact text.
    async fn booked(&self, db: &mut bilibi_database::Db, key: &str) -> Result<String, Error> {
        let total: String = db
            .get()
            .await?
            .query_one(
                "SELECT COALESCE(trim_scale(sum(c.extended_cost)), 0)::text
                 FROM factory_inventory_sales_returns sr
                 JOIN factory_inventory_transactions t ON t.company_id = sr.company_id
                  AND t.sales_return_id = sr.id
                 JOIN factory_inventory_cost_entries c ON c.transaction_id = t.id
                 WHERE sr.event_key = $1",
                &[&key],
            )
            .await?
            .get(0);
        db.release();
        Ok(total)
    }

    /// Publishes a delivery of named lots and returns its event key.
    async fn deliver(
        &self,
        db: &mut bilibi_database::Db,
        (delivery, order): (i64, i64),
        (product, sku): (i64, &str),
        (quantity, unit): (&str, &str),
        lots: &[(&str, &str)],
    ) -> Result<String, Error> {
        let key = format!("delivery:{delivery}:revision:1:delivered:line:1");
        let mut payload = delivery_payload(delivery, order, product, quantity);
        payload["lines"][0]["product_code"] = json!(sku);
        payload["lines"][0]["unit"] = json!(unit);
        payload["lines"][0]["lots"] = lots
            .iter()
            .map(|(lot, quantity)| json!({"lot_code": lot, "quantity": quantity}))
            .collect();
        publish(
            self.boundary,
            db,
            self.events,
            self.admin,
            "commerce/sales.delivery_delivered",
            &format!("delivery:{delivery}"),
            &key,
            &payload,
        )
        .await?;
        Ok(key)
    }

    /// Publishes a return and waits for it: `(event key, id, status)`.
    async fn give_back(
        &self,
        db: &mut bilibi_database::Db,
        (id, order): (i64, i64),
        product: i64,
        quantity: &str,
        extra: Value,
    ) -> Result<(String, i64, String), Error> {
        let key = format!("return:{id}:revision:1:received:line:1");
        publish(
            self.boundary,
            db,
            self.events,
            self.admin,
            "commerce/sales.return_received",
            &format!("return:{id}"),
            &key,
            &return_payload(
                id,
                &format!("RET-{id}"),
                order,
                &format!("SO-{order}"),
                Some(product),
                quantity,
                extra,
            ),
        )
        .await?;
        let (row, status, _) = wait_return_settled(db, &key).await?;
        Ok((key, row, status))
    }

    /// Every lot of every delivery the return corrected is back in RETURNS and
    /// its cost, later revaluations included, nets to zero.
    async fn undone(
        &self,
        db: &mut bilibi_database::Db,
        key: &str,
        deliveries: i64,
    ) -> Result<bool, Error> {
        let row = db
            .get()
            .await?
            .query_one(
                "WITH undo AS (
                   SELECT t.id, t.corrects_transaction_id AS delivery
                   FROM factory_inventory_sales_returns sr
                   JOIN factory_inventory_transactions t ON t.company_id = sr.company_id
                    AND (t.id = sr.transaction_id
                      OR t.request_id = sr.event_key || ':' || t.corrects_transaction_id)
                   WHERE sr.event_key = $1 AND sr.status = 'posted'
                     AND sr.identity_id IS NULL AND sr.resolved_lot_code IS NULL
                 ), moved AS (
                   SELECT u.delivery, e.identity_id, sum(e.native_quantity) AS quantity,
                          bool_and(e.transaction_id = u.delivery OR e.location_id = $2) AS placed,
                          sum((SELECT sum(c.extended_cost) FROM factory_inventory_cost_entries c
                               WHERE c.transaction_entry_id = e.id)) AS cost
                   FROM undo u
                   JOIN factory_inventory_transaction_entries e
                     ON e.transaction_id IN (u.id, u.delivery) AND e.role = 'stock'
                   GROUP BY u.delivery, e.identity_id
                 ), announced AS (
                   SELECT count(*) AS events
                   FROM base_events v JOIN undo u ON (v.payload->>'transaction_id')::bigint = u.id
                   WHERE v.name = 'factory/inventory.cost_reversed'
                     AND v.payload->>'movement_kind' = 'sales_return'
                     AND v.payload->>'counterpart_role' = 'cost_of_goods_sold'
                     AND (v.payload->>'reverses_transaction_id')::bigint = u.delivery
                 )
                 SELECT (SELECT count(*) FROM undo),
                        COALESCE((SELECT bool_and(quantity = 0 AND placed) FROM moved), false),
                        (SELECT string_agg(cost::text, ', ') FROM moved),
                        (SELECT bool_and(cost = 0) FROM moved),
                        (SELECT events FROM announced) = (SELECT count(*) FROM moved)",
                &[&key, &self.return_loc],
            )
            .await?;
        let (posted, stock, cost, value, announced): (
            i64,
            bool,
            Option<String>,
            Option<bool>,
            bool,
        ) = (row.get(0), row.get(1), row.get(2), row.get(3), row.get(4));
        db.release();
        let undone = posted == deliveries && stock && value == Some(true) && announced;
        if !undone {
            println!("{key}: {posted} corrections, lots back {stock}, cost left by lot {cost:?}, events {announced}");
        }
        Ok(undone)
    }
}

fn before(days: u64) -> std::time::SystemTime {
    std::time::SystemTime::now() - Duration::from_secs(days * 86_400)
}

pub(super) async fn run(db: &mut bilibi_database::Db, shop: &Shop<'_>) -> Result<(), Error> {
    // The item's currency, so every value below is rounded to its cents.
    db.get()
        .await?
        .batch_execute(
            "INSERT INTO currencies(code,numeric_code,name,minor_units,withdrawn)
             VALUES('MYR','458','Malaysian Ringgit',2,false)",
        )
        .await?;
    db.release();

    // One delivery of two lots.
    let sku = "FG-UNDO";
    let sold = shop.item(db, sku).await?;
    let item = (sold.1, sku);
    shop.receive(db, sold.0, "UNDO-A", "10", "25", 1).await?;
    shop.receive(db, sold.0, "UNDO-B", "30", "25", 1).await?;
    let lots = [("UNDO-A", "1"), ("UNDO-B", "3")];
    let key = shop
        .deliver(db, (520, 520), item, ("4", "each"), &lots)
        .await?;
    wait_delivery_posted(db, &key).await?;
    let (key, _, _) = shop
        .give_back(db, (620, 520), sold.1, "4", json!({}))
        .await?;
    check(
        "full undo puts both lots back at their booked cost",
        shop.undone(db, &key, 1).await?,
    )?;

    // Part of a two-lot sale does not say which lot came back.
    let key = shop
        .deliver(db, (521, 521), item, ("4", "each"), &lots)
        .await?;
    wait_delivery_posted(db, &key).await?;
    let (_, id, _) = shop
        .give_back(db, (621, 521), sold.1, "2", json!({}))
        .await?;
    let part = shop
        .inventory
        .get_sales_return(db, shop.manager, 1, id)
        .await?;
    check(
        "part of a two-lot sale still makes a return lot",
        part.resolved_lot_code.as_deref() == Some("RET-RET-621-1"),
    )?;

    // The anonymous return has used the one unit from A. The sale
    // still covers two units, but neither A nor the return lot can supply them.
    for (id, lot) in [(641, "UNDO-A"), (642, "RET-RET-621-1")] {
        let (_, _, status) = shop
            .give_back(db, (id, 521), sold.1, "1", json!({"lot_code":lot}))
            .await?;
        check(
            "a return cannot borrow another lot's deduction",
            status == "exception",
        )?;
    }
    let (_, _, status) = shop
        .give_back(db, (643, 521), sold.1, "2", json!({"lot_code":"UNDO-B"}))
        .await?;
    check(
        "the remaining lot still covers the return",
        status == "posted",
    )?;

    // The same goods counted in another unit, then in the delivered unit after
    // its conversion changed.
    let case = shop
        .inventory
        .create_unit(
            db,
            shop.manager,
            1,
            &NewUnit {
                code: "case".into(),
                name: "Case".into(),
            },
        )
        .await?
        .id;
    shop.inventory
        .define_conversion(db, shop.manager, 1, sold.0, case, Decimal::from(4))
        .await?;
    let key = shop
        .deliver(db, (522, 522), item, ("4", "each"), &lots)
        .await?;
    wait_delivery_posted(db, &key).await?;
    let in_cases = json!({"unit": "case"});
    let (key, _, _) = shop
        .give_back(db, (622, 522), sold.1, "1", in_cases.clone())
        .await?;
    check(
        "full undo counted in another unit puts both lots back",
        shop.undone(db, &key, 1).await?,
    )?;
    let half = [("UNDO-A", "0.25"), ("UNDO-B", "0.75")];
    let key = shop
        .deliver(db, (523, 523), item, ("1", "case"), &half)
        .await?;
    wait_delivery_posted(db, &key).await?;
    shop.inventory
        .define_conversion(db, shop.manager, 1, sold.0, case, Decimal::from(5))
        .await?;
    let (key, _, _) = shop
        .give_back(db, (623, 523), sold.1, "1", in_cases)
        .await?;
    check(
        "full undo in the delivered unit survives a changed conversion",
        shop.undone(db, &key, 1).await?,
    )?;

    // The reviewer's price is rounded once, not once for each lot.
    let key = shop
        .deliver(
            db,
            (524, 524),
            item,
            ("1", "each"),
            &[("UNDO-A", "0.5"), ("UNDO-B", "0.5")],
        )
        .await?;
    wait_delivery_posted(db, &key).await?;
    let (key, id, _) = shop
        .give_back(db, (624, 524), sold.1, "1", json!({"damaged": true}))
        .await?;
    shop.inventory
        .retry_sales_return(
            db,
            shop.manager,
            1,
            id,
            &ResolveSalesReturn {
                location_id: Some(shop.return_loc),
                unit_cost: Some(Decimal::new(1, 2)),
                ..ResolveSalesReturn::default()
            },
        )
        .await?;
    // 25.00 went out and the reviewer valued what came back at 0.01.
    let total: bool = db
        .get()
        .await?
        .query_one(
            "SELECT sum(c.extended_cost) = 0.01 FROM factory_inventory_cost_entries c
             JOIN factory_inventory_sales_returns sr ON sr.transaction_id = c.transaction_id
             WHERE sr.event_key = $1",
            &[&key],
        )
        .await?
        .get(0);
    db.release();
    check("a reviewer's price is rounded once for the return", total)?;

    // Two deliveries on two days, at two costs. Taking back the first changes
    // the average the second was issued at.
    let sku = "FG-SPLIT";
    let sold = shop.item(db, sku).await?;
    let item = (sold.1, sku);
    shop.receive(db, sold.0, "SPLIT-A", "2", "2", 3).await?;
    let key = shop
        .deliver(db, (525, 525), item, ("1", "each"), &[("SPLIT-A", "1")])
        .await?;
    let first = wait_delivery_posted(db, &key).await?;
    // Only the clock dates a delivery deduction, so the fixture moves it.
    db.get()
        .await?
        .batch_execute(&format!(
            "ALTER TABLE factory_inventory_transactions DISABLE TRIGGER USER;
             UPDATE factory_inventory_transactions SET effective_at = effective_at - interval '1 day' WHERE id = {first};
             ALTER TABLE factory_inventory_transactions ENABLE TRIGGER USER;"
        ))
        .await?;
    db.release();
    shop.receive(db, sold.0, "SPLIT-B", "2", "10", 0).await?;
    let key = shop
        .deliver(db, (526, 525), item, ("1", "each"), &[("SPLIT-B", "1")])
        .await?;
    wait_delivery_posted(db, &key).await?;
    let (key, _, _) = shop
        .give_back(db, (625, 525), sold.1, "2", json!({}))
        .await?;
    check(
        "full undo of two deliveries corrects each one and leaves no cost",
        shop.undone(db, &key, 2).await?,
    )?;
    let (_, _, status) = shop
        .give_back(db, (626, 525), sold.1, "1", json!({}))
        .await?;
    check(
        "nothing more comes back after a split delivery is undone",
        status == "exception",
    )?;

    // The goods come back before their late deduction posts, and other stock
    // moves in between.
    let sku = "FG-LATE";
    let sold = shop.item(db, sku).await?;
    let item = (sold.1, sku);
    shop.receive(db, sold.0, "LATE-A", "3", "2", 3).await?;
    let late = shop
        .deliver(
            db,
            (527, 527),
            item,
            ("2", "each"),
            &[("LATE-A", "1"), ("LATE-B", "1")],
        )
        .await?;
    let held = wait_delivery_refused(db, &late, "identity_not_found").await?;
    let (key, id, status) = shop
        .give_back(db, (627, 527), sold.1, "2", json!({}))
        .await?;
    check("a return waits for its delivery", status == "exception")?;
    db.get()
        .await?
        .batch_execute(&format!(
            "ALTER TABLE factory_inventory_sales_returns DISABLE TRIGGER USER;
             UPDATE factory_inventory_sales_returns SET occurred_at = occurred_at - interval '2 days' WHERE id = {id};
             ALTER TABLE factory_inventory_sales_returns ENABLE TRIGGER USER;"
        ))
        .await?;
    let lot: i64 = db
        .get()
        .await?
        .query_one(
            "SELECT id FROM factory_inventory_identities WHERE code = 'LATE-A'",
            &[],
        )
        .await?
        .get(0);
    db.release();
    shop.inventory
        .record_consumption(
            db,
            shop.manager,
            1,
            &PostingRequest {
                request_id: "late-other-order".into(),
                evidence: "Another order".into(),
                effective_at: Some(before(1)),
                lines: vec![StockLine {
                    item_id: sold.0,
                    location_id: Some(shop.main_loc),
                    quantity: Decimal::ONE,
                    identity_id: Some(lot),
                    observation: bilibi_factory_inventory::Observation::Declared,
                    ..StockLine::default()
                }],
                ..PostingRequest::default()
            },
        )
        .await?;
    // Post the receipt after both the sale and the return.
    shop.receive(db, sold.0, "LATE-B", "1", "10", 0).await?;
    // The worker may have posted it first; either way it is posted next.
    let _ = shop
        .inventory
        .retry_delivery_deduction(db, shop.manager, 1, held, None)
        .await;
    wait_delivery_posted(db, &late).await?;
    shop.inventory
        .retry_sales_return(db, shop.manager, 1, id, &ResolveSalesReturn::default())
        .await?;
    check(
        "a return recorded before its delivery posted leaves no cost",
        shop.undone(db, &key, 1).await?,
    )?;

    // Two of A are taken back off the delivery in the ledger, then one of
    // those is issued again, so three of the four are still out.
    let sku = "FG-FIXED";
    let sold = shop.item(db, sku).await?;
    let item = (sold.1, sku);
    shop.receive(db, sold.0, "FIXED-A", "5", "2", 1).await?;
    shop.receive(db, sold.0, "FIXED-B", "5", "10", 1).await?;
    let key = shop
        .deliver(
            db,
            (540, 540),
            item,
            ("4", "each"),
            &[("FIXED-A", "2"), ("FIXED-B", "2")],
        )
        .await?;
    let delivery = wait_delivery_posted(db, &key).await?;
    let lot = (sold.0, "FIXED-A", "2");
    let back = shop.correct(db, lot, delivery, "2").await?;
    shop.correct(db, lot, back, "-1").await?;
    let (_, _, status) = shop
        .give_back(db, (660, 540), sold.1, "4", json!({}))
        .await?;
    check(
        "stock a ledger correction put back cannot be returned again",
        status == "exception",
    )?;
    let (key, _, status) = shop
        .give_back(db, (661, 540), sold.1, "3", json!({}))
        .await?;
    let booked = shop.booked(db, &key).await?;
    check(
        "what a corrected delivery still has out returns at its booked cost",
        status == "posted" && booked == "18",
    )?;

    // Goods come back, then their delivery is corrected away too. The order's
    // other delivery does not make up the difference.
    let sku = "FG-TWICE";
    let sold = shop.item(db, sku).await?;
    let item = (sold.1, sku);
    shop.receive(db, sold.0, "TWICE-A", "2", "2", 1).await?;
    shop.receive(db, sold.0, "TWICE-B", "2", "2", 1).await?;
    let key = shop
        .deliver(db, (541, 541), item, ("1", "each"), &[("TWICE-A", "1")])
        .await?;
    let delivery = wait_delivery_posted(db, &key).await?;
    let key = shop
        .deliver(db, (542, 541), item, ("1", "each"), &[("TWICE-B", "1")])
        .await?;
    wait_delivery_posted(db, &key).await?;
    let (_, _, status) = shop
        .give_back(db, (662, 541), sold.1, "1", json!({"lot_code":"TWICE-A"}))
        .await?;
    check("the first delivery's goods come back", status == "posted")?;
    shop.correct(db, (sold.0, "TWICE-A", "2"), delivery, "1")
        .await?;
    let (_, _, status) = shop
        .give_back(db, (663, 541), sold.1, "1", json!({}))
        .await?;
    check(
        "a correction after a return leaves nothing to return twice",
        status == "exception",
    )?;
    Ok(())
}
