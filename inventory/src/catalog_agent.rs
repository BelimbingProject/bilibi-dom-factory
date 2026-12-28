//! Reviewed safe writes for the Inventory catalog: units, material types,
//! materials, conversions and item settings. Each calls the same private
//! code the facade calls, inside the plan's transaction, so the browser and
//! an agent share the capability check, the audit row and the refusal.
use crate::{
    accounting_events::InventoryRole,
    agent_operations::inventory,
    contributions::{CONFIGURATION_MANAGE, CONFIGURATION_VIEW},
    conversions, material_types, materials, settings, units, Error, ItemSettings, ItemUpdate,
    MaterialTypeUpdate, MaterialTyping, NewItem, NewMaterialType, NewUnit, PropertyDefinition,
};
use bilibi_agent_api::{
    json::{Data, Output},
    Channels, Definitions, Guide, Handler, Operation, OperationClient, OperationFuture,
    ReadHandler, WriteHandler, DEFINITIONS,
};
use bilibi_database::MutationTransaction;
use bilibi_module_registry::{Contribution, Provenance};
use bilibi_tenancy::Scope;
use rust_decimal::Decimal;
use serde_json::{json, Map, Value};
use std::str::FromStr;

type Refusal = bilibi_agent_api::Error;
type Result<T> = std::result::Result<T, Refusal>;

fn refuse(error: Error) -> Refusal {
    match error {
        Error::Access(error) => Refusal::Backend(error),
        other => bilibi_agent_api::invalid("request", other.to_string()),
    }
}
fn id(input: &Value, field: &str) -> Result<i64> {
    input[field]
        .as_i64()
        .filter(|value| *value > 0)
        .ok_or_else(|| bilibi_agent_api::invalid(field, "must be a positive integer"))
}
fn text(input: &Value, field: &str) -> String {
    input[field].as_str().unwrap_or_default().to_owned()
}
fn optional_text(input: &Value, field: &str) -> Option<String> {
    input[field].as_str().map(str::to_owned)
}
fn properties(input: &Value) -> Result<Map<String, Value>> {
    match input.get("properties") {
        None | Some(Value::Null) => Ok(Map::new()),
        Some(Value::Object(map)) => Ok(map.clone()),
        _ => Err(bilibi_agent_api::invalid(
            "properties",
            "Invalid properties",
        )),
    }
}
fn definitions(input: &Value) -> Result<Vec<PropertyDefinition>> {
    match input.get("property_definitions") {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(value) => serde_json::from_value(value.clone()).map_err(|_| {
            bilibi_agent_api::invalid("property_definitions", "Invalid property definitions")
        }),
    }
}
fn optional_inventory_role(input: &Value) -> Result<Option<InventoryRole>> {
    match input.get("inventory_role") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                Ok(None)
            } else {
                InventoryRole::parse(trimmed).map(Some).ok_or_else(|| {
                    bilibi_agent_api::invalid(
                        "inventory_role",
                        "must be raw_material, work_in_progress, or finished_goods",
                    )
                })
            }
        }
        _ => Err(bilibi_agent_api::invalid(
            "inventory_role",
            "must be raw_material, work_in_progress, or finished_goods",
        )),
    }
}
fn patch_inventory_role(input: &Value) -> Result<Option<Option<InventoryRole>>> {
    if input.get("inventory_role").is_none() {
        return Ok(None);
    }
    optional_inventory_role(input).map(Some)
}
fn optional_definitions(input: &Value) -> Result<Option<Vec<PropertyDefinition>>> {
    if input.get("property_definitions").is_none() {
        return Ok(None);
    }
    definitions(input).map(Some)
}
fn factor(input: &Value) -> Result<Decimal> {
    Decimal::from_str(text(input, "factor").trim()).map_err(|_| {
        refuse(Error::Invalid(vec![crate::FieldError {
            field: "factor",
            message: "is invalid".into(),
        }]))
    })
}
fn item_settings(input: &Value) -> Result<ItemSettings> {
    let statuses = match &input["statuses"] {
        Value::Null => None,
        Value::Array(rows) => Some(
            rows.iter()
                .map(|row| {
                    row.as_str().map(str::to_owned).ok_or_else(|| {
                        bilibi_agent_api::invalid("statuses", "Invalid material statuses")
                    })
                })
                .collect::<Result<Vec<_>>>()?,
        ),
        _ => {
            return Err(bilibi_agent_api::invalid(
                "statuses",
                "Invalid material statuses",
            ))
        }
    };
    let default_currency_code = match &input["default_currency_code"] {
        Value::Null => None,
        Value::String(code) => Some(code.clone()),
        _ => {
            return Err(bilibi_agent_api::invalid(
                "default_currency_code",
                "Invalid default currency",
            ))
        }
    };
    Ok(ItemSettings {
        statuses,
        default_currency_code,
    })
}
fn without_id(mut value: Value, review: bool) -> Value {
    if review {
        if let Some(object) = value.as_object_mut() {
            object.remove("id");
            object.remove("item_id");
        }
    }
    value
}

