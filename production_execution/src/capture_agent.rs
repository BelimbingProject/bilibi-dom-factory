//! Reviewed safe writes for shop-floor capture and its configuration.
//! Each calls the same owner function the public facade calls, on the plan's
//! transaction.
use crate::{
    agent_operations::{id, owner, refuse},
    capture::Table,
    contributions::{
        FLOOR_VIEW, LABOUR_MANAGE, LABOUR_RECORD, MANAGE, MEASUREMENT_CORRECT, MEASUREMENT_RECORD,
        WASTAGE_CORRECT, WASTAGE_RECORD,
    },
};
use bilibi_agent_api::{
    json::{Data, Output},
    Channels, Definitions, Guide, Handler, Operation, OperationFuture, WriteHandler, DEFINITIONS,
};
use bilibi_database::MutationTransaction;
use bilibi_module_registry::{Contribution, Provenance};
use bilibi_tenancy::Scope;
use serde_json::{json, Value};

type Refusal = bilibi_agent_api::Error;
type Result<T> = std::result::Result<T, Refusal>;

fn reviewed(mut record: Value, review: bool) -> Value {
    if review {
        if let Some(object) = record.as_object_mut() {
            object.remove("id");
            object.remove("inventory_transaction_id");
        }
    }
    record
}

enum Write {
    WastageRecord,
    WastageCorrect,
    MeasurementRecord,
    MeasurementCorrect,
    ClockIn,
    ClockOut,
    LabourRecord,
    LabourCorrect,
    ReasonCreate,
    ReasonUpdate,
    RoleCreate,
    RoleUpdate,
    TypeCreate,
    TypeUpdate,
}
impl Write {
    async fn execute(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        input: &Value,
        review: bool,
    ) -> Result<Value> {
        let pe = owner()?;
        let company = id(input, "company_id")?;
        let (summary, record) = match self {
            Self::WastageRecord => (
                "Record wastage",
                pe.wastage_on(tx, scope, company, id(input, "execution_id")?, None, input)
                    .await
                    .map_err(refuse)?
                    .0,
            ),
            Self::WastageCorrect => {
                let record = id(input, "wastage_id")?;
                (
                    "Correct wastage",
                    pe.wastage_on(tx, scope, company, record, Some(record), input)
                        .await
                        .map_err(refuse)?
                        .0,
                )
            }
            Self::MeasurementRecord => (
                "Record a measurement",
                pe.measurement_on(tx, scope, company, id(input, "execution_id")?, None, input)
                    .await
                    .map_err(refuse)?
                    .0,
            ),
            Self::MeasurementCorrect => {
                let record = id(input, "measurement_id")?;
                (
                    "Correct a measurement",
                    pe.measurement_on(tx, scope, company, record, Some(record), input)
                        .await
                        .map_err(refuse)?
                        .0,
                )
            }
            Self::ClockIn => (
                "Clock in",
                pe.labour_on(
                    tx,
                    scope,
                    company,
                    id(input, "order_id")?,
                    None,
                    true,
                    input,
                )
                .await
                .map_err(refuse)?
                .0,
            ),
            Self::ClockOut => (
                "Clock out",
                pe.clock_out_on(tx, scope, company, id(input, "entry_id")?)
                    .await
                    .map_err(refuse)?
                    .0,
            ),
            Self::LabourRecord => (
                "Record labour",
                pe.labour_on(
                    tx,
                    scope,
                    company,
                    id(input, "order_id")?,
                    None,
                    false,
                    input,
                )
                .await
                .map_err(refuse)?
                .0,
            ),
            Self::LabourCorrect => {
                let entry = id(input, "entry_id")?;
                (
                    "Correct labour",
                    pe.labour_on(tx, scope, company, entry, Some(entry), false, input)
                        .await
                        .map_err(refuse)?
                        .0,
                )
            }
            Self::ReasonCreate => (
                "Create a wastage reason",
                pe.save_code_on(tx, scope, company, Table::Reasons, None, input)
                    .await
                    .map_err(refuse)?,
            ),
            Self::ReasonUpdate => (
                "Update a wastage reason",
                pe.save_code_on(
                    tx,
                    scope,
                    company,
                    Table::Reasons,
                    Some(id(input, "reason_id")?),
                    input,
                )
                .await
                .map_err(refuse)?,
            ),
            Self::RoleCreate => (
                "Create a labour role",
                pe.save_code_on(tx, scope, company, Table::Roles, None, input)
                    .await
                    .map_err(refuse)?,
            ),
            Self::RoleUpdate => (
                "Update a labour role",
                pe.save_code_on(
                    tx,
                    scope,
                    company,
                    Table::Roles,
                    Some(id(input, "role_id")?),
                    input,
                )
                .await
                .map_err(refuse)?,
            ),
            Self::TypeCreate => (
                "Create a measurement type",
                pe.save_code_on(tx, scope, company, Table::Types, None, input)
                    .await
                    .map_err(refuse)?,
            ),
            Self::TypeUpdate => (
                "Update a measurement type",
                pe.save_code_on(
                    tx,
                    scope,
                    company,
                    Table::Types,
                    Some(id(input, "measurement_type_id")?),
                    input,
                )
                .await
                .map_err(refuse)?,
            ),
        };
        Ok(json!({"summary": summary, "record": reviewed(record, review)}))
    }
}

