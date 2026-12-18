//! Bilimbi.Factory.ProductDefinition: company resources, the manufacturing
//! definition of a Core product, and exact, immutable formula/routing
//! revisions, with their pages (`web`).
use bilibi_database::{Db, MutationBoundary};
use bilibi_factory_inventory::Inventory;
use bilibi_module_registry::{Layer, Module, Service};
use bilibi_tenancy::Scope;
use serde::de::DeserializeOwned;
use serde_json::{json, Value};
use std::sync::Arc;
use store::Kind;

mod agent_operations;
mod contributions;
mod error;
mod model;
mod resources;
mod revisions;
mod store;
mod web;
pub use error::Error;
pub use model::{
    Definition, FormulaLine, FormulaRevision, NewDefinition, NewResource, NewResourceType,
    Operation, Resource, ResourceType, ResourceTypeUpdate, ResourceUpdate, RoutingRevision,
    SelectedRevisions,
};

pub const SERVICE: &str = "factory/product_definition.product_definition";
const PAGES: &str = "factory/product_definition.pages";
type Result<T> = std::result::Result<T, Error>;
pub struct ProductDefinition {
    mutations: Arc<MutationBoundary>,
    inventory: Arc<Inventory>,
    products: Arc<bilibi_product::Products>,
}

// Check authorization inside the transaction, before validation or mutation.
// The company lock is also Inventory's write lock, so publication cannot race
// retirement, and no company can become archived between check and commit.
macro_rules! audited {
    ($self:ident, $db:ident,$scope:ident,$company:ident,$action:literal,|$tx:ident| $body:expr) => {{
        let client = $db.get_mut().await.map_err(bilibi_database::Error::from)?;
        let mut $tx = $self
            .mutations
            .begin(client, $scope.mutation_context($action))
            .await?;
        bilibi_company::authorize_work_target($tx.sql(), $scope, $company, contributions::MANAGE)
            .await?;
        bilibi_company::require_writable($tx.sql(), $scope, $company, true).await?;
        let result: Result<_> = async { $body }.await;
        match result {
            Ok(value) => {
                $tx.commit().await?;
                Ok(value)
            }
            Err(error) => {
                $tx.rollback().await?;
                Err(error)
            }
        }
    }};
}

