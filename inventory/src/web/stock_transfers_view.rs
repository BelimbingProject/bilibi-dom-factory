//! HTML rendering for the Transfer exceptions tab on `/factory/stock`.
use super::{
    action, buttons,
    posting::Catalog,
    posting_catalog::kind_label,
    render,
    stock::page_sizes,
    stock_transfers::{
        AcknowledgeTransferForm, ResolveTransferForm, TransferExceptions,
        ACKNOWLEDGE_TRANSFER_FIELDS, RESOLVE_TRANSFER_FIELDS,
    },
    text,
    valuation_shared::format_quantity,
    Ctx, Pages,
};
use crate::{WarehouseTransfer, WarehouseTransferKind, WarehouseTransferStatus};
use bilibi_database::{Db, Result};
use bilibi_ui::{
    choices, list_state::PageCounts, status_badge, BadgeKind, Button, ButtonVariant, Card, Cell,
    Choice, Combobox, EmptyState, Fact, Facts, Field, FilterToolbar, FlexRow, FlexTable, Form,
    Html, IconButton, InputKind, ListState, Modal, ModalWidth, Pagination, RecordLink, TableEmpty,
    ToolbarControl,
};

pub(super) async fn render_tab(
    transfers: &mut TransferExceptions,
    pages: &Pages,
    db: &Db,
    ctx: &Ctx<'_>,
    list: &ListState,
    catalog: &Catalog,
    framed: bool,
    manage: bool,
) -> Result<Html> {
    let display = super::valuation_shared::display_context(pages, db, ctx.scope).await?;
    let _ = transfers
        .columns
        .load(&transfers.rows, |row| row.id.to_string());

    let mut out = Html::EMPTY;
    let summary_body = render(Facts {
        id: "transfer-summary-facts",
        items: vec![Fact {
            title: "Open exceptions",
            value: text(&transfers.open_count.to_string()),
            ..Fact::default()
        }],
    })?;
    out.push(&render(Card {
        id: "transfer-summary-card",
        class: "mt-4",
        body: summary_body,
        ..Card::default()
    })?);

    let form = list.filters_form();
    let status_filter = form
        .get("transfer_status")
        .map(String::as_str)
        .unwrap_or("");
    out.push(&render(FilterToolbar {
        class: "mt-4",
        ..FilterToolbar::new(
            "transfer-exceptions-filters",
            vec![
                ToolbarControl::search(
                    "transfer-exceptions-search",
                    "search",
                    "Search transfers",
                    &form["search"],
                    "Search by transfer order, SKU, lot, location or exception",
                ),
                ToolbarControl::select(
                    "transfer-exceptions-status",
                    "transfer_status",
                    "Status",
                    status_filter,
                    choices(&[
                        ("Open exceptions", ""),
                        ("All transfer events", "all"),
                        ("Posted", "posted"),
                        ("Pending", "pending"),
                        ("Acknowledged", "acknowledged"),
                    ]),
                ),
            ],
        )
    })?);

    let compact = transfers.columns.zoom > 0;
    let rows = transfers
        .rows
        .iter()
        .map(|row| render_row(row, &display, catalog, framed, compact, manage))
        .collect::<Result<Vec<_>>>()?;

    let empty = if transfers.company_id.is_none() {
        EmptyState::missing(
            "Select a company",
            "Choose a workplace in the top bar to view its warehouse transfer exceptions.",
        )
    } else if !list.search.trim().is_empty() || !status_filter.is_empty() {
        let mut empty = EmptyState::missing(
            "No matching warehouse transfers",
            "Clear the search or status filter to return to open exceptions.",
        );
        empty.action = action(
            "transfer-exceptions-clear-filters",
            "Clear filters",
            "clear_filters",
            None,
        )?;
        empty
    } else {
        EmptyState::missing(
            "No transfer exceptions",
            "All incoming Supply Chain warehouse transfer events have posted or been settled.",
        )
    };

    let mut table = FlexTable::new(
        "transfer-exceptions-table",
        transfers.columns.flex_columns(),
        rows,
    );
    table.event = "transfers_grid";
    table.zoom = transfers.columns.zoom;
    table.suggestions = transfers.columns.flex_suggestions();
    table.add_query = &transfers.columns.add_query;
    table.caption = "Warehouse transfer log";
    table.framed = false;
    table.actions = manage;
    if transfers.rows.is_empty() {
        table.empty = Some(TableEmpty::State(empty));
    }
    let mut card = render(table)?;
    card.push(&render(Pagination::new(
        "transfer-exceptions-pagination",
        PageCounts::new(list.page, list.page_size, transfers.total),
        page_sizes(),
    ))?);
    out.push(&render(Card {
        id: "transfer-exceptions-card",
        inner_class: "p-0",
        class: "mt-4",
        body: card,
        ..Card::default()
    })?);

    if let Some(modal) = &transfers.resolve_modal {
        out.push(&render_resolve_modal(modal, catalog)?);
    }
    if let Some(modal) = &transfers.acknowledge_modal {
        out.push(&render_acknowledge_modal(modal)?);
    }
    Ok(out)
}

