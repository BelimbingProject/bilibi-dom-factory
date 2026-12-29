//! `/factory/faults/{id}`: one fault, who is fixing it, and marking it fixed.
use super::{
    fault_shared as f,
    faults_view::{alert, button, card},
    order_shared::{self as os, grid_field, ButtonRow, PageShell, Stack},
    shared as s, Pages,
};
use crate::{contributions as caps, Fault, Signal};
use bilibi_database::{Db, Error, Result};
use bilibi_datetime::DisplayContext;
use bilibi_module_registry::contributions::Viewer;
use bilibi_tenancy::Scope;
use bilibi_ui::{
    page::PanelSpec, BackLink, BuiltinColumn, ButtonVariant, Card, Cell, Fact, Facts, FlexRow,
    FlexTable, Form, Html, InputKind, ListColumns, LivePanelStack, Modal, PageVariant,
    SectionHeading, StatusKind, NO_FLASH,
};
use bilibi_user::StaffChoice;
use serde_json::{json, Value};
use std::collections::HashMap;

const FIX: &str = "factory.production_execution.fault.fix";
const REOPEN: &str = "factory.production_execution.fault.reopen";
const ASSIGN: &str = "factory.production_execution.fault.assign";

pub(super) struct FaultRecord {
    pages: Pages,
    id: i64,
    fault: Option<Fault>,
    can_record: bool,
    people: HashMap<i64, String>,
    resources: HashMap<i64, String>,
    signals: Vec<Signal>,
    signal_columns: ListColumns,
    display: DisplayContext,
    panels: Vec<PanelSpec>,
    fixing: bool,
    note: String,
    editing_technician: bool,
    query: String,
    hits: Vec<StaffChoice>,
    error: Option<String>,
    flash: Option<(StatusKind, String)>,
}

impl FaultRecord {
    pub(super) fn new(pages: &Pages, id: i64) -> Result<Self> {
        // no table: signals come typed from the Production Execution facade, not as stored rows
        let signal_columns = ListColumns::mount(
            "fault-record-signals",
            vec![
                BuiltinColumn::new("received", "Received"),
                BuiltinColumn::new("sensor", "Sensor"),
                BuiltinColumn::new("result", "Result"),
                BuiltinColumn::new("sent", "What it sent"),
            ],
        )
        .map_err(|_| Error::Internal)?;
        Ok(Self {
            pages: pages.clone(),
            id,
            fault: None,
            can_record: false,
            people: HashMap::new(),
            resources: HashMap::new(),
            signals: Vec::new(),
            signal_columns,
            display: DisplayContext::anonymous(),
            panels: Vec::new(),
            fixing: false,
            note: String::new(),
            editing_technician: false,
            query: String::new(),
            hits: Vec::new(),
            error: None,
            flash: None,
        })
    }

    pub(super) fn panel_specs(&self) -> Vec<PanelSpec> {
        self.panels.clone()
    }

    pub(super) fn title_name(&self) -> Option<String> {
        self.fault
            .as_ref()
            .map(|fault| f::resource_title(fault, &self.resources))
    }

    pub(super) fn subscribe_faults(&self) -> bilibi_ui::page::Subscription {
        self.pages.execution.subscribe_faults()
    }

    pub(super) fn take_flash(&mut self) -> Option<(StatusKind, String)> {
        self.flash.take()
    }

