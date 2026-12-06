//! HTML rendering for the Receiving exceptions tab on `/factory/stock`.
use super::{
    action, buttons,
    posting::Catalog,
    render,
    stock::page_sizes,
    stock_exceptions::{
        AcknowledgeForm, ReceivingExceptions, ReceivingLocationForm, ResolveForm,
        ACKNOWLEDGE_FIELDS, RECEIVING_LOCATION_FIELDS, RESOLVE_FIELDS,
    },
    text,
    valuation_shared::format_quantity,
    Ctx, Pages,
};
use crate::{PurchaseReceipt, PurchaseReceiptKind, PurchaseReceiptStatus};
use bilibi_database::{Db, Result};
use bilibi_ui::{
    choices, list_state::PageCounts, status_badge, BadgeKind, Button, ButtonVariant, Card, Cell,
    Choice, Combobox, EmptyState, Fact, Facts, Field, FilterToolbar, FlexRow, FlexTable, Form,
    Html, IconButton, InputKind, ListState, Modal, ModalWidth, Pagination, RecordLink, TableEmpty,
    ToolbarControl,
};

pub(super) async fn render_tab(
    exceptions: &mut ReceivingExceptions,
    pages: &Pages,
    db: &Db,
    ctx: &Ctx<'_>,
    list: &ListState,
    catalog: &Catalog,
    framed: bool,
    manage: bool,
) -> Result<Html> {
    let display = super::valuation_shared::display_context(pages, db, ctx.scope).await?;
    let _ = exceptions
        .columns
        .load(&exceptions.rows, |row| row.id.to_string());

    let mut out = Html::EMPTY;
    let default_loc_label = exceptions.default_location.as_deref().unwrap_or("Not set");
    let mut facts_actions = Vec::new();
    if manage && exceptions.company_id.is_some() {
        facts_actions.push(action(
            "stock-receiving-location-btn",
            "Set receiving location",
            "open_receiving_location",
            None,
        )?);
    }
    let mut summary_body = render(Facts {
        id: "receiving-summary-facts",
        items: vec![
            Fact {
                title: "Open exceptions",
                value: text(&exceptions.open_count.to_string()),
                ..Fact::default()
            },
            Fact {
                title: "Default receiving location",
                value: text(default_loc_label),
                ..Fact::default()
            },
        ],
    })?;
    if !facts_actions.is_empty() {
        summary_body.push(&buttons(facts_actions)?);
    }
    out.push(&render(Card {
        id: "receiving-summary-card",
        class: "mt-4",
        body: summary_body,
        ..Card::default()
    })?);

    let form = list.filters_form();
    let status_filter = form.get("receipt_status").map(String::as_str).unwrap_or("");
    out.push(&render(FilterToolbar {
        class: "mt-4",
        ..FilterToolbar::new(
            "exceptions-filters",
            vec![
                ToolbarControl::search(
                    "exceptions-search",
                    "search",
                    "Search receipts",
                    &form["search"],
                    "Search by receipt, PO, SKU or exception",
                ),
                ToolbarControl::select(
                    "exceptions-status",
                    "receipt_status",
                    "Status",
                    status_filter,
                    choices(&[
                        ("Open exceptions", ""),
                        ("All incoming receipts", "all"),
                        ("Posted", "posted"),
                        ("Pending", "pending"),
                        ("Acknowledged", "acknowledged"),
                        ("Cancelled", "cancelled"),
                    ]),
                ),
            ],
        )
    })?);

    let compact = exceptions.columns.zoom > 0;
    let rows = exceptions
        .rows
        .iter()
        .map(|row| render_row(row, &display, catalog, framed, compact, manage))
        .collect::<Result<Vec<_>>>()?;

    let empty = if exceptions.company_id.is_none() {
        EmptyState::missing(
            "Select a company",
            "Choose a workplace in the top bar to view its receiving exceptions.",
        )
    } else if !list.search.trim().is_empty() || !status_filter.is_empty() {
        let mut empty = EmptyState::missing(
            "No matching purchase receipts",
            "Clear the search or status filter to return to open exceptions.",
        );
        empty.action = action(
            "exceptions-clear-filters",
            "Clear filters",
            "clear_filters",
            None,
        )?;
        empty
    } else {
        EmptyState::missing(
            "No receiving exceptions",
            "All incoming Supply Chain goods receipts have posted or been settled.",
        )
    };

    let mut table = FlexTable::new(
        "receiving-exceptions-table",
        exceptions.columns.flex_columns(),
        rows,
    );
    table.event = "exceptions_grid";
    table.zoom = exceptions.columns.zoom;
    table.suggestions = exceptions.columns.flex_suggestions();
    table.add_query = &exceptions.columns.add_query;
    table.caption = "Purchase receiving log";
    table.framed = false;
    table.actions = manage;
    if exceptions.rows.is_empty() {
        table.empty = Some(TableEmpty::State(empty));
    }
    let mut card = render(table)?;
    card.push(&render(Pagination::new(
        "exceptions-pagination",
        PageCounts::new(list.page, list.page_size, exceptions.total),
        page_sizes(),
    ))?);
    out.push(&render(Card {
        id: "receiving-exceptions-card",
        inner_class: "p-0",
        class: "mt-4",
        body: card,
        ..Card::default()
    })?);

    if let Some(modal) = &exceptions.location_modal {
        out.push(&render_location_modal(modal, catalog)?);
    }
    if let Some(modal) = &exceptions.resolve_modal {
        out.push(&render_resolve_modal(modal, catalog)?);
    }
    if let Some(modal) = &exceptions.acknowledge_modal {
        out.push(&render_acknowledge_modal(modal)?);
    }
    Ok(out)
}

