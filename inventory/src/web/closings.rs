//! `/factory/closings` state, default period resolution, query parameters,
//! data loading and live events (`commit_closing` invokes
//! `factory.inventory.closing.record` via `PageContracts`). Rendering lives in
//! `closings_view.rs`.
use super::{
    event, grid,
    valuation_shared::{contract_call, display_context, next_request_id, ModalErrors},
    Ctx, Notice, ROWS,
};
use crate::{
    agent_valuation::CLOSING_RECORD_CONTRACT, ClosingPreview, CostEntryFilter,
    CurrencyClosingTotal, Error as InventoryError, PeriodClosing, PeriodClosingSummary,
};
use bilibi_database::{Db, Error, Result};
use bilibi_datetime::DisplayContext;
use bilibi_ui::{
    list_state::{InvalidPageSize, FILTERS_FORM},
    params, BuiltinColumn, ColumnType, ListColumns, ListSpec, ListState,
};
use serde_json::{Map, Value};
use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, LazyLock},
};

pub(super) const DESCRIPTION: &str =
    "Preview completed monthly stock valuation and record period closings or recalculations.";

pub(super) const PAGE_SIZES: [u64; 3] = [25, 50, 100];
pub(super) const CLOSING_FIELDS: &[(&str, &str, &str)] =
    &[("note", "closing_note", "Closing note")];
pub(super) const MONTHS: [(&str, &str); 12] = [
    ("January", "1"),
    ("February", "2"),
    ("March", "3"),
    ("April", "4"),
    ("May", "5"),
    ("June", "6"),
    ("July", "7"),
    ("August", "8"),
    ("September", "9"),
    ("October", "10"),
    ("November", "11"),
    ("December", "12"),
];

static SPEC: LazyLock<Arc<ListSpec>> = LazyLock::new(|| {
    ListSpec {
        sortable: BTreeMap::new(),
        page_sizes: PAGE_SIZES.to_vec(),
        default_page_size: 25,
        page_size_param: "per_page".into(),
        invalid_page_size: InvalidPageSize::Default,
        filters: BTreeMap::new(),
        omit_blank: vec!["search".into()],
        omit_defaults: true,
        ..ListSpec::default()
    }
    .shared()
    .expect("closings list spec")
});

#[derive(Clone, Debug)]
pub(super) enum PriorBlock {
    Open(String),
    NeedsRecalculation(String),
    NotEnded,
}

#[derive(Clone, Debug)]
pub(super) struct CloseModalDraft {
    pub(super) request_id: String,
    pub(super) period_year: i32,
    pub(super) period_month: i32,
    pub(super) preview_digest: String,
    pub(super) next_run_number: i32,
    pub(super) timezone: String,
    pub(super) line_count: usize,
    pub(super) adjustment_count: usize,
    pub(super) totals: Vec<CurrencyClosingTotal>,
    pub(super) note: String,
    pub(super) errors: ModalErrors,
}

pub(super) struct Closings {
    pub(super) notice: Notice,
    pub(super) list: ListState,
    pub(super) period_year: i32,
    pub(super) period_month: i32,
    pub(super) explicit_period: bool,
    pub(super) selected_closing_id: Option<i64>,
    pub(super) preview: Option<ClosingPreview>,
    pub(super) prior_block: Option<PriorBlock>,
    pub(super) runs: Vec<PeriodClosingSummary>,
    pub(super) inspected: Option<PeriodClosing>,
    pub(super) modal: Option<CloseModalDraft>,
    pub(super) preview_columns: ListColumns,
    pub(super) planned_adj_columns: ListColumns,
    pub(super) runs_columns: ListColumns,
    pub(super) run_lines_columns: ListColumns,
    pub(super) run_adj_columns: ListColumns,
}

fn decimal_col(id: &str, label: &str) -> BuiltinColumn {
    let mut col = BuiltinColumn::new(id, label).right();
    col.kind = ColumnType::Decimal;
    col
}

fn int_col(id: &str, label: &str) -> BuiltinColumn {
    let mut col = BuiltinColumn::new(id, label).right();
    col.kind = ColumnType::Integer;
    col
}

