//! Reviewed safe writes for shop-floor capture and its configuration.
//! Each calls the same owner function the public facade calls, on the plan's
//! transaction.
use crate::{
    agent_operations::{id, owner, refuse},
    capture::{self, Table},
    contributions::{
        FLOOR_VIEW, LABOUR_MANAGE, LABOUR_RECORD, MANAGE, MEASUREMENT_CORRECT, MEASUREMENT_RECORD,
        VIEW, WASTAGE_CORRECT, WASTAGE_RECORD,
    },
    labour::LabourWrite,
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
use std::{future::Future, pin::Pin};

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
    ClockIn(&'static str),
    ClockOut(&'static str),
    LabourRecord(&'static str),
    LabourCorrect,
    ReasonCreate,
    ReasonUpdate,
    RoleCreate,
    RoleUpdate,
    TypeCreate,
    TypeUpdate,
}
impl Write {
    fn table(&self) -> Table {
        match self {
            Self::WastageRecord | Self::WastageCorrect => Table::Wastage,
            Self::MeasurementRecord | Self::MeasurementCorrect => Table::Measurements,
            Self::ClockIn(_) | Self::ClockOut(_) | Self::LabourRecord(_) | Self::LabourCorrect => {
                Table::Labour
            }
            Self::ReasonCreate | Self::ReasonUpdate => Table::Reasons,
            Self::RoleCreate | Self::RoleUpdate => Table::Roles,
            Self::TypeCreate | Self::TypeUpdate => Table::Types,
        }
    }
    async fn execute(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        input: &Value,
        review: bool,
    ) -> Result<Value> {
        let pe = owner()?;
        let company = id(input, "company_id")?;
        let schema = match self {
            Self::MeasurementRecord => Some(measurement_record_input()),
            Self::MeasurementCorrect => Some(measurement_correct_input()),
            _ => None,
        };
        if let Some(schema) = schema {
            let fields = input
                .as_object()
                .ok_or_else(|| bilibi_agent_api::invalid("request", "must be an object"))?;
            for key in fields.keys() {
                if key != "value" && schema["properties"].get(key).is_none() {
                    return Err(bilibi_agent_api::invalid(
                        key,
                        "is not a field of this operation",
                    ));
                }
            }
        }
        let (summary, (record, created)) = match self {
            Self::WastageRecord => (
                "Record wastage",
                pe.wastage_on(tx, scope, company, id(input, "execution_id")?, None, input)
                    .await
                    .map_err(refuse)?,
            ),
            Self::WastageCorrect => {
                let record = id(input, "wastage_id")?;
                (
                    "Correct wastage",
                    pe.wastage_on(tx, scope, company, record, Some(record), input)
                        .await
                        .map_err(refuse)?,
                )
            }
            Self::MeasurementRecord => (
                "Record a measurement",
                pe.measurement_on(tx, scope, company, id(input, "execution_id")?, None, input)
                    .await
                    .map_err(refuse)?,
            ),
            Self::MeasurementCorrect => {
                let record = id(input, "measurement_id")?;
                (
                    "Correct a measurement",
                    pe.measurement_on(tx, scope, company, record, Some(record), input)
                        .await
                        .map_err(refuse)?,
                )
            }
            Self::ClockIn(capability) => (
                "Clock in",
                pe.labour_on(
                    tx,
                    scope,
                    company,
                    id(input, "order_id")?,
                    LabourWrite::ClockIn(Some(capability)),
                    input,
                )
                .await
                .map_err(refuse)?,
            ),
            Self::ClockOut(capability) => (
                "Clock out",
                pe.clock_out_on(tx, scope, company, id(input, "entry_id")?, Some(capability))
                    .await
                    .map(|(record, _)| (record, false))
                    .map_err(refuse)?,
            ),
            Self::LabourRecord(capability) => (
                "Record labour",
                pe.labour_on(
                    tx,
                    scope,
                    company,
                    id(input, "order_id")?,
                    LabourWrite::Record(Some(capability)),
                    input,
                )
                .await
                .map_err(refuse)?,
            ),
            Self::LabourCorrect => {
                let entry = id(input, "entry_id")?;
                (
                    "Correct labour",
                    pe.labour_on(tx, scope, company, entry, LabourWrite::Correct, input)
                        .await
                        .map_err(refuse)?,
                )
            }
            Self::ReasonCreate => (
                "Create a wastage reason",
                pe.save_code_on(tx, scope, company, Table::Reasons, None, input)
                    .await
                    .map(|record| (record, true))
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
                .map(|record| (record, false))
                .map_err(refuse)?,
            ),
            Self::RoleCreate => (
                "Create a labour role",
                pe.save_code_on(tx, scope, company, Table::Roles, None, input)
                    .await
                    .map(|record| (record, true))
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
                .map(|record| (record, false))
                .map_err(refuse)?,
            ),
            Self::TypeCreate => (
                "Create a measurement type",
                pe.save_code_on(tx, scope, company, Table::Types, None, input)
                    .await
                    .map(|record| (record, true))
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
                .map(|record| (record, false))
                .map_err(refuse)?,
            ),
        };
        let view = match self {
            Self::ReasonCreate
            | Self::ReasonUpdate
            | Self::RoleCreate
            | Self::RoleUpdate
            | Self::TypeCreate
            | Self::TypeUpdate => VIEW,
            _ => FLOOR_VIEW,
        };
        let mut record = reviewed(record, review && created);
        if bilibi_company::authorize_work_target(tx.sql(), scope, company, view)
            .await
            .is_err()
        {
            record
                .as_object_mut()
                .expect("record object")
                .retain(|key, _| {
                    matches!(
                        key.as_str(),
                        "id" | "corrects_id" | "inventory_transaction_id"
                    )
                });
        } else {
            let fields = table_fields(self.table());
            record
                .as_object_mut()
                .expect("record object")
                .retain(|key, _| {
                    fields.contains(&key.as_str())
                        || matches!(key.as_str(), "corrects_id" | "inventory_transaction_id")
                });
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
    fn check_review_draft<'a>(
        &'a self,
        _client: &'a dyn OperationClient,
        _scope: &'a Scope,
        _input: &'a Value,
        review_schema: &'a mut Value,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>> {
        if matches!(self, Self::MeasurementRecord | Self::MeasurementCorrect)
            && review_schema["properties"].get("value").is_none()
        {
            // The operation accepts typed values. Use one text control for drafts
            // so reviewers can also fill a missing value or change the measurement type.
            review_schema["properties"]["value"] = json!({
                "type": "string",
                "description": "For a yes/no measurement, enter true or false."
            });
            review_schema["required"]
                .as_array_mut()
                .expect("measurement schema declares required fields")
                .push(json!("value"));
        }
        Box::pin(async { Ok(()) })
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
    json!({"type":"object","additionalProperties":false,"required":required,"properties":properties})
}
fn ident() -> Value {
    json!({"type":"integer","minimum":1})
}
fn text() -> Value {
    json!({"type":"string"})
}
fn nullable_id() -> Value {
    json!({"type":"integer","minimum":1,"nullable":true})
}
fn saved_output() -> Value {
    json!({"type":"object","description":"The write outcome and record IDs. Record details require the corresponding view grant. A review omits IDs assigned at commit."})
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
        json!({"company_id":ident(),"execution_id":ident(),"request_id":text(),"reason_id":ident(),"item_id":ident(),"location_id":nullable_id(),"identity_id":nullable_id(),"source_entry_id":nullable_id(),"quantity":text(),"observation":{"type":"string"},"note":text(),"occurred_at":{"type":"string","nullable":true,"description":"When the wastage happened, as a date-time with offset, not before the run started. Omit it for now."}}),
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
        json!({"company_id":ident(),"wastage_id":ident(),"request_id":text(),"quantity":text(),"extended_cost":text(),"reason_id":nullable_id(),"note":text(),"correction_reason":text()}),
    )
}
fn measurement_record_input() -> Value {
    let mut schema = object(
        &[
            "company_id",
            "execution_id",
            "request_id",
            "measurement_type_id",
        ],
        json!({"company_id":ident(),"execution_id":ident(),"request_id":text(),"measurement_type_id":ident(),"identity_id":nullable_id(),"note":text()}),
    );
    schema["additionalProperties"] = json!(true);
    schema["description"] =
        json!("Include value as a decimal string for decimal types, or an integer, a boolean, or text when the measurement type says so.");
    schema
}
fn measurement_correct_input() -> Value {
    let mut schema = object(
        &[
            "company_id",
            "measurement_id",
            "request_id",
            "correction_reason",
        ],
        json!({"company_id":ident(),"measurement_id":ident(),"request_id":text(),"note":text(),"correction_reason":text()}),
    );
    schema["additionalProperties"] = json!(true);
    schema["description"] =
        json!("Include value as a decimal string for decimal types, or an integer, a boolean, or text when the measurement type says so.");
    schema
}
fn clock_in_input() -> Value {
    object(
        &["company_id", "order_id", "request_id", "role_id"],
        json!({"company_id":ident(),"order_id":ident(),"request_id":text(),"role_id":ident(),"execution_id":nullable_id()}),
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
        json!({"company_id":ident(),"order_id":ident(),"request_id":text(),"role_id":ident(),"worker_user_id":ident(),"execution_id":nullable_id()}),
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
        json!({"company_id":ident(),"order_id":ident(),"request_id":text(),"role_id":nullable_id(),"execution_id":nullable_id(),"started_at":text(),"stopped_at":text(),"note":text()}),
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
        json!({"company_id":ident(),"entry_id":ident(),"request_id":text(),"role_id":nullable_id(),"started_at":text(),"stopped_at":{"type":"string","nullable":true},"correction_reason":text()}),
    )
}
fn reason_create_input() -> Value {
    object(
        &["company_id", "code", "label"],
        json!({"company_id":ident(),"code":text(),"label":text()}),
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
        json!({"company_id":ident(),"code":text(),"label":text()}),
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
        json!({"company_id":ident(),"code":text(),"label":text(),"value_type":text(),"unit":{"type":"string","nullable":true},"minimum":text(),"maximum":text(),"target":text()}),
    )
}
fn type_update_input() -> Value {
    object(
        &["company_id", "measurement_type_id"],
        json!({"company_id":ident(),"measurement_type_id":ident(),"label":text(),"minimum":text(),"maximum":text(),"target":text(),"active":{"type":"boolean"}}),
    )
}

fn table_fields(table: Table) -> &'static [&'static str] {
    match table {
        Table::Labour => &[
            "id",
            "worker_user_id",
            "role_id",
            "execution_id",
            "started_at",
            "stopped_at",
            "seconds",
            "correction_reason",
        ],
        Table::Wastage => &[
            "id",
            "item_id",
            "identity_id",
            "quantity",
            "reason_id",
            "occurred_at",
            "note",
            "correction_reason",
        ],
        Table::Measurements => &[
            "id",
            "measurement_type_id",
            "identity_id",
            "value",
            "unit",
            "minimum",
            "target",
            "maximum",
            "measured_at",
            "out_of_range",
            "correction_reason",
        ],
        Table::Reasons | Table::Roles => &["id", "code", "label", "active"],
        Table::Types => &[
            "id",
            "code",
            "label",
            "active",
            "value_type",
            "unit",
            "minimum",
            "target",
            "maximum",
        ],
    }
}

struct Read(Table);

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
            let conn = client.sql_client().await?;
            let company = id(input, "company_id")?;
            let parent = match self.0 {
                Table::Wastage | Table::Measurements => Some(id(input, "execution_id")?),
                Table::Labour => Some(id(input, "order_id")?),
                _ => None,
            };
            let fields = table_fields(self.0);
            let mut rows = capture::list(conn, scope, company, self.0, parent, None)
                .await
                .map_err(refuse)?;
            rows.retain(|row| row["corrected_by_id"].is_null());
            for row in &mut rows {
                row.as_object_mut()
                    .expect("capture row is an object")
                    .retain(|field, _| fields.contains(&field.as_str()));
            }
            Ok(json!(rows).into())
        })
    }
}

