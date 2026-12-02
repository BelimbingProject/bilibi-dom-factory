//! HTML rendering for `/factory/valuation` (`Valuation`): company-wide WACD
//! balances, location breakdowns, cost ledger and the Settle cost basis modal.
use super::{
    action, buttons, link, render, text,
    valuation::{CostBasisDraft, Valuation, COST_BASIS_FIELDS, DESCRIPTION, PAGE_SIZES},
    valuation_shared::{
        cost_source_label, date_cell, display_context, entry_kind_badge, format_date, format_money,
        format_unit_cost, quantity_with_unit, tx_kind_label,
    },
    Ctx,
};
use crate::{CostEntry, CostEntryKind, MaterialValuation, MaterialValuationDetail};
use bilibi_database::{Db, Result};
use bilibi_datetime::DisplayContext;
use bilibi_ui::{
    choices, params, status_badge, Alert, BadgeKind, Button, ButtonVariant, Card, Cell, Choice,
    EmptyState, Field, FilterToolbar, FlashGroup, FlexRow, FlexTable, Form, Header, Html,
    IconButton, InputKind, Modal, ModalWidth, PageVariant, Pagination, SectionHeading, StatItem,
    StatStrip, StatusKind, Tab, TableEmpty, Tabs, ToolbarControl,
};
use std::collections::HashMap;

impl Valuation {
    pub(super) async fn render(&mut self, db: &Db, ctx: &Ctx<'_>) -> Result<String> {
        let manage = ctx.can_manage(db).await?;
        let display = display_context(ctx.pages, db, ctx.scope).await?;
        let header_actions = link("Period closings", "/factory/closings")?;

        let mut balances_query = HashMap::new();
        if let Some(as_of) = self.as_of() {
            balances_query.insert("as_of".into(), as_of.to_owned());
        }
        let ledger_query = HashMap::from([("tab".into(), "ledger".into())]);
        let balances_href = params::address("/factory/valuation", &balances_query);
        let ledger_href = params::address("/factory/valuation", &ledger_query);

        let mut body = render(Tabs {
            id: "valuation-tabs",
            label: "Valuation views",
            class: "mt-4",
            tabs: vec![
                Tab {
                    id: "valuation-tab-balances",
                    ..Tab::patch(&balances_href, "Balances", !self.is_ledger_tab())
                },
                Tab {
                    id: "valuation-tab-ledger",
                    ..Tab::patch(&ledger_href, "Cost ledger", self.is_ledger_tab())
                },
            ],
        })?;

        if self.is_ledger_tab() {
            body.push(&self.render_ledger_tab(&display, manage)?);
        } else {
            body.push(&self.render_balances_tab(&display, manage)?);
        }

        if let Some(draft) = &self.modal {
            body.push(&Self::render_cost_basis_modal(&display, draft)?);
        }

        let mut content = render(Header {
            title: text("Inventory valuation"),
            subtitle: DESCRIPTION,
            actions: header_actions,
            ..Header::default()
        })?;
        if let Some(err) = &self.notice.error {
            content.push(&render(Alert {
                kind: StatusKind::Error,
                id: "valuation-error",
                class: "mt-4",
                body: text(err),
            })?);
        }
        content.push(&body);

        let mut html = render(FlashGroup {
            id: "flash-group",
            flash: self.notice.flash_map(),
        })?;
        html.push(&render(bilibi_ui::Page {
            id: "valuation-index",
            variant: PageVariant::List,
            body: content,
            ..bilibi_ui::Page::default()
        })?);
        Ok(html.as_str().to_owned())
    }