fn date_col(id: &str, label: &str) -> BuiltinColumn {
    let mut col = BuiltinColumn::new(id, label);
    col.kind = ColumnType::Date;
    col
}

fn datetime_col(id: &str, label: &str) -> BuiltinColumn {
    let mut col = BuiltinColumn::new(id, label);
    col.kind = ColumnType::Datetime;
    col
}

fn line_builtin_columns() -> Vec<BuiltinColumn> {
    vec![
        BuiltinColumn::new("sku", "SKU"),
        BuiltinColumn::new("title", "Material"),
        decimal_col("opening", "Opening value"),
        decimal_col("inflows", "Receipts and outputs"),
        decimal_col("issues", "Issues"),
        decimal_col("adjustment", "WACD adjustment"),
        decimal_col("closing_qty", "Closing on hand"),
        decimal_col("closing_unit_cost", "Closing unit cost"),
        decimal_col("closing_value", "Closing value"),
    ]
}

fn next_year_month(year: i32, month: i32) -> (i32, i32) {
    if month >= 12 {
        (year + 1, 1)
    } else {
        (year, month + 1)
    }
}

fn prev_year_month(year: i32, month: i32) -> (i32, i32) {
    if month <= 1 {
        (year - 1, 12)
    } else {
        (year, month - 1)
    }
}

fn parse_period_str(period: &str) -> Option<(i32, i32)> {
    let (y, m) = period.split_once('-')?;
    let year = y
        .parse::<i32>()
        .ok()
        .filter(|v| (1970..=9999).contains(v))?;
    let month = m.parse::<i32>().ok().filter(|v| (1..=12).contains(v))?;
    Some((year, month))
}

pub(super) fn current_year_month(display: &DisplayContext) -> (i32, i32) {
    let tz = jiff::tz::TimeZone::get(&display.timezone).unwrap_or(jiff::tz::TimeZone::UTC);
    let zoned = jiff::Timestamp::now().to_zoned(tz);
    (i32::from(zoned.year()), i32::from(zoned.month()))
}

pub(super) fn latest_completed_year_month(display: &DisplayContext) -> (i32, i32) {
    let (year, month) = current_year_month(display);
    prev_year_month(year, month)
}

impl Closings {
    pub(super) async fn open(
        db: &Db,
        ctx: &Ctx<'_>,
        query: &HashMap<String, String>,
    ) -> Result<Self> {
        let display = display_context(ctx.pages, db, ctx.scope).await?;
        let fallback = latest_completed_year_month(&display);
        let parsed_year = query
            .get("year")
            .and_then(|s| s.parse::<i32>().ok())
            .filter(|y| (1970..=9999).contains(y));
        let parsed_month = query
            .get("month")
            .and_then(|s| s.parse::<i32>().ok())
            .filter(|m| (1..=12).contains(m));
        let explicit_period = parsed_year.is_some() && parsed_month.is_some();
        let (period_year, period_month) = match (parsed_year, parsed_month) {
            (Some(y), Some(m)) => (y, m),
            _ => fallback,
        };
        let selected_closing_id = params::positive_id(query.get("closing").map(String::as_str));

        let mut page = Self {
            notice: Notice::default(),
            list: ListState::parse(query, SPEC.clone()).map_err(|_| Error::Internal)?,
            period_year,
            period_month,
            explicit_period,
            selected_closing_id,
            preview: None,
            prior_block: None,
            runs: Vec::new(),
            inspected: None,
            modal: None,
            preview_columns: ListColumns::mount("closing-preview-lines", line_builtin_columns())
                .map_err(|_| Error::Internal)?,
            planned_adj_columns: ListColumns::mount(
                "closing-planned-adjustments",
                vec![
                    date_col("effective_date", "Effective date"),
                    BuiltinColumn::new("sku", "SKU"),
                    BuiltinColumn::new("location", "Location"),
                    BuiltinColumn::new("entry", "Stock entry"),
                    decimal_col("booked", "Booked cost"),
                    decimal_col("recalculated", "Recalculated cost"),
                    decimal_col("delta", "Adjustment delta"),
                ],
            )
            .map_err(|_| Error::Internal)?,
            runs_columns: ListColumns::mount(
                "closing-runs",
                vec![
                    BuiltinColumn::new("period", "Period"),
                    int_col("run", "Run"),
                    BuiltinColumn::new("status", "Status"),
                    int_col("lines", "Materials"),
                    int_col("adjustments", "Adjustments"),
                    decimal_col("closing_totals", "Closing total"),
                    datetime_col("recorded_at", "Recorded"),
                ],
            )
            .map_err(|_| Error::Internal)?,
            run_lines_columns: ListColumns::mount("closing-run-lines", line_builtin_columns())
                .map_err(|_| Error::Internal)?,
            run_adj_columns: ListColumns::mount(
                "closing-run-adjustments",
                vec![
                    date_col("effective_date", "Effective date"),
                    BuiltinColumn::new("sku", "SKU"),
                    BuiltinColumn::new("location", "Location"),
                    BuiltinColumn::new("entry", "Stock entry"),
                    decimal_col("unit_cost", "Recalculated unit cost"),
                    decimal_col("delta", "Posted delta"),
                ],
            )
            .map_err(|_| Error::Internal)?,
        };
        page.load(db, ctx).await?;
        Ok(page)
    }

