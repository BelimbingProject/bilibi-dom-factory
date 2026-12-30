//! Material identity (Bilimbi `Inventory.register_material/5`,
//! `create_material/5`, `get_material/3`, `list_materials/3`,
//! `update_material/5`, `retire_material/3`). An item becomes a stocked
//! material once, with a native unit that never changes: every quantity
//! recorded for it is in that unit. A material may take one of the company's
//! types and hold values for that type's property definitions; one without a
//! type holds none.
use crate::{
    access::{catalog_writable, readable, writable_for},
    accounting_events::InventoryRole,
    contributions::ITEM_UPDATE,
    error::{Error, FieldError},
    items::{self, Item, ItemUpdate, NewItem},
    limit, material_types, property, settings,
    units::{self, Unit},
};
use bilibi_database::{Change, MutationTransaction};
use bilibi_settings::Settings;
use bilibi_tenancy::Scope;
use serde_json::{json, Map, Value};
use tokio_postgres::{GenericClient, Row};

/// An item's material identity: the item master row it stocks (by `item_id`
/// and `sku`), the native unit its quantities are held in, and, when the
/// company gave it a type, that type and the property values validated
/// against it. A retired material refuses new postings; its history stays
/// readable.
#[derive(Clone, Debug, PartialEq)]
pub struct Material {
    pub item_id: i64,
    pub company_id: i64,
    pub sku: String,
    pub native_unit: Unit,
    pub material_type_id: Option<i64>,
    pub inventory_role: Option<InventoryRole>,
    pub properties: Map<String, Value>,
    pub lot_tracked: bool,
    pub retired: bool,
}

/// How a new material is typed: one of the company's types, or none, optional
/// per-material `inventory_role` override, and its values for that type's
/// definitions. A material without a type holds no properties.
#[derive(Clone, Debug, Default)]
pub struct MaterialTyping {
    pub material_type_id: Option<i64>,
    pub inventory_role: Option<InventoryRole>,
    pub properties: Map<String, Value>,
    pub lot_tracked: bool,
}

/// Columns of a material joined with its item (`i`) and native unit (`u`).
pub(crate) const COLUMNS: &str = "m.id,m.item_id,m.company_id,i.sku,m.material_type_id,m.inventory_role,m.properties,m.lot_tracked,m.retired_at IS NOT NULL AS retired,u.id AS unit_id,u.code AS unit_code,u.name AS unit_name,u.retired_at IS NOT NULL AS unit_retired";
pub(crate) const FROM: &str = "factory_inventory_materials m JOIN commerce_inventory_items i ON i.company_id=m.company_id AND i.id=m.item_id JOIN factory_inventory_units u ON u.company_id=m.company_id AND u.id=m.native_unit_id";
pub(crate) fn read(row: &Row) -> (i64, Material) {
    let company_id = row.get("company_id");
    let properties = match row.get::<_, Value>("properties") {
        Value::Object(properties) => properties,
        _ => Map::new(),
    };
    let inventory_role = row
        .get::<_, Option<String>>("inventory_role")
        .as_deref()
        .and_then(InventoryRole::parse);
    (
        row.get("id"),
        Material {
            item_id: row.get("item_id"),
            company_id,
            sku: row.get("sku"),
            native_unit: Unit {
                id: row.get("unit_id"),
                company_id,
                code: row.get("unit_code"),
                name: row.get("unit_name"),
                retired: row.get("unit_retired"),
            },
            material_type_id: row.get("material_type_id"),
            inventory_role,
            properties,
            lot_tracked: row.get("lot_tracked"),
            retired: row.get("retired"),
        },
    )
}
fn audited(material: &Material) -> Value {
    json!({
        "company_id": material.company_id, "item_id": material.item_id,
        "native_unit_id": material.native_unit.id, "material_type_id": material.material_type_id,
        "inventory_role": material.inventory_role.map(InventoryRole::name),
        "properties": material.properties, "lot_tracked": material.lot_tracked,
        "retired": material.retired,
    })
}

