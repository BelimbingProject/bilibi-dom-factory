//! Parsing and idempotent acceptance of Commerce sales return events.
use super::{invalid, lookup::lookup_deducted, EVENT, TABLE};
use crate::{Decimal, Error, Inventory};
use bilibi_authz::SystemScope;
use bilibi_database::Change;
use bilibi_events::Event;
use rust_decimal::prelude::FromStr;
use serde_json::{json, Value};
use std::time::SystemTime;
use tokio_postgres::Transaction;

pub(crate) async fn accept_event(
    inventory: &Inventory,
    sql: &Transaction<'_>,
    scope: &SystemScope,
    event: &Event,
) -> Result<Vec<Change>, Error> {
    if event.name != EVENT || !matches!(event.version, 1 | 2) {
        return Err(invalid("event", "is not a sales return received event"));
    }
    if event.key.is_empty() || event.key.len() > 200 || event.key.chars().any(char::is_control) {
        return Err(invalid("event_key", "is not a sales return event key"));
    }
    let tenant = scope.tenant();
    let payload = &event.payload;
    if payload.get("status").and_then(Value::as_str) != Some("received") {
        return Err(invalid("status", "must be received"));
    }
    let lines = payload
        .get("lines")
        .and_then(Value::as_array)
        .ok_or_else(|| invalid("lines", "must be one returned line"))?;
    if lines.len() != 1 {
        return Err(invalid("lines", "must be one returned line"));
    }
    let line = lines[0]
        .as_object()
        .ok_or_else(|| invalid("lines", "must be one returned line"))?;

    let Some(product_id) = present_id(line.get("product_id"), "product_id")? else {
        return Ok(Vec::new());
    };
    let company_id = required_id(payload.get("company_id"), "company_id")?;
    let return_id = required_id(payload.get("return_id"), "return_id")?;
    let return_number = required_text(payload.get("return_number"), "return_number", 100)?;
    let revision = required_id(payload.get("revision"), "revision")?;
    let order_id = required_id(payload.get("order_id"), "order_id")?;
    let order_number = required_text(payload.get("order_number"), "order_number", 100)?;
    let line_number = i32::try_from(required_id(line.get("line_number"), "line_number")?)
        .map_err(|_| invalid("line_number", "is too large"))?;
    let order_line_number = i32::try_from(required_id(
        line.get("order_line_number"),
        "order_line_number",
    )?)
    .map_err(|_| invalid("order_line_number", "is too large"))?;

    let deducted = lookup_deducted(sql, tenant, company_id, order_id, product_id).await?;
    if !deducted.recorded
        && inventory
            .sales_material(
                sql,
                scope,
                company_id,
                product_id,
                line.get("product_code").and_then(Value::as_str),
            )
            .await?
            .is_none()
    {
        return Ok(Vec::new());
    }
    let item_id = match deducted.items.as_slice() {
        [id] => Some(*id),
        _ => None,
    };

    let quantity = positive_decimal(line.get("quantity"), "quantity")?;
    let unit_code = required_text(line.get("unit"), "unit", 32)?;
    let description = optional_text(line.get("description"), 500)?
        .unwrap_or_else(|| format!("Returned product #{product_id}"));
    let reference = optional_text(payload.get("reference"), 200)?;
    let reason = optional_text(payload.get("reason"), 500)?;

    let event_location_code = first_text(
        &[line.get("location_code"), payload.get("location_code")],
        64,
    )
    .map(|code| code.to_uppercase());
    let event_lot_code = first_text(&[line.get("lot_code"), line.get("batch_code")], 255);
    let event_condition = detect_condition(payload, line);
    let occurred_at = event
        .recorded_at
        .parse::<jiff::Timestamp>()
        .map(SystemTime::from)
        .unwrap_or_else(|_| SystemTime::now());

    bilibi_company::require_writable_in(sql, tenant, company_id, true).await?;

    let quantity_str = quantity.to_string();
    let row = sql
        .query_opt(
            "INSERT INTO factory_inventory_sales_returns(\
                tenant_id,company_id,event_key,event_name,occurred_at,\
                return_id,return_number,revision,line_number,order_id,order_number,order_line_number,\
                product_id,reference,reason,description,unit_code,quantity,\
                event_location_code,event_lot_code,event_condition,resolved_item_id\
             ) VALUES(\
                $1,$2,$3,$4,$5,\
                $6,$7,$8,$9,$10,$11,$12,\
                $13,$14,$15,$16,$17,$18::text::numeric,\
                $19,$20,$21,$22\
             ) ON CONFLICT DO NOTHING RETURNING id",
            &[
                &tenant,
                &company_id,
                &event.key,
                &event.name,
                &occurred_at,
                &return_id,
                &return_number,
                &revision,
                &line_number,
                &order_id,
                &order_number,
                &order_line_number,
                &product_id,
                &reference,
                &reason,
                &description,
                &unit_code,
                &quantity_str,
                &event_location_code,
                &event_lot_code,
                &event_condition,
                &item_id,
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
        old: json!({}),
        new: json!({
            "sales_return_id": id,
            "company_id": company_id,
            "return_id": return_id,
            "resolved_item_id": item_id,
            "line_number": line_number,
            "event_key": event.key,
        }),
    }])
}

fn detect_condition(payload: &Value, line: &serde_json::Map<String, Value>) -> Option<String> {
    let bool_true = |key: &str| {
        line.get(key).and_then(Value::as_bool) == Some(true)
            || payload.get(key).and_then(Value::as_bool) == Some(true)
    };
    if bool_true("damaged") {
        return Some("damaged".into());
    }
    if bool_true("for_inspection") {
        return Some("for_inspection".into());
    }
    let text = first_text(&[line.get("condition"), payload.get("condition")], 64)?;
    match text.to_ascii_lowercase().as_str() {
        "damaged" | "scrap" | "defective" => Some("damaged".into()),
        "inspection" | "for_inspection" | "quarantine" | "hold" => Some("for_inspection".into()),
        _ => None,
    }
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

fn first_text(candidates: &[Option<&Value>], max: usize) -> Option<String> {
    candidates.iter().flatten().find_map(|value| {
        let text = value.as_str()?.trim();
        (!text.is_empty() && text.chars().count() <= max && !text.chars().any(char::is_control))
            .then(|| text.to_owned())
    })
}

fn positive_decimal(value: Option<&Value>, field: &'static str) -> Result<Decimal, Error> {
    let text = match value {
        Some(Value::String(text)) => text.trim().to_owned(),
        Some(Value::Number(num)) => num.to_string(),
        _ => return Err(invalid(field, "must be a positive decimal")),
    };
    let quantity =
        Decimal::from_str(&text).map_err(|_| invalid(field, "must be a positive decimal"))?;
    if quantity > Decimal::ZERO {
        Ok(quantity)
    } else {
        Err(invalid(field, "must be a positive decimal"))
    }
}