    pub(super) fn query(&self) -> HashMap<String, String> {
        let mut q = self.list.to_params();
        if self.explicit_period {
            q.insert("year".into(), self.period_year.to_string());
            q.insert("month".into(), self.period_month.to_string());
        }
        if let Some(id) = self.selected_closing_id {
            q.insert("closing".into(), id.to_string());
        }
        q
    }

    pub(super) async fn apply_params(
        &mut self,
        db: &Db,
        ctx: &Ctx<'_>,
        query: &HashMap<String, String>,
    ) -> Result<()> {
        self.list = ListState::parse(query, SPEC.clone()).map_err(|_| Error::Internal)?;
        if let (Some(y), Some(m)) = (
            query
                .get("year")
                .and_then(|s| s.parse::<i32>().ok())
                .filter(|y| (1970..=9999).contains(y)),
            query
                .get("month")
                .and_then(|s| s.parse::<i32>().ok())
                .filter(|m| (1..=12).contains(m)),
        ) {
            self.period_year = y;
            self.period_month = m;
            self.explicit_period = true;
        }
        self.selected_closing_id = params::positive_id(query.get("closing").map(String::as_str));
        self.notice.error = None;
        self.load(db, ctx).await
    }

    pub(super) async fn load(&mut self, db: &Db, ctx: &Ctx<'_>) -> Result<()> {
        self.preview = None;
        self.prior_block = None;
        self.runs.clear();
        self.inspected = None;

        if !ctx.can_view(db).await? {
            self.notice
                .say("You do not have permission to view period closings.");
            return Ok(());
        }

        let inv = ctx.inventory();
        if let Some(runs) = self.notice.take(
            inv.list_period_closings(db, ctx.scope, ctx.company, None, None, ROWS)
                .await,
        )? {
            self.runs = runs;
        }

        if !self.explicit_period {
            let display = display_context(ctx.pages, db, ctx.scope).await?;
            let latest_completed = latest_completed_year_month(&display);
            self.choose_default_period(db, ctx, latest_completed)
                .await?;
        }

        match inv
            .preview_period_closing(
                db,
                ctx.scope,
                ctx.company,
                self.period_year,
                self.period_month,
            )
            .await
        {
            Ok(preview) => self.preview = Some(preview),
            Err(InventoryError::PriorPeriodOpen(period)) => {
                self.prior_block = Some(PriorBlock::Open(period));
            }
            Err(InventoryError::PriorPeriodNeedsRecalculation(period)) => {
                self.prior_block = Some(PriorBlock::NeedsRecalculation(period));
            }
            Err(InventoryError::FuturePeriod(_)) => {
                self.prior_block = Some(PriorBlock::NotEnded);
            }
            Err(error) => {
                self.notice.refused(&error)?;
            }
        }

        if let Some(closing_id) = self.selected_closing_id {
            match inv
                .get_period_closing(db, ctx.scope, ctx.company, closing_id)
                .await
            {
                Ok(closing) => self.inspected = Some(closing),
                Err(_) => self.selected_closing_id = None,
            }
        }
        Ok(())
    }

