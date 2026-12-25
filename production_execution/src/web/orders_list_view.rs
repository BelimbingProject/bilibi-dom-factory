//! Rendering for `/factory/orders`: tab strip (`Production orders` and
//! `Confirmed sales orders`), list rows, filter toolbar, FlexTable,
//! pagination, and the Create Order modal.
use super::{
    order_shared::{
        self as os, errors_for, grid_combobox, grid_field, ButtonRow, Grid2, PageShell, Stack,
    },
    orders_list::{OrdersList, PAGE_SIZES},
    orders_sales_tab::{sales_line_choice_label, sales_line_key},
    shared as s,
};
use crate::OrderKind;
use bilibi_database::{Error, Result};
use bilibi_ui::{
    Alert, Button, ButtonVariant, Card, Cell, Choice, EmptyState, FilterToolbar, FlexRow,
    FlexTable, Fold, Form, Html, InputKind, Modal, ModalWidth, PageCounts, PageVariant, Pagination,
    RecordLink, StatusKind, Tab, TableEmpty, Tabs, ToolbarControl, NO_FLASH,
};

impl OrdersList {
    fn rows(&self) -> Result<Vec<FlexRow>> {
        let mut rows = Vec::with_capacity(self.orders.len());
        for order in &self.orders {
            let id = order.id.to_string();
            let href = format!("/factory/orders/{id}");
            let code_link = s::render(RecordLink {
                workspace: self.framed,
                kind: crate::records::ORDER_RECORD_KIND,
                record_id: &id,
                href: &href,
                class: "font-medium text-link hover:underline",
                body: Html::text(&order.code),
            })?;
            let revisions_text = match (order.formula_version, order.routing_version) {
                (Some(fv), Some(rv)) => format!("Formula v{fv} · Routing v{rv}"),
                _ => "Custom".into(),
            };
            let demand_text = match (
                order.sales_order_number.as_deref(),
                order.sales_order_line_number,
                order.demand_ref.as_deref(),
            ) {
                (_, _, Some(demand)) if !demand.trim().is_empty() => demand.to_owned(),
                (Some(so_num), Some(line_no), _) => format!("#{so_num} · Line {line_no}"),
                _ => "—".into(),
            };
            let mut row = FlexRow::new(&id)
                .slot("code", code_link)
                .cell(
                    "kind",
                    Cell::text(match order.kind {
                        OrderKind::Order => "Order",
                        OrderKind::Batch => "Batch",
                    }),
                )
                .slot("status", os::order_status_badge(order)?)
                .cell(
                    "product",
                    Cell::text(os::order_item_label(&self.product_names, order)),
                )
                .cell("revisions", Cell::text(revisions_text))
                .cell("demand_ref", Cell::text(demand_text));
            row.dom_id = Some(format!("order-row-{id}"));
            rows.push(row);
        }
        Ok(rows)
    }

