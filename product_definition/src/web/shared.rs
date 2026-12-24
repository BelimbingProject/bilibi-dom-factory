//! Shared page helpers, contract invocation, and FlexTable/form builders.
//! Private to the module.
pub(super) use super::process_config::{
    summarize_process_config, HoldRuleDraft, ProcessConfigDraft, ProcessEvents, PropertyDraft,
    ToleranceDraft,
};
use crate::Error;
use askama::Template;
use bilibi_agent_api::{
    page::{Call, PageContracts},
    Error as ContractError,
};
use bilibi_database::{Db, Error as DbError};
use bilibi_factory_inventory::{Item, Unit};
use bilibi_tenancy::Scope;
use bilibi_ui::{
    Alert, BuiltinColumn, Choice, ColumnType, EmptyState, ErrorSummary, Field, FlashMap, FlexRow,
    FlexTable, Html, InputKind, ListColumns, PickerHit, RecordPicker, RecordState, RelatedRecord,
    StatusKind, TableEmpty, NO_FLASH,
};
use serde_json::Value;
use std::collections::HashMap;

pub(super) type Result<T> = std::result::Result<T, DbError>;

pub(super) fn render(fragment: impl Template) -> Result<Html> {
    Html::render(&fragment).map_err(|_| DbError::Internal)
}

pub(super) fn company(scope: &Scope) -> Option<i64> {
    scope.current_company().map(|id| id.get())
}

pub(super) async fn can(db: &Db, scope: &Scope, key: &str) -> Result<bool> {
    let client = db.get().await?;
    Ok(bilibi_authz::decide(&**client, scope, key).await?.allowed)
}

