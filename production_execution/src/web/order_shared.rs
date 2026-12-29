//! Shared helpers for the Production Orders list and detail pages:
//! contract calls, status badges, Product lookups, and Platform UI shells.
use super::shared as s;
use crate::{Order, OrderStatus, Source};
use askama::Template;
use bilibi_agent_api::{
    page::{Call, PageContracts},
    Error as ContractError,
};
use bilibi_database::{Db, Error as DbError, Result};
use bilibi_datetime::{DisplayContext, Format, Precision};
use bilibi_product::{ProductQuery, Products};
use bilibi_tenancy::Scope;
use bilibi_ui::{
    Badge, BadgeKind, Choice, Combobox, ErrorSummary, Field, FlashMap, Html, InputKind,
    PageVariant, PickerHit, RecordPicker, RecordState, RelatedRecord,
};
use serde_json::Value;
use std::{collections::HashMap, time::SystemTime};

pub(super) fn refusal<T>(
    outcome: std::result::Result<T, crate::Error>,
) -> Result<std::result::Result<T, String>> {
    match outcome {
        Ok(value) => Ok(Ok(value)),
        Err(
            crate::Error::Access(DbError::Unauthorized)
            | crate::Error::Inventory(bilibi_factory_inventory::Error::Access(DbError::Unauthorized))
            | crate::Error::ProductDefinition(bilibi_factory_product_definition::Error::Access(
                DbError::Unauthorized,
            )),
        ) => Err(DbError::Unauthorized),
        Err(
            crate::Error::Access(DbError::Forbidden)
            | crate::Error::Inventory(bilibi_factory_inventory::Error::Access(DbError::Forbidden))
            | crate::Error::ProductDefinition(bilibi_factory_product_definition::Error::Access(
                DbError::Forbidden,
            )),
        ) => Ok(Err(bilibi_ui::forbidden("do that"))),
        Err(
            crate::Error::Access(DbError::Conflict)
            | crate::Error::Inventory(bilibi_factory_inventory::Error::Access(DbError::Conflict))
            | crate::Error::ProductDefinition(bilibi_factory_product_definition::Error::Access(
                DbError::Conflict,
            )),
        ) => Ok(Err(bilibi_ui::stale_record().into())),
        Err(error) => Ok(Err(error.to_string())),
    }
}

pub(super) async fn submit_contract(
    contracts: &PageContracts,
    db: &mut Db,
    scope: &Scope,
    credential: &str,
    event: &str,
    contract: &'static str,
    input: &Value,
) -> Result<std::result::Result<Value, String>> {
    let call = Call {
        scope,
        credential,
        service: crate::PAGES,
        event,
        contract,
    };
    match contracts.submit(db, &call, input.clone()).await {
        Ok(value) => Ok(Ok(value)),
        Err(ContractError::Backend(DbError::Unauthorized)) => Err(DbError::Unauthorized),
        Err(ContractError::Backend(error @ DbError::StepUpRequired { .. })) => Err(error),
        Err(ContractError::Forbidden | ContractError::Backend(DbError::Forbidden)) => {
            Ok(Err(bilibi_ui::forbidden("do that")))
        }
        Err(ContractError::Backend(DbError::Conflict)) => Ok(Err(bilibi_ui::stale_record().into())),
        Err(ContractError::InvalidInput(fields)) => {
            let message = fields
                .into_values()
                .flatten()
                .collect::<Vec<_>>()
                .join("; ");
            Ok(Err(if message.is_empty() {
                "Invalid input".into()
            } else {
                message
            }))
        }
        Err(error) => Ok(Err(error.to_string())),
    }
}

pub(super) fn created_execution_hint(order: &Order) -> &'static str {
    if order.awaits_acceptance() {
        "This order was imported and is not released here."
    } else {
        "Release and start this order to record operation executions."
    }
}

pub(super) fn order_status_label(order: &Order) -> &'static str {
    if order.awaits_acceptance() {
        "Imported"
    } else {
        order.status.label()
    }
}

/// A past stage in the status history: an imported order began as Imported.
pub(super) fn past_status_label(status: OrderStatus, origin: Source) -> &'static str {
    if origin == Source::Import && status == OrderStatus::Created {
        "Imported"
    } else {
        status.label()
    }
}

pub(super) fn order_status_badge(order: &Order) -> Result<Html> {
    let kind = match order.status {
        OrderStatus::Created => BadgeKind::Neutral,
        OrderStatus::Released => BadgeKind::Plain,
        OrderStatus::Started => BadgeKind::Warning,
        OrderStatus::Ended => BadgeKind::Success,
    };
    s::render(Badge {
        kind,
        body: Html::text(order_status_label(order)),
        ..Badge::default()
    })
}

pub(super) fn source_label(source: Source) -> &'static str {
    match source {
        Source::Import => "Imported",
        Source::Live => "Recorded",
    }
}

