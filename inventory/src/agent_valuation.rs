//! Agent operations for Weighted Average Date (WACD) inventory valuation,
//! inflow cost-basis settlements and monthly period closings. Pages invoke
//! the same safe-write contracts (`factory.inventory.cost_basis.record` and
//! `factory.inventory.closing.record`) through `PageContracts`.
use crate::{
    agent_operations::{
        company_schema, id_schema, integer, inventory, limit, limit_schema, location_json, object,
        one, optional, refuse, unit_json,
    },
    contributions::{CONFIGURATION_MANAGE, CONFIGURATION_VIEW},
    ClosePeriodRequest, ClosingLine, ClosingPreview, ClosingPreviewLine, CostBasisRequest,
    CostEntry, CostEntryFilter, CostEntryKind, Decimal, LocationValuation, MaterialValuation,
    MaterialValuationDetail, PeriodClosing, PeriodClosingSummary, PlannedCostAdjustment,
};
use bilibi_agent_api::{
    json::{Data, Output},
    optional_text_field, text_field, Channels, Definitions, Handler, Operation, OperationClient,
    OperationFuture, ReadHandler, WriteHandler, DEFINITIONS,
};
use bilibi_database::MutationTransaction;
use bilibi_module_registry::{Contribution, Provenance};
use bilibi_tenancy::Scope;
use serde_json::{json, Value};
use std::{
    str::FromStr,
    time::{SystemTime, UNIX_EPOCH},
};

type Refusal = bilibi_agent_api::Error;
type Outcome<T> = Result<T, Refusal>;

pub(crate) const COST_BASIS_CONTRACT: &str = "factory.inventory.cost_basis.record";
pub(crate) const CLOSING_RECORD_CONTRACT: &str = "factory.inventory.closing.record";

/// A timestamp as RFC 3339 UTC with microseconds, from the epoch by the
/// proleptic Gregorian calendar.
pub(crate) fn instant(at: SystemTime) -> String {
    let micros = match at.duration_since(UNIX_EPOCH) {
        Ok(after) => after.as_micros() as i64,
        Err(before) => -(before.duration().as_micros() as i64),
    };
    let seconds = micros.div_euclid(1_000_000);
    let (days, second) = (seconds.div_euclid(86_400), seconds.rem_euclid(86_400));
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = if shifted_month < 10 {
        shifted_month + 3
    } else {
        shifted_month - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:06}Z",
        second / 3600,
        second % 3600 / 60,
        second % 60,
        micros.rem_euclid(1_000_000)
    )
}

fn i32_field(input: &Value, field: &str) -> Outcome<i32> {
    input[field]
        .as_i64()
        .and_then(|v| i32::try_from(v).ok())
        .ok_or_else(|| bilibi_agent_api::invalid(field, "must be an integer"))
}

fn optional_i32(input: &Value, field: &str) -> Outcome<Option<i32>> {
    match &input[field] {
        Value::Null => Ok(None),
        _ => i32_field(input, field).map(Some),
    }
}

fn optional_decimal(input: &Value, field: &str) -> Outcome<Option<Decimal>> {
    match optional_text_field(input, field) {
        None => Ok(None),
        Some(raw) => Decimal::from_str(&raw)
            .map(Some)
            .map_err(|_| bilibi_agent_api::invalid(field, "must be a valid decimal string")),
    }
}

fn valuation_json(v: &MaterialValuation) -> Value {
    json!({
        "item_id": v.item_id,
        "company_id": v.company_id,
        "sku": v.sku,
        "title": v.title,
        "native_unit": unit_json(&v.native_unit),
        "currency_code": v.currency_code,
        "retired": v.retired,
        "on_hand_quantity": v.on_hand_quantity,
        "unit_cost": v.unit_cost,
        "total_value": v.total_value,
        "last_effective_date": v.last_effective_date,
    })
}

