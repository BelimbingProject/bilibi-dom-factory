//! Parsing and idempotent acceptance of Supply Chain warehouse transfer events.
use super::{invalid, ORDER_CLOSED_EVENT, RECEIPT_RECEIVED_EVENT, SHIPMENT_SHIPPED_EVENT, TABLE};
use crate::{Decimal, Error};
use bilibi_database::Change;
use bilibi_events::Event;
use rust_decimal::prelude::FromStr;
use serde_json::{json, Map, Value};
use std::time::SystemTime;
use tokio_postgres::Transaction;

struct AcceptedEvent {
    company_id: i64,
    kind: &'static str,
    occurred_at: SystemTime,
    transfer_order_id: i64,
    transfer_number: i64,
    shipment_id: Option<i64>,
    shipment_number: Option<i32>,
    shipment_line_id: Option<i64>,
    receipt_id: Option<i64>,
    receipt_number: Option<i32>,
    receipt_line_id: Option<i64>,
    transfer_order_line_id: Option<i64>,
    order_line_number: Option<i32>,
    line_number: i32,
    source_location_code: String,
    in_transit_location_code: String,
    destination_location_code: String,
    carrier_reference: Option<String>,
    reason: Option<String>,
    notes: Option<String>,
    item_ref: Option<String>,
    description: Option<String>,
    unit_code: Option<String>,
    lot_code: Option<String>,
    quantity: Option<String>,
}

pub(crate) async fn accept_event(
    sql: &Transaction<'_>,
    tenant: i64,
    event: &Event,
) -> Result<Vec<Change>, Error> {
    if event.id <= 0 {
        return Err(invalid("event_id", "must be a positive event id"));
    }
    if event.key.is_empty() || event.key.len() > 200 || event.key.chars().any(char::is_control) {
        return Err(invalid(
            "event_key",
            "is not a warehouse transfer event key",
        ));
    }
    let payload = &event.payload;
    let parsed = match event.name.as_str() {
        SHIPMENT_SHIPPED_EVENT => parse_shipment(payload)?,
        RECEIPT_RECEIVED_EVENT => parse_receipt(payload)?,
        ORDER_CLOSED_EVENT => parse_close(payload)?,
        _ => return Err(invalid("event", "is not a warehouse transfer event")),
    };

    bilibi_company::require_writable_in(sql, tenant, parsed.company_id, true).await?;

    let row = sql
        .query_opt(
            "INSERT INTO factory_inventory_warehouse_transfers(\
                tenant_id,company_id,event_id,event_key,event_name,kind,occurred_at,\
                transfer_order_id,transfer_number,shipment_id,shipment_number,shipment_line_id,\
                receipt_id,receipt_number,receipt_line_id,transfer_order_line_id,\
                order_line_number,line_number,source_location_code,in_transit_location_code,\
                destination_location_code,carrier_reference,reason,notes,item_ref,description,\
                unit_code,lot_code,quantity\
             ) VALUES(\
                $1,$2,$3,$4,$5,$6,$7,\
                $8,$9,$10,$11,$12,\
                $13,$14,$15,$16,\
                $17,$18,$19,$20,\
                $21,$22,$23,$24,$25,$26,\
                $27,$28,$29::text::numeric\
             ) ON CONFLICT DO NOTHING RETURNING id",
            &[
                &tenant,
                &parsed.company_id,
                &event.id,
                &event.key,
                &event.name,
                &parsed.kind,
                &parsed.occurred_at,
                &parsed.transfer_order_id,
                &parsed.transfer_number,
                &parsed.shipment_id,
                &parsed.shipment_number,
                &parsed.shipment_line_id,
                &parsed.receipt_id,
                &parsed.receipt_number,
                &parsed.receipt_line_id,
                &parsed.transfer_order_line_id,
                &parsed.order_line_number,
                &parsed.line_number,
                &parsed.source_location_code,
                &parsed.in_transit_location_code,
                &parsed.destination_location_code,
                &parsed.carrier_reference,
                &parsed.reason,
                &parsed.notes,
                &parsed.item_ref,
                &parsed.description,
                &parsed.unit_code,
                &parsed.lot_code,
                &parsed.quantity,
            ],
        )
        .await?;
    let Some(row) = row else {
        return Ok(Vec::new());
    };
    let id: i64 = row.get(0);
    Ok(vec![Change {
        kind: TABLE.into(),
        id,
        old: Value::Null,
        new: json!({
            "warehouse_transfer_id": id,
            "company_id": parsed.company_id,
            "transfer_order_id": parsed.transfer_order_id,
            "kind": parsed.kind,
            "event_id": event.id,
            "event_key": event.key,
        }),
    }])
}

