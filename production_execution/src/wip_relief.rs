//! Custom-job Work in Progress relief ledger and durable accounting events
//! (`factory/production_execution.wip_cost_posted` version 1).
//!
//! Keeps `factory/inventory` physical stock valuation 1:1 with on-hand stock
//! while relieving custom-job Work in Progress to `cost_of_goods_sold`:
//! - proportionally across partial customer deliveries (with the delivery that
//!   completes ordered quantity taking the exact remainder via
//!   [`bilibi_currency::Places::rest`], Platform ADR 48), and
//! - completely on `end_order` (including standalone custom jobs, cancelled
//!   customer orders or lines, and custom jobs closed short of full delivery).
use crate::{
    model::{Order, OrderStatus},
    orders, Result, AUTHORITY,
};
use bilibi_currency::{Currencies, Places, Share};
use bilibi_database::{Change, Error as DbError, MutationTransaction};
use bilibi_events::{EventType, Events, NewEvent, EVENTS};
use bilibi_factory_inventory::Inventory;
use bilibi_module_registry::{Contribution, Provenance};
use bilibi_tenancy::Scope;
use rust_decimal::Decimal;
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    str::FromStr,
};
use tokio_postgres::GenericClient;

pub use crate::wip_relief_worker::WORKER_ID;
pub(crate) use crate::wip_relief_worker::{worker_service, WORKER_SERVICE};

/// Durable event emitted whenever custom-job Work in Progress relieves to (or
/// reverses from) `cost_of_goods_sold`.
pub const WIP_COST_POSTED_EVENT: &str = "factory/production_execution.wip_cost_posted";

inventory::submit! {
    Contribution::new(
        EVENTS,
        WIP_COST_POSTED_EVENT,
        Provenance {
            module: "factory/production_execution",
            source: file!(),
            line: line!(),
        },
        &EventType { version: 1 },
    )
}

async fn is_eligible_custom_order(
    client: &(impl GenericClient + Sync),
    inventory: &Inventory,
    scope: &Scope,
    company_id: i64,
    order: &Order,
) -> Result<bool> {
    if !order.is_custom() {
        return Ok(false);
    }
    if order.status == OrderStatus::Ended {
        return Ok(true);
    }
    if let Some(product_id) = order.product_id {
        if inventory
            .has_finished_yield_for_authority_on(client, scope, company_id, product_id, &AUTHORITY)
            .await?
        {
            return Ok(false);
        }
    }
    Ok(true)
}

async fn currency_places(
    client: &(impl GenericClient + Sync),
    currencies: &Currencies,
    scope: &Scope,
    code: &str,
) -> Result<Places> {
    Ok(match currencies.get(client, scope, code).await? {
        Some(currency) => currency.places(),
        None => Places::new(12), // money-rounding: fallback scale only when an unseeded currency code is absent from Core Currencies
    })
}

