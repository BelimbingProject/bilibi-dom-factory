//! What a sales line costs, read through the `factory/inventory.sales_line_cost`
//! port as the selling module reads it. On a fresh disposable database, stands
//! in for Commerce's margin right without mounting Commerce, and asks as a
//! salesperson who holds that right and nothing of Factory's.
use bilibi_authz::{
    grants::{Direct, Grants},
    CapabilityDefinition, Reach, RoleDefinition, VocabularyContribution, VOCABULARY,
};
use bilibi_database::Db;
use bilibi_factory_inventory::{
    CostBasisRequest, Decimal, IdentityKind, Inventory, MaterialTyping, NewIdentity, NewItem,
    NewLocation, NewUnit, Observation, PostingRequest, StockLine,
};
use bilibi_factory_product_definition::{NewDefinition, ProductDefinition};
use bilibi_ports::{PortError, Ports};
use bilibi_tenancy::Scope;
use serde_json::{json, Value};
use std::collections::BTreeMap;

#[path = "core_products.rs"]
mod core_products;
mod desks;

const PORT: &str = "factory/inventory.sales_line_cost";
const BATCH_PORT: &str = "factory/inventory.sales_line_costs";
const MARGIN: &str = "commerce.sales.margin.view";

bilibi_walkthrough_fixture::inventory::submit! {
    bilibi_walkthrough_fixture::registry::Module {
        id: "commerce/sales",
        layer: bilibi_walkthrough_fixture::registry::Layer::Domains,
        dependencies: &["base/authz"],
        migrations: &[],
        services: &[],
    }
}
bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();
bilibi_walkthrough_fixture::inventory::submit! { bilibi_walkthrough_fixture::registry::Contribution::new(VOCABULARY,"commerce/sales.margin",bilibi_walkthrough_fixture::registry::Provenance {module:"commerce/sales",source:file!(),line:line!()}, &VocabularyContribution {
    domains:&[],verbs:&[],capabilities:&[CapabilityDefinition::tenant(MARGIN)],system_principals:&[],roles:&[],
}) }
bilibi_walkthrough_fixture::inventory::submit! { bilibi_walkthrough_fixture::registry::Contribution::new(VOCABULARY,"factory.sales-line-cost.roles",bilibi_walkthrough_fixture::registry::Provenance {module:"base/authz",source:file!(),line:line!()}, &VocabularyContribution {
    domains:&[],verbs:&[],capabilities:&[] as &[CapabilityDefinition],system_principals:&[],
    roles:&[RoleDefinition {code:"manager",name:"manager",description:"Walkthrough fixture role",grant_all:false,capabilities:&[
        "factory.inventory.configuration.view","factory.inventory.configuration.manage", "factory.inventory.valuation.manage",
        "factory.inventory.catalog.manage",
        "factory.inventory.stock.post",
        "factory.inventory.valuation.view",
        "commerce.inventory.item.create","commerce.inventory.item.view","products.view",
        "factory.product-definition.configuration.view","factory.product-definition.configuration.manage",
    ]}],
}) }

type Error = Box<dyn std::error::Error>;

fn check(label: &str, correct: bool) -> Result<(), Error> {
    if !correct {
        return Err(format!("{label}: unexpected result").into());
    }
    println!("{label}: verified");
    Ok(())
}

async fn login(db: &mut Db, app: &bilibi_web::App, email: &str) -> Result<Scope, Error> {
    let login = app
        .user
        .login(db, email, bilibi_walkthrough_fixture::PASSWORD)
        .await?;
    Ok(app.security.guard(db, &login.token).await?)
}

/// Company 001's stock, kept by the manager.
struct Stock<'a> {
    inventory: &'a Inventory,
    manager: &'a Scope,
    each: i64,
    location: i64,
}

