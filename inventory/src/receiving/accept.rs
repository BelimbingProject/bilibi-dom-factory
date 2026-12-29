//! Parsing and idempotent acceptance of Supply Chain receiving events.
use super::{invalid, GOODS_RECEIVED_EVENT, RECEIPT_REVERSED_EVENT, TABLE};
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
    if event.key.is_empty() || event.key.len() > 200 || event.key.chars().any(char::is_control) {
        return Err(invalid("event_key", "is not a receiving event key"));
    }
    let payload = &event.payload;
    if event.name == super::GOODS_RETURNED_EVENT {
        return accept_return(sql, tenant, event).await;
    }
    let expected_kind = match event.name.as_str() {
        GOODS_RECEIVED_EVENT => "receipt",
        RECEIPT_REVERSED_EVENT => "reversal",
        _ => return Err(invalid("event", "is not a receiving event")),
    };
    let kind_text = payload
        .get("kind")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid("kind", "can't be blank"))?;
    if kind_text != expected_kind {
        return Err(invalid("kind", "does not match the receiving event"));
    }
    let company_id = required_id(payload.get("company_id"), "company_id")?;
    let posting_id = required_id(payload.get("posting_id"), "posting_id")?;
    let posted_at_str = required_text(payload.get("posted_at"), "posted_at", 64)?;
    let posted_at: SystemTime = posted_at_str
        .parse::<jiff::Timestamp>()
        .map(SystemTime::from)
        .map_err(|_| invalid("posted_at", "must be a valid ISO timestamp"))?;
    let receipt_id = required_id(payload.get("receipt_id"), "receipt_id")?;
    let receipt_number = required_id(payload.get("receipt_number"), "receipt_number")?;
    let order_id = required_id(payload.get("order_id"), "order_id")?;
    let order_number = required_id(payload.get("order_number"), "order_number")?;
    let supplier_id = required_id(payload.get("supplier_id"), "supplier_id")?;
    let reverses_receipt_id =
        present_id(payload.get("reverses_receipt_id"), "reverses_receipt_id")?;
    if expected_kind == "reversal" && reverses_receipt_id.is_none() {
        return Err(invalid("reverses_receipt_id", "can't be blank"));
    }
    if expected_kind == "receipt" && reverses_receipt_id.is_some() {
        return Err(invalid(
            "reverses_receipt_id",
            "is not accepted on a receipt",
        ));
    }
    let reason = optional_text(payload.get("reason"), 500)?;
    let received_on = required_text(payload.get("received_on"), "received_on", 20)?;
    received_on
        .parse::<jiff::civil::Date>()
        .map_err(|_| invalid("received_on", "must be an ISO date"))?;
    let supplier_reference = optional_text(payload.get("supplier_reference"), 100)?;
    let notes = optional_text(payload.get("notes"), 1000)?;
    let line = payload
        .get("line")
        .and_then(Value::as_object)
        .ok_or_else(|| invalid("line", "must be a receiving line object"))?;
    let receipt_line_id = required_id(line.get("id"), "line.id")?;
    let line_number = i32::try_from(required_id(line.get("line_number"), "line.line_number")?)
        .map_err(|_| invalid("line_number", "is too large"))?;
    let order_line_id = required_id(line.get("order_line_id"), "line.order_line_id")?;
    let order_line_number = i32::try_from(required_id(
        line.get("order_line_number"),
        "line.order_line_number",
    )?)
    .map_err(|_| invalid("order_line_number", "is too large"))?;
    let description = required_text(line.get("description"), "line.description", 500)?;
    let unit_code = required_text(line.get("unit"), "line.unit", 32)?;
    let ordered_quantity = positive_decimal(line.get("ordered_quantity"), "ordered_quantity")?;
    let received_quantity =
        non_negative_decimal(line.get("received_quantity"), "received_quantity")?;
    let rejected_quantity =
        non_negative_decimal(line.get("rejected_quantity"), "rejected_quantity")?;
    if (received_quantity + rejected_quantity).is_zero() {
        return Err(invalid(
            "received_quantity",
            "must have a positive received or rejected quantity",
        ));
    }
    let rejection_reason = optional_text(line.get("rejection_reason"), 500)?;

    // Optional event-carried facts (read before falling back to Purchasing port / settings).
    let event_item_id = present_id(line.get("item_id"), "line.item_id")
        .ok()
        .flatten();
    let event_item_ref = first_text(
        &[
            line.get("sku"),
            line.get("external_item_ref"),
            line.get("item_code"),
        ],
        100,
    );
    let event_location_code = first_text(
        &[
            line.get("location_code"),
            line.get("warehouse_code"),
            payload.get("location_code"),
            payload.get("warehouse_code"),
        ],
        64,
    )
    .map(|code| code.to_uppercase());
    let event_lot_code = first_text(
        &[
            line.get("lot_code"),
            line.get("batch_code"),
            line.get("lot_number"),
            line.get("batch_number"),
        ],
        255,
    );
    let event_unit_cost = line
        .get("unit_cost")
        .and_then(parse_optional_non_negative_decimal)
        .map(|d| d.to_string());
    let event_currency_code = first_text(
        &[line.get("currency_code"), payload.get("currency_code")],
        3,
    )
    .map(|code| code.to_uppercase())
    .filter(|code| code.len() == 3 && code.bytes().all(|b| b.is_ascii_uppercase()));

    bilibi_company::require_writable_in(sql, tenant, company_id, true).await?;

    let ordered_str = ordered_quantity.to_string();
    let received_str = received_quantity.to_string();
    let rejected_str = rejected_quantity.to_string();
    let row = sql
        .query_opt(
            "INSERT INTO factory_inventory_purchase_receipts(\
                tenant_id,company_id,event_key,event_name,kind,posting_id,posted_at,\
                receipt_id,receipt_number,receipt_line_id,line_number,order_id,order_number,\
                order_line_id,order_line_number,supplier_id,reverses_receipt_id,reason,\
                received_on,supplier_reference,notes,description,unit_code,\
                ordered_quantity,received_quantity,rejected_quantity,rejection_reason,\
                event_item_id,event_item_ref,event_location_code,event_lot_code,\
                event_unit_cost,event_currency_code\
             ) VALUES(\
                $1,$2,$3,$4,$5,$6,$7,\
                $8,$9,$10,$11,$12,$13,\
                $14,$15,$16,$17,$18,\
                $19::text::date,$20,$21,$22,$23,\
                $24::text::numeric,$25::text::numeric,$26::text::numeric,$27,\
                $28,$29,$30,$31,\
                $32::text::numeric,$33\
             ) ON CONFLICT DO NOTHING RETURNING id",
            &[
                &tenant,
                &company_id,
                &event.key,
                &event.name,
                &expected_kind,
                &posting_id,
                &posted_at,
                &receipt_id,
                &receipt_number,
                &receipt_line_id,
                &line_number,
                &order_id,
                &order_number,
                &order_line_id,
                &order_line_number,
                &supplier_id,
                &reverses_receipt_id,
                &reason,
                &received_on,
                &supplier_reference,
                &notes,
                &description,
                &unit_code,
                &ordered_str,
                &received_str,
                &rejected_str,
                &rejection_reason,
                &event_item_id,
                &event_item_ref,
                &event_location_code,
                &event_lot_code,
                &event_unit_cost,
                &event_currency_code,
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
            "purchase_receipt_id": id,
            "company_id": company_id,
            "receipt_id": receipt_id,
            "line_number": line_number,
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

fn first_text(candidates: &[Option<&Value>], max: usize) -> Option<String> {
    candidates.iter().flatten().find_map(|value| {
        let text = value.as_str()?.trim();
        (!text.is_empty() && text.chars().count() <= max && !text.chars().any(char::is_control))
            .then(|| text.to_owned())
    })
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

fn parse_optional_non_negative_decimal(value: &Value) -> Option<Decimal> {
    decimal_value(Some(value), "unit_cost")
        .ok()
        .filter(|cost| *cost >= Decimal::ZERO && cost.normalize().scale() <= 12)
}

fn decimal_value(value: Option<&Value>, field: &'static str) -> Result<Decimal, Error> {
    let text = match value {
        Some(Value::String(text)) => text.trim().to_owned(),
        Some(Value::Number(num)) => num.to_string(),
        _ => return Err(invalid(field, "must be a decimal")),
    };
    Decimal::from_str(&text)
        .map(|d| d.normalize())
        .map_err(|_| invalid(field, "must be a decimal"))
}

async fn accept_return(
    sql: &Transaction<'_>,
    tenant: i64,
    event: &Event,
) -> Result<Vec<Change>, Error> {
    let payload = &event.payload;
    let id = |field: &'static str| required_id(payload.get(field), field);
    let company = id("company_id")?;
    let order = id("order_id")?;
    let order_line = id("order_line_id")?;
    let document = id("return_id")?;
    let number = id("return_number")?;
    let line = id("return_line_id")?;
    let unit = required_text(payload.get("unit"), "unit", 32)?;
    let quantity = positive_decimal(payload.get("quantity"), "quantity")?;
    if quantity.scale() > 4 || quantity >= Decimal::from(10_000_000_000_000_000_i64) {
        return Err(invalid(
            "quantity",
            "is outside the purchase line precision",
        ));
    }
    bilibi_company::require_writable_in(sql, tenant, company, true).await?;
    let Some(row) = sql
        .query_opt(
            "INSERT INTO factory_inventory_purchase_receipts(
           tenant_id,company_id,event_key,event_name,kind,posted_at,
           receipt_id,receipt_number,receipt_line_id,order_id,order_line_id,
           description,unit_code,received_quantity,rejected_quantity)
         VALUES($1,$2,$3,$4,'return',$5::text::timestamptz,$6,$7,$8,$9,$10,
                COALESCE((SELECT description FROM factory_inventory_purchase_receipts
                   WHERE tenant_id=$1 AND company_id=$2 AND order_id=$9 AND order_line_id=$10
                     AND kind='receipt' ORDER BY id DESC LIMIT 1),'Returned goods'),
                $11,$12::text::numeric,0)
         ON CONFLICT DO NOTHING RETURNING id",
            &[
                &tenant,
                &company,
                &event.key,
                &event.name,
                &event.recorded_at,
                &document,
                &number,
                &line,
                &order,
                &order_line,
                &unit,
                &quantity.to_string(),
            ],
        )
        .await?
    else {
        return Ok(Vec::new());
    };
    let id: i64 = row.get(0);
    Ok(vec![Change {
        kind: TABLE.into(),
        id,
        old: json!({}),
        new: json!({"purchase_receipt_id": id, "company_id": company, "event_key": event.key,
                    "return_id": document, "return_line_id": line, "quantity": quantity.to_string()}),
    }])
}