fn render_row(
    row: &PurchaseReceipt,
    display: &bilibi_datetime::DisplayContext,
    catalog: &Catalog,
    framed: bool,
    compact: bool,
    manage: bool,
) -> Result<FlexRow> {
    let id_str = row.id.to_string();
    let kind_word = match row.kind {
        PurchaseReceiptKind::Receipt => "Receipt",
        PurchaseReceiptKind::Reversal => "Reversal",
    };
    let title = format!(
        "{kind_word} #{} · Line {}",
        row.receipt_number, row.line_number
    );
    let receipt_cell = if compact {
        Cell::text(title)
    } else {
        let mut sub = format!("PO #{}", row.order_number);
        if let Some(reference) = row.supplier_reference.as_deref() {
            sub.push_str(&format!(" · {reference}"));
        }
        Cell::text(format!("{title} · {sub}"))
    };

    let item_title = row
        .resolved_item_id
        .and_then(|id| catalog.materials.iter().find(|m| m.item_id == id))
        .map(|m| m.sku.clone())
        .or_else(|| row.event_item_ref.clone())
        .unwrap_or_else(|| row.description.clone());
    let qty_text = format!(
        "{} {}",
        format_quantity(&row.received_quantity),
        row.unit_code
    );
    let item_cell = Cell::text(format!("{item_title} ({qty_text})"));

    let (tone, status_label) = match row.status {
        PurchaseReceiptStatus::Exception => (BadgeKind::Danger, "Exception"),
        PurchaseReceiptStatus::Posted => (BadgeKind::Success, "Posted"),
        PurchaseReceiptStatus::Pending => (BadgeKind::Plain, "Pending"),
        PurchaseReceiptStatus::Acknowledged => (BadgeKind::Neutral, "Acknowledged"),
        PurchaseReceiptStatus::Cancelled => (BadgeKind::Neutral, "Cancelled"),
    };

    let detail_slot = if let Some(tx_id) = row.transaction_id {
        let tx_str = tx_id.to_string();
        let href = format!("/factory/stock/{tx_str}");
        let mut html = render(RecordLink {
            workspace: framed,
            kind: "factory/inventory_movement",
            record_id: &tx_str,
            href: &href,
            class: "font-medium text-link hover:underline",
            body: text(&format!("Movement #{tx_str}")),
        })?;
        if let Some(lot) = row.resolved_lot_code.as_deref() {
            html.push(&text(&format!(" · Lot {lot}")));
        }
        html
    } else {
        text(row.exception_message.as_deref().unwrap_or("—"))
    };

    let mut flex = FlexRow::new(&id_str)
        .cell("receipt", receipt_cell)
        .cell(
            "when",
            super::valuation_shared::instant_cell(display, row.posted_at),
        )
        .cell("item", item_cell)
        .slot("status", status_badge(tone, status_label))
        .slot("detail", detail_slot);
    flex.dom_id = Some(format!("receiving-exception-row-{id_str}"));

    if manage && row.status == PurchaseReceiptStatus::Exception {
        let mut row_actions = Vec::new();
        row_actions.push(render(IconButton {
            id: &format!("retry-exception-{id_str}"),
            event: "retry_purchase_receipt",
            name: "id",
            value: &id_str,
            ..IconButton::new("arrow-path", "Retry receipt")
        })?);
        if row.kind == PurchaseReceiptKind::Receipt {
            row_actions.push(render(IconButton {
                id: &format!("resolve-exception-{id_str}"),
                event: "open_resolve_exception",
                name: "id",
                value: &id_str,
                ..IconButton::new("pencil", "Resolve and post")
            })?);
        }
        row_actions.push(render(IconButton {
            id: &format!("acknowledge-exception-{id_str}"),
            event: "open_acknowledge_exception",
            name: "id",
            value: &id_str,
            ..IconButton::new("x-mark", "Dismiss exception")
        })?);
        flex.actions = buttons(row_actions)?;
    }

    Ok(flex)
}

