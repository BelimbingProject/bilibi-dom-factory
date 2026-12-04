//! Reviewed safe writes for the Inventory pages: units, material types,
//! materials, conversions and item settings. Each calls the same private
//! code the facade calls, inside the plan's transaction, so the browser and
//! an agent share the capability check, the audit row and the refusal.
use crate::{
    agent_operations::inventory,
    contributions::{CONFIGURATION_MANAGE, CONFIGURATION_VIEW},
    conversions, material_types, materials, settings, units, Error, ItemSettings, ItemUpdate,
    MaterialTypeUpdate, MaterialTyping, NewItem, NewMaterialType, NewUnit, PropertyDefinition,
};
use bilibi_agent_api::{
    json::{Data, Output},
    Channels, Definitions, Guide, Handler, Operation, OperationFuture, WriteHandler, DEFINITIONS,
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
    bilibi_agent_api::text_field(input, field)
}
fn optional_text(input: &Value, field: &str) -> Option<String> {
    match input.get(field) {
        None | Some(Value::Null) => None,
        Some(Value::String(value)) if value.trim().is_empty() => None,
        Some(Value::String(value)) => Some(value.clone()),
        _ => None,
    }
}
fn kept_text(input: &Value, field: &str) -> Result<Option<String>> {
    match input.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.clone())),
        _ => Err(bilibi_agent_api::invalid(field, "must be text")),
    }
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
                        bilibi_agent_api::invalid("statuses", "Invalid item statuses")
                    })
                })
                .collect::<Result<Vec<_>>>()?,
        ),
        _ => {
            return Err(bilibi_agent_api::invalid(
                "statuses",
                "Invalid item statuses",
            ))
        }
    };
    let default_currency_code = match &input["default_currency_code"] {
        Value::Null => None,
        Value::String(code) if code.is_empty() => None,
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
                    properties: properties(input)?,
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
                    title: kept_text(input, "title")?,
                    description: kept_text(input, "description")?,
                    status: optional_text(input, "status"),
                    notes: None,
                    currency_code: optional_text(input, "currency_code"),
                };
                let material = materials::update(
                    tx,
                    &owner.settings,
                    scope,
                    company,
                    id(input, "item_id")?,
                    &item,
                    &properties(input)?,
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
        Ok(json!({"summary": summary, "record": record}))
    }
}
fn type_body(kind: &crate::MaterialType) -> Value {
    json!({
        "id": kind.id,
        "code": kind.code,
        "name": kind.name,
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
        "properties": material.properties,
        "retired": material.retired,
    })
}

impl WriteHandler for Write {
    fn owner(&self) -> &'static str {
        "factory/inventory"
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
fn saved_output() -> Value {
    json!({"type":"object","description":"The saved Inventory record. A review omits ids assigned at commit."})
}
fn unit_create_input() -> Value {
    object(
        &["company_id", "code", "name"],
        json!({"company_id":ident(),"code":{"type":"string","maxLength":32},"name":{"type":"string","maxLength":255}}),
    )
}
fn unit_rename_input() -> Value {
    object(
        &["company_id", "unit_id", "name"],
        json!({"company_id":ident(),"unit_id":ident(),"name":{"type":"string","maxLength":255}}),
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
            "key": {"type":"string","maxLength":64},
            "label": {"type":"string","maxLength":255},
            "value_type": {"type":"string","enum":["string","integer","decimal","boolean"]},
            "unit": {"type":"string","maxLength":32,"nullable":true},
            "required": {"type":"boolean"}
        }),
    )
}
fn type_create_input() -> Value {
    object(
        &["company_id", "code", "name"],
        json!({"company_id":ident(),"code":{"type":"string","maxLength":64},"name":{"type":"string","maxLength":255},"property_definitions":{"type":"array","items":property_definition()}}),
    )
}
fn type_update_input() -> Value {
    object(
        &["company_id", "material_type_id"],
        json!({"company_id":ident(),"material_type_id":ident(),"code":{"type":"string","maxLength":64},"name":{"type":"string","maxLength":255},"property_definitions":{"type":"array","items":property_definition()}}),
    )
}
fn type_retire_input() -> Value {
    object(
        &["company_id", "material_type_id"],
        json!({"company_id":ident(),"material_type_id":ident()}),
    )
}
fn material_create_input() -> Value {
    object(
        &["company_id", "sku", "title", "native_unit_id"],
        json!({"company_id":ident(),"sku":{"type":"string","maxLength":255},"title":{"type":"string","maxLength":255},"status":{"type":"string","maxLength":255,"nullable":true},"description":{"type":"string","nullable":true},"currency_code":{"type":"string","maxLength":3,"nullable":true},"native_unit_id":ident(),"material_type_id":{"type":"integer","minimum":1,"nullable":true},"properties":{"type":"object","additionalProperties":true}}),
    )
}
fn material_update_input() -> Value {
    object(
        &["company_id", "item_id", "properties"],
        json!({"company_id":ident(),"item_id":ident(),"title":{"type":"string","maxLength":255},"description":{"type":"string"},"status":{"type":"string","maxLength":255,"nullable":true},"currency_code":{"type":"string","maxLength":3,"nullable":true},"properties":{"type":"object","additionalProperties":true}}),
    )
}
fn material_retire_input() -> Value {
    object(
        &["company_id", "item_id"],
        json!({"company_id":ident(),"item_id":ident()}),
    )
}
fn conversion_input() -> Value {
    object(
        &["company_id", "item_id", "unit_id", "factor"],
        json!({"company_id":ident(),"item_id":ident(),"unit_id":ident(),"factor":{"type":"string","maxLength":40,"description":"Positive exact decimal: one of this unit equals this many native units."}}),
    )
}
fn settings_input() -> Value {
    // The schema language rejects nullable on an array. Omit statuses to clear
    // that override; a present list replaces it. Currency stays a nullable string.
    object(
        &["company_id", "default_currency_code"],
        json!({"company_id":ident(),"statuses":{"type":"array","items":{"type":"string"}},"default_currency_code":{"type":"string","nullable":true,"maxLength":3}}),
    )
}

macro_rules! write {
    ($key:literal, $title:literal, $summary:literal, $input:ident, $handler:expr) => {
        Operation {
            key: $key,
            title: $title,
            summary: $summary,
            keywords: &["inventory", "catalog", "factory"],
            capability: CONFIGURATION_MANAGE,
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
        body: "These writes are the Inventory pages: factory.inventory.unit.create, unit.rename and unit.retire; material_type.create, .update and .retire; material.create, .update and .retire; conversion.define; item_settings.configure. Each names company_id. A review runs the real write and rolls it back, so it refuses what the commit will refuse. Creating a material also needs commerce.inventory.item.create, and updating one needs commerce.inventory.item.update; the facade checks both inside the write. Item statuses and the default currency are the company's settings: omit statuses to clear that override, and send null for the currency to clear it. No operation asks for a step-up code. Quantities and conversion factors are exact decimal strings.",
    }],
}) }
