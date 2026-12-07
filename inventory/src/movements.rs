//! The company's stock entries in effective order, for a caller that replays
//! the whole ledger (an aging report), which the newest-500 list cannot serve.
use crate::{access, connection, Inventory, Result};
use bilibi_database::Db;
use bilibi_tenancy::Scope;
use std::time::SystemTime;

/// One stock entry of a posted transaction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StockMovement {
    pub entry_id: i64,
    pub transaction_id: i64,
    pub effective_at: SystemTime,
    pub item_id: i64,
    pub location_id: i64,
    pub identity_id: Option<i64>,
    /// Exact signed numeric(36,12), represented as decimal text.
    pub native_quantity: String,
}

impl Inventory {
    /// Stock entries effective before `before`, oldest first: by effective
    /// time, transaction, then entry, so one transaction's entries are
    /// adjacent. `after` is the `entry_id` of the previous page's last row.
    /// 100 by default, 500 at most.
    pub async fn list_stock_movements(
        &self,
        db: &Db,
        scope: &Scope,
        company_id: i64,
        before: SystemTime,
        after: Option<i64>,
        limit: Option<i64>,
    ) -> Result<Vec<StockMovement>> {
        connection!(db, client);
        access::readable(client, scope, company_id).await?;
        let limit = crate::limit(limit)?;
        let rows = client
            .query(
                "SELECT e.id, t.id, t.effective_at, m.item_id, e.location_id, e.identity_id, \
                        e.native_quantity::text \
                 FROM factory_inventory_transactions t \
                 JOIN factory_inventory_transaction_entries e \
                   ON e.tenant_id = t.tenant_id AND e.company_id = t.company_id \
                  AND e.transaction_id = t.id AND e.role = 'stock' \
                 JOIN factory_inventory_materials m \
                   ON m.company_id = e.company_id AND m.id = e.material_id \
                 WHERE t.tenant_id = $1 AND t.company_id = $2 AND t.effective_at < $3 \
                   AND ($4::bigint IS NULL OR (t.effective_at, t.id, e.id) > ( \
                       SELECT ct.effective_at, ct.id, ce.id \
                       FROM factory_inventory_transaction_entries ce \
                       JOIN factory_inventory_transactions ct \
                         ON ct.company_id = ce.company_id AND ct.id = ce.transaction_id \
                       WHERE ce.tenant_id = $1 AND ce.company_id = $2 AND ce.id = $4)) \
                 ORDER BY t.effective_at, t.id, e.id \
                 LIMIT $5",
                &[&scope.tenant(), &company_id, &before, &after, &limit],
            )
            .await?;
        Ok(rows
            .iter()
            .map(|row| StockMovement {
                entry_id: row.get(0),
                transaction_id: row.get(1),
                effective_at: row.get(2),
                item_id: row.get(3),
                location_id: row.get(4),
                identity_id: row.get(5),
                native_quantity: row.get(6),
            })
            .collect())
    }
}
