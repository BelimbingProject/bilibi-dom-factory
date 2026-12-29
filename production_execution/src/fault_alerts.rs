//! Who hears about a line fault: the resource's technician, or the production
//! managers while nobody can take it. The same faults are the technician's
//! To do until they are fixed.
use crate::{
    contributions::{FLOOR_VIEW, MANAGE},
    fault_technicians,
    faults::Fault,
    Result,
};
use bilibi_database::{Db, Error as DatabaseError, MutationTransaction};
use bilibi_notifications::{
    Notice, NotificationBoundary, TodoBatch, TodoFuture, TodoItem, TodoQuery, TodoRole, TodoSource,
    TodoStep,
};
use bilibi_tenancy::Scope;
use bilibi_user::UserService;
use serde_json::json;
use std::time::SystemTime;
use tokio_postgres::GenericClient;

const KIND: &str = "factory.fault";
const HOLDERS: i64 = 200;
const TITLE_LIMIT: usize = 200;
const TODO_ROWS: i64 = 10;
const TODO_COUNT: i64 = 99;

/// "L6 stopped: Gearbox jammed".
pub(crate) fn headline(code: &str, description: &str) -> String {
    let text = if description.is_empty() {
        format!("{code} stopped")
    } else {
        format!("{code} stopped: {}", description.replace('\n', " "))
    };
    if text.chars().count() <= TITLE_LIMIT {
        return text;
    }
    let cut: String = text.chars().take(TITLE_LIMIT - 1).collect();
    format!("{}…", cut.trim_end())
}

fn notice(fault: &Fault, body: &str) -> Notice {
    Notice::new(headline(&fault.resource_code, &fault.description))
        .kind(KIND)
        .body(body)
        .url(format!("/factory/faults/{}", fault.id))
}

async fn managers(
    c: &(impl GenericClient + Sync),
    scope: &Scope,
    company: i64,
) -> Result<Vec<i64>> {
    let mut found = Vec::new();
    for user in bilibi_authz::holders(c, scope.tenant(), MANAGE, HOLDERS).await? {
        match UserService::assignable_in_company_on(c, scope, company, user).await {
            Ok(()) => {}
            Err(DatabaseError::NotFound) => continue,
            Err(error) => return Err(error.into()),
        }
        if bilibi_authz::effective_capabilities_in_company(c, scope, user, Some(company))
            .await?
            .allowed
            .contains(MANAGE)
        {
            found.push(user);
        }
    }
    Ok(found)
}

/// A fault opened or opened again. `actor` is not told what they just did.
pub(crate) async fn opened(
    notices: &NotificationBoundary,
    tx: &mut MutationTransaction<'_>,
    scope: &Scope,
    fault: &Fault,
    actor: Option<i64>,
) -> Result<()> {
    let technician = match fault.technician_user_id {
        Some(user)
            if fault_technicians::can_fix(tx.sql(), scope, fault.company_id, user).await? =>
        {
            Some(user)
        }
        _ => None,
    };
    let (mut recipients, body) = match technician {
        Some(user) => (vec![user], ""),
        None => (
            managers(tx.sql(), scope, fault.company_id).await?,
            if fault.resource_id.is_none() {
                "No resource has this code. Open the fault to choose who fixes it."
            } else {
                "Nobody is assigned. Open the fault to choose a technician."
            },
        ),
    };
    recipients.retain(|user| Some(*user) != actor);
    if !recipients.is_empty() {
        notices
            .notify(tx, scope, &recipients, &notice(fault, body))
            .await?;
    }
    Ok(())
}

/// The technician of an open fault changed.
pub(crate) async fn assigned(
    notices: &NotificationBoundary,
    tx: &mut MutationTransaction<'_>,
    scope: &Scope,
    fault: &Fault,
    actor: i64,
) -> Result<()> {
    let Some(user) = fault.technician_user_id.filter(|user| *user != actor) else {
        return Ok(());
    };
    notices
        .notify(tx, scope, &[user], &notice(fault, "You are to fix this."))
        .await?;
    Ok(())
}

/// The bell's To do: open faults the reader is to fix, oldest first.
pub(crate) struct Todos;

impl TodoSource for Todos {
    fn key(&self) -> &'static str {
        "factory.faults"
    }
    fn role(&self) -> TodoRole {
        TodoRole::Do
    }
    fn label(&self) -> &'static str {
        "Line faults"
    }
    fn read<'a>(&'a self, db: &'a mut Db, scope: &'a Scope, query: TodoQuery) -> TodoFuture<'a> {
        Box::pin(async move {
            let client = db.get().await?;
            let companies: Vec<i64> =
                bilibi_company::work_companies(&**client, scope, &[FLOOR_VIEW])
                    .await?
                    .into_iter()
                    .map(|company| company.id.get())
                    .filter(|id| query.company_id.is_none_or(|wanted| wanted == *id))
                    .collect();
            let since = query.since.map(SystemTime::from);
            let rows = client
                .query(
                    "SELECT id,company_id,resource_code::text,description::text,opened_at,version,count(*) OVER() \
                     FROM factory_faults WHERE tenant_id=$1 AND company_id=ANY($2) AND technician_user_id=$3 \
                     AND fixed_at IS NULL AND ($4::timestamptz IS NULL OR opened_at >= $4) \
                     ORDER BY opened_at,id LIMIT $5",
                    &[&scope.tenant(), &companies, &scope.user(), &since, &TODO_ROWS],
                )
                .await?;
            let count: i64 = rows.first().map_or(0, |row| row.get(6));
            let mut batch = TodoBatch {
                count: count.min(TODO_COUNT) as usize,
                more: count > TODO_COUNT,
                see_all: Some("/factory/faults?mine=1".into()),
                ..Default::default()
            };
            if query.counts_only {
                batch.see_all = None;
                return Ok(batch);
            }
            for row in &rows {
                let id: i64 = row.get(0);
                let company: i64 = row.get(1);
                let code: String = row.get(2);
                let description: String = row.get(3);
                batch.items.push(TodoItem {
                    title: headline(&code, &description),
                    url: format!("/factory/faults/{id}"),
                    record_kind: crate::records::FAULT_RECORD_KIND.into(),
                    record_id: id.to_string(),
                    company_id: Some(company),
                    reason: "Assigned to you".into(),
                    amount: None,
                    due_at: None,
                    since: jiff::Timestamp::try_from(row.get::<_, SystemTime>(4))
                        .map_err(|_| DatabaseError::Invalid)?,
                    next: Some(TodoStep {
                        operation: "factory.production_execution.fault.fix",
                        input: json!({"company_id": company, "fault_id": id, "version": row.get::<_, i64>(5)}),
                    }),
                });
            }
            Ok(batch)
        })
    }
}
