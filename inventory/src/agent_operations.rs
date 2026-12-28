//! The Inventory operations agents may call, each a thin adapter over this
//! module's own code with the sealed scope the registry proved. Locations,
//! receipts, transfers, consumption and corrections have no page in the
//! reference, so these operations are their production reach; the stock
//! position, transaction and genealogy reads join them.
//!
//! Reads call the facade. A write is a reviewed safe write: its preview runs
//! the real posting inside a transaction of its own and rolls it back, so the
//! review shows exactly what the commit will decide (every refusal, the
//! converted native quantities, the stock before and after) without a write,
//! a generated ID or a timestamp that would differ at commit; its commit
//! posts inside the plan's audited transaction. Production postings are
//! deliberately absent: they need a registered `PostingAuthority`, which an
//! agent cannot supply, so context and corrections that need one are refused
//! as `Unregistered posting authority`.
use crate::{
    access,
    agent_valuation::instant,
    contributions::{CONFIGURATION_MANAGE, CONFIGURATION_VIEW},
    ledger::{self, MaterialTransaction},
    ledger_request::TransactionKind,
    locations, Balance, Entry, Error, Identity, Inventory, Location, NewLocation, PostingRequest,
    StockLine, StockPosition, Trace, Unit,
};
use bilibi_agent_api::{
    json::{Data, Output},
    Channels, Definitions, Guide, Handler, Operation, OperationClient, OperationFuture,
    ReadHandler, WriteHandler, DEFINITIONS,
};
use bilibi_database::MutationTransaction;
use bilibi_module_registry::{Contribution, Provenance};
use bilibi_tenancy::Scope;
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, OnceLock},
    time::SystemTime,
};

type Refusal = bilibi_agent_api::Error;
type Outcome<T> = Result<T, Refusal>;

/// Handlers are static; the facade they call is bound once by the
/// `factory/inventory.inventory` service factory. An unbound handler refuses.
static BOUND: OnceLock<Arc<Inventory>> = OnceLock::new();
pub(crate) fn bind(inventory: Arc<Inventory>) -> bilibi_module_registry::Result<()> {
    BOUND.set(inventory).map_err(|_| {
        bilibi_module_registry::RegistryError::Service("duplicate inventory agent binding".into())
    })
}
pub(crate) fn inventory() -> Outcome<&'static Arc<Inventory>> {
    BOUND
        .get()
        .ok_or(Refusal::Backend(bilibi_database::Error::Internal))
}

/// An access failure keeps its kind (the plan reports a denial as a missing
/// capability); every refusal that is the input's own is an invalid input
/// carrying the text a person sees, under the field it concerns.
pub(crate) fn refuse(error: Error) -> Refusal {
    let text = error.to_string();
    match error {
        Error::Access(error) => Refusal::Backend(error),
        Error::Invalid(errors) => {
            let mut fields: BTreeMap<String, Vec<String>> = BTreeMap::new();
            for error in errors {
                fields
                    .entry(error.field.to_owned())
                    .or_default()
                    .push(error.message);
            }
            Refusal::InvalidInput(fields)
        }
        Error::CompanyNotFound | Error::CompanyArchived => {
            bilibi_agent_api::invalid("company_id", text)
        }
        Error::RequestIdConflict => bilibi_agent_api::invalid("request_id", text),
        Error::TransactionNotFound => bilibi_agent_api::invalid("transaction_id", text),
        Error::TransactionEntryNotFound | Error::InvalidCostBasisTarget => {
            bilibi_agent_api::invalid("transaction_entry_id", text)
        }
        Error::ClosingPreviewChanged => bilibi_agent_api::invalid("preview_digest", text),
        Error::ClosingNotFound => bilibi_agent_api::invalid("closing_id", text),
        Error::TransformOutputCostRequired => bilibi_agent_api::invalid("outputs", text),
        Error::CorrectionCostRequired => bilibi_agent_api::invalid("lines", text),
        Error::PeriodClosed(_) => bilibi_agent_api::invalid("effective_at", text),
        Error::PriorPeriodOpen(_)
        | Error::PriorPeriodNeedsRecalculation(_)
        | Error::PeriodAlreadyClosed(_)
        | Error::FuturePeriod(_) => bilibi_agent_api::invalid("period_month", text),
        _ => bilibi_agent_api::invalid("request", text),
    }
}

pub(crate) fn integer(input: &Value, field: &str) -> Outcome<i64> {
    input[field]
        .as_i64()
        .filter(|value| *value > 0)
        .ok_or_else(|| bilibi_agent_api::invalid(field, "must be a positive integer"))
}
pub(crate) fn optional(input: &Value, field: &str) -> Outcome<Option<i64>> {
    match &input[field] {
        Value::Null => Ok(None),
        _ => integer(input, field).map(Some),
    }
}
pub(crate) fn limit(input: &Value) -> Outcome<Option<i64>> {
    optional(input, "limit")
}
pub(crate) fn offset(input: &Value) -> Outcome<i64> {
    match &input["offset"] {
        Value::Null => Ok(0),
        value => value
            .as_i64()
            .filter(|n| *n >= 0)
            .ok_or_else(|| bilibi_agent_api::invalid("offset", "must be zero or greater")),
    }
}

