//! Private floor fragments and event decoding; mirrors Bilimbi FloorLive.
use askama::Template;
use bilibi_database::{Db, Error, Result};
use bilibi_tenancy::Scope;
use bilibi_ui::{Button, ButtonVariant, Choice, Field, Html, InputKind};
use serde_json::Value;
use std::collections::HashMap;

pub(super) const TOUCH: &str = "min-h-14 px-6 text-base";
pub(super) fn render(value: impl Template) -> Result<Html> {
    Html::render(&value).map_err(|_| Error::Internal)
}
pub(super) fn company(scope: &Scope) -> Result<i64> {
    scope
        .current_company()
        .map(|id| id.get())
        .ok_or(Error::NotFound)
}

/// Operating companies where the role holds `cap`. A desk is not required.
pub(super) async fn companies(db: &Db, scope: &Scope, cap: &str) -> Result<Vec<i64>> {
    let client = db.get().await?;
    let named = bilibi_company::work_companies(&**client, scope, &[cap]).await?;
    Ok(named
        .into_iter()
        .map(|company| company.id.get())
        .filter(|id| *id > 0)
        .collect())
}

/// The desk when it is reachable, otherwise the only reachable company.
pub(super) fn one_company(scope: &Scope, companies: &[i64]) -> Option<i64> {
    scope
        .current_company()
        .map(|id| id.get())
        .filter(|id| companies.contains(id))
        .or_else(|| (companies.len() == 1).then(|| companies[0]))
}
pub(super) async fn can(db: &Db, scope: &Scope, cap: &str) -> Result<bool> {
    let c = db.get().await?;
    Ok(bilibi_authz::decide(&**c, scope, cap).await?.allowed)
}
pub(super) fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value[key].as_str().unwrap_or("")
}
pub(super) fn id(value: &Value, key: &str) -> Option<i64> {
    value[key]
        .as_i64()
        .filter(|v| *v > 0)
        .or_else(|| bilibi_ui::params::positive_id(value[key].as_str()))
}
pub(super) fn form(value: &Value, name: &str) -> bilibi_database::Result<HashMap<String, String>> {
    bilibi_ui::params::form_values_checked(value, name, bilibi_ui::params::FIELD_LIMIT)
        .map_err(bilibi_database::Error::refused)
}
pub(super) fn get<'a>(draft: &'a HashMap<String, String>, key: &str) -> &'a str {
    draft.get(key).map(String::as_str).unwrap_or("")
}
pub(super) fn field(name: &str, key: &str, label: &str, draft: &HashMap<String, String>) -> Field {
    Field::in_form(name, key)
        .id(format!("{name}-{}", key.replace('_', "-")))
        .label(label)
        .value(get(draft, key))
}
pub(super) fn select(
    name: &str,
    key: &str,
    label: &str,
    prompt: &str,
    draft: &HashMap<String, String>,
    options: Vec<Choice>,
) -> Field {
    field(name, key, label, draft)
        .kind(InputKind::Select)
        .prompt(prompt)
        .options(options)
}
pub(super) fn button(label: &str, event: &str, id: &str, primary: bool) -> Result<Html> {
    render(Button {
        button_type: "button",
        class: TOUCH,
        event,
        name: "id",
        value: id,
        body: Html::text(label),
        variant: if primary {
            ButtonVariant::Primary
        } else {
            ButtonVariant::Secondary
        },
        ..Button::default()
    })
}
pub(super) fn limits(value: &Value) -> String {
    [("min", "minimum"), ("target", "target"), ("max", "maximum")]
        .into_iter()
        .filter_map(|(label, key)| {
            value[key]
                .as_str()
                .map(|v| format!("{label} {}", quantity(v)))
        })
        .collect::<Vec<_>>()
        .join(" · ")
}
pub(super) fn request() -> String {
    format!("floor:{}", jiff::Timestamp::now().as_nanosecond())
}
pub(super) fn draft(keys: &[(&str, &str)]) -> HashMap<String, String> {
    let mut result: HashMap<String, String> = keys
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    result.insert("request_id".into(), request());
    result
}

#[derive(Template)]
#[template(path = "floor.html")]
pub(super) struct PageView<'a> {
    pub(super) actions: Html,
    pub(super) body: Html,
    pub(super) error: Html,
    pub(super) flash: bilibi_ui::FlashMap<'a>,
}
#[derive(Template)]
#[template(path = "floor_form.html")]
pub(super) struct FormView<'a> {
    pub(super) id: &'a str,
    pub(super) event: &'a str,
    pub(super) change: &'a str,
    pub(super) fields: Vec<Field>,
    pub(super) choices: Html,
    pub(super) after: Vec<Field>,
    pub(super) submit: &'a str,
    pub(super) cancel: &'a str,
}
#[derive(Template)]
#[template(path = "floor_choices.html")]
pub(super) struct Choices<'a> {
    pub(super) legend: &'a str,
    pub(super) buttons: Html,
    pub(super) empty: &'a str,
}
#[derive(Template)]
#[template(path = "floor_instant.html")]
pub(super) struct InstantView<'a> {
    pub(super) id: &'a str,
    pub(super) value: bilibi_ui::flex_table::Instant,
}

#[derive(Template)]
#[template(path = "floor_picker.html")]
pub(super) struct Picker<'a> {
    pub(super) id: &'a str,
    pub(super) title: &'a str,
    pub(super) actions: Html,
    pub(super) buttons: Html,
    pub(super) empty: Html,
}

// Editable input formatting: strip trailing zeros without thousands separators.
pub(super) fn quantity_input(value: &str) -> &str {
    let trimmed = value.trim();
    if trimmed.contains('.') {
        let stripped = trimmed.trim_end_matches('0').trim_end_matches('.');
        if stripped == "-0" {
            "0"
        } else {
            stripped
        }
    } else if trimmed == "-0" {
        "0"
    } else {
        trimmed
    }
}

// Presentation only: keep arbitrary precision quantities as text with thousands grouping.
pub(super) fn quantity(value: &str) -> String {
    let normalized = quantity_input(value);
    if normalized.is_empty() {
        return String::new();
    }
    let (sign, rest) = if let Some(s) = normalized.strip_prefix('-') {
        ("-", s)
    } else if let Some(s) = normalized.strip_prefix('+') {
        ("+", s)
    } else {
        ("", normalized)
    };
    let (int_part, frac_part) = match rest.split_once('.') {
        Some((i, f)) => (i, Some(f)),
        None => (rest, None),
    };
    let mut out = String::with_capacity(
        sign.len() + int_part.len() + int_part.len() / 3 + frac_part.map_or(0, |f| f.len() + 1),
    );
    out.push_str(sign);
    if int_part.len() > 3 && int_part.bytes().all(|b| b.is_ascii_digit()) {
        for (idx, ch) in int_part.chars().enumerate() {
            if idx > 0 && (int_part.len() - idx).is_multiple_of(3) {
                out.push(',');
            }
            out.push(ch);
        }
    } else {
        out.push_str(int_part);
    }
    if let Some(frac) = frac_part {
        out.push('.');
        out.push_str(frac);
    }
    out
}
