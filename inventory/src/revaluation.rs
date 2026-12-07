//! Open-period Weighted Average Date (WACD) propagation when a back-dated
//! stock movement or open-period inflow cost-basis settlement shifts the pool
//! value of subsequent open-period stock entries.
use crate::{
    closing::{pending_material_closings, PendingPeriods},
    ledger_request::TransactionKind,
    Decimal, Error, PlannedCostAdjustment, PostingRequest,
};
use bilibi_database::Change;
use serde::{Deserialize, Serialize};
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

pub(crate) async fn prepare_posting_locks(
    client: &(impl GenericClient + Sync),
    tenant: i64,
    company: i64,
    items: &[i64],
    (effective_at, timezone): (SystemTime, &str),
    kind: TransactionKind,
    request: &PostingRequest,
) -> Result<bool, Error> {
    let direct_items: Vec<i64> = match kind {
        TransactionKind::Receipt | TransactionKind::Output => items.to_vec(),
        TransactionKind::Transform => request
            .outputs
            .iter()
            .filter(|line| line.unit_cost.is_some() || line.extended_cost.is_some())
            .map(|line| line.item_id)
            .collect(),
        TransactionKind::Correction => request
            .lines
            .iter()
            .filter(|line| {
                line.quantity > Decimal::ZERO
                    && !request.lines.iter().any(|other| {
                        other.item_id == line.item_id && other.quantity < Decimal::ZERO
                    })
            })
            .map(|line| line.item_id)
            .collect(),
        _ => Vec::new(),
    };
    let direct_rework = kind == TransactionKind::Transform
        && request
            .inputs
            .iter()
            .any(|line| direct_items.contains(&line.item_id));
    let needs_revaluation = direct_rework || client.query_one(
        "WITH RECURSIVE roots AS (
           SELECT id, kind, effective_at, corrects_transaction_id
           FROM factory_inventory_transactions WHERE tenant_id=$1 AND company_id=$2 AND id=$7
           UNION ALL
           SELECT p.id, p.kind, p.effective_at, p.corrects_transaction_id
           FROM factory_inventory_transactions p JOIN roots r ON p.id=r.corrects_transaction_id
           WHERE p.tenant_id=$1 AND p.company_id=$2
         )
         SELECT EXISTS(
           SELECT 1 FROM factory_inventory_transactions t
           JOIN factory_inventory_transaction_entries se
             ON se.company_id=t.company_id AND se.transaction_id=t.id AND se.role='stock'
           JOIN factory_inventory_materials m ON m.company_id=se.company_id AND m.id=se.material_id
           WHERE t.tenant_id=$1 AND t.company_id=$2 AND m.item_id=ANY($5::bigint[])
             AND (t.effective_at > $3::timestamptz OR (
               m.item_id=ANY($6::bigint[]) AND t.kind NOT IN ('receipt','output')
               AND (t.effective_at AT TIME ZONE $4::text)::date = ($3::timestamptz AT TIME ZONE $4::text)::date
               AND ($7::bigint IS NULL OR EXISTS(
                 SELECT 1 FROM roots WHERE corrects_transaction_id IS NULL
                   AND (kind IN ('receipt','output') OR (effective_at AT TIME ZONE $4::text)::date < ($3::timestamptz AT TIME ZONE $4::text)::date)
               ))
             ))
         ) OR EXISTS(
           SELECT 1 FROM factory_inventory_cost_entries c
           JOIN factory_inventory_transactions t
             ON t.company_id=c.company_id AND t.id=c.transaction_id
           JOIN factory_inventory_materials m
             ON m.company_id=c.company_id AND m.id=c.material_id
           WHERE c.tenant_id=$1 AND c.company_id=$2 AND c.entry_kind='landed_cost'
             AND m.item_id=ANY($5::bigint[])
             AND (COALESCE(c.effective_at, t.effective_at) >= $3::timestamptz OR (
               m.item_id=ANY($6::bigint[])
               AND (COALESCE(c.effective_at, t.effective_at) AT TIME ZONE $4::text)::date = ($3::timestamptz AT TIME ZONE $4::text)::date
               AND ($7::bigint IS NULL OR EXISTS(
                 SELECT 1 FROM roots WHERE corrects_transaction_id IS NULL
                   AND (kind IN ('receipt','output') OR (effective_at AT TIME ZONE $4::text)::date < ($3::timestamptz AT TIME ZONE $4::text)::date)
               ))
             ))
         )",
        &[&tenant, &company, &effective_at, &timezone, &items, &direct_items, &request.corrects_transaction_id],
    ).await?.get(0);
    if needs_revaluation {
        lock_all_materials(client, tenant, company).await?;
    }
    Ok(needs_revaluation)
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
) -> Result<Vec<i64>, bilibi_database::Error> {
    let planned = plan_open_wacd(
        sql,
        (ctx.tenant, ctx.company),
        ctx.timezone,
        None,
        Some(ctx.seed_materials),
        &json!([]),
    )
    .await?;
    append_open_revaluations(
        sql,
        (ctx.tenant, ctx.company, ctx.actor),
        ctx.evidence,
        ctx.reason,
        &planned,
        changes,
    )
    .await
}