pub(super) fn render_instant(display: &DisplayContext, id: &str, at: SystemTime) -> Result<Html> {
    let ts = jiff::Timestamp::try_from(at).map_err(|_| DbError::Invalid)?;
    let r = display.render(ts, Format::DateTime, Precision::Minute);
    s::render(s::InstantView {
        id,
        value: bilibi_ui::flex_table::Instant::new(
            &r.iso,
            &r.text,
            &r.company,
            &r.utc,
            r.mode.as_str(),
        ),
    })
}

pub(super) fn instant_cell(display: &DisplayContext, at: SystemTime) -> Result<bilibi_ui::Cell> {
    let ts = jiff::Timestamp::try_from(at).map_err(|_| DbError::Invalid)?;
    let r = display.render(ts, Format::DateTime, Precision::Minute);
    Ok(bilibi_ui::Cell::instant(
        bilibi_ui::flex_table::Instant::new(&r.iso, &r.text, &r.company, &r.utc, r.mode.as_str()),
    ))
}

/// Loads Core product `(code, name)` only for the requested `product_ids`;
/// returns an empty map if the viewer does not hold `products.view` so floor
/// viewers never fail, and avoids truncating past 500 Core products.
pub(super) async fn load_product_names_for(
    db: &Db,
    products: &Products,
    scope: &Scope,
    product_ids: &[i64],
) -> Result<HashMap<i64, (String, String)>> {
    let mut needed = std::collections::HashSet::new();
    let mut unique = Vec::new();
    for &id in product_ids {
        if id > 0 && needed.insert(id) {
            unique.push(id);
        }
    }
    if unique.is_empty() {
        return Ok(HashMap::new());
    }
    let client = db.get().await?;
    let mut out = HashMap::with_capacity(unique.len());
    if unique.len() <= 30 {
        for id in unique {
            match products.get(&**client, scope, id).await {
                Ok(product) => {
                    out.insert(product.id, (product.code, product.name));
                }
                Err(DbError::Forbidden) => return Ok(HashMap::new()),
                Err(DbError::NotFound) => {}
                Err(error) => return Err(error),
            }
        }
        return Ok(out);
    }
    let mut offset = 0i64;
    const PAGE: i64 = 500;
    while !needed.is_empty() {
        let query = ProductQuery {
            search: "",
            status: "",
            category: "",
            sort: "",
            desc: false,
            limit: PAGE,
            offset,
        };
        match products.list(&**client, scope, &query).await {
            Ok((list, total)) => {
                let count = list.len() as i64;
                for product in list {
                    if needed.remove(&product.id) {
                        out.insert(product.id, (product.code, product.name));
                    }
                }
                offset += count;
                if count < PAGE || offset >= total {
                    break;
                }
            }
            Err(DbError::Forbidden) => return Ok(HashMap::new()),
            Err(error) => return Err(error),
        }
    }
    Ok(out)
}

pub(super) fn product_label(names: &HashMap<i64, (String, String)>, product_id: i64) -> String {
    match names.get(&product_id) {
        Some((code, name)) => format!("{code} · {name}"),
        None => format!("Product #{product_id}"),
    }
}

pub(super) fn order_item_label(names: &HashMap<i64, (String, String)>, order: &Order) -> String {
    let desc = order
        .description
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty());
    match (order.product_id, desc) {
        (Some(id), Some(extra)) => format!("{} — {extra}", product_label(names, id)),
        (Some(id), None) => product_label(names, id),
        (None, Some(text)) => text.to_owned(),
        (None, None) => "Custom job".to_owned(),
    }
}

pub(super) fn push_error(
    summary: &mut ErrorSummary,
    errors: &mut HashMap<String, Vec<String>>,
    target: &str,
    message: impl Into<String>,
) {
    let message = message.into();
    summary.push(target, &message);
    errors.entry(target.to_owned()).or_default().push(message);
}

pub(super) fn errors_for(errors: &HashMap<String, Vec<String>>, target: &str) -> Vec<String> {
    errors.get(target).cloned().unwrap_or_default()
}

pub(super) fn grid_field(id: String, name: String, label: &str, value: &str) -> Field {
    let mut field = Field::named(name).id(id).label(label).value(value);
    field.wrapper_class = String::new();
    field
}