    fn render_balances_tab(&mut self, display: &DisplayContext, manage: bool) -> Result<Html> {
        let form = self.list.filters_form();
        let search_needle = self.list.search.trim().to_lowercase();
        let filtered: Vec<&MaterialValuation> = self
            .valuations
            .iter()
            .filter(|v| {
                search_needle.is_empty()
                    || v.sku.to_lowercase().contains(&search_needle)
                    || v.title.to_lowercase().contains(&search_needle)
            })
            .collect();

        let page = self.list.paginate(&filtered);
        let _ = self
            .balance_columns
            .load(page.entries, |v| v.item_id.to_string());

        let mut out = render(FilterToolbar {
            class: "mt-4",
            ..FilterToolbar::new(
                "valuation-balances-filters",
                vec![
                    ToolbarControl::search(
                        "valuation-balances-search",
                        "search",
                        "Search materials",
                        &form["search"],
                        "Search by SKU or material...",
                    ),
                    ToolbarControl::date(
                        "valuation-balances-as-of",
                        "as_of",
                        "As of date",
                        &form["as_of"],
                    ),
                ],
            )
        })?;

        let rows = page
            .entries
            .iter()
            .map(|v| {
                let mut row = FlexRow::new(v.item_id.to_string())
                    .cell("sku", Cell::text(&v.sku))
                    .cell("title", Cell::text(&v.title))
                    .cell(
                        "on_hand",
                        Cell::text(quantity_with_unit(&v.on_hand_quantity, &v.native_unit.code)),
                    )
                    .cell(
                        "unit_cost",
                        Cell::text(format_unit_cost(
                            &v.unit_cost,
                            &v.currency_code,
                            &v.native_unit.code,
                        )),
                    )
                    .cell(
                        "total_value",
                        Cell::text(format_money(&v.total_value, &v.currency_code)),
                    )
                    .cell(
                        "last_movement",
                        match &v.last_effective_date {
                            Some(d) => date_cell(display, d),
                            None => Cell::text("—"),
                        },
                    )
                    .slot(
                        "status",
                        if v.retired {
                            status_badge(BadgeKind::Neutral, "Retired")
                        } else {
                            status_badge(BadgeKind::Success, "Active")
                        },
                    );
                row.dom_id = Some(format!("valuation-material-{}", v.item_id));
                row.actions = render(IconButton {
                    id: &format!("valuation-inspect-{}", v.item_id),
                    event: "inspect_material",
                    name: "id",
                    value: &v.item_id.to_string(),
                    ..IconButton::new("eye", "Inspect material valuation")
                })?;
                Ok(row)
            })
            .collect::<Result<Vec<_>>>()?;

        let has_active_filter = !search_needle.is_empty() || self.as_of().is_some();
        let empty = if has_active_filter {
            let clear = action(
                "valuation-clear-filters",
                "Clear filters",
                "clear_filters",
                None,
            )?;
            EmptyState::missing(
                "No materials match",
                "Clear the search or cut-off date to see all valued stock.",
            )
            .action(clear)
        } else {
            EmptyState::missing(
                "No valued stock yet",
                "Create a material and post a receipt or production output to track stock value.",
            )
            .action(link("Open materials", "/factory/materials")?)
        };

        let mut flex = FlexTable::new(
            "valuation-balances-table",
            self.balance_columns.flex_columns(),
            rows,
        );
        flex.event = "grid";
        flex.zoom = self.balance_columns.zoom;
        flex.suggestions = self.balance_columns.flex_suggestions();
        flex.add_query = &self.balance_columns.add_query;
        flex.caption = "Material valuations";
        flex.framed = false;
        flex.actions = true;
        if page.entries.is_empty() {
            flex.empty = Some(TableEmpty::State(empty));
        }

        let mut card_body = render(flex)?;
        card_body.push(&render(Pagination::new(
            "valuation-balances-pagination",
            page.counts,
            &PAGE_SIZES,
        ))?);
        out.push(&render(Card {
            id: "valuation-balances-card",
            inner_class: "p-0",
            class: "mt-4",
            body: card_body,
            ..Card::default()
        })?);

        if let Some(detail) = &self.detail.clone() {
            out.push(&self.render_material_detail(display, detail, manage)?);
        }
        Ok(out)
    }

