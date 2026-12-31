//! Receipt, transfer, issue, count and location dialogs.
use super::{action, buttons, posting::*, text, Notice};
use bilibi_database::Result;
use bilibi_ui::{
    Button, ButtonVariant, Choice, Combobox, Field, Form, Html, InputKind, Modal, ModalWidth,
    PickerHit, RecordPicker, RecordState, RelatedRecord,
};
use bilibi_ui::{FlashGroup, Header, PageVariant};

pub(super) fn shell(
    id: &str,
    variant: PageVariant,
    title: &str,
    subtitle: &str,
    back: Html,
    actions: Html,
    notice: &Notice,
    body: Html,
) -> Result<String> {
    let mut content = back;
    content.push(&super::render(Header {
        title: text(title),
        subtitle,
        actions,
        ..Header::default()
    })?);
    if let Some(error) = &notice.error {
        content.push(&super::render(bilibi_ui::Alert {
            kind: bilibi_ui::StatusKind::Error,
            id: "page-error",
            class: "mt-4",
            body: text(error),
        })?);
    }
    content.push(&body);
    let mut html = super::render(FlashGroup {
        id: "flash-group",
        flash: notice.flash_map(),
    })?;
    html.push(&super::render(bilibi_ui::Page {
        id,
        variant,
        body: content,
        ..bilibi_ui::Page::default()
    })?);
    Ok(html.as_str().to_owned())
}

pub(super) fn posting_modal(
    form: &PostForm,
    catalog: &Catalog,
    enters_costs: bool,
) -> Result<Html> {
    let item_id = form.item_id.parse::<i64>().ok();
    let mut fields =
        form.errors
            .render_feedback("posting-error-summary", "posting-error-alert", POST_FIELDS)?;
    fields.push(&search_combo(
        "item_id",
        "item_query",
        "Material",
        &form.item_id,
        &form.item_query,
        "",
        catalog.material_choices(),
        &form.errors.field_errors("item_id", "Material"),
    )?);
    match form.action {
        PostAction::Transfer => {
            fields.push(&location_combo(
                "from_location_id",
                "From location",
                &form.from_location_id,
                "",
                catalog,
                "from_location_id",
                "From location",
                &form.errors,
            )?);
            fields.push(&location_combo(
                "to_location_id",
                "To location",
                &form.to_location_id,
                "",
                catalog,
                "to_location_id",
                "To location",
                &form.errors,
            )?);
        }
        PostAction::Receipt | PostAction::Issue | PostAction::Count => {
            let label = if form.action == PostAction::Count {
                "Location counted"
            } else {
                "Location"
            };
            fields.push(&location_combo(
                "location_id",
                label,
                &form.location_id,
                "",
                catalog,
                "location_id",
                "Location",
                &form.errors,
            )?);
        }
    }
    if form.action == PostAction::Receipt {
        fields.push(&super::render(
            Field::in_form("posting", "identity_kind")
                .label("New lot or unit")
                .kind(InputKind::Select)
                .value(&form.identity_kind)
                .options(vec![Choice::new("Lot", "lot"), Choice::new("Unit", "unit")])
                .hint("Leave the code blank to receive unidentified stock."),
        )?);
        fields.push(&super::render(
            Field::in_form("posting", "identity_code")
                .label("Lot or unit code")
                .value(&form.identity_code)
                .hint("Unique code for this material.")
                .errors(
                    form.errors
                        .field_errors("identity_code", "Lot or unit code"),
                ),
        )?);
    } else {
        fields.push(&search_combo(
            "identity_id",
            "identity_query",
            "Lot or unit",
            &form.identity_id,
            &form.identity_query,
            "Leave blank to move unidentified stock.",
            catalog.identity_choices(item_id),
            &form.errors.field_errors("identity_id", "Lot or unit"),
        )?);
    }
    if form.action == PostAction::Count {
        fields.push(&count_fields(form, catalog, item_id, enters_costs)?);
    } else {
        let unit = item_id
            .and_then(|id| {
                catalog
                    .materials
                    .iter()
                    .find(|material| material.item_id == id)
            })
            .map(|material| material.unit_code.as_str())
            .unwrap_or("native unit");
        fields.push(&super::render(
            Field::in_form("posting", "quantity")
                .label(format!("Quantity ({unit})"))
                .value(&form.quantity)
                .attr("inputmode", "decimal")
                .required()
                .errors(form.errors.field_errors("quantity", "Quantity")),
        )?);
        let observation = if form.observation.is_empty() {
            form.action.observation()
        } else {
            form.observation.as_str()
        };
        fields.push(&super::render(
            Field::in_form("posting", "observation")
                .label("How the quantity was taken")
                .kind(InputKind::Select)
                .value(observation)
                .options(observation_choices()),
        )?);
    }
    fields.push(&super::render(
        Field::in_form("posting", "evidence")
            .label("Source reference")
            .value(&form.evidence)
            .required()
            .hint("The document or note this movement comes from.")
            .errors(form.errors.field_errors("evidence", "Source reference")),
    )?);
    if enters_costs && form.action == PostAction::Receipt {
        fields.push(&super::render(
            Field::in_form("posting", "unit_cost")
                .label("Unit cost")
                .value(&form.unit_cost)
                .attr("inputmode", "decimal")
                .hint("Leave blank to book at zero until settled."),
        )?);
    }
    let mut actions = Vec::new();
    actions.push(super::render(Button {
        variant: ButtonVariant::Primary,
        id: "posting-submit",
        button_type: "submit",
        working: "Saving…",
        body: text(form.action.title()),
        ..Button::default()
    })?);
    // A button event carries no form fields, so the book lookup submits the
    // form. formnovalidate lets it run before the count, reason and source
    // are filled. Enter still uses the primary button above.
    if form.action == PostAction::Count {
        let mut show_book = super::render(Button {
            id: "posting-refresh-book",
            button_type: "submit",
            name: "posting[refresh]",
            value: "1",
            body: text("Show book quantity"),
            ..Button::default()
        })?
        .as_str()
        .to_owned();
        if let Some(end) = show_book.find('>') {
            show_book.insert_str(end, " formnovalidate");
        }
        actions.push(Html::raw(show_book));
    }
    actions.push(action("posting-cancel", "Cancel", "cancel_posting", None)?);
    let body = Form {
        id: "posting-form",
        event: "refresh_posting",
        change: true,
        body: fields,
        actions: buttons(actions)?,
        ..Form::default()
    }
    .submit_event(form.action.event())
    .map_err(|_| bilibi_database::Error::Internal)?;
    super::render(Modal {
        id: "posting-modal",
        title: form.action.title(),
        description: match form.action {
            PostAction::Receipt => "Enter a lot or unit code to create one on this receipt.",
            PostAction::Transfer => {
                "Moves stock between two locations and keeps any lot or unit you cite."
            }
            PostAction::Issue => "Removes stock from a location for an issue or consumption.",
            PostAction::Count => {
                "Posts the difference between the count and the book as a correction."
            }
        },
        cancel_event: "cancel_posting",
        width: ModalWidth::Narrow,
        close_icon: true,
        body,
        ..Modal::default()
    })
}

