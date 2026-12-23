//! Landed cost reversals, exception recording, and acknowledgement.
use super::{
    fetch_on, invalid, read_row,
    resolve::{
        lock_and_read_target, needs_open_revaluation, open_period_effective_at,
        pool_at_effective_at, Blocker,
    },
    settlement::{fingerprint, landed_cost_evidence, post_cost_entries_and_settle, CostLeg},
    LandedCostEvent, LandedCostEventStatus, TABLE,
};
use crate::{money::StockMoney, settings, Decimal, Error, Inventory};
use bilibi_database::{Change, Error as DbError, MutationTransaction};
use rust_decimal::prelude::FromStr;
use serde_json::json;

pub(super) async fn settle_reversal(
    tx: &mut MutationTransaction<'_>,
    inventory: &Inventory,
    scope: &bilibi_tenancy::Scope,
    row: &LandedCostEvent,
) -> std::result::Result<LandedCostEvent, Blocker> {
    let tenant = scope.tenant();
    let company_id = row.company_id;
    let reverses_lc_id = row
        .reverses_landed_cost_id
        .ok_or_else(|| Blocker::Fatal(invalid("reverses_landed_cost_id", "can't be blank")))?;

    let orig_raw = tx
        .sql()
        .query_opt(
            &format!(
                "SELECT {} FROM {TABLE} \
                 WHERE tenant_id=$1 AND company_id=$2 \
                   AND landed_cost_id=$3 AND receipt_line_id=$4 AND kind='allocation' \
                 FOR UPDATE",
                super::COLUMNS
            ),
            &[&tenant, &company_id, &reverses_lc_id, &row.receipt_line_id],
        )
        .await?;

    let Some(orig_raw) = orig_raw else {
        return Err(Blocker::Retry("waiting_for_original_landed_cost"));
    };
    let orig = read_row(&orig_raw)?;

    match orig.status {
        LandedCostEventStatus::Pending => Err(Blocker::Retry("waiting_for_original_landed_cost")),
        LandedCostEventStatus::Acknowledged | LandedCostEventStatus::Cancelled => {
            mark_acknowledged(tx, tenant, row, orig.purchase_receipt_id)
                .await
                .map_err(Blocker::Fatal)
        }
        LandedCostEventStatus::Exception => {
            cancel_unposted_exception(tx, tenant, &orig, row.landed_cost_number).await?;
            mark_acknowledged_with_reversal(
                tx,
                tenant,
                row,
                orig.purchase_receipt_id,
                Some(orig.id),
            )
            .await
            .map_err(Blocker::Fatal)
        }
        LandedCostEventStatus::Posted => {
            let already_reversed = tx
                .sql()
                .query_opt(
                    &format!(
                        "SELECT 1 FROM {TABLE} \
                         WHERE tenant_id=$1 AND company_id=$2 \
                           AND reverses_inventory_landed_cost_id=$3 AND status='posted' AND id <> $4 \
                         LIMIT 1"
                    ),
                    &[&tenant, &company_id, &orig.id, &row.id],
                )
                .await?
                .is_some();
            if already_reversed {
                return Err(Blocker::Exception {
                    code: "already_reversed",
                    field: "landed_cost_event",
                    message: format!(
                        "Original landed cost #{} for receipt line {} has already been reversed.",
                        orig.landed_cost_number, row.receipt_line_id
                    ),
                });
            }

            let purchase_receipt_id = orig
                .purchase_receipt_id
                .ok_or_else(|| Blocker::Fatal(Error::TransactionNotFound))?;
            let transaction_id = orig
                .transaction_id
                .ok_or_else(|| Blocker::Fatal(Error::TransactionNotFound))?;
            let settled_str = orig
                .settled_amount
                .as_deref()
                .ok_or_else(|| {
                    Blocker::Fatal(invalid("settled_amount", "missing original amount"))
                })?
                .to_owned();
            let settled_dec = Decimal::from_str(settled_str.trim())
                .map_err(|_| Blocker::Fatal(invalid("settled_amount", "must be a decimal")))?;
            if settled_dec <= Decimal::ZERO {
                return mark_acknowledged_with_reversal(
                    tx,
                    tenant,
                    row,
                    Some(purchase_receipt_id),
                    Some(orig.id),
                )
                .await
                .map_err(Blocker::Fatal);
            }

            let target =
                lock_and_read_target(tx, tenant, company_id, purchase_receipt_id, transaction_id)
                    .await?;
            crate::closing::ensure_materials_current(
                tx.sql(),
                tenant,
                company_id,
                &[target.material_id],
            )
            .await
            .map_err(Blocker::from)?;
            let timezone =
                settings::valuation_timezone(tx.sql(), &inventory.settings, scope, company_id)
                    .await
                    .map_err(Blocker::from)?;
            let floor_ts = orig
                .effective_at
                .map(|t| t.max(target.receipt_effective_at))
                .unwrap_or(target.receipt_effective_at);
            let (effective_at, effective_date) = open_period_effective_at(
                tx,
                tenant,
                company_id,
                &timezone,
                &row.effective_on,
                floor_ts,
            )
            .await
            .map_err(Blocker::from)?;

            let (pool_qty, pool_val) = pool_at_effective_at(
                tx,
                tenant,
                company_id,
                &target,
                &timezone,
                &effective_date,
                effective_at,
            )
            .await
            .map_err(Blocker::from)?;

            let money = StockMoney::load(tx.sql(), &inventory.currencies, scope, company_id)
                .await
                .map_err(Blocker::from)?;
            let scale = money.scale(&target.item_currency);
            let split = tx
                .sql()
                .query_one(
                    "WITH calc AS (
                       SELECT
                         $1::text::numeric(48,12) AS settled,
                         $2::text::numeric(36,12) AS net_rcpt,
                         $3::text::numeric(36,12) AS pool_q,
                         $4::text::numeric(48,12) AS pool_v,
                         $5::text::numeric(36,12) AS rcpt_q
                     ), qty_split AS (
                       SELECT
                         settled, net_rcpt, pool_q, pool_v, rcpt_q,
                         LEAST(net_rcpt, pool_q) AS on_hand_q
                       FROM calc
                     ), val_split AS (
                       SELECT
                         settled, net_rcpt, rcpt_q, on_hand_q,
                         (net_rcpt - on_hand_q) AS issued_q,
                         CASE
                           WHEN pool_q <= 0 OR pool_v <= 0 OR net_rcpt <= 0 OR on_hand_q <= 0 THEN 0::numeric(48,12)
                           WHEN on_hand_q >= net_rcpt THEN LEAST(settled, pool_v)
                           ELSE LEAST(pool_v, settled, round(settled * on_hand_q / net_rcpt, $6::int)::numeric(48,12))
                         END AS on_hand_amt
                       FROM qty_split
                     )
                     SELECT
                       on_hand_q::numeric(36,12)::text,
                       issued_q::numeric(36,12)::text,
                       on_hand_amt::text,
                       (settled - on_hand_amt)::numeric(48,12)::text AS issued_amt,
                       round(settled / rcpt_q, 12)::numeric(36,12)::text AS grni_uc,
                       round((settled - on_hand_amt) / rcpt_q, 12)::numeric(36,12)::text AS var_uc,
                       (settled - on_hand_amt) <> 0 AS has_variance
                     FROM val_split",
                    &[
                        &settled_str,
                        &target.net_receipt_qty,
                        &pool_qty,
                        &pool_val,
                        &target.receipt_native_qty,
                        &scale,
                    ],
                )
                .await?;

            let on_hand_qty: String = split.get(0);
            let issued_qty: String = split.get(1);
            let on_hand_amt: String = split.get(2);
            let issued_amt: String = split.get(3);
            let grni_uc: String = split.get(4);
            let var_uc: String = split.get(5);
            let has_variance: bool = split.get(6);

            let need_reval =
                needs_open_revaluation(tx, tenant, company_id, target.material_id, effective_at)
                    .await
                    .map_err(Blocker::from)?;

            let reason_text = row
                .reason
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .unwrap_or("Landed cost reversed")
                .to_owned();
            let evidence = format!(
                "Reversal #{} of {}",
                row.landed_cost_number,
                landed_cost_evidence(&orig)
            );
            let grni_req = format!("{}:grni", row.event_key);
            let var_req = format!("{}:variance", row.event_key);
            let actor = scope.actor().user();
            let neg_settled = format!("-{settled_str}");
            let grni_fp = fingerprint(
                tx,
                actor,
                &grni_req,
                &neg_settled,
                "goods_received_not_invoiced",
            )
            .await?;
            let var_fp = if has_variance {
                Some(fingerprint(tx, actor, &var_req, &issued_amt, "variance").await?)
            } else {
                None
            };
            let item_currency = orig
                .settled_currency_code
                .clone()
                .unwrap_or_else(|| target.item_currency.clone());

            post_cost_entries_and_settle(
                tx,
                inventory,
                scope,
                row,
                &target,
                &timezone,
                effective_at,
                &item_currency,
                &settled_str,
                &on_hand_qty,
                &issued_qty,
                &on_hand_amt,
                &issued_amt,
                CostLeg {
                    unit_cost: grni_uc,
                    extended_cost: neg_settled,
                    request_id: grni_req,
                    fingerprint: grni_fp,
                    counterpart_role: "goods_received_not_invoiced",
                },
                var_fp.map(|fp| CostLeg {
                    unit_cost: var_uc,
                    extended_cost: issued_amt.clone(),
                    request_id: var_req,
                    fingerprint: fp,
                    counterpart_role: "variance",
                }),
                &evidence,
                Some(&reason_text),
                Some(orig.id),
                need_reval,
                &format!(
                    "Open-period WACD revaluation from landed cost reversal #{}",
                    row.id
                ),
                money,
            )
            .await
        }
    }
}