    fn render_material_detail(
        &mut self,
        display: &DisplayContext,
        detail: &MaterialValuationDetail,
        manage: bool,
    ) -> Result<Html> {
        let s = &detail.summary;
        let mut out = render(SectionHeading {
            id: "valuation-detail-heading",
            title: &format!("{} · {}", s.sku, s.title),
            class: "mt-6",
            actions: action(
                "valuation-close-detail",
                "Close detail",
                "close_material",
                None,
            )?,
            ..SectionHeading::default()
        })?;
        out.push(&render(StatStrip {
            id: "valuation-detail-stats",
            title: "Material valuation summary",
            items: vec![
                StatItem::number(
                    "On hand",
                    quantity_with_unit(&s.on_hand_quantity, &s.native_unit.code),
                ),
                StatItem::number(
                    "WACD unit cost",
                    format_unit_cost(&s.unit_cost, &s.currency_code, &s.native_unit.code),
                ),
                StatItem::number(
                    "Total value",
                    format_money(&s.total_value, &s.currency_code),
                ),
            ],
            ..StatStrip::default()
        })?);

        let _ = self
            .location_columns
            .load(&detail.locations, |loc| loc.location.id.to_string());
        let loc_rows = detail
            .locations
            .iter()
            .map(|loc| {
                let mut row = FlexRow::new(loc.location.id.to_string())
                    .cell("code", Cell::text(&loc.location.code))
                    .cell("name", Cell::text(&loc.location.name))
                    .cell(
                        "on_hand",
                        Cell::text(quantity_with_unit(
                            &loc.on_hand_quantity,
                            &s.native_unit.code,
                        )),
                    )
                    .cell(
                        "total_value",
                        Cell::text(format_money(&loc.total_value, &s.currency_code)),
                    );
                row.dom_id = Some(format!("valuation-location-{}", loc.location.id));
                row
            })
            .collect::<Vec<_>>();

        let mut loc_table = FlexTable::new(
            "valuation-locations-table",
            self.location_columns.flex_columns(),
            loc_rows,
        );
        loc_table.event = "location_grid";
        loc_table.zoom = self.location_columns.zoom;
        loc_table.suggestions = self.location_columns.flex_suggestions();
        loc_table.add_query = &self.location_columns.add_query;
        loc_table.caption = "Balances by location";
        loc_table.framed = false;
        if detail.locations.is_empty() {
            loc_table.empty = Some(TableEmpty::State(EmptyState::missing(
                "No stock on hand",
                "Every stock location stands at zero quantity and value.",
            )));
        }
        out.push(&render(Card {
            id: "valuation-locations-card",
            title: "Balances by location",
            inner_class: "p-0",
            class: "mt-4",
            body: render(loc_table)?,
            ..Card::default()
        })?);

        let entries = self.detail_entries.clone();
        let _ = self
            .detail_entry_columns
            .load(&entries, |e| e.id.to_string());
        let entry_rows = entries
            .iter()
            .map(|e| Self::entry_row(display, e, manage, "detail"))
            .collect::<Result<Vec<_>>>()?;
        let mut entry_table = FlexTable::new(
            "valuation-detail-entries-table",
            self.detail_entry_columns.flex_columns(),
            entry_rows,
        );
        entry_table.event = "detail_entry_grid";
        entry_table.zoom = self.detail_entry_columns.zoom;
        entry_table.suggestions = self.detail_entry_columns.flex_suggestions();
        entry_table.add_query = &self.detail_entry_columns.add_query;
        entry_table.caption = "Recent cost entries";
        entry_table.framed = false;
        entry_table.actions = manage;
        out.push(&render(Card {
            id: "valuation-detail-entries-card",
            title: "Recent cost entries",
            inner_class: "p-0",
            class: "mt-4",
            body: render(entry_table)?,
            ..Card::default()
        })?);
        Ok(out)
    }

