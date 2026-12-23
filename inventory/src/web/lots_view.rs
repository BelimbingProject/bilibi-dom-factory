//! Rendering for `/factory/lots`.
use super::posting_view;
use super::{
    action, link,
    lots::{page_sizes, Lots, DESCRIPTION},
    posting::kind_label,
    text, Ctx,
};
use bilibi_database::{Db, Result};
use bilibi_ui::{
    choices, list_state::PageCounts, status_badge, BadgeKind, Card, Cell, EmptyState,
    FilterToolbar, FlexRow, FlexTable, Html, PageVariant, Pagination, RecordLink, TableEmpty,
    ToolbarControl,
};

pub(super) async fn render(page: &mut Lots, db: &Db, _ctx: &Ctx<'_>) -> Result<String> {
    let _ = db;
    let _ = page
        .columns
        .load(&page.rows, |row| row.identity.id.to_string());
    let rows = page
        .rows
        .iter()
        .map(|row| {
            let id = row.identity.id.to_string();
            let href = format!("/factory/lots/{id}");
            let code = super::render(RecordLink {
                workspace: page.framed,
                kind: "factory/inventory_lot",
                record_id: &id,
                href: &href,
                class: "font-medium text-link hover:underline",
                body: text(&row.identity.code),
            })?;
            let company = page
                .companies
                .iter()
                .find(|(company_id, _)| *company_id == row.company_id)
                .map(|(_, name)| name.as_str())
                .unwrap_or("");
            let mut flex = FlexRow::new(&id)
                .slot("company", text(company))
                .slot("code", code)
                .cell("kind", Cell::text(kind_label(row.identity.kind)))
                .cell(
                    "material",
                    Cell::text(if row.title.is_empty() {
                        row.sku.clone()
                    } else {
                        format!("{} — {}", row.sku, row.title)
                    }),
                )
                .cell(
                    "on_hand",
                    Cell::text(super::valuation_shared::quantity_with_unit(
                        &row.on_hand,
                        &row.unit_code,
                    )),
                )
                .cell(
                    "location",
                    Cell::text(if row.location.is_empty() {
                        "—"
                    } else {
                        row.location.as_str()
                    }),
                )
                .slot(
                    "status",
                    status_badge(status_tone(&row.status), status_label(&row.status)),
                );
            flex.dom_id = Some(format!("lot-row-{id}"));
            Ok(flex)
        })
        .collect::<Result<Vec<_>>>()?;
    let form = page.list.filters_form();
    let mut body = super::render(FilterToolbar {
        class: "mt-4",
        ..FilterToolbar::new(
            "lots-filters",
            vec![
                ToolbarControl::select(
                    "lots-company",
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
                ToolbarControl::search(
                    "lots-search",
                    "search",
                    "Search lots",
                    &form["search"],
                    "Search by code, material or location",
                ),
                ToolbarControl::select(
                    "lots-kind",
                    "kind",
                    "Kind",
                    form.get("kind").map(String::as_str).unwrap_or(""),
                    choices(&[("All kinds", ""), ("Lots", "lot"), ("Units", "unit")]),
                ),
                ToolbarControl::select(
                    "lots-status",
                    "status",
                    "Status",
                    form.get("status").map(String::as_str).unwrap_or(""),
                    choices(&[
                        ("Any status", ""),
                        ("Available", "available"),
                        ("Depleted", "depleted"),
                    ]),
                ),
            ],
        )
    })?;
    let filtered = !page.list.search.trim().is_empty()
        || form
            .get("kind")
            .map(|value| !value.is_empty())
            .unwrap_or(false)
        || form
            .get("status")
            .map(|value| !value.is_empty())
            .unwrap_or(false);
    let empty = if filtered {
        let mut empty = EmptyState::missing(
            "No lots match",
            "Clear the search or the filters to see every lot and unit.",
        );
        empty.action = action("lots-clear-filters", "Clear filters", "clear_filters", None)?;
        empty
    } else {
        let mut empty = EmptyState::missing(
            "No lots or units yet",
            "A receipt on Stock can name a lot or unit. Its status follows the stock that remains.",
        );
        empty.action = link("Open stock", "/factory/stock")?;
        empty
    };
    let mut table = FlexTable::new("lots-table", page.columns.flex_columns(), rows)
        .phone_columns(&["code", "status", "material", "on_hand", "location"])
        .pagination(Pagination::new(
            "lots-pagination",
            PageCounts::new(page.list.page, page.list.page_size, page.total),
            page_sizes(),
        ));
    table.event = "grid";
    table.zoom = page.columns.zoom;
    table.suggestions = page.columns.flex_suggestions();
    table.caption = "Lots and units";
    table.framed = false;
    if page.rows.is_empty() {
        table.empty = Some(TableEmpty::State(empty));
    }
    body.push(&super::render(Card {
        id: "lots-card",
        inner_class: "p-0",
        class: "mt-4",
        body: super::render(table)?,
        ..Card::default()
    })?);
    posting_view::shell(
        "lots-index",
        PageVariant::List,
        "Lots",
        DESCRIPTION,
        Html::EMPTY,
        Html::EMPTY,
        &page.notice,
        body,
    )
}

fn status_label(status: &str) -> &'static str {
    if status == "available" {
        "Available"
    } else {
        "Depleted"
    }
}

fn status_tone(status: &str) -> BadgeKind {
    if status == "available" {
        BadgeKind::Success
    } else {
        BadgeKind::Neutral
    }
}
