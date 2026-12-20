//! Shared operation contracts for Product Definition: reads and reviewed safe
//! writes for definitions, formula and routing revisions, resource types and
//! resources. Previews run the owner path in a rolled-back transaction; commits
//! share the plan's MutationTransaction.
use crate::{
    contributions::{MANAGE, VIEW},
    store::Kind,
    Definition, Error, FormulaRevision, NewDefinition, NewResource, NewResourceType,
    ProductDefinition, Resource, ResourceType, ResourceTypeUpdate, ResourceUpdate, RoutingRevision,
};
use bilibi_agent_api::{
    Channels, Definitions, Guide, Handler, Operation, OperationClient, OperationFuture,
    ReadHandler, WriteHandler, DEFINITIONS,
};
use bilibi_database::MutationTransaction;
use bilibi_factory_inventory::PropertyDefinition;
use bilibi_module_registry::{Contribution, Provenance};
use bilibi_tenancy::Scope;
use serde_json::{json, Map, Value};
use std::sync::{Arc, OnceLock};

type Refusal = bilibi_agent_api::Error;
type Result<T> = std::result::Result<T, Refusal>;

static BOUND: OnceLock<Arc<ProductDefinition>> = OnceLock::new();

pub(crate) fn bind(owner: Arc<ProductDefinition>) -> bilibi_module_registry::Result<()> {
    BOUND.set(owner).map_err(|_| {
        bilibi_module_registry::RegistryError::Service(
            "duplicate product definition agent binding".into(),
        )
    })
}

fn owner() -> Result<&'static ProductDefinition> {
    BOUND
        .get()
        .map(Arc::as_ref)
        .ok_or(Refusal::Backend(bilibi_database::Error::Internal))
}

fn refuse(error: Error) -> Refusal {
    match error {
        Error::Access(error) => Refusal::Backend(error),
        Error::Inventory(bilibi_factory_inventory::Error::Access(error)) => Refusal::Backend(error),
        Error::Invalid { field, .. } => {
            bilibi_agent_api::invalid(&field.to_lowercase().replace(' ', "_"), error.to_string())
        }
        Error::InvalidLines => bilibi_agent_api::invalid("lines", error.to_string()),
        Error::InvalidOperations => bilibi_agent_api::invalid("operations", error.to_string()),
        Error::InvalidProcessConfig => {
            bilibi_agent_api::invalid("process_config", error.to_string())
        }
        Error::ProductOutputMissing => bilibi_agent_api::invalid("lines", error.to_string()),
        Error::ProductNotFound | Error::DefinitionNotFound => {
            bilibi_agent_api::invalid("product_id", error.to_string())
        }
        Error::ResourceTypeNotFound | Error::ResourceTypeRetired | Error::ResourceTypeInUse => {
            bilibi_agent_api::invalid("resource_type_id", error.to_string())
        }
        Error::ResourceNotFound | Error::ResourceRetired => {
            bilibi_agent_api::invalid("resource_id", error.to_string())
        }
        _ => bilibi_agent_api::invalid("request", error.to_string()),
    }
}

fn id(input: &Value, field: &str) -> Result<i64> {
    input[field]
        .as_i64()
        .filter(|value| *value > 0)
        .ok_or_else(|| bilibi_agent_api::invalid(field, "must be a positive integer"))
}

fn version(input: &Value, field: &str) -> Result<i32> {
    i32::try_from(id(input, field)?).map_err(|_| bilibi_agent_api::invalid(field, "is too large"))
}

fn optional_limit(input: &Value) -> Result<Option<i64>> {
    input
        .get("limit")
        .filter(|value| !value.is_null())
        .map(|_| id(input, "limit"))
        .transpose()
}

fn parse_property_definitions(value: &Value) -> Result<Vec<PropertyDefinition>> {
    serde_json::from_value(value.clone()).map_err(|_| {
        bilibi_agent_api::invalid("property_definitions", "Property definitions is invalid")
    })
}

