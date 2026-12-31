//! Imported order acceptance on a freshly migrated disposable database: an
//! order brought in from another system stays closed to local work until a
//! supervisor accepts the approved remainder, then runs through the ordinary
//! Release, Start, Record and End flow. Checks each outcome and exits nonzero
//! on an unexpected one.
use bilibi_audit::RequestInfo;
use bilibi_authz::{
    grants::Grants, CapabilityDefinition, RoleDefinition, SystemAuthentication,
    SystemPrincipalDefinition, SystemScope, VocabularyContribution, VOCABULARY,
};
use bilibi_database::{Db, Error as DbError, MutationBoundary};
use bilibi_factory_inventory::{
    Inventory, MaterialTyping, NewItem, NewLocation, NewUnit, PostingRequest, StockLine,
};
use bilibi_factory_production_execution::{
    AcceptanceWithdrawal, Completion, Error as Refusal, NewAcceptance, NewOrder, OrderAcceptance,
    OrderStatus, ProductionExecution, Source, WorkPlan,
};
use bilibi_tenancy::Scope;
use bilibi_ui::page::{LiveInput, LiveRequest, LiveState, PageRequest, PageService};
use bilibi_walkthrough_fixture::registry::{Contribution, Provenance};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    fmt::Debug,
    sync::Arc,
    time::{Duration, SystemTime},
};

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();
bilibi_walkthrough_fixture::inventory::submit! { Contribution::new(VOCABULARY, "factory.acceptance.roles", Provenance { module: "base/authz", source: file!(), line: line!() }, &VocabularyContribution {
    domains: &[], verbs: &[], capabilities: &[] as &[CapabilityDefinition],
    // Holds every grant acceptance checks, so only its being a system account refuses it.
    system_principals: &[SystemPrincipalDefinition { name: "factory-import-fixture", capabilities: &[
        "factory.production-execution.import",
        "factory.production-execution.imported-order.accept",
        "factory.production-execution.configuration.manage",
    ] }],
    roles: &[
        RoleDefinition { code: "manager", name: "manager", description: "Walkthrough fixture role", grant_all: false, capabilities: &[
            "factory.inventory.configuration.view", "factory.inventory.configuration.manage", "factory.inventory.valuation.manage",
            "factory.inventory.catalog.manage", "factory.inventory.stock.post",
            "factory.inventory.production.post", "factory.inventory.valuation.view",
            "commerce.inventory.item.create", "commerce.inventory.item.view", "commerce.inventory.item.list",
            "factory.product-definition.configuration.view",
            "factory.production-execution.floor.view", "factory.production-execution.configuration.view",
            "factory.production-execution.configuration.manage",
            "factory.production-execution.operation.complete",
            "factory.production-execution.imported-order.accept",
        ] },
        // Manages orders and holds no acceptance right.
        RoleDefinition { code: "viewer", name: "viewer", description: "Walkthrough fixture role", grant_all: false, capabilities: &[
            "factory.inventory.configuration.view", "commerce.inventory.item.view",
            "factory.production-execution.floor.view", "factory.production-execution.configuration.manage",
        ] },
    ],
}) }

const PAGES: &str = "factory/production_execution.pages";
type Error = Box<dyn std::error::Error>;

fn verify(label: &str, correct: bool) -> Result<(), Error> {
    if !correct {
        return Err(format!("{label}: unexpected runtime result").into());
    }
    println!("{label}: verified");
    Ok(())
}
fn refused<T: Debug, E: std::fmt::Display>(
    label: &str,
    value: Result<T, E>,
    expected: &str,
) -> Result<(), Error> {
    match value {
        Err(error) if error.to_string().contains(expected) => {
            println!("{label}: refused ({error})");
            Ok(())
        }
        Err(error) => Err(format!("{label}: expected {expected}, got {error}").into()),
        Ok(value) => Err(format!("{label}: expected {expected}, got {value:?}").into()),
    }
}
async fn login(db: &mut Db, app: &bilibi_web::App, email: &str) -> Result<(Scope, String), Error> {
    let login = app
        .user
        .login(db, email, bilibi_walkthrough_fixture::PASSWORD)
        .await?;
    Ok((app.security.guard(db, &login.token).await?, login.token))
}
fn minutes_ago(minutes: u64) -> SystemTime {
    SystemTime::now() - Duration::from_secs(minutes * 60)
}

