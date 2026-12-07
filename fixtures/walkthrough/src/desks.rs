//! Assigns explicit `user_desks` on the disposable walkthrough fixture so
//! `viewer@example.test` (left unlinked by `bilibi_walkthrough_fixture`) works
//! at Company 001 and `manager@example.test` reaches any extra companies a
//! walkthrough tests.
use bilibi_database::Db;

pub(crate) async fn assign_viewer_and_manager(
    db: &Db,
    manager_extra_companies: &[i64],
) -> Result<(), Box<dyn std::error::Error>> {
    let client = db.get().await?;
    client
        .batch_execute(
            "INSERT INTO persons(id,tenant_id,name,code,kind,email) VALUES(4,1,'Lee Viewer','factory_viewer','human','lee@example.test') ON CONFLICT DO NOTHING;
             SELECT setval(pg_get_serial_sequence('persons','id'), GREATEST((SELECT max(id) FROM persons), 1));
             UPDATE users SET person_id=4 WHERE tenant_id=1 AND id=2 AND person_id IS NULL;
             INSERT INTO user_desks(tenant_id,person_id,company_id) SELECT 1,person_id,1 FROM users WHERE tenant_id=1 AND id=2 ON CONFLICT DO NOTHING;",
        )
        .await?;
    for &company_id in manager_extra_companies {
        client
            .execute(
                "INSERT INTO user_desks(tenant_id,person_id,company_id) SELECT 1,person_id,$1 FROM users WHERE tenant_id=1 AND id=1 ON CONFLICT DO NOTHING",
                &[&company_id],
            )
            .await?;
    }
    Ok(())
}
