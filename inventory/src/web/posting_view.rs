//! Receipt, transfer, issue, count and location dialogs.
use super::{action, buttons, posting::*, text, Notice};
use bilibi_database::Result;
use bilibi_ui::{
    Button, ButtonVariant, Choice, Combobox, Field, Fold, Form, Html, InputKind, Modal, ModalWidth,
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

pub(super) fn posting_modal(form: &PostForm, catalog: &Catalog) -> Result<Html> {
    let item_id = form.item_id.parse::<i64>().ok();
    let mut fields =
        form.errors
            .render_feedback("posting-error-summary", "posting-error-alert", POST_FIELDS)?;
    fields.push(&super::render(combo(
        "item_id",
        "Material",
        &form.item_id,
        "Stock is recorded against a material.",
        catalog.material_choices(),
        &form.errors.field_errors("item_id", "Material"),
    ))?);
    match form.action {
        PostAction::Transfer => {
            fields.push(&location_combo(
                "from_location_id",
                "From location",
                &form.from_location_id,
                "Where the stock is now.",
                catalog,
                "from_location_id",
                "From location",
                &form.errors,
            )?);
            fields.push(&location_combo(
                "to_location_id",
                "To location",
                &form.to_location_id,
                "Where the stock is going.",
                catalog,
                "to_location_id",
                "To location",
                &form.errors,
            )?);
        }
        PostAction::Receipt | PostAction::Issue | PostAction::Count => {
            let (label, hint) = if form.action == PostAction::Count {
                ("Location counted", "The place you counted.")
            } else {
                ("Location", "Where this quantity sits.")
            };
            fields.push(&location_combo(
                "location_id",
                label,
                &form.location_id,
                hint,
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
                .hint("Unique for this material. This is how you create a lot.")
                .errors(
                    form.errors
                        .field_errors("identity_code", "Lot or unit code"),
                ),
        )?);
    } else {
        fields.push(&super::render(combo(
            "identity_id",
            "Lot or unit",
            &form.identity_id,
            "Leave blank to move unidentified stock.",
            catalog.identity_choices(item_id),
            &form.errors.field_errors("identity_id", "Lot or unit"),
        ))?);
    }
    if form.action == PostAction::Count {
        fields.push(&count_fields(form, catalog, item_id)?);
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
                .hint("A positive quantity in the material's native unit.")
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
                .options(observation_choices())
                .hint("Measured, declared or counted. The ledger keeps the word you choose."),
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
    if form.action == PostAction::Receipt {
        fields.push(&super::render(
            Field::in_form("posting", "unit_cost")
                .label("Unit cost")
                .value(&form.unit_cost)
                .attr("inputmode", "decimal")
                .hint("Optional cost per native unit. Leave blank to book the receipt at zero until you settle it."),
        )?);
        fields.push(&super::render(Fold {
            id: "posting-weigh",
            title: "Weigh ticket",
            summary: "Optional. Gross, tare and net for a weighed receipt.",
            open: form
                .errors
                .banner
                .as_deref()
                .is_some_and(|banner| banner.contains("weigh")),
            body: weigh_fields(form, catalog)?,
        })?);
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
    let body = super::render(Form {
        id: "posting-form",
        event: form.action.event(),
        body: fields,
        actions: buttons(actions)?,
        ..Form::default()
    })?;
    super::render(Modal {
        id: "posting-modal",
        title: form.action.title(),
        description: match form.action {
            PostAction::Receipt => {
                "Posts a receipt. A lot or unit code on the line creates that identity."
            }
            PostAction::Transfer => {
                "Moves stock between two locations and keeps any lot or unit you cite."
            }
            PostAction::Issue => {
                "Draws stock out. An issue and a consumption are the same posting."
            }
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

fn count_fields(form: &PostForm, catalog: &Catalog, item_id: Option<i64>) -> Result<Html> {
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
            .hint("Show book quantity after you choose the material and location. The adjustment is your count minus this figure."),
    )?;
    body.push(&super::render(
        Field::in_form("posting", "counted_quantity")
            .label("Counted quantity")
            .value(&form.counted_quantity)
            .attr("inputmode", "decimal")
            .required()
            .hint("The quantity you found, in the material's native unit.")
            .errors(
                form.errors
                    .field_errors("counted_quantity", "Counted quantity"),
            ),
    )?);
    body.push(&super::render(combo(
        "corrects_transaction_id",
        "Movement to correct",
        &form.corrects_transaction_id,
        "A count adjusts an earlier movement. It does not replace the ledger.",
        catalog.transaction_choices(item_id),
        &form
            .errors
            .field_errors("corrects_transaction_id", "Movement to correct"),
    ))?);
    body.push(&super::render(
        Field::in_form("posting", "reason")
            .label("Reason")
            .kind(InputKind::Textarea)
            .value(&form.reason)
            .required()
            .hint("What the count found, in words a later reader can check.")
            .errors(form.errors.field_errors("reason", "Reason")),
    )?);
    body.push(&super::render(
        Field::in_form("posting", "unit_cost")
            .label("Unit cost of the adjustment")
            .value(&form.unit_cost)
            .attr("inputmode", "decimal")
            .hint("Per native unit. Leave blank to record the quantity change at zero cost.")
            .errors(form.errors.field_errors("unit_cost", "Unit cost")),
    )?);
    Ok(body)
}

fn weigh_fields(form: &PostForm, catalog: &Catalog) -> Result<Html> {
    let mut body = Html::EMPTY;
    for (key, label, value, hint) in [
        (
            "supplier_declared",
            "Supplier declared net",
            &form.supplier_declared,
            "The quantity the supplier stated.",
        ),
        (
            "measured_gross",
            "Measured gross",
            &form.measured_gross,
            "What the scale showed before tare.",
        ),
        (
            "tare",
            "Tare",
            &form.tare,
            "The container weight. Use 0 when there is none.",
        ),
        (
            "net",
            "Measured net",
            &form.net,
            "Gross minus tare. This becomes the received quantity.",
        ),
    ] {
        body.push(&super::render(
            Field::in_form("posting", key)
                .label(label)
                .value(value)
                .attr("inputmode", "decimal")
                .hint(hint),
        )?);
    }
    body.push(&super::render(combo(
        "weigh_unit_id",
        "Weigh unit",
        &form.weigh_unit_id,
        "The unit of the ticket. The measured line must use it.",
        catalog.unit_choices(),
        &[],
    ))?);
    body.push(&super::render(
        Field::in_form("posting", "weighing_point_ref")
            .label("Weighing point")
            .value(&form.weighing_point_ref)
            .hint("The scale or weighbridge reference."),
    )?);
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
            .hint("The name people see when they pick a location.")
            .errors(form.errors.field_errors("name", "Name")),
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
        description:
            "Locations are the places stock can sit. Create one before you receive into it.",
        cancel_event: "cancel_location",
        width: ModalWidth::Narrow,
        close_icon: true,
        body,
        ..Modal::default()
    })
}