fn company_input() -> Value {
    object(&["company_id"], json!({"company_id":ident()}))
}

fn wastage_report_input() -> Value {
    object(
        &["company_id", "from", "to"],
        json!({"company_id":ident(),"from":text(),"to":text(),"reason_id":nullable_id()}),
    )
}

/// Wastage across a company's runs, grouped by reason, item and native unit.
struct WastageReport;

impl ReadHandler for WastageReport {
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
            let conn = client.sql_client().await?;
            let company = id(input, "company_id")?;
            let from = crate::agent_operations::time(input, "from")?;
            let to = crate::agent_operations::time(input, "to")?;
            let reason = match input.get("reason_id") {
                None | Some(Value::Null) => None,
                _ => Some(id(input, "reason_id")?),
            };
            let rows = owner()?
                .wastage_report_on(conn, scope, company, from, to, reason)
                .await
                .map_err(refuse)?;
            Ok(json!(rows).into())
        })
    }
}

fn run_input() -> Value {
    object(
        &["company_id", "execution_id"],
        json!({"company_id":ident(),"execution_id":ident()}),
    )
}

fn order_input() -> Value {
    object(
        &["company_id", "order_id"],
        json!({"company_id":ident(),"order_id":ident()}),
    )
}

fn list_output() -> Value {
    json!({"type":"array","items":{"type":"object"},"description":"Records visible to the caller in this company."})
}

