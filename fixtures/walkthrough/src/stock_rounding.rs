//! Proof that every stock movement is rounded to its currency, so stock value
//! and the amounts sent to the ledger agree (Platform ADR 48). Run on a freshly
//! migrated disposable database; it exits nonzero on an unexpected figure.
use bilibi_authz::{
    grants::Grants, CapabilityDefinition, RoleDefinition, VocabularyContribution, VOCABULARY,
};
use bilibi_database::{Db, Error as DbError};
use bilibi_factory_inventory::{
    ClosePeriodRequest, CostBasisRequest, CostEntry, CostEntryFilter, Decimal, Inventory,
    MaterialTyping, NewItem, NewLocation, NewUnit, Observation, PostingAuthority, PostingRequest,
    StockLine, POSTING_AUTHORITIES,
};
use bilibi_tenancy::Scope;
use bilibi_ui::page::{LiveInput, LiveRequest, PageRequest, PageService};
use bilibi_walkthrough_fixture::registry::{Contribution, Layer, Module, Provenance};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    str::FromStr,
    time::{Duration, SystemTime},
};

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();
bilibi_walkthrough_fixture::inventory::submit! { Contribution::new(VOCABULARY, "factory.stock-rounding.roles", Provenance { module: "base/authz", source: file!(), line: line!() }, &VocabularyContribution {
    domains: &[], verbs: &[], capabilities: &[] as &[CapabilityDefinition], system_principals: &[],
    roles: &[RoleDefinition {
        code: "manager", name: "manager", description: "Walkthrough fixture role", grant_all: false,
        capabilities: &[
            "factory.inventory.configuration.view", "factory.inventory.configuration.manage",
                                                    "factory.inventory.catalog.manage",
                                                    "factory.inventory.stock.post",
                                                    "factory.inventory.valuation.view",
            "commerce.inventory.item.create", "commerce.inventory.item.view",
            "commerce.inventory.item.list", "commerce.inventory.item.update",
        ],
    }],
}) }

const MODULE: &str = "factory/walkthrough";
bilibi_walkthrough_fixture::inventory::submit! { Module { id: MODULE, layer: Layer::Domains, dependencies: &["factory/inventory"], migrations: &[], services: &[] } }
static AUTHORITY: PostingAuthority = PostingAuthority::declare(MODULE);
bilibi_walkthrough_fixture::inventory::submit! { Contribution::new(POSTING_AUTHORITIES, MODULE, Provenance { module: MODULE, source: file!(), line: line!() }, &AUTHORITY) }

type Error = Box<dyn std::error::Error>;

struct Stock<'a> {
    inventory: &'a Inventory,
    scope: Scope,
    unit: i64,
    main: i64,
    side: i64,
    failed: u32,
}

fn dec(text: &str) -> Decimal {
    Decimal::from_str(text).expect("decimal")
}

/// Forty days ago, a date in a month that has ended.
fn last_month(order: u64) -> SystemTime {
    SystemTime::now() - Duration::from_secs(40 * 86_400) + Duration::from_secs(order)
}