pub(crate) async fn list(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    company_id: i64,
    requested: Option<i64>,
) -> Result<Vec<Material>, Error> {
    let limit = limit(requested)?;
    readable(client, scope, company_id).await?;
    let sql = format!(
        "SELECT {COLUMNS} FROM {FROM} WHERE m.tenant_id=$1 AND m.company_id=$2 ORDER BY i.sku LIMIT $3"
    );
    Ok(client
        .query(&sql, &[&scope.tenant(), &company_id, &limit])
        .await?
        .iter()
        .map(|row| read(row).1)
        .collect())
}

/// Materials in every positive `companies` id, by SKU. An empty slice reads
/// nothing. Company 0 is never queried. Each company needs a desk.
pub(crate) async fn list_in(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    companies: &[i64],
    requested: Option<i64>,
) -> Result<Vec<Material>, Error> {
    crate::access::require_listed_companies(client, scope, companies).await?;
    if companies.is_empty() {
        return Ok(Vec::new());
    }
    let limit = limit(requested)?;
    let sql = format!(
        "SELECT {COLUMNS} FROM {FROM} WHERE m.tenant_id=$1 AND m.company_id = ANY($2) AND m.company_id > 0 ORDER BY i.sku, m.company_id LIMIT $3"
    );
    client
        .query(&sql, &[&scope.tenant(), &companies, &limit])
        .await?
        .iter()
        .map(|row| {
            let material = read(row).1;
            if material.company_id < 1 {
                return Err(Error::CompanyNotFound);
            }
            Ok(material)
        })
        .collect::<Result<Vec<_>, Error>>()
}

/// One material on a paged list, with the item title the material row does not store.
#[derive(Clone, Debug)]
pub struct ListedMaterial {
    pub material: Material,
    pub title: String,
}

fn listed(row: &Row) -> Result<ListedMaterial, Error> {
    let material = read(row).1;
    if material.company_id < 1 {
        return Err(Error::CompanyNotFound);
    }
    Ok(ListedMaterial {
        material,
        title: row.get("title"),
    })
}

async fn list_page_query(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    companies: &[i64],
    search: &str,
    limit: i64,
    offset: i64,
) -> Result<(Vec<ListedMaterial>, i64), Error> {
    if companies.is_empty() {
        return Ok((Vec::new(), 0));
    }
    let limit = limit.clamp(1, crate::MAXIMUM_LIMIT);
    let offset = offset.max(0);
    let search = crate::needle(search);
    let predicate = format!(
        "FROM {FROM} WHERE m.tenant_id=$1 AND m.company_id = ANY($2) AND m.company_id > 0 AND ($3 = '' OR strpos(lower(i.sku), $3) > 0 OR strpos(lower(i.title), $3) > 0)"
    );
    let total: i64 = client
        .query_one(
            &format!("SELECT count(*) {predicate}"),
            &[&scope.tenant(), &companies, &search],
        )
        .await?
        .get(0);
    let rows = client
        .query(
            &format!("SELECT {COLUMNS}, i.title {predicate} ORDER BY i.sku, m.company_id LIMIT $4 OFFSET $5"),
            &[&scope.tenant(), &companies, &search, &limit, &offset],
        )
        .await?;
    let listed = rows.iter().map(listed).collect::<Result<Vec<_>, _>>()?;
    Ok((listed, total))
}

/// Materials in one company, by SKU, one page at a time. Requires a desk.
pub(crate) async fn list_page(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    company_id: i64,
    search: &str,
    limit: i64,
    offset: i64,
) -> Result<(Vec<ListedMaterial>, i64), Error> {
    readable(client, scope, company_id).await?;
    list_page_query(client, scope, &[company_id], search, limit, offset).await
}

/// Materials in every positive `companies` id, by SKU, one page at a time.
/// `search` matches the SKU or the item title. The total counts every match.
pub(crate) async fn list_page_in(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    companies: &[i64],
    search: &str,
    limit: i64,
    offset: i64,
) -> Result<(Vec<ListedMaterial>, i64), Error> {
    crate::access::require_listed_companies(client, scope, companies).await?;
    list_page_query(client, scope, companies, search, limit, offset).await
}

