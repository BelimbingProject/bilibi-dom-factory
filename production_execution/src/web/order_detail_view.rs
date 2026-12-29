//! Rendering for `/factory/orders/{id}`: summary facts (including live
//! material cost so far and custom-job WIP relief), lifecycle record actions,
//! confirmation dialogs, recorded executions, worker time, and status history.
use super::{
    order_detail::{OrderDetail, PendingTransition, HEADER_ACTION_SLOT},
    order_shared::{self as os, PageShell, Stack},
    order_time::format_hours_minutes,
    shared as s,
};
use crate::{Order, OrderKind, OrderStatus};
use bilibi_database::{Error, Result};
use bilibi_ui::{
    history::{Change, Circle, Details, Event, History, Person},
    Alert, BackLink, Button, ButtonVariant, Card, Cell, ConfirmDialog, EmptyState, Fact, Facts,
    FlexRow, FlexTable, Html, LivePanelAnchor, LivePanelStack, PageCounts, PageVariant, Pagination,
    RecordLink, SectionHeading, StatItem, StatStrip, StatusKind, TableEmpty, NO_FLASH,
};
use rust_decimal::Decimal;
use std::str::FromStr;

/// Formats an exact currency-rounded PostgreSQL decimal string (`"240.00"`,
/// `"1250"`, `"12.500"`) with currency code and thousands separators via
/// `bilibi_locale::money`, keeping the currency's exact decimal places.
fn format_currency_figure(currency: &str, raw: &str) -> String {
    match Decimal::from_str(raw.trim()) {
        Ok(amount) => {
            let places = amount.scale();
            format!("{currency} {}", bilibi_locale::money(amount, places))
        }
        Err(_) => format!("{currency} {raw}"),
    }
}

impl OrderDetail {
    pub(super) fn item_sku(&self, id: i64) -> String {
        self.items
            .iter()
            .find(|i| i.id == id)
            .map(|i| i.sku.clone())
            .unwrap_or_else(|| format!("#{id}"))
    }

    pub(super) fn item_label(&self, id: i64) -> String {
        self.items
            .iter()
            .find(|i| i.id == id)
            .map(|i| format!("{} — {}", i.sku, i.title))
            .unwrap_or_else(|| format!("Item #{id}"))
    }

    pub(super) fn unit_code(&self, id: i64) -> String {
        self.units
            .iter()
            .find(|u| u.id == id)
            .map(|u| u.code.clone())
            .unwrap_or_else(|| format!("unit #{id}"))
    }

    pub(super) fn resource_label(&self, id: i64) -> String {
        self.resources
            .iter()
            .find(|r| r.id == id)
            .map(|r| format!("{} ({})", r.name, r.code))
            .unwrap_or_else(|| format!("Resource #{id}"))
    }

    fn material_cost_text(&self) -> Option<String> {
        let summaries = self.cost_summaries.as_ref()?;
        if summaries.is_empty() {
            return Some(match &self.default_currency {
                Some(code) => format!("{code} 0.00"), // money-rounding: empty-order display placeholder when zero cost entries exist yet
                None => "None yet".into(),
            });
        }
        Some(
            summaries
                .iter()
                .map(|c| format_currency_figure(&c.currency_code, &c.material_cost))
                .collect::<Vec<_>>()
                .join(" · "),
        )
    }

    fn custom_wip_breakdown(&self) -> Option<(String, String)> {
        let summaries = self.cost_summaries.as_ref()?;
        if summaries.is_empty() && self.wip_reliefs.is_empty() {
            return None;
        }
        let mut relieved_parts = Vec::new();
        let mut remaining_parts = Vec::new();
        for c in summaries {
            let wip = Decimal::from_str(&c.unabsorbed_wip).unwrap_or(Decimal::ZERO);
            let places = wip.scale();
            let relieved: Decimal = self
                .wip_reliefs
                .iter()
                .filter(|r| r.currency_code == c.currency_code)
                .filter_map(|r| Decimal::from_str(&r.relieved_amount).ok())
                .sum();
            let remaining = wip - relieved;
            relieved_parts.push(format!(
                "{} {}",
                c.currency_code,
                bilibi_locale::money(relieved, places)
            ));
            remaining_parts.push(format!(
                "{} {}",
                c.currency_code,
                bilibi_locale::money(remaining, places)
            ));
        }
        if relieved_parts.is_empty() {
            return None;
        }
        Some((relieved_parts.join(" · "), remaining_parts.join(" · ")))
    }

