//! Formula-derived variance for a live transform completion.
//!
//! A transform balances per native unit, so a formula that converts between
//! units (grams and millilitres into cups, say) leaves a native-unit
//! difference that Inventory records as variance. When the recorded lines are
//! exactly the formula's quantities, that difference is the formula's own
//! conversion and needs no hand-written explanation; when they are not, the
//! caller is told what differs and what to supply.
use crate::{Error, Result};
use bilibi_factory_inventory::{Inventory, Material, StockLine, UnitVariance, Variance};
use bilibi_factory_product_definition::{FormulaRevision, Operation};
use bilibi_tenancy::Scope;
use serde_json::{json, Value};
use std::collections::BTreeMap;

/// The variance a transform needs, or `None` when its native units already
/// balance. Reads every line's native unit and conversion on the caller's
/// connection, with the same version choice Inventory posts with, and keeps
/// the arithmetic in PostgreSQL.
pub(crate) async fn derive(
    inventory: &Inventory,
    client: &(impl tokio_postgres::GenericClient + Sync),
    scope: &Scope,
    company: i64,
    formula: &FormulaRevision,
    operation: &Operation,
    inputs: &[StockLine],
    outputs: &[StockLine],
) -> Result<Option<Variance>> {
    let mut materials: BTreeMap<i64, Material> = BTreeMap::new();
    let mut unit_codes: BTreeMap<i64, String> = BTreeMap::new();
    // The conversion version each recorded line pins, by item and unit. A
    // unit two lines pin differently is ambiguous and derives nothing.
    let mut pinned: BTreeMap<(i64, i64), Option<i32>> = BTreeMap::new();
    let mut records = Vec::new();
    for (role, sign, lines) in [("input", 1, inputs), ("output", -1, outputs)] {
        for line in lines {
            let material = match materials.get(&line.item_id).cloned() {
                Some(material) => material,
                None => {
                    let material = inventory
                        .get_material_on(client, scope, company, line.item_id)
                        .await?;
                    unit_codes.insert(material.native_unit.id, material.native_unit.code.clone());
                    materials.insert(line.item_id, material.clone());
                    material
                }
            };
            let unit = line.unit_id.unwrap_or(material.native_unit.id);
            if unit != material.native_unit.id {
                let key = (line.item_id, unit);
                match pinned.get(&key) {
                    Some(previous) if *previous != line.conversion_version => {
                        pinned.insert(key, None);
                    }
                    _ => {
                        pinned.insert(key, line.conversion_version);
                    }
                }
            }
            let factor = if unit == material.native_unit.id {
                "1".to_owned()
            } else if line.conversion_version.is_none() {
                // The completion refuses an unpinned non-native unit itself;
                // keep that refusal instead of deriving over an unspecified
                // future conversion.
                return Ok(None);
            } else {
                inventory
                    .get_conversion_on(
                        client,
                        scope,
                        company,
                        line.item_id,
                        unit,
                        line.conversion_version,
                    )
                    .await?
                    .factor
                    .to_string()
            };
            records.push(json!({
                "side": "actual",
                "item_id": line.item_id,
                "role": role,
                "quantity": line.quantity.to_string(),
                "factor": factor,
                "unit_id": material.native_unit.id,
                "sign": sign,
            }));
        }
    }
    for line in &formula.lines {
        // Only the items this operation takes and yields: another operation of
        // the same routing records the rest of the formula.
        let in_operation = match line.role.as_str() {
            "input" => operation.inputs.contains(&line.item_id),
            "output" => operation.outputs.contains(&line.item_id),
            _ => false,
        };
        if !in_operation {
            continue;
        }
        let material = match materials.get(&line.item_id).cloned() {
            Some(material) => material,
            None => {
                let material = inventory
                    .get_material_on(client, scope, company, line.item_id)
                    .await?;
                unit_codes.insert(material.native_unit.id, material.native_unit.code.clone());
                materials.insert(line.item_id, material.clone());
                material
            }
        };
        let version = if line.unit_id == material.native_unit.id {
            None
        } else {
            // Only a version a recorded line pinned: the latest conversion is
            // a choice, not the line's meaning.
            match pinned.get(&(line.item_id, line.unit_id)).copied().flatten() {
                Some(version) => Some(version),
                None => return Ok(None),
            }
        };
        let factor = if line.unit_id == material.native_unit.id {
            "1".to_owned()
        } else {
            inventory
                .get_conversion_on(client, scope, company, line.item_id, line.unit_id, version)
                .await
                .map_err(|error| {
                    Error::VarianceRequired(format!(
                        "formula item {} names unit {} without a usable conversion ({error})",
                        line.item_id, line.unit_id
                    ))
                })?
                .factor
                .to_string()
        };
        records.push(json!({
            "side": "formula",
            "item_id": line.item_id,
            "role": line.role,
            "quantity": line.quantity,
            "factor": factor,
            "unit_id": material.native_unit.id,
            "sign": 0,
        }));
    }
    let records = Value::Array(records);
    // Inputs count for the difference and outputs against it, as the ledger
    // records it; the native quantity is the ledger's own rounding.
    let differences: Vec<(i64, String)> = client
        .query(
            "SELECT unit_id,trim_scale(sum(round(quantity::numeric*factor::numeric,12)*sign))::text FROM jsonb_to_recordset($1) AS r(side text,item_id bigint,role text,quantity text,factor text,unit_id bigint,sign integer) WHERE side='actual' GROUP BY unit_id HAVING sum(round(quantity::numeric*factor::numeric,12)*sign)<>0 ORDER BY unit_id",
            &[&records],
        )
        .await?
        .iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect();
    if differences.is_empty() {
        return Ok(None);
    }
    let mismatches: Vec<(i64, String, String, String)> = client
        .query(
            "WITH r AS (SELECT * FROM jsonb_to_recordset($1) AS x(side text,item_id bigint,role text,quantity text,factor text,unit_id bigint,sign integer)), totals AS (SELECT item_id,role,side,sum(round(quantity::numeric*factor::numeric,12)) AS total FROM r GROUP BY item_id,role,side), a AS (SELECT * FROM totals WHERE side='actual'), e AS (SELECT * FROM totals WHERE side='formula') SELECT coalesce(a.item_id,e.item_id),coalesce(a.role,e.role),trim_scale(coalesce(a.total,0))::text,trim_scale(coalesce(e.total,0))::text FROM a FULL OUTER JOIN e ON e.item_id=a.item_id AND e.role=a.role WHERE a.total IS NULL OR e.total IS NULL OR a.total<>e.total ORDER BY 1,2",
            &[&records],
        )
        .await?
        .iter()
        .map(|row| (row.get(0), row.get(1), row.get(2), row.get(3)))
        .collect();
    if !mismatches.is_empty() {
        let detail = mismatches
            .iter()
            .map(|(item, role, actual, expected)| {
                format!("item {item} {role}: recorded {actual}, formula {expected}")
            })
            .collect::<Vec<_>>()
            .join("; ");
        return Err(Error::VarianceRequired(format!(
            "{detail}. Record the formula's quantities, or give variance.shared or variance.units (unit_id, evidence, reconciliation_basis) for each differing native unit"
        )));
    }
    Ok(Some(Variance::Units(
        differences
            .into_iter()
            .map(|(unit, difference)| UnitVariance {
                unit_id: unit,
                evidence: format!("Recorded lines match formula revision {}", formula.version),
                reconciliation_basis: format!(
                    "Operation {} records the published formula; unit {} nets {difference} across its lines",
                    operation.code,
                    unit_codes.get(&unit).map_or("the native", String::as_str),
                ),
            })
            .collect(),
    )))
}
