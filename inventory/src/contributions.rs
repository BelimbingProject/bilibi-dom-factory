//! What Inventory adds to the shared catalogs (Bilimbi
//! `Bilimbi.Factory.Inventory.Contributions`): Belimbing's item master
//! capabilities under their durable keys, the Factory menu, and the company
//! settings the item master reads.
use bilibi_authz::{
    CapabilityDefinition as C, OptionalCapabilities, OrdinaryJobs, RoleDefinition,
    SystemPrincipalDefinition, VocabularyContribution, OPTIONAL_CAPABILITIES, ORDINARY_JOBS,
    VOCABULARY,
};
use bilibi_menu::{MenuItem, Requirement};
use bilibi_module_registry::{
    contributions::{Access, Embed, EmbedContext, Method, Route, EMBEDS, ROUTES},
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
pub(crate) const CATALOG_MANAGE: &str = "factory.inventory.catalog.manage";
pub(crate) const DELIVERY_VIEW: &str = "factory.inventory.delivery.view";
pub(crate) const STOCK_POST: &str = "factory.inventory.stock.post";
pub(crate) const PRODUCTION_POST: &str = "factory.inventory.production.post";
pub(crate) const VALUATION_VIEW: &str = "factory.inventory.valuation.view";
/// Type a cost, settle a cost basis, post landed costs and close a period.
pub(crate) const VALUATION_MANAGE: &str = "factory.inventory.valuation.manage";

const CAPABILITIES: &[&str] = &[
    ITEM_CREATE,
    ITEM_LIST,
    ITEM_UPDATE,
    ITEM_VIEW,
    MANAGE_ALL,
    CONFIGURATION_VIEW,
    CONFIGURATION_MANAGE,
    CATALOG_MANAGE,
    DELIVERY_VIEW,
    STOCK_POST,
    PRODUCTION_POST,
    VALUATION_VIEW,
    VALUATION_MANAGE,
];

/// The settings naming a company's item status vocabulary and default item
/// currency. Both default to nothing on purpose: the vocabulary and the
/// currency are a company's configuration, never Inventory's.
pub(crate) const ITEM_STATUSES_KEY: &str = "factory.inventory.item_statuses";
pub(crate) const DEFAULT_CURRENCY_KEY: &str = "factory.inventory.default_currency_code";
/// Location code stock leaves when stocked goods are delivered.
pub(crate) const DELIVERY_LOCATION_KEY: &str = "factory.inventory.delivery_location_code";
/// Default location code where received purchase order goods are stocked.
pub(crate) const RECEIVING_LOCATION_KEY: &str = "factory.inventory.receiving_location_code";
/// Dedicated location code where returned Commerce sales goods are stocked.
pub(crate) const RETURN_LOCATION_KEY: &str = "factory.inventory.return_location_code";
/// Posts delivery deductions and purchase receipt stock movements.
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
    verbs: &["post"],
    capabilities: &[
        C::tenant(ITEM_CREATE), C::company(ITEM_LIST), C::tenant(ITEM_UPDATE),
        C::company(ITEM_VIEW), C::tenant(MANAGE_ALL), C::company(CONFIGURATION_VIEW).describe("See materials and stock quantities"),
        C::tenant(CONFIGURATION_MANAGE), C::tenant(CATALOG_MANAGE),
        C::company(DELIVERY_VIEW), C::company(STOCK_POST).describe("Record stock movements"),
        C::tenant(PRODUCTION_POST).describe("Record production stock"), C::tenant(VALUATION_VIEW).describe("See stock costs and value"),
        C::tenant(VALUATION_MANAGE).describe("Enter stock costs and close costing periods"),
    ],
    roles: &[
        RoleDefinition::extension("tenant_owner", CAPABILITIES),
        RoleDefinition::extension(bilibi_company::SALES_ROLE, &[DELIVERY_VIEW]),
        RoleDefinition::extension("engineering", &[CONFIGURATION_VIEW, CATALOG_MANAGE, ITEM_CREATE, ITEM_LIST, ITEM_UPDATE, ITEM_VIEW]),
        RoleDefinition::extension("production", &[CONFIGURATION_VIEW, ITEM_LIST, ITEM_VIEW, PRODUCTION_POST]),
        // Supply Chain and Finance contribute the same codes and names. Authz
        // unions the grants, and a standalone mount still has each assignable
        // role.
        RoleDefinition {
            code: "warehouse", name: "Warehouse",
            description: "Receive goods, transfer stock, pick and pack shipments.",
            grant_all: false, capabilities: &[CONFIGURATION_VIEW, ITEM_LIST, ITEM_VIEW, STOCK_POST],
        },
        RoleDefinition {
            code: "finance", name: "Finance",
            description: "Keep the books, issue invoices, pay suppliers, post payroll, approve journals and close periods.",
            grant_all: false,
            capabilities: &[
                CONFIGURATION_VIEW,
                ITEM_LIST,
                ITEM_VIEW,
                VALUATION_VIEW,
                VALUATION_MANAGE,
                CONFIGURATION_MANAGE,
            ],
        },
    ],
    system_principals: &[SystemPrincipalDefinition { name: DELIVERY_PRINCIPAL, capabilities: &[CONFIGURATION_MANAGE, VALUATION_MANAGE, STOCK_POST, bilibi_product::VIEW] }],
}) }
// Ordinary business jobs: an administrator may maintain these accounts. Finance
// stays unmarked, so an account holding it keeps the Owner's checks.
inventory::submit! { Contribution::new(ORDINARY_JOBS, "factory/inventory", provenance!(), &OrdinaryJobs(&["engineering", "production", "warehouse"])) }
inventory::submit! { Contribution::new(OPTIONAL_CAPABILITIES, "factory-inventory:supply_chain_purchasing", provenance!(), &OptionalCapabilities {
    principal: DELIVERY_PRINCIPAL,
    module: "supply_chain/purchasing",
    capabilities: &["supply-chain.purchasing.view"],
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
        .requires(Requirement::Capability(VALUATION_VIEW))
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
    editor: Some(Editor { group: "Factory", label: "Material statuses", help: "Allowed material statuses in order, defaulting to the first (leave empty to allow any status).", capability: Some(CONFIGURATION_MANAGE), reveal_duration_ms: 5_000 }),
})) }
inventory::submit! { Contribution::new(DEFINITIONS, DEFAULT_CURRENCY_KEY, provenance!(), &Setting::Definition(Definition {
    value_type: ValueType::String, scopes: TENANT_OR_COMPANY, default: || json!(null), nullable: true, encrypted: false, minimum: None, maximum: None,
    validator: Some(Validator { accepts: currency_valid, message: "Give a three-letter currency code, or none" }),
    editor: Some(Editor { group: "Factory", label: "Default material currency", help: "Default three-letter currency code for new materials when none is given.", capability: Some(CONFIGURATION_MANAGE), reveal_duration_ms: 5_000 }),
})) }
inventory::submit! { Contribution::new(DEFINITIONS, DELIVERY_LOCATION_KEY, provenance!(), &Setting::Definition(Definition {
    value_type: ValueType::String, scopes: TENANT_OR_COMPANY, default: || json!(null), nullable: true, encrypted: false, minimum: None, maximum: None,
    validator: Some(Validator { accepts: delivery_location_valid, message: "Enter a location code in uppercase, or leave this empty" }),
    editor: Some(Editor { group: "Factory", label: "Finished goods issue location", help: "Choose a default if you have more than one location.", capability: Some(CONFIGURATION_MANAGE), reveal_duration_ms: 5_000 }),
})) }
inventory::submit! { Contribution::new(DEFINITIONS, RECEIVING_LOCATION_KEY, provenance!(), &Setting::Definition(Definition {
    value_type: ValueType::String, scopes: TENANT_OR_COMPANY, default: || json!(null), nullable: true, encrypted: false, minimum: None, maximum: None,
    validator: Some(Validator { accepts: delivery_location_valid, message: "Enter a location code in uppercase, or leave this empty" }),
    editor: Some(Editor { group: "Factory", label: "Purchase receiving location", help: "Choose a default if you have more than one location.", capability: Some(CONFIGURATION_MANAGE), reveal_duration_ms: 5_000 }),
})) }
inventory::submit! { Contribution::new(DEFINITIONS, RETURN_LOCATION_KEY, provenance!(), &Setting::Definition(Definition {
    value_type: ValueType::String, scopes: TENANT_OR_COMPANY, default: || json!(null), nullable: true, encrypted: false, minimum: None, maximum: None,
    validator: Some(Validator { accepts: delivery_location_valid, message: "Enter a location code in uppercase, or leave this empty" }),
    editor: Some(Editor { group: "Factory", label: "Sales return location", help: "Location code holding Commerce sales returns until inspected, such as RETURNS, or leave empty to hold them as exceptions.", capability: Some(CONFIGURATION_MANAGE), reveal_duration_ms: 5_000 }),
})) }

