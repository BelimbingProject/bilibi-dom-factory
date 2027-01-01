//! Inline worker time card and modals on `/factory/orders/{id}`.
//!
//! Calls the existing `factory.production_execution.labour.*` reviewed safe
//! writes through `PageContracts` so a small workshop can clock in, clock out,
//! and log finished worker hours straight from the order page.
use super::{
    order_detail::OrderDetail,
    order_shared::{
        self as os, errors_for, grid_combobox, grid_field, push_error, ButtonRow, Grid2, Stack,
    },
    shared as s, time,
};
use crate::{contributions as caps, Order};
use bilibi_database::{Db, Error, Result};
use bilibi_datetime::DisplayContext;
use bilibi_tenancy::Scope;
use bilibi_ui::{
    BuiltinColumn, Button, ButtonVariant, Card, Cell, Choice, EmptyState, ErrorSummary, FlexRow,
    FlexTable, Form, Html, InputKind, ListColumns, Modal, SectionHeading, StatItem, StatStrip,
    TableEmpty,
};
use serde_json::{json, Value};
use std::collections::HashMap;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum TimeModal {
    ClockIn,
    Record,
}

pub(super) struct OrderTime {
    pub(super) roles: Vec<Value>,
    pub(super) rows: Vec<Value>,
    pub(super) total_seconds: i64,
    pub(super) users: Vec<bilibi_user::CompanyAccount>,
    pub(super) own_user_id: i64,
    pub(super) can_record: bool,
    pub(super) can_manage: bool,
    pub(super) columns: ListColumns,
    pub(super) modal: Option<TimeModal>,
    pub(super) request_id: String,
    pub(super) worker_user_id: String,
    pub(super) role_id: String,
    pub(super) execution_id: String,
    pub(super) started_at: String,
    pub(super) stopped_at: String,
    pub(super) note: String,
    pub(super) errors: HashMap<String, Vec<String>>,
    pub(super) summary: ErrorSummary,
}

impl OrderTime {
    pub(super) fn new() -> Result<Self> {
        let columns = ListColumns::mount(
            "order-time-table",
            vec![
                BuiltinColumn::new("worker", "Worker"),
                BuiltinColumn::new("role", "Role"),
                BuiltinColumn::new("run", "Operation"),
                BuiltinColumn::new("start", "Start"),
                BuiltinColumn::new("stop", "Stop"),
                BuiltinColumn::new("duration", "Duration"),
            ],
        )
        .map_err(|_| Error::Internal)?;
        Ok(Self {
            roles: Vec::new(),
            rows: Vec::new(),
            total_seconds: 0,
            users: Vec::new(),
            own_user_id: 0,
            can_record: false,
            can_manage: false,
            columns,
            modal: None,
            request_id: String::new(),
            worker_user_id: String::new(),
            role_id: String::new(),
            execution_id: String::new(),
            started_at: String::new(),
            stopped_at: String::new(),
            note: String::new(),
            errors: HashMap::new(),
            summary: ErrorSummary::new("order-time-errors"),
        })
    }

    pub(super) fn clear_errors(&mut self) {
        self.errors.clear();
        self.summary = ErrorSummary::new("order-time-errors");
    }

    fn open_modal(&mut self, which: TimeModal, display: &DisplayContext) {
        self.modal = Some(which);
        self.request_id = format!("time:{}", jiff::Timestamp::now().as_nanosecond());
        self.worker_user_id = if self.can_record {
            self.own_user_id.to_string()
        } else {
            String::new()
        };
        self.role_id = self
            .roles
            .iter()
            .find(|r| r["active"] == true)
            .and_then(|r| r["id"].as_i64())
            .map(|id| id.to_string())
            .unwrap_or_default();
        self.execution_id.clear();
        let now = jiff::Timestamp::now();
        let stop = now.checked_sub(jiff::Span::new().minutes(1)).unwrap_or(now);
        let start = now
            .checked_sub(jiff::Span::new().minutes(61))
            .unwrap_or(stop);
        self.started_at = time::input(display, start).unwrap_or_default();
        self.stopped_at = time::input(display, stop).unwrap_or_default();
        self.note.clear();
        self.clear_errors();
    }

