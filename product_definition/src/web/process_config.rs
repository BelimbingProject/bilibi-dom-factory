//! Structured `process_config` draft, validation, rendering, and human-readable
//! summary shared by the Formula and Routing editors.
use super::shared::{
    errors_for, grid_field, hidden_row, icon_action, push_error, render, search_picker, Grid2,
    Grid3, Result, RowBox, Stack, SubSection,
};
use bilibi_factory_inventory::Item;
use bilibi_ui::{Button, Choice, EmptyState, ErrorSummary, Fold, Form, Html};
use rust_decimal::Decimal;
use serde_json::{json, Map, Value};
use std::{
    collections::{HashMap, HashSet},
    str::FromStr,
};

/// Original typed JSON value retained when cloning a revision so untouched
/// non-string values (booleans, numbers, structured tolerances) round-trip
/// without turning into escaped strings.
#[derive(Clone, Debug)]
pub(super) enum OriginalProperty {
    Scalar(String, Value),
    Spec {
        value: Option<(String, Value)>,
        min: Option<(String, Value)>,
        max: Option<(String, Value)>,
    },
}

/// Structured draft for one company-defined physical or technical property.
#[derive(Clone, Debug, Default)]
pub(super) struct PropertyDraft {
    pub(super) key: String,
    pub(super) label: String,
    pub(super) value: String,
    pub(super) unit: String,
    pub(super) min: String,
    pub(super) max: String,
    pub(super) original: Option<OriginalProperty>,
}

/// Structured draft for one tolerance key/value pair.
#[derive(Clone, Debug, Default)]
pub(super) struct ToleranceDraft {
    pub(super) key: String,
    pub(super) value: String,
    pub(super) original: Option<(String, Value)>,
}

/// Structured draft for one process-level material hold rule.
#[derive(Clone, Debug, Default)]
pub(super) struct HoldRuleDraft {
    pub(super) item_id: String,
    pub(super) hours: String,
}

pub(super) struct ProcessEvents<'a> {
    pub(super) change_family: &'a str,
    pub(super) add_tolerance: &'a str,
    pub(super) change_tolerance: &'a str,
    pub(super) remove_tolerance: &'a str,
    pub(super) add_hold: &'a str,
    pub(super) change_hold: &'a str,
    pub(super) remove_hold: &'a str,
}

/// Structured draft for `process_config` shared by Formula and Routing editors.
#[derive(Clone, Debug, Default)]
pub(super) struct ProcessConfigDraft {
    pub(super) process_family: String,
    pub(super) properties: Vec<PropertyDraft>,
    pub(super) tolerances: Vec<ToleranceDraft>,
    pub(super) hold_rules: Vec<HoldRuleDraft>,
    pub(super) output_roles: Map<String, Value>,
}