fn count_fields(
    form: &PostForm,
    catalog: &Catalog,
    item_id: Option<i64>,
    enters_costs: bool,
) -> Result<Html> {
    let book = if form.book_quantity.is_empty() {
        "Not loaded yet".into()
    } else {
        super::valuation_shared::quantity_with_unit(&form.book_quantity, &form.book_unit)
    };
    let mut body = super::render(
        Field::in_form("posting", "book_quantity")
            .label("Book quantity")
            .value(&book)
            .attr("readonly", "readonly")
            .hint("Adjustment equals counted quantity minus this figure."),
    )?;
    body.push(&super::render(
        Field::in_form("posting", "counted_quantity")
            .label("Counted quantity")
            .value(&form.counted_quantity)
            .attr("inputmode", "decimal")
            .required()
            .errors(
                form.errors
                    .field_errors("counted_quantity", "Counted quantity"),
            ),
    )?);
    body.push(&search_combo(
        "corrects_transaction_id",
        "movement_query",
        "Movement to correct",
        &form.corrects_transaction_id,
        &form.movement_query,
        "Adjusts an earlier movement without replacing the ledger.",
        catalog.transaction_choices(item_id),
        &form
            .errors
            .field_errors("corrects_transaction_id", "Movement to correct"),
    )?);
    body.push(&super::render(
        Field::in_form("posting", "reason")
            .label("Reason")
            .kind(InputKind::Textarea)
            .value(&form.reason)
            .required()
            .errors(form.errors.field_errors("reason", "Reason")),
    )?);
    if enters_costs {
        body.push(&super::render(
            Field::in_form("posting", "unit_cost")
                .label("Unit cost")
                .value(&form.unit_cost)
                .attr("inputmode", "decimal")
                .hint("Leave blank to use the current average cost.")
                .errors(form.errors.field_errors("unit_cost", "Unit cost")),
        )?);
    }
    Ok(body)
}

