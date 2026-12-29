//! Reviewed safe writes and reads for Supply Chain purchase receipts,
//! receiving exceptions, and the company's default receiving location.
use crate::{
    agent_operations::{integer, inventory, limit, optional, refuse},
    agent_valuation::instant,
    contributions::{CONFIGURATION_MANAGE, RECEIVING_LOCATION_KEY, VALUATION_VIEW},
    receiving::{self, PurchaseReceipt, ResolvePurchaseReceipt},
    settings, Decimal,
};
use bilibi_agent_api::{
    json::{Data, Output},
    Channels, Definitions, Guide, Handler, Operation, OperationClient, OperationFuture,
    ReadHandler, WriteHandler, DEFINITIONS,
};
use bilibi_database::MutationTransaction;
use bilibi_module_registry::{Contribution, Provenance};
use bilibi_tenancy::Scope;
use rust_decimal::prelude::FromStr;
use serde_json::{json, Value};

pub(crate) const ISSUE_LOCATION_CONFIGURE: &str = "factory.inventory.issue_location.configure";
pub(crate) const RETRY_STOCK_LINE: &str = "factory.inventory.stock.retry";
pub(crate) const RECEIVING_LOCATION_READ: &str = "factory.inventory.receiving_location.read";
pub(crate) const RECEIVING_LOCATION_CONFIGURE: &str =
    "factory.inventory.receiving_location.configure";
pub(crate) const PURCHASE_RECEIPT_LIST: &str = "factory.inventory.purchase_receipt.list";
pub(crate) const PURCHASE_RECEIPT_GET: &str = "factory.inventory.purchase_receipt.get";
pub(crate) const PURCHASE_RECEIPT_RETRY: &str = "factory.inventory.purchase_receipt.retry";
pub(crate) const PURCHASE_RECEIPT_ACKNOWLEDGE: &str =
    "factory.inventory.purchase_receipt.acknowledge";

type Refusal = bilibi_agent_api::Error;
type Outcome<T> = Result<T, Refusal>;

fn receipt_json(row: &PurchaseReceipt, review: bool) -> Value {
    let mut map = serde_json::Map::new();
    let header = json!({
        "id": row.id,
        "company_id": row.company_id,
        "event_key": row.event_key,
        "kind": row.kind.as_str(),
        "status": row.status.as_str(),
        "posting_id": row.posting_id,
        "posted_at": instant(row.posted_at),
        "receipt_id": row.receipt_id,
        "receipt_number": row.receipt_number,
        "receipt_line_id": row.receipt_line_id,
        "line_number": row.line_number,
        "order_id": row.order_id,
        "order_number": row.order_number,
        "order_line_id": row.order_line_id,
        "order_line_number": row.order_line_number,
        "supplier_id": row.supplier_id,
        "reverses_receipt_id": row.reverses_receipt_id,
        "reason": row.reason,
        "received_on": row.received_on,
        "supplier_reference": row.supplier_reference,
        "notes": row.notes,
        "description": row.description,
    });
    let details = json!({
        "unit_code": row.unit_code,
        "ordered_quantity": row.ordered_quantity,
        "received_quantity": row.received_quantity,
        "rejected_quantity": row.rejected_quantity,
        "rejection_reason": row.rejection_reason,
        "event_item_id": row.event_item_id,
        "event_item_ref": row.event_item_ref,
        "event_location_code": row.event_location_code,
        "event_lot_code": row.event_lot_code,
        "event_unit_cost": row.event_unit_cost,
        "event_currency_code": row.event_currency_code,
        "resolved_item_id": row.resolved_item_id,
        "resolved_location_id": row.resolved_location_id,
        "resolved_unit_id": row.resolved_unit_id,
        "resolved_lot_code": row.resolved_lot_code,
        "resolved_unit_cost": row.resolved_unit_cost,
        "exception_code": row.exception_code,
        "exception_message": row.exception_message,
        "transaction_id": row.transaction_id,
        "identity_id": row.identity_id,
        "reverses_purchase_receipt_id": row.reverses_purchase_receipt_id,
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

fn optional_cost(input: &Value, field: &str) -> Outcome<Option<Decimal>> {
    match input.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) if text.trim().is_empty() => Ok(None),
        Some(Value::String(text)) => Decimal::from_str(text.trim())
            .map(|d| Some(d.normalize()))
            .map_err(|_| bilibi_agent_api::invalid(field, "must be a decimal string")),
        Some(Value::Number(num)) => Decimal::from_str(&num.to_string())
            .map(|d| Some(d.normalize()))
            .map_err(|_| bilibi_agent_api::invalid(field, "must be a decimal string")),
        _ => Err(bilibi_agent_api::invalid(field, "must be a decimal string")),
    }
}

fn parse_resolution(input: &Value) -> Outcome<ResolvePurchaseReceipt> {
    Ok(ResolvePurchaseReceipt {
        item_id: optional(input, "item_id")?,
        location_id: optional(input, "location_id")?,
        unit_id: optional(input, "unit_id")?,
        lot_code: optional_text(input, "lot_code"),
        unit_cost: optional_cost(input, "unit_cost")?,
    })
}

enum Read {
    ReceivingLocation,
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
                Self::ReceivingLocation => {
                    crate::access::readable(conn, scope, company)
                        .await
                        .map_err(refuse)?;
                    let code = settings::read_location_setting(
                        conn,
                        &owner.settings,
                        scope,
                        company,
                        RECEIVING_LOCATION_KEY,
                    )
                    .await
                    .map_err(refuse)?;
                    json!({ "location_code": code })
                }
                Self::List => {
                    let status = optional_text(input, "status");
                    let limit = limit(input)?;
                    let rows = receiving::list_on(conn, scope, company, status.as_deref(), limit)
                        .await
                        .map_err(refuse)?;
                    Value::Array(rows.iter().map(|row| receipt_json(row, false)).collect())
                }
                Self::Get => {
                    let id = integer(input, "purchase_receipt_id")?;
                    let row = receiving::get_on(conn, scope, company, id)
                        .await
                        .map_err(refuse)?;
                    receipt_json(&row, false)
                }
            };
            Ok(value.into())
        })
    }
}

