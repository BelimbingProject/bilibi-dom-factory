//! A full undo of an order item issued from several lots. Nothing is left to
//! guess: every issued lot takes back what it gave, at the value it was booked
//! at, by one correction for each delivery.
use super::{
    invalid,
    lookup::{requested_lot_code, DeliveryFact},
    resolve::Blocker,
    ResolveSalesReturn, SalesReturn,
};
use crate::{
    ledger,
    ledger_request::{PostingRequest, StockLine, TransactionKind},
    money::StockMoney,
    Decimal, Error, Inventory, Material,
};
use bilibi_database::MutationTransaction;
use bilibi_tenancy::Scope;
use std::{collections::HashMap, time::SystemTime};

/// SQL: whether transaction `t` is sales return `sr`'s correction of a second
/// or later delivery. The first one carries the return's event key alone, like
/// any other return, and is the return's own `transaction_id`.
pub(crate) const LATER_CORRECTION: &str =
    "t.request_id = sr.event_key || ':' || t.corrects_transaction_id";

pub(super) struct Restored {
    pub(super) transaction_id: i64,
    pub(super) delivery_transaction_id: i64,
    pub(super) unit_cost: String,
}

/// Whether this return, naming no lot, takes back everything the order item
/// issued from several known lots. A quantity equal in the material's own unit
/// counts whatever unit the return uses. So does the delivered quantity in the
/// delivered unit, whose conversion may have changed since.
pub(super) async fn is_full_undo(
    tx: &MutationTransaction<'_>,
    tenant: i64,
    row: &SalesReturn,
    resolution: &ResolveSalesReturn,
    (material_id, material): (i64, &Material),
    item_id: i64,
    unit_id: Option<i64>,
) -> Result<bool, tokio_postgres::Error> {
    if !material.lot_tracked || requested_lot_code(row, resolution).is_some() {
        return Ok(false);
    }
    let unit_id = unit_id.unwrap_or(material.native_unit.id);
    Ok(tx
        .sql()
        .query_one(
            "WITH delivered AS (
               SELECT transaction_id, quantity, COALESCE(unit_id, $8) AS unit_id
               FROM factory_inventory_delivery_deductions
               WHERE tenant_id=$1 AND company_id=$2 AND order_id=$3 AND product_id=$4 AND item_id=$5
                 AND transaction_id IS NOT NULL
             ), issued AS (
               SELECT te.identity_id, abs(te.native_quantity) AS quantity
               FROM factory_inventory_transaction_entries te
               WHERE te.tenant_id=$1 AND te.company_id=$2 AND te.role='stock'
                 AND te.transaction_id IN (SELECT transaction_id FROM delivered)
             ), returned AS (
               SELECT $6::text::numeric AS quantity,
                      round($6::text::numeric * COALESCE((
                        SELECT factor FROM factory_inventory_unit_conversions
                        WHERE tenant_id=$1 AND company_id=$2 AND material_id=$9 AND unit_id=$7
                        ORDER BY version DESC LIMIT 1
                      ), 1), 12) AS native
             )
             SELECT COALESCE((
                 SELECT count(DISTINCT identity_id) > 1 AND bool_and(identity_id IS NOT NULL)
                 FROM issued
               ), false)
               AND ((SELECT native FROM returned) = (SELECT sum(quantity) FROM issued)
                 OR (SELECT bool_and(unit_id=$7)
                       AND sum(quantity) = (SELECT quantity FROM returned) FROM delivered))
               AND NOT EXISTS(
                 SELECT 1 FROM factory_inventory_sales_returns
                 WHERE tenant_id=$1 AND company_id=$2 AND order_id=$3 AND product_id=$4
                   AND resolved_item_id=$5 AND transaction_id IS NOT NULL)",
            &[
                &tenant,
                &row.company_id,
                &row.order_id,
                &row.product_id,
                &item_id,
                &row.quantity.trim(),
                &unit_id,
                &material.native_unit.id,
                &material_id,
            ],
        )
        .await?
        .get(0))
}