fn parse_shipment(payload: &Value) -> Result<AcceptedEvent, Error> {
    let company_id = required_id(payload.get("company_id"), "company_id")?;
    let transfer_order_id = required_id(payload.get("transfer_order_id"), "transfer_order_id")?;
    let transfer_number = required_id(payload.get("transfer_number"), "transfer_number")?;
    let shipment_id = required_id(payload.get("shipment_id"), "shipment_id")?;
    let shipment_number = required_i32(payload.get("shipment_number"), "shipment_number")?;
    let occurred_at = required_timestamp(payload.get("shipped_at"), "shipped_at")?;
    let source_location_code =
        required_location_code(payload.get("source_location_code"), "source_location_code")?;
    let in_transit_location_code = required_location_code(
        payload.get("in_transit_location_code"),
        "in_transit_location_code",
    )?;
    let destination_location_code = required_location_code(
        payload.get("destination_location_code"),
        "destination_location_code",
    )?;
    let carrier_reference =
        optional_text(payload.get("carrier_reference"), "carrier_reference", 100)?;
    let notes = optional_text(payload.get("notes"), "notes", 1000)?;

    let line = required_object(payload.get("line"), "line")?;
    let shipment_line_id = required_id(line.get("id"), "line.id")?;
    let line_number = required_i32(line.get("line_number"), "line.line_number")?;
    let transfer_order_line_id = required_id(
        line.get("transfer_order_line_id"),
        "line.transfer_order_line_id",
    )?;
    let order_line_number = required_i32(line.get("order_line_number"), "line.order_line_number")?;
    let item_ref = required_text(line.get("item_ref"), "line.item_ref", 100)?;
    let description = optional_text(line.get("description"), "line.description", 500)?;
    let unit_code = required_text(line.get("unit"), "line.unit", 32)?;
    let lot_code = optional_text(line.get("lot_code"), "line.lot_code", 255)?;
    let quantity = positive_decimal(line.get("quantity"), "line.quantity")?.to_string();

    Ok(AcceptedEvent {
        company_id,
        kind: "shipment",
        occurred_at,
        transfer_order_id,
        transfer_number,
        shipment_id: Some(shipment_id),
        shipment_number: Some(shipment_number),
        shipment_line_id: Some(shipment_line_id),
        receipt_id: None,
        receipt_number: None,
        receipt_line_id: None,
        transfer_order_line_id: Some(transfer_order_line_id),
        order_line_number: Some(order_line_number),
        line_number,
        source_location_code,
        in_transit_location_code,
        destination_location_code,
        carrier_reference,
        reason: None,
        notes,
        item_ref: Some(item_ref),
        description,
        unit_code: Some(unit_code),
        lot_code,
        quantity: Some(quantity),
    })
}