    fn create_modal(&self) -> Result<Html> {
        if !self.can_manage || !self.draft.open {
            return Ok(Html::EMPTY);
        }
        let is_custom = self.draft.mode == "custom";
        let unit_choices: Vec<Choice> = self
            .units
            .iter()
            .filter(|u| !u.retired)
            .map(|u| Choice::new(&u.name, u.id.to_string()).detail(&u.code))
            .collect();
        let unit_label = self
            .draft
            .target_unit_id
            .parse::<i64>()
            .ok()
            .and_then(|id| {
                self.units
                    .iter()
                    .chain(self.selected_unit.iter())
                    .find(|unit| unit.id == id)
                    .map(|unit| {
                        Choice::new(unit.name.as_str(), unit.id.to_string())
                            .detail(unit.code.as_str())
                            .text()
                    })
            });

        let mut parts = Vec::new();
        if !self.draft.summary.items.is_empty() {
            parts.push(s::render(self.draft.summary.clone())?);
        }

        let mode_select = grid_field(
            "order-mode".into(),
            "order[mode]".into(),
            "Order type",
            &self.draft.mode,
        )
        .kind(InputKind::Select)
        .options(vec![
            Choice::new("Custom job", "custom"),
            Choice::new("From product definition", "defined"),
        ]);
        let kind = grid_field(
            "order-kind".into(),
            "order[kind]".into(),
            "Kind",
            &self.draft.kind,
        )
        .kind(InputKind::Select)
        .options(vec![
            Choice::new("Order", "order"),
            Choice::new("Batch", "batch"),
        ]);
        parts.push(s::render(Grid2 {
            parts: vec![s::render(mode_select)?, s::render(kind)?],
        })?);

        if is_custom && !self.staged_lines.is_empty() {
            let mut sales_choices = vec![Choice::new("None (standalone custom job)", "")];
            for line in &self.staged_lines {
                sales_choices.push(Choice::new(
                    sales_line_choice_label(line),
                    sales_line_key(line.sales_order_id, line.line_number),
                ));
            }
            let sales_box = grid_combobox(
                "order-sales-line".into(),
                "order[sales_line]".into(),
                "Sales order line (optional)",
                &self.draft.sales_line,
                "Choose sales order line…",
                sales_choices,
            );
            parts.push(s::render(sales_box)?);
        }

        let mut code = grid_field(
            "order-code".into(),
            "order[code]".into(),
            "Order code",
            &self.draft.code,
        )
        .required()
        .placeholder("Example: MO-2026-001");
        code.errors = errors_for(&self.draft.errors, "order-code");
        let demand = grid_field(
            "order-demand-ref".into(),
            "order[demand_ref]".into(),
            "Demand reference (optional)",
            &self.draft.demand_ref,
        );
        parts.push(s::render(Grid2 {
            parts: vec![s::render(code)?, s::render(demand)?],
        })?);

        if is_custom {
            let mut description = grid_field(
                "order-description".into(),
                "order[description]".into(),
                "Description",
                &self.draft.description,
            )
            .required()
            .placeholder("Example: Custom assembly per drawing #D-881");
            description.errors = errors_for(&self.draft.errors, "order-description");
            parts.push(s::render(description)?);

            let mut target_qty = grid_field(
                "order-target-quantity".into(),
                "order[target_quantity]".into(),
                "Target quantity (optional)",
                &self.draft.target_quantity,
            );
            target_qty
                .attrs
                .extra
                .push(("inputmode".into(), "decimal".into()));
            target_qty.errors = errors_for(&self.draft.errors, "order-target-quantity");

            let unit_control = if (unit_choices.is_empty()
                || !self.draft.target_unit_code.trim().is_empty())
                && self.draft.target_unit_id.trim().is_empty()
            {
                let mut ucode = grid_field(
                    "order-target-unit-id".into(),
                    "order[target_unit_code]".into(),
                    "Target unit (optional)",
                    &self.draft.target_unit_code,
                )
                .placeholder("Example: pcs");
                ucode.errors = errors_for(&self.draft.errors, "order-target-unit-id");
                s::render(ucode)?
            } else {
                os::search_picker(
                    "order-target-unit-id",
                    "order",
                    "target_unit_id",
                    "unit_query",
                    "Target unit (optional)",
                    &self.draft.target_unit_id,
                    &self.draft.unit_query,
                    unit_choices,
                    unit_label,
                    errors_for(&self.draft.errors, "order-target-unit-id"),
                )?
            };
            parts.push(s::render(Grid2 {
                parts: vec![s::render(target_qty)?, unit_control],
            })?);

            let due_on = grid_field(
                "order-due-on".into(),
                "order[due_on]".into(),
                "Due date (optional)",
                &self.draft.due_on,
            )
            .kind(InputKind::Date);
            parts.push(s::render(due_on)?);

            let steps_field = grid_field(
                "order-steps-text".into(),
                "order[steps_text]".into(),
                "Steps, one per line",
                &self.draft.steps_text,
            )
            .kind(InputKind::Textarea)
            .placeholder("SAW: Cut alloy bar to 95 mm blanks\nTURN: Turn outer diameter\nHOB: Cut 24 teeth\nQC: Final check");
            parts.push(s::render(Fold {
                id: "create-order-steps",
                title: "Planned steps (optional)",
                summary: "Add shop steps now, or record steps freely as work runs",
                open: !self.draft.steps_text.trim().is_empty(),
                body: s::render(steps_field)?,
            })?);
        } else {
            let product_choices: Vec<Choice> = self
                .definitions
                .iter()
                .map(|def| {
                    match self
                        .product_names
                        .get(&def.product_id)
                        .or_else(|| self.definition_names.get(&def.product_id))
                    {
                        Some((code, name)) => {
                            Choice::new(name, def.product_id.to_string()).detail(code)
                        }
                        None => Choice::new(
                            format!("Product #{}", def.product_id),
                            def.product_id.to_string(),
                        ),
                    }
                })
                .collect();
            let formula_choices: Vec<Choice> = self
                .formulas
                .iter()
                .rev()
                .map(|f| {
                    Choice::new(
                        format!("Version {} ({} lines)", f.version, f.lines.len()),
                        f.version.to_string(),
                    )
                })
                .collect();
            let routing_choices: Vec<Choice> = self
                .routings
                .iter()
                .rev()
                .map(|r| {
                    Choice::new(
                        format!("Version {} ({} steps)", r.version, r.operations.len()),
                        r.version.to_string(),
                    )
                })
                .collect();
            let product_label = self.draft.product_id.parse::<i64>().ok().and_then(|id| {
                self.definition_names
                    .get(&id)
                    .or_else(|| self.product_names.get(&id))
                    .map(|(code, name)| {
                        Choice::new(name.as_str(), id.to_string())
                            .detail(code.as_str())
                            .text()
                    })
            });

            parts.push(os::search_picker(
                "order-product-id",
                "order",
                "product_id",
                "product_query",
                "Product",
                &self.draft.product_id,
                &self.draft.product_query,
                product_choices,
                product_label,
                errors_for(&self.draft.errors, "order-product-id"),
            )?);

            let mut formula = grid_combobox(
                "order-formula-version".into(),
                "order[formula_version]".into(),
                "Formula revision",
                &self.draft.formula_version,
                if self.draft.product_id.is_empty() {
                    "Choose a product first"
                } else {
                    "Select formula version…"
                },
                formula_choices,
            );
            formula.errors = errors_for(&self.draft.errors, "order-formula-version");
            let mut routing = grid_combobox(
                "order-routing-version".into(),
                "order[routing_version]".into(),
                "Routing revision",
                &self.draft.routing_version,
                if self.draft.product_id.is_empty() {
                    "Choose a product first"
                } else {
                    "Select routing version…"
                },
                routing_choices,
            );
            routing.errors = errors_for(&self.draft.errors, "order-routing-version");
            parts.push(s::render(Grid2 {
                parts: vec![s::render(formula)?, s::render(routing)?],
            })?);

            let mut target_qty = grid_field(
                "order-target-quantity".into(),
                "order[target_quantity]".into(),
                "Target quantity",
                &self.draft.target_quantity,
            );
            target_qty
                .attrs
                .extra
                .push(("inputmode".into(), "decimal".into()));
            target_qty.errors = errors_for(&self.draft.errors, "order-target-quantity");
            let target_unit = os::search_picker(
                "order-target-unit-id",
                "order",
                "target_unit_id",
                "unit_query",
                "Target unit",
                &self.draft.target_unit_id,
                &self.draft.unit_query,
                unit_choices,
                unit_label,
                errors_for(&self.draft.errors, "order-target-unit-id"),
            )?;
            let due_on = grid_field(
                "order-due-on".into(),
                "order[due_on]".into(),
                "Due date",
                &self.draft.due_on,
            )
            .kind(InputKind::Date);
            let plan_body = s::render(Stack {
                parts: vec![
                    s::render(Grid2 {
                        parts: vec![s::render(target_qty)?, target_unit],
                    })?,
                    s::render(due_on)?,
                ],
            })?;
            let plan_open = !self.draft.target_quantity.is_empty()
                || !self.draft.target_unit_id.is_empty()
                || !self.draft.unit_query.is_empty()
                || !self.draft.due_on.is_empty()
                || self.draft.errors.contains_key("order-target-quantity")
                || self.draft.errors.contains_key("order-target-unit-id");
            parts.push(s::render(Fold {
                id: "create-order-work-plan",
                title: "Work plan (optional)",
                summary: "Quantity, unit and due date printed on the order sheet",
                open: plan_open,
                body: plan_body,
            })?);
        }

        let mut actions = s::render(Button {
            id: "create-order-submit",
            variant: ButtonVariant::Primary,
            button_type: "submit",
            body: Html::text("Create order"),
            ..Button::default()
        })?;
        actions.push(&s::render(Button {
            id: "create-order-cancel",
            button_type: "button",
            event: "close_create",
            body: Html::text("Cancel"),
            ..Button::default()
        })?);
        let form = Form {
            id: "create-order-form",
            event: "change_create",
            change: true,
            body: s::render(Stack { parts })?,
            actions: s::render(ButtonRow { body: actions })?,
            ..Form::default()
        }
        .submit_event("create_order")
        .map_err(|_| Error::Internal)?;

        s::render(Modal {
            id: "create-order-modal",
            title: "New production order",
            cancel_event: "close_create",
            width: ModalWidth::Wide,
            description: "",
            close_icon: true,
            body: form,
            ..Modal::default()
        })
    }

