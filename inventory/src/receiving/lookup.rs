//! Material, location, unit, cost, and lot resolution for incoming goods receipts.
use super::{
    invalid,
    resolve::{Blocker, PortFacts},
    PurchaseReceipt, ResolvePurchaseReceipt,
};
use crate::{
    contributions, items,
    ledger_request::{IdentityKind, NewIdentity},
    materials, settings, Decimal, Error, Inventory, Material,
};
use bilibi_database::MutationTransaction;
use bilibi_tenancy::Scope;
use rust_decimal::prelude::FromStr;
use std::collections::BTreeMap;

pub(super) async fn resolve_material(
    tx: &MutationTransaction<'_>,
    scope: &Scope,
    row: &PurchaseReceipt,
    resolution: &ResolvePurchaseReceipt,
    port: &PortFacts,
) -> std::result::Result<(i64, String, String, i64, Material), Blocker> {
    let tenant = scope.tenant();
    let company_id = row.company_id;
    let item_id = if let Some(id) = resolution
        .item_id
        .or(row.resolved_item_id)
        .or(row.event_item_id)
    {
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
        let candidate_ref = row.event_item_ref.as_deref().or(port.item_ref.as_deref());
        let Some(raw_ref) = candidate_ref.map(str::trim).filter(|s| !s.is_empty()) else {
            if let Some((code, msg)) = &port.unavailable {
                return Err(Blocker::Exception {
                    code,
                    field: "item_id",
                    message: msg.clone(),
                });
            }
            return Err(Blocker::Exception {
                code: "item_unresolved",
                field: "item_id",
                message: format!(
                    "Purchase order #{} line {} ({}) has no item reference (SKU). Choose a material to stock.",
                    row.order_number, row.order_line_number, row.description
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
                    "No item with SKU {normalized_sku} exists in Inventory. Create the material or choose an existing one."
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
            message: format!("Material {} is retired and cannot receive stock.", item.sku),
        });
    }
    Ok((item.id, item.sku, item.currency_code, material_id, material))
}

pub(super) async fn resolve_location(
    tx: &MutationTransaction<'_>,
    inventory: &Inventory,
    scope: &Scope,
    row: &PurchaseReceipt,
    resolution: &ResolvePurchaseReceipt,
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
                "Receipt named warehouse/location {code}, which does not match any stock location."
            ),
        });
    }
    let default_code = settings::read_location_setting(
        tx.sql(),
        &inventory.settings,
        scope,
        company_id,
        contributions::RECEIVING_LOCATION_KEY,
    )
    .await?;
    let Some(default_code) = default_code else {
        return Err(Blocker::Exception {
            code: "location_unresolved",
            field: "location_id",
            message: "No location was named on the receipt and no default purchase receiving location is configured.".into(),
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
            "Default purchase receiving location {default_code} does not match an active location."
        ),
    })
}

