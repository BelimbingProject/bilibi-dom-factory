//! Line faults: a resource reported stopped, the technician who is to fix it,
//! and the alert that reaches them. A person reports here; a connected sensor
//! reports through `fault_signals`, and both make the same record.
use crate::{
    capture,
    contributions::{FAULT_RECORD, FLOOR_VIEW, MANAGE},
    fault_alerts,
    fault_technicians::{available_technician, require_technician, save_technician},
    Error, ProductionExecution, Result,
};
use bilibi_database::{Change, Db, Error as DatabaseError, MutationTransaction};
use bilibi_tenancy::Scope;
use serde_json::{json, Value};
use std::time::SystemTime;
use tokio_postgres::{GenericClient, Row};

const TEXT_LIMIT: usize = 2000;

/// One line fault. `resource_id` is empty when a sensor named a code that no
/// resource has; `resource_code` always holds what was reported.
#[derive(Clone, Debug)]
pub struct Fault {
    pub id: i64,
    pub company_id: i64,
    pub resource_id: Option<i64>,
    pub resource_code: String,
    pub description: String,
    pub technician_user_id: Option<i64>,
    /// The sensor that opened it; otherwise a person did.
    pub sensor_id: Option<i64>,
    pub sensor_name: Option<String>,
    pub reported_by_user_id: Option<i64>,
    pub opened_at: SystemTime,
    pub fixed_at: Option<SystemTime>,
    pub fix_note: Option<String>,
    pub fixed_by_user_id: Option<i64>,
    /// The sensor that cleared it, when no person did.
    pub cleared_by_sensor: Option<String>,
    pub version: i64,
}

impl Fault {
    pub fn is_open(&self) -> bool {
        self.fixed_at.is_none()
    }
}

