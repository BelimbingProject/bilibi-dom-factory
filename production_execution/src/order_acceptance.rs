//! Accepting an imported order as local work, and withdrawing that before
//! release. The order keeps its imported origin. Each decision is an
//! append-only record with its own revision, and `admit_run` is the one rule
//! that says which new runs an order takes.
use crate::{
    completion_holds::{recorder, Recorder},
    contributions::{ACCEPT, MANAGE},
    model::{
        AcceptanceWithdrawal, Approver, NewAcceptance, Order, OrderAcceptance, OrderStatus, Source,
        WithdrawnAcceptance,
    },
    orders, traveller, Error, ProductionExecution, Result,
};
use bilibi_database::{Change, Db, MutationTransaction};
use bilibi_tenancy::Scope;
use std::time::SystemTime;
use tokio_postgres::{GenericClient, Row};

const SELECT: &str = "SELECT a.order_id, a.acceptance_id, a.revision,
    trim_scale(a.remaining_quantity)::text AS remaining_quantity, a.unit_id, a.unit_code,
    a.live_from, a.reason, a.evidence, a.actor_type, a.actor_id, a.acting_for_user_id, a.recorded_at,
    w.revision AS w_revision, w.reason AS w_reason, w.actor_type AS w_actor_type,
    w.actor_id AS w_actor_id, w.acting_for_user_id AS w_acting_for_user_id,
    w.recorded_at AS w_recorded_at
  FROM factory_production_order_acceptances a
  LEFT JOIN factory_production_order_acceptances w
    ON w.tenant_id=a.tenant_id AND w.company_id=a.company_id
   AND w.acceptance_id=a.acceptance_id AND w.action='withdraw'
  WHERE a.tenant_id=$1 AND a.company_id=$2 AND a.action='accept'";

fn invalid(field: &'static str, message: &'static str) -> Error {
    Error::Invalid { field, message }
}

fn acceptance(row: &Row) -> OrderAcceptance {
    OrderAcceptance {
        order_id: row.get("order_id"),
        acceptance_id: row.get("acceptance_id"),
        revision: row.get("revision"),
        remaining_quantity: row.get("remaining_quantity"),
        unit_id: row.get("unit_id"),
        unit_code: row.get("unit_code"),
        live_from: row.get("live_from"),
        reason: row.get("reason"),
        evidence: row.get("evidence"),
        actor: Approver {
            kind: row.get("actor_type"),
            id: row.get("actor_id"),
            acting_for_user_id: row.get("acting_for_user_id"),
        },
        accepted_at: row.get("recorded_at"),
        withdrawal: row
            .get::<_, Option<i32>>("w_revision")
            .map(|revision| WithdrawnAcceptance {
                revision,
                reason: row.get("w_reason"),
                actor: Approver {
                    kind: row.get("w_actor_type"),
                    id: row.get("w_actor_id"),
                    acting_for_user_id: row.get("w_acting_for_user_id"),
                },
                withdrawn_at: row.get("w_recorded_at"),
            }),
    }
}

async fn find(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    company: i64,
    acceptance_id: &str,
) -> Result<Option<OrderAcceptance>> {
    Ok(client
        .query_opt(
            &format!("{SELECT} AND a.acceptance_id=$3"),
            &[&scope.tenant(), &company, &acceptance_id],
        )
        .await?
        .as_ref()
        .map(acceptance))
}

/// The acceptance in force on `order`, or `None` when it has none.
pub(crate) async fn current(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    order: &Order,
) -> Result<Option<OrderAcceptance>> {
    if !order.accepted {
        return Ok(None);
    }
    client
        .query_opt(
            &format!("{SELECT} AND a.order_id=$3 AND a.revision=$4"),
            &[
                &scope.tenant(),
                &order.company_id,
                &order.id,
                &order.acceptance_revision,
            ],
        )
        .await?
        .as_ref()
        .map(|row| Some(acceptance(row)))
        .ok_or_else(|| bilibi_database::Error::Internal.into())
}

/// Whether `order` takes this new run. Callers ask before posting and again
/// under the order lock; an identical retry of a recorded run is not new.
pub(crate) async fn admit_run(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    order: &Order,
    source: Source,
    started_at: SystemTime,
) -> Result<()> {
    if source == Source::Import {
        return if order.accepted {
            Err(invalid(
                "Order",
                "was accepted for work here and takes no new imported runs.",
            ))
        } else {
            Ok(())
        };
    }
    match order.status {
        OrderStatus::Started => {}
        OrderStatus::Ended => return Err(Error::OrderEnded),
        OrderStatus::Created | OrderStatus::Released => return Err(Error::OrderNotStarted),
    }
    if current(client, scope, order)
        .await?
        .is_some_and(|acceptance| started_at < acceptance.live_from)
    {
        return Err(invalid(
            "Start time",
            "can't be earlier than the time this order takes new work from.",
        ));
    }
    Ok(())
}