impl WriteHandler for Write {
    fn owner(&self) -> &'static str {
        "factory/production_execution"
    }
    fn preview<'a>(
        &'a self,
        _client: &'a dyn bilibi_agent_api::OperationClient,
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
    json!({"type":"object","additionalProperties":true,"required":required,"properties":properties})
}
fn ident() -> Value {
    json!({"type":"integer","minimum":1})
}
fn text() -> Value {
    json!({"type":"string","maxLength":10000})
}
fn nullable_id() -> Value {
    json!({"type":"integer","minimum":1,"nullable":true})
}
fn saved_output() -> Value {
    json!({"type":"object","description":"The saved capture record. A review omits ids assigned at commit."})
}
fn wastage_record_input() -> Value {
    object(
        &[
            "company_id",
            "execution_id",
            "request_id",
            "reason_id",
            "item_id",
            "quantity",
            "observation",
        ],
        json!({"company_id":ident(),"execution_id":ident(),"request_id":text(),"reason_id":ident(),"item_id":ident(),"location_id":nullable_id(),"identity_id":nullable_id(),"quantity":text(),"observation":{"type":"string"},"note":text(),"occurred_at":text()}),
    )
}
fn wastage_correct_input() -> Value {
    object(
        &[
            "company_id",
            "wastage_id",
            "request_id",
            "quantity",
            "correction_reason",
        ],
        json!({"company_id":ident(),"wastage_id":ident(),"request_id":text(),"quantity":text(),"reason_id":nullable_id(),"note":text(),"correction_reason":text()}),
    )
}
fn measurement_record_input() -> Value {
    // `value` is string, number, or boolean, depending on the measurement type.
    // The schema language has no union, so the field stays off `properties` and
    // rides additionalProperties. The owner still requires a value of that type.
    object(
        &[
            "company_id",
            "execution_id",
            "request_id",
            "measurement_type_id",
        ],
        json!({"company_id":ident(),"execution_id":ident(),"request_id":text(),"measurement_type_id":ident(),"identity_id":nullable_id(),"note":text(),"measured_at":text()}),
    )
}
fn measurement_correct_input() -> Value {
    object(
        &[
            "company_id",
            "measurement_id",
            "request_id",
            "correction_reason",
        ],
        json!({"company_id":ident(),"measurement_id":ident(),"request_id":text(),"note":text(),"correction_reason":text()}),
    )
}
fn clock_in_input() -> Value {
    object(
        &["company_id", "order_id", "request_id", "role_id"],
        json!({"company_id":ident(),"order_id":ident(),"request_id":text(),"role_id":ident(),"worker_user_id":ident(),"execution_id":nullable_id(),"note":text()}),
    )
}
fn clock_in_for_input() -> Value {
    object(
        &[
            "company_id",
            "order_id",
            "request_id",
            "role_id",
            "worker_user_id",
        ],
        json!({"company_id":ident(),"order_id":ident(),"request_id":text(),"role_id":ident(),"worker_user_id":ident(),"execution_id":nullable_id(),"note":text()}),
    )
}
fn clock_out_input() -> Value {
    object(
        &["company_id", "entry_id"],
        json!({"company_id":ident(),"entry_id":ident()}),
    )
}
fn labour_record_input() -> Value {
    object(
        &[
            "company_id",
            "order_id",
            "request_id",
            "role_id",
            "started_at",
            "stopped_at",
        ],
        json!({"company_id":ident(),"order_id":ident(),"request_id":text(),"role_id":nullable_id(),"worker_user_id":ident(),"execution_id":nullable_id(),"started_at":text(),"stopped_at":text(),"note":text()}),
    )
}
fn labour_record_for_input() -> Value {
    object(
        &[
            "company_id",
            "order_id",
            "request_id",
            "role_id",
            "worker_user_id",
            "started_at",
            "stopped_at",
        ],
        json!({"company_id":ident(),"order_id":ident(),"request_id":text(),"role_id":nullable_id(),"worker_user_id":ident(),"execution_id":nullable_id(),"started_at":text(),"stopped_at":text(),"note":text()}),
    )
}
fn labour_correct_input() -> Value {
    object(
        &["company_id", "entry_id", "request_id", "correction_reason"],
        json!({"company_id":ident(),"entry_id":ident(),"request_id":text(),"role_id":nullable_id(),"execution_id":nullable_id(),"started_at":text(),"stopped_at":{"type":"string","nullable":true},"note":text(),"correction_reason":text()}),
    )
}
fn reason_create_input() -> Value {
    object(
        &["company_id", "code", "label"],
        json!({"company_id":ident(),"code":text(),"label":text(),"active":{"type":"boolean"}}),
    )
}
fn reason_update_input() -> Value {
    object(
        &["company_id", "reason_id"],
        json!({"company_id":ident(),"reason_id":ident(),"label":text(),"active":{"type":"boolean"}}),
    )
}
fn role_create_input() -> Value {
    object(
        &["company_id", "code", "label"],
        json!({"company_id":ident(),"code":text(),"label":text(),"active":{"type":"boolean"}}),
    )
}
fn role_update_input() -> Value {
    object(
        &["company_id", "role_id"],
        json!({"company_id":ident(),"role_id":ident(),"label":text(),"active":{"type":"boolean"}}),
    )
}
fn type_create_input() -> Value {
    object(
        &["company_id", "code", "label", "value_type"],
        json!({"company_id":ident(),"code":text(),"label":text(),"value_type":text(),"unit":{"type":"string","nullable":true},"active":{"type":"boolean"}}),
    )
}
fn type_update_input() -> Value {
    object(
        &["company_id", "measurement_type_id"],
        json!({"company_id":ident(),"measurement_type_id":ident(),"label":text(),"active":{"type":"boolean"}}),
    )
}

