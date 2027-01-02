//! Factory Inventory (`factory/inventory`): the item master and its company
//! settings, units of measure, stock locations, material types, material
//! identity and versioned unit conversions behind one facade, [`Inventory`].
//! Schema, SQL, validation and helpers stay private to this crate. The
//! Material Transaction ledger records stock movements without changing
//! earlier observations, with lot and unit genealogy, and takes production
//! postings only from a registered [`PostingAuthority`].
//!
//! Every operation checks its capability for the explicit operating company.
//! Inventory separates catalog maintenance, movement and production posting,
//! valuation reads, cost entry and closing, and configuration management.
//! Writes run in one audited `MutationBoundary` transaction. A record of
//! another company is reported as not found. Explicit production imports use
//! their registered authority's import grant for completion postings and
//! immutable evidence reads instead of configuration grants; see
//! [`ProductionImport`].
use bilibi_database::MutationBoundary;
use bilibi_module_registry::{Layer, Module, Service};
use bilibi_settings::Settings;
use bilibi_tenancy::Scope;
use std::sync::Arc;

mod access;
mod accounting_events;
mod agent_identity;
mod agent_landed_cost;
mod agent_operations;
mod agent_receiving;
mod agent_sales_return;
mod agent_transfer;
mod agent_valuation;
mod authority;
mod balance;
mod catalog;
mod catalog_agent;
mod closing;
mod closing_read;
mod contributions;
mod conversions;
mod cost_basis;
mod delivery;
mod error;
mod event_fields;
mod genealogy;
mod history;
mod import;
mod items;
mod landed_cost;
mod ledger;
mod ledger_math;
mod ledger_reads;
mod ledger_request;
mod list_pages;
mod locations;
mod material_types;
mod materials;
mod money;
mod movements;
mod order_costs;
mod order_output;
mod posting;
mod posting_cost;
mod property;
mod receiving;
mod revaluation;
mod sales_line_cost;
mod sales_return;
mod sales_stock;
mod settings;
mod stock_holds;
mod stock_status;
mod transfer;
mod units;
mod valuation;
mod valuation_model;
mod web;

pub use accounting_events::{InventoryRole, COST_POSTED_EVENT, COST_REVERSED_EVENT};
pub use authority::{PostingAuthority, ProductionImport, POSTING_AUTHORITIES};
pub use balance::{Balance, BalanceConversion, CrossUnitBalance, UnitBalance};
pub use conversions::Conversion;
pub use delivery::{
    DeliveryDeduction, DeliveryLot, SUBSCRIBER as DELIVERY_SUBSCRIBER, WORKER_ID as DELIVERY_WORKER,
};
pub use error::{Error, FieldError};
pub use genealogy::{Identity, IdentityPosition, ListedIdentity, Trace, TraceLink};
pub use items::{Item, ItemUpdate, NewItem};
pub use landed_cost::{
    LandedCostEvent, LandedCostEventKind, LandedCostEventStatus,
    SUBSCRIBER as LANDED_COST_SUBSCRIBER, WORKER_ID as LANDED_COST_WORKER,
};
pub use ledger::{Entry, GenealogyLink, MaterialTransaction, StockPosition};
pub(crate) use ledger_request::TransactionKind;
pub use ledger_request::{
    Dimension, DimensionName, DimensionProvenance, IdentityKind, LengthUnit, NewIdentity,
    Observation, PostingRequest, ReceiptMeasurement, StockLine, UnitVariance, Variance,
};
pub use locations::{Location, NewLocation};
pub use material_types::{MaterialType, MaterialTypeUpdate, NewMaterialType};
pub use materials::{Material, MaterialTyping};
pub use movements::StockMovement;
pub use order_costs::OrderCostSummary;
pub use order_output::OrderOutputWastage;
pub use property::{PropertyDefinition, VALUE_TYPES};
pub use receiving::{
    PurchaseReceipt, PurchaseReceiptKind, PurchaseReceiptStatus, ResolvePurchaseReceipt,
    SUBSCRIBER as RECEIVING_SUBSCRIBER, WORKER_ID as RECEIVING_WORKER,
};
pub use rust_decimal::Decimal;
pub use sales_return::{
    ResolveSalesReturn, SalesReturn, SalesReturnStatus, SUBSCRIBER as SALES_RETURN_SUBSCRIBER,
    WORKER_ID as SALES_RETURN_WORKER,
};
pub use serde_json::{Map, Value};
pub use settings::ItemSettings;
pub use transfer::{
    ResolveWarehouseTransfer, WarehouseTransfer, WarehouseTransferKind, WarehouseTransferStatus,
    SUBSCRIBER as TRANSFER_SUBSCRIBER, WORKER_ID as TRANSFER_WORKER,
};
pub use units::{NewUnit, Unit};
pub use valuation_model::*;

