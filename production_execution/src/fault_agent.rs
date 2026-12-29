//! Line-fault operations for agents and pages. Each calls the same owner
//! function the public facade calls, on the door's connection or the plan's
//! transaction.
use crate::{
    agent_operations::{id, owner, refuse},
    contributions::{FAULT_RECORD, FLOOR_VIEW, MANAGE},
    Fault, FaultFilter, FaultStatus, NewFault, Sensor, Signal,
};
use bilibi_agent_api::{
    json::{Data, Output},
    Channels, Definitions, Guide, Handler, Operation, OperationClient, OperationFuture,
    ReadHandler, WriteHandler, DEFINITIONS,
};
use bilibi_database::MutationTransaction;
use bilibi_module_registry::{Contribution, Provenance};
use bilibi_tenancy::Scope;
use serde_json::{json, Value};
use std::time::SystemTime;

type Refusal = bilibi_agent_api::Error;
type Result<T> = std::result::Result<T, Refusal>;

fn instant(at: Option<SystemTime>) -> Value {
    at.and_then(|at| jiff::Timestamp::try_from(at).ok())
        .map_or(Value::Null, |at| json!(at.to_string()))
}

fn fault_json(fault: &Fault) -> Value {
    json!({
        "id": fault.id,
        "company_id": fault.company_id,
        "resource_id": fault.resource_id,
        "resource_code": fault.resource_code,
        "description": fault.description,
        "technician_user_id": fault.technician_user_id,
        "reported_by_user_id": fault.reported_by_user_id,
        "sensor": fault.sensor_name,
        "opened_at": instant(Some(fault.opened_at)),
        "fixed_at": instant(fault.fixed_at),
        "fixed_by_user_id": fault.fixed_by_user_id,
        "cleared_by_sensor": fault.cleared_by_sensor,
        "fix_note": fault.fix_note,
        "version": fault.version,
    })
}

fn sensor_json(sensor: &Sensor) -> Value {
    json!({
        "id": sensor.id,
        "name": sensor.name,
        "active": sensor.active,
        "last_received_at": instant(sensor.last_received_at),
    })
}

fn signal_json(signal: &Signal) -> Value {
    json!({
        "id": signal.id,
        "sensor": signal.sensor_name,
        "received_at": instant(Some(signal.received_at)),
        "resource_code": signal.resource_code,
        "outcome": signal.outcome.code(),
        "fault_id": signal.fault_id,
        "body": signal.body,
    })
}

fn opt_id(input: &Value, field: &str) -> Result<Option<i64>> {
    match input.get(field) {
        None | Some(Value::Null) => Ok(None),
        _ => Ok(Some(id(input, field)?)),
    }
}

fn str_of<'a>(input: &'a Value, field: &str) -> &'a str {
    input[field].as_str().unwrap_or("")
}

enum Read {
    Faults,
    Fault,
    Technicians,
    Sensors,
    Signals,
}

impl ReadHandler for Read {
    fn owner(&self) -> &'static str {
        "factory/production_execution"
    }

    fn call<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let owner = owner()?;
            let connection = client.sql_client().await?;
            let company = id(input, "company_id")?;
            let page = opt_id(input, "page")?.unwrap_or(1);
            let size = opt_id(input, "page_size")?.unwrap_or(50).min(100);
            let offset = (page - 1).saturating_mul(size);
            let value = match self {
                Self::Faults => {
                    let filter = FaultFilter {
                        status: FaultStatus::parse(str_of(input, "status")),
                        mine: input["mine"].as_bool().unwrap_or(false),
                        search: input["search"].as_str().map(str::to_owned),
                        limit: size,
                        offset,
                    };
                    let found = owner
                        .list_faults_on(connection, scope, &[company], &filter)
                        .await
                        .map_err(refuse)?;
                    json!({"faults": found.faults.iter().map(fault_json).collect::<Vec<_>>(), "total": found.total})
                }
                Self::Fault => fault_json(
                    &owner
                        .get_fault_on(connection, scope, company, id(input, "fault_id")?)
                        .await
                        .map_err(refuse)?,
                ),
                Self::Technicians => {
                    let found = owner
                        .list_fault_technicians_on(connection, scope, company)
                        .await
                        .map_err(refuse)?;
                    json!(found
                        .iter()
                        .map(|row| json!({"resource_id": row.resource_id, "technician_user_id": row.user_id}))
                        .collect::<Vec<_>>())
                }
                Self::Sensors => {
                    let found = owner
                        .list_fault_sensors_on(connection, scope, company)
                        .await
                        .map_err(refuse)?;
                    json!(found.iter().map(sensor_json).collect::<Vec<_>>())
                }
                Self::Signals => {
                    let found = owner
                        .list_fault_signals_on(connection, scope, company, size, offset)
                        .await
                        .map_err(refuse)?;
                    json!({"signals": found.signals.iter().map(signal_json).collect::<Vec<_>>(), "total": found.total})
                }
            };
            Ok(value.into())
        })
    }
}

