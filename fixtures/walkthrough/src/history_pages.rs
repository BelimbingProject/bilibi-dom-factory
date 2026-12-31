//! Who sees the History of each editable Factory page, through the panel the
//! host mounts. Run AFTER production-execution and shop-floor, once, on their
//! disposable database. Nobody but the auditor holds the audit permission. Each
//! line is `ok` or `FAIL`; the run fails if any check does.
//!
//! The editor works in Company 001 and may edit every page, the viewer only
//! reads, the auditor reads and holds the audit permission, the second editor
//! works in Company 002 only, the last one in the other tenant.
use bilibi_database::{page_write, Db, Error};
use bilibi_factory_inventory::{
    ClosePeriodRequest, CostBasisRequest, Decimal, Inventory, ItemUpdate, Map, MaterialTypeUpdate,
    MaterialTyping, NewItem, NewLocation, NewMaterialType, NewUnit, PostingRequest, StockLine,
};
use bilibi_factory_product_definition::{
    NewResource, NewResourceType, ProductDefinition, ResourceTypeUpdate, ResourceUpdate,
};
use bilibi_factory_production_execution::{
    NewFault, NewOrder, ProductionExecution, WorkPlan, WorkStep,
};
use bilibi_tenancy::Scope;
use bilibi_ui::page::{LiveInput, LiveRequest, LiveState, PageRequest, PageService};
use serde_json::{json, Value};
use std::collections::HashMap;

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

type Failure = Box<dyn std::error::Error>;

const INVENTORY: &str = "factory/inventory.pages";
const DEFINITION: &str = "factory/product_definition.pages";
const PRODUCTION: &str = "factory/production_execution.pages";

const VIEWS: &[&str] = &[
    "factory.inventory.configuration.view",
    "commerce.inventory.item.list",
    "commerce.inventory.item.view",
    "factory.product-definition.configuration.view",
    "factory.production-execution.configuration.view",
    "factory.production-execution.floor.view",
];
const WRITES: &[&str] = &[
    "factory.inventory.configuration.manage",
    "factory.inventory.catalog.manage",
    "factory.inventory.stock.post",
    "factory.inventory.valuation.view",
    "factory.inventory.valuation.manage",
    "factory.inventory.production.post",
    "commerce.inventory.item.create",
    "commerce.inventory.item.update",
    "factory.product-definition.configuration.manage",
    "factory.production-execution.configuration.manage",
    "factory.production-execution.operation.complete",
    "factory.production-execution.fault.record",
    "factory.production-execution.wastage.record",
    "factory.production-execution.wastage.correct",
    "factory.production-execution.measurement.record",
    "factory.production-execution.measurement.correct",
    "factory.production-execution.labour.record",
];

#[derive(Default)]
struct Proof {
    failed: Vec<String>,
}
impl Proof {
    fn check(&mut self, label: &str, ok: bool) {
        println!("{} {label}", if ok { "ok  " } else { "FAIL" });
        if !ok {
            self.failed.push(label.into());
        }
    }
}

struct Reader<'a> {
    app: &'a bilibi_web::App,
    token: String,
    scope: Scope,
}
impl<'a> Reader<'a> {
    async fn sign_in(app: &'a bilibi_web::App, db: &mut Db, email: &str) -> Result<Self, Failure> {
        let login = app
            .user
            .login(db, email, bilibi_walkthrough_fixture::PASSWORD)
            .await?;
        let scope = app.security.guard(db, &login.token).await?;
        Ok(Self {
            app,
            token: login.token,
            scope,
        })
    }

