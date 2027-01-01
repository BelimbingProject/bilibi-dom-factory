//! Rendering for `/factory/lots/{id}`.
use super::{
    action,
    lot::{Lot, DESCRIPTION},
    movement_display::format_location,
    posting::kind_label,
    posting_view, text,
    valuation_shared::quantity_with_unit,
    Ctx,
};
use crate::{DimensionName, Identity, LengthUnit, Trace};
use bilibi_database::{Db, Result};
use bilibi_ui::{
    status_badge, BackLink, BadgeKind, BuiltinColumn, Card, Cell, EmptyState, Fact, Facts, FlexRow,
    FlexTable, Html, ListColumns, PageVariant, RecordLink, TableEmpty,
};

pub(super) async fn render(page: &Lot, db: &Db, ctx: &Ctx<'_>) -> Result<String> {
    let manage = ctx.can_manage(db).await?;
    let enters_costs = ctx.can_enter_costs(db).await?;
    let post = ctx.can(db, crate::contributions::STOCK_POST).await?;
    let back = super::render(BackLink {
        href: "/factory/lots",
        id: "back-to-lots",
        title: "Lots",
        ..BackLink::default()
    })?;
    let Some(identity) = &page.identity else {
        let body = super::render(bilibi_ui::Alert {
            kind: bilibi_ui::StatusKind::Error,
            id: "lot-missing",
            class: "mt-4",
            body: text("Lot or unit not found."),
        })?;
        return posting_view::shell(
            "lot-missing-page",
            PageVariant::Detail,
            "Lot or unit",
            DESCRIPTION,
            back,
            Html::EMPTY,
            &page.notice,
            body,
        );
    };
    let status = page.status();
    let tone = if status == "available" {
        BadgeKind::Success
    } else {
        BadgeKind::Neutral
    };
    let label = if status == "available" {
        "Available"
    } else {
        "Depleted"
    };
    let source = movement_link(
        page,
        identity.source_transaction_id,
        &format!("#{}", identity.source_transaction_id),
    )?;
    let mut facts = super::render(Facts {
        id: "lot-facts",
        items: vec![
            Fact {
                title: "Kind",
                id: "lot-kind",
                value: text(kind_label(identity.kind)),
            },
            Fact {
                title: "Material",
                id: "lot-material",
                value: text(&page.catalog.sku(identity.item_id)),
            },
            Fact {
                title: "Status",
                id: "lot-status",
                value: status_badge(tone, label),
            },
            Fact {
                title: "Created by",
                id: "lot-source",
                value: source,
            },
        ],
    })?;
    if !identity.dimensions.is_empty() {
        let line = identity
            .dimensions
            .iter()
            .map(|(name, dimension)| {
                format!(
                    "{} {} {} ({})",
                    dimension_name(*name),
                    dimension.value,
                    length_unit(dimension.unit),
                    provenance(dimension.provenance)
                )
            })
            .collect::<Vec<_>>()
            .join("; ");
        facts.push(&super::render(Card {
            id: "lot-dimensions",
            class: "mt-5",
            title: "Dimensions",
            body: text(&line),
            ..Card::default()
        })?);
    }
    facts.push(&positions_card(page)?);
    facts.push(&draws_card(page)?);
    facts.push(&trace_card(
        page,
        "Where it came from",
        "lot-trace-back",
        page.backward.as_ref(),
        identity,
    )?);
    facts.push(&trace_card(
        page,
        "What it became",
        "lot-trace-forward",
        page.forward.as_ref(),
        identity,
    )?);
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
        buttons.push(action("lot-count", "Count", "open_count", None)?);
    }
    if post {
        buttons.push(action("lot-transfer", "Transfer", "open_transfer", None)?);
        buttons.push(action("lot-issue", "Issue", "open_issue", None)?);
    }
    let actions = if buttons.is_empty() {
        Html::EMPTY
    } else {
        super::buttons(buttons)?
    };
    posting_view::shell(
        "lot-page",
        PageVariant::Detail,
        &identity.code,
        DESCRIPTION,
        back,
        actions,
        &page.notice,
        facts,
    )
}