pub(crate) fn unit_json(unit: &Unit) -> Value {
    json!({"id":unit.id,"code":unit.code,"name":unit.name,"retired":unit.retired})
}
pub(crate) fn location_json(location: &Location) -> Value {
    json!({"id":location.id,"code":location.code,"name":location.name,"cost_center":location.cost_center})
}
fn entry_json(entry: &Entry) -> Value {
    json!({
        "id":entry.id,"role":entry.role,"item_id":entry.item_id,"location_id":entry.location_id,
        "native_quantity":entry.native_quantity,"native_unit_id":entry.native_unit_id,
        "recorded_quantity":entry.recorded_quantity.map(|quantity| quantity.normalize().to_string()),
        "recorded_unit_id":entry.recorded_unit_id,"conversion_id":entry.conversion_id,
        "conversion_version":entry.conversion_version,
        "observation":entry.observation.map(crate::Observation::name),
        "identity_id":entry.identity_id,"evidence":entry.evidence,
        "output_role":entry.output_role,"reconciliation_basis":entry.reconciliation_basis,
        "unit_cost":entry.unit_cost,"extended_cost":entry.extended_cost,"currency_code":entry.currency_code,
    })
}
fn transaction_json(transaction: &MaterialTransaction) -> Value {
    json!({
        "id":transaction.id,"company_id":transaction.company_id,"kind":transaction.kind,
        "request_id":transaction.request_id,"actor_type":transaction.actor_type,
        "actor_id":transaction.actor_id,"evidence":transaction.evidence,
        "receipt_measurement":transaction.receipt_measurement,"reason":transaction.reason,
        "corrects_transaction_id":transaction.corrects_transaction_id,
        "posting_authority":transaction.posting_authority,
        "effective_at":instant(transaction.effective_at),
        "recorded_at":instant(transaction.recorded_at),
        "context":transaction.context,
        "entries":transaction.entries.iter().map(entry_json).collect::<Vec<_>>(),
        "genealogy":transaction.genealogy.iter().map(|link| json!({"input_entry_id":link.input_entry_id,"output_entry_id":link.output_entry_id})).collect::<Vec<_>>(),
    })
}
fn position_json(position: &StockPosition) -> Value {
    json!({"item_id":position.item_id,"location_id":position.location_id,"quantity":position.quantity,"unit":unit_json(&position.unit)})
}
pub(crate) fn identity_json(identity: &Identity) -> Value {
    json!({"id":identity.id,"item_id":identity.item_id,"kind":identity.kind,"code":identity.code,"source_transaction_id":identity.source_transaction_id,"dimensions":identity.dimensions})
}
fn trace_json(trace: &Trace) -> Value {
    json!({
        "root":identity_json(&trace.root),
        "identities":trace.identities.iter().map(identity_json).collect::<Vec<_>>(),
        "links":trace.links.iter().map(|link| json!({"input_identity_id":link.input_identity_id,"output_identity_id":link.output_identity_id,"transaction_id":link.transaction_id})).collect::<Vec<_>>(),
        "receipts":trace.receipts.iter().map(transaction_json).collect::<Vec<_>>(),
    })
}
fn balance_json(balance: &Balance) -> Value {
    json!({
        "transaction_id":balance.transaction_id,
        "per_unit":balance.per_unit.iter().map(|group| json!({"unit":unit_json(&group.unit),"input":group.input,"output":group.output,"difference":group.difference,"variance":group.variance})).collect::<Vec<_>>(),
        "cross_unit":balance.cross_unit.iter().map(|group| json!({"unit":unit_json(&group.unit),"input":group.input,"output":group.output,"difference":group.difference,"conversions":group.conversions.iter().map(|c| json!({"item_id":c.item_id,"conversion_id":c.conversion_id,"version":c.version,"factor":c.factor.normalize().to_string()})).collect::<Vec<_>>()})).collect::<Vec<_>>(),
        "correction_transaction_ids":balance.correction_transaction_ids,
    })
}