impl ProductDefinition {
    async fn read_client<'a>(
        &self,
        db: &'a Db,
        scope: &Scope,
        company: i64,
    ) -> Result<&'a bilibi_database::ClientWrapper> {
        let client = db.get().await.map_err(bilibi_database::Error::from)?;
        bilibi_company::authorize_work_target(&**client, scope, company, contributions::VIEW)
            .await?;
        Ok(client)
    }
    async fn get<T: DeserializeOwned>(
        &self,
        db: &bilibi_database::Db,
        scope: &Scope,
        company: i64,
        kind: Kind,
        id: i64,
    ) -> Result<T> {
        let client = self.read_client(db, scope, company).await?;
        store::fetch(&**client, scope, company, kind, id).await
    }
    async fn list<T: DeserializeOwned>(
        &self,
        db: &bilibi_database::Db,
        scope: &Scope,
        company: i64,
        kind: Kind,
        product: Option<i64>,
        limit: Option<i64>,
    ) -> Result<Vec<T>> {
        let limit = match limit.unwrap_or(100) {
            n @ 1..=500 => n,
            _ => return Err(bilibi_database::Error::Invalid.into()),
        };
        let client = self.read_client(db, scope, company).await?;
        if let Some(product) = product {
            let _: Definition =
                store::fetch(&**client, scope, company, Kind::Definition, product).await?;
        }
        store::list(&**client, scope, company, kind, product, limit).await
    }
    async fn list_page<T: DeserializeOwned>(
        &self,
        db: &bilibi_database::Db,
        scope: &Scope,
        company: i64,
        kind: Kind,
        after_id: Option<i64>,
        limit: Option<i64>,
    ) -> Result<Vec<T>> {
        let limit = match limit.unwrap_or(100) {
            n @ 1..=500 => n,
            _ => return Err(bilibi_database::Error::Invalid.into()),
        };
        let client = self.read_client(db, scope, company).await?;
        store::list_after(
            &**client,
            scope,
            company,
            kind,
            after_id.unwrap_or(0),
            limit,
        )
        .await
    }
    /// Defines how a company makes one Core product: the Inventory item it
    /// yields. The product must exist, be goods and not be retired; its code,
    /// name and unit are read from Core, never copied.
    pub async fn create_definition(
        &self,
        db: &mut Db,
        scope: &Scope,
        company: i64,
        new: &NewDefinition,
    ) -> Result<Definition> {
        audited!(
            self,
            db,
            scope,
            company,
            "factory.product_definition.create_definition",
            |tx| self
                .create_definition_inner(&mut tx, scope, company, new)
                .await
        )
    }
    /// The definition of a Core product, by the product's ID.
    pub async fn get_definition(
        &self,
        db: &bilibi_database::Db,
        scope: &Scope,
        company: i64,
        product: i64,
    ) -> Result<Definition> {
        self.get(db, scope, company, Kind::Definition, product)
            .await
    }
    pub async fn list_definitions(
        &self,
        db: &bilibi_database::Db,
        scope: &Scope,
        company: i64,
        limit: Option<i64>,
    ) -> Result<Vec<Definition>> {
        self.list(db, scope, company, Kind::Definition, None, limit)
            .await
    }
    /// One page of definitions ordered by product ID, after `after_id`
    /// (exclusive). Pass the last row's `product_id` until a page holds fewer
    /// than `limit` rows to read every definition at any count.
    pub async fn list_definitions_after(
        &self,
        db: &bilibi_database::Db,
        scope: &Scope,
        company: i64,
        after_id: Option<i64>,
        limit: Option<i64>,
    ) -> Result<Vec<Definition>> {
        self.list_page(db, scope, company, Kind::Definition, after_id, limit)
            .await
    }
    pub async fn create_resource_type(
        &self,
        db: &mut Db,
        scope: &Scope,
        company: i64,
        new: &NewResourceType,
    ) -> Result<ResourceType> {
        audited!(
            self,
            db,
            scope,
            company,
            "factory.product_definition.create_resource_type",
            |tx| resources::create_type(&mut tx, scope, company, new).await
        )
    }
    pub async fn update_resource_type(
        &self,
        db: &mut Db,
        scope: &Scope,
        company: i64,
        id: i64,
        update: &ResourceTypeUpdate,
    ) -> Result<ResourceType> {
        audited!(
            self,
            db,
            scope,
            company,
            "factory.product_definition.update_resource_type",
            |tx| resources::update_type(&mut tx, scope, company, id, update).await
        )
    }
    pub async fn retire_resource_type(
        &self,
        db: &mut Db,
        scope: &Scope,
        company: i64,
        id: i64,
    ) -> Result<ResourceType> {
        audited!(
            self,
            db,
            scope,
            company,
            "factory.product_definition.retire_resource_type",
            |tx| resources::retire_type(&mut tx, scope, company, id).await
        )
    }
    pub async fn get_resource_type(
        &self,
        db: &bilibi_database::Db,
        scope: &Scope,
        company: i64,
        id: i64,
    ) -> Result<ResourceType> {
        self.get(db, scope, company, Kind::ResourceType, id).await
    }
    pub async fn list_resource_types(
        &self,
        db: &bilibi_database::Db,
        scope: &Scope,
        company: i64,
        limit: Option<i64>,
    ) -> Result<Vec<ResourceType>> {
        self.list(db, scope, company, Kind::ResourceType, None, limit)
            .await
    }
    pub async fn create_resource(
        &self,
        db: &mut Db,
        scope: &Scope,
        company: i64,
        new: &NewResource,
    ) -> Result<Resource> {
        audited!(
            self,
            db,
            scope,
            company,
            "factory.product_definition.create_resource",
            |tx| resources::create(&mut tx, scope, company, new).await
        )
    }
    pub async fn update_resource(
        &self,
        db: &mut Db,
        scope: &Scope,
        company: i64,
        id: i64,
        update: &ResourceUpdate,
    ) -> Result<Resource> {
        audited!(
            self,
            db,
            scope,
            company,
            "factory.product_definition.update_resource",
            |tx| resources::update(&mut tx, scope, company, id, update).await
        )
    }
    pub async fn retire_resource(
        &self,
        db: &mut Db,
        scope: &Scope,
        company: i64,
        id: i64,
    ) -> Result<Resource> {
        audited!(
            self,
            db,
            scope,
            company,
            "factory.product_definition.retire_resource",
            |tx| resources::retire(&mut tx, scope, company, id).await
        )
    }
    pub async fn get_resource(
        &self,
        db: &bilibi_database::Db,
        scope: &Scope,
        company: i64,
        id: i64,
    ) -> Result<Resource> {
        self.get(db, scope, company, Kind::Resource, id).await
    }
    /// Scoped resource read on a sibling's mutation connection.
    pub async fn get_resource_on(
        &self,
        client: &(impl tokio_postgres::GenericClient + Sync),
        scope: &Scope,
        company: i64,
        id: i64,
    ) -> Result<Resource> {
        bilibi_company::authorize_work_target(client, scope, company, contributions::VIEW).await?;
        store::fetch(client, scope, company, Kind::Resource, id).await
    }
    pub async fn list_resources(
        &self,
        db: &bilibi_database::Db,
        scope: &Scope,
        company: i64,
        limit: Option<i64>,
    ) -> Result<Vec<Resource>> {
        self.list(db, scope, company, Kind::Resource, None, limit)
            .await
    }
    /// One page of resources ordered by ID, after `after_id` (exclusive). Pass
    /// the last row's `id` until a page holds fewer than `limit` rows to read
    /// every resource at any count.
    pub async fn list_resources_after(
        &self,
        db: &bilibi_database::Db,
        scope: &Scope,
        company: i64,
        after_id: Option<i64>,
        limit: Option<i64>,
    ) -> Result<Vec<Resource>> {
        self.list_page(db, scope, company, Kind::Resource, after_id, limit)
            .await
    }
    /// JSON attributes match Bilimbi: lines and optional process_config.
    pub async fn publish_formula(
        &self,
        db: &mut Db,
        scope: &Scope,
        company: i64,
        product: i64,
        attrs: &Value,
    ) -> Result<FormulaRevision> {
        audited!(
            self,
            db,
            scope,
            company,
            "factory.product_definition.publish_formula",
            |tx| revisions::formula(&mut tx, &self.inventory, scope, company, product, attrs).await
        )
    }
    /// JSON attributes match Bilimbi: operations and optional process_config.
    pub async fn publish_routing(
        &self,
        db: &mut Db,
        scope: &Scope,
        company: i64,
        product: i64,
        attrs: &Value,
    ) -> Result<RoutingRevision> {
        audited!(
            self,
            db,
            scope,
            company,
            "factory.product_definition.publish_routing",
            |tx| revisions::routing(&mut tx, &self.inventory, scope, company, product, attrs).await
        )
    }
    async fn revision<T: DeserializeOwned>(
        &self,
        db: &bilibi_database::Db,
        scope: &Scope,
        company: i64,
        product: i64,
        version: i32,
        kind: Kind,
    ) -> Result<T> {
        let client = self.read_client(db, scope, company).await?;
        let _: Definition =
            store::fetch(&**client, scope, company, Kind::Definition, product).await?;
        store::revision(&**client, scope, company, kind, product, version).await
    }
    pub async fn get_formula_revision(
        &self,
        db: &bilibi_database::Db,
        scope: &Scope,
        company: i64,
        product: i64,
        version: i32,
    ) -> Result<FormulaRevision> {
        self.revision(db, scope, company, product, version, Kind::Formula)
            .await
    }
    pub async fn get_routing_revision(
        &self,
        db: &bilibi_database::Db,
        scope: &Scope,
        company: i64,
        product: i64,
        version: i32,
    ) -> Result<RoutingRevision> {
        self.revision(db, scope, company, product, version, Kind::Routing)
            .await
    }
    pub async fn list_formula_revisions(
        &self,
        db: &bilibi_database::Db,
        scope: &Scope,
        company: i64,
        product: i64,
        limit: Option<i64>,
    ) -> Result<Vec<FormulaRevision>> {
        self.list(db, scope, company, Kind::Formula, Some(product), limit)
            .await
    }
    pub async fn list_routing_revisions(
        &self,
        db: &bilibi_database::Db,
        scope: &Scope,
        company: i64,
        product: i64,
        limit: Option<i64>,
    ) -> Result<Vec<RoutingRevision>> {
        self.list(db, scope, company, Kind::Routing, Some(product), limit)
            .await
    }
    /// Latest formula revisions (up to `limit`, max 500) in ascending version
    /// order so the newest published version is never truncated past v100.
    pub async fn list_latest_formula_revisions(
        &self,
        db: &bilibi_database::Db,
        scope: &Scope,
        company: i64,
        product: i64,
        limit: Option<i64>,
    ) -> Result<Vec<FormulaRevision>> {
        self.list_latest(db, scope, company, Kind::Formula, product, limit)
            .await
    }
    /// Latest routing revisions (up to `limit`, max 500) in ascending version
    /// order so the newest published version is never truncated past v100.
    pub async fn list_latest_routing_revisions(
        &self,
        db: &bilibi_database::Db,
        scope: &Scope,
        company: i64,
        product: i64,
        limit: Option<i64>,
    ) -> Result<Vec<RoutingRevision>> {
        self.list_latest(db, scope, company, Kind::Routing, product, limit)
            .await
    }
    /// Exact versions, not latest. Retirement does not invalidate history.
    pub async fn select_revisions(
        &self,
        db: &bilibi_database::Db,
        scope: &Scope,
        company: i64,
        product: i64,
        formula_version: i32,
        routing_version: i32,
    ) -> Result<SelectedRevisions> {
        let client = self.read_client(db, scope, company).await?;
        self.select_revisions_on(
            &**client,
            scope,
            company,
            product,
            formula_version,
            routing_version,
        )
        .await
    }

    /// Exact revisions on the caller's connection, including pending data.
    pub async fn select_revisions_on(
        &self,
        client: &(impl tokio_postgres::GenericClient + Sync),
        scope: &Scope,
        company: i64,
        product: i64,
        formula_version: i32,
        routing_version: i32,
    ) -> Result<SelectedRevisions> {
        bilibi_company::authorize_work_target(client, scope, company, contributions::VIEW).await?;
        self.select_revisions_authorized(
            client,
            scope,
            company,
            product,
            formula_version,
            routing_version,
        )
        .await
    }

    /// Exact definition revisions needed by an authorized production import.
    pub async fn select_import_revisions_on(
        &self,
        client: &(impl tokio_postgres::GenericClient + Sync),
        import: &bilibi_factory_inventory::ProductionImport<'_>,
        product: i64,
        formula_version: i32,
        routing_version: i32,
    ) -> Result<SelectedRevisions> {
        import.authorize_on(client).await?;
        self.select_revisions_authorized(
            client,
            import.scope(),
            import.company(),
            product,
            formula_version,
            routing_version,
        )
        .await
    }

    /// The routed resource needed to validate an import.
    pub async fn get_import_resource_on(
        &self,
        client: &(impl tokio_postgres::GenericClient + Sync),
        import: &bilibi_factory_inventory::ProductionImport<'_>,
        id: i64,
    ) -> Result<Resource> {
        import.authorize_on(client).await?;
        store::fetch(client, import.scope(), import.company(), Kind::Resource, id).await
    }

    pub(crate) async fn get_on<T: DeserializeOwned>(
        &self,
        client: &(impl tokio_postgres::GenericClient + Sync),
        scope: &Scope,
        company: i64,
        kind: Kind,
        id: i64,
    ) -> Result<T> {
        bilibi_company::authorize_work_target(client, scope, company, contributions::VIEW).await?;
        store::fetch(client, scope, company, kind, id).await
    }
    pub(crate) async fn list_on<T: DeserializeOwned>(
        &self,
        client: &(impl tokio_postgres::GenericClient + Sync),
        scope: &Scope,
        company: i64,
        kind: Kind,
        product: Option<i64>,
        limit: Option<i64>,
    ) -> Result<Vec<T>> {
        let limit = match limit.unwrap_or(100) {
            n @ 1..=500 => n,
            _ => return Err(bilibi_database::Error::Invalid.into()),
        };
        bilibi_company::authorize_work_target(client, scope, company, contributions::VIEW).await?;
        if let Some(product) = product {
            let _: Definition =
                store::fetch(client, scope, company, Kind::Definition, product).await?;
        }
        store::list(client, scope, company, kind, product, limit).await
    }
    async fn list_latest<T: DeserializeOwned>(
        &self,
        db: &bilibi_database::Db,
        scope: &Scope,
        company: i64,
        kind: Kind,
        product: i64,
        limit: Option<i64>,
    ) -> Result<Vec<T>> {
        let limit = match limit.unwrap_or(500) {
            n @ 1..=500 => n,
            _ => return Err(bilibi_database::Error::Invalid.into()),
        };
        let client = self.read_client(db, scope, company).await?;
        let _: Definition =
            store::fetch(&**client, scope, company, Kind::Definition, product).await?;
        store::list_latest(&**client, scope, company, kind, product, limit).await
    }
    pub(crate) async fn revision_on<T: DeserializeOwned>(
        &self,
        client: &(impl tokio_postgres::GenericClient + Sync),
        scope: &Scope,
        company: i64,
        product: i64,
        version: i32,
        kind: Kind,
    ) -> Result<T> {
        bilibi_company::authorize_work_target(client, scope, company, contributions::VIEW).await?;
        let _: Definition = store::fetch(client, scope, company, Kind::Definition, product).await?;
        store::revision(client, scope, company, kind, product, version).await
    }
    pub(crate) async fn create_definition_on(
        &self,
        tx: &mut bilibi_database::MutationTransaction<'_>,
        scope: &Scope,
        company: i64,
        new: &NewDefinition,
    ) -> Result<Definition> {
        bilibi_company::authorize_work_target(tx.sql(), scope, company, contributions::MANAGE)
            .await?;
        bilibi_company::require_writable(tx.sql(), scope, company, true).await?;
        self.create_definition_inner(tx, scope, company, new).await
    }
    async fn create_definition_inner(
        &self,
        tx: &mut bilibi_database::MutationTransaction<'_>,
        scope: &Scope,
        company: i64,
        new: &NewDefinition,
    ) -> Result<Definition> {
        let product = match self.products.get(tx.sql(), scope, new.product_id).await {
            Ok(product) => product,
            Err(bilibi_database::Error::NotFound) => return Err(Error::ProductNotFound),
            Err(error) => return Err(error.into()),
        };
        if product.status != "active" {
            return Err(Error::Invalid {
                field: "Product",
                message: "is retired",
            });
        }
        if product.kind != "goods" {
            return Err(Error::Invalid {
                field: "Product",
                message: "must be goods",
            });
        }
        self.inventory
            .get_item_on(tx.sql(), scope, company, new.item_id)
            .await?;
        if tx
            .sql()
            .query_opt(
                "SELECT 1 FROM factory_product_definitions WHERE tenant_id=$1 AND company_id=$2 AND product_id=$3",
                &[&scope.tenant(), &company, &new.product_id],
            )
            .await?
            .is_some()
        {
            return Err(Error::Invalid {
                field: "Product",
                message: "has already been taken",
            });
        }
        if tx
            .sql()
            .query_opt(
                "SELECT 1 FROM factory_product_definitions WHERE tenant_id=$1 AND company_id=$2 AND item_id=$3",
                &[&scope.tenant(), &company, &new.item_id],
            )
            .await?
            .is_some()
        {
            return Err(Error::Invalid {
                field: "Item id",
                message: "has already been taken",
            });
        }
        self.inventory
            .finished_yield_on(tx, scope, company, new.product_id, new.item_id)
            .await?;
        store::insert(
            tx,
            scope,
            company,
            Kind::Definition,
            json!({"product_id":new.product_id,"item_id":new.item_id}),
        )
        .await
    }
    pub(crate) async fn create_resource_type_on(
        &self,
        tx: &mut bilibi_database::MutationTransaction<'_>,
        scope: &Scope,
        company: i64,
        new: &NewResourceType,
    ) -> Result<ResourceType> {
        bilibi_company::authorize_work_target(tx.sql(), scope, company, contributions::MANAGE)
            .await?;
        bilibi_company::require_writable(tx.sql(), scope, company, true).await?;
        resources::create_type(tx, scope, company, new).await
    }
    pub(crate) async fn update_resource_type_on(
        &self,
        tx: &mut bilibi_database::MutationTransaction<'_>,
        scope: &Scope,
        company: i64,
        id: i64,
        update: &ResourceTypeUpdate,
    ) -> Result<ResourceType> {
        bilibi_company::authorize_work_target(tx.sql(), scope, company, contributions::MANAGE)
            .await?;
        bilibi_company::require_writable(tx.sql(), scope, company, true).await?;
        resources::update_type(tx, scope, company, id, update).await
    }
    pub(crate) async fn retire_resource_type_on(
        &self,
        tx: &mut bilibi_database::MutationTransaction<'_>,
        scope: &Scope,
        company: i64,
        id: i64,
    ) -> Result<ResourceType> {
        bilibi_company::authorize_work_target(tx.sql(), scope, company, contributions::MANAGE)
            .await?;
        bilibi_company::require_writable(tx.sql(), scope, company, true).await?;
        resources::retire_type(tx, scope, company, id).await
    }
    pub(crate) async fn create_resource_on(
        &self,
        tx: &mut bilibi_database::MutationTransaction<'_>,
        scope: &Scope,
        company: i64,
        new: &NewResource,
    ) -> Result<Resource> {
        bilibi_company::authorize_work_target(tx.sql(), scope, company, contributions::MANAGE)
            .await?;
        bilibi_company::require_writable(tx.sql(), scope, company, true).await?;
        resources::create(tx, scope, company, new).await
    }
    pub(crate) async fn update_resource_on(
        &self,
        tx: &mut bilibi_database::MutationTransaction<'_>,
        scope: &Scope,
        company: i64,
        id: i64,
        update: &ResourceUpdate,
    ) -> Result<Resource> {
        bilibi_company::authorize_work_target(tx.sql(), scope, company, contributions::MANAGE)
            .await?;
        bilibi_company::require_writable(tx.sql(), scope, company, true).await?;
        resources::update(tx, scope, company, id, update).await
    }
    pub(crate) async fn retire_resource_on(
        &self,
        tx: &mut bilibi_database::MutationTransaction<'_>,
        scope: &Scope,
        company: i64,
        id: i64,
    ) -> Result<Resource> {
        bilibi_company::authorize_work_target(tx.sql(), scope, company, contributions::MANAGE)
            .await?;
        bilibi_company::require_writable(tx.sql(), scope, company, true).await?;
        resources::retire(tx, scope, company, id).await
    }
    pub(crate) async fn publish_formula_on(
        &self,
        tx: &mut bilibi_database::MutationTransaction<'_>,
        scope: &Scope,
        company: i64,
        product: i64,
        attrs: &Value,
    ) -> Result<FormulaRevision> {
        bilibi_company::authorize_work_target(tx.sql(), scope, company, contributions::MANAGE)
            .await?;
        bilibi_company::require_writable(tx.sql(), scope, company, true).await?;
        revisions::formula(tx, &self.inventory, scope, company, product, attrs).await
    }
    pub(crate) async fn publish_routing_on(
        &self,
        tx: &mut bilibi_database::MutationTransaction<'_>,
        scope: &Scope,
        company: i64,
        product: i64,
        attrs: &Value,
    ) -> Result<RoutingRevision> {
        bilibi_company::authorize_work_target(tx.sql(), scope, company, contributions::MANAGE)
            .await?;
        bilibi_company::require_writable(tx.sql(), scope, company, true).await?;
        revisions::routing(tx, &self.inventory, scope, company, product, attrs).await
    }

    async fn select_revisions_authorized(
        &self,
        client: &(impl tokio_postgres::GenericClient + Sync),
        scope: &Scope,
        company: i64,
        product: i64,
        formula_version: i32,
        routing_version: i32,
    ) -> Result<SelectedRevisions> {
        let definition: Definition =
            store::fetch(client, scope, company, Kind::Definition, product).await?;
        let formula = store::revision(
            client,
            scope,
            company,
            Kind::Formula,
            definition.product_id,
            formula_version,
        )
        .await?;
        let routing = store::revision(
            client,
            scope,
            company,
            Kind::Routing,
            definition.product_id,
            routing_version,
        )
        .await?;
        revisions::compatible(&definition, &formula, &routing)?;
        Ok(SelectedRevisions {
            definition,
            formula,
            routing,
        })
    }
}

