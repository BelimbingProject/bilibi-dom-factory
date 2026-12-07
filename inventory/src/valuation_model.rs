//! Public read and write types for Weighted Average Date (WACD) inventory
//! valuation and append-only monthly period closings. Quantities, unit costs
//! and extended values in read models are exact PostgreSQL decimal strings so
//! 36-digit ledger quantities and 48-digit values never lose precision.
use crate::{Decimal, Location, Unit};
use serde::{Deserialize, Serialize};
use std::time::SystemTime;

/// What recorded a row in the append-only cost ledger.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CostEntryKind {
    Posting,
    CostBasis,
    Revaluation,
    PeriodAdjustment,
    LandedCost,
}

impl CostEntryKind {
    pub fn name(self) -> &'static str {
        match self {
            Self::Posting => "posting",
            Self::CostBasis => "cost_basis",
            Self::Revaluation => "revaluation",
            Self::PeriodAdjustment => "period_adjustment",
            Self::LandedCost => "landed_cost",
        }
    }

    pub(crate) fn parse(value: &str) -> Option<Self> {
        match value {
            "posting" => Some(Self::Posting),
            "cost_basis" => Some(Self::CostBasis),
            "revaluation" => Some(Self::Revaluation),
            "period_adjustment" => Some(Self::PeriodAdjustment),
            "landed_cost" => Some(Self::LandedCost),
            _ => None,
        }
    }
}

/// How a cost entry's unit cost and extended cost were determined.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CostSource {
    Explicit,
    DerivedTransform,
    WacdIssue,
    Transfer,
    PeriodRecalculation,
    LandedCost,
}

impl CostSource {
    pub fn name(self) -> &'static str {
        match self {
            Self::Explicit => "explicit",
            Self::DerivedTransform => "derived_transform",
            Self::WacdIssue => "wacd_issue",
            Self::Transfer => "transfer",
            Self::PeriodRecalculation => "period_recalculation",
            Self::LandedCost => "landed_cost",
        }
    }

    pub(crate) fn parse(value: &str) -> Option<Self> {
        match value {
            "explicit" => Some(Self::Explicit),
            "derived_transform" => Some(Self::DerivedTransform),
            "wacd_issue" => Some(Self::WacdIssue),
            "transfer" => Some(Self::Transfer),
            "period_recalculation" => Some(Self::PeriodRecalculation),
            "landed_cost" => Some(Self::LandedCost),
            _ => None,
        }
    }
}

/// One immutable row in `factory_inventory_cost_entries`.
#[derive(Clone, Debug)]
pub struct CostEntry {
    pub id: i64,
    pub company_id: i64,
    pub transaction_id: i64,
    pub transaction_entry_id: i64,
    pub transaction_kind: String,
    pub closing_id: Option<i64>,
    pub item_id: i64,
    pub sku: String,
    pub title: String,
    pub location_id: i64,
    pub location_code: String,
    pub native_unit: Unit,
    pub currency_code: String,
    pub entry_kind: CostEntryKind,
    pub cost_source: CostSource,
    pub effective_date: String,
    pub native_quantity: String,
    pub unit_cost: String,
    pub extended_cost: String,
    pub request_id: Option<String>,
    pub actor_type: String,
    pub actor_id: i64,
    pub evidence: Option<String>,
    pub reason: Option<String>,
    pub recorded_at: SystemTime,
}

/// Optional filters for [`crate::Inventory::list_cost_entries`].
#[derive(Clone, Debug, Default)]
pub struct CostEntryFilter {
    pub item_id: Option<i64>,
    pub transaction_id: Option<i64>,
    pub closing_id: Option<i64>,
    pub entry_kind: Option<CostEntryKind>,
    pub from_date: Option<String>,
    pub to_date: Option<String>,
    pub limit: Option<i64>,
}

/// One stocked material's company-wide WACD valuation summary.
#[derive(Clone, Debug)]
pub struct MaterialValuation {
    pub item_id: i64,
    pub company_id: i64,
    pub sku: String,
    pub title: String,
    pub native_unit: Unit,
    pub currency_code: String,
    pub retired: bool,
    pub on_hand_quantity: String,
    pub unit_cost: String,
    pub total_value: String,
    pub last_effective_date: Option<String>,
}

/// One stock location's on-hand quantity and WACD valuation share for a material.
#[derive(Clone, Debug)]
pub struct LocationValuation {
    pub location: Location,
    pub on_hand_quantity: String,
    pub total_value: String,
}