enum Read {
    LocationList,
    LocationGet,
    DeliveryShortages,
    StockPosition,
    TransactionList,
    TransactionGet,
    TransactionCorrections,
    TransactionBalance,
    IdentityGet,
    IdentityPositions,
    IdentityTrace,
    IdentityDraws,
}
impl ReadHandler for Read {
    fn owner(&self) -> &'static str {
        "factory/inventory"
    }
    fn call<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let inventory = inventory()?;
            let connection = client.sql_client().await?;
            let company = integer(input, "company_id")?;
            let transactions = |all: Vec<MaterialTransaction>| {
                Value::Array(all.iter().map(transaction_json).collect())
            };
            let value = match self {
                Self::LocationList => Value::Array(
                    inventory
                        .list_locations_on(connection, scope, company, limit(input)?)
                        .await
                        .map_err(refuse)?
                        .iter()
                        .map(location_json)
                        .collect(),
                ),
                Self::LocationGet => location_json(
                    &inventory
                        .get_location_on(connection, scope, company, integer(input, "location_id")?)
                        .await
                        .map_err(refuse)?,
                ),
                Self::DeliveryShortages => {
                    let (rows,total) = inventory.delivery_shortages(connection, scope, company,
                        crate::limit(limit(input)?).map_err(refuse)?, offset(input)?).await.map_err(refuse)?;
                    json!({"rows":rows,"total":total})
                }
                Self::StockPosition => position_json(
                    &inventory
                        .get_stock_position_on(
                            connection, scope,
                            company,
                            integer(input, "item_id")?,
                            integer(input, "location_id")?,
                        )
                        .await
                        .map_err(refuse)?,
                ),
                Self::TransactionList => {
                    let search = bilibi_agent_api::optional_text_field(input, "search").unwrap_or_default();
                    let off = offset(input)?;
                    let lim = limit(input)?.unwrap_or(100);
                    let kind = bilibi_agent_api::optional_text_field(input, "kind");
                    let item = optional(input, "item_id")?;
                    let (rows, _) = crate::list_pages::transactions(
                        connection,
                        scope,
                        company,
                        item,
                        kind.as_deref(),
                        &search,
                        lim,
                        off,
                    )
                    .await
                    .map_err(refuse)?;
                    transactions(rows)
                },
                Self::TransactionGet => transaction_json(
                    &inventory
                        .get_transaction_on(connection, scope, company, integer(input, "transaction_id")?)
                        .await
                        .map_err(refuse)?,
                ),
                Self::TransactionCorrections => transactions(
                    inventory
                        .list_corrections_on(connection, scope, company, integer(input, "transaction_id")?)
                        .await
                        .map_err(refuse)?,
                ),
                Self::TransactionBalance => balance_json(
                    &inventory
                        .get_transaction_balance_on(connection, scope, company, integer(input, "transaction_id")?)
                        .await
                        .map_err(refuse)?,
                ),
                Self::IdentityGet => identity_json(
                    &inventory
                        .get_identity_on(connection, scope, company, integer(input, "identity_id")?)
                        .await
                        .map_err(refuse)?,
                ),
                Self::IdentityPositions => Value::Array(
                    inventory
                        .get_identity_positions_on(connection, scope, company, integer(input, "identity_id")?)
                        .await
                        .map_err(refuse)?
                        .iter()
                        .map(|position| json!({"location":location_json(&position.location),"quantity":position.quantity,"unit":unit_json(&position.unit)}))
                        .collect(),
                ),
                Self::IdentityTrace => {
                    let id = integer(input, "identity_id")?;
                    let trace = match input["direction"].as_str() {
                        Some("backward") => inventory.trace_backward_on(connection, scope, company, id).await,
                        Some("forward") => inventory.trace_forward_on(connection, scope, company, id).await,
                        _ => return Err(bilibi_agent_api::invalid("direction", "must be backward or forward")),
                    };
                    trace_json(&trace.map_err(refuse)?)
                }
                Self::IdentityDraws => transactions(
                    inventory
                        .list_identity_draws_on(connection, scope, company, integer(input, "identity_id")?)
                        .await
                        .map_err(refuse)?,
                ),
            };
            Ok(Output::Data(Data::from(value)))
        })
    }
}

/// Parses a posting's wire input into the facade's request. Quantities and
/// factors arrive as decimal strings and stay exact; the schema has already
/// refused unknown keys.
fn parse_posting(input: &Value) -> Outcome<PostingRequest> {
    let text = |field: &str| input[field].as_str().map(str::to_owned);
    let mut request = PostingRequest {
        request_id: text("request_id").unwrap_or_default(),
        evidence: text("evidence").unwrap_or_default(),
        reason: text("reason"),
        corrects_transaction_id: optional(input, "corrects_transaction_id")?,
        ..PostingRequest::default()
    };
    if let Some(context) = input["context"].as_object() {
        for (key, value) in context {
            request
                .context
                .insert(key.clone(), value.as_str().unwrap_or_default().to_owned());
        }
    }
    if !input["receipt_measurement"].is_null() {
        request.receipt_measurement = Some(
            serde_json::from_value(input["receipt_measurement"].clone()).map_err(|error| {
                bilibi_agent_api::invalid("receipt_measurement", format!("is not valid: {error}"))
            })?,
        );
    }
    let lines = input["lines"]
        .as_array()
        .ok_or_else(|| bilibi_agent_api::invalid("lines", "must be a list of lines"))?;
    for (index, line) in lines.iter().enumerate() {
        let line: StockLine = serde_json::from_value(line.clone()).map_err(|error| {
            bilibi_agent_api::invalid(&format!("lines.{index}"), format!("is not valid: {error}"))
        })?;
        request.lines.push(line);
    }
    Ok(request)
}

/// The effective time, resolved by PostgreSQL so no calendar library is
/// needed here; the schema has already checked the format.
async fn effective(
    client: &(impl tokio_postgres::GenericClient + Sync),
    input: &Value,
) -> Outcome<Option<SystemTime>> {
    match input["effective_at"].as_str() {
        None => Ok(None),
        Some(text) => Ok(Some(
            client
                .query_one("SELECT $1::text::timestamptz", &[&text])
                .await
                .map_err(|_| {
                    bilibi_agent_api::invalid("effective_at", "is not a valid date and time")
                })?
                .get(0),
        )),
    }
}

/// The (item, location) pairs a posting touches, in a fixed order.
fn touched(request: &PostingRequest) -> BTreeSet<(i64, i64)> {
    request
        .lines
        .iter()
        .flat_map(|line| {
            [line.location_id, line.from_location_id, line.to_location_id]
                .into_iter()
                .flatten()
                .map(|location| (line.item_id, location))
        })
        .collect()
}

