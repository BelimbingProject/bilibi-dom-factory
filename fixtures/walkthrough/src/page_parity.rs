//! One browser write and one agent write of the same Inventory operation.
//!
//! On a freshly migrated disposable database, the units page and
//! `Plans::commit` each create a unit as the manager. The two audit rows
//! match. A viewer is refused on both doors and nothing is written.
//! `factory.inventory.unit.create` declares no step-up. Plan codes are never
//! printed.
use bilibi_agent_api::{
    plans::{PlanAuthority, PlanIdentity, PlannedOperation, Plans},
    Registry,
};
use bilibi_authz::{
    grants::Grants, CapabilityDefinition, RoleDefinition, VocabularyContribution, VOCABULARY,
};
use bilibi_database::Error as DbError;
use bilibi_tenancy::{ProofFuture, Scope};
use bilibi_ui::page::{LiveBody, LiveInput, LiveRequest, LiveState, PageRequest, PageService};
use bilibi_walkthrough_fixture::registry::{Contribution, Provenance};
use serde_json::{json, Value};
use std::collections::HashMap;
use tokio_postgres::Transaction;

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();
bilibi_walkthrough_fixture::inventory::submit! { Contribution::new(VOCABULARY, "factory.page-parity.roles", Provenance { module: "base/authz", source: file!(), line: line!() }, &VocabularyContribution {
    domains: &[], verbs: &[], capabilities: &[] as &[CapabilityDefinition], system_principals: &[],
    roles: &[
        RoleDefinition {
            code: "manager", name: "manager", description: "Walkthrough fixture role", grant_all: false,
            capabilities: &["factory.inventory.configuration.view", "factory.inventory.configuration.manage"],
        },
        RoleDefinition {
            code: "viewer", name: "viewer", description: "Walkthrough fixture role", grant_all: false,
            capabilities: &["factory.inventory.configuration.view"],
        },
    ],
}) }

type Error = Box<dyn std::error::Error>;
type State = Box<dyn LiveState<Scope, DbError>>;
const PAGES: &str = "factory/inventory.pages";
const CREATE: &str = "factory.inventory.unit.create";

struct Browser {
    app: &'static bilibi_web::App,
    token: String,
}
impl PlanAuthority for Browser {
    fn verify<'a>(&'a self, tx: &'a Transaction<'_>) -> ProofFuture<'a, PlanIdentity> {
        Box::pin(async move {
            Ok(PlanIdentity {
                scope: self.app.security.sessions.hold(tx, &self.token).await?,
                credential_binding: format!("browser:{}", self.token),
            })
        })
    }
}

struct Actor {
    scope: Scope,
    token: String,
    browser: Browser,
}

fn verify(label: &str, ok: bool) -> Result<(), Error> {
    if !ok {
        return Err(format!("{label}: unexpected runtime result").into());
    }
    println!("{label}: verified");
    Ok(())
}

fn refusal(error: &bilibi_agent_api::Error) -> &'static str {
    match error {
        bilibi_agent_api::Error::Forbidden => "missing_capability",
        bilibi_agent_api::Error::PlanRejected(_) => "plan_rejected",
        bilibi_agent_api::Error::InvalidInput(_) => "invalid_input",
        bilibi_agent_api::Error::ReviewRequired { .. } => "review_required",
        bilibi_agent_api::Error::UnknownOperation => "unknown_operation",
        bilibi_agent_api::Error::WritesNotEnabled => "writes_not_enabled",
        bilibi_agent_api::Error::ChannelNotAllowed => "channel_not_allowed",
        bilibi_agent_api::Error::NotFound => "not_found",
        bilibi_agent_api::Error::UnknownGuide => "unknown_guide",
        bilibi_agent_api::Error::Backend(_) => "backend",
    }
}

async fn actor(
    db: &mut bilibi_database::Db,
    app: &'static bilibi_web::App,
    email: &str,
) -> Result<Actor, Error> {
    let login = app
        .user
        .login(db, email, bilibi_walkthrough_fixture::PASSWORD)
        .await?;
    Ok(Actor {
        scope: app.security.guard(db, &login.token).await?,
        token: login.token.clone(),
        browser: Browser {
            app,
            token: login.token,
        },
    })
}

async fn count(db: &bilibi_database::Db, sql: &str) -> Result<i64, Error> {
    Ok(db.get().await?.query_one(sql, &[]).await?.get(0))
}

