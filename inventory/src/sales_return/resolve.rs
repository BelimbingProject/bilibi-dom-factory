//! Resolution and ledger posting orchestrator for Commerce sales returns,
//! used by both the queue worker and manual/agent retries.
use super::{
    fetch_on, invalid,
    lookup::{
        destination, lookup_deducted, resolve_location, resolve_material, resolve_unit, return_lot,
        reviewer_cost,
    },
    ResolveSalesReturn, SalesReturn, TABLE,
};
use crate::{
    ledger,
    ledger_request::{Observation, PostingRequest, StockLine, TransactionKind},
    money::StockMoney,
    Decimal, Error, Inventory,
};
use bilibi_database::{Change, Error as DbError, MutationTransaction};
use bilibi_tenancy::Scope;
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

    let (item, material_id, material) =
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

    let item_id = item.id;
    let unit_cost = reviewer_cost(row, resolution)?;
    let (lot_id, mut new_lot) =
        destination(tx, tenant, material_id, &material, row, resolution).await?;
    let money = StockMoney::of(
        tx.sql(),
        &inventory.currencies,
        scope,
        [item.currency_code.clone()],
    )
    .await?;
    let parts = tx
        .sql()
        .query(
            include_str!("allocate.sql"),
            &[
                &tenant,
                &company_id,
                &row.order_id,
                &row.product_id,
                &item_id,
                &material_id,
                &unit_id,
                &lot_id,
                &row.quantity.trim(),
                &money.scale(&item.currency_code),
                &(material.lot_tracked && new_lot.is_none()),
                &unit_cost,
            ],
        )
        .await?;
    let Some(first) = parts.first() else {
        if lot_id.is_some() {
            return Err(Blocker::Exception {
                code: "lot_conflict",
                field: "lot_code",
                message: format!(
                    "Choose a lot with enough unreturned stock from order {}.",
                    row.order_number
                ),
            });
        }
        return Err(not_deducted(row));
    };
    let allocations =
        serde_json::Value::Array(parts.iter().map(|part| part.get("allocation")).collect());
    let latest = parts
        .iter()
        .map(|part| part.get::<_, SystemTime>("effective_at"))
        .max()
        .expect("at least one issue");
    let base = row.occurred_at.min(SystemTime::now());
    let requested = base.max(latest);
    let (effective_at, dated_now) = crate::posting_cost::open_period_or_now(
        tx.sql(),
        &inventory.settings,
        scope,
        company_id,
        requested,
        row.status == super::SalesReturnStatus::Exception,
    )
    .await
    .map_err(Blocker::from)?;
    let mut context = BTreeMap::new();
    context.insert("shipment".into(), shipment_ref(row));
    let line = StockLine {
        item_id,
        location_id: Some(location_id),
        observation: Observation::Declared,
        ..StockLine::default()
    };
    let reason = row
        .reason
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Sales return received");
    let mut evidence = return_evidence(row);
    if dated_now {
        evidence.push_str(" Dated when recorded because its period was closed.");
    } else if effective_at > base {
        evidence.push_str(" Dated when its delivery left stock.");
    }
    let mut movements =
        BTreeMap::<Option<(SystemTime, i64)>, (Vec<StockLine>, Vec<i64>, Vec<String>)>::new();
    let resolved_lot_code = if first.get::<_, bool>("correct") {
        let code: Option<String> = first.get("code");
        for part in &parts {
            let (lines, sources, amounts) = movements
                .entry(Some((part.get("effective_at"), part.get("transaction_id"))))
                .or_default();
            lines.push(StockLine {
                identity_id: part.get("identity_id"),
                quantity: quantity(part, "quantity")?,
                unit_id: Some(part.get("unit")),
                conversion_version: part.get("conversion"),
                ..line.clone()
            });
            sources.push(part.get("id"));
            amounts.push(part.get("amount"));
        }
        code.filter(|c| {
            parts
                .iter()
                .all(|part| part.get::<_, Option<&str>>("code") == Some(c.as_str()))
        })
    } else {
        if material.lot_tracked && new_lot.is_none() {
            new_lot = Some(return_lot(tx, tenant, material_id, row).await?);
        }
        let code = new_lot.as_ref().map(|lot| lot.code.clone());
        // One receipt creates one identity. When sources used different
        // conversions, record the exact native sum instead of today's factor.
        let mut receipt = StockLine {
            identity: new_lot,
            ..line
        };
        if parts.len() == 1 {
            receipt.quantity = quantity(first, "quantity")?;
            receipt.unit_id = Some(first.get("unit"));
            receipt.conversion_version = first.get("conversion");
        } else {
            receipt.quantity = quantity(first, "native_total")?;
        }
        movements.insert(
            None,
            (vec![receipt], Vec::new(), vec![first.get("total_price")]),
        );
        code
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
    for (parent, (lines, source_entries, allocated)) in movements {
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
            Some(ledger::PostingOrigin::SalesReturn {
                id: row.id,
                source_entries: &source_entries,
                override_amounts: (!first.get::<_, bool>("whole_undo") || unit_cost.is_some())
                    .then_some(allocated.as_slice()),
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
        item.sku,
        location_id,
        unit_id,
        delivery_tx_id,
        saved_identity_id,
        resolved_lot_code,
        resolved_cost_str,
        posted_ids,
        allocations,
    )
    .await
}

fn quantity(part: &tokio_postgres::Row, field: &str) -> Result<Decimal, Blocker> {
    Decimal::from_str_exact(part.get(field)).map_err(|_| Blocker::Exception {
        code: "posting_refused",
        field: "quantity",
        message: "Split this return into smaller quantities.".into(),
    })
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
    allocations: serde_json::Value,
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
                         resolved_lot_code=$10, resolved_unit_cost=$11::text::numeric, issue_allocations=$12, \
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
                        &allocations,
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
                        "issue_allocations": allocations,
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