fn parse_properties(value: &Value) -> Result<Map<String, Value>> {
    value
        .as_object()
        .cloned()
        .ok_or_else(|| bilibi_agent_api::invalid("properties", "Properties is invalid"))
}

enum Read {
    Definitions,
    Definition,
    ResourceTypes,
    ResourceType,
    Resources,
    Resource,
    Formulas,
    Formula,
    Routings,
    Routing,
}

impl ReadHandler for Read {
    fn owner(&self) -> &'static str {
        "factory/product_definition"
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
            let limit = optional_limit(input)?;
            let value = match self {
                Self::Definitions => {
                    let rows: Vec<Definition> = owner
                        .list_on(connection, scope, company, Kind::Definition, None, limit)
                        .await
                        .map_err(refuse)?;
                    json!(rows)
                }
                Self::Definition => {
                    let row: Definition = owner
                        .get_on(
                            connection,
                            scope,
                            company,
                            Kind::Definition,
                            id(input, "product_id")?,
                        )
                        .await
                        .map_err(refuse)?;
                    json!(row)
                }
                Self::ResourceTypes => {
                    let rows: Vec<ResourceType> = owner
                        .list_on(connection, scope, company, Kind::ResourceType, None, limit)
                        .await
                        .map_err(refuse)?;
                    json!(rows)
                }
                Self::ResourceType => {
                    let row: ResourceType = owner
                        .get_on(
                            connection,
                            scope,
                            company,
                            Kind::ResourceType,
                            id(input, "resource_type_id")?,
                        )
                        .await
                        .map_err(refuse)?;
                    json!(row)
                }
                Self::Resources => {
                    let rows: Vec<Resource> = owner
                        .list_on(connection, scope, company, Kind::Resource, None, limit)
                        .await
                        .map_err(refuse)?;
                    json!(rows)
                }
                Self::Resource => {
                    let row: Resource = owner
                        .get_on(
                            connection,
                            scope,
                            company,
                            Kind::Resource,
                            id(input, "resource_id")?,
                        )
                        .await
                        .map_err(refuse)?;
                    json!(row)
                }
                Self::Formulas => {
                    let rows: Vec<FormulaRevision> = owner
                        .list_on(
                            connection,
                            scope,
                            company,
                            Kind::Formula,
                            Some(id(input, "product_id")?),
                            limit,
                        )
                        .await
                        .map_err(refuse)?;
                    json!(rows)
                }
                Self::Formula => {
                    let row: FormulaRevision = owner
                        .revision_on(
                            connection,
                            scope,
                            company,
                            id(input, "product_id")?,
                            version(input, "version")?,
                            Kind::Formula,
                        )
                        .await
                        .map_err(refuse)?;
                    json!(row)
                }
                Self::Routings => {
                    let rows: Vec<RoutingRevision> = owner
                        .list_on(
                            connection,
                            scope,
                            company,
                            Kind::Routing,
                            Some(id(input, "product_id")?),
                            limit,
                        )
                        .await
                        .map_err(refuse)?;
                    json!(rows)
                }
                Self::Routing => {
                    let row: RoutingRevision = owner
                        .revision_on(
                            connection,
                            scope,
                            company,
                            id(input, "product_id")?,
                            version(input, "version")?,
                            Kind::Routing,
                        )
                        .await
                        .map_err(refuse)?;
                    json!(row)
                }
            };
            Ok(value.into())
        })
    }
}

