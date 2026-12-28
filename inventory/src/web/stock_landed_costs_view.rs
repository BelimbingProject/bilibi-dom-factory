//! HTML rendering for the Landed cost exceptions tab on `/factory/stock`.
use super::{
    action, buttons, render,
    stock::page_sizes,
    stock_landed_costs::{
        AcknowledgeLandedCostForm, LandedCostExceptions, ACKNOWLEDGE_LANDED_COST_FIELDS,
    },
    text,
    valuation_shared::{date_cell, format_money},
    Ctx, Pages,
};
use crate::{money::StockMoney, LandedCostEvent, LandedCostEventKind, LandedCostEventStatus};
use bilibi_database::{Db, Result};
use bilibi_ui::{
    choices, list_state::PageCounts, status_badge, Alert, BadgeKind, Button, ButtonVariant, Card,
    Cell, EmptyState, Fact, Facts, Field, FilterToolbar, FlexRow, FlexTable, Form, Html,
    IconButton, InputKind, ListState, Modal, ModalWidth, Pagination, RecordLink, StatusKind,
    TableEmpty, ToolbarControl,
};

pub(super) async fn render_tab(
    landed_costs: &mut LandedCostExceptions,
    pages: &Pages,
    db: &Db,
    ctx: &Ctx<'_>,
    list: &ListState,
    framed: bool,
    manage: bool,
) -> Result<Html> {
    let display = super::valuation_shared::display_context(pages, db, ctx.scope).await?;
    let _ = landed_costs
        .columns
        .load(&landed_costs.rows, |row| row.id.to_string());

    let mut out = Html::EMPTY;
    let summary_body = render(Facts {
        id: "landed-cost-summary-facts",
        items: vec![Fact {
            title: "Open exceptions",
            value: text(&landed_costs.open_count.to_string()),
            ..Fact::default()
        }],
    })?;
    out.push(&render(Card {
        id: "landed-cost-summary-card",
        class: "mt-4",
        body: summary_body,
        ..Card::default()
    })?);

    if !manage
        && landed_costs
            .rows
            .iter()
            .any(|row| row.status == LandedCostEventStatus::Exception)
    {
        out.push(&render(Alert {
            kind: StatusKind::Info,
            id: "landed-cost-exception-access",
            class: "mt-4",
            body: text("Retrying or dismissing a landed cost exception needs Finance."),
        })?);
    }

    let form = list.filters_form();
    let status_filter = form
        .get("landed_cost_status")
        .map(String::as_str)
        .unwrap_or("");
    out.push(&render(FilterToolbar {
        class: "mt-4",
        ..FilterToolbar::new(
            "landed-cost-exceptions-filters",
            vec![
                ToolbarControl::search(
                    "landed-cost-exceptions-search",
                    "search",
                    "Search landed costs",
                    &form["search"],
                    "Search by landed cost number, receipt, reference or exception",
                ),
                ToolbarControl::select(
                    "landed-cost-exceptions-status",
                    "landed_cost_status",
                    "Status",
                    status_filter,
                    choices(&[
                        ("Open exceptions", ""),
                        ("All landed costs", "all"),
                        ("Posted", "posted"),
                        ("Pending", "pending"),
                        ("Acknowledged", "acknowledged"),
                        ("Cancelled", "cancelled"),
                    ]),
                ),
            ],
        )
    })?);

    let compact = landed_costs.columns.zoom > 0;
    let money = &landed_costs.money;
    let rows = landed_costs
        .rows
        .iter()
        .map(|row| render_row(row, money, &display, framed, compact, manage))
        .collect::<Result<Vec<_>>>()?;

    let empty = if landed_costs.company_id.is_none() {
        EmptyState::missing(
            "Select a company",
            "Choose a workplace in the top bar to view landed cost exceptions.",
        )
    } else if !list.search.trim().is_empty() || !status_filter.is_empty() {
        let mut empty = EmptyState::missing(
            "No matching landed costs",
            "Clear the search or status filter to return to open exceptions.",
        );
        empty.action = action(
            "landed-cost-exceptions-clear-filters",
            "Clear filters",
            "clear_filters",
            None,
        )?;
        empty
    } else {
        EmptyState::missing(
            "No landed cost exceptions",
            "All incoming Supply Chain landed cost allocations and reversals have posted or been settled.",
        )
    };

    let mut table = FlexTable::new(
        "landed-cost-exceptions-table",
        landed_costs.columns.flex_columns(),
        rows,
    )
    .pagination(Pagination::new(
        "landed-cost-exceptions-pagination",
        PageCounts::new(list.page, list.page_size, landed_costs.total),
        page_sizes(),
    ));
    table.event = "landed_costs_grid";
    table.zoom = landed_costs.columns.zoom;
    table.suggestions = landed_costs.columns.flex_suggestions();
    table.caption = "Landed cost log";
    table.framed = false;
    table.actions = manage;
    if landed_costs.rows.is_empty() {
        table.empty = Some(TableEmpty::State(empty));
    }
    out.push(&render(Card {
        id: "landed-cost-exceptions-card",
        inner_class: "p-0",
        class: "mt-4",
        body: render(table)?,
        ..Card::default()
    })?);

    if let Some(modal) = landed_costs.acknowledge_modal.as_ref().filter(|_| manage) {
        out.push(&render_acknowledge_modal(modal)?);
    }
    Ok(out)
}