async fn already_relieved_by_currency(
    client: &(impl GenericClient + Sync),
    tenant: i64,
    company_id: i64,
    order_id: i64,
) -> Result<BTreeMap<String, Decimal>> {
    let rows = client
        .query(
            "SELECT currency_code, COALESCE(sum(relieved_amount), 0::numeric)::text AS relieved
             FROM factory_production_wip_reliefs
             WHERE tenant_id = $1 AND company_id = $2 AND order_id = $3
             GROUP BY currency_code",
            &[&tenant, &company_id, &order_id],
        )
        .await?;
    let mut out = BTreeMap::new();
    for row in rows {
        let code: String = row.get("currency_code");
        let text: String = row.get("relieved");
        let val = Decimal::from_str(&text).map_err(|_| DbError::Internal)?;
        if !val.is_zero() {
            out.insert(code, val);
        }
    }
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
async fn append_wip_relief(
    tx: &mut MutationTransaction<'_>,
    events: &Events,
    tenant: i64,
    company_id: i64,
    order: &Order,
    reason: &str,
    currency_code: &str,
    places: Places,
    delta: Decimal,
    effective_date: &str,
    delivery_meta: Option<(i64, &str, i64, &str)>,
) -> Result<()> {
    let rounded = bilibi_locale::round_money(delta, places.get());
    if rounded.is_zero() {
        return Ok(());
    }
    let date_str = effective_date.to_owned();
    let period = effective_date.get(..7).ok_or(DbError::Internal)?.to_owned();
    let delta_text = bilibi_locale::money_in_full(rounded, places.get());
    let event_amount = bilibi_locale::money_in_full(-rounded, places.get());

    let sales_delivery_id = delivery_meta.map(|(id, _, _, _)| id);
    let order_id = order.id;
    let order_code = order.code.clone();
    let so_id = order.sales_order_id;
    let so_line = order.sales_order_line_number;
    let reason_owned = reason.to_owned();
    let currency_owned = currency_code.to_owned();
    let date_param = date_str.clone();
    let period_param = period.clone();
    let delta_param = delta_text.clone();

    let relief_id = tx
        .mutate(move |sql| {
            Box::pin(async move {
                let row = sql
                    .query_one(
                        "INSERT INTO factory_production_wip_reliefs
                         (tenant_id, company_id, order_id, order_code, sales_order_id,
                          sales_order_line_number, sales_delivery_id, reason, currency_code,
                          relieved_amount, effective_date, period)
                         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10::text::numeric, $11::text::date, $12)
                         RETURNING id, to_jsonb(factory_production_wip_reliefs) AS saved",
                        &[
                            &tenant,
                            &company_id,
                            &order_id,
                            &order_code,
                            &so_id,
                            &so_line,
                            &sales_delivery_id,
                            &reason_owned,
                            &currency_owned,
                            &delta_param,
                            &date_param,
                            &period_param,
                        ],
                    )
                    .await?;
                let id: i64 = row.get("id");
                Ok((
                    id,
                    vec![Change {
                        kind: "factory_production_wip_reliefs".into(),
                        id,
                        old: json!({}),
                        new: row.get("saved"),
                    }],
                ))
            })
        })
        .await?;

    let (delivery_id, return_id, evidence) = match delivery_meta {
        Some((_, "delivery", doc_id, doc_num)) => (
            Some(doc_id),
            None,
            format!("Delivery #{doc_num} for production order {}", order.code),
        ),
        Some((_, "return", doc_id, doc_num)) => (
            None,
            Some(doc_id),
            format!(
                "Sales return #{doc_num} for production order {}",
                order.code
            ),
        ),
        _ => (
            None,
            None,
            match reason {
                "order_ended" => format!("Production order {} ended", order.code),
                _ => format!("Work in progress adjustment for {}", order.code),
            },
        ),
    };
    let movement_id = format!("wip_relief:{relief_id}");
    let subject = format!("production_order:{company_id}:{}", order.id);
    let payload = json!({
        "movement_id": movement_id,
        "wip_relief_id": relief_id,
        "company_id": company_id,
        "order_id": order.id,
        "order_code": order.code,
        "sales_order_id": order.sales_order_id,
        "sales_order_number": order.sales_order_number,
        "sales_order_line_number": order.sales_order_line_number,
        "delivery_id": delivery_id,
        "return_id": return_id,
        "movement_kind": "wip_relief",
        "reason": reason,
        "amount": event_amount,
        "relieved_amount": delta_text,
        "currency_code": currency_code,
        "effective_date": date_str,
        "period": period,
        "account_role": "work_in_progress",
        "counterpart_role": "cost_of_goods_sold",
        "cost_center": Value::Null,
        "source_reference": {
            "request_id": movement_id,
            "evidence": evidence,
            "reason": reason,
            "posting_authority": "factory/production_execution",
            "order_or_batch_ref": order.code,
            "sales_order_id": order.sales_order_id,
            "sales_order_number": order.sales_order_number,
            "sales_order_line_number": order.sales_order_line_number,
            "delivery_id": delivery_id,
            "return_id": return_id,
        },
        "analytical_dimensions": {
            "order_or_batch_ref": order.code,
            "sales_order_id": order.sales_order_id,
            "sales_order_line_number": order.sales_order_line_number,
        },
    });
    events
        .record(
            tx,
            NewEvent {
                name: WIP_COST_POSTED_EVENT,
                subject: &subject,
                key: &movement_id,
                payload,
            },
        )
        .await?;
    Ok(())
}

