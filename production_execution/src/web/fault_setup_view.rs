//! Rendering for the Sensors and Technicians tabs.
use super::{
    fault_setup::{RESOURCES, SIGNALS_PER_PAGE},
    faults::FaultsList,
    faults_view::{alert, button, card},
    order_shared::{self as os, grid_field, ButtonRow, Stack},
    shared as s,
};
use askama::Template;
use bilibi_database::{Error, Result};
use bilibi_ui::{
    Button, ButtonVariant, Card, Cell, CopyButton, EmptyState, FilterToolbar, FlexRow, FlexTable,
    Form, Html, Modal, PageCounts, Pagination, RecordLink, SectionHeading, TableEmpty, Toggle,
    ToolbarControl,
};

/// A value to copy into the sensor: the address or the key.
#[derive(Template)]
#[template(
    source = r#"<div class="space-y-1"><p class="text-xs font-semibold text-ink-muted">{{ label }}</p><div class="flex min-w-0 items-center gap-2"><code class="min-w-0 break-all text-sm">{{ value }}</code>{{ copy }}</div></div>"#,
    ext = "html"
)]
struct Copyable<'a> {
    label: &'a str,
    value: &'a str,
    copy: Html,
}

fn copyable(id: &str, label: &str, value: &str) -> Result<Html> {
    let copy_label = format!("Copy {label}");
    s::render(Copyable {
        label,
        value,
        copy: s::render(CopyButton {
            id,
            text: value,
            label: &copy_label,
        })?,
    })
}

/// One headed block of a tab. `ui-wide-stack` leaves the room a table's column
/// button takes above it on a touch screen.
#[derive(Template)]
#[template(
    source = r#"<section class="ui-wide-stack">{{ heading }}{{ body }}</section>"#,
    ext = "html"
)]
struct Section {
    heading: Html,
    body: Html,
}

fn section(
    id: &str,
    title: &str,
    count: Option<usize>,
    actions: Html,
    body: Html,
) -> Result<Html> {
    s::render(Section {
        heading: s::render(SectionHeading {
            id,
            title,
            count,
            actions,
            ..SectionHeading::default()
        })?,
        body,
    })
}

#[derive(Template)]
#[template(
    source = r#"<div class="flex justify-end pt-2">{{ body }}</div>"#,
    ext = "html"
)]
struct ModalFooter {
    body: Html,
}

#[derive(Template)]
#[template(
    source = r#"<p class="text-sm text-ink-muted">{{ text }}</p>"#,
    ext = "html"
)]
struct Note<'a> {
    text: &'a str,
}

/// A control that fills its cell. A phone row sizes a cell to its content, which
/// is narrower than the inline picker's own padding and breaks a name mid-word.
#[derive(Template)]
#[template(
    source = r#"<div class="min-w-0 flex-1">{{ body }}</div>"#,
    ext = "html"
)]
struct Filling {
    body: Html,
}

fn shortened(body: &str) -> String {
    let line = body.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.chars().count() <= 120 {
        return line;
    }
    format!("{}…", line.chars().take(119).collect::<String>())
}

