//! Browser host for `/factory/valuation` and `/factory/closings` on a
//! disposable PostgreSQL 18 database. Seeds multi-material, multi-month WACD
//! valuation data unless `SEED_VALUATION_DEMO=empty` is set.
use bilibi_authz::{
    grants::Grants, CapabilityDefinition, RoleDefinition, VocabularyContribution, VOCABULARY,
};
use bilibi_factory_inventory::{
    ClosePeriodRequest, CostBasisRequest, Decimal, Inventory, MaterialTyping, NewItem, NewLocation,
    NewUnit, Observation, PostingAuthority, PostingRequest, StockLine, POSTING_AUTHORITIES,
};
use bilibi_walkthrough_fixture::registry::{Contribution, Provenance};
use std::{
    str::FromStr,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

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
        "factory.valuation.pages.roles",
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

fn dec(value: &str) -> Decimal {
    Decimal::from_str(value).expect("valid decimal")
}

fn utc_time(year: i64, month: i64, day: i64, hour: u64) -> SystemTime {
    let ts: jiff::Timestamp = format!("{year:04}-{month:02}-{day:02}T{hour:02}:00:00Z")
        .parse()
        .expect("valid timestamp");
    UNIX_EPOCH + Duration::from_secs(ts.as_second() as u64)
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    if std::env::var("BILIBI_FACTORY_FIXTURE").as_deref() != Ok("disposable") {
        return Err("set BILIBI_FACTORY_FIXTURE=disposable".into());
    }
    let origin = std::env::var("APP_ORIGIN")?;
    let bind = std::env::var("BIND_ADDR")?;
    let pool = bilibi_database_pool::pool(&std::env::var("DATABASE_URL")?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    let modules = bilibi_web::modules()?;
    bilibi_database::migrate(db, &modules).await?;
    bilibi_walkthrough_fixture::install(db).await?;
    bilibi_walkthrough_fixture::set_instance_role(db, "development").await?;

    db.get()
        .await?
        .batch_execute(
            "WITH p AS (
                 INSERT INTO persons(tenant_id,name,code,kind,email)
                 SELECT u.tenant_id,u.name,'val_page_viewer','human',i.email
                 FROM users u JOIN user_identities i ON i.id=u.identity_id
                 WHERE u.tenant_id=1 AND u.id=2 AND u.person_id IS NULL
                 RETURNING id,tenant_id
             ), u AS (
                 UPDATE users u SET person_id=p.id FROM p WHERE u.tenant_id=p.tenant_id AND u.id=2
                 RETURNING u.tenant_id,u.id
             ) INSERT INTO user_desks(tenant_id,user_id,company_id)
               SELECT tenant_id,id,1 FROM u ON CONFLICT DO NOTHING;",
        )
        .await?;

    let app = bilibi_web::App::new(&pool, &origin)?;
    bilibi_database::seeds::run(db, &modules, app.services.catalog()?, &app.services).await?;
    app.step_up.set_enforced(false);
    app.services
        .get::<Grants>("base/authz.grants")?
        .reconcile(db)
        .await?;

    if std::env::var("SEED_VALUATION_DEMO").as_deref() != Ok("empty") {
        let inv = app
            .services
            .get::<Inventory>(bilibi_factory_inventory::SERVICE)?;
        let login = app
            .user
            .login(
                db,
                "manager@example.test",
                bilibi_walkthrough_fixture::PASSWORD,
            )
            .await?;
        let scope = app.security.guard(db, &login.token).await?;
        let company = 1_i64;

        let kg = inv
            .create_unit(
                db,
                &scope,
                company,
                &NewUnit {
                    code: "kg".into(),
                    name: "Kilogram".into(),
                },
            )
            .await?;
        let sht = inv
            .create_unit(
                db,
                &scope,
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
                &scope,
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
                &scope,
                company,
                &NewLocation {
                    code: "STORE".into(),
                    name: "Main Store".into(),
                    cost_center: None,
                },
            )
            .await?;

        let mat_a = inv
            .create_material(
                db,
                &scope,
                company,
                &NewItem {
                    sku: "MAT-A".into(),
                    title: "Base Polymer Granule".into(),
                    status: Some("active".into()),
                    currency_code: Some("USD".into()),
                    ..NewItem::default()
                },
                kg.id,
                &MaterialTyping::default(),
            )
            .await?;
        let mat_b = inv
            .create_material(
                db,
                &scope,
                company,
                &NewItem {
                    sku: "MAT-B".into(),
                    title: "Compound Blend".into(),
                    status: Some("active".into()),
                    currency_code: Some("USD".into()),
                    ..NewItem::default()
                },
                kg.id,
                &MaterialTyping::default(),
            )
            .await?;
        let mat_c = inv
            .create_material(
                db,
                &scope,
                company,
                &NewItem {
                    sku: "MAT-C".into(),
                    title: "Finished Sheet".into(),
                    status: Some("active".into()),
                    currency_code: Some("USD".into()),
                    ..NewItem::default()
                },
                sht.id,
                &MaterialTyping::default(),
            )
            .await?;

        let rcpt1 = inv
            .record_receipt(
                db,
                &scope,
                company,
                &PostingRequest {
                    request_id: "seed-oct02-rcpt".into(),
                    evidence: "PO-2026-1001".into(),
                    effective_at: Some(utc_time(2026, 10, 2, 8)),
                    lines: vec![StockLine {
                        item_id: mat_a.item_id,
                        location_id: Some(recv.id),
                        quantity: dec("100"),
                        observation: Observation::Measured,
                        unit_cost: Some(dec("10.00")),
                        ..StockLine::default()
                    }],
                    ..PostingRequest::default()
                },
            )
            .await?;
        inv.record_consumption(
            db,
            &scope,
            company,
            &PostingRequest {
                request_id: "seed-oct05-issue".into(),
                evidence: "ISS-2026-1005".into(),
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
        inv.record_receipt(
            db,
            &scope,
            company,
            &PostingRequest {
                request_id: "seed-oct05-rcpt2".into(),
                evidence: "PO-2026-1002".into(),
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
        inv.record_transfer(
            db,
            &scope,
            company,
            &PostingRequest {
                request_id: "seed-oct10-xfer".into(),
                evidence: "XFER-1010".into(),
                effective_at: Some(utc_time(2026, 10, 10, 11)),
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
        inv.record_transform(
            db,
            &scope,
            company,
            &PostingRequest {
                request_id: "seed-oct15-xform".into(),
                evidence: "BATCH-201".into(),
                effective_at: Some(utc_time(2026, 10, 15, 13)),
                inputs: vec![StockLine {
                    item_id: mat_a.item_id,
                    location_id: Some(store.id),
                    quantity: dec("30"),
                    observation: Observation::Measured,
                    ..StockLine::default()
                }],
                outputs: vec![StockLine {
                    item_id: mat_b.item_id,
                    location_id: Some(store.id),
                    quantity: dec("30"),
                    observation: Observation::Measured,
                    ..StockLine::default()
                }],
                ..PostingRequest::default()
            },
            &AUTHORITY,
        )
        .await?;
        inv.record_output(
            db,
            &scope,
            company,
            &PostingRequest {
                request_id: "seed-oct18-out".into(),
                evidence: "WO-301".into(),
                effective_at: Some(utc_time(2026, 10, 18, 16)),
                lines: vec![StockLine {
                    item_id: mat_c.item_id,
                    location_id: Some(store.id),
                    quantity: dec("20"),
                    observation: Observation::Counted,
                    unit_cost: Some(dec("24.50")),
                    ..StockLine::default()
                }],
                ..PostingRequest::default()
            },
            &AUTHORITY,
        )
        .await?;

        let oct_preview = inv
            .preview_period_closing(db, &scope, company, 2026, 10)
            .await?;
        inv.close_period(
            db,
            &scope,
            company,
            &ClosePeriodRequest {
                request_id: "seed-oct-close-1".into(),
                period_year: 2026,
                period_month: 10,
                preview_digest: oct_preview.preview_digest,
                note: Some("October month-end close".into()),
            },
        )
        .await?;

        inv.record_receipt(
            db,
            &scope,
            company,
            &PostingRequest {
                request_id: "seed-nov04-rcpt".into(),
                evidence: "PO-2026-1104".into(),
                effective_at: Some(utc_time(2026, 11, 4, 10)),
                lines: vec![StockLine {
                    item_id: mat_a.item_id,
                    location_id: Some(recv.id),
                    quantity: dec("50"),
                    observation: Observation::Measured,
                    unit_cost: Some(dec("13.00")),
                    ..StockLine::default()
                }],
                ..PostingRequest::default()
            },
        )
        .await?;

        let rcpt1_entry_id = rcpt1
            .entries
            .iter()
            .find(|e| e.role == "stock")
            .expect("stock entry")
            .id;
        inv.record_cost_basis(
            db,
            &scope,
            company,
            &CostBasisRequest {
                request_id: "seed-oct02-freight".into(),
                transaction_entry_id: rcpt1_entry_id,
                unit_cost: None,
                extended_cost: Some(dec("1120.00")),
                evidence: "FREIGHT-INV-2026-88".into(),
                reason: Some("Port handling invoice received after October close".into()),
            },
        )
        .await?;
    }
    db.release();

    let listener = tokio::net::TcpListener::bind(&bind).await?;
    println!("Valuation browser server listening at {origin}/factory/valuation");
    axum::serve(
        listener,
        bilibi_web::staff_router(app).into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .await?;
    Ok(())
}