/// The service ID of [`Inventory`].
pub const SERVICE: &str = "factory/inventory.inventory";

const DEFAULT_LIMIT: i64 = 100;
pub(crate) const MAXIMUM_LIMIT: i64 = 500;

const CATALOG_ROWS: Option<i64> = Some(MAXIMUM_LIMIT);

/// A list's row cap: 100 by default, 500 at most.
fn limit(requested: Option<i64>) -> Result<i64> {
    match requested.unwrap_or(DEFAULT_LIMIT) {
        limit @ 1..=MAXIMUM_LIMIT => Ok(limit),
        _ => Err(bilibi_database::Error::Invalid.into()),
    }
}

/// A list search needle: trimmed, lower case, at most 200 characters.
pub(crate) fn needle(raw: &str) -> String {
    raw.trim().to_lowercase().chars().take(200).collect()
}

pub struct Inventory {
    pub(crate) mutations: Arc<MutationBoundary>,
    pub(crate) settings: Arc<Settings>,
    authentication: Arc<bilibi_tenancy::Authentication>,
    products: Arc<bilibi_product::Products>,
    pub(crate) currencies: Arc<bilibi_currency::Currencies>,
    pub(crate) ports: Arc<bilibi_ports::Ports>,
    pub(crate) events: accounting_events::CostOutbox,
    receipt_updates: tokio::sync::broadcast::Sender<bilibi_ui::page::Change>,
    /// The production posting authorities contributed at link time.
    pub(crate) authorities: Vec<&'static PostingAuthority>,
}

pub(crate) type Result<T> = std::result::Result<T, Error>;

/// A pooled connection for a read, as `&tokio_postgres::Client`.
macro_rules! connection {
    ($db:ident, $name:ident) => {
        let $name = $db.get().await.map_err(bilibi_database::Error::from)?;
        let $name: &tokio_postgres::Client = $name;
    };
}
pub(crate) use connection;

/// An audited write: one `MutationBoundary` transaction around `$write`,
/// committed only when it saved.
macro_rules! audited {
    ($self:ident, $db:ident, $scope:ident, $action:literal, |$tx:ident| $write:expr) => {{
        let client = $db.get_mut().await.map_err(bilibi_database::Error::from)?;
        let mut $tx = $self
            .mutations
            .begin(client, $scope.mutation_context($action))
            .await?;
        let saved = $write;
        match saved {
            Ok(saved) => {
                $tx.commit().await?;
                Ok(saved)
            }
            Err(error) => {
                $tx.rollback().await?;
                Err(error)
            }
        }
    }};
}
pub(crate) use audited;