pub(super) fn refusal<T>(
    outcome: std::result::Result<T, Error>,
) -> Result<std::result::Result<T, String>> {
    match outcome {
        Ok(value) => Ok(Ok(value)),
        Err(
            Error::Access(DbError::Unauthorized)
            | Error::Inventory(bilibi_factory_inventory::Error::Access(DbError::Unauthorized)),
        ) => Err(DbError::Unauthorized),
        Err(
            Error::Access(DbError::Forbidden)
            | Error::Inventory(bilibi_factory_inventory::Error::Access(DbError::Forbidden)),
        ) => Ok(Err(bilibi_ui::forbidden("do that"))),
        Err(
            Error::Access(DbError::Conflict)
            | Error::Inventory(bilibi_factory_inventory::Error::Access(DbError::Conflict)),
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

#[derive(Default)]
pub(super) struct Notice {
    flash: Option<(StatusKind, String)>,
    pub(super) error: Option<String>,
}
impl Notice {
    pub(super) fn begin(&mut self) {
        self.flash = None;
    }
    pub(super) fn success(&mut self, message: &str) {
        self.flash = Some((StatusKind::Success, message.into()));
    }
    pub(super) fn fail(&mut self, message: impl Into<String>) {
        self.error = Some(message.into());
    }
    pub(super) fn flash_map(&self) -> FlashMap<'_> {
        let mut map = NO_FLASH;
        if let Some((kind, message)) = &self.flash {
            match kind {
                StatusKind::Success => map.success = message,
                StatusKind::Error => map.error = message,
                StatusKind::Warning => map.warning = message,
                StatusKind::Info => map.info = message,
            }
        }
        map
    }
    pub(super) fn alert(&self, id: &str) -> Result<Html> {
        match &self.error {
            Some(message) => render(Alert {
                kind: StatusKind::Error,
                id,
                class: "mt-4",
                body: Html::text(message),
            }),
            None => Ok(Html::EMPTY),
        }
    }
}

#[derive(Template)]
#[template(path = "page.html")]
pub(super) struct PageView<'a> {
    pub(super) flash: FlashMap<'a>,
    pub(super) id: &'a str,
    pub(super) title: &'a str,
    pub(super) subtitle: &'a str,
    pub(super) actions: Html,
    pub(super) body: Html,
    pub(super) dialog: Html,
}

#[derive(Template)]
#[template(path = "form_card.html")]
pub(super) struct FormCard<'a> {
    pub(super) form_id: &'a str,
    pub(super) event: &'a str,
    pub(super) fields: Vec<Field>,
    pub(super) submit: &'a str,
    pub(super) cancel: bool,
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

pub(super) fn text_field(form: &str, key: &str, label: &str, value: &str) -> Field {
    Field::in_form(form, key)
        .id(format!("{form}-{}", key.replace('_', "-")))
        .label(label)
        .value(value)
}

pub(super) fn grid_field(id: String, name: String, label: &str, value: &str) -> Field {
    let mut field = Field::named(name).id(id).label(label).value(value);
    field.wrapper_class = String::new();
    field
}

#[derive(Clone, Debug)]
pub(super) struct PickerChoices<T> {
    pub(super) by_query: HashMap<String, Vec<T>>,
    pub(super) selected: Vec<T>,
}

impl<T> Default for PickerChoices<T> {
    fn default() -> Self {
        Self {
            by_query: HashMap::new(),
            selected: Vec::new(),
        }
    }
}

impl<T> PickerChoices<T> {
    pub(super) fn clear(&mut self) {
        self.by_query.clear();
        self.selected.clear();
    }
}

pub(super) fn query_key(raw: &str) -> String {
    raw.trim().to_lowercase()
}

impl PickerChoices<Item> {
    pub(super) fn item_choices(&self, query: &str) -> Vec<Choice> {
        self.by_query
            .get(&query_key(query))
            .into_iter()
            .flatten()
            .map(|item| Choice::new(&item.title, item.id.to_string()).detail(&item.sku))
            .collect()
    }

    pub(super) fn item_label(&self, value: &str) -> Option<String> {
        let id = value.trim().parse::<i64>().ok().filter(|id| *id > 0)?;
        self.selected.iter().find(|item| item.id == id).map(|item| {
            Choice::new(&item.title, item.id.to_string())
                .detail(&item.sku)
                .text()
        })
    }
}

impl PickerChoices<Unit> {
    pub(super) fn unit_choices(&self, query: &str) -> Vec<Choice> {
        self.by_query
            .get(&query_key(query))
            .into_iter()
            .flatten()
            .filter(|unit| !unit.retired)
            .map(|unit| Choice::new(&unit.name, unit.id.to_string()).detail(&unit.code))
            .collect()
    }

    pub(super) fn unit_label(&self, value: &str) -> Option<String> {
        let id = value.trim().parse::<i64>().ok().filter(|id| *id > 0)?;
        self.selected.iter().find(|unit| unit.id == id).map(|unit| {
            Choice::new(&unit.name, unit.id.to_string())
                .detail(&unit.code)
                .text()
        })
    }
}

/// A searching chooser. `search_key` is the form field that reloads matches,
/// and the selected value stays visible when it is outside the current page.
#[allow(clippy::too_many_arguments)]
pub(super) fn search_picker(
    id: &str,
    form: &str,
    key: &str,
    search_key: &str,
    label: &str,
    value: &str,
    query: &str,
    options: Vec<Choice>,
    selected_label: Option<String>,
    errors: Vec<String>,
) -> Result<Html> {
    let selected = (!value.is_empty()).then(|| {
        let text = options
            .iter()
            .find(|choice| choice.value == value)
            .map(Choice::text)
            .or(selected_label)
            .unwrap_or_else(|| format!("{label} {value}"));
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
    let hits: Vec<PickerHit> = options
        .into_iter()
        .map(|choice| PickerHit {
            value: choice.value,
            label: choice.label,
            kind_label: choice.detail,
            instant: None,
        })
        .collect();
    render(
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

pub(super) fn textarea_field(form: &str, key: &str, label: &str, hint: &str, value: &str) -> Field {
    text_field(form, key, label, value)
        .kind(InputKind::Textarea)
        .hint(hint)
}

pub(super) fn hidden_row(form: &str, dom_id: &str, index: usize) -> Result<Html> {
    render(
        Field::in_form(form, "row")
            .id(format!("{dom_id}-row"))
            .kind(InputKind::Hidden)
            .value(index.to_string()),
    )
}

pub(super) fn column(id: &str, label: &str) -> BuiltinColumn {
    BuiltinColumn::new(id, label)
}

pub(super) fn count_column(id: &str, label: &str) -> BuiltinColumn {
    let mut column = BuiltinColumn::new(id, label).right();
    column.kind = ColumnType::Integer;
    column
}

pub(super) fn mount_columns(id: &str, builtins: Vec<BuiltinColumn>) -> Result<ListColumns> {
    ListColumns::mount(id, builtins).map_err(|_| DbError::Internal)
}

pub(super) fn grid(
    columns: &mut ListColumns,
    payload: &serde_json::Value,
) -> bilibi_database::Result<()> {
    let _ = columns.handle(
        &bilibi_ui::params::string_values_checked(payload, bilibi_ui::params::FIELD_LIMIT)
            .map_err(bilibi_database::Error::refused)?,
    );
    Ok(())
}

pub(super) fn table(
    id: &str,
    event: &str,
    caption: &str,
    columns: &ListColumns,
    rows: Vec<FlexRow>,
    actions: bool,
    empty: (&str, &str),
) -> Result<Html> {
    table_in("", id, event, caption, columns, rows, actions, empty)
}

pub(super) fn table_in(
    target: &str,
    id: &str,
    event: &str,
    caption: &str,
    columns: &ListColumns,
    rows: Vec<FlexRow>,
    actions: bool,
    empty: (&str, &str),
) -> Result<Html> {
    let none = rows.is_empty();
    let mut table = FlexTable::new(id, columns.flex_columns(), rows);
    table.zoom = columns.zoom;
    table.suggestions = columns.flex_suggestions();
    table.framed = false;
    table.event = event;
    table.target = target;
    table.actions = actions;
    table.caption = caption;
    if none {
        table.empty = Some(TableEmpty::State(EmptyState::missing(empty.0, empty.1)));
    }
    render(table)
}

pub(super) fn text<'a>(payload: &'a serde_json::Value, key: &str) -> Option<&'a str> {
    payload.get(key).and_then(serde_json::Value::as_str)
}

pub(super) fn id(payload: &serde_json::Value) -> Option<i64> {
    bilibi_ui::params::positive_id(text(payload, "id"))
}

pub(super) fn row_index(payload: &serde_json::Value, key: &str) -> Option<usize> {
    text(payload, key).and_then(|v| v.trim().parse().ok())
}

pub(super) fn form(
    payload: &serde_json::Value,
    name: &str,
) -> bilibi_database::Result<HashMap<String, String>> {
    bilibi_ui::params::form_values_checked(payload, name, bilibi_ui::params::FIELD_LIMIT)
        .map_err(bilibi_database::Error::refused)
}

pub(super) fn form_list(payload: &serde_json::Value, full_key: &str) -> Vec<String> {
    payload
        .get(full_key)
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .filter(|v| !v.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

pub(super) fn json(value: &serde_json::Value, pretty: bool) -> String {
    let rendered = if pretty {
        serde_json::to_string_pretty(value)
    } else {
        serde_json::to_string(value)
    };
    rendered.unwrap_or_default()
}

pub(super) fn slot(row: FlexRow, column: &str, text: &str) -> FlexRow {
    row.slot(column, Html::text(text))
}

pub(super) fn pick(posted: &HashMap<String, String>, key: &str) -> String {
    posted.get(key).cloned().unwrap_or_default()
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
    render(btn)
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
