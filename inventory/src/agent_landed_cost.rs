//! Reviewed safe writes and reads for Supply Chain landed cost events and
//! exceptions.
use crate::{
    agent_operations::{integer, inventory, limit, refuse},
    agent_valuation::instant,
    contributions::{CONFIGURATION_MANAGE, CONFIGURATION_VIEW},
    landed_cost::{LandedCostEvent, LandedCostEventStatus},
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

pub(crate) const LANDED_COST_LIST: &str = "factory.inventory.landed_cost.list";
pub(crate) const LANDED_COST_GET: &str = "factory.inventory.landed_cost.get";
pub(crate) const LANDED_COST_RETRY: &str = "factory.inventory.landed_cost.retry";
pub(crate) const LANDED_COST_ACKNOWLEDGE: &str = "factory.inventory.landed_cost.acknowledge";

type Refusal = bilibi_agent_api::Error;
type Outcome<T> = Result<T, Refusal>;

fn landed_cost_json(row: &LandedCostEvent, review: bool) -> Value {
    let mut map = serde_json::Map::new();
    let header = json!({
        "id": row.id,
        "company_id": row.company_id,
        "event_id": row.event_id,
        "event_key": row.event_key,
        "event_name": row.event_name,
        "kind": row.kind.as_str(),
        "status": row.status.as_str(),
        "posting_id": row.posting_id,
        "posted_at": instant(row.posted_at),
        "landed_cost_id": row.landed_cost_id,
        "landed_cost_number": row.landed_cost_number,
        "reverses_landed_cost_id": row.reverses_landed_cost_id,
        "reason": row.reason,
        "effective_on": row.effective_on,
        "currency_code": row.currency_code,
        "supplier_id": row.supplier_id,
        "reference": row.reference,
        "receipt_id": row.receipt_id,
        "receipt_number": row.receipt_number,
        "order_id": row.order_id,
        "order_number": row.order_number,
        "order_line_id": row.order_line_id,
        "receipt_line_id": row.receipt_line_id,
    });
    let details = json!({
        "received_quantity": row.received_quantity,
        "allocated_amount": row.allocated_amount,
        "unit_cost_delta": row.unit_cost_delta,
        "charges": row.charges,
        "exception_code": row.exception_code,
        "exception_message": row.exception_message,
        "purchase_receipt_id": row.purchase_receipt_id,
        "reverses_inventory_landed_cost_id": row.reverses_inventory_landed_cost_id,
        "transaction_id": row.transaction_id,
        "material_id": row.material_id,
        "settled_currency_code": row.settled_currency_code,
        "settled_amount": row.settled_amount,
        "on_hand_quantity": row.on_hand_quantity,
        "issued_quantity": row.issued_quantity,
        "on_hand_amount": row.on_hand_amount,
        "issued_amount": row.issued_amount,
        "effective_at": row.effective_at.map(instant),
        "grni_cost_entry_id": row.grni_cost_entry_id,
        "variance_cost_entry_id": row.variance_cost_entry_id,
    });
    for part in [header, details] {
        if let Value::Object(entries) = part {
            map.extend(entries);
        }
    }
    if review {
        map.remove("transaction_id");
        map.remove("grni_cost_entry_id");
        map.remove("variance_cost_entry_id");
        map.remove("effective_at");
    }
    Value::Object(map)
}

fn optional_text(input: &Value, field: &str) -> Option<String> {
    input
        .get(field)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn parse_status(input: &Value) -> Outcome<Option<LandedCostEventStatus>> {
    match optional_text(input, "status") {
        None => Ok(None),
        Some(raw) => LandedCostEventStatus::parse(&raw)
            .map(Some)
            .ok_or_else(|| bilibi_agent_api::invalid("status", "is not a landed cost status")),
    }
}

enum Read {
    List,
    Get,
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
            let owner = inventory()?;
            let conn = client.sql_client().await?;
            let company = integer(input, "company_id")?;
            let value = match self {
                Self::List => {
                    let status = parse_status(input)?;
                    let limit = limit(input)?;
                    let rows = owner
                        .list_landed_costs_on(conn, scope, company, status, limit)
                        .await
                        .map_err(refuse)?;
                    Value::Array(
                        rows.iter()
                            .map(|row| landed_cost_json(row, false))
                            .collect(),
                    )
                }
                Self::Get => {
                    let id = integer(input, "landed_cost_event_id")?;
                    let row = owner
                        .get_landed_cost_on(conn, scope, company, id)
                        .await
                        .map_err(refuse)?;
                    landed_cost_json(&row, false)
                }
            };
            Ok(value.into())
        })
    }
}

enum Write {
    Retry,
    Acknowledge,
}

impl Write {
    async fn execute(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        input: &Value,
        review: bool,
    ) -> Outcome<Value> {
        let owner = inventory()?;
        let company = integer(input, "company_id")?;
        let id = integer(input, "landed_cost_event_id")?;
        let value = match self {
            Self::Retry => {
                let saved = owner
                    .retry_landed_cost_on(tx, scope, company, id)
                    .await
                    .map_err(refuse)?;
                json!({
                    "summary": format!(
                        "Retry landed cost #{} {} (status: {})",
                        saved.landed_cost_number,
                        saved.kind.as_str(),
                        saved.status.as_str()
                    ),
                    "record": landed_cost_json(&saved, review),
                })
            }
            Self::Acknowledge => {
                let reason = optional_text(input, "reason").unwrap_or_default();
                let saved = owner
                    .acknowledge_landed_cost_on(tx, scope, company, id, &reason)
                    .await
                    .map_err(refuse)?;
                json!({
                    "summary": format!(
                        "Dismiss landed cost exception for landed cost #{} {}",
                        saved.landed_cost_number,
                        saved.kind.as_str()
                    ),
                    "record": landed_cost_json(&saved, review),
                })
            }
        };
        Ok(value)
    }
}