/// Materials for a chooser: the first `limit` matches, plus `selected`
/// even when it falls outside that page.
pub(crate) async fn search_choices(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    company_id: i64,
    search: &str,
    selected: Option<i64>,
    limit: i64,
) -> Result<Vec<ListedMaterial>, Error> {
    readable(client, scope, company_id).await?;
    let limit = limit.clamp(1, crate::MAXIMUM_LIMIT);
    let search = crate::needle(search);
    let selected = selected.filter(|id| *id > 0);
    let rows = client
        .query(
            &format!(
                "SELECT {COLUMNS}, i.title FROM {FROM}
                 WHERE m.tenant_id=$1 AND m.company_id=$2
                   AND (($3 = '' OR strpos(lower(i.sku), $3) > 0 OR strpos(lower(i.title), $3) > 0)
                        OR m.item_id = $4)
                 ORDER BY (m.item_id = $4) DESC, i.sku
                 LIMIT $5"
            ),
            &[&scope.tenant(), &company_id, &search, &selected, &limit],
        )
        .await?;
    rows.iter().map(listed).collect()
}

pub(crate) async fn by_item_ids_in(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    companies: &[i64],
    ids: &[i64],
) -> Result<Vec<ListedMaterial>, Error> {
    crate::access::require_listed_companies(client, scope, companies).await?;
    if companies.is_empty() || ids.is_empty() {
        return Ok(Vec::new());
    }
    let sql = format!(
        "SELECT {COLUMNS}, i.title FROM {FROM} WHERE m.tenant_id=$1 AND m.company_id = ANY($2) AND m.company_id > 0 AND m.item_id = ANY($3) ORDER BY i.sku, m.company_id"
    );
    client
        .query(&sql, &[&scope.tenant(), &companies, &ids])
        .await?
        .iter()
        .map(listed)
        .collect()
}

pub(crate) async fn by_item_ids(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    company_id: i64,
    ids: &[i64],
) -> Result<Vec<Material>, Error> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    readable(client, scope, company_id).await?;
    let sql = format!(
        "SELECT {COLUMNS} FROM {FROM} WHERE m.tenant_id=$1 AND m.company_id=$2 AND m.item_id = ANY($3) ORDER BY i.sku"
    );
    Ok(client
        .query(&sql, &[&scope.tenant(), &company_id, &ids])
        .await?
        .iter()
        .map(|row| read(row).1)
        .collect())
}

pub(crate) async fn get_by_sku(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    company_id: i64,
    sku: &str,
) -> Result<Option<Material>, Error> {
    readable(client, scope, company_id).await?;
    let sku = sku.trim().to_uppercase();
    if sku.is_empty() {
        return Ok(None);
    }
    let sql = format!(
        "SELECT {COLUMNS} FROM {FROM} WHERE m.tenant_id=$1 AND m.company_id=$2 AND i.sku=$3"
    );
    Ok(client
        .query_opt(&sql, &[&scope.tenant(), &company_id, &sku])
        .await?
        .map(|row| read(&row).1))
}

pub(crate) async fn get(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    company_id: i64,
    item_id: i64,
) -> Result<Material, Error> {
    readable(client, scope, company_id).await?;
    Ok(fetch(client, scope, company_id, item_id, "").await?.1)
}

/// Reads the material of an item (`ItemNotFound` without the item,
/// `MaterialNotFound` when it is not stocked), with its row id; `FOR UPDATE`
/// locks the material row while it changes and serialises its conversion
/// versions.
pub(crate) async fn fetch(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    company_id: i64,
    item_id: i64,
    lock: &str,
) -> Result<(i64, Material), Error> {
    let sql = format!(
        "SELECT {COLUMNS} FROM {FROM} WHERE m.tenant_id=$1 AND m.company_id=$2 AND m.item_id=$3 {}",
        if lock.is_empty() {
            ""
        } else {
            "FOR UPDATE OF m"
        }
    );
    match client
        .query_opt(&sql, &[&scope.tenant(), &company_id, &item_id])
        .await?
    {
        Some(row) => Ok(read(&row)),
        None => {
            items::fetch(client, scope, company_id, item_id, false).await?;
            Err(Error::MaterialNotFound)
        }
    }
}