enum Write {
    Report,
    Fix,
    Reopen,
    Assign,
    SetTechnician,
    CreateSensor,
    UpdateSensor,
}

impl Write {
    async fn execute(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        input: &Value,
        review: bool,
    ) -> Result<Value> {
        let owner = owner()?;
        let company = id(input, "company_id")?;
        let version = || id(input, "version");
        let (summary, mut record) = match self {
            Self::Report => {
                let new = NewFault {
                    resource_id: id(input, "resource_id")?,
                    description: str_of(input, "description").to_owned(),
                    request_id: str_of(input, "request_id").to_owned(),
                };
                let fault = owner
                    .report_fault_on(tx, scope, company, &new)
                    .await
                    .map_err(refuse)?;
                ("Report a fault", fault_json(&fault))
            }
            Self::Fix => {
                let fault = owner
                    .fix_fault_on(
                        tx,
                        scope,
                        company,
                        id(input, "fault_id")?,
                        version()?,
                        str_of(input, "note"),
                    )
                    .await
                    .map_err(refuse)?;
                ("Mark a fault fixed", fault_json(&fault))
            }
            Self::Reopen => {
                let fault = owner
                    .reopen_fault_on(tx, scope, company, id(input, "fault_id")?, version()?)
                    .await
                    .map_err(refuse)?;
                ("Reopen a fault", fault_json(&fault))
            }
            Self::Assign => {
                let assignment = owner
                    .assign_fault_on(
                        tx,
                        scope,
                        company,
                        id(input, "fault_id")?,
                        version()?,
                        opt_id(input, "technician_user_id")?,
                    )
                    .await
                    .map_err(refuse)?;
                let mut record = fault_json(&assignment.fault);
                record["kept_for_resource"] = json!(assignment.remembered);
                ("Set a fault's technician", record)
            }
            Self::SetTechnician => {
                let resource = id(input, "resource_id")?;
                let technician = opt_id(input, "technician_user_id")?;
                owner
                    .set_fault_technician_on(tx, scope, company, resource, technician)
                    .await
                    .map_err(refuse)?;
                (
                    "Set a resource's technician",
                    json!({"resource_id": resource, "technician_user_id": technician}),
                )
            }
            Self::CreateSensor => {
                let (sensor, key) = owner
                    .create_fault_sensor_on(tx, scope, company, str_of(input, "name"))
                    .await
                    .map_err(refuse)?;
                let mut record = sensor_json(&sensor);
                // A rolled-back preview has no key worth showing.
                if !review {
                    record["key"] = json!(key);
                }
                ("Connect a sensor", record)
            }
            Self::UpdateSensor => {
                let sensor = id(input, "sensor_id")?;
                let active = input["active"]
                    .as_bool()
                    .ok_or_else(|| bilibi_agent_api::invalid("active", "must be true or false"))?;
                owner
                    .set_fault_sensor_active_on(tx, scope, company, sensor, active)
                    .await
                    .map_err(refuse)?;
                (
                    if active {
                        "Switch a sensor on"
                    } else {
                        "Switch a sensor off"
                    },
                    json!({"id": sensor, "active": active}),
                )
            }
        };
        if review && matches!(self, Self::Report | Self::CreateSensor) {
            if let Some(object) = record.as_object_mut() {
                object.remove("id");
            }
        }
        Ok(json!({"summary": summary, "record": record}))
    }
}