impl WriteHandler for Write {
    fn owner(&self) -> &'static str {
        "factory/inventory"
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
        Box::pin(async move { Ok(self.execute(tx, scope, input, true).await?.into()) })
    }

    fn commit<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            Ok(Output::Data(Data::from(
                self.execute(tx, scope, input, false).await?,
            )))
        })
    }
}

fn object(required: &[&str], properties: Value) -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": required,
        "properties": properties
    })
}

fn id_schema() -> Value {
    json!({"type": "integer", "minimum": 1})
}

fn list_input() -> Value {
    object(
        &["company_id"],
        json!({
            "company_id": id_schema(),
            "status": {"type": "string", "enum": ["pending", "posted", "exception", "acknowledged", "cancelled"]},
            "limit": {"type": "integer", "minimum": 1, "maximum": 500}
        }),
    )
}

fn get_input() -> Value {
    object(
        &["company_id", "landed_cost_event_id"],
        json!({"company_id": id_schema(), "landed_cost_event_id": id_schema()}),
    )
}

fn acknowledge_input() -> Value {
    object(
        &["company_id", "landed_cost_event_id", "reason"],
        json!({
            "company_id": id_schema(),
            "landed_cost_event_id": id_schema(),
            "reason": {"type": "string", "maxLength": 500}
        }),
    )
}

fn record_output() -> Value {
    json!({"type": "object", "description": "The landed cost event record and its settlement status."})
}

fn list_output() -> Value {
    json!({"type": "array", "items": {"type": "object"}, "description": "Landed cost events newest first."})
}

macro_rules! read {
    ($key:expr, $title:literal, $summary:literal, $input:ident, $output:ident, $handler:ident) => {
        Operation {
            key: $key,
            title: $title,
            summary: $summary,
            keywords: &["landed", "cost", "freight", "receipt", "exception", "wacd"],
            capability: CONFIGURATION_VIEW,
            input: $input,
            output: $output,
            handler: Handler::Read(&Read::$handler),
            channels: Channels::Every,
            step_up: &[],
        }
    };
}

macro_rules! write {
    ($key:expr, $title:literal, $summary:literal, $input:ident, $output:ident, $handler:expr) => {
        Operation {
            key: $key,
            title: $title,
            summary: $summary,
            keywords: &["landed", "cost", "freight", "receipt", "exception", "wacd"],
            capability: CONFIGURATION_MANAGE,
            input: $input,
            output: $output,
            handler: Handler::SafeWrite(&$handler),
            channels: Channels::Every,
            step_up: &[],
        }
    };
}

inventory::submit! { Contribution::new(DEFINITIONS, "factory/inventory.landed_costs", Provenance { module: "factory/inventory", source: file!(), line: line!() }, &Definitions {
    operations: &[
        read!(
            LANDED_COST_LIST,
            "List landed cost events and exceptions",
            "List incoming Supply Chain landed cost allocation and reversal events, newest first, optionally filtered by status (such as exception).",
            list_input,
            list_output,
            List
        ),
        read!(
            LANDED_COST_GET,
            "Read a landed cost event",
            "Read one incoming Supply Chain landed cost event or exception.",
            get_input,
            record_output,
            Get
        ),
        write!(
            LANDED_COST_RETRY,
            "Retry a landed cost exception",
            "Re-evaluate the target receipt, currency rate, and open-period WACD split and post the landed cost adjustment.",
            get_input,
            record_output,
            Write::Retry
        ),
        write!(
            LANDED_COST_ACKNOWLEDGE,
            "Dismiss a landed cost exception",
            "Acknowledge and close a landed cost exception with an audit reason without posting cost adjustments.",
            acknowledge_input,
            record_output,
            Write::Acknowledge
        ),
    ],
    guides: &[Guide {
        key: "factory.inventory.landed_costs",
        title: "Landed costs and exceptions",
        summary: "WACD inventory revaluation for on-hand stock, variance adjustments for issued stock, and open-period posting.",
        keywords: &["landed", "cost", "freight", "wacd", "variance", "exception"],
        capability: CONFIGURATION_VIEW,
        body: "Inventory subscribes to Supply Chain landed_cost_posted and landed_cost_reversed events. Quantity still on hand from the receipt revalues into WACD; already-issued quantity posts to variance. Landed costs targeting closed periods post on the first day of the open period.\n\nEvents that cannot be applied (such as a missing exchange rate or an unresolved purchase receipt exception) appear on Stock -> Landed cost exceptions and via factory.inventory.landed_cost.list(status: \"exception\"). Fix the blocker and call factory.inventory.landed_cost.retry, or dismiss with factory.inventory.landed_cost.acknowledge.",
    }],
}) }
