//! Parsing and idempotent acceptance of Supply Chain landed-cost events.
use super::{invalid, LANDED_COST_POSTED_EVENT, LANDED_COST_REVERSED_EVENT, TABLE};
use crate::{Decimal, Error};
use bilibi_database::Change;
use bilibi_events::Event;
use rust_decimal::prelude::FromStr;
use serde_json::{json, Value};
use std::time::SystemTime;
use tokio_postgres::Transaction;

pub(crate) async fn accept_event(
    sql: &Transaction<'_>,
    tenant: i64,
    event: &Event,
) -> Result<Vec<Change>, Error> {
    if event.id <= 0 {
        return Err(invalid("event_id", "must be a positive integer"));
    }
    if event.key.is_empty() || event.key.len() > 200 || event.key.chars().any(char::is_control) {
        return Err(invalid("event_key", "is not a landed cost event key"));
    }
    let payload = &event.payload;
    let expected_kind = match event.name.as_str() {
        LANDED_COST_POSTED_EVENT => "allocation",
        LANDED_COST_REVERSED_EVENT => "reversal",
        _ => return Err(invalid("event", "is not a landed cost event")),
    };
    let kind_text = payload
        .get("kind")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid("kind", "can't be blank"))?;
    if kind_text != expected_kind {
        return Err(invalid("kind", "does not match the landed cost event"));
    }

    let company_id = required_id(payload.get("company_id"), "company_id")?;
    let posting_id = required_id(payload.get("posting_id"), "posting_id")?;
    let posted_at_str = required_text(payload.get("posted_at"), "posted_at", 64)?;
    let posted_at: SystemTime = posted_at_str
        .parse::<jiff::Timestamp>()
        .map(SystemTime::from)
        .map_err(|_| invalid("posted_at", "must be a valid ISO timestamp"))?;
    let landed_cost_id = required_id(payload.get("landed_cost_id"), "landed_cost_id")?;
    let landed_cost_number = required_id(payload.get("landed_cost_number"), "landed_cost_number")?;
    let reverses_landed_cost_id = present_id(
        payload.get("reverses_landed_cost_id"),
        "reverses_landed_cost_id",
    )?;
    if expected_kind == "reversal" && reverses_landed_cost_id.is_none() {
        return Err(invalid("reverses_landed_cost_id", "can't be blank"));
    }
    if expected_kind == "allocation" && reverses_landed_cost_id.is_some() {
        return Err(invalid(
            "reverses_landed_cost_id",
            "is not accepted on an allocation",
        ));
    }
    let reason = optional_text(payload.get("reason"), 500)?;
    let effective_on = required_text(payload.get("effective_on"), "effective_on", 20)?;
    effective_on
        .parse::<jiff::civil::Date>()
        .map_err(|_| invalid("effective_on", "must be an ISO date"))?;
    let currency_code =
        required_text(payload.get("currency_code"), "currency_code", 3)?.to_ascii_uppercase();
    if currency_code.len() != 3 || !currency_code.bytes().all(|b| b.is_ascii_uppercase()) {
        return Err(invalid("currency_code", "must be a 3-letter currency code"));
    }
    let supplier_id = present_id(payload.get("supplier_id"), "supplier_id")?;
    let reference = optional_text(payload.get("reference"), 100)?;
    let receipt_id = required_id(payload.get("receipt_id"), "receipt_id")?;
    let receipt_number = present_id(payload.get("receipt_number"), "receipt_number")?;
    let order_id = required_id(payload.get("order_id"), "order_id")?;
    let order_number = present_id(payload.get("order_number"), "order_number")?;
    let order_line_id = required_id(payload.get("order_line_id"), "order_line_id")?;
    let receipt_line_id = required_id(payload.get("receipt_line_id"), "receipt_line_id")?;
    let received_quantity = match payload.get("received_quantity") {
        None | Some(Value::Null) => None,
        other => Some(positive_decimal(other, "received_quantity")?.to_string()),
    };
    let allocated_amount =
        non_negative_decimal(payload.get("allocated_amount"), "allocated_amount")?.to_string();
    let unit_cost_delta =
        non_negative_decimal(payload.get("unit_cost_delta"), "unit_cost_delta")?.to_string();
    let charges = match payload.get("charges") {
        None | Some(Value::Null) => Value::Array(Vec::new()),
        Some(v @ Value::Array(_)) => v.clone(),
        Some(_) => return Err(invalid("charges", "must be a JSON array")),
    };

    bilibi_company::require_writable_in(sql, tenant, company_id, true).await?;

    let row = sql
        .query_opt(
            "INSERT INTO factory_inventory_landed_costs(\
                tenant_id,company_id,event_id,event_key,event_name,kind,posting_id,posted_at,\
                landed_cost_id,landed_cost_number,reverses_landed_cost_id,reason,\
                effective_on,currency_code,supplier_id,reference,\
                receipt_id,receipt_number,order_id,order_number,order_line_id,receipt_line_id,\
                received_quantity,allocated_amount,unit_cost_delta,charges\
             ) VALUES(\
                $1,$2,$3,$4,$5,$6,$7,$8,\
                $9,$10,$11,$12,\
                $13::text::date,$14,$15,$16,\
                $17,$18,$19,$20,$21,$22,\
                $23::text::numeric,$24::text::numeric,$25::text::numeric,$26\
             ) ON CONFLICT DO NOTHING RETURNING id",
            &[
                &tenant,
                &company_id,
                &event.id,
                &event.key,
                &event.name,
                &expected_kind,
                &posting_id,
                &posted_at,
                &landed_cost_id,
                &landed_cost_number,
                &reverses_landed_cost_id,
                &reason,
                &effective_on,
                &currency_code,
                &supplier_id,
                &reference,
                &receipt_id,
                &receipt_number,
                &order_id,
                &order_number,
                &order_line_id,
                &receipt_line_id,
                &received_quantity,
                &allocated_amount,
                &unit_cost_delta,
                &charges,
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
            "landed_cost_event_id": id,
            "company_id": company_id,
            "landed_cost_id": landed_cost_id,
            "receipt_line_id": receipt_line_id,
            "event_key": event.key,
        }),
    }])
}

