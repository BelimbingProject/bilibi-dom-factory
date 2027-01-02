//! Stock movements, delivery shortages and inbound exception tabs.
use super::{
    event, grid,
    posting::{self, Catalog, LocationForm, PostForm, Preset},
    stock_exceptions::ReceivingExceptions,
    stock_landed_costs::LandedCostExceptions,
    stock_returns::ReturnExceptions,
    stock_transfers::TransferExceptions,
    Ctx, Notice, Pages,
};
use crate::MaterialTransaction;
use bilibi_database::{Db, Error, Result};
use bilibi_ui::{params, BuiltinColumn, Filter, ListColumns, ListSpec, ListState};
use serde_json::Value;
use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, LazyLock},
};

pub(super) const DESCRIPTION: &str = "";

const PAGE_SIZES: [u64; 3] = [25, 50, 100];

static SPEC: LazyLock<Arc<ListSpec>> = LazyLock::new(|| {
    ListSpec {
        page_sizes: PAGE_SIZES.to_vec(),
        default_page_size: 25,
        filters: BTreeMap::from([
            (
                "tab".into(),
                Filter::one_of(
                    &[
                        "movements",
                        "shortages",
                        "exceptions",
                        "transfer_exceptions",
                        "return_exceptions",
                        "landed_cost_exceptions",
                    ],
                    "movements",
                ),
            ),
            (
                "kind".into(),
                Filter::one_of(
                    &[
                        "",
                        "receipt",
                        "transfer",
                        "consumption",
                        "correction",
                        "count",
                        "output",
                        "transform",
                    ],
                    "",
                ),
            ),
            (
                "receipt_status".into(),
                Filter::one_of(
                    &["", "all", "posted", "pending", "acknowledged", "cancelled"],
                    "",
                ),
            ),
            (
                "transfer_status".into(),
                Filter::one_of(&["", "all", "posted", "pending", "acknowledged"], ""),
            ),
            (
                "return_status".into(),
                Filter::one_of(&["", "all", "posted", "pending", "acknowledged"], ""),
            ),
            (
                "landed_cost_status".into(),
                Filter::one_of(
                    &["", "all", "posted", "pending", "acknowledged", "cancelled"],
                    "",
                ),
            ),
        ]),
        omit_blank: vec![
            "search".into(),
            "kind".into(),
            "receipt_status".into(),
            "transfer_status".into(),
            "return_status".into(),
            "landed_cost_status".into(),
        ],
        omit_defaults: true,
        ..ListSpec::default()
    }
    .shared()
    .expect("stock list spec")
});

#[derive(Clone, Copy, PartialEq, Eq)]
enum Reload {
    None,
    All,
    Rows,
}

pub(super) struct Stock {
    pub(super) pages: Pages,
    pub(super) framed: bool,
    pub(super) list: ListState,
    pub(super) columns: ListColumns,
    pub(super) shortages: Vec<crate::delivery::shortages::Shortage>,
    pub(super) shortage_count: u64,
    pub(super) shortage_columns: ListColumns,
    // A refused date stays with its deduction even when another row leaves the list.
    pub(super) refused_dates: HashMap<i64, (String, String)>,
    pub(super) rows: Vec<MaterialTransaction>,
    pub(super) companies: Vec<(i64, String)>,
    /// `None` when the request did not name `company`. `Some("")` lists every
    /// allowed company.
    pub(super) company_query: Option<String>,
    pub(super) total: u64,
    pub(super) catalog: Catalog,
    pub(super) posting: Option<PostForm>,
    pub(super) location: Option<LocationForm>,
    pub(super) exceptions: ReceivingExceptions,
    pub(super) transfers: TransferExceptions,
    pub(super) returns: ReturnExceptions,
    pub(super) landed_costs: LandedCostExceptions,
    pub(super) notice: Notice,
    pending_reload: Reload,
}

