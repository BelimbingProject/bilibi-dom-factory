//! What Inventory adds to the shared catalogs (Bilimbi
//! `Bilimbi.Factory.Inventory.Contributions`): Belimbing's item master
//! capabilities under their durable keys, the Factory menu, and the company
//! settings the item master reads.
use bilibi_authz::{
    CapabilityDefinition as C, OptionalCapabilities, RoleDefinition, SystemPrincipalDefinition,
    VocabularyContribution, OPTIONAL_CAPABILITIES, VOCABULARY,
};
use bilibi_menu::{MenuItem, Requirement};
use bilibi_module_registry::{
    contributions::{Access, Method, Route, ROUTES},
    Contribution, Provenance,
};
use bilibi_settings::{Definition, Editor, ScopeKind, Setting, Validator, ValueType, DEFINITIONS};
use serde_json::{json, Value};

pub(crate) const ITEM_CREATE: &str = "commerce.inventory.item.create";
pub(crate) const ITEM_LIST: &str = "commerce.inventory.item.list";
pub(crate) const ITEM_UPDATE: &str = "commerce.inventory.item.update";
pub(crate) const ITEM_VIEW: &str = "commerce.inventory.item.view";
pub(crate) const MANAGE_ALL: &str = "commerce.inventory.manage";
pub(crate) const CONFIGURATION_VIEW: &str = "factory.inventory.configuration.view";
pub(crate) const CONFIGURATION_MANAGE: &str = "factory.inventory.configuration.manage";
const CAPABILITIES: [&str; 7] = [
    ITEM_CREATE,
    ITEM_LIST,
    ITEM_UPDATE,
    ITEM_VIEW,
    MANAGE_ALL,
    CONFIGURATION_VIEW,
    CONFIGURATION_MANAGE,
];

/// The settings naming a company's item status vocabulary and default item
/// currency. Both default to nothing on purpose: the vocabulary and the
/// currency are a company's configuration, never Inventory's.
pub(crate) const ITEM_STATUSES_KEY: &str = "factory.inventory.item_statuses";
pub(crate) const DEFAULT_CURRENCY_KEY: &str = "factory.inventory.default_currency_code";
/// Location code stock leaves when a tracked finished good is delivered.
pub(crate) const DELIVERY_LOCATION_KEY: &str = "factory.inventory.delivery_location_code";
/// Default location code where received purchase order goods are stocked.
pub(crate) const RECEIVING_LOCATION_KEY: &str = "factory.inventory.receiving_location_code";
/// Dedicated location code where returned Commerce sales goods are stocked.
pub(crate) const RETURN_LOCATION_KEY: &str = "factory.inventory.return_location_code";
/// Posts delivery deductions and purchase receipt stock movements. The declaration grants nothing by itself.
pub(crate) const DELIVERY_PRINCIPAL: &str = "factory-inventory";

macro_rules! provenance {
    () => {
        Provenance {
            module: "factory/inventory",
            source: file!(),
            line: line!(),
        }
    };
}

// `tenant_owner` receives the whole set, as Bilimbi's role map grants it.
inventory::submit! { Contribution::new(VOCABULARY, "factory/inventory", provenance!(), &VocabularyContribution {
    domains: &["commerce", "factory"],
    verbs: &[],
    capabilities: &[C::tenant(ITEM_CREATE), C::tenant(ITEM_LIST), C::tenant(ITEM_UPDATE), C::tenant(ITEM_VIEW), C::tenant(MANAGE_ALL), C::tenant(CONFIGURATION_VIEW), C::tenant(CONFIGURATION_MANAGE)],
    roles: &[RoleDefinition { code: "tenant_owner", name: "Tenant Owner", description: "Contributed system role; reconciled explicitly", grant_all: false, capabilities: &CAPABILITIES }, RoleDefinition::staff(&CAPABILITIES)],
    system_principals: &[SystemPrincipalDefinition { name: DELIVERY_PRINCIPAL, capabilities: &[CONFIGURATION_MANAGE] }],
}) }
inventory::submit! { Contribution::new(OPTIONAL_CAPABILITIES, "factory-inventory:supply_chain_purchasing", provenance!(), &OptionalCapabilities {
    principal: DELIVERY_PRINCIPAL,
    module: "supply_chain/purchasing",
    capabilities: &["supply-chain.purchasing.view"],
    standing: true,
}) }