inventory::submit! { Module {
    id: "factory/product_definition", layer: Layer::Domains,
    dependencies: &["base/agent_api","base/authz","base/database","base/menu","base/module_registry","base/tenancy","base/ui","core/company","core/product","factory/inventory"],
    migrations: &[
        ("factory-product-definition-001-definitions",include_str!("../migrations/001-definitions.sql")),
        ("factory-product-definition-002-core-products",include_str!("../migrations/002-core-products.sql")),
    ],
    services: &[
        Service { id:SERVICE, factory: |services| {
            let owner = Arc::new(ProductDefinition {
                mutations:services.get("base/database.mutations")?,
                inventory:services.get(bilibi_factory_inventory::SERVICE)?,
                products:services.get(bilibi_product::SERVICE)?,
            });
            agent_operations::bind(owner.clone())?;
            Ok(owner)
        } },
        Service { id:PAGES, factory: |services| Ok(Arc::new(bilibi_ui::page::PageService::<bilibi_tenancy::Scope, bilibi_database::Error>(Arc::new(web::Pages {
            definitions:services.get(SERVICE)?,
            inventory:services.get(bilibi_factory_inventory::SERVICE)?,
            contracts:services.get(bilibi_agent_api::page::SERVICE)?,
        })))) },
    ],
} }