fn render_location_modal(form: &ReceivingLocationForm, catalog: &Catalog) -> Result<Html> {
    let mut fields = form.errors.render_feedback(
        "receiving-location-error-summary",
        "receiving-location-error-alert",
        RECEIVING_LOCATION_FIELDS,
    )?;
    let options: Vec<Choice> = catalog
        .locations
        .iter()
        .map(|loc| Choice::new(loc.name.clone(), loc.code.clone()).detail(loc.code.clone()))
        .collect();
    fields.push(&render(
        Combobox::new(
            "receiving_location_code",
            "receiving_location[location_code]",
        )
        .label("Default receiving location")
        .value(&form.location_code)
        .placeholder("Search locations")
        .hint("Used when a purchase receipt does not name a warehouse or location. Leave empty to require manual resolution.")
        .options(options)
        .errors(
            form.errors
                .field_errors("location_code", "Receiving location"),
        ),
    )?);
    let body = render(Form {
        id: "receiving-location-form",
        event: "save_receiving_location",
        body: fields,
        actions: buttons(vec![
            render(Button {
                variant: ButtonVariant::Primary,
                id: "receiving-location-submit",
                button_type: "submit",
                working: "Saving…",
                body: text("Save location"),
                ..Button::default()
            })?,
            action(
                "receiving-location-cancel",
                "Cancel",
                "cancel_receiving_location",
                None,
            )?,
        ])?,
        ..Form::default()
    })?;
    render(Modal {
        id: "receiving-location-modal",
        title: "Default receiving location",
        description: "Choose where received purchase order stock is placed when a receipt carries no location.",
        cancel_event: "cancel_receiving_location",
        width: ModalWidth::Narrow,
        close_icon: true,
        body,
        ..Modal::default()
    })
}