macro_rules! read {
    ($key:literal, $title:literal, $capability:expr, $input:ident, $table:ident) => {
        Operation {
            key: $key,
            title: $title,
            summary: $title,
            keywords: &["production", "capture", "factory"],
            capability: $capability,
            input: $input,
            output: list_output,
            handler: Handler::Read(&Read(Table::$table)),
            channels: Channels::Every,
            step_up: &[],
        }
    };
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
        read!("factory.production_execution.wastage.list", "List wastage on a run", FLOOR_VIEW, run_input, Wastage),
        Operation {
            key: "factory.production_execution.wastage.report",
            title: "Wastage report",
            summary: "Total wastage by reason, item and native unit over a date range.",
            keywords: &["wastage", "report", "factory"],
            capability: FLOOR_VIEW,
            input: wastage_report_input,
            output: list_output,
            handler: Handler::Read(&WastageReport),
            channels: Channels::Every,
            step_up: &[],
        },
        read!("factory.production_execution.measurement.list", "List measurements on a run", FLOOR_VIEW, run_input, Measurements),
        read!("factory.production_execution.labour.list", "List labour on an order", FLOOR_VIEW, order_input, Labour),
        read!("factory.production_execution.wastage_reason.list", "List wastage reasons", VIEW, company_input, Reasons),
        read!("factory.production_execution.labour_role.list", "List labour roles", VIEW, company_input, Roles),
        read!("factory.production_execution.measurement_type.list", "List measurement types", VIEW, company_input, Types),
        write!("factory.production_execution.wastage.record", "Record wastage", "Record scrapped material on a run. The quantity posts with the capture in one write.", WASTAGE_RECORD, wastage_record_input, Write::WastageRecord),
        write!("factory.production_execution.wastage.correct", "Correct wastage", "Replace a wastage record. The quantity difference posts as a correction.", WASTAGE_CORRECT, wastage_correct_input, Write::WastageCorrect),
        write!("factory.production_execution.measurement.record", "Record a measurement", "Record an observed value on a run. Send value as a decimal string for decimal types, or an integer, a boolean, or text matching the measurement type. A value outside the type's limits is flagged, not refused.", MEASUREMENT_RECORD, measurement_record_input, Write::MeasurementRecord),
        write!("factory.production_execution.measurement.correct", "Correct a measurement", "Replace a measurement. Send value the same way as a new record. The type, unit and limits stay as first recorded.", MEASUREMENT_CORRECT, measurement_correct_input, Write::MeasurementCorrect),
        write!("factory.production_execution.labour.clock_in", "Clock in", "Open a labour entry for yourself.", LABOUR_RECORD, clock_in_input, Write::ClockIn(LABOUR_RECORD)),
        write!("factory.production_execution.labour.clock_in_for", "Clock someone in", "Open a labour entry for another worker.", LABOUR_MANAGE, clock_in_for_input, Write::ClockIn(LABOUR_MANAGE)),
        write!("factory.production_execution.labour.clock_out", "Clock out", "Close your own open labour entry.", LABOUR_RECORD, clock_out_input, Write::ClockOut(LABOUR_RECORD)),
        write!("factory.production_execution.labour.clock_out_for", "Clock someone out", "Close another worker's open labour entry.", LABOUR_MANAGE, clock_out_input, Write::ClockOut(LABOUR_MANAGE)),
        write!("factory.production_execution.labour.record", "Record labour", "Record a finished labour interval for yourself. Also requires labour.manage.", LABOUR_RECORD, labour_record_input, Write::LabourRecord(LABOUR_RECORD)),
        write!("factory.production_execution.labour.record_for", "Record labour for someone", "Record a finished labour interval for another worker.", LABOUR_MANAGE, labour_record_for_input, Write::LabourRecord(LABOUR_MANAGE)),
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
        body: "These writes are the shop floor and its settings: wastage.record and wastage.correct; measurement.record and measurement.correct; labour.clock_in, clock_in_for, clock_out, clock_out_for, record, record_for and correct; wastage_reason, labour_role and measurement_type create and update. Each names company_id. A review runs the real write and rolls it back. Clock in and out for yourself with floor.view and labour.record. Use the _for operations to clock another worker with labour.manage. Those operations refuse your own user ID. Recording your own finished interval requires labour.manage and labour.record. Recording a finished interval for another worker or correcting labour requires labour.manage. Use wastage.list, measurement.list, labour.list, wastage_reason.list, labour_role.list, and measurement_type.list to find existing records before a write that takes an ID. wastage.report totals wastage across runs for a half-open date range [from, to), optionally one reason, grouping by reason, item and native unit and counting only the latest row of each correction chain. Repeating an identical request_id returns the recorded row even if the reason, role, or measurement type has since been deactivated. A direct facade retry rolls back the no-write transaction. A shared plan can still log an action without creating another capture. No operation asks for a step-up code. Quantities are exact decimal strings.",
    }],
}) }
