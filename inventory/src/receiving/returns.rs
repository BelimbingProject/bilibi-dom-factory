//! Purchasing identifies an order line, not a receipt, lot or location.
use super::{read_row, resolve::Blocker, PurchaseReceipt, COLUMNS, TABLE};
use crate::{contributions, ledger, money::StockMoney, Decimal, Error, Inventory};
use bilibi_authz::SystemScope;
use bilibi_database::MutationTransaction;
use bilibi_tenancy::Scope;

fn hold(code: &'static str, message: &str) -> Blocker {
    Blocker::Exception {
        code,
        field: "purchase_receipt",
        message: message.into(),
    }
}

/// The worker and manual retry both hold the writable company lock. Never
/// borrow another line's stock, even if its material balance would allow it.
pub(super) async fn source(
    tx: &MutationTransaction<'_>,
    tenant: i64,
    row: &PurchaseReceipt,
    quantity: Decimal,
) -> Result<(PurchaseReceipt, Decimal), Blocker> {
    let candidates = tx
        .sql()
        .query(
            &format!(
                "SELECT {COLUMNS},used.qty::text AS returned
         FROM {TABLE} r
         CROSS JOIN LATERAL (
            SELECT coalesce(sum(v.received_quantity),0) AS qty, bool_or(v.kind='reversal') AS reversed
            FROM {TABLE} v
            WHERE v.tenant_id=r.tenant_id AND v.company_id=r.company_id
              AND v.reverses_purchase_receipt_id=r.id AND v.status='posted'
         ) used
         WHERE tenant_id=$1 AND company_id=$2 AND order_id=$3 AND order_line_id=$4
           AND kind='receipt' AND status='posted' AND lower(unit_code)=lower($5)
           AND used.reversed IS NOT TRUE AND received_quantity>used.qty
         ORDER BY posted_at,id FOR UPDATE OF r"
            ),
            &[
                &tenant,
                &row.company_id,
                &row.order_id,
                &row.order_line_id,
                &row.unit_code,
            ],
        )
        .await?;
    let mut source = None;
    let mut stock = None;
    for candidate in candidates {
        let receipt = read_row(&candidate)?;
        let key = (
            receipt.resolved_item_id,
            receipt.resolved_location_id,
            receipt.identity_id,
            receipt.resolved_unit_id,
        );
        if stock.replace(key).is_some_and(|previous| previous != key) {
            return Err(hold(
                "return_ambiguous",
                "Check which stock was sent back before correcting the receipts.",
            ));
        }
        let returned = decimal(candidate.get("returned"))?;
        if source.is_none() && decimal(&receipt.received_quantity)? - returned >= quantity {
            source = Some((receipt, returned));
        }
    }
    source.ok_or_else(|| {
        hold(
            "return_unmatched",
            "Check the quantity and unit against the order’s posted receipts.",
        )
    })
}

fn decimal(value: &str) -> Result<Decimal, Blocker> {
    value
        .parse()
        .map_err(|_| Blocker::Fatal(Error::TransactionEntryNotFound))
}

/// A cost revision changes the cumulative target, not what previous
/// corrections actually removed. A return never adds value to stock.
pub(super) async fn cost(
    tx: &MutationTransaction<'_>,
    inventory: &Inventory,
    scope: &Scope,
    receipt: &PurchaseReceipt,
    entry: &ledger::Entry,
    prior: Decimal,
    quantity: Decimal,
) -> Result<Decimal, Blocker> {
    let currency = entry
        .currency_code
        .as_ref()
        .ok_or(Error::TransactionEntryNotFound)?;
    let money = StockMoney::of(tx.sql(), &inventory.currencies, scope, [currency.clone()]).await?;
    let original = entry
        .recorded_quantity
        .ok_or(Error::TransactionEntryNotFound)?;
    let total = entry
        .extended_cost
        .as_deref()
        .ok_or(Error::TransactionEntryNotFound)?;
    let result = tx
        .sql()
        .query_one(
            "SELECT greatest(0, round($1::text::numeric * ($2::numeric + $3::numeric)
                                      / $4::numeric,$5::int) + coalesce(sum(c.extended_cost),0))::text
             FROM factory_inventory_purchase_receipts v
             JOIN factory_inventory_cost_entries c
               ON c.tenant_id=v.tenant_id AND c.company_id=v.company_id AND c.transaction_id=v.transaction_id
              AND c.entry_kind<>'landed_cost' AND c.counterpart_role IS NULL
             WHERE v.tenant_id=$6 AND v.company_id=$7 AND v.reverses_purchase_receipt_id=$8
               AND v.kind='return' AND v.status='posted'",
            &[&total, &prior, &quantity, &original, &money.scale(currency),
               &scope.tenant(), &receipt.company_id, &receipt.id],
        )
        .await?;
    decimal(result.get(0))
}

/// Independent publishers can deliver the return first. Recheck only waiting
/// lines on this order when the stock finally posts, including manual retries.
pub(super) async fn retry_waiting(
    tx: &mut MutationTransaction<'_>,
    inventory: &Inventory,
    tenant: i64,
    receipt: &PurchaseReceipt,
) -> Result<(), Blocker> {
    let waiting = tx
        .sql()
        .query(
            "SELECT id FROM factory_inventory_purchase_receipts
         WHERE tenant_id=$1 AND company_id=$2 AND order_id=$3 AND order_line_id=$4
           AND kind='return' AND status='exception' AND exception_code='return_unmatched'
         ORDER BY id",
            &[
                &tenant,
                &receipt.company_id,
                &receipt.order_id,
                &receipt.order_line_id,
            ],
        )
        .await?;
    if !waiting.is_empty() {
        let system =
            SystemScope::rehydrate(tx.sql(), tenant, Some(contributions::DELIVERY_PRINCIPAL))
                .await?;
        for row in waiting {
            inventory
                .queue_retry(tx, &system, false, row.get(0))
                .await?;
        }
    }
    Ok(())
}
