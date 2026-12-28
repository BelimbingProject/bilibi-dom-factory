//! Material, location, unit, delivery-cost, and lot resolution for Commerce sales returns.
use super::{resolve::Blocker, ResolveSalesReturn, SalesReturn};
use crate::{
    contributions, items,
    ledger_request::{IdentityKind, NewIdentity, StockLine},
    materials, posting_cost, settings, Decimal, Error, Inventory, Material,
};
use bilibi_database::MutationTransaction;
use bilibi_tenancy::Scope;
use rust_decimal::prelude::FromStr;
use std::{collections::BTreeMap, time::SystemTime};
use tokio_postgres::Transaction;

pub(super) struct DeliveryFact {
    pub(super) transaction_id: i64,
    pub(super) entry_id: i64,
    pub(super) effective_at: SystemTime,
    identity_id: Option<i64>,
    lot_code: Option<String>,
    unit_cost: Option<Decimal>,
    extended_cost: Option<String>,
    pub(super) native_quantity: String,
    delivery_quantity: String,
    delivery_unit_id: Option<i64>,
    recorded_quantity: Decimal,
    recorded_unit_id: i64,
    conversion_version: Option<i32>,
}

impl DeliveryFact {
    pub(super) fn restore(&self, line: &StockLine) -> StockLine {
        StockLine {
            identity_id: self.identity_id,
            quantity: self.recorded_quantity,
            unit_id: Some(self.recorded_unit_id),
            conversion_version: self.conversion_version,
            ..line.clone()
        }
    }
}