enum Write {
    UnitCreate,
    UnitRename,
    UnitRetire,
    TypeCreate,
    TypeUpdate,
    TypeRetire,
    MaterialCreate,
    MaterialUpdate,
    MaterialRetire,
    Conversion,
    Settings,
}
impl Write {
    async fn execute(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        input: &Value,
        review: bool,
    ) -> Result<Value> {
        let owner = inventory()?;
        let company = id(input, "company_id")?;
        let (summary, record) = match self {
            Self::UnitCreate => {
                let unit = units::create(
                    tx,
                    scope,
                    company,
                    &NewUnit {
                        code: text(input, "code"),
                        name: text(input, "name"),
                    },
                )
                .await
                .map_err(refuse)?;
                (
                    "Create a unit",
                    without_id(
                        json!({"id": unit.id, "code": unit.code, "name": unit.name, "retired": unit.retired}),
                        review,
                    ),
                )
            }
            Self::UnitRename => {
                let unit = units::rename(
                    tx,
                    scope,
                    company,
                    id(input, "unit_id")?,
                    &text(input, "name"),
                )
                .await
                .map_err(refuse)?;
                (
                    "Rename a unit",
                    json!({"id": unit.id, "code": unit.code, "name": unit.name, "retired": unit.retired}),
                )
            }
            Self::UnitRetire => {
                let unit = units::retire(tx, scope, company, id(input, "unit_id")?)
                    .await
                    .map_err(refuse)?;
                (
                    "Retire a unit",
                    json!({"id": unit.id, "code": unit.code, "name": unit.name, "retired": unit.retired}),
                )
            }
            Self::TypeCreate => {
                let kind = material_types::create(
                    tx,
                    scope,
                    company,
                    &NewMaterialType {
                        code: text(input, "code"),
                        name: text(input, "name"),
                        inventory_role: optional_inventory_role(input)?,
                        property_definitions: definitions(input)?,
                    },
                )
                .await
                .map_err(refuse)?;
                (
                    "Create a material type",
                    without_id(json!(type_body(&kind)), review),
                )
            }
            Self::TypeUpdate => {
                let kind = material_types::update(
                    tx,
                    scope,
                    company,
                    id(input, "material_type_id")?,
                    &MaterialTypeUpdate {
                        code: input.get("code").and_then(Value::as_str).map(str::to_owned),
                        name: input.get("name").and_then(Value::as_str).map(str::to_owned),
                        inventory_role: patch_inventory_role(input)?,
                        property_definitions: optional_definitions(input)?,
                    },
                )
                .await
                .map_err(refuse)?;
                ("Update a material type", json!(type_body(&kind)))
            }
            Self::TypeRetire => {
                let kind =
                    material_types::retire(tx, scope, company, id(input, "material_type_id")?)
                        .await
                        .map_err(refuse)?;
                ("Retire a material type", json!(type_body(&kind)))
            }
            Self::MaterialCreate => {
                let typing = MaterialTyping {
                    material_type_id: match &input["material_type_id"] {
                        Value::Null => None,
                        _ => Some(id(input, "material_type_id")?),
                    },
                    inventory_role: optional_inventory_role(input)?,
                    properties: properties(input)?,
                    lot_tracked: input
                        .get("lot_tracked")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                };
                let item = NewItem {
                    sku: text(input, "sku"),
                    title: text(input, "title"),
                    status: optional_text(input, "status"),
                    description: optional_text(input, "description"),
                    currency_code: optional_text(input, "currency_code"),
                    ..NewItem::default()
                };
                let material = materials::create(
                    tx,
                    &owner.settings,
                    scope,
                    company,
                    &item,
                    id(input, "native_unit_id")?,
                    &typing,
                )
                .await
                .map_err(refuse)?;
                (
                    "Create a material",
                    without_id(material_body(&material), review),
                )
            }
            Self::MaterialUpdate => {
                let item = ItemUpdate {
                    title: optional_text(input, "title"),
                    description: optional_text(input, "description"),
                    status: optional_text(input, "status"),
                    notes: None,
                    currency_code: optional_text(input, "currency_code"),
                };
                let lot_tracked = match input.get("lot_tracked") {
                    None | Some(Value::Null) => None,
                    Some(Value::Bool(flag)) => Some(*flag),
                    _ => {
                        return Err(bilibi_agent_api::invalid(
                            "lot_tracked",
                            "must be a boolean",
                        ))
                    }
                };
                let inventory_role = patch_inventory_role(input)?;
                let material = materials::update_with_tracking(
                    tx,
                    &owner.settings,
                    scope,
                    company,
                    id(input, "item_id")?,
                    &item,
                    &properties(input)?,
                    lot_tracked,
                    inventory_role,
                )
                .await
                .map_err(refuse)?;
                ("Update a material", material_body(&material))
            }
            Self::MaterialRetire => {
                let material = materials::retire(tx, scope, company, id(input, "item_id")?)
                    .await
                    .map_err(refuse)?;
                ("Retire a material", material_body(&material))
            }
            Self::Conversion => {
                let conversion = conversions::define(
                    tx,
                    scope,
                    company,
                    id(input, "item_id")?,
                    id(input, "unit_id")?,
                    factor(input)?,
                )
                .await
                .map_err(refuse)?;
                let mut record = json!({
                    "item_id": conversion.item_id,
                    "unit_id": conversion.unit.id,
                    "unit_code": conversion.unit.code,
                    "factor": conversion.factor.normalize().to_string(),
                    "version": conversion.version,
                });
                if !review {
                    record["id"] = json!(conversion.id);
                } else {
                    record.as_object_mut().expect("object").remove("version");
                }
                ("Define a conversion version", record)
            }
            Self::Settings => {
                let saved = settings::configure(
                    tx,
                    &owner.settings,
                    scope,
                    company,
                    &item_settings(input)?,
                )
                .await
                .map_err(refuse)?;
                (
                    "Save item settings",
                    json!({
                        "statuses": saved.statuses,
                        "default_currency_code": saved.default_currency_code,
                    }),
                )
            }
        };
        let mut record = record;
        if crate::access::readable(tx.sql(), scope, company)
            .await
            .is_err()
        {
            record
                .as_object_mut()
                .expect("record object")
                .retain(|key, _| matches!(key.as_str(), "id" | "item_id" | "unit_id"));
        }
        Ok(json!({"summary": summary, "record": record}))
    }
}
fn type_body(kind: &crate::MaterialType) -> Value {
    json!({
        "id": kind.id,
        "code": kind.code,
        "name": kind.name,
        "inventory_role": kind.inventory_role.map(InventoryRole::name),
        "property_definitions": kind.property_definitions,
        "retired": kind.retired,
    })
}
fn material_body(material: &crate::Material) -> Value {
    json!({
        "item_id": material.item_id,
        "sku": material.sku,
        "native_unit_id": material.native_unit.id,
        "material_type_id": material.material_type_id,
        "inventory_role": material.inventory_role.map(InventoryRole::name),
        "properties": material.properties,
        "lot_tracked": material.lot_tracked,
        "retired": material.retired,
    })
}

