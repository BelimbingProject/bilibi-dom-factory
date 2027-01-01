//! XI2's running facade walkthrough. Only runs on the disposable fixture DB.
use super::{refused, show, Error};
use bilibi_database::Db;
use bilibi_factory_inventory::{
    Decimal, Inventory, MaterialTyping, NewItem, NewLocation, NewUnit, Observation, PostingRequest,
    ReceiptMeasurement, StockLine,
};
use bilibi_tenancy::Scope;
use std::time::{Duration, SystemTime};

fn line(item: i64, location: i64, quantity: i64) -> StockLine {
    StockLine {
        item_id: item,
        location_id: Some(location),
        from_location_id: None,
        to_location_id: None,
        quantity: Decimal::from(quantity),
        unit_id: None,
        conversion_version: None,
        observation: Observation::Measured,
        evidence: None,
        ..Default::default()
    }
}
fn request(id: &str, lines: Vec<StockLine>) -> PostingRequest {
    PostingRequest {
        request_id: id.into(),
        evidence: "walkthrough source evidence".into(),
        lines,
        ..Default::default()
    }
}

pub(super) async fn run(
    inventory: &std::sync::Arc<Inventory>,
    pool: &bilibi_database_pool::Pool,
    db: &mut Db,
    manager: &Scope,
    viewer: &Scope,
    staff: &Scope,
    other: &Scope,
) -> Result<(), Error> {
    println!("== XI2 Material Transaction ledger");
    let unit = inventory
        .create_unit(
            db,
            manager,
            1,
            &NewUnit {
                code: "native".into(),
                name: "Native unit".into(),
            },
        )
        .await?;
    let alternate = inventory
        .create_unit(
            db,
            manager,
            1,
            &NewUnit {
                code: "recorded".into(),
                name: "Recorded unit".into(),
            },
        )
        .await?;
    let a = inventory
        .create_location(
            db,
            manager,
            1,
            &NewLocation {
                code: "LEDGER-A".into(),
                name: "Ledger A".into(),
                cost_center: None,
            },
        )
        .await?
        .id;
    let b = inventory
        .create_location(
            db,
            manager,
            1,
            &NewLocation {
                code: "LEDGER-B".into(),
                name: "Ledger B".into(),
                cost_center: None,
            },
        )
        .await?
        .id;
    let item = inventory
        .create_material(
            db,
            manager,
            1,
            &NewItem {
                sku: "LEDGER-1".into(),
                title: "Ledger material".into(),
                currency_code: Some("MYR".into()),
                ..Default::default()
            },
            unit.id,
            &MaterialTyping::default(),
        )
        .await?
        .item_id;
    let second = inventory
        .create_material(
            db,
            manager,
            1,
            &NewItem {
                sku: "LEDGER-2".into(),
                title: "Second ledger material".into(),
                currency_code: Some("MYR".into()),
                ..Default::default()
            },
            alternate.id,
            &MaterialTyping::default(),
        )
        .await?
        .item_id;
    show(
        "empty position",
        inventory.get_stock_position(db, viewer, 1, item, a).await?,
    );
    inventory
        .define_conversion(db, manager, 1, item, alternate.id, Decimal::new(25, 1))
        .await?;
    let mut receipt = request("weighed", vec![line(item, a, 10)]);
    receipt.lines[0].unit_id = Some(alternate.id);
    receipt.receipt_measurement = Some(ReceiptMeasurement {
        supplier_declared: Decimal::from(11),
        measured_gross: Decimal::from(12),
        tare: Decimal::from(2),
        net: Decimal::from(10),
        unit_id: alternate.id,
        weighing_point_ref: "ticket-1".into(),
    });
    receipt.effective_at = Some(SystemTime::now() - Duration::from_secs(3600));
    let received = inventory.record_receipt(db, manager, 1, &receipt).await?;
    show("weighed receipt: 25 native, variance 1", &received);
    show(
        "supplier variance",
        received
            .receipt_measurement
            .as_ref()
            .map(|m| m.supplier_variance()),
    );
    let client = bilibi_walkthrough_fixture::checking().await?;
    let audit_before: i64 = client.query_one("SELECT count(*) FROM base_audit_mutations WHERE auditable_type IN ('factory_inventory_transactions','factory_inventory_transaction_entries')",&[]).await?.get(0);
    inventory
        .define_conversion(db, manager, 1, item, alternate.id, Decimal::from(3))
        .await?;
    let mut equivalent = receipt.clone();
    equivalent.lines[0].quantity = Decimal::new(100, 1);
    let replay = inventory
        .record_receipt(db, manager, 1, &equivalent)
        .await?;
    let audit_after: i64 = client.query_one("SELECT count(*) FROM base_audit_mutations WHERE auditable_type IN ('factory_inventory_transactions','factory_inventory_transaction_entries')",&[]).await?.get(0);
    show(
        "retry keeps original id and conversion; no duplicate audit",
        (
            received.id,
            replay.id,
            replay.entries[0].native_quantity.clone(),
            audit_after - audit_before,
        ),
    );
    let mut conflict = receipt.clone();
    conflict.evidence = "different".into();
    refused(
        "request id conflict",
        inventory.record_receipt(db, manager, 1, &conflict).await,
    );
    let mut malformed = receipt.clone();
    malformed.request_id = "bad-ticket".into();
    malformed.receipt_measurement.as_mut().unwrap().tare = Decimal::from(3);
    refused(
        "gross minus tare mismatch",
        inventory.record_receipt(db, manager, 1, &malformed).await,
    );
    malformed.receipt_measurement.as_mut().unwrap().tare = Decimal::from(2);
    malformed.lines[0].observation = Observation::Declared;
    refused(
        "ticket needs measured line",
        inventory.record_receipt(db, manager, 1, &malformed).await,
    );
    malformed.lines.push(malformed.lines[0].clone());
    refused(
        "ticket needs one line",
        inventory.record_receipt(db, manager, 1, &malformed).await,
    );
    let mut old = request("old-conversion", vec![line(item, a, 2)]);
    old.lines[0].unit_id = Some(alternate.id);
    old.lines[0].conversion_version = Some(1);
    show(
        "explicit old conversion adds 5",
        inventory.record_receipt(db, manager, 1, &old).await?,
    );
    old.request_id = "current-conversion".into();
    old.lines[0].conversion_version = None;
    show(
        "current conversion adds 6",
        inventory.record_receipt(db, manager, 1, &old).await?,
    );
    let mut transfer = request("transfer", vec![line(item, a, 9)]);
    transfer.lines[0].location_id = None;
    transfer.lines[0].from_location_id = Some(a);
    transfer.lines[0].to_location_id = Some(b);
    show(
        "transfer 9",
        inventory.record_transfer(db, manager, 1, &transfer).await?,
    );
    show(
        "source 27",
        inventory.get_stock_position(db, viewer, 1, item, a).await?,
    );
    show(
        "destination 9",
        inventory.get_stock_position(db, viewer, 1, item, b).await?,
    );
    refused(
        "retirement with stock",
        inventory.retire_material(db, manager, 1, item).await,
    );
    let consume = request("consume", vec![line(item, b, 4)]);
    show(
        "consume 4",
        inventory
            .record_consumption(db, manager, 1, &consume)
            .await?,
    );
    let double = request("duplicate-draw", vec![line(item, b, 3), line(item, b, 3)]);
    refused(
        "aggregate withdrawals exceed 5",
        inventory.record_consumption(db, manager, 1, &double).await,
    );
    let mut correction = request("correct", vec![line(item, b, -2)]);
    correction.reason = Some("measurement corrected".into());
    correction.corrects_transaction_id = Some(received.id);
    correction.lines[0].extended_cost = Some(Decimal::ZERO);
    show(
        "correction subtracts 2",
        inventory
            .record_correction(db, manager, 1, &correction)
            .await?,
    );
    correction.request_id = "self-funded".into();
    correction.lines = vec![line(item, b, 20), line(item, b, -10)];
    for entry in &mut correction.lines {
        entry.extended_cost = Some(Decimal::ZERO);
    }
    refused(
        "own additions cannot fund withdrawals",
        inventory
            .record_correction(db, manager, 1, &correction)
            .await,
    );
    let c1 = request("concurrent-1", vec![line(item, b, 2)]);
    let c2 = request("concurrent-2", vec![line(item, b, 2)]);
    let (one, two) = {
        let attempt = |request: &PostingRequest| {
            let owner = inventory.clone();
            let scope = manager.clone();
            let request = request.clone();
            move |mut db| async move { owner.record_consumption(&mut db, &scope, 1, &request).await }
        };
        bilibi_walkthrough_fixture::race(pool, attempt(&c1), attempt(&c2)).await?
    };
    show("concurrent draws of 2 from 3 (one success)", (one, two));
    show(
        "after race: 1",
        inventory.get_stock_position(db, viewer, 1, item, b).await?,
    );
    let retry = request("parallel-retry", vec![line(item, b, 1)]);
    let (one, two) = {
        let attempt = |request: &PostingRequest| {
            let owner = inventory.clone();
            let scope = manager.clone();
            let request = request.clone();
            move |mut db| async move { owner.record_consumption(&mut db, &scope, 1, &request).await }
        };
        bilibi_walkthrough_fixture::race(pool, attempt(&retry), attempt(&retry)).await?
    };
    show("parallel retry: same transaction id", (one?.id, two?.id));
    show(
        "after retry: 0",
        inventory.get_stock_position(db, viewer, 1, item, b).await?,
    );
    let mut disjoint = request("disjoint-id", vec![line(item, a, 1)]);
    let mut disjoint2 = disjoint.clone();
    disjoint2.lines = vec![line(second, a, 1)];
    let (one, two) = {
        let attempt = |request: &PostingRequest| {
            let owner = inventory.clone();
            let scope = manager.clone();
            let request = request.clone();
            move |mut db| async move { owner.record_receipt(&mut db, &scope, 1, &request).await }
        };
        bilibi_walkthrough_fixture::race(pool, attempt(&disjoint), attempt(&disjoint2)).await?
    };
    show(
        "same key different materials: one success, one conflict",
        (one, two),
    );
    disjoint.request_id = "production-context".into();
    disjoint
        .context
        .insert("order_or_batch".into(), "order-1".into());
    refused(
        "production context needs authority",
        inventory.record_receipt(db, manager, 1, &disjoint).await,
    );
    refused(
        "viewer cannot post (even a replay)",
        inventory.record_receipt(db, viewer, 1, &receipt).await,
    );
    client.execute("INSERT INTO principal_capabilities(tenant_id,user_id,capability,is_allowed) VALUES($1,$2,'factory.inventory.stock.post',false)", &[&manager.tenant(),&manager.user()]).await?;
    refused(
        "revoked grant on existing scope refuses replay",
        inventory.record_receipt(db, manager, 1, &receipt).await,
    );
    client.execute("DELETE FROM principal_capabilities WHERE tenant_id=$1 AND user_id=$2 AND capability='factory.inventory.stock.post'", &[&manager.tenant(),&manager.user()]).await?;
    show(
        "restored grant on same scope replays",
        inventory.record_receipt(db, manager, 1, &receipt).await?.id,
    );
    refused(
        "staff cannot read",
        inventory.get_transaction(db, staff, 1, received.id).await,
    );
    refused(
        "cross tenant read",
        inventory.get_transaction(db, other, 1, received.id).await,
    );
    refused(
        "cross company transaction",
        inventory.get_transaction(db, manager, 2, received.id).await,
    );
    show(
        "filtered newest transaction",
        inventory
            .list_transactions(db, viewer, 1, Some(item), None, Some(1))
            .await?,
    );
    // A multi-company list keeps the requested order, every entry, and hides
    // costs from a viewer without the valuation capability.
    let company2_unit = match inventory
        .list_units(db, manager, 2, None)
        .await?
        .into_iter()
        .next()
    {
        Some(unit) => unit,
        None => {
            inventory
                .create_unit(
                    db,
                    manager,
                    2,
                    &NewUnit {
                        code: "ledger2".into(),
                        name: "Company 2 ledger unit".into(),
                    },
                )
                .await?
        }
    };
    let company2_location = inventory
        .create_location(
            db,
            manager,
            2,
            &NewLocation {
                code: "LEDGER-2".into(),
                name: "Company 2 ledger location".into(),
                cost_center: None,
            },
        )
        .await?
        .id;
    let company2_item = inventory
        .create_material(
            db,
            manager,
            2,
            &NewItem {
                sku: "LEDGER-C2".into(),
                title: "Company 2 ledger material".into(),
                status: Some("active".into()),
                currency_code: Some("MYR".into()),
                ..Default::default()
            },
            company2_unit.id,
            &MaterialTyping::default(),
        )
        .await?
        .item_id;
    let mut company2_line = line(company2_item, company2_location, 4);
    company2_line.extended_cost = Some(Decimal::from(40));
    let company2_receipt = inventory
        .record_receipt(
            db,
            manager,
            2,
            &request("company-2-receipt", vec![company2_line]),
        )
        .await?;
    client
        .execute(
            "INSERT INTO user_desks(tenant_id,user_id,company_id) SELECT 1,id,2 FROM users WHERE tenant_id=1 AND id=2 ON CONFLICT DO NOTHING",
            &[],
        )
        .await?;
    let companies = vec![1_i64, 2];
    let expected: Vec<(i64, i64)> = client
        .query(
            "SELECT company_id,id FROM factory_inventory_transactions WHERE tenant_id=$1 AND company_id=ANY($2) ORDER BY id DESC LIMIT 500",
            &[&manager.tenant(), &companies],
        )
        .await?
        .iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect();
    let listed = inventory
        .list_transactions_in(db, viewer, &[1, 2], None, None, Some(500))
        .await?;
    let actual: Vec<(i64, i64)> = listed.iter().map(|tx| (tx.company_id, tx.id)).collect();
    assert_eq!(actual, expected);
    assert!(listed.iter().any(|tx| tx.company_id == 1));
    assert!(listed
        .iter()
        .any(|tx| tx.company_id == 2 && tx.id == company2_receipt.id));
    for tx in &listed {
        let entry_ids: Vec<i64> = tx.entries.iter().map(|entry| entry.id).collect();
        let expected_entry_ids: Vec<i64> = client
            .query(
                "SELECT id FROM factory_inventory_transaction_entries WHERE tenant_id=$1 AND company_id=$2 AND transaction_id=$3 ORDER BY id",
                &[&manager.tenant(), &tx.company_id, &tx.id],
            )
            .await?
            .iter()
            .map(|row| row.get(0))
            .collect();
        assert_eq!(entry_ids, expected_entry_ids);
        assert!(tx.entries.iter().all(|entry| entry.unit_cost.is_none()));
    }
    let manager_view = inventory
        .get_transaction(db, manager, 2, company2_receipt.id)
        .await?;
    assert!(manager_view
        .entries
        .iter()
        .any(|entry| entry.unit_cost.is_some()));
    println!("multi-company transaction list: verified");
    // Paged two at a time, the movement read answers the same rows in the same
    // order as one page, oldest first.
    let until = SystemTime::now() + Duration::from_secs(60);
    let whole = inventory
        .list_stock_movements(db, viewer, 1, until, None, Some(500))
        .await?;
    let mut paged = Vec::new();
    let mut after = None;
    loop {
        let page = inventory
            .list_stock_movements(db, viewer, 1, until, after, Some(2))
            .await?;
        after = page.last().map(|row| row.entry_id);
        if page.is_empty() {
            break;
        }
        paged.extend(page);
    }
    assert!(whole.len() > 2 && whole.len() < 500);
    assert_eq!(paged, whole);
    assert!(whole.windows(2).all(|pair| {
        (
            pair[0].effective_at,
            pair[0].transaction_id,
            pair[0].entry_id,
        ) < (
            pair[1].effective_at,
            pair[1].transaction_id,
            pair[1].entry_id,
        )
    }));
    assert!(inventory
        .list_stock_movements(db, viewer, 1, SystemTime::UNIX_EPOCH, None, None)
        .await?
        .is_empty());
    refused(
        "staff cannot read movements",
        inventory
            .list_stock_movements(db, staff, 1, until, None, None)
            .await,
    );
    refused(
        "invalid list bound",
        inventory
            .list_transactions(db, viewer, 1, None, None, Some(501))
            .await,
    );
    let mut future = request("future", vec![line(item, a, 1)]);
    future.effective_at = Some(SystemTime::now() + Duration::from_secs(3600));
    refused(
        "future effective time",
        inventory.record_receipt(db, manager, 1, &future).await,
    );
    client
        .execute(
            "UPDATE companies SET status='archived' WHERE tenant_id=1 AND id=1",
            &[],
        )
        .await?;
    refused(
        "archived company cannot replay",
        inventory.record_receipt(db, manager, 1, &receipt).await,
    );
    client
        .execute(
            "UPDATE companies SET status='active' WHERE tenant_id=1 AND id=1",
            &[],
        )
        .await?;

    // Drain exactly the current balance, retire, and prove corrections remain
    // possible while new receipts are refused, as in Bilimbi.
    let balance = inventory
        .get_stock_position(db, manager, 1, item, a)
        .await?
        .quantity
        .parse::<Decimal>()?;
    let mut drain = request("drain", vec![line(item, a, 1)]);
    drain.lines[0].quantity = balance;
    inventory.record_consumption(db, manager, 1, &drain).await?;
    show(
        "retire empty material",
        inventory.retire_material(db, manager, 1, item).await?,
    );
    show(
        "retry after retirement keeps id",
        inventory.record_receipt(db, manager, 1, &receipt).await?.id,
    );
    refused(
        "new receipt to retired material",
        inventory
            .record_receipt(db, manager, 1, &request("retired", vec![line(item, a, 1)]))
            .await,
    );
    correction.request_id = "retired-correction".into();
    correction.lines = vec![line(item, a, 1)];
    correction.lines[0].extended_cost = Some(Decimal::ZERO);
    show(
        "correction of retired material",
        inventory
            .record_correction(db, manager, 1, &correction)
            .await?,
    );

    let maximum: Decimal = "999999999999.999999999999".parse()?;
    inventory
        .define_conversion(db, manager, 1, second, unit.id, maximum)
        .await?;
    let mut precise = request("wide-native", vec![line(second, a, 1)]);
    precise.lines[0].unit_id = Some(unit.id);
    precise.lines[0].quantity = maximum;
    show(
        "36-digit native quantity stays exact",
        inventory
            .record_receipt(db, manager, 1, &precise)
            .await?
            .entries[0]
            .native_quantity
            .clone(),
    );

    // An audit failure must roll back the header and every entry, not merely
    // return an error after stock has changed. This trigger is fixture-only.
    client.batch_execute("CREATE FUNCTION xi2_refuse_audit() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN IF NEW.auditable_type='factory_inventory_transaction_entries' THEN RAISE EXCEPTION 'XI2 audit failure'; END IF; RETURN NEW; END $$; CREATE TRIGGER xi2_refuse_audit BEFORE INSERT ON base_audit_mutations FOR EACH ROW EXECUTE FUNCTION xi2_refuse_audit()").await?;
    refused(
        "audit failure rolls back posting",
        inventory
            .record_receipt(
                db,
                manager,
                1,
                &request("audit-failure", vec![line(second, b, 1)]),
            )
            .await,
    );
    client.batch_execute("DROP TRIGGER xi2_refuse_audit ON base_audit_mutations; DROP FUNCTION xi2_refuse_audit()").await?;
    show("audit-failure transaction count: 0",client.query_one("SELECT count(*) FROM factory_inventory_transactions WHERE request_id='audit-failure'", &[]).await?.get::<_,i64>(0));

    println!("== ledger database backstops");
    refused("zero overall but unbalanced per unit",client.execute("WITH t AS (INSERT INTO factory_inventory_transactions(tenant_id,company_id,kind,request_id,request_fingerprint,actor_type,actor_id,evidence,effective_at,recorded_at) VALUES(1,1,'transform','per-unit','x','user',1,'proof',now(),now()) RETURNING id) INSERT INTO factory_inventory_transaction_entries(tenant_id,company_id,transaction_id,role,native_quantity,native_unit_id,evidence,reconciliation_basis) SELECT 1,1,t.id,'variance',v.quantity,v.unit,'proof','proof' FROM t CROSS JOIN (VALUES($1::bigint,1),($2::bigint,-1)) AS v(unit,quantity)",&[&unit.id,&alternate.id]).await);
    for sql in [
        "UPDATE factory_inventory_transactions SET evidence='changed'",
        "DELETE FROM factory_inventory_transactions",
        "UPDATE factory_inventory_transaction_entries SET native_quantity=1",
        "DELETE FROM factory_inventory_transaction_entries",
        "TRUNCATE factory_inventory_transaction_entries",
        "TRUNCATE factory_inventory_transactions,factory_inventory_transaction_entries,factory_inventory_identities,factory_inventory_genealogy_links",
        "INSERT INTO factory_inventory_transactions(tenant_id,company_id,kind,request_id,request_fingerprint,actor_type,actor_id,evidence,effective_at,recorded_at) VALUES(1,1,'receipt','empty','x','user',1,'proof',now(),now())",
        "INSERT INTO factory_inventory_transaction_entries(tenant_id,company_id,transaction_id,role,material_id,location_id,native_quantity,native_unit_id,recorded_quantity,recorded_unit_id,observation) SELECT tenant_id,company_id,transaction_id,role,material_id,location_id,1,native_unit_id,1,recorded_unit_id,observation FROM factory_inventory_transaction_entries WHERE role='stock' LIMIT 1",
        "INSERT INTO factory_inventory_transaction_entries(tenant_id,company_id,transaction_id,role,material_id,location_id,native_quantity,native_unit_id,recorded_quantity,recorded_unit_id,observation) SELECT tenant_id,2,transaction_id,role,material_id,location_id,1,native_unit_id,1,recorded_unit_id,observation FROM factory_inventory_transaction_entries WHERE role='stock' LIMIT 1",
    ] { refused(sql,client.execute(sql,&[]).await); }
    let counts=client.query_one("SELECT (SELECT count(*) FROM factory_inventory_transactions),(SELECT count(*) FROM factory_inventory_transaction_entries),(SELECT count(*) FROM base_audit_mutations WHERE auditable_type='factory_inventory_transactions'),(SELECT count(*) FROM base_audit_mutations WHERE auditable_type='factory_inventory_transaction_entries')",&[]).await?;
    show(
        "ledger rows and audit rows",
        (
            counts.get::<_, i64>(0),
            counts.get::<_, i64>(1),
            counts.get::<_, i64>(2),
            counts.get::<_, i64>(3),
        ),
    );
    Ok(())
}