    fn worker_name(&self, id: i64) -> String {
        if id == self.own_user_id {
            "You".into()
        } else {
            self.users
                .iter()
                .find(|u| u.id == id)
                .map(|u| u.name.clone())
                .unwrap_or_else(|| format!("Worker #{id}"))
        }
    }
}

pub(super) fn format_hours_minutes(seconds: Option<i64>) -> String {
    match seconds {
        None => "Open".into(),
        Some(s) => format!("{}h {:02}m", s / 3600, (s / 60) % 60),
    }
}

fn contract_for(
    scope: &Scope,
    worker: i64,
    own: &'static str,
    managed: &'static str,
) -> &'static str {
    if crate::labour::required_capability(scope, worker) == caps::LABOUR_RECORD {
        own
    } else {
        managed
    }
}

impl OrderDetail {
    pub(super) async fn load_time(&mut self, db: &Db, scope: &Scope, company: i64) -> Result<()> {
        self.time.roles.clear();
        self.time.rows.clear();
        self.time.users.clear();
        self.time.total_seconds = 0;
        self.time.own_user_id = scope.user();
        self.time.can_record = s::can(db, scope, caps::LABOUR_RECORD).await?;
        self.time.can_manage = s::can(db, scope, caps::LABOUR_MANAGE).await?;
        if !self.time.can_record && !self.time.can_manage {
            self.time.modal = None;
            self.time.clear_errors();
        }
        let pe = &self.pages.execution;
        if let Ok(rows) = pe.list_labour(db, scope, company, self.order_id).await {
            if let Ok(summary) = crate::ProductionExecution::labour_summary_of(&rows) {
                self.time.total_seconds = summary["total_seconds"].as_i64().unwrap_or(0);
            }
            self.time.rows = rows;
        }
        if let Ok(roles) = pe.list_labour_roles(db, scope, company, None).await {
            self.time.roles = roles;
        }
        if self.time.can_manage {
            let c = db.get().await?;
            if let Ok(users) =
                bilibi_user::UserService::list_company_accounts_on(&**c, scope, company).await
            {
                self.time.users = users;
            }
        }
        let active: Vec<Value> = self
            .time
            .rows
            .iter()
            .filter(|v| v["corrected_by_id"].is_null())
            .cloned()
            .collect();
        self.time.columns.load(&active, |v| v["id"].to_string());
        Ok(())
    }