fn location_valuation_json(v: &LocationValuation) -> Value {
    json!({
        "location": location_json(&v.location),
        "on_hand_quantity": v.on_hand_quantity,
        "total_value": v.total_value,
    })
}

fn valuation_detail_json(d: &MaterialValuationDetail) -> Value {
    json!({
        "summary": valuation_json(&d.summary),
        "as_of_date": d.as_of_date,
        "timezone": d.timezone,
        "locations": d.locations.iter().map(location_valuation_json).collect::<Vec<_>>(),
    })
}

fn cost_entry_json(e: &CostEntry) -> Value {
    json!({
        "id": e.id,
        "company_id": e.company_id,
        "transaction_id": e.transaction_id,
        "transaction_entry_id": e.transaction_entry_id,
        "transaction_kind": e.transaction_kind,
        "closing_id": e.closing_id,
        "item_id": e.item_id,
        "sku": e.sku,
        "title": e.title,
        "location_id": e.location_id,
        "location_code": e.location_code,
        "native_unit": unit_json(&e.native_unit),
        "currency_code": e.currency_code,
        "entry_kind": e.entry_kind.name(),
        "cost_source": e.cost_source.name(),
        "effective_date": e.effective_date,
        "native_quantity": e.native_quantity,
        "unit_cost": e.unit_cost,
        "extended_cost": e.extended_cost,
        "request_id": e.request_id,
        "actor_type": e.actor_type,
        "actor_id": e.actor_id,
        "evidence": e.evidence,
        "reason": e.reason,
        "recorded_at": instant(e.recorded_at),
    })
}

fn preview_line_json(l: &ClosingPreviewLine) -> Value {
    json!({
        "item_id": l.item_id,
        "sku": l.sku,
        "title": l.title,
        "native_unit": unit_json(&l.native_unit),
        "currency_code": l.currency_code,
        "opening_quantity": l.opening_quantity,
        "opening_value": l.opening_value,
        "receipt_quantity": l.receipt_quantity,
        "receipt_value": l.receipt_value,
        "output_quantity": l.output_quantity,
        "output_value": l.output_value,
        "inflow_value": l.inflow_value,
        "issue_quantity": l.issue_quantity,
        "issue_value": l.issue_value,
        "prior_booked_value": l.prior_booked_value,
        "adjustment_value": l.adjustment_value,
        "closing_quantity": l.closing_quantity,
        "closing_value": l.closing_value,
        "closing_unit_cost": l.closing_unit_cost,
    })
}

fn planned_adjustment_json(a: &PlannedCostAdjustment) -> Value {
    json!({
        "transaction_id": a.transaction_id,
        "transaction_entry_id": a.transaction_entry_id,
        "item_id": a.item_id,
        "sku": a.sku,
        "location_id": a.location_id,
        "location_code": a.location_code,
        "effective_date": a.effective_date,
        "native_quantity": a.native_quantity,
        "native_unit_id": a.native_unit_id,
        "currency_code": a.currency_code,
        "booked_extended_cost": a.booked_extended_cost,
        "recalculated_unit_cost": a.recalculated_unit_cost,
        "recalculated_extended_cost": a.recalculated_extended_cost,
        "adjustment_extended_cost": a.adjustment_extended_cost,
    })
}

fn closing_preview_json(p: &ClosingPreview) -> Value {
    json!({
        "company_id": p.company_id,
        "period_year": p.period_year,
        "period_month": p.period_month,
        "period": p.period,
        "period_start": p.period_start,
        "period_end": p.period_end,
        "timezone": p.timezone,
        "preview_digest": p.preview_digest,
        "next_run_number": p.next_run_number,
        "supersedes_closing_id": p.supersedes_closing_id,
        "needs_recalculation": p.needs_recalculation,
        "already_current": p.already_current,
        "totals": p.totals,
        "lines": p.lines.iter().map(preview_line_json).collect::<Vec<_>>(),
        "adjustments": p.adjustments.iter().map(planned_adjustment_json).collect::<Vec<_>>(),
    })
}