async fn cancel_unposted_exception(
    tx: &mut MutationTransaction<'_>,
    tenant: i64,
    orig: &LandedCostEvent,
    reversal_number: i64,
) -> Result<(), Error> {
    let company_id = orig.company_id;
    let id = orig.id;
    let message = format!(
        "Cancelled when landed cost #{} was reversed by landed cost #{reversal_number}.",
        orig.landed_cost_number
    );
    let old = json!({
        "status": orig.status.as_str(),
        "exception_code": orig.exception_code,
        "exception_message": orig.exception_message,
    });
    tx.mutate(move |sql| {
        Box::pin(async move {
            let affected = sql
                .execute(
                    "UPDATE factory_inventory_landed_costs \
                     SET status='cancelled', exception_message=$4, updated_at=now() \
                     WHERE tenant_id=$1 AND company_id=$2 AND id=$3 AND status='exception'",
                    &[&tenant, &company_id, &id, &message],
                )
                .await?;
            if affected != 1 {
                return Err(DbError::Conflict);
            }
            Ok((
                (),
                vec![Change {
                    kind: TABLE.into(),
                    id,
                    old,
                    new: json!({
                        "status": "cancelled",
                        "exception_message": message,
                    }),
                }],
            ))
        })
    })
    .await?;
    Ok(())
}

