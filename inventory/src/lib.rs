//! Factory Inventory (`factory/inventory`): the item master and its company
//! settings, units of measure, stock locations, material types, material
//! identity and versioned unit conversions behind one facade, [`Inventory`].
//! Schema, SQL, validation and helpers stay private to this crate. The
//! Material Transaction ledger records stock movements without changing
//! earlier observations, with lot and unit genealogy, and takes production
//! postings only from a registered [`PostingAuthority`].
//!
//! Every operation takes the sealed [`Scope`] and a company ID. A read needs
//! its view capability (`factory.inventory.configuration.view`, or
//! `commerce.inventory.item.list`/`.view` for the item master) and a live
//! company of the scope's tenant; a write needs its manage capability
//! (`factory.inventory.configuration.manage`, or
//! `commerce.inventory.item.create`/`.update`), the company as an authorized
//! target, and a company that is not archived, and runs in one audited
//! `MutationBoundary` transaction. A record of another company is reported as
//! not found. Explicit production imports use their registered authority's
//! import grant for completion postings and immutable evidence reads instead
//! of configuration grants; see [`ProductionImport`].
use bilibi_database::{Db, MutationBoundary, MutationTransaction};
use bilibi_module_registry::{Layer, Module, Service};
use bilibi_settings::Settings;
use bilibi_tenancy::{Authentication, Scope};
use std::sync::Arc;

mod access;
mod accounting_events;
mod agent_identity;
mod agent_operations;
mod agent_receiving;
mod agent_transfer;
mod agent_valuation;
mod authority;
mod balance;
mod catalog_agent;
mod closing;
mod closing_read;
mod contributions;
mod conversions;
mod delivery;
mod error;
mod genealogy;
mod import;
mod items;
mod ledger;
mod ledger_math;
mod ledger_request;
mod locations;
mod material_types;
mod materials;
mod posting_cost;
mod property;
mod receiving;
mod revaluation;
mod settings;
mod transfer;
mod units;
mod valuation;
mod valuation_model;
mod web;

pub use accounting_events::{InventoryRole, COST_POSTED_EVENT, COST_REVERSED_EVENT};
pub use authority::{PostingAuthority, ProductionImport, POSTING_AUTHORITIES};
pub use balance::{Balance, BalanceConversion, CrossUnitBalance, UnitBalance};
pub use conversions::Conversion;
pub use delivery::{SUBSCRIBER as DELIVERY_SUBSCRIBER, WORKER_ID as DELIVERY_WORKER};
pub use error::{Error, FieldError};
pub use genealogy::{Identity, IdentityPosition, ListedIdentity, Trace, TraceLink};
pub use items::{Item, ItemUpdate, NewItem};
pub use ledger::{Entry, GenealogyLink, MaterialTransaction, StockPosition};
use ledger_request::TransactionKind;
pub use ledger_request::{
    Dimension, DimensionName, DimensionProvenance, IdentityKind, LengthUnit, NewIdentity,
    Observation, PostingRequest, ReceiptMeasurement, StockLine, UnitVariance, Variance,
};
pub use locations::{Location, NewLocation};
pub use material_types::{MaterialType, MaterialTypeUpdate, NewMaterialType};
pub use materials::{Material, MaterialTyping};
pub use property::{PropertyDefinition, VALUE_TYPES};
pub use receiving::{
    PurchaseReceipt, PurchaseReceiptKind, PurchaseReceiptStatus, ResolvePurchaseReceipt,
    SUBSCRIBER as RECEIVING_SUBSCRIBER, WORKER_ID as RECEIVING_WORKER,
};
pub use rust_decimal::Decimal;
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
const MAXIMUM_LIMIT: i64 = 500;

const CATALOG_ROWS: Option<i64> = Some(MAXIMUM_LIMIT);

/// A list's row cap: 100 by default, 500 at most.
fn limit(requested: Option<i64>) -> Result<i64> {
    match requested.unwrap_or(DEFAULT_LIMIT) {
        limit @ 1..=MAXIMUM_LIMIT => Ok(limit),
        _ => Err(bilibi_database::Error::Invalid.into()),
    }
}

pub struct Inventory {
    mutations: Arc<MutationBoundary>,
    pub(crate) settings: Arc<Settings>,
    authentication: Arc<Authentication>,
    pub(crate) ports: Arc<bilibi_ports::Ports>,
    pub(crate) events: Arc<bilibi_events::Events>,
    /// The production posting authorities contributed at link time.
    authorities: Vec<&'static PostingAuthority>,
}

type Result<T> = std::result::Result<T, Error>;

/// A pooled connection for a read, as `&tokio_postgres::Client`.
macro_rules! connection {
    ($db:ident, $name:ident) => {
        let $name = $db.get().await.map_err(bilibi_database::Error::from)?;
        let $name: &tokio_postgres::Client = $name;
    };
}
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

