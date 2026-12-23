//! Rendering for `/factory/orders/{id}`: summary facts, lifecycle record
//! actions, confirmation dialogs, recorded executions, frozen routing, and
//! frozen formula with BOM physical & technical properties.
use super::{
    order_detail::{OrderDetail, PendingTransition, HEADER_ACTION_SLOT},
    order_shared::{self as os, PageShell, Stack},
    shared as s,
};
use crate::{Order, OrderKind, OrderStatus};
use bilibi_database::{Error, Result};
use bilibi_ui::{
    history::{Change, Circle, Details, Event, History, Person},
    Alert, BackLink, Button, ButtonVariant, Card, Cell, ConfirmDialog, EmptyState, Fact, Facts,
    FlexRow, FlexTable, Html, LivePanelAnchor, LivePanelStack, PageVariant, SectionHeading,
    StatItem, StatStrip, StatusKind, TableEmpty, NO_FLASH,
};
use serde_json::Value;

impl OrderDetail {
    fn item_sku(&self, id: i64) -> String {
        self.items
            .iter()
            .find(|i| i.id == id)
            .map(|i| i.sku.clone())
            .unwrap_or_else(|| format!("#{id}"))
    }

    fn item_label(&self, id: i64) -> String {
        self.items
            .iter()
            .find(|i| i.id == id)
            .map(|i| format!("{} — {}", i.sku, i.title))
            .unwrap_or_else(|| format!("Item #{id}"))
    }

    fn unit_code(&self, id: i64) -> String {
        self.units
            .iter()
            .find(|u| u.id == id)
            .map(|u| u.code.clone())
            .unwrap_or_else(|| format!("unit #{id}"))
    }

    fn resource_label(&self, id: i64) -> String {
        self.resources
            .iter()
            .find(|r| r.id == id)
            .map(|r| format!("{} ({})", r.name, r.code))
            .unwrap_or_else(|| format!("Resource #{id}"))
    }