macro_rules! stock_panel {
    ($id:literal, $kind:literal, $op:literal, $access:expr) => {
        inventory::submit! { Contribution::new(EMBEDS, $id, provenance!(), &Embed {
            slot: "record.stock",
            context: EmbedContext::Record {kind:$kind},
            service: crate::web::SERVICE,
            operation: $op,
            access: $access,
        }) }
    };
}
stock_panel!(
    "factory/inventory.order_stock",
    "commerce/sales.order",
    "order-stock",
    Access::AnyOf(&[CONFIGURATION_VIEW, DELIVERY_VIEW])
);
stock_panel!(
    "factory/inventory.delivery_stock",
    "commerce/sales.delivery",
    "delivery-stock",
    Access::AnyOf(&[CONFIGURATION_VIEW, DELIVERY_VIEW])
);
stock_panel!(
    "factory/inventory.receipt_stock",
    "supply_chain/receiving.receipt",
    "receipt-stock",
    Access::Capability(CONFIGURATION_VIEW)
);
// The receipt places its detail panels below history. Keep a jump to
// unposted lines beside the receipt number, including on a phone.
inventory::submit! { Contribution::new(EMBEDS, "factory/inventory.receipt_warning", provenance!(), &Embed {
    slot: "record.receiving_receipt.actions",
    context: EmbedContext::Record {kind:"supply_chain/receiving.receipt"},
    service: crate::web::SERVICE,
    operation: "receipt-warning",
    access: Access::Capability(CONFIGURATION_VIEW),
}) }
stock_panel!(
    "factory/inventory.return_stock",
    "supply_chain/purchasing.return",
    "return-stock",
    Access::Capability(CONFIGURATION_VIEW)
);

