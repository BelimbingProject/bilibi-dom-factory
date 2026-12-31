//! End-to-end executable proof for Factory Inventory durable accounting events
//! (`factory/inventory.cost_posted` v1 and `factory/inventory.cost_reversed` v1).
//!
//! Run on an empty disposable PostgreSQL 18 database with
//! `BILIBI_FACTORY_FIXTURE=disposable`. Exits nonzero on any mismatch.
use bilibi_authz::{
    grants::Grants, CapabilityDefinition, RoleDefinition, VocabularyContribution, VOCABULARY,
};
use bilibi_factory_inventory::{
    ClosePeriodRequest, CostBasisRequest, Decimal, IdentityKind, Inventory, InventoryRole,
    MaterialTyping, NewIdentity, NewItem, NewLocation, NewMaterialType, NewUnit, Observation,
    PostingAuthority, PostingRequest, StockLine, COST_POSTED_EVENT, COST_REVERSED_EVENT,
    POSTING_AUTHORITIES,
};
use bilibi_walkthrough_fixture::registry::{Contribution, Provenance};
use serde_json::Value;
use std::{
    collections::BTreeMap,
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
        "factory.accounting.events.walkthrough.roles",
        Provenance { module: "base/authz", source: file!(), line: line!() },
        &VocabularyContribution {
            domains: &[],
            verbs: &[],
            capabilities: &[] as &[CapabilityDefinition],
            system_principals: &[],
            roles: &[RoleDefinition {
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
            }],
        },
    )
}

type BoxError = Box<dyn std::error::Error>;

fn dec(s: &str) -> Decimal {
    Decimal::from_str(s).expect("decimal")
}

fn utc(year: i32, month: i32, day: i32, hour: u64) -> SystemTime {
    // Simple days-since-epoch calculation for 2025/2026 walkthrough dates.
    let days = days_from_civil(year, month as u32, day as u32);
    UNIX_EPOCH + Duration::from_secs((days as u64) * 86_400 + hour * 3_600)
}

fn days_from_civil(y: i32, m: u32, d: u32) -> i64 {
    let y = y as i64 - if m <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m = m as u64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d as u64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe as i64 - 719_468
}

#[derive(Debug)]
struct RecordedEvent {
    id: i64,
    name: String,
    version: i32,
    subject: String,
    event_key: String,
    payload: Value,
}

async fn fetch_events(
    db: &bilibi_database::Db,
    tenant: i64,
) -> Result<Vec<RecordedEvent>, BoxError> {
    let client = db.get().await?;
    let rows = client
        .query(
            "SELECT id, name, version, subject, event_key, payload
             FROM base_events
             WHERE tenant_id = $1 AND publisher = 'factory/inventory'
             ORDER BY id ASC",
            &[&tenant],
        )
        .await?;
    Ok(rows
        .into_iter()
        .map(|row| RecordedEvent {
            id: row.get("id"),
            name: row.get("name"),
            version: row.get("version"),
            subject: row.get("subject"),
            event_key: row.get("event_key"),
            payload: row.get("payload"),
        })
        .collect())
}