impl Inventory {
    /// One posting in one audited transaction; `authority` is already proven
    /// registered when present.
    async fn post(
        &self,
        db: &mut Db,
        scope: &Scope,
        company_id: i64,
        kind: TransactionKind,
        request: &PostingRequest,
        authority: Option<&'static PostingAuthority>,
    ) -> Result<MaterialTransaction> {
        let action = match (kind, authority.is_some()) {
            (TransactionKind::Receipt, _) => "factory.inventory.record_receipt",
            (TransactionKind::Transfer, _) => "factory.inventory.record_transfer",
            (TransactionKind::Consumption, false) => "factory.inventory.record_consumption",
            (TransactionKind::Consumption, true) => {
                "factory.inventory.record_production_consumption"
            }
            (TransactionKind::Output, _) => "factory.inventory.record_output",
            (TransactionKind::Correction, false) => "factory.inventory.record_correction",
            (TransactionKind::Correction, true) => "factory.inventory.record_production_correction",
            (TransactionKind::Transform, _) => "factory.inventory.record_transform",
        };
        let client = db.get_mut().await.map_err(bilibi_database::Error::from)?;
        let mut tx = self
            .mutations
            .begin(client, scope.mutation_context(action))
            .await?;
        match ledger::post(
            &mut tx,
            &self.settings,
            &self.events,
            scope,
            company_id,
            kind,
            request,
            authority,
            None,
        )
        .await
        {
            Ok(saved) => {
                tx.commit().await?;
                Ok(saved)
            }
            Err(error) => {
                tx.rollback().await?;
                Err(error)
            }
        }
    }

    /// The four production postings on the caller's open audited transaction,
    /// for a module whose own record must commit with the posting or not at
    /// all (Production Execution's operation completion). The caller began
    /// `tx` with its own audit action; Inventory still checks its own write
    /// capability and company lock, and `authority` must be registered.
    async fn post_on(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        company_id: i64,
        kind: TransactionKind,
        request: &PostingRequest,
        authority: &'static PostingAuthority,
    ) -> Result<MaterialTransaction> {
        let authority = self.registered(authority)?;
        ledger::post(
            tx,
            &self.settings,
            &self.events,
            scope,
            company_id,
            kind,
            request,
            authority,
            None,
        )
        .await
    }

    /// [`Inventory::record_production_consumption`] on the caller's transaction.
    pub async fn record_production_consumption_on(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        company_id: i64,
        request: &PostingRequest,
        authority: &'static PostingAuthority,
    ) -> Result<MaterialTransaction> {
        self.post_on(
            tx,
            scope,
            company_id,
            TransactionKind::Consumption,
            request,
            authority,
        )
        .await
    }

    /// [`Inventory::record_output`] on the caller's transaction.
    pub async fn record_output_on(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        company_id: i64,
        request: &PostingRequest,
        authority: &'static PostingAuthority,
    ) -> Result<MaterialTransaction> {
        self.post_on(
            tx,
            scope,
            company_id,
            TransactionKind::Output,
            request,
            authority,
        )
        .await
    }

    /// [`Inventory::record_production_correction`] on the caller's transaction.
    pub async fn record_production_correction_on(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        company_id: i64,
        request: &PostingRequest,
        authority: &'static PostingAuthority,
    ) -> Result<MaterialTransaction> {
        self.post_on(
            tx,
            scope,
            company_id,
            TransactionKind::Correction,
            request,
            authority,
        )
        .await
    }

    /// [`Inventory::record_transform`] on the caller's transaction.
    pub async fn record_transform_on(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        company_id: i64,
        request: &PostingRequest,
        authority: &'static PostingAuthority,
    ) -> Result<MaterialTransaction> {
        self.post_on(
            tx,
            scope,
            company_id,
            TransactionKind::Transform,
            request,
            authority,
        )
        .await
    }