fn kind_title(row: &WarehouseTransfer) -> String {
    match row.kind {
        WarehouseTransferKind::Shipment => format!(
            "TO #{} · Shipment #{} · Line {}",
            row.transfer_number,
            row.shipment_number.unwrap_or(0),
            row.line_number
        ),
        WarehouseTransferKind::Receipt => format!(
            "TO #{} · Receipt #{} · Line {}",
            row.transfer_number,
            row.receipt_number.unwrap_or(0),
            row.line_number
        ),
        WarehouseTransferKind::Close => format!(
            "TO #{} · Close · Part {}",
            row.transfer_number, row.line_number
        ),
    }
}

fn route_summary(row: &WarehouseTransfer) -> String {
    match row.kind {
        WarehouseTransferKind::Shipment => format!(
            "{} -> {}",
            row.source_location_code, row.in_transit_location_code
        ),
        WarehouseTransferKind::Receipt => format!(
            "{} -> {}",
            row.in_transit_location_code, row.destination_location_code
        ),
        WarehouseTransferKind::Close => {
            if row.quantity.is_some() {
                format!("{} (variance write-off)", row.in_transit_location_code)
            } else {
                "No variance".into()
            }
        }
    }
}

fn render_row(
    row: &WarehouseTransfer,
    display: &bilibi_datetime::DisplayContext,
    catalog: &Catalog,
    framed: bool,
    compact: bool,
    manage: bool,
) -> Result<FlexRow> {
    let id_str = row.id.to_string();
    let title = kind_title(row);
    let transfer_cell = if compact {
        Cell::text(title)
    } else if let Some(carrier) = row.carrier_reference.as_deref() {
        Cell::text(format!("{title} · {carrier}"))
    } else {
        Cell::text(title)
    };

    let item_cell = match (&row.quantity, &row.unit_code) {
        (Some(qty), Some(unit)) => {
            let item_title = row
                .resolved_item_id
                .and_then(|id| catalog.materials.iter().find(|m| m.item_id == id))
                .map(|m| m.sku.clone())
                .or_else(|| row.item_ref.clone())
                .or_else(|| row.description.clone())
                .unwrap_or_else(|| "—".into());
            let mut label = format!("{item_title} ({} {unit})", format_quantity(qty));
            if let Some(lot) = row.resolved_lot_code.as_deref().or(row.lot_code.as_deref()) {
                label.push_str(&format!(" · Lot {lot}"));
            }
            Cell::text(label)
        }
        _ => Cell::text("—"),
    };

    let route_cell = Cell::text(route_summary(row));

    let (tone, status_label) = match row.status {
        WarehouseTransferStatus::Exception => (BadgeKind::Danger, "Exception"),
        WarehouseTransferStatus::Posted => (BadgeKind::Success, "Posted"),
        WarehouseTransferStatus::Pending => (BadgeKind::Plain, "Pending"),
        WarehouseTransferStatus::Acknowledged => (BadgeKind::Neutral, "Acknowledged"),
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
    } else if row.kind == WarehouseTransferKind::Close && row.quantity.is_none() {
        text(
            row.reason
                .as_deref()
                .unwrap_or("Closed with zero transit balance"),
        )
    } else {
        text(row.exception_message.as_deref().unwrap_or("—"))
    };

    let mut flex = FlexRow::new(&id_str)
        .cell("transfer", transfer_cell)
        .cell(
            "when",
            super::valuation_shared::instant_cell(display, row.occurred_at),
        )
        .cell("item", item_cell)
        .cell("route", route_cell)
        .slot("status", status_badge(tone, status_label))
        .slot("detail", detail_slot);
    flex.dom_id = Some(format!("transfer-exception-row-{id_str}"));

    if manage && row.status == WarehouseTransferStatus::Exception {
        let mut row_actions = Vec::new();
        row_actions.push(render(IconButton {
            id: &format!("retry-transfer-exception-{id_str}"),
            event: "retry_warehouse_transfer",
            name: "id",
            value: &id_str,
            ..IconButton::new("arrow-path", "Retry transfer")
        })?);
        if row.quantity.is_some() {
            row_actions.push(render(IconButton {
                id: &format!("resolve-transfer-exception-{id_str}"),
                event: "open_resolve_transfer_exception",
                name: "id",
                value: &id_str,
                ..IconButton::new("pencil", "Resolve and post")
            })?);
        }
        row_actions.push(render(IconButton {
            id: &format!("acknowledge-transfer-exception-{id_str}"),
            event: "open_acknowledge_transfer_exception",
            name: "id",
            value: &id_str,
            ..IconButton::new("x-mark", "Dismiss exception")
        })?);
        flex.actions = buttons(row_actions)?;
    }

    Ok(flex)
}