pub(super) enum PostingPlan {
    Receipt {
        new_identity: Option<NewIdentity>,
        resolved_lot_code: Option<String>,
    },
    Restore {
        resolved_lot_code: Option<String>,
    },
    Correction {
        delivery_tx_id: i64,
        identity_id: Option<i64>,
        resolved_lot_code: Option<String>,
    },
}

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
) -> std::result::Result<(i64, String, i64, Material), Blocker> {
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
    Ok((item.id, item.sku, material_id, material))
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

pub(super) async fn lookup_delivery_facts(
    tx: &MutationTransaction<'_>,
    tenant: i64,
    company_id: i64,
    order_id: i64,
    product_id: i64,
    item_id: i64,
) -> std::result::Result<Vec<DeliveryFact>, tokio_postgres::Error> {
    let rows = tx
        .sql()
        .query(
            "SELECT dd.transaction_id, te.id AS entry_id, te.identity_id, iden.code AS lot_code, \
                    dd.quantity::text AS delivery_quantity, dd.unit_id AS delivery_unit_id, t.effective_at, \
                    ce.unit_cost::text AS unit_cost, ce.extended_cost::text AS extended_cost, \
                    te.recorded_quantity, te.recorded_unit_id, cv.version, te.native_quantity::text AS native_quantity \
             FROM factory_inventory_delivery_deductions dd \
             JOIN factory_inventory_transactions t \
               ON t.tenant_id = dd.tenant_id AND t.company_id = dd.company_id AND t.id = dd.transaction_id \
             JOIN factory_inventory_transaction_entries te \
               ON te.tenant_id = dd.tenant_id AND te.company_id = dd.company_id \
              AND te.transaction_id = dd.transaction_id AND te.role = 'stock' AND te.native_quantity < 0 \
             LEFT JOIN factory_inventory_unit_conversions cv \
               ON cv.tenant_id = te.tenant_id AND cv.company_id = te.company_id AND cv.id = te.conversion_id \
             LEFT JOIN factory_inventory_cost_entries ce \
               ON ce.tenant_id = dd.tenant_id AND ce.company_id = dd.company_id \
              AND ce.transaction_entry_id = te.id AND ce.entry_kind = 'posting' \
             LEFT JOIN factory_inventory_identities iden \
               ON iden.company_id = te.company_id AND iden.id = te.identity_id \
             WHERE dd.tenant_id = $1 AND dd.company_id = $2 \
               AND dd.order_id = $3 AND dd.item_id = $4 AND dd.product_id = $5 \
               AND dd.transaction_id IS NOT NULL \
             ORDER BY dd.id ASC, te.id ASC",
            &[&tenant, &company_id, &order_id, &item_id, &product_id],
        )
        .await?;
    Ok(rows
        .into_iter()
        .map(|r| {
            let uc_str: Option<String> = r.get("unit_cost");
            let unit_cost = uc_str
                .as_deref()
                .and_then(|s| Decimal::from_str(s.trim()).ok())
                .map(|d| d.normalize());
            DeliveryFact {
                transaction_id: r.get("transaction_id"),
                entry_id: r.get("entry_id"),
                effective_at: r.get("effective_at"),
                delivery_quantity: r.get("delivery_quantity"),
                delivery_unit_id: r.get("delivery_unit_id"),
                identity_id: r.get("identity_id"),
                lot_code: r.get("lot_code"),
                unit_cost,
                extended_cost: r.get("extended_cost"),
                native_quantity: r.get("native_quantity"),
                recorded_quantity: r.get("recorded_quantity"),
                recorded_unit_id: r.get("recorded_unit_id"),
                conversion_version: r.get("version"),
            }
        })
        .collect())
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn resolve_cost(
    tx: &MutationTransaction<'_>,
    inventory: &Inventory,
    scope: &Scope,
    company_id: i64,
    material_id: i64,
    row: &SalesReturn,
    resolution: &ResolveSalesReturn,
    delivery_facts: &[DeliveryFact],
    effective_at: SystemTime,
) -> std::result::Result<Decimal, Blocker> {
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
        return Ok(cost);
    }
    if let Some(saved_cost) = row.resolved_unit_cost.as_deref() {
        let cost = Decimal::from_str(saved_cost.trim())
            .map(|d| d.normalize())
            .map_err(|_| Blocker::Fatal(super::invalid("unit_cost", "is invalid")))?;
        return Ok(cost);
    }

    let valued: Vec<&DeliveryFact> = delivery_facts
        .iter()
        .filter(|f| f.unit_cost.is_some() && f.extended_cost.is_some())
        .collect();
    if let Some(first_cost) = valued.first().and_then(|f| f.unit_cost) {
        if valued.iter().all(|f| f.unit_cost == Some(first_cost)) {
            return Ok(first_cost);
        }
        let exts: Vec<String> = valued
            .iter()
            .filter_map(|f| f.extended_cost.clone())
            .collect();
        let qtys: Vec<String> = valued.iter().map(|f| f.native_quantity.clone()).collect();
        let avg_str: Option<String> = tx
            .sql()
            .query_one(
                "WITH pairs AS (
                   SELECT abs(e::numeric) AS ext, abs(q::numeric) AS qty
                   FROM unnest($1::text[], $2::text[]) AS p(e, q)
                 )
                 SELECT CASE WHEN sum(qty) > 0 THEN round(sum(ext) / sum(qty), 12)::text ELSE NULL END
                 FROM pairs",
                &[&exts, &qtys],
            )
            .await?
            .get(0);
        if let Some(avg_str) = avg_str {
            if let Ok(avg) = Decimal::from_str(avg_str.trim()) {
                return Ok(avg.normalize());
            }
        }
    }

    posting_cost::material_wacd_unit_cost(
        tx.sql(),
        &inventory.settings,
        scope,
        company_id,
        material_id,
        Some(effective_at),
    )
    .await
    .map_err(Blocker::from)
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

pub(super) fn original_lot_restoration(
    material: &Material,
    row: &SalesReturn,
    resolution: &ResolveSalesReturn,
    facts: &[DeliveryFact],
    full_undo: bool,
) -> Option<PostingPlan> {
    if !full_undo || !material.lot_tracked || requested_lot_code(row, resolution).is_some() {
        return None;
    }
    let first = facts.first()?;
    let identity_id = first.identity_id?;
    if facts.iter().any(|fact| fact.identity_id.is_none()) {
        return None;
    }
    let resolved_lot_code = if facts
        .iter()
        .all(|fact| fact.identity_id == Some(identity_id))
    {
        first.lot_code.clone()
    } else {
        None
    };
    Some(PostingPlan::Restore { resolved_lot_code })
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn resolve_posting_plan(
    tx: &MutationTransaction<'_>,
    tenant: i64,
    company_id: i64,
    material_id: i64,
    material: &Material,
    row: &SalesReturn,
    resolution: &ResolveSalesReturn,
    delivery_facts: &[DeliveryFact],
    item_id: i64,
    unit_id: Option<i64>,
) -> std::result::Result<PostingPlan, Blocker> {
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
        return Ok(PostingPlan::Receipt {
            new_identity: None,
            resolved_lot_code: None,
        });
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
            let matching_tx = delivery_facts
                .iter()
                .find(|f| f.identity_id == Some(existing_id))
                .or_else(|| delivery_facts.first())
                .map(|f| f.transaction_id);
            if let Some(delivery_tx_id) = matching_tx {
                return Ok(PostingPlan::Correction {
                    delivery_tx_id,
                    identity_id: Some(existing_id),
                    resolved_lot_code: Some(explicit_code.to_owned()),
                });
            }
            return Err(Blocker::Exception {
                code: "lot_conflict",
                field: "lot_code",
                message: format!(
                    "Lot code {explicit_code} already exists for material {} and no original delivery deduction was found to return into.",
                    material.sku
                ),
            });
        }
        return Ok(PostingPlan::Receipt {
            new_identity: Some(NewIdentity {
                kind: IdentityKind::Lot,
                code: explicit_code.to_owned(),
                dimensions: BTreeMap::new(),
            }),
            resolved_lot_code: Some(explicit_code.to_owned()),
        });
    }

    let mut distinct_lots: Vec<(i64, String, i64)> = Vec::new();
    for fact in delivery_facts {
        if let (Some(id), Some(code)) = (fact.identity_id, fact.lot_code.as_ref()) {
            if !distinct_lots.iter().any(|(existing, _, _)| *existing == id) {
                distinct_lots.push((id, code.clone(), fact.transaction_id));
            }
        }
    }
    if let [(lot_id, lot_code, delivery_tx_id)] = distinct_lots.as_slice() {
        let covered = within_deducted(
            tx,
            row,
            material_id,
            item_id,
            unit_id,
            delivery_facts,
            Some(*lot_id),
            tenant,
        )
        .await?;
        if covered.fits {
            return Ok(PostingPlan::Correction {
                delivery_tx_id: *delivery_tx_id,
                identity_id: Some(*lot_id),
                resolved_lot_code: Some(lot_code.clone()),
            });
        }
    }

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
    Ok(PostingPlan::Receipt {
        new_identity: Some(NewIdentity {
            kind: IdentityKind::Lot,
            code: code.clone(),
            dimensions: BTreeMap::new(),
        }),
        resolved_lot_code: Some(code),
    })
}

