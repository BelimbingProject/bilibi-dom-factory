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
    choices, list_state::PageCounts, params, status_badge, Alert, BadgeKind, Card, Cell,
    EmptyState, FilterToolbar, FlexRow, FlexTable, Html, PageVariant, Pagination, RecordLink,
    StatusKind, Tab, TableEmpty, Tabs, ToolbarControl,
};
use std::collections::HashMap;

#[derive(Clone, Copy)]
pub(super) struct ExceptionRights {
    pub(super) manage: bool,
    pub(super) costs: bool,
    pub(super) enters_costs: bool,
    pub(super) post: bool,
}

impl ExceptionRights {
    pub(super) fn can_dismiss_priced(self) -> bool {
        self.manage && self.costs && self.enters_costs
    }

    pub(super) fn can_post_priced(self) -> bool {
        self.can_dismiss_priced() && self.post
    }

    pub(super) fn can_post_transfer(self) -> bool {
        self.manage && self.post
    }
}

pub(super) async fn render(page: &mut Stock, db: &Db, ctx: &Ctx<'_>) -> Result<String> {
    let costs = ctx.can(db, crate::contributions::VALUATION_VIEW).await?;
    if !costs && (page.cost_tab() || page.is_exceptions_tab()) {
        page.load(db, ctx).await?;
    }
    let exceptions_tab = page.is_exceptions_tab();
    let transfers_tab = page.is_transfer_exceptions_tab();
    let returns_tab = page.is_return_exceptions_tab();
    let landed_costs_tab = page.is_landed_cost_exceptions_tab();
    let stock_post = if !costs || page.is_shortages_tab() {
        Some(
            ctx.can_in(
                db,
                page.active_company(ctx.desk),
                crate::contributions::STOCK_POST,
            )
            .await?,
        )
    } else {
        None
    };

    let mut movements_query = HashMap::new();
    let mut exceptions_query = HashMap::from([("tab".into(), "exceptions".into())]);
    let mut transfers_query = HashMap::from([("tab".into(), "transfer_exceptions".into())]);
    let mut returns_query = HashMap::from([("tab".into(), "return_exceptions".into())]);
    let mut landed_costs_query = HashMap::from([("tab".into(), "landed_cost_exceptions".into())]);
    if let Some(company) = page.company_query.as_deref().filter(|c| !c.is_empty()) {
        movements_query.insert("company".into(), company.to_owned());
        exceptions_query.insert("company".into(), company.to_owned());
        transfers_query.insert("company".into(), company.to_owned());
        returns_query.insert("company".into(), company.to_owned());
        landed_costs_query.insert("company".into(), company.to_owned());
    }
    let movements_href = params::address("/factory/stock", &movements_query);
    let exceptions_href = params::address("/factory/stock", &exceptions_query);
    let transfers_href = params::address("/factory/stock", &transfers_query);
    let returns_href = params::address("/factory/stock", &returns_query);
    let landed_costs_href = params::address("/factory/stock", &landed_costs_query);
    let exceptions_label = if page.exceptions.open_count > 0 {
        format!("Receiving exceptions ({})", page.exceptions.open_count)
    } else {
        "Receiving exceptions".into()
    };
    let transfers_label = if page.transfers.open_count > 0 {
        format!("Transfer exceptions ({})", page.transfers.open_count)
    } else {
        "Transfer exceptions".into()
    };
    let returns_label = if page.returns.open_count > 0 {
        format!("Sales return exceptions ({})", page.returns.open_count)
    } else {
        "Sales return exceptions".into()
    };
    let landed_costs_label = if page.landed_costs.open_count > 0 {
        format!("Landed cost exceptions ({})", page.landed_costs.open_count)
    } else {
        "Landed cost exceptions".into()
    };

    let shortages_tab = page.is_shortages_tab();
    let mut shortages_query = movements_query.clone();
    shortages_query.insert("tab".into(), "shortages".into());
    let shortages_href = params::address("/factory/stock", &shortages_query);
    let company = page.active_company(ctx.desk);
    let posting_refusal = page.posting_refusal(ctx.desk);
    let mut shortages_label = format!("Delivery shortages ({})", page.shortage_count);
    if posting_refusal.is_some() {
        if let Some((_, name)) = page.companies.iter().find(|(id, _)| Some(*id) == company) {
            shortages_label.push_str(&format!(" for {name}"));
        }
    }
    let mut tabs = vec![
        Tab {
            id: "stock-tab-movements",
            ..Tab::patch(
                &movements_href,
                "Movements",
                !shortages_tab
                    && !exceptions_tab
                    && !transfers_tab
                    && !returns_tab
                    && !landed_costs_tab,
            )
        },
        Tab {
            id: "stock-tab-exceptions",
            ..Tab::patch(&exceptions_href, &exceptions_label, exceptions_tab)
        },
        Tab {
            id: "stock-tab-transfer-exceptions",
            ..Tab::patch(&transfers_href, &transfers_label, transfers_tab)
        },
        Tab {
            id: "stock-tab-return-exceptions",
            ..Tab::patch(&returns_href, &returns_label, returns_tab)
        },
        Tab {
            id: "stock-tab-landed-cost-exceptions",
            ..Tab::patch(&landed_costs_href, &landed_costs_label, landed_costs_tab)
        },
    ];
    if !costs {
        let stock_post = stock_post.unwrap_or(false);
        tabs.retain(|tab| {
            (stock_post && tab.id == "stock-tab-exceptions")
                || matches!(
                    tab.id,
                    "stock-tab-movements" | "stock-tab-transfer-exceptions"
                )
        });
    }
    if page.shortage_count > 0 || shortages_tab {
        tabs.insert(
            1,
            Tab {
                id: "stock-tab-shortages",
                ..Tab::patch(&shortages_href, &shortages_label, shortages_tab)
            },
        );
    }
    let mut body = super::render(Tabs {
        id: "stock-tabs",
        label: "Stock views",
        class: "mt-4",
        tabs,
    })?;

    if exceptions_tab {
        let rights = ExceptionRights {
            manage: ctx.can_manage(db).await?,
            costs,
            enters_costs: ctx.can_enter_costs(db).await?,
            post: ctx
                .can_in(
                    db,
                    page.exceptions.company_id,
                    crate::contributions::STOCK_POST,
                )
                .await?,
        };
        body.push(
            &super::stock_exceptions_view::render_tab(
                &mut page.exceptions,
                &page.pages,
                db,
                ctx,
                &page.list,
                &page.catalog,
                page.framed,
                rights,
            )
            .await?,
        );
        let actions = if rights.manage && page.exceptions.company_id.is_some() {
            super::buttons(vec![action(
                "stock-receiving-location-header",
                "Receiving location",
                "open_receiving_location",
                None,
            )?])?
        } else {
            Html::EMPTY
        };
        return posting_view::shell(
            "stock-index",
            PageVariant::List,
            "Stock",
            DESCRIPTION,
            Html::EMPTY,
            actions,
            &page.notice,
            body,
        );
    }

    if transfers_tab {
        // Transfers only ask manage and post, never priced costs.
        let rights = ExceptionRights {
            manage: ctx.can_manage(db).await?,
            costs,
            enters_costs: false,
            post: ctx
                .can_in(
                    db,
                    page.transfers.company_id,
                    crate::contributions::STOCK_POST,
                )
                .await?,
        };
        body.push(
            &super::stock_transfers_view::render_tab(
                &mut page.transfers,
                &page.pages,
                db,
                ctx,
                &page.list,
                &page.catalog,
                page.framed,
                rights,
            )
            .await?,
        );
        return posting_view::shell(
            "stock-index",
            PageVariant::List,
            "Stock",
            DESCRIPTION,
            Html::EMPTY,
            Html::EMPTY,
            &page.notice,
            body,
        );
    }

    if returns_tab {
        let rights = ExceptionRights {
            manage: ctx.can_manage(db).await?,
            costs,
            enters_costs: ctx.can_enter_costs(db).await?,
            post: ctx
                .can_in(
                    db,
                    page.returns.company_id,
                    crate::contributions::STOCK_POST,
                )
                .await?,
        };
        body.push(
            &super::stock_returns_view::render_tab(
                &mut page.returns,
                &page.pages,
                db,
                ctx,
                &page.list,
                &page.catalog,
                page.framed,
                rights,
            )
            .await?,
        );
        let actions = if rights.manage && page.returns.company_id.is_some() {
            super::buttons(vec![action(
                "stock-return-location-header",
                "Sales return location",
                "open_return_location",
                None,
            )?])?
        } else {
            Html::EMPTY
        };
        return posting_view::shell(
            "stock-index",
            PageVariant::List,
            "Stock",
            DESCRIPTION,
            Html::EMPTY,
            actions,
            &page.notice,
            body,
        );
    }

    if landed_costs_tab {
        let enters_costs = ctx.can_enter_costs(db).await?;
        body.push(
            &super::stock_landed_costs_view::render_tab(
                &mut page.landed_costs,
                &page.pages,
                db,
                ctx,
                &page.list,
                page.framed,
                costs && enters_costs,
            )
            .await?,
        );
        return posting_view::shell(
            "stock-index",
            PageVariant::List,
            "Stock",
            DESCRIPTION,
            Html::EMPTY,
            Html::EMPTY,
            &page.notice,
            body,
        );
    }

    if let Some(message) = posting_refusal {
        body.push(&super::render(Alert {
            kind: StatusKind::Info,
            id: "stock-posting-company",
            class: "mt-4",
            body: text(message),
        })?);
    }
    if shortages_tab {
        let manage = ctx.can_manage(db).await?;
        let post = ctx.can(db, crate::contributions::STOCK_POST).await?;
        let stock_post = stock_post.unwrap_or(false);
        body.push(&shortages(
            page,
            stock_post,
            manage && post && posting_refusal.is_none(),
        )?);
        if let Some(modal) = page
            .exceptions
            .location_modal
            .as_ref()
            .filter(|modal| manage && modal.issue)
        {
            body.push(&super::stock_exceptions_view::render_location_modal(modal)?);
        }
        let actions = if manage && company.is_some() {
            action(
                "stock-issue-location",
                "Issue location",
                "open_issue_location",
                None,
            )?
        } else {
            Html::EMPTY
        };
        return posting_view::shell(
            "stock-index",
            PageVariant::List,
            "Stock",
            DESCRIPTION,
            Html::EMPTY,
            actions,
            &page.notice,
            body,
        );
    }

    let manage = ctx.can_manage(db).await?;
    let post = ctx.can(db, crate::contributions::STOCK_POST).await?;
    let materials = usize::from(page.catalog.has_materials);
    let locations = page.catalog.locations.len();
    let can_post = posting_refusal.is_none();
    let allowed = |name: &str| {
        can_post
            && match name {
                "open_count" | "open_location" => manage,
                _ => post,
            }
            && super::posting::open_refused(name, ctx.company(), materials, locations).is_none()
    };
    body.push(&movements(page, db, ctx, can_post, &allowed).await?);
    if can_post {
        if let Some(form) = &page.posting {
            let enters_costs = ctx.can_enter_costs(db).await?;
            body.push(&posting_view::posting_modal(
                form,
                &page.catalog,
                enters_costs,
            )?);
        }
        if let Some(form) = &page.location {
            body.push(&posting_view::location_modal(form)?);
        }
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
        "Issue" | "Count" => BadgeKind::Warning,
        _ => BadgeKind::Neutral,
    }
}

