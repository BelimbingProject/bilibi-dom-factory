//! Material, location, unit, lot, and prior-shipment resolution for warehouse transfers.
use super::{
    read_row, resolve::Blocker, ResolveWarehouseTransfer, WarehouseTransfer, COLUMNS, TABLE,
};
use crate::{items, materials, Error, Material};
use bilibi_database::MutationTransaction;
use bilibi_tenancy::Scope;

pub(super) async fn resolve_material(
    tx: &MutationTransaction<'_>,
    scope: &Scope,
    row: &WarehouseTransfer,
    resolution: &ResolveWarehouseTransfer,
) -> Result<(i64, String, i64, Material), Blocker> {
    let tenant = scope.tenant();
    let company_id = row.company_id;
    let item_id = if let Some(id) = resolution.item_id.or(row.resolved_item_id) {
        if tx
            .sql()
            .query_opt(
                "SELECT 1 FROM commerce_inventory_items WHERE tenant_id=$1 AND company_id=$2 AND id=$3",
                &[&tenant, &company_id, &id],
            )
            .await?
            .is_none()
        {
            return Err(Blocker::Exception {
                code: "item_unresolved",
                field: "item_id",
                message: format!("Item #{id} does not exist in this company."),
            });
        }
        id
    } else {
        let Some(raw_ref) = row
            .item_ref
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return Err(Blocker::Exception {
                code: "item_unresolved",
                field: "item_id",
                message: format!(
                    "Transfer order #{} line {} has no item reference (SKU).",
                    row.transfer_number, row.line_number
                ),
            });
        };
        let normalized_sku = raw_ref.to_uppercase();
        let found = tx
            .sql()
            .query_opt(
                "SELECT id FROM commerce_inventory_items WHERE tenant_id=$1 AND company_id=$2 AND sku=$3",
                &[&tenant, &company_id, &normalized_sku],
            )
            .await?;
        let Some(found) = found else {
            return Err(Blocker::Exception {
                code: "item_unresolved",
                field: "item_id",
                message: format!(
                    "No material matches SKU {normalized_sku}, so create it or choose an existing one."
                ),
            });
        };
        found.get(0)
    };

    let item = items::fetch(tx.sql(), scope, company_id, item_id, false)
        .await
        .map_err(|err| match err {
            Error::ItemNotFound => Blocker::Exception {
                code: "item_unresolved",
                field: "item_id",
                message: format!("Item #{item_id} was not found in Inventory."),
            },
            other => Blocker::Fatal(other),
        })?;

    let (material_id, material) =
        match materials::fetch(tx.sql(), scope, company_id, item_id, "FOR UPDATE").await {
            Ok(pair) => pair,
            Err(Error::MaterialNotFound) => {
                return Err(Blocker::Exception {
                    code: "material_not_found",
                    field: "item_id",
                    message: format!(
                        "Item {} is not registered as a stocked material in Inventory.",
                        item.sku
                    ),
                });
            }
            Err(other) => return Err(Blocker::from(other)),
        };
    if material.retired {
        return Err(Blocker::Exception {
            code: "material_retired",
            field: "item_id",
            message: format!("Material {} is retired and cannot move stock.", item.sku),
        });
    }
    Ok((item.id, item.sku, material_id, material))
}

pub(super) async fn resolve_location(
    tx: &MutationTransaction<'_>,
    tenant: i64,
    company_id: i64,
    override_id: Option<i64>,
    saved_id: Option<i64>,
    event_code: &str,
    field: &'static str,
) -> Result<(i64, String), Blocker> {
    if let Some(location_id) = override_id.or(saved_id) {
        let row = tx
            .sql()
            .query_opt(
                "SELECT id, code FROM factory_inventory_locations WHERE tenant_id=$1 AND company_id=$2 AND id=$3",
                &[&tenant, &company_id, &location_id],
            )
            .await?;
        return row
            .map(|r| (r.get(0), r.get(1)))
            .ok_or_else(|| Blocker::Exception {
                code: "location_unresolved",
                field,
                message: format!("Location #{location_id} was not found in Inventory."),
            });
    }
    let code = event_code.trim().to_uppercase();
    let row = tx
        .sql()
        .query_opt(
            "SELECT id, code FROM factory_inventory_locations WHERE tenant_id=$1 AND company_id=$2 AND code=$3",
            &[&tenant, &company_id, &code],
        )
        .await?;
    row.map(|r| (r.get(0), r.get(1)))
        .ok_or_else(|| Blocker::Exception {
            code: "location_unresolved",
            field,
            message: format!(
                "Location {code} does not exist, so create it or choose an existing one."
            ),
        })
}

