//! Shared resolution and open-period WACD cost posting for Supply Chain landed
//! costs, used by both the queue worker and operator/agent retries.
use super::{
    invalid,
    reversal::{mark_acknowledged, record_exception, settle_reversal},
    settlement::{fingerprint, landed_cost_evidence, post_cost_entries_and_settle, CostLeg},
    LandedCostEvent, LandedCostEventKind,
};
use crate::{
    money::StockMoney,
    receiving::{self, PurchaseReceiptStatus},
    revaluation, settings, Decimal, Error, Inventory,
};
use bilibi_currency::{Refusal as CurrencyRefusal, Request as ConvertRequest};
use bilibi_database::{Error as DbError, MutationTransaction};
use bilibi_tenancy::Scope;
use rust_decimal::prelude::FromStr;
use std::time::SystemTime;

pub(super) enum Blocker {
    Retry(&'static str),
    Exception {
        code: &'static str,
        field: &'static str,
        message: String,
    },
    Fatal(Error),
}

impl From<Error> for Blocker {
    fn from(error: Error) -> Self {
        match error {
            Error::Access(DbError::Conflict) => Self::Fatal(Error::Access(DbError::Conflict)),
            Error::Access(DbError::Unauthorized | DbError::Forbidden) => Self::Fatal(error),
            Error::CompanyArchived | Error::CompanyNotFound => Self::Fatal(error),
            Error::PeriodClosed(_) => Self::Exception {
                code: "period_closed",
                field: "effective_at",
                message: error.to_string(),
            },
            Error::PostingNeedsRecalculation(_)
            | Error::PriorPeriodOpen(_)
            | Error::PriorPeriodNeedsRecalculation(_) => Self::Exception {
                code: "recalculation_required",
                field: "effective_at",
                message: error.to_string(),
            },
            Error::Invalid(ref fields) => Self::Exception {
                code: "posting_refused",
                field: fields
                    .first()
                    .map(|f| f.field)
                    .unwrap_or("landed_cost_event"),
                message: error.to_string(),
            },
            other => Self::Fatal(other),
        }
    }
}

impl From<tokio_postgres::Error> for Blocker {
    fn from(error: tokio_postgres::Error) -> Self {
        Self::Fatal(Error::from(error))
    }
}

impl From<DbError> for Blocker {
    fn from(error: DbError) -> Self {
        Self::Fatal(Error::Access(error))
    }
}

pub(crate) enum WorkerOutcome {
    Settled,
    Retry(&'static str),
    Error(Error),
}

pub(crate) async fn settle_in_worker(
    tx: &mut MutationTransaction<'_>,
    inventory: &Inventory,
    scope: &Scope,
    row: &LandedCostEvent,
) -> WorkerOutcome {
    match try_settle(tx, inventory, scope, row).await {
        Ok(_) => WorkerOutcome::Settled,
        Err(Blocker::Retry(reason)) => WorkerOutcome::Retry(reason),
        Err(Blocker::Fatal(error)) => WorkerOutcome::Error(error),
        Err(Blocker::Exception { code, message, .. }) => {
            match record_exception(tx, scope.tenant(), row, code, &message).await {
                Ok(_) => WorkerOutcome::Settled,
                Err(error) => WorkerOutcome::Error(error),
            }
        }
    }
}

pub(crate) async fn retry(
    tx: &mut MutationTransaction<'_>,
    inventory: &Inventory,
    scope: &Scope,
    row: &LandedCostEvent,
) -> Result<LandedCostEvent, Error> {
    match try_settle(tx, inventory, scope, row).await {
        Ok(saved) => Ok(saved),
        Err(Blocker::Retry(reason)) => Err(invalid("landed_cost_event", reason)),
        Err(Blocker::Exception { field, message, .. }) => Err(invalid(field, message)),
        Err(Blocker::Fatal(error)) => Err(error),
    }
}

async fn try_settle(
    tx: &mut MutationTransaction<'_>,
    inventory: &Inventory,
    scope: &Scope,
    row: &LandedCostEvent,
) -> std::result::Result<LandedCostEvent, Blocker> {
    match row.kind {
        LandedCostEventKind::Allocation => settle_allocation(tx, inventory, scope, row).await,
        LandedCostEventKind::Reversal => settle_reversal(tx, inventory, scope, row).await,
    }
}

pub(super) struct ReceiptTarget {
    pub purchase_receipt_id: i64,
    pub transaction_id: i64,
    pub transaction_entry_id: i64,
    pub material_id: i64,
    pub location_id: i64,
    pub native_unit_id: i64,
    pub identity_id: Option<i64>,
    pub item_currency: String,
    pub receipt_native_qty: String,
    pub net_receipt_qty: String,
    pub receipt_effective_at: SystemTime,
}

pub(super) async fn load_receipt_target(
    tx: &mut MutationTransaction<'_>,
    tenant: i64,
    company_id: i64,
    receipt_line_id: i64,
) -> std::result::Result<Option<(i64, i64)>, Blocker> {
    let raw = tx
        .sql()
        .query_opt(
            &format!(
                "SELECT {} FROM {} \
                 WHERE tenant_id=$1 AND company_id=$2 AND receipt_line_id=$3 AND kind='receipt' \
                 FOR UPDATE",
                receiving::COLUMNS,
                receiving::TABLE
            ),
            &[&tenant, &company_id, &receipt_line_id],
        )
        .await?;
    let Some(raw) = raw else {
        return Err(Blocker::Retry("waiting_for_purchase_receipt"));
    };
    let receipt = receiving::read_row(&raw)?;
    match receipt.status {
        PurchaseReceiptStatus::Pending => Err(Blocker::Retry("waiting_for_purchase_receipt")),
        PurchaseReceiptStatus::Exception => Err(Blocker::Exception {
            code: "purchase_receipt_exception",
            field: "purchase_receipt",
            message: format!(
                "Resolve purchase receipt #{} line {} in receiving exceptions before retrying this landed cost.",
                receipt.receipt_number, receipt.line_number.expect("Receiving document")
            ),
        }),
        PurchaseReceiptStatus::Acknowledged | PurchaseReceiptStatus::Cancelled => Ok(None),
        PurchaseReceiptStatus::Posted => {
            let tx_id = receipt
                .transaction_id
                .ok_or(Blocker::Fatal(Error::TransactionNotFound))?;
            Ok(Some((receipt.id, tx_id)))
        }
    }
}

pub(super) async fn lock_and_read_target(
    tx: &mut MutationTransaction<'_>,
    tenant: i64,
    company_id: i64,
    purchase_receipt_id: i64,
    transaction_id: i64,
) -> std::result::Result<ReceiptTarget, Blocker> {
    revaluation::lock_all_materials(tx.sql(), tenant, company_id).await?;
    let entry_row = tx
        .sql()
        .query_opt(
            "SELECT e.id AS entry_id, e.material_id, e.location_id, e.native_unit_id, \
                    e.identity_id, e.native_quantity::text AS native_qty, \
                    i.currency_code, t.effective_at \
             FROM factory_inventory_transaction_entries e \
             JOIN factory_inventory_transactions t \
               ON t.company_id=e.company_id AND t.id=e.transaction_id \
             JOIN factory_inventory_materials m \
               ON m.company_id=e.company_id AND m.id=e.material_id \
             JOIN commerce_inventory_items i \
               ON i.company_id=m.company_id AND i.id=m.item_id \
             WHERE e.tenant_id=$1 AND e.company_id=$2 AND e.transaction_id=$3 AND e.role='stock' \
             ORDER BY e.id LIMIT 1",
            &[&tenant, &company_id, &transaction_id],
        )
        .await?
        .ok_or(Blocker::Fatal(Error::TransactionEntryNotFound))?;

    let material_id: i64 = entry_row.get("material_id");
    let identity_id: Option<i64> = entry_row.get("identity_id");
    let net_receipt_qty: String = tx
        .sql()
        .query_one(
            "WITH RECURSIVE corr AS (
               SELECT id FROM factory_inventory_transactions
               WHERE tenant_id=$1 AND company_id=$2 AND id=$3
               UNION ALL
               SELECT c.id FROM factory_inventory_transactions c
               JOIN corr ON c.corrects_transaction_id=corr.id
               WHERE c.tenant_id=$1 AND c.company_id=$2
             )
             SELECT GREATEST(0::numeric, COALESCE(sum(e.native_quantity), 0))::numeric(36,12)::text
             FROM factory_inventory_transaction_entries e
             WHERE e.tenant_id=$1 AND e.company_id=$2
               AND e.transaction_id IN (SELECT id FROM corr)
               AND e.role='stock' AND e.material_id=$4
               AND e.identity_id IS NOT DISTINCT FROM $5",
            &[
                &tenant,
                &company_id,
                &transaction_id,
                &material_id,
                &identity_id,
            ],
        )
        .await?
        .get(0);