impl ProcessConfigDraft {
    pub(super) fn from_map(config: &Map<String, Value>) -> Self {
        let mut draft = Self {
            process_family: config
                .get("process_family")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            ..Self::default()
        };
        if let Some(props) = config.get("properties").and_then(Value::as_object) {
            for (key, val) in props {
                match val {
                    Value::Object(spec) => {
                        let as_str = |k: &str| match spec.get(k) {
                            Some(Value::String(s)) => s.clone(),
                            Some(Value::Number(n)) => n.to_string(),
                            Some(Value::Bool(b)) => b.to_string(),
                            _ => String::new(),
                        };
                        let orig = |k: &str| {
                            spec.get(k)
                                .filter(|v| !v.is_null())
                                .map(|v| (as_str(k), v.clone()))
                        };
                        draft.properties.push(PropertyDraft {
                            key: key.clone(),
                            label: as_str("label"),
                            value: as_str("value"),
                            unit: as_str("unit"),
                            min: as_str("min"),
                            max: as_str("max"),
                            original: Some(OriginalProperty::Spec {
                                value: orig("value"),
                                min: orig("min"),
                                max: orig("max"),
                            }),
                        });
                    }
                    Value::String(s) => draft.properties.push(PropertyDraft {
                        key: key.clone(),
                        value: s.clone(),
                        original: Some(OriginalProperty::Scalar(s.clone(), val.clone())),
                        ..PropertyDraft::default()
                    }),
                    Value::Number(n) => {
                        let text = n.to_string();
                        draft.properties.push(PropertyDraft {
                            key: key.clone(),
                            original: Some(OriginalProperty::Scalar(text.clone(), val.clone())),
                            value: text,
                            ..PropertyDraft::default()
                        });
                    }
                    Value::Bool(b) => {
                        let text = b.to_string();
                        draft.properties.push(PropertyDraft {
                            key: key.clone(),
                            original: Some(OriginalProperty::Scalar(text.clone(), val.clone())),
                            value: text,
                            ..PropertyDraft::default()
                        });
                    }
                    _ => {}
                }
            }
        }
        if let Some(tols) = config.get("tolerances").and_then(Value::as_object) {
            for (key, val) in tols {
                let text = match val {
                    Value::String(s) => s.clone(),
                    Value::Number(n) => n.to_string(),
                    Value::Bool(b) => b.to_string(),
                    other => other.to_string(),
                };
                draft.tolerances.push(ToleranceDraft {
                    key: key.clone(),
                    original: Some((text.clone(), val.clone())),
                    value: text,
                });
            }
        }
        if let Some(rules) = config.get("material_hold_rules").and_then(Value::as_object) {
            for (item_key, rule) in rules {
                let push_rule = |draft: &mut Vec<HoldRuleDraft>, entry: &Value| {
                    if let Some(hours) = entry.get("hours").and_then(Value::as_i64) {
                        draft.push(HoldRuleDraft {
                            item_id: item_key.clone(),
                            hours: hours.to_string(),
                        });
                    }
                };
                match rule {
                    Value::Array(list) => {
                        for entry in list {
                            push_rule(&mut draft.hold_rules, entry);
                        }
                    }
                    other => push_rule(&mut draft.hold_rules, other),
                }
            }
        }
        if let Some(roles) = config.get("output_roles").and_then(Value::as_object) {
            draft.output_roles = roles.clone();
        }
        draft
    }

