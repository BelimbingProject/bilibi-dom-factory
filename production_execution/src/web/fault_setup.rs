//! The Sensors and Technicians tabs of `/factory/faults`: connecting sensors,
//! reading what they sent, and choosing who is told when a resource stops.
use super::{fault_shared as f, faults::definition_error, order_shared as os, shared as s, Pages};
use crate::{contributions as caps, Sensor, Signal};
use bilibi_database::{Db, Error, Result};
use bilibi_factory_product_definition::Resource;
use bilibi_tenancy::Scope;
use bilibi_ui::{BuiltinColumn, ListColumns, StatusKind};
use bilibi_user::StaffChoice;
use serde_json::{json, Value};
use std::collections::HashMap;

pub(super) const SIGNALS_PER_PAGE: u64 = 25;
/// The most resources the Technicians tab lists; search finds the rest.
pub(super) const RESOURCES: i64 = 100;

/// The key of a sensor just connected, shown once.
pub(super) struct Issued {
    pub(super) name: String,
    pub(super) key: String,
}

#[derive(Default)]
pub(super) struct Connect {
    pub(super) name: String,
    pub(super) error: Option<String>,
}

pub(super) struct Setup {
    pub(super) sensor_columns: ListColumns,
    pub(super) signal_columns: ListColumns,
    pub(super) technician_columns: ListColumns,
    pub(super) company: Option<i64>,
    pub(super) can_manage: bool,
    pub(super) sensors: Vec<Sensor>,
    /// Where sensors send; none while the public site is off.
    pub(super) address: Option<String>,
    pub(super) signals: Vec<Signal>,
    pub(super) signal_total: u64,
    pub(super) connect: Option<Connect>,
    pub(super) issued: Option<Issued>,
    pub(super) resources: Vec<Resource>,
    /// What the Technicians tab is narrowed to.
    pub(super) search: String,
    pub(super) technicians: HashMap<i64, i64>,
    pub(super) people: HashMap<i64, String>,
    /// The resource whose technician is being chosen.
    pub(super) editing: Option<i64>,
    pub(super) query: String,
    pub(super) hits: Vec<StaffChoice>,
    pub(super) error: Option<String>,
}

fn columns(id: &str, names: &[(&'static str, &'static str)]) -> Result<ListColumns> {
    // no table: each list comes typed from a facade, which hands out no stored row
    ListColumns::mount(
        id,
        names
            .iter()
            .map(|(key, label)| BuiltinColumn::new(*key, *label))
            .collect(),
    )
    .map_err(|_| Error::Internal)
}

impl Setup {
    pub(super) fn new() -> Result<Self> {
        Ok(Self {
            sensor_columns: columns(
                "fault-sensors-table",
                &[("name", "Sensor"), ("state", "On"), ("last", "Last heard")],
            )?,
            signal_columns: columns(
                "fault-signals-table",
                &[
                    ("received", "Received"),
                    ("sensor", "Sensor"),
                    ("code", "Resource"),
                    ("result", "Result"),
                    ("sent", "What it sent"),
                ],
            )?,
            technician_columns: columns(
                "fault-technicians-table",
                &[("resource", "Resource"), ("technician", "Technician")],
            )?,
            company: None,
            can_manage: false,
            sensors: Vec::new(),
            address: None,
            signals: Vec::new(),
            signal_total: 0,
            connect: None,
            issued: None,
            resources: Vec::new(),
            technicians: HashMap::new(),
            people: HashMap::new(),
            search: String::new(),
            editing: None,
            query: String::new(),
            hits: Vec::new(),
            error: None,
        })
    }

    /// Closes whatever is open, when the reader changes tab.
    pub(super) fn close(&mut self) {
        self.connect = None;
        self.issued = None;
        self.editing = None;
        self.error = None;
    }

    pub(super) async fn load(
        &mut self,
        pages: &Pages,
        db: &Db,
        scope: &Scope,
        company: Option<i64>,
        tab: &str,
        search: &str,
        page: u64,
    ) -> Result<()> {
        self.company = company;
        self.can_manage = s::can(db, scope, caps::MANAGE).await?;
        let Some(company) = company else {
            self.error = Some(bilibi_ui::forbidden("view line faults"));
            return Ok(());
        };
        if tab == "sensors" {
            self.load_sensors(pages, db, scope, company, page).await
        } else {
            self.search = search.trim().to_owned();
            self.load_technicians(pages, db, scope, company).await
        }
    }

    async fn load_sensors(
        &mut self,
        pages: &Pages,
        db: &Db,
        scope: &Scope,
        company: i64,
        page: u64,
    ) -> Result<()> {
        if self.can_manage {
            match os::refusal(pages.execution.list_fault_sensors(db, scope, company).await)? {
                Ok(sensors) => self.sensors = sensors,
                Err(message) => self.error = Some(message),
            }
            self.sensor_columns
                .load(&self.sensors, |sensor| sensor.id.to_string());
            match os::refusal(pages.execution.fault_signal_address(db, scope).await)? {
                Ok(address) => self.address = address,
                Err(message) => self.error = Some(message),
            }
        }
        let offset = (page.saturating_sub(1) * SIGNALS_PER_PAGE) as i64;
        match os::refusal(
            pages
                .execution
                .list_fault_signals(db, scope, company, SIGNALS_PER_PAGE as i64, offset)
                .await,
        )? {
            Ok(found) => {
                self.signal_total = found.total.max(0) as u64;
                self.signals = found.signals;
                self.signal_columns
                    .load(&self.signals, |signal| signal.id.to_string());
            }
            Err(message) => self.error = Some(message),
        }
        Ok(())
    }