fn render_row(
    row: &LandedCostEvent,
    money: &StockMoney,
    display: &bilibi_datetime::DisplayContext,
    framed: bool,
    compact: bool,
    manage: bool,
) -> Result<FlexRow> {
    let id_str = row.id.to_string();
    let kind_label = match row.kind {
        LandedCostEventKind::Allocation => "Allocation",
        LandedCostEventKind::Reversal => "Reversal",
    };
    let title = format!(
        "LC #{} · {} · Line {}",
        row.landed_cost_number, kind_label, row.receipt_line_id
    );
    let lc_cell = if compact {
        Cell::text(title)
    } else if let Some(reference) = row.reference.as_deref() {
        Cell::text(format!("{title} · {reference}"))
    } else {
        Cell::text(title)
    };

    let receipt_label = row
        .receipt_number
        .map(|n| format!("GR #{n}"))
        .unwrap_or_else(|| format!("Receipt {}", row.receipt_id));
    let receipt_cell = Cell::text(receipt_label);

    let amount_cell = Cell::text(format_money(
        money,
        row.settled_amount
            .as_deref()
            .unwrap_or(&row.allocated_amount),
        row.settled_currency_code
            .as_deref()
            .unwrap_or(&row.currency_code),
    ));

    let (tone, status_label) = match row.status {
        LandedCostEventStatus::Exception => (BadgeKind::Danger, "Exception"),
        LandedCostEventStatus::Posted => (BadgeKind::Success, "Posted"),
        LandedCostEventStatus::Pending => (BadgeKind::Plain, "Pending"),
        LandedCostEventStatus::Acknowledged => (BadgeKind::Neutral, "Acknowledged"),
        LandedCostEventStatus::Cancelled => (BadgeKind::Neutral, "Cancelled"),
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
        if let (Some(on_hand), Some(issued), Some(ccy)) = (
            row.on_hand_amount.as_deref(),
            row.issued_amount.as_deref(),
            row.settled_currency_code.as_deref(),
        ) {
            html.push(&text(&format!(
                " · Average cost {} · Variance {}",
                format_money(money, on_hand, ccy),
                format_money(money, issued, ccy)
            )));
        }
        html
    } else {
        text(row.exception_message.as_deref().unwrap_or("—"))
    };

    let mut flex = FlexRow::new(&id_str)
        .cell("landed_cost", lc_cell)
        .cell("when", date_cell(display, &row.effective_on))
        .cell("receipt", receipt_cell)
        .cell("amount", amount_cell)
        .slot("status", status_badge(tone, status_label))
        .slot("detail", detail_slot);
    flex.dom_id = Some(format!("landed-cost-exception-row-{id_str}"));

    if manage && row.status == LandedCostEventStatus::Exception {
        let row_actions = vec![
            render(IconButton {
                id: &format!("retry-landed-cost-exception-{id_str}"),
                event: "retry_landed_cost",
                name: "id",
                value: &id_str,
                ..IconButton::new("arrow-path", "Retry landed cost")
            })?,
            render(IconButton {
                id: &format!("acknowledge-landed-cost-exception-{id_str}"),
                event: "open_acknowledge_landed_cost_exception",
                name: "id",
                value: &id_str,
                ..IconButton::new("x-mark", "Dismiss exception")
            })?,
        ];
        flex.actions = buttons(row_actions)?;
    }

    Ok(flex)
}

fn render_acknowledge_modal(form: &AcknowledgeLandedCostForm) -> Result<Html> {
    let mut fields = form.errors.render_feedback(
        "acknowledge-landed-cost-error-summary",
        "acknowledge-landed-cost-error-alert",
        ACKNOWLEDGE_LANDED_COST_FIELDS,
    )?;
    fields.push(&render(
        Field::in_form("acknowledge_landed_cost", "reason")
            .kind(InputKind::Textarea)
            .label("Reason")
            .value(&form.reason)
            .required()
            .hint("Explain why this landed cost exception is dismissed without posting cost adjustments.")
            .errors(form.errors.field_errors("reason", "Reason")),
    )?);
    let description = format!(
        "Dismiss landed cost #{} ({} for receipt line {}) without posting cost adjustments.",
        form.landed_cost_number,
        form.kind.as_str(),
        form.receipt_line_id
    );
    let body = render(Form {
        id: "acknowledge-landed-cost-exception-form",
        event: "acknowledge_landed_cost",
        body: fields,
        actions: buttons(vec![
            render(Button {
                variant: ButtonVariant::Primary,
                id: "acknowledge-landed-cost-exception-submit",
                button_type: "submit",
                working: "Dismissing…",
                body: text("Dismiss exception"),
                ..Button::default()
            })?,
            action(
                "acknowledge-landed-cost-exception-cancel",
                "Cancel",
                "cancel_acknowledge_landed_cost_exception",
                None,
            )?,
        ])?,
        ..Form::default()
    })?;
    render(Modal {
        id: "acknowledge-landed-cost-exception-modal",
        title: "Dismiss landed cost exception",
        description: &description,
        cancel_event: "cancel_acknowledge_landed_cost_exception",
        width: ModalWidth::Narrow,
        close_icon: true,
        body,
        ..Modal::default()
    })
}