async fn stock_figures(
    tx: &MutationTransaction<'_>,
    tenant: i64,
    company: i64,
    pairs: &BTreeSet<(i64, i64)>,
) -> Outcome<BTreeMap<(i64, i64), String>> {
    let mut figures = BTreeMap::new();
    for (item, location) in pairs {
        figures.insert(
            (*item, *location),
            ledger::stock_text(tx.sql(), tenant, company, *item, *location)
                .await
                .map_err(refuse)?,
        );
    }
    Ok(figures)
}

/// A posting's review: what it records and the stock it leaves, with no
/// generated ID or timestamp so the commit's own preview reproduces it.
async fn review_posting(
    tx: &mut MutationTransaction<'_>,
    scope: &Scope,
    company: i64,
    kind: TransactionKind,
    input: &Value,
) -> Outcome<Value> {
    access::writable_for(tx.sql(), scope, company, ledger::posting_key(kind, false))
        .await
        .map_err(refuse)?;
    let tenant = scope.tenant();
    let mut request = parse_posting(input)?;
    request.effective_at = effective(tx.sql(), input).await?;
    let replay = tx
        .sql()
        .query_opt(
            "SELECT 1 FROM factory_inventory_transactions WHERE tenant_id=$1 AND company_id=$2 AND request_id=$3",
            &[&tenant, &company, &request.request_id],
        )
        .await
        .map_err(|error| refuse(error.into()))?
        .is_some();
    let pairs = touched(&request);
    let before = stock_figures(tx, tenant, company, &pairs).await?;
    let inv = inventory()?;
    let posted = ledger::post(
        tx,
        &inv.settings,
        &inv.events,
        &inv.currencies,
        scope,
        company,
        kind,
        &request,
        None,
        None,
    )
    .await
    .map_err(refuse)?;
    let after = stock_figures(tx, tenant, company, &pairs).await?;
    let entries: Vec<Value> = posted
        .entries
        .iter()
        .map(|entry| {
            let mut entry = entry_json(entry);
            // Identities a line creates have no ID until the commit.
            if let Some(object) = entry.as_object_mut() {
                object.remove("id");
                object.remove("identity_id");
                object.remove("conversion_id");
            }
            entry
        })
        .collect();
    Ok(json!({
        "summary": format!(
            "Record a {} with {} line(s); {}",
            kind.name(), request.lines.len(),
            if replay { "it repeats a recorded request and changes nothing" } else { "stock changes are listed under stock" },
        ),
        "kind": kind.name(),
        "request_id": request.request_id,
        "replay": replay,
        "lines": serde_json::to_value(&request.lines).map_err(|_| Refusal::Backend(bilibi_database::Error::Internal))?,
        "entries": entries,
        "stock": pairs.iter().map(|(item, location)| json!({"item_id":item,"location_id":location,"before":before[&(*item, *location)],"after":after[&(*item, *location)]})).collect::<Vec<_>>(),
    }))
}

async fn retry_delivery(
    tx: &mut MutationTransaction<'_>,
    scope: &Scope,
    company: i64,
    input: &Value,
) -> Outcome<MaterialTransaction> {
    let date = input["delivery_date"]
        .as_str()
        .map(str::parse)
        .transpose()
        .map_err(|_| {
            bilibi_agent_api::invalid("delivery_date", "Enter the original delivery date.")
        })?;
    inventory()?
        .settle_deduction(
            tx,
            scope,
            integer(input, "deduction_id")?,
            Some(company),
            date,
        )
        .await
        .map_err(|error| match error {
            Error::InsufficientStock => bilibi_agent_api::invalid(
                "stock",
                "Post the missing goods receipt before retrying.",
            ),
            Error::IdentityNotFound
            | Error::InsufficientIdentityStock
            | Error::InsufficientUnidentifiedStock => bilibi_agent_api::invalid(
                "stock",
                "Check the lot or serial number against the receipt.",
            ),
            other => refuse(other),
        })
}