    pub(super) async fn load(&mut self, db: &Db, scope: &Scope) -> Result<()> {
        self.fault = None;
        self.signals.clear();
        self.panels.clear();
        let companies = s::companies(db, scope, caps::FLOOR_VIEW).await?;
        let company = os::refusal(self.pages.execution.fault_company(db, scope, self.id).await)?
            .ok()
            .flatten()
            .filter(|company| companies.contains(company))
            .ok_or(Error::NotFound)?;
        let fault = os::refusal(
            self.pages
                .execution
                .get_fault(db, scope, company, self.id)
                .await,
        )?
        .map_err(|_| Error::NotFound)?;
        self.can_record = s::can(db, scope, caps::FAULT_RECORD).await?;
        self.display = f::display(&self.pages.display, &self.pages.locales, db, scope).await?;
        self.signals = os::refusal(
            self.pages
                .execution
                .signals_of_fault(db, scope, company, fault.id)
                .await,
        )?
        .unwrap_or_default();
        self.signal_columns
            .load(&self.signals, |signal| signal.id.to_string());
        let ids = [
            fault.technician_user_id,
            fault.reported_by_user_id,
            fault.fixed_by_user_id,
        ]
        .into_iter()
        .flatten()
        .collect();
        self.people = f::people(&self.pages.directory, db, scope, ids).await?;
        self.resources = f::resources(
            &self.pages.product_definition,
            db,
            scope,
            std::slice::from_ref(&fault),
        )
        .await?;
        if !self.can_record {
            self.fixing = false;
            self.editing_technician = false;
        }
        self.hits = if self.editing_technician {
            os::refusal(
                self.pages
                    .execution
                    .technician_choices(db, scope, company, caps::FAULT_RECORD, &self.query)
                    .await,
            )?
            .unwrap_or_default()
        } else {
            Vec::new()
        };
        self.load_panels(db, scope, &fault).await?;
        self.fault = Some(fault);
        Ok(())
    }

    async fn load_panels(&mut self, db: &Db, scope: &Scope, fault: &Fault) -> Result<()> {
        let (held, is_operator, is_owner) = {
            let c = db.get().await?;
            let held = bilibi_authz::effective_capabilities(&**c, scope).await?;
            let is_operator = match bilibi_tenancy::prove_operator(&**c, scope).await {
                Ok(_) => true,
                Err(Error::Forbidden) => false,
                Err(error) => return Err(error),
            };
            let is_owner = match bilibi_tenancy::prove_owner(&**c, scope).await {
                Ok(_) => true,
                Err(Error::Forbidden) => false,
                Err(error) => return Err(error),
            };
            (held, is_operator, is_owner)
        };
        let viewer = Viewer {
            capabilities: &held,
            operator: is_operator,
            owner: is_owner,
        };
        let kind = crate::records::FAULT_RECORD_KIND;
        self.panels = self
            .pages
            .fault_panels
            .iter()
            .filter(|panel| panel.access.admits(&viewer))
            .map(|panel| PanelSpec {
                id: panel.id.clone(),
                embed: panel.embed.into(),
                path: [
                    ("id".into(), fault.id.to_string()),
                    ("company_id".into(), fault.company_id.to_string()),
                    ("panel".into(), panel.id.clone()),
                    ("kind".into(), kind.into()),
                    ("kinds".into(), kind.into()),
                ]
                .into(),
                query: HashMap::new(),
            })
            .collect();
        Ok(())
    }

    pub(super) async fn event(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        payload: &Value,
    ) -> Result<()> {
        self.error = None;
        match s::text(payload, "type") {
            "clear-flash" => return Ok(()),
            "record_signal_grid" => {
                let values = bilibi_ui::params::string_values_checked(
                    payload,
                    bilibi_ui::params::FIELD_LIMIT,
                )
                .map_err(Error::refused)?;
                let _ = self.signal_columns.handle(&values);
                return Ok(());
            }
            "open_fix" => {
                self.fixing = true;
                self.note.clear();
            }
            "close_fix" => self.fixing = false,
            "change_fix" => {
                let values = s::form(payload, "fix")?;
                self.note = s::get(&values, "note").to_owned();
                return Ok(());
            }
            "open_technician" => {
                self.editing_technician = true;
                self.query.clear();
            }
            "cancel_technician" => self.editing_technician = false,
            "search_technician" => {
                let values = s::form(payload, "staff")?;
                self.query = s::get(&values, "search").to_owned();
            }
            "fix_fault" => {
                let values = s::form(payload, "fix")?;
                self.note = s::get(&values, "note").to_owned();
                let extra = json!({ "note": self.note });
                if self
                    .write(db, scope, credential, "fix_fault", FIX, extra)
                    .await?
                {
                    self.fixing = false;
                    self.flash = Some((StatusKind::Success, "Marked fixed.".into()));
                }
            }
            "reopen_fault" => {
                if self
                    .write(db, scope, credential, "reopen_fault", REOPEN, json!({}))
                    .await?
                {
                    self.flash = Some((StatusKind::Success, "Reopened.".into()));
                }
            }
            "assign_technician" | "unassign_technician" => {
                let technician = if s::text(payload, "type") == "assign_technician" {
                    match s::id(payload, "record") {
                        Some(user) => Some(user),
                        None => return Ok(()),
                    }
                } else {
                    None
                };
                let extra = json!({ "technician_user_id": technician });
                if self
                    .write(db, scope, credential, "assign_technician", ASSIGN, extra)
                    .await?
                {
                    self.flash = Some((
                        StatusKind::Success,
                        match technician {
                            Some(user) if user != scope.user() => {
                                "Saved. They have been alerted.".into()
                            }
                            _ => "Technician saved.".into(),
                        },
                    ));
                }
                self.editing_technician = false;
            }
            _ => return Err(Error::Invalid),
        }
        self.load(db, scope).await
    }

