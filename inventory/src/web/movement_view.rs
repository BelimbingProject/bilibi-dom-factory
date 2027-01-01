//! Rendering for `/factory/stock/{id}`.
use super::{
    action,
    movement::{Movement, DESCRIPTION},
    movement_display::signed_quantity_with_unit,
    posting_view, text,
    valuation_shared::{format_quantity, instant_view},
    Ctx,
};
use bilibi_database::{Db, Result};
use bilibi_ui::{
    status_badge, BackLink, BadgeKind, BuiltinColumn, Card, Cell, EmptyState, Fact, Facts, FlexRow,
    FlexTable, Html, ListColumns, PageVariant, RecordLink, TableEmpty,
};

pub(super) async fn render(page: &Movement, db: &Db, ctx: &Ctx<'_>) -> Result<String> {
    let manage = ctx.can_manage(db).await?;
    let enters_costs = ctx.can_enter_costs(db).await?;
    let post = ctx.can(db, crate::contributions::STOCK_POST).await?;
    let display = super::valuation_shared::display_context(&page.pages, db, ctx.scope).await?;
    let back = super::render(BackLink {
        href: "/factory/stock",
        id: "back-to-stock",
        title: "Stock",
        ..BackLink::default()
    })?;
    let Some(transaction) = &page.transaction else {
        let body = super::render(bilibi_ui::Alert {
            kind: bilibi_ui::StatusKind::Error,
            id: "movement-missing",
            class: "mt-4",
            body: text("Movement not found."),
        })?;
        return posting_view::shell(
            "movement-missing-page",
            PageVariant::Detail,
            "Stock movement",
            DESCRIPTION,
            back,
            Html::EMPTY,
            &page.notice,
            body,
        );
    };
    let when = instant_view(&display, "movement-when", transaction.effective_at)?;
    let mut facts = super::render(Facts {
        id: "movement-facts",
        items: vec![
            Fact {
                title: "Kind",
                id: "movement-kind",
                value: text(super::posting::movement_label(transaction)),
            },
            Fact {
                title: "When",
                id: "movement-when-fact",
                value: when,
            },
            Fact {
                title: "Source",
                id: "movement-evidence",
                value: text(&transaction.evidence),
            },
            Fact {
                title: "Reason",
                id: "movement-reason",
                value: text(transaction.reason.as_deref().unwrap_or("—")),
            },
        ],
    })?;
    let columns = ListColumns::mount(
        "movement-entries",
        vec![
            BuiltinColumn::new("role", "Role"),
            BuiltinColumn::new("material", "Material"),
            BuiltinColumn::new("location", "Location"),
            BuiltinColumn::new("quantity", "Quantity").right(),
            BuiltinColumn::new("lot", "Lot or unit"),
        ],
    )
    .map_err(|_| bilibi_database::Error::Internal)?;
    let rows = transaction
        .entries
        .iter()
        .map(|entry| {
            let lot = match entry.identity_id {
                Some(id) => super::render(RecordLink {
                    workspace: page.framed,
                    kind: "factory/inventory_lot",
                    record_id: &id.to_string(),
                    href: &format!("/factory/lots/{id}"),
                    class: "font-medium text-link hover:underline",
                    body: text(&page.catalog.identity_code(id)),
                })?,
                None => text("—"),
            };
            let item = entry
                .item_id
                .map(|id| page.catalog.material_label(id))
                .unwrap_or_else(|| "—".into());
            let location = entry
                .location_id
                .map(|id| page.catalog.location_label(id))
                .unwrap_or_else(|| "—".into());
            Ok(FlexRow::new(entry.id.to_string())
                .slot("role", entry_role_badge(&entry.role))
                .cell("material", Cell::text(item))
                .cell("location", Cell::text(location))
                .cell(
                    "quantity",
                    Cell::text(signed_quantity_with_unit(
                        &entry.native_quantity,
                        &entry
                            .item_id
                            .map(|id| page.catalog.unit_code(id))
                            .unwrap_or_default(),
                    )),
                )
                .slot("lot", lot))
        })
        .collect::<Result<Vec<_>>>()?;
    let mut table = FlexTable::new("movement-entries-table", columns.flex_columns(), rows)
        .phone_columns(&["material", "role", "quantity", "location", "lot"]);
    table.event = "";
    table.caption = "Entries";
    table.framed = false;
    if transaction.entries.is_empty() {
        table.empty = Some(TableEmpty::State(EmptyState::missing(
            "No entries",
            "A movement always posts at least one entry.",
        )));
    }
    facts.push(&super::render(Card {
        id: "movement-entries-card",
        class: "mt-5",
        inner_class: "p-0",
        body: super::render(table)?,
        ..Card::default()
    })?);
    if let Some(balance) = &page.balance {
        let line = balance
            .per_unit
            .iter()
            .map(|group| {
                format!(
                    "{} in: {} out: {} difference: {}",
                    group.unit.code,
                    format_quantity(&group.input),
                    format_quantity(&group.output),
                    format_quantity(&group.difference),
                )
            })
            .collect::<Vec<_>>()
            .join("; ");
        if !line.is_empty() {
            facts.push(&super::render(Card {
                id: "movement-balance",
                class: "mt-5",
                title: "Balance net of corrections",
                body: text(&line),
                ..Card::default()
            })?);
        }
    }
    if !page.corrections.is_empty() {
        let body = page
            .corrections
            .iter()
            .map(|row| format!("#{} {}", row.id, row.evidence))
            .collect::<Vec<_>>()
            .join("\n");
        facts.push(&super::render(Card {
            id: "movement-corrections",
            class: "mt-5",
            title: "Corrections",
            body: text(&body),
            ..Card::default()
        })?);
    }
    if let Some(form) = &page.posting {
        facts.push(&posting_view::posting_modal(
            form,
            &page.catalog,
            enters_costs,
        )?);
    }
    if let Some(form) = &page.location {
        facts.push(&posting_view::location_modal(form)?);
    }
    let mut buttons = Vec::new();
    if manage {
        buttons.push(action("movement-count", "Count", "open_count", None)?);
    }
    if post {
        buttons.push(action(
            "movement-transfer",
            "Transfer",
            "open_transfer",
            None,
        )?);
        buttons.push(action("movement-issue", "Issue", "open_issue", None)?);
    }
    let actions = if buttons.is_empty() {
        Html::EMPTY
    } else {
        super::buttons(buttons)?
    };
    posting_view::shell(
        "movement-page",
        PageVariant::Detail,
        &format!("Movement #{}", transaction.id),
        DESCRIPTION,
        back,
        actions,
        &page.notice,
        facts,
    )
}

fn entry_role_badge(role: &str) -> Html {
    match role {
        "stock" => status_badge(BadgeKind::Success, "Stock"),
        "boundary" => status_badge(BadgeKind::Neutral, "Boundary"),
        "variance" => status_badge(BadgeKind::Warning, "Variance"),
        other => status_badge(BadgeKind::Neutral, other),
    }
}