macro_rules! write {
    ($key:literal, $title:literal, $summary:literal, $capability:expr, $input:ident, $handler:expr) => {
        Operation {
            key: $key,
            title: $title,
            summary: $summary,
            keywords: &["production", "capture", "factory"],
            capability: $capability,
            input: $input,
            output: saved_output,
            handler: Handler::SafeWrite(&$handler),
            channels: Channels::Every,
            step_up: &[],
        }
    };
}

inventory::submit! { Contribution::new(DEFINITIONS, "factory/production_execution.capture", Provenance { module: "factory/production_execution", source: file!(), line: line!() }, &Definitions {
    operations: &[
        write!("factory.production_execution.wastage.record", "Record wastage", "Record scrapped material on a run. The quantity posts with the capture in one write.", WASTAGE_RECORD, wastage_record_input, Write::WastageRecord),
        write!("factory.production_execution.wastage.correct", "Correct wastage", "Replace a wastage record. The quantity difference posts as a correction.", WASTAGE_CORRECT, wastage_correct_input, Write::WastageCorrect),
        write!("factory.production_execution.measurement.record", "Record a measurement", "Record an observed value on a run. Send value as text, a number, or a boolean matching the type. A value outside the type's limits is flagged, not refused.", MEASUREMENT_RECORD, measurement_record_input, Write::MeasurementRecord),
        write!("factory.production_execution.measurement.correct", "Correct a measurement", "Replace a measurement. Send value the same way as a new record. The type, unit and limits stay as first recorded.", MEASUREMENT_CORRECT, measurement_correct_input, Write::MeasurementCorrect),
        write!("factory.production_execution.labour.clock_in", "Clock in", "Open a labour entry for yourself. Send worker_user_id only when it is you.", LABOUR_RECORD, clock_in_input, Write::ClockIn),
        write!("factory.production_execution.labour.clock_in_for", "Clock someone in", "Open a labour entry for a worker. An agent always uses this, not clock_in.", LABOUR_MANAGE, clock_in_for_input, Write::ClockIn),
        write!("factory.production_execution.labour.clock_out", "Clock out", "Close your own open labour entry.", LABOUR_RECORD, clock_out_input, Write::ClockOut),
        write!("factory.production_execution.labour.clock_out_for", "Clock someone out", "Close another worker's open labour entry. An agent always uses this, not clock_out.", LABOUR_MANAGE, clock_out_input, Write::ClockOut),
        write!("factory.production_execution.labour.record", "Record labour", "Record a finished labour interval for yourself.", LABOUR_RECORD, labour_record_input, Write::LabourRecord),
        write!("factory.production_execution.labour.record_for", "Record labour for someone", "Record a finished labour interval for a worker. An agent always uses this, not labour.record.", LABOUR_MANAGE, labour_record_for_input, Write::LabourRecord),
        write!("factory.production_execution.labour.correct", "Correct labour", "Replace a labour entry. A closed interval cannot overlap the worker's other time.", LABOUR_MANAGE, labour_correct_input, Write::LabourCorrect),
        write!("factory.production_execution.wastage_reason.create", "Create a wastage reason", "Add a reason an operator can give for scrapped material.", MANAGE, reason_create_input, Write::ReasonCreate),
        write!("factory.production_execution.wastage_reason.update", "Update a wastage reason", "Change a wastage reason's label or whether operators can still choose it. Send only the fields that change.", MANAGE, reason_update_input, Write::ReasonUpdate),
        write!("factory.production_execution.labour_role.create", "Create a labour role", "Add a role a person can clock in as.", MANAGE, role_create_input, Write::RoleCreate),
        write!("factory.production_execution.labour_role.update", "Update a labour role", "Change a labour role's label or whether people can still choose it. Send only the fields that change.", MANAGE, role_update_input, Write::RoleUpdate),
        write!("factory.production_execution.measurement_type.create", "Create a measurement type", "Define what operators measure, its value type, and any numeric limits.", MANAGE, type_create_input, Write::TypeCreate),
        write!("factory.production_execution.measurement_type.update", "Update a measurement type", "Change a measurement type's label, limits or whether operators can still choose it. The value type and unit stay.", MANAGE, type_update_input, Write::TypeUpdate),
    ],
    guides: &[Guide {
        key: "factory.production_execution.capture",
        title: "Shop-floor capture",
        summary: "Wastage, labour, measurements and the lists operators choose from.",
        keywords: &["wastage", "labour", "measurement", "clock", "capture"],
        capability: FLOOR_VIEW,
        body: "These writes are the shop floor and its settings: wastage.record and wastage.correct; measurement.record and measurement.correct; labour.clock_in, clock_in_for, clock_out, clock_out_for, record, record_for and correct; wastage_reason, labour_role and measurement_type create and update. Each names company_id. A review runs the real write and rolls it back. Clocking or recording your own labour uses labour.record; doing it for someone else, and every agent write, uses labour.manage. The owner checks that again inside the write. Repeating a request_id returns the recorded row. No operation asks for a step-up code. Quantities are exact decimal strings.",
    }],
}) }
