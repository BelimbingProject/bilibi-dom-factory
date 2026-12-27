//! Resolution and ledger posting orchestrator for Commerce sales returns,
//! used by both the queue worker and manual/agent retries.
use super::{
    fetch_on, invalid,
    lookup::{
        lookup_deducted, lookup_delivery_facts, original_lot_restoration, resolve_cost,
        resolve_location, resolve_material, resolve_posting_plan, resolve_unit, within_deducted,
        PostingPlan,
    },
    restore, ResolveSalesReturn, SalesReturn, TABLE,
};
use crate::{
    ledger,
    ledger_request::{Observation, PostingRequest, StockLine, TransactionKind},
    money::StockMoney,
    Decimal, Error, Inventory,
};
use bilibi_database::{Change, Error as DbError, MutationTransaction};
use bilibi_tenancy::Scope;
use rust_decimal::prelude::FromStr;
use serde_json::json;
use std::{collections::BTreeMap, time::SystemTime};

pub(super) enum Blocker {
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
            Error::MaterialRetired => Self::Exception {
                code: "material_retired",
                field: "item_id",
                message: error.to_string(),
            },
            Error::LocationNotFound => Self::Exception {
                code: "location_unresolved",
                field: "location_id",
                message: error.to_string(),
            },
            Error::ConversionNotFound => Self::Exception {
                code: "unit_unresolved",
                field: "unit_id",
                message: error.to_string(),
            },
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
                field: fields.first().map(|f| f.field).unwrap_or("sales_return"),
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
    Error(Error),
}

pub(crate) async fn settle_in_worker(
    tx: &mut MutationTransaction<'_>,
    inventory: &Inventory,
    scope: &Scope,
    row: &SalesReturn,
) -> WorkerOutcome {
    let resolution = ResolveSalesReturn::default();
    match try_settle(tx, inventory, scope, row, &resolution).await {
        Ok(_) => WorkerOutcome::Settled,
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
    row: &SalesReturn,
    resolution: &ResolveSalesReturn,
) -> Result<SalesReturn, Error> {
    match try_settle(tx, inventory, scope, row, resolution).await {
        Ok(saved) => Ok(saved),
        Err(Blocker::Exception { field, message, .. }) => Err(invalid(field, message)),
        Err(Blocker::Fatal(error)) => Err(error),
    }
}

pub(crate) async fn mark_acknowledged(
    tx: &mut MutationTransaction<'_>,
    tenant: i64,
    row: &SalesReturn,
    reason: Option<&str>,
) -> Result<SalesReturn, Error> {
    let company_id = row.company_id;
    let id = row.id;
    let old = json!({
        "status": row.status.as_str(),
        "exception_code": row.exception_code,
    });
    let reason_owned = reason.map(str::to_owned);
    tx.mutate(move |sql| {
        Box::pin(async move {
            let affected = sql
                .execute(
                    "UPDATE factory_inventory_sales_returns \
                     SET status='acknowledged', \
                         exception_code=NULL, \
                         exception_message=COALESCE($4, exception_message), \
                         updated_at=now() \
                     WHERE tenant_id=$1 AND company_id=$2 AND id=$3 \
                       AND status IN ('pending','exception')",
                    &[&tenant, &company_id, &id, &reason_owned],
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
                        "reason": reason_owned,
                    }),
                }],
            ))
        })
    })
    .await?;
    fetch_on(tx.sql(), tenant, company_id, id, false).await
}

async fn record_exception(
    tx: &mut MutationTransaction<'_>,
    tenant: i64,
    row: &SalesReturn,
    code: &str,
    message: &str,
) -> Result<SalesReturn, Error> {
    let company_id = row.company_id;
    let id = row.id;
    let code_owned = code.to_owned();
    let msg_owned = message.to_owned();
    let old = json!({
        "status": row.status.as_str(),
        "exception_code": row.exception_code,
        "exception_message": row.exception_message,
    });
    tx.mutate(move |sql| {
        Box::pin(async move {
            let affected = sql
                .execute(
                    "UPDATE factory_inventory_sales_returns \
                     SET status='exception', exception_code=$4, exception_message=$5, updated_at=now() \
                     WHERE tenant_id=$1 AND company_id=$2 AND id=$3 \
                       AND status IN ('pending','exception')",
                    &[&tenant, &company_id, &id, &code_owned, &msg_owned],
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
                        "exception_code": code_owned,
                        "exception_message": msg_owned,
                    }),
                }],
            ))
        })
    })
    .await?;
    fetch_on(tx.sql(), tenant, company_id, id, false).await
}