impl WriteHandler for Write {
    fn owner(&self) -> &'static str {
        "factory/inventory"
    }
    fn audit_as_operation(&self) -> bool {
        true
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
fn saved_output() -> Value {
    json!({"type":"object","description":"The write outcome and record IDs. Record details require configuration view. A review omits IDs assigned at commit."})
}
fn unit_create_input() -> Value {
    object(
        &["company_id", "code", "name"],
        json!({"company_id":ident(),"code":{"type":"string"},"name":{"type":"string"}}),
    )
}
fn unit_rename_input() -> Value {
    object(
        &["company_id", "unit_id", "name"],
        json!({"company_id":ident(),"unit_id":ident(),"name":{"type":"string"}}),
    )
}
fn unit_retire_input() -> Value {
    object(
        &["company_id", "unit_id"],
        json!({"company_id":ident(),"unit_id":ident()}),
    )
}
fn property_definition() -> Value {
    object(
        &["key", "label", "value_type"],
        json!({
            "key": {"type":"string"},
            "label": {"type":"string"},
            "value_type": {"type":"string","enum":["string","integer","decimal","boolean"]},
            "unit": {"type":"string","nullable":true},
            "required": {"type":"boolean"}
        }),
    )
}
fn inventory_role_schema() -> Value {
    json!({"type":"string","enum":["raw_material","work_in_progress","finished_goods"],"nullable":true,"description":"Inventory asset account role: raw_material, work_in_progress, or finished_goods."})
}
fn type_create_input() -> Value {
    object(
        &["company_id", "code", "name"],
        json!({"company_id":ident(),"code":{"type":"string"},"name":{"type":"string"},"inventory_role":inventory_role_schema(),"property_definitions":{"type":"array","items":property_definition()}}),
    )
}
fn type_update_input() -> Value {
    object(
        &["company_id", "material_type_id"],
        json!({"company_id":ident(),"material_type_id":ident(),"code":{"type":"string"},"name":{"type":"string"},"inventory_role":inventory_role_schema(),"property_definitions":{"type":"array","items":property_definition()}}),
    )
}
fn type_id_input() -> Value {
    object(
        &["company_id", "material_type_id"],
        json!({"company_id":ident(),"material_type_id":ident()}),
    )
}
fn type_retire_input() -> Value {
    type_id_input()
}
fn material_create_input() -> Value {
    object(
        &["company_id", "sku", "title", "native_unit_id"],
        json!({"company_id":ident(),"sku":{"type":"string"},"title":{"type":"string"},"status":{"type":"string","nullable":true},"description":{"type":"string","nullable":true},"currency_code":{"type":"string","nullable":true},"native_unit_id":ident(),"material_type_id":{"type":"integer","minimum":1,"nullable":true},"inventory_role":inventory_role_schema(),"properties":{"type":"object","additionalProperties":true},"lot_tracked":{"type":"boolean","description":"Require a lot identity on purchase receipts."}}),
    )
}
fn material_update_input() -> Value {
    object(
        &["company_id", "item_id", "properties"],
        json!({"company_id":ident(),"item_id":ident(),"title":{"type":"string"},"description":{"type":"string"},"status":{"type":"string","nullable":true},"currency_code":{"type":"string","nullable":true},"inventory_role":inventory_role_schema(),"properties":{"type":"object","additionalProperties":true},"lot_tracked":{"type":"boolean","nullable":true,"description":"Whether purchase receipts require a lot identity."}}),
    )
}
fn item_id_input() -> Value {
    object(
        &["company_id", "item_id"],
        json!({"company_id":ident(),"item_id":ident()}),
    )
}
fn material_retire_input() -> Value {
    item_id_input()
}
fn conversion_input() -> Value {
    object(
        &["company_id", "item_id", "unit_id", "factor"],
        json!({"company_id":ident(),"item_id":ident(),"unit_id":ident(),"factor":{"type":"string","description":"Positive exact decimal: one of this unit equals this many native units."}}),
    )
}
fn settings_input() -> Value {
    // The schema language rejects nullable on an array. Omit statuses to clear
    // that override; a present list replaces it. Currency stays a nullable string.
    object(
        &["company_id", "default_currency_code"],
        json!({"company_id":ident(),"statuses":{"type":"array","items":{"type":"string"}},"default_currency_code":{"type":"string","nullable":true}}),
    )
}

enum Read {
    Units,
    Types,
    TypeGet,
    Materials,
    MaterialGet,
    Conversions,
    Settings,
}

impl ReadHandler for Read {
    fn owner(&self) -> &'static str {
        "factory/inventory"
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
            let value = match self {
                Self::Units => Value::Array(units::list(conn, scope, company, crate::CATALOG_ROWS)
                    .await.map_err(refuse)?.iter().map(crate::agent_operations::unit_json).collect()),
                Self::Types => Value::Array(material_types::list(conn, scope, company, crate::CATALOG_ROWS)
                    .await.map_err(refuse)?.iter().map(|row| json!({
                        "id": row.id, "code": row.code, "name": row.name,
                        "property_definition_count": row.property_definitions.len(),
                        "retired": row.retired,
                    })).collect()),
                Self::TypeGet => type_body(
                    &material_types::get(conn, scope, company, id(input, "material_type_id")?)
                        .await
                        .map_err(refuse)?,
                ),
                Self::Materials => {
                    let search = text(input, "search");
                    let limit = crate::agent_operations::limit(input)?.unwrap_or(500).clamp(1, 500);
                    let off = crate::agent_operations::offset(input)?;
                    let (rows, _) = materials::list_page(conn, scope, company, &search, limit, off)
                        .await
                        .map_err(refuse)?;
                    Value::Array(rows.iter().map(|row| json!({
                        "item_id": row.material.item_id, "sku": row.material.sku, "title": row.title,
                        "native_unit_id": row.material.native_unit.id,
                        "native_unit_code": row.material.native_unit.code,
                        "material_type_id": row.material.material_type_id,
                        "lot_tracked": row.material.lot_tracked, "retired": row.material.retired,
                    })).collect())
                }
                Self::MaterialGet => material_body(
                    &materials::get(conn, scope, company, id(input, "item_id")?)
                        .await
                        .map_err(refuse)?,
                ),
                Self::Conversions => Value::Array(conversions::list(conn, scope, company, id(input, "item_id")?)
                    .await.map_err(refuse)?.iter().map(|row| json!({
                        "id": row.id, "item_id": row.item_id, "unit_id": row.unit.id,
                        "unit_code": row.unit.code, "factor": row.factor.normalize().to_string(),
                        "version": row.version,
                    })).collect()),
                Self::Settings => {
                    let service = &inventory()?.settings;
                    let (effective, overrides) = settings::read_both(conn, service, scope, company).await.map_err(refuse)?;
                    json!({
                        "effective": {"statuses": effective.statuses, "default_currency_code": effective.default_currency_code},
                        "overrides": {"statuses": overrides.statuses, "default_currency_code": overrides.default_currency_code},
                    })
                }
            };
            Ok(value.into())
        })
    }
}