    fn summary_card(&self, order: &Order) -> Result<Html> {
        let mut items = Vec::new();
        if let Some(pid) = order.product_id {
            items.push(Fact {
                title: "Product",
                id: "order-fact-product",
                value: Html::text(&os::product_label(&self.product_names, pid)),
            });
        }
        if let Some(desc) = order
            .description
            .as_deref()
            .filter(|d| !d.trim().is_empty())
        {
            items.push(Fact {
                title: "Description",
                id: "order-fact-description",
                value: Html::text(desc),
            });
        }
        items.push(Fact {
            title: "Kind",
            id: "order-fact-kind",
            value: Html::text(match order.kind {
                OrderKind::Order => "Order",
                OrderKind::Batch => "Batch",
            }),
        });
        if let (Some(fv), Some(rv)) = (order.formula_version, order.routing_version) {
            items.push(Fact {
                title: "Formula revision",
                id: "order-fact-formula",
                value: Html::text(&format!("v{fv}")),
            });
            items.push(Fact {
                title: "Routing revision",
                id: "order-fact-routing",
                value: Html::text(&format!("v{rv}")),
            });
        }
        if let (Some(so_id), Some(line_no)) = (order.sales_order_id, order.sales_order_line_number)
        {
            let so_str = so_id.to_string();
            let href = format!("/commerce/sales-orders/{so_str}");
            let label = match order.sales_order_number.as_deref() {
                Some(num) => format!("#{num} · Line {line_no}"),
                None => format!("Sales order #{so_id} · Line {line_no}"),
            };
            items.push(Fact {
                title: "Sales order",
                id: "order-fact-sales-order",
                value: s::render(RecordLink {
                    workspace: self.framed,
                    kind: "commerce.sales.order",
                    record_id: &so_str,
                    href: &href,
                    class: "font-medium text-link hover:underline",
                    body: Html::text(&label),
                })?,
            });
        } else if let Some(demand) = &order.demand_ref {
            items.push(Fact {
                title: "Demand reference",
                id: "order-fact-demand",
                value: Html::text(demand),
            });
        }
        if let Some(traveller) = &self.traveller {
            if let (Some(qty), Some(unit)) = (&traveller.quantity, &traveller.unit) {
                items.push(Fact {
                    title: "Target quantity",
                    id: "order-fact-target",
                    value: Html::text(&format!("{} {unit}", s::quantity(qty))),
                });
            }
            if let Some(due) = &traveller.due_on {
                let text = due
                    .parse::<jiff::civil::Date>()
                    .map(|d| self.display.render_date(d))
                    .unwrap_or_else(|_| due.clone());
                items.push(Fact {
                    title: "Due date",
                    id: "order-fact-due",
                    value: Html::text(&text),
                });
            }
        }
        items.extend(self.acceptance_facts()?);
        let cost_text = self.material_cost_text();
        if let Some(ref cost) = cost_text {
            items.push(Fact {
                title: "Material cost",
                id: "order-fact-material-cost",
                value: Html::text(cost),
            });
        }
        let wip_pair = order
            .is_custom()
            .then(|| self.custom_wip_breakdown())
            .flatten();
        if let Some((ref relieved, ref remaining)) = wip_pair {
            items.push(Fact {
                title: "WIP relieved to cost",
                id: "order-fact-wip-relieved",
                value: Html::text(relieved),
            });
            items.push(Fact {
                title: "WIP remaining",
                id: "order-fact-wip-remaining",
                value: Html::text(remaining),
            });
        }
        if let Some(at) = order.released_at {
            items.push(Fact {
                title: "Released at",
                id: "order-fact-released",
                value: os::render_instant(&self.display, "order-released-at", at)?,
            });
        }
        if let Some(at) = order.started_at {
            items.push(Fact {
                title: "Started at",
                id: "order-fact-started",
                value: os::render_instant(&self.display, "order-started-at", at)?,
            });
        }
        if let Some(at) = order.ended_at {
            items.push(Fact {
                title: "Ended at",
                id: "order-fact-ended",
                value: os::render_instant(&self.display, "order-ended-at", at)?,
            });
        }

        let step_count = self
            .selected
            .as_ref()
            .map(|sel| sel.routing.operations.len())
            .or_else(|| self.traveller.as_ref().map(|t| t.operations.len()))
            .unwrap_or(0);
        let mut stat_items = Vec::new();
        if !order.is_custom() || step_count > 0 {
            stat_items.push(StatItem::number(
                if order.is_custom() {
                    "Planned steps"
                } else {
                    "Routing steps"
                },
                step_count.to_string(),
            ));
        }
        stat_items.push(StatItem::number(
            "Recorded executions",
            self.execution_total.to_string(),
        ));
        stat_items.push(StatItem::number(
            "Logged time",
            format_hours_minutes(Some(self.time.total_seconds)),
        ));
        let stats = s::render(StatStrip {
            id: "order-lifecycle-stats",
            title: "Progress",
            href: "",
            items: stat_items,
        })?;
        let facts = s::render(Facts {
            id: "order-summary-facts",
            items,
        })?;
        s::render(Card {
            id: "order-summary",
            title: "Order summary",
            body: s::render(Stack {
                parts: vec![stats, facts],
            })?,
            ..Card::default()
        })
    }