impl Stock {
    pub(super) async fn open(
        pages: &Pages,
        db: &Db,
        ctx: &Ctx<'_>,
        query: &HashMap<String, String>,
        framed: bool,
    ) -> Result<Self> {
        let mut page = Self {
            pages: pages.clone(),
            framed,
            list: ListState::parse(query, SPEC.clone()).map_err(|_| Error::Internal)?,
            columns: ListColumns::mount(
                "stock-movements",
                super::movement_display::movement_columns(),
            )
            .map_err(|_| Error::Internal)?,
            shortages: Vec::new(),
            shortage_count: 0,
            refused_dates: HashMap::new(),
            shortage_columns: ListColumns::mount(
                "delivery-shortages",
                vec![
                    BuiltinColumn::new("delivery", "Delivery"),
                    BuiltinColumn::new("sku", "Item"),
                    {
                        let mut quantity = BuiltinColumn::new("quantity", "Line quantity");
                        quantity.align_right = true;
                        quantity
                    },
                    BuiltinColumn::new("location", "Issue location"),
                    BuiltinColumn::new("action", "Next step"),
                ],
            )
            .map_err(|_| Error::Internal)?,
            rows: Vec::new(),
            companies: Vec::new(),
            company_query: query.get("company").cloned(),
            total: 0,
            catalog: Catalog::empty(),
            posting: None,
            location: None,
            exceptions: ReceivingExceptions::new()?,
            transfers: TransferExceptions::new()?,
            returns: ReturnExceptions::new()?,
            landed_costs: LandedCostExceptions::new()?,
            notice: Notice::default(),
            pending_reload: Reload::None,
        };
        page.load(db, ctx).await?;
        Ok(page)
    }

    pub(super) fn active_company(&self, desk: Option<i64>) -> Option<i64> {
        self.company_query
            .as_deref()
            .and_then(|id| id.parse().ok())
            .or(desk)
    }