fn render_resolve_modal(form: &ResolveTransferForm, catalog: &Catalog) -> Result<Html> {
    let mut fields = form.errors.render_feedback(
        "resolve-transfer-error-summary",
        "resolve-transfer-error-alert",
        RESOLVE_TRANSFER_FIELDS,
    )?;
    let selected_item = form.item_id.parse::<i64>().ok();
    fields.push(&render(
        Combobox::new("resolve_transfer_item_id", "resolve_transfer[item_id]")
            .label("Material")
            .value(&form.item_id)
            .placeholder("Search materials")
            .hint("Choose the stocked material this transfer line moves.")
            .options(catalog.material_choices())
            .errors(form.errors.field_errors("item_id", "Material")),
    )?);
    let (from_label, from_hint) = if form.kind == WarehouseTransferKind::Close {
        (
            "In-transit location",
            "Location where the remaining transit variance will be written off.",
        )
    } else {
        ("From location", "Stock location this movement leaves.")
    };
    fields.push(&render(
        Combobox::new(
            "resolve_transfer_from_location_id",
            "resolve_transfer[from_location_id]",
        )
        .label(from_label)
        .value(&form.from_location_id)
        .placeholder("Search locations")
        .hint(from_hint)
        .options(catalog.location_choices())
        .errors(form.errors.field_errors("from_location_id", from_label)),
    )?);
    if form.kind != WarehouseTransferKind::Close {
        fields.push(&render(
            Combobox::new(
                "resolve_transfer_to_location_id",
                "resolve_transfer[to_location_id]",
            )
            .label("To location")
            .value(&form.to_location_id)
            .placeholder("Search locations")
            .hint("Stock location this movement arrives at.")
            .options(catalog.location_choices())
            .errors(form.errors.field_errors("to_location_id", "To location")),
        )?);
    }
    let unit_options: Vec<(String, String)> = catalog
        .units
        .iter()
        .filter(|u| !u.retired)
        .map(|u| (format!("{} ({})", u.name, u.code), u.id.to_string()))
        .collect();
    fields.push(&render(
        Field::in_form("resolve_transfer", "unit_id")
            .kind(InputKind::Select)
            .label("Unit (optional override)")
            .prompt(format!("Use transfer unit ({})", form.unit_code))
            .options(choices(&unit_options))
            .value(&form.unit_id)
            .hint("Leave blank to match the event's unit.")
            .errors(form.errors.field_errors("unit_id", "Unit")),
    )?);
    let lot_options: Vec<Choice> = catalog
        .identities
        .iter()
        .filter(|row| selected_item.is_none_or(|id| row.identity.item_id == id))
        .map(|row| {
            Choice::new(&row.identity.code, &row.identity.code).detail(format!(
                "{} · {}",
                row.sku,
                kind_label(row.identity.kind)
            ))
        })
        .collect();
    fields.push(&render(
        Combobox::new("resolve_transfer_lot_code", "resolve_transfer[lot_code]")
            .label("Lot or unit code")
            .value(&form.lot_code)
            .placeholder("Search lots")
            .hint(
                "Leave blank to keep the event's lot, or choose an existing lot for this material.",
            )
            .options(lot_options)
            .errors(form.errors.field_errors("lot_code", "Lot code")),
    )?);

    let description = format!(
        "Transfer order #{} · Line {} · {} {}. {}",
        form.transfer_number,
        form.line_number,
        format_quantity(&form.quantity),
        form.unit_code,
        form.exception_message
    );
    let body = render(Form {
        id: "resolve-transfer-exception-form",
        event: "resolve_warehouse_transfer",
        body: fields,
        actions: buttons(vec![
            render(Button {
                variant: ButtonVariant::Primary,
                id: "resolve-transfer-exception-submit",
                button_type: "submit",
                working: "Posting…",
                body: text("Resolve and post"),
                ..Button::default()
            })?,
            action(
                "resolve-transfer-exception-cancel",
                "Cancel",
                "cancel_resolve_transfer_exception",
                None,
            )?,
        ])?,
        ..Form::default()
    })?;
    render(Modal {
        id: "resolve-transfer-exception-modal",
        title: "Resolve transfer exception",
        description: &description,
        cancel_event: "cancel_resolve_transfer_exception",
        width: ModalWidth::Narrow,
        close_icon: true,
        body,
        ..Modal::default()
    })
}