#[derive(Serialize, Deserialize)]
pub(crate) struct ReplayAdjustment {
    material_id: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    landed_cost_event_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    effective_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    counterpart_role: Option<String>,
    #[serde(flatten)]
    pub adjustment: PlannedCostAdjustment,
}

pub(crate) const DOWNSTREAM_TRANSFORM_JOINS: &str = "
 JOIN factory_inventory_transaction_entries in_e
   ON in_e.tenant_id=$1 AND in_e.company_id=$2 AND in_e.material_id=a.material_id
  AND in_e.role='stock' AND in_e.native_quantity < 0
 JOIN factory_inventory_transactions t
   ON t.company_id=in_e.company_id AND t.id=in_e.transaction_id AND t.kind='transform'
  AND (t.effective_at AT TIME ZONE a.timezone)::date >= a.from_date
 JOIN factory_inventory_transaction_entries out_e
   ON out_e.company_id=t.company_id AND out_e.transaction_id=t.id
  AND out_e.role='stock' AND out_e.native_quantity > 0
  AND out_e.material_id IS NOT NULL";

pub(crate) async fn plan_open_wacd(
    client: &(impl GenericClient + Sync),
    (tenant, company): (i64, i64),
    timezone: &str,
    closing_end: Option<&str>,
    seeds: Option<&[i64]>,
    period_adjustments: &Value,
) -> Result<Vec<ReplayAdjustment>, bilibi_database::Error> {
    if seeds.is_some_and(<[i64]>::is_empty) {
        return Ok(Vec::new());
    }
    let bounds = client
        .query_one(
            "SELECT
               COALESCE(
                 (SELECT (GREATEST(max(period_end), $4::text::date) + 1)::text FROM factory_inventory_closings WHERE tenant_id=$1 AND company_id=$2),
                 LEAST(
                   (SELECT min((t.effective_at AT TIME ZONE $3)::date)::text
                    FROM factory_inventory_transactions t
                    WHERE t.tenant_id=$1 AND t.company_id=$2
                      AND EXISTS(SELECT 1 FROM factory_inventory_transaction_entries e WHERE e.company_id=t.company_id AND e.transaction_id=t.id AND e.role='stock')),
                   (SELECT min((c.effective_at AT TIME ZONE $3)::date)::text
                    FROM factory_inventory_cost_entries c
                    WHERE c.tenant_id=$1 AND c.company_id=$2 AND c.entry_kind='landed_cost')
                 )
               ) AS p_start,
               GREATEST(
                 (SELECT max((t.effective_at AT TIME ZONE $3)::date)::text
                  FROM factory_inventory_transactions t
                  WHERE t.tenant_id=$1 AND t.company_id=$2
                    AND EXISTS(SELECT 1 FROM factory_inventory_transaction_entries e WHERE e.company_id=t.company_id AND e.transaction_id=t.id AND e.role='stock')),
                 (SELECT max((c.effective_at AT TIME ZONE $3)::date)::text
                  FROM factory_inventory_cost_entries c
                  WHERE c.tenant_id=$1 AND c.company_id=$2 AND c.entry_kind='landed_cost')
               ) AS p_end",
            &[&tenant, &company, &timezone, &closing_end],
        )
        .await?;
    let (Some(p_start), Some(p_end)): (Option<String>, Option<String>) =
        (bounds.get("p_start"), bounds.get("p_end"))
    else {
        return Ok(Vec::new());
    };
    if p_start > p_end {
        return Ok(Vec::new());
    }

    let affected: Option<HashSet<i64>> = if let Some(seeds) = seeds {
        Some(
            client
                .query(
                    &format!(
                        "WITH RECURSIVE affected(material_id, from_date, timezone) AS (
               SELECT unnest($3::bigint[]), $4::text::date, $5::text
               UNION
               SELECT out_e.material_id, a.from_date, a.timezone
               FROM affected a
               {DOWNSTREAM_TRANSFORM_JOINS}
             )
             SELECT material_id FROM affected"
                    ),
                    &[&tenant, &company, &seeds, &p_start, &timezone],
                )
                .await?
                .iter()
                .map(|row| row.get(0))
                .collect(),
        )
    } else {
        None
    };

    let calculated: Value = client
        .query_one(
            "SELECT factory_inventory_calculate_period_wacd($1, $2, $3::text::date, $4::text::date, $5, $6)",
            &[&tenant, &company, &p_start, &p_end, &timezone, &period_adjustments],
        )
        .await?
        .get(0);

    let mut adjustments: Vec<ReplayAdjustment> =
        serde_json::from_value(calculated["adjustments"].clone())
            .map_err(|_| bilibi_database::Error::Invalid)?;
    if let Some(affected) = affected {
        adjustments.retain(|row| affected.contains(&row.material_id));
    }
    let mut materials: Vec<i64> = adjustments.iter().map(|row| row.material_id).collect();
    if closing_end.is_none() {
        materials.extend(seeds.unwrap_or_default());
    }
    materials.sort_unstable();
    materials.dedup();
    let periods = closing_end.map_or(PendingPeriods::All, PendingPeriods::Except);
    let pending =
        pending_material_closings(client, tenant, company, Some(&materials), periods).await?;
    if closing_end.is_some() {
        let deferred: HashSet<_> = pending.into_iter().map(|(material, _)| material).collect();
        adjustments.retain(|row| !deferred.contains(&row.material_id));
    } else if let Some(period) = pending.into_iter().map(|(_, period)| period).min() {
        return Err(bilibi_database::Error::refused(
            Error::PostingNeedsRecalculation(period),
        ));
    }
    Ok(adjustments)
}

