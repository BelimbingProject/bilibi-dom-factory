//! End-to-end executable proof for Weighted Average Date (WACD) inventory
//! valuation, inflow cost-basis settlements, sequential monthly closings and
//! recalculations, agent-operation parity, `PageContracts` bindings, role
//! permissions, company isolation and PostgreSQL append-only triggers.
//!
//! Run on an empty disposable PostgreSQL 18 database with
//! `BILIBI_FACTORY_FIXTURE=disposable`. Exits nonzero on any mismatch.
use bilibi_agent_api::{
    page::{Call, PageContracts},
    plans::{PlanAuthority, PlanIdentity, PlannedOperation, Plans},
    Registry,
};
use bilibi_authz::{
    grants::Grants, CapabilityDefinition, RoleDefinition, VocabularyContribution, VOCABULARY,
};
use bilibi_factory_inventory::{
    ClosePeriodRequest, CostBasisRequest, CostEntryFilter, CostEntryKind, Decimal,
    Error as InvError, Inventory, ItemUpdate, Map, MaterialTyping, NewItem, NewLocation, NewUnit,
    Observation, PostingAuthority, PostingRequest, StockLine, POSTING_AUTHORITIES,
};
use bilibi_tenancy::{ProofFuture, Scope};
use bilibi_ui::page::{LiveBody, LiveInput, LiveRequest, LiveState, PageRequest, PageService};
use bilibi_walkthrough_fixture::registry::{Contribution, Provenance};
use serde_json::json;
use std::{
    collections::HashMap,
    str::FromStr,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio_postgres::Transaction;

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

static AUTHORITY: PostingAuthority = PostingAuthority::declare("factory/inventory");
bilibi_walkthrough_fixture::inventory::submit! {
    Contribution::new(
        POSTING_AUTHORITIES,
        "factory/inventory",
        Provenance { module: "factory/inventory", source: file!(), line: line!() },
        &AUTHORITY,
    )
}

bilibi_walkthrough_fixture::inventory::submit! {
    Contribution::new(
        VOCABULARY,
        "factory.valuation.walkthrough.roles",
        Provenance { module: "base/authz", source: file!(), line: line!() },
        &VocabularyContribution {
            domains: &[],
            verbs: &[],
            capabilities: &[] as &[CapabilityDefinition],
            system_principals: &[],
            roles: &[
                RoleDefinition {
                    code: "manager",
                    name: "manager",
                    description: "Walkthrough fixture role",
                    grant_all: false,
                    capabilities: &[
                        "factory.inventory.configuration.view",
                        "factory.inventory.configuration.manage", "factory.inventory.valuation.manage",
                        "factory.inventory.catalog.manage",
                        "factory.inventory.stock.post",
                        "factory.inventory.production.post",
                        "factory.inventory.valuation.view",
                        "commerce.inventory.item.create",
                        "commerce.inventory.item.list",
                        "commerce.inventory.item.view",
                        "commerce.inventory.item.update",
                    ],
                },
                RoleDefinition {
                    code: "viewer",
                    name: "viewer",
                    description: "Walkthrough fixture role",
                    grant_all: false,
                    capabilities: &[
                        "factory.inventory.configuration.view",
                        "factory.inventory.valuation.view",
                        "commerce.inventory.item.list",
                        "commerce.inventory.item.view",
                    ],
                },
            ],
        },
    )
}

type BoxError = Box<dyn std::error::Error>;

struct Browser {
    app: &'static bilibi_web::App,
    token: String,
}

impl PlanAuthority for Browser {
    fn verify<'a>(&'a self, tx: &'a Transaction<'_>) -> ProofFuture<'a, PlanIdentity> {
        Box::pin(async move {
            let scope = self.app.security.sessions.hold(tx, &self.token).await?;
            Ok(PlanIdentity {
                scope,
                credential_binding: format!("browser:{}", self.token),
            })
        })
    }
}

struct Actor {
    scope: Scope,
    browser: Browser,
}

async fn live_event(
    db: &mut bilibi_database::Db,
    page: &mut dyn LiveState<Scope, bilibi_database::Error>,
    actor: &Actor,
    event: serde_json::Value,
) -> Result<LiveBody, BoxError> {
    Ok(page
        .update(LiveRequest {
            db,
            scope: &actor.scope,
            credential: &actor.browser.token,
            input: LiveInput::Event(&event),
        })
        .await?)
}

async fn sign_in(
    db: &mut bilibi_database::Db,
    app: &'static bilibi_web::App,
    email: &str,
) -> Result<Actor, BoxError> {
    let login = app
        .user
        .login(db, email, bilibi_walkthrough_fixture::PASSWORD)
        .await?;
    Ok(Actor {
        scope: app.security.guard(db, &login.token).await?,
        browser: Browser {
            app,
            token: login.token,
        },
    })
}

fn dec(value: &str) -> Decimal {
    Decimal::from_str(value).expect("valid decimal")
}

fn utc_time(year: i64, month: i64, day: i64, hour: u64) -> SystemTime {
    let ts: jiff::Timestamp = format!("{year:04}-{month:02}-{day:02}T{hour:02}:00:00Z")
        .parse()
        .expect("valid timestamp");
    UNIX_EPOCH + Duration::from_secs(ts.as_second() as u64)
}

fn check(label: &str, ok: bool) -> Result<(), BoxError> {
    if !ok {
        return Err(format!("FAILED: {label}").into());
    }
    println!("PASS: {label}");
    Ok(())
}

fn eq_dec(actual: &str, expected: &str) -> bool {
    match (Decimal::from_str(actual), Decimal::from_str(expected)) {
        (Ok(a), Ok(b)) => a == b,
        _ => actual == expected,
    }
}

