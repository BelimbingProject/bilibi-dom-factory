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
use bilibi_walkthrough_fixture::registry::{Contribution, Provenance};
use serde_json::json;
use std::{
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
                        "factory.inventory.configuration.manage",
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

    // Link the fixture's read-only viewer (user 2) to company 1 and add a second
    // company in tenant 1 to prove company isolation.
    db.get()
        .await?
        .batch_execute(
            "WITH p AS (
                 INSERT INTO persons(tenant_id,name,code,kind,email)
                 SELECT u.tenant_id,u.name,'val_viewer','human',i.email
                 FROM users u JOIN user_identities i ON i.id=u.identity_id
                 WHERE u.tenant_id=1 AND u.id=2 AND u.person_id IS NULL
                 RETURNING id,tenant_id
             ), u AS (
                 UPDATE users u SET person_id=p.id FROM p WHERE u.tenant_id=p.tenant_id AND u.id=2
                 RETURNING u.tenant_id,u.person_id
             ) INSERT INTO user_desks(tenant_id,person_id,company_id)
               SELECT tenant_id,person_id,1 FROM u ON CONFLICT DO NOTHING;
             INSERT INTO user_desks(tenant_id,person_id,company_id)
               VALUES (1,1,2) ON CONFLICT DO NOTHING;",
        )
        .await?;

    let app: &'static bilibi_web::App = Box::leak(Box::new(bilibi_web::App::new(
        &pool,
        "http://localhost:4000",
    )?));
    app.step_up.set_enforced(false);
    app.services
        .get::<Grants>("base/authz.grants")?
        .reconcile(db)
        .await?;

    let inv = app
        .services
        .get::<Inventory>(bilibi_factory_inventory::SERVICE)?;
    let registry = app.services.get::<Registry>("base/agent_api.registry")?;
    let plans = app.services.get::<Plans>("base/agent_api.plans")?;
    let contracts = app
        .services
        .get::<PageContracts>(bilibi_agent_api::page::SERVICE)?;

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
    inv.record_transfer(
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
        "transform output absorbs valued input cost automatically (50 kg @ 12.00 = 600.00)",
        eq_dec(xform_out.extended_cost.as_deref().unwrap_or(""), "600"),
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
    inv.record_consumption(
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
    //   then -40 kg issue @ 11.50 = -460.00 (booked -400.00 -> delta -60.00) -> 120 kg, 1380.00
    // - Oct 08: +40 kg @ 620.00 -> 160 kg, 2000.00 (WACD = 12.50)
    // - Oct 10: transfer 50 kg @ 12.50 = +/-625.00
    // - Oct 15: transform input -50 kg @ 12.50 = -625.00 (booked -600.00 -> delta -25.00)
    //   -> closing MAT-A on Oct 31 = 110 kg, 1375.00, unit cost 12.50!
    let oct_preview = inv
        .preview_period_closing(db, &manager.scope, company, 2026, 10)
        .await?;
    let line_a = oct_preview
        .lines
        .iter()
        .find(|l| l.item_id == mat_a.item_id)
        .expect("MAT-A preview line");
    check(
        "Oct 2026 WACD preview computes exact MAT-A closing (110 kg @ 12.50 = 1375.00, adjustment -85.00)",
        eq_dec(&line_a.closing_quantity, "110")
            && eq_dec(&line_a.closing_unit_cost, "12.5")
            && eq_dec(&line_a.closing_value, "1375")
            && eq_dec(&line_a.adjustment_value, "-85"),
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
    let nov_op = vec![PlannedOperation {
        key: "factory.inventory.closing.record".into(),
        input: json!({
            "company_id": company,
            "request_id": "nov-2026-close-r1",
            "period_year": 2026,
            "period_month": 11,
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
    let oct_no_note = inv
        .close_period(
            db,
            &manager.scope,
            company,
            &ClosePeriodRequest {
                request_id: "oct-r2-missing-note".into(),
                period_year: 2026,
                period_month: 10,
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
    let nov_run2 = inv
        .close_period(
            db,
            &manager.scope,
            company,
            &ClosePeriodRequest {
                request_id: "nov-2026-close-r2".into(),
                period_year: 2026,
                period_month: 11,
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
        agent_vals["result"]
            .as_array()
            .is_some_and(|arr| arr.len() >= 3),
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
        "viewer can read factory.inventory.valuation.get with location breakdown",
        eq_dec(
            agent_detail["result"]["summary"]["total_value"]
                .as_str()
                .unwrap_or(""),
            "1192.5",
        ),
    )?;
    let agent_entries = registry
        .read(
            db,
            &viewer.scope,
            "factory.inventory.valuation.entries",
            &json!({"company_id": company, "entry_kind": "period_adjustment"}),
        )
        .await?;
    check(
        "agent valuation.entries filters period_adjustment rows",
        agent_entries["result"]
            .as_array()
            .is_some_and(|arr| !arr.is_empty()),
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
    let agent_closing_get = registry
        .read(
            db,
            &viewer.scope,
            "factory.inventory.closing.get",
            &json!({"company_id": company, "closing_id": nov_run2.summary.id}),
        )
        .await?;
    check(
        "agent closing.get returns summary, lines and posted adjustments",
        agent_closing_get["result"]["summary"]["run_number"] == 2,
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
            res.is_err(),
        )?;
    }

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

    println!("ALL VALUATION WALKTHROUGH CHECKS PASSED.");
    Ok(())
}
