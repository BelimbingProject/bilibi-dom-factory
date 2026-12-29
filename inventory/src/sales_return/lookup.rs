//! Material, location, unit, delivery-cost, and lot resolution for Commerce sales returns.
use super::{resolve::Blocker, ResolveSalesReturn, SalesReturn};
use crate::{
    contributions, items,
    ledger_request::{IdentityKind, NewIdentity},
    materials, settings, Decimal, Error, Inventory, Material,
};
use bilibi_database::MutationTransaction;
use bilibi_tenancy::Scope;
use rust_decimal::prelude::FromStr;
use std::collections::BTreeMap;
use tokio_postgres::Transaction;

pub(super) struct Deducted {
    pub(super) recorded: bool,
    pub(super) items: Vec<i64>,
}

pub(super) async fn lookup_deducted(
    sql: &Transaction<'_>,
    tenant: i64,
    company_id: i64,
    order_id: i64,
    product_id: i64,
) -> std::result::Result<Deducted, tokio_postgres::Error> {
    let rows = sql
        .query(
            "SELECT item_id, bool_or(transaction_id IS NOT NULL) AS posted \
             FROM factory_inventory_delivery_deductions \
             WHERE tenant_id=$1 AND company_id=$2 AND order_id=$3 AND product_id=$4 \
             GROUP BY item_id",
            &[&tenant, &company_id, &order_id, &product_id],
        )
        .await?;
    Ok(Deducted {
        recorded: !rows.is_empty(),
        items: rows
            .iter()
            .filter(|row| row.get("posted"))
            .map(|row| row.get("item_id"))
            .collect(),
    })
}

pub(super) async fn resolve_material(
    tx: &MutationTransaction<'_>,
    scope: &Scope,
    row: &SalesReturn,
    resolution: &ResolveSalesReturn,
    deducted: &[i64],
) -> std::result::Result<(crate::Item, i64, Material), Blocker> {
    let company_id = row.company_id;
    let item_id = match (resolution.item_id, deducted) {
        (Some(id), _) if deducted.contains(&id) => id,
        (None, [id]) => *id,
        _ => {
            let skus: Vec<String> = tx
                .sql()
                .query(
                    "SELECT sku FROM commerce_inventory_items \
                     WHERE tenant_id=$1 AND company_id=$2 AND id = ANY($3) ORDER BY sku",
                    &[&scope.tenant(), &company_id, &deducted],
                )
                .await?
                .iter()
                .map(|row| row.get(0))
                .collect();
            return Err(Blocker::Exception {
                code: "item_unresolved",
                field: "item_id",
                message: format!(
                    "Choose an item delivered on order {}: {}.",
                    row.order_number,
                    skus.join(", ")
                ),
            });
        }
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
            message: format!("Material {} is retired and cannot receive stock.", item.sku),
        });
    }
    Ok((item, material_id, material))
}

pub(super) async fn resolve_location(
    tx: &MutationTransaction<'_>,
    inventory: &Inventory,
    scope: &Scope,
    row: &SalesReturn,
    resolution: &ResolveSalesReturn,
) -> std::result::Result<i64, Blocker> {
    let tenant = scope.tenant();
    let company_id = row.company_id;
    if let Some(location_id) = resolution.location_id.or(row.resolved_location_id) {
        let exists = tx
            .sql()
            .query_opt(
                "SELECT id FROM factory_inventory_locations WHERE tenant_id=$1 AND company_id=$2 AND id=$3",
                &[&tenant, &company_id, &location_id],
            )
            .await?;
        return exists.map(|r| r.get(0)).ok_or_else(|| Blocker::Exception {
            code: "location_unresolved",
            field: "location_id",
            message: format!("Location #{location_id} was not found."),
        });
    }
    if let Some(event_code) = row.event_location_code.as_deref() {
        let code = event_code.trim().to_uppercase();
        let found = tx
            .sql()
            .query_opt(
                "SELECT id FROM factory_inventory_locations WHERE tenant_id=$1 AND company_id=$2 AND code=$3",
                &[&tenant, &company_id, &code],
            )
            .await?;
        return found.map(|r| r.get(0)).ok_or_else(|| Blocker::Exception {
            code: "location_unresolved",
            field: "location_id",
            message: format!(
                "Sales return named warehouse/location {code}, which does not match any stock location."
            ),
        });
    }
    let default_code = settings::read_location_setting(
        tx.sql(),
        &inventory.settings,
        scope,
        company_id,
        contributions::RETURN_LOCATION_KEY,
    )
    .await?;
    let Some(default_code) = default_code else {
        return Err(Blocker::Exception {
            code: "location_unresolved",
            field: "location_id",
            message: "Set a Sales return location or choose a location to restock this return."
                .into(),
        });
    };
    let found = tx
        .sql()
        .query_opt(
            "SELECT id FROM factory_inventory_locations WHERE tenant_id=$1 AND company_id=$2 AND code=$3",
            &[&tenant, &company_id, &default_code],
        )
        .await?;
    found.map(|r| r.get(0)).ok_or_else(|| Blocker::Exception {
        code: "location_unresolved",
        field: "location_id",
        message: format!(
            "Configured Sales return location {default_code} does not match an active location."
        ),
    })
}

