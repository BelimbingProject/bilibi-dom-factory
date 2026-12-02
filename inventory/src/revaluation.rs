//! Open-period Weighted Average Date (WACD) propagation when a back-dated
//! stock movement or open-period inflow cost-basis settlement shifts the pool
//! value of subsequent open-period stock entries.
use crate::Error;
use bilibi_database::Change;
use serde_json::{json, Value};
use std::{collections::HashSet, time::SystemTime};
use tokio_postgres::GenericClient;

/// Acquires company-wide material locks in ascending `id` order — matching
/// `closing::close_on` so concurrent back-dated postings, cost-basis
/// settlements and monthly closings never invert lock order.
pub(crate) async fn lock_all_materials(
    client: &(impl GenericClient + Sync),
    tenant: i64,
    company: i64,
) -> Result<(), Error> {
    client
        .query(
            "SELECT id FROM factory_inventory_materials WHERE tenant_id=$1 AND company_id=$2 ORDER BY id FOR UPDATE",
            &[&tenant, &company],
        )
        .await?;
    Ok(())
}

/// Checks whether a posting on `items` at `(effective_at, effective_date)`
/// precedes or ties any existing stock transaction on those items; when it
/// does, locks all company materials up front so `propagate_open_wacd` can
/// safely revalue affected downstream entries (including derived transform
/// outputs) inside the same transaction.
pub(crate) async fn prepare_posting_locks(
    client: &(impl GenericClient + Sync),
    tenant: i64,
    company: i64,
    items: &[i64],
    effective_at: SystemTime,
    effective_date: &str,
    timezone: &str,
) -> Result<bool, Error> {
    if items.is_empty() {
        return Ok(false);
    }
    let has_later: bool = client
        .query_one(
            "SELECT EXISTS(
               SELECT 1
               FROM factory_inventory_transactions t
               JOIN factory_inventory_transaction_entries se
                 ON se.company_id=t.company_id AND se.transaction_id=t.id AND se.role='stock'
               JOIN factory_inventory_materials m
                 ON m.company_id=se.company_id AND m.id=se.material_id
               WHERE t.tenant_id=$1 AND t.company_id=$2 AND m.item_id=ANY($6::bigint[])
                 AND (
                   (t.effective_at AT TIME ZONE $5)::date > $4::text::date
                   OR (
                     (t.effective_at AT TIME ZONE $5)::date = $4::text::date
                     AND t.effective_at >= $3::timestamptz
                   )
                 )
             )",
            &[
                &tenant,
                &company,
                &effective_at,
                &effective_date,
                &timezone,
                &items,
            ],
        )
        .await?
        .get(0);
    if has_later {
        lock_all_materials(client, tenant, company).await?;
    }
    Ok(has_later)
}

pub(crate) struct RevaluationScope<'a> {
    pub tenant: i64,
    pub company: i64,
    pub actor: i64,
    pub timezone: &'a str,
    pub seed_materials: &'a [i64],
    pub evidence: &'a str,
    pub reason: Option<&'a str>,
}