// Keep the route and live checks aligned.
macro_rules! page {
    ($id:literal, $path:literal, $operation:literal) => {
        page!($id, $path, $operation, CONFIGURATION_VIEW);
    };
    ($id:literal, $path:literal, $operation:literal, $key:ident) => {
        inventory::submit! { Contribution::new(ROUTES, $id, provenance!(), &Route { company_scope: bilibi_module_registry::contributions::CompanyScope::Company,
            method: Method::Get, path: $path, service: crate::web::SERVICE, operation: $operation,
            access: Access::Capability($key), framed: true,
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
    "valuation",
    VALUATION_VIEW
);
page!(
    "factory/inventory.closings",
    "/factory/closings",
    "closings",
    VALUATION_VIEW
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
        ("save_cost_basis", crate::agent_valuation::COST_BASIS_CONTRACT),
        ("commit_closing", crate::agent_valuation::CLOSING_RECORD_CONTRACT),
        ("record_receipt", "factory.inventory.receipt.record"),
        ("record_transfer", "factory.inventory.transfer.record"),
        ("record_consumption", "factory.inventory.consumption.record"),
        ("record_count", "factory.inventory.correction.record"),
        ("create_location", "factory.inventory.location.create"),
        ("retry_stock_line", crate::agent_receiving::RETRY_STOCK_LINE),
        ("save_issue_location", crate::agent_receiving::ISSUE_LOCATION_CONFIGURE),
        ("save_receiving_location", crate::agent_receiving::RECEIVING_LOCATION_CONFIGURE),
        ("retry_delivery", "factory.inventory.delivery_deduction.retry"),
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