    async fn choose_default_period(
        &mut self,
        db: &Db,
        ctx: &Ctx<'_>,
        latest_completed: (i32, i32),
    ) -> Result<()> {
        if let Some(recalc) = self
            .runs
            .iter()
            .filter(|r| r.superseded_by_closing_id.is_none() && r.needs_recalculation)
            .min_by_key(|r| (r.period_year, r.period_month))
        {
            self.period_year = recalc.period_year;
            self.period_month = recalc.period_month;
            return Ok(());
        }

        let entries = ctx
            .inventory()
            .list_cost_entries(
                db,
                ctx.scope,
                ctx.company,
                &CostEntryFilter {
                    limit: ROWS,
                    ..CostEntryFilter::default()
                },
            )
            .await
            .unwrap_or_default();

        if let Some(latest) = self
            .runs
            .iter()
            .filter(|r| r.superseded_by_closing_id.is_none())
            .max_by_key(|r| (r.period_year, r.period_month))
        {
            let (ny, nm) = next_year_month(latest.period_year, latest.period_month);
            let next_prefix = format!("{ny:04}-{nm:02}-");
            let has_later = entries
                .iter()
                .any(|e| e.effective_date.as_str() >= next_prefix.as_str());
            if (ny, nm) <= latest_completed && has_later {
                self.period_year = ny;
                self.period_month = nm;
            } else {
                self.period_year = latest.period_year;
                self.period_month = latest.period_month;
            }
            return Ok(());
        }

        if let Some(earliest) = entries
            .iter()
            .filter_map(|e| e.effective_date.get(..7))
            .filter_map(parse_period_str)
            .filter(|&ym| ym <= latest_completed)
            .min()
        {
            self.period_year = earliest.0;
            self.period_month = earliest.1;
        } else {
            self.period_year = latest_completed.0;
            self.period_month = latest_completed.1;
        }
        Ok(())
    }

    pub(super) async fn event(
        &mut self,
        db: &mut Db,
        ctx: &Ctx<'_>,
        credential: &str,
        value: &Value,
    ) -> Result<()> {
        match event(value)? {
            "clear-flash" => self.notice.flash = None,
            "preview_grid" => grid(&mut self.preview_columns, value)?,
            "planned_adj_grid" => grid(&mut self.planned_adj_columns, value)?,
            "runs_grid" => grid(&mut self.runs_columns, value)?,
            "closing_lines_grid" => grid(&mut self.run_lines_columns, value)?,
            "closing_adj_grid" => grid(&mut self.run_adj_columns, value)?,
            "filters" => {
                let posted = params::form_values_checked(value, FILTERS_FORM, params::FIELD_LIMIT)
                    .map_err(Error::refused)?;
                self.list.apply_filters(&posted);
            }
            "page" => {
                self.list
                    .put_page(value.get("page").and_then(Value::as_str));
            }
            "select_period" => {
                let posted = params::form_values_checked(value, "period", params::FIELD_LIMIT)
                    .map_err(Error::refused)?;
                if let Some(y) = posted
                    .get("year")
                    .and_then(|s| s.parse::<i32>().ok())
                    .filter(|y| (1970..=9999).contains(y))
                {
                    self.period_year = y;
                }
                if let Some(m) = posted
                    .get("month")
                    .and_then(|s| s.parse::<i32>().ok())
                    .filter(|m| (1..=12).contains(m))
                {
                    self.period_month = m;
                }
                self.explicit_period = true;
                self.modal = None;
                self.notice.error = None;
                self.load(db, ctx).await?;
            }
            "jump_period" => {
                if let Some((y, m)) = value
                    .get("period")
                    .and_then(Value::as_str)
                    .and_then(parse_period_str)
                {
                    self.period_year = y;
                    self.period_month = m;
                    self.explicit_period = true;
                    self.modal = None;
                    self.notice.error = None;
                    self.load(db, ctx).await?;
                }
            }
            "inspect_closing" => {
                if let Some(id) = params::positive_id(value.get("id").and_then(Value::as_str)) {
                    self.selected_closing_id = Some(id);
                    self.load(db, ctx).await?;
                }
            }
            "close_closing_detail" => {
                self.selected_closing_id = None;
                self.inspected = None;
            }
            "cancel_close_modal" => {
                self.modal = None;
            }
            "open_close_modal" => {
                if !ctx.can_manage(db).await? {
                    self.notice.denied("record period closings");
                    return Ok(());
                }
                let Some(preview) = &self.preview else {
                    self.notice
                        .say(if matches!(self.prior_block, Some(PriorBlock::NotEnded)) {
                            "Only completed calendar months can be closed."
                        } else {
                            "Resolve earlier periods before closing this month."
                        });
                    return Ok(());
                };
                if !preview.already_current {
                    self.modal = Some(CloseModalDraft {
                        request_id: next_request_id("closing"),
                        period_year: preview.period_year,
                        period_month: preview.period_month,
                        preview_digest: preview.preview_digest.clone(),
                        next_run_number: preview.next_run_number,
                        timezone: preview.timezone.clone(),
                        line_count: preview.lines.len(),
                        adjustment_count: preview.adjustments.len(),
                        totals: preview.totals.clone(),
                        note: String::new(),
                        errors: ModalErrors::default(),
                    });
                }
            }
            "commit_closing" => {
                self.commit_closing(db, ctx, credential, value).await?;
            }
            _ => return Err(Error::Invalid),
        }
        Ok(())
    }