/// Recomputes WACD across the company's open (unclosed) calendar window and
/// appends `revaluation` cost entries for every affected material whose booked
/// open-period entries shifted.
pub(crate) async fn propagate_open_wacd(
    sql: &tokio_postgres::Transaction<'_>,
    ctx: &RevaluationScope<'_>,
    changes: &mut Vec<Change>,
) -> Result<(), bilibi_database::Error> {
    if ctx.seed_materials.is_empty() {
        return Ok(());
    }
    let bounds = sql
        .query_one(
            "SELECT
               COALESCE(
                 (SELECT (max(period_end) + 1)::text FROM factory_inventory_closings WHERE tenant_id=$1 AND company_id=$2),
                 (SELECT min((t.effective_at AT TIME ZONE $3)::date)::text
                  FROM factory_inventory_transactions t
                  WHERE t.tenant_id=$1 AND t.company_id=$2
                    AND EXISTS(SELECT 1 FROM factory_inventory_transaction_entries e WHERE e.company_id=t.company_id AND e.transaction_id=t.id AND e.role='stock'))
               ) AS p_start,
               (SELECT max((t.effective_at AT TIME ZONE $3)::date)::text
                FROM factory_inventory_transactions t
                WHERE t.tenant_id=$1 AND t.company_id=$2
                  AND EXISTS(SELECT 1 FROM factory_inventory_transaction_entries e WHERE e.company_id=t.company_id AND e.transaction_id=t.id AND e.role='stock')) AS p_end",
            &[&ctx.tenant, &ctx.company, &ctx.timezone],
        )
        .await?;
    let (Some(p_start), Some(p_end)): (Option<String>, Option<String>) =
        (bounds.get("p_start"), bounds.get("p_end"))
    else {
        return Ok(());
    };
    if p_start > p_end {
        return Ok(());
    }

    let affected: HashSet<i64> = sql
        .query(
            "WITH RECURSIVE affected(material_id) AS (
               SELECT unnest($4::bigint[])
               UNION
               SELECT out_e.material_id
               FROM affected a
               JOIN factory_inventory_transaction_entries in_e
                 ON in_e.tenant_id=$1 AND in_e.company_id=$2 AND in_e.material_id=a.material_id
                AND in_e.role='stock' AND in_e.native_quantity < 0
               JOIN factory_inventory_transactions t
                 ON t.company_id=in_e.company_id AND t.id=in_e.transaction_id AND t.kind='transform'
                AND (t.effective_at AT TIME ZONE $3)::date >= $5::text::date
               JOIN factory_inventory_transaction_entries out_e
                 ON out_e.company_id=t.company_id AND out_e.transaction_id=t.id
                AND out_e.role='stock' AND out_e.native_quantity > 0
                AND out_e.material_id IS NOT NULL
             )
             SELECT material_id FROM affected",
            &[
                &ctx.tenant,
                &ctx.company,
                &ctx.timezone,
                &ctx.seed_materials,
                &p_start,
            ],
        )
        .await?
        .iter()
        .map(|row| row.get(0))
        .collect();

    let calculated: Value = sql
        .query_one(
            "SELECT factory_inventory_calculate_period_wacd($1, $2, $3::text::date, $4::text::date, $5)",
            &[&ctx.tenant, &ctx.company, &p_start, &p_end, &ctx.timezone],
        )
        .await?
        .get(0);

    let Some(items) = calculated["adjustments"].as_array() else {
        return Ok(());
    };
    for item in items {
        let material_id = item["material_id"].as_i64().unwrap_or_default();
        if !affected.contains(&material_id) {
            continue;
        }
        let tx_id = item["transaction_id"].as_i64().unwrap_or_default();
        let entry_id = item["transaction_entry_id"].as_i64().unwrap_or_default();
        let location_id = item["location_id"].as_i64().unwrap_or_default();
        let native_unit_id = item["native_unit_id"].as_i64().unwrap_or_default();
        let currency_code = item["currency_code"].as_str().unwrap_or_default();
        let eff_date = item["effective_date"].as_str().unwrap_or_default();
        let recalc_uc = item["recalculated_unit_cost"].as_str().unwrap_or("0");
        let delta_ec = item["adjustment_extended_cost"].as_str().unwrap_or("0");

        let saved = sql
            .query_one(
                "INSERT INTO factory_inventory_cost_entries(tenant_id,company_id,transaction_id,transaction_entry_id,closing_id,material_id,location_id,native_unit_id,currency_code,entry_kind,cost_source,effective_date,native_quantity,unit_cost,extended_cost,request_id,request_fingerprint,actor_type,actor_id,evidence,reason,recorded_at) VALUES($1,$2,$3,$4,NULL,$5,$6,$7,$8,'revaluation','period_recalculation',$9::text::date,0,$10::text::numeric,$11::text::numeric,NULL,NULL,'user',$12,$13,$14,clock_timestamp()) RETURNING id,to_jsonb(factory_inventory_cost_entries) AS saved",
                &[
                    &ctx.tenant,
                    &ctx.company,
                    &tx_id,
                    &entry_id,
                    &material_id,
                    &location_id,
                    &native_unit_id,
                    &currency_code,
                    &eff_date,
                    &recalc_uc,
                    &delta_ec,
                    &ctx.actor,
                    &ctx.evidence,
                    &ctx.reason,
                ],
            )
            .await?;
        changes.push(Change {
            kind: "factory_inventory_cost_entries".into(),
            id: saved.get("id"),
            old: json!({}),
            new: saved.get("saved"),
        });
    }
    Ok(())
}