bilibi_menu::contribute!(
    "factory/inventory",
    MenuItem::container("production.settings", "Settings")
        .icon("cog-6-tooth")
        .under("production")
        .order(90)
);
bilibi_menu::contribute!(
    "factory/inventory",
    MenuItem::page("production.settings.units", "Units", "/factory/units")
        .company_scoped()
        .under("production.settings")
        .requires(Requirement::Capability(CONFIGURATION_VIEW))
        .order(20)
);
bilibi_menu::contribute!(
    "factory/inventory",
    MenuItem::page("production.materials", "Materials", "/factory/materials")
        .company_scoped()
        .under("production")
        .requires(Requirement::Capability(CONFIGURATION_VIEW))
        .order(20)
);
bilibi_menu::contribute!(
    "factory/inventory",
    MenuItem::page("production.stock", "Stock", "/factory/stock")
        .company_scoped()
        .under("production")
        .requires(Requirement::Capability(CONFIGURATION_VIEW))
        .order(12)
);
bilibi_menu::contribute!(
    "factory/inventory",
    MenuItem::page("production.lots", "Lots", "/factory/lots")
        .company_scoped()
        .under("production")
        .requires(Requirement::Capability(CONFIGURATION_VIEW))
        .order(14)
);
bilibi_menu::contribute!(
    "factory/inventory",
    MenuItem::page("production.valuation", "Valuation", "/factory/valuation")
        .company_scoped()
        .under("production")
        .requires(Requirement::Capability(CONFIGURATION_VIEW))
        .order(25)
);

const TENANT_OR_COMPANY: &[ScopeKind] = &[ScopeKind::Tenant, ScopeKind::Company];

/// A vocabulary is an ordered list of distinct, unpadded, non-blank statuses.
pub(crate) fn statuses_valid(value: &Value) -> bool {
    value.is_null()
        || value.as_array().is_some_and(|statuses| {
            !statuses.is_empty()
                && statuses.iter().enumerate().all(|(index, status)| {
                    status.as_str().is_some_and(|status| {
                        !status.is_empty()
                            && status == status.trim()
                            && status.chars().count() <= 255
                    }) && !statuses[..index].contains(status)
                })
        })
}

/// A location code as stored: already upper case, unpadded, 1–64 characters.
pub(crate) fn delivery_location_valid(value: &Value) -> bool {
    value.is_null()
        || value.as_str().is_some_and(|code| {
            let length = code.chars().count();
            (1..=64).contains(&length)
                && code == code.trim()
                && code == code.to_uppercase()
                && code.chars().all(|character| !character.is_control())
        })
}

/// An ISO 4217 shaped code: three upper-case ASCII letters.
pub(crate) fn currency_valid(value: &Value) -> bool {
    value.is_null()
        || value.as_str().is_some_and(|code| {
            code.len() == 3 && code.bytes().all(|byte| byte.is_ascii_uppercase())
        })
}