async fn mount(
    db: &mut bilibi_database::Db,
    page: &PageService<Scope, DbError>,
    who: &Actor,
) -> Result<State, Error> {
    let path = HashMap::new();
    let query = HashMap::new();
    let mut state = page
        .0
        .mount(PageRequest {
            db,
            operation: "units",
            scope: Some(&who.scope),
            path: &path,
            query: &query,
            body: &[],
            framed: false,
        })
        .await?
        .ok_or("units page is not live")?;
    state
        .update(LiveRequest {
            db,
            scope: &who.scope,
            credential: &who.token,
            input: LiveInput::Refresh,
        })
        .await?;
    Ok(state)
}

async fn fire(
    db: &mut bilibi_database::Db,
    app: &bilibi_web::App,
    state: &mut State,
    who: &Actor,
    payload: Value,
) -> Result<LiveBody, Error> {
    let name = payload["type"].as_str().unwrap_or("").to_owned();
    let pages = app
        .services
        .get::<bilibi_agent_api::page::PageContracts>(bilibi_agent_api::page::SERVICE)?;
    let event = bilibi_database::page_write::Event {
        service: PAGES,
        permit: pages.permit(PAGES, &name),
        name,
    };
    Ok(bilibi_database::page_write::during(event, async {
        state
            .update(LiveRequest {
                db,
                scope: &who.scope,
                credential: &who.token,
                input: LiveInput::Event(&payload),
            })
            .await
    })
    .await?)
}

struct History {
    event: String,
    actor_type: String,
    actor_id: i64,
    blank_old: bool,
    keys: String,
}

