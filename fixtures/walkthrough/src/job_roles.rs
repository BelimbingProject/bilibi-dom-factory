//! Exercise the installed roles through the owners, on a fresh disposable database.
use bilibi_authz::grants::{Assignment, Direct, Grants};
use bilibi_database::{Db, MutationBoundary};
use bilibi_factory_inventory::{
    ClosePeriodRequest, CostBasisRequest, Decimal, IdentityKind, Inventory, MaterialTyping,
    NewIdentity, NewItem, NewLocation, NewUnit, PostingRequest, ResolveSalesReturn,
    ResolveWarehouseTransfer, StockLine,
};
use bilibi_factory_product_definition::{
    NewDefinition, NewResource, NewResourceType, ProductDefinition,
};
use bilibi_factory_production_execution::{
    Completion, NewOrder, OrderKind, ProductionExecution, Source,
};
use bilibi_tenancy::Scope;
use bilibi_user::{AccountError, AccountField};
use serde_json::json;
use std::time::SystemTime;

mod core_products;
mod desks;

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

type Error = Box<dyn std::error::Error>;

async fn login(db: &mut Db, app: &bilibi_web::App, email: &str) -> Result<Scope, Error> {
    let login = app
        .user
        .login(db, email, bilibi_walkthrough_fixture::PASSWORD)
        .await?;
    Ok(app.security.guard(db, &login.token).await?)
}

fn denied<T, E: std::fmt::Display>(risk: &str, result: Result<T, E>) {
    match result {
        Err(error) if error.to_string().contains("Access denied") => println!("Refused {risk}"),
        Err(error) => panic!("{risk}: unexpected error {error}"),
        Ok(_) => panic!("Allowed {risk}"),
    }
}