pub(super) async fn mark_acknowledged(
    tx: &mut MutationTransaction<'_>,
    tenant: i64,
    row: &LandedCostEvent,
    purchase_receipt_id: Option<i64>,
) -> Result<LandedCostEvent, Error> {
    mark_acknowledged_with_reversal(tx, tenant, row, purchase_receipt_id, None).await
}

async fn mark_acknowledged_with_reversal(
    tx: &mut MutationTransaction<'_>,
    tenant: i64,
    row: &LandedCostEvent,
    purchase_receipt_id: Option<i64>,
    reverses_id: Option<i64>,
) -> Result<LandedCostEvent, Error> {
    let company_id = row.company_id;
    let id = row.id;
    let old = json!({
        "status": row.status.as_str(),
        "exception_code": row.exception_code,
        "exception_message": row.exception_message,
    });
    tx.mutate(move |sql| {
        Box::pin(async move {
            let affected = sql
                .execute(
                    "UPDATE factory_inventory_landed_costs \
                     SET status='acknowledged', \
                         purchase_receipt_id=COALESCE(purchase_receipt_id,$4), \
                         reverses_inventory_landed_cost_id=COALESCE(reverses_inventory_landed_cost_id,$5), \
                         exception_code=NULL, exception_message=NULL, updated_at=now() \
                     WHERE tenant_id=$1 AND company_id=$2 AND id=$3 AND status IN ('pending','exception')",
                    &[&tenant, &company_id, &id, &purchase_receipt_id, &reverses_id],
                )
                .await?;
            if affected != 1 {
                return Err(DbError::Conflict);
            }
            Ok((
                (),
                vec![Change {
                    kind: TABLE.into(),
                    id,
                    old,
                    new: json!({
                        "status": "acknowledged",
                        "purchase_receipt_id": purchase_receipt_id,
                        "reverses_inventory_landed_cost_id": reverses_id,
                    }),
                }],
            ))
        })
    })
    .await?;
    fetch_on(tx.sql(), tenant, company_id, id, false).await
}

