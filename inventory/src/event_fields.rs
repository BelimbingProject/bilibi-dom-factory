//! Shared parsing helpers for inbound Domain event payloads.
use crate::{ledger_request::invalid, Decimal, Error};
use rust_decimal::prelude::FromStr;
use serde_json::Value;

pub(crate) fn require_event_key(key: &str, message: &'static str) -> Result<(), Error> {
    if key.is_empty() || key.len() > 200 || key.chars().any(char::is_control) {
        return Err(invalid("event_key", message));
    }
    Ok(())
}

pub(crate) fn required_id(value: Option<&Value>, field: &'static str) -> Result<i64, Error> {
    value
        .and_then(Value::as_i64)
        .filter(|id| *id > 0)
        .ok_or_else(|| invalid(field, "must be a positive id"))
}

pub(crate) fn present_id(value: Option<&Value>, field: &'static str) -> Result<Option<i64>, Error> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_i64()
            .filter(|id| *id > 0)
            .map(Some)
            .ok_or_else(|| invalid(field, "must be a positive id")),
    }
}

pub(crate) fn required_text(
    value: Option<&Value>,
    field: &'static str,
    max: usize,
) -> Result<String, Error> {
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

/// An optional string field: absent, blank or non-string text is `None`.
pub(crate) fn optional_text(value: Option<&Value>, max: usize) -> Result<Option<String>, Error> {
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

pub(crate) fn first_text(candidates: &[Option<&Value>], max: usize) -> Option<String> {
    candidates.iter().flatten().find_map(|value| {
        let text = value.as_str()?.trim();
        (!text.is_empty() && text.chars().count() <= max && !text.chars().any(char::is_control))
            .then(|| text.to_owned())
    })
}

pub(crate) fn decimal_value(
    value: Option<&Value>,
    field: &'static str,
    message: &'static str,
) -> Result<Decimal, Error> {
    let text = match value {
        Some(Value::String(text)) => text.trim().to_owned(),
        Some(Value::Number(number)) => number.to_string(),
        _ => return Err(invalid(field, message)),
    };
    Decimal::from_str(&text)
        .map(|d| d.normalize())
        .map_err(|_| invalid(field, message))
}

pub(crate) fn positive_value(quantity: Decimal, field: &'static str) -> Result<Decimal, Error> {
    if quantity > Decimal::ZERO {
        Ok(quantity)
    } else {
        Err(invalid(field, "must be a positive decimal"))
    }
}

pub(crate) fn non_negative_value(quantity: Decimal, field: &'static str) -> Result<Decimal, Error> {
    if quantity >= Decimal::ZERO {
        Ok(quantity)
    } else {
        Err(invalid(field, "must be a non-negative decimal"))
    }
}