    async fn commit_closing(
        &mut self,
        db: &mut Db,
        ctx: &Ctx<'_>,
        credential: &str,
        value: &Value,
    ) -> Result<()> {
        if !ctx.can_manage(db).await? {
            self.modal = None;
            self.notice.denied("record period closings");
            return Ok(());
        }
        let posted =
            params::form_values_checked(value, "closing", 10_000).map_err(Error::refused)?;
        let Some(mut draft) = self.modal.take() else {
            return Ok(());
        };
        if let Some(note) = posted.get("note") {
            draft.note = note.clone();
        }
        let submitted_digest = posted
            .get("preview_digest")
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| draft.preview_digest.clone());

        let mut payload = Map::new();
        payload.insert("company_id".into(), Value::from(ctx.company));
        payload.insert("request_id".into(), Value::from(draft.request_id.clone()));
        payload.insert("period_year".into(), Value::from(draft.period_year));
        payload.insert("period_month".into(), Value::from(draft.period_month));
        payload.insert("preview_digest".into(), Value::from(submitted_digest));
        if let Some(note) = params::blank_to_none(Some(&draft.note)) {
            payload.insert("note".into(), Value::from(note));
        }

        let call = contract_call(
            ctx.scope,
            credential,
            "commit_closing",
            CLOSING_RECORD_CONTRACT,
        );
        match ctx
            .pages
            .contracts
            .submit(db, &call, Value::Object(payload))
            .await
        {
            Ok(result) => {
                if let Some(id) = result["result"]["summary"]["id"].as_i64() {
                    self.selected_closing_id = Some(id);
                }
                self.notice.saved(if draft.next_run_number > 1 {
                    "Period recalculation recorded."
                } else {
                    "Period closing recorded."
                });
                self.load(db, ctx).await?;
            }
            Err(bilibi_agent_api::Error::InvalidInput(ref map))
                if map.contains_key("preview_digest") =>
            {
                self.load(db, ctx).await?;
                if let Some(fresh) = &self.preview {
                    if !fresh.already_current {
                        draft.request_id = next_request_id("closing");
                        draft.preview_digest = fresh.preview_digest.clone();
                        draft.next_run_number = fresh.next_run_number;
                        draft.timezone = fresh.timezone.clone();
                        draft.line_count = fresh.lines.len();
                        draft.adjustment_count = fresh.adjustments.len();
                        draft.totals = fresh.totals.clone();
                        draft.errors = ModalErrors {
                            banner: Some(
                                "Closing figures changed while you were reviewing. Inspect the updated preview and confirm again.".into(),
                            ),
                            fields: BTreeMap::new(),
                        };
                        self.modal = Some(draft);
                    } else {
                        self.notice
                            .say("This period was already closed in another session.");
                    }
                }
            }
            Err(error) => {
                draft.errors = ModalErrors::from_contract_error(
                    error,
                    CLOSING_FIELDS,
                    "You do not have permission to record period closings.",
                )?;
                self.modal = Some(draft);
            }
        }
        Ok(())
    }
}