    pub(super) async fn handle_time_event(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        kind: &str,
        payload: &Value,
    ) -> Result<bool> {
        match kind {
            "order_time_grid" => {
                let _ = self.time.columns.handle(
                    &bilibi_ui::params::string_values_checked(
                        payload,
                        bilibi_ui::params::FIELD_LIMIT,
                    )
                    .map_err(Error::refused)?,
                );
                return Ok(true);
            }
            "close_time_modal" => {
                self.time.modal = None;
                self.time.clear_errors();
                return Ok(true);
            }
            "open_clock_in" | "open_record_time" | "change_time_form" | "clock_in"
            | "clock_out" | "save_labour_entry" => {}
            _ => return Ok(false),
        }
        let can_record = s::can(db, scope, caps::LABOUR_RECORD).await?;
        let can_manage = s::can(db, scope, caps::LABOUR_MANAGE).await?;
        if !can_record && !can_manage {
            self.time.modal = None;
            self.load(db, scope).await?;
            self.error = Some(bilibi_ui::forbidden("record time"));
            return Ok(true);
        }
        if matches!(kind, "open_record_time" | "save_labour_entry") && !can_manage {
            self.time.modal = None;
            self.load(db, scope).await?;
            self.error = Some(bilibi_ui::forbidden("record finished time intervals"));
            return Ok(true);
        }
        match kind {
            "open_clock_in" => {
                self.time.open_modal(TimeModal::ClockIn, &self.display);
                return Ok(true);
            }
            "open_record_time" => {
                self.time.open_modal(TimeModal::Record, &self.display);
                return Ok(true);
            }
            "change_time_form" => {
                let posted = s::form(payload, "time")?;
                self.apply_time_form(&posted);
                return Ok(true);
            }
            _ => {}
        }
        let Some(company) = self.company_id() else {
            self.error = Some("Company not found.".into());
            return Ok(true);
        };
        if kind == "clock_out" {
            let Some(entry_id) = s::id(payload, "id").filter(|id| {
                self.time
                    .rows
                    .iter()
                    .any(|r| s::id(r, "id") == Some(*id) && r["stopped_at"].is_null())
            }) else {
                self.error = Some("Open time entry was not found.".into());
                return Ok(true);
            };
            let worker = self
                .time
                .rows
                .iter()
                .find(|r| s::id(r, "id") == Some(entry_id))
                .and_then(|r| r["worker_user_id"].as_i64())
                .unwrap_or(scope.user());
            let contract = contract_for(
                scope,
                worker,
                "factory.production_execution.labour.clock_out",
                "factory.production_execution.labour.clock_out_for",
            );
            let input = json!({"company_id": company, "entry_id": entry_id});
            match os::submit_contract(
                &self.pages.contracts,
                db,
                scope,
                credential,
                "clock_out",
                contract,
                &input,
            )
            .await?
            {
                Ok(_) => {
                    self.load(db, scope).await?;
                    self.success = Some("Clocked out.".into());
                }
                Err(message) => self.error = Some(message),
            }
            return Ok(true);
        }

        let posted = s::form(payload, "time")?;
        self.apply_time_form(&posted);
        self.time.clear_errors();
        let picked_worker = bilibi_ui::params::positive_id(Some(self.time.worker_user_id.trim()));
        let worker = match picked_worker {
            Some(id) => id,
            None if can_record => scope.user(),
            None => {
                push_error(
                    &mut self.time.summary,
                    &mut self.time.errors,
                    "time-worker-id",
                    "Choose a worker.",
                );
                return Ok(true);
            }
        };
        let role_id = bilibi_ui::params::positive_id(Some(self.time.role_id.trim()));
        let exec_id = bilibi_ui::params::positive_id(Some(self.time.execution_id.trim()));

        if kind == "clock_in" {
            let Some(role) = role_id else {
                push_error(
                    &mut self.time.summary,
                    &mut self.time.errors,
                    "time-role-id",
                    "Choose a labour role.",
                );
                return Ok(true);
            };
            let contract = contract_for(
                scope,
                worker,
                "factory.production_execution.labour.clock_in",
                "factory.production_execution.labour.clock_in_for",
            );
            let mut input = json!({
                "company_id": company,
                "order_id": self.order_id,
                "request_id": self.time.request_id,
                "role_id": role,
                "execution_id": exec_id,
            });
            if contract == "factory.production_execution.labour.clock_in_for" {
                input["worker_user_id"] = json!(worker);
            }
            match os::submit_contract(
                &self.pages.contracts,
                db,
                scope,
                credential,
                "clock_in",
                contract,
                &input,
            )
            .await?
            {
                Ok(_) => {
                    self.time.modal = None;
                    self.load(db, scope).await?;
                    self.success = Some("Clocked in.".into());
                }
                Err(message) => {
                    push_error(
                        &mut self.time.summary,
                        &mut self.time.errors,
                        "time-role-id",
                        message,
                    );
                }
            }
            return Ok(true);
        }

        // save_labour_entry
        let start = time::parse(&self.display, self.time.started_at.trim());
        let stop = time::parse(&self.display, self.time.stopped_at.trim());
        if start.is_none() {
            push_error(
                &mut self.time.summary,
                &mut self.time.errors,
                "time-started-at",
                "Enter a valid start time.",
            );
        }
        if stop.is_none() {
            push_error(
                &mut self.time.summary,
                &mut self.time.errors,
                "time-stopped-at",
                "Enter a valid stop time.",
            );
        }
        if let (Some(s_ts), Some(e_ts)) = (start, stop) {
            if s_ts >= e_ts {
                push_error(
                    &mut self.time.summary,
                    &mut self.time.errors,
                    "time-stopped-at",
                    "Stop time must be after start time.",
                );
            }
        }
        if !self.time.summary.items.is_empty() {
            return Ok(true);
        }
        let contract = contract_for(
            scope,
            worker,
            "factory.production_execution.labour.record",
            "factory.production_execution.labour.record_for",
        );
        let mut input = json!({
            "company_id": company,
            "order_id": self.order_id,
            "request_id": self.time.request_id,
            "role_id": role_id,
            "execution_id": exec_id,
            "started_at": start.unwrap().to_string(),
            "stopped_at": stop.unwrap().to_string(),
            "note": self.time.note.trim(),
        });
        if contract == "factory.production_execution.labour.record_for" {
            input["worker_user_id"] = json!(worker);
        }
        match os::submit_contract(
            &self.pages.contracts,
            db,
            scope,
            credential,
            "save_labour_entry",
            contract,
            &input,
        )
        .await?
        {
            Ok(_) => {
                self.time.modal = None;
                self.load(db, scope).await?;
                self.success = Some("Time recorded.".into());
            }
            Err(message) => {
                push_error(
                    &mut self.time.summary,
                    &mut self.time.errors,
                    "time-started-at",
                    message,
                );
            }
        }
        Ok(true)
    }