/// Posts one correction for each delivery. `request` carries what they share,
/// `line` their item, location and unit cost. `priced` means the reviewer set
/// that cost; otherwise each issue is taken back at its booked value.
#[expect(
    clippy::too_many_arguments,
    reason = "each is one independent input of the settlement"
)]
pub(super) async fn post(
    tx: &mut MutationTransaction<'_>,
    inventory: &Inventory,
    scope: &Scope,
    company_id: i64,
    facts: &[DeliveryFact],
    mut request: PostingRequest,
    line: &StockLine,
    priced: bool,
) -> Result<Restored, Blocker> {
    let tenant = scope.tenant();
    let issued: Vec<i64> = facts.iter().map(|fact| fact.transaction_id).collect();
    let deliveries: Vec<(i64, SystemTime)> = tx
        .sql()
        .query(
            "SELECT id, effective_at FROM factory_inventory_transactions \
             WHERE tenant_id=$1 AND company_id=$2 AND id = ANY($3) ORDER BY effective_at, id",
            &[&tenant, &company_id, &issued],
        )
        .await?
        .iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect();
    let Some(&(first_delivery, _)) = deliveries.first() else {
        return Err(Blocker::Fatal(Error::TransactionNotFound));
    };

    // A deduction can post after the return came in. Dated before it, the
    // return would change the average cost that deduction is valued at, and the
    // two would no longer cancel.
    let last_issue = deliveries.iter().map(|(_, at)| *at).max();
    if last_issue > request.effective_at {
        request.effective_at = last_issue.filter(|at| *at <= SystemTime::now());
        request
            .evidence
            .push_str(" Dated when its delivery left stock.");
    }

    let shares = if priced {
        priced_shares(tx, inventory, scope, company_id, &issued, line).await?
    } else {
        HashMap::new()
    };
    let event_key = request.request_id.clone();
    let mut posted = Vec::with_capacity(deliveries.len());
    let result: Result<String, Blocker> = async {
        // Oldest delivery first, reading each booked value just before taking it
        // back: a correction can change the cost of a later delivery on its day.
        for (delivery_id, _) in deliveries {
            if !posted.is_empty() {
                // LATER_CORRECTION finds these again.
                request.request_id = format!("{event_key}:{delivery_id}");
            }
            request.corrects_transaction_id = Some(delivery_id);
            request.lines =
                issued_lines(tx, tenant, company_id, delivery_id, line, &shares).await?;
            let correction = ledger::post(
                tx,
                &inventory.settings,
                &inventory.events,
                &inventory.currencies,
                scope,
                company_id,
                TransactionKind::Correction,
                &request,
                None,
                None,
            )
            .await?;
            posted.push(correction.id);
        }
        if priced {
            Ok(line.unit_cost.unwrap_or_default().to_string())
        } else {
            Ok(tx
                .sql()
                .query_one(
                    "SELECT round(sum(p.extended_cost) / sum(p.native_quantity), 12)::text \
                     FROM factory_inventory_cost_entries p \
                     WHERE p.tenant_id=$1 AND p.company_id=$2 AND p.transaction_id = ANY($3) \
                       AND p.entry_kind='posting'",
                    &[&tenant, &company_id, &posted],
                )
                .await?
                .get(0))
        }
    }
    .await;
    let unit_cost = match result {
        Ok(unit_cost) => unit_cost,
        Err(error) => {
            // The worker records a refusal and commits. Never let that
            // commit keep only some of the deliveries.
            if !posted.is_empty() {
                tx.poison();
            }
            return Err(error);
        }
    };
    Ok(Restored {
        transaction_id: posted[0],
        delivery_transaction_id: first_delivery,
        unit_cost,
    })
}

