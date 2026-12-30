//! Who fixes a fault: the technician of each resource, and who may be one.
use crate::{
    capture,
    contributions::{FAULT_RECORD, FLOOR_VIEW, MANAGE},
    fault_alerts,
    faults::{change, fetch, person, snapshot, write_fault},
    Error, ProductionExecution, Result,
};
use bilibi_database::{Change, Db, Error as DatabaseError, MutationTransaction};
use bilibi_tenancy::Scope;
use bilibi_user::{StaffChoice, UserService};
use serde_json::{json, Value};
use tokio_postgres::GenericClient;

#[derive(Clone, Copy, Debug)]
pub struct ResourceTechnician {
    pub resource_id: i64,
    pub user_id: i64,
}

/// Whether this account can be told about a fault here and mark it fixed.
pub(crate) async fn can_fix(
    c: &(impl GenericClient + Sync),
    scope: &Scope,
    company: i64,
    user: i64,
) -> Result<bool> {
    match UserService::assignable_in_company_on(c, scope, company, user).await {
        Ok(()) => {}
        Err(DatabaseError::NotFound) => return Ok(false),
        Err(error) => return Err(error.into()),
    }
    let held = bilibi_authz::effective_capabilities_in_company(c, scope, user, Some(company))
        .await?
        .allowed;
    Ok(held.contains(FLOOR_VIEW) && held.contains(FAULT_RECORD))
}

pub(crate) async fn require_technician(
    c: &(impl GenericClient + Sync),
    scope: &Scope,
    company: i64,
    user: i64,
) -> Result<()> {
    if can_fix(c, scope, company, user).await? {
        return Ok(());
    }
    Err(Error::Invalid {
        field: "technician_user_id",
        message:
            "cannot fix faults in this company. Give them the Production role under Users first",
    })
}

pub(crate) async fn resource_technician(
    c: &(impl GenericClient + Sync),
    scope: &Scope,
    company: i64,
    resource: i64,
) -> Result<Option<i64>> {
    Ok(c.query_opt(
        "SELECT user_id FROM factory_fault_technicians WHERE tenant_id=$1 AND company_id=$2 AND resource_id=$3",
        &[&scope.tenant(), &company, &resource],
    )
    .await?
    .map(|row| row.get(0)))
}

/// The resource's technician, unless they have since left or lost the role:
/// a new fault then goes to the managers and waits for someone.
pub(crate) async fn available_technician(
    c: &(impl GenericClient + Sync),
    scope: &Scope,
    company: i64,
    resource: i64,
) -> Result<Option<i64>> {
    Ok(
        match resource_technician(c, scope, company, resource).await? {
            Some(user) if can_fix(c, scope, company, user).await? => Some(user),
            _ => None,
        },
    )
}

pub(crate) async fn save_technician(
    tx: &mut MutationTransaction<'_>,
    scope: &Scope,
    company: i64,
    resource: i64,
    code: &str,
    user: Option<i64>,
) -> Result<()> {
    let tenant = scope.tenant();
    let code = code.to_owned();
    let old = resource_technician(tx.sql(), scope, company, resource).await?;
    if old == user {
        return Ok(());
    }
    tx.mutate(move |c| {
        Box::pin(async move {
            match user {
                Some(user) => {
                    c.execute(
                        "INSERT INTO factory_fault_technicians(tenant_id,company_id,resource_id,user_id) \
                         VALUES($1,$2,$3,$4) ON CONFLICT (tenant_id,company_id,resource_id) DO UPDATE SET user_id=$4",
                        &[&tenant, &company, &resource, &user],
                    )
                    .await?;
                }
                None => {
                    c.execute(
                        "DELETE FROM factory_fault_technicians WHERE tenant_id=$1 AND company_id=$2 AND resource_id=$3",
                        &[&tenant, &company, &resource],
                    )
                    .await?;
                }
            }
            // History finds these by company and names the resource by code.
            let shown = |user: Option<i64>| match user {
                Some(user) => json!({ "company_id": company, "resource_code": code, "user_id": user }),
                None => json!({}),
            };
            Ok((
                (),
                vec![Change {
                    kind: "factory_fault_technicians".into(),
                    id: resource,
                    old: shown(old),
                    new: shown(user),
                }],
            ))
        })
    })
    .await?;
    Ok(())
}