/// Reconciles WIP relief for a single production order (and its sibling custom
/// orders if linked to a customer sales order line).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn reconcile_order_on(
    tx: &mut MutationTransaction<'_>,
    inventory: &Inventory,
    events: &Events,
    currencies: &Currencies,
    scope: &Scope,
    company_id: i64,
    order_id: i64,
    default_reason: &str,
    delivery_meta: Option<(i64, &str, i64, &str)>,
) -> Result<()> {
    let order = orders::get_order(tx.sql(), scope, company_id, order_id).await?;
    if !is_eligible_custom_order(tx.sql(), inventory, scope, company_id, &order).await? {
        return Ok(());
    }
    if let (Some(so_id), Some(so_line)) = (order.sales_order_id, order.sales_order_line_number) {
        return reconcile_sales_line_on(
            tx,
            inventory,
            events,
            currencies,
            scope,
            company_id,
            so_id,
            so_line,
            default_reason,
            delivery_meta,
        )
        .await;
    }
    tx.sql()
        .query_opt(
            "SELECT id FROM factory_production_orders WHERE tenant_id = $1 AND company_id = $2 AND id = $3 FOR UPDATE",
            &[&scope.tenant(), &company_id, &order.id],
        )
        .await?;
    let order = orders::get_order(tx.sql(), scope, company_id, order.id).await?;
    if order.status != OrderStatus::Ended {
        return Ok(());
    }
    let (date, summaries) = inventory
        .wip_relief_basis_on(
            tx.sql(),
            scope,
            company_id,
            &order.code,
            &[],
            order.ended_at,
            &AUTHORITY,
        )
        .await?;
    let relieved =
        already_relieved_by_currency(tx.sql(), scope.tenant(), company_id, order.id).await?;
    let mut codes: BTreeSet<String> = summaries.iter().map(|s| s.currency_code.clone()).collect();
    codes.extend(relieved.keys().cloned());
    for code in codes {
        let wip = summaries
            .iter()
            .find(|s| s.currency_code == code)
            .map(|s| Decimal::from_str(&s.unabsorbed_wip))
            .transpose()
            .map_err(|_| DbError::Internal)?
            .unwrap_or(Decimal::ZERO);
        let prev = relieved.get(&code).copied().unwrap_or(Decimal::ZERO);
        let places = currency_places(tx.sql(), currencies, scope, &code).await?;
        let delta = wip - prev;
        if !delta.is_zero() {
            append_wip_relief(
                tx,
                events,
                scope.tenant(),
                company_id,
                &order,
                default_reason,
                &code,
                places,
                delta,
                &date,
                delivery_meta,
            )
            .await?;
        }
    }
    Ok(())
}