/// Accepting is a named person's decision: it needs its own right and the
/// right to manage orders, and locks the company before the order.
async fn authorize(tx: &MutationTransaction<'_>, scope: &Scope, company: i64) -> Result<()> {
    if scope.principal().is_some() || scope.impersonator().is_some() {
        return Err(Error::AcceptanceNeedsPerson);
    }
    for capability in [ACCEPT, MANAGE] {
        bilibi_company::authorize_work_target(tx.sql(), scope, company, capability).await?;
    }
    bilibi_company::require_writable(tx.sql(), scope, company, true).await?;
    Ok(())
}

fn acceptance_key(raw: &str) -> Result<String> {
    if raw.trim().is_empty() || raw.len() > 240 || raw.contains('\0') {
        return Err(invalid("Acceptance ID", "must be 1 to 240 bytes"));
    }
    Ok(raw.to_owned())
}

fn note(field: &'static str, raw: &str) -> Result<String> {
    let text = raw.trim();
    if text.is_empty() {
        return Err(invalid(field, "can't be blank"));
    }
    if text.chars().count() > 2_000 || text.contains('\0') {
        return Err(invalid(field, "should be at most 2,000 character(s)"));
    }
    Ok(text.to_owned())
}

/// PostgreSQL keeps microseconds, so a retry compares at that precision.
fn stored_instant(at: SystemTime) -> Result<SystemTime> {
    jiff::Timestamp::try_from(at)
        .and_then(|at| jiff::Timestamp::from_microsecond(at.as_microsecond()))
        .map(SystemTime::from)
        .map_err(|_| invalid("Live from", "is out of range"))
}

struct Approved {
    remaining_quantity: String,
    unit_id: i64,
    unit_code: String,
    live_from: SystemTime,
    evidence: String,
}

/// Saves one decision and the order's new state. `approved` is present on an
/// acceptance and absent on a withdrawal.
async fn record(
    tx: &mut MutationTransaction<'_>,
    scope: &Scope,
    order: &Order,
    acceptance_id: String,
    reason: String,
    approved: Option<Approved>,
) -> Result<()> {
    let tenant = scope.tenant();
    let (company, order_id, revision) = (
        order.company_id,
        order.id,
        order
            .acceptance_revision
            .checked_add(1)
            .ok_or(bilibi_database::Error::Invalid)?,
    );
    let actor: Recorder = recorder(scope);
    tx.mutate(|sql| {
        Box::pin(async move {
            let action = if approved.is_some() {
                "accept"
            } else {
                "withdraw"
            };
            let approved = approved.as_ref();
            let row = sql
                .query_one(
                    "INSERT INTO factory_production_order_acceptances
                     (tenant_id,company_id,order_id,acceptance_id,action,revision,
                      remaining_quantity,unit_id,unit_code,live_from,reason,evidence,
                      actor_type,actor_id,acting_for_user_id)
                     VALUES ($1,$2,$3,$4,$5,$6,$7::text::numeric,$8,$9,$10,$11,$12,$13,$14,$15)
                     RETURNING id, to_jsonb(factory_production_order_acceptances) AS saved",
                    &[
                        &tenant,
                        &company,
                        &order_id,
                        &acceptance_id,
                        &action,
                        &revision,
                        &approved.map(|a| a.remaining_quantity.as_str()),
                        &approved.map(|a| a.unit_id),
                        &approved.map(|a| a.unit_code.as_str()),
                        &approved.map(|a| a.live_from),
                        &reason,
                        &approved.map(|a| a.evidence.as_str()),
                        &actor.kind,
                        &actor.id,
                        &actor.acting_for_user_id,
                    ],
                )
                .await?;
            let saved = Change {
                kind: "factory_production_order_acceptances".into(),
                id: row.get("id"),
                old: serde_json::json!({}),
                new: row.get("saved"),
            };
            let order =
                orders::set_acceptance(sql, tenant, order_id, approved.is_some(), revision).await?;
            Ok(((), vec![saved, order]))
        })
    })
    .await?;
    Ok(())
}