pub(super) async fn resolve_unit(
    tx: &MutationTransaction<'_>,
    tenant: i64,
    company_id: i64,
    material_id: i64,
    unit_code: &str,
    resolution: &ResolveSalesReturn,
) -> std::result::Result<Option<i64>, Blocker> {
    if let Some(unit_id) = resolution.unit_id {
        let row = tx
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
        let Some(row) = row else {
            return Err(Blocker::Exception {
                code: "unit_unresolved",
                field: "unit_id",
                message: "Selected unit was not found or is retired.".into(),
            });
        };
        if row.get::<_, bool>("native") {
            return Ok(None);
        }
        if row.get::<_, bool>("conversion") {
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

pub(super) fn reviewer_cost(
    row: &SalesReturn,
    resolution: &ResolveSalesReturn,
) -> Result<Option<Decimal>, Blocker> {
    if let Some(cost) = resolution.unit_cost {
        let cost = cost.normalize();
        if cost < Decimal::ZERO
            || cost.scale() > 12
            || cost >= Decimal::from(1_000_000_000_000_000_i64)
        {
            return Err(Blocker::Exception {
                code: "cost_invalid",
                field: "unit_cost",
                message: "Unit cost must be a non-negative decimal with at most 12 decimal places."
                    .into(),
            });
        }
        return Ok(Some(cost));
    }
    if let Some(saved_cost) = row.resolved_unit_cost.as_deref() {
        let cost = Decimal::from_str(saved_cost.trim())
            .map(|d| d.normalize())
            .map_err(|_| Blocker::Fatal(super::invalid("unit_cost", "is invalid")))?;
        return Ok(Some(cost));
    }

    Ok(None)
}

pub(super) fn requested_lot_code<'a>(
    row: &'a SalesReturn,
    resolution: &'a ResolveSalesReturn,
) -> Option<&'a str> {
    resolution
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
            row.event_lot_code
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
        })
}

pub(super) async fn destination(
    tx: &MutationTransaction<'_>,
    tenant: i64,
    material_id: i64,
    material: &Material,
    row: &SalesReturn,
    resolution: &ResolveSalesReturn,
) -> Result<(Option<i64>, Option<NewIdentity>), Blocker> {
    let company_id = row.company_id;
    let explicit_override = resolution
        .lot_code
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty());
    if !material.lot_tracked {
        if explicit_override.is_some() {
            return Err(Blocker::Exception {
                code: "lot_not_tracked",
                field: "lot_code",
                message: format!(
                    "Material {} is not lot-tracked and cannot take a lot code.",
                    material.sku
                ),
            });
        }
        return Ok((None, None));
    }

    if let Some(explicit_code) = requested_lot_code(row, resolution) {
        if explicit_code.len() > 255 {
            return Err(Blocker::Exception {
                code: "lot_invalid",
                field: "lot_code",
                message: "Lot code must be at most 255 bytes.".into(),
            });
        }
        if let Some(existing_id) =
            find_lot_id(tx, tenant, company_id, material_id, explicit_code).await?
        {
            return Ok((Some(existing_id), None));
        }
        return Ok((None, Some(new_lot(explicit_code.to_owned()))));
    }
    Ok((None, None))
}

fn new_lot(code: String) -> NewIdentity {
    NewIdentity {
        kind: IdentityKind::Lot,
        code,
        dimensions: BTreeMap::new(),
    }
}

pub(super) async fn return_lot(
    tx: &MutationTransaction<'_>,
    tenant: i64,
    material_id: i64,
    row: &SalesReturn,
) -> Result<NewIdentity, Blocker> {
    let company_id = row.company_id;
    let clean_num: String = row
        .return_number
        .chars()
        .filter(|c| !c.is_control())
        .take(200)
        .collect();
    let base = format!("RET-{clean_num}-{}", row.line_number);
    let code = if find_lot_id(tx, tenant, company_id, material_id, &base)
        .await?
        .is_none()
    {
        base
    } else {
        let fallback = format!("RET-{clean_num}-{}-R{}", row.line_number, row.id);
        if find_lot_id(tx, tenant, company_id, material_id, &fallback)
            .await?
            .is_none()
        {
            fallback
        } else {
            format!("{fallback}-{}", row.return_id)
        }
    };
    Ok(new_lot(code))
}

async fn find_lot_id(
    tx: &MutationTransaction<'_>,
    tenant: i64,
    company_id: i64,
    material_id: i64,
    code: &str,
) -> Result<Option<i64>, tokio_postgres::Error> {
    Ok(tx
        .sql()
        .query_opt(
            "SELECT id FROM factory_inventory_identities \
             WHERE tenant_id=$1 AND company_id=$2 AND material_id=$3 AND code=$4",
            &[&tenant, &company_id, &material_id, &code],
        )
        .await?
        .map(|row| row.get(0)))
}