impl Stock<'_> {
    fn check(&mut self, label: &str, found: impl ToString, expected: &str) {
        let found = found.to_string();
        if found == expected {
            println!("ok    {label}: {found}");
        } else {
            println!("WRONG {label}: {found}, expected {expected}");
            self.failed += 1;
        }
    }

    async fn material(&mut self, db: &mut Db, sku: &str, currency: &str) -> Result<i64, Error> {
        Ok(self
            .inventory
            .create_material(
                db,
                &self.scope,
                1,
                &NewItem {
                    sku: sku.into(),
                    title: sku.into(),
                    currency_code: Some(currency.into()),
                    ..Default::default()
                },
                self.unit,
                &MaterialTyping::default(),
            )
            .await?
            .item_id)
    }

    fn request(&self, id: &str, at: SystemTime, lines: Vec<StockLine>) -> PostingRequest {
        PostingRequest {
            request_id: id.into(),
            evidence: "stock rounding proof".into(),
            effective_at: Some(at),
            lines,
            ..Default::default()
        }
    }

    fn line(&self, item: i64, quantity: &str) -> StockLine {
        StockLine {
            item_id: item,
            location_id: Some(self.main),
            quantity: dec(quantity),
            ..Default::default()
        }
    }

    async fn receive(
        &self,
        db: &mut Db,
        id: &str,
        at: SystemTime,
        item: i64,
        quantity: &str,
        total: Option<&str>,
        unit_cost: Option<&str>,
    ) -> Result<bilibi_factory_inventory::MaterialTransaction, bilibi_factory_inventory::Error>
    {
        let mut line = self.line(item, quantity);
        line.extended_cost = total.map(dec);
        line.unit_cost = unit_cost.map(dec);
        let request = self.request(id, at, vec![line]);
        self.inventory
            .record_receipt(db, &self.scope, 1, &request)
            .await
    }

    async fn issue(
        &self,
        db: &mut Db,
        id: &str,
        at: SystemTime,
        item: i64,
        quantity: &str,
    ) -> Result<(), Error> {
        let request = self.request(id, at, vec![self.line(item, quantity)]);
        self.inventory
            .record_consumption(db, &self.scope, 1, &request)
            .await?;
        Ok(())
    }

    /// Cost entries of one item, oldest first.
    async fn entries(&self, db: &Db, item: i64) -> Result<Vec<CostEntry>, Error> {
        let mut entries = self
            .inventory
            .list_cost_entries(
                db,
                &self.scope,
                1,
                &CostEntryFilter {
                    item_id: Some(item),
                    limit: Some(500),
                    ..Default::default()
                },
            )
            .await?;
        entries.sort_by_key(|entry| entry.id);
        Ok(entries)
    }

    /// What the ledger posts for one item when each movement is posted on its
    /// own: it rounds what it is sent to the currency, half away from zero.
    fn ledger(entries: &[CostEntry], places: u32) -> Decimal {
        entries
            .iter()
            .map(|entry| bilibi_locale::round_money(dec(&entry.extended_cost), places))
            .sum()
    }

    /// The two THB balances are saved as 6.6666 together and shown as two 3.33.
    fn check_total(&mut self, label: &str, html: &str) {
        self.check(
            &format!("{label} total THB"),
            html.contains("6.66 THB") && !html.contains("6.67 THB"),
            "true",
        );
    }

    fn value(entries: &[CostEntry]) -> Decimal {
        entries.iter().map(|entry| dec(&entry.extended_cost)).sum()
    }

    fn amounts(entries: &[CostEntry]) -> String {
        entries
            .iter()
            .map(|entry| dec(&entry.extended_cost).normalize().to_string())
            .collect::<Vec<_>>()
            .join(" ")
    }

    async fn show(
        &mut self,
        db: &Db,
        label: &str,
        item: i64,
        places: u32,
        amounts: &str,
    ) -> Result<(), Error> {
        let entries = self.entries(db, item).await?;
        self.check(
            &format!("{label}: movements"),
            Self::amounts(&entries),
            amounts,
        );
        self.check(
            &format!("{label}: stock value less ledger"),
            (Self::value(&entries) - Self::ledger(&entries, places)).normalize(),
            "0",
        );
        Ok(())
    }
}

