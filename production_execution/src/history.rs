//! The History of Production Execution's pages (Platform `base/authz`,
//! "History of a page"): what each page changes in place, shown to whoever the
//! page's own writes would admit. The host mounts the control; no page draws one.
//!
//! The sales-order panel and the open-faults widget have none: they are not
//! pages, and each row they show opens a page that has History.
use crate::{
    contributions::{
        COMPLETE, FAULT_RECORD, FLOOR_VIEW, LABOUR_MANAGE, LABOUR_RECORD, MANAGE,
        MEASUREMENT_CORRECT, MEASUREMENT_RECORD, VIEW, WASTAGE_CORRECT, WASTAGE_RECORD,
    },
    PAGES,
};
use bilibi_authz::history::{Editors, HistoryOwner, Reader, RecordEditors, Shows, Trail, TrailSet};
use bilibi_company::WriteError;
use bilibi_database::{Db, Error, Result};
use bilibi_tenancy::{ProofFuture, Scope};
use std::collections::BTreeMap;

/// Recording an operation also posts stock.
const PRODUCTION_POST: &str = "factory.inventory.production.post";
/// How many records of a kind head their changes. A History lists the latest
/// 50 changes.
const RECENT: i64 = 50;

macro_rules! history {
    ($operation:literal, $owner:expr, [$($query:literal),*]) => {
        bilibi_authz::page_history!(
            "factory/production_execution",
            PAGES,
            [$operation],
            Shows::Owner {
                owner: $owner,
                query: &[$($query),*],
            }
        );
    };
}

history!("order", &Page::Order, []);
history!("floor", &Page::Floor, ["order"]);
history!("faults", &Page::FaultSetup, ["company"]);
history!("wastage-reasons", &Page::WastageReasons, []);
history!("labour-roles", &Page::LabourRoles, []);
history!("measurement-types", &Page::MeasurementTypes, []);
bilibi_authz::page_history!(
    "factory/production_execution",
    PAGES,
    ["fault"],
    Shows::Record {
        kinds: &["factory_faults"],
        id: "id",
        editors: Editors::Owner(&Faults),
    }
);
bilibi_authz::page_history!(
    "factory/production_execution",
    PAGES,
    ["orders"],
    Shows::None("This list only adds orders; each row opens an order that has History.")
);