enum Write {
    ConfigureLocation,
    ConfigureIssue,
    RetryStock,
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
            Self::RetryStock => {
                let id = integer(input, "id")?;
                let delivery = match input["kind"].as_str() {
                    Some("delivery") => true,
                    Some("receipt") => false,
                    _ => {
                        return Err(bilibi_agent_api::invalid(
                            "kind",
                            "Choose a receipt or delivery.",
                        ))
                    }
                };
                owner
                    .retry_stock_line(tx, scope, company, delivery, id)
                    .await
                    .map_err(refuse)?;
                json!({"summary":format!("Retry stock posting for {} line #{id}", if delivery { "delivery" } else { "receipt" }),"record":{"id":id,"kind":input["kind"]}})
            }
            Self::ConfigureLocation | Self::ConfigureIssue => {
                let issue = matches!(self, Self::ConfigureIssue);
                let label = if issue { "issue" } else { "receiving" };
                let code = match input.get("location_code") {
                    None | Some(Value::Null) => None,
                    Some(Value::String(text)) => Some(text.as_str()),
                    _ => {
                        return Err(bilibi_agent_api::invalid(
                            "location_code",
                            "must be a location code string or null",
                        ))
                    }
                };
                let saved = owner
                    .save_stock_location(
                        tx,
                        scope,
                        company,
                        if issue {
                            crate::contributions::DELIVERY_LOCATION_KEY
                        } else {
                            RECEIVING_LOCATION_KEY
                        },
                        code,
                    )
                    .await
                    .map_err(refuse)?;
                json!({
                    "summary": match saved.as_deref() {
                        Some(code) => format!("Use {code} for {label} and retry held lines"),
                        None => format!("Clear the default {label} location"),
                    },
                    "record": { "location_code": saved },
                })
            }
            Self::Retry => {
                let id = integer(input, "purchase_receipt_id")?;
                let resolution = parse_resolution(input)?;
                let saved = receiving::retry_on(tx, owner, scope, company, id, &resolution)
                    .await
                    .map_err(refuse)?;
                json!({
                    "summary": format!(
                        "Retry purchase receipt #{} line {} (status: {})",
                        saved.receipt_number,
                        saved.line_number,
                        saved.status.as_str()
                    ),
                    "record": receipt_json(&saved, review),
                })
            }
            Self::Acknowledge => {
                let id = integer(input, "purchase_receipt_id")?;
                let reason = optional_text(input, "reason").unwrap_or_default();
                let saved = receiving::acknowledge_on(tx, scope, company, id, &reason)
                    .await
                    .map_err(refuse)?;
                json!({
                    "summary": format!(
                        "Dismiss receiving exception for receipt #{} line {}",
                        saved.receipt_number, saved.line_number
                    ),
                    "record": receipt_json(&saved, review),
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

fn company_input() -> Value {
    object(&["company_id"], json!({"company_id": id_schema()}))
}

fn retry_stock_input() -> Value {
    object(
        &["company_id", "kind", "id"],
        json!({
            "company_id":id_schema(),"kind":{"type":"string","enum":["receipt","delivery"]},"id":id_schema()
        }),
    )
}

fn configure_location_input() -> Value {
    object(
        &["company_id", "location_code"],
        json!({
            "company_id": id_schema(),
            "location_code": {"type": "string", "maxLength": 64, "nullable": true, "description": "Stock location code or null to clear the override."}
        }),
    )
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
        &["company_id", "purchase_receipt_id"],
        json!({"company_id": id_schema(), "purchase_receipt_id": id_schema()}),
    )
}

fn retry_input() -> Value {
    object(
        &["company_id", "purchase_receipt_id"],
        json!({
            "company_id": id_schema(),
            "purchase_receipt_id": id_schema(),
            "item_id": nullable_id(),
            "location_id": nullable_id(),
            "unit_id": nullable_id(),
            "lot_code": {"type": "string", "maxLength": 255, "nullable": true},
            "unit_cost": {"type": "string", "maxLength": 40, "nullable": true, "description": "Optional non-negative cost per native unit in the item's currency."}
        }),
    )
}

fn acknowledge_input() -> Value {
    object(
        &["company_id", "purchase_receipt_id", "reason"],
        json!({
            "company_id": id_schema(),
            "purchase_receipt_id": id_schema(),
            "reason": {"type": "string", "maxLength": 500}
        }),
    )
}

fn record_output() -> Value {
    json!({"type": "object", "description": "The purchase receipt line and its settlement status."})
}

fn list_output() -> Value {
    json!({"type": "array", "items": {"type": "object"}, "description": "Purchase receipt lines newest first."})
}

fn location_output() -> Value {
    json!({"type": "object", "description": "The default stock location code."})
}

macro_rules! read {
    ($key:expr, $title:literal, $summary:literal, $input:ident, $output:ident, $handler:ident) => {
        Operation {
            key: $key,
            title: $title,
            summary: $summary,
            keywords: &[
                "receiving",
                "purchase",
                "exception",
                "receipt",
                "lot",
                "inventory",
            ],
            capability: const {
                match Read::$handler {
                    Read::ReceivingLocation => crate::contributions::CONFIGURATION_VIEW,
                    _ => VALUATION_VIEW,
                }
            },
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
                "receiving",
                "purchase",
                "exception",
                "receipt",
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

inventory::submit! { Contribution::new(DEFINITIONS, "factory/inventory.receiving", Provenance { module: "factory/inventory", source: file!(), line: line!() }, &Definitions {
    operations: &[
        read!(
            RECEIVING_LOCATION_READ,
            "Read default receiving location",
            "Read the company's default stock location code for incoming purchase receipts.",
            company_input,
            location_output,
            ReceivingLocation
        ),
        read!(
            PURCHASE_RECEIPT_LIST,
            "List purchase receipts and exceptions",
            "List incoming purchase receipt lines, newest first, optionally filtered by status (such as exception).",
            list_input,
            list_output,
            List
        ),
        read!(
            PURCHASE_RECEIPT_GET,
            "Read a purchase receipt line",
            "Read one incoming purchase receipt line or receiving exception.",
            get_input,
            record_output,
            Get
        ),
        Operation {
            key: RETRY_STOCK_LINE,
            title: "Retry stock posting",
            summary: "Retry an unposted delivery deduction or goods receipt with its original details.",
            keywords: &["stock","delivery","receipt","retry"],
            capability: crate::contributions::STOCK_POST,
            input: retry_stock_input,
            output: record_output,
            handler: Handler::SafeWrite(&Write::RetryStock),
            channels: Channels::Every,
            step_up: &[],
        },
        write!(
            ISSUE_LOCATION_CONFIGURE,
            "Set the issue location",
            "Choose a stock location for deliveries and retry held deductions.",
            configure_location_input,
            location_output,
            Write::ConfigureIssue
        ),
        write!(
            RECEIVING_LOCATION_CONFIGURE,
            "Configure default receiving location",
            "Set or clear the company's default location code for purchase receipts that do not name one.",
            configure_location_input,
            location_output,
            Write::ConfigureLocation
        ),
        write!(
            PURCHASE_RECEIPT_RETRY,
            "Retry or resolve a purchase receipt",
            "Resolve missing item, location, unit, lot or cost details and post the purchase receipt or reversal into stock.",
            retry_input,
            record_output,
            Write::Retry
        ),
        write!(
            PURCHASE_RECEIPT_ACKNOWLEDGE,
            "Dismiss a receiving exception",
            "Acknowledge and close a receiving exception with an audit reason without posting stock.",
            acknowledge_input,
            record_output,
            Write::Acknowledge
        ),
    ],
    guides: &[Guide {
        key: "factory.inventory.receiving",
        title: "Purchase receiving and exceptions",
        summary: "Automatic stock intake from Supply Chain goods receipts, lot tracking, reversals and exception resolution.",
        keywords: &["receiving", "purchase receipt", "exception", "lot_tracked", "reversal", "inventory"],
        capability: VALUATION_VIEW,
        body: "Inventory subscribes to Supply Chain receiving events (goods_received and receipt_reversed) and stocks accepted quantities automatically. Materials flagged lot_tracked always create a lot identity (from the receipt's lot code when present, otherwise numbered automatically); non-lot-tracked materials receive unidentified stock. Reversals post a Correction against the original stocked receipt.\n\nLines that cannot be resolved automatically (unknown item/SKU, missing receiving location, unit without conversion, currency mismatch, or reversal with insufficient stock) land in exception status and appear on Stock -> Receiving exceptions and via factory.inventory.purchase_receipt.list(status: \"exception\"). Fix the underlying catalog or location setting (such as factory.inventory.receiving_location.configure) and call factory.inventory.purchase_receipt.retry (optionally overriding item_id, location_id, unit_id, lot_code or unit_cost), or dismiss an unrecoverable exception with factory.inventory.purchase_receipt.acknowledge.",
    }],
}) }