    /// Runs one of the fault's operations on the version the person saw.
    async fn write(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        event: &str,
        contract: &'static str,
        mut input: Value,
    ) -> Result<bool> {
        let Some(fault) = &self.fault else {
            return Ok(false);
        };
        input["company_id"] = fault.company_id.into();
        input["fault_id"] = fault.id.into();
        input["version"] = fault.version.into();
        match os::submit_contract(
            &self.pages.contracts,
            db,
            scope,
            credential,
            event,
            contract,
            &input,
        )
        .await?
        {
            Ok(_) => Ok(true),
            Err(message) => {
                self.error = Some(message);
                Ok(false)
            }
        }
    }

    fn technician(&self, fault: &Fault) -> Result<Html> {
        let selected = fault.technician_user_id.map(|user| StaffChoice {
            id: user,
            name: self.people.get(&user).cloned().unwrap_or_default(),
        });
        let editing = self.editing_technician;
        let picker = bilibi_user::StaffInlinePicker {
            id: "fault-technician",
            label: "Technician",
            selected: selected.as_ref(),
            editable: self.can_record && fault.is_open(),
            editing,
            query: &self.query,
            hits: &self.hits,
            open_event: "open_technician",
            search_event: "search_technician",
            pick_event: "assign_technician",
            clear_event: "unassign_technician",
            cancel_event: "cancel_technician",
            status: Default::default(),
        }
        .inline();
        s::render(picker)
    }

    fn facts(&self, fault: &Fault) -> Result<Html> {
        let when = |id: &str, at| os::render_instant(&self.display, id, at);
        let mut items = vec![
            Fact {
                title: "What is wrong",
                id: "fault-problem",
                value: Html::text(f::problem(fault)),
            },
            Fact {
                title: "Technician",
                id: "fault-technician-value",
                value: self.technician(fault)?,
            },
            Fact {
                title: "Reported by",
                id: "fault-reporter",
                value: Html::text(&f::reporter(fault, &self.people)),
            },
            Fact {
                title: "Since",
                id: "fault-opened",
                value: when("fault-opened-at", fault.opened_at)?,
            },
        ];
        if let Some(at) = fault.fixed_at {
            items.push(Fact {
                title: "Fixed",
                id: "fault-fixed",
                value: when("fault-fixed-at", at)?,
            });
            let by = match fault.fixed_by_user_id {
                Some(user) => self.people.get(&user).cloned().unwrap_or_default(),
                None => fault
                    .sensor_name
                    .as_ref()
                    .map(|name| format!("Sensor: {name}"))
                    .unwrap_or_else(|| "A sensor".into()),
            };
            items.push(Fact {
                title: "Fixed by",
                id: "fault-fixed-by",
                value: Html::text(&by),
            });
            if let Some(note) = fault.fix_note.as_deref().filter(|note| !note.is_empty()) {
                items.push(Fact {
                    title: "What was done",
                    id: "fault-note",
                    value: Html::text(note),
                });
            }
        }
        s::render(Card {
            id: "fault-summary",
            body: s::render(Facts {
                id: "fault-facts",
                items,
            })?,
            ..Card::default()
        })
    }