/// The type a new material takes and its validated values; a retired type
/// takes no new material. The type is held `FOR SHARE` so its definitions
/// cannot change before the material commits.
async fn typed(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    company_id: i64,
    typing: &MaterialTyping,
) -> Result<(Option<i64>, Map<String, Value>), Error> {
    match typing.material_type_id {
        None => Ok((None, property::validate(&[], &typing.properties)?)),
        Some(type_id) => {
            let kind =
                material_types::fetch(client, scope, company_id, type_id, "FOR SHARE").await?;
            if kind.retired {
                return Err(Error::MaterialTypeRetired);
            }
            Ok((
                Some(kind.id),
                property::validate(&kind.property_definitions, &typing.properties)?,
            ))
        }
    }
}

/// Everything `register` decides before its write: the native unit (active,
/// held `FOR SHARE` against retirement), the type and values, and that the
/// item is not yet a material.
async fn accept(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    company_id: i64,
    item_id: Option<i64>,
    native_unit_id: i64,
    typing: &MaterialTyping,
) -> Result<(Unit, Option<i64>, Map<String, Value>), Error> {
    let unit = units::fetch(client, scope, company_id, native_unit_id, "FOR SHARE").await?;
    if unit.retired {
        return Err(Error::UnitRetired);
    }
    let (type_id, properties) = typed(client, scope, company_id, typing).await?;
    if let Some(item_id) = item_id {
        if client
            .query_opt(
                "SELECT 1 FROM factory_inventory_materials WHERE item_id=$1",
                &[&item_id],
            )
            .await?
            .is_some()
        {
            return Err(Error::Invalid(vec![FieldError {
                field: "item",
                message: "has already been taken".into(),
            }]));
        }
    }
    Ok((unit, type_id, properties))
}

#[allow(clippy::too_many_arguments)]
async fn insert(
    sql: &tokio_postgres::Transaction<'_>,
    tenant: i64,
    item: &Item,
    unit: Unit,
    type_id: Option<i64>,
    inventory_role: Option<InventoryRole>,
    properties: Map<String, Value>,
    lot_tracked: bool,
) -> Result<(Material, Change), bilibi_database::Error> {
    let role_str = inventory_role.map(InventoryRole::name);
    let row = sql
        .query_one(
            "INSERT INTO factory_inventory_materials(tenant_id,company_id,item_id,native_unit_id,material_type_id,inventory_role,properties,lot_tracked) VALUES($1,$2,$3,$4,$5,$6,$7,$8) RETURNING id",
            &[&tenant, &item.company_id, &item.id, &unit.id, &type_id, &role_str, &Value::Object(properties.clone()), &lot_tracked],
        )
        .await?;
    let material = Material {
        item_id: item.id,
        company_id: item.company_id,
        sku: item.sku.clone(),
        native_unit: unit,
        material_type_id: type_id,
        inventory_role,
        properties,
        lot_tracked,
        retired: false,
    };
    let change = Change {
        kind: "factory_inventory_materials".into(),
        id: row.get(0),
        old: json!({}),
        new: audited(&material),
    };
    Ok((material, change))
}

/// Makes an item a stocked material held in `native_unit_id`, once.
pub(crate) async fn register(
    tx: &mut MutationTransaction<'_>,
    scope: &Scope,
    company_id: i64,
    item_id: i64,
    native_unit_id: i64,
    typing: &MaterialTyping,
) -> Result<Material, Error> {
    catalog_writable(tx.sql(), scope, company_id).await?;
    let item = items::fetch(tx.sql(), scope, company_id, item_id, true).await?;
    let (unit, type_id, properties) = accept(
        tx.sql(),
        scope,
        company_id,
        Some(item_id),
        native_unit_id,
        typing,
    )
    .await?;
    let inventory_role = typing.inventory_role;
    let lot_tracked = typing.lot_tracked;
    let tenant = scope.tenant();
    Ok(tx
        .mutate(move |sql| {
            Box::pin(async move {
                let (material, change) = insert(
                    sql,
                    tenant,
                    &item,
                    unit,
                    type_id,
                    inventory_role,
                    properties,
                    lot_tracked,
                )
                .await?;
                Ok((material, vec![change]))
            })
        })
        .await?)
}