fn parse_receipt(payload: &Value) -> Result<AcceptedEvent, Error> {
    let company_id = required_id(payload.get("company_id"), "company_id")?;
    let transfer_order_id = required_id(payload.get("transfer_order_id"), "transfer_order_id")?;
    let transfer_number = required_id(payload.get("transfer_number"), "transfer_number")?;
    let receipt_id = required_id(payload.get("receipt_id"), "receipt_id")?;
    let receipt_number = required_i32(payload.get("receipt_number"), "receipt_number")?;
    let occurred_at = required_timestamp(payload.get("received_at"), "received_at")?;
    let source_location_code =
        required_location_code(payload.get("source_location_code"), "source_location_code")?;
    let in_transit_location_code = required_location_code(
        payload.get("in_transit_location_code"),
        "in_transit_location_code",
    )?;
    let destination_location_code = required_location_code(
        payload.get("destination_location_code"),
        "destination_location_code",
    )?;
    let notes = optional_text(payload.get("notes"), "notes", 1000)?;

    let line = required_object(payload.get("line"), "line")?;
    let receipt_line_id = required_id(line.get("id"), "line.id")?;
    let line_number = required_i32(line.get("line_number"), "line.line_number")?;
    let transfer_order_line_id = required_id(
        line.get("transfer_order_line_id"),
        "line.transfer_order_line_id",
    )?;
    let order_line_number = required_i32(line.get("order_line_number"), "line.order_line_number")?;
    let shipment_id = required_id(line.get("shipment_id"), "line.shipment_id")?;
    let shipment_number = required_i32(line.get("shipment_number"), "line.shipment_number")?;
    let shipment_line_id = required_id(line.get("shipment_line_id"), "line.shipment_line_id")?;
    let item_ref = required_text(line.get("item_ref"), "line.item_ref", 100)?;
    let description = optional_text(line.get("description"), "line.description", 500)?;
    let unit_code = required_text(line.get("unit"), "line.unit", 32)?;
    let lot_code = optional_text(line.get("lot_code"), "line.lot_code", 255)?;
    let quantity = positive_decimal(line.get("quantity"), "line.quantity")?.to_string();

    Ok(AcceptedEvent {
        company_id,
        kind: "receipt",
        occurred_at,
        transfer_order_id,
        transfer_number,
        shipment_id: Some(shipment_id),
        shipment_number: Some(shipment_number),
        shipment_line_id: Some(shipment_line_id),
        receipt_id: Some(receipt_id),
        receipt_number: Some(receipt_number),
        receipt_line_id: Some(receipt_line_id),
        transfer_order_line_id: Some(transfer_order_line_id),
        order_line_number: Some(order_line_number),
        line_number,
        source_location_code,
        in_transit_location_code,
        destination_location_code,
        carrier_reference: None,
        reason: None,
        notes,
        item_ref: Some(item_ref),
        description,
        unit_code: Some(unit_code),
        lot_code,
        quantity: Some(quantity),
    })
}

fn parse_close(payload: &Value) -> Result<AcceptedEvent, Error> {
    let company_id = required_id(payload.get("company_id"), "company_id")?;
    let transfer_order_id = required_id(payload.get("transfer_order_id"), "transfer_order_id")?;
    let transfer_number = required_id(payload.get("transfer_number"), "transfer_number")?;
    let occurred_at = required_timestamp(payload.get("closed_at"), "closed_at")?;
    let reason = required_text(payload.get("reason"), "reason", 500)?;
    let source_location_code =
        required_location_code(payload.get("source_location_code"), "source_location_code")?;
    let in_transit_location_code = required_location_code(
        payload.get("in_transit_location_code"),
        "in_transit_location_code",
    )?;
    let destination_location_code = required_location_code(
        payload.get("destination_location_code"),
        "destination_location_code",
    )?;
    let line_number = required_i32(payload.get("part_index"), "part_index")?;

    let (
        shipment_id,
        shipment_number,
        shipment_line_id,
        transfer_order_line_id,
        order_line_number,
        item_ref,
        description,
        unit_code,
        lot_code,
        quantity,
    ) = match payload.get("variance_line") {
        None | Some(Value::Null) => (None, None, None, None, None, None, None, None, None, None),
        Some(value) => {
            let line = required_object(Some(value), "variance_line")?;
            (
                Some(required_id(
                    line.get("shipment_id"),
                    "variance_line.shipment_id",
                )?),
                Some(required_i32(
                    line.get("shipment_number"),
                    "variance_line.shipment_number",
                )?),
                Some(required_id(
                    line.get("shipment_line_id"),
                    "variance_line.shipment_line_id",
                )?),
                Some(required_id(
                    line.get("transfer_order_line_id"),
                    "variance_line.transfer_order_line_id",
                )?),
                Some(required_i32(
                    line.get("order_line_number"),
                    "variance_line.order_line_number",
                )?),
                Some(required_text(
                    line.get("item_ref"),
                    "variance_line.item_ref",
                    100,
                )?),
                optional_text(line.get("description"), "variance_line.description", 500)?,
                Some(required_text(line.get("unit"), "variance_line.unit", 32)?),
                optional_text(line.get("lot_code"), "variance_line.lot_code", 255)?,
                Some(
                    positive_decimal(
                        line.get("variance_quantity"),
                        "variance_line.variance_quantity",
                    )?
                    .to_string(),
                ),
            )
        }
    };

    Ok(AcceptedEvent {
        company_id,
        kind: "close",
        occurred_at,
        transfer_order_id,
        transfer_number,
        shipment_id,
        shipment_number,
        shipment_line_id,
        receipt_id: None,
        receipt_number: None,
        receipt_line_id: None,
        transfer_order_line_id,
        order_line_number,
        line_number,
        source_location_code,
        in_transit_location_code,
        destination_location_code,
        carrier_reference: None,
        reason: Some(reason),
        notes: None,
        item_ref,
        description,
        unit_code,
        lot_code,
        quantity,
    })
}