pub(super) async fn resolve_unit(
    tx: &MutationTransaction<'_>,
    tenant: i64,
    company_id: i64,
    material_id: i64,
    unit_code: &str,
    resolution: &ResolvePurchaseReceipt,
    row: &PurchaseReceipt,
) -> std::result::Result<Option<i64>, Blocker> {
    if let Some(unit_id) = resolution.unit_id.or(row.resolved_unit_id) {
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

pub(super) async fn resolve_cost(
    tx: &MutationTransaction<'_>,
    row: &PurchaseReceipt,
    port: &PortFacts,
    resolution: &ResolvePurchaseReceipt,
    item_currency: &str,
) -> std::result::Result<(Option<Decimal>, Option<Decimal>, Option<Decimal>), Blocker> {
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
        return Ok((Some(cost), None, Some(cost)));
    }
    if let Some(saved_cost) = row.resolved_unit_cost.as_deref() {
        let cost = Decimal::from_str(saved_cost.trim())
            .map(|d| d.normalize())
            .map_err(|_| Blocker::Fatal(invalid("unit_cost", "is invalid")))?;
        return Ok((Some(cost), None, Some(cost)));
    }
    let event_cost = row
        .event_unit_cost
        .as_deref()
        .and_then(|s| Decimal::from_str(s.trim()).ok())
        .map(|d| d.normalize())
        .or_else(|| port.matching_unit_cost(&row.unit_code));
    let Some(po_unit_price) = event_cost else {
        if port.unit_cost.is_some() && !port.unit_matches(&row.unit_code) {
            let message = match port.unit_code.as_deref() {
                Some(po_unit) => format!(
                    "Purchase order line unit {po_unit} differs from receipt unit {}. Enter a unit cost in {item_currency} per native unit to post.",
                    row.unit_code
                ),
                None => format!(
                    "Purchase order line unit is missing and cannot be matched to receipt unit {}. Enter a unit cost in {item_currency} per native unit to post.",
                    row.unit_code
                ),
            };
            return Err(Blocker::Exception {
                code: "cost_unit_mismatch",
                field: "unit_cost",
                message,
            });
        }
        if let Some((code, msg)) = &port.unavailable {
            return Err(Blocker::Exception {
                code,
                field: "unit_cost",
                message: msg.clone(),
            });
        }
        return Err(Blocker::Exception {
            code: "cost_unresolved",
            field: "unit_cost",
            message: "Receipt has no unit cost and the purchase order line cost could not be read. Enter a unit cost to post.".into(),
        });
    };

    let po_currency = row
        .event_currency_code
        .as_deref()
        .or_else(|| port.matching_currency_code(&row.unit_code));
    if let Some(po_cur) = po_currency {
        if po_cur != item_currency {
            return Err(Blocker::Exception {
                code: "currency_mismatch",
                field: "unit_cost",
                message: format!(
                    "Purchase order currency {po_cur} differs from item currency {item_currency}. Enter a unit cost in {item_currency} to post."
                ),
            });
        }
    }

    let ext_str: String = tx
        .sql()
        .query_one(
            "SELECT round($1::text::numeric * $2::text::numeric, 12)::text",
            &[&row.received_quantity, &po_unit_price.to_string()],
        )
        .await?
        .get(0);
    let ext = Decimal::from_str(ext_str.trim())
        .map(|d| d.normalize())
        .map_err(|_| Blocker::Exception {
            code: "cost_invalid",
            field: "unit_cost",
            message: "Computed receipt cost is too large for the ledger.".into(),
        })?;
    Ok((None, Some(ext), None))
}

pub(super) async fn resolve_lot(
    tx: &MutationTransaction<'_>,
    tenant: i64,
    company_id: i64,
    material_id: i64,
    material: &Material,
    row: &PurchaseReceipt,
    resolution: &ResolvePurchaseReceipt,
) -> std::result::Result<(Option<NewIdentity>, Option<String>), Blocker> {
    let explicit_override = resolution
        .lot_code
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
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

    let explicit = explicit_override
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
        });

    let code = if let Some(explicit_code) = explicit {
        if explicit_code.len() > 255 {
            return Err(Blocker::Exception {
                code: "lot_invalid",
                field: "lot_code",
                message: "Lot code must be at most 255 bytes.".into(),
            });
        }
        if lot_exists(tx, tenant, company_id, material_id, explicit_code).await? {
            return Err(Blocker::Exception {
                code: "lot_conflict",
                field: "lot_code",
                message: format!(
                    "Lot code {explicit_code} already exists for material {}.",
                    material.sku
                ),
            });
        }
        explicit_code.to_owned()
    } else {
        let base = format!("LOT-{}-{}", row.receipt_number, row.line_number);
        if !lot_exists(tx, tenant, company_id, material_id, &base).await? {
            base
        } else {
            let fallback = format!("LOT-{}-{}-R{}", row.receipt_number, row.line_number, row.id);
            if !lot_exists(tx, tenant, company_id, material_id, &fallback).await? {
                fallback
            } else {
                format!("{fallback}-{}", row.receipt_line_id)
            }
        }
    };

    Ok((
        Some(NewIdentity {
            kind: IdentityKind::Lot,
            code: code.clone(),
            dimensions: BTreeMap::new(),
        }),
        Some(code),
    ))
}

async fn lot_exists(
    tx: &MutationTransaction<'_>,
    tenant: i64,
    company_id: i64,
    material_id: i64,
    code: &str,
) -> Result<bool, tokio_postgres::Error> {
    Ok(tx
        .sql()
        .query_opt(
            "SELECT 1 FROM factory_inventory_identities \
             WHERE tenant_id=$1 AND company_id=$2 AND material_id=$3 AND code=$4",
            &[&tenant, &company_id, &material_id, &code],
        )
        .await?
        .is_some())
}