fn render_resolve_modal(form: &ResolveForm, catalog: &Catalog) -> Result<Html> {
    let mut fields = form.errors.render_feedback(
        "resolve-error-summary",
        "resolve-error-alert",
        RESOLVE_FIELDS,
    )?;
    fields.push(&render(
        Combobox::new("resolve_item_id", "resolve[item_id]")
            .label("Material")
            .value(&form.item_id)
            .placeholder("Search materials")
            .hint("Choose the stocked material this receipt line adds.")
            .options(catalog.material_choices())
            .errors(form.errors.field_errors("item_id", "Material")),
    )?);
    fields.push(&render(
        Combobox::new("resolve_location_id", "resolve[location_id]")
            .label("Location")
            .value(&form.location_id)
            .placeholder("Search locations")
            .hint("Where the received stock will be placed.")
            .options(catalog.location_choices())
            .errors(form.errors.field_errors("location_id", "Location")),
    )?);
    let unit_options: Vec<(String, String)> = catalog
        .units
        .iter()
        .filter(|u| !u.retired)
        .map(|u| (format!("{} ({})", u.name, u.code), u.id.to_string()))
        .collect();
    fields.push(&render(
        Field::in_form("resolve", "unit_id")
            .kind(InputKind::Select)
            .label("Unit (optional override)")
            .prompt(format!("Use receipt unit ({})", form.unit_code))
            .options(choices(&unit_options))
            .value(&form.unit_id)
            .hint("Leave blank to match the receipt line's unit.")
            .errors(form.errors.field_errors("unit_id", "Unit")),
    )?);
    fields.push(&render(
        Field::in_form("resolve", "lot_code")
            .label("Lot code (lot-tracked only)")
            .value(&form.lot_code)
            .hint("Required only if overriding the automatic lot number on a lot-tracked material.")
            .errors(form.errors.field_errors("lot_code", "Lot code")),
    )?);
    fields.push(&render(
        Field::in_form("resolve", "unit_cost")
            .label("Unit cost per native unit")
            .value(&form.unit_cost)
            .attr("inputmode", "decimal")
            .hint("Optional cost in the item's currency; required when the PO currency differs.")
            .errors(form.errors.field_errors("unit_cost", "Unit cost")),
    )?);

    let description = format!(
        "Receipt #{} · Line {} (PO #{}) · {} · {} {}. {}",
        form.receipt_number,
        form.line_number,
        form.order_number,
        form.description,
        format_quantity(&form.received_quantity),
        form.unit_code,
        form.exception_message
    );
    let body = render(Form {
        id: "resolve-exception-form",
        event: "resolve_purchase_receipt",
        body: fields,
        actions: buttons(vec![
            render(Button {
                variant: ButtonVariant::Primary,
                id: "resolve-exception-submit",
                button_type: "submit",
                working: "Posting…",
                body: text("Resolve and post"),
                ..Button::default()
            })?,
            action(
                "resolve-exception-cancel",
                "Cancel",
                "cancel_resolve_exception",
                None,
            )?,
        ])?,
        ..Form::default()
    })?;
    render(Modal {
        id: "resolve-exception-modal",
        title: "Resolve receiving exception",
        description: &description,
        cancel_event: "cancel_resolve_exception",
        width: ModalWidth::Narrow,
        close_icon: true,
        body,
        ..Modal::default()
    })
}

fn render_acknowledge_modal(form: &AcknowledgeForm) -> Result<Html> {
    let mut fields = form.errors.render_feedback(
        "acknowledge-error-summary",
        "acknowledge-error-alert",
        ACKNOWLEDGE_FIELDS,
    )?;
    fields.push(&render(
        Field::in_form("acknowledge", "reason")
            .kind(InputKind::Textarea)
            .label("Reason")
            .value(&form.reason)
            .required()
            .hint("Explain why this receiving exception is dismissed without posting stock.")
            .errors(form.errors.field_errors("reason", "Reason")),
    )?);
    let description = format!(
        "Dismiss receipt #{} · line {} without creating or reversing stock.",
        form.receipt_number, form.line_number
    );
    let body = render(Form {
        id: "acknowledge-exception-form",
        event: "acknowledge_purchase_receipt",
        body: fields,
        actions: buttons(vec![
            render(Button {
                variant: ButtonVariant::Primary,
                id: "acknowledge-exception-submit",
                button_type: "submit",
                working: "Dismissing…",
                body: text("Dismiss exception"),
                ..Button::default()
            })?,
            action(
                "acknowledge-exception-cancel",
                "Cancel",
                "cancel_acknowledge_exception",
                None,
            )?,
        ])?,
        ..Form::default()
    })?;
    render(Modal {
        id: "acknowledge-exception-modal",
        title: "Dismiss receiving exception",
        description: &description,
        cancel_event: "cancel_acknowledge_exception",
        width: ModalWidth::Narrow,
        close_icon: true,
        body,
        ..Modal::default()
    })
}