fn refuse_closing(error: crate::Error) -> Refusal {
    match error {
        crate::Error::ClosingPreviewChanged(fresh) => {
            Refusal::InvalidInput(std::collections::BTreeMap::from([
                (
                    "preview_digest".into(),
                    vec![format!(
                        "closing figures for {} changed since review (new preview_digest: {}); review the fresh preview before confirming",
                        fresh.period, fresh.preview_digest
                    )],
                ),
                (
                    "fresh_preview".into(),
                    vec![closing_preview_json(&fresh).to_string()],
                ),
            ]))
        }
        other => refuse(other),
    }
}

fn closing_summary_json(s: &PeriodClosingSummary) -> Value {
    json!({
        "id": s.id,
        "company_id": s.company_id,
        "period_year": s.period_year,
        "period_month": s.period_month,
        "period": s.period,
        "period_start": s.period_start,
        "period_end": s.period_end,
        "run_number": s.run_number,
        "supersedes_closing_id": s.supersedes_closing_id,
        "superseded_by_closing_id": s.superseded_by_closing_id,
        "needs_recalculation": s.needs_recalculation,
        "request_id": s.request_id,
        "timezone": s.timezone,
        "actor_type": s.actor_type,
        "actor_id": s.actor_id,
        "note": s.note,
        "recorded_at": instant(s.recorded_at),
        "line_count": s.line_count,
        "adjustment_count": s.adjustment_count,
        "totals": s.totals,
    })
}

fn closing_line_json(l: &ClosingLine) -> Value {
    let mut base = preview_line_json(&l.line);
    if let Some(obj) = base.as_object_mut() {
        obj.insert("id".into(), json!(l.id));
        obj.insert("closing_id".into(), json!(l.closing_id));
    }
    base
}

fn closing_json(c: &PeriodClosing) -> Value {
    json!({
        "summary": closing_summary_json(&c.summary),
        "lines": c.lines.iter().map(closing_line_json).collect::<Vec<_>>(),
        "adjustments": c.adjustments.iter().map(cost_entry_json).collect::<Vec<_>>(),
    })
}

enum ValuationRead {
    ValuationList,
    ValuationGet,
    CostEntries,
    ClosingPreview,
    ClosingList,
    ClosingGet,
}

impl ReadHandler for ValuationRead {
    fn owner(&self) -> &'static str {
        "factory/inventory"
    }

    fn call<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let inv = inventory()?;
            let conn = client.sql_client().await?;
            let company = integer(input, "company_id")?;
            let as_of = optional_text_field(input, "as_of");
            let value = match self {
                Self::ValuationList => Value::Array(
                    inv.list_material_valuations_on(
                        conn,
                        scope,
                        company,
                        as_of.as_deref(),
                        limit(input)?,
                    )
                    .await
                    .map_err(refuse)?
                    .iter()
                    .map(valuation_json)
                    .collect(),
                ),
                Self::ValuationGet => valuation_detail_json(
                    &inv.get_material_valuation_on(
                        conn,
                        scope,
                        company,
                        integer(input, "item_id")?,
                        as_of.as_deref(),
                    )
                    .await
                    .map_err(refuse)?,
                ),
                Self::CostEntries => {
                    let entry_kind = match optional_text_field(input, "entry_kind") {
                        None => None,
                        Some(raw) => Some(CostEntryKind::parse(&raw).ok_or_else(|| {
                            bilibi_agent_api::invalid(
                                "entry_kind",
                                "must be posting, cost_basis, revaluation or period_adjustment",
                            )
                        })?),
                    };
                    let filter = CostEntryFilter {
                        item_id: optional(input, "item_id")?,
                        transaction_id: optional(input, "transaction_id")?,
                        closing_id: optional(input, "closing_id")?,
                        entry_kind,
                        from_date: optional_text_field(input, "from_date"),
                        to_date: optional_text_field(input, "to_date"),
                        limit: limit(input)?,
                    };
                    Value::Array(
                        inv.list_cost_entries_on(conn, scope, company, &filter)
                            .await
                            .map_err(refuse)?
                            .iter()
                            .map(cost_entry_json)
                            .collect(),
                    )
                }
                Self::ClosingPreview => closing_preview_json(
                    &inv.preview_period_closing_on(
                        conn,
                        scope,
                        company,
                        i32_field(input, "period_year")?,
                        i32_field(input, "period_month")?,
                    )
                    .await
                    .map_err(refuse)?,
                ),
                Self::ClosingList => Value::Array(
                    inv.list_period_closings_on(
                        conn,
                        scope,
                        company,
                        optional_i32(input, "period_year")?,
                        optional_i32(input, "period_month")?,
                        limit(input)?,
                    )
                    .await
                    .map_err(refuse)?
                    .iter()
                    .map(closing_summary_json)
                    .collect(),
                ),
                Self::ClosingGet => closing_json(
                    &inv.get_period_closing_on(conn, scope, company, integer(input, "closing_id")?)
                        .await
                        .map_err(refuse)?,
                ),
            };
            Ok(Output::Data(Data::from(value)))
        })
    }
}