/// The lines that take back one delivery: the quantity, unit and conversion
/// each lot was issued with, at its share of the reviewer's price or at the
/// value the issue is booked at now.
async fn issued_lines(
    tx: &MutationTransaction<'_>,
    tenant: i64,
    company_id: i64,
    delivery_id: i64,
    line: &StockLine,
    shares: &HashMap<i64, Decimal>,
) -> Result<Vec<StockLine>, Blocker> {
    let rows = tx
        .sql()
        .query(
            "SELECT te.id, te.identity_id, te.recorded_quantity, te.recorded_unit_id, cv.version, \
                    (SELECT abs(sum(c.extended_cost))::text FROM factory_inventory_cost_entries c \
                     WHERE c.company_id=te.company_id AND c.transaction_entry_id=te.id \
                       AND c.entry_kind<>'landed_cost' AND c.counterpart_role IS NULL) AS booked \
             FROM factory_inventory_transaction_entries te \
             LEFT JOIN factory_inventory_unit_conversions cv \
               ON cv.company_id=te.company_id AND cv.id=te.conversion_id \
             WHERE te.tenant_id=$1 AND te.company_id=$2 AND te.transaction_id=$3 AND te.role='stock' \
             ORDER BY te.id",
            &[&tenant, &company_id, &delivery_id],
        )
        .await?;
    rows.iter()
        .map(|row| {
            let booked = row
                .get::<_, Option<String>>("booked")
                .map(|total| decimal(&total))
                .transpose()?;
            let extended_cost = shares.get(&row.get("id")).copied().or(booked);
            Ok(StockLine {
                identity_id: row.get("identity_id"),
                quantity: row.get("recorded_quantity"),
                unit_id: Some(row.get("recorded_unit_id")),
                conversion_version: row.get("version"),
                unit_cost: line.unit_cost.filter(|_| extended_cost.is_none()),
                extended_cost,
                ..line.clone()
            })
        })
        .collect()
}

/// The reviewer's unit cost priced once for the whole return, then shared by
/// issue entry, so rounding each lot alone cannot change the total.
async fn priced_shares(
    tx: &MutationTransaction<'_>,
    inventory: &Inventory,
    scope: &Scope,
    company_id: i64,
    issued: &[i64],
    line: &StockLine,
) -> Result<HashMap<i64, Decimal>, Blocker> {
    let rows = tx
        .sql()
        .query(
            "SELECT te.id, abs(te.native_quantity)::text, i.currency_code::text \
             FROM factory_inventory_transaction_entries te \
             JOIN factory_inventory_materials m ON m.company_id=te.company_id AND m.id=te.material_id \
             JOIN commerce_inventory_items i ON i.company_id=m.company_id AND i.id=m.item_id \
             WHERE te.tenant_id=$1 AND te.company_id=$2 AND te.transaction_id = ANY($3) \
               AND te.role='stock' ORDER BY te.id",
            &[&scope.tenant(), &company_id, &issued],
        )
        .await?;
    let code: String = rows.first().map(|row| row.get(2)).unwrap_or_default();
    let weights = rows
        .iter()
        .map(|row| decimal(row.get(1)))
        .collect::<Result<Vec<_>, _>>()?;
    let money = StockMoney::load(tx.sql(), &inventory.currencies, scope, company_id).await?;
    let shares = weights
        .iter()
        .try_fold(Decimal::ZERO, |sum, weight| sum.checked_add(*weight))
        .and_then(|quantity| money.line(&code, quantity, line.unit_cost.unwrap_or_default()))
        .and_then(|total| money.split(&code, total, &weights))
        .ok_or_else(|| invalid("unit_cost", "makes the total too large"))?;
    Ok(rows.iter().map(|row| row.get(0)).zip(shares).collect())
}

fn decimal(text: &str) -> Result<Decimal, Blocker> {
    text.parse::<Decimal>()
        .map(|value| value.normalize())
        .map_err(|_| invalid("sales_return", "has a figure too large to take back").into())
}