fn line(item_id: i64, location: i64, quantity: i64) -> StockLine {
    StockLine {
        item_id,
        location_id: Some(location),
        quantity: Decimal::from(quantity),
        ..Default::default()
    }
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
    let app = bilibi_web::App::new(&pool, "http://localhost:35591")?;
    app.step_up.set_enforced(false);
    bilibi_database::seeds::run(
        db,
        &bilibi_web::modules()?,
        app.services.catalog()?,
        &app.services,
    )
    .await?;
    let grants = app.services.get::<Grants>("base/authz.grants")?;
    grants.reconcile(db).await?;
    let stock = app
        .services
        .get::<Inventory>(bilibi_factory_inventory::SERVICE)?;
    let definitions = app
        .services
        .get::<ProductDefinition>(bilibi_factory_product_definition::SERVICE)?;
    let floor = app
        .services
        .get::<ProductionExecution>(bilibi_factory_production_execution::SERVICE)?;
    let admin = login(db, &app, "ai@agent.my").await?;
    let c = bilibi_walkthrough_fixture::checking().await?;
    desks::assign_viewer_and_manager(db, &[]).await?;
    c.batch_execute("INSERT INTO user_desks(tenant_id,user_id,company_id) VALUES (1,2,2),(1,4,1),(1,6,1),(1,7,1) ON CONFLICT DO NOTHING").await?;

    // Remove the fixture's example roles. Give Staff separately, with no desk
    // on the Staff-only account and a company limit on Warehouse only.
    let boundary = app
        .services
        .get::<MutationBoundary>("base/database.mutations")?;
    for (user, old, job) in [
        (1, 1, "engineering"),
        (2, 2, "warehouse"),
        (4, 4, "finance"),
        (7, 3, "production"),
        (3, 3, ""),
    ] {
        grants.assign_role(db, &admin, user, old, false).await?;
        for code in ["staff", job].into_iter().filter(|s| !s.is_empty()) {
            let role = c
                .query_one(
                    "SELECT id FROM roles WHERE tenant_id=1 AND code=$1 AND is_system",
                    &[&code],
                )
                .await?
                .get(0);
            let client = db.get_mut().await?;
            let mut tx = boundary
                .begin(client, admin.mutation_context("authz.principal_role.set"))
                .await?;
            grants
                .assign_role_with_in(
                    &mut tx,
                    &admin,
                    user,
                    role,
                    true,
                    &Assignment {
                        company_id: (code == "warehouse").then_some(1),
                        ..Default::default()
                    },
                )
                .await?;
            tx.commit().await?;
        }
    }
    let staff = login(db, &app, "staff@example.test").await?;
    let engineer = login(db, &app, "manager@example.test").await?;
    let warehouse = login(db, &app, "viewer@example.test").await?;
    let finance = login(db, &app, "admin@example.test").await?;
    let operator = login(db, &app, "contractor@example.test").await?;
    assert!(staff.current_company().is_none());
    denied(
        "Staff reading stock",
        stock.list_units(db, &staff, 1, None).await,
    );
    denied(
        "Staff reading formulas",
        definitions.list_resource_types(db, &staff, 1, None).await,
    );
    denied(
        "Finance creating a unit",
        stock
            .create_unit(
                db,
                &finance,
                1,
                &NewUnit {
                    code: "G".into(),
                    name: "Gram".into(),
                },
            )
            .await,
    );

    println!("Engineering publishes a product with two materials");
    let unit = stock
        .create_unit(
            db,
            &engineer,
            1,
            &NewUnit {
                code: " kg ".into(),
                name: "Kilogram".into(),
            },
        )
        .await?;
    let mut items = Vec::new();
    for sku in [" raw-01 ", "FG-02"] {
        let material = stock
            .create_material(
                db,
                &engineer,
                1,
                &NewItem {
                    sku: sku.into(),
                    title: sku.trim().into(),
                    status: Some("active".into()),
                    currency_code: Some("MYR".into()),
                    ..Default::default()
                },
                unit.id,
                &MaterialTyping::default(),
            )
            .await?;
        items.push(material.item_id);
    }
    let (raw, finished) = (items[0], items[1]);
    let kind = definitions
        .create_resource_type(
            db,
            &engineer,
            1,
            &NewResourceType {
                code: "LINE".into(),
                name: "Line".into(),
                property_definitions: vec![],
            },
        )
        .await?;
    let resource = definitions
        .create_resource(
            db,
            &engineer,
            1,
            &NewResource {
                code: "R1".into(),
                name: "Line one".into(),
                resource_type_id: kind.id,
                properties: Default::default(),
            },
        )
        .await?;
    let product = core_products::goods(&**c, 1, "P-1", "Finished item").await?;
    definitions
        .create_definition(
            db,
            &engineer,
            1,
            &NewDefinition {
                product_id: product,
                item_id: finished,
            },
        )
        .await?;
    let formula = json!({"lines":[{"item_id":raw,"unit_id":unit.id,"role":"input","quantity":"2"},{"item_id":finished,"unit_id":unit.id,"role":"output","quantity":"2"}]});
    definitions
        .publish_formula(db, &engineer, 1, product, &formula)
        .await?;
    definitions.publish_routing(db,&engineer,1,product,&json!({"operations":[{"code":"MAKE","sequence":1,"inputs":[raw],"outputs":[finished],"allowed_resource_ids":[resource.id]}]})).await?;
    for reader in [&operator, &warehouse, &finance] {
        denied(
            "rewriting the production formula",
            definitions
                .publish_formula(db, reader, 1, product, &formula)
                .await,
        );
    }

    let mut ids = Vec::new();
    for name in ["STORE", "FLOOR"] {
        ids.push(
            stock
                .create_location(
                    db,
                    &admin,
                    1,
                    &NewLocation {
                        code: name.into(),
                        name: name.into(),
                        cost_center: None,
                    },
                )
                .await?
                .id,
        );
    }
    let (store, work) = (ids[0], ids[1]);
    let mut receipt = PostingRequest {
        request_id: "incoming".into(),
        evidence: "Delivery 134".into(),
        lines: vec![StockLine {
            identity: Some(NewIdentity {
                kind: IdentityKind::Lot,
                code: "Lot 01".into(),
                dimensions: Default::default(),
            }),
            ..line(raw, store, 10)
        }],
        ..Default::default()
    };
    for reader in [&staff, &engineer, &operator, &finance] {
        denied(
            "adding stock without a warehouse job",
            stock.record_receipt(db, reader, 1, &receipt).await,
        );
    }
    denied(
        "Warehouse posting at a second desk",
        stock.record_receipt(db, &warehouse, 2, &receipt).await,
    );
    denied(
        "Warehouse reading a second company's stock",
        stock.list_units(db, &warehouse, 2, None).await,
    );
    let received = stock.record_receipt(db, &warehouse, 1, &receipt).await?;
    let entry = received.entries.iter().find(|e| e.role == "stock").unwrap();
    let lot = entry.identity_id.ok_or("missing lot")?;
    let basis = CostBasisRequest {
        request_id: "basis".into(),
        transaction_entry_id: entry.id,
        unit_cost: Some(Decimal::from(12)),
        extended_cost: None,
        evidence: "Invoice 134".into(),
        reason: None,
    };
    stock.record_cost_basis(db, &finance, 1, &basis).await?;
    receipt.request_id = "priced".into();
    receipt.lines[0].unit_cost = Some(Decimal::from(1));
    denied(
        "Warehouse setting receipt cost",
        stock.record_receipt(db, &warehouse, 1, &receipt).await,
    );
    let transfer = PostingRequest {
        request_id: "move".into(),
        evidence: "Move to floor".into(),
        lines: vec![StockLine {
            item_id: raw,
            identity_id: Some(lot),
            from_location_id: Some(store),
            to_location_id: Some(work),
            quantity: Decimal::from(4),
            ..Default::default()
        }],
        ..Default::default()
    };
    let moved = stock.record_transfer(db, &warehouse, 1, &transfer).await?;
    let replay = stock.record_transfer(db, &warehouse, 1, &transfer).await?;
    assert_eq!(replay.id, moved.id);
    assert!(moved
        .entries
        .iter()
        .chain(&replay.entries)
        .all(|e| e.extended_cost.is_none() && e.unit_cost.is_none()));
    assert!(stock
        .get_transaction(db, &finance, 1, moved.id)
        .await?
        .entries
        .iter()
        .any(|e| e.extended_cost.as_deref() == Some("48.000000000000")));
    let valued = stock
        .get_material_valuation(db, &finance, 1, raw, None)
        .await?;
    assert_eq!(
        valued.summary.unit_cost.parse::<Decimal>()?,
        Decimal::from(12)
    );
    assert_eq!(
        valued.summary.total_value.parse::<Decimal>()?,
        Decimal::from(120)
    );
    println!("Warehouse moved four units once and Finance sees their value");

    let order = NewOrder {
        code: "RUN-1".into(),
        kind: OrderKind::Order,
        product_id: Some(product),
        formula_version: Some(1),
        routing_version: Some(1),
        ..Default::default()
    };
    denied(
        "Production creating its own order",
        floor.create_order(db, &operator, 1, &order).await,
    );
    let order = floor.create_order(db, &admin, 1, &order).await?;
    denied(
        "Staff reading an order",
        floor.get_order(db, &staff, 1, order.id).await,
    );
    denied(
        "Finance reading an order",
        floor.get_order(db, &finance, 1, order.id).await,
    );
    denied(
        "Production releasing its own work",
        floor
            .release_order(db, &operator, 1, order.id, Some(1))
            .await,
    );
    floor
        .release_order(db, &admin, 1, order.id, Some(1))
        .await?;
    floor.start_order(db, &admin, 1, order.id, Some(2)).await?;
    let completion = Completion {
        request_id: "run".into(),
        operation_code: "MAKE".into(),
        resource_id: Some(resource.id),
        operator_type: "user".into(),
        operator_id: operator.user(),
        started_at: SystemTime::now(),
        completed_at: SystemTime::now(),
        evidence: "Run 1".into(),
        inputs: vec![StockLine {
            identity_id: Some(lot),
            ..line(raw, work, 2)
        }],
        outputs: vec![StockLine {
            identity: Some(NewIdentity {
                kind: IdentityKind::Lot,
                code: "Output 01".into(),
                dimensions: Default::default(),
            }),
            ..line(finished, work, 2)
        }],
        variance: None,
        hold_override: None,
    };
    let mut priced = completion.clone();
    priced.outputs[0].extended_cost = Some(Decimal::from(100));
    denied(
        "Production setting the cost of its output",
        floor
            .complete_operation(db, &operator, 1, order.id, Source::Live, &priced)
            .await,
    );
    for reader in [&staff, &engineer, &warehouse, &finance] {
        denied(
            "posting production without the job",
            floor
                .complete_operation(db, reader, 1, order.id, Source::Live, &completion)
                .await,
        );
    }
    let run = floor
        .complete_operation(db, &operator, 1, order.id, Source::Live, &completion)
        .await?;
    assert_eq!(
        stock
            .get_stock_position(db, &operator, 1, finished, work)
            .await?
            .quantity
            .parse::<Decimal>()?,
        Decimal::from(2)
    );
    denied(
        "Production ending the order",
        floor.end_order(db, &operator, 1, order.id, None).await,
    );
    let reason = floor
        .create_wastage_reason(db, &admin, 1, &json!({"code":"LOSS","label":"Loss"}))
        .await?;
    let role = floor
        .create_labour_role(db, &admin, 1, &json!({"code":"WORK","label":"Work"}))
        .await?;
    let kind = floor
        .create_measurement_type(
            db,
            &admin,
            1,
            &json!({"code":"SIZE","label":"Size","value_type":"decimal","unit":"mm"}),
        )
        .await?;
    floor.record_wastage(db,&operator,1,run.id,&json!({"request_id":"waste","reason_id":reason["id"],"item_id":raw,"location_id":work,"identity_id":lot,"quantity":"0.1","observation":"measured"})).await?;
    floor
        .record_measurement(
            db,
            &operator,
            1,
            run.id,
            &json!({"request_id":"measure","measurement_type_id":kind["id"],"value":3}),
        )
        .await?;
    let mut labour = json!({"request_id":"labour","role_id":role["id"],"worker_user_id":operator.user(),"started_at":"2026-01-01T01:00:00Z","stopped_at":"2026-01-01T02:00:00Z"});
    floor
        .record_labour(db, &operator, 1, order.id, &labour)
        .await?;
    labour["worker_user_id"] = json!(engineer.user());
    labour["request_id"] = json!("other");
    assert!(
        matches!(
            floor
                .record_labour(db, &operator, 1, order.id, &labour)
                .await,
            Err(bilibi_factory_production_execution::Error::Capture(
                "Capture not authorized"
            ))
        ),
        "Production must not record another person's hours"
    );
    println!("Production completed the operation and recorded labour, wastage and a measurement");
    for actor in [&warehouse, &operator, &engineer] {
        let tx = stock.get_transaction(db, actor, 1, received.id).await?;
        assert!(tx
            .entries
            .iter()
            .all(|e| e.unit_cost.is_none() && e.extended_cost.is_none()));
        denied(
            "reading inventory value",
            stock.get_material_valuation(db, actor, 1, raw, None).await,
        );
        denied(
            "previewing a period closing",
            stock.preview_period_closing(db, actor, 1, 2026, 1).await,
        );
        denied(
            "revising the cost basis",
            stock.record_cost_basis(db, actor, 1, &basis).await,
        );
        denied(
            "adjusting the stock count",
            stock
                .record_correction(
                    db,
                    actor,
                    1,
                    &PostingRequest {
                        corrects_transaction_id: Some(received.id),
                        reason: Some("Count".into()),
                        ..receipt.clone()
                    },
                )
                .await,
        );
        denied(
            "closing a period",
            stock
                .close_period(
                    db,
                    actor,
                    1,
                    &ClosePeriodRequest {
                        request_id: "month".into(),
                        period_year: 2026,
                        period_month: 1,
                        ..Default::default()
                    },
                )
                .await,
        );
    }
    denied(
        "Finance retrying a sales return without stock posting",
        stock
            .retry_sales_return(db, &finance, 1, 1, &ResolveSalesReturn::default())
            .await,
    );
    denied(
        "Finance retrying a warehouse transfer without stock posting",
        stock
            .retry_warehouse_transfer(db, &finance, 1, 1, &ResolveWarehouseTransfer::default())
            .await,
    );
    denied(
        "Warehouse retrying a warehouse transfer without configuration manage",
        stock
            .retry_warehouse_transfer(db, &warehouse, 1, 1, &ResolveWarehouseTransfer::default())
            .await,
    );
    denied(
        "Finance retrying a delivery deduction without stock posting",
        stock
            .retry_delivery_deduction(db, &finance, 1, 1, None)
            .await,
    );
    denied(
        "Warehouse retrying a delivery deduction without configuration manage",
        stock
            .retry_delivery_deduction(db, &warehouse, 1, 1, None)
            .await,
    );
    let preview = stock
        .preview_period_closing(db, &finance, 1, 2026, 1)
        .await?;
    let closing = stock
        .close_period(
            db,
            &finance,
            1,
            &ClosePeriodRequest {
                request_id: "month".into(),
                period_year: 2026,
                period_month: 1,
                preview_digest: preview.preview_digest,
                note: None,
            },
        )
        .await?;
    assert_eq!(closing.summary.period, "2026-01");
    println!("Finance previewed and closed {}", closing.summary.period);
    grants
        .set_direct(
            db,
            &admin,
            finance.user(),
            "factory.inventory.valuation.view",
            Some(Direct::Deny),
        )
        .await?;
    denied(
        "settling a cost basis without valuation view",
        stock.record_cost_basis(db, &finance, 1, &basis).await,
    );
    denied(
        "closing a period without valuation view",
        stock
            .close_period(
                db,
                &finance,
                1,
                &ClosePeriodRequest {
                    request_id: "month".into(),
                    period_year: 2026,
                    period_month: 1,
                    ..Default::default()
                },
            )
            .await,
    );
    grants
        .set_direct(
            db,
            &admin,
            finance.user(),
            "factory.inventory.valuation.view",
            None,
        )
        .await?;
    grants
        .set_direct(
            db,
            &admin,
            finance.user(),
            "factory.inventory.valuation.manage",
            Some(Direct::Deny),
        )
        .await?;
    stock
        .get_material_valuation(db, &finance, 1, raw, None)
        .await?;
    denied(
        "settling a cost basis with only the view of costs",
        stock.record_cost_basis(db, &finance, 1, &basis).await,
    );
    denied(
        "closing a period with only the view of costs",
        stock
            .close_period(
                db,
                &finance,
                1,
                &ClosePeriodRequest {
                    request_id: "month".into(),
                    period_year: 2026,
                    period_month: 1,
                    ..Default::default()
                },
            )
            .await,
    );
    denied(
        "typing a cost on a stock count without the permission to enter costs",
        stock
            .record_correction(
                db,
                &finance,
                1,
                &PostingRequest {
                    request_id: "priced-count".into(),
                    corrects_transaction_id: Some(received.id),
                    reason: Some("Count".into()),
                    ..receipt.clone()
                },
            )
            .await,
    );
    grants
        .set_direct(
            db,
            &admin,
            finance.user(),
            "factory.inventory.valuation.manage",
            None,
        )
        .await?;
    grants
        .set_direct(
            db,
            &admin,
            warehouse.user(),
            "factory.inventory.stock.post",
            Some(Direct::Deny),
        )
        .await?;
    denied(
        "replaying after a stock grant is revoked",
        stock.record_transfer(db, &warehouse, 1, &transfer).await,
    );
    grants
        .set_direct(
            db,
            &admin,
            warehouse.user(),
            "factory.inventory.stock.post",
            None,
        )
        .await?;
    grants
        .set_direct(
            db,
            &admin,
            operator.user(),
            "factory.inventory.production.post",
            Some(Direct::Deny),
        )
        .await?;
    denied(
        "replaying after a production posting grant is revoked",
        floor
            .complete_operation(db, &operator, 1, order.id, Source::Live, &completion)
            .await,
    );
    grants
        .set_direct(
            db,
            &admin,
            operator.user(),
            "factory.inventory.production.post",
            None,
        )
        .await?;
    // A Tenant Admin maintains accounts holding an ordinary Factory job, and
    // an account holding Finance stays with the Owner.
    let tenant_admin: i64 = c
        .query_one(
            "SELECT id FROM roles WHERE tenant_id=1 AND code='tenant_admin' AND is_system",
            &[],
        )
        .await?
        .get(0);
    grants
        .assign_role(db, &admin, staff.user(), tenant_admin, true)
        .await?;
    let tenant_admin = login(db, &app, "staff@example.test").await?;
    for (user, job) in [
        (engineer.user(), "Engineering"),
        (warehouse.user(), "Warehouse"),
        (operator.user(), "Production"),
    ] {
        let account = app.user.account(db, &tenant_admin, user).await?;
        let renamed = app
            .user
            .update_account(
                db,
                &tenant_admin,
                user,
                account.version,
                AccountField::Name,
                &format!("{job} person"),
            )
            .await?;
        assert_eq!(renamed.name, format!("{job} person"));
        println!("Tenant Admin renamed the {job} account");
    }
    let account = app.user.account(db, &tenant_admin, finance.user()).await?;
    assert!(
        matches!(
            app.user
                .update_account(
                    db,
                    &tenant_admin,
                    finance.user(),
                    account.version,
                    AccountField::Name,
                    "Wrong name",
                )
                .await,
            Err(AccountError::Outranked)
        ),
        "Tenant Admin renamed a Finance account"
    );
    println!("Tenant Admin could not rename the Finance account");
    println!(
        "Verified Staff, Engineering, Warehouse, Finance and Production. Order {}, lot {}, movement {}",
        order.id, lot, moved.id
    );
    Ok(())
}