inventory::submit! {
    Module {
        id: "factory/inventory",
        layer: Layer::Domains,
        dependencies: &[
            "base/agent_api", "base/authz", "base/database", "base/datetime", "base/events",
            "base/locale", "base/menu", "base/module_registry", "base/party_ids", "base/ports",
            "base/queue", "base/settings", "base/tenancy", "base/ui", "core/company",
            "core/currency", "core/product",
        ],
        migrations: &[
            (
                "factory-inventory-001-units-locations",
                include_str!("../migrations/001-units-locations.sql"),
            ),
            (
                "factory-inventory-002-catalog",
                include_str!("../migrations/002-catalog.sql"),
            ),
            (
                "factory-inventory-003-ledger",
                include_str!("../migrations/003-ledger.sql"),
            ),
            (
                "factory-inventory-004-genealogy",
                include_str!("../migrations/004-genealogy.sql"),
            ),
            (
                "factory-inventory-005-valuation",
                include_str!("../migrations/005-valuation.sql"),
            ),
            (
                "factory-inventory-006-delivery-deductions",
                include_str!("../migrations/006-delivery-deductions.sql"),
            ),
            (
                "factory-inventory-007-receiving-receipts",
                include_str!("../migrations/007-receiving-receipts.sql"),
            ),
            (
                "factory-inventory-008-accounting-events",
                include_str!("../migrations/008-accounting-events.sql"),
            ),
            (
                "factory-inventory-009-warehouse-transfers",
                include_str!("../migrations/009-warehouse-transfers.sql"),
            ),
            (
                "factory-inventory-010-delivery-deduction-retry-before",
                include_str!("../migrations/010-delivery-deduction-retry-before.sql"),
            ),
            (
                "factory-inventory-010-delivery-deduction-retry",
                include_str!("../migrations/010-delivery-deduction-retry.sql"),
            ),
            (
                "factory-inventory-010-delivery-deduction-retry-after",
                include_str!("../migrations/010-delivery-deduction-retry-after.sql"),
            ),
            (
                "factory-inventory-011-sales-returns",
                include_str!("../migrations/011-sales-returns.sql"),
            ),
            (
                "factory-inventory-012-landed-costs",
                include_str!("../migrations/012-landed-costs.sql"),
            ),
            (
                "factory-inventory-013-movement-order",
                include_str!("../migrations/013-movement-order.sql"),
            ),
            (
                "factory-inventory-014-stock-money-rounding",
                include_str!("../migrations/014-stock-money-rounding.sql"),
            ),
            (
                "factory-inventory-015-delivery-deduction-lots",
                include_str!("../migrations/015-delivery-deduction-lots.sql"),
            ),
            (
                "factory-inventory-016-sales-return-movements",
                include_str!("../migrations/016-sales-return-movements.sql"),
            ),
            (
                "factory-inventory-017-posting-dates",
                include_str!("../migrations/017-posting-dates.sql"),
            ),
            (
                "factory-inventory-018-order-stock",
                include_str!("../migrations/018-order-stock.sql"),
            ),
            (
                "factory-inventory-019-purchase-returns",
                include_str!("../migrations/019-purchase-returns.sql"),
            ),
            (
                "factory-inventory-020-sales-return-allocations",
                include_str!("../migrations/020-sales-return-allocations.sql"),
            ),
            (
                "factory-inventory-021-returns-follow-draws",
                include_str!("../migrations/021-returns-follow-draws.sql"),
            ),
            (
                "factory-inventory-022-replay-day-maps",
                include_str!("../migrations/022-replay-day-maps.sql"),
            ),
        ],
        services: &[Service {
            id: SERVICE,
            factory: |services| {
                // Services.catalog is published after factories, as Settings notes.
                let authorities = authority::registered(
                    bilibi_module_registry::Catalog::discover(&bilibi_module_registry::discover()?)?
                        .entries::<PostingAuthority>(POSTING_AUTHORITIES)?,
                )?;
                let inventory = Arc::new(Inventory {
                    mutations: services.get("base/database.mutations")?,
                    settings: services.get("base/settings.store")?,
                    authentication: services.get("base/tenancy.authentication")?,
                    products: services.get(bilibi_product::SERVICE)?,
                    currencies: services.get(bilibi_currency::SERVICE)?,
                    ports: services.get(bilibi_ports::SERVICE)?,
                    receipt_updates: tokio::sync::broadcast::channel(64).0,
                    events: accounting_events::CostOutbox {
                        events: services.get(bilibi_events::SERVICE)?,
                        queue: services.get(bilibi_queue::SERVICE)?,
                        authorities: authorities.clone(),
                    },
                    authorities,
                });
                agent_operations::bind(inventory.clone())?;
                Ok(inventory)
            },
        }, Service {
            id: web::SERVICE,
            factory: |services| {
                Ok(Arc::new(bilibi_ui::page::PageService::<Scope, bilibi_database::Error>(
                    Arc::new(web::Pages {
                        inventory: services.get(SERVICE)?,
                        contracts: services.get(bilibi_agent_api::page::SERVICE)?,
                        display: services.get("base/datetime.display")?,
                        locales: services.get("base/locale.locales")?,
                    }),
                )))
            },
        }, Service {
            id: delivery::WORKER_SERVICE,
            factory: |services| Ok(delivery::worker_service(services.get(SERVICE)?)),
        }, Service {
            id: receiving::WORKER_SERVICE,
            factory: |services| Ok(receiving::worker_service(services.get(SERVICE)?)),
        }, Service {
            id: transfer::WORKER_SERVICE,
            factory: |services| Ok(transfer::worker_service(services.get(SERVICE)?)),
        }, Service {
            id: sales_return::WORKER_SERVICE,
            factory: |services| Ok(sales_return::worker_service(services.get(SERVICE)?)),
        }, Service {
            id: landed_cost::WORKER_SERVICE,
            factory: |services| Ok(landed_cost::worker_service(services.get(SERVICE)?)),
        }],
    }
}