    pub(super) fn to_value(
        &self,
        prefix: &str,
        summary: &mut ErrorSummary,
        errors: &mut HashMap<String, Vec<String>>,
    ) -> Value {
        let mut config = Map::new();
        let family = self.process_family.trim();
        if !family.is_empty() {
            config.insert("process_family".into(), json!(family));
        }
        let mut props_map = Map::new();
        let mut seen_keys = HashSet::new();
        for (idx, row) in self.properties.iter().enumerate() {
            let (key, label, value, unit, min, max) = (
                row.key.trim(),
                row.label.trim(),
                row.value.trim(),
                row.unit.trim(),
                row.min.trim(),
                row.max.trim(),
            );
            if key.is_empty()
                && label.is_empty()
                && value.is_empty()
                && min.is_empty()
                && max.is_empty()
            {
                continue;
            }
            let key_id = format!("{prefix}-prop-{idx}-key");
            if key.is_empty() {
                push_error(summary, errors, &key_id, "Property key cannot be blank.");
                continue;
            }
            if !seen_keys.insert(key.to_owned()) {
                push_error(
                    summary,
                    errors,
                    &key_id,
                    format!("Property key '{key}' is duplicated."),
                );
                continue;
            }
            if value.is_empty() && min.is_empty() && max.is_empty() {
                push_error(
                    summary,
                    errors,
                    &format!("{prefix}-prop-{idx}-value"),
                    format!("Property '{key}' needs a value or min/max range."),
                );
                continue;
            }
            let min_num = parse_bound(
                min,
                &format!("{prefix}-prop-{idx}-min"),
                key,
                "Minimum",
                summary,
                errors,
            );
            let max_num = parse_bound(
                max,
                &format!("{prefix}-prop-{idx}-max"),
                key,
                "Maximum",
                summary,
                errors,
            );
            if let (Some(lo), Some(hi)) = (min_num, max_num) {
                if lo > hi {
                    push_error(
                        summary,
                        errors,
                        &format!("{prefix}-prop-{idx}-min"),
                        format!("Minimum for '{key}' cannot exceed maximum."),
                    );
                }
            }
            if let Some(OriginalProperty::Scalar(orig_text, orig_val)) = &row.original {
                if label.is_empty() && unit.is_empty() && min.is_empty() && max.is_empty() {
                    props_map.insert(
                        key.to_owned(),
                        restore_scalar(value, Some((orig_text, orig_val))),
                    );
                    continue;
                }
            }
            let (orig_val, orig_min, orig_max) = match &row.original {
                Some(OriginalProperty::Scalar(t, v)) => (Some((t.as_str(), v)), None, None),
                Some(OriginalProperty::Spec { value, min, max }) => (
                    value.as_ref().map(|(t, v)| (t.as_str(), v)),
                    min.as_ref().map(|(t, v)| (t.as_str(), v)),
                    max.as_ref().map(|(t, v)| (t.as_str(), v)),
                ),
                None => (None, None, None),
            };
            let mut spec = Map::new();
            if !label.is_empty() {
                spec.insert("label".into(), json!(label));
            }
            if !value.is_empty() {
                spec.insert("value".into(), restore_scalar(value, orig_val));
            }
            if !unit.is_empty() {
                spec.insert("unit".into(), json!(unit));
            }
            if !min.is_empty() {
                spec.insert("min".into(), restore_scalar(min, orig_min));
            }
            if !max.is_empty() {
                spec.insert("max".into(), restore_scalar(max, orig_max));
            }
            props_map.insert(key.to_owned(), Value::Object(spec));
        }
        if !props_map.is_empty() {
            config.insert("properties".into(), Value::Object(props_map));
        }
        let mut tols_map = Map::new();
        let mut seen_tols = HashSet::new();
        for (idx, row) in self.tolerances.iter().enumerate() {
            let (key, val) = (row.key.trim(), row.value.trim());
            if key.is_empty() && val.is_empty() {
                continue;
            }
            let key_id = format!("{prefix}-tol-{idx}-key");
            if key.is_empty() {
                push_error(summary, errors, &key_id, "Tolerance key cannot be blank.");
                continue;
            }
            if !seen_tols.insert(key.to_owned()) {
                push_error(
                    summary,
                    errors,
                    &key_id,
                    format!("Tolerance '{key}' is duplicated."),
                );
                continue;
            }
            if val.is_empty() {
                push_error(
                    summary,
                    errors,
                    &format!("{prefix}-tol-{idx}-value"),
                    format!("Tolerance '{key}' cannot be blank."),
                );
                continue;
            }
            let orig = row.original.as_ref().map(|(t, v)| (t.as_str(), v));
            tols_map.insert(key.to_owned(), restore_tolerance(val, orig));
        }
        if !tols_map.is_empty() {
            config.insert("tolerances".into(), Value::Object(tols_map));
        }
        let mut rules_map = Map::new();
        for (idx, row) in self.hold_rules.iter().enumerate() {
            let (item, hours) = (row.item_id.trim(), row.hours.trim());
            if item.is_empty() && hours.is_empty() {
                continue;
            }
            let Some(item_id) = item.parse::<i64>().ok().filter(|id| *id > 0) else {
                push_error(
                    summary,
                    errors,
                    &format!("{prefix}-hold-{idx}-item"),
                    "Choose an item for the material hold rule.",
                );
                continue;
            };
            let Some(hrs) = hours.parse::<i64>().ok().filter(|h| *h > 0) else {
                push_error(
                    summary,
                    errors,
                    &format!("{prefix}-hold-{idx}-hours"),
                    "Hold duration must be a positive whole number of hours.",
                );
                continue;
            };
            let key = item_id.to_string();
            let entry = json!({"hours": hrs});
            match rules_map.get_mut(&key) {
                None => {
                    rules_map.insert(key, entry);
                }
                Some(Value::Array(list)) => list.push(entry),
                Some(existing) => {
                    let prev = existing.take();
                    *existing = Value::Array(vec![prev, entry]);
                }
            }
        }
        if !rules_map.is_empty() {
            config.insert("material_hold_rules".into(), Value::Object(rules_map));
        }
        if !self.output_roles.is_empty() {
            config.insert(
                "output_roles".into(),
                Value::Object(self.output_roles.clone()),
            );
        }
        Value::Object(config)
    }