impl ProductionExecution {
    /// The acceptance in force on an order, or `None` when it has none.
    pub async fn get_order_acceptance(
        &self,
        db: &Db,
        scope: &Scope,
        company: i64,
        order_id: i64,
    ) -> Result<Option<OrderAcceptance>> {
        let client = self.read_client(db, scope, company).await?;
        let order = orders::get_order(&**client, scope, company, order_id).await?;
        current(&**client, scope, &order).await
    }

    /// Accept an imported order as local work in the caller's transaction, so
    /// the caller's own evidence saves with it. The order stays Created and
    /// moves no stock; it can then be released and started here. The boolean
    /// is false for an identical retry, which returns the original decision
    /// even if it was withdrawn since. The caller owns commit and rollback.
    pub async fn accept_imported_order_in(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        company: i64,
        order_id: i64,
        new: &NewAcceptance,
    ) -> Result<(OrderAcceptance, bool)> {
        authorize(tx, scope, company).await?;
        let key = acceptance_key(&new.acceptance_id)?;
        let reason = note("Reason", &new.reason)?;
        let evidence = note("Evidence", &new.evidence)?;
        let live_from = stored_instant(new.live_from)?;
        let typed =
            traveller::positive_quantity(tx.sql(), "Remaining quantity", &new.remaining_quantity)
                .await?;
        let remaining_quantity: String = tx
            .sql()
            .query_one("SELECT trim_scale($1::text::numeric)::text", &[&typed])
            .await?
            .get(0);
        let order = orders::lock_order(tx.sql(), scope, company, order_id).await?;
        if let Some(saved) = find(tx.sql(), scope, company, &key).await? {
            let identical = saved.order_id == order_id
                && saved.remaining_quantity == remaining_quantity
                && saved.unit_id == new.unit_id
                && saved.live_from == live_from
                && saved.reason == reason
                && saved.evidence == evidence;
            return if identical {
                Ok((saved, false))
            } else {
                Err(Error::RequestIdConflict)
            };
        }
        if order.origin != Source::Import {
            return Err(invalid(
                "Order",
                "was created here and needs no acceptance.",
            ));
        }
        if order.accepted {
            return Err(invalid("Order", "was already accepted for work here."));
        }
        if order.status != OrderStatus::Created {
            return Err(Error::InvalidOrderTransition);
        }
        if order.acceptance_revision != new.expected_revision {
            return Err(bilibi_database::Error::Conflict.into());
        }
        let unit = self
            .completer
            .inventory
            .get_unit_on(tx.sql(), scope, company, new.unit_id)
            .await?;
        if unit.retired {
            return Err(invalid("Unit", "must be active"));
        }
        record(
            tx,
            scope,
            &order,
            key.clone(),
            reason,
            Some(Approved {
                remaining_quantity,
                unit_id: unit.id,
                unit_code: unit.code,
                live_from,
                evidence,
            }),
        )
        .await?;
        let saved = find(tx.sql(), scope, company, &key)
            .await?
            .ok_or(bilibi_database::Error::Internal)?;
        Ok((saved, true))
    }

    /// Withdraw an acceptance before the order is released, in the caller's
    /// transaction. The order goes back to waiting for acceptance. The boolean
    /// is false for an identical retry. A released order cannot go back: its
    /// work may already have moved stock.
    pub async fn withdraw_order_acceptance_in(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        company: i64,
        order_id: i64,
        withdrawal: &AcceptanceWithdrawal,
    ) -> Result<(OrderAcceptance, bool)> {
        authorize(tx, scope, company).await?;
        let key = acceptance_key(&withdrawal.acceptance_id)?;
        let reason = note("Reason", &withdrawal.reason)?;
        let order = orders::lock_order(tx.sql(), scope, company, order_id).await?;
        let saved = find(tx.sql(), scope, company, &key)
            .await?
            .filter(|saved| saved.order_id == order_id)
            .ok_or_else(|| invalid("Acceptance ID", "was not found on this order."))?;
        if let Some(withdrawn) = &saved.withdrawal {
            return if withdrawn.reason == reason {
                Ok((saved, false))
            } else {
                Err(Error::RequestIdConflict)
            };
        }
        if order.status != OrderStatus::Created {
            return Err(invalid(
                "Order",
                "was already released, so its acceptance can't be withdrawn.",
            ));
        }
        if order.acceptance_revision != withdrawal.expected_revision {
            return Err(bilibi_database::Error::Conflict.into());
        }
        record(tx, scope, &order, key.clone(), reason, None).await?;
        let saved = find(tx.sql(), scope, company, &key)
            .await?
            .ok_or(bilibi_database::Error::Internal)?;
        Ok((saved, true))
    }
}