fn parse_cost_basis(input: &Value) -> Outcome<CostBasisRequest> {
    Ok(CostBasisRequest {
        request_id: text_field(input, "request_id"),
        transaction_entry_id: integer(input, "transaction_entry_id")?,
        unit_cost: optional_decimal(input, "unit_cost")?,
        extended_cost: optional_decimal(input, "extended_cost")?,
        evidence: text_field(input, "evidence"),
        reason: optional_text_field(input, "reason"),
    })
}

fn parse_close_period(input: &Value) -> Outcome<ClosePeriodRequest> {
    Ok(ClosePeriodRequest {
        request_id: text_field(input, "request_id"),
        period_year: i32_field(input, "period_year")?,
        period_month: i32_field(input, "period_month")?,
        preview_digest: text_field(input, "preview_digest"),
        note: optional_text_field(input, "note"),
    })
}

enum ValuationWrite {
    CostBasisRecord,
    ClosingRecord,
}

impl WriteHandler for ValuationWrite {
    fn owner(&self) -> &'static str {
        "factory/inventory"
    }

    fn preview<'a>(
        &'a self,
        _client: &'a dyn OperationClient,
        _scope: &'a Scope,
        _input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async { Err(bilibi_agent_api::Error::ChannelNotAllowed) })
    }

    fn simulates_preview(&self) -> bool {
        true
    }

    fn simulate_preview<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let inv = inventory()?;
            let company = integer(input, "company_id")?;
            let tenant = scope.tenant();
            let value = match self {
                Self::CostBasisRecord => {
                    let request = parse_cost_basis(input)?;
                    let replay = tx
                        .sql()
                        .query_opt(
                            "SELECT 1 FROM factory_inventory_cost_entries WHERE tenant_id=$1 AND company_id=$2 AND request_id=$3",
                            &[&tenant, &company, &request.request_id],
                        )
                        .await
                        .map_err(|e| refuse(e.into()))?
                        .is_some();
                    let saved = inv
                        .record_cost_basis_on(tx, scope, company, &request)
                        .await
                        .map_err(refuse)?;
                    let after = crate::valuation::get_valuation_authorized(
                        tx.sql(),
                        &inv.settings,
                        scope,
                        company,
                        saved.item_id,
                        None,
                    )
                    .await
                    .map_err(refuse)?;
                    json!({
                        "summary": format!(
                            "Settle cost basis on entry #{} ({}) to {} {} per {} (delta {} {})",
                            saved.transaction_entry_id,
                            saved.sku,
                            saved.unit_cost,
                            saved.currency_code,
                            saved.native_unit.code,
                            saved.extended_cost,
                            saved.currency_code,
                        ),
                        "request_id": request.request_id,
                        "replay": replay,
                        "transaction_entry_id": saved.transaction_entry_id,
                        "item_id": saved.item_id,
                        "sku": saved.sku,
                        "effective_date": saved.effective_date,
                        "currency_code": saved.currency_code,
                        "unit_cost": saved.unit_cost,
                        "extended_cost_delta": saved.extended_cost,
                        "valuation_after": valuation_json(&after.summary),
                    })
                }
                Self::ClosingRecord => {
                    let request = parse_close_period(input)?;
                    let replay = tx
                        .sql()
                        .query_opt(
                            "SELECT 1 FROM factory_inventory_closings WHERE tenant_id=$1 AND company_id=$2 AND request_id=$3",
                            &[&tenant, &company, &request.request_id],
                        )
                        .await
                        .map_err(|e| refuse(e.into()))?
                        .is_some();
                    let closed = inv
                        .close_period_on(tx, scope, company, &request)
                        .await
                        .map_err(refuse_closing)?;
                    json!({
                        "summary": format!(
                            "Record period closing {} run {} ({} material line(s), {} adjustment(s))",
                            closed.summary.period,
                            closed.summary.run_number,
                            closed.summary.line_count,
                            closed.summary.adjustment_count,
                        ),
                        "request_id": request.request_id,
                        "preview_digest": request.preview_digest,
                        "replay": replay,
                        "period": closed.summary.period,
                        "period_start": closed.summary.period_start,
                        "period_end": closed.summary.period_end,
                        "timezone": closed.summary.timezone,
                        "run_number": closed.summary.run_number,
                        "supersedes_closing_id": closed.summary.supersedes_closing_id,
                        "line_count": closed.summary.line_count,
                        "adjustment_count": closed.summary.adjustment_count,
                        "totals": closed.summary.totals,
                        "lines": closed.lines.iter().map(|l| preview_line_json(&l.line)).collect::<Vec<_>>(),
                    })
                }
            };
            Ok(value.into())
        })
    }

    fn commit<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let inv = inventory()?;
            let company = integer(input, "company_id")?;
            let value = match self {
                Self::CostBasisRecord => cost_entry_json(
                    &inv.record_cost_basis_on(tx, scope, company, &parse_cost_basis(input)?)
                        .await
                        .map_err(refuse)?,
                ),
                Self::ClosingRecord => closing_json(
                    &inv.close_period_on(tx, scope, company, &parse_close_period(input)?)
                        .await
                        .map_err(refuse_closing)?,
                ),
            };
            Ok(Output::Data(Data::from(value)))
        })
    }
}

