//! V4 browser host for all Factory routes. It creates no domain data;
//! use a freshly migrated disposable database for the R1 empty-state sweep,
//! or the XP1/XP2/XP3/XP4 walkthrough database for populated floor flows.
use bilibi_authz::{grants::Grants, RoleDefinition, VocabularyContribution, VOCABULARY};

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();
bilibi_walkthrough_fixture::inventory::submit! {
    bilibi_walkthrough_fixture::registry::Contribution::new(
        VOCABULARY,
        "factory.v4.roles",
        bilibi_walkthrough_fixture::registry::Provenance {
            module: "base/authz", source: file!(), line: line!(),
        },
        &VocabularyContribution {
            domains: &[], verbs: &[], capabilities: &[], system_principals: &[],
            roles: &[
                RoleDefinition {
                    code: "manager", name: "manager", description: "Walkthrough fixture role",
                    grant_all: false,
                    capabilities: &[
                        "factory.inventory.configuration.view",
                        "factory.inventory.configuration.manage", "factory.inventory.valuation.manage",
                        "factory.inventory.catalog.manage",
                        "factory.inventory.stock.post",
                        "factory.inventory.valuation.view",
                        "factory.inventory.production.post",
                        "factory.production-execution.operation.complete",
                        "commerce.inventory.item.create", "commerce.inventory.item.list",
                        "commerce.inventory.item.view", "commerce.inventory.item.update",
                        "factory.product-definition.configuration.view",
                        "factory.product-definition.configuration.manage",
                        "factory.production-execution.configuration.view",
                        "factory.production-execution.configuration.manage",
                        "factory.production-execution.floor.view",
                        "factory.production-execution.wastage.record",
                        "factory.production-execution.wastage.correct",
                        "factory.production-execution.measurement.record",
                        "factory.production-execution.measurement.correct",
                        "factory.production-execution.labour.record",
                        "factory.production-execution.labour.manage",
                    ],
                },
                RoleDefinition {
                    code: "viewer", name: "viewer", description: "Walkthrough fixture role",
                    grant_all: false,
                    capabilities: &[
                        "factory.inventory.configuration.view",
                        "commerce.inventory.item.list", "commerce.inventory.item.view",
                        "factory.product-definition.configuration.view",
                        "factory.production-execution.configuration.view",
                        "factory.production-execution.floor.view",
                    ],
                },
            ],
        },
    )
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
    bilibi_walkthrough_fixture::install(db).await?;
    bilibi_walkthrough_fixture::set_instance_role(db, "development").await?;
    // The Platform fixture leaves the viewer unlinked. Affiliation is proof
    // data only, matching the manager's company. Allocate IDs so the floor
    // walkthrough can still add its workers after an empty-state capture.
    db.get()
        .await?
        .batch_execute(
            "WITH p AS (
             INSERT INTO persons(tenant_id,name,code,kind,email)
             SELECT u.tenant_id,u.name,'factory_viewer','human',i.email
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
    let modules = bilibi_web::modules()?;
    bilibi_database::seeds::run(db, &modules, app.services.catalog()?, &app.services).await?;
    app.services
        .get::<Grants>("base/authz.grants")?
        .reconcile(db)
        .await?;
    let listener = tokio::net::TcpListener::bind(bind).await?;
    println!("Factory browser sweep listening at {origin}/factory/materials");
    axum::serve(listener, bilibi_web::staff_router(app)).await?;
    Ok(())
}