#[tokio::main]
async fn main() -> Result<(), BoxError> {
    if std::env::var("BILIBI_FACTORY_FIXTURE").as_deref() != Ok("disposable") {
        return Err("set BILIBI_FACTORY_FIXTURE=disposable on an empty disposable DB".into());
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
                 SELECT u.tenant_id,u.name,'ae_operator_' || u.id,'human',i.email
                 FROM users u JOIN user_identities i ON i.id=u.identity_id
                 WHERE u.tenant_id=1 AND u.id IN (2,4) AND u.person_id IS NULL
                 RETURNING id,tenant_id,code
             ), u AS (
                 UPDATE users u SET person_id=p.id FROM p
                 WHERE u.tenant_id=p.tenant_id AND p.code='ae_operator_' || u.id
                 RETURNING u.tenant_id,u.id
             ) INSERT INTO user_desks(tenant_id,user_id,company_id)
               SELECT tenant_id,id,1 FROM u
               ON CONFLICT DO NOTHING;",
        )
        .await?;

    let app: &'static bilibi_web::App = Box::leak(Box::new(bilibi_web::App::new(
        &pool,
        "http://localhost:4000",
    )?));
    app.step_up.set_enforced(false);
    let grants = app.services.get::<Grants>("base/authz.grants")?;
    grants.reconcile(db).await?;

    let tenant = 1_i64;
    let company = 1_i64;
    let login = app
        .user
        .login(
            db,
            "manager@example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await?;
    let manager = app.security.guard(db, &login.token).await?;

    let inv = app
        .services
        .get::<Inventory>(bilibi_factory_inventory::SERVICE)?;

    // 1. Units, locations with distinct cost centers, and material types with inventory_role.
    let kg = inv
        .create_unit(
            db,
            &manager,
            company,
            &NewUnit {
                code: "KG".into(),
                name: "Kilogram".into(),
            },
        )
        .await?;
    let loc_rm = inv
        .create_location(
            db,
            &manager,
            company,
            &NewLocation {
                code: "WH-RM".into(),
                name: "Raw Material Warehouse".into(),
                cost_center: Some("CC-WH-RAW".into()),
            },
        )
        .await?;
    let loc_fg = inv
        .create_location(
            db,
            &manager,
            company,
            &NewLocation {
                code: "WH-FG".into(),
                name: "Finished Goods Warehouse".into(),
                cost_center: Some("CC-WH-FIN".into()),
            },
        )
        .await?;

    let raw_type = inv
        .create_material_type(
            db,
            &manager,
            company,
            &NewMaterialType {
                code: "RAW".into(),
                name: "Raw inputs".into(),
                inventory_role: Some(InventoryRole::RawMaterial),
                property_definitions: Vec::new(),
            },
        )
        .await?;
    let wip_type = inv
        .create_material_type(
            db,
            &manager,
            company,
            &NewMaterialType {
                code: "SEMI".into(),
                name: "Semi-finished".into(),
                inventory_role: Some(InventoryRole::WorkInProgress),
                property_definitions: Vec::new(),
            },
        )
        .await?;

    // Raw material inherits `raw_material` from its material type.
    let mat_raw = inv
        .create_material(
            db,
            &manager,
            company,
            &NewItem {
                sku: "RM-001".into(),
                title: "Base Input Material".into(),
                status: Some("active".into()),
                currency_code: Some("MYR".into()),
                ..NewItem::default()
            },
            kg.id,
            &MaterialTyping {
                material_type_id: Some(raw_type.id),
                inventory_role: None,
                ..MaterialTyping::default()
            },
        )
        .await?;

    // Semi-finished material inherits `work_in_progress` from its type.
    let mat_wip = inv
        .create_material(
            db,
            &manager,
            company,
            &NewItem {
                sku: "WIP-001".into(),
                title: "Intermediate Compound".into(),
                status: Some("active".into()),
                currency_code: Some("MYR".into()),
                ..NewItem::default()
            },
            kg.id,
            &MaterialTyping {
                material_type_id: Some(wip_type.id),
                inventory_role: None,
                ..MaterialTyping::default()
            },
        )
        .await?;

    // Finished material uses explicit per-material override `finished_goods`.
    let mat_fg = inv
        .create_material(
            db,
            &manager,
            company,
            &NewItem {
                sku: "FG-001".into(),
                title: "Finished Product".into(),
                status: Some("active".into()),
                currency_code: Some("MYR".into()),
                ..NewItem::default()
            },
            kg.id,
            &MaterialTyping {
                material_type_id: Some(raw_type.id),
                inventory_role: Some(InventoryRole::FinishedGoods),
                ..MaterialTyping::default()
            },
        )
        .await?;

    // 2. Receipt (valued) with lot identity -> cost_posted (raw_material / goods_received_not_invoiced).
    let rcpt1 = inv
        .record_receipt(
            db,
            &manager,
            company,
            &PostingRequest {
                request_id: "ae-rcpt-1".into(),
                evidence: "PO-1001 GRN-1001".into(),
                effective_at: Some(utc(2025, 1, 5, 9)),
                lines: vec![StockLine {
                    item_id: mat_raw.item_id,
                    location_id: Some(loc_rm.id),
                    quantity: dec("100"),
                    observation: Observation::Measured,
                    unit_cost: Some(dec("10.00")),
                    identity: Some(NewIdentity {
                        kind: IdentityKind::Lot,
                        code: "LOT-RM-01".into(),
                        dimensions: BTreeMap::new(),
                    }),
                    ..StockLine::default()
                }],
                ..PostingRequest::default()
            },
        )
        .await?;
    let rcpt1_stock_entry = rcpt1
        .entries
        .iter()
        .find(|e| e.role == "stock")
        .expect("rcpt1 stock entry");
    let lot_rm_id = rcpt1_stock_entry.identity_id.expect("lot id");

    // 3. Zero-valued receipt (unpriced) -> skipped until cost_basis settles it.
    let rcpt_zero = inv
        .record_receipt(
            db,
            &manager,
            company,
            &PostingRequest {
                request_id: "ae-rcpt-zero".into(),
                evidence: "PO-1002 GRN-1002 unpriced".into(),
                effective_at: Some(utc(2025, 1, 6, 9)),
                lines: vec![StockLine {
                    item_id: mat_raw.item_id,
                    location_id: Some(loc_rm.id),
                    quantity: dec("50"),
                    observation: Observation::Measured,
                    ..StockLine::default()
                }],
                ..PostingRequest::default()
            },
        )
        .await?;
    let rcpt_zero_entry = rcpt_zero
        .entries
        .iter()
        .find(|e| e.role == "stock")
        .expect("zero stock entry");

    let after_zero = fetch_events(db, tenant).await?;
    assert_eq!(
        after_zero.len(),
        1,
        "zero-valued receipt must not emit an accounting event"
    );

    // 4. Cost-basis settlement on the zero-valued receipt -> cost_posted (cost_basis_adjustment).
    inv.record_cost_basis(
        db,
        &manager,
        company,
        &CostBasisRequest {
            request_id: "ae-cb-1".into(),
            transaction_entry_id: rcpt_zero_entry.id,
            unit_cost: Some(dec("12.00")),
            extended_cost: None,
            evidence: "Supplier invoice INV-2001".into(),
            reason: None,
        },
    )
    .await?;

    // 5. Internal transfer between two locations with different cost centers -> 2 cost_posted events.
    inv.record_transfer(
        db,
        &manager,
        company,
        &PostingRequest {
            request_id: "ae-xfer-1".into(),
            evidence: "Transfer RM to FG staging".into(),
            effective_at: Some(utc(2025, 1, 7, 10)),
            lines: vec![StockLine {
                item_id: mat_raw.item_id,
                from_location_id: Some(loc_rm.id),
                to_location_id: Some(loc_fg.id),
                quantity: dec("20"),
                observation: Observation::Measured,
                identity_id: Some(lot_rm_id),
                ..StockLine::default()
            }],
            ..PostingRequest::default()
        },
    )
    .await?;

    // 6. Production consumption with work_centre -> cost_posted (raw_material / work_in_progress, cost_center = WC-MIX-01).
    let mut prod_ctx = BTreeMap::new();
    prod_ctx.insert("work_centre".into(), "WC-MIX-01".into());
    prod_ctx.insert("order_or_batch".into(), "BATCH-2025-01".into());
    let prod_cons1 = inv
        .record_production_consumption(
            db,
            &manager,
            company,
            &PostingRequest {
                request_id: "ae-prod-cons-1".into(),
                evidence: "Issue to mixing batch".into(),
                effective_at: Some(utc(2025, 1, 8, 10)),
                context: prod_ctx.clone(),
                lines: vec![StockLine {
                    item_id: mat_raw.item_id,
                    location_id: Some(loc_rm.id),
                    quantity: dec("30"),
                    observation: Observation::Measured,
                    identity_id: Some(lot_rm_id),
                    ..StockLine::default()
                }],
                ..PostingRequest::default()
            },
            &AUTHORITY,
        )
        .await?;

    // 7. Production transform (RM -> WIP) -> 2 cost_posted events (transform_input & transform_output).
    inv.record_transform(
        db,
        &manager,
        company,
        &PostingRequest {
            request_id: "ae-xform-1".into(),
            evidence: "Transform raw into intermediate".into(),
            effective_at: Some(utc(2025, 1, 9, 10)),
            context: prod_ctx.clone(),
            inputs: vec![StockLine {
                item_id: mat_raw.item_id,
                location_id: Some(loc_rm.id),
                quantity: dec("40"),
                observation: Observation::Measured,
                ..StockLine::default()
            }],
            outputs: vec![StockLine {
                item_id: mat_wip.item_id,
                location_id: Some(loc_rm.id),
                quantity: dec("40"),
                observation: Observation::Measured,
                output_role: Some("primary".into()),
                ..StockLine::default()
            }],
            ..PostingRequest::default()
        },
        &AUTHORITY,
    )
    .await?;

    // 8. Production output (FG) -> cost_posted (finished_goods / work_in_progress).
    inv.record_output(
        db,
        &manager,
        company,
        &PostingRequest {
            request_id: "ae-out-1".into(),
            evidence: "Finished goods output".into(),
            effective_at: Some(utc(2025, 1, 10, 10)),
            context: prod_ctx.clone(),
            lines: vec![StockLine {
                item_id: mat_fg.item_id,
                location_id: Some(loc_fg.id),
                quantity: dec("25"),
                observation: Observation::Measured,
                unit_cost: Some(dec("22.00")),
                ..StockLine::default()
            }],
            ..PostingRequest::default()
        },
        &AUTHORITY,
    )
    .await?;

    // 9. Delivery issue (consumption with shipment context) -> cost_posted (finished_goods / cost_of_goods_sold).
    let mut del_ctx = BTreeMap::new();
    del_ctx.insert("shipment".into(), "DO-2025-001".into());
    inv.record_consumption(
        db,
        &manager,
        company,
        &PostingRequest {
            request_id: "ae-delivery-1".into(),
            evidence: "Delivered finished goods DO-2025-001".into(),
            effective_at: Some(utc(2025, 1, 11, 10)),
            context: del_ctx,
            lines: vec![StockLine {
                item_id: mat_fg.item_id,
                location_id: Some(loc_fg.id),
                quantity: dec("10"),
                observation: Observation::Declared,
                ..StockLine::default()
            }],
            ..PostingRequest::default()
        },
    )
    .await?;

    // 10. Ordinary manual consumption -> cost_posted (raw_material / variance).
    inv.record_consumption(
        db,
        &manager,
        company,
        &PostingRequest {
            request_id: "ae-cons-1".into(),
            evidence: "Lab sample consumption".into(),
            effective_at: Some(utc(2025, 1, 12, 10)),
            lines: vec![StockLine {
                item_id: mat_raw.item_id,
                location_id: Some(loc_rm.id),
                quantity: dec("5"),
                observation: Observation::Measured,
                ..StockLine::default()
            }],
            ..PostingRequest::default()
        },
    )
    .await?;

    // 11. Count adjustment (correction with Observation::Counted) -> cost_reversed (raw_material / variance).
    inv.record_correction(
        db,
        &manager,
        company,
        &PostingRequest {
            request_id: "ae-count-1".into(),
            evidence: "Cycle count 2025-01-13".into(),
            effective_at: Some(utc(2025, 1, 13, 10)),
            corrects_transaction_id: Some(rcpt1.id),
            reason: Some("Cycle count shortage".into()),
            lines: vec![StockLine {
                item_id: mat_raw.item_id,
                location_id: Some(loc_rm.id),
                quantity: dec("-2"),
                observation: Observation::Counted,
                identity_id: Some(lot_rm_id),
                unit_cost: Some(dec("10.00")),
                ..StockLine::default()
            }],
            ..PostingRequest::default()
        },
    )
    .await?;

    // 12. Receipt reversal (non-counted correction of a receipt) -> cost_reversed (raw_material / goods_received_not_invoiced).
    inv.record_correction(
        db,
        &manager,
        company,
        &PostingRequest {
            request_id: "ae-rcpt-rev-1".into(),
            evidence: "Reversal of GRN-1001".into(),
            effective_at: Some(utc(2025, 1, 14, 10)),
            corrects_transaction_id: Some(rcpt1.id),
            reason: Some("Damaged on arrival".into()),
            lines: vec![StockLine {
                item_id: mat_raw.item_id,
                location_id: Some(loc_rm.id),
                quantity: dec("-8"),
                observation: Observation::Declared,
                identity_id: Some(lot_rm_id),
                unit_cost: Some(dec("10.00")),
                ..StockLine::default()
            }],
            ..PostingRequest::default()
        },
    )
    .await?;

    // 13. Back-dated receipt on Jan 8 (same day as production consumption) -> triggers open-period revaluation!
    inv.record_receipt(
        db,
        &manager,
        company,
        &PostingRequest {
            request_id: "ae-rcpt-backdated".into(),
            evidence: "Back-dated receipt PO-1003".into(),
            effective_at: Some(utc(2025, 1, 8, 15)),
            lines: vec![StockLine {
                item_id: mat_raw.item_id,
                location_id: Some(loc_rm.id),
                quantity: dec("50"),
                observation: Observation::Measured,
                unit_cost: Some(dec("20.00")),
                ..StockLine::default()
            }],
            ..PostingRequest::default()
        },
    )
    .await?;

    // 14. Close 2025-01, then settle late freight cost in closed month and run recalculation (run 2) -> period_adjustment!
    let preview1 = inv
        .preview_period_closing(db, &manager, company, 2025, 1)
        .await?;
    inv.close_period(
        db,
        &manager,
        company,
        &ClosePeriodRequest {
            request_id: "ae-close-2025-01-r1".into(),
            period_year: 2025,
            period_month: 1,
            preview_digest: preview1.preview_digest,
            note: None,
        },
    )
    .await?;

    // Late landed freight on rcpt1 in closed period 2025-01.
    inv.record_cost_basis(
        db,
        &manager,
        company,
        &CostBasisRequest {
            request_id: "ae-cb-closed-freight".into(),
            transaction_entry_id: rcpt1_stock_entry.id,
            unit_cost: Some(dec("13.00")),
            extended_cost: None,
            evidence: "Freight bill FRT-99".into(),
            reason: Some("Late ocean freight invoice".into()),
        },
    )
    .await?;

    // Recalculate 2025-01 (run 2) -> emits period_adjustment cost_posted events!
    let preview2 = inv
        .preview_period_closing(db, &manager, company, 2025, 1)
        .await?;
    assert!(
        !preview2.adjustments.is_empty(),
        "recalculation must produce period adjustments"
    );
    inv.close_period(
        db,
        &manager,
        company,
        &ClosePeriodRequest {
            request_id: "ae-close-2025-01-r2".into(),
            period_year: 2025,
            period_month: 1,
            preview_digest: preview2.preview_digest,
            note: Some("Recalculate after late freight".into()),
        },
    )
    .await?;

    // 14b. Non-counted production correction without repeating `work_centre` -> cost_reversed
    // (raw_material / work_in_progress, cost_center inherits root WC-MIX-01).
    inv.record_production_correction(
        db,
        &manager,
        company,
        &PostingRequest {
            request_id: "ae-prod-corr-1".into(),
            evidence: "Return excess mixing input".into(),
            effective_at: Some(utc(2025, 2, 1, 10)),
            corrects_transaction_id: Some(prod_cons1.id),
            reason: Some("Over-issued to mixing batch".into()),
            lines: vec![StockLine {
                item_id: mat_raw.item_id,
                location_id: Some(loc_rm.id),
                quantity: dec("5"),
                observation: Observation::Declared,
                identity_id: Some(lot_rm_id),
                unit_cost: Some(dec("10.00")),
                ..StockLine::default()
            }],
            ..PostingRequest::default()
        },
        &AUTHORITY,
    )
    .await?;

    // 14c. Valued correction of an initially unpriced receipt (whose original posting entry had
    // extended_cost = 0) -> cost_reversed with reverses_movement_id = null.
    inv.record_correction(
        db,
        &manager,
        company,
        &PostingRequest {
            request_id: "ae-rcpt-zero-rev-1".into(),
            evidence: "Return part of initially unpriced GRN-1002".into(),
            effective_at: Some(utc(2025, 2, 2, 10)),
            corrects_transaction_id: Some(rcpt_zero.id),
            reason: Some("Short-shipped quantity discovered later".into()),
            lines: vec![StockLine {
                item_id: mat_raw.item_id,
                location_id: Some(loc_rm.id),
                quantity: dec("-3"),
                observation: Observation::Declared,
                unit_cost: Some(dec("12.00")),
                ..StockLine::default()
            }],
            ..PostingRequest::default()
        },
    )
    .await?;

    // 15. Verify all emitted events and 1:1 reconciliation with factory_inventory_cost_entries.
    let events = fetch_events(db, tenant).await?;
    let client = db.get().await?;
    let cost_row_count: i64 = client
        .query_one(
            "SELECT count(*) FROM factory_inventory_cost_entries WHERE tenant_id = $1 AND company_id = $2 AND extended_cost <> 0",
            &[&tenant, &company],
        )
        .await?
        .get(0);
    assert_eq!(
        events.len() as i64,
        cost_row_count,
        "1:1 event count must equal non-zero cost ledger rows"
    );

    // Check every expected movement_kind and event type is present.
    let mut seen_kinds = BTreeMap::<String, usize>::new();
    let mut seen_events = BTreeMap::<String, usize>::new();
    for ev in &events {
        assert_eq!(ev.version, 1, "event version must be 1");
        assert!(
            ev.event_key.starts_with("cost_entry:"),
            "key must be cost_entry:<id>"
        );
        assert!(
            ev.subject.starts_with("material:1:"),
            "subject must be material:<company_id>:<item_id>"
        );
        assert_eq!(
            ev.payload["movement_id"].as_str(),
            Some(ev.event_key.as_str())
        );
        *seen_events.entry(ev.name.clone()).or_default() += 1;
        let mk = ev.payload["movement_kind"]
            .as_str()
            .expect("movement_kind")
            .to_owned();
        *seen_kinds.entry(mk).or_default() += 1;
    }

    for required in [
        "receipt",
        "cost_basis_adjustment",
        "transfer",
        "production_consumption",
        "transform_input",
        "transform_output",
        "production_output",
        "delivery_issue",
        "consumption",
        "count_adjustment",
        "correction",
        "revaluation",
        "period_adjustment",
    ] {
        assert!(
            seen_kinds.contains_key(required),
            "missing expected movement_kind: {required}"
        );
    }
    assert!(seen_events.get(COST_POSTED_EVENT).copied().unwrap_or(0) > 0);
    assert_eq!(
        seen_events.get(COST_REVERSED_EVENT).copied().unwrap_or(0),
        4,
        "expected 4 cost_reversed events (count_adjustment + receipt reversal + production correction + unpriced receipt reversal)"
    );

    let emitted_ids: std::collections::HashSet<&str> =
        events.iter().map(|e| e.event_key.as_str()).collect();
    for ev in &events {
        if let Some(rev_id) = ev.payload["reverses_movement_id"].as_str() {
            assert!(
                emitted_ids.contains(rev_id),
                "reverses_movement_id {rev_id} must correspond to an emitted event"
            );
        }
    }

    // Check specific accounting role & cost center assertions.
    let find_kind = |mk: &str| {
        events
            .iter()
            .find(|e| e.payload["movement_kind"].as_str() == Some(mk))
            .expect("movement kind present")
    };
    let find_request = |req_id: &str| {
        events
            .iter()
            .find(|e| e.payload["source_reference"]["request_id"].as_str() == Some(req_id))
            .expect("request event present")
    };
    let ev_rcpt = find_kind("receipt");
    assert_eq!(ev_rcpt.payload["account_role"], "raw_material");
    assert_eq!(
        ev_rcpt.payload["counterpart_role"],
        "goods_received_not_invoiced"
    );
    assert_eq!(ev_rcpt.payload["cost_center"], "CC-WH-RAW");
    assert_eq!(ev_rcpt.payload["lot_code"], "LOT-RM-01");

    let ev_prod_cons = find_kind("production_consumption");
    assert_eq!(ev_prod_cons.payload["account_role"], "raw_material");
    assert_eq!(ev_prod_cons.payload["counterpart_role"], "work_in_progress");
    assert_eq!(ev_prod_cons.payload["cost_center"], "WC-MIX-01");

    let ev_xform_out = find_kind("transform_output");
    assert_eq!(ev_xform_out.payload["account_role"], "work_in_progress");
    assert_eq!(ev_xform_out.payload["counterpart_role"], "work_in_progress");

    let ev_out = find_kind("production_output");
    assert_eq!(ev_out.payload["account_role"], "finished_goods");
    assert_eq!(ev_out.payload["counterpart_role"], "work_in_progress");

    let ev_del = find_kind("delivery_issue");
    assert_eq!(ev_del.payload["account_role"], "finished_goods");
    assert_eq!(ev_del.payload["counterpart_role"], "cost_of_goods_sold");
    assert_eq!(ev_del.payload["cost_center"], "CC-WH-FIN");

    let ev_count = find_kind("count_adjustment");
    assert_eq!(ev_count.name, COST_REVERSED_EVENT);
    assert_eq!(ev_count.payload["counterpart_role"], "variance");
    assert_eq!(ev_count.payload["reverses_transaction_id"], rcpt1.id);

    let ev_rev = find_kind("correction");
    assert_eq!(ev_rev.name, COST_REVERSED_EVENT);
    assert_eq!(
        ev_rev.payload["counterpart_role"],
        "goods_received_not_invoiced"
    );
    assert_eq!(ev_rev.payload["reverses_transaction_id"], rcpt1.id);
    assert!(ev_rev.payload["reverses_movement_id"].as_str().is_some());

    let ev_prod_corr = find_request("ae-prod-corr-1");
    assert_eq!(ev_prod_corr.name, COST_REVERSED_EVENT);
    assert_eq!(ev_prod_corr.payload["movement_kind"], "correction");
    assert_eq!(ev_prod_corr.payload["account_role"], "raw_material");
    assert_eq!(ev_prod_corr.payload["counterpart_role"], "work_in_progress");
    assert_eq!(ev_prod_corr.payload["cost_center"], "WC-MIX-01");
    assert_eq!(
        ev_prod_corr.payload["reverses_transaction_id"],
        prod_cons1.id
    );
    assert!(ev_prod_corr.payload["reverses_movement_id"]
        .as_str()
        .is_some());

    let ev_rcpt_zero_rev = find_request("ae-rcpt-zero-rev-1");
    assert_eq!(ev_rcpt_zero_rev.name, COST_REVERSED_EVENT);
    assert_eq!(ev_rcpt_zero_rev.payload["movement_kind"], "correction");
    assert_eq!(
        ev_rcpt_zero_rev.payload["counterpart_role"],
        "goods_received_not_invoiced"
    );
    assert_eq!(
        ev_rcpt_zero_rev.payload["reverses_transaction_id"],
        rcpt_zero.id
    );
    assert!(ev_rcpt_zero_rev.payload["reverses_movement_id"].is_null());

    let ev_pa = find_kind("period_adjustment");
    assert_eq!(ev_pa.name, COST_POSTED_EVENT);
    assert_eq!(ev_pa.payload["period"], "2025-01");
    assert_eq!(ev_pa.payload["closing_run_number"], 2);

    // Exact numeric 1:1 reconciliation between base_events and factory_inventory_cost_entries.
    let reconciled: bool = client
        .query_one(
            "WITH ev AS (
               SELECT (payload->>'item_id')::bigint AS item_id,
                      payload->>'currency_code' AS currency_code,
                      sum((payload->>'amount')::numeric) AS total
               FROM base_events
               WHERE tenant_id = $1 AND publisher = 'factory/inventory'
               GROUP BY 1, 2
             ), ce AS (
               SELECT m.item_id, c.currency_code, sum(c.extended_cost) AS total
               FROM factory_inventory_cost_entries c
               JOIN factory_inventory_materials m ON m.company_id = c.company_id AND m.id = c.material_id
               WHERE c.tenant_id = $1 AND c.company_id = $2
               GROUP BY 1, 2
             )
             SELECT NOT EXISTS (
               SELECT 1 FROM ev FULL OUTER JOIN ce
                 ON ev.item_id = ce.item_id AND ev.currency_code = ce.currency_code
               WHERE COALESCE(ev.total, 0) <> COALESCE(ce.total, 0)
             )",
            &[&tenant, &company],
        )
        .await?
        .get(0);
    assert!(
        reconciled,
        "base_events amounts must reconcile 1:1 with factory_inventory_cost_entries"
    );

    println!(
        "PASS: {} accounting events recorded and reconciled 1:1 with cost ledger.",
        events.len()
    );
    println!("Event counts by type: {seen_events:?}");
    println!("Event counts by movement_kind: {seen_kinds:?}");
    println!("\nSample event payloads:");
    for sample_kind in [
        "receipt",
        "cost_basis_adjustment",
        "transfer",
        "production_consumption",
        "transform_output",
        "production_output",
        "delivery_issue",
        "count_adjustment",
        "correction",
        "revaluation",
        "period_adjustment",
    ] {
        let ev = find_kind(sample_kind);
        println!(
            "\n--- {} (id={}, key={}, subject={}) ---\n{}",
            ev.name,
            ev.id,
            ev.event_key,
            ev.subject,
            serde_json::to_string_pretty(&ev.payload)?
        );
    }

    Ok(())
}