#[derive(Clone, Debug)]
pub struct NewFault {
    pub resource_id: i64,
    pub description: String,
    /// Repeating a report with the same ID returns the first fault.
    pub request_id: String,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum FaultStatus {
    #[default]
    Open,
    Fixed,
    All,
}
impl FaultStatus {
    pub fn parse(value: &str) -> Self {
        match value {
            "fixed" => Self::Fixed,
            "all" => Self::All,
            _ => Self::Open,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct FaultFilter {
    pub status: FaultStatus,
    /// Only faults whose technician is the caller.
    pub mine: bool,
    pub search: Option<String>,
    pub limit: i64,
    pub offset: i64,
}

#[derive(Clone, Debug)]
pub struct FaultPage {
    pub faults: Vec<Fault>,
    pub total: i64,
}

/// What an assignment changed beyond the fault itself.
#[derive(Clone, Debug)]
pub struct Assignment {
    pub fault: Fault,
    /// The technician is now also the resource's, for its next fault.
    pub remembered: bool,
}

const SELECT: &str = "SELECT f.id,f.company_id,f.resource_id,f.resource_code::text,f.description::text,\
    f.technician_user_id,f.sensor_id,s.name::text AS sensor_name,f.reported_by_user_id,f.opened_at,f.fixed_at,\
    f.fix_note::text,f.fixed_by_user_id,c.name::text AS cleared_by_sensor,f.version \
    FROM factory_faults f \
    LEFT JOIN factory_fault_sensors s ON s.tenant_id=f.tenant_id AND s.company_id=f.company_id AND s.id=f.sensor_id \
    LEFT JOIN factory_fault_sensors c ON c.tenant_id=f.tenant_id AND c.company_id=f.company_id AND c.id=f.fixed_by_sensor_id";

fn fault(row: &Row) -> Result<Fault> {
    Ok(Fault {
        id: row.try_get("id")?,
        company_id: row.try_get("company_id")?,
        resource_id: row.try_get("resource_id")?,
        resource_code: row.try_get("resource_code")?,
        description: row.try_get("description")?,
        technician_user_id: row.try_get("technician_user_id")?,
        sensor_id: row.try_get("sensor_id")?,
        sensor_name: row.try_get("sensor_name")?,
        reported_by_user_id: row.try_get("reported_by_user_id")?,
        opened_at: row.try_get("opened_at")?,
        fixed_at: row.try_get("fixed_at")?,
        fix_note: row.try_get("fix_note")?,
        fixed_by_user_id: row.try_get("fixed_by_user_id")?,
        cleared_by_sensor: row.try_get("cleared_by_sensor")?,
        version: row.try_get("version")?,
    })
}

pub(crate) async fn fetch(
    c: &(impl GenericClient + Sync),
    scope: &Scope,
    company: i64,
    id: i64,
) -> Result<Fault> {
    let row = c
        .query_opt(
            &format!("{SELECT} WHERE f.tenant_id=$1 AND f.company_id=$2 AND f.id=$3"),
            &[&scope.tenant(), &company, &id],
        )
        .await?
        .ok_or(Error::Fault("Fault not found"))?;
    fault(&row)
}

/// The company that holds a fault, for a page that has only its ID.
pub(crate) async fn company_of(
    c: &(impl GenericClient + Sync),
    scope: &Scope,
    id: i64,
) -> Result<Option<i64>> {
    Ok(c.query_opt(
        "SELECT company_id FROM factory_faults WHERE tenant_id=$1 AND id=$2",
        &[&scope.tenant(), &id],
    )
    .await?
    .map(|row| row.get(0)))
}

/// The row as the audit trail records it.
pub(crate) async fn snapshot(
    c: &(impl GenericClient + Sync),
    scope: &Scope,
    company: i64,
    id: i64,
) -> Result<Value> {
    Ok(c.query_opt(
        "SELECT to_jsonb(f) - 'request_fingerprint' FROM factory_faults f \
         WHERE tenant_id=$1 AND company_id=$2 AND id=$3 FOR UPDATE",
        &[&scope.tenant(), &company, &id],
    )
    .await?
    .ok_or(Error::Fault("Fault not found"))?
    .get(0))
}

pub(crate) fn change(id: i64, old: Value, new: Value) -> Change {
    Change {
        kind: "factory_faults".into(),
        id,
        old,
        new,
    }
}

/// The row changes shared by fault assignment, fixing, reopening and sensor clears.
pub(crate) enum FaultUpdate {
    Technician(Option<i64>),
    Fix {
        note: Option<String>,
        user: i64,
        agent: Option<i64>,
    },
    Reopen,
    ClearBySensor(i64),
}

/// Applies one fault row update and records its audit change.
pub(crate) async fn update_fault(
    tx: &mut MutationTransaction<'_>,
    tenant: i64,
    company: i64,
    id: i64,
    old: Value,
    update: FaultUpdate,
) -> Result<()> {
    tx.mutate(move |c| {
        Box::pin(async move {
            let new: Value = match update {
                FaultUpdate::Technician(technician) => {
                    c.query_one(
                        "UPDATE factory_faults AS f SET technician_user_id=$4,version=version+1 \
                         WHERE tenant_id=$1 AND company_id=$2 AND id=$3 RETURNING to_jsonb(f) - 'request_fingerprint'",
                        &[&tenant, &company, &id, &technician],
                    )
                    .await?
                    .get(0)
                }
                FaultUpdate::Fix { note, user, agent } => {
                    c.query_one(
                        "UPDATE factory_faults AS f SET fixed_at=now(),fix_note=$4,fixed_by_user_id=$5,fixed_by_agent_id=$6,version=version+1 \
                         WHERE tenant_id=$1 AND company_id=$2 AND id=$3 RETURNING to_jsonb(f) - 'request_fingerprint'",
                        &[&tenant, &company, &id, &note, &user, &agent],
                    )
                    .await?
                    .get(0)
                }
                FaultUpdate::Reopen => {
                    c.query_one(
                        "UPDATE factory_faults AS f SET fixed_at=NULL,fix_note=NULL,fixed_by_user_id=NULL,fixed_by_agent_id=NULL,fixed_by_sensor_id=NULL,version=version+1 \
                         WHERE tenant_id=$1 AND company_id=$2 AND id=$3 RETURNING to_jsonb(f) - 'request_fingerprint'",
                        &[&tenant, &company, &id],
                    )
                    .await?
                    .get(0)
                }
                FaultUpdate::ClearBySensor(sensor) => {
                    c.query_one(
                        "UPDATE factory_faults AS f SET fixed_at=now(),fixed_by_sensor_id=$4,version=version+1 \
                         WHERE tenant_id=$1 AND company_id=$2 AND id=$3 RETURNING to_jsonb(f) - 'request_fingerprint'",
                        &[&tenant, &company, &id, &sensor],
                    )
                    .await?
                    .get(0)
                }
            };
            Ok(((), vec![change(id, old, new)]))
        })
    })
    .await?;
    Ok(())
}

/// A person acting as themselves, or an AI working for one.
pub(crate) fn person(scope: &Scope) -> Result<(i64, Option<i64>)> {
    if scope.impersonator().is_some() {
        return Err(Error::Fault(
            "Faults cannot be recorded while acting as someone else.",
        ));
    }
    if scope.principal().is_some() {
        return Err(Error::Access(DatabaseError::Forbidden));
    }
    Ok((scope.user(), scope.agent().map(|agent| agent.connection())))
}

fn bounded(text: &str, field: &'static str) -> Result<String> {
    let text = text.trim();
    if text.chars().count() > TEXT_LIMIT {
        return Err(Error::Invalid {
            field,
            message: "must be 2,000 characters or fewer",
        });
    }
    Ok(text.to_owned())
}

/// Run one facade write in its own audited transaction.
macro_rules! write_fault {
    ($self:ident, $db:ident, $scope:ident, $action:literal, |$tx:ident| $body:expr) => {{
        let client = $db.get_mut().await.map_err(DatabaseError::from)?;
        let mut $tx = $self
            .mutations
            .begin(client, $scope.mutation_context($action))
            .await?;
        let result = $body;
        match result {
            Ok(value) => {
                $tx.commit().await?;
                Ok(value)
            }
            Err(error) => {
                $tx.rollback().await?;
                Err(error)
            }
        }
    }};
}
pub(crate) use write_fault;

impl ProductionExecution {
    /// Faults of the companies where the caller sees the shop floor: open ones
    /// first, newest first.
    pub async fn list_faults(
        &self,
        db: &Db,
        scope: &Scope,
        companies: &[i64],
        filter: &FaultFilter,
    ) -> Result<FaultPage> {
        let client = db.get().await.map_err(DatabaseError::from)?;
        self.list_faults_on(&**client, scope, companies, filter)
            .await
    }

    pub(crate) async fn list_faults_on(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        companies: &[i64],
        filter: &FaultFilter,
    ) -> Result<FaultPage> {
        for company in companies {
            bilibi_company::authorize_work_target(client, scope, *company, FLOOR_VIEW).await?;
        }
        let status = match filter.status {
            FaultStatus::Open => "open",
            FaultStatus::Fixed => "fixed",
            FaultStatus::All => "all",
        };
        let search = filter
            .search
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_lowercase)
            .unwrap_or_default();
        let mine = filter.mine.then(|| scope.user());
        let companies = companies.to_vec();
        let matching = "f.tenant_id=$1 AND f.company_id=ANY($2) \
             AND ($3='all' OR ($3='open') = (f.fixed_at IS NULL)) \
             AND ($4='' OR strpos(lower(f.resource_code),$4)>0 OR strpos(lower(f.description),$4)>0) \
             AND ($5::bigint IS NULL OR f.technician_user_id=$5)";
        let total = client
            .query_one(
                &format!("SELECT count(*) FROM factory_faults f WHERE {matching}"),
                &[&scope.tenant(), &companies, &status, &search, &mine],
            )
            .await?
            .get(0);
        let limit = filter.limit.clamp(1, 100);
        let offset = filter.offset.max(0);
        let rows = client
            .query(
                &format!("{SELECT} WHERE {matching} ORDER BY (f.fixed_at IS NULL) DESC, f.opened_at DESC, f.id DESC LIMIT $6 OFFSET $7"),
                &[&scope.tenant(), &companies, &status, &search, &mine, &limit, &offset],
            )
            .await?;
        Ok(FaultPage {
            faults: rows.iter().map(fault).collect::<Result<_>>()?,
            total,
        })
    }

    pub async fn get_fault(&self, db: &Db, scope: &Scope, company: i64, id: i64) -> Result<Fault> {
        let client = db.get().await.map_err(DatabaseError::from)?;
        self.get_fault_on(&**client, scope, company, id).await
    }

    pub(crate) async fn get_fault_on(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        company: i64,
        id: i64,
    ) -> Result<Fault> {
        bilibi_company::authorize_work_target(client, scope, company, FLOOR_VIEW).await?;
        fetch(client, scope, company, id).await
    }

    /// The fault's company, when the caller's tenant holds it.
    pub async fn fault_company(&self, db: &Db, scope: &Scope, id: i64) -> Result<Option<i64>> {
        let client = db.get().await.map_err(DatabaseError::from)?;
        company_of(&**client, scope, id).await
    }

    /// Records that a resource has stopped and alerts its technician, or the
    /// production managers when it has none.
    pub async fn report_fault(
        &self,
        db: &mut Db,
        scope: &Scope,
        company: i64,
        input: &NewFault,
    ) -> Result<Fault> {
        write_fault!(
            self,
            db,
            scope,
            "factory.production_execution.report_fault",
            |tx| self.report_fault_on(&mut tx, scope, company, input).await
        )
    }

    pub(crate) async fn report_fault_on(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        company: i64,
        input: &NewFault,
    ) -> Result<Fault> {
        let (user, agent) = person(scope)?;
        capture::writable(tx.sql(), scope, company, FAULT_RECORD).await?;
        let description = bounded(&input.description, "description")?;
        let request = input.request_id.trim().to_owned();
        if request.is_empty() || request.len() > 240 {
            return Err(Error::Fault("Reload the page and try again."));
        }
        let fingerprint = capture::fingerprint(
            tx.sql(),
            "report_fault",
            input.resource_id,
            &json!({ "description": description }),
        )
        .await?;
        if let Some(row) = tx
            .sql()
            .query_opt(
                "SELECT id,request_fingerprint FROM factory_faults WHERE tenant_id=$1 AND company_id=$2 AND request_id=$3",
                &[&scope.tenant(), &company, &request],
            )
            .await?
        {
            if row.get::<_, Option<String>>(1).as_deref() != Some(fingerprint.as_str()) {
                return Err(Error::RequestIdConflict);
            }
            return fetch(tx.sql(), scope, company, row.get(0)).await;
        }
        let resource = self
            .product_definition
            .floor_resource_on(tx.sql(), scope, company, input.resource_id)
            .await?;
        if resource.retired {
            return Err(Error::Invalid {
                field: "resource_id",
                message: "is retired",
            });
        }
        let technician = available_technician(tx.sql(), scope, company, resource.id).await?;
        let tenant = scope.tenant();
        let (resource_id, code) = (resource.id, resource.code);
        let id = tx
            .mutate(move |c| {
                Box::pin(async move {
                    let row = c
                        .query_one(
                            "INSERT INTO factory_faults AS f(tenant_id,company_id,resource_id,resource_code,description,request_id,request_fingerprint,technician_user_id,reported_by_user_id,reported_by_agent_id) \
                             VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10) RETURNING id, to_jsonb(f) - 'request_fingerprint'",
                            &[&tenant, &company, &resource_id, &code, &description, &request, &fingerprint, &technician, &user, &agent],
                        )
                        .await?;
                    let id: i64 = row.get(0);
                    Ok((id, vec![change(id, json!({}), row.get(1))]))
                })
            })
            .await?;
        let opened = fetch(tx.sql(), scope, company, id).await?;
        fault_alerts::opened(&self.notices, tx, scope, &opened, Some(user)).await?;
        self.notify_faults_after_commit(tx, tenant);
        Ok(opened)
    }

    /// Closes an open fault, keeping what was done.
    pub async fn fix_fault(
        &self,
        db: &mut Db,
        scope: &Scope,
        company: i64,
        id: i64,
        version: i64,
        note: &str,
    ) -> Result<Fault> {
        write_fault!(
            self,
            db,
            scope,
            "factory.production_execution.fix_fault",
            |tx| self
                .fix_fault_on(&mut tx, scope, company, id, version, note)
                .await
        )
    }

    pub(crate) async fn fix_fault_on(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        company: i64,
        id: i64,
        version: i64,
        note: &str,
    ) -> Result<Fault> {
        let (user, agent) = person(scope)?;
        capture::writable(tx.sql(), scope, company, FAULT_RECORD).await?;
        let note = bounded(note, "note")?;
        let note = (!note.is_empty()).then_some(note);
        let old = snapshot(tx.sql(), scope, company, id).await?;
        if !old["fixed_at"].is_null() {
            return Err(Error::Fault("This fault is already fixed."));
        }
        if old["version"].as_i64() != Some(version) {
            return Err(Error::Access(DatabaseError::Conflict));
        }
        let tenant = scope.tenant();
        update_fault(
            tx,
            tenant,
            company,
            id,
            old,
            FaultUpdate::Fix { note, user, agent },
        )
        .await?;
        self.notify_faults_after_commit(tx, tenant);
        fetch(tx.sql(), scope, company, id).await
    }

    /// Opens a fixed fault again and alerts whoever is to fix it.
    pub async fn reopen_fault(
        &self,
        db: &mut Db,
        scope: &Scope,
        company: i64,
        id: i64,
        version: i64,
    ) -> Result<Fault> {
        write_fault!(
            self,
            db,
            scope,
            "factory.production_execution.reopen_fault",
            |tx| self
                .reopen_fault_on(&mut tx, scope, company, id, version)
                .await
        )
    }

    pub(crate) async fn reopen_fault_on(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        company: i64,
        id: i64,
        version: i64,
    ) -> Result<Fault> {
        let (user, _) = person(scope)?;
        capture::writable(tx.sql(), scope, company, FAULT_RECORD).await?;
        let old = snapshot(tx.sql(), scope, company, id).await?;
        if old["fixed_at"].is_null() {
            return Err(Error::Fault("This fault is already open."));
        }
        if old["version"].as_i64() != Some(version) {
            return Err(Error::Access(DatabaseError::Conflict));
        }
        let tenant = scope.tenant();
        update_fault(tx, tenant, company, id, old, FaultUpdate::Reopen).await?;
        let reopened = fetch(tx.sql(), scope, company, id).await?;
        fault_alerts::opened(&self.notices, tx, scope, &reopened, Some(user)).await?;
        self.notify_faults_after_commit(tx, tenant);
        Ok(reopened)
    }

    /// Sets who is to fix one fault and alerts them. A manager's choice for a
    /// resource that had no technician is kept for its next fault.
    pub async fn assign_fault(
        &self,
        db: &mut Db,
        scope: &Scope,
        company: i64,
        id: i64,
        version: i64,
        technician: Option<i64>,
    ) -> Result<Assignment> {
        write_fault!(
            self,
            db,
            scope,
            "factory.production_execution.assign_fault",
            |tx| self
                .assign_fault_on(&mut tx, scope, company, id, version, technician)
                .await
        )
    }

    pub(crate) async fn assign_fault_on(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        company: i64,
        id: i64,
        version: i64,
        technician: Option<i64>,
    ) -> Result<Assignment> {
        let (user, _) = person(scope)?;
        capture::writable(tx.sql(), scope, company, FAULT_RECORD).await?;
        let old = snapshot(tx.sql(), scope, company, id).await?;
        if old["version"].as_i64() != Some(version) {
            return Err(Error::Access(DatabaseError::Conflict));
        }
        if old["technician_user_id"].as_i64() == technician {
            return Ok(Assignment {
                fault: fetch(tx.sql(), scope, company, id).await?,
                remembered: false,
            });
        }
        if let Some(technician) = technician {
            require_technician(tx.sql(), scope, company, technician).await?;
        }
        let tenant = scope.tenant();
        update_fault(
            tx,
            tenant,
            company,
            id,
            old,
            FaultUpdate::Technician(technician),
        )
        .await?;
        let assigned = fetch(tx.sql(), scope, company, id).await?;
        let mut remembered = false;
        if let (Some(resource), Some(technician)) = (assigned.resource_id, technician) {
            if available_technician(tx.sql(), scope, company, resource)
                .await?
                .is_none()
                && bilibi_company::authorize_work_target(tx.sql(), scope, company, MANAGE)
                    .await
                    .is_ok()
            {
                save_technician(
                    tx,
                    scope,
                    company,
                    resource,
                    &assigned.resource_code,
                    Some(technician),
                )
                .await?;
                remembered = true;
            }
        }
        if assigned.is_open() {
            fault_alerts::assigned(&self.notices, tx, scope, &assigned, user).await?;
        }
        self.notify_faults_after_commit(tx, tenant);
        Ok(Assignment {
            fault: assigned,
            remembered,
        })
    }
}