fn valuation_list_schema() -> Value {
    object(
        &["company_id"],
        json!({
            "company_id": company_schema(),
            "as_of": {"type": "string", "format": "date", "nullable": true, "description": "Optional YYYY-MM-DD cut-off date in the company timezone."},
            "limit": limit_schema(),
        }),
    )
}

fn valuation_get_schema() -> Value {
    object(
        &["company_id", "item_id"],
        json!({
            "company_id": company_schema(),
            "item_id": id_schema(),
            "as_of": {"type": "string", "format": "date", "nullable": true, "description": "Optional YYYY-MM-DD cut-off date in the company timezone."},
        }),
    )
}

fn cost_entries_schema() -> Value {
    object(
        &["company_id"],
        json!({
            "company_id": company_schema(),
            "item_id": {"type": "integer", "minimum": 1, "nullable": true},
            "transaction_id": {"type": "integer", "minimum": 1, "nullable": true},
            "closing_id": {"type": "integer", "minimum": 1, "nullable": true},
            "entry_kind": {"type": "string", "enum": ["posting", "cost_basis", "revaluation", "period_adjustment"], "nullable": true},
            "from_date": {"type": "string", "format": "date", "nullable": true},
            "to_date": {"type": "string", "format": "date", "nullable": true},
            "limit": limit_schema(),
        }),
    )
}

