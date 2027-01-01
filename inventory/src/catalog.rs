//! Catalog, property-vocabulary, unit, location, item, material and conversion
//! facade methods on [`Inventory`].
use crate::{
    audited, connection, conversions, items, locations, material_types, materials, property, units,
    Conversion, Inventory, InventoryRole, Item, ItemUpdate, Location, Material, MaterialType,
    MaterialTypeUpdate, MaterialTyping, NewItem, NewLocation, NewMaterialType, NewUnit,
    PropertyDefinition, Result, Unit,
};
use bilibi_database::Db;
use bilibi_tenancy::Scope;
use rust_decimal::Decimal;
use serde_json::{Map, Value};

impl Inventory {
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

    /// Units for a chooser. `search` matches active units by code or name.
    /// `selected` stays in the result even when retired or outside the first
    /// `limit` matches.
    pub async fn search_unit_choices(
        &self,
        db: &Db,
        scope: &Scope,
        company_id: i64,
        search: &str,
        selected: &[i64],
        limit: i64,
    ) -> Result<Vec<Unit>> {
        connection!(db, client);
        units::search_choices(client, scope, company_id, search, selected, limit).await
    }

    /// Same as [`Self::search_unit_choices`] on the caller's connection.
    pub async fn search_unit_choices_on(
        &self,
        client: &(impl tokio_postgres::GenericClient + Sync),
        scope: &Scope,
        company_id: i64,
        search: &str,
        selected: &[i64],
        limit: i64,
    ) -> Result<Vec<Unit>> {
        units::search_choices(client, scope, company_id, search, selected, limit).await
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

    /// Units by ID under the company read `get_unit` requires.
    pub async fn list_units_by_ids(
        &self,
        db: &Db,
        scope: &Scope,
        company_id: i64,
        ids: &[i64],
    ) -> Result<Vec<Unit>> {
        connection!(db, client);
        units::by_ids(client, scope, company_id, ids).await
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

    pub(crate) async fn search_location_choices(
        &self,
        db: &Db,
        scope: &Scope,
        company_id: i64,
        search: &str,
        selected: &[i64],
        limit: i64,
    ) -> Result<Vec<Location>> {
        connection!(db, client);
        locations::search_choices(client, scope, company_id, search, selected, limit).await
    }

    pub(crate) async fn get_location_by_code(
        &self,
        db: &Db,
        scope: &Scope,
        company_id: i64,
        code: &str,
    ) -> Result<Option<Location>> {
        connection!(db, client);
        locations::get_by_code(client, scope, company_id, code).await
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

    pub(crate) async fn list_locations_on(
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

    pub(crate) async fn get_location_on(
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
            locations::create(self, &mut tx, scope, company_id, new).await
        })
    }

    /// Items for a chooser. `search` matches SKU or title. `selected` stays in
    /// the result even when it is outside the first `limit` matches.
    pub async fn search_item_choices(
        &self,
        db: &Db,
        scope: &Scope,
        company_id: i64,
        search: &str,
        selected: &[i64],
        limit: i64,
    ) -> Result<Vec<Item>> {
        connection!(db, client);
        items::search_choices(client, scope, company_id, search, selected, limit).await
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

    pub async fn list_items_by_ids(
        &self,
        db: &Db,
        scope: &Scope,
        company_id: i64,
        ids: &[i64],
    ) -> Result<Vec<Item>> {
        connection!(db, client);
        items::by_ids(client, scope, company_id, ids).await
    }

    /// Items by ID under the item view capability `get_item` requires.
    pub async fn view_items_by_ids(
        &self,
        db: &Db,
        scope: &Scope,
        company_id: i64,
        ids: &[i64],
    ) -> Result<Vec<Item>> {
        connection!(db, client);
        items::view_by_ids(client, scope, company_id, ids).await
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

    /// Material types across the companies the role allows. An empty slice
    /// returns no rows. Company 0 is never queried, and each company needs a desk.
    pub async fn list_material_types_in(
        &self,
        db: &Db,
        scope: &Scope,
        companies: &[i64],
        limit: Option<i64>,
    ) -> Result<Vec<MaterialType>> {
        connection!(db, client);
        material_types::list_in(client, scope, companies, limit).await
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

    /// Materials across the companies the role allows. An empty slice returns
    /// no rows. Company 0 is never queried, and each company needs a desk.
    pub async fn list_materials_in(
        &self,
        db: &Db,
        scope: &Scope,
        companies: &[i64],
        limit: Option<i64>,
    ) -> Result<Vec<Material>> {
        connection!(db, client);
        materials::list_in(client, scope, companies, limit).await
    }

    pub(crate) async fn list_materials_page(
        &self,
        db: &Db,
        scope: &Scope,
        company_id: i64,
        search: &str,
        limit: i64,
        offset: i64,
    ) -> Result<(Vec<materials::ListedMaterial>, i64)> {
        connection!(db, client);
        materials::list_page(client, scope, company_id, search, limit, offset).await
    }

    /// One page of materials across companies. `search` matches SKU or title.
    /// The total counts every match, not only this page.
    pub async fn list_materials_page_in(
        &self,
        db: &Db,
        scope: &Scope,
        companies: &[i64],
        search: &str,
        limit: i64,
        offset: i64,
    ) -> Result<(Vec<materials::ListedMaterial>, i64)> {
        connection!(db, client);
        materials::list_page_in(client, scope, companies, search, limit, offset).await
    }

    pub async fn list_materials_by_ids(
        &self,
        db: &Db,
        scope: &Scope,
        company_id: i64,
        ids: &[i64],
    ) -> Result<Vec<Material>> {
        connection!(db, client);
        materials::by_item_ids(client, scope, company_id, ids).await
    }

    pub(crate) async fn list_materials_by_ids_in(
        &self,
        db: &Db,
        scope: &Scope,
        companies: &[i64],
        ids: &[i64],
    ) -> Result<Vec<materials::ListedMaterial>> {
        connection!(db, client);
        materials::by_item_ids_in(client, scope, companies, ids).await
    }

    pub(crate) async fn get_material_by_sku(
        &self,
        db: &Db,
        scope: &Scope,
        company_id: i64,
        sku: &str,
    ) -> Result<Option<Material>> {
        connection!(db, client);
        materials::get_by_sku(client, scope, company_id, sku).await
    }

    pub(crate) async fn search_material_choices(
        &self,
        db: &Db,
        scope: &Scope,
        company_id: i64,
        search: &str,
        selected: Option<i64>,
        limit: i64,
    ) -> Result<Vec<materials::ListedMaterial>> {
        connection!(db, client);
        materials::search_choices(client, scope, company_id, search, selected, limit).await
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