    fn apply_time_form(&mut self, posted: &HashMap<String, String>) {
        for (key, target) in [
            ("worker_user_id", &mut self.time.worker_user_id),
            ("role_id", &mut self.time.role_id),
            ("execution_id", &mut self.time.execution_id),
            ("started_at", &mut self.time.started_at),
            ("stopped_at", &mut self.time.stopped_at),
            ("note", &mut self.time.note),
        ] {
            if let Some(v) = posted.get(key) {
                *target = v.clone();
            }
        }
    }

    pub(super) fn time_card(&self, _order: &Order) -> Result<Html> {
        let active: Vec<&Value> = self
            .time
            .rows
            .iter()
            .filter(|v| v["corrected_by_id"].is_null())
            .collect();
        let open_count = active.iter().filter(|v| v["stopped_at"].is_null()).count();
        let mut rows = Vec::with_capacity(active.len());
        for v in &active {
            let id = v["id"].to_string();
            let worker_id = v["worker_user_id"].as_i64().unwrap_or(0);
            let role = self
                .time
                .roles
                .iter()
                .find(|r| r["id"] == v["role_id"])
                .map(|r| s::text(r, "label"))
                .filter(|label| !label.is_empty())
                .unwrap_or("—");
            let run_label = match v["execution_id"].as_i64() {
                None => "—".into(),
                Some(eid) => self
                    .execution_refs
                    .iter()
                    .find(|(id, _)| *id == eid)
                    .map(|(_, code)| code.clone())
                    .unwrap_or_else(|| format!("Run #{eid}")),
            };
            let start_cell = match s::text(v, "started_at").parse::<jiff::Timestamp>() {
                Ok(ts) => os::instant_cell(&self.display, ts.into())?,
                Err(_) => Cell::text("—"),
            };
            let stop_cell = if v["stopped_at"].is_null() {
                Cell::text("Open")
            } else {
                match s::text(v, "stopped_at").parse::<jiff::Timestamp>() {
                    Ok(ts) => os::instant_cell(&self.display, ts.into())?,
                    Err(_) => Cell::text("—"),
                }
            };
            let mut row = FlexRow::new(&id)
                .cell("worker", Cell::text(self.time.worker_name(worker_id)))
                .cell("role", Cell::text(role))
                .cell("run", Cell::text(run_label))
                .cell("start", start_cell)
                .cell("stop", stop_cell)
                .cell(
                    "duration",
                    Cell::text(format_hours_minutes(v["seconds"].as_i64())),
                );
            row.dom_id = Some(format!("order-time-entry-{id}"));
            let is_own = worker_id == self.time.own_user_id;
            if v["stopped_at"].is_null()
                && ((is_own && self.time.can_record) || (!is_own && self.time.can_manage))
            {
                row.actions = s::render(Button {
                    id: &format!("order-clock-out-{id}"),
                    variant: ButtonVariant::Primary,
                    button_type: "button",
                    event: "clock_out",
                    name: "id",
                    value: &id,
                    body: Html::text("Clock out"),
                    ..Button::default()
                })?;
            }
            rows.push(row);
        }

        let none = rows.is_empty();
        let mut table = FlexTable::new("order-time-table", self.time.columns.flex_columns(), rows)
            .phone_columns(&["worker", "role", "duration", "start", "stop"]);
        table.zoom = self.time.columns.zoom;
        table.suggestions = self.time.columns.flex_suggestions();
        table.framed = false;
        table.event = "order_time_grid";
        table.actions = open_count > 0 && (self.time.can_record || self.time.can_manage);
        table.caption = "Recorded worker time";
        if none {
            let mut empty = EmptyState::missing(
                "No time recorded",
                "Clock in when starting work, or record hours worked.",
            );
            if self.time.can_manage {
                empty.action = s::render(Button {
                    id: "order-empty-record-time",
                    button_type: "button",
                    event: "open_record_time",
                    body: Html::text("Record time"),
                    ..Button::default()
                })?;
            } else if self.time.can_record {
                empty.action = s::render(Button {
                    id: "order-empty-clock-in",
                    button_type: "button",
                    event: "open_clock_in",
                    body: Html::text("Clock in"),
                    ..Button::default()
                })?;
            }
            table.empty = Some(TableEmpty::State(empty));
        }

        let mut actions = Html::EMPTY;
        for (show, id, event, label) in [
            (
                self.time.can_record || self.time.can_manage,
                "order-open-clock-in",
                "open_clock_in",
                "Clock in",
            ),
            (
                self.time.can_manage,
                "order-open-record-time",
                "open_record_time",
                "Record time",
            ),
        ] {
            if show {
                actions.push(&s::render(Button {
                    id,
                    button_type: "button",
                    event,
                    body: Html::text(label),
                    ..Button::default()
                })?);
            }
        }

        let stats = s::render(StatStrip {
            id: "order-time-stats",
            title: "",
            href: "",
            items: vec![
                StatItem::number(
                    "Logged time",
                    format_hours_minutes(Some(self.time.total_seconds)),
                ),
                StatItem::number("Open clocks", open_count.to_string()),
            ],
        })?;
        s::render(Stack {
            parts: vec![
                s::render(SectionHeading {
                    id: "order-time-heading",
                    title: "Time",
                    count: Some(active.len()),
                    actions,
                    ..SectionHeading::default()
                })?,
                s::render(Card {
                    id: "order-time-card",
                    inner_class: "p-0",
                    body: s::render(Stack {
                        parts: vec![stats, s::render(table)?],
                    })?,
                    ..Card::default()
                })?,
            ],
        })
    }