pub(super) async fn resolve_unit(
    tx: &MutationTransaction<'_>,
    tenant: i64,
    company_id: i64,
    material_id: i64,
    unit_code: &str,
    resolution: &ResolveWarehouseTransfer,
    row: &WarehouseTransfer,
) -> Result<Option<i64>, Blocker> {
    if let Some(unit_id) = resolution.unit_id.or(row.resolved_unit_id) {
        let found = tx
            .sql()
            .query_opt(
                "SELECT u.id = m.native_unit_id AS native, \
                        EXISTS(SELECT 1 FROM factory_inventory_unit_conversions c \
                               WHERE c.company_id=m.company_id AND c.material_id=m.id AND c.unit_id=u.id) AS conversion \
                 FROM factory_inventory_units u \
                 JOIN factory_inventory_materials m ON m.company_id=u.company_id AND m.id=$4 \
                 WHERE u.tenant_id=$1 AND u.company_id=$2 AND u.retired_at IS NULL AND u.id=$3",
                &[&tenant, &company_id, &unit_id, &material_id],
            )
            .await?;
        let Some(found) = found else {
            return Err(Blocker::Exception {
                code: "unit_unresolved",
                field: "unit_id",
                message: "Selected unit was not found or is retired.".into(),
            });
        };
        if found.get::<_, bool>("native") {
            return Ok(None);
        }
        if found.get::<_, bool>("conversion") {
            return Ok(Some(unit_id));
        }
        return Err(Blocker::Exception {
            code: "unit_unresolved",
            field: "unit_id",
            message: "Selected unit has no conversion defined for this material.".into(),
        });
    }

    let trimmed = unit_code.trim();
    let exact = tx
        .sql()
        .query(
            "SELECT u.id, u.id = m.native_unit_id AS native, \
                    EXISTS(SELECT 1 FROM factory_inventory_unit_conversions c \
                           WHERE c.company_id=m.company_id AND c.material_id=m.id AND c.unit_id=u.id) AS conversion \
             FROM factory_inventory_units u \
             JOIN factory_inventory_materials m ON m.company_id=u.company_id AND m.id=$4 \
             WHERE u.tenant_id=$1 AND u.company_id=$2 AND u.retired_at IS NULL AND u.code=$3",
            &[&tenant, &company_id, &trimmed, &material_id],
        )
        .await?;
    let matched = if exact.len() == 1 {
        Some(exact.into_iter().next().expect("one row"))
    } else {
        let insensitive = tx
            .sql()
            .query(
                "SELECT u.id, u.id = m.native_unit_id AS native, \
                        EXISTS(SELECT 1 FROM factory_inventory_unit_conversions c \
                               WHERE c.company_id=m.company_id AND c.material_id=m.id AND c.unit_id=u.id) AS conversion \
                 FROM factory_inventory_units u \
                 JOIN factory_inventory_materials m ON m.company_id=u.company_id AND m.id=$4 \
                 WHERE u.tenant_id=$1 AND u.company_id=$2 AND u.retired_at IS NULL AND lower(u.code)=lower($3)",
                &[&tenant, &company_id, &trimmed, &material_id],
            )
            .await?;
        if insensitive.len() == 1 {
            Some(insensitive.into_iter().next().expect("one row"))
        } else {
            None
        }
    };

    let Some(unit_row) = matched else {
        return Err(Blocker::Exception {
            code: "unit_unresolved",
            field: "unit_id",
            message: format!("Unit {trimmed} does not match an active unit of this material."),
        });
    };
    if unit_row.get::<_, bool>("native") {
        Ok(None)
    } else if unit_row.get::<_, bool>("conversion") {
        Ok(Some(unit_row.get("id")))
    } else {
        Err(Blocker::Exception {
            code: "unit_unresolved",
            field: "unit_id",
            message: format!(
                "No conversion is defined from unit {trimmed} to this material's native unit."
            ),
        })
    }
}