    pub(super) fn render_properties_section(
        &self,
        prefix: &str,
        add_event: &str,
        change_event: &str,
        remove_event: &str,
        errors: &HashMap<String, Vec<String>>,
    ) -> Result<Html> {
        let mut rows = Vec::new();
        for (idx, prop) in self.properties.iter().enumerate() {
            let dom = format!("{prefix}-prop-{idx}");
            let mut body = hidden_row("prop", &dom, idx)?;
            let mut key = grid_field(
                format!("{dom}-key"),
                "prop[key]".into(),
                "Property key",
                &prop.key,
            )
            .placeholder("Example: thickness");
            key.errors = errors_for(errors, &format!("{dom}-key"));
            let label = grid_field(
                format!("{dom}-label"),
                "prop[label]".into(),
                "Label (optional)",
                &prop.label,
            )
            .placeholder("Display label");
            let mut value = grid_field(
                format!("{dom}-value"),
                "prop[value]".into(),
                "Nominal / target value",
                &prop.value,
            );
            value.errors = errors_for(errors, &format!("{dom}-value"));
            let unit = grid_field(
                format!("{dom}-unit"),
                "prop[unit]".into(),
                "Unit (optional)",
                &prop.unit,
            )
            .placeholder("Example: mm, %");
            let mut min = grid_field(
                format!("{dom}-min"),
                "prop[min]".into(),
                "Minimum (optional)",
                &prop.min,
            );
            min.attrs.extra.push(("inputmode".into(), "decimal".into()));
            min.errors = errors_for(errors, &format!("{dom}-min"));
            let mut max = grid_field(
                format!("{dom}-max"),
                "prop[max]".into(),
                "Maximum (optional)",
                &prop.max,
            );
            max.attrs.extra.push(("inputmode".into(), "decimal".into()));
            max.errors = errors_for(errors, &format!("{dom}-max"));
            body.push(&render(Grid3 {
                parts: vec![render(key)?, render(label)?, render(unit)?],
            })?);
            body.push(&render(Grid3 {
                parts: vec![render(value)?, render(min)?, render(max)?],
            })?);
            let form_html = render(Form {
                id: &format!("{dom}-form"),
                event: change_event,
                change: true,
                body,
                ..Form::default()
            })?;
            let remove = icon_action(
                &format!("{dom}-remove"),
                "trash",
                "Remove property",
                remove_event,
                "row",
                &idx.to_string(),
            )?;
            rows.push(render(RowBox {
                heading: &format!("Property {}", idx + 1),
                actions: remove,
                body: form_html,
            })?);
        }
        let body = if rows.is_empty() {
            render(EmptyState::missing(
                "No properties defined",
                "Add physical or technical specification properties for this revision.",
            ))?
        } else {
            render(Stack { parts: rows })?
        };
        let add = render(Button {
            id: &format!("{prefix}-add-property"),
            button_type: "button",
            event: add_event,
            body: Html::text("+ Add property"),
            ..Button::default()
        })?;
        render(SubSection {
            title: "Physical & technical properties",
            hint:
                "Company-defined specifications such as target values, units, and min/max bounds.",
            action: add,
            body,
        })
    }