impl FaultsList {
    pub(super) fn sensors_view(&self) -> Result<Vec<Html>> {
        let setup = &self.setup;
        let mut parts = Vec::new();
        if let Some(company) = self.company_control() {
            let filters = FilterToolbar::new("fault-sensors-filters", vec![company]);
            parts.push(s::render(filters)?);
        }
        if setup.can_manage {
            let endpoint = match &setup.address {
                Some(address) => copyable(
                    "fault-sensor-address",
                    "Address sensors send to",
                    address,
                )?,
                None => {
                    let mut link = s::render(Note {
                        text: "Sensors send to your public site, which is off.",
                    })?;
                    link.push(&s::render(Button {
                        id: "fault-public-site",
                        href: "/public-site",
                        body: Html::text("Turn on the public site"),
                        ..Button::default()
                    })?);
                    s::render(ButtonRow { body: link })?
                }
            };
            parts.push(s::render(Card {
                id: "fault-sensor-endpoint-card",
                body: endpoint,
                ..Card::default()
            })?);
            let mut rows = Vec::with_capacity(setup.sensors.len());
            for sensor in &setup.sensors {
                let id = sensor.id.to_string();
                let mut row = FlexRow::new(&id)
                    .cell("name", Cell::text(sensor.name.clone()))
                    .slot(
                        "state",
                        s::render(Toggle {
                            on: sensor.active,
                            label: &format!("Sensor {}", sensor.name),
                            id: &format!("fault-sensor-{id}-switch"),
                            event: "switch_sensor",
                            name: "id",
                            value: &id,
                            disabled: false,
                        })?,
                    )
                    .cell(
                        "last",
                        match sensor.last_received_at {
                            Some(at) => os::instant_cell(&self.display, at)?,
                            None => Cell::text("Never".to_owned()),
                        },
                    );
                row.dom_id = Some(format!("fault-sensor-row-{id}"));
                rows.push(row);
            }
            let none = rows.is_empty();
            let sensor_counts = PageCounts::new(1, rows.len().max(1) as u64, rows.len() as u64);
            let mut table = FlexTable::new(
                "fault-sensors-table",
                setup.sensor_columns.flex_columns(),
                rows,
            )
            .phone_columns(&["name", "state", "last"])
            .counts(sensor_counts);
            table.zoom = setup.sensor_columns.zoom;
            table.framed = false;
            table.event = "sensor_grid";
            table.caption = "Sensors";
            if none {
                let mut empty = EmptyState::missing(
                    "No sensors connected",
                    "A connected sensor reports a fault by itself.",
                );
                if setup.company.is_some() {
                    empty.action = button(
                        "fault-empty-connect-sensor",
                        "Connect sensor",
                        "open_sensor",
                        ButtonVariant::Primary,
                        "button",
                    )?;
                }
                table.empty = Some(TableEmpty::State(empty));
            }
            parts.push(card("fault-sensors-card", table)?);
        }

        let mut rows = Vec::with_capacity(setup.signals.len());
        for signal in &setup.signals {
            let id = signal.id.to_string();
            let result = match signal.fault_id {
                Some(fault) => {
                    let fault = fault.to_string();
                    let href = format!("/factory/faults/{fault}");
                    s::render(RecordLink {
                        workspace: self.framed,
                        kind: crate::records::FAULT_RECORD_KIND,
                        record_id: &fault,
                        href: &href,
                        class: "text-link hover:underline",
                        body: Html::text(signal.outcome.label()),
                    })?
                }
                None => Html::text(signal.outcome.label()),
            };
            let mut row = FlexRow::new(&id)
                .cell(
                    "received",
                    os::instant_cell(&self.display, signal.received_at)?,
                )
                .cell("sensor", Cell::text(signal.sensor_name.clone()))
                .cell("code", Cell::text(signal.resource_code.clone()))
                .slot("result", result)
                .cell("sent", Cell::text(shortened(&signal.body)));
            row.dom_id = Some(format!("fault-signal-row-{id}"));
            rows.push(row);
        }
        let none = rows.is_empty();
        let counts = PageCounts::new(self.list.page, SIGNALS_PER_PAGE, setup.signal_total);
        let mut table = FlexTable::new(
            "fault-signals-table",
            setup.signal_columns.flex_columns(),
            rows,
        )
        .phone_columns(&["received", "result", "code", "sensor"])
        .pagination(Pagination::new(
            "fault-signals-pagination",
            counts,
            &[SIGNALS_PER_PAGE],
        ));
        table.zoom = setup.signal_columns.zoom;
        table.framed = false;
        table.event = "signal_grid";
        table.caption = "Signals received";
        if none {
            table.empty = Some(TableEmpty::State(EmptyState::missing(
                "No signals yet",
                "Everything a sensor sends is listed here.",
            )));
        }
        parts.push(section(
            "fault-signals-heading",
            "Signals received",
            (setup.signal_total > 0).then_some(setup.signal_total as usize),
            Html::EMPTY,
            card("fault-signals-card", table)?,
        )?);
        Ok(parts)
    }

