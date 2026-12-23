//! Transactional cost-entry insertion, open-period WACD propagation, and
//! accounting-event emission for settled landed cost allocations and reversals.
use super::{
    fetch_on,
    resolve::{Blocker, ReceiptTarget},
    LandedCostEvent, TABLE,
};
use crate::{money::StockMoney, revaluation, Inventory};
use bilibi_database::{Change, Error as DbError, MutationTransaction};
use bilibi_tenancy::Scope;
use serde_json::json;
use std::time::SystemTime;

pub(super) struct CostLeg {
    pub unit_cost: String,
    pub extended_cost: String,
    pub request_id: String,
    pub fingerprint: String,
    pub counterpart_role: &'static str,
}

pub(super) struct CostEntryContext<'a> {
    pub tenant: i64,
    pub company_id: i64,
    pub transaction_id: i64,
    pub entry_id: i64,
    pub material_id: i64,
    pub location_id: i64,
    pub native_unit_id: i64,
    pub currency: &'a str,
    pub actor: i64,
    pub evidence: &'a str,
    pub reason: Option<&'a str>,
    pub effective_at: SystemTime,
}

async fn insert_landed_cost_entry(
    sql: &tokio_postgres::Transaction<'_>,
    ctx: &CostEntryContext<'_>,
    leg: &CostLeg,
    changes: &mut Vec<Change>,
) -> Result<i64, DbError> {
    let row = sql
        .query_one(
            "INSERT INTO factory_inventory_cost_entries(\
                tenant_id,company_id,transaction_id,transaction_entry_id,closing_id,\
                material_id,location_id,native_unit_id,currency_code,\
                entry_kind,cost_source,native_quantity,unit_cost,extended_cost,\
                request_id,request_fingerprint,actor_type,actor_id,evidence,reason,\
                effective_at,counterpart_role,recorded_at\
             ) VALUES(\
                $1,$2,$3,$4,NULL,$5,$6,$7,$8,\
                'landed_cost','landed_cost',0,$9::text::numeric,$10::text::numeric,\
                $11,$12,'user',$13,$14,$15,\
                LEAST($16::timestamptz, clock_timestamp()),$17,clock_timestamp()\
             ) RETURNING id,to_jsonb(factory_inventory_cost_entries) AS saved",
            &[
                &ctx.tenant,
                &ctx.company_id,
                &ctx.transaction_id,
                &ctx.entry_id,
                &ctx.material_id,
                &ctx.location_id,
                &ctx.native_unit_id,
                &ctx.currency,
                &leg.unit_cost,
                &leg.extended_cost,
                &leg.request_id,
                &leg.fingerprint,
                &ctx.actor,
                &ctx.evidence,
                &ctx.reason,
                &ctx.effective_at,
                &leg.counterpart_role,
            ],
        )
        .await?;
    let id: i64 = row.get("id");
    changes.push(Change {
        kind: "factory_inventory_cost_entries".into(),
        id,
        old: json!({}),
        new: row.get("saved"),
    });
    Ok(id)
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn post_cost_entries_and_settle(
    tx: &mut MutationTransaction<'_>,
    inventory: &Inventory,
    scope: &Scope,
    row: &LandedCostEvent,
    target: &ReceiptTarget,
    timezone: &str,
    effective_at: SystemTime,
    item_currency: &str,
    settled_str: &str,
    on_hand_qty: &str,
    issued_qty: &str,
    on_hand_amt: &str,
    issued_amt: &str,
    grni_leg: CostLeg,
    variance_leg: Option<CostLeg>,
    evidence: &str,
    reason: Option<&str>,
    reverses_inventory_lc_id: Option<i64>,
    need_reval: bool,
    rev_evidence: &str,
    money: StockMoney,
) -> std::result::Result<LandedCostEvent, Blocker> {
    let tenant = scope.tenant();
    let company_id = row.company_id;
    let actor = scope.actor().user();
    let row_id = row.id;
    let old = json!({
        "status": row.status.as_str(),
        "exception_code": row.exception_code,
    });
    let tz_owned = timezone.to_owned();
    let item_currency_owned = item_currency.to_owned();
    let settled_owned = settled_str.to_owned();
    let on_hand_qty_owned = on_hand_qty.to_owned();
    let issued_qty_owned = issued_qty.to_owned();
    let on_hand_amt_owned = on_hand_amt.to_owned();
    let issued_amt_owned = issued_amt.to_owned();
    let evidence_owned = evidence.to_owned();
    let reason_owned = reason.map(str::to_owned);
    let rev_evidence_owned = rev_evidence.to_owned();
    let purchase_receipt_id = target.purchase_receipt_id;
    let transaction_id = target.transaction_id;
    let material_id = target.material_id;
    let location_id = target.location_id;
    let native_unit_id = target.native_unit_id;
    let entry_id = target.transaction_entry_id;

    let cost_entry_ids = tx
        .mutate(move |sql| {
            Box::pin(async move {
                let mut changes = Vec::new();
                let mut inserted_ids = Vec::new();

                let entry_ctx = CostEntryContext {
                    tenant,
                    company_id,
                    transaction_id,
                    entry_id,
                    material_id,
                    location_id,
                    native_unit_id,
                    currency: &item_currency_owned,
                    actor,
                    evidence: &evidence_owned,
                    reason: reason_owned.as_deref(),
                    effective_at,
                };
                let grni_id =
                    insert_landed_cost_entry(sql, &entry_ctx, &grni_leg, &mut changes).await?;
                inserted_ids.push(grni_id);

                let var_id = if let Some(var_leg) = variance_leg {
                    let vid =
                        insert_landed_cost_entry(sql, &entry_ctx, &var_leg, &mut changes).await?;
                    inserted_ids.push(vid);
                    Some(vid)
                } else {
                    None
                };

                let affected = sql
                    .execute(
                        "UPDATE factory_inventory_landed_costs \
                         SET status='posted', purchase_receipt_id=$4, \
                             reverses_inventory_landed_cost_id=$5, transaction_id=$6, material_id=$7, \
                             settled_currency_code=$8, settled_amount=$9::text::numeric, \
                             on_hand_quantity=$10::text::numeric, issued_quantity=$11::text::numeric, \
                             on_hand_amount=$12::text::numeric, issued_amount=$13::text::numeric, \
                             effective_at=$14, grni_cost_entry_id=$15, variance_cost_entry_id=$16, \
                             exception_code=NULL, exception_message=NULL, updated_at=now() \
                         WHERE tenant_id=$1 AND company_id=$2 AND id=$3 \
                           AND status IN ('pending','exception')",
                        &[
                            &tenant,
                            &company_id,
                            &row_id,
                            &purchase_receipt_id,
                            &reverses_inventory_lc_id,
                            &transaction_id,
                            &material_id,
                            &item_currency_owned,
                            &settled_owned,
                            &on_hand_qty_owned,
                            &issued_qty_owned,
                            &on_hand_amt_owned,
                            &issued_amt_owned,
                            &effective_at,
                            &grni_id,
                            &var_id,
                        ],
                    )
                    .await?;
                if affected != 1 {
                    return Err(DbError::Conflict);
                }
                changes.push(Change {
                    kind: TABLE.into(),
                    id: row_id,
                    old,
                    new: json!({
                        "status": "posted",
                        "reverses_inventory_landed_cost_id": reverses_inventory_lc_id,
                        "settled_amount": settled_owned,
                        "on_hand_amount": on_hand_amt_owned,
                        "issued_amount": issued_amt_owned,
                        "grni_cost_entry_id": grni_id,
                        "variance_cost_entry_id": var_id,
                    }),
                });

                if need_reval {
                    let rev_ids = revaluation::propagate_open_wacd(
                        sql,
                        &revaluation::RevaluationScope {
                            tenant,
                            company: company_id,
                            actor,
                            timezone: &tz_owned,
                            seed_materials: &[material_id],
                            money: &money,
                            evidence: &rev_evidence_owned,
                            reason: reason_owned.as_deref(),
                        },
                        &mut changes,
                    )
                    .await?;
                    inserted_ids.extend(rev_ids);
                }
                Ok((inserted_ids, changes))
            })
        })
        .await?;

    crate::accounting_events::emit_for_cost_entries(
        tx,
        &inventory.events,
        tenant,
        company_id,
        timezone,
        &cost_entry_ids,
    )
    .await
    .map_err(Blocker::from)?;

    fetch_on(tx.sql(), tenant, company_id, row_id, false)
        .await
        .map_err(Blocker::Fatal)
}

pub(super) async fn fingerprint(
    tx: &MutationTransaction<'_>,
    actor: i64,
    request_id: &str,
    amount: &str,
    counterpart_role: &str,
) -> Result<String, tokio_postgres::Error> {
    Ok(tx
        .sql()
        .query_one(
            "SELECT encode(sha256(convert_to($1::jsonb::text,'UTF8')),'hex')",
            &[&json!({
                "kind": "landed_cost",
                "actor_id": actor,
                "request_id": request_id,
                "amount": amount,
                "counterpart_role": counterpart_role,
            })],
        )
        .await?
        .get(0))
}

pub(super) fn landed_cost_evidence(row: &LandedCostEvent) -> String {
    let receipt_label = row
        .receipt_number
        .map(|n| format!("receipt #{n}"))
        .unwrap_or_else(|| format!("receipt ID {}", row.receipt_id));
    match row.reference.as_deref() {
        Some(reference) if !reference.trim().is_empty() => format!(
            "Landed cost #{} (ref {}) on {}, line {}.",
            row.landed_cost_number,
            reference.trim(),
            receipt_label,
            row.receipt_line_id
        ),
        _ => format!(
            "Landed cost #{} on {}, line {}.",
            row.landed_cost_number, receipt_label, row.receipt_line_id
        ),
    }
}