/// What an extension does: open its transaction, accept, commit or roll back.
#[derive(Clone)]
struct Caller {
    pe: Arc<ProductionExecution>,
    mutations: Arc<MutationBoundary>,
}
impl Caller {
    async fn accept(
        &self,
        db: &mut Db,
        scope: &Scope,
        order: i64,
        new: &NewAcceptance,
        commit: bool,
    ) -> Result<(OrderAcceptance, bool), Refusal> {
        let client = db.get_mut().await.map_err(DbError::from)?;
        let mut tx = self
            .mutations
            .begin(client, scope.mutation_context("fixture.accept_order"))
            .await?;
        let result = self
            .pe
            .accept_imported_order_in(&mut tx, scope, 1, order, new)
            .await;
        if commit && matches!(result, Ok((_, true))) {
            tx.commit().await?;
        } else {
            tx.rollback().await?;
        }
        result
    }
    async fn withdraw(
        &self,
        db: &mut Db,
        scope: &Scope,
        order: i64,
        withdrawal: &AcceptanceWithdrawal,
    ) -> Result<(OrderAcceptance, bool), Refusal> {
        let client = db.get_mut().await.map_err(DbError::from)?;
        let mut tx = self
            .mutations
            .begin(
                client,
                scope.mutation_context("fixture.withdraw_acceptance"),
            )
            .await?;
        let result = self
            .pe
            .withdraw_order_acceptance_in(&mut tx, scope, 1, order, withdrawal)
            .await;
        if matches!(result, Ok((_, true))) {
            tx.commit().await?;
        } else {
            tx.rollback().await?;
        }
        result
    }
}

/// One signed-in browser on the order page.
struct Browser<'a> {
    app: &'a bilibi_web::App,
    scope: &'a Scope,
    token: &'a str,
}
impl Browser<'_> {
    async fn open(
        &self,
        db: &mut Db,
        order: i64,
    ) -> Result<(Box<dyn LiveState<Scope, DbError>>, String), Error> {
        let pages = self
            .app
            .services
            .get::<PageService<Scope, DbError>>(PAGES)?;
        let mut state = pages
            .0
            .mount(PageRequest {
                db,
                operation: "order",
                scope: Some(self.scope),
                path: &HashMap::from([("id".into(), order.to_string())]),
                query: &HashMap::new(),
                body: &[],
                framed: false,
            })
            .await?
            .ok_or("page not live")?;
        let html = state
            .update(LiveRequest {
                db,
                scope: self.scope,
                credential: self.token,
                input: LiveInput::Refresh,
            })
            .await?
            .html;
        Ok((state, html))
    }
    async fn fire(
        &self,
        db: &mut Db,
        state: &mut Box<dyn LiveState<Scope, DbError>>,
        payload: Value,
    ) -> Result<String, Error> {
        let name = payload["type"].as_str().unwrap_or("").to_owned();
        let contracts = self
            .app
            .services
            .get::<bilibi_agent_api::page::PageContracts>(bilibi_agent_api::page::SERVICE)?;
        let event = bilibi_database::page_write::Event {
            service: PAGES,
            permit: contracts.permit(PAGES, &name),
            name,
        };
        Ok(bilibi_database::page_write::during(
            event,
            state.update(LiveRequest {
                db,
                scope: self.scope,
                credential: self.token,
                input: LiveInput::Event(&payload),
            }),
        )
        .await?
        .html)
    }
}

