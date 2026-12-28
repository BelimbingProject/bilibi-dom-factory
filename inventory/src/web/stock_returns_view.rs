//! HTML rendering for the Return exceptions tab on `/factory/stock`.
use super::{
    action, buttons,
    posting::Catalog,
    posting_view::search_picker,
    render,
    stock::page_sizes,
    stock_returns::{
        AcknowledgeReturnForm, ResolveReturnForm, ReturnExceptions, ReturnLocationForm,
        ACKNOWLEDGE_FIELDS, RESOLVE_FIELDS, RETURN_LOCATION_FIELDS,
    },
    stock_view::ExceptionRights,
    text,
    valuation_shared::format_quantity,
    Ctx, Pages,
};
use crate::{SalesReturn, SalesReturnStatus};
use bilibi_database::{Db, Error, Result};
use bilibi_ui::{
    choices, list_state::PageCounts, status_badge, Alert, BadgeKind, Button, ButtonVariant, Card,
    Cell, EmptyState, Fact, Facts, Field, FilterToolbar, FlexRow, FlexTable, Form, Html,
    IconButton, InputKind, ListState, Modal, ModalWidth, Pagination, RecordLink, StatusKind,
    TableEmpty, ToolbarControl,
};

pub(super) async fn render_tab(
    returns: &mut ReturnExceptions,
    pages: &Pages,
    db: &Db,
    ctx: &Ctx<'_>,
    list: &ListState,
    catalog: &Catalog,
    framed: bool,
    rights: ExceptionRights,
) -> Result<Html> {
    let can_dismiss = rights.can_dismiss_priced();
    let can_retry = rights.can_post_priced();
    let display = super::valuation_shared::display_context(pages, db, ctx.scope).await?;
    let _ = returns
        .columns
        .load(&returns.rows, |row| row.id.to_string());

    let mut out = Html::EMPTY;
    let default_loc_label = returns.default_location.as_deref().unwrap_or("Not set");
    let mut facts_actions = Vec::new();
    if rights.manage && returns.company_id.is_some() {
        facts_actions.push(action(
            "stock-return-location-btn",
            "Set return location",
            "open_return_location",
            None,
        )?);
    }
    let mut summary_body = render(Facts {
        id: "return-summary-facts",
        items: vec![
            Fact {
                title: "Open exceptions",
                value: text(&returns.open_count.to_string()),
                ..Fact::default()
            },
            Fact {
                title: "Sales return location",
                value: text(default_loc_label),
                ..Fact::default()
            },
        ],
    })?;
    if !facts_actions.is_empty() {
        summary_body.push(&buttons(facts_actions)?);
    }
    out.push(&render(Card {
        id: "return-summary-card",
        class: "mt-4",
        body: summary_body,
        ..Card::default()
    })?);

    let has_exception = returns
        .rows
        .iter()
        .any(|row| row.status == SalesReturnStatus::Exception);
    if has_exception && !can_retry {
        out.push(&render(Alert {
            kind: StatusKind::Info,
            id: "return-exception-access",
            class: "",
            body: text("Retrying or resolving a return exception needs both Finance and a stock-posting job such as Warehouse."),
        })?);
    }

    let form = list.filters_form();
    let status_filter = form.get("return_status").map(String::as_str).unwrap_or("");
    out.push(&render(FilterToolbar {
        class: "mt-4",
        ..FilterToolbar::new(
            "return-exceptions-filters",
            vec![
                ToolbarControl::search(
                    "return-exceptions-search",
                    "search",
                    "Search returns",
                    &form["search"],
                    "Search by return, order or exception",
                ),
                ToolbarControl::select(
                    "return-exceptions-status",
                    "return_status",
                    "Status",
                    status_filter,
                    choices(&[
                        ("Open exceptions", ""),
                        ("All sales returns", "all"),
                        ("Posted", "posted"),
                        ("Pending", "pending"),
                        ("Acknowledged", "acknowledged"),
                    ]),
                ),
            ],
        )
    })?);

    let compact = returns.columns.zoom > 0;
    let rows = returns
        .rows
        .iter()
        .map(|row| render_row(row, &display, catalog, framed, compact, rights))
        .collect::<Result<Vec<_>>>()?;

    let empty = if returns.company_id.is_none() {
        EmptyState::missing(
            "Select a company",
            "Choose a desk to view sales return exceptions.",
        )
    } else if !list.search.trim().is_empty() || !status_filter.is_empty() {
        let mut empty = EmptyState::missing(
            "No matching sales returns",
            "Clear the search or status filter to return to open exceptions.",
        );
        empty.action = action(
            "return-exceptions-clear-filters",
            "Clear filters",
            "clear_filters",
            None,
        )?;
        empty
    } else {
        EmptyState::missing(
            "No return exceptions",
            "All incoming Commerce sales returns have posted or been settled.",
        )
    };

    let mut table = FlexTable::new(
        "return-exceptions-table",
        returns.columns.flex_columns(),
        rows,
    )
    .pagination(Pagination::new(
        "return-exceptions-pagination",
        PageCounts::new(list.page, list.page_size, returns.total),
        page_sizes(),
    ));
    table.event = "return_exceptions_grid";
    table.zoom = returns.columns.zoom;
    table.suggestions = returns.columns.flex_suggestions();
    table.caption = "Sales return log";
    table.framed = false;
    table.actions = can_dismiss;
    if returns.rows.is_empty() {
        table.empty = Some(TableEmpty::State(empty));
    }
    out.push(&render(Card {
        id: "return-exceptions-card",
        inner_class: "p-0",
        class: "mt-4",
        body: render(table)?,
        ..Card::default()
    })?);

    if let Some(modal) = returns.location_modal.as_ref().filter(|_| rights.manage) {
        out.push(&render_location_modal(modal)?);
    }
    if let Some(modal) = returns.resolve_modal.as_ref().filter(|_| can_retry) {
        out.push(&render_resolve_modal(modal)?);
    }
    if let Some(modal) = returns.acknowledge_modal.as_ref().filter(|_| can_dismiss) {
        out.push(&render_acknowledge_modal(modal)?);
    }
    Ok(out)
}