impl WriteHandler for Write {
    fn owner(&self) -> &'static str {
        "factory/production_execution"
    }
    fn audit_as_operation(&self) -> bool {
        true
    }
    fn preview<'a>(
        &'a self,
        _client: &'a dyn OperationClient,
        _scope: &'a Scope,
        _input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async { Err(bilibi_agent_api::Error::ChannelNotAllowed) })
    }
    fn simulates_preview(&self) -> bool {
        true
    }
    fn simulate_preview<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move { Ok(self.execute(tx, scope, input, true).await?.into()) })
    }
    fn commit<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            Ok(Output::Data(Data::from(
                self.execute(tx, scope, input, false).await?,
            )))
        })
    }
}

fn object(required: &[&str], properties: Value) -> Value {
    json!({"type":"object","additionalProperties":false,"required":required,"properties":properties})
}
fn ident() -> Value {
    json!({"type":"integer","minimum":1})
}
fn technician() -> Value {
    json!({"type":"integer","minimum":1,"nullable":true,"description":"The technician's account ID, or null for none."})
}
fn page() -> Value {
    json!({"type":"integer","minimum":1})
}
fn page_size() -> Value {
    json!({"type":"integer","minimum":1,"maximum":100})
}

fn faults_input() -> Value {
    object(
        &["company_id"],
        json!({"company_id":ident(),"status":{"type":"string","enum":["open","fixed","all"]},"mine":{"type":"boolean","description":"Only faults the caller is to fix."},"search":{"type":"string","maxLength":200},"page":page(),"page_size":page_size()}),
    )
}
fn fault_input() -> Value {
    object(
        &["company_id", "fault_id"],
        json!({"company_id":ident(),"fault_id":ident()}),
    )
}
fn company_input() -> Value {
    object(&["company_id"], json!({"company_id":ident()}))
}
fn signals_input() -> Value {
    object(
        &["company_id"],
        json!({"company_id":ident(),"page":page(),"page_size":page_size()}),
    )
}
fn report_input() -> Value {
    object(
        &["company_id", "resource_id", "request_id"],
        json!({"company_id":ident(),"resource_id":ident(),"description":{"type":"string","maxLength":2000,"title":"What is wrong"},"request_id":{"type":"string","maxLength":240,"description":"Any new value; repeating it returns the first fault."}}),
    )
}
fn fix_input() -> Value {
    object(
        &["company_id", "fault_id", "version"],
        json!({"company_id":ident(),"fault_id":ident(),"version":ident(),"note":{"type":"string","maxLength":2000,"title":"What was done"}}),
    )
}
fn reopen_input() -> Value {
    object(
        &["company_id", "fault_id", "version"],
        json!({"company_id":ident(),"fault_id":ident(),"version":ident()}),
    )
}
fn assign_input() -> Value {
    object(
        &["company_id", "fault_id", "version", "technician_user_id"],
        json!({"company_id":ident(),"fault_id":ident(),"version":ident(),"technician_user_id":technician()}),
    )
}
fn set_technician_input() -> Value {
    object(
        &["company_id", "resource_id", "technician_user_id"],
        json!({"company_id":ident(),"resource_id":ident(),"technician_user_id":technician()}),
    )
}
fn create_sensor_input() -> Value {
    object(
        &["company_id", "name"],
        json!({"company_id":ident(),"name":{"type":"string","maxLength":128}}),
    )
}
fn update_sensor_input() -> Value {
    object(
        &["company_id", "sensor_id", "active"],
        json!({"company_id":ident(),"sensor_id":ident(),"active":{"type":"boolean"}}),
    )
}

fn read_output() -> Value {
    json!({"type":"object","description":"Records visible to the caller in this company."})
}
fn list_output() -> Value {
    json!({"type":"array","items":{"type":"object"},"description":"Records visible to the caller in this company."})
}
fn saved_output() -> Value {
    json!({"type":"object","description":"A summary and the saved record. A review omits the ID assigned at commit."})
}
fn secret_output() -> Value {
    json!({"type":"object","x-one-time-secret":true,"description":"The commit returns the sensor's key once; it is never shown again."})
}