#[tokio::main]
async fn main() -> Result<(), Error> {
    if std::env::var("BILIBI_FACTORY_FIXTURE").as_deref() != Ok("disposable") {
        return Err("set BILIBI_FACTORY_FIXTURE=disposable".into());
    }
    let origin = std::env::var("APP_ORIGIN").unwrap_or_else(|_| "http://localhost:35599".into());
    let pool = bilibi_database_pool::pool(&std::env::var("DATABASE_URL")?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    bilibi_walkthrough_fixture::install(db).await?;
    bilibi_walkthrough_fixture::set_instance_role(db, "development").await?;
    db.get()
        .await?
        .batch_execute(
            "INSERT INTO persons(id,tenant_id,name,code,kind,email) VALUES
               (4,1,'Lee Viewer','factory_viewer','human','lee@example.test'),
               (5,1,'Alex Admin','factory_admin','human','admin@example.test') ON CONFLICT DO NOTHING;
             UPDATE users SET person_id=4 WHERE tenant_id=1 AND id=2 AND person_id IS NULL;
             UPDATE users SET person_id=5 WHERE tenant_id=1 AND id=4 AND person_id IS NULL;
             INSERT INTO user_desks(tenant_id,user_id,company_id)
               SELECT 1,id,1 FROM users WHERE tenant_id=1 AND id IN (2,4) ON CONFLICT DO NOTHING;",
        )
        .await?;
    let app = bilibi_web::App::new(&pool, &origin)?;
    app.step_up.set_enforced(false);
    bilibi_database::seeds::run(
        db,
        &bilibi_web::modules()?,
        app.services.catalog()?,
        &app.services,
    )
    .await?;
    app.services
        .get::<Grants>("base/authz.grants")?
        .reconcile(db)
        .await?;
    let (manager, manager_token) = login(db, &app, "manager@example.test").await?;
    let (planner, _) = login(db, &app, "viewer@example.test").await?;
    let (admin, admin_token) = login(db, &app, "admin@example.test").await?;
    let (other, _) = login(db, &app, "manager@other.example.test").await?;
    let inventory = app
        .services
        .get::<Inventory>(bilibi_factory_inventory::SERVICE)?;
    let pe = app
        .services
        .get::<ProductionExecution>(bilibi_factory_production_execution::SERVICE)?;
    let mutations = app
        .services
        .get::<MutationBoundary>("base/database.mutations")?;
    let caller = Caller {
        pe: pe.clone(),
        mutations: mutations.clone(),
    };
    let browser = Browser {
        app: &app,
        scope: &manager,
        token: &manager_token,
    };
    let client = bilibi_walkthrough_fixture::checking().await?;
    let principal = {
        let system = SystemScope::rehydrate(&**client, 1, Some("factory-import-fixture")).await?;
        app.services
            .get::<bilibi_tenancy::Authentication>("base/tenancy.authentication")?
            .for_system(&**client, &system)
            .await?
    };
    let importer = pe.importer(&principal, 1)?;
    let stock_of = |item: i64| {
        let client = &client;
        async move {
            client
                .query_one(
                    "SELECT trim_scale(COALESCE(sum(e.native_quantity),0))::text
                       FROM factory_inventory_transaction_entries e
                       JOIN factory_inventory_materials m ON m.id=e.material_id
                      WHERE m.item_id=$1 AND e.role='stock'",
                    &[&item],
                )
                .await
                .map(|row| row.get::<_, String>(0))
        }
    };
    let count = |table: &'static str| {
        let client = &client;
        async move {
            client
                .query_one(&format!("SELECT count(*) FROM {table}"), &[])
                .await
                .map(|row| row.get::<_, i64>(0))
        }
    };

    println!("== stock and an order part-made elsewhere");
    let kg = inventory
        .create_unit(
            db,
            &manager,
            1,
            &NewUnit {
                code: "kg".into(),
                name: "Kilogram".into(),
            },
        )
        .await?;
    let place = inventory
        .create_location(
            db,
            &manager,
            1,
            &NewLocation {
                code: "FLOOR".into(),
                name: "Floor".into(),
                cost_center: None,
            },
        )
        .await?
        .id;
    let mut items = Vec::new();
    for sku in ["ACC-IN", "ACC-OUT"] {
        items.push(
            inventory
                .create_material(
                    db,
                    &manager,
                    1,
                    &NewItem {
                        sku: sku.into(),
                        title: sku.into(),
                        status: Some("active".into()),
                        currency_code: Some("MYR".into()),
                        ..Default::default()
                    },
                    kg.id,
                    &MaterialTyping::default(),
                )
                .await?
                .item_id,
        );
    }
    let (input, output) = (items[0], items[1]);
    let line = |item: i64, quantity: i64| StockLine {
        item_id: item,
        location_id: Some(place),
        quantity: quantity.into(),
        ..Default::default()
    };
    inventory
        .record_receipt(
            db,
            &manager,
            1,
            &PostingRequest {
                request_id: "seed".into(),
                evidence: "Opening stock".into(),
                effective_at: Some(minutes_ago(300)),
                lines: vec![line(input, 500)],
                ..Default::default()
            },
        )
        .await?;
    let run = |id: &str, quantity: i64, started: u64, completed: u64| Completion {
        request_id: id.into(),
        operation_code: "MAKE".into(),
        resource_id: None,
        operator_type: "user".into(),
        operator_id: 1,
        started_at: minutes_ago(started),
        completed_at: minutes_ago(completed),
        evidence: "Run sheet".into(),
        inputs: vec![line(input, quantity)],
        outputs: vec![line(output, quantity)],
        variance: None,
        hold_override: None,
    };
    let imported = |code: &str| NewOrder {
        code: code.into(),
        description: Some("Open job from the previous system".into()),
        work_plan: WorkPlan {
            target_quantity: Some("100".into()),
            target_unit_id: Some(kg.id),
            ..WorkPlan::default()
        },
        ..NewOrder::default()
    };
    let order = importer.create_order(db, &imported("OPEN-1")).await?.id;
    let done_elsewhere = run("old-1", 40, 240, 200);
    let history = importer
        .complete_operation(db, order, &done_elsewhere)
        .await?;
    verify(
        "40 of 100 came in as imported history",
        (stock_of(input).await?, stock_of(output).await?) == ("460".into(), "40".into()),
    )?;

    println!("== without acceptance nothing changes");
    let engine = app
        .services
        .get::<bilibi_workflow::Engine>(bilibi_workflow::SERVICE)?;
    let transition_directly =
        async |db: &mut Db, who: &Scope, order: i64, to: &str| -> Result<(), Error> {
            let client = db.get_mut().await?;
            let mut tx = mutations
                .begin(client, who.mutation_context("fixture.direct_transition"))
                .await?;
            engine
                .transition_in(
                    &mut tx,
                    who,
                    "factory.production_order",
                    order,
                    to,
                    bilibi_workflow::Request::default(),
                )
                .await?;
            tx.rollback().await?;
            Ok(())
        };
    let waiting = pe.get_order(db, &manager, 1, order).await?;
    let (mut old_screen, html) = browser.open(db, order).await?;
    verify(
        "an imported order shows Imported and offers no Release",
        waiting.awaits_acceptance()
            && waiting.acceptance_revision == 0
            && pe
                .get_order_acceptance(db, &manager, 1, order)
                .await?
                .is_none()
            && html.contains("Imported")
            && !html.contains("order-action-release")
            && !html.contains("order-fact-remaining"),
    )?;
    refused(
        "release without acceptance",
        pe.release_order(db, &manager, 1, order, None).await,
        "Order was imported and cannot be released here.",
    )?;
    verify(
        "the workflow engine refuses the same release",
        transition_directly(db, &manager, order, "released")
            .await
            .is_err(),
    )?;
    refused(
        "a system account releasing an unaccepted imported order",
        pe.release_order(db, &principal, 1, order, None).await,
        "Access denied",
    )?;
    refused(
        "the workflow engine refusing a system account releasing an unaccepted imported order",
        transition_directly(db, &principal, order, "released").await,
        "Access denied",
    )?;
    refused(
        "live work without acceptance",
        pe.complete_operation(
            db,
            &manager,
            1,
            order,
            Source::Live,
            &run("early", 1, 10, 5),
        )
        .await,
        "Order is not started",
    )?;

    println!("== who may accept, and what");
    let live_from = minutes_ago(120);
    let approved = NewAcceptance {
        acceptance_id: "handover:OPEN-1".into(),
        expected_revision: 0,
        remaining_quantity: "60".into(),
        unit_id: kg.id,
        live_from,
        reason: "60 kg still to make, counted on the floor".into(),
        evidence: "Shift list 7, line 1".into(),
    };
    refused(
        "a planner who may only manage orders",
        caller.accept(db, &planner, order, &approved, true).await,
        "Access denied",
    )?;
    refused(
        "a system account that holds every grant",
        caller.accept(db, &principal, order, &approved, true).await,
        "Accepting an order needs a signed-in person",
    )?;
    refused(
        "another tenant's manager",
        caller.accept(db, &other, order, &approved, true).await,
        "Not found",
    )?;
    let csrf = admin.csrf.clone();
    app.user
        .impersonate(db, &admin_token, &csrf, 1, &RequestInfo::default())
        .await
        .map_err(|refusal| format!("impersonation: {refusal:?}"))?;
    let impersonated = app.security.guard(db, &admin_token).await?;
    refused(
        "an administrator signed in as the manager",
        caller
            .accept(db, &impersonated, order, &approved, true)
            .await,
        "Accepting an order needs a signed-in person",
    )?;
    let local = pe
        .create_order(db, &manager, 1, &imported("LOCAL-1"))
        .await?
        .id;
    refused(
        "an order created here",
        caller.accept(db, &manager, local, &approved, true).await,
        "Order was created here and needs no acceptance.",
    )?;
    for (label, change, expected) in [
        (
            "a zero remainder",
            NewAcceptance {
                remaining_quantity: "0".into(),
                ..approved.clone()
            },
            "Remaining quantity must be a positive decimal",
        ),
        (
            "a blank reason",
            NewAcceptance {
                reason: " ".into(),
                ..approved.clone()
            },
            "Reason can't be blank",
        ),
        (
            "a revision the order is not at",
            NewAcceptance {
                expected_revision: 1,
                ..approved.clone()
            },
            &DbError::Conflict.to_string(),
        ),
    ] {
        refused(
            label,
            caller.accept(db, &manager, order, &change, true).await,
            expected,
        )?;
    }

    println!("== acceptance saves with the caller's transaction and moves no stock");
    let before = (
        stock_of(input).await?,
        stock_of(output).await?,
        count("factory_inventory_transactions").await?,
        count("base_events").await?,
    );
    let (pending, created) = caller.accept(db, &manager, order, &approved, false).await?;
    verify(
        "a rolled-back caller leaves no acceptance",
        created
            && pending.revision == 1
            && count("factory_production_order_acceptances").await? == 0
            && pe.get_order(db, &manager, 1, order).await? == waiting,
    )?;
    let (accepted, created) = caller.accept(db, &manager, order, &approved, true).await?;
    let now = pe.get_order(db, &manager, 1, order).await?;
    verify(
        "the order is accepted, still Created, still imported",
        created
            && accepted.remaining_quantity == "60"
            && accepted.unit_code == "kg"
            && (accepted.actor.kind.as_str(), accepted.actor.id) == ("user", manager.user())
            && now.accepted
            && now.acceptance_revision == 1
            && now.origin == Source::Import
            && now.status == OrderStatus::Created
            && now.version == waiting.version + 1
            && pe.get_order_acceptance(db, &manager, 1, order).await? == Some(accepted.clone()),
    )?;
    verify(
        "acceptance posts no stock and publishes no event",
        before
            == (
                stock_of(input).await?,
                stock_of(output).await?,
                count("factory_inventory_transactions").await?,
                count("base_events").await?,
            ),
    )?;
    let audited: i64 = client
        .query_one(
            "SELECT count(*) FROM base_audit_mutations
              WHERE auditable_type='factory_production_order_acceptances'
                 OR (auditable_type='factory_production_orders' AND new_values->>'accepted'='true')",
            &[],
        )
        .await?
        .get(0);
    verify("the decision and the order are audited", audited == 2)?;
    let (again, created) = caller
        .accept(
            db,
            &manager,
            order,
            &NewAcceptance {
                remaining_quantity: "60.000".into(),
                ..approved.clone()
            },
            true,
        )
        .await?;
    verify(
        "an identical retry returns it",
        !created && again == accepted,
    )?;
    for (label, target, change) in [
        (
            "a retry with another quantity",
            order,
            NewAcceptance {
                remaining_quantity: "61".into(),
                ..approved.clone()
            },
        ),
        ("the same ID for another order", local, approved.clone()),
    ] {
        refused(
            label,
            caller.accept(db, &manager, target, &change, true).await,
            "already sent with different details",
        )?;
    }
    refused(
        "a second acceptance of an accepted order",
        caller
            .accept(
                db,
                &manager,
                order,
                &NewAcceptance {
                    acceptance_id: "handover:OPEN-1:b".into(),
                    expected_revision: 1,
                    ..approved.clone()
                },
                true,
            )
            .await,
        "Order was already accepted for work here.",
    )?;

    println!("== the source system can post no more");
    refused(
        "a system account releasing an accepted imported order",
        pe.release_order(db, &principal, 1, order, None).await,
        "Access denied",
    )?;
    refused(
        "the workflow engine refusing a system account releasing an accepted imported order",
        transition_directly(db, &principal, order, "released").await,
        "Access denied",
    )?;
    let local_released = pe.release_order(db, &principal, 1, local, None).await?;
    let local_started = pe.start_order(db, &principal, 1, local, None).await?;
    verify(
        "a system account can still release and start an order created here",
        local_released.status == OrderStatus::Released
            && local_started.status == OrderStatus::Started,
    )?;
    refused(
        "a new imported run on an accepted order",
        importer
            .complete_operation(db, order, &run("old-2", 5, 190, 180))
            .await,
        "takes no new imported runs",
    )?;
    verify(
        "an identical retry of the earlier import still reads its receipt",
        importer
            .complete_operation(db, order, &done_elsewhere)
            .await?
            .id
            == history.id,
    )?;

    println!("== withdrawal before release");
    let (mut stale_screen, html) = browser.open(db, order).await?;
    verify(
        "the accepted order shows its remainder and offers Release",
        html.contains("order-action-release")
            && html.contains("order-fact-remaining")
            && html.contains("60 kg")
            && html.contains("Ada Manager")
            && html.contains("Target quantity"),
    )?;
    let withdrawal = AcceptanceWithdrawal {
        acceptance_id: approved.acceptance_id.clone(),
        expected_revision: 1,
        reason: "Recount needed".into(),
    };
    refused(
        "a planner withdrawing",
        caller.withdraw(db, &planner, order, &withdrawal).await,
        "Access denied",
    )?;
    refused(
        "withdrawal from an old revision",
        caller
            .withdraw(
                db,
                &manager,
                order,
                &AcceptanceWithdrawal {
                    expected_revision: 0,
                    ..withdrawal.clone()
                },
            )
            .await,
        &DbError::Conflict.to_string(),
    )?;
    let (withdrawn, created) = caller.withdraw(db, &manager, order, &withdrawal).await?;
    let (repeat, repeated) = caller.withdraw(db, &manager, order, &withdrawal).await?;
    verify(
        "withdrawal returns the order to waiting, once",
        created
            && !repeated
            && repeat == withdrawn
            && withdrawn
                .withdrawal
                .as_ref()
                .is_some_and(|w| w.revision == 2 && w.reason == "Recount needed")
            && pe
                .get_order(db, &manager, 1, order)
                .await?
                .awaits_acceptance(),
    )?;
    refused(
        "a withdrawal retry with another reason",
        caller
            .withdraw(
                db,
                &manager,
                order,
                &AcceptanceWithdrawal {
                    reason: "Something else".into(),
                    ..withdrawal.clone()
                },
            )
            .await,
        "already sent with different details",
    )?;
    let (late, created) = caller.accept(db, &manager, order, &approved, true).await?;
    verify(
        "a late retry of the withdrawn acceptance does not accept again",
        !created
            && late.withdrawal.is_some()
            && !pe.get_order(db, &manager, 1, order).await?.accepted,
    )?;
    refused(
        "release after withdrawal",
        pe.release_order(db, &manager, 1, order, None).await,
        "cannot be released here",
    )?;
    let recount = NewAcceptance {
        acceptance_id: "handover:OPEN-1:recount".into(),
        expected_revision: 2,
        ..approved.clone()
    };
    caller.accept(db, &manager, order, &recount, true).await?;
    for (label, screen) in [
        ("a screen opened before acceptance", &mut old_screen),
        ("a screen opened on the withdrawn one", &mut stale_screen),
    ] {
        let html = browser
            .fire(db, screen, json!({"type": "confirm_release"}))
            .await?;
        verify(
            &format!("{label} cannot release"),
            html.contains("order-detail-error")
                && pe.get_order(db, &manager, 1, order).await?.status == OrderStatus::Created,
        )?;
    }

    println!("== two people at once");
    let raced = importer.create_order(db, &imported("OPEN-RACE")).await?.id;
    let race = NewAcceptance {
        acceptance_id: "handover:OPEN-RACE".into(),
        ..approved.clone()
    };
    // Each side is its own task with its own connection, as two requests are.
    let accept = || {
        let (caller, mut db, who, new) =
            (caller.clone(), pool.open(), manager.clone(), race.clone());
        tokio::spawn(async move { caller.accept(&mut db, &who, raced, &new, true).await })
    };
    let (a, b) = tokio::join!(accept(), accept());
    let (a, b) = (a?, b?);
    let ((a, made_a), (b, made_b)) = (a?, b?);
    verify(
        "the same acceptance sent twice saves once",
        a == b && made_a != made_b,
    )?;
    let version = pe.get_order(db, &manager, 1, raced).await?.version;
    let take_back = AcceptanceWithdrawal {
        acceptance_id: race.acceptance_id.clone(),
        ..withdrawal.clone()
    };
    let release = {
        let (pe, mut db, who) = (pe.clone(), pool.open(), manager.clone());
        tokio::spawn(async move {
            pe.release_order(&mut db, &who, 1, raced, Some(version))
                .await
        })
    };
    let withdraw = {
        let (caller, mut db, who) = (caller.clone(), pool.open(), manager.clone());
        tokio::spawn(async move { caller.withdraw(&mut db, &who, raced, &take_back).await })
    };
    let (released, taken) = tokio::join!(release, withdraw);
    let (released, taken) = (released?, taken?);
    let settled = pe.get_order(db, &manager, 1, raced).await?;
    verify(
        "release and withdrawal cannot both win",
        released.is_ok() != taken.is_ok()
            && settled.accepted == released.is_ok()
            && (settled.status == OrderStatus::Released) == released.is_ok(),
    )?;

    println!("== the floor finishes the job");
    let (mut page, _) = browser.open(db, order).await?;
    let html = browser
        .fire(db, &mut page, json!({"type": "confirm_release"}))
        .await?;
    verify(
        "the order page releases it",
        html.contains("Production order released."),
    )?;
    refused(
        "withdrawal after release",
        caller
            .withdraw(
                db,
                &manager,
                order,
                &AcceptanceWithdrawal {
                    acceptance_id: recount.acceptance_id.clone(),
                    expected_revision: 3,
                    reason: "Too late".into(),
                },
            )
            .await,
        "its acceptance can't be withdrawn",
    )?;
    refused(
        "a system account starting an imported order",
        pe.start_order(db, &principal, 1, order, None).await,
        "Access denied",
    )?;
    refused(
        "the workflow engine refusing a system account starting an imported order",
        transition_directly(db, &principal, order, "started").await,
        "Access denied",
    )?;
    let html = browser
        .fire(db, &mut page, json!({"type": "confirm_start"}))
        .await?;
    verify(
        "the order page starts it and offers Record execution",
        html.contains("Production order started.") && html.contains("order-action-record"),
    )?;
    refused(
        "a run that began before the handover time",
        pe.complete_operation(
            db,
            &manager,
            1,
            order,
            Source::Live,
            &run("new-0", 60, 130, 90),
        )
        .await,
        "Start time can't be earlier",
    )?;
    let new_run = run("new-1", 60, 60, 30);
    let live = pe
        .complete_operation(db, &manager, 1, order, Source::Live, &new_run)
        .await?;
    let retried = pe
        .complete_operation(db, &manager, 1, order, Source::Live, &new_run)
        .await?;
    verify(
        "60 made here adds to the 40 brought in, and a retry posts nothing",
        live.id == retried.id
            && live.source == Source::Live
            && (stock_of(input).await?, stock_of(output).await?) == ("400".into(), "100".into()),
    )?;
    let version = pe.get_order(db, &manager, 1, order).await?.version;
    pe.end_order(db, &manager, 1, order, Some(version)).await?;
    refused(
        "a new imported run after the order ended",
        importer
            .complete_operation(db, order, &run("old-3", 5, 190, 180))
            .await,
        "takes no new imported runs",
    )?;
    verify(
        "the ended order keeps its import receipt and its stock",
        importer
            .complete_operation(db, order, &done_elsewhere)
            .await?
            .id
            == history.id
            && (stock_of(input).await?, stock_of(output).await?) == ("400".into(), "100".into()),
    )?;

    println!("== agents and the database");
    let reviewed = app
        .services
        .get::<bilibi_agent_api::Registry>("base/agent_api.registry")?
        .read(
            db,
            &manager,
            "factory.production_execution.order.get",
            &json!({"company_id": 1, "order_id": order}),
        )
        .await?;
    let text = serde_json::to_string(&reviewed)?;
    verify(
        "order.get tells an agent the origin and the approved remainder",
        text.contains(r#""origin":"import""#)
            && text.contains(r#""remaining_quantity":"60""#)
            && text.contains(&recount.acceptance_id),
    )?;
    for sql in [
        "UPDATE factory_production_order_acceptances SET remaining_quantity=1",
        "DELETE FROM factory_production_order_acceptances",
    ] {
        verify(
            "PostgreSQL refuses to rewrite a decision",
            client.execute(sql, &[]).await.is_err(),
        )?;
    }
    let demo = importer.create_order(db, &imported("OPEN-DEMO")).await?.id;
    importer
        .complete_operation(db, demo, &run("old-demo", 40, 240, 200))
        .await?;
    let waiting = importer
        .create_order(db, &imported("OPEN-WAITING"))
        .await?
        .id;
    caller
        .accept(
            db,
            &manager,
            demo,
            &NewAcceptance {
                acceptance_id: "handover:OPEN-DEMO".into(),
                ..approved.clone()
            },
            true,
        )
        .await?;
    println!(
        "order acceptance walkthrough complete (accepted={demo}, waiting={waiting}, ended={order})"
    );

    if std::env::var("BILIBI_ACCEPTANCE_SERVE").as_deref() == Ok("yes") {
        let bind = std::env::var("BIND_ADDR").unwrap_or_else(|_| "127.0.0.1:35599".into());
        let listener = tokio::net::TcpListener::bind(&bind).await?;
        println!("Serving order acceptance at {origin}/factory/orders/{demo}");
        axum::serve(listener, bilibi_web::staff_router(app)).await?;
    }
    Ok(())
}