async fn history(db: &bilibi_database::Db, code: &str) -> Result<History, Error> {
    let rows = db
        .get()
        .await?
        .query(
            "SELECT event, actor_type, actor_id, (old_values = '{}'::jsonb), \
             (SELECT coalesce(string_agg(k, ',' ORDER BY k), '') FROM jsonb_object_keys(new_values) k) \
             FROM base_audit_mutations \
             WHERE auditable_type = 'factory_inventory_units' AND new_values->>'code' = $1 \
             ORDER BY id",
            &[&code],
        )
        .await?;
    if rows.len() != 1 {
        return Err(format!("{code}: expected one audit row, found {}", rows.len()).into());
    }
    let row = &rows[0];
    Ok(History {
        event: row.get(0),
        actor_type: row.get(1),
        actor_id: row.get(2),
        blank_old: row.get(3),
        keys: row.get(4),
    })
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
    db.get()
        .await?
        .batch_execute(
            "INSERT INTO persons(id,tenant_id,name,code,kind,email) VALUES(4,1,'Lee Viewer','factory_viewer','human','lee@example.test') ON CONFLICT DO NOTHING;
             UPDATE users SET person_id=4 WHERE tenant_id=1 AND id=2 AND person_id IS NULL;
             INSERT INTO user_desks(tenant_id,person_id,company_id) SELECT 1,person_id,1 FROM users WHERE tenant_id=1 AND id=2 ON CONFLICT DO NOTHING;",
        )
        .await?;
    let app: &'static bilibi_web::App = Box::leak(Box::new(bilibi_web::App::new(
        &pool,
        "http://localhost:35611",
    )?));
    // Grants ask for Base Step-up and no fixture account enrolls an
    // authenticator. Factory itself declares no step-up.
    app.step_up.set_enforced(false);
    app.services
        .get::<Grants>("base/authz.grants")?
        .reconcile(db)
        .await?;
    let plans = app.services.get::<Plans>("base/agent_api.plans")?;
    let registry = app.services.get::<Registry>("base/agent_api.registry")?;
    let pages = app.services.get::<PageService<Scope, DbError>>(PAGES)?;
    let manager = actor(db, app, "manager@example.test").await?;
    let viewer = actor(db, app, "viewer@example.test").await?;
    if count(db, "SELECT count(*) FROM factory_inventory_units").await? != 0 {
        return Err("use a fresh disposable database".into());
    }

    let step_up = registry
        .operations
        .get(CREATE)
        .ok_or("unit create is not registered")?
        .definition
        .step_up;
    println!("{CREATE} step_up count: {}", step_up.len());
    verify("unit create declares no step-up", step_up.is_empty())?;

    let mut state = mount(db, &pages, &manager).await?;
    fire(db, app, &mut state, &manager, json!({"type": "new"})).await?;
    let saved = fire(
        db,
        app,
        &mut state,
        &manager,
        json!({"type": "save_unit", "unit[code]": "PAGEU", "unit[name]": "Page unit"}),
    )
    .await?;
    verify(
        "the units page saved a unit",
        saved.html.contains("Unit saved.") && saved.html.contains("PAGEU"),
    )?;

    plans
        .commit(
            db,
            &manager.scope,
            &manager.browser,
            &[PlannedOperation {
                key: CREATE.into(),
                input: json!({"company_id": 1, "code": "PLANU", "name": "Plan unit"}),
            }],
        )
        .await
        .map_err(|error| format!("manager commit: {}", refusal(&error)))?;
    verify(
        "the plan saved a unit",
        count(
            db,
            "SELECT count(*) FROM factory_inventory_units WHERE code='PLANU'",
        )
        .await?
            == 1,
    )?;

    let page = history(db, "PAGEU").await?;
    let plan = history(db, "PLANU").await?;
    println!(
        "page audit: {} by {} {}, old empty {}, keys {}",
        page.event, page.actor_type, page.actor_id, page.blank_old, page.keys
    );
    println!(
        "plan audit: {} by {} {}, old empty {}, keys {}",
        plan.event, plan.actor_type, plan.actor_id, plan.blank_old, plan.keys
    );
    verify(
        "browser and agent history match",
        page.event == "created"
            && plan.event == "created"
            && page.blank_old
            && plan.blank_old
            && page.keys == plan.keys
            && page.actor_type == plan.actor_type
            && page.actor_id == plan.actor_id
            && page.actor_id == manager.scope.user(),
    )?;
    verify(
        "two units, two audit rows",
        count(db, "SELECT count(*) FROM factory_inventory_units").await? == 2
            && count(
                db,
                "SELECT count(*) FROM base_audit_mutations WHERE auditable_type='factory_inventory_units'",
            )
            .await?
                == 2,
    )?;

    let units_before = count(db, "SELECT count(*) FROM factory_inventory_units").await?;
    let audits_before = count(
        db,
        "SELECT count(*) FROM base_audit_mutations WHERE auditable_type='factory_inventory_units'",
    )
    .await?;
    let mut viewer_page = mount(db, &pages, &viewer).await?;
    let denied = fire(
        db,
        app,
        &mut viewer_page,
        &viewer,
        json!({"type": "save_unit", "unit[code]": "VIEWU", "unit[name]": "Viewer unit"}),
    )
    .await?;
    verify(
        "a viewer page write is refused",
        denied
            .html
            .contains("You do not have permission to manage units.")
            && !denied.html.contains("Unit saved."),
    )?;
    match plans
        .preview(
            db,
            &viewer.browser,
            &[PlannedOperation {
                key: CREATE.into(),
                input: json!({"company_id": 1, "code": "VIEWU", "name": "Viewer unit"}),
            }],
        )
        .await
    {
        Ok(review) => verify("a viewer review is invalid", review["valid"] == false)?,
        Err(error) => {
            println!("viewer review: {}", refusal(&error));
            verify(
                "a viewer review is refused",
                refusal(&error) == "missing_capability",
            )?;
        }
    }
    match plans
        .commit(
            db,
            &viewer.scope,
            &viewer.browser,
            &[PlannedOperation {
                key: CREATE.into(),
                input: json!({"company_id": 1, "code": "VIEWU", "name": "Viewer unit"}),
            }],
        )
        .await
    {
        Ok(_) => return Err("a viewer commit wrote a unit".into()),
        Err(error) => {
            println!("viewer commit: {}", refusal(&error));
            verify(
                "a viewer commit is refused",
                refusal(&error) == "missing_capability" || refusal(&error) == "plan_rejected",
            )?;
        }
    }
    verify(
        "a viewer wrote nothing",
        count(db, "SELECT count(*) FROM factory_inventory_units").await? == units_before
            && count(
                db,
                "SELECT count(*) FROM base_audit_mutations WHERE auditable_type='factory_inventory_units'",
            )
            .await?
                == audits_before
            && count(
                db,
                "SELECT count(*) FROM factory_inventory_units WHERE code='VIEWU'",
            )
            .await?
                == 0,
    )?;
    println!("page parity: verified");
    Ok(())
}