fn positions_card(page: &Lot) -> Result<Html> {
    let columns = ListColumns::mount(
        "lot-positions",
        vec![
            BuiltinColumn::new("location", "Location"),
            BuiltinColumn::new("quantity", "Quantity").right(),
        ],
    )
    .map_err(|_| bilibi_database::Error::Internal)?;
    let rows = page
        .positions
        .iter()
        .map(|position| {
            Ok(FlexRow::new(position.location.id.to_string())
                .cell(
                    "location",
                    Cell::text(format_location(
                        &position.location.code,
                        &position.location.name,
                    )),
                )
                .cell(
                    "quantity",
                    Cell::text(quantity_with_unit(&position.quantity, &position.unit.code)),
                ))
        })
        .collect::<Result<Vec<_>>>()?;
    let mut table = FlexTable::new("lot-positions-table", columns.flex_columns(), rows)
        .phone_columns(&["location", "quantity"]);
    table.event = "";
    table.caption = "Positions";
    table.framed = false;
    if page.positions.is_empty() {
        table.empty = Some(TableEmpty::State(EmptyState::missing(
            "No stock left",
            "This lot or unit is depleted. A later receipt of the same code is a new identity.",
        )));
    }
    super::render(Card {
        id: "lot-positions-card",
        class: "mt-5",
        inner_class: "p-0",
        body: super::render(table)?,
        ..Card::default()
    })
}

fn draws_card(page: &Lot) -> Result<Html> {
    let body = if page.draws.is_empty() {
        text("Nothing has drawn this lot or unit yet.")
    } else {
        let mut html = Html::EMPTY;
        for draw in &page.draws {
            html.push(&movement_link(
                page,
                draw.id,
                &format!("#{} {}", draw.id, draw.evidence),
            )?);
            html.push(&text(" "));
        }
        html
    };
    super::render(Card {
        id: "lot-draws",
        class: "mt-5",
        title: "Draws",
        body,
        ..Card::default()
    })
}

fn trace_card(
    page: &Lot,
    title: &str,
    id: &str,
    trace: Option<&Trace>,
    root: &Identity,
) -> Result<Html> {
    let Some(trace) = trace else {
        return super::render(Card {
            id,
            class: "mt-5",
            title,
            body: text("Trace is not available."),
            ..Card::default()
        });
    };
    let others: Vec<_> = trace
        .identities
        .iter()
        .filter(|identity| identity.id != root.id)
        .collect();
    let body = if others.is_empty() && trace.links.is_empty() {
        text("No further identities on this path.")
    } else {
        let mut html = Html::EMPTY;
        for identity in others {
            html.push(&lot_link(page, identity.id, &identity.code)?);
            html.push(&text(" "));
        }
        html
    };
    super::render(Card {
        id,
        class: "mt-5",
        title,
        body,
        ..Card::default()
    })
}

fn movement_link(page: &Lot, id: i64, label: &str) -> Result<Html> {
    super::render(RecordLink {
        workspace: page.framed,
        kind: "factory/inventory_movement",
        record_id: &id.to_string(),
        href: &format!("/factory/stock/{id}"),
        class: "font-medium text-link hover:underline",
        body: text(label),
    })
}

fn lot_link(page: &Lot, id: i64, code: &str) -> Result<Html> {
    super::render(RecordLink {
        workspace: page.framed,
        kind: "factory/inventory_lot",
        record_id: &id.to_string(),
        href: &format!("/factory/lots/{id}"),
        class: "font-medium text-link hover:underline",
        body: text(code),
    })
}

fn dimension_name(name: DimensionName) -> &'static str {
    match name {
        DimensionName::Width => "Width",
        DimensionName::Length => "Length",
        DimensionName::Thickness => "Thickness",
    }
}

fn length_unit(unit: LengthUnit) -> &'static str {
    match unit {
        LengthUnit::Um => "µm",
        LengthUnit::Mm => "mm",
        LengthUnit::Cm => "cm",
        LengthUnit::M => "m",
    }
}

fn provenance(provenance: crate::DimensionProvenance) -> &'static str {
    match provenance {
        crate::DimensionProvenance::Measured => "measured",
        crate::DimensionProvenance::Nominal => "nominal",
    }
}