pub(crate) async fn append_open_revaluations(
    sql: &tokio_postgres::Transaction<'_>,
    (tenant, company, actor): (i64, i64, i64),
    evidence: &str,
    reason: Option<&str>,
    planned: &[ReplayAdjustment],
    changes: &mut Vec<Change>,
) -> Result<Vec<i64>, bilibi_database::Error> {
    append_recalculation_entries(
        sql,
        (tenant, company, actor),
        None,
        "revaluation",
        evidence,
        reason,
        planned,
        changes,
    )
    .await
}

pub(crate) async fn append_recalculation_entries(
    sql: &tokio_postgres::Transaction<'_>,
    (tenant, company, actor): (i64, i64, i64),
    closing_id: Option<i64>,
    entry_kind: &str,
    evidence: &str,
    reason: Option<&str>,
    planned: &[ReplayAdjustment],
    changes: &mut Vec<Change>,
) -> Result<Vec<i64>, bilibi_database::Error> {
    let mut inserted_ids = Vec::with_capacity(planned.len());
    for row in planned {
        let a = &row.adjustment;
        let saved = sql
            .query_one(
                "INSERT INTO factory_inventory_cost_entries(tenant_id,company_id,transaction_id,transaction_entry_id,closing_id,material_id,location_id,native_unit_id,currency_code,entry_kind,cost_source,native_quantity,unit_cost,extended_cost,request_id,request_fingerprint,actor_type,actor_id,evidence,reason,effective_at,counterpart_role,landed_cost_event_id,recorded_at) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,'period_recalculation',0,$11::text::numeric,$12::text::numeric,NULL,NULL,'user',$13,$14,$15,$16::text::timestamptz,$17,$18,clock_timestamp()) RETURNING id,to_jsonb(factory_inventory_cost_entries) AS saved",
                &[
                    &tenant,
                    &company,
                    &a.transaction_id,
                    &a.transaction_entry_id,
                    &closing_id,
                    &row.material_id,
                    &a.location_id,
                    &a.native_unit_id,
                    &a.currency_code,
                    &entry_kind,
                    &a.recalculated_unit_cost,
                    &a.adjustment_extended_cost,
                    &actor,
                    &evidence,
                    &reason,
                    &row.effective_at,
                    &row.counterpart_role,
                    &row.landed_cost_event_id,
                ],
            )
            .await?;
        let id: i64 = saved.get("id");
        inserted_ids.push(id);
        changes.push(Change {
            kind: "factory_inventory_cost_entries".into(),
            id,
            old: json!({}),
            new: saved.get("saved"),
        });
    }
    Ok(inserted_ids)
}