fn cost_basis_schema() -> Value {
    object(
        &[
            "company_id",
            "request_id",
            "transaction_entry_id",
            "evidence",
        ],
        json!({
            "company_id": company_schema(),
            "request_id": {"type": "string", "maxLength": 255, "description": "Unique in the company; identical retries return the original cost entry."},
            "transaction_entry_id": {"type": "integer", "minimum": 1, "description": "The receipt or output stock entry whose inflow cost basis is settled."},
            "unit_cost": {"type": "string", "maxLength": 40, "x-bilibi-money": true, "nullable": true, "description": "Non-negative settled unit cost per native unit in the currency of the item (provide either unit_cost or extended_cost, never both)."},
            "extended_cost": {"type": "string", "maxLength": 40, "x-bilibi-money": true, "nullable": true, "description": "Non-negative settled total inflow cost in the currency of the item (provide either unit_cost or extended_cost, never both)."},
            "evidence": {"type": "string", "maxLength": 10000, "description": "Supplier invoice, freight bill or batch cost sheet reference."},
            "reason": {"type": "string", "maxLength": 10000, "nullable": true, "description": "Required when the entry falls in an already closed period."},
        }),
    )
}

fn closing_preview_schema() -> Value {
    object(
        &["company_id", "period_year", "period_month"],
        json!({
            "company_id": company_schema(),
            "period_year": {"type": "integer", "minimum": 1970, "maximum": 9999},
            "period_month": {"type": "integer", "minimum": 1, "maximum": 12},
        }),
    )
}

fn closing_record_schema() -> Value {
    object(
        &[
            "company_id",
            "request_id",
            "period_year",
            "period_month",
            "preview_digest",
        ],
        json!({
            "company_id": company_schema(),
            "request_id": {"type": "string", "maxLength": 255, "description": "Unique in the company; identical retries return the original closing run."},
            "period_year": {"type": "integer", "minimum": 1970, "maximum": 9999},
            "period_month": {"type": "integer", "minimum": 1, "maximum": 12},
            "preview_digest": {"type": "string", "maxLength": 128, "description": "SHA-256 preview_digest from factory.inventory.closing.preview covering the reviewed figures; commit recomputes under material locks and rejects with fresh_preview if anything changed."},
            "note": {"type": "string", "maxLength": 10000, "nullable": true, "description": "Closing note; required when recalculating an already closed period."},
        }),
    )
}

fn closing_list_schema() -> Value {
    object(
        &["company_id"],
        json!({
            "company_id": company_schema(),
            "period_year": {"type": "integer", "minimum": 1970, "maximum": 9999, "nullable": true},
            "period_month": {"type": "integer", "minimum": 1, "maximum": 12, "nullable": true},
            "limit": limit_schema(),
        }),
    )
}

fn closing_get_schema() -> Value {
    object(
        &["company_id", "closing_id"],
        json!({
            "company_id": company_schema(),
            "closing_id": id_schema(),
        }),
    )
}

fn valuations_output() -> Value {
    json!({"type": "array", "description": "Stocked materials with WACD unit cost and total value as exact decimal strings."})
}
fn valuation_detail_output() -> Value {
    one("Company-wide WACD valuation for a material and non-zero balances by location.")
}
fn cost_entries_output() -> Value {
    json!({"type": "array", "description": "Append-only cost ledger entries (posting, cost_basis, revaluation and closing_adjustment), newest first."})
}
fn cost_entry_output() -> Value {
    one("The recorded append-only cost ledger entry.")
}
fn closing_preview_output() -> Value {
    one("Deterministic WACD monthly closing preview: per-material opening, receipts, outputs, issues, prior booked value, period adjustment and closing valuation.")
}
fn closing_list_output() -> Value {
    json!({"type": "array", "description": "Recorded monthly inventory closing runs, newest period and run first."})
}
fn closing_output() -> Value {
    one("An immutable monthly inventory closing run with material summary lines and posted period_adjustment cost entries.")
}