async fn try_settle(
    tx: &mut MutationTransaction<'_>,
    inventory: &Inventory,
    scope: &Scope,
    row: &SalesReturn,
    resolution: &ResolveSalesReturn,
) -> std::result::Result<SalesReturn, Blocker> {
    let tenant = scope.tenant();
    let company_id = row.company_id;

    let deducted =
        lookup_deducted(tx.sql(), tenant, company_id, row.order_id, row.product_id).await?;
    if deducted.items.is_empty() {
        return Err(not_deducted(row));
    }

    if resolution.location_id.is_none() && row.resolved_location_id.is_none() {
        match row.event_condition.as_deref() {
            Some("damaged") => {
                return Err(Blocker::Exception {
                    code: "damaged_goods",
                    field: "location_id",
                    message: "Goods are marked damaged, so choose a quarantine or scrap location, or dismiss.".into(),
                });
            }
            Some("for_inspection") => {
                return Err(Blocker::Exception {
                    code: "inspection_required",
                    field: "location_id",
                    message:
                        "Goods need inspection, so choose a location after inspecting, or dismiss."
                            .into(),
                });
            }
            _ => {}
        }
    }

    let (item_id, item_sku, material_id, material) =
        resolve_material(tx, scope, row, resolution, &deducted.items).await?;
    let location_id = resolve_location(tx, inventory, scope, row, resolution).await?;
    let unit_id = resolve_unit(
        tx,
        tenant,
        company_id,
        material_id,
        &row.unit_code,
        resolution,
    )
    .await?;

    let delivery_facts = lookup_delivery_facts(
        tx,
        tenant,
        company_id,
        row.order_id,
        row.product_id,
        item_id,
    )
    .await?;
    let coverage = within_deducted(
        tx,
        row,
        material_id,
        item_id,
        unit_id,
        &delivery_facts,
        None,
        tenant,
    )
    .await?;
    let restoration = original_lot_restoration(
        &material,
        row,
        resolution,
        &delivery_facts,
        coverage.full_undo,
    );
    if !coverage.fits && restoration.is_none() {
        return Err(not_deducted(row));
    }
    let mut effective_at = row.occurred_at.min(SystemTime::now());
    if restoration.is_some() {
        if let Some(latest_issue) = delivery_facts.iter().map(|fact| fact.effective_at).max() {
            effective_at = effective_at.max(latest_issue);
        }
    }
    let use_booked_cost =
        restoration.is_some() && resolution.unit_cost.is_none() && row.resolved_unit_cost.is_none();
    let unit_cost = if use_booked_cost {
        None
    } else {
        Some(
            resolve_cost(
                tx,
                inventory,
                scope,
                company_id,
                material_id,
                row,
                resolution,
                &delivery_facts,
                effective_at,
            )
            .await?,
        )
    };
    let plan = match restoration {
        Some(plan) => plan,
        None => {
            resolve_posting_plan(
                tx,
                tenant,
                company_id,
                material_id,
                &material,
                row,
                resolution,
                &delivery_facts,
                item_id,
                unit_id,
            )
            .await?
        }
    };
    let quantity = Decimal::from_str(row.quantity.trim())
        .map_err(|_| Blocker::Fatal(invalid("quantity", "must be a positive decimal")))?;
    let mut context = BTreeMap::new();
    context.insert("shipment".into(), shipment_ref(row));
    let mut line = StockLine {
        item_id,
        location_id: Some(location_id),
        quantity,
        unit_id,
        observation: Observation::Declared,
        unit_cost,
        ..StockLine::default()
    };
    let reason = row
        .reason
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Sales return received");
    let mut evidence = return_evidence(row);
    if effective_at > row.occurred_at.min(SystemTime::now()) {
        evidence.push_str(" Dated when its delivery left stock.");
    }
    let mut movements = BTreeMap::<Option<(SystemTime, i64)>, (Vec<StockLine>, Vec<i64>)>::new();
    let resolved_lot_code = match plan {
        PostingPlan::Receipt {
            new_identity,
            resolved_lot_code,
        } => {
            line.identity = new_identity;
            movements.insert(None, (vec![line], Vec::new()));
            resolved_lot_code
        }
        PostingPlan::Correction {
            delivery_tx_id,
            identity_id,
            resolved_lot_code,
        } => {
            line.identity_id = identity_id;
            movements.insert(
                Some((effective_at, delivery_tx_id)),
                (vec![line], Vec::new()),
            );
            resolved_lot_code
        }
        PostingPlan::Restore { resolved_lot_code } => {
            if let Some(rate) = unit_cost {
                let same_delivery = delivery_facts
                    .iter()
                    .all(|fact| fact.transaction_id == delivery_facts[0].transaction_id);
                if same_delivery
                    && resolved_lot_code.is_none()
                    && restore::is_full_undo(
                        tx,
                        tenant,
                        row,
                        resolution,
                        (material_id, &material),
                        item_id,
                        unit_id,
                    )
                    .await?
                {
                    let posted = restore::post(
                        tx,
                        inventory,
                        scope,
                        company_id,
                        &delivery_facts,
                        PostingRequest {
                            request_id: row.event_key.clone(),
                            evidence,
                            effective_at: Some(effective_at),
                            context,
                            reason: Some(reason.to_owned()),
                            ..PostingRequest::default()
                        },
                        &line,
                        true,
                    )
                    .await?;
                    return mark_posted(
                        tx,
                        tenant,
                        row,
                        item_id,
                        item_sku,
                        location_id,
                        unit_id,
                        Some(posted.delivery_transaction_id),
                        None,
                        None,
                        posted.unit_cost,
                        vec![posted.transaction_id],
                    )
                    .await;
                }
                let weights = delivery_facts
                    .iter()
                    .map(|fact| {
                        Decimal::from_str(fact.native_quantity.trim_start_matches('-'))
                            .map_err(|_| invalid("quantity", "is too large to take back"))
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                let money =
                    StockMoney::load(tx.sql(), &inventory.currencies, scope, company_id).await?;
                let currency: String = tx
                    .sql()
                    .query_one(
                        "SELECT currency_code::text FROM commerce_inventory_items
                     WHERE tenant_id=$1 AND company_id=$2 AND id=$3",
                        &[&tenant, &company_id, &item_id],
                    )
                    .await?
                    .get(0);
                let amounts = weights
                    .iter()
                    .try_fold(Decimal::ZERO, |total, weight| total.checked_add(*weight))
                    .and_then(|total| money.line(&currency, total, rate))
                    .and_then(|total| money.split(&currency, total, &weights))
                    .ok_or_else(|| invalid("unit_cost", "makes the total too large"))?;
                for (fact, amount) in delivery_facts.iter().zip(amounts) {
                    let (lines, sources) = movements
                        .entry(Some((fact.effective_at, fact.transaction_id)))
                        .or_default();
                    let mut restored = fact.restore(&line);
                    restored.unit_cost = None;
                    restored.extended_cost = Some(amount);
                    lines.push(restored);
                    sources.push(fact.entry_id);
                }
            } else {
                for fact in &delivery_facts {
                    let (lines, sources) = movements
                        .entry(Some((fact.effective_at, fact.transaction_id)))
                        .or_default();
                    lines.push(fact.restore(&line));
                    sources.push(fact.entry_id);
                }
            }
            resolved_lot_code
        }
    };
    let delivery_tx_id = if movements.len() == 1 {
        movements
            .keys()
            .next()
            .and_then(|key| key.map(|(_, id)| id))
    } else {
        None
    };
    let mut posted_ids = Vec::with_capacity(movements.len());
    let mut saved_identity_id = None;
    for (parent, (lines, source_entries)) in movements {
        let parent = parent.map(|(_, id)| id);
        let kind = if parent.is_some() {
            TransactionKind::Correction
        } else {
            TransactionKind::Receipt
        };
        let request = PostingRequest {
            request_id: if posted_ids.is_empty() {
                row.event_key.clone()
            } else {
                format!(
                    "{}:{}",
                    row.event_key,
                    parent.expect("split delivery parent")
                )
            },
            evidence: evidence.clone(),
            effective_at: Some(effective_at),
            context: context.clone(),
            reason: parent.map(|_| reason.to_owned()),
            corrects_transaction_id: parent,
            lines,
            ..PostingRequest::default()
        };
        let posted = ledger::post(
            tx,
            &inventory.settings,
            &inventory.events,
            &inventory.currencies,
            scope,
            company_id,
            kind,
            &request,
            None,
            (!source_entries.is_empty()).then_some(ledger::PostingOrigin::SalesReturn {
                id: row.id,
                source_entries: &source_entries,
                use_booked_cost,
            }),
        )
        .await
        .map_err(|error| {
            if posted_ids.is_empty() {
                Blocker::from(error)
            } else {
                tx.poison();
                Blocker::Fatal(error)
            }
        })?;
        if resolved_lot_code.is_some() {
            saved_identity_id = posted
                .entries
                .iter()
                .find(|entry| entry.role == "stock")
                .and_then(|entry| entry.identity_id);
        }
        posted_ids.push(posted.id);
    }

    let resolved_cost_str = match unit_cost {
        Some(cost) => cost.to_string(),
        None => tx
            .sql()
            .query_one(
                "SELECT round(sum(extended_cost) / sum(native_quantity), 12)::text
                 FROM factory_inventory_cost_entries
                 WHERE tenant_id=$1 AND company_id=$2 AND transaction_id=ANY($3)
                   AND entry_kind='posting'",
                &[&tenant, &company_id, &posted_ids],
            )
            .await?
            .get::<_, String>(0),
    };
    mark_posted(
        tx,
        tenant,
        row,
        item_id,
        item_sku,
        location_id,
        unit_id,
        delivery_tx_id,
        saved_identity_id,
        resolved_lot_code,
        resolved_cost_str,
        posted_ids,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn mark_posted(
    tx: &mut MutationTransaction<'_>,
    tenant: i64,
    row: &SalesReturn,
    item_id: i64,
    item_sku: String,
    location_id: i64,
    unit_id: Option<i64>,
    delivery_tx_id: Option<i64>,
    saved_identity_id: Option<i64>,
    resolved_lot_code: Option<String>,
    resolved_cost_str: String,
    posted_ids: Vec<i64>,
) -> Result<SalesReturn, Blocker> {
    let company_id = row.company_id;
    let transaction_id = posted_ids[0];
    let id = row.id;
    let old = json!({
        "status": row.status.as_str(),
        "transaction_id": row.transaction_id,
        "exception_code": row.exception_code,
    });
    let sku_log = item_sku;
    tx.mutate(move |sql| {
        Box::pin(async move {
            let affected = sql
                .execute(
                    "UPDATE factory_inventory_sales_returns \
                     SET status='posted', transaction_id=$4, identity_id=$5, \
                         delivery_transaction_id=$6, \
                         resolved_item_id=$7, resolved_location_id=$8, resolved_unit_id=$9, \
                         resolved_lot_code=$10, resolved_unit_cost=$11::text::numeric, \
                         exception_code=NULL, exception_message=NULL, updated_at=now() \
                     WHERE tenant_id=$1 AND company_id=$2 AND id=$3 \
                       AND status IN ('pending','exception')",
                    &[
                        &tenant,
                        &company_id,
                        &id,
                        &transaction_id,
                        &saved_identity_id,
                        &delivery_tx_id,
                        &item_id,
                        &location_id,
                        &unit_id,
                        &resolved_lot_code,
                        &resolved_cost_str,
                    ],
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
                        "status": "posted",
                        "transaction_id": transaction_id,
                        "transaction_ids": posted_ids,
                        "identity_id": saved_identity_id,
                        "sku": sku_log,
                    }),
                }],
            ))
        })
    })
    .await?;

    fetch_on(tx.sql(), tenant, company_id, id, false)
        .await
        .map_err(Blocker::Fatal)
}

fn not_deducted(row: &SalesReturn) -> Blocker {
    Blocker::Exception {
        code: "not_deducted",
        field: "sales_return",
        message: format!(
            "This return is more than what is left of the stock deducted for this product on order {}, so nothing is restocked. If a delivery of this order has not posted yet, fix it and retry after it posts. If not, dismiss this return, and record a count if the goods are back on the shelf.",
            row.order_number
        ),
    }
}

fn shipment_ref(row: &SalesReturn) -> String {
    let candidate = format!("return:{}", row.return_number.trim());
    if !row.return_number.trim().is_empty()
        && candidate.chars().count() <= 255
        && !candidate.chars().any(char::is_control)
    {
        candidate
    } else {
        format!("return:{}", row.return_id)
    }
}

fn return_evidence(row: &SalesReturn) -> String {
    match row.reference.as_deref() {
        Some(reference) if !reference.trim().is_empty() => format!(
            "Sales return #{}, order #{}, line {}, ref {}.",
            row.return_number,
            row.order_number,
            row.order_line_number,
            reference.trim()
        ),
        _ => format!(
            "Sales return #{}, order #{}, line {}.",
            row.return_number, row.order_number, row.order_line_number
        ),
    }
}