enum Write {
    CreateDefinition,
    PublishFormula,
    PublishRouting,
    CreateResourceType,
    UpdateResourceType,
    RetireResourceType,
    CreateResource,
    UpdateResource,
    RetireResource,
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
        match self {
            Self::CreateDefinition => {
                let definition = owner
                    .create_definition_on(
                        tx,
                        scope,
                        company,
                        &NewDefinition {
                            product_id: id(input, "product_id")?,
                            item_id: id(input, "item_id")?,
                        },
                    )
                    .await
                    .map_err(refuse)?;
                Ok(json!({
                    "summary": "Create a product manufacturing definition linking a Core product to its output item",
                    "definition": definition,
                }))
            }
            Self::PublishFormula => {
                let product = id(input, "product_id")?;
                let attrs = json!({
                    "lines": input["lines"],
                    "process_config": input.get("process_config").cloned().unwrap_or_else(|| json!({})),
                });
                let revision = owner
                    .publish_formula_on(tx, scope, company, product, &attrs)
                    .await
                    .map_err(refuse)?;
                let mut value = json!(revision);
                if review {
                    value.as_object_mut().expect("object").remove("id");
                }
                Ok(json!({
                    "summary": format!("Publish formula revision v{} for product {}", revision.version, product),
                    "formula_revision": value,
                }))
            }
            Self::PublishRouting => {
                let product = id(input, "product_id")?;
                let attrs = json!({
                    "operations": input["operations"],
                    "process_config": input.get("process_config").cloned().unwrap_or_else(|| json!({})),
                });
                let revision = owner
                    .publish_routing_on(tx, scope, company, product, &attrs)
                    .await
                    .map_err(refuse)?;
                let mut value = json!(revision);
                if review {
                    value.as_object_mut().expect("object").remove("id");
                }
                Ok(json!({
                    "summary": format!("Publish routing revision v{} for product {}", revision.version, product),
                    "routing_revision": value,
                }))
            }
            Self::CreateResourceType => {
                let definitions = match input.get("property_definitions") {
                    Some(v) if !v.is_null() => parse_property_definitions(v)?,
                    _ => Vec::new(),
                };
                let created = owner
                    .create_resource_type_on(
                        tx,
                        scope,
                        company,
                        &NewResourceType {
                            code: bilibi_agent_api::text_field(input, "code"),
                            name: bilibi_agent_api::text_field(input, "name"),
                            property_definitions: definitions,
                        },
                    )
                    .await
                    .map_err(refuse)?;
                let mut value = json!(created);
                if review {
                    value.as_object_mut().expect("object").remove("id");
                }
                Ok(json!({
                    "summary": "Create a resource type",
                    "resource_type": value,
                }))
            }
            Self::UpdateResourceType => {
                let target = id(input, "resource_type_id")?;
                let update = ResourceTypeUpdate {
                    code: input.get("code").and_then(Value::as_str).map(str::to_owned),
                    name: input.get("name").and_then(Value::as_str).map(str::to_owned),
                    property_definitions: input
                        .get("property_definitions")
                        .filter(|v| !v.is_null())
                        .map(parse_property_definitions)
                        .transpose()?,
                };
                let updated = owner
                    .update_resource_type_on(tx, scope, company, target, &update)
                    .await
                    .map_err(refuse)?;
                Ok(json!({
                    "summary": "Update a resource type",
                    "resource_type": updated,
                }))
            }
            Self::RetireResourceType => {
                let target = id(input, "resource_type_id")?;
                let retired = owner
                    .retire_resource_type_on(tx, scope, company, target)
                    .await
                    .map_err(refuse)?;
                Ok(json!({
                    "summary": "Retire a resource type",
                    "resource_type": retired,
                }))
            }
            Self::CreateResource => {
                let properties = match input.get("properties") {
                    Some(v) if !v.is_null() => parse_properties(v)?,
                    _ => Map::new(),
                };
                let created = owner
                    .create_resource_on(
                        tx,
                        scope,
                        company,
                        &NewResource {
                            code: bilibi_agent_api::text_field(input, "code"),
                            name: bilibi_agent_api::text_field(input, "name"),
                            resource_type_id: id(input, "resource_type_id")?,
                            properties,
                        },
                    )
                    .await
                    .map_err(refuse)?;
                let mut value = json!(created);
                if review {
                    value.as_object_mut().expect("object").remove("id");
                }
                Ok(json!({
                    "summary": "Create a manufacturing resource",
                    "resource": value,
                }))
            }
            Self::UpdateResource => {
                let target = id(input, "resource_id")?;
                let update = ResourceUpdate {
                    code: input.get("code").and_then(Value::as_str).map(str::to_owned),
                    name: input.get("name").and_then(Value::as_str).map(str::to_owned),
                    properties: input
                        .get("properties")
                        .filter(|v| !v.is_null())
                        .map(parse_properties)
                        .transpose()?,
                };
                let updated = owner
                    .update_resource_on(tx, scope, company, target, &update)
                    .await
                    .map_err(refuse)?;
                Ok(json!({
                    "summary": "Update a manufacturing resource",
                    "resource": updated,
                }))
            }
            Self::RetireResource => {
                let target = id(input, "resource_id")?;
                let retired = owner
                    .retire_resource_on(tx, scope, company, target)
                    .await
                    .map_err(refuse)?;
                Ok(json!({
                    "summary": "Retire a manufacturing resource",
                    "resource": retired,
                }))
            }
        }
    }
}

