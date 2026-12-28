//! Lot parsing and oldest-lot-first stock resolution for delivery deductions.
use super::invalid;
use crate::{Decimal, Error, Observation, StockLine};
use rust_decimal::prelude::FromStr;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::time::SystemTime;
use tokio_postgres::{GenericClient, Transaction};

const MAX_LINE_QTY: i64 = 1_000_000_000_000;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryLot {
    pub lot_code: String,
    pub quantity: String,
}

fn validate_lot_code(raw: &str) -> Result<String, Error> {
    let trimmed = raw.trim();
    let len = trimmed.chars().count();
    if !(1..=255).contains(&len) || trimmed.chars().any(char::is_control) {
        return Err(invalid("lot_code", "must be 1–255 characters"));
    }
    Ok(trimmed.to_owned())
}

fn parse_positive_qty(value: Option<&Value>, field: &'static str) -> Result<Decimal, Error> {
    value
        .and_then(Value::as_str)
        .and_then(|text| Decimal::from_str(text.trim()).ok())
        .map(|qty| qty.normalize())
        .filter(|qty| {
            qty.is_sign_positive()
                && !qty.is_zero()
                && qty.scale() <= 12
                && *qty < Decimal::from(MAX_LINE_QTY)
        })
        .ok_or_else(|| invalid(field, "quantity must be a positive decimal"))
}

pub(super) fn parse_event_lots(
    line: &Map<String, Value>,
    line_quantity: Decimal,
) -> Result<Vec<DeliveryLot>, Error> {
    let line_qty = line_quantity.normalize();
    let single_lot_code = match line.get("lot_code") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) if text.trim().is_empty() => None,
        Some(Value::String(text)) => Some(validate_lot_code(text)?),
        Some(_) => return Err(invalid("lot_code", "must be a string")),
    };

    match line.get("lots") {
        None | Some(Value::Null) => Ok(single_lot_code
            .into_iter()
            .map(|lot_code| DeliveryLot {
                lot_code,
                quantity: line_qty.to_string(),
            })
            .collect()),
        Some(Value::Array(items)) if items.is_empty() => Ok(single_lot_code
            .into_iter()
            .map(|lot_code| DeliveryLot {
                lot_code,
                quantity: line_qty.to_string(),
            })
            .collect()),
        Some(Value::Array(items)) => {
            let mut merged: Vec<(String, Decimal)> = Vec::with_capacity(items.len());
            let mut total = Decimal::ZERO;
            for item in items {
                let obj = item
                    .as_object()
                    .ok_or_else(|| invalid("lots", "each entry must be an object"))?;
                let code = obj
                    .get("lot_code")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|code| !code.is_empty())
                    .ok_or_else(|| invalid("lot_code", "can't be blank"))?;
                let code = validate_lot_code(code)?;
                let qty = parse_positive_qty(obj.get("quantity"), "lots")?;
                total = total
                    .checked_add(qty)
                    .ok_or_else(|| invalid("lots", "exceeds delivered quantity"))?;
                if let Some((_, existing_qty)) = merged.iter_mut().find(|(c, _)| *c == code) {
                    *existing_qty = existing_qty
                        .checked_add(qty)
                        .ok_or_else(|| invalid("lots", "exceeds delivered quantity"))?;
                } else {
                    merged.push((code, qty));
                }
            }
            if total > line_qty {
                return Err(invalid("lots", "exceeds delivered quantity"));
            }
            if let Some(single) = single_lot_code {
                if merged.len() != 1 || merged[0].0 != single || merged[0].1.normalize() != line_qty
                {
                    return Err(invalid("lot_code", "conflicts with lots"));
                }
            }
            Ok(merged
                .into_iter()
                .map(|(lot_code, qty)| DeliveryLot {
                    lot_code,
                    quantity: qty.normalize().to_string(),
                })
                .collect())
        }
        Some(_) => Err(invalid("lots", "must be an array")),
    }
}

pub(super) fn to_json(lots: &[DeliveryLot]) -> Option<Value> {
    (!lots.is_empty()).then(|| json!(lots))
}

pub(super) fn from_json(value: Option<Value>) -> Vec<DeliveryLot> {
    value
        .and_then(|raw| serde_json::from_value(raw).ok())
        .unwrap_or_default()
}