    pub(super) fn render_process_fold(
        &self,
        prefix: &str,
        items: &[Item],
        item_query: &str,
        events: ProcessEvents<'_>,
        errors: &HashMap<String, Vec<String>>,
    ) -> Result<Html> {
        let mut parts = Vec::new();
        let family_field = grid_field(
            format!("{prefix}-process-family"),
            "cfg[process_family]".into(),
            "Process family (optional)",
            &self.process_family,
        );
        parts.push(render(Form {
            id: &format!("{prefix}-cfg-form"),
            event: events.change_family,
            change: true,
            body: render(family_field)?,
            ..Form::default()
        })?);

        let mut tol_rows = Vec::new();
        for (idx, tol) in self.tolerances.iter().enumerate() {
            let dom = format!("{prefix}-tol-{idx}");
            let mut body = hidden_row("tol", &dom, idx)?;
            let mut key = grid_field(
                format!("{dom}-key"),
                "tol[key]".into(),
                "Tolerance key",
                &tol.key,
            );
            key.errors = errors_for(errors, &format!("{dom}-key"));
            let mut val = grid_field(
                format!("{dom}-value"),
                "tol[value]".into(),
                "Value",
                &tol.value,
            );
            val.errors = errors_for(errors, &format!("{dom}-value"));
            body.push(&render(Grid2 {
                parts: vec![render(key)?, render(val)?],
            })?);
            let form_html = render(Form {
                id: &format!("{dom}-form"),
                event: events.change_tolerance,
                change: true,
                body,
                ..Form::default()
            })?;
            let remove = icon_action(
                &format!("{dom}-remove"),
                "trash",
                "Remove tolerance",
                events.remove_tolerance,
                "row",
                &idx.to_string(),
            )?;
            tol_rows.push(render(RowBox {
                heading: &format!("Tolerance {}", idx + 1),
                actions: remove,
                body: form_html,
            })?);
        }
        let add_tol = render(Button {
            id: &format!("{prefix}-add-tolerance"),
            button_type: "button",
            event: events.add_tolerance,
            body: Html::text("+ Add tolerance"),
            ..Button::default()
        })?;
        parts.push(render(SubSection {
            title: "Tolerances",
            hint: "Optional tolerance parameters recorded on the revision.",
            action: add_tol,
            body: render(Stack { parts: tol_rows })?,
        })?);

        let item_choices: Vec<Choice> = items
            .iter()
            .map(|item| Choice::new(&item.title, item.id.to_string()).detail(&item.sku))
            .collect();
        let mut hold_rows = Vec::new();
        for (idx, rule) in self.hold_rules.iter().enumerate() {
            let dom = format!("{prefix}-hold-{idx}");
            let mut body = hidden_row("hold", &dom, idx)?;
            let item_box = search_picker(
                &format!("{dom}-item"),
                "hold",
                "item_id",
                "item_query",
                "Material item",
                &rule.item_id,
                item_query,
                item_choices.clone(),
                errors_for(errors, &format!("{dom}-item")),
            )?;
            let mut hours = grid_field(
                format!("{dom}-hours"),
                "hold[hours]".into(),
                "Minimum hold (hours)",
                &rule.hours,
            );
            hours
                .attrs
                .extra
                .push(("inputmode".into(), "numeric".into()));
            hours.errors = errors_for(errors, &format!("{dom}-hours"));
            body.push(&render(Grid2 {
                parts: vec![item_box, render(hours)?],
            })?);
            let form_html = render(Form {
                id: &format!("{dom}-form"),
                event: events.change_hold,
                change: true,
                body,
                ..Form::default()
            })?;
            let remove = icon_action(
                &format!("{dom}-remove"),
                "trash",
                "Remove hold rule",
                events.remove_hold,
                "row",
                &idx.to_string(),
            )?;
            hold_rows.push(render(RowBox {
                heading: &format!("Hold rule {}", idx + 1),
                actions: remove,
                body: form_html,
            })?);
        }
        let add_hold = render(Button {
            id: &format!("{prefix}-add-hold"),
            button_type: "button",
            event: events.add_hold,
            body: Html::text("+ Add hold rule"),
            ..Button::default()
        })?;
        parts.push(render(SubSection {
            title: "Process hold rules",
            hint: "Minimum aging hours before an input material lot can be consumed without override.",
            action: add_hold,
            body: render(Stack { parts: hold_rows })?,
        })?);

        let has_error = errors.keys().any(|k| {
            k.starts_with(&format!("{prefix}-tol-")) || k.starts_with(&format!("{prefix}-hold-"))
        });
        let summary_text = format!(
            "{} · {} tolerances · {} hold rules",
            if self.process_family.trim().is_empty() {
                "No process family"
            } else {
                self.process_family.trim()
            },
            self.tolerances.len(),
            self.hold_rules.len(),
        );
        render(Fold {
            id: &format!("{prefix}-process-config-fold"),
            title: "Process configuration",
            summary: &summary_text,
            open: has_error
                || !self.process_family.is_empty()
                || !self.tolerances.is_empty()
                || !self.hold_rules.is_empty(),
            body: render(Stack { parts })?,
        })
    }
}

