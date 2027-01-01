//! Drives Stock and Lots through the page service: a location, a receipt that
//! creates a lot, a transfer, an issue, a count, then the issue that depletes
//! the lot. The same contracts serve the buttons and the agent door.
use bilibi_agent_api::{page::PageContracts, Registry};
use bilibi_authz::{
    grants::Grants, CapabilityDefinition, RoleDefinition, VocabularyContribution, VOCABULARY,
};
use bilibi_database::page_write::{self, Event};
use bilibi_factory_inventory::{Inventory, MaterialTyping, NewItem, NewUnit};
use bilibi_tenancy::Scope;
use bilibi_ui::page::{LiveInput, LiveRequest, LiveState, PageRequest, PageService};
use serde_json::{json, Value};
use std::collections::HashMap;

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();
bilibi_walkthrough_fixture::inventory::submit! { bilibi_walkthrough_fixture::registry::Contribution::new(VOCABULARY,"factory.stock.roles",bilibi_walkthrough_fixture::registry::Provenance {module:"base/authz",source:file!(),line:line!()}, &VocabularyContribution {
    domains:&[],verbs:&[],capabilities:&[] as &[CapabilityDefinition],system_principals:&[],
    roles:&[
        RoleDefinition {code:"manager",name:"manager",description:"Walkthrough fixture role",grant_all:false,capabilities:&["factory.inventory.configuration.view","factory.inventory.configuration.manage", "factory.inventory.valuation.manage", "factory.inventory.catalog.manage", "factory.inventory.stock.post", "factory.inventory.valuation.view","commerce.inventory.item.create","commerce.inventory.item.list","commerce.inventory.item.view"]},
        RoleDefinition {code:"viewer",name:"viewer",description:"Walkthrough fixture role",grant_all:false,capabilities:&["factory.inventory.configuration.view","commerce.inventory.item.list","commerce.inventory.item.view"]},
    ],
}) }

const PAGES: &str = "factory/inventory.pages";
type Error = Box<dyn std::error::Error>;
type State = Box<dyn LiveState<Scope, bilibi_database::Error>>;

struct Actor {
    scope: Scope,
    token: String,
}

fn verify(label: &str, yes: bool) -> Result<(), Error> {
    if !yes {
        return Err(format!("{label}: unexpected result").into());
    }
    println!("{label}: verified");
    Ok(())
}

fn has(label: &str, html: &str, needle: &str) -> Result<(), Error> {
    if !html.contains(needle) {
        let start = html.find("posting-error-alert").unwrap_or(0);
        let end = (start + 700).min(html.len());
        return Err(format!("{label}: missing {needle}\n{}", &html[start..end]).into());
    }
    println!("{label}: verified");
    Ok(())
}

async fn actor(
    db: &mut bilibi_database::Db,
    app: &bilibi_web::App,
    email: &str,
) -> Result<Actor, Error> {
    let login = app
        .user
        .login(db, email, bilibi_walkthrough_fixture::PASSWORD)
        .await?;
    let token = login.token.clone();
    Ok(Actor {
        scope: app.security.guard(db, &token).await?,
        token,
    })
}

async fn mount(
    db: &mut bilibi_database::Db,
    page: &PageService<Scope, bilibi_database::Error>,
    who: &Actor,
    operation: &'static str,
    path: HashMap<String, String>,
) -> Result<State, Error> {
    Ok(page
        .0
        .mount(PageRequest {
            db,
            operation,
            scope: Some(&who.scope),
            path: &path,
            query: &HashMap::new(),
            body: &[],
            framed: false,
        })
        .await?
        .ok_or("page not live")?)
}

async fn fire(
    db: &mut bilibi_database::Db,
    app: &bilibi_web::App,
    state: &mut State,
    who: &Actor,
    payload: Value,
) -> Result<String, Error> {
    let name = payload["type"].as_str().unwrap_or("").to_owned();
    let contracts = app
        .services
        .get::<PageContracts>(bilibi_agent_api::page::SERVICE)?;
    let event = Event {
        service: PAGES,
        permit: contracts.permit(PAGES, &name),
        name,
    };
    let body = page_write::during(event, async {
        state
            .update(LiveRequest {
                db,
                scope: &who.scope,
                credential: &who.token,
                input: LiveInput::Event(&payload),
            })
            .await
    })
    .await?;
    Ok(body.html)
}