enum Write {
    LocationCreate,
    RetryDelivery,
    Post(TransactionKind),
}
fn new_location(input: &Value) -> NewLocation {
    NewLocation {
        code: bilibi_agent_api::text_field(input, "code"),
        name: bilibi_agent_api::text_field(input, "name"),
        cost_center: input
            .get("cost_center")
            .and_then(Value::as_str)
            .map(str::to_owned),
    }
}
impl WriteHandler for Write {
    fn owner(&self) -> &'static str {
        "factory/inventory"
    }
    fn audit_as_operation(&self) -> bool {
        true
    }
    fn preview<'a>(
        &'a self,
        _client: &'a dyn OperationClient,
        _scope: &'a Scope,
        _input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async { Err(bilibi_agent_api::Error::ChannelNotAllowed) })
    }
    fn simulates_preview(&self) -> bool {
        true
    }
    fn simulate_preview<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let company = integer(input, "company_id")?;
            let value = match self {
                Self::LocationCreate => {
                    let location =
                        locations::create(inventory()?, tx, scope, company, &new_location(input))
                            .await
                            .map_err(refuse)?;
                    json!({
                        "summary": format!("Create stock location {} ({})", location.code, location.name),
                        "location": {"code":location.code,"name":location.name,"cost_center":location.cost_center},
                    })
                }
                Self::RetryDelivery => {
                    let issue = retry_delivery(tx, scope, company, input).await?;
                    let mut entries: Vec<_> = issue.entries.iter().map(entry_json).collect();
                    for entry in &mut entries {
                        if let Some(object) = entry.as_object_mut() {
                            object.remove("id");
                        }
                    }
                    json!({"summary": issue.evidence, "entries": entries, "delivery_date": input["delivery_date"]})
                }
                Self::Post(kind) => review_posting(tx, scope, company, *kind, input).await?,
            };
            Ok(value.into())
        })
    }
    fn commit<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let company = integer(input, "company_id")?;
            let value = match self {
                Self::LocationCreate => location_json(
                    &locations::create(inventory()?, tx, scope, company, &new_location(input))
                        .await
                        .map_err(refuse)?,
                ),
                Self::RetryDelivery => {
                    transaction_json(&retry_delivery(tx, scope, company, input).await?)
                }
                Self::Post(kind) => {
                    let mut request = parse_posting(input)?;
                    request.effective_at = effective(tx.sql(), input).await?;
                    let inv = inventory()?;
                    transaction_json(
                        &ledger::post(
                            tx,
                            &inv.settings,
                            &inv.events,
                            &inv.currencies,
                            scope,
                            company,
                            *kind,
                            &request,
                            None,
                            None,
                        )
                        .await
                        .map_err(refuse)?,
                    )
                }
            };
            Ok(Output::Data(Data::from(value)))
        })
    }
}