impl WriteHandler for Write {
    fn owner(&self) -> &'static str {
        "factory/product_definition"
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

    fn accepts_references(&self) -> &'static [(&'static str, &'static str)] {
        match self {
            Self::CreateDefinition => &[("product_id", "product")],
            _ => &[],
        }
    }

    /// A definition for a Core product an earlier step creates: everything but
    /// the product's own facts is checked now, and commit checks the rest.
    fn preview_dependent<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
        references: &'a bilibi_agent_api::PlanReferences,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            references.require(self.accepts_references())?;
            if references.kind("product_id") != Some("product") {
                return Err(bilibi_agent_api::invalid(
                    "product_id",
                    "must be the new product an earlier step creates",
                ));
            }
            let company = id(input, "company_id")?;
            let item_id = id(input, "item_id")?;
            let tx = client
                .transaction()
                .ok_or(bilibi_agent_api::Error::Backend(
                    bilibi_database::Error::Internal,
                ))?;
            owner()?
                .create_definition_preview_on(tx, scope, company, item_id)
                .await
                .map_err(refuse)?;
            Ok(json!({
                "summary": "Create a product manufacturing definition linking the new Core product to its output item",
                "definition": {"product_id": input["product_id"], "company_id": company, "item_id": item_id},
            })
            .into())
        })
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
        Box::pin(async move { Ok(self.execute(tx, scope, input, false).await?.into()) })
    }
}