    Ok(ReceiptTarget {
        purchase_receipt_id,
        transaction_id,
        transaction_entry_id: entry_row.get("entry_id"),
        material_id,
        location_id: entry_row.get("location_id"),
        native_unit_id: entry_row.get("native_unit_id"),
        identity_id,
        item_currency: entry_row.get("currency_code"),
        receipt_native_qty: entry_row.get("native_qty"),
        net_receipt_qty,
        receipt_effective_at: entry_row.get("effective_at"),
    })
}

pub(super) async fn open_period_effective_at(
    tx: &MutationTransaction<'_>,
    tenant: i64,
    company_id: i64,
    timezone: &str,
    effective_on: &str,
    floor_ts: SystemTime,
) -> Result<(SystemTime, String), Error> {
    let row = tx
        .sql()
        .query_one(
            "WITH bounds AS (
               SELECT
                 clock_timestamp() AS now_ts,
                 (clock_timestamp() AT TIME ZONE $3)::date AS today,
                 (SELECT (max(period_end) + 1)::date FROM factory_inventory_closings WHERE tenant_id=$1 AND company_id=$2) AS first_open,
                 ($5::timestamptz AT TIME ZONE $3)::date AS floor_date,
                 $4::text::date AS req_date
             ), target AS (
               SELECT
                 now_ts,
                 today,
                 LEAST(today, GREATEST(req_date, floor_date, COALESCE(first_open, req_date))) AS eff_date
               FROM bounds
             )
             SELECT
               CASE
                 WHEN eff_date >= today THEN now_ts
                 ELSE GREATEST($5::timestamptz, LEAST(now_ts, ((eff_date::text || ' 23:59:59.999999')::timestamp AT TIME ZONE $3)))
               END AS eff_at,
               eff_date::text AS eff_date_text
             FROM target",
            &[&tenant, &company_id, &timezone, &effective_on, &floor_ts],
        )
        .await?;
    Ok((row.get("eff_at"), row.get("eff_date_text")))
}