    /// The dialog that names a new sensor, then shows its key once.
    pub(super) fn sensor_dialog(&self) -> Result<Html> {
        let setup = &self.setup;
        if let Some(issued) = &setup.issued {
            let mut parts = vec![s::render(Note {
                text: "Copy this key into the sensor now. It is not shown again.",
            })?];
            if let Some(address) = &setup.address {
                parts.push(copyable("fault-issued-address", "Address", address)?);
            }
            parts.push(copyable("fault-issued-key", "Key", &issued.key)?);
            parts.push(s::render(Note {
                text: "The sensor sends the key as “Authorization: Bearer” and a JSON body such as {\"resource\":\"R1\",\"state\":\"fault\"}.",
            })?);
            parts.push(s::render(ModalFooter {
                body: button(
                    "fault-key-done",
                    "Done",
                    "close_key",
                    ButtonVariant::Primary,
                    "button",
                )?,
            })?);
            let title = format!("{} is connected", issued.name);
            return s::render(Modal {
                id: "fault-key-modal",
                title: &title,
                cancel_event: "close_key",
                close_icon: true,
                body: s::render(Stack { parts })?,
                ..Modal::default()
            });
        }
        let Some(connect) = &setup.connect else {
            return Ok(Html::EMPTY);
        };
        let mut parts = Vec::new();
        if let Some(error) = &connect.error {
            parts.push(alert("fault-sensor-error", error)?);
        }
        let name = grid_field(
            "fault-sensor-name".into(),
            "sensor[name]".into(),
            "Sensor name",
            &connect.name,
        )
        .required();
        parts.push(s::render(name)?);
        let mut actions = button(
            "fault-sensor-cancel",
            "Cancel",
            "close_sensor",
            ButtonVariant::default(),
            "button",
        )?;
        actions.push(&button(
            "fault-sensor-submit",
            "Connect sensor",
            "",
            ButtonVariant::Primary,
            "submit",
        )?);
        let form = Form {
            id: "fault-sensor-form",
            event: "change_sensor",
            change: true,
            body: s::render(Stack { parts })?,
            actions: s::render(ButtonRow { body: actions })?,
            ..Form::default()
        }
        .submit_event("create_sensor")
        .map_err(|_| Error::Internal)?;
        s::render(Modal {
            id: "fault-sensor-modal",
            title: "Connect a sensor",
            cancel_event: "close_sensor",
            close_icon: true,
            body: form,
            ..Modal::default()
        })
    }

    pub(super) fn technicians_view(&self) -> Result<Vec<Html>> {
        let setup = &self.setup;
        let mut rows = Vec::with_capacity(setup.resources.len());
        for resource in &setup.resources {
            let id = resource.id.to_string();
            let picker_id = format!("fault-technician-{id}");
            let selected =
                setup
                    .technicians
                    .get(&resource.id)
                    .map(|user| bilibi_user::StaffChoice {
                        id: *user,
                        name: setup.people.get(user).cloned().unwrap_or_default(),
                    });
            let editing = setup.editing == Some(resource.id);
            let mut picker = bilibi_user::StaffInlinePicker {
                id: &picker_id,
                label: "Technician",
                selected: selected.as_ref(),
                editable: setup.can_manage,
                editing,
                query: if editing { &setup.query } else { "" },
                hits: if editing { &setup.hits } else { &[] },
                open_event: "open_technician",
                search_event: "search_technician",
                pick_event: "set_technician",
                clear_event: "clear_technician",
                cancel_event: "cancel_technician",
                status: Default::default(),
            }
            .inline();
            picker.key = id.clone();
            let mut row = FlexRow::new(&id)
                .cell(
                    "resource",
                    Cell::text(format!("{} · {}", resource.code, resource.name)),
                )
                .slot(
                    "technician",
                    s::render(Filling {
                        body: s::render(picker)?,
                    })?,
                );
            row.dom_id = Some(format!("fault-technician-row-{id}"));
            rows.push(row);
        }
        let none = rows.is_empty();
        let tech_counts = PageCounts::new(1, rows.len().max(1) as u64, rows.len() as u64);
        let mut table = FlexTable::new(
            "fault-technicians-table",
            setup.technician_columns.flex_columns(),
            rows,
        )
        .phone_columns(&["resource", "technician"])
        .counts(tech_counts);
        table.zoom = setup.technician_columns.zoom;
        table.framed = false;
        table.event = "technician_grid";
        table.caption = "Technicians";
        if none && !setup.search.is_empty() {
            table.empty = Some(TableEmpty::State(EmptyState::missing(
                "No matching resources",
                "Change the search.",
            )));
        } else if none {
            let mut empty = EmptyState::missing(
                "No resources yet",
                "Add the machines and stations that can stop.",
            );
            empty.action = s::render(Button {
                id: "fault-add-resources",
                href: "/factory/resources",
                body: Html::text("Open Resources"),
                ..Button::default()
            })?;
            table.empty = Some(TableEmpty::State(empty));
        }
        let mut controls = vec![ToolbarControl::search(
            "fault-technicians-search",
            "search",
            "Search",
            &setup.search,
            "Search resource code or name…",
        )];
        controls.extend(self.company_control());
        let search = FilterToolbar::new("fault-technicians-filters", controls);
        let mut parts = vec![s::render(search)?, card("fault-technicians-card", table)?];
        if setup.resources.len() as i64 == RESOURCES {
            parts.push(s::render(Note {
                text: "Only the first 100 are listed. Search to find another.",
            })?);
        }
        Ok(parts)
    }
}