    fn render_ledger_tab(&mut self, display: &DisplayContext, manage: bool) -> Result<Html> {
        let form = self.list.filters_form();
        let search_needle = self.list.search.trim().to_lowercase();
        let filtered: Vec<&CostEntry> = self
            .ledger_entries
            .iter()
            .filter(|e| {
                search_needle.is_empty()
                    || e.sku.to_lowercase().contains(&search_needle)
                    || e.title.to_lowercase().contains(&search_needle)
                    || e.location_code.to_lowercase().contains(&search_needle)
                    || e.evidence
                        .as_deref()
                        .is_some_and(|ev| ev.to_lowercase().contains(&search_needle))
            })
            .collect();

        let page = self.list.paginate(&filtered);
        let _ = self.ledger_columns.load(page.entries, |e| e.id.to_string());

        let kind_choices: Vec<Choice> = choices(&[
            ("All entries", "all"),
            ("Operational postings", "posting"),
            ("Cost-basis settlements", "cost_basis"),
            ("WACD revaluations", "revaluation"),
            ("Period adjustments", "period_adjustment"),
        ]);

        let mut out = render(FilterToolbar {
            class: "mt-4",
            ..FilterToolbar::new(
                "valuation-ledger-filters",
                vec![
                    ToolbarControl::search(
                        "valuation-ledger-search",
                        "search",
                        "Search cost ledger",
                        &form["search"],
                        "Search by SKU, material, location or reference...",
                    ),
                    ToolbarControl::select(
                        "valuation-ledger-kind",
                        "entry_kind",
                        "Entry kind",
                        &form["entry_kind"],
                        kind_choices,
                    ),
                ],
            )
        })?;

        let rows = page
            .entries
            .iter()
            .map(|e| Self::entry_row(display, e, manage, "ledger"))
            .collect::<Result<Vec<_>>>()?;

        let mut flex = FlexTable::new(
            "valuation-ledger-table",
            self.ledger_columns.flex_columns(),
            rows,
        );
        flex.event = "ledger_grid";
        flex.zoom = self.ledger_columns.zoom;
        flex.suggestions = self.ledger_columns.flex_suggestions();
        flex.add_query = &self.ledger_columns.add_query;
        flex.caption = "Append-only cost ledger";
        flex.framed = false;
        flex.actions = manage;
        if page.entries.is_empty() {
            let has_filter = !search_needle.is_empty() || form["entry_kind"] != "all";
            let empty = if has_filter {
                EmptyState::missing(
                    "No cost entries match",
                    "Clear the search or entry kind filter to see every recorded cost entry.",
                )
                .action(action(
                    "valuation-ledger-clear",
                    "Clear filters",
                    "clear_filters",
                    None,
                )?)
            } else {
                EmptyState::missing(
                    "No cost entries yet",
                    "Post a stock receipt, production output or consumption to populate the cost ledger.",
                )
            };
            flex.empty = Some(TableEmpty::State(empty));
        }

        let mut card_body = render(flex)?;
        card_body.push(&render(Pagination::new(
            "valuation-ledger-pagination",
            page.counts,
            &PAGE_SIZES,
        ))?);
        out.push(&render(Card {
            id: "valuation-ledger-card",
            inner_class: "p-0",
            class: "mt-4",
            body: card_body,
            ..Card::default()
        })?);
        Ok(out)
    }

