//! What the fault list, the fault page and the Home panel share: names, the
//! reader's clock and how a fault is worded.
use super::shared as s;
use crate::Fault;
use bilibi_database::{Db, Error, Result};
use bilibi_datetime::{DisplayContext, DisplayPolicy};
use bilibi_factory_product_definition::ProductDefinition;
use bilibi_locale::Locales;
use bilibi_principal_directory::{PrincipalDirectory, PrincipalKind, PrincipalRef, Query};
use bilibi_tenancy::Scope;
use bilibi_ui::{BadgeKind, Html};
use std::collections::HashMap;

pub(super) async fn display(
    policy: &DisplayPolicy,
    locales: &Locales,
    db: &Db,
    scope: &Scope,
) -> Result<DisplayContext> {
    let client = db.get().await?;
    let locale = locales.resolve(&**client, scope, None).await?.locale;
    policy
        .display(&**client, scope, scope.current_company(), locale)
        .await
}

/// Account names for the given IDs.
pub(super) async fn people(
    directory: &PrincipalDirectory,
    db: &Db,
    scope: &Scope,
    mut ids: Vec<i64>,
) -> Result<HashMap<i64, String>> {
    ids.retain(|id| *id > 0);
    ids.sort_unstable();
    ids.dedup();
    let principals: Vec<PrincipalRef> = ids
        .iter()
        .filter_map(|id| PrincipalRef::new(PrincipalKind::User, *id).ok())
        .collect();
    if principals.is_empty() {
        return Ok(HashMap::new());
    }
    let client = db.get().await?;
    let ranked = directory
        .rank(&**client, scope, &principals, &Query::default())
        .await
        .map_err(|_| Error::Internal)?;
    let mut names = HashMap::new();
    for (id, principal) in ids.iter().zip(principals) {
        names.insert(*id, ranked.label(principal));
    }
    Ok(names)
}

/// The names of the resources the faults are on, by resource ID.
pub(super) async fn resources(
    definitions: &ProductDefinition,
    db: &Db,
    scope: &Scope,
    faults: &[Fault],
) -> Result<HashMap<i64, String>> {
    let mut by_company: HashMap<i64, Vec<i64>> = HashMap::new();
    for fault in faults {
        if let Some(resource) = fault.resource_id {
            by_company
                .entry(fault.company_id)
                .or_default()
                .push(resource);
        }
    }
    let mut names = HashMap::new();
    for (company, ids) in by_company {
        for resource in definitions
            .list_resources_by_ids(db, scope, company, &ids)
            .await
            .map_err(|error| match error {
                bilibi_factory_product_definition::Error::Access(error) => error,
                _ => Error::Internal,
            })?
        {
            names.insert(resource.id, resource.name);
        }
    }
    Ok(names)
}

/// "L6 · Line 6", or the code a sensor sent that no resource has.
pub(super) fn resource_title(fault: &Fault, names: &HashMap<i64, String>) -> String {
    match fault.resource_id.and_then(|id| names.get(&id)) {
        Some(name) => format!("{} · {name}", fault.resource_code),
        None if fault.resource_id.is_none() => format!("{} (unknown code)", fault.resource_code),
        None => fault.resource_code.clone(),
    }
}

pub(super) fn problem(fault: &Fault) -> &str {
    if fault.description.is_empty() {
        "Stopped"
    } else {
        &fault.description
    }
}

pub(super) fn status_badge(fault: &Fault) -> Html {
    if fault.is_open() {
        bilibi_ui::status_badge(BadgeKind::Danger, "Open")
    } else {
        bilibi_ui::status_badge(BadgeKind::Success, "Fixed")
    }
}

/// The sensor's name, or the person's.
pub(super) fn reporter(fault: &Fault, names: &HashMap<i64, String>) -> String {
    match (&fault.sensor_name, fault.reported_by_user_id) {
        (Some(sensor), _) => format!("Sensor: {sensor}"),
        (None, Some(user)) => names.get(&user).cloned().unwrap_or_default(),
        (None, None) => String::new(),
    }
}

pub(super) fn technician(fault: &Fault, names: &HashMap<i64, String>) -> String {
    fault
        .technician_user_id
        .and_then(|id| names.get(&id).cloned())
        .unwrap_or_else(|| "Unassigned".into())
}

/// A link to the fault's page, shown as its resource.
pub(super) fn link(fault: &Fault, label: &str, framed: bool) -> Result<Html> {
    let id = fault.id.to_string();
    let href = format!("/factory/faults/{id}");
    s::render(bilibi_ui::RecordLink {
        workspace: framed,
        kind: crate::records::FAULT_RECORD_KIND,
        record_id: &id,
        href: &href,
        class: "font-medium text-link hover:underline",
        body: Html::text(label),
    })
}