macro_rules! read {
    ($key:literal, $title:literal, $summary:literal, $capability:expr, $input:ident, $output:ident, $which:ident) => {
        Operation {
            key: $key,
            title: $title,
            summary: $summary,
            keywords: &["machine fault", "line stopped", "breakdown"],
            capability: $capability,
            input: $input,
            output: $output,
            handler: Handler::Read(&Read::$which),
            channels: Channels::Every,
            step_up: &[],
        }
    };
}
macro_rules! write {
    ($key:literal, $title:literal, $summary:literal, $keywords:expr, $capability:expr, $input:ident, $output:ident, $which:ident) => {
        Operation {
            key: $key,
            title: $title,
            summary: $summary,
            keywords: $keywords,
            capability: $capability,
            input: $input,
            output: $output,
            handler: Handler::SafeWrite(&Write::$which),
            channels: Channels::Every,
            step_up: &[],
        }
    };
}

inventory::submit! { Contribution::new(DEFINITIONS, "factory/production_execution.faults", Provenance { module: "factory/production_execution", source: file!(), line: line!() }, &Definitions {
    operations: &[
        read!("factory.production_execution.fault.list", "List line faults", "Faults of a company, open ones first. Open only unless status says otherwise.", FLOOR_VIEW, faults_input, read_output, Faults),
        read!("factory.production_execution.fault.get", "Read a line fault", "One fault with its technician and version.", FLOOR_VIEW, fault_input, read_output, Fault),
        read!("factory.production_execution.fault_technician.list", "List fault technicians", "Who is told when each resource stops.", FLOOR_VIEW, company_input, list_output, Technicians),
        read!("factory.production_execution.fault_sensor.list", "List fault sensors", "Sensors connected to report faults, without their keys.", FLOOR_VIEW, company_input, list_output, Sensors),
        read!("factory.production_execution.fault_signal.list", "List sensor signals", "Everything connected sensors sent, newest first, with what each one did.", FLOOR_VIEW, signals_input, read_output, Signals),
        write!("factory.production_execution.fault.report", "Report a line fault", "Record that a resource has stopped. Its technician is alerted.", &["report a breakdown", "machine has stopped", "line is down"], FAULT_RECORD, report_input, saved_output, Report),
        write!("factory.production_execution.fault.fix", "Mark a line fault fixed", "Close an open fault, optionally saying what was done.", &["close a breakdown", "machine is fixed"], FAULT_RECORD, fix_input, saved_output, Fix),
        write!("factory.production_execution.fault.reopen", "Reopen a line fault", "Open a fixed fault again and alert its technician.", &["not fixed after all"], FAULT_RECORD, reopen_input, saved_output, Reopen),
        write!("factory.production_execution.fault.assign", "Set a fault's technician", "Choose who fixes one fault and alert them.", &["send a technician", "assign the repair"], FAULT_RECORD, assign_input, saved_output, Assign),
        write!("factory.production_execution.fault_technician.set", "Set a resource's technician", "Choose who is told when a resource stops. Its open faults without a technician go to them.", &["who fixes this machine"], MANAGE, set_technician_input, saved_output, SetTechnician),
        write!("factory.production_execution.fault_sensor.create", "Connect a fault sensor", "Make the key a sensor uses to report faults. The key is returned once.", &["connect a sensor", "machine reports faults itself"], MANAGE, create_sensor_input, secret_output, CreateSensor),
        write!("factory.production_execution.fault_sensor.update", "Switch a fault sensor on or off", "A sensor switched off has its key refused.", &["disconnect a sensor"], MANAGE, update_sensor_input, saved_output, UpdateSensor),
    ],
    guides: &[Guide {
        key: "factory.production_execution.faults",
        title: "Line faults",
        summary: "Stopped resources, who fixes them, and the sensors that report them.",
        keywords: &["fault", "breakdown", "technician", "sensor"],
        capability: FLOOR_VIEW,
        body: "A fault is a resource that has stopped. fault.report records one and alerts the resource's technician (fault_technician.set), or the production managers while there is none. fault.list shows open faults; fault.assign, fault.fix and fault.reopen take the version fault.get returns. Resource IDs come from factory.product_definition.resource.list. A sensor sends POST to /webhooks/factory-line-fault on the tenant's public site with its key from fault_sensor.create as a bearer credential and a JSON body: resource (the resource code, required), state (fault, the default, or clear), message, and id (the sender's own event ID; a repeat changes nothing). While a fault is open for that resource another signal adds no second fault and no second alert. clear closes only faults a sensor opened. An unknown code still opens a fault and alerts the managers. Everything a sensor sends is in fault_signal.list.",
    }],
}) }