/// The Closings page of a month as a signed-in browser is sent it, after one
/// event when given.
async fn closings_page(
    db: &mut Db,
    pages: &PageService<Scope, DbError>,
    scope: &Scope,
    token: &str,
    query: &HashMap<String, String>,
    event: Option<&Value>,
) -> Result<String, Error> {
    let path = HashMap::new();
    let mut state = pages
        .0
        .mount(PageRequest {
            db,
            operation: "closings",
            scope: Some(scope),
            path: &path,
            query,
            body: &[],
            framed: false,
        })
        .await?
        .ok_or("closings page is not live")?;
    let mut body = state
        .update(LiveRequest {
            db,
            scope,
            credential: token,
            input: LiveInput::Refresh,
        })
        .await?;
    if let Some(event) = event {
        body = state
            .update(LiveRequest {
                db,
                scope,
                credential: token,
                input: LiveInput::Event(event),
            })
            .await?;
    }
    Ok(body.html.as_str().to_owned())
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
    let origin = "http://localhost:34117";
    std::env::set_var("BILIBI_ENV", "development");
    let app: &'static bilibi_web::App = Box::leak(Box::new(bilibi_web::App::new(&pool, origin)?));
    let modules = bilibi_web::modules()?;
    bilibi_database::seeds::run(db, &modules, app.services.catalog()?, &app.services).await?;
    app.step_up.set_enforced(false);
    app.services
        .get::<Grants>("base/authz.grants")?
        .reconcile(db)
        .await?;
    let login = app
        .user
        .login(
            db,
            "manager@example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await?;
    let scope = app.security.guard(db, &login.token).await?;
    let inventory = app
        .services
        .get::<Inventory>("factory/inventory.inventory")?;

    let unit_id = inventory
        .create_unit(
            db,
            &scope,
            1,
            &NewUnit {
                code: "each".into(),
                name: "Each".into(),
            },
        )
        .await?
        .id;
    let mut locations = Vec::new();
    for code in ["MAIN", "SIDE"] {
        locations.push(
            inventory
                .create_location(
                    db,
                    &scope,
                    1,
                    &NewLocation {
                        code: code.into(),
                        name: code.into(),
                        cost_center: None,
                    },
                )
                .await?
                .id,
        );
    }
    let mut stock = Stock {
        inventory: &inventory,
        scope,
        unit: unit_id,
        main: locations[0],
        side: locations[1],
        failed: 0,
    };

    println!("== Receive 3 for 10.00, then use one at a time");
    for (sku, currency, places, total, amounts) in [
        ("R-MYR", "MYR", 2, "10.00", "10 -3.33 -3.34 -3.33"),
        ("R-JPY", "JPY", 0, "1000", "1000 -333 -334 -333"),
        ("R-KWD", "KWD", 3, "10.000", "10 -3.333 -3.334 -3.333"),
    ] {
        let item = stock.material(db, sku, currency).await?;
        stock
            .receive(db, sku, last_month(1), item, "3", Some(total), None)
            .await?;
        for n in 1..=3 {
            stock
                .issue(db, &format!("{sku}-{n}"), last_month(n + 1), item, "1")
                .await?;
        }
        stock.show(db, currency, item, places, amounts).await?;
    }

    println!("== Three lines of one consumption each draw at the pool left before them");
    let lines = stock.material(db, "LINES", "MYR").await?;
    stock
        .receive(db, "lines", last_month(1), lines, "3", Some("10.00"), None)
        .await?;
    let use_all = stock.request(
        "lines-use",
        last_month(2),
        (0..3).map(|_| stock.line(lines, "1")).collect(),
    );
    stock
        .inventory
        .record_consumption(db, &stock.scope, 1, &use_all)
        .await?;
    stock
        .show(db, "lines", lines, 2, "10 -3.33 -3.34 -3.33")
        .await?;

    println!("== Two receipt lines of 3 x 1.1250 are each worth what a bill line is");
    let bill = stock.material(db, "BILL", "MYR").await?;
    for n in 1..=2 {
        stock
            .receive(
                db,
                &format!("bill-{n}"),
                last_month(n),
                bill,
                "3",
                None,
                Some("1.1250"),
            )
            .await?;
    }
    stock.show(db, "bill", bill, 2, "3.38 3.38").await?;

    println!("== A typed total finer than the currency is refused");
    let typed = stock.material(db, "TYPED", "MYR").await?;
    let refusal = stock
        .receive(db, "typed", last_month(1), typed, "3", Some("3.335"), None)
        .await
        .map(|_| "saved".to_owned())
        .unwrap_or_else(|error| format!("{error:?}"));
    stock.check(
        "typed total 3.335 MYR",
        refusal.contains("Use up to 2 decimal places"),
        "true",
    );

    println!("== A transfer adds up");
    let split = stock.material(db, "SPLIT", "MYR").await?;
    stock
        .receive(db, "split", last_month(1), split, "3", Some("10.00"), None)
        .await?;
    let mut transfer = stock.request("split-move", last_month(2), Vec::new());
    transfer.lines = vec![StockLine {
        item_id: split,
        from_location_id: Some(stock.main),
        to_location_id: Some(stock.side),
        quantity: dec("1"),
        ..Default::default()
    }];
    stock
        .inventory
        .record_transfer(db, &stock.scope, 1, &transfer)
        .await?;
    stock
        .show(db, "transfer", split, 2, "10 -3.33 3.33")
        .await?;

    println!("== A settled total replaces the first one, and closing adjusts nothing");
    let basis = stock.material(db, "BASIS", "MYR").await?;
    let receipt = stock
        .receive(db, "basis", last_month(1), basis, "3", None, Some("1.1250"))
        .await?;
    stock
        .inventory
        .record_cost_basis(
            db,
            &stock.scope,
            1,
            &CostBasisRequest {
                request_id: "basis-settle".into(),
                transaction_entry_id: receipt.entries[0].id,
                unit_cost: Some(dec("1.1150")),
                extended_cost: None,
                evidence: "supplier bill".into(),
                reason: None,
            },
        )
        .await?;
    stock
        .issue(db, "basis-use", last_month(2), basis, "1")
        .await?;
    stock
        .show(db, "basis", basis, 2, "3.38 -0.03 -1.12")
        .await?;

    println!("== One input split over three transform outputs adds up");
    let source = stock.material(db, "SOURCE", "MYR").await?;
    let part = stock.material(db, "PART", "MYR").await?;
    stock
        .receive(
            db,
            "source",
            last_month(1),
            source,
            "3",
            Some("10.00"),
            None,
        )
        .await?;
    let output = || StockLine {
        observation: Observation::Derived,
        ..stock.line(part, "1")
    };
    let mut transform = stock.request("cut", last_month(2), Vec::new());
    transform.inputs = vec![stock.line(source, "3")];
    transform.outputs = vec![output(), output(), output()];
    stock
        .inventory
        .record_transform(db, &stock.scope, 1, &transform, &AUTHORITY)
        .await?;
    stock
        .show(db, "transform input", source, 2, "10 -10")
        .await?;
    stock
        .show(db, "transform outputs", part, 2, "3.33 3.34 3.33")
        .await?;

    println!("== A settlement of a figure booked before the rule moves whole cents, once");
    let old = stock.material(db, "OLD", "SGD").await?;
    // Without its currency in Core's list a movement keeps every place, as one
    // booked before the rule did.
    db.get()
        .await?
        .batch_execute(
            "CREATE TABLE held AS SELECT * FROM currencies WHERE code='SGD';
             DELETE FROM currencies WHERE code='SGD';",
        )
        .await?;
    let receipt = stock
        .receive(db, "old", last_month(1), old, "3", None, Some("1.1250"))
        .await?;
    db.get()
        .await?
        .batch_execute("INSERT INTO currencies SELECT * FROM held; DROP TABLE held;")
        .await?;
    for (id, total, expected) in [
        ("old-near", "3.38", "unchanged"),
        ("old-far", "3.35", "saved"),
        ("old-again", "3.35", "unchanged"),
    ] {
        let outcome = stock
            .inventory
            .record_cost_basis(
                db,
                &stock.scope,
                1,
                &CostBasisRequest {
                    request_id: id.into(),
                    transaction_entry_id: receipt.entries[0].id,
                    unit_cost: None,
                    extended_cost: Some(dec(total)),
                    evidence: "supplier bill".into(),
                    reason: None,
                },
            )
            .await;
        let found = match outcome {
            Ok(_) => "saved".to_owned(),
            Err(error)
                if format!("{error:?}").contains("matches the entry's current cost basis") =>
            {
                "unchanged".to_owned()
            }
            Err(error) => format!("{error:?}"),
        };
        stock.check(&format!("settle to {total}"), found, expected);
    }
    let entries = stock.entries(db, old).await?;
    stock.check("old: movements", Stock::amounts(&entries), "3.375 -0.03");

    println!("== Two balances booked before the rule, each shown as 3.33");
    let held = [
        stock.material(db, "HELD-1", "THB").await?,
        stock.material(db, "HELD-2", "THB").await?,
    ];
    db.get()
        .await?
        .batch_execute(
            "CREATE TABLE held AS SELECT * FROM currencies WHERE code='THB';
             DELETE FROM currencies WHERE code='THB';",
        )
        .await?;
    for (n, item) in held.into_iter().enumerate() {
        stock
            .receive(
                db,
                &format!("held-{n}"),
                last_month(1),
                item,
                "3",
                None,
                Some("1.1111"),
            )
            .await?;
    }
    db.get()
        .await?
        .batch_execute("INSERT INTO currencies SELECT * FROM held; DROP TABLE held;")
        .await?;

    println!("== A back-dated receipt revalues later use in whole cents");
    let back = stock.material(db, "BACK", "MYR").await?;
    stock
        .receive(db, "back-1", last_month(10), back, "3", Some("10.00"), None)
        .await?;
    stock
        .issue(db, "back-use", last_month(20), back, "1")
        .await?;
    stock
        .receive(db, "back-2", last_month(5), back, "3", Some("11.00"), None)
        .await?;
    stock
        .show(db, "back-dated", back, 2, "10 -3.33 11 -0.17")
        .await?;

    println!("== Closing the month");
    let effective = stock.entries(db, bill).await?[0].effective_date.clone();
    let (year, month) = (effective[..4].parse()?, effective[5..7].parse()?);
    let preview = inventory
        .preview_period_closing(db, &stock.scope, 1, year, month)
        .await?;
    stock.check("adjustments at closing", preview.adjustments.len(), "0");
    for total in &preview.totals {
        let lines: Decimal = preview
            .lines
            .iter()
            .filter(|line| line.currency_code == total.currency_code)
            .map(|line| dec(&line.closing_value))
            .sum();
        stock.check(
            &format!("closing total {}", total.currency_code),
            (dec(&total.closing_value) - lines).normalize(),
            "0",
        );
    }
    let pages = app
        .services
        .get::<PageService<Scope, DbError>>("factory/inventory.pages")?;
    let period = HashMap::from([
        ("year".to_owned(), year.to_string()),
        ("month".to_owned(), month.to_string()),
    ]);
    let html = closings_page(db, &pages, &stock.scope, &login.token, &period, None).await?;
    stock.check_total("preview", &html);
    let confirm = json!({"type": "open_close_modal"});
    let html = closings_page(
        db,
        &pages,
        &stock.scope,
        &login.token,
        &period,
        Some(&confirm),
    )
    .await?;
    stock.check(
        "close dialog total THB",
        html.contains("closing value ") && !html.contains("6.67 THB"),
        "true",
    );
    inventory
        .close_period(
            db,
            &stock.scope,
            1,
            &ClosePeriodRequest {
                request_id: "close".into(),
                period_year: year,
                period_month: month,
                preview_digest: preview.preview_digest.clone(),
                note: None,
            },
        )
        .await?;
    println!("closed {year}-{month:02}");
    let html = closings_page(db, &pages, &stock.scope, &login.token, &period, None).await?;
    stock.check_total("saved run", &html);

    if stock.failed > 0 {
        return Err(format!("{} unexpected figure(s)", stock.failed).into());
    }
    Ok(())
}