fn required_id(value: Option<&Value>, field: &'static str) -> Result<i64, Error> {
    value
        .and_then(Value::as_i64)
        .filter(|id| *id > 0)
        .ok_or_else(|| invalid(field, "must be a positive id"))
}

fn present_id(value: Option<&Value>, field: &'static str) -> Result<Option<i64>, Error> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_i64()
            .filter(|id| *id > 0)
            .map(Some)
            .ok_or_else(|| invalid(field, "must be a positive id")),
    }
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

fn optional_text(value: Option<&Value>, max: usize) -> Result<Option<String>, Error> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(value) => {
            let Some(text) = value.as_str().map(str::trim) else {
                return Ok(None);
            };
            if text.is_empty() {
                return Ok(None);
            }
            if text.chars().count() > max {
                return Err(invalid(
                    "text",
                    format!("should be at most {max} character(s)"),
                ));
            }
            Ok(Some(text.to_owned()))
        }
    }
}

fn positive_decimal(value: Option<&Value>, field: &'static str) -> Result<Decimal, Error> {
    let quantity = decimal_value(value, field)?;
    if quantity > Decimal::ZERO {
        Ok(quantity)
    } else {
        Err(invalid(field, "must be a positive decimal"))
    }
}

fn non_negative_decimal(value: Option<&Value>, field: &'static str) -> Result<Decimal, Error> {
    let quantity = decimal_value(value, field)?;
    if quantity >= Decimal::ZERO {
        Ok(quantity)
    } else {
        Err(invalid(field, "must be a non-negative decimal"))
    }
}

fn decimal_value(value: Option<&Value>, field: &'static str) -> Result<Decimal, Error> {
    let text = match value {
        Some(Value::String(text)) => text.trim().to_owned(),
        Some(Value::Number(number)) => number.to_string(),
        _ => return Err(invalid(field, "must be a decimal string")),
    };
    let parsed = Decimal::from_str(&text)
        .map(|d| d.normalize())
        .map_err(|_| invalid(field, "must be a decimal string"))?;
    if parsed.scale() > 12 || parsed >= Decimal::from(1_000_000_000_000_000_i64) {
        return Err(invalid(field, "exceeds supported precision"));
    }
    Ok(parsed)
}