fn render_row(
    row: &SalesReturn,
    display: &bilibi_datetime::DisplayContext,
    catalog: &Catalog,
    framed: bool,
    compact: bool,
    rights: ExceptionRights,
) -> Result<FlexRow> {
    let can_dismiss = rights.can_dismiss_priced();
    let can_retry = rights.can_post_priced();
    let id_str = row.id.to_string();
    let title = format!("Return #{} · Line {}", row.return_number, row.line_number);
    let return_cell = if compact {
        Cell::text(title)
    } else {
        let mut sub = format!("Order #{}", row.order_number);
        if let Some(reference) = row.reference.as_deref() {
            sub.push_str(&format!(" · {reference}"));
        }
        Cell::text(format!("{title} · {sub}"))
    };

    let item_title = row
        .resolved_item_id
        .and_then(|id| catalog.material_labels.get(&id))
        .map(|m| m.sku.clone())
        .unwrap_or_else(|| row.description.clone());
    let qty_text = format!("{} {}", format_quantity(&row.quantity), row.unit_code);
    let item_cell = Cell::text(format!("{item_title} ({qty_text})"));

    let (tone, status_label) = match row.status {
        SalesReturnStatus::Exception => (BadgeKind::Danger, "Exception"),
        SalesReturnStatus::Posted => (BadgeKind::Success, "Posted"),
        SalesReturnStatus::Pending => (BadgeKind::Plain, "Pending"),
        SalesReturnStatus::Acknowledged => (BadgeKind::Neutral, "Acknowledged"),
    };

    let mut detail_slot = Html::EMPTY;
    if row.transaction_ids.is_empty() {
        detail_slot.push(&text(row.exception_message.as_deref().unwrap_or("—")));
    }
    for (index, tx_id) in row.transaction_ids.iter().enumerate() {
        if index > 0 {
            detail_slot.push(&text(" · "));
        }
        let tx_str = tx_id.to_string();
        let href = format!("/factory/stock/{tx_str}");
        detail_slot.push(&render(RecordLink {
            workspace: framed,
            kind: "factory/inventory_movement",
            record_id: &tx_str,
            href: &href,
            class: "font-medium text-link hover:underline",
            body: text(&format!("Movement #{tx_str}")),
        })?);
    }
    if let Some(lot) = row.resolved_lot_code.as_deref() {
        detail_slot.push(&text(&format!(" · Lot {lot}")));
    }

    let mut flex = FlexRow::new(&id_str)
        .cell("return_doc", return_cell)
        .cell(
            "when",
            super::valuation_shared::instant_cell(display, row.occurred_at),
        )
        .cell("item", item_cell)
        .slot("status", status_badge(tone, status_label))
        .slot("detail", detail_slot);
    flex.dom_id = Some(format!("return-exception-row-{id_str}"));

    if row.status == SalesReturnStatus::Exception {
        let mut row_actions = Vec::new();
        if can_retry {
            row_actions.push(render(IconButton {
                id: &format!("retry-return-{id_str}"),
                event: "retry_sales_return",
                name: "id",
                value: &id_str,
                ..IconButton::new("arrow-path", "Retry return")
            })?);
            row_actions.push(render(IconButton {
                id: &format!("resolve-return-{id_str}"),
                event: "open_resolve_return",
                name: "id",
                value: &id_str,
                ..IconButton::new("pencil", "Resolve and restock")
            })?);
        }
        if can_dismiss {
            row_actions.push(render(IconButton {
                id: &format!("acknowledge-return-{id_str}"),
                event: "open_acknowledge_return",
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

fn render_location_modal(form: &ReturnLocationForm) -> Result<Html> {
    let mut fields = form.errors.render_feedback(
        "return-location-error-summary",
        "return-location-error-alert",
        RETURN_LOCATION_FIELDS,
    )?;
    fields.push(&search_picker(
        "return_location_code",
        "return_location",
        "location_code",
        "location_query",
        "Sales return location",
        &form.location_code,
        &form.location_query,
        "Leave empty to hold returned goods as exceptions.",
        form.locations.code_choices(),
        form.locations.code_label(&form.location_code),
        &form
            .errors
            .field_errors("location_code", "Sales return location"),
    )?);
    let body = Form {
        id: "return-location-form",
        event: "refresh_return_location",
        change: true,
        body: fields,
        actions: buttons(vec![
            render(Button {
                variant: ButtonVariant::Primary,
                id: "return-location-submit",
                button_type: "submit",
                working: "Saving…",
                body: text("Save location"),
                ..Button::default()
            })?,
            action(
                "return-location-cancel",
                "Cancel",
                "cancel_return_location",
                None,
            )?,
        ])?,
        ..Form::default()
    }
    .submit_event("save_return_location")
    .map_err(|_| Error::Internal)?;
    render(Modal {
        id: "return-location-modal",
        title: "Sales return location",
        description: "",
        cancel_event: "cancel_return_location",
        width: ModalWidth::Narrow,
        close_icon: true,
        body,
        ..Modal::default()
    })
}

fn render_resolve_modal(form: &ResolveReturnForm) -> Result<Html> {
    let mut fields = form.errors.render_feedback(
        "resolve-return-error-summary",
        "resolve-return-error-alert",
        RESOLVE_FIELDS,
    )?;
    fields.push(&search_picker(
        "resolve_return_item_id",
        "resolve_return",
        "item_id",
        "item_query",
        "Material (optional)",
        &form.item_id,
        &form.item_query,
        "Leave blank to use the delivered item. If the order delivered more than one, choose one of them.",
        form.materials.choices(),
        form.materials.label(&form.item_id),
        &form.errors.field_errors("item_id", "Material"),
    )?);
    fields.push(&search_picker(
        "resolve_return_location_id",
        "resolve_return",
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
        "resolve_return_unit_id",
        "resolve_return",
        "unit_id",
        "unit_query",
        "Unit (optional override)",
        &form.unit_id,
        &form.unit_query,
        &format!("Leave blank to use the return unit ({}).", form.unit_code),
        form.units.choices(),
        form.units.label(&form.unit_id),
        &form.errors.field_errors("unit_id", "Unit"),
    )?);
    fields.push(&render(
        Field::in_form("resolve_return", "lot_code")
            .label("Lot code (lot-tracked only)")
            .value(&form.lot_code)
            .hint("Leave blank to return into the original delivered lot or generate RET-<return>-<line>.")
            .errors(form.errors.field_errors("lot_code", "Lot code")),
    )?);
    fields.push(&render(
        Field::in_form("resolve_return", "unit_cost")
            .label("Unit cost per native unit")
            .value(&form.unit_cost)
            .attr("inputmode", "decimal")
            .hint("Leave blank to use the original delivery cost or current average cost.")
            .errors(form.errors.field_errors("unit_cost", "Unit cost")),
    )?);

    let description = format!(
        "Return #{} · Line {} (Order #{}) · {} · {} {}. {}",
        form.return_number,
        form.line_number,
        form.order_number,
        form.description,
        format_quantity(&form.quantity),
        form.unit_code,
        form.exception_message
    );
    let body = Form {
        id: "resolve-return-form",
        event: "refresh_resolve_return",
        change: true,
        body: fields,
        actions: buttons(vec![
            render(Button {
                variant: ButtonVariant::Primary,
                id: "resolve-return-submit",
                button_type: "submit",
                working: "Posting…",
                body: text("Resolve and restock"),
                ..Button::default()
            })?,
            action(
                "resolve-return-cancel",
                "Cancel",
                "cancel_resolve_return",
                None,
            )?,
        ])?,
        ..Form::default()
    }
    .submit_event("resolve_sales_return")
    .map_err(|_| Error::Internal)?;
    render(Modal {
        id: "resolve-return-modal",
        title: "Resolve sales return exception",
        description: &description,
        cancel_event: "cancel_resolve_return",
        width: ModalWidth::Narrow,
        close_icon: true,
        body,
        ..Modal::default()
    })
}

fn render_acknowledge_modal(form: &AcknowledgeReturnForm) -> Result<Html> {
    let mut fields = form.errors.render_feedback(
        "acknowledge-return-error-summary",
        "acknowledge-return-error-alert",
        ACKNOWLEDGE_FIELDS,
    )?;
    fields.push(&render(
        Field::in_form("acknowledge_return", "reason")
            .kind(InputKind::Textarea)
            .label("Reason")
            .value(&form.reason)
            .required()
            .hint("Explain why this sales return exception is dismissed without restocking.")
            .errors(form.errors.field_errors("reason", "Reason")),
    )?);
    let description = format!(
        "Dismiss sales return #{} · line {} without posting stock.",
        form.return_number, form.line_number
    );
    let body = render(Form {
        id: "acknowledge-return-form",
        event: "acknowledge_sales_return",
        body: fields,
        actions: buttons(vec![
            render(Button {
                variant: ButtonVariant::Primary,
                id: "acknowledge-return-submit",
                button_type: "submit",
                working: "Dismissing…",
                body: text("Dismiss exception"),
                ..Button::default()
            })?,
            action(
                "acknowledge-return-cancel",
                "Cancel",
                "cancel_acknowledge_return",
                None,
            )?,
        ])?,
        ..Form::default()
    })?;
    render(Modal {
        id: "acknowledge-return-modal",
        title: "Dismiss sales return exception",
        description: &description,
        cancel_event: "cancel_acknowledge_return",
        width: ModalWidth::Narrow,
        close_icon: true,
        body,
        ..Modal::default()
    })
}