fn location_combo(
    key: &str,
    label: &str,
    value: &str,
    hint: &str,
    catalog: &Catalog,
    error_key: &str,
    error_label: &str,
    errors: &super::valuation_shared::ModalErrors,
) -> Result<Html> {
    super::render(combo(
        key,
        label,
        value,
        hint,
        catalog.location_choices(),
        &errors.field_errors(error_key, error_label),
    ))
}

#[allow(clippy::too_many_arguments)]
pub(super) fn search_picker(
    id: &str,
    form: &str,
    key: &str,
    query_key: &str,
    label: &str,
    value: &str,
    query: &str,
    hint: &str,
    options: Vec<Choice>,
    selected_label: Option<String>,
    errors: &[String],
) -> Result<Html> {
    let selected = (!value.is_empty()).then(|| {
        let text = options
            .iter()
            .find(|choice| choice.value == value)
            .map(Choice::text)
            .or(selected_label)
            .unwrap_or_else(|| format!("#{value}"));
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
    let mut picker = RecordPicker::new(
        id,
        form,
        key,
        label,
        query,
        &hits,
        selected,
        ("", ""),
        errors.to_vec(),
    )
    .search_name(format!("{form}[{query_key}]"))
    .open_on_focus()
    .form_choice(
        Field::in_form(form, key)
            .id(format!("{id}-value"))
            .value(value),
    );
    if !hint.is_empty() {
        picker = picker.hint(hint);
    }
    super::render(picker)
}

#[allow(clippy::too_many_arguments)]
fn search_combo(
    key: &str,
    query_key: &str,
    label: &str,
    value: &str,
    query: &str,
    hint: &str,
    options: Vec<Choice>,
    errors: &[String],
) -> Result<Html> {
    search_picker(
        &format!("posting_{key}"),
        "posting",
        key,
        query_key,
        label,
        value,
        query,
        hint,
        options,
        None,
        errors,
    )
}

fn combo(
    key: &str,
    label: &str,
    value: &str,
    hint: &str,
    options: Vec<Choice>,
    errors: &[String],
) -> Combobox {
    Combobox::new(format!("posting_{key}"), format!("posting[{key}]"))
        .label(label)
        .value(value)
        .hint(hint)
        .placeholder("Search")
        .options(options)
        .errors(errors.to_vec())
}

pub(super) fn location_modal(form: &LocationForm) -> Result<Html> {
    let mut fields = form.errors.render_feedback(
        "location-error-summary",
        "location-error-alert",
        LOCATION_FIELDS,
    )?;
    fields.push(&super::render(
        Field::in_form("location", "code")
            .label("Code")
            .value(&form.code)
            .required()
            .hint("A short code, upper-cased and unique in the company.")
            .errors(form.errors.field_errors("code", "Code")),
    )?);
    fields.push(&super::render(
        Field::in_form("location", "name")
            .label("Name")
            .value(&form.name)
            .required()
            .errors(form.errors.field_errors("name", "Name")),
    )?);
    fields.push(&super::render(
        Field::in_form("location", "cost_center")
            .label("Cost center")
            .value(&form.cost_center)
            .hint("Optional default cost center for non-production movements at this location.")
            .errors(form.errors.field_errors("cost_center", "Cost center")),
    )?);
    let body = super::render(Form {
        id: "location-form",
        event: "create_location",
        body: fields,
        actions: buttons(vec![
            super::render(Button {
                variant: ButtonVariant::Primary,
                id: "location-submit",
                button_type: "submit",
                working: "Saving…",
                body: text("Add location"),
                ..Button::default()
            })?,
            action("location-cancel", "Cancel", "cancel_location", None)?,
        ])?,
        ..Form::default()
    })?;
    super::render(Modal {
        id: "location-modal",
        title: "Add a location",
        description: "",
        cancel_event: "cancel_location",
        width: ModalWidth::Narrow,
        close_icon: true,
        body,
        ..Modal::default()
    })
}