/// A searching chooser. The selected value stays visible outside the current page.
#[allow(clippy::too_many_arguments)]
pub(super) fn search_picker(
    id: &str,
    form: &str,
    key: &str,
    search_key: &str,
    label: &str,
    value: &str,
    query: &str,
    hits: Vec<Choice>,
    selected_label: Option<String>,
    errors: Vec<String>,
) -> Result<Html> {
    let selected = (!value.is_empty()).then(|| {
        let text = selected_label.unwrap_or_else(|| format!("{label} {value}"));
        (
            value,
            RelatedRecord::new(
                format!("{id}-pill"),
                "",
                value,
                RecordState::Named {
                    label: text,
                    href: None,
                },
            ),
        )
    });
    let hits: Vec<PickerHit> = hits
        .into_iter()
        .map(|choice| PickerHit {
            value: choice.value,
            label: choice.label,
            kind_label: choice.detail,
            instant: None,
        })
        .collect();
    s::render(
        RecordPicker::new(
            id,
            form,
            key,
            label,
            query,
            &hits,
            selected,
            ("", ""),
            errors,
        )
        .search_name(format!("{form}[{search_key}]"))
        .open_on_focus()
        .form_choice(
            Field::in_form(form, key)
                .id(format!("{id}-value"))
                .value(value),
        ),
    )
}

pub(super) fn grid_combobox(
    id: String,
    name: String,
    label: &str,
    value: &str,
    placeholder: &str,
    options: Vec<Choice>,
) -> Combobox {
    let mut combo = Combobox::new(id, name)
        .label(label)
        .value(value)
        .placeholder(placeholder)
        .options(options);
    combo.wrapper_class = String::new();
    combo
}

pub(super) fn icon_action(
    id: &str,
    icon: &str,
    label: &str,
    event: &str,
    name: &str,
    value: &str,
) -> Result<Html> {
    let mut btn = bilibi_ui::IconButton::new(icon, label);
    btn.id = id;
    btn.title = label;
    btn.event = event;
    btn.name = name;
    btn.value = value;
    s::render(btn)
}

pub(super) fn hidden_row(form: &str, dom_id: &str, index: usize) -> Result<Html> {
    s::render(
        Field::in_form(form, "row")
            .id(format!("{dom_id}-row"))
            .kind(InputKind::Hidden)
            .value(index.to_string()),
    )
}

#[derive(Template)]
#[template(
    source = r#"{%- import "components.html" as ui -%}{%- import "feedback.html" as feedback -%}{% call feedback::flash_group(messages=flash) %}{% endcall %}{% call ui::page(id=id, variant=variant) %}{{ back|safe }}{% call ui::header(subtitle=subtitle, title_actions=title_actions, actions=actions) %}{{ title|safe }}{% endcall %}{{ body|safe }}{{ dialog|safe }}{% endcall %}"#,
    ext = "html"
)]
pub(super) struct PageShell<'a> {
    pub(super) flash: FlashMap<'a>,
    pub(super) id: &'a str,
    pub(super) variant: PageVariant,
    pub(super) back: Html,
    pub(super) title: Html,
    pub(super) subtitle: &'a str,
    pub(super) title_actions: Html,
    pub(super) actions: Html,
    pub(super) body: Html,
    pub(super) dialog: Html,
}

#[derive(Template)]
#[template(
    source = r#"<div class="space-y-4">{% for part in parts %}{{ part|safe }}{% endfor %}</div>"#,
    ext = "html"
)]
pub(super) struct Stack {
    pub(super) parts: Vec<Html>,
}

#[derive(Template)]
#[template(
    source = r#"<div class="grid grid-cols-1 gap-3 sm:grid-cols-2">{% for part in parts %}{{ part|safe }}{% endfor %}</div>"#,
    ext = "html"
)]
pub(super) struct Grid2 {
    pub(super) parts: Vec<Html>,
}

#[derive(Template)]
#[template(
    source = r#"<div class="grid grid-cols-1 gap-3 sm:grid-cols-3">{% for part in parts %}{{ part|safe }}{% endfor %}</div>"#,
    ext = "html"
)]
pub(super) struct Grid3 {
    pub(super) parts: Vec<Html>,
}

#[derive(Template)]
#[template(
    source = r#"<div class="bg-surface-sunken p-3 space-y-3"><div class="flex items-center justify-between gap-2"><span class="text-xs font-semibold text-muted">{{ heading }}</span><div class="flex items-center gap-1">{{ actions|safe }}</div></div>{{ body|safe }}</div>"#,
    ext = "html"
)]
pub(super) struct RowBox<'a> {
    pub(super) heading: &'a str,
    pub(super) actions: Html,
    pub(super) body: Html,
}

#[derive(Template)]
#[template(
    source = r#"<div class="flex flex-wrap items-center gap-2">{{ body|safe }}</div>"#,
    ext = "html"
)]
pub(super) struct ButtonRow {
    pub(super) body: Html,
}

#[derive(Template)]
#[template(
    source = r#"<div class="space-y-2"><div class="flex items-center justify-between gap-2"><div><h3 class="text-sm font-semibold text-ink">{{ title }}</h3>{% if !hint.is_empty() %}<p class="text-xs text-muted">{{ hint }}</p>{% endif %}</div>{{ action|safe }}</div>{{ body|safe }}</div>"#,
    ext = "html"
)]
pub(super) struct SubSection<'a> {
    pub(super) title: &'a str,
    pub(super) hint: &'a str,
    pub(super) action: Html,
    pub(super) body: Html,
}