    async fn load_technicians(
        &mut self,
        pages: &Pages,
        db: &Db,
        scope: &Scope,
        company: i64,
    ) -> Result<()> {
        self.resources = pages
            .product_definition
            .search_floor_resources(db, scope, company, &self.search, &[], RESOURCES)
            .await
            .map_err(definition_error)?;
        match os::refusal(
            pages
                .execution
                .list_fault_technicians(db, scope, company)
                .await,
        )? {
            Ok(found) => {
                self.technicians = found
                    .into_iter()
                    .map(|row| (row.resource_id, row.user_id))
                    .collect();
            }
            Err(message) => self.error = Some(message),
        }
        self.people = f::people(
            &pages.directory,
            db,
            scope,
            self.technicians.values().copied().collect(),
        )
        .await?;
        self.technician_columns
            .load(&self.resources, |resource| resource.id.to_string());
        self.hits = match self.editing {
            Some(_) if self.can_manage => match os::refusal(
                pages
                    .execution
                    .technician_choices(db, scope, company, caps::MANAGE, &self.query)
                    .await,
            )? {
                Ok(hits) => hits,
                Err(message) => {
                    self.error = Some(message);
                    Vec::new()
                }
            },
            _ => Vec::new(),
        };
        Ok(())
    }

    /// Handles a tab's event, returning what to tell the person.
    pub(super) async fn event(
        &mut self,
        pages: &Pages,
        db: &mut Db,
        scope: &Scope,
        company: Option<i64>,
        credential: &str,
        payload: &Value,
    ) -> Result<Option<(StatusKind, String)>> {
        self.error = None;
        let kind = s::text(payload, "type");
        match kind {
            "open_sensor" => {
                self.issued = None;
                self.connect = Some(Connect::default());
            }
            "close_sensor" => self.connect = None,
            "close_key" => self.issued = None,
            "change_sensor" => {
                let values = s::form(payload, "sensor")?;
                if let Some(connect) = self.connect.as_mut() {
                    connect.name = s::get(&values, "name").to_owned();
                    connect.error = None;
                }
            }
            "sensor_grid" | "signal_grid" | "technician_grid" => {
                let values = bilibi_ui::params::string_values_checked(
                    payload,
                    bilibi_ui::params::FIELD_LIMIT,
                )
                .map_err(Error::refused)?;
                let columns = match kind {
                    "sensor_grid" => &mut self.sensor_columns,
                    "signal_grid" => &mut self.signal_columns,
                    _ => &mut self.technician_columns,
                };
                let _ = columns.handle(&values);
            }
            "open_technician" => {
                self.editing = s::id(payload, "key");
                self.query.clear();
            }
            "cancel_technician" => self.editing = None,
            "search_technician" => {
                let values = s::form(payload, "staff")?;
                self.query = s::get(&values, "search").to_owned();
            }
            "create_sensor" => {
                let Some(company) = company else {
                    return Ok(None);
                };
                let values = s::form(payload, "sensor")?;
                let name = s::get(&values, "name").trim().to_owned();
                let input = json!({ "company_id": company, "name": name });
                match os::submit_contract(
                    &pages.contracts,
                    db,
                    scope,
                    credential,
                    "create_sensor",
                    "factory.production_execution.fault_sensor.create",
                    &input,
                )
                .await?
                {
                    Ok(result) => {
                        self.connect = None;
                        let record = &result["result"]["record"];
                        self.issued = Some(Issued {
                            name: s::text(record, "name").to_owned(),
                            key: s::text(record, "key").to_owned(),
                        });
                    }
                    Err(message) => {
                        self.connect = Some(Connect {
                            name,
                            error: Some(message),
                        });
                    }
                }
            }
            "switch_sensor" => {
                let (Some(company), Some(id)) = (company, s::id(payload, "id")) else {
                    return Ok(None);
                };
                let Some(sensor) = self.sensors.iter().find(|sensor| sensor.id == id) else {
                    return Ok(None);
                };
                let active = !sensor.active;
                let name = sensor.name.clone();
                let input = json!({ "company_id": company, "sensor_id": id, "active": active });
                return Ok(Some(
                    match os::submit_contract(
                        &pages.contracts,
                        db,
                        scope,
                        credential,
                        "switch_sensor",
                        "factory.production_execution.fault_sensor.update",
                        &input,
                    )
                    .await?
                    {
                        Ok(_) if active => (StatusKind::Success, format!("{name} is on.")),
                        Ok(_) => (StatusKind::Success, format!("{name} is off.")),
                        Err(message) => (StatusKind::Error, message),
                    },
                ));
            }
            "set_technician" | "clear_technician" => {
                let resource = s::id(payload, "key").or(self.editing);
                let (Some(company), Some(resource)) = (company, resource) else {
                    return Ok(None);
                };
                let technician = if kind == "set_technician" {
                    s::id(payload, "record")
                } else {
                    None
                };
                if kind == "set_technician" && technician.is_none() {
                    return Ok(None);
                }
                let input = json!({
                    "company_id": company,
                    "resource_id": resource,
                    "technician_user_id": technician,
                });
                let outcome = os::submit_contract(
                    &pages.contracts,
                    db,
                    scope,
                    credential,
                    "set_technician",
                    "factory.production_execution.fault_technician.set",
                    &input,
                )
                .await?;
                self.editing = None;
                if let Err(message) = outcome {
                    return Ok(Some((StatusKind::Error, message)));
                }
                return Ok(Some((StatusKind::Success, "Technician saved.".into())));
            }
            _ => return Err(Error::Invalid),
        }
        Ok(None)
    }
}