    fn summary_card(&self, order: &Order) -> Result<Html> {
        let mut items = vec![
            Fact {
                title: "Order code",
                id: "order-fact-code",
                value: Html::text(&order.code),
            },
            Fact {
                title: "Status",
                id: "order-fact-status",
                value: os::order_status_badge(order)?,
            },
            Fact {
                title: "Kind",
                id: "order-fact-kind",
                value: Html::text(match order.kind {
                    OrderKind::Order => "Order",
                    OrderKind::Batch => "Batch",
                }),
            },
            Fact {
                title: "Product",
                id: "order-fact-product",
                value: Html::text(&os::product_label(&self.product_names, order.product_id)),
            },
            Fact {
                title: "Formula revision",
                id: "order-fact-formula",
                value: Html::text(&format!("v{}", order.formula_version)),
            },
            Fact {
                title: "Routing revision",
                id: "order-fact-routing",
                value: Html::text(&format!("v{}", order.routing_version)),
            },
        ];
        if let Some(demand) = &order.demand_ref {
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
                    value: Html::text(&format!(
                        "{} {unit} planned, {} produced",
                        s::quantity(qty),
                        self.produced
                    )),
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
        let stats = s::render(StatStrip {
            id: "order-lifecycle-stats",
            title: "Progress",
            href: "",
            items: vec![
                StatItem::number("Stage", order.status.label()),
                StatItem::number("Routing steps", step_count.to_string()),
                StatItem::number("Recorded executions", self.executions.len().to_string()),
            ],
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
                    .map(|l| format!("{} {}", l.quantity.normalize(), self.item_sku(l.item_id)))
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            let mut row = FlexRow::new(&id)
                .cell("operation", Cell::text(&run.operation_code))
                .cell("resource", Cell::text(self.resource_label(run.resource_id)))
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
        if none {
            let mut empty = EmptyState::missing(
                "No executions recorded",
                match order.status {
                    OrderStatus::Created => os::created_execution_hint(order.origin),
                    OrderStatus::Released => "Start this order to record operation executions.",
                    OrderStatus::Started => {
                        "Record a run to update stock with the actual inputs and outputs."
                    }
                    OrderStatus::Ended => "This order was closed with no recorded executions.",
                },
            );
            if self.can_manage && order.status == OrderStatus::Started {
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
        let actions = if self.can_manage && order.status == OrderStatus::Started {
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
                    count: Some(self.executions.len()),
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

    fn history_card(&self) -> Result<Html> {
        let status_label = |raw: &str| match OrderStatus::parse(raw) {
            Some(status) => status.label().to_owned(),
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

    fn routing_card(&self) -> Result<Html> {
        let Some(selected) = &self.selected else {
            return Ok(Html::EMPTY);
        };
        let mut rows = Vec::new();
        for op in &selected.routing.operations {
            let ins: Vec<_> = op.inputs.iter().map(|id| self.item_sku(*id)).collect();
            let outs: Vec<_> = op.outputs.iter().map(|id| self.item_sku(*id)).collect();
            let res: Vec<_> = op
                .allowed_resource_ids
                .iter()
                .map(|id| self.resource_label(*id))
                .collect();
            let run_count = self
                .executions
                .iter()
                .filter(|e| e.operation_code == op.code)
                .count();
            let instructions = self
                .traveller
                .as_ref()
                .and_then(|t| t.operations.iter().find(|s| s.code == op.code))
                .and_then(|s| s.instructions.as_deref())
                .unwrap_or("—");
            let mut row = FlexRow::new(&op.code)
                .cell("sequence", Cell::text(op.sequence.to_string()))
                .cell("code", Cell::text(&op.code))
                .cell(
                    "inputs",
                    Cell::text(if ins.is_empty() {
                        "—".into()
                    } else {
                        ins.join(", ")
                    }),
                )
                .cell("outputs", Cell::text(outs.join(", ")))
                .cell("resources", Cell::text(res.join(", ")))
                .cell("runs", Cell::text(run_count.to_string()))
                .cell("instructions", Cell::text(instructions));
            row.dom_id = Some(format!("order-routing-op-{}", op.code));
            rows.push(row);
        }
        let mut table = FlexTable::new(
            "order-routing-table",
            self.routing_columns.flex_columns(),
            rows,
        )
        .phone_columns(&["code", "sequence", "resources", "runs"]);
        table.zoom = self.routing_columns.zoom;
        table.suggestions = self.routing_columns.flex_suggestions();
        table.framed = false;
        table.event = "routing_grid";
        table.caption = "Saved routing steps";
        s::render(Card {
            id: "order-routing",
            title: &format!("Saved routing (v{})", selected.routing.version),
            inner_class: "p-0",
            body: s::render(table)?,
            ..Card::default()
        })
    }

    fn formula_card(&self) -> Result<Html> {
        let Some(selected) = &self.selected else {
            return Ok(Html::EMPTY);
        };
        let mut rows = Vec::new();
        for (idx, line) in selected.formula.lines.iter().enumerate() {
            let mut details = Vec::new();
            if let Some(role) = &line.output_role {
                details.push(format!("Role: {role}"));
            }
            if let Some(hours) = line
                .material_hold_rule
                .as_ref()
                .and_then(|r| r.get("hours"))
                .and_then(Value::as_i64)
            {
                details.push(format!("Hold: {hours}h"));
            }
            let mut row = FlexRow::new(format!("{idx}"))
                .cell(
                    "role",
                    Cell::text(if line.role == "input" {
                        "Input"
                    } else {
                        "Output"
                    }),
                )
                .cell("item", Cell::text(self.item_label(line.item_id)))
                .cell("quantity", Cell::text(&line.quantity))
                .cell("unit", Cell::text(self.unit_code(line.unit_id)))
                .cell(
                    "details",
                    Cell::text(if details.is_empty() {
                        "—".into()
                    } else {
                        details.join(" · ")
                    }),
                );
            row.dom_id = Some(format!("order-formula-line-{idx}"));
            rows.push(row);
        }
        let mut table = FlexTable::new(
            "order-formula-table",
            self.formula_columns.flex_columns(),
            rows,
        )
        .phone_columns(&["item", "role", "quantity", "unit"]);
        table.zoom = self.formula_columns.zoom;
        table.suggestions = self.formula_columns.flex_suggestions();
        table.framed = false;
        table.event = "formula_grid";
        table.caption = "Saved formula lines";

        let mut parts = vec![s::render(Card {
            id: "order-formula",
            title: &format!("Saved formula (v{})", selected.formula.version),
            inner_class: "p-0",
            body: s::render(table)?,
            ..Card::default()
        })?];

        if let Some(props) = selected
            .formula
            .process_config
            .get("properties")
            .and_then(Value::as_object)
        {
            if !props.is_empty() {
                let mut formatted: Vec<(String, String, String)> = Vec::new();
                for (key, val) in props {
                    let (label, text) = format_property_spec(key, val);
                    formatted.push((format!("order-prop-{key}"), label, text));
                }
                let facts: Vec<Fact<'_>> = formatted
                    .iter()
                    .map(|(id, label, text)| Fact {
                        title: label,
                        id,
                        value: Html::text(text),
                    })
                    .collect();
                parts.push(s::render(Card {
                    id: "order-bom-properties",
                    title: "BOM physical & technical properties",
                    body: s::render(Facts {
                        id: "order-bom-properties-facts",
                        items: facts,
                    })?,
                    ..Card::default()
                })?);
            }
        }
        s::render(Stack { parts })
    }

    fn record_actions(&self, order: &Order) -> Result<Html> {
        let mut actions = Html::EMPTY;
        if self.can_manage {
            match order.status {
                OrderStatus::Created if order.origin != crate::Source::Import => {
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
                        id: "order-action-record",
                        variant: ButtonVariant::Primary,
                        button_type: "button",
                        event: "open_execution",
                        body: Html::text("Record execution"),
                        ..Button::default()
                    })?);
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
        if !self.can_manage {
            return Ok(Html::EMPTY);
        }
        if let Some(transition) = self.pending_transition {
            let dialog = match transition {
                PendingTransition::Release => ConfirmDialog {
                    id: "order-release-confirm",
                    consequence: "Release this production order?",
                    detail: "Releasing marks this order ready for the shop floor with the saved formula and routing revisions.",
                    confirm: "Release",
                    working: "Releasing…",
                    confirm_event: "confirm_release",
                    cancel_event: "cancel_transition",
                },
                PendingTransition::Start => ConfirmDialog {
                    id: "order-start-confirm",
                    consequence: "Start this production order?",
                    detail: "Starting moves this order into active execution so operation runs can be recorded.",
                    confirm: "Start",
                    working: "Starting…",
                    confirm_event: "confirm_start",
                    cancel_event: "cancel_transition",
                },
                PendingTransition::End => ConfirmDialog {
                    id: "order-end-confirm",
                    consequence: "End and close this production order?",
                    detail: "Closing prevents any further live operation completions on this order. All recorded executions and stock postings remain saved.",
                    confirm: "End order",
                    working: "Ending…",
                    confirm_event: "confirm_end",
                    cancel_event: "cancel_transition",
                },
            };
            return s::render(dialog);
        }
        self.execution_draft.render_modal(
            self.selected.as_ref(),
            &self.items,
            &self.materials,
            &self.locations,
            &self.resources,
            self.can_override,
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
        parts.push(self.history_card()?);
        parts.push(self.executions_card(order)?);
        parts.push(self.routing_card()?);
        parts.push(self.formula_card()?);

        let bottom_panels: Vec<&str> = self
            .panels
            .iter()
            .filter(|panel| panel.slot != HEADER_ACTION_SLOT)
            .map(|panel| panel.spec.id.as_str())
            .collect();
        let subtitle = format!(
            "{} · Formula v{} · Routing v{}",
            os::product_label(&self.product_names, order.product_id),
            order.formula_version,
            order.routing_version
        );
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

fn format_property_spec(key: &str, val: &Value) -> (String, String) {
    match val {
        Value::Object(spec) => {
            let label = spec
                .get("label")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(key)
                .to_owned();
            let v = spec
                .get("value")
                .filter(|x| !x.is_null())
                .map(|x| {
                    x.as_str()
                        .map(str::to_owned)
                        .unwrap_or_else(|| x.to_string())
                })
                .unwrap_or_default();
            let unit = spec
                .get("unit")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty());
            let bound = |k: &str| match spec.get(k) {
                Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
                Some(Value::Number(n)) => Some(n.to_string()),
                _ => None,
            };
            let min = bound("min");
            let max = bound("max");
            let mut out = v;
            if let Some(u) = unit {
                if !out.is_empty() {
                    out.push(' ');
                }
                out.push_str(u);
            }
            if min.is_some() || max.is_some() {
                if !out.is_empty() {
                    out.push(' ');
                }
                out.push_str(&format!(
                    "({}..{})",
                    min.as_deref().unwrap_or("—"),
                    max.as_deref().unwrap_or("—")
                ));
            }
            (label, out)
        }
        Value::String(s) => (key.to_owned(), s.clone()),
        other => (key.to_owned(), other.to_string()),
    }
}