fn company_input() -> Value {
    object(&["company_id"], json!({"company_id":ident()}))
}
fn materials_list_input() -> Value {
    object(
        &["company_id"],
        json!({"company_id":ident(),"search":{"type":"string","maxLength":200,"description":"Matches SKU or name."},"limit":{"type":"integer","minimum":1,"maximum":500,"description":"Rows to return. 500 when omitted."},"offset":{"type":"integer","minimum":0,"description":"Rows to skip. 0 when omitted."}}),
    )
}

fn list_output() -> Value {
    json!({"type":"array","items":{"type":"object"},"description":"Records visible in the company catalog."})
}

fn type_output() -> Value {
    json!({"type":"object","description":"A material type and its property definitions."})
}

fn material_output() -> Value {
    json!({"type":"object","description":"A material and its recorded property values."})
}

fn settings_output() -> Value {
    json!({"type":"object","description":"Effective item settings and company overrides. An inherited override is null."})
}

macro_rules! read {
    ($key:literal, $title:literal, $input:ident, $output:ident, $handler:ident) => {
        Operation {
            key: $key,
            title: $title,
            summary: $title,
            keywords: &["inventory", "catalog", "factory"],
            capability: CONFIGURATION_VIEW,
            input: $input,
            output: $output,
            handler: Handler::Read(&Read::$handler),
            channels: Channels::Every,
            step_up: &[],
        }
    };
}