/// Whether the reader holds every one of `keys` with a desk at `company`.
async fn holds(db: &Db, scope: &Scope, company: i64, keys: &[&str]) -> Result<bool> {
    let client = db.get().await?;
    for key in keys {
        let held = bilibi_company::work_companies(&**client, scope, &[key]).await?;
        if !held.iter().any(|held| held.id.get() == company) {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Whether `company` still takes writes, as every page write requires.
async fn open(db: &Db, scope: &Scope, company: i64) -> Result<bool> {
    let client = db.get().await?;
    match bilibi_company::require_writable(&**client, scope, company, false).await {
        Ok(_) => Ok(true),
        Err(WriteError::Access(error)) if !matches!(error, Error::Forbidden | Error::NotFound) => {
            Err(error)
        }
        Err(_) => Ok(false),
    }
}

/// The company of the record `id`, in the reader's tenant.
async fn company_of(db: &Db, scope: &Scope, table: &str, id: i64) -> Result<Option<i64>> {
    let client = db.get().await?;
    Ok(client
        .query_opt(
            &format!("SELECT company_id FROM {table} WHERE tenant_id=$1 AND id=$2"),
            &[&scope.tenant(), &id],
        )
        .await?
        .map(|row| row.get(0)))
}

/// Who may fix, reopen or assign a fault.
struct Faults;
impl RecordEditors for Faults {
    fn may_edit<'a>(&'a self, db: &'a Db, scope: &'a Scope, id: &'a str) -> ProofFuture<'a, bool> {
        Box::pin(async move {
            let Ok(id) = id.parse() else {
                return Ok(false);
            };
            let Some(company) = company_of(db, scope, "factory_faults", id).await? else {
                return Ok(false);
            };
            Ok(open(db, scope, company).await?
                && holds(db, scope, company, &[FLOOR_VIEW, FAULT_RECORD]).await?)
        })
    }
}

enum Page {
    Order,
    Floor,
    FaultSetup,
    WastageReasons,
    LabourRoles,
    MeasurementTypes,
}

impl HistoryOwner for Page {
    fn trail<'a>(
        &'a self,
        db: &'a Db,
        scope: &'a Scope,
        address: &'a BTreeMap<String, String>,
        reader: Reader,
    ) -> ProofFuture<'a, Option<Trail>> {
        Box::pin(async move {
            match self {
                Self::Order => order(db, scope, address, reader).await,
                Self::Floor => floor(db, scope, address, reader).await,
                Self::FaultSetup => fault_setup(db, scope, address, reader).await,
                Self::WastageReasons => {
                    codes(
                        db,
                        scope,
                        reader,
                        "factory_wastage_reasons",
                        "Wastage reason",
                    )
                    .await
                }
                Self::LabourRoles => {
                    codes(db, scope, reader, "factory_labour_roles", "Labour role").await
                }
                Self::MeasurementTypes => {
                    codes(
                        db,
                        scope,
                        reader,
                        "factory_measurement_types",
                        "Measurement type",
                    )
                    .await
                }
            }
        })
    }
}

/// A code list of the desk's company.
async fn codes(
    db: &Db,
    scope: &Scope,
    reader: Reader,
    kind: &str,
    title: &str,
) -> Result<Option<Trail>> {
    let Some(company) = scope.current_company().map(|id| id.get()) else {
        return Ok(None);
    };
    if reader == Reader::Editor
        && !(open(db, scope, company).await? && holds(db, scope, company, &[VIEW, MANAGE]).await?)
    {
        return Ok(None);
    }
    Ok(Trail::sets(vec![
        TrailSet::new(kind, title, &["code"]).holding("company_id", company)
    ]))
}

/// The company whose sensors and line technicians the Faults page sets up: the
/// one the address names, else the desk or the only one, else the first, as the
/// page picks it.
async fn fault_setup(
    db: &Db,
    scope: &Scope,
    address: &BTreeMap<String, String>,
    reader: Reader,
) -> Result<Option<Trail>> {
    let companies = floor_companies(db, scope).await?;
    let desk = scope.current_company().map(|id| id.get());
    let Some(company) = address
        .get("company")
        .and_then(|id| id.parse().ok())
        .filter(|id| companies.contains(id))
        .or_else(|| desk.filter(|id| companies.contains(id)))
        .or_else(|| companies.first().copied())
    else {
        return Ok(None);
    };
    if reader == Reader::Editor
        && !(open(db, scope, company).await?
            && holds(db, scope, company, &[FLOOR_VIEW, MANAGE]).await?)
    {
        return Ok(None);
    }
    let mut sets = vec![
        TrailSet::new("factory_fault_sensors", "Sensor", &["name"]).holding("company_id", company),
        TrailSet::new(
            "factory_fault_technicians",
            "Line technician",
            &["resource_code"],
        )
        .holding("company_id", company)
        .overriding(),
    ];
    // Changes saved before they named a company are found by the resource.
    let client = db.get().await?;
    sets.extend(
        client
            .query(
                "SELECT resource_id FROM factory_fault_technicians
                 WHERE tenant_id=$1 AND company_id=$2",
                &[&scope.tenant(), &company],
            )
            .await?
            .iter()
            .map(|row| {
                TrailSet::new("factory_fault_technicians", "Line technician", &[])
                    .of(row.get::<_, i64>(0))
                    .overriding()
            }),
    );
    Ok(Trail::sets(sets))
}

/// The fields of a capture that say nothing to a reader: bookkeeping, and
/// references History cannot name.
const CAPTURE_HIDDEN: &[&str] = &[
    "company_id",
    "execution_id",
    "corrects_id",
    "identity_id",
    "item_id",
    "location_id",
    "unit_id",
    "reason_id",
    "role_id",
    "measurement_type_id",
    "request_id",
    "request_fingerprint",
    "inventory_transaction_id",
    "source_entry_id",
    "recorded_by_type",
    "recorded_by_id",
    "recorded_by_acting_for_user_id",
    "stopped_by_type",
    "stopped_by_id",
    "stopped_by_acting_for_user_id",
    "inserted_at",
];

/// One kind of capture an order's pages correct, and who may edit it.
struct Capture {
    table: &'static str,
    correction: &'static str,
    keys: [&'static str; 2],
}
const WASTAGE: Capture = Capture {
    table: "factory_wastage_records",
    correction: "Wastage correction",
    keys: [WASTAGE_RECORD, WASTAGE_CORRECT],
};
const MEASUREMENTS: Capture = Capture {
    table: "factory_measurements",
    correction: "Measurement correction",
    keys: [MEASUREMENT_RECORD, MEASUREMENT_CORRECT],
};
const LABOUR: Capture = Capture {
    table: "factory_labour_entries",
    correction: "Labour correction",
    keys: [LABOUR_RECORD, LABOUR_MANAGE],
};

/// The corrections of one order's captures, for a reader who may edit them. A
/// correction is a new row that replaces one: a change, not only a record made.
async fn corrections(
    db: &Db,
    scope: &Scope,
    reader: Reader,
    company: i64,
    order: i64,
    capture: &Capture,
) -> Result<Option<Vec<TrailSet>>> {
    if reader == Reader::Editor
        && !(open(db, scope, company).await?
            && (holds(db, scope, company, &[FLOOR_VIEW, capture.keys[0]]).await?
                || holds(db, scope, company, &[FLOOR_VIEW, capture.keys[1]]).await?))
    {
        return Ok(None);
    }
    let client = db.get().await?;
    let sql = format!(
        "SELECT id FROM {} WHERE tenant_id=$1 AND company_id=$2 AND order_id=$3
           AND corrects_id IS NOT NULL ORDER BY id DESC LIMIT $4",
        capture.table
    );
    Ok(Some(
        client
            .query(&sql, &[&scope.tenant(), &company, &order, &RECENT])
            .await?
            .iter()
            .map(|row| {
                TrailSet::new(capture.table, capture.correction, &[])
                    .of(row.get::<_, i64>(0))
                    .holding("order_id", order)
                    .overriding()
            })
            .collect(),
    ))
}

/// An order's labour: the corrections, then the entries clocked out. The
/// corrections head their own entries, so they come first.
async fn labour(
    db: &Db,
    scope: &Scope,
    reader: Reader,
    company: i64,
    order: i64,
) -> Result<Vec<TrailSet>> {
    let Some(mut sets) = corrections(db, scope, reader, company, order, &LABOUR).await? else {
        return Ok(Vec::new());
    };
    sets.push(TrailSet::new(LABOUR.table, "Labour entry", &[]).holding("order_id", order));
    Ok(sets)
}

/// What an order's page changes: the order itself, by release, start, end,
/// acceptance or recording an operation, and the time clocked on it.
async fn order(
    db: &Db,
    scope: &Scope,
    address: &BTreeMap<String, String>,
    reader: Reader,
) -> Result<Option<Trail>> {
    let Some(order) = address.get("id").and_then(|id| id.parse::<i64>().ok()) else {
        return Ok(None);
    };
    let Some(company) = company_of(db, scope, "factory_production_orders", order).await? else {
        return Ok(None);
    };
    let edits_order = reader == Reader::Auditor
        || (open(db, scope, company).await?
            && (holds(db, scope, company, &[FLOOR_VIEW, MANAGE]).await?
                || holds(db, scope, company, &[FLOOR_VIEW, COMPLETE, PRODUCTION_POST]).await?));
    let mut sets = Vec::new();
    if edits_order {
        sets.push(TrailSet::new("factory_production_orders", "Order", &[]).of(order));
    }
    sets.extend(labour(db, scope, reader, company, order).await?);
    Ok(Trail::sets(sets).map(|trail| trail.hiding(CAPTURE_HIDDEN)))
}

/// What the Shop floor changes on the order the address has open: corrections,
/// and labour entries that were clocked out.
async fn floor(
    db: &Db,
    scope: &Scope,
    address: &BTreeMap<String, String>,
    reader: Reader,
) -> Result<Option<Trail>> {
    let Some(order) = address.get("order").and_then(|id| id.parse::<i64>().ok()) else {
        return Ok(None);
    };
    let Some(company) = company_of(db, scope, "factory_production_orders", order).await? else {
        return Ok(None);
    };
    // The floor works in one company: the desk, or the only one.
    let companies = floor_companies(db, scope).await?;
    let desk = scope.current_company().map(|id| id.get());
    let working = desk
        .filter(|id| companies.contains(id))
        .or_else(|| (companies.len() == 1).then(|| companies[0]));
    if working != Some(company) {
        return Ok(None);
    }
    let mut sets = Vec::new();
    for capture in [&WASTAGE, &MEASUREMENTS] {
        sets.extend(
            corrections(db, scope, reader, company, order, capture)
                .await?
                .unwrap_or_default(),
        );
    }
    sets.extend(labour(db, scope, reader, company, order).await?);
    Ok(Trail::sets(sets).map(|trail| trail.hiding(CAPTURE_HIDDEN)))
}

/// The companies whose floor the reader reaches.
async fn floor_companies(db: &Db, scope: &Scope) -> Result<Vec<i64>> {
    let client = db.get().await?;
    Ok(
        bilibi_company::work_companies(&**client, scope, &[FLOOR_VIEW])
            .await?
            .into_iter()
            .map(|company| company.id.get())
            .collect(),
    )
}