/// Reconciles WIP relief across all custom production orders linked to one
/// customer sales order line `(company_id, sales_order_id, line_number)`.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn reconcile_sales_line_on(
    tx: &mut MutationTransaction<'_>,
    inventory: &Inventory,
    events: &Events,
    currencies: &Currencies,
    scope: &Scope,
    company_id: i64,
    sales_order_id: i64,
    line_number: i32,
    default_reason: &str,
    delivery_meta: Option<(i64, &str, i64, &str)>,
) -> Result<()> {
    let tenant = scope.tenant();
    let sql = format!(
        "SELECT {} FROM factory_production_orders
         WHERE tenant_id = $1 AND company_id = $2
           AND sales_order_id = $3 AND sales_order_line_number = $4
         ORDER BY id ASC
         FOR UPDATE",
        orders::ORDER_COLUMNS
    );
    let rows = tx
        .sql()
        .query(&sql, &[&tenant, &company_id, &sales_order_id, &line_number])
        .await?;
    let mut eligible = Vec::new();
    for row in &rows {
        let ord = orders::order(row)?;
        if is_eligible_custom_order(tx.sql(), inventory, scope, company_id, &ord).await? {
            eligible.push(ord);
        }
    }
    if eligible.is_empty() {
        return Ok(());
    }

    let line_facts = tx
        .sql()
        .query_one(
            "WITH movements AS (
                 SELECT * FROM factory_production_sales_deliveries d
                 WHERE d.tenant_id=$1 AND d.company_id=$2 AND d.sales_order_id=$3
                   AND d.sales_order_line_number=$4 AND NOT d.is_replay
                   AND (d.settled_at IS NOT NULL OR d.id=$5)
             )
             SELECT (SELECT max(occurred_at) FROM movements) AS occurred_at,
               ARRAY(SELECT event_key::text FROM movements) AS event_keys,
               COALESCE((
                 SELECT o.status = 'cancelled'
                 FROM factory_production_sales_orders o
                 WHERE o.tenant_id = $1 AND o.company_id = $2 AND o.sales_order_id = $3
               ), false) AS is_cancelled,
               COALESCE((
                 SELECT l.ordered_quantity
                 FROM factory_production_sales_order_lines l
                 WHERE l.tenant_id = $1 AND l.company_id = $2
                   AND l.sales_order_id = $3 AND l.line_number = $4
               ), (
                 SELECT max(d.ordered_quantity)
                 FROM movements d
               ), 0::numeric)::text AS ordered_qty,
               GREATEST(0::numeric, COALESCE((
                 SELECT sum(d.signed_quantity)
                 FROM movements d
               ), 0::numeric))::text AS delivered_qty",
            &[
                &tenant,
                &company_id,
                &sales_order_id,
                &line_number,
                &delivery_meta.map(|meta| meta.0),
            ],
        )
        .await?;
    let is_cancelled: bool = line_facts.get("is_cancelled");
    let ordered_qty =
        Decimal::from_str(line_facts.get("ordered_qty")).map_err(|_| DbError::Internal)?;
    let delivered_qty =
        Decimal::from_str(line_facts.get("delivered_qty")).map_err(|_| DbError::Internal)?;

    let event_keys: Vec<String> = line_facts.get("event_keys");
    let occurred_at: Option<std::time::SystemTime> = line_facts.get("occurred_at");
    let mut dates = Vec::with_capacity(eligible.len());
    let mut order_wip: Vec<BTreeMap<String, Decimal>> = Vec::with_capacity(eligible.len());
    let mut order_relieved: Vec<BTreeMap<String, Decimal>> = Vec::with_capacity(eligible.len());
    let mut all_currencies = BTreeSet::new();

    for ord in &eligible {
        let (date, summaries) = inventory
            .wip_relief_basis_on(
                tx.sql(),
                scope,
                company_id,
                &ord.code,
                &event_keys,
                occurred_at.max(ord.ended_at),
                &AUTHORITY,
            )
            .await?;
        dates.push(date);
        let mut wip_map = BTreeMap::new();
        for s in summaries {
            let val = Decimal::from_str(&s.unabsorbed_wip).map_err(|_| DbError::Internal)?;
            if !val.is_zero() {
                all_currencies.insert(s.currency_code.clone());
                wip_map.insert(s.currency_code, val);
            }
        }
        let rel_map = already_relieved_by_currency(tx.sql(), tenant, company_id, ord.id).await?;
        all_currencies.extend(rel_map.keys().cloned());
        order_wip.push(wip_map);
        order_relieved.push(rel_map);
    }

    for code in all_currencies {
        let places = currency_places(tx.sql(), currencies, scope, &code).await?;
        let mut open_indices = Vec::new();
        let mut open_weights = Vec::new();
        let mut open_total_wip = Decimal::ZERO;
        let mut open_already = Decimal::ZERO;

        for (idx, ord) in eligible.iter().enumerate() {
            let wip = order_wip[idx].get(&code).copied().unwrap_or(Decimal::ZERO);
            let prev = order_relieved[idx]
                .get(&code)
                .copied()
                .unwrap_or(Decimal::ZERO);
            if ord.status == OrderStatus::Ended {
                let delta = wip - prev;
                if !delta.is_zero() {
                    append_wip_relief(
                        tx,
                        events,
                        tenant,
                        company_id,
                        ord,
                        default_reason,
                        &code,
                        places,
                        delta,
                        &dates[idx],
                        delivery_meta,
                    )
                    .await?;
                }
            } else {
                open_indices.push(idx);
                open_weights.push(wip.max(Decimal::ZERO));
                open_total_wip += wip;
                open_already += prev;
            }
        }

        if open_indices.is_empty() || is_cancelled {
            continue;
        }
        let target_open = if ordered_qty > Decimal::ZERO && delivered_qty > Decimal::ZERO {
            let delta_open = places
                .rest(
                    open_total_wip,
                    open_already,
                    Share {
                        done: delivered_qty.min(ordered_qty),
                        of: ordered_qty,
                    },
                )
                .ok_or(DbError::Internal)?;
            open_already + delta_open
        } else {
            Decimal::ZERO
        };

        let targets: Vec<Decimal> = if target_open.is_zero() {
            vec![Decimal::ZERO; open_indices.len()]
        } else if open_indices.len() == 1 {
            vec![target_open]
        } else if open_weights.iter().all(Decimal::is_zero) {
            let mut v = vec![Decimal::ZERO; open_indices.len()];
            v[0] = target_open;
            v
        } else {
            places
                .split(target_open, &open_weights)
                .ok_or(DbError::Internal)?
        };

        for (pos, &idx) in open_indices.iter().enumerate() {
            let prev = order_relieved[idx]
                .get(&code)
                .copied()
                .unwrap_or(Decimal::ZERO);
            let delta = targets[pos] - prev;
            if !delta.is_zero() {
                append_wip_relief(
                    tx,
                    events,
                    tenant,
                    company_id,
                    &eligible[idx],
                    default_reason,
                    &code,
                    places,
                    delta,
                    &dates[idx],
                    delivery_meta,
                )
                .await?;
            }
        }
    }
    Ok(())
}
