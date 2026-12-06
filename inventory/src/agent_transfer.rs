//! Reviewed safe writes and reads for Supply Chain warehouse transfer order
//! events and transfer exceptions.
use crate::{
    agent_operations::{integer, inventory, limit, optional, refuse},
    agent_valuation::instant,
    contributions::{CONFIGURATION_MANAGE, CONFIGURATION_VIEW},
    transfer::{self, ResolveWarehouseTransfer, WarehouseTransfer},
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

pub(crate) const WAREHOUSE_TRANSFER_LIST: &str = "factory.inventory.warehouse_transfer.list";
pub(crate) const WAREHOUSE_TRANSFER_GET: &str = "factory.inventory.warehouse_transfer.get";
pub(crate) const WAREHOUSE_TRANSFER_RETRY: &str = "factory.inventory.warehouse_transfer.retry";
pub(crate) const WAREHOUSE_TRANSFER_ACKNOWLEDGE: &str =
    "factory.inventory.warehouse_transfer.acknowledge";

type Refusal = bilibi_agent_api::Error;
type Outcome<T> = Result<T, Refusal>;

fn transfer_json(row: &WarehouseTransfer, review: bool) -> Value {
    let mut map = serde_json::Map::new();
    let header = json!({
        "id": row.id,
        "company_id": row.company_id,
        "event_id": row.event_id,
        "event_key": row.event_key,
        "event_name": row.event_name,
        "kind": row.kind.as_str(),
        "status": row.status.as_str(),
        "occurred_at": instant(row.occurred_at),
        "transfer_order_id": row.transfer_order_id,
        "transfer_number": row.transfer_number,
        "shipment_id": row.shipment_id,
        "shipment_number": row.shipment_number,
        "shipment_line_id": row.shipment_line_id,
        "receipt_id": row.receipt_id,
        "receipt_number": row.receipt_number,
        "receipt_line_id": row.receipt_line_id,
        "transfer_order_line_id": row.transfer_order_line_id,
        "order_line_number": row.order_line_number,
        "line_number": row.line_number,
        "source_location_code": row.source_location_code,
        "in_transit_location_code": row.in_transit_location_code,
        "destination_location_code": row.destination_location_code,
        "carrier_reference": row.carrier_reference,
        "reason": row.reason,
        "notes": row.notes,
    });
    let details = json!({
        "item_ref": row.item_ref,
        "description": row.description,
        "unit_code": row.unit_code,
        "lot_code": row.lot_code,
        "quantity": row.quantity,
        "resolved_item_id": row.resolved_item_id,
        "resolved_from_location_id": row.resolved_from_location_id,
        "resolved_to_location_id": row.resolved_to_location_id,
        "resolved_unit_id": row.resolved_unit_id,
        "resolved_lot_code": row.resolved_lot_code,
        "exception_code": row.exception_code,
        "exception_message": row.exception_message,
        "transaction_id": row.transaction_id,
        "identity_id": row.identity_id,
    });
    for part in [header, details] {
        if let Value::Object(entries) = part {
            map.extend(entries);
        }
    }
    if review {
        map.remove("transaction_id");
        map.remove("identity_id");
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

fn parse_resolution(input: &Value) -> Outcome<ResolveWarehouseTransfer> {
    Ok(ResolveWarehouseTransfer {
        item_id: optional(input, "item_id")?,
        from_location_id: optional(input, "from_location_id")?,
        to_location_id: optional(input, "to_location_id")?,
        unit_id: optional(input, "unit_id")?,
        lot_code: optional_text(input, "lot_code"),
    })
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
            let conn = client.sql_client().await?;
            let company = integer(input, "company_id")?;
            let value = match self {
                Self::List => {
                    let status = optional_text(input, "status");
                    let limit = limit(input)?;
                    let rows = transfer::list_on(conn, scope, company, status.as_deref(), limit)
                        .await
                        .map_err(refuse)?;
                    Value::Array(rows.iter().map(|row| transfer_json(row, false)).collect())
                }
                Self::Get => {
                    let id = integer(input, "warehouse_transfer_id")?;
                    let row = transfer::get_on(conn, scope, company, id)
                        .await
                        .map_err(refuse)?;
                    transfer_json(&row, false)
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
        let value = match self {
            Self::Retry => {
                let id = integer(input, "warehouse_transfer_id")?;
                let resolution = parse_resolution(input)?;
                let saved = transfer::retry_on(tx, owner, scope, company, id, &resolution)
                    .await
                    .map_err(refuse)?;
                json!({
                    "summary": format!(
                        "Retry transfer order #{} {} line {} (status: {})",
                        saved.transfer_number,
                        saved.kind.as_str(),
                        saved.line_number,
                        saved.status.as_str()
                    ),
                    "record": transfer_json(&saved, review),
                })
            }
            Self::Acknowledge => {
                let id = integer(input, "warehouse_transfer_id")?;
                let reason = optional_text(input, "reason").unwrap_or_default();
                let saved = transfer::acknowledge_on(tx, scope, company, id, &reason)
                    .await
                    .map_err(refuse)?;
                json!({
                    "summary": format!(
                        "Dismiss transfer exception for transfer order #{} {} line {}",
                        saved.transfer_number,
                        saved.kind.as_str(),
                        saved.line_number
                    ),
                    "record": transfer_json(&saved, review),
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

fn nullable_id() -> Value {
    json!({"type": "integer", "minimum": 1, "nullable": true})
}

fn list_input() -> Value {
    object(
        &["company_id"],
        json!({
            "company_id": id_schema(),
            "status": {"type": "string", "enum": ["pending", "posted", "exception", "acknowledged"]},
            "limit": {"type": "integer", "minimum": 1, "maximum": 500}
        }),
    )
}

fn get_input() -> Value {
    object(
        &["company_id", "warehouse_transfer_id"],
        json!({"company_id": id_schema(), "warehouse_transfer_id": id_schema()}),
    )
}

fn retry_input() -> Value {
    object(
        &["company_id", "warehouse_transfer_id"],
        json!({
            "company_id": id_schema(),
            "warehouse_transfer_id": id_schema(),
            "item_id": nullable_id(),
            "from_location_id": nullable_id(),
            "to_location_id": nullable_id(),
            "unit_id": nullable_id(),
            "lot_code": {"type": "string", "maxLength": 255, "nullable": true}
        }),
    )
}

fn acknowledge_input() -> Value {
    object(
        &["company_id", "warehouse_transfer_id", "reason"],
        json!({
            "company_id": id_schema(),
            "warehouse_transfer_id": id_schema(),
            "reason": {"type": "string", "maxLength": 500}
        }),
    )
}

fn record_output() -> Value {
    json!({"type": "object", "description": "The warehouse transfer event record and its settlement status."})
}

fn list_output() -> Value {
    json!({"type": "array", "items": {"type": "object"}, "description": "Warehouse transfer events newest first."})
}

macro_rules! read {
    ($key:expr, $title:literal, $summary:literal, $input:ident, $output:ident, $handler:ident) => {
        Operation {
            key: $key,
            title: $title,
            summary: $summary,
            keywords: &[
                "transfer",
                "warehouse",
                "in-transit",
                "exception",
                "lot",
                "inventory",
            ],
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
            keywords: &[
                "transfer",
                "warehouse",
                "in-transit",
                "exception",
                "lot",
                "inventory",
            ],
            capability: CONFIGURATION_MANAGE,
            input: $input,
            output: $output,
            handler: Handler::SafeWrite(&$handler),
            channels: Channels::Every,
            step_up: &[],
        }
    };
}

inventory::submit! { Contribution::new(DEFINITIONS, "factory/inventory.transfers", Provenance { module: "factory/inventory", source: file!(), line: line!() }, &Definitions {
    operations: &[
        read!(
            WAREHOUSE_TRANSFER_LIST,
            "List warehouse transfer events and exceptions",
            "List incoming Supply Chain warehouse transfer order events, newest first, optionally filtered by status (such as exception).",
            list_input,
            list_output,
            List
        ),
        read!(
            WAREHOUSE_TRANSFER_GET,
            "Read a warehouse transfer event",
            "Read one incoming Supply Chain warehouse transfer order event or exception.",
            get_input,
            record_output,
            Get
        ),
        write!(
            WAREHOUSE_TRANSFER_RETRY,
            "Retry or resolve a warehouse transfer exception",
            "Resolve missing item, location, unit or lot details and post the warehouse transfer or close variance adjustment into stock.",
            retry_input,
            record_output,
            Write::Retry
        ),
        write!(
            WAREHOUSE_TRANSFER_ACKNOWLEDGE,
            "Dismiss a warehouse transfer exception",
            "Acknowledge and close a warehouse transfer exception with an audit reason without posting stock.",
            acknowledge_input,
            record_output,
            Write::Acknowledge
        ),
    ],
    guides: &[Guide {
        key: "factory.inventory.transfers",
        title: "Warehouse transfer orders and exceptions",
        summary: "Two-step stock movements through in-transit locations, lot preservation, close variance adjustments, and exception handling.",
        keywords: &["transfer", "warehouse", "in-transit", "variance", "exception", "lot", "inventory"],
        capability: CONFIGURATION_VIEW,
        body: "Inventory subscribes to Supply Chain warehouse transfer order events (shipment_shipped, receipt_received, and order_closed). Shipments transfer stock from the source location into the in-transit location while keeping lot identity and WACD valuation; receipts transfer from in-transit into the destination; closing an order with remaining in-transit balance writes off the variance out of the in-transit location with the close reason.\n\nEvents that cannot be applied (such as an unknown material, unknown location, unknown lot, missing conversion, or insufficient stock) are held in exception status and appear on Stock -> Transfer exceptions and via factory.inventory.warehouse_transfer.list(status: \"exception\"). Fix the underlying location, material, stock, or lot and call factory.inventory.warehouse_transfer.retry (optionally overriding item_id, from_location_id, to_location_id, unit_id, or lot_code), or dismiss an unrecoverable exception with factory.inventory.warehouse_transfer.acknowledge.",
    }],
}) }