fn parse_bound(
    raw: &str,
    dom: &str,
    key: &str,
    label: &str,
    summary: &mut ErrorSummary,
    errors: &mut HashMap<String, Vec<String>>,
) -> Option<Decimal> {
    if raw.is_empty() {
        return None;
    }
    match Decimal::from_str(raw) {
        Ok(d) => Some(d),
        Err(_) => {
            push_error(
                summary,
                errors,
                dom,
                format!("{label} for '{key}' must be a valid decimal."),
            );
            None
        }
    }
}

/// Human-readable summary of a revision's `process_config`.
pub(super) fn summarize_process_config(config: &Map<String, Value>, items: &[Item]) -> String {
    let mut parts = Vec::new();
    if let Some(family) = config
        .get("process_family")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    {
        parts.push(format!("Family: {family}"));
    }
    if let Some(props) = config.get("properties").and_then(Value::as_object) {
        for (key, value) in props {
            let formatted = match value {
                Value::Object(spec) => {
                    let label = spec
                        .get("label")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .unwrap_or(key);
                    let val = spec
                        .get("value")
                        .filter(|v| !v.is_null())
                        .map(|v| {
                            v.as_str()
                                .map(str::to_owned)
                                .unwrap_or_else(|| v.to_string())
                        })
                        .unwrap_or_default();
                    let unit = spec
                        .get("unit")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty());
                    let bound = |k: &str| match spec.get(k) {
                        Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
                        Some(Value::Number(n)) => Some(n.to_string()),
                        _ => None,
                    };
                    let min = bound("min");
                    let max = bound("max");
                    let mut body = val;
                    if let Some(u) = unit {
                        if !body.is_empty() {
                            body.push(' ');
                        }
                        body.push_str(u);
                    }
                    if min.is_some() || max.is_some() {
                        if !body.is_empty() {
                            body.push(' ');
                        }
                        body.push_str(&format!(
                            "({}..{})",
                            min.as_deref().unwrap_or("—"),
                            max.as_deref().unwrap_or("—")
                        ));
                    }
                    if body.is_empty() {
                        label.to_owned()
                    } else {
                        format!("{label}: {body}")
                    }
                }
                Value::String(s) => format!("{key}: {s}"),
                other => format!("{key}: {other}"),
            };
            parts.push(formatted);
        }
    }
    if let Some(tols) = config.get("tolerances").and_then(Value::as_object) {
        for (key, val) in tols {
            let text = val
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| val.to_string());
            parts.push(format!("Tol {key}: {text}"));
        }
    }
    if let Some(rules) = config.get("material_hold_rules").and_then(Value::as_object) {
        for (item_key, rule) in rules {
            let item_label = item_key
                .parse::<i64>()
                .ok()
                .and_then(|id| items.iter().find(|i| i.id == id))
                .map(|i| i.sku.clone())
                .unwrap_or_else(|| format!("Item {item_key}"));
            let mut push_hours = |entry: &Value| {
                if let Some(hours) = entry.get("hours").and_then(Value::as_i64) {
                    parts.push(format!("Hold {item_label}: {hours}h"));
                }
            };
            match rule {
                Value::Array(list) => {
                    for entry in list {
                        push_hours(entry);
                    }
                }
                other => push_hours(other),
            }
        }
    }
    if parts.is_empty() {
        "—".into()
    } else {
        parts.join(" · ")
    }
}

fn restore_scalar(text: &str, original: Option<(&str, &Value)>) -> Value {
    if let Some((orig_text, orig_val)) = original {
        if text == orig_text.trim() {
            return orig_val.clone();
        }
        match orig_val {
            Value::Bool(_) => match text {
                "true" => return Value::Bool(true),
                "false" => return Value::Bool(false),
                _ => {}
            },
            Value::Number(_) => {
                if let Ok(Value::Number(n)) = serde_json::from_str::<Value>(text) {
                    return Value::Number(n);
                }
            }
            _ => {}
        }
    }
    json!(text)
}

fn restore_tolerance(text: &str, original: Option<(&str, &Value)>) -> Value {
    if let Some((orig_text, orig_val)) = original {
        if text == orig_text.trim() {
            return orig_val.clone();
        }
    }
    if text.starts_with('{') || text.starts_with('[') {
        if let Ok(parsed @ (Value::Object(_) | Value::Array(_))) =
            serde_json::from_str::<Value>(text)
        {
            return parsed;
        }
    }
    restore_scalar(text, original)
}