fn required_object<'a>(
    value: Option<&'a Value>,
    field: &'static str,
) -> Result<&'a Map<String, Value>, Error> {
    value
        .and_then(Value::as_object)
        .ok_or_else(|| invalid(field, "must be an object"))
}

fn required_id(value: Option<&Value>, field: &'static str) -> Result<i64, Error> {
    value
        .and_then(Value::as_i64)
        .filter(|id| *id > 0)
        .ok_or_else(|| invalid(field, "must be a positive id"))
}

fn required_i32(value: Option<&Value>, field: &'static str) -> Result<i32, Error> {
    i32::try_from(required_id(value, field)?).map_err(|_| invalid(field, "is too large"))
}

fn required_timestamp(value: Option<&Value>, field: &'static str) -> Result<SystemTime, Error> {
    let raw = required_text(value, field, 64)?;
    raw.parse::<jiff::Timestamp>()
        .map(SystemTime::from)
        .map_err(|_| invalid(field, "must be a valid ISO timestamp"))
}

fn required_location_code(value: Option<&Value>, field: &'static str) -> Result<String, Error> {
    let text = required_text(value, field, 64)?;
    if text.chars().any(char::is_control) {
        return Err(invalid(field, "cannot contain control characters"));
    }
    Ok(text.to_uppercase())
}

fn required_text(value: Option<&Value>, field: &'static str, max: usize) -> Result<String, Error> {
    let Some(text) = value.and_then(Value::as_str).map(str::trim) else {
        return Err(invalid(field, "can't be blank"));
    };
    if text.is_empty() {
        return Err(invalid(field, "can't be blank"));
    }
    if text.chars().count() > max {
        return Err(invalid(
            field,
            format!("should be at most {max} character(s)"),
        ));
    }
    Ok(text.to_owned())
}

fn optional_text(
    value: Option<&Value>,
    field: &'static str,
    max: usize,
) -> Result<Option<String>, Error> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(value) => {
            let Some(text) = value.as_str().map(str::trim) else {
                return Err(invalid(field, "must be a string"));
            };
            if text.is_empty() {
                return Ok(None);
            }
            if text.chars().count() > max {
                return Err(invalid(
                    field,
                    format!("should be at most {max} character(s)"),
                ));
            }
            Ok(Some(text.to_owned()))
        }
    }
}

fn positive_decimal(value: Option<&Value>, field: &'static str) -> Result<Decimal, Error> {
    let text = match value {
        Some(Value::String(text)) => text.trim().to_owned(),
        Some(Value::Number(number)) => number.to_string(),
        _ => return Err(invalid(field, "must be a positive decimal")),
    };
    let quantity = Decimal::from_str(&text)
        .map(|d| d.normalize())
        .map_err(|_| invalid(field, "must be a positive decimal"))?;
    if quantity <= Decimal::ZERO
        || quantity.scale() > 12
        || quantity >= Decimal::from(1_000_000_000_000_i64)
    {
        return Err(invalid(field, "must be a positive decimal"));
    }
    Ok(quantity)
}