async fn movements(
    page: &mut Stock,
    db: &Db,
    ctx: &Ctx<'_>,
    can_post: bool,
    allowed: &(impl Fn(&str) -> bool + Sync),
) -> Result<Html> {
    let mut body = Html::EMPTY;
    let display = super::valuation_shared::display_context(&page.pages, db, ctx.scope).await?;
    let _ = page.columns.load(&page.rows, |row| row.id.to_string());
    let rows = page
        .rows
        .iter()
        .map(|row| {
            let id = row.id.to_string();
            let href = format!("/factory/stock/{id}");
            let described = super::movement_display::describe_movement(row, &page.catalog);
            let movement_link = super::render(RecordLink {
                workspace: page.framed,
                kind: "factory/inventory_movement",
                record_id: &id,
                href: &href,
                class: "font-medium text-link hover:underline",
                body: text(&format!("#{}", row.id)),
            })?;
            let item_link = super::render(RecordLink {
                workspace: page.framed,
                kind: "factory/inventory_movement",
                record_id: &id,
                href: &href,
                class: "font-medium text-link hover:underline",
                body: text(&described.item),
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
                .slot("movement", movement_link)
                .cell("when", instant_cell(&display, row.effective_at))
                .slot("kind", status_badge(kind_tone(label), label))
                .slot("item", item_link)
                .cell("quantity", Cell::text(described.quantity))
                .cell("location", Cell::text(described.location))
                .cell("evidence", Cell::text(&row.evidence));
            flex.dom_id = Some(format!("stock-row-{id}"));
            Ok(flex)
        })
        .collect::<Result<Vec<_>>>()?;
    let form = page.list.filters_form();
    body.push(&super::render(FilterToolbar {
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
    })?);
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
        empty.action = if page.catalog.locations.is_empty() && allowed("open_location") {
            action(
                "stock-add-location-empty",
                "Add a location",
                "open_location",
                None,
            )?
        } else if can_post
            && !page.catalog.has_materials
            && ctx.can(db, crate::contributions::CATALOG_MANAGE).await?
        {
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
    let mut table = FlexTable::new("stock-table", page.columns.flex_columns(), rows)
        .phone_columns(&["item", "kind", "quantity", "location", "when", "evidence"])
        .pagination(Pagination::new(
            "stock-pagination",
            PageCounts::new(page.list.page, page.list.page_size, page.total),
            page_sizes(),
        ));
    table.event = "grid";
    table.zoom = page.columns.zoom;
    table.suggestions = page.columns.flex_suggestions();
    table.caption = "Stock movements";
    table.framed = false;
    if page.rows.is_empty() {
        table.empty = Some(TableEmpty::State(empty));
    }
    body.push(&super::render(Card {
        id: "stock-card",
        inner_class: "p-0",
        class: "mt-4",
        body: super::render(table)?,
        ..Card::default()
    })?);

    Ok(body)
}

fn delivery_date_form(id: i64, refused: Option<&(String, String)>) -> Result<Html> {
    use bilibi_ui::{Button, ButtonVariant, Cluster, Field, Form, InputKind};
    let form = format!("delivery-{id}");
    let mut date = Field::in_form("delivery", "date")
        .id(format!("{form}-date"))
        .kind(InputKind::Date)
        .label("Delivery date")
        .wrapper_class("mb-0")
        .required();
    if let Some((value, message)) = refused {
        date = date.value(value).errors(vec![message.clone()]);
    }
    super::render(Form {
        id: &form,
        event: "retry_delivery",
        body: super::render(Cluster {
            parts: vec![
                super::render(
                    Field::in_form("delivery", "id")
                        .id(format!("{form}-id"))
                        .kind(InputKind::Hidden)
                        .value(id.to_string()),
                )?,
                super::render(date)?,
                super::render(Button {
                    variant: ButtonVariant::Primary,
                    button_type: "submit",
                    working: "Posting…",
                    body: text("Retry"),
                    ..Button::default()
                })?,
            ],
        })?,
        ..Form::default()
    })
}

fn shortages(page: &mut Stock, post: bool, can_retry: bool) -> Result<Html> {
    let _ = page.shortage_columns.load(&page.shortages, |r| {
        format!("{}-{}", r.delivery_id, r.line_number)
    });
    let rows = page
        .shortages
        .iter()
        .map(|r| {
            let number = r
                .delivery_number
                .clone()
                .unwrap_or_else(|| format!("#{}", r.delivery_id));
            let lots = r
                .lots
                .iter()
                .map(|lot| format!("{} ({} {})", lot.lot_code, lot.quantity, r.unit_code))
                .collect::<Vec<_>>()
                .join(", ");
            let item = if lots.is_empty() {
                r.sku.clone()
            } else {
                format!("{} · {lots}", r.sku)
            };
            let next = match r.last_error.as_str() {
                "delivery_date_missing" if can_retry => {
                    delivery_date_form(r.deduction_id, page.refused_dates.get(&r.deduction_id))?
                }
                "delivery_date_missing" => text("Ask a stock manager to enter the delivery date."),
                _ => text(r.action),
            };
            let mut row = FlexRow::new(format!("{}-{}", r.delivery_id, r.line_number))
                .cell(
                    "delivery",
                    Cell::text(format!("{number}, line {}", r.line_number)),
                )
                .slot("sku", text(&item))
                .cell(
                    "quantity",
                    Cell::text(format!("{} {}", r.quantity, r.unit_code)),
                )
                .cell(
                    "location",
                    Cell::text(r.location_code.as_deref().unwrap_or("Not set")),
                )
                .slot("action", next);
            if post && r.last_error != "delivery_date_missing" {
                row.actions = super::render(bilibi_ui::IconButton {
                    id: &format!("retry-delivery-{}", r.deduction_id),
                    event: "retry_stock_line",
                    name: "id",
                    value: &r.deduction_id.to_string(),
                    ..bilibi_ui::IconButton::new("arrow-path", "Retry delivery")
                })?;
            }
            Ok(row)
        })
        .collect::<Result<Vec<_>>>()?;
    let mut table = FlexTable::new(
        "delivery-shortages",
        page.shortage_columns.flex_columns(),
        rows,
    )
    .phone_columns(&["sku", "quantity", "location", "delivery", "action"])
    .pagination(Pagination::new(
        "shortages-pagination",
        PageCounts::new(page.list.page, page.list.page_size, page.shortage_count),
        page_sizes(),
    ));
    table.actions = post;
    table.event = "shortage_grid";
    table.zoom = page.shortage_columns.zoom;
    table.suggestions = page.shortage_columns.flex_suggestions();
    table.caption = "Delivery shortages";
    table.framed = false;
    if page.shortages.is_empty() {
        table.empty = Some(TableEmpty::State(EmptyState::missing(
            "No delivery shortages",
            "",
        )));
    }
    super::render(Card {
        id: "shortages-card",
        inner_class: "p-0",
        class: "mt-4",
        body: super::render(table)?,
        ..Card::default()
    })
}
