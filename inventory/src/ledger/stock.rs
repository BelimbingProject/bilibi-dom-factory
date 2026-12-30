//! Check stock under the posting locks and identify a refused draw.
use super::Planned;
use crate::Error;
use bilibi_database::MutationTransaction;
use serde_json::{json, Value};
use std::time::SystemTime;

/// Every position a posting draws down must hold, at `effective` and at every
/// subsequent timestamp, all it draws there: the location's whole stock, then
/// the cited identity's stock there, then the unidentified pool for an
/// unidentified draw. The posting's own additions never cover its draws; the
/// material locks make these reads current.
pub(super) async fn stock_suffices(
    tx: &mut MutationTransaction<'_>,
    tenant: i64,
    company: i64,
    entries: &[Planned],
    effective: SystemTime,
    production_inputs: bool,
) -> Result<(), Error> {
    if !entries
        .iter()
        .any(|entry| entry.stock() && entry.negative())
    {
        return Ok(());
    }
    let stock_rows = Value::Array(
        entries
            .iter()
            .filter(|entry| entry.stock())
            .enumerate()
            .map(|(index, entry)| {
                json!({
                    "line": index + 1,
                    "material_id": entry.material_id,
                    "location_id": entry.location_id,
                    "identity_id": entry.identity_id,
                    "native_quantity": entry.native_quantity,
                    "creates_identity": entry.new_identity.is_some(),
                })
            })
            .collect(),
    );
    let checks = [
        (
            "p.material_id,p.location_id",
            "e.material_id=p.material_id AND e.location_id=p.location_id",
            "",
            Error::InsufficientStock,
        ),
        (
            "p.identity_id,p.location_id",
            "e.identity_id=p.identity_id AND e.location_id=p.location_id",
            "AND p.identity_id IS NOT NULL",
            Error::InsufficientIdentityStock,
        ),
        (
            "p.material_id,p.location_id",
            "e.material_id=p.material_id AND e.location_id=p.location_id AND e.identity_id IS NULL",
            "AND p.identity_id IS NULL AND NOT p.creates_identity",
            Error::InsufficientUnidentifiedStock,
        ),
    ];
    for (group, matched, filter, error) in checks {
        let sql = format!(
            "WITH pos AS (
               SELECT {group}, min(p.line) FILTER (WHERE p.native_quantity<0) AS line, sum(CASE WHEN p.native_quantity<0 THEN p.native_quantity ELSE 0 END) AS draw_delta, sum(p.native_quantity) AS net_delta
               FROM jsonb_to_recordset($3) AS p(line bigint,material_id bigint,location_id bigint,identity_id bigint,native_quantity numeric,creates_identity boolean)
               WHERE true {filter} GROUP BY {group}
               HAVING sum(CASE WHEN p.native_quantity<0 THEN p.native_quantity ELSE 0 END)<0
             )
             SELECT p.line, trim_scale(-p.draw_delta)::text,
                    trim_scale(greatest(-p.draw_delta+bad.balance,0))::text,
                    trim_scale(-bad.balance)::text
             FROM pos p CROSS JOIN LATERAL (
                 WITH base AS (
                   SELECT COALESCE(sum(e.native_quantity),0) AS qty
                   FROM factory_inventory_transaction_entries e JOIN factory_inventory_transactions t ON t.company_id=e.company_id AND t.id=e.transaction_id
                   WHERE e.tenant_id=$1 AND e.company_id=$2 AND e.role='stock' AND {matched} AND t.effective_at<=$4
                 ), later_tx AS (
                   SELECT t.effective_at, t.id AS tx_id,
                          sum(CASE WHEN e.native_quantity<0 THEN e.native_quantity ELSE 0 END) AS tx_draw,
                          sum(e.native_quantity) AS tx_net
                   FROM factory_inventory_transaction_entries e JOIN factory_inventory_transactions t ON t.company_id=e.company_id AND t.id=e.transaction_id
                   WHERE e.tenant_id=$1 AND e.company_id=$2 AND e.role='stock' AND {matched} AND t.effective_at>$4
                   GROUP BY t.effective_at, t.id
                 ), running AS (
                   SELECT (SELECT qty FROM base)+p.draw_delta AS bal
                   UNION ALL
                   SELECT (SELECT qty FROM base)+p.net_delta+COALESCE(sum(tx_net) OVER (ORDER BY effective_at,tx_id ROWS BETWEEN UNBOUNDED PRECEDING AND 1 PRECEDING),0)+tx_draw AS bal
                   FROM later_tx
                 )
                 SELECT bal AS balance FROM running WHERE bal<0 ORDER BY bal LIMIT 1
               ) bad ORDER BY p.line LIMIT 1"
        );
        if let Some(row) = tx
            .sql()
            .query_opt(&sql, &[&tenant, &company, &stock_rows, &effective])
            .await?
        {
            // Draws precede outputs and follow input order. Report the whole
            // pool's draw, including repeated lines and later commitments.
            if production_inputs {
                return Err(Error::ProductionShortage {
                    line: row.get(0),
                    requested: row.get(1),
                    available: row.get(2),
                    short: row.get(3),
                    reason: error.to_string(),
                });
            }
            return Err(error);
        }
    }
    Ok(())
}