    fn signal_table(&self) -> Result<Html> {
        let mut rows = Vec::with_capacity(self.signals.len());
        for signal in &self.signals {
            let id = signal.id.to_string();
            let mut row = FlexRow::new(&id)
                .cell(
                    "received",
                    os::instant_cell(&self.display, signal.received_at)?,
                )
                .cell("sensor", Cell::text(signal.sensor_name.clone()))
                .cell("result", Cell::text(signal.outcome.label().to_owned()))
                .cell("sent", Cell::text(signal.body.clone()));
            row.dom_id = Some(format!("fault-record-signal-{id}"));
            rows.push(row);
        }
        let mut table = FlexTable::new(
            "fault-record-signals",
            self.signal_columns.flex_columns(),
            rows,
        )
        .phone_columns(&["received", "result", "sensor"]);
        table.zoom = self.signal_columns.zoom;
        table.framed = false;
        table.event = "record_signal_grid";
        table.caption = "Sensor signals";
        card("fault-signals", table)
    }

    fn fix_dialog(&self) -> Result<Html> {
        if !self.fixing {
            return Ok(Html::EMPTY);
        }
        let mut parts = Vec::new();
        if let Some(error) = &self.error {
            parts.push(alert("fault-fix-error", error)?);
        }
        let note = grid_field(
            "fault-fix-note".into(),
            "fix[note]".into(),
            "What was done (optional)",
            &self.note,
        )
        .kind(InputKind::Textarea);
        parts.push(s::render(note)?);
        let mut actions = button(
            "fault-fix-cancel",
            "Cancel",
            "close_fix",
            ButtonVariant::default(),
            "button",
        )?;
        actions.push(&button(
            "fault-fix-submit",
            "Mark fixed",
            "",
            ButtonVariant::Primary,
            "submit",
        )?);
        let form = Form {
            id: "fault-fix-form",
            event: "change_fix",
            change: true,
            body: s::render(Stack { parts })?,
            actions: s::render(ButtonRow { body: actions })?,
            ..Form::default()
        }
        .submit_event("fix_fault")
        .map_err(|_| Error::Internal)?;
        s::render(Modal {
            id: "fault-fix-modal",
            title: "Mark fixed",
            cancel_event: "close_fix",
            close_icon: true,
            body: form,
            ..Modal::default()
        })
    }

    pub(super) fn view(&self) -> Result<String> {
        let back = s::render(BackLink {
            href: "/factory/faults",
            id: "back-to-faults",
            title: "Faults",
            ..BackLink::default()
        })?;
        let Some(fault) = &self.fault else {
            return Err(Error::NotFound);
        };
        let mut parts = Vec::new();
        if let (Some(error), false) = (&self.error, self.fixing) {
            parts.push(alert("fault-error", error)?);
        }
        parts.push(self.facts(fault)?);
        if !self.signals.is_empty() {
            parts.push(s::render(SectionHeading {
                id: "fault-signals-heading",
                title: "Signals received",
                ..SectionHeading::default()
            })?);
            parts.push(self.signal_table()?);
        }
        let actions = match (self.can_record, fault.is_open()) {
            (true, true) => button(
                "fault-fix-button",
                "Mark fixed",
                "open_fix",
                ButtonVariant::Primary,
                "button",
            )?,
            (true, false) => button(
                "fault-reopen-button",
                "Reopen",
                "reopen_fault",
                ButtonVariant::default(),
                "button",
            )?,
            _ => Html::EMPTY,
        };
        let panel_ids: Vec<&str> = self.panels.iter().map(|panel| panel.id.as_str()).collect();
        Ok(s::render(PageShell {
            flash: NO_FLASH,
            id: "fault-record",
            variant: PageVariant::Detail,
            back,
            title: Html::text(&f::resource_title(fault, &self.resources)),
            subtitle: "",
            title_actions: f::status_badge(fault),
            actions,
            body: s::render(LivePanelStack {
                parts: &parts,
                panel_ids: &panel_ids,
            })?,
            dialog: self.fix_dialog()?,
        })?
        .as_str()
        .to_owned())
    }
}
