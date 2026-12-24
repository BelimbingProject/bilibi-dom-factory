//! `/factory/stock`: one list of material movements. Receipts, transfers,
//! issues and counts are actions on this list, each calling its agent contract.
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
use bilibi_ui::{params, BuiltinColumn, ColumnType, Filter, ListColumns, ListSpec, ListState};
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

pub(super) struct Stock {
    pub(super) pages: Pages,
    pub(super) framed: bool,
    pub(super) list: ListState,
    pub(super) columns: ListColumns,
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
                vec![
                    BuiltinColumn::new("company", "Company"),
                    BuiltinColumn::new("movement", "Movement"),
                    {
                        let mut column = BuiltinColumn::new("when", "When");
                        column.kind = ColumnType::Date;
                        column
                    },
                    BuiltinColumn::new("kind", "Kind"),
                    BuiltinColumn::new("summary", "Stock"),
                    BuiltinColumn::new("evidence", "Source"),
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
        };
        page.load(db, ctx).await?;
        Ok(page)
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

    pub(super) fn query(&self) -> HashMap<String, String> {
        let mut query = self.list.to_params();
        if let Some(company) = &self.company_query {
            query.insert("company".into(), company.clone());
        }
        query
    }

    pub(super) async fn load(&mut self, db: &Db, ctx: &Ctx<'_>) -> Result<()> {
        self.companies = allowed_companies(db, ctx.scope).await?;
        let allowed: Vec<i64> = self.companies.iter().map(|(id, _)| *id).collect();
        let selected = super::pick_company(
            self.company_query.is_some(),
            self.company_query.as_deref().unwrap_or(""),
            ctx.desk,
            &allowed,
        );
        self.company_query = Some(selected.map(|id| id.to_string()).unwrap_or_default());
        let active_company = selected.or(ctx.desk);
        let exception_tab = self.is_exceptions_tab()
            || self.is_transfer_exceptions_tab()
            || self.is_return_exceptions_tab()
            || self.is_landed_cost_exceptions_tab();
        self.catalog = if exception_tab {
            Catalog::empty()
        } else {
            match ctx.desk {
                Some(company_id) => {
                    let mut catalog = Catalog::load_shell(db, ctx, company_id, &mut self.notice)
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
        if self.is_exceptions_tab() {
            self.transfers.load_counts(db, ctx, active_company).await?;
            self.returns.load_counts(db, ctx, active_company).await?;
            self.landed_costs
                .load_counts(db, ctx, active_company)
                .await?;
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
            self.exceptions.load_counts(db, ctx, active_company).await?;
            self.returns.load_counts(db, ctx, active_company).await?;
            self.landed_costs
                .load_counts(db, ctx, active_company)
                .await?;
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
            self.exceptions.load_counts(db, ctx, active_company).await?;
            self.transfers.load_counts(db, ctx, active_company).await?;
            self.landed_costs
                .load_counts(db, ctx, active_company)
                .await?;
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
            self.exceptions.load_counts(db, ctx, active_company).await?;
            self.transfers.load_counts(db, ctx, active_company).await?;
            self.returns.load_counts(db, ctx, active_company).await?;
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
                    )
                    .await?;
            }
            self.rows.clear();
            self.total = 0;
            return Ok(());
        }
        self.exceptions.load_counts(db, ctx, active_company).await?;
        self.transfers.load_counts(db, ctx, active_company).await?;
        self.returns.load_counts(db, ctx, active_company).await?;
        self.landed_costs
            .load_counts(db, ctx, active_company)
            .await?;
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
            "grid" => grid(&mut self.columns, value)?,
            "filters" => {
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
                self.load(db, ctx).await?;
            }
            "clear_filters" => {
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
                self.load(db, ctx).await?;
            }
            "page" => {
                self.list
                    .put_page(value.get("page").and_then(Value::as_str));
                self.load(db, ctx).await?;
            }
            name if ReceivingExceptions::handles_event(name) => {
                if self
                    .exceptions
                    .on_event(db, ctx, &mut self.notice, credential, value)
                    .await?
                {
                    self.load(db, ctx).await?;
                }
            }
            name if TransferExceptions::handles_event(name) => {
                if self
                    .transfers
                    .on_event(db, ctx, &mut self.notice, credential, value)
                    .await?
                {
                    self.load(db, ctx).await?;
                }
            }
            name if ReturnExceptions::handles_event(name) => {
                if self
                    .returns
                    .on_event(db, ctx, &mut self.notice, credential, value)
                    .await?
                {
                    self.load(db, ctx).await?;
                }
            }
            name if LandedCostExceptions::handles_event(name) => {
                if self
                    .landed_costs
                    .on_event(db, ctx, &mut self.notice, credential, value)
                    .await?
                {
                    self.load(db, ctx).await?;
                }
            }
            name if posting::is_post_event(name) => {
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
                    self.load(db, ctx).await?;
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

pub(super) async fn allowed_companies(
    db: &Db,
    scope: &bilibi_tenancy::Scope,
) -> Result<Vec<(i64, String)>> {
    let client = db.get().await?;
    let rows = client
        .query(
            "SELECT id, name FROM companies WHERE tenant_id=$1 AND deleted_at IS NULL AND id > 0 ORDER BY name, id",
            &[&scope.tenant()],
        )
        .await?;
    let mut companies = Vec::new();
    for row in rows {
        let id: i64 = row.get(0);
        if id < 1 {
            continue;
        }
        if holds_view(&**client, scope, id).await? {
            companies.push((id, row.get(1)));
        }
    }
    Ok(companies)
}

async fn holds_view(
    client: &(impl tokio_postgres::GenericClient + Sync),
    scope: &bilibi_tenancy::Scope,
    company: i64,
) -> Result<bool> {
    if company < 1 {
        return Ok(false);
    }
    let effective = if let Some(principal) = scope.principal() {
        bilibi_authz::effective_system(client, scope.tenant(), principal).await?
    } else {
        let mut effective = bilibi_authz::effective_capabilities_in_company(
            client,
            scope,
            scope.user(),
            Some(company),
        )
        .await?;
        if let Some(impersonator) = scope.impersonator() {
            let operator = bilibi_authz::effective_capabilities_in_company(
                client,
                scope,
                impersonator.user(),
                Some(company),
            )
            .await?;
            effective
                .allowed
                .retain(|key| operator.reach_of(key) == Some(bilibi_authz::Reach::All));
        }
        effective
    };
    Ok(effective
        .allowed
        .contains(crate::contributions::CONFIGURATION_VIEW))
}
