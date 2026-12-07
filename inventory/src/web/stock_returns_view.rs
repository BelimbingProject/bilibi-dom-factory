//! HTML rendering for the Return exceptions tab on `/factory/stock`.
use super::{
    action, buttons,
    posting::Catalog,
    render,
    stock::page_sizes,
    stock_returns::{
        AcknowledgeReturnForm, ResolveReturnForm, ReturnExceptions, ReturnLocationForm,
        ACKNOWLEDGE_FIELDS, RESOLVE_FIELDS, RETURN_LOCATION_FIELDS,
    },
    text,
    valuation_shared::format_quantity,
    Ctx, Pages,
};
use crate::{SalesReturn, SalesReturnStatus};
use bilibi_database::{Db, Result};
use bilibi_ui::{
    choices, list_state::PageCounts, status_badge, BadgeKind, Button, ButtonVariant, Card, Cell,
    Choice, Combobox, EmptyState, Fact, Facts, Field, FilterToolbar, FlexRow, FlexTable, Form,
    Html, IconButton, InputKind, ListState, Modal, ModalWidth, Pagination, RecordLink, TableEmpty,
    ToolbarControl,
};

pub(super) async fn render_tab(
    returns: &mut ReturnExceptions,
    pages: &Pages,
    db: &Db,
    ctx: &Ctx<'_>,
    list: &ListState,
    catalog: &Catalog,
    framed: bool,
    manage: bool,
) -> Result<Html> {
    let display = super::valuation_shared::display_context(pages, db, ctx.scope).await?;
    let _ = returns
        .columns
        .load(&returns.rows, |row| row.id.to_string());

    let mut out = Html::EMPTY;
    let default_loc_label = returns.default_location.as_deref().unwrap_or("Not set");
    let mut facts_actions = Vec::new();
    if manage && returns.company_id.is_some() {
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
        .map(|row| render_row(row, &display, catalog, framed, compact, manage))
        .collect::<Result<Vec<_>>>()?;

    let empty = if returns.company_id.is_none() {
        EmptyState::missing(
            "Select a company",
            "Choose a workplace in the top bar to view its sales return exceptions.",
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
    );
    table.event = "return_exceptions_grid";
    table.zoom = returns.columns.zoom;
    table.suggestions = returns.columns.flex_suggestions();
    table.add_query = &returns.columns.add_query;
    table.caption = "Sales return log";
    table.framed = false;
    table.actions = manage;
    if returns.rows.is_empty() {
        table.empty = Some(TableEmpty::State(empty));
    }
    let mut card = render(table)?;
    card.push(&render(Pagination::new(
        "return-exceptions-pagination",
        PageCounts::new(list.page, list.page_size, returns.total),
        page_sizes(),
    ))?);
    out.push(&render(Card {
        id: "return-exceptions-card",
        inner_class: "p-0",
        class: "mt-4",
        body: card,
        ..Card::default()
    })?);

    if let Some(modal) = &returns.location_modal {
        out.push(&render_location_modal(modal, catalog)?);
    }
    if let Some(modal) = &returns.resolve_modal {
        out.push(&render_resolve_modal(modal, catalog)?);
    }
    if let Some(modal) = &returns.acknowledge_modal {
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
    manage: bool,
) -> Result<FlexRow> {
    let id_str = row.id.to_string();
    let title = format!("Return {} · Line {}", row.return_number, row.line_number);
    let return_cell = if compact {
        Cell::text(title)
    } else {
        let mut sub = format!("Order {}", row.order_number);
        if let Some(reference) = row.reference.as_deref() {
            sub.push_str(&format!(" · {reference}"));
        }
        Cell::text(format!("{title} · {sub}"))
    };

    let item_title = row
        .resolved_item_id
        .and_then(|id| catalog.materials.iter().find(|m| m.item_id == id))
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
        .cell("return_doc", return_cell)
        .cell(
            "when",
            super::valuation_shared::instant_cell(display, row.occurred_at),
        )
        .cell("item", item_cell)
        .slot("status", status_badge(tone, status_label))
        .slot("detail", detail_slot);
    flex.dom_id = Some(format!("return-exception-row-{id_str}"));

    if manage && row.status == SalesReturnStatus::Exception {
        let mut row_actions = Vec::new();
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
        row_actions.push(render(IconButton {
            id: &format!("acknowledge-return-{id_str}"),
            event: "open_acknowledge_return",
            name: "id",
            value: &id_str,
            ..IconButton::new("x-mark", "Dismiss exception")
        })?);
        flex.actions = buttons(row_actions)?;
    }

    Ok(flex)
}

fn render_location_modal(form: &ReturnLocationForm, catalog: &Catalog) -> Result<Html> {
    let mut fields = form.errors.render_feedback(
        "return-location-error-summary",
        "return-location-error-alert",
        RETURN_LOCATION_FIELDS,
    )?;
    let options: Vec<Choice> = catalog
        .locations
        .iter()
        .map(|loc| Choice::new(loc.name.clone(), loc.code.clone()).detail(loc.code.clone()))
        .collect();
    fields.push(&render(
        Combobox::new("return_location_code", "return_location[location_code]")
            .label("Sales return location")
            .value(&form.location_code)
            .placeholder("Search locations")
            .hint("Segregated return or inspection warehouse where returned goods are stocked. Leave empty to hold returns as exceptions.")
            .options(options)
            .errors(
                form.errors
                    .field_errors("location_code", "Sales return location"),
            ),
    )?);
    let body = render(Form {
        id: "return-location-form",
        event: "save_return_location",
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
    })?;
    render(Modal {
        id: "return-location-modal",
        title: "Sales return location",
        description: "Choose where returned goods from Commerce sales returns are stocked.",
        cancel_event: "cancel_return_location",
        width: ModalWidth::Narrow,
        close_icon: true,
        body,
        ..Modal::default()
    })
}

fn render_resolve_modal(form: &ResolveReturnForm, catalog: &Catalog) -> Result<Html> {
    let mut fields = form.errors.render_feedback(
        "resolve-return-error-summary",
        "resolve-return-error-alert",
        RESOLVE_FIELDS,
    )?;
    fields.push(&render(
        Combobox::new("resolve_return_item_id", "resolve_return[item_id]")
            .label("Material (optional override)")
            .value(&form.item_id)
            .placeholder("Search materials")
            .hint("Leave blank to use Product Definition's finished-yield material.")
            .options(catalog.material_choices())
            .errors(form.errors.field_errors("item_id", "Material")),
    )?);
    fields.push(&render(
        Combobox::new("resolve_return_location_id", "resolve_return[location_id]")
            .label("Location")
            .value(&form.location_id)
            .placeholder("Search locations")
            .hint("Where the returned goods will be placed.")
            .options(catalog.location_choices())
            .errors(form.errors.field_errors("location_id", "Location")),
    )?);
    let unit_options: Vec<Choice> = catalog
        .units
        .iter()
        .filter(|u| !u.retired)
        .map(|u| {
            Choice::new(format!("{} ({})", u.name, u.code), u.id.to_string()).detail(u.code.clone())
        })
        .collect();
    fields.push(&render(
        Combobox::new("resolve_return_unit_id", "resolve_return[unit_id]")
            .label("Unit (optional override)")
            .value(&form.unit_id)
            .placeholder(format!("Use return unit ({})", form.unit_code))
            .hint("Leave blank to match the return line's unit.")
            .options(unit_options)
            .errors(form.errors.field_errors("unit_id", "Unit")),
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
            .hint("Leave blank to use the original delivery cost or current WACD.")
            .errors(form.errors.field_errors("unit_cost", "Unit cost")),
    )?);

    let description = format!(
        "Return {} · Line {} (Order {}) · {} · {} {}. {}",
        form.return_number,
        form.line_number,
        form.order_number,
        form.description,
        format_quantity(&form.quantity),
        form.unit_code,
        form.exception_message
    );
    let body = render(Form {
        id: "resolve-return-form",
        event: "resolve_sales_return",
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
    })?;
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
        "Dismiss sales return {} · line {} without posting stock.",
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