macro_rules! read {
    ($key:literal, $title:literal, $summary:literal, [$($keyword:literal),*], $input:ident, $output:ident, $handler:expr) => {
        Operation { key:$key, title:$title, summary:$summary, keywords:&[$($keyword),*], capability:CONFIGURATION_VIEW, input:$input, output:$output, handler:Handler::Read(&$handler), channels:Channels::Every, step_up:&[] }
    };
}
macro_rules! write {
    ($key:literal, $title:literal, $summary:literal, [$($keyword:literal),*], $input:ident, $output:ident, $handler:expr) => {
        Operation { key:$key, title:$title, summary:$summary, keywords:&[$($keyword),*], capability:CONFIGURATION_MANAGE, input:$input, output:$output, handler:Handler::SafeWrite(&$handler), channels:Channels::Every, step_up:&[] }
    };
}

inventory::submit! { Contribution::new(DEFINITIONS, "factory/inventory.valuation", Provenance { module: "factory/inventory", source: file!(), line: line!() }, &Definitions {
    operations: &[
        read!("factory.inventory.valuation.list", "List material valuations", "List stocked materials with Weighted Average Date (WACD) unit cost, on-hand quantity and total value.", ["valuation", "cost", "wacd", "average", "stock", "value", "inventory"], valuation_list_schema, valuations_output, ValuationRead::ValuationList),
        read!("factory.inventory.valuation.get", "Read material valuation", "Read Weighted Average Date (WACD) unit cost, total value and per-location valuation breakdown for one material.", ["valuation", "cost", "wacd", "location", "material"], valuation_get_schema, valuation_detail_output, ValuationRead::ValuationGet),
        read!("factory.inventory.valuation.entries", "List cost ledger entries", "List append-only cost ledger entries (operational postings, cost-basis settlements and period adjustments).", ["valuation", "cost", "ledger", "entries", "adjustment", "wacd"], cost_entries_schema, cost_entries_output, ValuationRead::CostEntries),
        read!("factory.inventory.closing.preview", "Preview a monthly inventory closing", "Calculate the deterministic WACD monthly closing and recalculation preview for a completed calendar month without writing.", ["closing", "recalculation", "preview", "month", "period", "wacd", "valuation"], closing_preview_schema, closing_preview_output, ValuationRead::ClosingPreview),
        read!("factory.inventory.closing.list", "List monthly inventory closings", "List immutable monthly inventory closing runs, including recalculation status and currency totals.", ["closing", "period", "month", "recalculation", "valuation"], closing_list_schema, closing_list_output, ValuationRead::ClosingList),
        read!("factory.inventory.closing.get", "Read a monthly inventory closing", "Read one immutable monthly inventory closing run with material summary lines and posted period adjustments.", ["closing", "period", "adjustment", "valuation"], closing_get_schema, closing_output, ValuationRead::ClosingGet),
        write!("factory.inventory.cost_basis.record", "Settle a receipt or output cost basis", "Append a settled inflow cost basis to a receipt or production output stock entry without mutating earlier rows.", ["valuation", "cost", "basis", "landed", "invoice", "receipt", "output"], cost_basis_schema, cost_entry_output, ValuationWrite::CostBasisRecord),
        write!("factory.inventory.closing.record", "Record a monthly inventory closing", "Close or recalculate monthly WACD inventory valuation for a completed calendar month, posting append-only period cost adjustments and an immutable closing run.", ["closing", "recalculate", "month", "period", "wacd", "valuation", "adjustment"], closing_record_schema, closing_output, ValuationWrite::ClosingRecord),
    ],
    guides: &[],
}) }
