//! Rendering for `/factory/stock`.
use super::Ctx;
use super::{
    action, link, posting_view,
    stock::{page_sizes, Stock, DESCRIPTION},
    text,
    valuation_shared::instant_cell,
};
use bilibi_database::{Db, Result};
use bilibi_ui::{
    choices, list_state::PageCounts, status_badge, BadgeKind, Card, Cell, EmptyState,
    FilterToolbar, FlexRow, FlexTable, Html, PageVariant, Pagination, RecordLink, TableEmpty,
    ToolbarControl,
};

pub(super) async fn render(page: &mut Stock, db: &Db, ctx: &Ctx<'_>) -> Result<String> {
    let manage = ctx.can_manage(db).await?;
    let display = super::valuation_shared::display_context(&page.pages, db, ctx.scope).await?;
    let _ = page.columns.load(&page.rows, |row| row.id.to_string());
    let rows = page
        .rows
        .iter()
        .map(|row| {
            let id = row.id.to_string();
            let href = format!("/factory/stock/{id}");
            let link = super::render(RecordLink {
                workspace: page.framed,
                kind: "factory/inventory_movement",
                record_id: &id,
                href: &href,
                class: "font-medium text-link hover:underline",
                body: text(&format!("#{}", row.id)),
            })?;
            let label = super::posting::movement_label(row);
            let company = page
                .companies
                .iter()
                .find(|(id, _)| *id == row.company_id)
                .map(|(_, name)| name.as_str())
                .unwrap_or("");
            let mut flex = FlexRow::new(&id)
                .slot("company", text(company))
                .slot("movement", link)
                .cell("when", instant_cell(&display, row.effective_at))
                .slot("kind", status_badge(kind_tone(label), label))
                .cell(
                    "summary",
                    Cell::text(super::posting::movement_summary(row, &page.catalog)),
                )
                .cell("evidence", Cell::text(&row.evidence));
            flex.dom_id = Some(format!("stock-row-{id}"));
            Ok(flex)
        })
        .collect::<Result<Vec<_>>>()?;
    let form = page.list.filters_form();
    let mut body = super::render(FilterToolbar {
        class: "mt-4",
        ..FilterToolbar::new(
            "stock-filters",
            vec![
                ToolbarControl::search(
                    "stock-search",
                    "search",
                    "Search movements",
                    &form["search"],
                    "Search by source, material or movement number",
                ),
                ToolbarControl::select(
                    "stock-company",
                    "company",
                    "Company",
                    page.company_query.as_deref().unwrap_or(""),
                    {
                        let mut choices = vec![bilibi_ui::Choice::new("All", "")];
                        choices.extend(
                            page.companies
                                .iter()
                                .filter(|(id, _)| *id > 0)
                                .map(|(id, name)| bilibi_ui::Choice::new(name, id.to_string())),
                        );
                        choices
                    },
                ),
                ToolbarControl::select(
                    "stock-kind",
                    "kind",
                    "Kind",
                    form.get("kind").map(String::as_str).unwrap_or(""),
                    choices(&[
                        ("All kinds", ""),
                        ("Receipts", "receipt"),
                        ("Transfers", "transfer"),
                        ("Issues", "consumption"),
                        ("Corrections", "correction"),
                        ("Counts", "count"),
                        ("Production output", "output"),
                        ("Transforms", "transform"),
                    ]),
                ),
            ],
        )
    })?;
    let materials = page.catalog.materials.len();
    let locations = page.catalog.locations.len();
    let allowed = |name: &str| {
        manage && super::posting::open_refused(name, ctx.company(), materials, locations).is_none()
    };
    let empty = if page.list.search.trim().is_empty()
        && form
            .get("kind")
            .map(String::as_str)
            .unwrap_or("")
            .is_empty()
    {
        let mut empty = EmptyState::missing(
            "No stock movements yet",
            "A receipt is the first movement. Counts, transfers and issues follow it on this list.",
        );
        empty.action = if locations == 0 && allowed("open_location") {
            action(
                "stock-add-location-empty",
                "Add a location",
                "open_location",
                None,
            )?
        } else if manage && materials == 0 {
            link("Open materials", "/factory/materials")?
        } else if allowed("open_receipt") {
            action("stock-receive-empty", "Receive stock", "open_receipt", None)?
        } else {
            Html::EMPTY
        };
        empty
    } else {
        let mut empty = EmptyState::missing(
            "No movements match",
            "Clear the search or the kind filter to see the latest movements.",
        );
        empty.action = action(
            "stock-clear-filters",
            "Clear filters",
            "clear_filters",
            None,
        )?;
        empty
    };
    let mut table = FlexTable::new("stock-table", page.columns.flex_columns(), rows);
    table.event = "grid";
    table.zoom = page.columns.zoom;
    table.suggestions = page.columns.flex_suggestions();
    table.add_query = &page.columns.add_query;
    table.caption = "Stock movements";
    table.framed = false;
    if page.rows.is_empty() {
        table.empty = Some(TableEmpty::State(empty));
    }
    let mut card = super::render(table)?;
    card.push(&super::render(Pagination::new(
        "stock-pagination",
        PageCounts::new(page.list.page, page.list.page_size, page.total),
        page_sizes(),
    ))?);
    body.push(&super::render(Card {
        id: "stock-card",
        inner_class: "p-0",
        class: "mt-4",
        body: card,
        ..Card::default()
    })?);
    if let Some(form) = &page.posting {
        body.push(&posting_view::posting_modal(form, &page.catalog)?);
    }
    if let Some(form) = &page.location {
        body.push(&posting_view::location_modal(form)?);
    }
    let mut buttons = Vec::new();
    if allowed("open_receipt") {
        buttons.push(action("stock-receive", "Receive", "open_receipt", None)?);
    }
    if allowed("open_transfer") {
        buttons.push(action("stock-transfer", "Transfer", "open_transfer", None)?);
    }
    if allowed("open_issue") {
        buttons.push(action("stock-issue", "Issue", "open_issue", None)?);
    }
    if allowed("open_count") {
        buttons.push(action("stock-count", "Count", "open_count", None)?);
    }
    if allowed("open_location") {
        buttons.push(action(
            "stock-location",
            "Add location",
            "open_location",
            None,
        )?);
    }
    let actions = if buttons.is_empty() {
        Html::EMPTY
    } else {
        super::buttons(buttons)?
    };
    posting_view::shell(
        "stock-index",
        PageVariant::List,
        "Stock",
        DESCRIPTION,
        Html::EMPTY,
        actions,
        &page.notice,
        body,
    )
}

fn kind_tone(label: &str) -> BadgeKind {
    match label {
        "Receipt" => BadgeKind::Success,
        "Transfer" => BadgeKind::Plain,
        "Issue" | "Count" => BadgeKind::Warning,
        _ => BadgeKind::Neutral,
    }
}