impl Stock<'_> {
    async fn material(&self, db: &mut Db, sku: &str) -> Result<i64, Error> {
        Ok(self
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
                self.each,
                &MaterialTyping::default(),
            )
            .await?
            .item_id)
    }

    /// A Core product and a material that share a code, as goods bought for
    /// resale do.
    async fn resale(&self, db: &mut Db, code: &str) -> Result<(i64, i64), Error> {
        let item = self.material(db, code).await?;
        let product = product(db, self.manager, code, "goods").await?;
        Ok((product, item))
    }

    fn posting(&self, id: &str, day: &str, item: i64, quantity: i64) -> PostingRequest {
        PostingRequest {
            request_id: id.into(),
            evidence: id.into(),
            effective_at: Some(
                format!("{day}T04:00:00Z")
                    .parse::<jiff::Timestamp>()
                    .expect("a date")
                    .into(),
            ),
            lines: vec![StockLine {
                item_id: item,
                location_id: Some(self.location),
                quantity: Decimal::from(quantity),
                observation: Observation::Declared,
                ..StockLine::default()
            }],
            ..PostingRequest::default()
        }
    }

    /// Returns the transaction and its stock entry.
    async fn receive(
        &self,
        db: &mut Db,
        id: &str,
        day: &str,
        item: i64,
        quantity: i64,
        total: Option<i64>,
    ) -> Result<(i64, i64), Error> {
        let mut request = self.posting(id, day, item, quantity);
        request.lines[0].extended_cost = total.map(Decimal::from);
        let posted = self
            .inventory
            .record_receipt(db, self.manager, 1, &request)
            .await?;
        let entry = posted
            .entries
            .iter()
            .find(|entry| entry.role == "stock")
            .ok_or("no stock entry")?
            .id;
        Ok((posted.id, entry))
    }
}

async fn product(db: &mut Db, scope: &Scope, code: &str, kind: &str) -> Result<i64, Error> {
    let id = {
        let client = db.get().await?;
        match kind {
            "goods" => core_products::goods(&**client, scope.tenant(), code, code).await?,
            kind => core_products::insert(&**client, scope.tenant(), code, code, kind).await?,
        }
    };
    db.release();
    Ok(id)
}

fn line(company: i64, product: i64, unit: &str, price_on: &str) -> Value {
    json!({
        "company_id": company, "product_id": product, "unit": unit, "quantity": "2",
        "price_on": price_on, "currency_code": "USD",
    })
}

async fn ask(
    db: &mut Db,
    ports: &Ports,
    scope: &Scope,
    request: Value,
) -> Result<Result<Value, PortError>, Error> {
    ask_port(db, ports, scope, PORT, request).await
}

async fn ask_port(
    db: &mut Db,
    ports: &Ports,
    scope: &Scope,
    port: &str,
    request: Value,
) -> Result<Result<Value, PortError>, Error> {
    let answer = {
        let client = db.get().await?;
        ports.call_json(&**client, scope, port, request).await
    };
    db.release();
    Ok(answer)
}

fn known(cost: &str, unit: &str, effective_on: &str) -> Value {
    json!({
        "unit_cost": cost, "currency_code": "MYR", "unit": unit,
        "effective_on": effective_on, "basis": "Inventory weighted average",
    })
}