pub(super) async fn resolve_lot(
    tx: &MutationTransaction<'_>,
    tenant: i64,
    company_id: i64,
    material_id: i64,
    sku: &str,
    row: &WarehouseTransfer,
    resolution: &ResolveWarehouseTransfer,
) -> Result<(Option<i64>, Option<String>), Blocker> {
    let lot_code = resolution
        .lot_code
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .or_else(|| {
            row.resolved_lot_code
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
        })
        .or_else(|| {
            row.lot_code
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
        });
    let Some(code) = lot_code else {
        return Ok((None, None));
    };
    let found = tx
        .sql()
        .query_opt(
            "SELECT id FROM factory_inventory_identities \
             WHERE tenant_id=$1 AND company_id=$2 AND material_id=$3 AND code=$4",
            &[&tenant, &company_id, &material_id, &code],
        )
        .await?;
    let Some(identity_row) = found else {
        return Err(Blocker::Exception {
            code: "lot_unresolved",
            field: "lot_code",
            message: format!("Lot {code} was not found for material {sku}."),
        });
    };
    Ok((Some(identity_row.get(0)), Some(code.to_owned())))
}

pub(super) async fn lookup_shipment_row(
    tx: &MutationTransaction<'_>,
    tenant: i64,
    company_id: i64,
    shipment_line_id: i64,
) -> Result<Option<WarehouseTransfer>, Blocker> {
    let row = tx
        .sql()
        .query_opt(
            &format!(
                "SELECT {COLUMNS} FROM {TABLE} \
                 WHERE tenant_id=$1 AND company_id=$2 AND shipment_line_id=$3 AND kind='shipment' \
                 LIMIT 1 FOR UPDATE"
            ),
            &[&tenant, &company_id, &shipment_line_id],
        )
        .await?;
    row.as_ref()
        .map(read_row)
        .transpose()
        .map_err(Blocker::Fatal)
}

/// The conversion version the shipment line was posted through. A receipt or
/// close of the same goods converts through it, so a conversion redefined in
/// transit does not change the quantity that arrives or is written off.
/// `None` leaves the ledger on the current version: a native-unit leg, or a
/// shipment this inbox did not post in the same unit.
pub(super) async fn shipped_conversion_version(
    tx: &MutationTransaction<'_>,
    tenant: i64,
    row: &WarehouseTransfer,
    material_id: i64,
    unit_id: Option<i64>,
) -> Result<Option<i32>, Blocker> {
    let (Some(shipment_line_id), Some(unit_id)) = (row.shipment_line_id, unit_id) else {
        return Ok(None);
    };
    let found = tx
        .sql()
        .query_opt(
            &format!(
                "SELECT cv.version FROM {TABLE} s \
                 JOIN factory_inventory_transaction_entries e ON e.tenant_id=s.tenant_id \
                   AND e.company_id=s.company_id AND e.transaction_id=s.transaction_id \
                   AND e.role='stock' AND e.material_id=$4 AND e.recorded_unit_id=$5 \
                 JOIN factory_inventory_unit_conversions cv ON cv.tenant_id=e.tenant_id \
                   AND cv.company_id=e.company_id AND cv.id=e.conversion_id \
                 WHERE s.tenant_id=$1 AND s.company_id=$2 AND s.shipment_line_id=$3 \
                   AND s.kind='shipment' AND s.status='posted' \
                 ORDER BY e.id LIMIT 1"
            ),
            &[
                &tenant,
                &row.company_id,
                &shipment_line_id,
                &material_id,
                &unit_id,
            ],
        )
        .await?;
    Ok(found.map(|found| found.get(0)))
}