/// A material's company-wide WACD valuation and its per-location breakdown.
#[derive(Clone, Debug)]
pub struct MaterialValuationDetail {
    pub summary: MaterialValuation,
    pub as_of_date: Option<String>,
    pub timezone: String,
    pub locations: Vec<LocationValuation>,
}

/// Settles or revises the inflow cost basis of a receipt, production output or
/// transform output stock entry without mutating earlier observations.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct CostBasisRequest {
    pub request_id: String,
    pub transaction_entry_id: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit_cost: Option<Decimal>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extended_cost: Option<Decimal>,
    pub evidence: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Closes or recalculates one calendar month's inventory valuation.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ClosePeriodRequest {
    pub request_id: String,
    pub period_year: i32,
    pub period_month: i32,
    pub preview_digest: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// Per-material valuation figures for one monthly closing preview or run.
#[derive(Clone, Debug)]
pub struct ClosingPreviewLine {
    pub item_id: i64,
    pub sku: String,
    pub title: String,
    pub native_unit: Unit,
    pub currency_code: String,
    pub opening_quantity: String,
    pub opening_value: String,
    pub receipt_quantity: String,
    pub receipt_value: String,
    pub output_quantity: String,
    pub output_value: String,
    pub inflow_value: String,
    pub issue_quantity: String,
    pub issue_value: String,
    pub prior_booked_value: String,
    pub adjustment_value: String,
    pub closing_quantity: String,
    pub closing_value: String,
    pub closing_unit_cost: String,
}

/// One stock entry's WACD recalculation delta in a monthly closing preview.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PlannedCostAdjustment {
    pub transaction_id: i64,
    pub transaction_entry_id: i64,
    pub item_id: i64,
    pub sku: String,
    pub location_id: i64,
    pub location_code: String,
    pub effective_date: String,
    pub native_quantity: String,
    pub native_unit_id: i64,
    pub currency_code: String,
    pub booked_extended_cost: String,
    pub recalculated_unit_cost: String,
    pub recalculated_extended_cost: String,
    pub adjustment_extended_cost: String,
}

/// Deterministic dry-run preview of a monthly inventory closing or
/// recalculation.
#[derive(Clone, Debug)]
pub struct ClosingPreview {
    pub company_id: i64,
    pub period_year: i32,
    pub period_month: i32,
    pub period: String,
    pub period_start: String,
    pub period_end: String,
    pub timezone: String,
    pub preview_digest: String,
    pub next_run_number: i32,
    pub supersedes_closing_id: Option<i64>,
    pub needs_recalculation: bool,
    pub already_current: bool,
    pub totals: Vec<CurrencyClosingTotal>,
    pub lines: Vec<ClosingPreviewLine>,
    pub adjustments: Vec<PlannedCostAdjustment>,
    pub open_revaluations: Vec<PlannedCostAdjustment>,
}

/// Aggregate closing values in one currency across a closing run's lines.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CurrencyClosingTotal {
    pub currency_code: String,
    pub opening_value: String,
    pub adjustment_value: String,
    pub closing_value: String,
}

/// Header summary of one recorded monthly closing run.
#[derive(Clone, Debug)]
pub struct PeriodClosingSummary {
    pub id: i64,
    pub company_id: i64,
    pub period_year: i32,
    pub period_month: i32,
    pub period: String,
    pub period_start: String,
    pub period_end: String,
    pub run_number: i32,
    pub supersedes_closing_id: Option<i64>,
    pub superseded_by_closing_id: Option<i64>,
    pub needs_recalculation: bool,
    pub request_id: String,
    pub timezone: String,
    pub actor_type: String,
    pub actor_id: i64,
    pub note: Option<String>,
    pub recorded_at: SystemTime,
    pub line_count: i64,
    pub adjustment_count: i64,
    pub totals: Vec<CurrencyClosingTotal>,
}

/// One persisted material summary line of a recorded monthly closing run.
#[derive(Clone, Debug)]
pub struct ClosingLine {
    pub id: i64,
    pub closing_id: i64,
    pub line: ClosingPreviewLine,
}

/// Full immutable record of one monthly closing run, its material lines and
/// the append-only `period_adjustment` cost entries it posted.
#[derive(Clone, Debug)]
pub struct PeriodClosing {
    pub summary: PeriodClosingSummary,
    pub lines: Vec<ClosingLine>,
    pub adjustments: Vec<CostEntry>,
}