    fn entry_row(
        display: &DisplayContext,
        e: &CostEntry,
        manage: bool,
        prefix: &str,
    ) -> Result<FlexRow> {
        let reference = e.evidence.as_deref().or(e.reason.as_deref()).unwrap_or("—");
        let source = format!(
            "{} · {}",
            tx_kind_label(&e.transaction_kind),
            cost_source_label(e.cost_source)
        );
        let mut row = FlexRow::new(e.id.to_string())
            .cell("effective_date", date_cell(display, &e.effective_date))
            .cell("sku", Cell::text(&e.sku))
            .cell("location", Cell::text(&e.location_code))
            .slot("entry_kind", entry_kind_badge(e.entry_kind))
            .cell("cost_source", Cell::text(source))
            .cell(
                "quantity",
                Cell::text(quantity_with_unit(&e.native_quantity, &e.native_unit.code)),
            )
            .cell(
                "unit_cost",
                Cell::text(format_unit_cost(
                    &e.unit_cost,
                    &e.currency_code,
                    &e.native_unit.code,
                )),
            )
            .cell(
                "extended_cost",
                Cell::text(format_money(&e.extended_cost, &e.currency_code)),
            )
            .cell("evidence", Cell::text(reference));
        row.dom_id = Some(format!("cost-entry-{prefix}-{}", e.id));
        if manage
            && e.entry_kind == CostEntryKind::Posting
            && !e.native_quantity.starts_with('-')
            && matches!(
                e.transaction_kind.as_str(),
                "receipt" | "output" | "transform"
            )
        {
            row.actions = render(IconButton {
                id: &format!("settle-cost-basis-{prefix}-{}", e.transaction_entry_id),
                event: "open_cost_basis",
                name: "id",
                value: &e.transaction_entry_id.to_string(),
                ..IconButton::new("pencil", "Settle cost basis")
            })?;
        }
        Ok(row)
    }

    fn render_cost_basis_modal(display: &DisplayContext, draft: &CostBasisDraft) -> Result<Html> {
        let description = format!(
            "Entry #{} · {} · {} on {} ({}). Append a landed or invoice cost delta without altering prior rows.",
            draft.transaction_entry_id,
            draft.sku,
            quantity_with_unit(&draft.native_quantity, &draft.unit_code),
            format_date(display, &draft.effective_date),
            draft.currency_code,
        );
        let mut fields = draft.errors.render_feedback(
            "cost-basis-error-summary",
            "cost-basis-error-alert",
            COST_BASIS_FIELDS,
        )?;
        fields.push(&render(
            Field::in_form("cost_basis", "unit_cost")
                .label(format!(
                    "Settled unit cost ({} per {})",
                    draft.currency_code, draft.unit_code
                ))
                .value(&draft.unit_cost)
                .attr("inputmode", "decimal")
                .hint("Enter either settled unit cost or settled total cost, not both.")
                .errors(draft.errors.field_errors("unit_cost", "Settled unit cost")),
        )?);
        fields.push(&render(
            Field::in_form("cost_basis", "extended_cost")
                .label(format!("Settled total cost ({})", draft.currency_code))
                .value(&draft.extended_cost)
                .attr("inputmode", "decimal")
                .hint("Leave blank when giving settled unit cost above.")
                .errors(
                    draft
                        .errors
                        .field_errors("extended_cost", "Settled total cost"),
                ),
        )?);
        fields.push(&render(
            Field::in_form("cost_basis", "evidence")
                .label("Invoice or cost reference")
                .value(&draft.evidence)
                .required()
                .hint("Example: INV-2026-1042 or batch cost sheet ref.")
                .errors(
                    draft
                        .errors
                        .field_errors("evidence", "Invoice or cost reference"),
                ),
        )?);
        fields.push(&render(
            Field::in_form("cost_basis", "reason")
                .label("Reason for closed-period revision")
                .kind(InputKind::Textarea)
                .value(&draft.reason)
                .hint("Required only when the stock entry falls in an already closed month.")
                .errors(
                    draft
                        .errors
                        .field_errors("reason", "Reason for closed-period revision"),
                ),
        )?);

        let form_actions = buttons(vec![
            render(Button {
                variant: ButtonVariant::Primary,
                id: "cost-basis-submit",
                button_type: "submit",
                working: "Saving…",
                body: text("Save cost basis"),
                ..Button::default()
            })?,
            action("cost-basis-cancel", "Cancel", "cancel_cost_basis", None)?,
        ])?;

        let form = render(Form {
            id: "cost-basis-form",
            event: "save_cost_basis",
            body: fields,
            actions: form_actions,
            ..Form::default()
        })?;

        render(Modal {
            id: "cost-basis-modal",
            title: "Settle cost basis",
            description: &description,
            cancel_event: "cancel_cost_basis",
            width: ModalWidth::Narrow,
            close_icon: true,
            body: form,
            ..Modal::default()
        })
    }
}