pub(super) async fn pool_at_effective_at(
    tx: &MutationTransaction<'_>,
    tenant: i64,
    company_id: i64,
    target: &ReceiptTarget,
    timezone: &str,
    effective_date: &str,
    effective_at: SystemTime,
) -> Result<(String, String), Error> {
    let row = tx
        .sql()
        .query_one(
            "WITH q AS (
               SELECT COALESCE(sum(e.native_quantity), 0) AS qty
               FROM factory_inventory_transaction_entries e
               JOIN factory_inventory_transactions t
                 ON t.company_id=e.company_id AND t.id=e.transaction_id
               WHERE e.tenant_id=$1 AND e.company_id=$2 AND e.role='stock'
                 AND (
                   ($4::bigint IS NOT NULL AND e.identity_id=$4)
                   OR ($4::bigint IS NULL AND e.material_id=$3)
                 )
                 AND (
                   (t.effective_at AT TIME ZONE $5)::date < $6::text::date
                   OR (
                     (t.effective_at AT TIME ZONE $5)::date = $6::text::date
                     AND t.effective_at <= $7::timestamptz
                   )
                 )
             ), v AS (
               SELECT COALESCE(sum(c.extended_cost), 0) AS val
               FROM factory_inventory_cost_entries c
               JOIN factory_inventory_transactions t
                 ON t.company_id=c.company_id AND t.id=c.transaction_id
               WHERE c.tenant_id=$1 AND c.company_id=$2 AND c.material_id=$3
                 AND (
                   (COALESCE(c.effective_at, t.effective_at) AT TIME ZONE $5)::date < $6::text::date
                   OR (
                     (COALESCE(c.effective_at, t.effective_at) AT TIME ZONE $5)::date = $6::text::date
                     AND COALESCE(c.effective_at, t.effective_at) <= $7::timestamptz
                   )
                 )
             )
             SELECT
               GREATEST(0::numeric, q.qty)::numeric(36,12)::text AS pool_qty,
               (CASE WHEN q.qty <= 0 THEN 0::numeric ELSE GREATEST(0::numeric, v.val) END)::numeric(48,12)::text AS pool_val
             FROM q CROSS JOIN v",
            &[
                &tenant,
                &company_id,
                &target.material_id,
                &target.identity_id,
                &timezone,
                &effective_date,
                &effective_at,
            ],
        )
        .await?;
    Ok((row.get("pool_qty"), row.get("pool_val")))
}