    pub(super) fn time_modal(&self) -> Result<Html> {
        let Some(which) = self.time.modal else {
            return Ok(Html::EMPTY);
        };
        let mut parts = Vec::new();
        if !self.time.summary.items.is_empty() {
            parts.push(s::render(self.time.summary.clone())?);
        }
        let role_choices: Vec<Choice> = self
            .time
            .roles
            .iter()
            .filter(|r| r["active"] == true)
            .map(|r| {
                Choice::new(s::text(r, "label"), r["id"].to_string()).detail(s::text(r, "code"))
            })
            .collect();
        if which == TimeModal::ClockIn && role_choices.is_empty() {
            let mut empty = EmptyState::missing(
                "No active labour roles",
                "Add an active labour role to clock in.",
            );
            empty.action = s::render(Button {
                id: "manage-labour-roles-link",
                href: "/factory/labour-roles",
                body: Html::text("Manage labour roles"),
                ..Button::default()
            })?;
            parts.push(s::render(empty)?);
        } else {
            if self.time.can_manage {
                let mut worker_choices = Vec::new();
                if self.time.can_record {
                    worker_choices.push(Choice::new("You", self.time.own_user_id.to_string()));
                }
                for u in &self.time.users {
                    if u.id != self.time.own_user_id {
                        worker_choices.push(Choice::new(&u.name, u.id.to_string()));
                    }
                }
                let mut worker = grid_combobox(
                    "time-worker-id".into(),
                    "time[worker_user_id]".into(),
                    "Worker",
                    &self.time.worker_user_id,
                    "Choose worker…",
                    worker_choices,
                );
                worker.errors = errors_for(&self.time.errors, "time-worker-id");
                parts.push(s::render(worker)?);
            }
            if !role_choices.is_empty() {
                let mut role = grid_combobox(
                    "time-role-id".into(),
                    "time[role_id]".into(),
                    if which == TimeModal::ClockIn {
                        "Role"
                    } else {
                        "Role (optional)"
                    },
                    &self.time.role_id,
                    "Choose role…",
                    role_choices,
                );
                role.errors = errors_for(&self.time.errors, "time-role-id");
                parts.push(s::render(role)?);
            }
            if !self.execution_refs.is_empty() {
                let mut run_choices = vec![Choice::new("Whole order", "")];
                for (id, code) in &self.execution_refs {
                    run_choices.push(Choice::new(code, id.to_string()));
                }
                let run_field = grid_field(
                    "time-execution-id".into(),
                    "time[execution_id]".into(),
                    "Operation run (optional)",
                    &self.time.execution_id,
                )
                .kind(InputKind::Select)
                .options(run_choices);
                parts.push(s::render(run_field)?);
            }
            if which == TimeModal::Record {
                let zone = time::zone_name(&self.display);
                let mut started = grid_field(
                    "time-started-at".into(),
                    "time[started_at]".into(),
                    &format!("Start ({zone})"),
                    &self.time.started_at,
                )
                .kind(InputKind::DatetimeLocal)
                .required();
                started.errors = errors_for(&self.time.errors, "time-started-at");
                let mut stopped = grid_field(
                    "time-stopped-at".into(),
                    "time[stopped_at]".into(),
                    &format!("Stop ({zone})"),
                    &self.time.stopped_at,
                )
                .kind(InputKind::DatetimeLocal)
                .required();
                stopped.errors = errors_for(&self.time.errors, "time-stopped-at");
                parts.push(s::render(Grid2 {
                    parts: vec![s::render(started)?, s::render(stopped)?],
                })?);
                let note = grid_field(
                    "time-note".into(),
                    "time[note]".into(),
                    "Note (optional)",
                    &self.time.note,
                );
                parts.push(s::render(note)?);
            }
        }

        let is_clock = which == TimeModal::ClockIn;
        let submit_event = if is_clock {
            "clock_in"
        } else {
            "save_labour_entry"
        };
        let mut actions = Html::EMPTY;
        if !is_clock || self.time.roles.iter().any(|r| r["active"] == true) {
            actions.push(&s::render(Button {
                id: "time-submit-button",
                variant: ButtonVariant::Primary,
                button_type: "submit",
                body: Html::text(if is_clock { "Clock in" } else { "Save time" }),
                ..Button::default()
            })?);
        }
        actions.push(&s::render(Button {
            id: "time-cancel-button",
            button_type: "button",
            event: "close_time_modal",
            body: Html::text("Cancel"),
            ..Button::default()
        })?);

        let form = Form {
            id: "order-time-form",
            event: "change_time_form",
            change: true,
            body: s::render(Stack { parts })?,
            actions: s::render(ButtonRow { body: actions })?,
            ..Form::default()
        }
        .submit_event(submit_event)
        .map_err(|_| Error::Internal)?;

        s::render(Modal {
            id: "order-time-modal",
            title: if is_clock { "Clock in" } else { "Record time" },
            cancel_event: "close_time_modal",
            close_icon: true,
            body: form,
            ..Modal::default()
        })
    }
}