pub(super) struct Coverage {
    pub(super) fits: bool,
    pub(super) full_undo: bool,
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn within_deducted(
    tx: &MutationTransaction<'_>,
    row: &SalesReturn,
    material_id: i64,
    item_id: i64,
    unit_id: Option<i64>,
    delivery_facts: &[DeliveryFact],
    identity_id: Option<i64>,
    tenant: i64,
) -> std::result::Result<Coverage, tokio_postgres::Error> {
    let taken: Vec<String> = delivery_facts
        .iter()
        .filter(|f| identity_id.is_none() || f.identity_id == identity_id)
        .map(|f| f.native_quantity.clone())
        .collect();
    let deliveries: BTreeMap<_, _> = delivery_facts
        .iter()
        .map(|fact| (fact.transaction_id, fact))
        .collect();
    let original_quantities: Vec<_> = deliveries
        .values()
        .filter(|fact| fact.delivery_unit_id == unit_id)
        .map(|fact| fact.delivery_quantity.clone())
        .collect();
    let same_unit = !deliveries.is_empty() && original_quantities.len() == deliveries.len();
    let coverage = tx
        .sql()
        .query_one(
            "WITH returned AS (
                 SELECT sum(te.native_quantity) AS quantity
                 FROM factory_inventory_sales_returns sr
                 JOIN factory_inventory_transactions t
                   ON t.tenant_id=sr.tenant_id AND t.company_id=sr.company_id
                  AND (t.sales_return_id=sr.id OR t.id=sr.transaction_id
                    OR t.request_id = sr.event_key || ':' || t.corrects_transaction_id)
                 JOIN factory_inventory_transaction_entries te
                   ON te.tenant_id=t.tenant_id AND te.company_id=t.company_id
                  AND te.transaction_id=t.id AND te.role='stock'
                 WHERE sr.tenant_id=$1 AND sr.company_id=$2 AND sr.order_id=$4
                   AND sr.resolved_item_id=$5 AND sr.product_id=$10
                   AND ($9::bigint IS NULL OR te.identity_id=$9)
             ), amounts AS (
                 SELECT round($6::text::numeric * COALESCE((
                     SELECT factor FROM factory_inventory_unit_conversions
                     WHERE company_id=$2 AND material_id=$3 AND unit_id=$7 AND tenant_id=$1
                     ORDER BY version DESC LIMIT 1
                 ), 1), 12) AS requested,
                 COALESCE((SELECT sum(abs(q::numeric)) FROM unnest($8::text[]) AS q), 0) AS issued,
                 COALESCE((SELECT quantity FROM returned), 0) AS returned
             )
             SELECT requested <= issued - returned,
                    returned = 0 AND (
                        requested = issued
                        OR ($11 AND $6::text::numeric =
                            (SELECT sum(q::numeric) FROM unnest($12::text[]) AS q))
                    )
             FROM amounts",
            &[
                &tenant,
                &row.company_id,
                &material_id,
                &row.order_id,
                &item_id,
                &row.quantity.trim(),
                &unit_id,
                &taken,
                &identity_id,
                &row.product_id,
                &same_unit,
                &original_quantities,
            ],
        )
        .await?;
    Ok(Coverage {
        fits: coverage.get(0),
        full_undo: coverage.get(1),
    })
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