    /// The History the host mounts on a page, or a refusal.
    async fn history(&self, db: &mut Db, page: &Page) -> Result<Result<String, Error>, Failure> {
        let service = self
            .app
            .services
            .get::<PageService<Scope, Error>>("base/audit_views.history")?;
        let path: HashMap<String, String> = [
            ("panel", "page-history".to_owned()),
            ("service", page.service.to_owned()),
            ("operation", page.operation.to_owned()),
            ("address", page.address.to_string()),
        ]
        .into_iter()
        .map(|(name, value)| (name.to_owned(), value))
        .collect();
        let mounted = service
            .0
            .mount(PageRequest {
                db,
                operation: "page",
                scope: Some(&self.scope),
                path: &path,
                query: &HashMap::new(),
                body: &[],
                framed: false,
            })
            .await;
        let mut panel = match mounted {
            Ok(panel) => panel.ok_or("the History panel did not mount")?,
            Err(error) => return Ok(Err(error)),
        };
        Ok(panel
            .update(LiveRequest {
                db,
                scope: &self.scope,
                credential: &self.token,
                input: LiveInput::Refresh,
            })
            .await
            .map(|body| body.html))
    }

    /// Sends one event to an Inventory page, as the page socket does.
    async fn stock_event(
        &self,
        db: &mut Db,
        state: &mut Box<dyn LiveState<Scope, Error>>,
        payload: Value,
    ) -> Result<(), Failure> {
        let name = payload["type"].as_str().unwrap_or("").to_owned();
        let contracts = self
            .app
            .services
            .get::<bilibi_agent_api::page::PageContracts>(bilibi_agent_api::page::SERVICE)?;
        let event = page_write::Event {
            service: INVENTORY,
            permit: contracts.permit(INVENTORY, &name),
            name,
        };
        page_write::during(event, async {
            state
                .update(LiveRequest {
                    db,
                    scope: &self.scope,
                    credential: &self.token,
                    input: LiveInput::Event(&payload),
                })
                .await
        })
        .await?;
        Ok(())
    }
}

/// One page and the address values.
struct Page {
    service: &'static str,
    operation: &'static str,
    address: Value,
}
fn page(service: &'static str, operation: &'static str, address: Value) -> Page {
    Page {
        service,
        operation,
        address,
    }
}

fn shows(trail: &Result<String, Error>, text: &str) -> bool {
    trail.as_ref().is_ok_and(|html| html.contains(text))
}
fn refused(trail: &Result<String, Error>) -> bool {
    matches!(
        trail,
        Err(Error::Forbidden | Error::NotFound | Error::Invalid)
    )
}

async fn grant(db: &Db, tenant: i64, user: i64, capabilities: &[&str]) -> Result<(), Failure> {
    let capabilities: Vec<String> = capabilities.iter().map(|key| (*key).to_owned()).collect();
    db.get()
        .await?
        .execute(
            "INSERT INTO principal_capabilities(tenant_id,user_id,capability,is_allowed)
             SELECT $1,$2,key,true FROM unnest($3::text[]) key ON CONFLICT DO NOTHING",
            &[&tenant, &user, &capabilities],
        )
        .await?;
    Ok(())
}

async fn allow(db: &Db, capability: &str, allowed: bool) -> Result<(), Failure> {
    db.get()
        .await?
        .execute(
            "UPDATE principal_capabilities SET is_allowed=$2 WHERE tenant_id=1 AND user_id=1 AND capability=$1",
            &[&capability, &allowed],
        )
        .await?;
    Ok(())
}