fn object(required: &[&str], properties: Value) -> Value {
    json!({"type":"object","required":required,"properties":properties})
}
fn open_object() -> Value {
    json!({"type":"object","additionalProperties":true})
}
fn ident() -> Value {
    json!({"type":"integer","minimum":1})
}
fn company_list() -> Value {
    object(
        &["company_id"],
        json!({"company_id":ident(),"limit":{"type":"integer","minimum":1,"maximum":500}}),
    )
}
fn product_ref() -> Value {
    object(
        &["company_id", "product_id"],
        json!({"company_id":ident(),"product_id":ident(),"limit":{"type":"integer","minimum":1,"maximum":500}}),
    )
}
fn revision_ref() -> Value {
    object(
        &["company_id", "product_id", "version"],
        json!({"company_id":ident(),"product_id":ident(),"version":{"type":"integer","minimum":1,"maximum":2147483647}}),
    )
}
fn resource_type_ref() -> Value {
    object(
        &["company_id", "resource_type_id"],
        json!({"company_id":ident(),"resource_type_id":ident()}),
    )
}
fn resource_ref() -> Value {
    object(
        &["company_id", "resource_id"],
        json!({"company_id":ident(),"resource_id":ident()}),
    )
}
fn definition_create_input() -> Value {
    object(
        &["company_id", "product_id", "item_id"],
        json!({"company_id":ident(),"product_id":ident(),"item_id":ident()}),
    )
}
fn process_config_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "process_family": {"type":"string","maxLength":255,"nullable":true},
            "properties": {"type":"object","additionalProperties":true,"description":"Company-defined physical and technical specifications keyed by property key."},
            "tolerances": {"type":"object","additionalProperties":true},
            "output_roles": {"type":"object","additionalProperties":true},
            "material_hold_rules": {"type":"object","additionalProperties":true}
        }
    })
}
fn formula_publish_input() -> Value {
    let line = object(
        &["item_id", "unit_id", "role", "quantity"],
        json!({
            "item_id": ident(),
            "unit_id": ident(),
            "role": {"type":"string","enum":["input","output"]},
            "quantity": {"type":"string","maxLength":40,"description":"Positive exact decimal string."},
            "output_role": {"type":"string","maxLength":64,"nullable":true},
            "material_hold_rule": {"type":"object","additionalProperties":true}
        }),
    );
    object(
        &["company_id", "product_id", "lines"],
        json!({
            "company_id": ident(),
            "product_id": ident(),
            "lines": {"type":"array","items":line},
            "process_config": process_config_schema()
        }),
    )
}
fn routing_publish_input() -> Value {
    let op = object(
        &[
            "code",
            "sequence",
            "inputs",
            "outputs",
            "allowed_resource_ids",
        ],
        json!({
            "code": {"type":"string","maxLength":255},
            "sequence": {"type":"integer","minimum":1},
            "inputs": {"type":"array","items":ident()},
            "outputs": {"type":"array","items":ident()},
            "allowed_resource_ids": {"type":"array","items":ident()}
        }),
    );
    object(
        &["company_id", "product_id", "operations"],
        json!({
            "company_id": ident(),
            "product_id": ident(),
            "operations": {"type":"array","items":op},
            "process_config": process_config_schema()
        }),
    )
}
fn prop_def_schema() -> Value {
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
fn resource_type_create_input() -> Value {
    object(
        &["company_id", "code", "name"],
        json!({
            "company_id": ident(),
            "code": {"type":"string","maxLength":64},
            "name": {"type":"string","maxLength":255},
            "property_definitions": {"type":"array","items":prop_def_schema()}
        }),
    )
}
fn resource_type_update_input() -> Value {
    object(
        &["company_id", "resource_type_id"],
        json!({
            "company_id": ident(),
            "resource_type_id": ident(),
            "code": {"type":"string","maxLength":64},
            "name": {"type":"string","maxLength":255},
            "property_definitions": {"type":"array","items":prop_def_schema()}
        }),
    )
}
fn resource_create_input() -> Value {
    object(
        &["company_id", "code", "name", "resource_type_id"],
        json!({
            "company_id": ident(),
            "code": {"type":"string","maxLength":64},
            "name": {"type":"string","maxLength":255},
            "resource_type_id": ident(),
            "properties": open_object()
        }),
    )
}
fn resource_update_input() -> Value {
    object(
        &["company_id", "resource_id"],
        json!({
            "company_id": ident(),
            "resource_id": ident(),
            "code": {"type":"string","maxLength":64},
            "name": {"type":"string","maxLength":255},
            "properties": open_object()
        }),
    )
}
fn record_output() -> Value {
    json!({"type":"object","description":"Product definition, resource type, resource, or immutable formula/routing revision."})
}
fn list_output() -> Value {
    json!({"type":"array","description":"Company-scoped Product Definition records."})
}

macro_rules! read_op {
    ($key:literal,$title:literal,$input:ident,$output:ident,$handler:ident) => {
        Operation {
            key: $key,
            title: $title,
            summary: $title,
            keywords: &[
                "product",
                "definition",
                "formula",
                "routing",
                "resource",
                "bom",
            ],
            capability: VIEW,
            input: $input,
            output: $output,
            handler: Handler::Read(&Read::$handler),
            channels: Channels::Every,
            step_up: &[],
        }
    };
}

macro_rules! write_op {
    ($key:literal,$title:literal,$summary:literal,$input:ident,$handler:ident) => {
        Operation {
            key: $key,
            title: $title,
            summary: $summary,
            keywords: &[
                "product",
                "definition",
                "formula",
                "routing",
                "resource",
                "bom",
            ],
            capability: MANAGE,
            input: $input,
            output: record_output,
            handler: Handler::SafeWrite(&Write::$handler),
            channels: Channels::Every,
            step_up: &[],
        }
    };
}

inventory::submit! { Contribution::new(DEFINITIONS,"factory/product_definition",Provenance {
    module:"factory/product_definition",source:file!(),line:line!(),
}, &Definitions {
    operations: &[
        read_op!("factory.product_definition.definition.list", "List product definitions", company_list, list_output, Definitions),
        read_op!("factory.product_definition.definition.get", "Read a product definition", product_ref, record_output, Definition),
        read_op!("factory.product_definition.resource_type.list", "List resource types", company_list, list_output, ResourceTypes),
        read_op!("factory.product_definition.resource_type.get", "Read a resource type", resource_type_ref, record_output, ResourceType),
        read_op!("factory.product_definition.resource.list", "List resources", company_list, list_output, Resources),
        read_op!("factory.product_definition.resource.get", "Read a resource", resource_ref, record_output, Resource),
        read_op!("factory.product_definition.formula.list", "List formula revisions", product_ref, list_output, Formulas),
        read_op!("factory.product_definition.formula.get", "Read a formula revision", revision_ref, record_output, Formula),
        read_op!("factory.product_definition.routing.list", "List routing revisions", product_ref, list_output, Routings),
        read_op!("factory.product_definition.routing.get", "Read a routing revision", revision_ref, record_output, Routing),
        write_op!("factory.product_definition.definition.create", "Create a product definition", "Link an active Core goods product to the Inventory item it yields.", definition_create_input, CreateDefinition),
        write_op!("factory.product_definition.formula.publish", "Publish a formula revision", "Publish an immutable formula revision with ingredient lines, outputs, and process properties.", formula_publish_input, PublishFormula),
        write_op!("factory.product_definition.routing.publish", "Publish a routing revision", "Publish an immutable routing revision with ordered operations and allowed resources.", routing_publish_input, PublishRouting),
        write_op!("factory.product_definition.resource_type.create", "Create a resource type", "Define a company resource type and its typed property definitions.", resource_type_create_input, CreateResourceType),
        write_op!("factory.product_definition.resource_type.update", "Update a resource type", "Update an active resource type's code, name, or unused property definitions.", resource_type_update_input, UpdateResourceType),
        write_op!("factory.product_definition.resource_type.retire", "Retire a resource type", "Retire a resource type that has no active resources.", resource_type_ref, RetireResourceType),
        write_op!("factory.product_definition.resource.create", "Create a resource", "Register a manufacturing resource with typed properties.", resource_create_input, CreateResource),
        write_op!("factory.product_definition.resource.update", "Update a resource", "Update an active resource's code, name, or properties.", resource_update_input, UpdateResource),
        write_op!("factory.product_definition.resource.retire", "Retire a resource", "Retire a manufacturing resource so new routings cannot allow it.", resource_ref, RetireResource),
    ],
    guides: &[Guide {
        key: "factory.product_definition",
        title: "Product definitions, formulas, routings, and resources",
        summary: "Manage resource types, resources, product definitions, and immutable formula and routing revisions.",
        keywords: &["product", "definition", "formula", "routing", "resource", "bom", "properties"],
        capability: VIEW,
        body: "Every operation names company_id. Core owns product identity (code, name, unit); Factory links an active Core goods product to the Inventory item it yields through definition.create.\n\nFormula revisions are immutable and versioned per product. Publish a new revision through formula.publish with lines (each naming item_id, unit_id, role input or output, positive decimal quantity string, optional output_role on outputs, and optional material_hold_rule on inputs) and optional process_config (process_family, properties for company-defined physical and technical specifications, tolerances, output_roles, material_hold_rules). At least one output line must match the definition's output item.\n\nRouting revisions are independently versioned and immutable. Publish through routing.publish with ordered operations (unique code, positive unique sequence, inputs, nonempty outputs, nonempty allowed_resource_ids) and optional process_config. Compatibility between a formula version and routing version is checked when selecting revisions for a production order.\n\nResource types define typed properties shared with Inventory's property validator. Property definitions freeze once any resource uses the type. Writes are reviewed safe writes requiring factory.product-definition.configuration.manage.",
    }],
}) }