fn render_acknowledge_modal(form: &AcknowledgeTransferForm) -> Result<Html> {
    let mut fields = form.errors.render_feedback(
        "acknowledge-transfer-error-summary",
        "acknowledge-transfer-error-alert",
        ACKNOWLEDGE_TRANSFER_FIELDS,
    )?;
    fields.push(&render(
        Field::in_form("acknowledge_transfer", "reason")
            .kind(InputKind::Textarea)
            .label("Reason")
            .value(&form.reason)
            .required()
            .hint(
                "Explain why this warehouse transfer exception is dismissed without moving stock.",
            )
            .errors(form.errors.field_errors("reason", "Reason")),
    )?);
    let description = format!(
        "Dismiss transfer order #{} ({} line {}) without posting stock.",
        form.transfer_number,
        form.kind.as_str(),
        form.line_number
    );
    let body = render(Form {
        id: "acknowledge-transfer-exception-form",
        event: "acknowledge_warehouse_transfer",
        body: fields,
        actions: buttons(vec![
            render(Button {
                variant: ButtonVariant::Primary,
                id: "acknowledge-transfer-exception-submit",
                button_type: "submit",
                working: "Dismissing…",
                body: text("Dismiss exception"),
                ..Button::default()
            })?,
            action(
                "acknowledge-transfer-exception-cancel",
                "Cancel",
                "cancel_acknowledge_transfer_exception",
                None,
            )?,
        ])?,
        ..Form::default()
    })?;
    render(Modal {
        id: "acknowledge-transfer-exception-modal",
        title: "Dismiss transfer exception",
        description: &description,
        cancel_event: "cancel_acknowledge_transfer_exception",
        width: ModalWidth::Narrow,
        close_icon: true,
        body,
        ..Modal::default()
    })
}