pub(super) async fn record_exception(
    tx: &mut MutationTransaction<'_>,
    tenant: i64,
    row: &LandedCostEvent,
    code: &'static str,
    message: &str,
) -> Result<LandedCostEvent, Error> {
    let company_id = row.company_id;
    let id = row.id;
    let message_owned = message.to_owned();
    let old = json!({
        "status": row.status.as_str(),
        "exception_code": row.exception_code,
        "exception_message": row.exception_message,
    });
    tx.mutate(move |sql| {
        Box::pin(async move {
            let affected = sql
                .execute(
                    "UPDATE factory_inventory_landed_costs \
                     SET status='exception', exception_code=$4, exception_message=$5, updated_at=now() \
                     WHERE tenant_id=$1 AND company_id=$2 AND id=$3 AND status IN ('pending','exception')",
                    &[&tenant, &company_id, &id, &code, &message_owned],
                )
                .await?;
            if affected != 1 {
                return Err(DbError::Conflict);
            }
            Ok((
                (),
                vec![Change {
                    kind: TABLE.into(),
                    id,
                    old,
                    new: json!({
                        "status": "exception",
                        "exception_code": code,
                        "exception_message": message_owned,
                    }),
                }],
            ))
        })
    })
    .await?;
    fetch_on(tx.sql(), tenant, company_id, id, false).await
}

pub(crate) async fn acknowledge_on(
    tx: &mut MutationTransaction<'_>,
    tenant: i64,
    row: &LandedCostEvent,
    reason: &str,
) -> Result<LandedCostEvent, Error> {
    let reason = reason.trim();
    if reason.is_empty() {
        return Err(invalid("reason", "can't be blank"));
    }
    if reason.chars().count() > 500 {
        return Err(invalid("reason", "should be at most 500 character(s)"));
    }
    let company_id = row.company_id;
    let id = row.id;
    let message = format!("Dismissed: {reason}");
    let old = json!({
        "status": row.status.as_str(),
        "exception_code": row.exception_code,
        "exception_message": row.exception_message,
    });
    tx.mutate(move |sql| {
        Box::pin(async move {
            let affected = sql
                .execute(
                    "UPDATE factory_inventory_landed_costs \
                     SET status='acknowledged', exception_message=$4, updated_at=now() \
                     WHERE tenant_id=$1 AND company_id=$2 AND id=$3 AND status IN ('pending','exception')",
                    &[&tenant, &company_id, &id, &message],
                )
                .await?;
            if affected != 1 {
                return Err(DbError::Conflict);
            }
            Ok((
                (),
                vec![Change {
                    kind: TABLE.into(),
                    id,
                    old,
                    new: json!({
                        "status": "acknowledged",
                        "exception_message": message,
                    }),
                }],
            ))
        })
    })
    .await?;
    fetch_on(tx.sql(), tenant, company_id, id, false).await
}
