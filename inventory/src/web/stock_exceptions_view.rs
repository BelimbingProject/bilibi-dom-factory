//! HTML rendering for the Receiving exceptions tab on `/factory/stock`.
use super::{
    action, buttons,
    posting::Catalog,
    posting_view::search_picker,
    render,
    stock::page_sizes,
    stock_exceptions::{
        AcknowledgeForm, ReceivingExceptions, ReceivingLocationForm, ResolveForm,
        ACKNOWLEDGE_FIELDS, RECEIVING_LOCATION_FIELDS, RESOLVE_FIELDS,
    },
    stock_view::ExceptionRights,
    text,
    valuation_shared::format_quantity,
    Ctx, Pages,
};
use crate::{PurchaseReceipt, PurchaseReceiptKind, PurchaseReceiptStatus};
use bilibi_database::{Db, Error, Result};
use bilibi_ui::{
    choices, list_state::PageCounts, status_badge, Alert, BadgeKind, Button, ButtonVariant, Card,
    Cell, EmptyState, Fact, Facts, Field, FilterToolbar, FlexRow, FlexTable, Form, Html,
    IconButton, InputKind, ListState, Modal, ModalWidth, Pagination, RecordLink, StatusKind,
    TableEmpty, ToolbarControl,
};

pub(super) async fn render_tab(
    exceptions: &mut ReceivingExceptions,
    pages: &Pages,
    db: &Db,
    ctx: &Ctx<'_>,
    list: &ListState,
    catalog: &Catalog,
    framed: bool,
    rights: ExceptionRights,
) -> Result<Html> {
    let can_dismiss = rights.can_dismiss_priced();
    let can_post_retry = rights.can_post_priced();
    let display = super::valuation_shared::display_context(pages, db, ctx.scope).await?;
    let _ = exceptions
        .columns
        .load(&exceptions.rows, |row| row.id.to_string());

    let mut out = Html::EMPTY;
    let default_loc_label = exceptions.default_location.as_deref().unwrap_or("Not set");
    let mut facts_actions = Vec::new();
    if rights.manage && exceptions.company_id.is_some() {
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

    let has_stock_exception = exceptions
        .rows
        .iter()
        .any(|row| row.status == PurchaseReceiptStatus::Exception && row.moves_stock());
    let has_exception = exceptions
        .rows
        .iter()
        .any(|row| row.status == PurchaseReceiptStatus::Exception);
    if has_stock_exception && !can_post_retry {
        out.push(&render(Alert {
            kind: StatusKind::Info,
            id: "receiving-exception-access",
            class: "mt-4",
            body: text("Retrying or resolving a receipt exception needs both Finance and a stock-posting job such as Warehouse."),
        })?);
    } else if has_exception && !can_dismiss {
        out.push(&render(Alert {
            kind: StatusKind::Info,
            id: "receiving-exception-access",
            class: "mt-4",
            body: text("Retrying a reversal or dismissing a receiving exception needs Finance."),
        })?);
    }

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
        .map(|row| render_row(row, &display, catalog, framed, compact, rights))
        .collect::<Result<Vec<_>>>()?;

    let empty = if exceptions.company_id.is_none() {
        EmptyState::missing(
            "Select a company",
            "Choose a workplace in the top bar to view receiving exceptions.",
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
    )
    .pagination(Pagination::new(
        "exceptions-pagination",
        PageCounts::new(list.page, list.page_size, exceptions.total),
        page_sizes(),
    ));
    table.event = "exceptions_grid";
    table.zoom = exceptions.columns.zoom;
    table.suggestions = exceptions.columns.flex_suggestions();
    table.caption = "Purchase receiving log";
    table.framed = false;
    table.actions = can_dismiss;
    if exceptions.rows.is_empty() {
        table.empty = Some(TableEmpty::State(empty));
    }
    out.push(&render(Card {
        id: "receiving-exceptions-card",
        inner_class: "p-0",
        class: "mt-4",
        body: render(table)?,
        ..Card::default()
    })?);

    if let Some(modal) = exceptions.location_modal.as_ref().filter(|_| rights.manage) {
        out.push(&render_location_modal(modal)?);
    }
    if let Some(modal) = exceptions.resolve_modal.as_ref().filter(|_| can_post_retry) {
        out.push(&render_resolve_modal(modal)?);
    }
    if let Some(modal) = exceptions
        .acknowledge_modal
        .as_ref()
        .filter(|_| can_dismiss)
    {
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
    rights: ExceptionRights,
) -> Result<FlexRow> {
    let can_dismiss = rights.can_dismiss_priced();
    let can_post_retry = rights.can_post_priced();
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
        .and_then(|id| catalog.material_labels.get(&id))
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

    if row.status == PurchaseReceiptStatus::Exception {
        let can_retry = if row.moves_stock() {
            can_post_retry
        } else {
            can_dismiss
        };
        let mut row_actions = Vec::new();
        if can_retry {
            row_actions.push(render(IconButton {
                id: &format!("retry-exception-{id_str}"),
                event: "retry_purchase_receipt",
                name: "id",
                value: &id_str,
                ..IconButton::new("arrow-path", "Retry receipt")
            })?);
        }
        if can_post_retry && row.moves_stock() {
            row_actions.push(render(IconButton {
                id: &format!("resolve-exception-{id_str}"),
                event: "open_resolve_exception",
                name: "id",
                value: &id_str,
                ..IconButton::new("pencil", "Resolve and post")
            })?);
        }
        if can_dismiss {
            row_actions.push(render(IconButton {
                id: &format!("acknowledge-exception-{id_str}"),
                event: "open_acknowledge_exception",
                name: "id",
                value: &id_str,
                ..IconButton::new("x-mark", "Dismiss exception")
            })?);
        }
        if !row_actions.is_empty() {
            flex.actions = buttons(row_actions)?;
        }
    }

    Ok(flex)
}

fn render_location_modal(form: &ReceivingLocationForm) -> Result<Html> {
    let mut fields = form.errors.render_feedback(
        "receiving-location-error-summary",
        "receiving-location-error-alert",
        RECEIVING_LOCATION_FIELDS,
    )?;
    fields.push(&search_picker(
        "receiving_location_code",
        "receiving_location",
        "location_code",
        "location_query",
        "Default receiving location",
        &form.location_code,
        &form.location_query,
        "Leave empty to resolve receipts without a location by hand.",
        form.locations.code_choices(),
        form.locations.code_label(&form.location_code),
        &form
            .errors
            .field_errors("location_code", "Receiving location"),
    )?);
    let body = Form {
        id: "receiving-location-form",
        event: "refresh_receiving_location",
        change: true,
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
    }
    .submit_event("save_receiving_location")
    .map_err(|_| Error::Internal)?;
    render(Modal {
        id: "receiving-location-modal",
        title: "Default receiving location",
        description: "",
        cancel_event: "cancel_receiving_location",
        width: ModalWidth::Narrow,
        close_icon: true,
        body,
        ..Modal::default()
    })
}

fn render_resolve_modal(form: &ResolveForm) -> Result<Html> {
    let mut fields = form.errors.render_feedback(
        "resolve-error-summary",
        "resolve-error-alert",
        RESOLVE_FIELDS,
    )?;
    fields.push(&search_picker(
        "resolve_item_id",
        "resolve",
        "item_id",
        "item_query",
        "Material",
        &form.item_id,
        &form.item_query,
        "",
        form.materials.choices(),
        form.materials.label(&form.item_id),
        &form.errors.field_errors("item_id", "Material"),
    )?);
    fields.push(&search_picker(
        "resolve_location_id",
        "resolve",
        "location_id",
        "location_query",
        "Location",
        &form.location_id,
        &form.location_query,
        "",
        form.locations.id_choices(),
        form.locations.id_label(&form.location_id),
        &form.errors.field_errors("location_id", "Location"),
    )?);
    fields.push(&search_picker(
        "resolve_unit_id",
        "resolve",
        "unit_id",
        "unit_query",
        "Unit (optional override)",
        &form.unit_id,
        &form.unit_query,
        &format!("Leave blank to use the receipt unit ({}).", form.unit_code),
        form.units.choices(),
        form.units.label(&form.unit_id),
        &form.errors.field_errors("unit_id", "Unit"),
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
            .hint("Required when the purchase order currency differs from the material currency.")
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
    let body = Form {
        id: "resolve-exception-form",
        event: "refresh_resolve_exception",
        change: true,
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
    }
    .submit_event("resolve_purchase_receipt")
    .map_err(|_| Error::Internal)?;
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