pub(super) async fn needs_open_revaluation(
    tx: &MutationTransaction<'_>,
    tenant: i64,
    company_id: i64,
    material_id: i64,
    effective_at: SystemTime,
) -> Result<bool, Error> {
    let row = tx
        .sql()
        .query_one(
            "SELECT EXISTS(
               SELECT 1
               FROM factory_inventory_transactions t
               JOIN factory_inventory_transaction_entries se
                 ON se.company_id=t.company_id AND se.transaction_id=t.id AND se.role='stock'
               WHERE t.tenant_id=$1 AND t.company_id=$2 AND se.material_id=$3
                 AND t.effective_at > $4::timestamptz
             ) OR EXISTS(
               SELECT 1
               FROM factory_inventory_cost_entries c
               JOIN factory_inventory_transactions t
                 ON t.company_id=c.company_id AND t.id=c.transaction_id
               WHERE c.tenant_id=$1 AND c.company_id=$2 AND c.material_id=$3
                 AND c.entry_kind='landed_cost'
                 AND COALESCE(c.effective_at, t.effective_at) > $4::timestamptz
             )",
            &[&tenant, &company_id, &material_id, &effective_at],
        )
        .await?;
    Ok(row.get(0))
}

async fn settle_allocation(
    tx: &mut MutationTransaction<'_>,
    inventory: &Inventory,
    scope: &Scope,
    row: &LandedCostEvent,
) -> std::result::Result<LandedCostEvent, Blocker> {
    let tenant = scope.tenant();
    let company_id = row.company_id;
    let Some((purchase_receipt_id, transaction_id)) =
        load_receipt_target(tx, tenant, company_id, row.receipt_line_id).await?
    else {
        return mark_acknowledged(tx, tenant, row, None)
            .await
            .map_err(Blocker::Fatal);
    };

    let alloc_dec = Decimal::from_str(row.allocated_amount.trim())
        .map_err(|_| Blocker::Fatal(invalid("allocated_amount", "must be a decimal")))?;
    if alloc_dec <= Decimal::ZERO {
        return mark_acknowledged(tx, tenant, row, Some(purchase_receipt_id))
            .await
            .map_err(Blocker::Fatal);
    }

    let target =
        lock_and_read_target(tx, tenant, company_id, purchase_receipt_id, transaction_id).await?;

    let settled_dec = if row.currency_code == target.item_currency {
        alloc_dec
    } else {
        let on_date = row
            .effective_on
            .parse::<jiff::civil::Date>()
            .map_err(|_| Blocker::Fatal(invalid("effective_on", "must be an ISO date")))?;
        match inventory
            .currencies
            .convert(
                tx.sql(),
                scope,
                &ConvertRequest::new(
                    alloc_dec,
                    &row.currency_code,
                    &target.item_currency,
                    on_date,
                ),
            )
            .await?
        {
            Ok(conv) => conv.amount,
            Err(CurrencyRefusal::NoRate { .. } | CurrencyRefusal::NoBase) => {
                return Err(Blocker::Exception {
                    code: "no_exchange_rate",
                    field: "currency_code",
                    message: format!(
                        "No exchange rate from {} to {} on {} to post landed cost #{}.",
                        row.currency_code,
                        target.item_currency,
                        row.effective_on,
                        row.landed_cost_number
                    ),
                });
            }
            Err(other) => {
                return Err(Blocker::Exception {
                    code: "currency_conversion_failed",
                    field: "currency_code",
                    message: other.message(),
                });
            }
        }
    };
    let money = StockMoney::load(tx.sql(), &inventory.currencies, scope, company_id)
        .await
        .map_err(Blocker::from)?;
    let settled_dec = money.round(&target.item_currency, settled_dec).normalize();
    let scale = money.scale(&target.item_currency);
    if settled_dec <= Decimal::ZERO {
        return mark_acknowledged(tx, tenant, row, Some(purchase_receipt_id))
            .await
            .map_err(Blocker::Fatal);
    }

    crate::closing::ensure_materials_current(tx.sql(), tenant, company_id, &[target.material_id])
        .await
        .map_err(Blocker::from)?;

    let timezone = settings::valuation_timezone(tx.sql(), &inventory.settings, scope, company_id)
        .await
        .map_err(Blocker::from)?;
    let (effective_at, effective_date) = open_period_effective_at(
        tx,
        tenant,
        company_id,
        &timezone,
        &row.effective_on,
        target.receipt_effective_at,
    )
    .await
    .map_err(Blocker::from)?;

    let (pool_qty, _) = pool_at_effective_at(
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

    let settled_str = settled_dec.normalize().to_string();
    let split = tx
        .sql()
        .query_one(
            "WITH calc AS (
               SELECT
                 $1::text::numeric(48,12) AS settled,
                 $2::text::numeric(36,12) AS net_rcpt,
                 $3::text::numeric(36,12) AS pool_q,
                 $4::text::numeric(36,12) AS rcpt_q
             ), qty_split AS (
               SELECT
                 settled, net_rcpt, rcpt_q,
                 LEAST(net_rcpt, pool_q) AS on_hand_q
               FROM calc
             ), val_split AS (
               SELECT
                 settled, net_rcpt, rcpt_q, on_hand_q,
                 (net_rcpt - on_hand_q) AS issued_q,
                 CASE
                   WHEN net_rcpt <= 0 OR on_hand_q <= 0 THEN 0::numeric(48,12)
                   WHEN on_hand_q >= net_rcpt THEN settled
                   ELSE LEAST(settled, round(settled * on_hand_q / net_rcpt, $5::int)::numeric(48,12))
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

    let evidence = landed_cost_evidence(row);
    let grni_req = format!("{}:grni", row.event_key);
    let var_req = format!("{}:variance", row.event_key);
    let actor = scope.actor().user();
    let grni_fp = fingerprint(
        tx,
        actor,
        &grni_req,
        &settled_str,
        "goods_received_not_invoiced",
    )
    .await?;
    let var_fp = if has_variance {
        Some(fingerprint(tx, actor, &var_req, &issued_amt, "variance").await?)
    } else {
        None
    };

    let neg_issued = format!("-{issued_amt}");
    let item_currency = target.item_currency.clone();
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
            extended_cost: settled_str.clone(),
            request_id: grni_req,
            fingerprint: grni_fp,
            counterpart_role: "goods_received_not_invoiced",
        },
        var_fp.map(|fp| CostLeg {
            unit_cost: var_uc,
            extended_cost: neg_issued,
            request_id: var_req,
            fingerprint: fp,
            counterpart_role: "variance",
        }),
        &evidence,
        row.reason.as_deref(),
        None,
        need_reval,
        &format!("Open-period WACD revaluation from landed cost #{}", row.id),
        money,
    )
    .await
}