#[tokio::main]
async fn main() -> Result<(), Failure> {
    if std::env::var("BILIBI_FACTORY_FIXTURE").as_deref() != Ok("disposable") {
        return Err("set BILIBI_FACTORY_FIXTURE=disposable".into());
    }
    let pool = bilibi_database_pool::pool(&std::env::var("DATABASE_URL")?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    let app = bilibi_web::App::new(&pool, "http://localhost:35591")?;
    app.step_up.set_enforced(false);
    let order: i64 = db
        .get()
        .await?
        .query_opt(
            "SELECT id FROM factory_production_orders WHERE tenant_id=1 AND company_id=1 AND code='ORD-1'",
            &[],
        )
        .await?
        .ok_or("run production-execution and shop-floor first on a disposable database")?
        .get(0);
    let all: Vec<&str> = VIEWS.iter().chain(WRITES).copied().collect();
    grant(db, 1, 1, &all).await?;
    grant(db, 1, 2, VIEWS).await?;
    // The auditor opens the pages and holds the audit permission, no write.
    grant(db, 1, 3, VIEWS).await?;
    grant(db, 1, 3, &["admin.audit.log.list"]).await?;
    grant(db, 1, 7, &all).await?;
    grant(db, 2, 5, &all).await?;
    db.get()
        .await?
        .batch_execute(
            "INSERT INTO user_desks(tenant_id,user_id,company_id) VALUES(1,1,1) ON CONFLICT DO NOTHING;
             DELETE FROM user_desks WHERE tenant_id=1 AND user_id=7 AND company_id<>2;
             INSERT INTO user_desks(tenant_id,user_id,company_id) VALUES(1,7,2) ON CONFLICT DO NOTHING;
             INSERT INTO user_desks(tenant_id,user_id,company_id) VALUES(2,5,100) ON CONFLICT DO NOTHING;",
        )
        .await?;
    let editor = Reader::sign_in(&app, db, "manager@example.test").await?;
    let viewer = Reader::sign_in(&app, db, "viewer@example.test").await?;
    let auditor = Reader::sign_in(&app, db, "staff@example.test").await?;
    let second = Reader::sign_in(&app, db, "contractor@example.test").await?;
    let other = Reader::sign_in(&app, db, "manager@other.example.test").await?;
    for (name, reader) in [
        ("editor", &editor),
        ("second editor", &second),
        ("other tenant", &other),
    ] {
        println!(
            "{name} works in company {:?}",
            reader.scope.current_company().map(|id| id.get())
        );
    }

    let inventory = app
        .services
        .get::<Inventory>(bilibi_factory_inventory::SERVICE)?;
    let definitions = app
        .services
        .get::<ProductDefinition>(bilibi_factory_product_definition::SERVICE)?;
    let production = app
        .services
        .get::<ProductionExecution>(bilibi_factory_production_execution::SERVICE)?;
    let by = &editor.scope;

    // One change of each kind a page makes, as the editor.
    let unit_of = |code: &str| NewUnit {
        code: code.into(),
        name: code.into(),
    };
    let spare = inventory
        .create_unit(db, by, 1, &unit_of("HIST-GONE"))
        .await?;
    inventory.retire_unit(db, by, 1, spare.id).await?;
    let native = inventory.create_unit(db, by, 1, &unit_of("HIST-U")).await?;
    let boxed = inventory
        .create_unit(db, by, 1, &unit_of("HIST-BOX"))
        .await?;
    let kind = inventory
        .create_material_type(
            db,
            by,
            1,
            &NewMaterialType {
                code: "HIST-MT".into(),
                name: "History type".into(),
                inventory_role: None,
                property_definitions: Vec::new(),
            },
        )
        .await?;
    inventory
        .update_material_type(
            db,
            by,
            1,
            kind.id,
            &MaterialTypeUpdate {
                name: Some("History type renamed".into()),
                ..Default::default()
            },
        )
        .await?;
    let material = inventory
        .create_material(
            db,
            by,
            1,
            &NewItem {
                sku: "HIST-SKU".into(),
                title: "History material".into(),
                currency_code: Some("MYR".into()),
                ..Default::default()
            },
            native.id,
            &MaterialTyping::default(),
        )
        .await?;
    inventory
        .update_material(
            db,
            by,
            1,
            material.item_id,
            &ItemUpdate {
                title: Some("History material renamed".into()),
                ..Default::default()
            },
            &Map::new(),
        )
        .await?;
    inventory
        .define_conversion(db, by, 1, material.item_id, boxed.id, Decimal::from(12))
        .await?;
    let location = inventory
        .create_location(
            db,
            by,
            1,
            &NewLocation {
                code: "HIST-LOC".into(),
                name: "History store".into(),
                cost_center: None,
            },
        )
        .await?;
    let receipt = inventory
        .record_receipt(
            db,
            by,
            1,
            &PostingRequest {
                request_id: "hist-receipt".into(),
                evidence: "walkthrough".into(),
                lines: vec![StockLine {
                    item_id: material.item_id,
                    location_id: Some(location.id),
                    quantity: Decimal::from(5),
                    ..Default::default()
                }],
                ..Default::default()
            },
        )
        .await?;
    let stocked = receipt
        .entries
        .iter()
        .find(|entry| entry.role == "stock")
        .ok_or("the receipt has no stock entry")?;
    inventory
        .record_cost_basis(
            db,
            by,
            1,
            &CostBasisRequest {
                request_id: "hist-cost".into(),
                transaction_entry_id: stocked.id,
                unit_cost: Some(Decimal::from(3)),
                extended_cost: None,
                evidence: "invoice".into(),
                reason: None,
            },
        )
        .await?;
    let preview = inventory
        .preview_period_closing(db, by, 1, 2026, 11)
        .await?;
    inventory
        .close_period(
            db,
            by,
            1,
            &ClosePeriodRequest {
                request_id: "hist-close".into(),
                period_year: 2026,
                period_month: 11,
                preview_digest: preview.preview_digest,
                note: None,
            },
        )
        .await?;

    // The Stock page's own receiving location, saved from the page.
    let pages = app.services.get::<PageService<Scope, Error>>(INVENTORY)?;
    let mut stock = pages
        .0
        .mount(PageRequest {
            db,
            operation: "stock",
            scope: Some(by),
            path: &HashMap::new(),
            query: &HashMap::new(),
            body: &[],
            framed: false,
        })
        .await?
        .ok_or("the Stock page is not live")?;
    editor
        .stock_event(db, &mut stock, json!({"type": "open_receiving_location"}))
        .await?;
    editor
        .stock_event(
            db,
            &mut stock,
            json!({"type": "save_receiving_location", "receiving_location[location_code]": "HIST-LOC"}),
        )
        .await?;

    let resource_type = definitions
        .create_resource_type(
            db,
            by,
            1,
            &NewResourceType {
                code: "HIST-RT".into(),
                name: "History machines".into(),
                property_definitions: Vec::new(),
            },
        )
        .await?;
    definitions
        .update_resource_type(
            db,
            by,
            1,
            resource_type.id,
            &ResourceTypeUpdate {
                name: Some("History machines renamed".into()),
                ..Default::default()
            },
        )
        .await?;
    let resource = definitions
        .create_resource(
            db,
            by,
            1,
            &NewResource {
                code: "HIST-R".into(),
                name: "History press".into(),
                resource_type_id: resource_type.id,
                properties: Map::new(),
            },
        )
        .await?;
    definitions
        .update_resource(
            db,
            by,
            1,
            resource.id,
            &ResourceUpdate {
                name: Some("History press renamed".into()),
                ..Default::default()
            },
        )
        .await?;

    let reason = production
        .create_wastage_reason(db, by, 1, &json!({"code":"HIST-WR","label":"Spill"}))
        .await?;
    production
        .update_wastage_reason(
            db,
            by,
            1,
            reason["id"].as_i64().ok_or("no reason id")?,
            &json!({"label":"Spilled"}),
        )
        .await?;
    let role = production
        .create_labour_role(db, by, 1, &json!({"code":"HIST-LR","label":"Fitter"}))
        .await?;
    production
        .update_labour_role(
            db,
            by,
            1,
            role["id"].as_i64().ok_or("no role id")?,
            &json!({"label":"Senior fitter"}),
        )
        .await?;
    let measured = production
        .create_measurement_type(
            db,
            by,
            1,
            &json!({"code":"HIST-MEAS","label":"Gap","value_type":"integer"}),
        )
        .await?;
    production
        .update_measurement_type(
            db,
            by,
            1,
            measured["id"].as_i64().ok_or("no type id")?,
            &json!({"label":"Gap width"}),
        )
        .await?;
    let (sensor, _) = production
        .create_fault_sensor(db, by, 1, "HIST-SENSOR")
        .await?;
    production
        .set_fault_sensor_active(db, by, 1, sensor.id, false)
        .await?;
    production
        .set_fault_technician(db, by, 1, resource.id, Some(by.user()))
        .await?;
    let fault = production
        .report_fault(
            db,
            by,
            1,
            &NewFault {
                resource_id: resource.id,
                description: "History fault".into(),
                request_id: "hist-fault".into(),
            },
        )
        .await?;
    let version: i64 = db
        .get()
        .await?
        .query_one(
            "SELECT version::bigint FROM factory_faults WHERE tenant_id=1 AND id=$1",
            &[&fault.id],
        )
        .await?
        .get(0);
    production
        .fix_fault(db, by, 1, fault.id, version, "HIST-FIX")
        .await?;
    let job = production
        .create_order(
            db,
            by,
            1,
            &NewOrder {
                code: "HIST-ORD".into(),
                description: Some("History custom job".into()),
                work_plan: WorkPlan {
                    steps: vec![WorkStep {
                        code: "CUT".into(),
                        instructions: None,
                    }],
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .await?;
    production.release_order(db, by, 1, job.id, None).await?;
    // Company 002's own change.
    let theirs = inventory
        .create_unit(db, &second.scope, 2, &unit_of("C2-UNIT"))
        .await?;
    inventory
        .retire_unit(db, &second.scope, 2, theirs.id)
        .await?;

    let at = |id: i64| json!({"id": id.to_string()});
    let floor = || json!({"order": order.to_string()});
    // Every editable page, and what the History shows the editor.
    let editable: Vec<(Page, Vec<&str>)> = vec![
        (page(INVENTORY, "units", json!({})), vec!["HIST-GONE"]),
        (
            page(INVENTORY, "material_types", json!({})),
            vec!["HIST-MT"],
        ),
        (
            page(INVENTORY, "materials", json!({"company": "1"})),
            vec!["Item · HIST-SKU", "History material renamed"],
        ),
        (
            page(INVENTORY, "conversions", json!({})),
            vec!["Conversion · HIST-SKU · HIST-BOX"],
        ),
        (
            page(INVENTORY, "valuation", json!({})),
            vec!["Cost basis · HIST-SKU"],
        ),
        (page(INVENTORY, "closings", json!({})), vec!["Closing"]),
        (
            page(INVENTORY, "stock", json!({})),
            vec!["Purchase receiving location", "HIST-LOC"],
        ),
        (page(DEFINITION, "resources", json!({})), vec!["HIST-R"]),
        (
            page(DEFINITION, "resource-types", json!({})),
            vec!["HIST-RT"],
        ),
        (
            page(PRODUCTION, "wastage-reasons", json!({})),
            vec!["HIST-WR", "Spilled"],
        ),
        (
            page(PRODUCTION, "labour-roles", json!({})),
            vec!["HIST-LR", "Senior fitter"],
        ),
        (
            page(PRODUCTION, "measurement-types", json!({})),
            vec!["HIST-MEAS", "Gap width"],
        ),
        (
            page(PRODUCTION, "faults", json!({})),
            vec!["HIST-SENSOR", "Line technician · HIST-R"],
        ),
        (page(PRODUCTION, "fault", at(fault.id)), vec!["HIST-FIX"]),
        (page(PRODUCTION, "order", at(job.id)), vec!["released"]),
        (
            page(PRODUCTION, "floor", floor()),
            vec![
                "Wastage correction",
                "Measurement correction",
                "Labour entry",
            ],
        ),
    ];

    let mut proof = Proof::default();
    println!("-- an editor without the audit permission");
    for (page, expected) in &editable {
        let trail = editor.history(db, page).await?;
        if let Err(error) = &trail {
            println!("     {}: {error}", page.operation);
        }
        proof.check(
            &format!(
                "{} shows the editor {}",
                page.operation,
                expected.join(", ")
            ),
            expected.iter().all(|text| shows(&trail, text)),
        );
        proof.check(
            &format!("{} shows nothing of Company 002", page.operation),
            !shows(&trail, "C2-UNIT"),
        );
        let trail = auditor.history(db, page).await?;
        // Costs need the valuation permission, the auditor's too.
        if matches!(page.operation, "valuation" | "closings") {
            proof.check(
                &format!("{} refuses the auditor without costs", page.operation),
                refused(&trail),
            );
        } else {
            proof.check(
                &format!("{} shows the auditor, who may not edit", page.operation),
                expected.iter().all(|text| shows(&trail, text)),
            );
        }
        proof.check(
            &format!("{} refuses the viewer", page.operation),
            refused(&viewer.history(db, page).await?),
        );
        for (name, reader) in [("Company 002", &second), ("the other tenant", &other)] {
            let trail = reader.history(db, page).await?;
            proof.check(
                &format!("{} shows {name} nothing of Company 001", page.operation),
                expected.iter().all(|text| !shows(&trail, text)),
            );
        }
    }
    println!("-- what each History leaves out or adds");
    let trail = editor
        .history(db, &page(INVENTORY, "materials", json!({"company": "1"})))
        .await?;
    proof.check(
        "a material edit says nothing about the unchanged record",
        !shows(&trail, "No field changes recorded"),
    );
    for operation in ["order", "floor"] {
        let address = if operation == "order" {
            at(order)
        } else {
            floor()
        };
        let trail = editor
            .history(db, &page(PRODUCTION, operation, address))
            .await?;
        proof.check(
            &format!("{operation} shows the time clocked on the order"),
            shows(&trail, "Labour entry") && shows(&trail, "Labour correction"),
        );
        proof.check(
            &format!("{operation} names no reference by number"),
            !shows(&trail, "Identity ID") && !shows(&trail, "Role ID"),
        );
    }
    println!("-- a record of another company or tenant");
    for (name, reader) in [("Company 002", &second), ("the other tenant", &other)] {
        for page in [
            page(PRODUCTION, "order", at(job.id)),
            page(PRODUCTION, "fault", at(fault.id)),
            page(PRODUCTION, "floor", floor()),
            page(INVENTORY, "materials", json!({"company": "1"})),
            page(INVENTORY, "stock", json!({"company": "1"})),
        ] {
            proof.check(
                &format!("{name} is refused Company 001's {}", page.operation),
                refused(&reader.history(db, &page).await?),
            );
        }
    }
    let trail = second
        .history(db, &page(INVENTORY, "units", json!({})))
        .await?;
    proof.check(
        "the Company 002 editor sees Company 002's unit only",
        shows(&trail, "C2-UNIT") && !shows(&trail, "HIST-GONE"),
    );

    println!("-- pages with nothing to edit in place");
    for page in [
        page(INVENTORY, "lots", json!({})),
        page(INVENTORY, "lot", at(1)),
        page(INVENTORY, "movement", at(receipt.id)),
        page(PRODUCTION, "orders", json!({})),
    ] {
        proof.check(
            &format!("{} has no History", page.operation),
            refused(&editor.history(db, &page).await?),
        );
    }

    println!("-- a permission taken away");
    allow(db, "factory.inventory.catalog.manage", false).await?;
    proof.check(
        "without catalog manage the Units History closes",
        refused(
            &editor
                .history(db, &page(INVENTORY, "units", json!({})))
                .await?,
        ),
    );
    allow(db, "factory.inventory.catalog.manage", true).await?;
    allow(db, "factory.inventory.valuation.view", false).await?;
    proof.check(
        "without the valuation permission the Valuation History closes",
        refused(
            &editor
                .history(db, &page(INVENTORY, "valuation", json!({})))
                .await?,
        ),
    );
    proof.check(
        "and the Closings History",
        refused(
            &editor
                .history(db, &page(INVENTORY, "closings", json!({})))
                .await?,
        ),
    );
    allow(db, "factory.inventory.valuation.view", true).await?;

    if proof.failed.is_empty() {
        println!("Factory page History: every check passed");
        Ok(())
    } else {
        Err(format!("failed: {}", proof.failed.join("; ")).into())
    }
}