fn refused(
    answer: &Result<Value, PortError>,
    expected: fn(&bilibi_database::Error) -> bool,
) -> bool {
    matches!(answer, Err(PortError::Refused(error)) if expected(error))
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
    desks::assign_viewer_and_manager(db, &[]).await?;
    db.release();
    let app = bilibi_web::App::new(&pool, "http://localhost:35592")?;
    app.step_up.set_enforced(false);
    let grants = app.services.get::<Grants>("base/authz.grants")?;
    grants.reconcile(db).await?;
    let inventory = app
        .services
        .get::<Inventory>(bilibi_factory_inventory::SERVICE)?;
    let ports = app.services.get::<Ports>(bilibi_ports::SERVICE)?;
    check("the port is mounted", ports.available(PORT))?;
    check("the batch port is mounted", ports.available(BATCH_PORT))?;

    let manager = login(db, &app, "manager@example.test").await?;
    let admin = login(db, &app, "admin@example.test").await?;
    let sales = login(db, &app, "viewer@example.test").await?;
    let mut units = Vec::new();
    for (code, name) in [("ea", "Each"), ("Box", "Box of 12"), ("pallet", "Pallet")] {
        let new = NewUnit {
            code: code.into(),
            name: name.into(),
        };
        units.push(inventory.create_unit(db, &manager, 1, &new).await?.id);
    }
    let location = inventory
        .create_location(
            db,
            &manager,
            1,
            &NewLocation {
                code: "MAIN".into(),
                name: "Main store".into(),
                cost_center: None,
            },
        )
        .await?
        .id;
    let stock = Stock {
        inventory: &inventory,
        manager: &manager,
        each: units[0],
        location,
    };

    // A known valuation: 10 at 70, then 10 at 90.
    let (resale, item) = stock.resale(db, "RESALE-1").await?;
    stock
        .receive(db, "resale-1", "2026-01-05", item, 10, Some(700))
        .await?;
    stock
        .receive(db, "resale-2", "2026-01-20", item, 10, Some(900))
        .await?;

    let february = "2026-02-01";
    let denied = ask(db, &ports, &sales, line(1, resale, "ea", february)).await?;
    check(
        "a caller without the margin right learns no cost",
        refused(&denied, |e| matches!(e, bilibi_database::Error::Forbidden)),
    )?;
    let denied = ask(db, &ports, &manager, line(1, resale, "ea", february)).await?;
    check(
        "Factory's own rights do not stand in for the margin right",
        refused(&denied, |e| matches!(e, bilibi_database::Error::Forbidden)),
    )?;
    grants
        .set_direct(
            db,
            &admin,
            sales.actor().user(),
            MARGIN,
            Some(Direct::Allow(Reach::All)),
        )
        .await?;
    check(
        "the salesperson holds none of Factory's rights",
        inventory
            .get_material_valuation(db, &sales, 1, item, None)
            .await
            .is_err(),
    )?;
    db.release();
    // The margin right is tenant-wide, and a desk is still the gate for each
    // company's work (Core Company's `authorize_work_target`). With a desk,
    // company 002 answers from its own stock and never from this one's.
    let no_desk = ask(db, &ports, &sales, line(2, resale, "ea", february)).await?;
    check(
        "a company the salesperson has no desk at is refused",
        refused(&no_desk, |e| matches!(e, bilibi_database::Error::Forbidden)),
    )?;
    db.get()
        .await?
        .execute(
            "INSERT INTO user_desks(tenant_id,user_id,company_id) VALUES(1,$1,2)",
            &[&sales.actor().user()],
        )
        .await?;
    db.release();
    let own_stock = ask(db, &ports, &sales, line(2, resale, "ea", february)).await?;
    check(
        "a company the salesperson has a desk at never shows company 001's cost",
        matches!(&own_stock, Ok(answer) if *answer == json!({ "missing": "This product has no stock item in Factory." })),
    )?;
    let foreign = ask(db, &ports, &sales, line(100, resale, "ea", february)).await?;
    check(
        "another tenant's company is refused",
        matches!(foreign, Err(PortError::Refused(_))),
    )?;

    // Every answer below is asked by the salesperson and compared whole.
    macro_rules! costs {
        ($label:expr, $product:expr, $unit:expr, $on:expr, $expected:expr) => {{
            let answer = ask(db, &ports, &sales, line(1, $product, $unit, $on)).await??;
            if answer != $expected {
                return Err(format!("{}: answered {answer}", $label).into());
            }
            println!("{}: verified", $label);
        }};
    }
    macro_rules! no_cost {
        ($label:expr, $product:expr, $unit:expr, $on:expr, $reason:expr) => {
            costs!($label, $product, $unit, $on, json!({ "missing": $reason }))
        };
    }
    const NO_ITEM: &str = "This product has no stock item in Factory.";
    const NO_UNIT: &str = "Factory has no conversion for this unit.";
    const NO_COST: &str = "Some stock of this product has no cost yet.";

    costs!(
        "weighted average of both receipts",
        resale,
        "ea",
        february,
        known("80", "ea", "2026-01-20")
    );
    costs!(
        "an earlier pricing date uses the stock of that day",
        resale,
        "ea",
        "2026-01-10",
        known("70", "ea", "2026-01-05")
    );
    no_cost!(
        "a pricing date before any stock has no cost",
        resale,
        "ea",
        "2026-01-04",
        "No stock valuation for this product on the pricing date."
    );
    no_cost!(
        "a unit with no conversion has no cost",
        resale,
        "Box",
        february,
        NO_UNIT
    );
    inventory
        .define_conversion(db, &manager, 1, item, units[1], Decimal::from(12))
        .await?;
    costs!(
        "one box costs twelve each",
        resale,
        "Box",
        february,
        known("960", "Box", "2026-01-20")
    );
    no_cost!(
        "another unit still has no cost",
        resale,
        "pallet",
        february,
        NO_UNIT
    );
    no_cost!(
        "an unknown unit has no cost",
        resale,
        "crate",
        february,
        NO_UNIT
    );

    // A rate that does not terminate keeps the box exact.
    let (thirds, item) = stock.resale(db, "THIRDS").await?;
    stock
        .receive(db, "thirds", "2026-01-05", item, 12, Some(100))
        .await?;
    inventory
        .define_conversion(db, &manager, 1, item, units[1], Decimal::from(12))
        .await?;
    costs!(
        "a unit cost is not rounded to money",
        thirds,
        "ea",
        february,
        known("8.333333333333", "ea", "2026-01-05")
    );
    costs!(
        "the box is converted from the stock value, not the rounded rate",
        thirds,
        "Box",
        february,
        known("100", "Box", "2026-01-05")
    );

    // A manufactured product names its own item, whatever its SKU.
    let made = product(db, &manager, "MADE", "goods").await?;
    let item = stock.material(db, "FG-900").await?;
    app.services
        .get::<ProductDefinition>(bilibi_factory_product_definition::SERVICE)?
        .create_definition(
            db,
            &manager,
            1,
            &NewDefinition {
                product_id: made,
                item_id: item,
            },
        )
        .await?;
    no_cost!(
        "a stock item that never moved has no cost",
        made,
        "ea",
        february,
        "No stock valuation for this product on the pricing date."
    );
    stock
        .receive(db, "made", "2026-01-05", item, 4, Some(50))
        .await?;
    costs!(
        "a defined product uses its own item",
        made,
        "ea",
        february,
        known("12.5", "ea", "2026-01-05")
    );

    let unmapped = product(db, &manager, "UNMAPPED", "goods").await?;
    no_cost!(
        "an unmapped product has no cost",
        unmapped,
        "ea",
        february,
        NO_ITEM
    );
    no_cost!(
        "an unknown product has no cost",
        999_999,
        "ea",
        february,
        NO_ITEM
    );
    stock.material(db, "CALL-OUT").await?;
    let service = product(db, &manager, "CALL-OUT", "service").await?;
    no_cost!(
        "a service does not take a same-code item",
        service,
        "ea",
        february,
        NO_ITEM
    );

    // Unpriced stock, alone and mixed into priced stock.
    let (late, item) = stock.resale(db, "LATE-COST").await?;
    let (_, entry) = stock
        .receive(db, "late-1", "2026-01-05", item, 10, None)
        .await?;
    no_cost!(
        "unpriced stock has no cost, not zero",
        late,
        "ea",
        february,
        NO_COST
    );
    stock
        .receive(db, "late-2", "2026-01-06", item, 10, Some(800))
        .await?;
    no_cost!(
        "unpriced stock does not water down priced stock",
        late,
        "ea",
        february,
        NO_COST
    );
    inventory
        .record_cost_basis(
            db,
            &manager,
            1,
            &CostBasisRequest {
                request_id: "late-invoice".into(),
                transaction_entry_id: entry,
                unit_cost: Some(Decimal::from(60)),
                extended_cost: None,
                evidence: "Supplier invoice".into(),
                reason: None,
            },
        )
        .await?;
    costs!(
        "settling the cost answers the line",
        late,
        "ea",
        february,
        known("70", "ea", "2026-01-06")
    );
    let (mistake, _) = stock
        .receive(db, "late-3", "2026-01-07", item, 5, None)
        .await?;
    no_cost!(
        "a new unpriced receipt withholds it again",
        late,
        "ea",
        february,
        NO_COST
    );
    let mut undo = stock.posting("late-3-undo", "2026-01-07", item, -5);
    undo.reason = Some("Received by mistake".into());
    undo.corrects_transaction_id = Some(mistake);
    undo.lines[0].unit_cost = Some(Decimal::ZERO);
    let undo_tx = inventory
        .record_correction(db, &manager, 1, &undo)
        .await?
        .id;
    costs!(
        "a receipt taken back in full no longer counts",
        late,
        "ea",
        february,
        known("70", "ea", "2026-01-07")
    );
    let mut redo = stock.posting("late-3-redo", "2026-01-08", item, 5);
    redo.reason = Some("Reversal entered in error".into());
    redo.corrects_transaction_id = Some(undo_tx);
    redo.lines[0].unit_cost = Some(Decimal::ZERO);
    let redo_tx = inventory
        .record_correction(db, &manager, 1, &redo)
        .await?
        .id;
    costs!(
        "a later reversal of the reversal does not affect an earlier pricing date",
        late,
        "ea",
        "2026-01-07",
        known("70", "ea", "2026-01-07")
    );
    no_cost!(
        "reversing the reversal of an unpriced receipt withholds the cost again",
        late,
        "ea",
        february,
        NO_COST
    );
    let mut part1 = stock.posting("late-3-part-1", "2026-01-09", item, -3);
    part1.reason = Some("Partial take-back".into());
    part1.corrects_transaction_id = Some(redo_tx);
    part1.lines[0].unit_cost = Some(Decimal::ZERO);
    let part1_tx = inventory
        .record_correction(db, &manager, 1, &part1)
        .await?
        .id;
    no_cost!(
        "a partial chained reversal still leaves unpriced stock",
        late,
        "ea",
        february,
        NO_COST
    );
    let mut part2 = stock.posting("late-3-part-2", "2026-01-09", item, -2);
    part2.reason = Some("Final take-back".into());
    part2.corrects_transaction_id = Some(part1_tx);
    part2.lines[0].unit_cost = Some(Decimal::ZERO);
    inventory.record_correction(db, &manager, 1, &part2).await?;
    costs!(
        "a two-step chained reversal clears the unpriced receipt",
        late,
        "ea",
        february,
        known("70", "ea", "2026-01-09")
    );

    // Entry-scoped netting: a correction matches only its own location and identity.
    let other_location = inventory
        .create_location(
            db,
            &manager,
            1,
            &NewLocation {
                code: "ALT".into(),
                name: "Alternate store".into(),
                cost_center: None,
            },
        )
        .await?
        .id;
    let (scoped, scoped_item) = stock.resale(db, "SCOPED-COST").await?;
    let mut split_receipt = stock.posting("scoped-1", "2026-01-05", scoped_item, 10);
    split_receipt.lines[0].extended_cost = Some(Decimal::from(800));
    split_receipt.lines.push(StockLine {
        item_id: scoped_item,
        location_id: Some(other_location),
        quantity: Decimal::from(5),
        observation: Observation::Declared,
        ..StockLine::default()
    });
    let split_tx = inventory
        .record_receipt(db, &manager, 1, &split_receipt)
        .await?
        .id;
    no_cost!(
        "an unpriced line in a multi-line receipt withholds the cost",
        scoped,
        "ea",
        february,
        NO_COST
    );
    let mut wrong_loc = stock.posting("scoped-1-main", "2026-01-06", scoped_item, -5);
    wrong_loc.reason = Some("Adjust priced location".into());
    wrong_loc.corrects_transaction_id = Some(split_tx);
    wrong_loc.lines[0].unit_cost = Some(Decimal::from(80));
    inventory
        .record_correction(db, &manager, 1, &wrong_loc)
        .await?;
    no_cost!(
        "correcting a different location does not clear an unpriced line",
        scoped,
        "ea",
        february,
        NO_COST
    );
    let mut reverse_alt = stock.posting("scoped-1-alt", "2026-01-07", scoped_item, -5);
    reverse_alt.reason = Some("Reverse unpriced line".into());
    reverse_alt.corrects_transaction_id = Some(split_tx);
    reverse_alt.lines[0].location_id = Some(other_location);
    reverse_alt.lines[0].unit_cost = Some(Decimal::ZERO);
    inventory
        .record_correction(db, &manager, 1, &reverse_alt)
        .await?;
    costs!(
        "reversing the unpriced line at its own location restores the cost",
        scoped,
        "ea",
        february,
        known("80", "ea", "2026-01-07")
    );

    let (lot_scoped, lot_item) = stock.resale(db, "LOT-SCOPED").await?;
    let mut lot_receipt = stock.posting("lot-scoped-1", "2026-01-05", lot_item, 10);
    lot_receipt.lines[0].extended_cost = Some(Decimal::from(800));
    lot_receipt.lines[0].identity = Some(NewIdentity {
        kind: IdentityKind::Lot,
        code: "LOT-PRICED".into(),
        dimensions: BTreeMap::new(),
    });
    lot_receipt.lines.push(StockLine {
        item_id: lot_item,
        location_id: Some(location),
        quantity: Decimal::from(5),
        observation: Observation::Declared,
        identity: Some(NewIdentity {
            kind: IdentityKind::Lot,
            code: "LOT-UNPRICED".into(),
            dimensions: BTreeMap::new(),
        }),
        ..StockLine::default()
    });
    let lot_posted = inventory
        .record_receipt(db, &manager, 1, &lot_receipt)
        .await?;
    let priced_lot = lot_posted
        .entries
        .iter()
        .find(|entry| entry.role == "stock" && entry.recorded_quantity == Some(Decimal::from(10)))
        .and_then(|entry| entry.identity_id)
        .ok_or("no priced lot")?;
    let unpriced_lot = lot_posted
        .entries
        .iter()
        .find(|entry| entry.role == "stock" && entry.recorded_quantity == Some(Decimal::from(5)))
        .and_then(|entry| entry.identity_id)
        .ok_or("no unpriced lot")?;
    let mut wrong_lot = stock.posting("lot-scoped-wrong", "2026-01-06", lot_item, -5);
    wrong_lot.reason = Some("Adjust priced lot".into());
    wrong_lot.corrects_transaction_id = Some(lot_posted.id);
    wrong_lot.lines[0].identity_id = Some(priced_lot);
    wrong_lot.lines[0].unit_cost = Some(Decimal::from(80));
    inventory
        .record_correction(db, &manager, 1, &wrong_lot)
        .await?;
    no_cost!(
        "correcting a different lot does not clear an unpriced lot",
        lot_scoped,
        "ea",
        february,
        NO_COST
    );
    let mut reverse_lot = stock.posting("lot-scoped-undo", "2026-01-07", lot_item, -5);
    reverse_lot.reason = Some("Reverse unpriced lot".into());
    reverse_lot.corrects_transaction_id = Some(lot_posted.id);
    reverse_lot.lines[0].identity_id = Some(unpriced_lot);
    reverse_lot.lines[0].unit_cost = Some(Decimal::ZERO);
    inventory
        .record_correction(db, &manager, 1, &reverse_lot)
        .await?;
    costs!(
        "reversing the unpriced lot restores the cost",
        lot_scoped,
        "ea",
        february,
        known("80", "ea", "2026-01-07")
    );

    // Sold out: the last cost stands, and an old unpriced receipt is gone.
    let (sold, item) = stock.resale(db, "SOLD-OUT").await?;
    stock
        .receive(db, "sold-1", "2026-01-05", item, 3, None)
        .await?;
    inventory
        .record_consumption(
            db,
            &manager,
            1,
            &stock.posting("sold-1-out", "2026-01-06", item, 3),
        )
        .await?;
    no_cost!(
        "stock sold unpriced leaves no cost",
        sold,
        "ea",
        february,
        NO_COST
    );
    stock
        .receive(db, "sold-2", "2026-01-07", item, 10, Some(500))
        .await?;
    costs!(
        "unpriced stock already gone does not count",
        sold,
        "ea",
        february,
        known("50", "ea", "2026-01-07")
    );
    inventory
        .record_consumption(
            db,
            &manager,
            1,
            &stock.posting("sold-2-out", "2026-01-08", item, 10),
        )
        .await?;
    costs!(
        "a sold-out product keeps its last cost",
        sold,
        "ea",
        february,
        known("50", "ea", "2026-01-08")
    );
    inventory.retire_material(db, &manager, 1, item).await?;
    no_cost!(
        "a retired stock item has no cost",
        sold,
        "ea",
        february,
        "The stock item for this product is retired."
    );

    // The selling module asks inside its own open transaction.
    let answer = {
        let client = db.get_mut().await?;
        let tx = client.transaction().await?;
        let answer = ports
            .call_json(&tx, &sales, PORT, line(1, resale, "ea", february))
            .await?;
        tx.rollback().await?;
        answer
    };
    db.release();
    check(
        "the port answers inside the caller's transaction",
        answer == known("80", "ea", "2026-01-20"),
    )?;

    for (field, value) in [
        ("company_id", json!(0)),
        ("product_id", json!("42")),
        ("unit", json!(" ")),
        ("quantity", json!("0")),
        ("quantity", json!(2)),
        ("price_on", json!("2026-02-30")),
        ("price_on", json!("2026-02-01T00:00:00")),
        ("currency_code", json!("usd")),
    ] {
        let mut request = line(1, resale, "ea", february);
        request[field] = value.clone();
        let answer = ask(db, &ports, &sales, request).await?;
        check(
            &format!("{field} {value} is an invalid request"),
            refused(&answer, |e| matches!(e, bilibi_database::Error::Invalid)),
        )?;
    }
    // The batch port answers the same per-line shapes in order, including known,
    // converted, missing-unit, missing-item and retired-item lines.
    let batch_lines = vec![
        json!({"product_id":resale,"unit":"ea","quantity":"2","price_on":february,"currency_code":"USD"}),
        json!({"product_id":resale,"unit":"Box","quantity":"1","price_on":february,"currency_code":"USD"}),
        json!({"product_id":resale,"unit":"pallet","quantity":"1","price_on":february,"currency_code":"USD"}),
        json!({"product_id":unmapped,"unit":"ea","quantity":"1","price_on":february,"currency_code":"USD"}),
        json!({"product_id":sold,"unit":"ea","quantity":"1","price_on":february,"currency_code":"USD"}),
    ];
    let mut expected = Vec::new();
    for item in &batch_lines {
        let mut single = item.clone();
        single["company_id"] = json!(1);
        expected.push(ask(db, &ports, &sales, single).await??);
    }
    let batch = ask_port(
        db,
        &ports,
        &sales,
        BATCH_PORT,
        json!({"company_id":1,"lines":batch_lines}),
    )
    .await??;
    check(
        "the batch port answers each line as the single port does",
        batch == Value::Array(expected),
    )?;
    let denied_batch = ask_port(
        db,
        &ports,
        &manager,
        BATCH_PORT,
        json!({"company_id":1,"lines":[{"product_id":resale,"unit":"ea","quantity":"2","price_on":february,"currency_code":"USD"}]}),
    )
    .await?;
    check(
        "the batch port follows the margin right",
        refused(&denied_batch, |e| {
            matches!(e, bilibi_database::Error::Forbidden)
        }),
    )?;
    let foreign_batch = ask_port(
        db,
        &ports,
        &sales,
        BATCH_PORT,
        json!({"company_id":100,"lines":[{"product_id":resale,"unit":"ea","quantity":"2","price_on":february,"currency_code":"USD"}]}),
    )
    .await?;
    check(
        "the batch port refuses another tenant's company",
        refused(&foreign_batch, |_| true),
    )?;
    let too_many = vec![
        json!({"product_id":resale,"unit":"ea","quantity":"2","price_on":february,"currency_code":"USD"});
        101
    ];
    for (label, request) in [
        ("an empty batch", json!({"company_id":1,"lines":[]})),
        (
            "a batch over 100 lines",
            json!({"company_id":1,"lines":too_many}),
        ),
        (
            "a batch with an invalid line",
            json!({"company_id":1,"lines":[{"product_id":resale,"unit":"ea","quantity":"0","price_on":february,"currency_code":"USD"}]}),
        ),
    ] {
        let answer = ask_port(db, &ports, &sales, BATCH_PORT, request).await?;
        check(
            &format!("{label} is an invalid request"),
            refused(&answer, |e| matches!(e, bilibi_database::Error::Invalid)),
        )?;
    }
    println!("sales line cost walkthrough complete");
    Ok(())
}
