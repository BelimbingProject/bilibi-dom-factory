//! Rendering for the fault list and its report dialog.
use super::{
    fault_shared as f,
    faults::{FaultsList, Report, PAGE_SIZES},
    order_shared::{self as os, grid_field, ButtonRow, PageShell, Stack},
    shared as s,
};
use bilibi_database::{Error, Result};
use bilibi_ui::{
    Alert, Button, ButtonVariant, Card, Cell, Choice, EmptyState, FilterToolbar, FlexRow,
    FlexTable, Form, Html, InputKind, Modal, PageCounts, PageVariant, Pagination, StatusKind, Tab,
    TableEmpty, Tabs, ToolbarControl, NO_FLASH,
};

pub(super) fn button(
    id: &str,
    label: &str,
    event: &str,
    variant: ButtonVariant,
    button_type: &str,
) -> Result<Html> {
    s::render(Button {
        id,
        variant,
        button_type,
        event,
        body: Html::text(label),
        ..Button::default()
    })
}

pub(super) fn alert(id: &str, message: &str) -> Result<Html> {
    s::render(Alert {
        kind: StatusKind::Error,
        id,
        class: "",
        body: Html::text(message),
    })
}

pub(super) fn card(id: &str, table: FlexTable) -> Result<Html> {
    s::render(Card {
        id,
        inner_class: "p-0",
        body: s::render(table)?,
        ..Card::default()
    })
}

fn company_choices(companies: &[(i64, String)]) -> Vec<Choice> {
    companies
        .iter()
        .map(|(id, name)| Choice::new(name.clone(), id.to_string()))
        .collect()
}

impl FaultsList {
    fn rows(&self) -> Result<Vec<FlexRow>> {
        let mut rows = Vec::with_capacity(self.faults.len());
        for fault in &self.faults {
            let title = f::resource_title(fault, &self.resources);
            let company = self
                .companies
                .iter()
                .find(|(id, _)| *id == fault.company_id)
                .map(|(_, name)| name.clone())
                .unwrap_or_default();
            let mut row = FlexRow::new(fault.id.to_string())
                .cell("company", Cell::text(company))
                .slot("resource", f::link(fault, &title, self.framed)?)
                .cell("problem", Cell::text(f::problem(fault).to_owned()))
                .slot("status", f::status_badge(fault))
                .cell("technician", Cell::text(f::technician(fault, &self.people)))
                .cell("reported_by", Cell::text(f::reporter(fault, &self.people)))
                .cell("opened", os::instant_cell(&self.display, fault.opened_at)?);
            row.dom_id = Some(format!("fault-row-{}", fault.id));
            rows.push(row);
        }
        Ok(rows)
    }

    fn fault_list(&self) -> Result<Vec<Html>> {
        let toolbar = FilterToolbar::new(
            "faults-filters",
            vec![
                ToolbarControl::search(
                    "faults-search",
                    "search",
                    "Search",
                    &self.list.search,
                    "Search resource code or what is wrong…",
                ),
                ToolbarControl::select(
                    "faults-status-filter",
                    "status",
                    "Status",
                    self.filter("status"),
                    vec![
                        Choice::new("Open", ""),
                        Choice::new("Fixed", "fixed"),
                        Choice::new("All statuses", "all"),
                    ],
                ),
                ToolbarControl::select(
                    "faults-mine-filter",
                    "mine",
                    "Technician",
                    self.filter("mine"),
                    vec![
                        Choice::new("Any technician", ""),
                        Choice::new("My faults", "1"),
                    ],
                ),
            ],
        );
        let rows = self.rows()?;
        let none = rows.is_empty();
        let counts = PageCounts::new(self.list.page, self.list.page_size, self.total);
        // On a phone the company is worth a line only when there is more than one.
        let mut phone = vec!["resource", "status", "problem", "technician", "opened"];
        if self.companies.len() > 1 {
            phone.insert(1, "company");
        }
        let mut table = FlexTable::new("faults-table", self.columns.flex_columns(), rows)
            .phone_columns(&phone)
            .pagination(Pagination::new("faults-pagination", counts, &PAGE_SIZES));
        table.zoom = self.columns.zoom;
        table.suggestions = self.columns.flex_suggestions();
        table.framed = false;
        table.event = "grid";
        table.caption = "Faults";
        if none {
            let filtered = !self.list.search.trim().is_empty()
                || !self.filter("status").is_empty()
                || !self.filter("mine").is_empty();
            let empty = if filtered {
                EmptyState::missing("No matching faults", "Change the search or filters.")
            } else {
                let mut empty = EmptyState::missing(
                    "No open faults",
                    "A fault appears here when a person or a sensor reports one.",
                );
                if self.can_record {
                    empty.action = button(
                        "faults-empty-report",
                        "Report fault",
                        "open_report",
                        ButtonVariant::Primary,
                        "button",
                    )?;
                }
                empty
            };
            table.empty = Some(TableEmpty::State(empty));
        }
        Ok(vec![s::render(toolbar)?, card("faults-card", table)?])
    }