pub(crate) fn id_schema() -> Value {
    json!({"type":"integer","minimum":1})
}
pub(crate) fn company_schema() -> Value {
    json!({"type":"integer","minimum":1,"description":"The company whose inventory this is."})
}
pub(crate) fn limit_schema() -> Value {
    json!({"type":"integer","minimum":1,"maximum":500,"description":"Most rows to return; 100 by default."})
}
pub(crate) fn object(required: &[&str], properties: Value) -> Value {
    json!({"type":"object","required":required,"properties":properties})
}
fn quantity_schema(signed: bool) -> Value {
    let note = if signed {
        "A non-zero signed decimal string, at most 12 decimal places: the adjustment, positive to add stock and negative to remove it."
    } else {
        "A positive decimal string, at most 12 decimal places and 12 integer digits."
    };
    json!({"type":"string","maxLength":40,"description":note})
}
fn dimension_schema() -> Value {
    object(
        &["value", "unit", "provenance"],
        json!({
            "value":{"type":"string","maxLength":40,"description":"A positive decimal string."},
            "unit":{"type":"string","enum":["um","mm","cm","m"]},
            "provenance":{"type":"string","enum":["measured","nominal"]},
        }),
    )
}
fn identity_schema() -> Value {
    let mut schema = object(
        &["kind", "code"],
        json!({
            "kind":{"type":"string","enum":["lot","unit"]},
            "code":{"type":"string","maxLength":255,"description":"Unique for the item's material in the company."},
            "dimensions":{"type":"object","description":"A unit only: width, length and thickness.","properties":{
                "width":dimension_schema(),"length":dimension_schema(),"thickness":dimension_schema()
            }},
        }),
    );
    schema["description"] = json!("The lot or unit this receipt line creates.");
    schema
}
fn line_schema(kind: TransactionKind) -> Value {
    let mut properties = json!({
        "item_id":id_schema(),
        "quantity":quantity_schema(kind == TransactionKind::Correction),
        "unit_id":{"type":"integer","minimum":1,"description":"The unit the quantity is in; the material's native unit when omitted."},
        "conversion_version":{"type":"integer","minimum":1,"description":"Pin an earlier conversion version; the latest when omitted."},
        "observation":{"type":"string","enum":["measured","declared","counted","derived"]},
        "evidence":{"type":"string","maxLength":10000},
    });
    let mut required = vec!["item_id", "quantity", "observation"];
    let map = properties.as_object_mut().expect("object");
    if kind == TransactionKind::Transfer {
        map.insert("from_location_id".into(), id_schema());
        map.insert("to_location_id".into(), id_schema());
        required.extend(["from_location_id", "to_location_id"]);
    } else {
        map.insert("location_id".into(), id_schema());
        required.push("location_id");
    }
    if kind == TransactionKind::Receipt {
        map.insert("identity".into(), identity_schema());
        map.insert("unit_cost".into(), json!({"type":"string","maxLength":40,"x-bilibi-money":true,"description":"Optional non-negative cost per native unit in the item's currency (mutually exclusive with extended_cost)."}));
        map.insert("extended_cost".into(), json!({"type":"string","maxLength":40,"x-bilibi-money":true,"description":"Optional non-negative total inflow cost for this receipt line (mutually exclusive with unit_cost)."}));
    } else {
        map.insert(
            "identity_id".into(),
            json!({"type":"integer","minimum":1,"description":"Cite a lot or unit identity of this item's material."}),
        );
        if kind == TransactionKind::Correction {
            map.insert("unit_cost".into(), json!({"type":"string","maxLength":40,"x-bilibi-money":true,"description":"Non-negative cost per native unit in the item's currency. Omit both costs on a count to use the current average. Otherwise supply only one."}));
            map.insert("extended_cost".into(), json!({"type":"string","maxLength":40,"x-bilibi-money":true,"description":"Non-negative total cost for the corrected quantity. Use instead of unit_cost. A count defaults to the current average."}));
        }
    }
    object(&required, properties)
}
fn measurement_schema() -> Value {
    object(
        &[
            "supplier_declared",
            "measured_gross",
            "tare",
            "net",
            "unit_id",
            "weighing_point_ref",
        ],
        json!({
            "supplier_declared":{"type":"string","maxLength":40,"description":"The supplier's declared net, a positive decimal string."},
            "measured_gross":{"type":"string","maxLength":40},
            "tare":{"type":"string","maxLength":40,"description":"Not negative."},
            "net":{"type":"string","maxLength":40,"description":"Must equal measured_gross minus tare, and the single measured line's quantity."},
            "unit_id":id_schema(),
            "weighing_point_ref":{"type":"string","maxLength":255},
        }),
    )
}
fn posting_schema(kind: TransactionKind) -> Value {
    let mut properties = json!({
        "company_id":company_schema(),
        "request_id":{"type":"string","maxLength":255,"description":"Unique in the company; repeating a request with identical content returns the original and changes nothing."},
        "evidence":{"type":"string","maxLength":10000,"description":"The source evidence for the posting."},
        "effective_at":{"type":"string","format":"date-time","description":"When it happened; not later than now. Recorded time is the database's."},
        "context":{"type":"object","description":"Opaque references.","properties":{
            "shipment":{"type":"string","maxLength":255},"destination":{"type":"string","maxLength":255}
        }},
        "lines":{"type":"array","items":line_schema(kind),"description":"At least one line."},
    });
    let mut required = vec!["company_id", "request_id", "evidence", "lines"];
    let map = properties.as_object_mut().expect("object");
    match kind {
        TransactionKind::Receipt => {
            map.insert("receipt_measurement".into(), measurement_schema());
        }
        TransactionKind::Correction => {
            map.insert("reason".into(), json!({"type":"string","maxLength":10000}));
            map.insert("corrects_transaction_id".into(), id_schema());
            required.extend(["reason", "corrects_transaction_id"]);
        }
        _ => {}
    }
    object(&required, properties)
}
fn receipt_schema() -> Value {
    posting_schema(TransactionKind::Receipt)
}
fn transfer_schema() -> Value {
    posting_schema(TransactionKind::Transfer)
}
fn consumption_schema() -> Value {
    posting_schema(TransactionKind::Consumption)
}
fn correction_schema() -> Value {
    posting_schema(TransactionKind::Correction)
}
fn shortages_schema() -> Value {
    object(
        &["company_id"],
        json!({"company_id":company_schema(),"limit":limit_schema(),"offset":{"type":"integer","minimum":0}}),
    )
}
fn retry_delivery_schema() -> Value {
    object(
        &["company_id", "deduction_id"],
        json!({"company_id":company_schema(),"deduction_id":id_schema(),
            "delivery_date":{"type":"string","format":"date","description":"Original delivery day in the valuation time zone. Supply only for delivery_date_missing."}}),
    )
}
fn shortages_output() -> Value {
    one("Total and rows of unposted delivery lines with deduction_id, SKU, current issue location, lots, last_error and action. Quantity is the full line, not the deficit.")
}
fn location_list_schema() -> Value {
    object(
        &["company_id"],
        json!({"company_id":company_schema(),"limit":limit_schema()}),
    )
}
fn location_get_schema() -> Value {
    object(
        &["company_id", "location_id"],
        json!({"company_id":company_schema(),"location_id":id_schema()}),
    )
}
fn location_create_schema() -> Value {
    object(
        &["company_id", "code", "name"],
        json!({
            "company_id":company_schema(),
            "code":{"type":"string","maxLength":64,"description":"Trimmed and upper-cased; unique in the company."},
            "name":{"type":"string","maxLength":255},
            "cost_center":{"type":"string","maxLength":64,"nullable":true,"description":"Optional default cost center for non-production movements at this location."},
        }),
    )
}
fn position_schema() -> Value {
    object(
        &["company_id", "item_id", "location_id"],
        json!({"company_id":company_schema(),"item_id":id_schema(),"location_id":id_schema()}),
    )
}
fn transaction_list_schema() -> Value {
    object(
        &["company_id"],
        json!({"company_id":company_schema(),"item_id":id_schema(),"kind":{"type":"string","enum":["receipt","transfer","consumption","correction","output","transform","count"],"description":"Omit for every kind. count is a correction posted from a counted quantity."},"search":{"type":"string","maxLength":200,"description":"Matches the movement id, evidence, SKU or name."},"limit":limit_schema(),"offset":{"type":"integer","minimum":0,"description":"Rows to skip. 0 when omitted."}}),
    )
}
fn transaction_schema() -> Value {
    object(
        &["company_id", "transaction_id"],
        json!({"company_id":company_schema(),"transaction_id":id_schema()}),
    )
}
fn identity_only() -> Value {
    object(
        &["company_id", "identity_id"],
        json!({"company_id":company_schema(),"identity_id":id_schema()}),
    )
}
fn trace_schema() -> Value {
    object(
        &["company_id", "identity_id", "direction"],
        json!({
            "company_id":company_schema(),"identity_id":id_schema(),
            "direction":{"type":"string","enum":["backward","forward"],"description":"Backward follows transforms toward source receipts; forward toward descendant outputs."},
        }),
    )
}
pub(crate) fn one(description: &'static str) -> Value {
    json!({"type":"object","description":description})
}
fn location_output() -> Value {
    one("A stock location: id, code and name.")
}
fn locations_output() -> Value {
    json!({"type":"array","description":"Stock locations ordered by code."})
}
fn transaction_output() -> Value {
    one(
        "A Material Transaction: id, kind, request_id, actor, evidence, reason, effective_at and recorded_at, context, its signed entries (exact native_quantity strings; role stock, boundary or variance) and genealogy links.",
    )
}
fn transactions_output() -> Value {
    json!({"type":"array","description":"Material Transactions, each as transaction.get returns, newest first unless stated."})
}
fn position_output() -> Value {
    one(
        "The exact stock of an item at a location as a decimal string in the material's native unit.",
    )
}
fn balance_output() -> Value {
    one(
        "A transaction's balance net of its corrections: per native unit the observed input, output, difference and variance, and cross-unit agreement, as exact decimal strings.",
    )
}
fn identity_output() -> Value {
    one("A lot or unit identity: item_id, kind, code, source_transaction_id and dimensions.")
}
fn positions_output() -> Value {
    json!({"type":"array","description":"The identity's positive stock by location, as exact decimal strings."})
}
fn trace_output() -> Value {
    one(
        "A genealogy trace: the root, every identity reached, the transform links walked and the receipts among their sources.",
    )
}
fn posted_output() -> Value {
    one("The recorded Material Transaction, as transaction.get returns it.")
}