    pub(super) fn view(&self) -> Result<String> {
        let mut parts = Vec::new();
        if let Some(error) = &self.error {
            parts.push(s::render(Alert {
                kind: StatusKind::Error,
                id: "orders-error",
                class: "",
                body: Html::text(error),
            })?);
        }

        let on_sales_tab = self.active_tab() == "sales_orders";
        let mut orders_tab =
            Tab::button("switch_tab", "orders", "Production orders", !on_sales_tab);
        orders_tab.id = "orders-tab-production";
        orders_tab.count = self.total.to_string();
        let mut sales_tab = Tab::button(
            "switch_tab",
            "sales_orders",
            "Confirmed sales orders",
            on_sales_tab,
        );
        sales_tab.id = "orders-tab-sales";
        if !self.staged_lines.is_empty() {
            sales_tab.count = self.staged_lines.len().to_string();
        }
        parts.push(s::render(Tabs {
            id: "orders-view-tabs",
            label: "Production order views",
            class: "",
            tabs: vec![orders_tab, sales_tab],
        })?);

        if on_sales_tab {
            parts.extend(self.render_sales_orders_tab()?);
        } else {
            let toolbar = FilterToolbar::new(
                "orders-filters",
                vec![
                    ToolbarControl::search(
                        "orders-search",
                        "search",
                        "Search",
                        &self.list.search,
                        "Search order code, description or demand ref…",
                    ),
                    ToolbarControl::select(
                        "orders-status-filter",
                        "status",
                        "Status",
                        self.list
                            .filters
                            .get("status")
                            .map(String::as_str)
                            .unwrap_or(""),
                        vec![
                            Choice::new("All statuses", ""),
                            Choice::new("Created", "created"),
                            Choice::new("Released", "released"),
                            Choice::new("Started", "started"),
                            Choice::new("Ended", "ended"),
                        ],
                    ),
                    ToolbarControl::select(
                        "orders-kind-filter",
                        "kind",
                        "Kind",
                        self.list
                            .filters
                            .get("kind")
                            .map(String::as_str)
                            .unwrap_or(""),
                        vec![
                            Choice::new("All kinds", ""),
                            Choice::new("Order", "order"),
                            Choice::new("Batch", "batch"),
                        ],
                    ),
                ],
            );
            parts.push(s::render(toolbar)?);

            let rows = self.rows()?;
            let none = rows.is_empty();
            let counts = PageCounts::new(self.list.page, self.list.page_size, self.total);
            let mut table = FlexTable::new("orders-table", self.columns.flex_columns(), rows)
                .phone_columns(&["code", "status", "product", "kind", "demand_ref"])
                .pagination(Pagination::new("orders-pagination", counts, &PAGE_SIZES));
            table.zoom = self.columns.zoom;
            table.suggestions = self.columns.flex_suggestions();
            table.framed = false;
            table.event = "grid";
            table.caption = "Production orders";
            if none {
                let mut empty = EmptyState::missing(
                    "No production orders",
                    "Open a custom job or a product run to start work on the shop floor.",
                );
                if self.can_manage {
                    empty.action = s::render(Button {
                        id: "orders-empty-create",
                        variant: ButtonVariant::Primary,
                        button_type: "button",
                        event: "open_create",
                        body: Html::text("New order"),
                        ..Button::default()
                    })?;
                }
                table.empty = Some(TableEmpty::State(empty));
            }
            parts.push(s::render(Card {
                id: "orders-card",
                inner_class: "p-0",
                body: s::render(table)?,
                ..Card::default()
            })?);
        }

        let actions = if self.can_manage {
            s::render(Button {
                id: "new-order-button",
                variant: ButtonVariant::Primary,
                button_type: "button",
                event: "open_create",
                body: Html::text("New order"),
                ..Button::default()
            })?
        } else {
            Html::EMPTY
        };

        Ok(s::render(PageShell {
            flash: NO_FLASH,
            id: "production-orders-index",
            variant: PageVariant::List,
            back: Html::EMPTY,
            title: Html::text("Production orders"),
            subtitle: "",
            title_actions: Html::EMPTY,
            actions,
            body: s::render(Stack { parts })?,
            dialog: self.create_modal()?,
        })?
        .as_str()
        .to_owned())
    }
}