impl ProductionExecution {
    /// Who is told when each resource stops.
    pub async fn list_fault_technicians(
        &self,
        db: &Db,
        scope: &Scope,
        company: i64,
    ) -> Result<Vec<ResourceTechnician>> {
        let client = db.get().await.map_err(DatabaseError::from)?;
        self.list_fault_technicians_on(&**client, scope, company)
            .await
    }

    pub(crate) async fn list_fault_technicians_on(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        company: i64,
    ) -> Result<Vec<ResourceTechnician>> {
        bilibi_company::authorize_work_target(client, scope, company, FLOOR_VIEW).await?;
        Ok(client
            .query(
                "SELECT resource_id,user_id FROM factory_fault_technicians WHERE tenant_id=$1 AND company_id=$2 ORDER BY resource_id",
                &[&scope.tenant(), &company],
            )
            .await?
            .iter()
            .map(|row| ResourceTechnician {
                resource_id: row.get(0),
                user_id: row.get(1),
            })
            .collect())
    }

    /// Staff who can be a technician here, matching `text`. The caller holds
    /// `capability`: fault recording or configuration.
    pub async fn technician_choices(
        &self,
        db: &Db,
        scope: &Scope,
        company: i64,
        capability: &str,
        text: &str,
    ) -> Result<Vec<StaffChoice>> {
        let found = self.users.search_staff(db, scope, capability, text).await?;
        let client = self.read_client(db, scope, company).await?;
        let mut eligible = Vec::with_capacity(found.len());
        for choice in found {
            if can_fix(&**client, scope, company, choice.id).await? {
                eligible.push(choice);
            }
        }
        Ok(eligible)
    }

    /// Sets or clears a resource's technician. Its open faults that nobody
    /// has yet go to them.
    pub async fn set_fault_technician(
        &self,
        db: &mut Db,
        scope: &Scope,
        company: i64,
        resource: i64,
        technician: Option<i64>,
    ) -> Result<()> {
        write_fault!(
            self,
            db,
            scope,
            "factory.production_execution.set_fault_technician",
            |tx| self
                .set_fault_technician_on(&mut tx, scope, company, resource, technician)
                .await
        )
    }

    pub(crate) async fn set_fault_technician_on(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        company: i64,
        resource: i64,
        technician: Option<i64>,
    ) -> Result<()> {
        let (user, _) = person(scope)?;
        capture::writable(tx.sql(), scope, company, MANAGE).await?;
        let code = self
            .product_definition
            .floor_resource_on(tx.sql(), scope, company, resource)
            .await?
            .code;
        if let Some(technician) = technician {
            require_technician(tx.sql(), scope, company, technician).await?;
        }
        save_technician(tx, scope, company, resource, &code, technician).await?;
        self.notify_faults_after_commit(tx, scope.tenant());
        let Some(technician) = technician else {
            return Ok(());
        };
        let tenant = scope.tenant();
        let waiting: Vec<i64> = tx
            .sql()
            .query(
                "SELECT id FROM factory_faults WHERE tenant_id=$1 AND company_id=$2 AND resource_id=$3 \
                 AND fixed_at IS NULL AND technician_user_id IS NULL ORDER BY id FOR UPDATE",
                &[&tenant, &company, &resource],
            )
            .await?
            .iter()
            .map(|row| row.get(0))
            .collect();
        for id in waiting {
            let old = snapshot(tx.sql(), scope, company, id).await?;
            tx.mutate(move |c| {
                Box::pin(async move {
                    let new: Value = c
                        .query_one(
                            "UPDATE factory_faults AS f SET technician_user_id=$4,version=version+1 \
                             WHERE tenant_id=$1 AND company_id=$2 AND id=$3 RETURNING to_jsonb(f) - 'request_fingerprint'",
                            &[&tenant, &company, &id, &technician],
                        )
                        .await?
                        .get(0);
                    Ok(((), vec![change(id, old, new)]))
                })
            })
            .await?;
            let fault = fetch(tx.sql(), scope, company, id).await?;
            fault_alerts::assigned(&self.notices, tx, scope, &fault, user).await?;
        }
        Ok(())
    }
}