    /// The authority itself when it is a registered contribution's payload.
    fn registered(
        &self,
        authority: &'static PostingAuthority,
    ) -> Result<Option<&'static PostingAuthority>> {
        if self.posting_authority_registered(authority) {
            Ok(Some(authority))
        } else {
            Err(Error::UnregisteredPostingAuthority)
        }
    }

    /// Whether `authority` is a production posting authority contributed to
    /// [`POSTING_AUTHORITIES`]: the contributed static itself, never an
    /// equal value built elsewhere. Only a module of Inventory's own
    /// container may contribute one; any other fails boot.
    pub fn posting_authority_registered(&self, authority: &PostingAuthority) -> bool {
        self.authorities
            .iter()
            .any(|registered| std::ptr::eq(*registered, authority))
    }

    /// Receives stock with source evidence and an optional weigh ticket. A
    /// line may create a lot or unit identity (`identity`).
    pub async fn record_receipt(
        &self,
        db: &mut bilibi_database::Db,
        scope: &Scope,
        company_id: i64,
        request: &PostingRequest,
    ) -> Result<MaterialTransaction> {
        self.post(
            db,
            scope,
            company_id,
            TransactionKind::Receipt,
            request,
            None,
        )
        .await
    }

    /// Moves stock between distinct locations, preserving its recorded basis
    /// and any identity a line cites.
    pub async fn record_transfer(
        &self,
        db: &mut bilibi_database::Db,
        scope: &Scope,
        company_id: i64,
        request: &PostingRequest,
    ) -> Result<MaterialTransaction> {
        self.post(
            db,
            scope,
            company_id,
            TransactionKind::Transfer,
            request,
            None,
        )
        .await
    }

    /// Draws stock under locks; concurrent requests cannot spend it twice.
    /// Consumption against production context goes through
    /// [`Inventory::record_production_consumption`].
    pub async fn record_consumption(
        &self,
        db: &mut bilibi_database::Db,
        scope: &Scope,
        company_id: i64,
        request: &PostingRequest,
    ) -> Result<MaterialTransaction> {
        self.post(
            db,
            scope,
            company_id,
            TransactionKind::Consumption,
            request,
            None,
        )
        .await
    }

    /// Consumption that may carry production context, posted by a
    /// registered `authority`.
    pub async fn record_production_consumption(
        &self,
        db: &mut bilibi_database::Db,
        scope: &Scope,
        company_id: i64,
        request: &PostingRequest,
        authority: &'static PostingAuthority,
    ) -> Result<MaterialTransaction> {
        let authority = self.registered(authority)?;
        self.post(
            db,
            scope,
            company_id,
            TransactionKind::Consumption,
            request,
            authority,
        )
        .await
    }

    /// Production output into stock, posted by a registered `authority`. A
    /// line may create a lot or unit identity.
    pub async fn record_output(
        &self,
        db: &mut bilibi_database::Db,
        scope: &Scope,
        company_id: i64,
        request: &PostingRequest,
        authority: &'static PostingAuthority,
    ) -> Result<MaterialTransaction> {
        let authority = self.registered(authority)?;
        self.post(
            db,
            scope,
            company_id,
            TransactionKind::Output,
            request,
            authority,
        )
        .await
    }

    /// Appends signed adjustments with a reason and an original transaction.
    /// Corrections may adjust a retired material; ordinary postings may not.
    /// A transaction that needed a posting authority is corrected through
    /// [`Inventory::record_production_correction`].
    pub async fn record_correction(
        &self,
        db: &mut bilibi_database::Db,
        scope: &Scope,
        company_id: i64,
        request: &PostingRequest,
    ) -> Result<MaterialTransaction> {
        self.post(
            db,
            scope,
            company_id,
            TransactionKind::Correction,
            request,
            None,
        )
        .await
    }

    /// Corrects any recorded transaction, including one that needed a
    /// posting authority, posted by a registered `authority`.
    pub async fn record_production_correction(
        &self,
        db: &mut bilibi_database::Db,
        scope: &Scope,
        company_id: i64,
        request: &PostingRequest,
        authority: &'static PostingAuthority,
    ) -> Result<MaterialTransaction> {
        let authority = self.registered(authority)?;
        self.post(
            db,
            scope,
            company_id,
            TransactionKind::Correction,
            request,
            authority,
        )
        .await
    }

    /// A material transform: `inputs` drawn from stock and `outputs` put
    /// into stock, committed with their genealogy links as one transaction,
    /// posted by a registered `authority`. Each native unit balances on its
    /// own; one whose inputs and outputs differ records the difference as a
    /// variance entry and needs `variance` evidence (`Variance required`),
    /// and evidence no difference uses is `No variance`.
    pub async fn record_transform(
        &self,
        db: &mut bilibi_database::Db,
        scope: &Scope,
        company_id: i64,
        request: &PostingRequest,
        authority: &'static PostingAuthority,
    ) -> Result<MaterialTransaction> {
        let authority = self.registered(authority)?;
        self.post(
            db,
            scope,
            company_id,
            TransactionKind::Transform,
            request,
            authority,
        )
        .await
    }

    /// One lot or unit identity inside the company.
    pub async fn get_identity(
        &self,
        db: &Db,
        scope: &Scope,
        company_id: i64,
        identity_id: i64,
    ) -> Result<Identity> {
        connection!(db, client);
        self.get_identity_on(client, scope, company_id, identity_id)
            .await
    }

    /// Reads an identity on a sibling's mutation connection, retaining scope
    /// and authorization and seeing any earlier posting in that transaction.
    pub async fn get_identity_on(
        &self,
        client: &(impl tokio_postgres::GenericClient + Sync),
        scope: &Scope,
        company_id: i64,
        identity_id: i64,
    ) -> Result<Identity> {
        genealogy::get(client, scope, company_id, identity_id).await
    }

    /// The latest effective time at or before `until` at which stock of the
    /// identity was added by a receipt, output or transform, on a sibling's
    /// mutation connection; a hold ages from it, not from the identity's source.
    pub async fn get_identity_last_added_on(
        &self,
        client: &(impl tokio_postgres::GenericClient + Sync),
        scope: &Scope,
        company_id: i64,
        identity_id: i64,
        until: std::time::SystemTime,
    ) -> Result<Option<std::time::SystemTime>> {
        genealogy::last_added(client, scope, company_id, identity_id, until).await
    }

    /// The identity's positive stock positions by location; empty once none
    /// remains in stock.
    pub async fn get_identity_positions(
        &self,
        db: &Db,
        scope: &Scope,
        company_id: i64,
        identity_id: i64,
    ) -> Result<Vec<IdentityPosition>> {
        connection!(db, client);
        self.get_identity_positions_on(client, scope, company_id, identity_id)
            .await
    }

    async fn get_identity_positions_on(
        &self,
        client: &tokio_postgres::Client,
        scope: &Scope,
        company_id: i64,
        identity_id: i64,
    ) -> Result<Vec<IdentityPosition>> {
        genealogy::positions(client, scope, company_id, identity_id).await
    }

    /// Follows transform links from an output toward its source receipts.
    pub async fn trace_backward(
        &self,
        db: &Db,
        scope: &Scope,
        company_id: i64,
        identity_id: i64,
    ) -> Result<Trace> {
        connection!(db, client);
        self.trace_backward_on(client, scope, company_id, identity_id)
            .await
    }

    /// Backward trace on the caller's connection, with ordinary read authorization.
    pub async fn trace_backward_on(
        &self,
        client: &(impl tokio_postgres::GenericClient + Sync),
        scope: &Scope,
        company_id: i64,
        identity_id: i64,
    ) -> Result<Trace> {
        genealogy::trace(
            client,
            scope,
            company_id,
            identity_id,
            genealogy::Direction::Backward,
        )
        .await
    }

    /// Follows transform links from a receipt toward descendant outputs.
    pub async fn trace_forward(
        &self,
        db: &Db,
        scope: &Scope,
        company_id: i64,
        identity_id: i64,
    ) -> Result<Trace> {
        connection!(db, client);
        self.trace_forward_on(client, scope, company_id, identity_id)
            .await
    }

    async fn trace_forward_on(
        &self,
        client: &tokio_postgres::Client,
        scope: &Scope,
        company_id: i64,
        identity_id: i64,
    ) -> Result<Trace> {
        genealogy::trace(
            client,
            scope,
            company_id,
            identity_id,
            genealogy::Direction::Forward,
        )
        .await
    }

    /// The consumptions and transforms that drew the identity, in ID order,
    /// including consumption that created no link.
    pub async fn list_identity_draws(
        &self,
        db: &Db,
        scope: &Scope,
        company_id: i64,
        identity_id: i64,
    ) -> Result<Vec<MaterialTransaction>> {
        connection!(db, client);
        self.list_identity_draws_on(client, scope, company_id, identity_id)
            .await
    }

    async fn list_identity_draws_on(
        &self,
        client: &tokio_postgres::Client,
        scope: &Scope,
        company_id: i64,
        identity_id: i64,
    ) -> Result<Vec<MaterialTransaction>> {
        genealogy::draws(client, scope, company_id, identity_id).await
    }

    /// The corrections of a transaction, following corrections of
    /// corrections, in ID order.
    pub async fn list_corrections(
        &self,
        db: &Db,
        scope: &Scope,
        company_id: i64,
        transaction_id: i64,
    ) -> Result<Vec<MaterialTransaction>> {
        connection!(db, client);
        self.list_corrections_on(client, scope, company_id, transaction_id)
            .await
    }

    async fn list_corrections_on(
        &self,
        client: &tokio_postgres::Client,
        scope: &Scope,
        company_id: i64,
        transaction_id: i64,
    ) -> Result<Vec<MaterialTransaction>> {
        ledger::corrections(client, scope, company_id, transaction_id).await
    }

    /// A transaction's material balance net of its corrections, per native
    /// unit and across units; see [`Balance`].
    pub async fn get_transaction_balance(
        &self,
        db: &Db,
        scope: &Scope,
        company_id: i64,
        transaction_id: i64,
    ) -> Result<Balance> {
        connection!(db, client);
        self.get_transaction_balance_on(client, scope, company_id, transaction_id)
            .await
    }

    async fn get_transaction_balance_on(
        &self,
        client: &tokio_postgres::Client,
        scope: &Scope,
        company_id: i64,
        transaction_id: i64,
    ) -> Result<Balance> {
        balance::read(client, scope, company_id, transaction_id).await
    }

    pub async fn get_transaction(
        &self,
        db: &Db,
        scope: &Scope,
        company_id: i64,
        transaction_id: i64,
    ) -> Result<MaterialTransaction> {
        connection!(db, client);
        self.get_transaction_on(client, scope, company_id, transaction_id)
            .await
    }

    /// Reads immutable posting evidence on a sibling's mutation connection,
    /// retaining authorization without acquiring a second pooled connection.
    pub async fn get_transaction_on(
        &self,
        client: &(impl tokio_postgres::GenericClient + Sync),
        scope: &Scope,
        company_id: i64,
        transaction_id: i64,
    ) -> Result<MaterialTransaction> {
        ledger::get(client, scope, company_id, transaction_id).await
    }

    /// Most recent IDs first, optionally containing one item and one movement
    /// kind (`count` is a correction posted from a counted quantity). 100 by
    /// default, 500 at most.
    pub async fn list_transactions(
        &self,
        db: &Db,
        scope: &Scope,
        company_id: i64,
        item_id: Option<i64>,
        kind: Option<&str>,
        limit: Option<i64>,
    ) -> Result<Vec<MaterialTransaction>> {
        connection!(db, client);
        self.list_transactions_on(client, scope, company_id, item_id, kind, limit)
            .await
    }

    /// Movements across the companies the role allows. An empty slice returns
    /// no rows. Company 0 is never queried, and a desk is not required.
    pub async fn list_transactions_in(
        &self,
        db: &Db,
        scope: &Scope,
        companies: &[i64],
        item_id: Option<i64>,
        kind: Option<&str>,
        limit: Option<i64>,
    ) -> Result<Vec<MaterialTransaction>> {
        connection!(db, client);
        ledger::list_in(client, scope, companies, item_id, kind, limit).await
    }

    async fn list_transactions_on(
        &self,
        client: &tokio_postgres::Client,
        scope: &Scope,
        company_id: i64,
        item_id: Option<i64>,
        kind: Option<&str>,
        limit: Option<i64>,
    ) -> Result<Vec<MaterialTransaction>> {
        ledger::list(client, scope, company_id, item_id, kind, limit).await
    }

    /// Lots and units ordered by code. Status is available or depleted from
    /// stock positions, never a stored flag.
    pub async fn list_identities(
        &self,
        db: &Db,
        scope: &Scope,
        company_id: i64,
        item_id: Option<i64>,
        kind: Option<&str>,
        status: Option<&str>,
        limit: Option<i64>,
    ) -> Result<Vec<ListedIdentity>> {
        connection!(db, client);
        self.list_identities_on(client, scope, company_id, item_id, kind, status, limit)
            .await
    }

    async fn list_identities_on(
        &self,
        client: &tokio_postgres::Client,
        scope: &Scope,
        company_id: i64,
        item_id: Option<i64>,
        kind: Option<&str>,
        status: Option<&str>,
        limit: Option<i64>,
    ) -> Result<Vec<ListedIdentity>> {
        genealogy::list_identities(client, scope, company_id, item_id, kind, status, limit).await
    }

    /// `counted` minus `book` in PostgreSQL. Both are non-negative decimal strings.
    pub async fn quantity_delta(
        &self,
        db: &Db,
        scope: &Scope,
        company_id: i64,
        counted: &str,
        book: &str,
    ) -> Result<String> {
        connection!(db, client);
        ledger_math::quantity_delta(client, scope, company_id, counted, book).await
    }

    /// Whether two quantity strings are the same number.
    pub async fn same_quantity(
        &self,
        db: &Db,
        scope: &Scope,
        company_id: i64,
        left: &str,
        right: &str,
    ) -> Result<bool> {
        connection!(db, client);
        ledger_math::same_quantity(client, scope, company_id, left, right).await
    }

    pub async fn get_stock_position(
        &self,
        db: &Db,
        scope: &Scope,
        company_id: i64,
        item_id: i64,
        location_id: i64,
    ) -> Result<StockPosition> {
        connection!(db, client);
        self.get_stock_position_on(client, scope, company_id, item_id, location_id)
            .await
    }

    async fn get_stock_position_on(
        &self,
        client: &tokio_postgres::Client,
        scope: &Scope,
        company_id: i64,
        item_id: i64,
        location_id: i64,
    ) -> Result<StockPosition> {
        ledger::position(client, scope, company_id, item_id, location_id).await
    }

    /// Unidentified stock of `item` at `location`: entries whose identity is null.
    pub(crate) async fn get_unidentified_stock_position(
        &self,
        db: &Db,
        scope: &Scope,
        company_id: i64,
        item_id: i64,
        location_id: i64,
    ) -> Result<StockPosition> {
        connection!(db, client);
        ledger::unidentified_position(client, scope, company_id, item_id, location_id).await
    }

    /// The shared company-defined property vocabulary for material and resource types.
    pub fn normalize_property_definitions(
        definitions: &[PropertyDefinition],
    ) -> Result<Vec<PropertyDefinition>> {
        property::normalize(definitions)
    }

    /// Validates and normalizes values with the same rules as material properties.
    pub fn validate_property_values(
        definitions: &[PropertyDefinition],
        values: &Map<String, Value>,
    ) -> Result<Map<String, Value>> {
        property::validate(definitions, values)
    }

    /// Reads on a sibling's transaction, retaining Inventory authorization and
    /// seeing pending writes without acquiring another pool connection.
    pub async fn get_item_on(
        &self,
        client: &(impl tokio_postgres::GenericClient + Sync),
        scope: &Scope,
        company_id: i64,
        id: i64,
    ) -> Result<Item> {
        items::get(client, scope, company_id, id).await
    }

    /// Transaction-aware material read; see [`Inventory::get_item_on`].
    pub async fn get_material_on(
        &self,
        client: &(impl tokio_postgres::GenericClient + Sync),
        scope: &Scope,
        company_id: i64,
        id: i64,
    ) -> Result<Material> {
        materials::get(client, scope, company_id, id).await
    }

    /// Transaction-aware unit read; see [`Inventory::get_item_on`].
    pub async fn get_unit_on(
        &self,
        client: &(impl tokio_postgres::GenericClient + Sync),
        scope: &Scope,
        company_id: i64,
        id: i64,
    ) -> Result<Unit> {
        units::get(client, scope, company_id, id).await
    }

    /// The company's units ordered by code, at most `limit` (default 100,
    /// maximum 500).
    pub async fn list_units(
        &self,
        db: &Db,
        scope: &Scope,
        company_id: i64,
        limit: Option<i64>,
    ) -> Result<Vec<Unit>> {
        connection!(db, client);
        units::list(client, scope, company_id, limit).await
    }

    pub async fn get_unit(
        &self,
        db: &Db,
        scope: &Scope,
        company_id: i64,
        unit_id: i64,
    ) -> Result<Unit> {
        connection!(db, client);
        units::get(client, scope, company_id, unit_id).await
    }

    pub async fn create_unit(
        &self,
        db: &mut Db,
        scope: &Scope,
        company_id: i64,
        new: &NewUnit,
    ) -> Result<Unit> {
        audited!(self, db, scope, "factory.inventory.create_unit", |tx| {
            units::create(&mut tx, scope, company_id, new).await
        })
    }

    /// Renames a unit. Its code stays stable in conversion and posting history.
    pub async fn rename_unit(
        &self,
        db: &mut Db,
        scope: &Scope,
        company_id: i64,
        unit_id: i64,
        name: &str,
    ) -> Result<Unit> {
        audited!(self, db, scope, "factory.inventory.rename_unit", |tx| {
            units::rename(&mut tx, scope, company_id, unit_id, name).await
        })
    }

    /// Retires a unit while preserving its id in conversions and postings.
    pub async fn retire_unit(
        &self,
        db: &mut Db,
        scope: &Scope,
        company_id: i64,
        unit_id: i64,
    ) -> Result<Unit> {
        audited!(self, db, scope, "factory.inventory.retire_unit", |tx| {
            units::retire(&mut tx, scope, company_id, unit_id).await
        })
    }

    /// The company's stock locations ordered by code, at most `limit`
    /// (default 100, maximum 500).
    pub async fn list_locations(
        &self,
        db: &Db,
        scope: &Scope,
        company_id: i64,
        limit: Option<i64>,
    ) -> Result<Vec<Location>> {
        connection!(db, client);
        self.list_locations_on(client, scope, company_id, limit)
            .await
    }

    async fn list_locations_on(
        &self,
        client: &tokio_postgres::Client,
        scope: &Scope,
        company_id: i64,
        limit: Option<i64>,
    ) -> Result<Vec<Location>> {
        locations::list(client, scope, company_id, limit).await
    }

    pub async fn get_location(
        &self,
        db: &Db,
        scope: &Scope,
        company_id: i64,
        location_id: i64,
    ) -> Result<Location> {
        connection!(db, client);
        self.get_location_on(client, scope, company_id, location_id)
            .await
    }

    async fn get_location_on(
        &self,
        client: &tokio_postgres::Client,
        scope: &Scope,
        company_id: i64,
        location_id: i64,
    ) -> Result<Location> {
        locations::get(client, scope, company_id, location_id).await
    }

    pub async fn create_location(
        &self,
        db: &mut Db,
        scope: &Scope,
        company_id: i64,
        new: &NewLocation,
    ) -> Result<Location> {
        audited!(self, db, scope, "factory.inventory.create_location", |tx| {
            locations::create(&mut tx, scope, company_id, new).await
        })
    }
    /// The company's items ordered by SKU, optionally of one `status`, at
    /// most `limit` (default 100, maximum 500).
    pub async fn list_items(
        &self,
        db: &Db,
        scope: &Scope,
        company_id: i64,
        status: Option<&str>,
        limit: Option<i64>,
    ) -> Result<Vec<Item>> {
        connection!(db, client);
        items::list(client, scope, company_id, status, limit).await
    }

    pub async fn get_item(
        &self,
        db: &Db,
        scope: &Scope,
        company_id: i64,
        item_id: i64,
    ) -> Result<Item> {
        connection!(db, client);
        items::get(client, scope, company_id, item_id).await
    }

    /// Reads an item by SKU. SKUs are stored upper-case, so the lookup is too.
    pub async fn get_item_by_sku(
        &self,
        db: &Db,
        scope: &Scope,
        company_id: i64,
        sku: &str,
    ) -> Result<Item> {
        connection!(db, client);
        items::get_by_sku(client, scope, company_id, sku).await
    }

    /// Creates an item master row with Belimbing's create rules and the
    /// company's item settings ([`Inventory::item_settings`]).
    pub async fn create_item(
        &self,
        db: &mut Db,
        scope: &Scope,
        company_id: i64,
        new: &NewItem,
    ) -> Result<Item> {
        audited!(self, db, scope, "factory.inventory.create_item", |tx| {
            items::create(&mut tx, &self.settings, scope, company_id, new).await
        })
    }

    /// Defines a company material type. Its property definitions stop
    /// changing once a material uses it, so recorded values keep their meaning.
    pub async fn create_material_type(
        &self,
        db: &mut Db,
        scope: &Scope,
        company_id: i64,
        new: &NewMaterialType,
    ) -> Result<MaterialType> {
        audited!(
            self,
            db,
            scope,
            "factory.inventory.create_material_type",
            |tx| { material_types::create(&mut tx, scope, company_id, new).await }
        )
    }

    pub async fn get_material_type(
        &self,
        db: &Db,
        scope: &Scope,
        company_id: i64,
        material_type_id: i64,
    ) -> Result<MaterialType> {
        connection!(db, client);
        material_types::get(client, scope, company_id, material_type_id).await
    }

    /// The company's material types ordered by code, at most `limit`
    /// (default 100, maximum 500).
    pub async fn list_material_types(
        &self,
        db: &Db,
        scope: &Scope,
        company_id: i64,
        limit: Option<i64>,
    ) -> Result<Vec<MaterialType>> {
        connection!(db, client);
        material_types::list(client, scope, company_id, limit).await
    }

    /// Updates a material type. Property definitions cannot change after a
    /// material uses the type; a retired type takes no edit.
    pub async fn update_material_type(
        &self,
        db: &mut Db,
        scope: &Scope,
        company_id: i64,
        material_type_id: i64,
        update: &MaterialTypeUpdate,
    ) -> Result<MaterialType> {
        audited!(
            self,
            db,
            scope,
            "factory.inventory.update_material_type",
            |tx| {
                material_types::update(&mut tx, scope, company_id, material_type_id, update).await
            }
        )
    }

    /// Retires a material type without removing historical references.
    pub async fn retire_material_type(
        &self,
        db: &mut Db,
        scope: &Scope,
        company_id: i64,
        material_type_id: i64,
    ) -> Result<MaterialType> {
        audited!(
            self,
            db,
            scope,
            "factory.inventory.retire_material_type",
            |tx| { material_types::retire(&mut tx, scope, company_id, material_type_id).await }
        )
    }

    /// Makes an item a stocked material held in `native_unit_id`. An item is
    /// registered once and its native unit never changes, because every
    /// quantity recorded for it is in that unit. A type of another company is
    /// not found; values the type does not define, a missing required value,
    /// or a value of the wrong type are invalid properties.
    pub async fn register_material(
        &self,
        db: &mut Db,
        scope: &Scope,
        company_id: i64,
        item_id: i64,
        native_unit_id: i64,
        typing: &MaterialTyping,
    ) -> Result<Material> {
        audited!(
            self,
            db,
            scope,
            "factory.inventory.register_material",
            |tx| {
                materials::register(&mut tx, scope, company_id, item_id, native_unit_id, typing)
                    .await
            }
        )
    }

    /// Creates an item and registers it as a material atomically; needs
    /// `commerce.inventory.item.create` as well.
    pub async fn create_material(
        &self,
        db: &mut Db,
        scope: &Scope,
        company_id: i64,
        item: &NewItem,
        native_unit_id: i64,
        typing: &MaterialTyping,
    ) -> Result<Material> {
        audited!(self, db, scope, "factory.inventory.create_material", |tx| {
            materials::create(
                &mut tx,
                &self.settings,
                scope,
                company_id,
                item,
                native_unit_id,
                typing,
            )
            .await
        })
    }

    pub async fn get_material(
        &self,
        db: &Db,
        scope: &Scope,
        company_id: i64,
        item_id: i64,
    ) -> Result<Material> {
        connection!(db, client);
        materials::get(client, scope, company_id, item_id).await
    }

    /// The company's materials by item SKU, at most `limit` (default 100,
    /// maximum 500).
    pub async fn list_materials(
        &self,
        db: &Db,
        scope: &Scope,
        company_id: i64,
        limit: Option<i64>,
    ) -> Result<Vec<Material>> {
        connection!(db, client);
        materials::list(client, scope, company_id, limit).await
    }

    /// Updates an item's editable details and the material's typed values,
    /// preserving its native unit and type; needs
    /// `commerce.inventory.item.update` as well. A retired material takes no
    /// update.
    pub async fn update_material(
        &self,
        db: &mut Db,
        scope: &Scope,
        company_id: i64,
        item_id: i64,
        item: &ItemUpdate,
        properties: &Map<String, Value>,
    ) -> Result<Material> {
        audited!(self, db, scope, "factory.inventory.update_material", |tx| {
            materials::update(
                &mut tx,
                &self.settings,
                scope,
                company_id,
                item_id,
                item,
                properties,
            )
            .await
        })
    }

    /// Sets or clears a material's per-material inventory account role
    /// override.
    pub async fn set_material_inventory_role(
        &self,
        db: &mut Db,
        scope: &Scope,
        company_id: i64,
        item_id: i64,
        inventory_role: Option<InventoryRole>,
    ) -> Result<Material> {
        audited!(
            self,
            db,
            scope,
            "factory.inventory.set_material_inventory_role",
            |tx| {
                materials::set_inventory_role(&mut tx, scope, company_id, item_id, inventory_role)
                    .await
            }
        )
    }

    /// Retires a material, preserving its posting history.
    pub async fn retire_material(
        &self,
        db: &mut Db,
        scope: &Scope,
        company_id: i64,
        item_id: i64,
    ) -> Result<Material> {
        audited!(self, db, scope, "factory.inventory.retire_material", |tx| {
            materials::retire(&mut tx, scope, company_id, item_id).await
        })
    }

    /// Defines the next version of an item's conversion from `unit_id` to
    /// its native unit: one `unit_id` equals `factor` native units, a positive
    /// decimal with at most 12 decimal places. Earlier versions stay readable;
    /// the new version becomes current.
    pub async fn define_conversion(
        &self,
        db: &mut Db,
        scope: &Scope,
        company_id: i64,
        item_id: i64,
        unit_id: i64,
        factor: Decimal,
    ) -> Result<Conversion> {
        audited!(
            self,
            db,
            scope,
            "factory.inventory.define_conversion",
            |tx| {
                conversions::define(&mut tx, scope, company_id, item_id, unit_id, factor).await
            }
        )
    }

    /// Every version of an item's conversions, by unit code then version.
    pub async fn list_conversions(
        &self,
        db: &Db,
        scope: &Scope,
        company_id: i64,
        item_id: i64,
    ) -> Result<Vec<Conversion>> {
        connection!(db, client);
        conversions::list(client, scope, company_id, item_id).await
    }

    /// Read a conversion on the caller's connection, with ordinary read authorization.
    pub async fn get_conversion_on(
        &self,
        client: &(impl tokio_postgres::GenericClient + Sync),
        scope: &Scope,
        company_id: i64,
        item_id: i64,
        unit_id: i64,
        version: Option<i32>,
    ) -> Result<Conversion> {
        conversions::get(client, scope, company_id, item_id, unit_id, version).await
    }

    /// An item's conversion from `unit_id`: the current version, or the one
    /// `version` names.
    pub async fn get_conversion(
        &self,
        db: &Db,
        scope: &Scope,
        company_id: i64,
        item_id: i64,
        unit_id: i64,
        version: Option<i32>,
    ) -> Result<Conversion> {
        connection!(db, client);
        conversions::get(client, scope, company_id, item_id, unit_id, version).await
    }
}

inventory::submit! {
    Module {
        id: "factory/inventory",
        layer: Layer::Domains,
        dependencies: &[
            "base/agent_api", "base/authz", "base/database", "base/datetime", "base/events",
            "base/locale", "base/menu", "base/module_registry", "base/party_ids", "base/ports",
            "base/queue", "base/settings", "base/tenancy", "base/ui", "core/company",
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
        ],
        services: &[Service {
            id: SERVICE,
            factory: |services| {
                let inventory = Arc::new(Inventory {
                    mutations: services.get("base/database.mutations")?,
                    settings: services.get("base/settings.store")?,
                    authentication: services.get("base/tenancy.authentication")?,
                    ports: services.get(bilibi_ports::SERVICE)?,
                    events: services.get(bilibi_events::SERVICE)?,
                    // Services.catalog is published after factories, as Settings notes.
                    authorities: authority::registered(
                        bilibi_module_registry::Catalog::discover(&bilibi_module_registry::discover()?)?
                            .entries::<PostingAuthority>(POSTING_AUTHORITIES)?,
                    )?,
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
        }],
    }
}