    fn report_dialog(&self, report: &Report) -> Result<Html> {
        let choices = report
            .hits
            .iter()
            .map(|resource| {
                Choice::new(&resource.name, resource.id.to_string()).detail(&resource.code)
            })
            .collect();
        let selected = report.resource_id.parse::<i64>().ok().and_then(|id| {
            report
                .hits
                .iter()
                .find(|resource| resource.id == id)
                .map(|resource| format!("{} · {}", resource.code, resource.name))
        });
        let mut parts = Vec::new();
        if let Some(error) = &report.error {
            parts.push(alert("fault-report-error", error)?);
        }
        let nothing_to_pick =
            report.hits.is_empty() && report.query.is_empty() && report.error.is_none();
        if report.companies.len() > 1 {
            let company = report.company.map(|id| id.to_string()).unwrap_or_default();
            let select = grid_field(
                "fault-company".into(),
                "fault[company_id]".into(),
                "Company",
                &company,
            )
            .kind(InputKind::Select)
            .options(company_choices(&report.companies));
            parts.push(s::render(select)?);
        }
        let mut actions = Html::EMPTY;
        if nothing_to_pick {
            let mut empty = EmptyState::missing(
                "No resources yet",
                "Add the machines and stations that can stop.",
            );
            empty.action = s::render(Button {
                id: "fault-report-add-resources",
                href: "/factory/resources",
                body: Html::text("Open Resources"),
                ..Button::default()
            })?;
            parts.push(s::render(empty)?);
        } else {
            parts.push(os::search_picker(
                "fault-resource",
                "fault",
                "resource_id",
                "resource_query",
                "What has stopped",
                &report.resource_id,
                &report.query,
                choices,
                selected,
                report.resource_error.iter().cloned().collect(),
            )?);
            if let Some(open) = &report.already {
                let mut body = Html::text("Already reported: ");
                body.push(&f::link(open, f::problem(open), self.framed)?);
                parts.push(s::render(Alert {
                    kind: StatusKind::Warning,
                    id: "fault-report-already",
                    class: "",
                    body,
                })?);
            }
            let description = grid_field(
                "fault-description".into(),
                "fault[description]".into(),
                "What is wrong (optional)",
                &report.description,
            )
            .kind(InputKind::Textarea);
            parts.push(s::render(description)?);
            actions = button(
                "fault-report-submit",
                "Report fault",
                "",
                ButtonVariant::Primary,
                "submit",
            )?;
        }
        actions.push(&button(
            "fault-report-cancel",
            "Cancel",
            "close_report",
            ButtonVariant::default(),
            "button",
        )?);
        let form = Form {
            id: "fault-report-form",
            event: "change_report",
            change: true,
            body: s::render(Stack { parts })?,
            actions: s::render(ButtonRow { body: actions })?,
            ..Form::default()
        }
        .submit_event("report_fault")
        .map_err(|_| Error::Internal)?;
        s::render(Modal {
            id: "fault-report-modal",
            title: "Report a fault",
            cancel_event: "close_report",
            close_icon: true,
            body: form,
            ..Modal::default()
        })
    }

    /// Which company a setup tab works in, when there is more than one.
    pub(super) fn company_control(&self) -> Option<ToolbarControl> {
        (self.companies.len() > 1).then(|| {
            ToolbarControl::select(
                "faults-company-filter",
                "company",
                "Company",
                &self.company.map(|id| id.to_string()).unwrap_or_default(),
                company_choices(&self.companies),
            )
        })
    }

    pub(super) fn view(&self) -> Result<String> {
        let tab = self.tab();
        let mut parts = Vec::new();
        for error in self.error.iter().chain(&self.setup.error) {
            parts.push(alert("faults-error", error)?);
        }
        let tabs = [
            ("", "faults-tab-faults", "Faults"),
            ("sensors", "faults-tab-sensors", "Sensors"),
            ("technicians", "faults-tab-technicians", "Technicians"),
        ]
        .into_iter()
        .map(|(value, id, label)| {
            let mut entry = Tab::button("switch_tab", value, label, tab == value);
            entry.id = id;
            entry
        })
        .collect();
        parts.push(s::render(Tabs {
            id: "faults-tabs",
            label: "Fault views",
            class: "",
            tabs,
        })?);
        let mut dialog = match &self.report {
            Some(report) => self.report_dialog(report)?,
            None => Html::EMPTY,
        };
        match tab {
            "sensors" => {
                parts.extend(self.sensors_view()?);
                dialog.push(&self.sensor_dialog()?);
            }
            "technicians" => parts.extend(self.technicians_view()?),
            _ => parts.extend(self.fault_list()?),
        }
        let actions = if self.can_record {
            button(
                "report-fault-button",
                "Report fault",
                "open_report",
                ButtonVariant::Primary,
                "button",
            )?
        } else {
            Html::EMPTY
        };
        Ok(s::render(PageShell {
            flash: NO_FLASH,
            id: "faults-index",
            variant: PageVariant::List,
            back: Html::EMPTY,
            title: Html::text("Faults"),
            subtitle: "",
            title_actions: Html::EMPTY,
            actions,
            body: s::render(Stack { parts })?,
            dialog,
        })?
        .as_str()
        .to_owned())
    }
}