    pub(super) fn posting_refusal(&self, desk: Option<i64>) -> Option<&'static str> {
        (self.active_company(desk) != desk)
            .then_some("Switch your desk to the selected company to post stock or add locations.")
    }

    fn active_tab(&self) -> &str {
        self.list
            .filters
            .get("tab")
            .map(String::as_str)
            .filter(|tab| !tab.is_empty())
            .unwrap_or("movements")
    }

    fn queue_reload(&mut self, reload: Reload) {
        if reload == Reload::All || self.pending_reload == Reload::None {
            self.pending_reload = reload;
        }
    }

    /// Applies the reload an event queued, inside the redraw page-load context.
    pub(super) async fn settle(&mut self, db: &Db, ctx: &Ctx<'_>) -> Result<()> {
        let reload = std::mem::replace(&mut self.pending_reload, Reload::None);
        if reload != Reload::None {
            self.load_mode(db, ctx, reload).await?;
        }
        Ok(())
    }

    pub(super) fn is_shortages_tab(&self) -> bool {
        self.list
            .filters
            .get("tab")
            .is_some_and(|tab| tab == "shortages")
    }

    pub(super) fn is_exceptions_tab(&self) -> bool {
        self.list
            .filters
            .get("tab")
            .is_some_and(|tab| tab == "exceptions")
    }

    pub(super) fn is_transfer_exceptions_tab(&self) -> bool {
        self.list
            .filters
            .get("tab")
            .is_some_and(|tab| tab == "transfer_exceptions")
    }

    pub(super) fn is_return_exceptions_tab(&self) -> bool {
        self.list
            .filters
            .get("tab")
            .is_some_and(|tab| tab == "return_exceptions")
    }

    pub(super) fn is_landed_cost_exceptions_tab(&self) -> bool {
        self.list
            .filters
            .get("tab")
            .is_some_and(|tab| tab == "landed_cost_exceptions")
    }

    pub(super) fn cost_tab(&self) -> bool {
        self.is_return_exceptions_tab() || self.is_landed_cost_exceptions_tab()
    }

    pub(super) fn query(&self) -> HashMap<String, String> {
        let mut query = self.list.to_params();
        if let Some(company) = &self.company_query {
            query.insert("company".into(), company.clone());
        }
        query
    }

    pub(super) async fn load(&mut self, db: &Db, ctx: &Ctx<'_>) -> Result<()> {
        self.load_mode(db, ctx, Reload::All).await
    }

    async fn load_mode(&mut self, db: &Db, ctx: &Ctx<'_>, reload: Reload) -> Result<()> {
        if reload == Reload::None {
            return Ok(());
        }
        let previous_company = self.active_company(ctx.desk);
        let previous_tab = self.active_tab().to_owned();
        let reload =
            if reload == Reload::Rows && (self.posting.is_some() || self.location.is_some()) {
                Reload::All
            } else {
                reload
            };
        let costs = ctx.can(db, crate::contributions::VALUATION_VIEW).await?;
        if !costs && self.cost_tab() {
            self.list.filters.remove("tab");
        }
        self.companies = allowed_companies(db, ctx.scope).await?;
        let allowed: Vec<i64> = self.companies.iter().map(|(id, _)| *id).collect();
        let selected = super::pick_company(
            self.company_query.is_some(),
            self.company_query.as_deref().unwrap_or(""),
            ctx.desk,
            &allowed,
        );
        self.company_query = Some(selected.map(|id| id.to_string()).unwrap_or_default());
        let active_company = self.active_company(ctx.desk);
        let receiving = costs
            || ctx
                .can_in(db, active_company, crate::contributions::STOCK_POST)
                .await?;
        if !receiving && self.is_exceptions_tab() {
            self.list.filters.remove("tab");
        }
        // A company the reader lost, or a tab the fresh checks removed, changes
        // what feeds the page: reload everything, not just the rows.
        let reload = if reload == Reload::Rows
            && (previous_company != active_company || previous_tab != self.active_tab())
        {
            Reload::All
        } else {
            reload
        };
        let shortages_tab = self.is_shortages_tab();
        if reload == Reload::All || shortages_tab {
            self.shortages.clear();
            self.shortage_count = 0;
            if let Some(company) = active_company.filter(|id| allowed.contains(id)) {
                let client = db.get().await?;
                let limit = if shortages_tab {
                    self.list.page_size as i64
                } else {
                    0
                };
                loop {
                    let result = ctx
                        .inventory()
                        .delivery_shortages(
                            &**client,
                            ctx.scope,
                            company,
                            limit,
                            self.list.offset() as i64,
                        )
                        .await;
                    let Some((rows, total)) = self.notice.take(result)? else {
                        break;
                    };
                    self.shortage_count = total as u64;
                    self.shortages = rows;
                    if limit == 0
                        || !self.list.clamp_to_last_page(
                            self.shortage_count.div_ceil(self.list.page_size),
                            true,
                        )
                    {
                        break;
                    }
                }
            }
        }
        let exception_tab = self.is_exceptions_tab()
            || self.is_transfer_exceptions_tab()
            || self.is_return_exceptions_tab()
            || self.is_landed_cost_exceptions_tab();
        if shortages_tab || self.posting_refusal(ctx.desk).is_some() {
            self.posting = None;
            self.location = None;
        }
        if reload == Reload::All {
            self.catalog = if shortages_tab || exception_tab {
                Catalog::empty()
            } else {
                match ctx.desk {
                    Some(company_id) => {
                        let mut catalog =
                            Catalog::load_shell(db, ctx, company_id, &mut self.notice)
                                .await?
                                .unwrap_or_else(Catalog::empty);
                        if let Some(form) = &self.posting {
                            catalog
                                .fill_posting(db, ctx, company_id, form, &mut self.notice)
                                .await?;
                        }
                        catalog
                    }
                    None => Catalog::empty(),
                }
            };
        }
        if self.is_exceptions_tab() {
            if reload == Reload::All {
                self.transfers.load_counts(db, ctx, active_company).await?;
                self.returns.load_counts(db, ctx, active_company).await?;
                self.landed_costs
                    .load_counts(db, ctx, active_company)
                    .await?;
            }
            let status_filter = self
                .list
                .filters
                .get("receipt_status")
                .cloned()
                .unwrap_or_default();
            let search = self.list.search.clone();
            self.exceptions
                .load(
                    db,
                    ctx,
                    &mut self.notice,
                    active_company,
                    &status_filter,
                    &search,
                    self.list.page,
                    self.list.page_size,
                    reload == Reload::All,
                )
                .await?;
            let pages = self.exceptions.total.div_ceil(self.list.page_size.max(1));
            if self.list.clamp_to_last_page(pages, true) && self.exceptions.total > 0 {
                self.exceptions
                    .load(
                        db,
                        ctx,
                        &mut self.notice,
                        active_company,
                        &status_filter,
                        &search,
                        self.list.page,
                        self.list.page_size,
                        reload == Reload::All,
                    )
                    .await?;
            }
            if let Some(company_id) = active_company {
                let mut item_ids: Vec<i64> = self
                    .exceptions
                    .rows
                    .iter()
                    .filter_map(|row| row.resolved_item_id)
                    .collect();
                item_ids.sort_unstable();
                item_ids.dedup();
                self.catalog
                    .include_materials(db, ctx, &[company_id], &item_ids, &mut self.notice)
                    .await?;
            }
            self.rows.clear();
            self.total = 0;
            return Ok(());
        }
        if self.is_transfer_exceptions_tab() {
            if reload == Reload::All {
                if receiving {
                    self.exceptions.load_counts(db, ctx, active_company).await?;
                }
                if costs {
                    self.returns.load_counts(db, ctx, active_company).await?;
                    self.landed_costs
                        .load_counts(db, ctx, active_company)
                        .await?;
                }
            }
            let status_filter = self
                .list
                .filters
                .get("transfer_status")
                .cloned()
                .unwrap_or_default();
            let search = self.list.search.clone();
            self.transfers
                .load(
                    db,
                    ctx,
                    &mut self.notice,
                    active_company,
                    &status_filter,
                    &search,
                    self.list.page,
                    self.list.page_size,
                    reload == Reload::All,
                )
                .await?;
            let pages = self.transfers.total.div_ceil(self.list.page_size.max(1));
            if self.list.clamp_to_last_page(pages, true) && self.transfers.total > 0 {
                self.transfers
                    .load(
                        db,
                        ctx,
                        &mut self.notice,
                        active_company,
                        &status_filter,
                        &search,
                        self.list.page,
                        self.list.page_size,
                        reload == Reload::All,
                    )
                    .await?;
            }
            if let Some(company_id) = active_company {
                let mut item_ids: Vec<i64> = self
                    .transfers
                    .rows
                    .iter()
                    .filter_map(|row| row.resolved_item_id)
                    .collect();
                item_ids.sort_unstable();
                item_ids.dedup();
                self.catalog
                    .include_materials(db, ctx, &[company_id], &item_ids, &mut self.notice)
                    .await?;
            }
            self.rows.clear();
            self.total = 0;
            return Ok(());
        }
        if self.is_return_exceptions_tab() {
            if reload == Reload::All {
                self.exceptions.load_counts(db, ctx, active_company).await?;
                self.transfers.load_counts(db, ctx, active_company).await?;
                self.landed_costs
                    .load_counts(db, ctx, active_company)
                    .await?;
            }
            let status_filter = self
                .list
                .filters
                .get("return_status")
                .cloned()
                .unwrap_or_default();
            let search = self.list.search.clone();
            self.returns
                .load(
                    db,
                    ctx,
                    &mut self.notice,
                    active_company,
                    &status_filter,
                    &search,
                    self.list.page,
                    self.list.page_size,
                    reload == Reload::All,
                )
                .await?;
            let pages = self.returns.total.div_ceil(self.list.page_size.max(1));
            if self.list.clamp_to_last_page(pages, true) && self.returns.total > 0 {
                self.returns
                    .load(
                        db,
                        ctx,
                        &mut self.notice,
                        active_company,
                        &status_filter,
                        &search,
                        self.list.page,
                        self.list.page_size,
                        reload == Reload::All,
                    )
                    .await?;
            }
            if let Some(company_id) = active_company {
                let mut item_ids: Vec<i64> = self
                    .returns
                    .rows
                    .iter()
                    .filter_map(|row| row.resolved_item_id)
                    .collect();
                item_ids.sort_unstable();
                item_ids.dedup();
                self.catalog
                    .include_materials(db, ctx, &[company_id], &item_ids, &mut self.notice)
                    .await?;
            }
            self.rows.clear();
            self.total = 0;
            return Ok(());
        }
        if self.is_landed_cost_exceptions_tab() {
            if reload == Reload::All {
                self.exceptions.load_counts(db, ctx, active_company).await?;
                self.transfers.load_counts(db, ctx, active_company).await?;
                self.returns.load_counts(db, ctx, active_company).await?;
            }
            let status_filter = self
                .list
                .filters
                .get("landed_cost_status")
                .cloned()
                .unwrap_or_default();
            let search = self.list.search.clone();
            self.landed_costs
                .load(
                    db,
                    ctx,
                    &mut self.notice,
                    active_company,
                    &status_filter,
                    &search,
                    self.list.page,
                    self.list.page_size,
                    reload == Reload::All,
                )
                .await?;
            let pages = self.landed_costs.total.div_ceil(self.list.page_size.max(1));
            if self.list.clamp_to_last_page(pages, true) && self.landed_costs.total > 0 {
                self.landed_costs
                    .load(
                        db,
                        ctx,
                        &mut self.notice,
                        active_company,
                        &status_filter,
                        &search,
                        self.list.page,
                        self.list.page_size,
                        reload == Reload::All,
                    )
                    .await?;
            }
            self.rows.clear();
            self.total = 0;
            return Ok(());
        }
        if reload == Reload::All {
            if receiving {
                self.exceptions.load_counts(db, ctx, active_company).await?;
            }
            if costs {
                self.returns.load_counts(db, ctx, active_company).await?;
                self.landed_costs
                    .load_counts(db, ctx, active_company)
                    .await?;
            }
            self.transfers.load_counts(db, ctx, active_company).await?;
        }
        if shortages_tab {
            return Ok(());
        }
        let kind = self
            .list
            .filters
            .get("kind")
            .filter(|kind| !kind.is_empty())
            .cloned();
        let listed = match selected {
            Some(id) => vec![id],
            None => allowed,
        };
        let limit = self.list.page_size as i64;
        let offset = self.list.offset() as i64;
        let Some((mut rows, total)) = self.notice.take(
            ctx.inventory()
                .list_transactions_page_in(
                    db,
                    ctx.scope,
                    &listed,
                    None,
                    kind.as_deref(),
                    &self.list.search,
                    limit,
                    offset,
                )
                .await,
        )?
        else {
            self.rows.clear();
            self.total = 0;
            return Ok(());
        };
        self.total = total.max(0) as u64;
        let pages = self.total.div_ceil(self.list.page_size.max(1));
        if self.list.clamp_to_last_page(pages, true)
            && self.total > 0
            && self.list.offset() as i64 != offset
        {
            let clamped = self.list.offset() as i64;
            let Some((clamped_rows, _)) = self.notice.take(
                ctx.inventory()
                    .list_transactions_page_in(
                        db,
                        ctx.scope,
                        &listed,
                        None,
                        kind.as_deref(),
                        &self.list.search,
                        limit,
                        clamped,
                    )
                    .await,
            )?
            else {
                self.rows.clear();
                self.total = 0;
                return Ok(());
            };
            rows = clamped_rows;
        }
        self.rows = rows;
        let mut item_ids: Vec<i64> = self
            .rows
            .iter()
            .flat_map(|row| row.entries.iter().filter_map(|entry| entry.item_id))
            .collect();
        item_ids.sort_unstable();
        item_ids.dedup();
        self.catalog
            .include_materials(db, ctx, &listed, &item_ids, &mut self.notice)
            .await?;
        Ok(())
    }

    pub(super) async fn apply_params(
        &mut self,
        db: &Db,
        ctx: &Ctx<'_>,
        query: &HashMap<String, String>,
    ) -> Result<()> {
        self.exceptions.location_modal = None;
        self.company_query = query.get("company").cloned();
        self.list = ListState::parse(query, SPEC.clone()).map_err(|_| Error::Internal)?;
        self.notice.error = None;
        self.load(db, ctx).await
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
            "retry_delivery" => {
                if !ctx.can_manage(db).await?
                    || !ctx.can(db, crate::contributions::STOCK_POST).await?
                {
                    self.notice.denied("retry delivery deductions");
                    return Ok(());
                }
                if !self.is_shortages_tab() || self.posting_refusal(ctx.desk).is_some() {
                    self.notice.say(bilibi_ui::stale_record());
                    return Ok(());
                }
                let posted = params::form_values_checked(value, "delivery", params::FIELD_LIMIT)
                    .map_err(Error::refused)?;
                let id = params::positive_id(posted.get("id").map(String::as_str));
                let Some(row) = self.shortages.iter().find(|r| {
                    Some(r.deduction_id) == id && r.last_error == "delivery_date_missing"
                }) else {
                    self.notice.say(bilibi_ui::stale_record());
                    return Ok(());
                };
                let input = serde_json::json!({
                    "company_id": self.active_company(ctx.desk),
                    "deduction_id": row.deduction_id,
                    "delivery_date": posted.get("date"),
                });
                match super::submit(
                    ctx,
                    db,
                    credential,
                    "retry_delivery",
                    "factory.inventory.delivery_deduction.retry",
                    &input,
                )
                .await?
                {
                    Ok(_) => {
                        self.refused_dates.remove(&row.deduction_id);
                        self.notice.saved("Delivery posted.");
                        self.queue_reload(Reload::All);
                    }
                    Err(message) => {
                        let date = posted.get("date").cloned().unwrap_or_default();
                        self.refused_dates.insert(row.deduction_id, (date, message));
                    }
                }
            }
            "shortage_grid" => grid(&mut self.shortage_columns, value)?,
            "grid" => grid(&mut self.columns, value)?,
            "filters" => {
                let company = self.active_company(ctx.desk);
                let tab = self.active_tab().to_owned();
                let posted = params::form_values_checked(
                    value,
                    bilibi_ui::list_state::FILTERS_FORM,
                    params::FIELD_LIMIT,
                )
                .map_err(Error::refused)?;
                if let Some(value) = posted.get("company") {
                    self.company_query = Some(value.clone());
                }
                self.list.apply_filters(&posted);
                self.notice.error = None;
                let reload = if company == self.active_company(ctx.desk) && tab == self.active_tab()
                {
                    Reload::Rows
                } else {
                    Reload::All
                };
                self.queue_reload(reload);
            }
            "clear_filters" => {
                let company = self.active_company(ctx.desk);
                let tab = self.active_tab().to_owned();
                if !self.is_exceptions_tab()
                    && !self.is_transfer_exceptions_tab()
                    && !self.is_return_exceptions_tab()
                    && !self.is_landed_cost_exceptions_tab()
                {
                    self.company_query = Some(String::new());
                }
                self.list.apply_filters(&HashMap::from([
                    ("search".into(), String::new()),
                    ("kind".into(), String::new()),
                    ("receipt_status".into(), String::new()),
                    ("transfer_status".into(), String::new()),
                    ("return_status".into(), String::new()),
                    ("landed_cost_status".into(), String::new()),
                ]));
                self.notice.error = None;
                let reload = if company == self.active_company(ctx.desk) && tab == self.active_tab()
                {
                    Reload::Rows
                } else {
                    Reload::All
                };
                self.queue_reload(reload);
            }
            "page" => {
                self.list
                    .put_page(value.get("page").and_then(Value::as_str));
                self.queue_reload(Reload::Rows);
            }
            "retry_stock_line" => {
                let company = self.active_company(ctx.desk).ok_or(Error::Invalid)?;
                let id = super::record_id(value).ok_or(Error::Invalid)?;
                let kind = if self.is_shortages_tab() {
                    "delivery"
                } else if self.is_exceptions_tab() {
                    "receipt"
                } else {
                    return Err(Error::Invalid);
                };
                let (status, message) =
                    super::receipt_stock::retry(db, ctx, credential, company, kind, id).await?;
                if status == bilibi_ui::StatusKind::Error {
                    self.notice.say(&message);
                } else {
                    self.notice.saved(&message);
                }
                self.queue_reload(Reload::All);
            }
            name if ReceivingExceptions::handles_event(name) => {
                if self
                    .exceptions
                    .on_event(db, ctx, &mut self.notice, credential, value)
                    .await?
                {
                    self.queue_reload(Reload::All);
                }
            }
            name if TransferExceptions::handles_event(name) => {
                if self
                    .transfers
                    .on_event(db, ctx, &mut self.notice, credential, value)
                    .await?
                {
                    self.queue_reload(Reload::All);
                }
            }
            name if ReturnExceptions::handles_event(name) => {
                if self
                    .returns
                    .on_event(db, ctx, &mut self.notice, credential, value)
                    .await?
                {
                    self.queue_reload(Reload::All);
                }
            }
            name if LandedCostExceptions::handles_event(name) => {
                if self
                    .landed_costs
                    .on_event(db, ctx, &mut self.notice, credential, value)
                    .await?
                {
                    self.queue_reload(Reload::All);
                }
            }
            name if posting::is_post_event(name) => {
                if self.is_shortages_tab() || self.posting_refusal(ctx.desk).is_some() {
                    return Ok(());
                }
                if let Some(message) = posting::open_refused(
                    name,
                    ctx.company(),
                    usize::from(self.catalog.has_materials),
                    self.catalog.locations.len(),
                ) {
                    self.notice.say(message);
                    return Ok(());
                }
                let preset = Preset::default();
                if posting::on_event(
                    &mut self.posting,
                    &mut self.location,
                    &mut self.catalog,
                    &mut self.notice,
                    preset,
                    db,
                    ctx,
                    credential,
                    value,
                )
                .await?
                {
                    self.queue_reload(Reload::All);
                }
            }
            _ => {}
        }
        Ok(())
    }
}

impl Stock {
    pub(super) async fn render(&mut self, db: &Db, ctx: &Ctx<'_>) -> Result<String> {
        super::stock_view::render(self, db, ctx).await
    }
}

pub(super) fn page_sizes() -> &'static [u64] {
    &PAGE_SIZES
}

/// The companies the person may list stock in, by name. A customer or supplier
/// is never one of them, so the directory's size costs nothing here.
pub(super) async fn allowed_companies(
    db: &Db,
    scope: &bilibi_tenancy::Scope,
) -> Result<Vec<(i64, String)>> {
    const VIEW: &[&str] = &[crate::contributions::CONFIGURATION_VIEW];
    let client = db.get().await?;
    let companies = bilibi_company::work_companies(&**client, scope, VIEW).await?;
    Ok(companies
        .into_iter()
        .map(|company| (company.id.get(), company.name))
        .collect())
}