/// Creates an item and registers it as a material in one write.
pub(crate) async fn create(
    tx: &mut MutationTransaction<'_>,
    store: &Settings,
    scope: &Scope,
    company_id: i64,
    new: &NewItem,
    native_unit_id: i64,
    typing: &MaterialTyping,
) -> Result<Material, Error> {
    catalog_writable(tx.sql(), scope, company_id).await?;
    let new = items::validate_new(tx, store, scope, company_id, new).await?;
    let (unit, type_id, properties) =
        accept(tx.sql(), scope, company_id, None, native_unit_id, typing).await?;
    let inventory_role = typing.inventory_role;
    let lot_tracked = typing.lot_tracked;
    let tenant = scope.tenant();
    Ok(tx
        .mutate(move |sql| {
            Box::pin(async move {
                let (item, item_change) = items::insert(sql, tenant, company_id, &new).await?;
                let (material, change) = insert(
                    sql,
                    tenant,
                    &item,
                    unit,
                    type_id,
                    inventory_role,
                    properties,
                    lot_tracked,
                )
                .await?;
                Ok((material, vec![item_change, change]))
            })
        })
        .await?)
}

/// Updates an item's editable details and the material's values for its
/// type, keeping its native unit and type. Values replace the recorded ones
/// whole; an empty map clears them.
pub(crate) async fn update(
    tx: &mut MutationTransaction<'_>,
    store: &Settings,
    scope: &Scope,
    company_id: i64,
    item_id: i64,
    update: &ItemUpdate,
    properties: &Map<String, Value>,
) -> Result<Material, Error> {
    update_with_tracking(
        tx, store, scope, company_id, item_id, update, properties, None, None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn update_with_tracking(
    tx: &mut MutationTransaction<'_>,
    store: &Settings,
    scope: &Scope,
    company_id: i64,
    item_id: i64,
    update: &ItemUpdate,
    properties: &Map<String, Value>,
    lot_tracked: Option<bool>,
    inventory_role: Option<Option<InventoryRole>>,
) -> Result<Material, Error> {
    catalog_writable(tx.sql(), scope, company_id).await?;
    writable_for(tx.sql(), scope, company_id, ITEM_UPDATE).await?;
    let (id, before) = fetch(tx.sql(), scope, company_id, item_id, "FOR UPDATE").await?;
    if before.retired {
        return Err(Error::MaterialRetired);
    }
    let definitions = match before.material_type_id {
        None => Vec::new(),
        Some(type_id) => {
            material_types::fetch(tx.sql(), scope, company_id, type_id, "FOR SHARE")
                .await?
                .property_definitions
        }
    };
    let properties = property::validate(&definitions, properties)?;
    let item_before = items::fetch(tx.sql(), scope, company_id, item_id, true).await?;
    let settings = settings::effective(tx.sql(), store, scope, company_id).await?;
    let item = items::updated(&item_before, update, &settings)?;
    if item.currency_code != item_before.currency_code {
        let posted: bool = tx
            .sql()
            .query_one(
                "SELECT EXISTS(SELECT 1 FROM factory_inventory_transaction_entries WHERE tenant_id=$1 AND company_id=$2 AND material_id=$3)",
                &[&scope.tenant(), &company_id, &id],
            )
            .await?
            .get(0);
        if posted {
            return Err(Error::Invalid(vec![FieldError {
                field: "currency_code",
                message: "cannot change once transactions are recorded".into(),
            }]));
        }
    }
    let next_lot_tracked = lot_tracked.unwrap_or(before.lot_tracked);
    let next_inventory_role = inventory_role.unwrap_or(before.inventory_role);
    let next_role_str = next_inventory_role.map(InventoryRole::name);
    Ok(tx
        .mutate(move |sql| {
            Box::pin(async move {
                let (_, item_change) = items::write_update(sql, &item_before, &item).await?;
                sql.execute(
                    "UPDATE factory_inventory_materials SET properties=$2,lot_tracked=$3,inventory_role=$4,updated_at=now() WHERE id=$1",
                    &[&id, &Value::Object(properties.clone()), &next_lot_tracked, &next_role_str],
                )
                .await?;
                let material = Material {
                    properties,
                    lot_tracked: next_lot_tracked,
                    inventory_role: next_inventory_role,
                    ..before.clone()
                };
                let change = Change {
                    kind: "factory_inventory_materials".into(),
                    id,
                    old: audited(&before),
                    new: audited(&material),
                };
                // A save that changed one of the two records says nothing
                // about the other, so History shows only the one that changed.
                let mut changes = vec![item_change, change];
                if changes.iter().any(|change| change.old != change.new) {
                    changes.retain(|change| change.old != change.new);
                }
                Ok((material, changes))
            })
        })
        .await?)
}

/// Sets or clears a material's per-material inventory account role override.
pub(crate) async fn set_inventory_role(
    tx: &mut MutationTransaction<'_>,
    scope: &Scope,
    company_id: i64,
    item_id: i64,
    inventory_role: Option<InventoryRole>,
) -> Result<Material, Error> {
    catalog_writable(tx.sql(), scope, company_id).await?;
    let (id, before) = fetch(tx.sql(), scope, company_id, item_id, "FOR UPDATE").await?;
    if before.retired {
        return Err(Error::MaterialRetired);
    }
    let role_str = inventory_role.map(InventoryRole::name);
    Ok(tx
        .mutate(move |sql| {
            Box::pin(async move {
                sql.execute(
                    "UPDATE factory_inventory_materials SET inventory_role=$2,updated_at=now() WHERE id=$1",
                    &[&id, &role_str],
                )
                .await?;
                let material = Material {
                    inventory_role,
                    ..before.clone()
                };
                let change = Change {
                    kind: "factory_inventory_materials".into(),
                    id,
                    old: audited(&before),
                    new: audited(&material),
                };
                Ok((material, vec![change]))
            })
        })
        .await?)
}

/// Toggles whether a material requires a lot identity on purchase receipts.
pub(crate) async fn set_lot_tracked(
    tx: &mut MutationTransaction<'_>,
    scope: &Scope,
    company_id: i64,
    item_id: i64,
    lot_tracked: bool,
) -> Result<Material, Error> {
    catalog_writable(tx.sql(), scope, company_id).await?;
    let (id, before) = fetch(tx.sql(), scope, company_id, item_id, "FOR UPDATE").await?;
    if before.retired {
        return Err(Error::MaterialRetired);
    }
    Ok(tx
        .mutate(move |sql| {
            Box::pin(async move {
                sql.execute(
                    "UPDATE factory_inventory_materials SET lot_tracked=$2,updated_at=now() WHERE id=$1",
                    &[&id, &lot_tracked],
                )
                .await?;
                let material = Material {
                    lot_tracked,
                    ..before.clone()
                };
                let change = Change {
                    kind: "factory_inventory_materials".into(),
                    id,
                    old: audited(&before),
                    new: audited(&material),
                };
                Ok((material, vec![change]))
            })
        })
        .await?)
}

/// Retires a material, preserving its posting history.
pub(crate) async fn retire(
    tx: &mut MutationTransaction<'_>,
    scope: &Scope,
    company_id: i64,
    item_id: i64,
) -> Result<Material, Error> {
    catalog_writable(tx.sql(), scope, company_id).await?;
    let (id, before) = fetch(tx.sql(), scope, company_id, item_id, "FOR UPDATE").await?;
    if before.retired {
        return Err(Error::MaterialRetired);
    }
    let has_stock: bool = tx.sql().query_one(
        "SELECT EXISTS(SELECT 1 FROM factory_inventory_transaction_entries WHERE tenant_id=$1 AND company_id=$2 AND material_id=$3 AND role='stock' GROUP BY location_id HAVING sum(native_quantity)<>0)",
        &[&scope.tenant(), &company_id, &id],
    ).await?.get(0);
    if has_stock {
        return Err(Error::MaterialHasStock);
    }
    Ok(tx
        .mutate(move |sql| {
            Box::pin(async move {
                sql.execute(
                    "UPDATE factory_inventory_materials SET retired_at=now(),updated_at=now() WHERE id=$1",
                    &[&id],
                )
                .await?;
                let material = Material {
                    retired: true,
                    ..before.clone()
                };
                let change = Change {
                    kind: "factory_inventory_materials".into(),
                    id,
                    old: audited(&before),
                    new: audited(&material),
                };
                Ok((material, vec![change]))
            })
        })
        .await?)
}