    fn executions_card(&self, order: &Order) -> Result<Html> {
        let mut rows = Vec::with_capacity(self.executions.len());
        for run in &self.executions {
            let id = run.id.to_string();
            let summarize_lines = |lines: &[bilibi_factory_inventory::StockLine]| -> String {
                if lines.is_empty() {
                    return "—".into();
                }
                lines
                    .iter()
                    .map(|l| {
                        let qty = s::quantity(&l.quantity.normalize().to_string());
                        let sku = self.item_sku(l.item_id);
                        match self.materials.iter().find(|m| m.item_id == l.item_id) {
                            Some(mat) => format!("{qty} {} {sku}", mat.native_unit.code),
                            None => format!("{qty} {sku}"),
                        }
                    })
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            let resource_text = match run.resource_id {
                Some(rid) => self.resource_label(rid),
                None => "—".into(),
            };
            let mut row = FlexRow::new(&id)
                .cell("operation", Cell::text(&run.operation_code))
                .cell("resource", Cell::text(resource_text))
                .cell(
                    "completed",
                    os::instant_cell(&self.display, run.completed_at)?,
                )
                .cell("source", Cell::text(os::source_label(run.source)))
                .cell("inputs", Cell::text(summarize_lines(&run.inputs)))
                .cell("outputs", Cell::text(summarize_lines(&run.outputs)))
                .cell("evidence", Cell::text(&run.evidence));
            row.dom_id = Some(format!("order-execution-{id}"));
            row.actions = s::render(Button {
                id: &format!("execution-{id}-floor"),
                href: &format!("/factory/floor?order={}&run={id}", order.id),
                body: Html::text("Shop floor"),
                ..Button::default()
            })?;
            rows.push(row);
        }
        let none = rows.is_empty();
        let mut table = FlexTable::new(
            "order-executions-table",
            self.exec_columns.flex_columns(),
            rows,
        )
        .phone_columns(&["operation", "resource", "completed", "outputs", "inputs"]);
        table.zoom = self.exec_columns.zoom;
        table.suggestions = self.exec_columns.flex_suggestions();
        table.framed = false;
        table.event = "exec_grid";
        table.actions = true;
        table.caption = "Recorded operation executions";
        let mut table = table.pagination(Pagination::new(
            "order-executions-pagination",
            PageCounts::new(
                self.exec_list.page,
                self.exec_list.page_size,
                self.execution_total,
            ),
            &super::order_exec_page::PAGE_SIZES,
        ));
        if none {
            let mut empty = EmptyState::missing(
                "No executions recorded",
                match order.status {
                    OrderStatus::Created => os::created_execution_hint(order),
                    OrderStatus::Released => "Start this order to record operation executions.",
                    OrderStatus::Started => {
                        "Record a run to deduct materials consumed or add items produced."
                    }
                    OrderStatus::Ended => "This order was closed with no recorded executions.",
                },
            );
            if self.can_complete && order.status == OrderStatus::Started {
                empty.action = s::render(Button {
                    id: "order-empty-record-exec",
                    variant: ButtonVariant::Primary,
                    button_type: "button",
                    event: "open_execution",
                    body: Html::text("Record execution"),
                    ..Button::default()
                })?;
            }
            table.empty = Some(TableEmpty::State(empty));
        }
        let actions = if self.can_complete && order.status == OrderStatus::Started {
            s::render(Button {
                id: "card-record-execution",
                variant: ButtonVariant::Primary,
                button_type: "button",
                event: "open_execution",
                body: Html::text("Record execution"),
                ..Button::default()
            })?
        } else {
            Html::EMPTY
        };
        s::render(Stack {
            parts: vec![
                s::render(SectionHeading {
                    id: "order-executions-heading",
                    title: "Operation executions",
                    count: Some(self.execution_total as usize),
                    actions,
                    ..SectionHeading::default()
                })?,
                s::render(Card {
                    id: "order-executions",
                    inner_class: "p-0",
                    body: s::render(table)?,
                    ..Card::default()
                })?,
            ],
        })
    }

    fn history_card(&self, order: &Order) -> Result<Html> {
        let status_label = |raw: &str| match OrderStatus::parse(raw) {
            Some(status) => os::past_status_label(status, order.origin).to_owned(),
            None => raw.to_owned(),
        };
        let mut events = Vec::with_capacity(self.history.len());
        for fact in self.history.iter().rev() {
            let when = fact
                .transitioned_at
                .parse::<jiff::Timestamp>()
                .map_err(|_| Error::Internal)?;
            let status = if fact.kind == "record_comment" {
                "Comment added".to_owned()
            } else {
                status_label(&fact.status)
            };
            let mut event = Event::new(format!("order-history-{}", fact.id), when, status);
            event.circle = match (fact.kind.as_str(), fact.status.as_str()) {
                ("record_initial", _) => Circle::Created,
                ("transition", "ended") => Circle::Done,
                _ => Circle::Neutral,
            };
            let actor = super::order_detail::history_principal(&fact.actor_type, &fact.actor_id)
                .map_or_else(
                    || "System".to_owned(),
                    |principal| {
                        self.history_actors
                            .get(&principal)
                            .cloned()
                            .unwrap_or_else(|| principal.durable_label())
                    },
                );
            let operator = fact
                .impersonator
                .as_ref()
                .and_then(|by| {
                    super::order_detail::history_principal(by["kind"].as_str()?, by["id"].as_str()?)
                })
                .map(|principal| {
                    self.history_actors
                        .get(&principal)
                        .cloned()
                        .unwrap_or_else(|| principal.durable_label())
                });
            let workflow = &fact.metadata["_workflow"];
            let mut facts = Vec::new();
            event.person = if workflow["agent_connection"].is_i64() {
                facts.push(("Acting for".into(), actor));
                Person::ai(workflow["agent_handle"].as_str())
            } else {
                Person::named(actor)
            };
            if let Some(operator) = operator {
                facts.push(("Operated by".into(), operator));
            }
            if let Some(duration) = format_tat(fact.tat) {
                event.tags.push(duration.clone());
                facts.push(("Stage duration".into(), duration));
            }
            event.tags.extend(fact.comment_tag.clone());
            event.comment = fact.comment.clone();
            if fact.from_status != fact.status {
                event.changes.push(Change {
                    field: "Status".into(),
                    from: status_label(&fact.from_status),
                    to: status_label(&fact.status),
                });
            }
            event.details = Some(Details {
                id: fact.id.to_string(),
                facts,
            });
            events.push(event);
        }
        let history = History::new(
            "order-history-list",
            "Status history",
            events,
            &self.display.timezone,
            self.display.mode.as_str(),
        )
        .empty(EmptyState::missing("No status transitions yet", ""));
        s::render(Stack {
            parts: vec![
                s::render(SectionHeading {
                    id: "order-history-heading",
                    title: "Status history",
                    count: Some(self.history.len()),
                    ..SectionHeading::default()
                })?,
                s::render(Card {
                    id: "order-history",
                    body: s::render(history)?,
                    ..Card::default()
                })?,
            ],
        })
    }

    fn record_actions(&self, order: &Order) -> Result<Html> {
        let mut actions = Html::EMPTY;
        if self.can_complete && order.status == OrderStatus::Started {
            actions.push(&s::render(Button {
                id: "order-action-record",
                variant: ButtonVariant::Primary,
                button_type: "button",
                event: "open_execution",
                body: Html::text("Record execution"),
                ..Button::default()
            })?);
        }
        if self.can_manage {
            match order.status {
                OrderStatus::Created if !order.awaits_acceptance() => {
                    actions.push(&s::render(Button {
                        id: "order-action-release",
                        variant: ButtonVariant::Primary,
                        button_type: "button",
                        event: "request_release",
                        body: Html::text("Release order"),
                        ..Button::default()
                    })?);
                }
                OrderStatus::Created => {}
                OrderStatus::Released => {
                    actions.push(&s::render(Button {
                        id: "order-action-start",
                        variant: ButtonVariant::Primary,
                        button_type: "button",
                        event: "request_start",
                        body: Html::text("Start order"),
                        ..Button::default()
                    })?);
                }
                OrderStatus::Started => {
                    actions.push(&s::render(Button {
                        id: "order-action-end",
                        variant: ButtonVariant::Danger,
                        button_type: "button",
                        event: "request_end",
                        body: Html::text("End order"),
                        ..Button::default()
                    })?);
                }
                OrderStatus::Ended => {}
            }
        }
        actions.push(&s::render(Button {
            id: "order-action-floor",
            href: &format!("/factory/floor?order={}", order.id),
            body: Html::text("Shop floor"),
            ..Button::default()
        })?);
        actions.push(&s::render(Button {
            id: "order-action-traveller",
            href: &format!("/factory/orders/{}/traveller.pdf", order.id),
            body: Html::text("Print order sheet"),
            ..Button::default()
        })?);
        for panel in &self.panels {
            if panel.slot == HEADER_ACTION_SLOT {
                actions.push(&s::render(LivePanelAnchor { id: &panel.spec.id })?);
            }
        }
        Ok(actions)
    }

    fn dialog(&self) -> Result<Html> {
        if self.time.modal.is_some() {
            return self.time_modal();
        }
        if !self.can_manage && !self.can_complete {
            return Ok(Html::EMPTY);
        }
        let is_custom = self.order.as_ref().is_some_and(Order::is_custom);
        if let Some(transition) = self.pending_transition {
            let dialog = match transition {
                PendingTransition::Release => ConfirmDialog {
                    id: "order-release-confirm",
                    consequence: "Release this production order?",
                    detail: if is_custom {
                        "Release this order so work can start on the shop floor."
                    } else {
                        "Releasing marks this order ready for the shop floor with the saved formula and routing revisions."
                    },
                    confirm: "Release",
                    working: "Releasing…",
                    confirm_event: "confirm_release",
                    cancel_event: "cancel_transition",
                },
                PendingTransition::Start => ConfirmDialog {
                    id: "order-start-confirm",
                    consequence: "Start this production order?",
                    detail: "Start this order to record operation runs and materials.",
                    confirm: "Start",
                    working: "Starting…",
                    confirm_event: "confirm_start",
                    cancel_event: "cancel_transition",
                },
                PendingTransition::End => ConfirmDialog {
                    id: "order-end-confirm",
                    consequence: "End and close this production order?",
                    detail: if is_custom {
                        "Ending closes this order to new runs and moves any remaining work in progress to cost of goods sold."
                    } else {
                        "Ending closes this order to new operation runs."
                    },
                    confirm: "End order",
                    working: "Ending…",
                    confirm_event: "confirm_end",
                    cancel_event: "cancel_transition",
                },
            };
            return s::render(dialog);
        }
        if !self.can_complete {
            return Ok(Html::EMPTY);
        }
        self.execution_draft.render_modal(
            self.selected.as_ref(),
            self.traveller.as_ref(),
            &self.items,
            &self.materials,
            &self.locations,
            &self.resources,
            self.can_override,
            self.can_cost,
            &self.display,
        )
    }

    pub(super) fn view(&self) -> Result<String> {
        let mut flash = NO_FLASH;
        if let Some(success) = &self.success {
            flash.success = success;
        }
        let back = s::render(BackLink {
            href: "/factory/orders",
            id: "back-to-orders",
            title: "Production orders",
            ..BackLink::default()
        })?;
        let Some(order) = &self.order else {
            let body = match &self.error {
                Some(message) => s::render(Alert {
                    kind: StatusKind::Error,
                    id: "order-detail-error",
                    class: "",
                    body: Html::text(message),
                })?,
                None => Html::EMPTY,
            };
            return Ok(s::render(PageShell {
                flash,
                id: "production-order-detail",
                variant: PageVariant::Detail,
                back,
                title: Html::text("Production order"),
                subtitle: "",
                title_actions: Html::EMPTY,
                actions: Html::EMPTY,
                body,
                dialog: Html::EMPTY,
            })?
            .as_str()
            .to_owned());
        };
        let mut parts = Vec::new();
        if let Some(error) = &self.error {
            parts.push(s::render(Alert {
                kind: StatusKind::Error,
                id: "order-detail-error",
                class: "",
                body: Html::text(error),
            })?);
        }
        parts.push(self.summary_card(order)?);
        parts.push(self.executions_card(order)?);
        parts.push(self.time_card(order)?);
        parts.push(self.custom_steps_card()?);
        parts.push(self.routing_card()?);
        parts.push(self.formula_card()?);
        parts.push(self.history_card(order)?);

        let bottom_panels: Vec<&str> = self
            .panels
            .iter()
            .filter(|panel| panel.slot != HEADER_ACTION_SLOT)
            .map(|panel| panel.spec.id.as_str())
            .collect();
        let subtitle = match (order.formula_version, order.routing_version) {
            (Some(fv), Some(rv)) => {
                let item_title = os::order_item_label(&self.product_names, order);
                format!("{item_title} · Formula v{fv} · Routing v{rv}")
            }
            _ => String::new(),
        };
        let title_actions = os::order_status_badge(order)?;
        let actions = self.record_actions(order)?;
        Ok(s::render(PageShell {
            flash,
            id: "production-order-detail",
            variant: PageVariant::Detail,
            back,
            title: Html::text(&order.code),
            subtitle: &subtitle,
            title_actions,
            actions,
            body: s::render(LivePanelStack {
                parts: &parts,
                panel_ids: &bottom_panels,
            })?,
            dialog: self.dialog()?,
        })?
        .as_str()
        .to_owned())
    }
}

fn format_tat(seconds: Option<i64>) -> Option<String> {
    let total = seconds?;
    if total < 60 {
        return Some(format!("{total}s"));
    }
    let days = total / 86_400;
    let hours = (total % 86_400) / 3_600;
    let minutes = (total % 3_600) / 60;
    let secs = total % 60;
    Some(if days > 0 {
        format!("{days}d {hours}h")
    } else if hours > 0 {
        format!("{hours}h {minutes}m")
    } else if secs > 0 {
        format!("{minutes}m {secs}s")
    } else {
        format!("{minutes}m")
    })
}