inventory::submit! { Contribution::new(DEFINITIONS, ITEM_STATUSES_KEY, provenance!(), &Setting::Definition(Definition {
    value_type: ValueType::Array, scopes: TENANT_OR_COMPANY, default: || Value::Null, nullable: true, encrypted: false, minimum: None, maximum: None,
    validator: Some(Validator { accepts: statuses_valid, message: "Give distinct, non-blank statuses, or none" }),
    editor: Some(Editor { group: "Factory", label: "Item statuses", help: "The statuses an item may hold, in order; the first is the default. Unset, any non-blank status is accepted.", capability: Some(CONFIGURATION_MANAGE), reveal_duration_ms: 5_000 }),
})) }
inventory::submit! { Contribution::new(DEFINITIONS, DEFAULT_CURRENCY_KEY, provenance!(), &Setting::Definition(Definition {
    value_type: ValueType::String, scopes: TENANT_OR_COMPANY, default: || json!(null), nullable: true, encrypted: false, minimum: None, maximum: None,
    validator: Some(Validator { accepts: currency_valid, message: "Give a three-letter currency code, or none" }),
    editor: Some(Editor { group: "Factory", label: "Default item currency", help: "ISO 4217 code an item takes when none is given. Unset, each item names its own.", capability: Some(CONFIGURATION_MANAGE), reveal_duration_ms: 5_000 }),
})) }
inventory::submit! { Contribution::new(DEFINITIONS, DELIVERY_LOCATION_KEY, provenance!(), &Setting::Definition(Definition {
    value_type: ValueType::String, scopes: TENANT_OR_COMPANY, default: || json!(null), nullable: true, encrypted: false, minimum: None, maximum: None,
    validator: Some(Validator { accepts: delivery_location_valid, message: "Enter a location code in uppercase, or leave this empty" }),
    editor: Some(Editor { group: "Factory", label: "Finished goods issue location", help: "Enter the location code stock should leave when a tracked finished good is delivered. Example: MAIN. Leave this empty and deliveries of those goods wait until you set it.", capability: Some(CONFIGURATION_MANAGE), reveal_duration_ms: 5_000 }),
})) }
inventory::submit! { Contribution::new(DEFINITIONS, RECEIVING_LOCATION_KEY, provenance!(), &Setting::Definition(Definition {
    value_type: ValueType::String, scopes: TENANT_OR_COMPANY, default: || json!(null), nullable: true, encrypted: false, minimum: None, maximum: None,
    validator: Some(Validator { accepts: delivery_location_valid, message: "Enter a location code in uppercase, or leave this empty" }),
    editor: Some(Editor { group: "Factory", label: "Purchase receiving location", help: "Enter the default location code where received purchase order goods are stocked when a receipt does not name one. Example: RECEIVING. Leave empty to send receipts without a location to receiving exceptions.", capability: Some(CONFIGURATION_MANAGE), reveal_duration_ms: 5_000 }),
})) }
inventory::submit! { Contribution::new(DEFINITIONS, RETURN_LOCATION_KEY, provenance!(), &Setting::Definition(Definition {
    value_type: ValueType::String, scopes: TENANT_OR_COMPANY, default: || json!(null), nullable: true, encrypted: false, minimum: None, maximum: None,
    validator: Some(Validator { accepts: delivery_location_valid, message: "Enter a location code in uppercase, or leave this empty" }),
    editor: Some(Editor { group: "Factory", label: "Sales return location", help: "Enter the location code where returned goods from Commerce sales returns are stocked. Example: RETURNS. Returned goods stay segregated here until inspected; leave empty to hold sales returns as exceptions.", capability: Some(CONFIGURATION_MANAGE), reveal_duration_ms: 5_000 }),
})) }