fn form(event: &str, name: &str, fields: &[(&str, &str)]) -> Value {
    let mut payload = json!({"type": event});
    for (key, value) in fields {
        payload[format!("{name}[{key}]")] = json!(value);
    }
    payload
}

async fn stock_is(
    inventory: &Inventory,
    db: &mut bilibi_database::Db,
    scope: &Scope,
    company: i64,
    item: i64,
    location: i64,
    quantity: &str,
) -> Result<bool, Error> {
    let position = inventory
        .get_stock_position(db, scope, company, item, location)
        .await?;
    Ok(inventory
        .same_quantity(db, scope, company, &position.quantity, quantity)
        .await?)
}

async fn identity_at(
    inventory: &Inventory,
    db: &mut bilibi_database::Db,
    scope: &Scope,
    company: i64,
    identity: i64,
    location: i64,
    quantity: &str,
) -> Result<bool, Error> {
    let positions = inventory
        .get_identity_positions(db, scope, company, identity)
        .await?;
    let Some(position) = positions
        .iter()
        .find(|position| position.location.id == location)
    else {
        return Ok(false);
    };
    Ok(positions.len() == 1
        && inventory
            .same_quantity(db, scope, company, &position.quantity, quantity)
            .await?)
}

#[tokio::main]
async fn main() -> Result<(), Error> {
    if std::env::var("BILIBI_FACTORY_FIXTURE").as_deref() != Ok("disposable") {
        return Err("set BILIBI_FACTORY_FIXTURE=disposable".into());
    }
    let origin = std::env::var("APP_ORIGIN").unwrap_or_else(|_| "http://localhost:35596".into());
    let pool = bilibi_database_pool::pool(&std::env::var("DATABASE_URL")?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    bilibi_walkthrough_fixture::install(db).await?;
    db.get().await?.batch_execute(
        "INSERT INTO persons(id,tenant_id,name,code,kind,email) VALUES(4,1,'Lee Viewer','factory_viewer','human','lee@example.test') ON CONFLICT DO NOTHING;
         UPDATE users SET person_id=4 WHERE tenant_id=1 AND id=2 AND person_id IS NULL;
         INSERT INTO user_desks(tenant_id,user_id,company_id) SELECT 1,id,1 FROM users WHERE tenant_id=1 AND id=2 ON CONFLICT DO NOTHING;",
    ).await?;
    let app = bilibi_web::App::new(&pool, &origin)?;
    let modules = bilibi_web::modules()?;
    bilibi_database::seeds::run(db, &modules, app.services.catalog()?, &app.services).await?;
    app.step_up.set_enforced(false);
    app.services
        .get::<Grants>("base/authz.grants")?
        .reconcile(db)
        .await?;
    let inventory = app
        .services
        .get::<Inventory>(bilibi_factory_inventory::SERVICE)?;
    let pages = app
        .services
        .get::<PageService<Scope, bilibi_database::Error>>(PAGES)?;
    let registry = app.services.get::<Registry>("base/agent_api.registry")?;
    let manager = actor(db, &app, "manager@example.test").await?;
    let viewer = actor(db, &app, "viewer@example.test").await?;
    let company = manager
        .scope
        .current_company()
        .ok_or("manager company")?
        .get();
    let unit_row = inventory
        .create_unit(
            db,
            &manager.scope,
            company,
            &NewUnit {
                code: "kg".into(),
                name: "Kilogram".into(),
            },
        )
        .await?;
    let item = inventory
        .create_item(
            db,
            &manager.scope,
            company,
            &NewItem {
                sku: "RM-STOCK".into(),
                title: "Stocked material".into(),
                status: Some("active".into()),
                currency_code: Some("MYR".into()),
                ..Default::default()
            },
        )
        .await?;
    inventory
        .register_material(
            db,
            &manager.scope,
            company,
            item.id,
            unit_row.id,
            &MaterialTyping::default(),
        )
        .await?;

    let mut stock = mount(db, &pages, &manager, "stock", HashMap::new()).await?;
    let bare = stock
        .update(LiveRequest {
            db,
            scope: &manager.scope,
            credential: &manager.token,
            input: LiveInput::Refresh,
        })
        .await?
        .html;
    verify(
        "an empty stock list can add a location",
        bare.contains("open_location"),
    )?;
    verify(
        "an empty stock list cannot move stock",
        !bare.contains("open_receipt")
            && !bare.contains("open_issue")
            && !bare.contains("open_count")
            && !bare.contains("open_transfer"),
    )?;
    let refused = fire(
        db,
        &app,
        &mut stock,
        &manager,
        json!({"type": "open_receipt"}),
    )
    .await?;
    has("a receipt needs a location", &refused, "Choose a location.")?;
    verify(
        "the receipt form stayed closed",
        !refused.contains("record_receipt"),
    )?;
    fire(
        db,
        &app,
        &mut stock,
        &manager,
        json!({"type": "open_location"}),
    )
    .await?;
    let created = fire(
        db,
        &app,
        &mut stock,
        &manager,
        form(
            "create_location",
            "location",
            &[("code", "BIN-A"), ("name", "Bin A")],
        ),
    )
    .await?;
    has(
        "location created from the stock page",
        &created,
        "Location added.",
    )?;
    verify(
        "one location can receive, issue and count",
        created.contains("open_receipt")
            && created.contains("open_issue")
            && created.contains("open_count"),
    )?;
    verify(
        "one location cannot transfer",
        !created.contains("open_transfer"),
    )?;
    let no_transfer = fire(
        db,
        &app,
        &mut stock,
        &manager,
        json!({"type": "open_transfer"}),
    )
    .await?;
    has(
        "a transfer needs two locations",
        &no_transfer,
        "Choose a location.",
    )?;
    verify(
        "the transfer form stayed closed",
        !no_transfer.contains("record_transfer"),
    )?;
    fire(
        db,
        &app,
        &mut stock,
        &manager,
        json!({"type": "open_location"}),
    )
    .await?;
    let two = fire(
        db,
        &app,
        &mut stock,
        &manager,
        form(
            "create_location",
            "location",
            &[("code", "BIN-B"), ("name", "Bin B")],
        ),
    )
    .await?;
    has("two locations can transfer", &two, "open_transfer")?;
    let locations = inventory
        .list_locations(db, &manager.scope, company, None)
        .await?;
    let bin_a_id = locations
        .iter()
        .find(|row| row.code == "BIN-A")
        .ok_or("bin A")?
        .id;
    let bin_b_id = locations
        .iter()
        .find(|row| row.code == "BIN-B")
        .ok_or("bin B")?
        .id;
    let bin_a = bin_a_id.to_string();
    let bin_b = bin_b_id.to_string();
    let item_id = item.id.to_string();

    let receipt_form = fire(
        db,
        &app,
        &mut stock,
        &manager,
        json!({"type": "open_receipt"}),
    )
    .await?;
    verify(
        "a receipt form has no weigh ticket",
        !receipt_form.contains("Weigh ticket")
            && !receipt_form.contains("supplier_declared")
            && !receipt_form.contains("weighing_point"),
    )?;
    let received = fire(
        db,
        &app,
        &mut stock,
        &manager,
        form(
            "record_receipt",
            "posting",
            &[
                ("item_id", item_id.as_str()),
                ("location_id", bin_a.as_str()),
                ("quantity", "10"),
                ("evidence", "PO-1"),
                ("identity_kind", "lot"),
                ("identity_code", "LOT-A"),
                ("observation", "measured"),
                ("unit_cost", "2"),
            ],
        ),
    )
    .await?;
    has(
        "receipt recorded from the stock page",
        &received,
        "Receipt recorded.",
    )?;
    has("receipt appears on the stock list", &received, "Receipt")?;
    let identities = inventory
        .list_identities(
            db,
            &manager.scope,
            company,
            Some(item.id),
            Some("lot"),
            None,
            None,
        )
        .await?;
    let lot = identities
        .iter()
        .find(|row| row.identity.code == "LOT-A")
        .ok_or("lot")?;
    verify(
        "receipt leaves the lot available",
        lot.status == "available",
    )?;
    let lot_id = lot.identity.id;
    let receipt = inventory
        .list_transactions(
            db,
            &manager.scope,
            company,
            Some(item.id),
            Some("receipt"),
            None,
        )
        .await?
        .into_iter()
        .next()
        .ok_or("receipt transaction")?;
    verify(
        "a page receipt stores no weigh ticket",
        receipt.receipt_measurement.is_none(),
    )?;

    fire(
        db,
        &app,
        &mut stock,
        &manager,
        json!({"type": "open_transfer"}),
    )
    .await?;
    let moved = fire(
        db,
        &app,
        &mut stock,
        &manager,
        form(
            "record_transfer",
            "posting",
            &[
                ("item_id", item_id.as_str()),
                ("from_location_id", bin_a.as_str()),
                ("to_location_id", bin_b.as_str()),
                ("identity_id", &lot_id.to_string()),
                ("quantity", "10"),
                ("evidence", "MOVE-1"),
                ("observation", "declared"),
            ],
        ),
    )
    .await?;
    has(
        "transfer recorded from the stock page",
        &moved,
        "Transfer recorded.",
    )?;
    let transfer_id = inventory
        .list_transactions(
            db,
            &manager.scope,
            company,
            Some(item.id),
            Some("transfer"),
            None,
        )
        .await?
        .into_iter()
        .next()
        .ok_or("transfer transaction")?
        .id;
    let mut transfer_page = mount(
        db,
        &pages,
        &manager,
        "movement",
        HashMap::from([("id".into(), transfer_id.to_string())]),
    )
    .await?;
    fire(
        db,
        &app,
        &mut transfer_page,
        &manager,
        json!({"type": "open_count"}),
    )
    .await?;
    let inbound = fire(
        db,
        &app,
        &mut transfer_page,
        &manager,
        form(
            "record_count",
            "posting",
            &[
                ("counted_quantity", "10"),
                ("reason", "Destination still holds the transfer"),
                ("evidence", "COUNT-PRESET"),
            ],
        ),
    )
    .await?;
    has(
        "a count from a transfer uses the destination, not the empty source",
        &inbound,
        "Nothing to record",
    )?;
    verify(
        "the transfer source stays empty",
        stock_is(
            &inventory,
            db,
            &manager.scope,
            company,
            item.id,
            bin_a_id,
            "0",
        )
        .await?,
    )?;
    verify(
        "the transfer destination still holds ten",
        stock_is(
            &inventory,
            db,
            &manager.scope,
            company,
            item.id,
            bin_b_id,
            "10",
        )
        .await?,
    )?;

    fire(
        db,
        &app,
        &mut stock,
        &manager,
        json!({"type": "open_issue"}),
    )
    .await?;
    let issued = fire(
        db,
        &app,
        &mut stock,
        &manager,
        form(
            "record_consumption",
            "posting",
            &[
                ("item_id", item_id.as_str()),
                ("location_id", bin_b.as_str()),
                ("identity_id", &lot_id.to_string()),
                ("quantity", "4"),
                ("evidence", "ISSUE-1"),
                ("observation", "declared"),
            ],
        ),
    )
    .await?;
    has(
        "issue recorded from the stock page",
        &issued,
        "Issue recorded.",
    )?;
    let issue_id = inventory
        .list_transactions(
            db,
            &manager.scope,
            company,
            Some(item.id),
            Some("consumption"),
            None,
        )
        .await?
        .into_iter()
        .next()
        .ok_or("issue transaction")?
        .id;
    let mut issue_page = mount(
        db,
        &pages,
        &manager,
        "movement",
        HashMap::from([("id".into(), issue_id.to_string())]),
    )
    .await?;
    fire(
        db,
        &app,
        &mut issue_page,
        &manager,
        json!({"type": "open_count"}),
    )
    .await?;
    let drawn_from = fire(
        db,
        &app,
        &mut issue_page,
        &manager,
        form(
            "record_count",
            "posting",
            &[
                ("counted_quantity", "6"),
                ("reason", "The issue preset is the location stock left"),
                ("evidence", "COUNT-DRAW"),
            ],
        ),
    )
    .await?;
    has(
        "a count from an issue uses the location that was drawn",
        &drawn_from,
        "Nothing to record",
    )?;
    verify(
        "the issue left six on the lot",
        identity_at(
            &inventory,
            db,
            &manager.scope,
            company,
            lot_id,
            bin_b_id,
            "6",
        )
        .await?,
    )?;

    let mut movement = mount(
        db,
        &pages,
        &manager,
        "movement",
        HashMap::from([("id".into(), receipt.id.to_string())]),
    )
    .await?;
    fire(
        db,
        &app,
        &mut movement,
        &manager,
        json!({"type": "open_count"}),
    )
    .await?;
    let same = fire(
        db,
        &app,
        &mut movement,
        &manager,
        form(
            "record_count",
            "posting",
            &[
                ("item_id", item_id.as_str()),
                ("location_id", bin_b.as_str()),
                ("identity_id", &lot_id.to_string()),
                ("counted_quantity", "6"),
                ("corrects_transaction_id", &receipt.id.to_string()),
                ("reason", "Matches the book"),
                ("evidence", "COUNT-0"),
            ],
        ),
    )
    .await?;
    has(
        "a count that matches the book records nothing",
        &same,
        "Nothing to record",
    )?;

    let counted = fire(
        db,
        &app,
        &mut movement,
        &manager,
        form(
            "record_count",
            "posting",
            &[
                ("item_id", item_id.as_str()),
                ("location_id", bin_b.as_str()),
                ("identity_id", &lot_id.to_string()),
                ("counted_quantity", "5"),
                ("corrects_transaction_id", &receipt.id.to_string()),
                ("reason", "One kilogram short"),
                ("evidence", "COUNT-1"),
            ],
        ),
    )
    .await?;
    has(
        "count recorded from the movement page",
        &counted,
        "Count recorded.",
    )?;

    let mut lots = mount(db, &pages, &manager, "lots", HashMap::new()).await?;
    let listed = lots
        .update(LiveRequest {
            db,
            scope: &manager.scope,
            credential: &manager.token,
            input: LiveInput::Refresh,
        })
        .await?;
    has("lots list shows the available lot", &listed.html, "LOT-A")?;
    has("lots list shows available", &listed.html, "Available")?;

    let mut lot_page = mount(
        db,
        &pages,
        &manager,
        "lot",
        HashMap::from([("id".into(), lot_id.to_string())]),
    )
    .await?;
    let open_lot = lot_page
        .update(LiveRequest {
            db,
            scope: &manager.scope,
            credential: &manager.token,
            input: LiveInput::Refresh,
        })
        .await?;
    has("lot page shows available", &open_lot.html, "Available")?;
    fire(
        db,
        &app,
        &mut lot_page,
        &manager,
        json!({"type": "open_issue"}),
    )
    .await?;
    let depleted = fire(
        db,
        &app,
        &mut lot_page,
        &manager,
        form(
            "record_consumption",
            "posting",
            &[
                ("item_id", item_id.as_str()),
                ("location_id", bin_b.as_str()),
                ("identity_id", &lot_id.to_string()),
                ("quantity", "5"),
                ("evidence", "ISSUE-2"),
                ("observation", "declared"),
            ],
        ),
    )
    .await?;
    has(
        "issuing the remainder depletes the lot",
        &depleted,
        "Depleted",
    )?;
    let after = inventory
        .list_identities(
            db,
            &manager.scope,
            company,
            Some(item.id),
            Some("lot"),
            Some("depleted"),
            None,
        )
        .await?;
    verify(
        "identity list status is depleted",
        after
            .iter()
            .any(|row| row.identity.id == lot_id && row.status == "depleted"),
    )?;
    let agent = registry
        .read(
            db,
            &manager.scope,
            "factory.inventory.identity.list",
            &json!({"company_id": company, "status": "depleted"}),
        )
        .await?;
    verify(
        "agent identity.list sees the depleted lot",
        agent["result"].as_array().is_some_and(|rows| {
            rows.iter()
                .any(|row| row["code"] == "LOT-A" && row["status"] == "depleted")
        }),
    )?;

    fire(
        db,
        &app,
        &mut stock,
        &manager,
        json!({"type": "open_receipt"}),
    )
    .await?;
    let unidentified = fire(
        db,
        &app,
        &mut stock,
        &manager,
        form(
            "record_receipt",
            "posting",
            &[
                ("item_id", item_id.as_str()),
                ("location_id", bin_a.as_str()),
                ("quantity", "10"),
                ("evidence", "POOL-U"),
                ("identity_kind", "lot"),
                ("observation", "measured"),
            ],
        ),
    )
    .await?;
    has(
        "unidentified receipt recorded from the stock page",
        &unidentified,
        "Receipt recorded.",
    )?;
    let pool_receipt_id = inventory
        .list_transactions(
            db,
            &manager.scope,
            company,
            Some(item.id),
            Some("receipt"),
            None,
        )
        .await?
        .into_iter()
        .next()
        .ok_or("unidentified receipt")?
        .id
        .to_string();
    fire(
        db,
        &app,
        &mut stock,
        &manager,
        json!({"type": "open_receipt"}),
    )
    .await?;
    let pooled = fire(
        db,
        &app,
        &mut stock,
        &manager,
        form(
            "record_receipt",
            "posting",
            &[
                ("item_id", item_id.as_str()),
                ("location_id", bin_a.as_str()),
                ("quantity", "10"),
                ("evidence", "POOL-L"),
                ("identity_kind", "lot"),
                ("identity_code", "LOT-POOL"),
                ("observation", "measured"),
            ],
        ),
    )
    .await?;
    has(
        "lot receipt beside unidentified stock",
        &pooled,
        "Receipt recorded.",
    )?;
    let pool_lot = inventory
        .list_identities(
            db,
            &manager.scope,
            company,
            Some(item.id),
            Some("lot"),
            None,
            None,
        )
        .await?
        .into_iter()
        .find(|row| row.identity.code == "LOT-POOL")
        .ok_or("pool lot")?;
    fire(
        db,
        &app,
        &mut stock,
        &manager,
        json!({"type": "open_count"}),
    )
    .await?;
    let refreshed = fire(
        db,
        &app,
        &mut stock,
        &manager,
        form(
            "record_count",
            "posting",
            &[
                ("item_id", item_id.as_str()),
                ("location_id", bin_a.as_str()),
                ("counted_quantity", "10"),
                ("corrects_transaction_id", pool_receipt_id.as_str()),
                ("reason", "Show the unidentified book"),
                ("evidence", "COUNT-POOL"),
                ("refresh", "1"),
            ],
        ),
    )
    .await?;
    verify(
        "a blank lot shows the unidentified book, not the location total",
        refreshed.contains("Counted quantity")
            && !refreshed.contains("20 kg")
            && !refreshed.contains("posting-error-alert"),
    )?;
    let matched_pool = fire(
        db,
        &app,
        &mut stock,
        &manager,
        form(
            "record_count",
            "posting",
            &[
                ("item_id", item_id.as_str()),
                ("location_id", bin_a.as_str()),
                ("counted_quantity", "10"),
                ("corrects_transaction_id", pool_receipt_id.as_str()),
                ("reason", "Unidentified pile is already ten"),
                ("evidence", "COUNT-POOL"),
            ],
        ),
    )
    .await?;
    has(
        "counting the unidentified pile records nothing",
        &matched_pool,
        "Nothing to record",
    )?;
    verify(
        "the blank count leaves both piles in place",
        stock_is(
            &inventory,
            db,
            &manager.scope,
            company,
            item.id,
            bin_a_id,
            "20",
        )
        .await?
            && identity_at(
                &inventory,
                db,
                &manager.scope,
                company,
                pool_lot.identity.id,
                bin_a_id,
                "10",
            )
            .await?,
    )?;
    let pool_draw = fire(
        db,
        &app,
        &mut stock,
        &manager,
        form(
            "record_count",
            "posting",
            &[
                ("item_id", item_id.as_str()),
                ("location_id", bin_a.as_str()),
                ("counted_quantity", "5"),
                ("corrects_transaction_id", pool_receipt_id.as_str()),
                ("reason", "Unidentified pile is five short"),
                ("evidence", "COUNT-POOL-DRAW"),
            ],
        ),
    )
    .await?;
    has(
        "a blank lot can draw the unidentified pool",
        &pool_draw,
        "Count recorded.",
    )?;
    verify(
        "the draw comes off unidentified stock and leaves the lot",
        stock_is(
            &inventory,
            db,
            &manager.scope,
            company,
            item.id,
            bin_a_id,
            "15",
        )
        .await?
            && identity_at(
                &inventory,
                db,
                &manager.scope,
                company,
                pool_lot.identity.id,
                bin_a_id,
                "10",
            )
            .await?,
    )?;
    let pool_count = inventory
        .list_transactions(
            db,
            &manager.scope,
            company,
            Some(item.id),
            Some("count"),
            None,
        )
        .await?
        .into_iter()
        .next()
        .ok_or("pool count")?;
    let pool_line = pool_count
        .entries
        .iter()
        .find(|entry| entry.role == "stock")
        .ok_or("pool count line")?;
    verify(
        "the blank count line cites no lot",
        pool_line.identity_id.is_none()
            && pool_line.location_id == Some(bin_a_id)
            && inventory
                .same_quantity(
                    db,
                    &manager.scope,
                    company,
                    &pool_line.native_quantity,
                    "-5",
                )
                .await?,
    )?;

    // Phone card checks: item leads, quantities/totals stay visible, matching location code/name never repeats.
    fire(
        db,
        &app,
        &mut stock,
        &manager,
        json!({"type": "open_location"}),
    )
    .await?;
    fire(
        db,
        &app,
        &mut stock,
        &manager,
        form(
            "create_location",
            "location",
            &[("code", "STORE"), ("name", "STORE")],
        ),
    )
    .await?;
    let store_id = inventory
        .list_locations(db, &manager.scope, company, None)
        .await?
        .into_iter()
        .find(|row| row.code == "STORE")
        .ok_or("STORE location")?
        .id;
    fire(
        db,
        &app,
        &mut stock,
        &manager,
        json!({"type": "open_receipt"}),
    )
    .await?;
    let stock_cards_html = fire(
        db,
        &app,
        &mut stock,
        &manager,
        form(
            "record_receipt",
            "posting",
            &[
                ("item_id", item_id.as_str()),
                ("location_id", &store_id.to_string()),
                ("quantity", "3"),
                ("evidence", "PO-STORE"),
                ("observation", "measured"),
                ("unit_cost", "5"),
            ],
        ),
    )
    .await?;
    verify(
        "stock phone cards lead with item, show quantity and direction, and do not repeat STORE",
        stock_cards_html.contains("id=\"stock-table-head-item\"")
            && stock_cards_html.contains("data-phone-role=\"name\"")
            && stock_cards_html.contains("+3 kg")
            && stock_cards_html.contains("To STORE")
            && !stock_cards_html.contains("STORE · STORE")
            && stock_cards_html.contains("BIN-A · Bin A → BIN-B · Bin B")
            && stock_cards_html.contains("From BIN-B · Bin B"),
    )?;
    let store_tx_id = inventory
        .list_transactions(
            db,
            &manager.scope,
            company,
            Some(item.id),
            Some("receipt"),
            None,
        )
        .await?
        .into_iter()
        .next()
        .ok_or("store receipt")?
        .id;
    let mut store_movement = mount(
        db,
        &pages,
        &manager,
        "movement",
        HashMap::from([("id".into(), store_tx_id.to_string())]),
    )
    .await?;
    let movement_html = store_movement
        .update(LiveRequest {
            db,
            scope: &manager.scope,
            credential: &manager.token,
            input: LiveInput::Refresh,
        })
        .await?
        .html;
    verify(
        "movement detail phone cards lead with material, keep quantity, and omit dead customize notch",
        movement_html.contains("data-phone-label=\"Quantity\"")
            && movement_html.contains("+3 kg")
            && !movement_html.contains("STORE · STORE")
            && !movement_html.contains("movement-entries-table-customize"),
    )?;
    // Add a second receipt at a distinct rate so the weighted average unit cost
    // has a repeating decimal and location splits have fractional cents.
    let _ = fire(
        db,
        &app,
        &mut stock,
        &manager,
        json!({"type": "open_receipt"}),
    )
    .await?;
    let frac_receipt = fire(
        db,
        &app,
        &mut stock,
        &manager,
        form(
            "record_receipt",
            "posting",
            &[
                ("item_id", item_id.as_str()),
                ("location_id", &store_id.to_string()),
                ("quantity", "5"),
                ("evidence", "PO-FRAC"),
                ("observation", "measured"),
                ("unit_cost", "7"),
            ],
        ),
    )
    .await?;
    has(
        "second receipt recorded from the stock page",
        &frac_receipt,
        "Receipt recorded.",
    )?;
    let mut val_page = mount(db, &pages, &manager, "valuation", HashMap::new()).await?;
    let val_html = val_page
        .update(LiveRequest {
            db,
            scope: &manager.scope,
            credential: &manager.token,
            input: LiveInput::Refresh,
        })
        .await?
        .html;
    verify(
        "valuation phone cards keep on-hand quantity and total value visible",
        val_html.contains("data-phone-label=\"On hand\"")
            && val_html.contains("data-phone-label=\"Total value\""),
    )?;
    let val_detail_html = fire(
        db,
        &app,
        &mut val_page,
        &manager,
        json!({"type": "inspect_material", "id": item.id.to_string()}),
    )
    .await?;
    let myr_parts: Vec<&str> = val_detail_html.split(" MYR").collect();
    let bad_money_decimals = myr_parts.windows(2).any(|pair| {
        let token = pair[0]
            .rsplit(|c: char| !c.is_ascii_digit() && c != '.' && c != ',')
            .next()
            .unwrap_or("");
        let is_unit_cost = pair[1].starts_with(" / ");
        match token.split_once('.') {
            Some((_, frac)) if is_unit_cost => frac.len() < 2 || frac.len() > 4,
            Some((_, frac)) => frac.len() != 2,
            None => !token.is_empty(),
        }
    });
    // The receipts join the open-period WACD pool, which revalues the earlier
    // same-day movements: 23 kg on hand worth 48.37 MYR at 2.103 MYR / kg,
    // split 31.55 MYR over BIN-A's 15 kg and 16.82 MYR over STORE's 8 kg.
    verify(
        "valuation detail formats money at currency places and caps unit cost to 4 decimals",
        val_detail_html.contains("2.103 MYR / kg")
            && val_detail_html.contains("48.37 MYR")
            && val_detail_html.contains("31.55 MYR")
            && val_detail_html.contains("16.82 MYR")
            && val_detail_html.contains(".00 MYR")
            && !bad_money_decimals,
    )?;

    let mut viewer_stock = mount(db, &pages, &viewer, "stock", HashMap::new()).await?;
    let viewer_html = viewer_stock
        .update(LiveRequest {
            db,
            scope: &viewer.scope,
            credential: &viewer.token,
            input: LiveInput::Refresh,
        })
        .await?
        .html;
    verify(
        "a viewer has no receive button",
        !viewer_html.contains("open_receipt"),
    )?;
    let denied = fire(
        db,
        &app,
        &mut viewer_stock,
        &viewer,
        json!({"type": "open_receipt"}),
    )
    .await?;
    has(
        "a viewer cannot open a receipt",
        &denied,
        "do not have permission",
    )?;

    // Desks decide which companies the lists show, whatever the role allows.
    db.get()
        .await?
        .execute(
            "DELETE FROM user_desks WHERE tenant_id=1 AND user_id=1",
            &[],
        )
        .await?;
    let undesked = actor(db, &app, "manager@example.test").await?;
    verify(
        "the manager can sign in with no desk",
        undesked.scope.current_company().is_none(),
    )?;
    for operation in ["stock", "lots", "materials", "units", "valuation"] {
        let opened = mount(db, &pages, &undesked, operation, HashMap::new()).await;
        verify(
            &format!("{operation} without a desk answers the host's no-desk notice"),
            matches!(
                opened
                    .err()
                    .and_then(|e| e.downcast::<bilibi_database::Error>().ok())
                    .as_deref(),
                Some(bilibi_database::Error::Unauthorized)
            ),
        )?;
    }
    for (desk, sql, listed) in [
        (
            "a desk in company 002 only",
            "INSERT INTO user_desks(tenant_id,user_id,company_id) VALUES(1,1,2)",
            false,
        ),
        (
            "All desks",
            "UPDATE users SET all_desks=true WHERE tenant_id=1 AND id=1",
            true,
        ),
    ] {
        db.get().await?.execute(sql, &[]).await?;
        let who = actor(db, &app, "manager@example.test").await?;
        for (operation, record) in [("lots", "LOT-A"), ("materials", "RM-STOCK")] {
            let mut page = mount(db, &pages, &who, operation, HashMap::new()).await?;
            let html = page
                .update(LiveRequest {
                    db,
                    scope: &who.scope,
                    credential: &who.token,
                    input: LiveInput::Params(&HashMap::from([("company".into(), String::new())])),
                })
                .await?
                .html;
            verify(
                &format!("{operation} for every company with {desk}: company 001 listed {listed}"),
                html.contains(&format!("{operation}-table")) && html.contains(record) == listed,
            )?;
        }
    }

    println!("stock and lot pages: verified");
    if let Ok(bind) = std::env::var("BIND_ADDR") {
        let listener = tokio::net::TcpListener::bind(bind).await?;
        println!("Stock and Lots pages at {origin}");
        axum::serve(listener, bilibi_web::staff_router(app)).await?;
    }
    Ok(())
}