macro_rules! write {
    ($key:literal, $title:literal, $summary:literal, $input:ident, $handler:expr) => {
        Operation {
            key: $key,
            title: $title,
            summary: $summary,
            keywords: &["inventory", "catalog", "factory"],
            capability: const {
                match $handler {
                    Write::Settings => CONFIGURATION_MANAGE,
                    _ => crate::contributions::CATALOG_MANAGE,
                }
            },
            input: $input,
            output: saved_output,
            handler: Handler::SafeWrite(&$handler),
            channels: Channels::Every,
            step_up: &[],
        }
    };
}

inventory::submit! { Contribution::new(DEFINITIONS, "factory/inventory.catalog", Provenance { module: "factory/inventory", source: file!(), line: line!() }, &Definitions {
    operations: &[
        read!("factory.inventory.unit.list", "List units", company_input, list_output, Units),
        read!("factory.inventory.material_type.list", "List material types", company_input, list_output, Types),
        read!("factory.inventory.material_type.get", "Read a material type", type_id_input, type_output, TypeGet),
        read!("factory.inventory.material.list", "List materials", materials_list_input, list_output, Materials),
        read!("factory.inventory.material.get", "Read a material", item_id_input, material_output, MaterialGet),
        read!("factory.inventory.conversion.list", "List an item's conversions", item_id_input, list_output, Conversions),
        read!("factory.inventory.item_settings.read", "Read item settings", company_input, settings_output, Settings),
        write!("factory.inventory.unit.create", "Create a unit", "Create a company unit of measure. Its code is unique in the company.", unit_create_input, Write::UnitCreate),
        write!("factory.inventory.unit.rename", "Rename a unit", "Change a unit's name. Its code stays, so conversion and posting history keep their meaning.", unit_rename_input, Write::UnitRename),
        write!("factory.inventory.unit.retire", "Retire a unit", "Retire a unit that is not an active material's native unit. History keeps the id.", unit_retire_input, Write::UnitRetire),
        write!("factory.inventory.material_type.create", "Create a material type", "Define a material type and the properties a material of that type records.", type_create_input, Write::TypeCreate),
        write!("factory.inventory.material_type.update", "Update a material type", "Change a material type's code, name or property definitions. Definitions cannot change after a material uses the type.", type_update_input, Write::TypeUpdate),
        write!("factory.inventory.material_type.retire", "Retire a material type", "Retire a material type. Materials that used it stay readable.", type_retire_input, Write::TypeRetire),
        write!("factory.inventory.material.create", "Create a material", "Create an item and register it as a stocked material in one audited write. Needs item create as well as inventory configuration.", material_create_input, Write::MaterialCreate),
        write!("factory.inventory.material.update", "Update a material", "Update an item's editable details and the material's property values. The native unit and type stay. Send the whole property map; an empty map clears recorded values. Needs item update as well as inventory configuration.", material_update_input, Write::MaterialUpdate),
        write!("factory.inventory.material.retire", "Retire a material", "Retire a material that has no stock. Posting history stays.", material_retire_input, Write::MaterialRetire),
        write!("factory.inventory.conversion.define", "Define a conversion", "Record the next version of how many native units one other unit equals. Earlier versions stay readable.", conversion_input, Write::Conversion),
        write!("factory.inventory.item_settings.configure", "Save item settings", "Set the company's item statuses and default currency. Omit statuses to clear that override; send null for the currency to clear it.", settings_input, Write::Settings),
    ],
    guides: &[Guide {
        key: "factory.inventory.catalog",
        title: "Inventory catalog",
        summary: "Units, material types, materials, conversions and item settings.",
        keywords: &["unit", "material", "conversion", "item", "settings", "inventory"],
        capability: CONFIGURATION_VIEW,
        body: "material.list accepts search, limit (500 when omitted, at most 500) and offset, and each row includes the item title. Use unit.list, material_type.list, material.list, and conversion.list to find existing records before a write that takes an ID. Use material_type.get to read a material type's property_definitions, and material.get to read a material's recorded properties before material.update (material.update replaces the whole property map). These writes cover the Inventory catalog pages and item settings: factory.inventory.unit.create, unit.rename and unit.retire; material_type.create, .update and .retire; material.create, .update and .retire; conversion.define; item_settings.configure. Each names company_id. A review runs the real write and rolls it back, so it refuses what the commit will refuse. Creating a material also needs commerce.inventory.item.create, and updating one needs commerce.inventory.item.update; the facade checks both inside the write. Use item_settings.read to see effective values and company overrides. When changing only the currency, resend the current status override if one exists. Item statuses and the default currency are the company's settings: omit statuses to clear that override, and send null for the currency to clear it. No operation asks for a step-up code. Quantities and conversion factors are exact decimal strings.",
    }],
}) }