// Bilimbi `priv/web_routes.exs`: five pages behind the configuration view
// capability. Each is checked again on every live event.
macro_rules! page {
    ($id:literal, $path:literal, $operation:literal) => {
        inventory::submit! { Contribution::new(ROUTES, $id, provenance!(), &Route { company_scope: bilibi_module_registry::contributions::CompanyScope::Company,
            method: Method::Get, path: $path, service: crate::web::SERVICE, operation: $operation,
            access: Access::Capability(CONFIGURATION_VIEW), framed: true,
        }) }
    };
}
page!(
    "factory/inventory.material_types",
    "/factory/material-types",
    "material_types"
);
page!("factory/inventory.units", "/factory/units", "units");
page!(
    "factory/inventory.item_settings",
    "/factory/item-settings",
    "item_settings"
);
page!(
    "factory/inventory.conversions",
    "/factory/conversions",
    "conversions"
);
page!(
    "factory/inventory.materials",
    "/factory/materials",
    "materials"
);
page!(
    "factory/inventory.valuation",
    "/factory/valuation",
    "valuation"
);
page!(
    "factory/inventory.closings",
    "/factory/closings",
    "closings"
);
page!("factory/inventory.stock", "/factory/stock", "stock");
page!(
    "factory/inventory.movement",
    "/factory/stock/{id}",
    "movement"
);
page!("factory/inventory.lots", "/factory/lots", "lots");
page!("factory/inventory.lot", "/factory/lots/{id}", "lot");

// Every Inventory page write goes through its shared operation. One event
// may name create and update: the page picks from the editor it has open.
inventory::submit! { Contribution::new(bilibi_module_registry::contributions::PAGE_WRITES, crate::web::SERVICE, provenance!(), &bilibi_module_registry::contributions::PageWrites {
    service: crate::web::SERVICE,
    contracts: &[
        ("save_unit", "factory.inventory.unit.create"),
        ("save_unit", "factory.inventory.unit.rename"),
        ("retire_unit", "factory.inventory.unit.retire"),
        ("save_type", "factory.inventory.material_type.create"),
        ("save_type", "factory.inventory.material_type.update"),
        ("retire_type", "factory.inventory.material_type.retire"),
        ("save_material", "factory.inventory.material.create"),
        ("save_material", "factory.inventory.material.update"),
        ("retire_material", "factory.inventory.material.retire"),
        ("save_conversion", "factory.inventory.conversion.define"),
        ("save_settings", "factory.inventory.item_settings.configure"),
        ("save_cost_basis", crate::agent_valuation::COST_BASIS_CONTRACT),
        ("commit_closing", crate::agent_valuation::CLOSING_RECORD_CONTRACT),
        ("record_receipt", "factory.inventory.receipt.record"),
        ("record_transfer", "factory.inventory.transfer.record"),
        ("record_consumption", "factory.inventory.consumption.record"),
        ("record_count", "factory.inventory.correction.record"),
        ("create_location", "factory.inventory.location.create"),
        ("save_receiving_location", crate::agent_receiving::RECEIVING_LOCATION_CONFIGURE),
        ("retry_purchase_receipt", crate::agent_receiving::PURCHASE_RECEIPT_RETRY),
        ("resolve_purchase_receipt", crate::agent_receiving::PURCHASE_RECEIPT_RETRY),
        ("acknowledge_purchase_receipt", crate::agent_receiving::PURCHASE_RECEIPT_ACKNOWLEDGE),
        ("retry_warehouse_transfer", crate::agent_transfer::WAREHOUSE_TRANSFER_RETRY),
        ("resolve_warehouse_transfer", crate::agent_transfer::WAREHOUSE_TRANSFER_RETRY),
        ("acknowledge_warehouse_transfer", crate::agent_transfer::WAREHOUSE_TRANSFER_ACKNOWLEDGE),
        ("save_return_location", crate::agent_sales_return::RETURN_LOCATION_CONFIGURE),
        ("retry_sales_return", crate::agent_sales_return::SALES_RETURN_RETRY),
        ("resolve_sales_return", crate::agent_sales_return::SALES_RETURN_RETRY),
        ("acknowledge_sales_return", crate::agent_sales_return::SALES_RETURN_ACKNOWLEDGE),
        ("retry_landed_cost", crate::agent_landed_cost::LANDED_COST_RETRY),
        ("acknowledge_landed_cost", crate::agent_landed_cost::LANDED_COST_ACKNOWLEDGE),
    ],
    pending: bilibi_module_registry::contributions::Pending::None,
}) }