macro_rules! read {
    ($key:literal, $title:literal, $summary:literal, [$($keyword:literal),*], $input:ident, $output:ident, $handler:expr) => {
        Operation { key:$key, title:$title, summary:$summary, keywords:&[$($keyword),*], capability:CONFIGURATION_VIEW, input:$input, output:$output, handler:Handler::Read(&$handler), channels:Channels::Every, step_up:&[] }
    };
}
macro_rules! write {
    ($key:literal, $title:literal, $summary:literal, [$($keyword:literal),*], $input:ident, $output:ident, $handler:expr) => {
        Operation { key:$key, title:$title, summary:$summary, keywords:&[$($keyword),*], capability: const { match $handler { Write::LocationCreate | Write::RetryDelivery => CONFIGURATION_MANAGE, Write::Post(kind) => ledger::posting_key(kind, false) } }, input:$input, output:$output, handler:Handler::SafeWrite(&$handler), channels:Channels::Every, step_up:&[] }
    };
}

inventory::submit! { Contribution::new(DEFINITIONS, "factory/inventory.agent", Provenance { module: "factory/inventory", source: file!(), line: line!() }, &Definitions {
    operations: &[
        read!("factory.inventory.location.list", "List stock locations", "List the company's stock locations ordered by code.", ["location","warehouse","stock","bin"], location_list_schema, locations_output, Read::LocationList),
        read!("factory.inventory.location.get", "Read a stock location", "Read one stock location by ID.", ["location","stock"], location_get_schema, location_output, Read::LocationGet),
        read!("factory.inventory.delivery_shortage.list", "List delivery shortages", "Find every unposted delivery line and its next step.", ["delivery","shortage","stock","lot"], shortages_schema, shortages_output, Read::DeliveryShortages),
        read!("factory.inventory.stock.position", "Read a stock position", "Read the exact stock of one item at one location: the sum of its signed stock entries in the material's native unit.", ["stock","position","on hand","quantity","balance","location","how much stock is left","what is in the warehouse","stock on hand"], position_schema, position_output, Read::StockPosition),
        read!("factory.inventory.transaction.list", "List material transactions", "List the company's Material Transactions, newest first, optionally those containing one item or one kind. Search and offset reach every match. Kind count lists corrections posted from a counted quantity.", ["transaction","ledger","movement","history","receipt","transfer","consumption","correction","count"], transaction_list_schema, transactions_output, Read::TransactionList),
        read!("factory.inventory.transaction.get", "Read a material transaction", "Read one Material Transaction with its signed entries and genealogy links.", ["transaction","ledger","entries"], transaction_schema, transaction_output, Read::TransactionGet),
        read!("factory.inventory.transaction.corrections", "List a transaction's corrections", "List the corrections of a Material Transaction, following corrections of corrections, in ID order.", ["correction","adjustment","transaction"], transaction_schema, transactions_output, Read::TransactionCorrections),
        read!("factory.inventory.transaction.balance", "Read a transaction's balance", "Read a transaction's material balance net of its corrections, per native unit and across units.", ["balance","variance","yield","transaction","agreement"], transaction_schema, balance_output, Read::TransactionBalance),
        read!("factory.inventory.identity.get", "Read a lot or unit identity", "Read one lot or unit identity with its code, dimensions and source transaction.", ["lot","unit","identity","genealogy","serial"], identity_only, identity_output, Read::IdentityGet),
        read!("factory.inventory.identity.positions", "Read an identity's stock positions", "Read where an identity's stock is held: positive balances by location.", ["lot","unit","identity","position","stock","location"], identity_only, positions_output, Read::IdentityPositions),
        read!("factory.inventory.identity.trace", "Trace an identity's genealogy", "Follow transform links from an identity backward to its source receipts or forward to descendant outputs.", ["genealogy","trace","traceability","recall","lot","parent","child"], trace_schema, trace_output, Read::IdentityTrace),
        read!("factory.inventory.identity.draws", "List the draws on an identity", "List the consumptions and transforms that drew an identity, in ID order.", ["genealogy","draw","consumption","lot","unit"], identity_only, transactions_output, Read::IdentityDraws),
        write!("factory.inventory.delivery_deduction.retry", "Retry a delivery deduction", "Post a waiting delivery line. Supply the original delivery date if missing.", ["delivery","shortage","retry"], retry_delivery_schema, posted_output, Write::RetryDelivery),
        write!("factory.inventory.location.create", "Create a stock location", "Create a stock location with a code (upper-cased, unique in the company) and a name.", ["location","warehouse","stock","add"], location_create_schema, location_output, Write::LocationCreate),
        write!("factory.inventory.receipt.record", "Record a receipt", "Receive stock into locations with source evidence, an optional weigh ticket and optional lot or unit identities. Append-only and idempotent by request_id.", ["receipt","receive","stock","goods","weigh","lot","unit"], receipt_schema, posted_output, Write::Post(TransactionKind::Receipt)),
        write!("factory.inventory.transfer.record", "Record a transfer", "Move stock between two distinct locations, keeping its recorded basis and any identity a line cites.", ["transfer","move","stock","location"], transfer_schema, posted_output, Write::Post(TransactionKind::Transfer)),
        write!("factory.inventory.consumption.record", "Record a consumption", "Draw stock from locations under locks; stock can never go negative and concurrent requests cannot spend it twice.", ["consumption","consume","issue","draw","stock"], consumption_schema, posted_output, Write::Post(TransactionKind::Consumption)),
        write!("factory.inventory.correction.record", "Record a correction", "Append signed adjustments to an earlier transaction. Give a reason. Counts default to average cost. Other corrections need a cost per line.", ["correction","adjust","fix","count","stock"], correction_schema, posted_output, Write::Post(TransactionKind::Correction)),
    ],
    guides: &[Guide { key:"factory.inventory", title:"Inventory", summary:"Stock locations, the append-only Material Transaction ledger, lot or unit genealogy, WACD valuation and monthly period closings.", keywords:&["inventory","stock","ledger","receipt","transfer","consumption","correction","location","genealogy","valuation","wacd","cost","closing"], capability:CONFIGURATION_VIEW,
        body:"Inventory keeps an append-only, signed Material Transaction ledger and a Weighted Average Date (WACD) cost ledger: stock at a location is the exact sum of its stock entries in the material's native unit, and valuation is the exact sum of its cost entries in the item's currency. Every operation names a company_id. Quantities, native quantities, factors, unit costs and extended costs are decimal strings, never floats.\n\nA material is an item registered once with a fixed native unit. Units, material types, materials, conversions and item settings are factory.inventory.unit, material_type, material, conversion.define and item_settings.configure (see the Inventory catalog guide); the same operations back those pages. Find locations with factory.inventory.location.list (create one with factory.inventory.location.create, in its own plan before any posting that names it, because a plan's reviews read committed data). Read stock with factory.inventory.stock.position and history with factory.inventory.transaction.list and .get.\n\nPostings are factory.inventory.receipt.record, transfer.record, consumption.record and correction.record. Each is a reviewed safe write: the review runs the real posting and rolls it back, so it shows every entry with its exact native quantity and, for valuation readers, unit cost and extended cost and the stock before and after, and refuses what the commit would refuse (insufficient stock, closed period, retired material, unknown location or conversion, a request_id reused with different content). Give every posting a request_id that is unique in the company; repeating an identical request returns the original transaction and changes nothing. A receipt line may supply either unit_cost (per native unit) or extended_cost in the item's currency, never both; consumption and transfers are valued automatically from WACD stock. A counted correction defaults to the current average cost per native unit. Supply unit_cost or extended_cost for unpriced items and other corrections. Settle or revise the cost basis of an existing receipt or output stock entry with factory.inventory.cost_basis.record.\n\nRead current or as-of valuations with factory.inventory.valuation.list, .get and .entries. Preview and record monthly WACD inventory closings and recalculations with factory.inventory.closing.preview, .record, .list and .get: closing a calendar month recalculates inflows before outflows on each effective date, posts append-only period_adjustment cost entries and records an immutable closing run.\n\nIdentities are read with factory.inventory.identity.get, .positions, .draws and .list. A lot or unit is available while it still has stock and depleted when its positions sum to zero; that status changes only when a receipt, transfer, consumption or correction moves it. factory.inventory.identity.trace follows transforms backward to source receipts or forward to descendant outputs. The Stock page (/factory/stock) and the Lots page (/factory/lots) call these same operations. factory.inventory.transaction.balance and .corrections show a transaction net of its corrections.\n\nProduction postings (outputs, transforms, and consumption or corrections that carry production context) belong to Production Execution and are refused here as an unregistered posting authority." }],
}) }