/// The unit a sales line posts in, by exact code: `None` for the material's
/// native unit, else an active unit with a conversion.
pub(crate) async fn posted_unit(
    sql: &(impl GenericClient + Sync),
    tenant: i64,
    company_id: i64,
    material_id: i64,
    unit_code: &str,
) -> Result<Option<i64>, Error> {
    let rows = sql
        .query(
            "SELECT u.id, u.id = m.native_unit_id AS native, \
                    EXISTS (SELECT 1 FROM factory_inventory_unit_conversions c \
                            WHERE c.company_id=m.company_id AND c.material_id=m.id AND c.unit_id=u.id) AS conversion \
             FROM factory_inventory_units u \
             JOIN factory_inventory_materials m ON m.company_id=u.company_id AND m.id=$4 \
             WHERE u.tenant_id=$1 AND u.company_id=$2 AND u.retired_at IS NULL AND u.code=$3",
            &[&tenant, &company_id, &unit_code, &material_id],
        )
        .await?;
    let row = match rows.as_slice() {
        [row] => row,
        _ => return Err(invalid("unit", "does not match one unit of this material")),
    };
    if row.get::<_, bool>("native") {
        Ok(None)
    } else if row.get::<_, bool>("conversion") {
        Ok(Some(row.get("id")))
    } else {
        Err(invalid("unit", "does not match one unit of this material"))
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn resolve_stock_lines(
    sql: &Transaction<'_>,
    tenant: i64,
    company_id: i64,
    item_id: i64,
    material_id: i64,
    location_id: i64,
    quantity: Decimal,
    unit_id: Option<i64>,
    explicit_lots: &[DeliveryLot],
    earliest: SystemTime,
) -> Result<(SystemTime, Vec<StockLine>), Error> {
    let factor: String = match unit_id {
        Some(uid) => sql
            .query_opt(
                "SELECT factor::text FROM factory_inventory_unit_conversions \
                 WHERE tenant_id=$1 AND company_id=$2 AND material_id=$3 AND unit_id=$4 \
                 ORDER BY version DESC LIMIT 1",
                &[&tenant, &company_id, &material_id, &uid],
            )
            .await?
            .ok_or(Error::ConversionNotFound)?
            .get(0),
        None => "1".into(),
    };

    let mut lines = Vec::new();
    let mut claimed = Vec::with_capacity(explicit_lots.len());
    for lot in explicit_lots {
        let lot_qty = Decimal::from_str(lot.quantity.trim())
            .map(|qty| qty.normalize())
            .ok()
            .filter(|qty| qty.is_sign_positive() && !qty.is_zero())
            .ok_or_else(|| invalid("lots", "quantity must be a positive decimal"))?;
        let identity_id: i64 = sql
            .query_opt(
                "SELECT id FROM factory_inventory_identities \
                 WHERE tenant_id=$1 AND company_id=$2 AND material_id=$3 AND code=$4",
                &[&tenant, &company_id, &material_id, &lot.lot_code],
            )
            .await?
            .ok_or(Error::IdentityNotFound)?
            .get(0);
        lines.push(StockLine {
            item_id,
            location_id: Some(location_id),
            quantity: lot_qty,
            unit_id,
            identity_id: Some(identity_id),
            observation: Observation::Declared,
            ..StockLine::default()
        });
        claimed.push(json!({
            "identity_id": identity_id,
            "quantity": lot_qty.to_string(),
        }));
    }

    let quantity_str = quantity.normalize().to_string();
    let claimed_value = Value::Array(claimed);
    // Collapse history through delivery into each position's opening balance.
    // As in ledger::stock_suffices, a later draw must clear before that
    // transaction's additions. The minimum through all later draws can only
    // increase. Sum just those increases to find the first time both the
    // named claims and the remainder fit, without probing every date in turn.
    // If none fits, let the ledger report the precise shortage at delivery.
    let rows = sql
        .query(
            "WITH params AS (
               SELECT $5::text::numeric AS total_unit_qty,
                      $7::text::numeric AS factor,
                      COALESCE((
                        SELECT sum((x->>'quantity')::numeric)
                        FROM jsonb_array_elements($6::jsonb) AS x
                      ), 0) AS claimed_unit_qty
             ),
             need AS (
               SELECT total_unit_qty - claimed_unit_qty AS rem_unit_qty,
                      round((total_unit_qty - claimed_unit_qty) * factor, 12) AS needed_native,
                      factor
               FROM params
             ),
             claimed AS (
               SELECT (x->>'identity_id')::bigint AS identity_id,
                      sum(round((x->>'quantity')::numeric * (SELECT factor FROM need), 12)) AS native
               FROM jsonb_array_elements($6::jsonb) AS x
               GROUP BY 1
             ),
             moves AS (
               SELECT e.identity_id, GREATEST(t.effective_at, $8::timestamptz) AS at_time,
                      CASE WHEN t.effective_at > $8 THEN t.id END AS tx_id,
                      sum(e.native_quantity) AS net, sum(LEAST(e.native_quantity, 0)) AS draw
               FROM factory_inventory_transaction_entries e
               JOIN factory_inventory_transactions t
                 ON t.company_id = e.company_id AND t.id = e.transaction_id
               WHERE e.tenant_id = $1 AND e.company_id = $2 AND e.material_id = $3
                 AND e.role = 'stock' AND e.location_id = $4
                 AND ((SELECT needed_native FROM need) > 0 OR e.identity_id IN (SELECT identity_id FROM claimed))
               GROUP BY 1, 2, 3
             ),
             running AS (
               SELECT *, sum(net) OVER (PARTITION BY identity_id ORDER BY at_time, tx_id) AS balance
               FROM moves
             ),
             safe AS (
               SELECT identity_id, at_time, tx_id,
                      LEAST(balance, min(balance - net + draw) OVER (
                        PARTITION BY identity_id ORDER BY at_time, tx_id
                        ROWS BETWEEN 1 FOLLOWING AND UNBOUNDED FOLLOWING
                      )) AS qty
               FROM running
             ),
             supply AS (
               SELECT s.*, COALESCE(c.native, 0) AS claimed_native,
                      LEAST(s.qty, COALESCE(c.native, 0)) AS reserved,
                      CASE WHEN s.identity_id IS NULL OR i.kind = 'lot'
                           THEN GREATEST(s.qty - COALESCE(c.native, 0), 0) ELSE 0 END AS spare
               FROM safe s
               LEFT JOIN claimed c USING (identity_id)
               LEFT JOIN factory_inventory_identities i
                 ON i.company_id = $2 AND i.id = s.identity_id
             ),
             increases AS (
               SELECT at_time, reserved - lag(reserved, 1, 0) OVER w AS named,
                      spare - lag(spare, 1, 0) OVER w AS extra
               FROM supply WINDOW w AS (PARTITION BY identity_id ORDER BY at_time, tx_id)
             ),
             coverage AS (
               SELECT at_time, sum(named) OVER w AS named, sum(extra) OVER w AS extra
               FROM increases WINDOW w AS (ORDER BY at_time)
             ),
             posting AS (
               SELECT COALESCE(min(at_time), $8) AS issue_at FROM coverage
               WHERE named = COALESCE((SELECT sum(native) FROM claimed), 0)
                 AND extra >= (SELECT needed_native FROM need)
             ),
             avail AS (
               SELECT s.identity_id, st.effective_at, i.source_transaction_id,
                      s.claimed_native, max(s.spare) AS available_native
               FROM supply s
               JOIN factory_inventory_identities i ON i.company_id = $2 AND i.id = s.identity_id
               JOIN factory_inventory_transactions st
                 ON st.company_id = i.company_id AND st.id = i.source_transaction_id
               WHERE s.at_time <= (SELECT issue_at FROM posting)
                 AND i.kind = 'lot' AND s.spare > 0
               GROUP BY 1, 2, 3, 4
             ),
             ranked AS (
               SELECT a.identity_id,
                      a.claimed_native,
                      a.available_native,
                      COALESCE(
                        sum(a.available_native) OVER (
                          ORDER BY a.effective_at ASC, a.source_transaction_id ASC, a.identity_id ASC
                          ROWS BETWEEN UNBOUNDED PRECEDING AND 1 PRECEDING
                        ),
                        0
                      ) AS prior_native,
                      ROW_NUMBER() OVER (
                        ORDER BY a.effective_at ASC, a.source_transaction_id ASC, a.identity_id ASC
                      ) AS ord
               FROM avail a
             ),
             picks AS (
               SELECT r.ord,
                      r.identity_id,
                      r.claimed_native
                        + LEAST(r.available_native, (SELECT needed_native FROM need) - r.prior_native) AS take_native
               FROM ranked r
               WHERE r.prior_native < (SELECT needed_native FROM need)
               UNION ALL
               SELECT 9223372036854775807::bigint AS ord,
                      NULL::bigint AS identity_id,
                      (SELECT needed_native FROM need) - COALESCE((SELECT sum(available_native) FROM avail), 0) AS take_native
               WHERE (SELECT needed_native FROM need) > COALESCE((SELECT sum(available_native) FROM avail), 0)
             )
             SELECT posting.issue_at, p.identity_id,
                    p.take_native::text AS take_native,
                    n.rem_unit_qty::text AS rem_unit_qty,
                    (SELECT count(*) FROM avail) AS lot_count,
                    round(p.take_native / n.factor, 12)::text AS unit_qty,
                    (
                      round(p.take_native / n.factor, 12) > 0
                      AND round(p.take_native / n.factor, 12) < 1000000000000
                      AND round(round(p.take_native / n.factor, 12) * n.factor, 12) = p.take_native
                    ) AS exact_in_unit,
                    (p.take_native < 1000000000000) AS fits_native,
                    trunc(p.take_native / n.factor, 0)::text AS whole_unit_qty,
                    (p.take_native - round(trunc(p.take_native / n.factor, 0) * n.factor, 12))::text AS rem_native_qty
             FROM posting CROSS JOIN need n
             LEFT JOIN picks p ON p.take_native > 0
             ORDER BY p.ord ASC",
            &[
                &tenant,
                &company_id,
                &material_id,
                &location_id,
                &quantity_str,
                &claimed_value,
                &factor,
                &earliest,
            ],
        )
        .await?;

    // A fully named line needs no automatic picks.
    let effective_at = rows[0].get("issue_at");
    for row in rows {
        if row.get::<_, Option<&str>>("take_native").is_none() {
            continue;
        }
        let identity_id: Option<i64> = row.get("identity_id");
        let lot_count: i64 = row.get("lot_count");
        if identity_id.is_some() {
            lines.retain(|line| line.identity_id != identity_id);
        }
        if identity_id.is_none() && lot_count == 0 {
            let rem_qty = parse_decimal(row.get::<_, String>("rem_unit_qty").trim())?;
            lines.push(build_line(item_id, location_id, rem_qty, unit_id, None));
        } else if unit_id.is_none() {
            let native_qty = parse_decimal(row.get::<_, String>("take_native").trim())?;
            lines.push(build_line(
                item_id,
                location_id,
                native_qty,
                None,
                identity_id,
            ));
        } else if row.get::<_, bool>("exact_in_unit") {
            let unit_qty = parse_decimal(row.get::<_, String>("unit_qty").trim())?;
            lines.push(build_line(
                item_id,
                location_id,
                unit_qty,
                unit_id,
                identity_id,
            ));
        } else if row.get::<_, bool>("fits_native") {
            let native_qty = parse_decimal(row.get::<_, String>("take_native").trim())?;
            lines.push(build_line(
                item_id,
                location_id,
                native_qty,
                None,
                identity_id,
            ));
        } else {
            let whole = parse_decimal(row.get::<_, String>("whole_unit_qty").trim())?;
            if !whole.is_zero() {
                lines.push(build_line(
                    item_id,
                    location_id,
                    whole,
                    unit_id,
                    identity_id,
                ));
            }
            let rem_native = parse_decimal(row.get::<_, String>("rem_native_qty").trim())?;
            if !rem_native.is_zero() {
                lines.push(build_line(
                    item_id,
                    location_id,
                    rem_native,
                    None,
                    identity_id,
                ));
            }
        }
    }

    Ok((effective_at, lines))
}

fn parse_decimal(raw: &str) -> Result<Decimal, Error> {
    Decimal::from_str(raw)
        .map(|qty| qty.normalize())
        .map_err(|_| invalid("quantity", "must be a positive decimal"))
}

fn build_line(
    item_id: i64,
    location_id: i64,
    quantity: Decimal,
    unit_id: Option<i64>,
    identity_id: Option<i64>,
) -> StockLine {
    StockLine {
        item_id,
        location_id: Some(location_id),
        quantity,
        unit_id,
        identity_id,
        observation: Observation::Declared,
        ..StockLine::default()
    }
}