#[tokio::main]
async fn main() -> Result<(), BoxError> {
    if std::env::var("BILIBI_FACTORY_FIXTURE").as_deref() != Ok("disposable") {
        return Err("set BILIBI_FACTORY_FIXTURE=disposable".into());
    }
    let pool = bilibi_database_pool::pool(&std::env::var("DATABASE_URL")?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    bilibi_database::migrate(db, &bilibi_web::modules()?).await?;
    bilibi_walkthrough_fixture::install(db).await?;

    db.get()
        .await?
        .batch_execute(
            "WITH p AS (
                 INSERT INTO persons(tenant_id,name,code,kind,email)
                 SELECT u.tenant_id,u.name,'val_operator_' || u.id,'human',i.email
                 FROM users u JOIN user_identities i ON i.id=u.identity_id
                 WHERE u.tenant_id=1 AND u.id IN (2,4) AND u.person_id IS NULL
                 RETURNING id,tenant_id,code
             ), u AS (
                 UPDATE users u SET person_id=p.id FROM p
                 WHERE u.tenant_id=p.tenant_id AND p.code='val_operator_' || u.id
                 RETURNING u.tenant_id,u.id
             ) INSERT INTO user_desks(tenant_id,user_id,company_id)
               SELECT tenant_id,id,1 FROM u
               UNION ALL SELECT tenant_id,id,2 FROM u WHERE id=4
               ON CONFLICT DO NOTHING;
             INSERT INTO user_desks(tenant_id,user_id,company_id)
               VALUES (1,1,2),(1,1,4) ON CONFLICT DO NOTHING;",
        )
        .await?;

    let app: &'static bilibi_web::App = Box::leak(Box::new(bilibi_web::App::new(
        &pool,
        "http://localhost:4000",
    )?));
    // The currency list, as every install has it: stock values round to it.
    let modules = bilibi_web::modules()?;
    bilibi_database::seeds::run(db, &modules, app.services.catalog()?, &app.services).await?;
    app.step_up.set_enforced(false);
    let grants = app.services.get::<Grants>("base/authz.grants")?;
    grants.reconcile(db).await?;

    let inv = app
        .services
        .get::<Inventory>(bilibi_factory_inventory::SERVICE)?;
    let registry = app.services.get::<Registry>("base/agent_api.registry")?;
    let plans = app.services.get::<Plans>("base/agent_api.plans")?;
    let contracts = app
        .services
        .get::<PageContracts>(bilibi_agent_api::page::SERVICE)?;

    let admin = sign_in(db, app, "admin@example.test").await?;
    let manager = sign_in(db, app, "manager@example.test").await?;
    let viewer = sign_in(db, app, "viewer@example.test").await?;
    let other = sign_in(db, app, "manager@other.example.test").await?;
    let company = 1_i64;

    // 1. Setup units, conversions, locations and materials.
    let kg = inv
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
    let bag = inv
        .create_unit(
            db,
            &manager.scope,
            company,
            &NewUnit {
                code: "bag".into(),
                name: "25 kg Bag".into(),
            },
        )
        .await?;
    let sheet = inv
        .create_unit(
            db,
            &manager.scope,
            company,
            &NewUnit {
                code: "sht".into(),
                name: "Sheet".into(),
            },
        )
        .await?;

    let recv = inv
        .create_location(
            db,
            &manager.scope,
            company,
            &NewLocation {
                code: "RECV".into(),
                name: "Receiving Dock".into(),
                cost_center: None,
            },
        )
        .await?;
    let store = inv
        .create_location(
            db,
            &manager.scope,
            company,
            &NewLocation {
                code: "STORE".into(),
                name: "Main Store".into(),
                cost_center: None,
            },
        )
        .await?;
    let line = inv
        .create_location(
            db,
            &manager.scope,
            company,
            &NewLocation {
                code: "LINE1".into(),
                name: "Process Line 1".into(),
                cost_center: None,
            },
        )
        .await?;

    let make_item = |sku: &str, title: &str, currency: &str| NewItem {
        sku: sku.into(),
        title: title.into(),
        status: Some("active".into()),
        currency_code: Some(currency.into()),
        ..NewItem::default()
    };

    let mat_a = inv
        .create_material(
            db,
            &manager.scope,
            company,
            &make_item("MAT-A", "Base Polymer Granule", "USD"),
            kg.id,
            &MaterialTyping::default(),
        )
        .await?;
    inv.define_conversion(
        db,
        &manager.scope,
        company,
        mat_a.item_id,
        bag.id,
        dec("25"),
    )
    .await?;

    let mat_b = inv
        .create_material(
            db,
            &manager.scope,
            company,
            &make_item("MAT-B", "Compound Blend", "USD"),
            kg.id,
            &MaterialTyping::default(),
        )
        .await?;
    let mat_c = inv
        .create_material(
            db,
            &manager.scope,
            company,
            &make_item("MAT-C", "Finished Sheet", "USD"),
            sheet.id,
            &MaterialTyping::default(),
        )
        .await?;
    let mat_fx = inv
        .create_material(
            db,
            &manager.scope,
            company,
            &make_item("MAT-FX", "Imported Catalyst", "EUR"),
            kg.id,
            &MaterialTyping::default(),
        )
        .await?;

    // 2. October 2026 postings: converted receipt, same-day issue before receipt,
    // transfer, derived-cost transform, explicit output, back-dated receipt,
    // and foreign-currency zero-stock clearance.
    let tx_oct02 = inv
        .record_receipt(
            db,
            &manager.scope,
            company,
            &PostingRequest {
                request_id: "oct-02-rcpt-a".into(),
                evidence: "PO-1001".into(),
                effective_at: Some(utc_time(2026, 10, 2, 8)),
                lines: vec![StockLine {
                    item_id: mat_a.item_id,
                    location_id: Some(recv.id),
                    quantity: dec("4"),
                    unit_id: Some(bag.id),
                    observation: Observation::Measured,
                    extended_cost: Some(dec("1000.00")),
                    ..StockLine::default()
                }],
                ..PostingRequest::default()
            },
        )
        .await?;
    let oct02_entry = tx_oct02
        .entries
        .iter()
        .find(|e| e.role == "stock")
        .expect("stock entry");
    check(
        "converted receipt derives native unit cost 10.00 from 4 bags (100 kg) @ 1000.00",
        eq_dec(oct02_entry.unit_cost.as_deref().unwrap_or(""), "10")
            && eq_dec(oct02_entry.extended_cost.as_deref().unwrap_or(""), "1000")
            && oct02_entry.currency_code.as_deref() == Some("USD"),
    )?;

    // Currency change must be refused once stock entries exist for MAT-A.
    let currency_change = inv
        .update_material(
            db,
            &manager.scope,
            company,
            mat_a.item_id,
            &ItemUpdate {
                currency_code: Some("EUR".into()),
                ..ItemUpdate::default()
            },
            &Map::new(),
        )
        .await;
    check(
        "currency_code change refused after stock postings exist",
        matches!(currency_change, Err(InvError::Invalid(ref errs)) if errs.iter().any(|e| e.field == "currency_code")),
    )?;

    // Oct 05 morning issue of 40 kg (books at running average 10.00 -> -400.00),
    // followed on the SAME day by a 60 kg receipt at 14.00 (840.00).
    let tx_oct05_issue = inv
        .record_consumption(
            db,
            &manager.scope,
            company,
            &PostingRequest {
                request_id: "oct-05-issue-a".into(),
                evidence: "ISS-1005-AM".into(),
                effective_at: Some(utc_time(2026, 10, 5, 9)),
                lines: vec![StockLine {
                    item_id: mat_a.item_id,
                    location_id: Some(recv.id),
                    quantity: dec("40"),
                    observation: Observation::Measured,
                    ..StockLine::default()
                }],
                ..PostingRequest::default()
            },
        )
        .await?;
    let oct05_issue_entry = tx_oct05_issue
        .entries
        .iter()
        .find(|e| e.role == "stock")
        .expect("issue stock entry");
    check(
        "Oct 05 morning issue books at real-time running average -400.00",
        eq_dec(
            oct05_issue_entry.extended_cost.as_deref().unwrap_or(""),
            "-400",
        ),
    )?;

    inv.record_receipt(
        db,
        &manager.scope,
        company,
        &PostingRequest {
            request_id: "oct-05-rcpt-a".into(),
            evidence: "PO-1002".into(),
            effective_at: Some(utc_time(2026, 10, 5, 15)),
            lines: vec![StockLine {
                item_id: mat_a.item_id,
                location_id: Some(recv.id),
                quantity: dec("60"),
                observation: Observation::Measured,
                unit_cost: Some(dec("14.00")),
                ..StockLine::default()
            }],
            ..PostingRequest::default()
        },
    )
    .await?;

    // Oct 10 transfer 50 kg RECV -> STORE.
    let tx_oct10_transfer = inv
        .record_transfer(
            db,
            &manager.scope,
            company,
            &PostingRequest {
                request_id: "oct-10-xfer-a".into(),
                evidence: "XFER-1010".into(),
                effective_at: Some(utc_time(2026, 10, 10, 10)),
                lines: vec![StockLine {
                    item_id: mat_a.item_id,
                    from_location_id: Some(recv.id),
                    to_location_id: Some(store.id),
                    quantity: dec("50"),
                    observation: Observation::Measured,
                    ..StockLine::default()
                }],
                ..PostingRequest::default()
            },
        )
        .await?;

    // Oct 15 transform 50 kg MAT-A -> 50 kg MAT-B (derived cost absorption).
    let tx_transform = inv
        .record_transform(
            db,
            &manager.scope,
            company,
            &PostingRequest {
                request_id: "oct-15-xform-ab".into(),
                evidence: "BATCH-201".into(),
                effective_at: Some(utc_time(2026, 10, 15, 11)),
                inputs: vec![StockLine {
                    item_id: mat_a.item_id,
                    location_id: Some(store.id),
                    quantity: dec("50"),
                    observation: Observation::Measured,
                    ..StockLine::default()
                }],
                outputs: vec![StockLine {
                    item_id: mat_b.item_id,
                    location_id: Some(line.id),
                    quantity: dec("50"),
                    observation: Observation::Measured,
                    ..StockLine::default()
                }],
                ..PostingRequest::default()
            },
            &AUTHORITY,
        )
        .await?;
    let xform_out = tx_transform
        .entries
        .iter()
        .find(|e| e.item_id == Some(mat_b.item_id) && e.role == "stock")
        .expect("transform output");
    check(
        "transform output absorbs the same-day average (50 kg @ 11.50 = 575.00)",
        eq_dec(xform_out.extended_cost.as_deref().unwrap_or(""), "575"),
    )?;

    // Oct 18 production output of 10 sheets MAT-C at explicit unit_cost 25.00.
    inv.record_output(
        db,
        &manager.scope,
        company,
        &PostingRequest {
            request_id: "oct-18-out-c".into(),
            evidence: "WO-301".into(),
            effective_at: Some(utc_time(2026, 10, 18, 14)),
            lines: vec![StockLine {
                item_id: mat_c.item_id,
                location_id: Some(store.id),
                quantity: dec("10"),
                observation: Observation::Counted,
                unit_cost: Some(dec("25.00")),
                ..StockLine::default()
            }],
            ..PostingRequest::default()
        },
        &AUTHORITY,
    )
    .await?;

    // Back-dated receipt posted now with effective_at = Oct 08 (40 kg MAT-A @ 15.50 = 620.00).
    inv.record_receipt(
        db,
        &manager.scope,
        company,
        &PostingRequest {
            request_id: "oct-08-backdated-a".into(),
            evidence: "PO-1003-LATE".into(),
            effective_at: Some(utc_time(2026, 10, 8, 9)),
            lines: vec![StockLine {
                item_id: mat_a.item_id,
                location_id: Some(recv.id),
                quantity: dec("40"),
                observation: Observation::Measured,
                unit_cost: Some(dec("15.50")),
                ..StockLine::default()
            }],
            ..PostingRequest::default()
        },
    )
    .await?;

    // Oct 22 & Oct 25 foreign-currency MAT-FX: 20 kg @ 5.00 EUR then full issue -> exact zero!
    inv.record_receipt(
        db,
        &manager.scope,
        company,
        &PostingRequest {
            request_id: "oct-22-fx-in".into(),
            evidence: "PO-FX-1".into(),
            effective_at: Some(utc_time(2026, 10, 22, 10)),
            lines: vec![StockLine {
                item_id: mat_fx.item_id,
                location_id: Some(recv.id),
                quantity: dec("20"),
                observation: Observation::Measured,
                unit_cost: Some(dec("5.00")),
                ..StockLine::default()
            }],
            ..PostingRequest::default()
        },
    )
    .await?;
    inv.record_consumption(
        db,
        &manager.scope,
        company,
        &PostingRequest {
            request_id: "oct-25-fx-out".into(),
            evidence: "ISS-FX-1".into(),
            effective_at: Some(utc_time(2026, 10, 25, 16)),
            lines: vec![StockLine {
                item_id: mat_fx.item_id,
                location_id: Some(recv.id),
                quantity: dec("20"),
                observation: Observation::Measured,
                ..StockLine::default()
            }],
            ..PostingRequest::default()
        },
    )
    .await?;
    let fx_val = inv
        .get_material_valuation(db, &manager.scope, company, mat_fx.item_id, None)
        .await?;
    check(
        "zero-stock clearance leaves exact 0 quantity and 0 total value",
        eq_dec(&fx_val.summary.on_hand_quantity, "0") && eq_dec(&fx_val.summary.total_value, "0"),
    )?;

    // Nov 05 consumption of 20 kg MAT-A in open November.
    let nov_issue = inv
        .record_consumption(
            db,
            &manager.scope,
            company,
            &PostingRequest {
                request_id: "nov-05-issue-a".into(),
                evidence: "ISS-1105".into(),
                effective_at: Some(utc_time(2026, 11, 5, 10)),
                lines: vec![StockLine {
                    item_id: mat_a.item_id,
                    location_id: Some(recv.id),
                    quantity: dec("20"),
                    observation: Observation::Measured,
                    ..StockLine::default()
                }],
                ..PostingRequest::default()
            },
        )
        .await?;

    // 3. Sequential closing & WACD math verification.
    // Attempting to preview/close Nov 2026 while Oct 2026 is open must refuse!
    let nov_early = inv
        .preview_period_closing(db, &manager.scope, company, 2026, 11)
        .await;
    check(
        "Nov 2026 preview refused with PriorPeriodOpen(2026-10) before Oct 2026 closes",
        matches!(nov_early, Err(InvError::PriorPeriodOpen(ref p)) if p == "2026-10"),
    )?;

    // Verify Oct 2026 WACD preview math for MAT-A:
    // - Oct 02: +100 kg @ 1000.00 -> 100 kg, 1000.00
    // - Oct 05: +60 kg @ 840.00 first -> 160 kg, 1840.00 (WACD = 11.50);
    //   then -40 kg issue @ 11.50 = -460.00 after open-period revaluation -> 120 kg, 1380.00
    // - Oct 08: +40 kg @ 620.00 -> 160 kg, 2000.00 (WACD = 12.50)
    // - Oct 10: transfer 50 kg @ 12.50 = +/-625.00
    // - Oct 15: transform input -50 kg @ 12.50 = -625.00 after the backdated receipt
    //   -> closing MAT-A on Oct 31 = 110 kg, 1375.00, unit cost 12.50!
    let timezone_material = inv
        .create_material(
            db,
            &manager.scope,
            company,
            &make_item("TZ-CHECK", "Valuation timezone material", "USD"),
            kg.id,
            &MaterialTyping::default(),
        )
        .await?;
    let timezone_line = |quantity: &str, rate: Option<&str>| StockLine {
        item_id: timezone_material.item_id,
        location_id: Some(recv.id),
        quantity: dec(quantity),
        observation: Observation::Measured,
        unit_cost: rate.map(dec),
        ..StockLine::default()
    };
    let timezone_request = |id: &str, day, hour, quantity: &str, rate| PostingRequest {
        request_id: id.into(),
        evidence: "Valuation date exercise".into(),
        effective_at: Some(utc_time(2026, 11, day, hour)),
        lines: vec![timezone_line(quantity, rate)],
        ..PostingRequest::default()
    };
    inv.record_receipt(
        db,
        &manager.scope,
        company,
        &timezone_request("tz-opening", 3, 8, "10", Some("10")),
    )
    .await?;
    let timezone_issue = inv
        .record_consumption(
            db,
            &manager.scope,
            company,
            &timezone_request("tz-issue", 5, 15, "5", None),
        )
        .await?;
    inv.record_receipt(
        db,
        &manager.scope,
        company,
        &timezone_request("tz-late-receipt", 5, 18, "10", Some("30")),
    )
    .await?;
    {
        let settings = app
            .services
            .get::<bilibi_settings::Settings>("base/settings.store")?;
        let mutations = app
            .services
            .get::<bilibi_database::MutationBoundary>("base/database.mutations")?;
        let mut tx = mutations
            .begin(
                db.get_mut().await?,
                admin
                    .scope
                    .mutation_context("factory.walkthrough.first_close_timezone"),
            )
            .await?;
        settings
            .put(
                &mut tx,
                &admin.scope,
                bilibi_settings::Target::Company(bilibi_party_ids::OrganisationId::new(company)?),
                bilibi_datetime::TIMEZONE_KEY,
                json!("Asia/Kuala_Lumpur"),
            )
            .await?;
        tx.commit().await?;
    }
    let oct_preview = inv
        .preview_period_closing(db, &manager.scope, company, 2026, 10)
        .await?;
    let oct_digest = oct_preview.preview_digest.clone();
    let line_a = oct_preview
        .lines
        .iter()
        .find(|l| l.item_id == mat_a.item_id)
        .expect("MAT-A preview line");
    let usd_total = oct_preview
        .totals
        .iter()
        .find(|t| t.currency_code == "USD")
        .expect("USD preview total");
    check(
        "Oct 2026 WACD preview computes exact MAT-A closing, inflow_value and PostgreSQL currency totals",
        !oct_digest.is_empty()
            && eq_dec(&line_a.closing_quantity, "110")
            && eq_dec(&line_a.closing_unit_cost, "12.5")
            && eq_dec(&line_a.closing_value, "1375")
            && eq_dec(&line_a.inflow_value, "2460")
            && eq_dec(&line_a.adjustment_value, "0")
            && eq_dec(&usd_total.closing_value, "2250"),
    )?;

    // Close Oct 2026 (Run 1) via PageContracts::submit (`commit_closing`) to prove UI write contract!
    let page_close_call = Call {
        scope: &manager.scope,
        credential: &manager.browser.token,
        service: "factory/inventory.pages",
        event: "commit_closing",
        contract: "factory.inventory.closing.record",
    };
    let oct_run1_val = contracts
        .submit(
            db,
            &page_close_call,
            json!({
                "company_id": company,
                "request_id": "oct-2026-close-r1",
                "period_year": 2026,
                "period_month": 10,
                "preview_digest": oct_digest,
                "note": "Initial October monthly closing",
            }),
        )
        .await?;
    let oct_run1_id = oct_run1_val["result"]["summary"]["id"]
        .as_i64()
        .expect("oct run 1 id");
    check(
        "Oct 2026 Run 1 recorded via PageContracts::submit",
        oct_run1_id > 0 && oct_run1_val["result"]["summary"]["run_number"] == 1,
    )?;

    let timezone_live = inv
        .get_material_valuation(db, &manager.scope, company, timezone_material.item_id, None)
        .await?;
    check(
        "first closing reviews and reprices open stock outside the closing month",
        oct_preview.timezone == "Asia/Kuala_Lumpur"
            && oct_preview.adjustments.is_empty()
            && oct_preview.open_revaluations.iter().any(|a| {
                a.transaction_id == timezone_issue.id && eq_dec(&a.adjustment_extended_cost, "50")
            })
            && eq_dec(&timezone_live.summary.total_value, "350"),
    )?;

    // Idempotent replay with identical request_id returns Run 1 unchanged.
    let oct_replay = inv
        .close_period(
            db,
            &manager.scope,
            company,
            &ClosePeriodRequest {
                request_id: "oct-2026-close-r1".into(),
                period_year: 2026,
                period_month: 10,
                preview_digest: oct_preview.preview_digest.clone(),
                note: Some("Initial October monthly closing".into()),
            },
        )
        .await?;
    check(
        "close_period idempotent replay returns original closing ID",
        oct_replay.summary.id == oct_run1_id,
    )?;

    // Operational posting into closed Oct 2026 is refused!
    let closed_post = inv
        .record_receipt(
            db,
            &manager.scope,
            company,
            &PostingRequest {
                request_id: "oct-late-post".into(),
                evidence: "PO-LATE".into(),
                effective_at: Some(utc_time(2026, 10, 28, 12)),
                lines: vec![StockLine {
                    item_id: mat_a.item_id,
                    location_id: Some(recv.id),
                    quantity: dec("5"),
                    observation: Observation::Measured,
                    unit_cost: Some(dec("12")),
                    ..StockLine::default()
                }],
                ..PostingRequest::default()
            },
        )
        .await;
    check(
        "operational posting into closed Oct 2026 refused with PeriodClosed",
        matches!(closed_post, Err(InvError::PeriodClosed(ref p)) if p == "2026-10"),
    )?;

    // Close Nov 2026 (Run 1) via agent Plans::preview + Plans::commit!
    let nov_preview = inv
        .preview_period_closing(db, &manager.scope, company, 2026, 11)
        .await?;
    let nov_op = vec![PlannedOperation {
        key: "factory.inventory.closing.record".into(),
        input: json!({
            "company_id": company,
            "request_id": "nov-2026-close-r1",
            "period_year": 2026,
            "period_month": 11,
            "preview_digest": nov_preview.preview_digest,
            "note": "Initial November monthly closing",
        }),
    }];
    let nov_review = plans.preview(db, &manager.browser, &nov_op).await?;
    check(
        "agent plan preview for Nov 2026 closing validates cleanly",
        nov_review["valid"] == true && nov_review["results"][0]["valid"] == true,
    )?;
    let nov_committed = plans
        .commit(db, &manager.scope, &manager.browser, &nov_op)
        .await?;
    let nov_run1_id = nov_committed["results"][0]["result"]["result"]["summary"]["id"]
        .as_i64()
        .expect("nov run 1 id");
    check(
        "Nov 2026 Run 1 committed via Plans::commit",
        nov_run1_id > 0,
    )?;

    // 4. Cost-basis settlement into closed Oct 2026 & cascading recalculation!
    // Without `reason`, closed-period cost-basis settlement is refused.
    let no_reason = inv
        .record_cost_basis(
            db,
            &manager.scope,
            company,
            &CostBasisRequest {
                request_id: "cb-oct02-no-reason".into(),
                transaction_entry_id: oct02_entry.id,
                unit_cost: None,
                extended_cost: Some(dec("1160.00")),
                evidence: "FREIGHT-INV-99".into(),
                reason: None,
            },
        )
        .await;
    check(
        "closed-period cost basis without reason is refused",
        matches!(no_reason, Err(InvError::Invalid(ref errs)) if errs.iter().any(|e| e.field == "reason")),
    )?;

    // Settle Oct 02 receipt from 1000.00 to 1160.00 (+160.00 delta) via PageContracts (`save_cost_basis`).
    let page_cb_call = Call {
        scope: &manager.scope,
        credential: &manager.browser.token,
        service: "factory/inventory.pages",
        event: "save_cost_basis",
        contract: "factory.inventory.cost_basis.record",
    };
    let cb_saved = contracts
        .submit(
            db,
            &page_cb_call,
            json!({
                "company_id": company,
                "request_id": "cb-oct02-freight",
                "transaction_entry_id": oct02_entry.id,
                "extended_cost": "1160.00",
                "evidence": "FREIGHT-INV-99",
                "reason": "Port handling and ocean freight invoice received after October close",
            }),
        )
        .await?;
    check(
        "cost_basis settlement appends +160.00 delta without mutating prior rows",
        eq_dec(
            cb_saved["result"]["extended_cost"].as_str().unwrap_or(""),
            "160",
        ),
    )?;

    // Both Oct Run 1 and Nov Run 1 must now report `needs_recalculation = true`!
    let closings_after_cb = inv
        .list_period_closings(db, &manager.scope, company, None, None, None)
        .await?;
    check(
        "closed Oct and Nov runs both flagged needs_recalculation after Oct cost-basis settlement",
        closings_after_cb
            .iter()
            .all(|r| r.needs_recalculation && r.superseded_by_closing_id.is_none()),
    )?;

    // Attempting to recalculate Nov 2026 before Oct 2026 must refuse with PriorPeriodNeedsRecalculation!
    let nov_before_oct = inv
        .preview_period_closing(db, &manager.scope, company, 2026, 11)
        .await;
    check(
        "Nov 2026 recalculation blocked until Oct 2026 is recalculated first",
        matches!(nov_before_oct, Err(InvError::PriorPeriodNeedsRecalculation(ref p)) if p == "2026-10"),
    )?;

    // Attempting to recalculate Oct 2026 without a note must refuse!
    let oct_r2_preview = inv
        .preview_period_closing(db, &manager.scope, company, 2026, 10)
        .await?;
    let oct_no_note = inv
        .close_period(
            db,
            &manager.scope,
            company,
            &ClosePeriodRequest {
                request_id: "oct-r2-missing-note".into(),
                period_year: 2026,
                period_month: 10,
                preview_digest: oct_r2_preview.preview_digest.clone(),
                note: None,
            },
        )
        .await;
    check(
        "recalculation run without note is refused",
        matches!(oct_no_note, Err(InvError::Invalid(ref errs)) if errs.iter().any(|e| e.field == "note")),
    )?;

    // Recalculate Oct 2026 (Run 2):
    // With +160.00 on Oct 02:
    // - Oct 05 pool: 100 kg @ 1160 + 60 kg @ 840 = 160 kg @ 2000 -> WACD = 12.50!
    //   -40 kg issue @ 12.50 = -500.00 (remaining 120 kg @ 1500.00)
    // - Oct 08: +40 kg @ 620.00 -> 160 kg @ 2120.00 -> WACD = 13.25!
    // - Oct 15: -50 kg @ 13.25 = -662.50 -> remaining 110 kg @ 1457.50 (unit cost 13.25)!
    let oct_run2 = inv
        .close_period(
            db,
            &manager.scope,
            company,
            &ClosePeriodRequest {
                request_id: "oct-2026-close-r2".into(),
                period_year: 2026,
                period_month: 10,
                preview_digest: oct_r2_preview.preview_digest,
                note: Some("Recalculate October after freight invoice FREIGHT-INV-99".into()),
            },
        )
        .await?;
    let r2_line_a = oct_run2
        .lines
        .iter()
        .find(|l| l.line.item_id == mat_a.item_id)
        .expect("MAT-A run 2 line");
    let oct_run1_reloaded = inv
        .get_period_closing(db, &manager.scope, company, oct_run1_id)
        .await?;
    check(
        "Oct Run 2 supersedes Run 1 and updates MAT-A closing to 110 kg @ 13.25 = 1457.50",
        oct_run2.summary.run_number == 2
            && oct_run2.summary.supersedes_closing_id == Some(oct_run1_id)
            && oct_run1_reloaded.summary.superseded_by_closing_id == Some(oct_run2.summary.id)
            && eq_dec(&r2_line_a.line.closing_unit_cost, "13.25")
            && eq_dec(&r2_line_a.line.closing_value, "1457.5"),
    )?;

    // Recalculate Nov 2026 (Run 2): 110 kg @ 13.25 opening, -20 kg issue on Nov 05 @ 13.25 = -265.00
    // -> closing 90 kg @ 13.25 = 1192.50!
    let nov_r2_preview = inv
        .preview_period_closing(db, &manager.scope, company, 2026, 11)
        .await?;
    let nov_run2 = inv
        .close_period(
            db,
            &manager.scope,
            company,
            &ClosePeriodRequest {
                request_id: "nov-2026-close-r2".into(),
                period_year: 2026,
                period_month: 11,
                preview_digest: nov_r2_preview.preview_digest,
                note: Some("Cascade October freight recalculation into November".into()),
            },
        )
        .await?;
    let nov_r2_a = nov_run2
        .lines
        .iter()
        .find(|l| l.line.item_id == mat_a.item_id)
        .expect("Nov MAT-A line");
    check(
        "Nov Run 2 carries forward Oct Run 2 balance (90 kg @ 13.25 = 1192.50)",
        nov_run2.summary.run_number == 2
            && nov_run2.summary.supersedes_closing_id == Some(nov_run1_id)
            && eq_dec(&nov_r2_a.line.opening_value, "1457.5")
            && eq_dec(&nov_r2_a.line.closing_quantity, "90")
            && eq_dec(&nov_r2_a.line.closing_value, "1192.5"),
    )?;

    // 5. Agent read parity, viewer permissions, company isolation, DB triggers & audit trail.
    let unused = inv
        .create_material(
            db,
            &manager.scope,
            company,
            &make_item("AAA-UNUSED", "Unused material", "USD"),
            kg.id,
            &MaterialTyping::default(),
        )
        .await?;
    let earliest = inv
        .list_material_valuations(db, &viewer.scope, company, Some("2026-10-01"), Some(1))
        .await?;
    let first_stocked = inv
        .list_material_valuations(db, &viewer.scope, company, Some("2026-10-31"), Some(1))
        .await?;
    check(
        "stock movement qualifies balances before pagination and at the as-of cut-off",
        earliest.is_empty()
            && first_stocked.len() == 1
            && first_stocked[0].item_id == mat_a.item_id,
    )?;
    let agent_vals = registry
        .read(
            db,
            &viewer.scope,
            "factory.inventory.valuation.list",
            &json!({"company_id": company}),
        )
        .await?;
    check(
        "viewer can read factory.inventory.valuation.list via agent Registry",
        agent_vals["result"].as_array().is_some_and(|rows| {
            !rows.iter().any(|row| row["item_id"] == unused.item_id)
                && rows.iter().any(|row| {
                    row["item_id"] == mat_fx.item_id
                        && eq_dec(row["on_hand_quantity"].as_str().unwrap_or(""), "0")
                })
        }),
    )?;
    let agent_detail = registry
        .read(
            db,
            &viewer.scope,
            "factory.inventory.valuation.get",
            &json!({"company_id": company, "item_id": mat_a.item_id}),
        )
        .await?;
    check(
        "agent valuation.get returns the balance at the receiving location",
        eq_dec(
            agent_detail["result"]["summary"]["total_value"]
                .as_str()
                .unwrap_or(""),
            "1192.5",
        ) && agent_detail["result"]["locations"]
            .as_array()
            .is_some_and(|locations| {
                locations.len() == 1
                    && locations[0]["location"]["id"] == recv.id
                    && eq_dec(
                        locations[0]["on_hand_quantity"].as_str().unwrap_or(""),
                        "90",
                    )
                    && eq_dec(locations[0]["total_value"].as_str().unwrap_or(""), "1192.5")
            }),
    )?;
    let agent_entries = registry
        .read(
            db,
            &viewer.scope,
            "factory.inventory.valuation.entries",
            &json!({"company_id": company, "entry_kind": "period_adjustment"}),
        )
        .await?;
    let entry_id = |transaction: &bilibi_factory_inventory::MaterialTransaction,
                    position: usize| {
        transaction
            .entries
            .iter()
            .filter(|entry| entry.role == "stock")
            .nth(position)
            .unwrap()
            .id
    };
    let nov_issue_id = entry_id(&nov_issue, 0);
    let deltas = [
        (oct05_issue_entry.id, "-40"),
        (entry_id(&tx_oct10_transfer, 0), "-37.5"),
        (entry_id(&tx_oct10_transfer, 1), "37.5"),
        (entry_id(&tx_transform, 0), "-37.5"),
        (xform_out.id, "37.5"),
        (nov_issue_id, "-15"),
    ];
    check(
        "agent valuation.entries returns exactly the six period-adjustment deltas",
        agent_entries["result"].as_array().is_some_and(|rows| {
            rows.len() == deltas.len()
                && deltas.iter().all(|(id, delta)| {
                    rows.iter().any(|row| {
                        row["transaction_entry_id"] == *id
                            && row["entry_kind"] == "period_adjustment"
                            && eq_dec(row["extended_cost"].as_str().unwrap_or(""), delta)
                    })
                })
        }),
    )?;
    let agent_closings = registry
        .read(
            db,
            &viewer.scope,
            "factory.inventory.closing.list",
            &json!({"company_id": company}),
        )
        .await?;
    check(
        "agent closing.list returns all 4 immutable closing runs",
        agent_closings["result"]
            .as_array()
            .is_some_and(|arr| arr.len() == 4),
    )?;
    inv.rename_unit(db, &manager.scope, company, kg.id, "Updated quantity unit")
        .await?;
    inv.update_material(
        db,
        &manager.scope,
        company,
        mat_a.item_id,
        &ItemUpdate {
            title: Some("Renamed material".into()),
            ..ItemUpdate::default()
        },
        &Map::new(),
    )
    .await?;
    let agent_closing_get = registry
        .read(
            db,
            &viewer.scope,
            "factory.inventory.closing.get",
            &json!({"company_id": company, "closing_id": nov_run2.summary.id}),
        )
        .await?;
    let detail = &agent_closing_get["result"];
    let expected_lines = [
        (mat_a.item_id, "90", "1192.5"),
        (mat_b.item_id, "50", "662.5"),
        (mat_c.item_id, "10", "250"),
        (timezone_material.item_id, "15", "350"),
    ];
    check(
        "agent closing.get returns November opening and closing balances and the issue delta",
        detail["summary"]["run_number"] == 2
            && detail["lines"].as_array().is_some_and(|lines| {
                lines.len() == expected_lines.len()
                    && expected_lines.iter().all(|(id, qty, value)| {
                        lines.iter().any(|line| {
                            line["item_id"] == *id
                                && eq_dec(line["closing_quantity"].as_str().unwrap_or(""), qty)
                                && eq_dec(line["closing_value"].as_str().unwrap_or(""), value)
                                && (*id != mat_a.item_id
                                    || eq_dec(
                                        line["opening_value"].as_str().unwrap_or(""),
                                        "1457.5",
                                    ))
                        })
                    })
            })
            && detail["adjustments"].as_array().is_some_and(|rows| {
                rows.len() == 1
                    && rows[0]["transaction_entry_id"] == nov_issue_id
                    && rows[0]["entry_kind"] == "period_adjustment"
                    && eq_dec(rows[0]["extended_cost"].as_str().unwrap_or(""), "-15")
            }),
    )?;

    let saved_labels = inv
        .get_period_closing(db, &manager.scope, company, nov_run2.summary.id)
        .await?;
    check(
        "saved closing lines and adjustments keep the reviewed names after renaming",
        saved_labels.lines.iter().any(|line| {
            line.line.item_id == mat_a.item_id
                && line.line.title == "Base Polymer Granule"
                && line.line.native_unit.name == kg.name
        }) && saved_labels.adjustments.iter().any(|a| {
            a.item_id == mat_a.item_id
                && a.title == "Base Polymer Granule"
                && a.native_unit.name == kg.name
        }) && detail["adjustments"][0]["title"] == "Base Polymer Granule"
            && detail["adjustments"][0]["native_unit"]["name"] == kg.name,
    )?;

    // Viewer is refused on writes.
    let viewer_write = inv
        .close_period(
            db,
            &viewer.scope,
            company,
            &ClosePeriodRequest {
                request_id: "viewer-denied".into(),
                period_year: 2026,
                period_month: 12,
                preview_digest: "0".repeat(64),
                note: None,
            },
        )
        .await;
    check(
        "read-only viewer is refused on close_period",
        matches!(
            viewer_write,
            Err(InvError::Access(bilibi_database::Error::Forbidden))
        ),
    )?;

    // Company and tenant isolation: company 2 sees none of company 1's valuations,
    // entries or closings, and tenant 2 cannot see company 1.
    let c2_vals = inv
        .list_material_valuations(db, &manager.scope, 2, None, None)
        .await?;
    let c2_entries = inv
        .list_cost_entries(db, &manager.scope, 2, &CostEntryFilter::default())
        .await?;
    let c2_closing = inv
        .get_period_closing(db, &manager.scope, 2, oct_run2.summary.id)
        .await;
    let cross_tenant = inv
        .get_period_closing(db, &other.scope, company, oct_run2.summary.id)
        .await;
    check(
        "company 2 and tenant 2 are isolated from company 1 valuations, cost entries and closings",
        c2_vals.is_empty()
            && c2_entries.is_empty()
            && matches!(c2_closing, Err(InvError::ClosingNotFound))
            && matches!(cross_tenant, Err(InvError::CompanyNotFound)),
    )?;

    // PostgreSQL append-only triggers refuse direct UPDATE / DELETE on all 3 valuation tables!
    for sql in [
        "UPDATE factory_inventory_cost_entries SET extended_cost = 0",
        "DELETE FROM factory_inventory_cost_entries",
        "UPDATE factory_inventory_closing_lines SET closing_value = 0",
        "DELETE FROM factory_inventory_closing_lines",
        "UPDATE factory_inventory_closings SET note = 'tampered'",
        "DELETE FROM factory_inventory_closings",
    ] {
        let res = db.get().await?.execute(sql, &[]).await;
        check(
            &format!("append-only trigger refuses `{sql}`"),
            matches!(res, Err(ref error) if error.code() == Some(&tokio_postgres::error::SqlState::RESTRICT_VIOLATION)),
        )?;
    }

    let saved_run = inv
        .get_period_closing(db, &viewer.scope, company, nov_run2.summary.id)
        .await?;
    let saved_receipt = inv
        .list_cost_entries(
            db,
            &viewer.scope,
            company,
            &CostEntryFilter {
                transaction_id: Some(tx_oct02.id),
                entry_kind: Some(CostEntryKind::Posting),
                ..CostEntryFilter::default()
            },
        )
        .await?;
    check(
        "refused mutations preserve the receipt, closing header, lines and posted delta",
        saved_receipt.len() == 1
            && eq_dec(&saved_receipt[0].extended_cost, "1000")
            && saved_run.summary.period == "2026-11"
            && saved_run.summary.run_number == 2
            && saved_run.summary.note.as_deref()
                == Some("Cascade October freight recalculation into November")
            && saved_run.lines.iter().any(|line| {
                line.line.item_id == mat_a.item_id
                    && eq_dec(&line.line.closing_quantity, "90")
                    && eq_dec(&line.line.closing_value, "1192.5")
            })
            && saved_run.adjustments.len() == 1
            && eq_dec(&saved_run.adjustments[0].extended_cost, "-15"),
    )?;

    // Verify audited mutations exist for cost-basis, closing and closing-line rows.
    let audit_count: i64 = db
        .get()
        .await?
        .query_one(
            "SELECT count(DISTINCT auditable_type) FROM base_audit_mutations
             WHERE event = 'created' AND auditable_type IN (
               'factory_inventory_cost_entries',
               'factory_inventory_closings',
               'factory_inventory_closing_lines'
             )",
            &[],
        )
        .await?
        .get(0);
    check(
        "MutationBoundary recorded audit rows for cost entries, closings and closing lines",
        audit_count == 3,
    )?;

    // Verify all CostEntryKind variants are present in the cost ledger.
    let all_entries = inv
        .list_cost_entries(db, &manager.scope, company, &CostEntryFilter::default())
        .await?;
    check(
        "cost ledger holds Posting, CostBasis and PeriodAdjustment entries",
        all_entries
            .iter()
            .any(|e| e.entry_kind == CostEntryKind::Posting)
            && all_entries
                .iter()
                .any(|e| e.entry_kind == CostEntryKind::CostBasis)
            && all_entries
                .iter()
                .any(|e| e.entry_kind == CostEntryKind::PeriodAdjustment),
    )?;

    // 6. Edge-case & regression proofs in isolated company 2.
    let c2 = 2_i64;
    let kg2 = inv
        .create_unit(
            db,
            &manager.scope,
            c2,
            &NewUnit {
                code: "kg".into(),
                name: "Kilogram".into(),
            },
        )
        .await?;
    let bag2 = inv
        .create_unit(
            db,
            &manager.scope,
            c2,
            &NewUnit {
                code: "bag".into(),
                name: "25 kg Bag".into(),
            },
        )
        .await?;
    let loc1 = inv
        .create_location(
            db,
            &manager.scope,
            c2,
            &NewLocation {
                code: "LOC1".into(),
                name: "Location 1".into(),
                cost_center: None,
            },
        )
        .await?;
    let loc2 = inv
        .create_location(
            db,
            &manager.scope,
            c2,
            &NewLocation {
                code: "LOC2".into(),
                name: "Location 2".into(),
                cost_center: None,
            },
        )
        .await?;
    let loc3 = inv
        .create_location(
            db,
            &manager.scope,
            c2,
            &NewLocation {
                code: "LOC3".into(),
                name: "Location 3".into(),
                cost_center: None,
            },
        )
        .await?;

    let m_conv = inv
        .create_material(
            db,
            &manager.scope,
            c2,
            &make_item("C2-CONV", "Converted Material", "USD"),
            kg2.id,
            &MaterialTyping::default(),
        )
        .await?;
    inv.define_conversion(db, &manager.scope, c2, m_conv.item_id, bag2.id, dec("25"))
        .await?;
    let conv_tx = inv
        .record_receipt(
            db,
            &manager.scope,
            c2,
            &PostingRequest {
                request_id: "c2-conv-unit-cost".into(),
                evidence: "PO-C2-CONV".into(),
                effective_at: Some(utc_time(2026, 11, 1, 8)),
                lines: vec![StockLine {
                    item_id: m_conv.item_id,
                    location_id: Some(loc1.id),
                    quantity: dec("4"),
                    unit_id: Some(bag2.id),
                    observation: Observation::Measured,
                    unit_cost: Some(dec("10")),
                    ..StockLine::default()
                }],
                ..PostingRequest::default()
            },
        )
        .await?;
    let conv_entry = conv_tx
        .entries
        .iter()
        .find(|e| e.role == "stock")
        .expect("conv stock entry");
    check(
        "converted receipt unit_cost is per native unit (4 bags = 100 kg @ 10/kg -> 1000.00)",
        eq_dec(conv_entry.extended_cost.as_deref().unwrap_or(""), "1000")
            && eq_dec(conv_entry.unit_cost.as_deref().unwrap_or(""), "10"),
    )?;
    let both_on_line = inv
        .record_receipt(
            db,
            &manager.scope,
            c2,
            &PostingRequest {
                request_id: "c2-both-line-costs".into(),
                evidence: "PO-C2-BOTH".into(),
                effective_at: Some(utc_time(2026, 11, 1, 9)),
                lines: vec![StockLine {
                    item_id: m_conv.item_id,
                    location_id: Some(loc1.id),
                    quantity: dec("10"),
                    observation: Observation::Measured,
                    unit_cost: Some(dec("10")),
                    extended_cost: Some(dec("100")),
                    ..StockLine::default()
                }],
                ..PostingRequest::default()
            },
        )
        .await;
    let both_on_basis = inv
        .record_cost_basis(
            db,
            &manager.scope,
            c2,
            &CostBasisRequest {
                request_id: "c2-both-basis-costs".into(),
                transaction_entry_id: conv_entry.id,
                unit_cost: Some(dec("11")),
                extended_cost: Some(dec("1100")),
                evidence: "INV-C2-BOTH".into(),
                reason: None,
            },
        )
        .await;
    check(
        "simultaneous unit_cost and extended_cost refused on StockLine and CostBasisRequest",
        matches!(both_on_line, Err(InvError::Invalid(_)))
            && matches!(both_on_basis, Err(InvError::Invalid(_))),
    )?;

    // WACD per-location valuation share and rounding remainder absorption.
    let m_loc = inv
        .create_material(
            db,
            &manager.scope,
            c2,
            &make_item("C2-LOC", "Multi-Location Material", "USD"),
            kg2.id,
            &MaterialTyping::default(),
        )
        .await?;
    inv.record_receipt(
        db,
        &manager.scope,
        c2,
        &PostingRequest {
            request_id: "c2-loc-r1".into(),
            evidence: "PO-C2-L1".into(),
            effective_at: Some(utc_time(2026, 11, 1, 8)),
            lines: vec![StockLine {
                item_id: m_loc.item_id,
                location_id: Some(loc1.id),
                quantity: dec("100"),
                observation: Observation::Measured,
                unit_cost: Some(dec("10")),
                ..StockLine::default()
            }],
            ..PostingRequest::default()
        },
    )
    .await?;
    inv.record_receipt(
        db,
        &manager.scope,
        c2,
        &PostingRequest {
            request_id: "c2-loc-r2".into(),
            evidence: "PO-C2-L2".into(),
            effective_at: Some(utc_time(2026, 11, 1, 9)),
            lines: vec![StockLine {
                item_id: m_loc.item_id,
                location_id: Some(loc2.id),
                quantity: dec("100"),
                observation: Observation::Measured,
                unit_cost: Some(dec("20")),
                ..StockLine::default()
            }],
            ..PostingRequest::default()
        },
    )
    .await?;
    inv.record_consumption(
        db,
        &manager.scope,
        c2,
        &PostingRequest {
            request_id: "c2-loc-c1".into(),
            evidence: "ISS-C2-L1".into(),
            effective_at: Some(utc_time(2026, 11, 1, 10)),
            lines: vec![StockLine {
                item_id: m_loc.item_id,
                location_id: Some(loc1.id),
                quantity: dec("100"),
                observation: Observation::Measured,
                ..StockLine::default()
            }],
            ..PostingRequest::default()
        },
    )
    .await?;
    let loc_val = inv
        .get_material_valuation(db, &manager.scope, c2, m_loc.item_id, None)
        .await?;
    check(
        "WACD location valuation omits zero-stock LOC1 and values LOC2 at company pool 1500.00",
        loc_val.locations.len() == 1
            && loc_val.locations[0].location.id == loc2.id
            && eq_dec(&loc_val.locations[0].on_hand_quantity, "100")
            && eq_dec(&loc_val.locations[0].total_value, "1500"),
    )?;
    let m_rem = inv
        .create_material(
            db,
            &manager.scope,
            c2,
            &make_item("C2-REM", "Remainder Share Material", "USD"),
            kg2.id,
            &MaterialTyping::default(),
        )
        .await?;
    inv.record_receipt(
        db,
        &manager.scope,
        c2,
        &PostingRequest {
            request_id: "c2-rem-r1".into(),
            evidence: "PO-C2-REM".into(),
            effective_at: Some(utc_time(2026, 11, 1, 8)),
            lines: vec![
                StockLine {
                    item_id: m_rem.item_id,
                    location_id: Some(loc1.id),
                    quantity: dec("10"),
                    observation: Observation::Measured,
                    extended_cost: Some(dec("3.33")),
                    ..StockLine::default()
                },
                StockLine {
                    item_id: m_rem.item_id,
                    location_id: Some(loc2.id),
                    quantity: dec("10"),
                    observation: Observation::Measured,
                    extended_cost: Some(dec("3.33")),
                    ..StockLine::default()
                },
                StockLine {
                    item_id: m_rem.item_id,
                    location_id: Some(loc3.id),
                    quantity: dec("10"),
                    observation: Observation::Measured,
                    extended_cost: Some(dec("3.34")),
                    ..StockLine::default()
                },
            ],
            ..PostingRequest::default()
        },
    )
    .await?;
    let rem_val = inv
        .get_material_valuation(db, &manager.scope, c2, m_rem.item_id, None)
        .await?;
    check(
        "WACD location shares sum to the exact company value",
        rem_val.locations.len() == 3
            && eq_dec(&rem_val.locations[0].total_value, "3.34")
            && eq_dec(&rem_val.locations[1].total_value, "3.33")
            && eq_dec(&rem_val.locations[2].total_value, "3.33"),
    )?;

    let agent_locations = registry
        .read(
            db,
            &manager.scope,
            "factory.inventory.valuation.get",
            &json!({"company_id": c2, "item_id": m_rem.item_id}),
        )
        .await?;
    let expected_shares = [(loc1.id, "3.34"), (loc2.id, "3.33"), (loc3.id, "3.33")];
    check(
        "agent valuation.get includes the quantity and rounded share at each stocked location",
        agent_locations["result"]["locations"]
            .as_array()
            .is_some_and(|rows| {
                rows.len() == expected_shares.len()
                    && expected_shares.iter().all(|(id, value)| {
                        rows.iter().any(|row| {
                            row["location"]["id"] == *id
                                && eq_dec(row["on_hand_quantity"].as_str().unwrap_or(""), "10")
                                && eq_dec(row["total_value"].as_str().unwrap_or(""), value)
                        })
                    })
            }),
    )?;

    // Back-dated draws driving stock negative at effective_at or any later point are refused.
    let backdated_before_rcpt = inv
        .record_consumption(
            db,
            &manager.scope,
            c2,
            &PostingRequest {
                request_id: "c2-backdated-neg".into(),
                evidence: "ISS-C2-NEG".into(),
                effective_at: Some(utc_time(2026, 10, 25, 10)),
                lines: vec![StockLine {
                    item_id: m_loc.item_id,
                    location_id: Some(loc2.id),
                    quantity: dec("60"),
                    observation: Observation::Measured,
                    ..StockLine::default()
                }],
                ..PostingRequest::default()
            },
        )
        .await;
    let m_dip = inv
        .create_material(
            db,
            &manager.scope,
            c2,
            &make_item("C2-DIP", "Interim Dip Material", "USD"),
            kg2.id,
            &MaterialTyping::default(),
        )
        .await?;
    inv.record_receipt(
        db,
        &manager.scope,
        c2,
        &PostingRequest {
            request_id: "c2-dip-r1".into(),
            evidence: "PO-C2-DIP1".into(),
            effective_at: Some(utc_time(2026, 11, 1, 8)),
            lines: vec![StockLine {
                item_id: m_dip.item_id,
                location_id: Some(loc1.id),
                quantity: dec("100"),
                observation: Observation::Measured,
                unit_cost: Some(dec("10")),
                ..StockLine::default()
            }],
            ..PostingRequest::default()
        },
    )
    .await?;
    inv.record_consumption(
        db,
        &manager.scope,
        c2,
        &PostingRequest {
            request_id: "c2-dip-c1".into(),
            evidence: "ISS-C2-DIP1".into(),
            effective_at: Some(utc_time(2026, 11, 15, 8)),
            lines: vec![StockLine {
                item_id: m_dip.item_id,
                location_id: Some(loc1.id),
                quantity: dec("80"),
                observation: Observation::Measured,
                ..StockLine::default()
            }],
            ..PostingRequest::default()
        },
    )
    .await?;
    inv.record_receipt(
        db,
        &manager.scope,
        c2,
        &PostingRequest {
            request_id: "c2-dip-r2".into(),
            evidence: "PO-C2-DIP2".into(),
            effective_at: Some(utc_time(2026, 11, 20, 8)),
            lines: vec![StockLine {
                item_id: m_dip.item_id,
                location_id: Some(loc1.id),
                quantity: dec("50"),
                observation: Observation::Measured,
                unit_cost: Some(dec("10")),
                ..StockLine::default()
            }],
            ..PostingRequest::default()
        },
    )
    .await?;
    let backdated_interim_dip = inv
        .record_consumption(
            db,
            &manager.scope,
            c2,
            &PostingRequest {
                request_id: "c2-dip-backdated".into(),
                evidence: "ISS-C2-DIP-BACK".into(),
                effective_at: Some(utc_time(2026, 11, 10, 8)),
                lines: vec![StockLine {
                    item_id: m_dip.item_id,
                    location_id: Some(loc1.id),
                    quantity: dec("40"),
                    observation: Observation::Measured,
                    ..StockLine::default()
                }],
                ..PostingRequest::default()
            },
        )
        .await;
    check(
        "back-dated draws causing negative stock at or after effective_at fail with InsufficientStock",
        matches!(backdated_before_rcpt, Err(InvError::InsufficientStock))
            && matches!(backdated_interim_dip, Err(InvError::InsufficientStock)),
    )?;

    // Transform with both explicit and derived outputs does not double-count explicit output cost.
    let m_tin = inv
        .create_material(
            db,
            &manager.scope,
            c2,
            &make_item("C2-TIN", "Transform Input", "USD"),
            kg2.id,
            &MaterialTyping::default(),
        )
        .await?;
    let m_texp = inv
        .create_material(
            db,
            &manager.scope,
            c2,
            &make_item("C2-TEXP", "Transform Explicit Output", "USD"),
            kg2.id,
            &MaterialTyping::default(),
        )
        .await?;
    let m_tder = inv
        .create_material(
            db,
            &manager.scope,
            c2,
            &make_item("C2-TDER", "Transform Derived Output", "USD"),
            kg2.id,
            &MaterialTyping::default(),
        )
        .await?;
    inv.record_receipt(
        db,
        &manager.scope,
        c2,
        &PostingRequest {
            request_id: "c2-tin-r1".into(),
            evidence: "PO-C2-TIN".into(),
            effective_at: Some(utc_time(2026, 11, 2, 8)),
            lines: vec![StockLine {
                item_id: m_tin.item_id,
                location_id: Some(loc1.id),
                quantity: dec("100"),
                observation: Observation::Measured,
                unit_cost: Some(dec("10")),
                ..StockLine::default()
            }],
            ..PostingRequest::default()
        },
    )
    .await?;
    let mixed_transform = inv
        .record_transform(
            db,
            &manager.scope,
            c2,
            &PostingRequest {
                request_id: "c2-xform-mixed".into(),
                evidence: "BATCH-C2-MIX".into(),
                effective_at: Some(utc_time(2026, 11, 3, 8)),
                inputs: vec![StockLine {
                    item_id: m_tin.item_id,
                    location_id: Some(loc1.id),
                    quantity: dec("100"),
                    observation: Observation::Measured,
                    ..StockLine::default()
                }],
                outputs: vec![
                    StockLine {
                        item_id: m_texp.item_id,
                        location_id: Some(loc1.id),
                        quantity: dec("20"),
                        observation: Observation::Measured,
                        extended_cost: Some(dec("40")),
                        ..StockLine::default()
                    },
                    StockLine {
                        item_id: m_tder.item_id,
                        location_id: Some(loc1.id),
                        quantity: dec("80"),
                        observation: Observation::Measured,
                        ..StockLine::default()
                    },
                ],
                ..PostingRequest::default()
            },
            &AUTHORITY,
        )
        .await?;

    let explicit_output = mixed_transform
        .entries
        .iter()
        .find(|entry| entry.role == "stock" && entry.item_id == Some(m_texp.item_id))
        .expect("explicit transform output");
    let derived_output = mixed_transform
        .entries
        .iter()
        .find(|entry| entry.role == "stock" && entry.item_id == Some(m_tder.item_id))
        .expect("derived transform output");
    check(
        "transform allocates the 960 remaining after the explicit output",
        eq_dec(derived_output.extended_cost.as_deref().unwrap_or(""), "960"),
    )?;
    inv.record_cost_basis(
        db,
        &manager.scope,
        c2,
        &CostBasisRequest {
            request_id: "c2-xform-mixed-settle".into(),
            transaction_entry_id: explicit_output.id,
            unit_cost: None,
            extended_cost: Some(dec("70")),
            evidence: "Settled output cost sheet".into(),
            reason: None,
        },
    )
    .await?;
    let derived = inv
        .get_material_valuation(db, &manager.scope, c2, m_tder.item_id, None)
        .await?;
    check(
        "cost-basis settlement leaves 930 for the sibling output before closing",
        eq_dec(&derived.summary.total_value, "930"),
    )?;

    // Same-day derived transform output correction and same-material transform root match.
    let m_tsrc = inv
        .create_material(
            db,
            &manager.scope,
            c2,
            &make_item("C2-TSRC", "Correction Source", "USD"),
            kg2.id,
            &MaterialTyping::default(),
        )
        .await?;
    let m_tdst = inv
        .create_material(
            db,
            &manager.scope,
            c2,
            &make_item("C2-TDST", "Correction Output", "USD"),
            kg2.id,
            &MaterialTyping::default(),
        )
        .await?;
    inv.record_receipt(
        db,
        &manager.scope,
        c2,
        &PostingRequest {
            request_id: "c2-tsrc-r1".into(),
            evidence: "PO-C2-TSRC".into(),
            effective_at: Some(utc_time(2026, 11, 4, 8)),
            lines: vec![StockLine {
                item_id: m_tsrc.item_id,
                location_id: Some(loc1.id),
                quantity: dec("50"),
                observation: Observation::Measured,
                unit_cost: Some(dec("12")),
                ..StockLine::default()
            }],
            ..PostingRequest::default()
        },
    )
    .await?;
    let tx_tdst = inv
        .record_transform(
            db,
            &manager.scope,
            c2,
            &PostingRequest {
                request_id: "c2-tdst-xform".into(),
                evidence: "BATCH-C2-CORR".into(),
                effective_at: Some(utc_time(2026, 11, 4, 9)),
                inputs: vec![StockLine {
                    item_id: m_tsrc.item_id,
                    location_id: Some(loc1.id),
                    quantity: dec("50"),
                    observation: Observation::Measured,
                    ..StockLine::default()
                }],
                outputs: vec![StockLine {
                    item_id: m_tdst.item_id,
                    location_id: Some(loc1.id),
                    quantity: dec("50"),
                    observation: Observation::Measured,
                    ..StockLine::default()
                }],
                ..PostingRequest::default()
            },
            &AUTHORITY,
        )
        .await?;
    inv.record_production_correction(
        db,
        &manager.scope,
        c2,
        &PostingRequest {
            request_id: "c2-tdst-corr".into(),
            evidence: "CORR-C2-TDST".into(),
            reason: Some("Output recount on same day".into()),
            corrects_transaction_id: Some(tx_tdst.id),
            effective_at: Some(utc_time(2026, 11, 4, 10)),
            lines: vec![StockLine {
                item_id: m_tdst.item_id,
                location_id: Some(loc1.id),
                quantity: dec("-5"),
                unit_cost: Some(dec("12")),
                observation: Observation::Counted,
                ..StockLine::default()
            }],
            ..PostingRequest::default()
        },
        &AUTHORITY,
    )
    .await?;

    let m_rw = inv
        .create_material(
            db,
            &manager.scope,
            c2,
            &make_item("C2-RW", "Same-Material Rework", "USD"),
            kg2.id,
            &MaterialTyping::default(),
        )
        .await?;
    inv.record_receipt(
        db,
        &manager.scope,
        c2,
        &PostingRequest {
            request_id: "c2-rw-r1".into(),
            evidence: "PO-C2-RW".into(),
            effective_at: Some(utc_time(2026, 11, 4, 8)),
            lines: vec![StockLine {
                item_id: m_rw.item_id,
                location_id: Some(loc1.id),
                quantity: dec("50"),
                observation: Observation::Measured,
                unit_cost: Some(dec("10")),
                ..StockLine::default()
            }],
            ..PostingRequest::default()
        },
    )
    .await?;
    let tx_rw = inv
        .record_transform(
            db,
            &manager.scope,
            c2,
            &PostingRequest {
                request_id: "c2-rw-xform".into(),
                evidence: "BATCH-C2-RW".into(),
                effective_at: Some(utc_time(2026, 11, 4, 9)),
                inputs: vec![StockLine {
                    item_id: m_rw.item_id,
                    location_id: Some(loc1.id),
                    quantity: dec("20"),
                    observation: Observation::Measured,
                    ..StockLine::default()
                }],
                outputs: vec![StockLine {
                    item_id: m_rw.item_id,
                    location_id: Some(loc2.id),
                    quantity: dec("20"),
                    observation: Observation::Measured,
                    ..StockLine::default()
                }],
                ..PostingRequest::default()
            },
            &AUTHORITY,
        )
        .await?;
    inv.record_production_correction(
        db,
        &manager.scope,
        c2,
        &PostingRequest {
            request_id: "c2-rw-corr".into(),
            evidence: "CORR-C2-RW".into(),
            reason: Some("Trim output weight adjustment".into()),
            corrects_transaction_id: Some(tx_rw.id),
            effective_at: Some(utc_time(2026, 11, 4, 10)),
            lines: vec![StockLine {
                item_id: m_rw.item_id,
                location_id: Some(loc2.id),
                quantity: dec("-5"),
                unit_cost: Some(dec("10")),
                observation: Observation::Counted,
                ..StockLine::default()
            }],
            ..PostingRequest::default()
        },
        &AUTHORITY,
    )
    .await?;

    // Transfer correction updates WACD pool and clears to exact zero on full consumption.
    let m_xfer = inv
        .create_material(
            db,
            &manager.scope,
            c2,
            &make_item("C2-XFER", "Transfer Loss Material", "USD"),
            kg2.id,
            &MaterialTyping::default(),
        )
        .await?;
    inv.record_receipt(
        db,
        &manager.scope,
        c2,
        &PostingRequest {
            request_id: "c2-xfer-r1".into(),
            evidence: "PO-C2-XFER".into(),
            effective_at: Some(utc_time(2026, 11, 5, 8)),
            lines: vec![StockLine {
                item_id: m_xfer.item_id,
                location_id: Some(loc1.id),
                quantity: dec("100"),
                observation: Observation::Measured,
                unit_cost: Some(dec("10")),
                ..StockLine::default()
            }],
            ..PostingRequest::default()
        },
    )
    .await?;
    let tx_xfer = inv
        .record_transfer(
            db,
            &manager.scope,
            c2,
            &PostingRequest {
                request_id: "c2-xfer-move".into(),
                evidence: "XFER-C2-1".into(),
                effective_at: Some(utc_time(2026, 11, 5, 9)),
                lines: vec![StockLine {
                    item_id: m_xfer.item_id,
                    from_location_id: Some(loc1.id),
                    to_location_id: Some(loc2.id),
                    quantity: dec("100"),
                    observation: Observation::Measured,
                    ..StockLine::default()
                }],
                ..PostingRequest::default()
            },
        )
        .await?;
    inv.record_correction(
        db,
        &manager.scope,
        c2,
        &PostingRequest {
            request_id: "c2-xfer-loss".into(),
            evidence: "CORR-C2-XFER".into(),
            reason: Some("Transit loss on arrival".into()),
            corrects_transaction_id: Some(tx_xfer.id),
            effective_at: Some(utc_time(2026, 11, 6, 9)),
            lines: vec![StockLine {
                item_id: m_xfer.item_id,
                location_id: Some(loc2.id),
                quantity: dec("-10"),
                unit_cost: Some(dec("10")),
                observation: Observation::Counted,
                ..StockLine::default()
            }],
            ..PostingRequest::default()
        },
    )
    .await?;

    // Cost-basis settlement on a period-adjusted transform output.
    let m_ain = inv
        .create_material(
            db,
            &manager.scope,
            c2,
            &make_item("C2-AIN", "Adjusted Input", "USD"),
            kg2.id,
            &MaterialTyping::default(),
        )
        .await?;
    let m_aout = inv
        .create_material(
            db,
            &manager.scope,
            c2,
            &make_item("C2-AOUT", "Adjusted Output", "USD"),
            kg2.id,
            &MaterialTyping::default(),
        )
        .await?;
    inv.record_receipt(
        db,
        &manager.scope,
        c2,
        &PostingRequest {
            request_id: "c2-ain-r1".into(),
            evidence: "PO-C2-AIN1".into(),
            effective_at: Some(utc_time(2026, 11, 2, 8)),
            lines: vec![StockLine {
                item_id: m_ain.item_id,
                location_id: Some(loc1.id),
                quantity: dec("50"),
                observation: Observation::Measured,
                unit_cost: Some(dec("10")),
                ..StockLine::default()
            }],
            ..PostingRequest::default()
        },
    )
    .await?;
    let tx_aout = inv
        .record_transform(
            db,
            &manager.scope,
            c2,
            &PostingRequest {
                request_id: "c2-aout-xform".into(),
                evidence: "BATCH-C2-AOUT".into(),
                effective_at: Some(utc_time(2026, 11, 2, 9)),
                inputs: vec![StockLine {
                    item_id: m_ain.item_id,
                    location_id: Some(loc1.id),
                    quantity: dec("50"),
                    observation: Observation::Measured,
                    ..StockLine::default()
                }],
                outputs: vec![StockLine {
                    item_id: m_aout.item_id,
                    location_id: Some(loc1.id),
                    quantity: dec("50"),
                    observation: Observation::Measured,
                    ..StockLine::default()
                }],
                ..PostingRequest::default()
            },
            &AUTHORITY,
        )
        .await?;
    let aout_entry = tx_aout
        .entries
        .iter()
        .find(|e| e.item_id == Some(m_aout.item_id) && e.role == "stock")
        .expect("aout output entry");
    inv.record_receipt(
        db,
        &manager.scope,
        c2,
        &PostingRequest {
            request_id: "c2-ain-r2".into(),
            evidence: "PO-C2-AIN2".into(),
            effective_at: Some(utc_time(2026, 11, 2, 15)),
            lines: vec![StockLine {
                item_id: m_ain.item_id,
                location_id: Some(loc1.id),
                quantity: dec("50"),
                observation: Observation::Measured,
                unit_cost: Some(dec("14")),
                ..StockLine::default()
            }],
            ..PostingRequest::default()
        },
    )
    .await?;

    // Daily WACD correction inflow/outflow ordering scenarios:
    // (a) Negative receipt correction on same day as derived transform output (full & partial).
    let m_neg_in = inv
        .create_material(
            db,
            &manager.scope,
            c2,
            &make_item("C2-NEGIN", "Neg Corr Transform Input", "USD"),
            kg2.id,
            &MaterialTyping::default(),
        )
        .await?;
    let m_neg_out = inv
        .create_material(
            db,
            &manager.scope,
            c2,
            &make_item("C2-NEGOUT", "Neg Corr Full Zero Output", "USD"),
            kg2.id,
            &MaterialTyping::default(),
        )
        .await?;
    let tx_neg_rcpt = inv
        .record_receipt(
            db,
            &manager.scope,
            c2,
            &PostingRequest {
                request_id: "c2-neg-r1".into(),
                evidence: "PO-C2-NEG1".into(),
                effective_at: Some(utc_time(2026, 11, 2, 8)),
                lines: vec![StockLine {
                    item_id: m_neg_out.item_id,
                    location_id: Some(loc1.id),
                    quantity: dec("50"),
                    observation: Observation::Measured,
                    unit_cost: Some(dec("10")),
                    ..StockLine::default()
                }],
                ..PostingRequest::default()
            },
        )
        .await?;
    inv.record_consumption(
        db,
        &manager.scope,
        c2,
        &PostingRequest {
            request_id: "c2-neg-c1".into(),
            evidence: "ISS-C2-NEG1".into(),
            effective_at: Some(utc_time(2026, 11, 3, 8)),
            lines: vec![StockLine {
                item_id: m_neg_out.item_id,
                location_id: Some(loc1.id),
                quantity: dec("50"),
                observation: Observation::Measured,
                ..StockLine::default()
            }],
            ..PostingRequest::default()
        },
    )
    .await?;
    inv.record_receipt(
        db,
        &manager.scope,
        c2,
        &PostingRequest {
            request_id: "c2-neg-in-r1".into(),
            evidence: "PO-C2-NEGIN".into(),
            effective_at: Some(utc_time(2026, 11, 5, 8)),
            lines: vec![StockLine {
                item_id: m_neg_in.item_id,
                location_id: Some(loc1.id),
                quantity: dec("50"),
                observation: Observation::Measured,
                unit_cost: Some(dec("10")),
                ..StockLine::default()
            }],
            ..PostingRequest::default()
        },
    )
    .await?;
    inv.record_transform(
        db,
        &manager.scope,
        c2,
        &PostingRequest {
            request_id: "c2-neg-xform".into(),
            evidence: "BATCH-C2-NEG".into(),
            effective_at: Some(utc_time(2026, 11, 5, 9)),
            inputs: vec![StockLine {
                item_id: m_neg_in.item_id,
                location_id: Some(loc1.id),
                quantity: dec("50"),
                observation: Observation::Measured,
                ..StockLine::default()
            }],
            outputs: vec![StockLine {
                item_id: m_neg_out.item_id,
                location_id: Some(loc1.id),
                quantity: dec("50"),
                observation: Observation::Measured,
                ..StockLine::default()
            }],
            ..PostingRequest::default()
        },
        &AUTHORITY,
    )
    .await?;
    inv.record_correction(
        db,
        &manager.scope,
        c2,
        &PostingRequest {
            request_id: "c2-neg-corr-full".into(),
            evidence: "CORR-C2-NEG-FULL".into(),
            reason: Some("Reverse prior receipt on same day as transform".into()),
            corrects_transaction_id: Some(tx_neg_rcpt.id),
            effective_at: Some(utc_time(2026, 11, 5, 10)),
            lines: vec![StockLine {
                item_id: m_neg_out.item_id,
                location_id: Some(loc1.id),
                quantity: dec("-50"),
                unit_cost: Some(dec("10")),
                observation: Observation::Counted,
                ..StockLine::default()
            }],
            ..PostingRequest::default()
        },
    )
    .await?;

    let m_negp_in = inv
        .create_material(
            db,
            &manager.scope,
            c2,
            &make_item("C2-NEGPIN", "Neg Corr Partial Input", "USD"),
            kg2.id,
            &MaterialTyping::default(),
        )
        .await?;
    let m_negp_out = inv
        .create_material(
            db,
            &manager.scope,
            c2,
            &make_item("C2-NEGPOUT", "Neg Corr Partial Output", "USD"),
            kg2.id,
            &MaterialTyping::default(),
        )
        .await?;
    let tx_negp_rcpt = inv
        .record_receipt(
            db,
            &manager.scope,
            c2,
            &PostingRequest {
                request_id: "c2-negp-r1".into(),
                evidence: "PO-C2-NEGP1".into(),
                effective_at: Some(utc_time(2026, 11, 2, 8)),
                lines: vec![StockLine {
                    item_id: m_negp_out.item_id,
                    location_id: Some(loc1.id),
                    quantity: dec("50"),
                    observation: Observation::Measured,
                    unit_cost: Some(dec("10")),
                    ..StockLine::default()
                }],
                ..PostingRequest::default()
            },
        )
        .await?;
    inv.record_consumption(
        db,
        &manager.scope,
        c2,
        &PostingRequest {
            request_id: "c2-negp-c1".into(),
            evidence: "ISS-C2-NEGP1".into(),
            effective_at: Some(utc_time(2026, 11, 3, 8)),
            lines: vec![StockLine {
                item_id: m_negp_out.item_id,
                location_id: Some(loc1.id),
                quantity: dec("50"),
                observation: Observation::Measured,
                ..StockLine::default()
            }],
            ..PostingRequest::default()
        },
    )
    .await?;
    inv.record_receipt(
        db,
        &manager.scope,
        c2,
        &PostingRequest {
            request_id: "c2-negp-in-r1".into(),
            evidence: "PO-C2-NEGPIN".into(),
            effective_at: Some(utc_time(2026, 11, 5, 8)),
            lines: vec![StockLine {
                item_id: m_negp_in.item_id,
                location_id: Some(loc1.id),
                quantity: dec("50"),
                observation: Observation::Measured,
                unit_cost: Some(dec("10")),
                ..StockLine::default()
            }],
            ..PostingRequest::default()
        },
    )
    .await?;
    inv.record_transform(
        db,
        &manager.scope,
        c2,
        &PostingRequest {
            request_id: "c2-negp-xform".into(),
            evidence: "BATCH-C2-NEGP".into(),
            effective_at: Some(utc_time(2026, 11, 5, 9)),
            inputs: vec![StockLine {
                item_id: m_negp_in.item_id,
                location_id: Some(loc1.id),
                quantity: dec("50"),
                observation: Observation::Measured,
                ..StockLine::default()
            }],
            outputs: vec![StockLine {
                item_id: m_negp_out.item_id,
                location_id: Some(loc1.id),
                quantity: dec("50"),
                observation: Observation::Measured,
                ..StockLine::default()
            }],
            ..PostingRequest::default()
        },
        &AUTHORITY,
    )
    .await?;
    inv.record_correction(
        db,
        &manager.scope,
        c2,
        &PostingRequest {
            request_id: "c2-negp-corr".into(),
            evidence: "CORR-C2-NEGP".into(),
            reason: Some("Partial receipt adjustment on same day as transform".into()),
            corrects_transaction_id: Some(tx_negp_rcpt.id),
            effective_at: Some(utc_time(2026, 11, 5, 10)),
            lines: vec![StockLine {
                item_id: m_negp_out.item_id,
                location_id: Some(loc1.id),
                quantity: dec("-10"),
                unit_cost: Some(dec("10")),
                observation: Observation::Counted,
                ..StockLine::default()
            }],
            ..PostingRequest::default()
        },
    )
    .await?;

    // (b) Earlier-day consumption positive correction before same-day transform.
    let m_ec_in = inv
        .create_material(
            db,
            &manager.scope,
            c2,
            &make_item("C2-ECIN", "Earlier Cons Corr Input", "USD"),
            kg2.id,
            &MaterialTyping::default(),
        )
        .await?;
    let m_ec_out = inv
        .create_material(
            db,
            &manager.scope,
            c2,
            &make_item("C2-ECOUT", "Earlier Cons Corr Output", "USD"),
            kg2.id,
            &MaterialTyping::default(),
        )
        .await?;
    inv.record_receipt(
        db,
        &manager.scope,
        c2,
        &PostingRequest {
            request_id: "c2-ec-r1".into(),
            evidence: "PO-C2-EC1".into(),
            effective_at: Some(utc_time(2026, 11, 1, 8)),
            lines: vec![StockLine {
                item_id: m_ec_in.item_id,
                location_id: Some(loc1.id),
                quantity: dec("40"),
                observation: Observation::Measured,
                unit_cost: Some(dec("10")),
                ..StockLine::default()
            }],
            ..PostingRequest::default()
        },
    )
    .await?;
    let tx_ec_cons = inv
        .record_consumption(
            db,
            &manager.scope,
            c2,
            &PostingRequest {
                request_id: "c2-ec-c1".into(),
                evidence: "ISS-C2-EC1".into(),
                effective_at: Some(utc_time(2026, 11, 2, 8)),
                lines: vec![StockLine {
                    item_id: m_ec_in.item_id,
                    location_id: Some(loc1.id),
                    quantity: dec("40"),
                    observation: Observation::Measured,
                    ..StockLine::default()
                }],
                ..PostingRequest::default()
            },
        )
        .await?;
    inv.record_correction(
        db,
        &manager.scope,
        c2,
        &PostingRequest {
            request_id: "c2-ec-corr".into(),
            evidence: "CORR-C2-EC1".into(),
            reason: Some("Return unused issue from earlier day".into()),
            corrects_transaction_id: Some(tx_ec_cons.id),
            effective_at: Some(utc_time(2026, 11, 5, 8)),
            lines: vec![StockLine {
                item_id: m_ec_in.item_id,
                location_id: Some(loc1.id),
                quantity: dec("10"),
                unit_cost: Some(dec("10")),
                observation: Observation::Counted,
                ..StockLine::default()
            }],
            ..PostingRequest::default()
        },
    )
    .await?;
    inv.record_transform(
        db,
        &manager.scope,
        c2,
        &PostingRequest {
            request_id: "c2-ec-xform".into(),
            evidence: "BATCH-C2-EC".into(),
            effective_at: Some(utc_time(2026, 11, 5, 9)),
            inputs: vec![StockLine {
                item_id: m_ec_in.item_id,
                location_id: Some(loc1.id),
                quantity: dec("10"),
                observation: Observation::Measured,
                ..StockLine::default()
            }],
            outputs: vec![StockLine {
                item_id: m_ec_out.item_id,
                location_id: Some(loc1.id),
                quantity: dec("10"),
                observation: Observation::Measured,
                ..StockLine::default()
            }],
            ..PostingRequest::default()
        },
        &AUTHORITY,
    )
    .await?;

    // (c) Same-day consumption, positive correction, and transform, plus same-day WACD shift.
    let m_sc_in = inv
        .create_material(
            db,
            &manager.scope,
            c2,
            &make_item("C2-SCIN", "Same-Day Cons Corr Input", "USD"),
            kg2.id,
            &MaterialTyping::default(),
        )
        .await?;
    let m_sc_out = inv
        .create_material(
            db,
            &manager.scope,
            c2,
            &make_item("C2-SCOUT", "Same-Day Cons Corr Output", "USD"),
            kg2.id,
            &MaterialTyping::default(),
        )
        .await?;
    inv.record_receipt(
        db,
        &manager.scope,
        c2,
        &PostingRequest {
            request_id: "c2-sc-r1".into(),
            evidence: "PO-C2-SC1".into(),
            effective_at: Some(utc_time(2026, 11, 1, 8)),
            lines: vec![StockLine {
                item_id: m_sc_in.item_id,
                location_id: Some(loc1.id),
                quantity: dec("40"),
                observation: Observation::Measured,
                unit_cost: Some(dec("10")),
                ..StockLine::default()
            }],
            ..PostingRequest::default()
        },
    )
    .await?;
    let tx_sc_cons = inv
        .record_consumption(
            db,
            &manager.scope,
            c2,
            &PostingRequest {
                request_id: "c2-sc-c1".into(),
                evidence: "ISS-C2-SC1".into(),
                effective_at: Some(utc_time(2026, 11, 5, 8)),
                lines: vec![StockLine {
                    item_id: m_sc_in.item_id,
                    location_id: Some(loc1.id),
                    quantity: dec("40"),
                    observation: Observation::Measured,
                    ..StockLine::default()
                }],
                ..PostingRequest::default()
            },
        )
        .await?;
    inv.record_correction(
        db,
        &manager.scope,
        c2,
        &PostingRequest {
            request_id: "c2-sc-corr".into(),
            evidence: "CORR-C2-SC1".into(),
            reason: Some("Same-day consumption return".into()),
            corrects_transaction_id: Some(tx_sc_cons.id),
            effective_at: Some(utc_time(2026, 11, 5, 9)),
            lines: vec![StockLine {
                item_id: m_sc_in.item_id,
                location_id: Some(loc1.id),
                quantity: dec("10"),
                unit_cost: Some(dec("10")),
                observation: Observation::Counted,
                ..StockLine::default()
            }],
            ..PostingRequest::default()
        },
    )
    .await?;
    inv.record_transform(
        db,
        &manager.scope,
        c2,
        &PostingRequest {
            request_id: "c2-sc-xform".into(),
            evidence: "BATCH-C2-SC".into(),
            effective_at: Some(utc_time(2026, 11, 5, 10)),
            inputs: vec![StockLine {
                item_id: m_sc_in.item_id,
                location_id: Some(loc1.id),
                quantity: dec("10"),
                observation: Observation::Measured,
                ..StockLine::default()
            }],
            outputs: vec![StockLine {
                item_id: m_sc_out.item_id,
                location_id: Some(loc1.id),
                quantity: dec("10"),
                observation: Observation::Measured,
                ..StockLine::default()
            }],
            ..PostingRequest::default()
        },
        &AUTHORITY,
    )
    .await?;

    let m_scw = inv
        .create_material(
            db,
            &manager.scope,
            c2,
            &make_item("C2-SCW", "Same-Day WACD Cons Corr", "USD"),
            kg2.id,
            &MaterialTyping::default(),
        )
        .await?;
    inv.record_receipt(
        db,
        &manager.scope,
        c2,
        &PostingRequest {
            request_id: "c2-scw-r1".into(),
            evidence: "PO-C2-SCW1".into(),
            effective_at: Some(utc_time(2026, 11, 1, 8)),
            lines: vec![StockLine {
                item_id: m_scw.item_id,
                location_id: Some(loc1.id),
                quantity: dec("40"),
                observation: Observation::Measured,
                unit_cost: Some(dec("10")),
                ..StockLine::default()
            }],
            ..PostingRequest::default()
        },
    )
    .await?;
    let tx_scw_cons = inv
        .record_consumption(
            db,
            &manager.scope,
            c2,
            &PostingRequest {
                request_id: "c2-scw-c1".into(),
                evidence: "ISS-C2-SCW1".into(),
                effective_at: Some(utc_time(2026, 11, 5, 8)),
                lines: vec![StockLine {
                    item_id: m_scw.item_id,
                    location_id: Some(loc1.id),
                    quantity: dec("40"),
                    observation: Observation::Measured,
                    ..StockLine::default()
                }],
                ..PostingRequest::default()
            },
        )
        .await?;
    inv.record_correction(
        db,
        &manager.scope,
        c2,
        &PostingRequest {
            request_id: "c2-scw-corr".into(),
            evidence: "CORR-C2-SCW1".into(),
            reason: Some("Same-day return before afternoon receipt".into()),
            corrects_transaction_id: Some(tx_scw_cons.id),
            effective_at: Some(utc_time(2026, 11, 5, 9)),
            lines: vec![StockLine {
                item_id: m_scw.item_id,
                location_id: Some(loc1.id),
                quantity: dec("10"),
                unit_cost: Some(dec("15")),
                observation: Observation::Counted,
                ..StockLine::default()
            }],
            ..PostingRequest::default()
        },
    )
    .await?;
    inv.record_receipt(
        db,
        &manager.scope,
        c2,
        &PostingRequest {
            request_id: "c2-scw-r2".into(),
            evidence: "PO-C2-SCW2".into(),
            effective_at: Some(utc_time(2026, 11, 5, 15)),
            lines: vec![StockLine {
                item_id: m_scw.item_id,
                location_id: Some(loc1.id),
                quantity: dec("40"),
                observation: Observation::Measured,
                unit_cost: Some(dec("20")),
                ..StockLine::default()
            }],
            ..PostingRequest::default()
        },
    )
    .await?;

    // (d) Same-day positive correction of a transform input (with explicit output so v_derived_count = 0)
    // followed by a second same-day transform consuming the returned stock.
    let m_ti_in = inv
        .create_material(
            db,
            &manager.scope,
            c2,
            &make_item("C2-TIIN", "Transform Input Return", "USD"),
            kg2.id,
            &MaterialTyping::default(),
        )
        .await?;
    let m_ti_out1 = inv
        .create_material(
            db,
            &manager.scope,
            c2,
            &make_item("C2-TIOUT1", "Transform Explicit Output 1", "USD"),
            kg2.id,
            &MaterialTyping::default(),
        )
        .await?;
    let m_ti_out2 = inv
        .create_material(
            db,
            &manager.scope,
            c2,
            &make_item("C2-TIOUT2", "Transform Derived Output 2", "USD"),
            kg2.id,
            &MaterialTyping::default(),
        )
        .await?;
    inv.record_receipt(
        db,
        &manager.scope,
        c2,
        &PostingRequest {
            request_id: "c2-ti-r1".into(),
            evidence: "PO-C2-TI1".into(),
            effective_at: Some(utc_time(2026, 11, 1, 8)),
            lines: vec![StockLine {
                item_id: m_ti_in.item_id,
                location_id: Some(loc1.id),
                quantity: dec("40"),
                observation: Observation::Measured,
                unit_cost: Some(dec("10")),
                ..StockLine::default()
            }],
            ..PostingRequest::default()
        },
    )
    .await?;
    let tx_ti1 = inv
        .record_transform(
            db,
            &manager.scope,
            c2,
            &PostingRequest {
                request_id: "c2-ti-xform1".into(),
                evidence: "BATCH-C2-TI1".into(),
                effective_at: Some(utc_time(2026, 11, 5, 8)),
                inputs: vec![StockLine {
                    item_id: m_ti_in.item_id,
                    location_id: Some(loc1.id),
                    quantity: dec("40"),
                    observation: Observation::Measured,
                    ..StockLine::default()
                }],
                outputs: vec![StockLine {
                    item_id: m_ti_out1.item_id,
                    location_id: Some(loc1.id),
                    quantity: dec("40"),
                    observation: Observation::Measured,
                    extended_cost: Some(dec("400")),
                    ..StockLine::default()
                }],
                ..PostingRequest::default()
            },
            &AUTHORITY,
        )
        .await?;
    inv.record_production_correction(
        db,
        &manager.scope,
        c2,
        &PostingRequest {
            request_id: "c2-ti-corr".into(),
            evidence: "CORR-C2-TI1".into(),
            reason: Some("Return unused transform input on same day".into()),
            corrects_transaction_id: Some(tx_ti1.id),
            effective_at: Some(utc_time(2026, 11, 5, 9)),
            lines: vec![StockLine {
                item_id: m_ti_in.item_id,
                location_id: Some(loc1.id),
                quantity: dec("10"),
                unit_cost: Some(dec("10")),
                observation: Observation::Counted,
                ..StockLine::default()
            }],
            ..PostingRequest::default()
        },
        &AUTHORITY,
    )
    .await?;
    inv.record_transform(
        db,
        &manager.scope,
        c2,
        &PostingRequest {
            request_id: "c2-ti-xform2".into(),
            evidence: "BATCH-C2-TI2".into(),
            effective_at: Some(utc_time(2026, 11, 5, 10)),
            inputs: vec![StockLine {
                item_id: m_ti_in.item_id,
                location_id: Some(loc1.id),
                quantity: dec("10"),
                observation: Observation::Measured,
                ..StockLine::default()
            }],
            outputs: vec![StockLine {
                item_id: m_ti_out2.item_id,
                location_id: Some(loc1.id),
                quantity: dec("10"),
                observation: Observation::Measured,
                ..StockLine::default()
            }],
            ..PostingRequest::default()
        },
        &AUTHORITY,
    )
    .await?;

    // Intra-day chronological WACD scenarios (effective_at order, not posting order):
    // (e) back-dated Stage 1 transform posted after its downstream Stage 2 transform,
    // (f) morning receipt reversal posted after the transform it must precede,
    // (g) same-day transfer correction funding a same-day transform.
    macro_rules! chrono_material {
        ($sku:expr, $title:expr) => {
            inv.create_material(
                db,
                &manager.scope,
                c2,
                &make_item($sku, $title, "USD"),
                kg2.id,
                &MaterialTyping::default(),
            )
            .await?
        };
    }
    macro_rules! chrono_receipt {
        ($rid:expr, $mat:expr, $qty:expr, $uc:expr, $day:expr, $hour:expr) => {
            inv.record_receipt(
                db,
                &manager.scope,
                c2,
                &PostingRequest {
                    request_id: $rid.into(),
                    evidence: $rid.into(),
                    effective_at: Some(utc_time(2026, 11, $day, $hour)),
                    lines: vec![StockLine {
                        item_id: $mat.item_id,
                        location_id: Some(loc1.id),
                        quantity: dec($qty),
                        observation: Observation::Measured,
                        unit_cost: Some(dec($uc)),
                        ..StockLine::default()
                    }],
                    ..PostingRequest::default()
                },
            )
            .await?
        };
    }
    macro_rules! chrono_transform {
        ($rid:expr, $input:expr, $in_loc:expr, $output:expr, $qty:expr, $day:expr, $hour:expr) => {
            inv.record_transform(
                db,
                &manager.scope,
                c2,
                &PostingRequest {
                    request_id: $rid.into(),
                    evidence: $rid.into(),
                    effective_at: Some(utc_time(2026, 11, $day, $hour)),
                    inputs: vec![StockLine {
                        item_id: $input.item_id,
                        location_id: Some($in_loc),
                        quantity: dec($qty),
                        observation: Observation::Measured,
                        ..StockLine::default()
                    }],
                    outputs: vec![StockLine {
                        item_id: $output.item_id,
                        location_id: Some($in_loc),
                        quantity: dec($qty),
                        observation: Observation::Measured,
                        ..StockLine::default()
                    }],
                    ..PostingRequest::default()
                },
                &AUTHORITY,
            )
            .await?
        };
    }

    // (e) T2 (14:00, B -> C) is posted before back-dated T1 (09:00, A -> B).
    let m_ch_a = chrono_material!("C2-CHA", "Chained Stage 0 Input");
    let m_ch_b = chrono_material!("C2-CHB", "Chained Stage 1 Output");
    let m_ch_c = chrono_material!("C2-CHC", "Chained Stage 2 Output");
    chrono_receipt!("c2-ch-ra", m_ch_a, "50", "10", 1, 8);
    chrono_receipt!("c2-ch-rb", m_ch_b, "50", "20", 1, 9);
    chrono_transform!("c2-ch-t2", m_ch_b, loc1.id, m_ch_c, "50", 5, 14);
    chrono_transform!("c2-ch-t1", m_ch_a, loc1.id, m_ch_b, "50", 5, 9);

    // (f) The 08:00 reversal of the 100 @ 20 receipt is posted after the 09:00 transform.
    let m_rv_in = chrono_material!("C2-RVIN", "Reversal Before Transform Input");
    let m_rv_out = chrono_material!("C2-RVOUT", "Reversal Before Transform Output");
    let tx_rv_r1 = chrono_receipt!("c2-rv-r1", m_rv_in, "100", "20", 1, 8);
    chrono_receipt!("c2-rv-r2", m_rv_in, "100", "10", 2, 8);
    chrono_transform!("c2-rv-xform", m_rv_in, loc1.id, m_rv_out, "80", 5, 9);
    inv.record_correction(
        db,
        &manager.scope,
        c2,
        &PostingRequest {
            request_id: "c2-rv-corr".into(),
            evidence: "CORR-C2-RV".into(),
            reason: Some("Morning reversal of first receipt".into()),
            corrects_transaction_id: Some(tx_rv_r1.id),
            effective_at: Some(utc_time(2026, 11, 5, 8)),
            lines: vec![StockLine {
                item_id: m_rv_in.item_id,
                location_id: Some(loc1.id),
                quantity: dec("-100"),
                unit_cost: Some(dec("20")),
                observation: Observation::Counted,
                ..StockLine::default()
            }],
            ..PostingRequest::default()
        },
    )
    .await?;

    // (g) 08:00 transfer of all stock, 09:00 +5 correction at the destination, 10:00 transform of 15.
    let m_tf_in = chrono_material!("C2-TFIN", "Transfer Correction Funds Input");
    let m_tf_out = chrono_material!("C2-TFOUT", "Transfer Correction Funds Output");
    chrono_receipt!("c2-tf-r1", m_tf_in, "10", "10", 1, 8);
    let tx_tf_move = inv
        .record_transfer(
            db,
            &manager.scope,
            c2,
            &PostingRequest {
                request_id: "c2-tf-move".into(),
                evidence: "XFER-C2-TF".into(),
                effective_at: Some(utc_time(2026, 11, 5, 8)),
                lines: vec![StockLine {
                    item_id: m_tf_in.item_id,
                    from_location_id: Some(loc1.id),
                    to_location_id: Some(loc2.id),
                    quantity: dec("10"),
                    observation: Observation::Measured,
                    ..StockLine::default()
                }],
                ..PostingRequest::default()
            },
        )
        .await?;
    inv.record_correction(
        db,
        &manager.scope,
        c2,
        &PostingRequest {
            request_id: "c2-tf-corr".into(),
            evidence: "CORR-C2-TF".into(),
            reason: Some("Extra stock found on arrival".into()),
            corrects_transaction_id: Some(tx_tf_move.id),
            effective_at: Some(utc_time(2026, 11, 5, 9)),
            lines: vec![StockLine {
                item_id: m_tf_in.item_id,
                location_id: Some(loc2.id),
                quantity: dec("5"),
                unit_cost: Some(dec("10")),
                observation: Observation::Counted,
                ..StockLine::default()
            }],
            ..PostingRequest::default()
        },
    )
    .await?;
    chrono_transform!("c2-tf-xform", m_tf_in, loc2.id, m_tf_out, "15", 5, 10);

    // (h) Same-day consumption + full reversal + later derived transform (high-cost and low-cost).
    let m_pcr_a = chrono_material!("C2-PCRA", "Paired Reversal High Target");
    let m_pcr_x = chrono_material!("C2-PCRX", "Paired Reversal High Input");
    chrono_receipt!("c2-pcr-ra", m_pcr_a, "10", "10", 1, 8);
    chrono_receipt!("c2-pcr-rx", m_pcr_x, "10", "30", 1, 9);
    let tx_pcr_c1 = inv
        .record_consumption(
            db,
            &manager.scope,
            c2,
            &PostingRequest {
                request_id: "c2-pcr-c1".into(),
                evidence: "ISS-C2-PCR1".into(),
                effective_at: Some(utc_time(2026, 11, 5, 8)),
                lines: vec![StockLine {
                    item_id: m_pcr_a.item_id,
                    location_id: Some(loc1.id),
                    quantity: dec("10"),
                    observation: Observation::Measured,
                    ..StockLine::default()
                }],
                ..PostingRequest::default()
            },
        )
        .await?;
    inv.record_correction(
        db,
        &manager.scope,
        c2,
        &PostingRequest {
            request_id: "c2-pcr-k1".into(),
            evidence: "CORR-C2-PCR1".into(),
            reason: Some("Full reversal of morning consumption".into()),
            corrects_transaction_id: Some(tx_pcr_c1.id),
            effective_at: Some(utc_time(2026, 11, 5, 9)),
            lines: vec![StockLine {
                item_id: m_pcr_a.item_id,
                location_id: Some(loc1.id),
                quantity: dec("10"),
                unit_cost: Some(dec("10")),
                observation: Observation::Counted,
                ..StockLine::default()
            }],
            ..PostingRequest::default()
        },
    )
    .await?;
    chrono_transform!("c2-pcr-t1", m_pcr_x, loc1.id, m_pcr_a, "10", 5, 10);

    let m_pcr_b = chrono_material!("C2-PCRB", "Paired Reversal Low Target");
    let m_pcr_y = chrono_material!("C2-PCRY", "Paired Reversal Low Input");
    chrono_receipt!("c2-pcr-rb", m_pcr_b, "10", "10", 1, 8);
    chrono_receipt!("c2-pcr-ry", m_pcr_y, "10", "2", 1, 9);
    let tx_pcr_c2 = inv
        .record_consumption(
            db,
            &manager.scope,
            c2,
            &PostingRequest {
                request_id: "c2-pcr-c2".into(),
                evidence: "ISS-C2-PCR2".into(),
                effective_at: Some(utc_time(2026, 11, 5, 8)),
                lines: vec![StockLine {
                    item_id: m_pcr_b.item_id,
                    location_id: Some(loc1.id),
                    quantity: dec("10"),
                    observation: Observation::Measured,
                    ..StockLine::default()
                }],
                ..PostingRequest::default()
            },
        )
        .await?;
    inv.record_correction(
        db,
        &manager.scope,
        c2,
        &PostingRequest {
            request_id: "c2-pcr-k2".into(),
            evidence: "CORR-C2-PCR2".into(),
            reason: Some("Full reversal of morning consumption".into()),
            corrects_transaction_id: Some(tx_pcr_c2.id),
            effective_at: Some(utc_time(2026, 11, 5, 9)),
            lines: vec![StockLine {
                item_id: m_pcr_b.item_id,
                location_id: Some(loc1.id),
                quantity: dec("10"),
                unit_cost: Some(dec("10")),
                observation: Observation::Counted,
                ..StockLine::default()
            }],
            ..PostingRequest::default()
        },
    )
    .await?;
    chrono_transform!("c2-pcr-t2", m_pcr_y, loc1.id, m_pcr_b, "10", 5, 10);

    // (i) Two-sided same-day transfer correction + later receipt reversal.
    let m_tfc = chrono_material!("C2-TFC", "Two-Sided Transfer Correction");
    let tx_tfc_r1 = chrono_receipt!("c2-tfc-r1", m_tfc, "10", "10", 1, 8);
    chrono_receipt!("c2-tfc-r2", m_tfc, "10", "30", 2, 8);
    let tx_tfc_tr = inv
        .record_transfer(
            db,
            &manager.scope,
            c2,
            &PostingRequest {
                request_id: "c2-tfc-tr".into(),
                evidence: "XFER-C2-TFC".into(),
                effective_at: Some(utc_time(2026, 11, 5, 8)),
                lines: vec![StockLine {
                    item_id: m_tfc.item_id,
                    from_location_id: Some(loc1.id),
                    to_location_id: Some(loc2.id),
                    quantity: dec("5"),
                    observation: Observation::Measured,
                    ..StockLine::default()
                }],
                ..PostingRequest::default()
            },
        )
        .await?;
    inv.record_correction(
        db,
        &manager.scope,
        c2,
        &PostingRequest {
            request_id: "c2-tfc-k1".into(),
            evidence: "CORR-C2-TFC1".into(),
            reason: Some("Two-sided transfer correction".into()),
            corrects_transaction_id: Some(tx_tfc_tr.id),
            effective_at: Some(utc_time(2026, 11, 5, 9)),
            lines: vec![
                StockLine {
                    item_id: m_tfc.item_id,
                    location_id: Some(loc1.id),
                    quantity: dec("-5"),
                    unit_cost: Some(dec("20")),
                    observation: Observation::Counted,
                    ..StockLine::default()
                },
                StockLine {
                    item_id: m_tfc.item_id,
                    location_id: Some(loc2.id),
                    quantity: dec("5"),
                    unit_cost: Some(dec("20")),
                    observation: Observation::Counted,
                    ..StockLine::default()
                },
            ],
            ..PostingRequest::default()
        },
    )
    .await?;
    inv.record_correction(
        db,
        &manager.scope,
        c2,
        &PostingRequest {
            request_id: "c2-tfc-k2".into(),
            evidence: "CORR-C2-TFC2".into(),
            reason: Some("Reverse first receipt after transfer correction".into()),
            corrects_transaction_id: Some(tx_tfc_r1.id),
            effective_at: Some(utc_time(2026, 11, 5, 10)),
            lines: vec![StockLine {
                item_id: m_tfc.item_id,
                location_id: Some(loc1.id),
                quantity: dec("-10"),
                unit_cost: Some(dec("10")),
                observation: Observation::Counted,
                ..StockLine::default()
            }],
            ..PostingRequest::default()
        },
    )
    .await?;

    // (j) Two-sided correction of an earlier-day transfer and of a receipt must stay together in Step 2b.
    let m_etfc = chrono_material!("C2-ETFC", "Earlier Transfer Two-Sided Corr");
    chrono_receipt!("c2-etfc-r1", m_etfc, "10", "30", 1, 8);
    let tx_etfc_tr = inv
        .record_transfer(
            db,
            &manager.scope,
            c2,
            &PostingRequest {
                request_id: "c2-etfc-tr".into(),
                evidence: "XFER-C2-ETFC".into(),
                effective_at: Some(utc_time(2026, 11, 1, 9)),
                lines: vec![StockLine {
                    item_id: m_etfc.item_id,
                    from_location_id: Some(loc1.id),
                    to_location_id: Some(loc2.id),
                    quantity: dec("10"),
                    observation: Observation::Measured,
                    ..StockLine::default()
                }],
                ..PostingRequest::default()
            },
        )
        .await?;
    inv.record_consumption(
        db,
        &manager.scope,
        c2,
        &PostingRequest {
            request_id: "c2-etfc-c1".into(),
            evidence: "ISS-C2-ETFC1".into(),
            effective_at: Some(utc_time(2026, 11, 2, 8)),
            lines: vec![StockLine {
                item_id: m_etfc.item_id,
                location_id: Some(loc2.id),
                quantity: dec("10"),
                observation: Observation::Measured,
                ..StockLine::default()
            }],
            ..PostingRequest::default()
        },
    )
    .await?;
    chrono_receipt!("c2-etfc-r2", m_etfc, "10", "10", 4, 8);
    inv.record_consumption(
        db,
        &manager.scope,
        c2,
        &PostingRequest {
            request_id: "c2-etfc-c2".into(),
            evidence: "ISS-C2-ETFC2".into(),
            effective_at: Some(utc_time(2026, 11, 5, 8)),
            lines: vec![StockLine {
                item_id: m_etfc.item_id,
                location_id: Some(loc1.id),
                quantity: dec("5"),
                observation: Observation::Measured,
                ..StockLine::default()
            }],
            ..PostingRequest::default()
        },
    )
    .await?;
    inv.record_correction(
        db,
        &manager.scope,
        c2,
        &PostingRequest {
            request_id: "c2-etfc-k1".into(),
            evidence: "CORR-C2-ETFC1".into(),
            reason: Some("Two-sided correction of earlier-day transfer".into()),
            corrects_transaction_id: Some(tx_etfc_tr.id),
            effective_at: Some(utc_time(2026, 11, 5, 9)),
            lines: vec![
                StockLine {
                    item_id: m_etfc.item_id,
                    location_id: Some(loc1.id),
                    quantity: dec("-5"),
                    unit_cost: Some(dec("30")),
                    observation: Observation::Counted,
                    ..StockLine::default()
                },
                StockLine {
                    item_id: m_etfc.item_id,
                    location_id: Some(loc2.id),
                    quantity: dec("5"),
                    unit_cost: Some(dec("30")),
                    observation: Observation::Counted,
                    ..StockLine::default()
                },
            ],
            ..PostingRequest::default()
        },
    )
    .await?;

    let m_erfc = chrono_material!("C2-ERFC", "Earlier Receipt Two-Sided Corr");
    let tx_erfc_r1 = chrono_receipt!("c2-erfc-r1", m_erfc, "10", "100", 1, 8);
    inv.record_consumption(
        db,
        &manager.scope,
        c2,
        &PostingRequest {
            request_id: "c2-erfc-c1".into(),
            evidence: "ISS-C2-ERFC1".into(),
            effective_at: Some(utc_time(2026, 11, 2, 8)),
            lines: vec![StockLine {
                item_id: m_erfc.item_id,
                location_id: Some(loc1.id),
                quantity: dec("10"),
                observation: Observation::Measured,
                ..StockLine::default()
            }],
            ..PostingRequest::default()
        },
    )
    .await?;
    chrono_receipt!("c2-erfc-r2", m_erfc, "10", "10", 4, 8);
    inv.record_consumption(
        db,
        &manager.scope,
        c2,
        &PostingRequest {
            request_id: "c2-erfc-c2".into(),
            evidence: "ISS-C2-ERFC2".into(),
            effective_at: Some(utc_time(2026, 11, 5, 8)),
            lines: vec![StockLine {
                item_id: m_erfc.item_id,
                location_id: Some(loc1.id),
                quantity: dec("5"),
                observation: Observation::Measured,
                ..StockLine::default()
            }],
            ..PostingRequest::default()
        },
    )
    .await?;
    inv.record_correction(
        db,
        &manager.scope,
        c2,
        &PostingRequest {
            request_id: "c2-erfc-k1".into(),
            evidence: "CORR-C2-ERFC1".into(),
            reason: Some("Two-sided location correction of earlier receipt".into()),
            corrects_transaction_id: Some(tx_erfc_r1.id),
            effective_at: Some(utc_time(2026, 11, 5, 9)),
            lines: vec![
                StockLine {
                    item_id: m_erfc.item_id,
                    location_id: Some(loc1.id),
                    quantity: dec("-5"),
                    unit_cost: Some(dec("100")),
                    observation: Observation::Counted,
                    ..StockLine::default()
                },
                StockLine {
                    item_id: m_erfc.item_id,
                    location_id: Some(loc2.id),
                    quantity: dec("5"),
                    unit_cost: Some(dec("100")),
                    observation: Observation::Counted,
                    ..StockLine::default()
                },
            ],
            ..PostingRequest::default()
        },
    )
    .await?;
    let etfc_open = inv
        .get_material_valuation(db, &manager.scope, c2, m_etfc.item_id, None)
        .await?;
    let erfc_open = inv
        .get_material_valuation(db, &manager.scope, c2, m_erfc.item_id, None)
        .await?;
    check(
        "two-sided corrections preserve open-month valuation before period close",
        eq_dec(&etfc_open.summary.on_hand_quantity, "5")
            && eq_dec(&etfc_open.summary.total_value, "50")
            && eq_dec(&erfc_open.summary.on_hand_quantity, "5")
            && eq_dec(&erfc_open.summary.total_value, "50"),
    )?;

    // (k) Back-dated same-day positive corrections of consumption and transform input run chronologically.
    let m_bdc = chrono_material!("C2-BDC", "Backdated Positive Cons Corr");
    chrono_receipt!("c2-bdc-r1", m_bdc, "10", "10", 1, 8);
    let tx_bdc_c1 = inv
        .record_consumption(
            db,
            &manager.scope,
            c2,
            &PostingRequest {
                request_id: "c2-bdc-c1".into(),
                evidence: "ISS-C2-BDC1".into(),
                effective_at: Some(utc_time(2026, 11, 5, 11)),
                lines: vec![StockLine {
                    item_id: m_bdc.item_id,
                    location_id: Some(loc1.id),
                    quantity: dec("10"),
                    observation: Observation::Measured,
                    ..StockLine::default()
                }],
                ..PostingRequest::default()
            },
        )
        .await?;
    inv.record_correction(
        db,
        &manager.scope,
        c2,
        &PostingRequest {
            request_id: "c2-bdc-k1".into(),
            evidence: "CORR-C2-BDC1".into(),
            reason: Some("Back-dated same-day positive correction".into()),
            corrects_transaction_id: Some(tx_bdc_c1.id),
            effective_at: Some(utc_time(2026, 11, 5, 9)),
            lines: vec![StockLine {
                item_id: m_bdc.item_id,
                location_id: Some(loc1.id),
                quantity: dec("5"),
                unit_cost: Some(dec("10")),
                observation: Observation::Counted,
                ..StockLine::default()
            }],
            ..PostingRequest::default()
        },
    )
    .await?;
    inv.record_consumption(
        db,
        &manager.scope,
        c2,
        &PostingRequest {
            request_id: "c2-bdc-c2".into(),
            evidence: "ISS-C2-BDC2".into(),
            effective_at: Some(utc_time(2026, 11, 5, 10)),
            lines: vec![StockLine {
                item_id: m_bdc.item_id,
                location_id: Some(loc1.id),
                quantity: dec("5"),
                observation: Observation::Measured,
                ..StockLine::default()
            }],
            ..PostingRequest::default()
        },
    )
    .await?;

    let m_bdti = chrono_material!("C2-BDTI", "Backdated Positive Xform Input");
    let m_bdto = chrono_material!("C2-BDTO", "Backdated Positive Xform Output");
    chrono_receipt!("c2-bdt-r1", m_bdti, "10", "10", 1, 8);
    let tx_bdt = chrono_transform!("c2-bdt-t1", m_bdti, loc1.id, m_bdto, "10", 5, 11);
    inv.record_production_correction(
        db,
        &manager.scope,
        c2,
        &PostingRequest {
            request_id: "c2-bdt-k1".into(),
            evidence: "CORR-C2-BDT1".into(),
            reason: Some("Back-dated same-day transform input return".into()),
            corrects_transaction_id: Some(tx_bdt.id),
            effective_at: Some(utc_time(2026, 11, 5, 9)),
            lines: vec![StockLine {
                item_id: m_bdti.item_id,
                location_id: Some(loc1.id),
                quantity: dec("5"),
                unit_cost: Some(dec("10")),
                observation: Observation::Counted,
                ..StockLine::default()
            }],
            ..PostingRequest::default()
        },
        &AUTHORITY,
    )
    .await?;
    inv.record_consumption(
        db,
        &manager.scope,
        c2,
        &PostingRequest {
            request_id: "c2-bdt-c2".into(),
            evidence: "ISS-C2-BDT2".into(),
            effective_at: Some(utc_time(2026, 11, 5, 10)),
            lines: vec![StockLine {
                item_id: m_bdti.item_id,
                location_id: Some(loc1.id),
                quantity: dec("5"),
                observation: Observation::Measured,
                ..StockLine::default()
            }],
            ..PostingRequest::default()
        },
    )
    .await?;

    // (l) Negative explicit inflow correction clamped to 0 at post time recovers explicit unit_cost on close.
    let m_clmp = chrono_material!("C2-CLMP", "Clamped Negative Explicit Corr");
    let tx_clmp_r1 = inv
        .record_receipt(
            db,
            &manager.scope,
            c2,
            &PostingRequest {
                request_id: "c2-clmp-r1".into(),
                evidence: "PO-C2-CLMP".into(),
                effective_at: Some(utc_time(2026, 11, 1, 8)),
                lines: vec![StockLine {
                    item_id: m_clmp.item_id,
                    location_id: Some(loc1.id),
                    quantity: dec("10"),
                    observation: Observation::Measured,
                    ..StockLine::default()
                }],
                ..PostingRequest::default()
            },
        )
        .await?;
    let clmp_r1_entry = tx_clmp_r1
        .entries
        .iter()
        .find(|e| e.role == "stock")
        .expect("clmp receipt entry");
    inv.record_correction(
        db,
        &manager.scope,
        c2,
        &PostingRequest {
            request_id: "c2-clmp-k1".into(),
            evidence: "CORR-C2-CLMP".into(),
            reason: Some("Return damaged units before invoice arrived".into()),
            corrects_transaction_id: Some(tx_clmp_r1.id),
            effective_at: Some(utc_time(2026, 11, 2, 8)),
            lines: vec![StockLine {
                item_id: m_clmp.item_id,
                location_id: Some(loc1.id),
                quantity: dec("-4"),
                observation: Observation::Counted,
                unit_cost: Some(dec("10")),
                ..StockLine::default()
            }],
            ..PostingRequest::default()
        },
    )
    .await?;
    inv.record_cost_basis(
        db,
        &manager.scope,
        c2,
        &CostBasisRequest {
            request_id: "c2-clmp-cb".into(),
            transaction_entry_id: clmp_r1_entry.id,
            unit_cost: None,
            extended_cost: Some(dec("100")),
            evidence: "INV-C2-CLMP".into(),
            reason: None,
        },
    )
    .await?;

    // Backdated issue draw pool + subsequent issue revaluation (October 2026 on Company 2):
    // 1) Receive 10 for 100 on Oct 01, receive 10 for 200 on Oct 03, issue 15 on Oct 04 (-225, leaving 5 worth 75),
    //    then post a backdated 5-unit issue on Oct 02 -> draws -50 from Oct 02 pool (10 worth 100, NOT -75 from all-time 5 worth 75),
    //    and automatically revalues Oct 04 depleting issue by -25 (-250 total) so Oct 04 depletes to exact 0,
    //    followed by Oct 05 receipt +10 for 120 and Oct 06/07 depletion to prove zero ghost value carry-over.
    let m_bd1 = inv
        .create_material(
            db,
            &manager.scope,
            c2,
            &make_item("C2-BD1", "Backdated Draw Depletion", "USD"),
            kg2.id,
            &MaterialTyping::default(),
        )
        .await?;
    inv.record_receipt(
        db,
        &manager.scope,
        c2,
        &PostingRequest {
            request_id: "c2-bd1-r1".into(),
            evidence: "PO-BD1-D1".into(),
            effective_at: Some(utc_time(2026, 10, 1, 8)),
            lines: vec![StockLine {
                item_id: m_bd1.item_id,
                location_id: Some(loc1.id),
                quantity: dec("10"),
                observation: Observation::Measured,
                extended_cost: Some(dec("100")),
                ..StockLine::default()
            }],
            ..PostingRequest::default()
        },
    )
    .await?;
    inv.record_receipt(
        db,
        &manager.scope,
        c2,
        &PostingRequest {
            request_id: "c2-bd1-r3".into(),
            evidence: "PO-BD1-D3".into(),
            effective_at: Some(utc_time(2026, 10, 3, 8)),
            lines: vec![StockLine {
                item_id: m_bd1.item_id,
                location_id: Some(loc1.id),
                quantity: dec("10"),
                observation: Observation::Measured,
                extended_cost: Some(dec("200")),
                ..StockLine::default()
            }],
            ..PostingRequest::default()
        },
    )
    .await?;
    let tx_bd1_d4 = inv
        .record_consumption(
            db,
            &manager.scope,
            c2,
            &PostingRequest {
                request_id: "c2-bd1-i4".into(),
                evidence: "ISS-BD1-D4".into(),
                effective_at: Some(utc_time(2026, 10, 4, 10)),
                lines: vec![StockLine {
                    item_id: m_bd1.item_id,
                    location_id: Some(loc1.id),
                    quantity: dec("15"),
                    observation: Observation::Measured,
                    ..StockLine::default()
                }],
                ..PostingRequest::default()
            },
        )
        .await?;
    let bd1_d4_initial = tx_bd1_d4
        .entries
        .iter()
        .find(|e| e.role == "stock")
        .expect("bd1 d4 stock");
    check(
        "day-4 issue of 15 units initially books -225 at running average 15",
        eq_dec(
            bd1_d4_initial.extended_cost.as_deref().unwrap_or(""),
            "-225",
        ) && eq_dec(bd1_d4_initial.unit_cost.as_deref().unwrap_or(""), "15"),
    )?;

    let tx_bd1_d2 = inv
        .record_consumption(
            db,
            &manager.scope,
            c2,
            &PostingRequest {
                request_id: "c2-bd1-i2-backdated".into(),
                evidence: "ISS-BD1-D2".into(),
                effective_at: Some(utc_time(2026, 10, 2, 10)),
                lines: vec![StockLine {
                    item_id: m_bd1.item_id,
                    location_id: Some(loc1.id),
                    quantity: dec("5"),
                    observation: Observation::Measured,
                    ..StockLine::default()
                }],
                ..PostingRequest::default()
            },
        )
        .await?;
    let bd1_d2_entry = tx_bd1_d2
        .entries
        .iter()
        .find(|e| e.role == "stock")
        .expect("bd1 d2 stock");
    let bd1_val_d2 = inv
        .get_material_valuation(db, &manager.scope, c2, m_bd1.item_id, Some("2026-10-02"))
        .await?;
    let bd1_val_d3 = inv
        .get_material_valuation(db, &manager.scope, c2, m_bd1.item_id, Some("2026-10-03"))
        .await?;
    let bd1_val_d4 = inv
        .get_material_valuation(db, &manager.scope, c2, m_bd1.item_id, Some("2026-10-04"))
        .await?;
    let bd1_d4_reloaded = inv
        .get_transaction(db, &manager.scope, c2, tx_bd1_d4.id)
        .await?;
    let bd1_d4_after = bd1_d4_reloaded
        .entries
        .iter()
        .find(|e| e.role == "stock")
        .expect("bd1 d4 reloaded stock");
    let bd1_reval_entries = inv
        .list_cost_entries(
            db,
            &manager.scope,
            c2,
            &CostEntryFilter {
                item_id: Some(m_bd1.item_id),
                entry_kind: Some(CostEntryKind::Revaluation),
                ..CostEntryFilter::default()
            },
        )
        .await?;
    check(
        "backdated day-2 issue draws -50 from day-2 pool (5 worth 50 on day 2) and revalues day-4 depleting issue to -250",
        eq_dec(bd1_d2_entry.unit_cost.as_deref().unwrap_or(""), "10")
            && eq_dec(bd1_d2_entry.extended_cost.as_deref().unwrap_or(""), "-50")
            && eq_dec(&bd1_val_d2.summary.on_hand_quantity, "5")
            && eq_dec(&bd1_val_d2.summary.unit_cost, "10")
            && eq_dec(&bd1_val_d2.summary.total_value, "50")
            && eq_dec(&bd1_val_d3.summary.on_hand_quantity, "15")
            && eq_dec(&bd1_val_d3.summary.total_value, "250")
            && eq_dec(bd1_d4_after.extended_cost.as_deref().unwrap_or(""), "-250")
            && eq_dec(&bd1_val_d4.summary.on_hand_quantity, "0")
            && eq_dec(&bd1_val_d4.summary.total_value, "0")
            && bd1_reval_entries.len() == 1
            && eq_dec(&bd1_reval_entries[0].extended_cost, "-25"),
    )?;

    inv.record_receipt(
        db,
        &manager.scope,
        c2,
        &PostingRequest {
            request_id: "c2-bd1-r5".into(),
            evidence: "PO-BD1-D5".into(),
            effective_at: Some(utc_time(2026, 10, 5, 8)),
            lines: vec![StockLine {
                item_id: m_bd1.item_id,
                location_id: Some(loc1.id),
                quantity: dec("10"),
                observation: Observation::Measured,
                extended_cost: Some(dec("120")),
                ..StockLine::default()
            }],
            ..PostingRequest::default()
        },
    )
    .await?;
    let tx_bd1_d6 = inv
        .record_consumption(
            db,
            &manager.scope,
            c2,
            &PostingRequest {
                request_id: "c2-bd1-i6".into(),
                evidence: "ISS-BD1-D6".into(),
                effective_at: Some(utc_time(2026, 10, 6, 10)),
                lines: vec![StockLine {
                    item_id: m_bd1.item_id,
                    location_id: Some(loc1.id),
                    quantity: dec("4"),
                    observation: Observation::Measured,
                    ..StockLine::default()
                }],
                ..PostingRequest::default()
            },
        )
        .await?;
    let bd1_d6_entry = tx_bd1_d6
        .entries
        .iter()
        .find(|e| e.role == "stock")
        .expect("bd1 d6 stock");
    let bd1_val_d6 = inv
        .get_material_valuation(db, &manager.scope, c2, m_bd1.item_id, Some("2026-10-06"))
        .await?;
    check(
        "post-depletion receipt and issue carry zero residual value from prior backdated cycle",
        eq_dec(bd1_d6_entry.unit_cost.as_deref().unwrap_or(""), "12")
            && eq_dec(bd1_d6_entry.extended_cost.as_deref().unwrap_or(""), "-48")
            && eq_dec(&bd1_val_d6.summary.on_hand_quantity, "6")
            && eq_dec(&bd1_val_d6.summary.total_value, "72"),
    )?;

    // 2) Partial subsequent issue (-12 on Oct 04) revalued on backdated Oct 02 draw (-5), then depleted on Oct 05 (-3).
    let m_bd2 = inv
        .create_material(
            db,
            &manager.scope,
            c2,
            &make_item("C2-BD2", "Backdated Draw Partial Revaluation", "USD"),
            kg2.id,
            &MaterialTyping::default(),
        )
        .await?;
    inv.record_receipt(
        db,
        &manager.scope,
        c2,
        &PostingRequest {
            request_id: "c2-bd2-r1".into(),
            evidence: "PO-BD2-D1".into(),
            effective_at: Some(utc_time(2026, 10, 1, 8)),
            lines: vec![StockLine {
                item_id: m_bd2.item_id,
                location_id: Some(loc1.id),
                quantity: dec("10"),
                observation: Observation::Measured,
                extended_cost: Some(dec("100")),
                ..StockLine::default()
            }],
            ..PostingRequest::default()
        },
    )
    .await?;
    inv.record_receipt(
        db,
        &manager.scope,
        c2,
        &PostingRequest {
            request_id: "c2-bd2-r3".into(),
            evidence: "PO-BD2-D3".into(),
            effective_at: Some(utc_time(2026, 10, 3, 8)),
            lines: vec![StockLine {
                item_id: m_bd2.item_id,
                location_id: Some(loc1.id),
                quantity: dec("10"),
                observation: Observation::Measured,
                extended_cost: Some(dec("200")),
                ..StockLine::default()
            }],
            ..PostingRequest::default()
        },
    )
    .await?;
    inv.record_consumption(
        db,
        &manager.scope,
        c2,
        &PostingRequest {
            request_id: "c2-bd2-i4".into(),
            evidence: "ISS-BD2-D4".into(),
            effective_at: Some(utc_time(2026, 10, 4, 10)),
            lines: vec![StockLine {
                item_id: m_bd2.item_id,
                location_id: Some(loc1.id),
                quantity: dec("12"),
                observation: Observation::Measured,
                ..StockLine::default()
            }],
            ..PostingRequest::default()
        },
    )
    .await?;
    inv.record_consumption(
        db,
        &manager.scope,
        c2,
        &PostingRequest {
            request_id: "c2-bd2-i2-backdated".into(),
            evidence: "ISS-BD2-D2".into(),
            effective_at: Some(utc_time(2026, 10, 2, 10)),
            lines: vec![StockLine {
                item_id: m_bd2.item_id,
                location_id: Some(loc1.id),
                quantity: dec("5"),
                observation: Observation::Measured,
                ..StockLine::default()
            }],
            ..PostingRequest::default()
        },
    )
    .await?;
    let bd2_val_d4 = inv
        .get_material_valuation(db, &manager.scope, c2, m_bd2.item_id, Some("2026-10-04"))
        .await?;
    let tx_bd2_d5 = inv
        .record_consumption(
            db,
            &manager.scope,
            c2,
            &PostingRequest {
                request_id: "c2-bd2-i5-deplete".into(),
                evidence: "ISS-BD2-D5".into(),
                effective_at: Some(utc_time(2026, 10, 5, 10)),
                lines: vec![StockLine {
                    item_id: m_bd2.item_id,
                    location_id: Some(loc1.id),
                    quantity: dec("3"),
                    observation: Observation::Measured,
                    ..StockLine::default()
                }],
                ..PostingRequest::default()
            },
        )
        .await?;
    let bd2_d5_entry = tx_bd2_d5
        .entries
        .iter()
        .find(|e| e.role == "stock")
        .expect("bd2 d5 stock");
    let bd2_val_d5 = inv
        .get_material_valuation(db, &manager.scope, c2, m_bd2.item_id, None)
        .await?;
    check(
        "partial subsequent issue is revalued to -200 and later 3-unit depletion clears exact remainder",
        eq_dec(&bd2_val_d4.summary.on_hand_quantity, "3")
            && eq_dec(&bd2_val_d4.summary.total_value, "50")
            && eq_dec(
                bd2_d5_entry.extended_cost.as_deref().unwrap_or(""),
                "-50",
            )
            && eq_dec(&bd2_val_d5.summary.on_hand_quantity, "0")
            && eq_dec(&bd2_val_d5.summary.total_value, "0"),
    )?;

    // Reviewed monthly closing preview_digest concurrency proof (Facade, Agent Plans, and PageContracts UI):
    // Preview C2 Oct 2026 -> revise cost basis on c2-bd1-r5 (keeping line_count and adjustment_count identical!)
    let bd1_r5_entry_id = inv
        .list_cost_entries(
            db,
            &manager.scope,
            c2,
            &CostEntryFilter {
                item_id: Some(m_bd1.item_id),
                entry_kind: Some(CostEntryKind::Posting),
                from_date: Some("2026-10-05".into()),
                to_date: Some("2026-10-05".into()),
                ..CostEntryFilter::default()
            },
        )
        .await?
        .first()
        .expect("bd1 r5 posting entry")
        .transaction_entry_id;

    let c2_oct_p1 = inv
        .preview_period_closing(db, &manager.scope, c2, 2026, 10)
        .await?;
    // Revise c2-bd1-r5 from 120 to 150 (+30): line_count (2) and adjustment_count (0) stay identical, amounts change!
    inv.record_cost_basis(
        db,
        &manager.scope,
        c2,
        &CostBasisRequest {
            request_id: "c2-bd1-r5-cb1".into(),
            transaction_entry_id: bd1_r5_entry_id,
            unit_cost: None,
            extended_cost: Some(dec("150")),
            evidence: "INV-BD1-150".into(),
            reason: None,
        },
    )
    .await?;
    let stale_facade_close = inv
        .close_period(
            db,
            &manager.scope,
            c2,
            &ClosePeriodRequest {
                request_id: "c2-oct-stale-facade".into(),
                period_year: 2026,
                period_month: 10,
                preview_digest: c2_oct_p1.preview_digest.clone(),
                note: Some("Attempt with stale preview".into()),
            },
        )
        .await;
    let fresh_from_facade = inv
        .preview_period_closing(db, &manager.scope, c2, 2026, 10)
        .await?;
    let c2_closings_after_stale = inv
        .list_period_closings(db, &manager.scope, c2, Some(2026), Some(10), None)
        .await?;
    check(
        "facade refuses stale review even when counts match and a separate preview shows current figures",
        matches!(stale_facade_close, Err(InvError::ClosingPreviewChanged))
            && fresh_from_facade.preview_digest != c2_oct_p1.preview_digest
            && fresh_from_facade.lines.len() == c2_oct_p1.lines.len()
            && fresh_from_facade.adjustments.len() == c2_oct_p1.adjustments.len()
            && eq_dec(&fresh_from_facade.totals[0].closing_value, "90")
            && c2_closings_after_stale.is_empty(),
    )?;

    let digest_2 = fresh_from_facade.preview_digest;
    let c2_oct_agent_op = vec![PlannedOperation {
        key: "factory.inventory.closing.record".into(),
        input: json!({
            "company_id": c2,
            "request_id": "c2-oct-agent-stale",
            "period_year": 2026,
            "period_month": 10,
            "preview_digest": digest_2,
            "note": "Agent reviewed October closing",
        }),
    }];
    let agent_preview_ok = plans
        .preview(db, &manager.browser, &c2_oct_agent_op)
        .await?;
    let mut closer = sign_in(db, app, "manager@example.test").await?;
    app.user
        .choose_company(
            db,
            &closer.browser.token,
            &closer.scope.csrf,
            Some(c2),
            &Default::default(),
        )
        .await?;
    closer.scope = app.security.guard(db, &closer.browser.token).await?;
    let page = app
        .services
        .get::<PageService<Scope, bilibi_database::Error>>("factory/inventory.pages")?;
    let mut closing_page = page
        .0
        .mount(PageRequest {
            db,
            operation: "closings",
            scope: Some(&closer.scope),
            path: &HashMap::new(),
            query: &HashMap::from([
                ("year".into(), "2026".into()),
                ("month".into(), "10".into()),
            ]),
            body: &[],
            framed: false,
        })
        .await?
        .ok_or("closings page is not live")?;
    let open_review = json!({"type": "open_close_modal"});
    let confirmation = live_event(db, &mut *closing_page, &closer, open_review.clone()).await?;
    check(
        "live closing confirmation shows the original review",
        confirmation.html.contains("id=\"close-period-form\"")
            && confirmation.html.contains(&format!("value=\"{digest_2}\"")),
    )?;
    inv.record_cost_basis(
        db,
        &admin.scope,
        c2,
        &CostBasisRequest {
            request_id: "c2-bd1-r5-cb2".into(),
            transaction_entry_id: bd1_r5_entry_id,
            unit_cost: None,
            extended_cost: Some(dec("180")),
            evidence: "INV-BD1-180".into(),
            reason: None,
        },
    )
    .await?;
    let stale_agent_commit = plans
        .commit(db, &manager.scope, &manager.browser, &c2_oct_agent_op)
        .await;
    check(
        "agent commit refuses stale review with only a digest field error",
        agent_preview_ok["valid"] == true
            && matches!(stale_agent_commit, Err(bilibi_agent_api::Error::PlanRejected(ref results))
                if results[0]["error"]["fields"].as_object()
                    .is_some_and(|fields| fields.len() == 1 && fields.contains_key("preview_digest"))),
    )?;
    let submit = |digest: &str| {
        json!({"type": "commit_closing", "closing[preview_digest]": digest,
               "closing[note]": "Confirmed after reviewing the closing figures"})
    };
    let refreshed = live_event(db, &mut *closing_page, &closer, submit(&digest_2)).await?;
    check(
        "stale live submit closes confirmation and shows the updated value",
        refreshed.html.contains("Closing figures changed.")
            && refreshed.html.contains("108.00 USD")
            && !refreshed.html.contains("id=\"close-period-form\""),
    )?;
    let fresh_digest = inv
        .preview_period_closing(db, &manager.scope, c2, 2026, 10)
        .await?
        .preview_digest;
    let replay = live_event(db, &mut *closing_page, &closer, submit(&fresh_digest)).await?;
    check(
        "live submit without a reopened review cannot record a closing",
        !replay.html.contains("id=\"close-period-form\"")
            && inv
                .list_period_closings(db, &manager.scope, c2, Some(2026), Some(10), None)
                .await?
                .is_empty(),
    )?;
    let reopened = live_event(db, &mut *closing_page, &closer, open_review).await?;
    check(
        "reopening live review shows the fresh confirmation",
        fresh_digest != digest_2 && reopened.html.contains(&format!("value=\"{fresh_digest}\"")),
    )?;
    live_event(db, &mut *closing_page, &closer, submit(&fresh_digest)).await?;
    let confirmed = inv
        .list_period_closings(db, &manager.scope, c2, Some(2026), Some(10), None)
        .await?;
    check(
        "fresh live confirmation records exactly one closing at the updated value",
        confirmed.len() == 1
            && confirmed[0].run_number == 1
            && eq_dec(&confirmed[0].totals[0].closing_value, "108"),
    )?;

    for (sku, receipt_first) in [("C2-DAILY-A", false), ("C2-DAILY-B", true)] {
        let material = chrono_material!(sku, "Daily weighted-average material");
        chrono_receipt!(&format!("{sku}-opening"), material, "10", "10", 1, 8);
        if receipt_first {
            chrono_receipt!(&format!("{sku}-afternoon"), material, "10", "30", 5, 15);
        }
        let issue = inv
            .record_consumption(
                db,
                &manager.scope,
                c2,
                &PostingRequest {
                    request_id: format!("{sku}-issue"),
                    evidence: format!("{sku}-issue"),
                    effective_at: Some(utc_time(2026, 11, 5, 9)),
                    lines: vec![StockLine {
                        item_id: material.item_id,
                        location_id: Some(loc1.id),
                        quantity: dec("5"),
                        observation: Observation::Measured,
                        ..StockLine::default()
                    }],
                    ..PostingRequest::default()
                },
            )
            .await?;
        if !receipt_first {
            chrono_receipt!(&format!("{sku}-afternoon"), material, "10", "30", 5, 15);
        }
        let booked = inv
            .get_transaction(db, &manager.scope, c2, issue.id)
            .await?;
        let valuation = inv
            .get_material_valuation(db, &manager.scope, c2, material.item_id, None)
            .await?;
        check(
            "both posting orders value the same-day issue at 100 and the remaining stock at 300",
            booked.entries.iter().any(|entry| {
                entry.role == "stock"
                    && eq_dec(entry.extended_cost.as_deref().unwrap_or(""), "-100")
            }) && eq_dec(&valuation.summary.on_hand_quantity, "15")
                && eq_dec(&valuation.summary.total_value, "300"),
        )?;
    }

    let relocation = chrono_material!("C2-MOVE", "Relocation material");
    let relocate_line = |location_id, quantity: &str, unit_cost: Option<&str>| StockLine {
        item_id: relocation.item_id,
        location_id: Some(location_id),
        quantity: dec(quantity),
        unit_cost: unit_cost.map(dec),
        observation: Observation::Counted,
        ..StockLine::default()
    };
    let priced_receipt = inv
        .record_receipt(
            db,
            &manager.scope,
            c2,
            &PostingRequest {
                request_id: "c2-priced-locations".into(),
                evidence: "Receipt with two unit costs".into(),
                effective_at: Some(utc_time(2026, 11, 14, 8)),
                lines: vec![
                    relocate_line(loc1.id, "5", Some("10")),
                    relocate_line(loc2.id, "5", Some("30")),
                ],
                ..PostingRequest::default()
            },
        )
        .await?;
    let moved = inv
        .record_correction(
            db,
            &manager.scope,
            c2,
            &PostingRequest {
                request_id: "c2-relocate-priced-stock".into(),
                evidence: "Location recount".into(),
                reason: Some("Move stock to the counted location".into()),
                corrects_transaction_id: Some(priced_receipt.id),
                effective_at: Some(utc_time(2026, 11, 15, 8)),
                lines: vec![
                    relocate_line(loc1.id, "-5", Some("20")),
                    relocate_line(loc2.id, "2", Some("20")),
                    relocate_line(loc2.id, "3", Some("20")),
                ],
                ..PostingRequest::default()
            },
        )
        .await?;
    check(
        "explicit relocation uses the submitted rate across split legs",
        eq_dec(
            moved.entries[0].extended_cost.as_deref().unwrap_or(""),
            "-100",
        ) && eq_dec(
            moved.entries[2].extended_cost.as_deref().unwrap_or(""),
            "40",
        ) && eq_dec(
            moved.entries[4].extended_cost.as_deref().unwrap_or(""),
            "60",
        ),
    )?;

    let mixed_source = chrono_material!("C2-MIX-SOURCE", "Mixed allocation input");
    let mixed_first = chrono_material!("C2-MIX-FIRST", "Mixed allocation first output");
    let mixed_second = inv
        .create_material(
            db,
            &manager.scope,
            c2,
            &make_item("C2-MIX-SECOND", "Mixed allocation second output", "USD"),
            bag2.id,
            &MaterialTyping::default(),
        )
        .await?;
    chrono_receipt!("c2-mixed-source", mixed_source, "10", "10", 16, 8);
    let mixed_line = |item_id| StockLine {
        item_id,
        location_id: Some(loc1.id),
        quantity: dec("10"),
        observation: Observation::Measured,
        ..StockLine::default()
    };
    let mut mixed = PostingRequest {
        request_id: "c2-mixed-output-units".into(),
        evidence: "Mixed output cost sheet".into(),
        effective_at: Some(utc_time(2026, 11, 16, 10)),
        inputs: vec![mixed_line(mixed_source.item_id)],
        outputs: vec![
            mixed_line(mixed_first.item_id),
            mixed_line(mixed_second.item_id),
        ],
        variance: Some(bilibi_factory_inventory::Variance::Shared {
            evidence: "Output measurements".into(),
            reconciliation_basis: "Separate native units".into(),
        }),
        ..PostingRequest::default()
    };
    let refused = inv
        .record_transform(db, &manager.scope, c2, &mixed, &AUTHORITY)
        .await;
    check(
        "unpriced outputs with unlike native units are refused",
        matches!(refused, Err(InvError::TransformOutputCostRequired)),
    )?;
    let foreign_output = inv
        .create_material(
            db,
            &manager.scope,
            c2,
            &make_item("C2-FOREIGN-OUT", "Different currency output", "EUR"),
            kg2.id,
            &MaterialTyping::default(),
        )
        .await?;
    let mut foreign = mixed.clone();
    foreign.request_id = "c2-mixed-output-currency".into();
    foreign.outputs = vec![mixed_line(foreign_output.item_id)];
    foreign.variance = None;
    check(
        "unpriced output in a different currency is refused",
        matches!(
            inv.record_transform(db, &manager.scope, c2, &foreign, &AUTHORITY)
                .await,
            Err(InvError::TransformOutputCostRequired)
        ),
    )?;
    foreign.outputs[0].extended_cost = Some(dec("40"));
    foreign.outputs[0].quantity = dec("4");
    foreign.outputs.push(StockLine {
        quantity: dec("6"),
        ..mixed_line(mixed_first.item_id)
    });
    check(
        "a priced foreign output cannot leave the entire input value to an unpriced output",
        matches!(
            inv.record_transform(db, &manager.scope, c2, &foreign, &AUTHORITY)
                .await,
            Err(InvError::TransformOutputCostRequired)
        ),
    )?;
    mixed.outputs[0].extended_cost = Some(dec("40"));
    mixed.outputs[1].extended_cost = Some(dec("60"));
    inv.record_transform(db, &manager.scope, c2, &mixed, &AUTHORITY)
        .await?;

    let past_source = chrono_material!("C2-PAST-SOURCE", "Correction input");
    let past_output = chrono_material!("C2-PAST-OUTPUT", "Correction output");
    chrono_receipt!("c2-past-source", past_source, "5", "30", 17, 8);
    chrono_receipt!("c2-past-output", past_output, "10", "10", 17, 8);
    let later = chrono_transform!(
        "c2-past-transform",
        past_source,
        loc1.id,
        past_output,
        "5",
        18,
        10
    );
    let mut draw = PostingRequest {
        request_id: "c2-past-correction".into(),
        evidence: "Earlier stock correction".into(),
        reason: Some("Correct the earlier movement".into()),
        corrects_transaction_id: Some(later.id),
        effective_at: Some(utc_time(2026, 11, 18, 9)),
        lines: vec![StockLine {
            item_id: past_output.item_id,
            location_id: Some(loc1.id),
            quantity: dec("-5"),
            unit_cost: Some(dec("10")),
            observation: Observation::Measured,
            ..StockLine::default()
        }],
        ..PostingRequest::default()
    };
    inv.record_production_correction(db, &manager.scope, c2, &draw, &AUTHORITY)
        .await?;
    draw.request_id = "c2-past-issue".into();
    draw.effective_at = Some(utc_time(2026, 11, 18, 9) + Duration::from_secs(1800));
    draw.reason = None;
    draw.corrects_transaction_id = None;
    draw.lines[0].quantity = dec("5");
    draw.lines[0].unit_cost = None;
    inv.record_consumption(db, &manager.scope, c2, &draw)
        .await?;
    check(
        "backdated correction and issue spend opening stock and preserve the later output cost",
        eq_dec(
            &inv.get_material_valuation(db, &manager.scope, c2, past_output.item_id, None)
                .await?
                .summary
                .total_value,
            "150",
        ),
    )?;

    let m_exact = chrono_material!("C2-EXACT", "Explicit correction material");
    let prior_receipt = chrono_receipt!("c2-exact-r1", m_exact, "10", "10", 6, 8);
    inv.record_correction(
        db,
        &manager.scope,
        c2,
        &PostingRequest {
            request_id: "c2-exact-correction".into(),
            evidence: "Count correction".into(),
            reason: Some("Revise the receipt count".into()),
            corrects_transaction_id: Some(prior_receipt.id),
            effective_at: Some(utc_time(2026, 11, 7, 8)),
            lines: vec![StockLine {
                item_id: m_exact.item_id,
                location_id: Some(loc1.id),
                quantity: dec("-10"),
                extended_cost: Some(dec("50")),
                observation: Observation::Counted,
                ..StockLine::default()
            }],
            ..PostingRequest::default()
        },
    )
    .await?;
    chrono_receipt!("c2-exact-r2", m_exact, "10", "20", 7, 15);
    let exact = inv
        .get_material_valuation(db, &manager.scope, c2, m_exact.item_id, None)
        .await?;
    check(
        "daily replay restores the submitted correction after the original draw emptied stock",
        eq_dec(&exact.summary.on_hand_quantity, "10") && eq_dec(&exact.summary.total_value, "250"),
    )?;

    let m_carry = chrono_material!("C2-CARRY", "Opening value material");
    let carry_receipt = chrono_receipt!("c2-carry-opening", m_carry, "10", "10", 26, 12);
    let m_date = chrono_material!("C2-DATE", "Effective date material");
    let mut boundary_receipt = PostingRequest {
        request_id: "c2-date-nov".into(),
        evidence: "Month-end receipt".into(),
        effective_at: Some(utc_time(2026, 11, 30, 23) + Duration::from_secs(1800)),
        lines: vec![StockLine {
            item_id: m_date.item_id,
            location_id: Some(loc1.id),
            quantity: dec("10"),
            unit_cost: Some(dec("10")),
            observation: Observation::Counted,
            ..StockLine::default()
        }],
        ..PostingRequest::default()
    };
    inv.record_receipt(db, &manager.scope, c2, &boundary_receipt)
        .await?;

    let review_material = chrono_material!("C2-REVIEW", "Reviewed cost material");
    let review_receipt = chrono_receipt!("c2-review-receipt", review_material, "20", "10", 20, 8);
    let mut review_issue = PostingRequest {
        request_id: "c2-review-nov-issue".into(),
        evidence: "Consume reviewed stock".into(),
        effective_at: Some(utc_time(2026, 11, 21, 8)),
        lines: vec![StockLine {
            item_id: review_material.item_id,
            location_id: Some(loc1.id),
            quantity: dec("10"),
            observation: Observation::Measured,
            ..StockLine::default()
        }],
        ..PostingRequest::default()
    };
    inv.record_consumption(db, &manager.scope, c2, &review_issue)
        .await?;
    let replay_material = chrono_material!("C2-REPLAY", "Open settlement material");
    let replay_nov_receipt =
        chrono_receipt!("c2-replay-nov-receipt", replay_material, "10", "10", 20, 8);
    let mut replay_issue_request = review_issue.clone();
    replay_issue_request.request_id = "c2-replay-nov-issue".into();
    replay_issue_request.lines[0].item_id = replay_material.item_id;
    replay_issue_request.lines[0].quantity = dec("5");
    inv.record_consumption(db, &manager.scope, c2, &replay_issue_request)
        .await?;
    let paused_material = chrono_material!("C2-PAUSE", "Settled depleted material");
    let depleted_receipt = chrono_receipt!("c2-pause-original", paused_material, "10", "10", 26, 8);
    let mut depleted_issue = review_issue.clone();
    depleted_issue.request_id = "c2-pause-deplete".into();
    depleted_issue.effective_at = Some(utc_time(2026, 11, 27, 8));
    depleted_issue.lines[0].item_id = paused_material.item_id;
    inv.record_consumption(db, &manager.scope, c2, &depleted_issue)
        .await?;
    let new_receipt = PostingRequest {
        request_id: "c2-pause-new-receipt".into(),
        evidence: "New stock receipt".into(),
        effective_at: Some(utc_time(2026, 12, 2, 8)),
        lines: vec![StockLine {
            unit_cost: Some(dec("10")),
            ..depleted_issue.lines[0].clone()
        }],
        ..PostingRequest::default()
    };
    let split_input = chrono_material!("C2-SPLIT-IN", "Split input");
    let settled_output = chrono_material!("C2-SPLIT-A", "Settled output");
    let sibling_output = chrono_material!("C2-SPLIT-B", "Sibling output");
    let downstream_output = chrono_material!("C2-SPLIT-NEXT", "Downstream output");
    chrono_receipt!("c2-split-receipt", split_input, "20", "5", 26, 8);
    let split = inv
        .record_transform(
            db,
            &manager.scope,
            c2,
            &PostingRequest {
                request_id: "c2-split-transform".into(),
                evidence: "Split material into two equal outputs".into(),
                effective_at: Some(utc_time(2026, 11, 26, 10)),
                inputs: vec![StockLine {
                    item_id: split_input.item_id,
                    location_id: Some(loc1.id),
                    quantity: dec("20"),
                    observation: Observation::Measured,
                    ..StockLine::default()
                }],
                outputs: [settled_output.item_id, sibling_output.item_id]
                    .into_iter()
                    .map(|item_id| StockLine {
                        item_id,
                        location_id: Some(loc1.id),
                        quantity: dec("10"),
                        observation: Observation::Measured,
                        ..StockLine::default()
                    })
                    .collect(),
                ..PostingRequest::default()
            },
            &AUTHORITY,
        )
        .await?;
    chrono_transform!(
        "c2-split-downstream",
        sibling_output,
        loc1.id,
        downstream_output,
        "2",
        27,
        10
    );
    let backdated = chrono_material!("C2-BACKDATED-COST", "Backdated correction cost");
    chrono_receipt!("c2-backdated-opening", backdated, "10", "40", 1, 8);
    let later_receipt = inv
        .record_receipt(
            db,
            &manager.scope,
            c2,
            &PostingRequest {
                request_id: "c2-backdated-receipt".into(),
                evidence: "Two counted lines".into(),
                effective_at: Some(utc_time(2026, 11, 3, 8)),
                lines: vec![
                    StockLine {
                        item_id: backdated.item_id,
                        location_id: Some(loc1.id),
                        quantity: dec("5"),
                        unit_cost: Some(dec("10")),
                        observation: Observation::Counted,
                        ..StockLine::default()
                    };
                    2
                ],
                ..PostingRequest::default()
            },
        )
        .await?;
    for (request_id, quantity, booked, balance) in [
        ("c2-backdated-negative", "-2", "-20", "480"),
        ("c2-backdated-positive", "2", "20", "500"),
    ] {
        let correction = inv
            .record_correction(
                db,
                &manager.scope,
                c2,
                &PostingRequest {
                    request_id: request_id.into(),
                    corrects_transaction_id: Some(later_receipt.id),
                    reason: Some("Correct the earlier count".into()),
                    evidence: "Counted quantity".into(),
                    effective_at: Some(utc_time(2026, 11, 2, 8)),
                    lines: vec![StockLine {
                        item_id: backdated.item_id,
                        location_id: Some(loc1.id),
                        quantity: dec(quantity),
                        unit_cost: Some(dec("10")),
                        observation: Observation::Counted,
                        ..StockLine::default()
                    }],
                    ..PostingRequest::default()
                },
            )
            .await?;
        let correction = inv
            .get_transaction(db, &manager.scope, c2, correction.id)
            .await?;
        let valuation = inv
            .get_material_valuation(db, &manager.scope, c2, backdated.item_id, None)
            .await?;
        check(
            &format!("{request_id} retains its submitted cost during open replay"),
            correction.entries.iter().any(|entry| {
                entry.role == "stock"
                    && eq_dec(entry.extended_cost.as_deref().unwrap_or(""), booked)
            }) && eq_dec(&valuation.summary.total_value, balance),
        )?;
    }
    let mut partial_corrections = Vec::new();
    let mut equal_rate_correction = None;
    for (sku, rates, partial_cost) in [
        ("C2-RATES-LOW-FIRST", ["10", "30"], "350"),
        ("C2-RATES-HIGH-FIRST", ["30", "10"], "350"),
        ("C2-RATES-EQUAL", ["10", "10"], "150"),
    ] {
        let material = chrono_material!(sku, "Partial correction material");
        let root = inv
            .record_receipt(
                db,
                &manager.scope,
                c2,
                &PostingRequest {
                    request_id: format!("{sku}-receipt"),
                    evidence: "Two receipt lines at one location".into(),
                    effective_at: Some(utc_time(2026, 11, 24, 8)),
                    lines: rates
                        .map(|rate| StockLine {
                            item_id: material.item_id,
                            location_id: Some(loc1.id),
                            quantity: dec("10"),
                            unit_cost: Some(dec(rate)),
                            observation: Observation::Measured,
                            ..StockLine::default()
                        })
                        .to_vec(),
                    ..PostingRequest::default()
                },
            )
            .await?;
        let mut partial = PostingRequest {
            request_id: format!("{sku}-partial"),
            corrects_transaction_id: Some(root.id),
            reason: Some("Correct the receipt quantity".into()),
            evidence: "Counted quantity".into(),
            effective_at: Some(utc_time(2026, 11, 25, 8)),
            lines: vec![StockLine {
                item_id: material.item_id,
                location_id: Some(loc1.id),
                quantity: dec("-5"),
                observation: Observation::Measured,
                ..StockLine::default()
            }],
            ..PostingRequest::default()
        };
        let refusal = inv
            .record_correction(db, &manager.scope, c2, &partial)
            .await;
        check(
            &format!("{sku} refuses an unpriced partial correction"),
            matches!(refusal, Err(InvError::CorrectionCostRequired)),
        )?;
        partial.lines[0].observation = Observation::Counted;
        if rates[0] != rates[1] {
            for (quantity, expected) in [("-2", "-40"), ("2", "40")] {
                let mut count = partial.clone();
                count.request_id = format!("{sku}-count-{quantity}");
                count.lines[0].quantity = dec(quantity);
                let counted = inv
                    .record_correction(db, &manager.scope, c2, &count)
                    .await?;
                check(
                    &format!("{sku} prices a count of {quantity} at the average of both receipts"),
                    counted.entries.iter().any(|entry| {
                        entry.role == "stock"
                            && eq_dec(entry.extended_cost.as_deref().unwrap_or(""), expected)
                    }),
                )?;
            }
        }
        partial.lines[0].extended_cost = Some(dec("50"));
        let posted = inv
            .record_correction(db, &manager.scope, c2, &partial)
            .await?;
        if rates[0] == rates[1] {
            equal_rate_correction = Some((material.item_id, entry_id(&root, 0), posted.id));
        }
        check(
            &format!("{sku} books the explicit correction cost"),
            posted.entries.iter().any(|entry| {
                entry.role == "stock" && eq_dec(entry.extended_cost.as_deref().unwrap_or(""), "-50")
            }),
        )?;
        partial_corrections.push((material.item_id, partial_cost));
    }
    let revised_input = chrono_material!("C2-AGREED-IN", "Agreed rate input");
    let agreed_output = chrono_material!("C2-AGREED-OUT", "Agreed rate output");
    let revised_input_receipt =
        chrono_receipt!("c2-agreed-in-receipt", revised_input, "20", "10", 24, 8);
    let agreed_output_line = StockLine {
        item_id: agreed_output.item_id,
        location_id: Some(loc1.id),
        quantity: dec("10"),
        observation: Observation::Measured,
        ..StockLine::default()
    };
    let agreed_transform = inv
        .record_transform(
            db,
            &manager.scope,
            c2,
            &PostingRequest {
                request_id: "c2-agreed-transform".into(),
                evidence: "Two equally priced output lines".into(),
                effective_at: Some(utc_time(2026, 11, 24, 10)),
                inputs: vec![StockLine {
                    item_id: revised_input.item_id,
                    quantity: dec("20"),
                    ..agreed_output_line.clone()
                }],
                outputs: vec![agreed_output_line.clone(); 2],
                ..PostingRequest::default()
            },
            &AUTHORITY,
        )
        .await?;
    let agreed_correction = inv
        .record_production_correction(
            db,
            &manager.scope,
            c2,
            &PostingRequest {
                request_id: "c2-agreed-correction".into(),
                corrects_transaction_id: Some(agreed_transform.id),
                reason: Some("Correct output quantity".into()),
                evidence: "Counted output".into(),
                effective_at: Some(utc_time(2026, 11, 25, 8)),
                lines: vec![StockLine {
                    quantity: dec("-5"),
                    unit_cost: Some(dec("10")),
                    ..agreed_output_line
                }],
                ..PostingRequest::default()
            },
            &AUTHORITY,
        )
        .await?;
    check(
        "the output correction posts at the submitted 10 per unit",
        agreed_correction.entries.iter().any(|entry| {
            entry.role == "stock" && eq_dec(entry.extended_cost.as_deref().unwrap_or(""), "-50")
        }),
    )?;
    let c2_nov_p1 = inv
        .preview_period_closing(db, &manager.scope, c2, 2026, 11)
        .await?;
    let c2_nov_r1 = inv
        .close_period(
            db,
            &manager.scope,
            c2,
            &ClosePeriodRequest {
                request_id: "c2-nov-close-r1".into(),
                period_year: 2026,
                period_month: 11,
                preview_digest: c2_nov_p1.preview_digest,
                note: Some("Company 2 November close".into()),
            },
        )
        .await?;
    let c2_line = |item_id: i64| {
        &c2_nov_r1
            .lines
            .iter()
            .find(|l| l.line.item_id == item_id)
            .expect("c2 line")
            .line
    };
    check(
        "closing preserves the submitted partial correction costs",
        partial_corrections.iter().all(|(item, value)| {
            eq_dec(&c2_line(*item).closing_quantity, "15")
                && eq_dec(&c2_line(*item).closing_value, value)
        }),
    )?;
    check(
        "closing preserves relocation value and accepts explicitly priced mixed-unit outputs",
        eq_dec(&c2_line(relocation.item_id).closing_quantity, "10")
            && eq_dec(&c2_line(relocation.item_id).closing_value, "200")
            && eq_dec(&c2_line(relocation.item_id).adjustment_value, "0")
            && eq_dec(&c2_line(mixed_first.item_id).closing_value, "40")
            && eq_dec(&c2_line(mixed_second.item_id).closing_value, "60")
            && eq_dec(&c2_line(past_output.item_id).closing_value, "150"),
    )?;
    check(
        "transform recalculation subtracts explicit output cost before allocating derived outputs",
        eq_dec(&c2_line(m_texp.item_id).closing_value, "70")
            && eq_dec(&c2_line(m_tder.item_id).closing_value, "930")
            && eq_dec(&c2_line(m_tder.item_id).adjustment_value, "0"),
    )?;
    check(
        "same-day derived transform output correction and same-material rework match cleanly",
        eq_dec(&c2_line(m_tdst.item_id).closing_quantity, "45")
            && eq_dec(&c2_line(m_tdst.item_id).closing_value, "540")
            && eq_dec(&c2_line(m_rw.item_id).closing_quantity, "45")
            && eq_dec(&c2_line(m_rw.item_id).closing_value, "450"),
    )?;
    check(
        "transfer correction updates WACD pool to 90 kg / 900.00",
        eq_dec(&c2_line(m_xfer.item_id).closing_quantity, "90")
            && eq_dec(&c2_line(m_xfer.item_id).closing_value, "900"),
    )?;
    check(
        "The same-day receipt revalues the derived output to 600 before closing",
        eq_dec(&c2_line(m_aout.item_id).closing_value, "600")
            && eq_dec(&c2_line(m_aout.item_id).adjustment_value, "0"),
    )?;
    check(
        "negative receipt corrections draw down after same-day derived transform outputs",
        eq_dec(&c2_line(m_neg_out.item_id).closing_quantity, "0")
            && eq_dec(&c2_line(m_neg_out.item_id).closing_value, "0")
            && eq_dec(&c2_line(m_negp_out.item_id).closing_quantity, "40")
            && eq_dec(&c2_line(m_negp_out.item_id).closing_value, "400"),
    )?;
    let ec_in_val = inv
        .get_material_valuation(db, &manager.scope, c2, m_ec_in.item_id, None)
        .await?;
    check(
        "earlier-day consumption positive correction pools before same-day transform",
        eq_dec(&c2_line(m_ec_in.item_id).closing_quantity, "0")
            && eq_dec(&c2_line(m_ec_in.item_id).closing_value, "0")
            && eq_dec(&c2_line(m_ec_in.item_id).adjustment_value, "0")
            && eq_dec(&ec_in_val.summary.total_value, "0")
            && eq_dec(&c2_line(m_ec_out.item_id).closing_quantity, "10")
            && eq_dec(&c2_line(m_ec_out.item_id).closing_value, "100")
            && eq_dec(&c2_line(m_ec_out.item_id).adjustment_value, "0"),
    )?;
    let sc_in_val = inv
        .get_material_valuation(db, &manager.scope, c2, m_sc_in.item_id, None)
        .await?;
    check(
        "same-day positive correction uses its submitted cost before a later consumption",
        eq_dec(&c2_line(m_sc_in.item_id).closing_quantity, "0")
            && eq_dec(&c2_line(m_sc_in.item_id).closing_value, "0")
            && eq_dec(&c2_line(m_sc_in.item_id).adjustment_value, "0")
            && eq_dec(&sc_in_val.summary.total_value, "0")
            && eq_dec(&c2_line(m_sc_out.item_id).closing_quantity, "10")
            && eq_dec(&c2_line(m_sc_out.item_id).closing_value, "100")
            && eq_dec(&c2_line(m_scw.item_id).closing_quantity, "50")
            && eq_dec(&c2_line(m_scw.item_id).closing_value, "750")
            && eq_dec(&c2_line(m_scw.item_id).closing_unit_cost, "15")
            && eq_dec(&c2_line(m_scw.item_id).adjustment_value, "0"),
    )?;
    check(
        "same-day positive correction of transform input re-enters pool before later transform",
        eq_dec(&c2_line(m_ti_in.item_id).closing_quantity, "0")
            && eq_dec(&c2_line(m_ti_in.item_id).closing_value, "0")
            && eq_dec(&c2_line(m_ti_out1.item_id).closing_value, "400")
            && eq_dec(&c2_line(m_ti_out2.item_id).closing_quantity, "10")
            && eq_dec(&c2_line(m_ti_out2.item_id).closing_value, "100")
            && eq_dec(&c2_line(m_ti_out2.item_id).adjustment_value, "0"),
    )?;

    check(
        "back-dated chained transforms value in effective_at order, not posting order",
        eq_dec(&c2_line(m_ch_a.item_id).closing_value, "0")
            && eq_dec(&c2_line(m_ch_b.item_id).closing_quantity, "50")
            && eq_dec(&c2_line(m_ch_b.item_id).closing_value, "750")
            && eq_dec(&c2_line(m_ch_c.item_id).closing_quantity, "50")
            && eq_dec(&c2_line(m_ch_c.item_id).closing_value, "750"),
    )?;
    check(
        "same-day morning receipt reversal draws down before the transform consumes the pool",
        eq_dec(&c2_line(m_rv_in.item_id).closing_quantity, "20")
            && eq_dec(&c2_line(m_rv_in.item_id).closing_value, "200")
            && eq_dec(&c2_line(m_rv_out.item_id).closing_quantity, "80")
            && eq_dec(&c2_line(m_rv_out.item_id).closing_value, "800"),
    )?;
    let tf_in_val = inv
        .get_material_valuation(db, &manager.scope, c2, m_tf_in.item_id, None)
        .await?;
    check(
        "same-day transfer correction enters the pool before the transform",
        eq_dec(&c2_line(m_tf_in.item_id).closing_quantity, "0")
            && eq_dec(&c2_line(m_tf_in.item_id).closing_value, "0")
            && eq_dec(&tf_in_val.summary.on_hand_quantity, "0")
            && eq_dec(&tf_in_val.summary.total_value, "0")
            && eq_dec(&c2_line(m_tf_out.item_id).closing_quantity, "15")
            && eq_dec(&c2_line(m_tf_out.item_id).closing_value, "150"),
    )?;
    let pcr_a_val = inv
        .get_material_valuation(db, &manager.scope, c2, m_pcr_a.item_id, None)
        .await?;
    let pcr_b_val = inv
        .get_material_valuation(db, &manager.scope, c2, m_pcr_b.item_id, None)
        .await?;
    check(
        "same-day consumption reversal followed by derived transform preserves exact value",
        eq_dec(&c2_line(m_pcr_a.item_id).closing_quantity, "20")
            && eq_dec(&c2_line(m_pcr_a.item_id).closing_value, "400")
            && eq_dec(&pcr_a_val.summary.total_value, "400")
            && eq_dec(&c2_line(m_pcr_b.item_id).closing_quantity, "20")
            && eq_dec(&c2_line(m_pcr_b.item_id).closing_value, "120")
            && eq_dec(&pcr_b_val.summary.total_value, "120"),
    )?;
    let tfc_val = inv
        .get_material_valuation(db, &manager.scope, c2, m_tfc.item_id, None)
        .await?;
    check(
        "two-sided same-day transfer correction before receipt reversal preserves exact value",
        eq_dec(&c2_line(m_tfc.item_id).closing_quantity, "10")
            && eq_dec(&c2_line(m_tfc.item_id).closing_value, "300")
            && eq_dec(&tfc_val.summary.total_value, "300"),
    )?;
    let etfc_val = inv
        .get_material_valuation(db, &manager.scope, c2, m_etfc.item_id, None)
        .await?;
    let erfc_val = inv
        .get_material_valuation(db, &manager.scope, c2, m_erfc.item_id, None)
        .await?;
    check(
        "two-sided corrections of earlier transfers and receipts stay paired in Step 2b",
        eq_dec(&c2_line(m_etfc.item_id).closing_quantity, "5")
            && eq_dec(&c2_line(m_etfc.item_id).closing_value, "50")
            && eq_dec(&etfc_val.summary.total_value, "50")
            && eq_dec(&c2_line(m_erfc.item_id).closing_quantity, "5")
            && eq_dec(&c2_line(m_erfc.item_id).closing_value, "50")
            && eq_dec(&erfc_val.summary.total_value, "50"),
    )?;
    inv.record_receipt(
        db,
        &manager.scope,
        c2,
        &PostingRequest {
            request_id: "c2-bdc-dec-rcpt".into(),
            evidence: "PO-C2-BDC-DEC".into(),
            effective_at: Some(utc_time(2026, 12, 1, 8)),
            lines: vec![StockLine {
                item_id: m_bdc.item_id,
                location_id: Some(loc1.id),
                quantity: dec("10"),
                observation: Observation::Measured,
                unit_cost: Some(dec("10")),
                ..StockLine::default()
            }],
            ..PostingRequest::default()
        },
    )
    .await?;
    let bdc_val = inv
        .get_material_valuation(db, &manager.scope, c2, m_bdc.item_id, None)
        .await?;
    let bdti_val = inv
        .get_material_valuation(db, &manager.scope, c2, m_bdti.item_id, None)
        .await?;
    check(
        "back-dated same-day positive corrections run chronologically and conserve cost",
        eq_dec(&c2_line(m_bdc.item_id).closing_quantity, "0")
            && eq_dec(&c2_line(m_bdc.item_id).closing_value, "0")
            && eq_dec(&bdc_val.summary.on_hand_quantity, "10")
            && eq_dec(&bdc_val.summary.total_value, "100")
            && eq_dec(&c2_line(m_bdti.item_id).closing_quantity, "0")
            && eq_dec(&c2_line(m_bdti.item_id).closing_value, "0")
            && eq_dec(&bdti_val.summary.total_value, "0")
            && eq_dec(&c2_line(m_bdto.item_id).closing_quantity, "10")
            && eq_dec(&c2_line(m_bdto.item_id).closing_value, "100"),
    )?;
    let clmp_val = inv
        .get_material_valuation(db, &manager.scope, c2, m_clmp.item_id, None)
        .await?;
    check(
        "post-time clamped negative explicit inflow correction recovers explicit unit_cost on close",
        eq_dec(&c2_line(m_clmp.item_id).closing_quantity, "6")
            && eq_dec(&c2_line(m_clmp.item_id).closing_value, "60")
            && eq_dec(&c2_line(m_clmp.item_id).closing_unit_cost, "10")
            && eq_dec(&clmp_val.summary.total_value, "60"),
    )?;

    // Back-dated posting before closed Oct 2026 (into unclosed Sep 2026) is refused.
    let before_closed = inv
        .record_receipt(
            db,
            &manager.scope,
            c2,
            &PostingRequest {
                request_id: "c2-sep-before-oct-close".into(),
                evidence: "PO-C2-OLD".into(),
                effective_at: Some(utc_time(2026, 9, 15, 10)),
                lines: vec![StockLine {
                    item_id: m_conv.item_id,
                    location_id: Some(loc1.id),
                    quantity: dec("10"),
                    observation: Observation::Measured,
                    unit_cost: Some(dec("10")),
                    ..StockLine::default()
                }],
                ..PostingRequest::default()
            },
        )
        .await;
    check(
        "operational posting back-dated before closed Oct 2026 refused with PeriodClosed",
        matches!(before_closed, Err(InvError::PeriodClosed(ref p)) if p == "2026-10"),
    )?;

    // Settle C2-AOUT (currently 600 after +100 revaluation) to 700 -> delta +100, survives Run 2,
    // then settle back to original posting cost 500 -> delta -200 (not refused as unchanged).
    let cb_aout_700 = inv
        .record_cost_basis(
            db,
            &manager.scope,
            c2,
            &CostBasisRequest {
                request_id: "c2-aout-settle-700".into(),
                transaction_entry_id: aout_entry.id,
                unit_cost: None,
                extended_cost: Some(dec("700")),
                evidence: "BATCH-SHEET-700".into(),
                reason: Some("Settle adjusted transform output to 700".into()),
            },
        )
        .await?;
    let (equal_rate_item, revised_receipt_entry, accepted_correction_id) =
        equal_rate_correction.ok_or("missing equal-rate correction")?;
    inv.record_cost_basis(
        db,
        &manager.scope,
        c2,
        &CostBasisRequest {
            request_id: "c2-agreed-input-settlement".into(),
            transaction_entry_id: entry_id(&revised_input_receipt, 0),
            unit_cost: Some(dec("30")),
            extended_cost: None,
            evidence: "Final input invoice".into(),
            reason: Some("Invoice arrived after closing".into()),
        },
    )
    .await?;
    inv.record_cost_basis(
        db,
        &manager.scope,
        c2,
        &CostBasisRequest {
            request_id: "c2-equal-rate-late-settlement".into(),
            transaction_entry_id: revised_receipt_entry,
            unit_cost: Some(dec("30")),
            extended_cost: None,
            evidence: "Final receipt invoice".into(),
            reason: Some("Invoice arrived after closing".into()),
        },
    )
    .await?;
    let aout_val_700 = inv
        .get_material_valuation(db, &manager.scope, c2, m_aout.item_id, None)
        .await?;
    let carry_issue = inv
        .record_consumption(
            db,
            &manager.scope,
            c2,
            &PostingRequest {
                request_id: "c2-carry-issue".into(),
                evidence: "Opening stock issue".into(),
                effective_at: Some(utc_time(2026, 12, 1, 8)),
                lines: vec![StockLine {
                    item_id: m_carry.item_id,
                    location_id: Some(loc1.id),
                    quantity: dec("10"),
                    observation: Observation::Measured,
                    ..StockLine::default()
                }],
                ..PostingRequest::default()
            },
        )
        .await?;
    inv.record_cost_basis(
        db,
        &manager.scope,
        c2,
        &CostBasisRequest {
            request_id: "c2-carry-settle".into(),
            transaction_entry_id: entry_id(&carry_receipt, 0),
            unit_cost: None,
            extended_cost: Some(dec("200")),
            evidence: "Settled opening stock invoice".into(),
            reason: Some("Invoice received after close".into()),
        },
    )
    .await?;
    check(
        "depleted material closes with zero quantity and value",
        eq_dec(&c2_line(paused_material.item_id).closing_quantity, "0")
            && eq_dec(&c2_line(paused_material.item_id).closing_value, "0"),
    )?;
    inv.record_cost_basis(
        db,
        &manager.scope,
        c2,
        &CostBasisRequest {
            request_id: "c2-pause-settlement".into(),
            transaction_entry_id: entry_id(&depleted_receipt, 0),
            unit_cost: None,
            extended_cost: Some(dec("200")),
            evidence: "Settled receipt invoice".into(),
            reason: Some("Invoice received after close".into()),
        },
    )
    .await?;
    let blocked = inv
        .record_receipt(db, &manager.scope, c2, &new_receipt)
        .await;
    check(
        "closed settlement pauses new receipts for the depleted material",
        matches!(blocked, Err(InvError::PostingNeedsRecalculation(ref period)) if period == "2026-11"),
    )?;
    let settled_entry = split
        .entries
        .iter()
        .find(|entry| entry.item_id == Some(settled_output.item_id))
        .ok_or("missing settled output")?;
    check(
        "the split starts with 50 for each output before downstream use",
        eq_dec(&c2_line(settled_output.item_id).closing_value, "50")
            && eq_dec(&c2_line(sibling_output.item_id).closing_value, "40")
            && eq_dec(&c2_line(downstream_output.item_id).closing_value, "10"),
    )?;
    inv.record_cost_basis(
        db,
        &manager.scope,
        c2,
        &CostBasisRequest {
            request_id: "c2-split-settlement".into(),
            transaction_entry_id: settled_entry.id,
            extended_cost: Some(dec("80")),
            unit_cost: None,
            evidence: "Settled output invoice".into(),
            reason: Some("Output cost arrived after close".into()),
        },
    )
    .await?;
    let derived_issues = [
        ("c2-split-sibling-issue", sibling_output.item_id, "5", "-10"),
        (
            "c2-split-downstream-issue",
            downstream_output.item_id,
            "1",
            "-2",
        ),
    ]
    .map(|(request_id, item_id, quantity, cost)| {
        (
            PostingRequest {
                request_id: request_id.into(),
                evidence: "Issue derived output".into(),
                effective_at: Some(utc_time(2026, 12, 2, 8)),
                lines: vec![StockLine {
                    item_id,
                    location_id: Some(loc1.id),
                    quantity: dec(quantity),
                    observation: Observation::Measured,
                    ..StockLine::default()
                }],
                ..PostingRequest::default()
            },
            cost,
        )
    });
    for (request, _) in &derived_issues {
        let blocked = inv
            .record_consumption(db, &manager.scope, c2, request)
            .await;
        check(
            &format!("stale settlement pauses {}", request.request_id),
            matches!(blocked, Err(InvError::PostingNeedsRecalculation(ref period)) if period == "2026-11"),
        )?;
    }
    let before_open_issue = inv
        .preview_period_closing(db, &manager.scope, c2, 2026, 11)
        .await?;
    let replay_dec_receipt = inv
        .record_receipt(
            db,
            &manager.scope,
            c2,
            &PostingRequest {
                request_id: "c2-replay-dec-receipt".into(),
                evidence: "December receipt".into(),
                effective_at: Some(utc_time(2026, 12, 1, 8)),
                lines: vec![StockLine {
                    unit_cost: Some(dec("10")),
                    ..replay_issue_request.lines[0].clone()
                }],
                ..PostingRequest::default()
            },
        )
        .await?;
    replay_issue_request.request_id = "c2-replay-dec-issue".into();
    replay_issue_request.effective_at = Some(utc_time(2026, 12, 2, 8));
    let replay_dec_issue = inv
        .record_consumption(db, &manager.scope, c2, &replay_issue_request)
        .await?;
    inv.record_cost_basis(
        db,
        &manager.scope,
        c2,
        &CostBasisRequest {
            request_id: "c2-replay-nov-settlement".into(),
            transaction_entry_id: entry_id(&replay_nov_receipt, 0),
            unit_cost: None,
            extended_cost: Some(dec("200")),
            evidence: "November receipt invoice".into(),
            reason: Some("Invoice arrived after closing".into()),
        },
    )
    .await?;
    let replay_dec_settlement = CostBasisRequest {
        request_id: "c2-replay-dec-settlement".into(),
        transaction_entry_id: entry_id(&replay_dec_receipt, 0),
        unit_cost: None,
        extended_cost: Some(dec("60")),
        evidence: "December receipt invoice".into(),
        reason: None,
    };
    let blocked_settlement = inv
        .record_cost_basis(db, &manager.scope, c2, &replay_dec_settlement)
        .await;
    let unchanged_issue = inv
        .get_transaction(db, &manager.scope, c2, replay_dec_issue.id)
        .await?;
    check(
        "open settlement rolls back while November is stale",
        matches!(blocked_settlement, Err(InvError::Access(bilibi_database::Error::Refused(ref message)))
            if message == &InvError::PostingNeedsRecalculation("2026-11".into()).to_string())
            && unchanged_issue.entries.iter().any(|entry| {
                entry.role == "stock" && eq_dec(entry.extended_cost.as_deref().unwrap_or(""), "-50")
            }),
    )?;
    review_issue.request_id = "c2-review-dec-issue".into();
    review_issue.effective_at = Some(utc_time(2026, 12, 1, 8));
    review_issue.lines[0].quantity = dec("5");
    let new_issue = inv
        .record_consumption(db, &manager.scope, c2, &review_issue)
        .await?;
    inv.record_cost_basis(
        db,
        &manager.scope,
        c2,
        &CostBasisRequest {
            request_id: "c2-review-basis".into(),
            transaction_entry_id: entry_id(&review_receipt, 0),
            unit_cost: None,
            extended_cost: Some(dec("400")),
            evidence: "Updated cost basis".into(),
            reason: Some("Settle the final cost".into()),
        },
    )
    .await?;
    let stale = inv
        .close_period(
            db,
            &manager.scope,
            c2,
            &ClosePeriodRequest {
                request_id: "c2-stale-open-effects".into(),
                period_year: 2026,
                period_month: 11,
                preview_digest: before_open_issue.preview_digest,
                note: Some("Reviewed prior effects".into()),
            },
        )
        .await;
    check(
        "a settlement with a new open-period delta invalidates the reviewed closing",
        matches!(stale, Err(InvError::ClosingPreviewChanged)),
    )?;
    let c2_nov_p2 = inv
        .preview_period_closing(db, &manager.scope, c2, 2026, 11)
        .await?;
    let open_plan = vec![PlannedOperation {
        key: "factory.inventory.closing.record".into(),
        input: json!({"company_id": c2, "request_id": "c2-open-effects-agent", "period_year": 2026,
            "period_month": 11, "preview_digest": c2_nov_p2.preview_digest, "note": "Review open effects"}),
    }];
    let open_agent_preview = plans.preview(db, &manager.browser, &open_plan).await?;
    check(
        "closing and agent reviews show the same exact open-period delta",
        c2_nov_p2.open_revaluations.iter().any(|a| {
            a.transaction_id == new_issue.id && eq_dec(&a.adjustment_extended_cost, "-50")
        }) && open_agent_preview["results"][0]["preview"]["result"]["open_revaluations"]
            .as_array()
            .is_some_and(|rows| {
                rows.iter().any(|a| {
                    a["transaction_id"] == new_issue.id
                        && eq_dec(a["adjustment_extended_cost"].as_str().unwrap_or(""), "-50")
                })
            }),
    )?;
    let c2_nov_r2 = inv
        .close_period(
            db,
            &manager.scope,
            c2,
            &ClosePeriodRequest {
                request_id: "c2-nov-close-r2".into(),
                period_year: 2026,
                period_month: 11,
                preview_digest: c2_nov_p2.preview_digest,
                note: Some("Recalculate after settling C2-AOUT to 700".into()),
            },
        )
        .await?;
    let accepted_correction = inv
        .get_transaction(db, &manager.scope, c2, accepted_correction_id)
        .await?;
    check(
        "late settlement preserves the accepted correction at 10 per unit on recalculation",
        accepted_correction.entries.iter().any(|entry| {
            entry.role == "stock"
                && eq_dec(entry.unit_cost.as_deref().unwrap_or(""), "10")
                && eq_dec(entry.extended_cost.as_deref().unwrap_or(""), "-50")
        }) && c2_nov_r2.lines.iter().any(|row| {
            row.line.item_id == equal_rate_item
                && eq_dec(&row.line.closing_quantity, "15")
                && eq_dec(&row.line.closing_value, "350")
        }),
    )?;
    let agreed_correction = inv
        .get_transaction(db, &manager.scope, c2, agreed_correction.id)
        .await?;
    check(
        "output rates rise to 30 and the correction stays at the submitted 50",
        agreed_correction.entries.iter().any(|entry| {
            entry.role == "stock"
                && eq_dec(entry.unit_cost.as_deref().unwrap_or(""), "10")
                && eq_dec(entry.extended_cost.as_deref().unwrap_or(""), "-50")
        }) && c2_nov_r2.lines.iter().any(|row| {
            row.line.item_id == agreed_output.item_id
                && eq_dec(&row.line.closing_quantity, "15")
                && eq_dec(&row.line.closing_value, "550")
        }),
    )?;
    let carry_issue = inv
        .get_transaction(db, &manager.scope, c2, carry_issue.id)
        .await?;
    let saved_settlement = inv
        .record_cost_basis(db, &manager.scope, c2, &replay_dec_settlement)
        .await?;
    let repriced_issue = inv
        .get_transaction(db, &manager.scope, c2, replay_dec_issue.id)
        .await?;
    check(
        "December settlement adds 10 and reprices the issue to 80 after recalculation",
        eq_dec(&saved_settlement.extended_cost, "10")
            && repriced_issue.entries.iter().any(|entry| {
                entry.role == "stock" && eq_dec(entry.extended_cost.as_deref().unwrap_or(""), "-80")
            }),
    )?;
    inv.record_receipt(db, &manager.scope, c2, &new_receipt)
        .await?;
    let new_stock = inv
        .get_material_valuation(db, &manager.scope, c2, paused_material.item_id, None)
        .await?;
    check(
        "recalculation releases the receipt and new stock carries only its own cost",
        eq_dec(&new_stock.summary.on_hand_quantity, "10")
            && eq_dec(&new_stock.summary.total_value, "100"),
    )?;
    for (request, expected_cost) in &derived_issues {
        let posted = inv
            .record_consumption(db, &manager.scope, c2, request)
            .await?;
        check(
            &format!(
                "recalculation releases {} at the revised cost",
                request.request_id
            ),
            posted.entries.iter().any(|entry| {
                entry.role == "stock"
                    && eq_dec(entry.extended_cost.as_deref().unwrap_or(""), expected_cost)
            }),
        )?;
    }
    inv.record_receipt(
        db,
        &manager.scope,
        c2,
        &PostingRequest {
            request_id: "c2-carry-dec-receipt".into(),
            evidence: "New stock receipt".into(),
            effective_at: Some(utc_time(2026, 12, 2, 0)),
            lines: vec![StockLine {
                item_id: m_carry.item_id,
                location_id: Some(loc1.id),
                quantity: dec("10"),
                unit_cost: Some(dec("10")),
                observation: Observation::Measured,
                ..StockLine::default()
            }],
            ..PostingRequest::default()
        },
    )
    .await?;
    let carry = inv
        .get_material_valuation(db, &manager.scope, c2, m_carry.item_id, None)
        .await?;
    check(
        "superseding close reprices the open issue despite zero closing adjustments for its material",
        c2_nov_r2.adjustments.iter().all(|entry| entry.item_id != m_carry.item_id)
            && carry_issue.entries.iter().any(|entry| entry.role == "stock"
                && eq_dec(entry.extended_cost.as_deref().unwrap_or(""), "-200"))
            && eq_dec(&carry.summary.on_hand_quantity, "10")
            && eq_dec(&carry.summary.total_value, "100"),
    )?;
    let r2_aout = &c2_nov_r2
        .lines
        .iter()
        .find(|l| l.line.item_id == m_aout.item_id)
        .expect("r2 aout")
        .line;
    let cb_aout_500 = inv
        .record_cost_basis(
            db,
            &manager.scope,
            c2,
            &CostBasisRequest {
                request_id: "c2-aout-settle-500".into(),
                transaction_entry_id: aout_entry.id,
                unit_cost: None,
                extended_cost: Some(dec("500")),
                evidence: "BATCH-SHEET-500".into(),
                reason: Some("Revise transform output back to 500".into()),
            },
        )
        .await?;
    let aout_val_500 = inv
        .get_material_valuation(db, &manager.scope, c2, m_aout.item_id, None)
        .await?;
    check(
        "record_cost_basis on revalued transform output reconciles against total booked cost",
        eq_dec(&cb_aout_700.extended_cost, "100")
            && eq_dec(&aout_val_700.summary.total_value, "700")
            && eq_dec(&r2_aout.closing_value, "700")
            && eq_dec(&r2_aout.adjustment_value, "0")
            && eq_dec(&cb_aout_500.extended_cost, "-200")
            && eq_dec(&aout_val_500.summary.total_value, "500"),
    )?;

    // Consume remaining 90 kg of transfer-corrected C2-XFER in Dec 2026 -> exact 0 value.
    inv.record_consumption(
        db,
        &manager.scope,
        c2,
        &PostingRequest {
            request_id: "c2-xfer-drain".into(),
            evidence: "ISS-C2-XFER-DRAIN".into(),
            effective_at: None,
            lines: vec![StockLine {
                item_id: m_xfer.item_id,
                location_id: Some(loc2.id),
                quantity: dec("90"),
                observation: Observation::Measured,
                ..StockLine::default()
            }],
            ..PostingRequest::default()
        },
    )
    .await?;
    let xfer_drained = inv
        .get_material_valuation(db, &manager.scope, c2, m_xfer.item_id, None)
        .await?;
    check(
        "draining remaining stock after transfer correction clears value to exact 0",
        eq_dec(&xfer_drained.summary.on_hand_quantity, "0")
            && eq_dec(&xfer_drained.summary.total_value, "0")
            && xfer_drained.locations.is_empty(),
    )?;

    // Only completed calendar months may be previewed or closed.
    let now_utc = jiff::Timestamp::now().to_zoned(jiff::tz::TimeZone::UTC);
    let (cur_yr, cur_mo) = (i32::from(now_utc.year()), i32::from(now_utc.month()));
    let (fut_yr, fut_mo) = if cur_mo >= 12 {
        (cur_yr + 1, 1)
    } else {
        (cur_yr, cur_mo + 1)
    };
    let cur_period = format!("{cur_yr:04}-{cur_mo:02}");
    let fut_period = format!("{fut_yr:04}-{fut_mo:02}");
    let cur_preview = inv
        .preview_period_closing(db, &manager.scope, company, cur_yr, cur_mo)
        .await;
    let cur_close = inv
        .close_period(
            db,
            &manager.scope,
            company,
            &ClosePeriodRequest {
                request_id: "in-progress-month-refused".into(),
                period_year: cur_yr,
                period_month: cur_mo,
                preview_digest: "0".repeat(64),
                note: None,
            },
        )
        .await;
    let fut_preview = inv
        .preview_period_closing(db, &manager.scope, company, fut_yr, fut_mo)
        .await;
    let cur_plan = plans
        .preview(
            db,
            &manager.browser,
            &[PlannedOperation {
                key: "factory.inventory.closing.record".into(),
                input: json!({
                    "company_id": company,
                    "request_id": "agent-in-progress-refused",
                    "period_year": cur_yr,
                    "period_month": cur_mo,
                    "preview_digest": "0".repeat(64),
                }),
            }],
        )
        .await?;
    check(
        "current in-progress and future months are refused with FuturePeriod",
        matches!(cur_preview, Err(InvError::FuturePeriod(ref p)) if *p == cur_period)
            && matches!(cur_close, Err(InvError::FuturePeriod(ref p)) if *p == cur_period)
            && matches!(fut_preview, Err(InvError::FuturePeriod(ref p)) if *p == fut_period)
            && cur_plan["valid"] == false,
    )?;

    let manage_only_ops = vec![PlannedOperation {
        key: "factory.inventory.cost_basis.record".into(),
        input: json!({
            "company_id": c2,
            "request_id": "c2-manage-only-cost-basis",
            "transaction_entry_id": conv_entry.id,
            "extended_cost": "1050.00",
            "evidence": "INV-MANAGE-ONLY",
            "reason": "Manage-only settlement verification",
        }),
    }];
    grants
        .set_direct(
            db,
            &admin.scope,
            manager.scope.user(),
            "factory.inventory.valuation.view",
            Some(bilibi_authz::grants::Direct::Deny),
        )
        .await?;
    let view_denied = registry
        .read(
            db,
            &manager.scope,
            "factory.inventory.valuation.get",
            &json!({"company_id": c2, "item_id": m_conv.item_id}),
        )
        .await;
    let closing_preview_denied = inv
        .preview_period_closing(db, &manager.scope, c2, 2026, 10)
        .await;
    let closing_write_denied = plans
        .preview(db, &manager.browser, &c2_oct_agent_op)
        .await?;
    let cost_basis_write_denied = plans
        .preview(db, &manager.browser, &manage_only_ops)
        .await?;
    grants
        .set_direct(
            db,
            &admin.scope,
            manager.scope.user(),
            "factory.inventory.valuation.view",
            None,
        )
        .await?;
    check(
        "valuation reads and valuation write previews require valuation.view",
        view_denied.is_err()
            && matches!(
                closing_preview_denied,
                Err(InvError::Access(bilibi_database::Error::Forbidden))
            )
            && closing_write_denied["valid"] == false
            && closing_write_denied["results"][0]["valid"] == false
            && cost_basis_write_denied["valid"] == false
            && cost_basis_write_denied["results"][0]["valid"] == false,
    )?;

    grants
        .set_direct(
            db,
            &admin.scope,
            manager.scope.user(),
            "factory.inventory.configuration.view",
            Some(bilibi_authz::grants::Direct::Deny),
        )
        .await?;
    let stale_manage_review = plans
        .preview(db, &manager.browser, &c2_oct_agent_op)
        .await?;
    let stale_fields = &stale_manage_review["results"][0]["error"]["fields"];
    check(
        "stale closing gives a digest error without configuration.view",
        stale_manage_review["valid"] == false
            && stale_fields
                .as_object()
                .is_some_and(|fields| fields.len() == 1 && fields.contains_key("preview_digest")),
    )?;
    let manage_only_review = plans
        .preview(db, &manager.browser, &manage_only_ops)
        .await?;
    let manage_only_commit = plans
        .commit(db, &manager.scope, &manager.browser, &manage_only_ops)
        .await?;
    grants
        .set_direct(
            db,
            &admin.scope,
            manager.scope.user(),
            "factory.inventory.configuration.view",
            None,
        )
        .await?;
    check(
        "cost_basis.record plan preview and commit succeed with valuation.view and configuration.manage",
        manage_only_review["valid"] == true
            && manage_only_review["results"][0]["valid"] == true
            && eq_dec(
                manage_only_commit["results"][0]["result"]["result"]["extended_cost"]
                    .as_str()
                    .unwrap_or(""),
                "50",
            ),
    )?;

    {
        let settings = app
            .services
            .get::<bilibi_settings::Settings>("base/settings.store")?;
        let mutations = app
            .services
            .get::<bilibi_database::MutationBoundary>("base/database.mutations")?;
        let mut tx = mutations
            .begin(
                db.get_mut().await?,
                admin
                    .scope
                    .mutation_context("factory.walkthrough.valuation_timezone"),
            )
            .await?;
        settings
            .put(
                &mut tx,
                &admin.scope,
                bilibi_settings::Target::Tenant,
                bilibi_datetime::TIMEZONE_KEY,
                json!("Asia/Kuala_Lumpur"),
            )
            .await?;
        tx.commit().await?;
    }
    boundary_receipt.request_id = "c2-date-boundary-refused".into();
    let same_instant = inv
        .record_receipt(db, &manager.scope, c2, &boundary_receipt)
        .await;
    boundary_receipt.request_id = "c2-date-dec".into();
    boundary_receipt.effective_at = Some(utc_time(2026, 12, 1, 0));
    boundary_receipt.lines[0].unit_cost = Some(dec("20"));
    inv.record_receipt(db, &manager.scope, c2, &boundary_receipt)
        .await?;
    let saved_nov = inv
        .get_period_closing(db, &manager.scope, c2, c2_nov_r1.summary.id)
        .await?;
    let date_ledger = inv
        .list_cost_entries(
            db,
            &manager.scope,
            c2,
            &CostEntryFilter {
                item_id: Some(m_date.item_id),
                entry_kind: Some(CostEntryKind::Posting),
                ..CostEntryFilter::default()
            },
        )
        .await?;
    let nov_date = inv
        .get_material_valuation(db, &manager.scope, c2, m_date.item_id, Some("2026-11-30"))
        .await?;
    let dec_date = inv
        .get_material_valuation(db, &manager.scope, c2, m_date.item_id, Some("2026-12-01"))
        .await?;
    check(
        "the first closing fixes the timezone for the saved run and new postings",
        matches!(same_instant, Err(InvError::PeriodClosed(ref p)) if p == "2026-11")
            && date_ledger.len() == 2
            && date_ledger[0].effective_date == "2026-12-01"
            && date_ledger[1].effective_date == "2026-11-30"
            && eq_dec(&nov_date.summary.on_hand_quantity, "10")
            && eq_dec(&nov_date.summary.total_value, "100")
            && eq_dec(&dec_date.summary.on_hand_quantity, "20")
            && eq_dec(&dec_date.summary.total_value, "300")
            && nov_date.timezone == "UTC"
            && dec_date.timezone == "UTC"
            && saved_nov.summary.period == "2026-11"
            && saved_nov.summary.timezone == "UTC"
            && saved_nov.lines.iter().any(|line| {
                line.line.item_id == m_date.item_id
                    && eq_dec(&line.line.closing_quantity, "10")
                    && eq_dec(&line.line.closing_value, "100")
            }),
    )?;

    let cascade_company = 4;
    let cascade_unit = inv
        .create_unit(
            db,
            &manager.scope,
            cascade_company,
            &NewUnit {
                code: "kg".into(),
                name: "Kilogram".into(),
            },
        )
        .await?;
    let cascade_location = inv
        .create_location(
            db,
            &manager.scope,
            cascade_company,
            &NewLocation {
                code: "STORE".into(),
                name: "Store".into(),
                cost_center: None,
            },
        )
        .await?;
    let mut cascade_items = Vec::new();
    for (sku, title) in [
        ("CASCADE-IN", "Transform input"),
        ("CASCADE-OUT", "Transform output"),
    ] {
        let material = inv
            .create_material(
                db,
                &manager.scope,
                cascade_company,
                &make_item(sku, title, "USD"),
                cascade_unit.id,
                &MaterialTyping::default(),
            )
            .await?;
        cascade_items.push(material.item_id);
    }
    let stock = |item_id, quantity| StockLine {
        item_id,
        location_id: Some(cascade_location.id),
        quantity: dec(quantity),
        observation: Observation::Measured,
        ..StockLine::default()
    };
    let cascade_receipt = inv
        .record_receipt(
            db,
            &manager.scope,
            cascade_company,
            &PostingRequest {
                request_id: "cascade-receipt".into(),
                evidence: "September receipt".into(),
                effective_at: Some(utc_time(2026, 9, 1, 8)),
                lines: vec![StockLine {
                    unit_cost: Some(dec("10")),
                    ..stock(cascade_items[0], "10")
                }],
                ..PostingRequest::default()
            },
        )
        .await?;
    inv.record_transform(
        db,
        &manager.scope,
        cascade_company,
        &PostingRequest {
            request_id: "cascade-transform".into(),
            evidence: "September transform".into(),
            effective_at: Some(utc_time(2026, 9, 2, 8)),
            inputs: vec![stock(cascade_items[0], "10")],
            outputs: vec![stock(cascade_items[1], "10")],
            ..PostingRequest::default()
        },
        &AUTHORITY,
    )
    .await?;
    macro_rules! close_cascade {
        ($month:expr, $request_id:expr) => {{
            let preview = inv
                .preview_period_closing(db, &manager.scope, cascade_company, 2026, $month)
                .await?;
            inv.close_period(
                db,
                &manager.scope,
                cascade_company,
                &ClosePeriodRequest {
                    request_id: $request_id.into(),
                    period_year: 2026,
                    period_month: $month,
                    preview_digest: preview.preview_digest.clone(),
                    note: Some("Review the closing figures".into()),
                },
            )
            .await?;
            preview
        }};
    }
    close_cascade!(9, "cascade-september-first");
    close_cascade!(10, "cascade-october-first");
    let cascade_issue = inv
        .record_consumption(
            db,
            &manager.scope,
            cascade_company,
            &PostingRequest {
                request_id: "cascade-issue".into(),
                evidence: "November issue".into(),
                effective_at: Some(utc_time(2026, 11, 2, 8)),
                lines: vec![stock(cascade_items[1], "5")],
                ..PostingRequest::default()
            },
        )
        .await?;
    inv.record_cost_basis(
        db,
        &manager.scope,
        cascade_company,
        &CostBasisRequest {
            request_id: "cascade-settlement".into(),
            transaction_entry_id: entry_id(&cascade_receipt, 0),
            unit_cost: None,
            extended_cost: Some(dec("200")),
            evidence: "September receipt invoice".into(),
            reason: Some("Invoice received after close".into()),
        },
    )
    .await?;
    let september = close_cascade!(9, "cascade-september-recalculated");
    let deferred = inv
        .get_transaction(db, &manager.scope, cascade_company, cascade_issue.id)
        .await?;
    check(
        "September reprices the transform and defers the November issue",
        september
            .lines
            .iter()
            .any(|line| line.item_id == cascade_items[1] && eq_dec(&line.closing_value, "200"))
            && september
                .open_revaluations
                .iter()
                .all(|row| row.transaction_id != cascade_issue.id)
            && eq_dec(
                deferred.entries[0].extended_cost.as_deref().unwrap_or(""),
                "-50",
            ),
    )?;
    let october = close_cascade!(10, "cascade-october-recalculated");
    let repriced = inv
        .get_transaction(db, &manager.scope, cascade_company, cascade_issue.id)
        .await?;
    let remaining = inv
        .get_material_valuation(db, &manager.scope, cascade_company, cascade_items[1], None)
        .await?;
    check(
        "October reviews and posts the deferred issue without an October movement",
        october.adjustments.is_empty()
            && october.open_revaluations.iter().any(|row| {
                row.transaction_id == cascade_issue.id
                    && eq_dec(&row.adjustment_extended_cost, "-50")
            })
            && eq_dec(
                repriced.entries[0].extended_cost.as_deref().unwrap_or(""),
                "-100",
            )
            && eq_dec(&remaining.summary.on_hand_quantity, "5")
            && eq_dec(&remaining.summary.total_value, "100"),
    )?;

    println!("ALL VALUATION WALKTHROUGH CHECKS PASSED.");
    Ok(())
}
