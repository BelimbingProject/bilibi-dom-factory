//! `/factory/orders`: Production Orders list state, Confirmed sales orders tab,
//! and filtering. Create-order modal state lives in `orders_create`.
use super::{order_shared as os, orders_create::CreateDraft, shared as s, Pages};
use crate::{
    contributions as caps, Order, OrderKind, OrderListFilter, OrderStatus, StagedSalesOrderLine,
};
use bilibi_database::{Db, Error, Result};
use bilibi_factory_inventory::Unit;
use bilibi_factory_product_definition::{Definition, FormulaRevision, RoutingRevision};
use bilibi_tenancy::Scope;
use bilibi_ui::{BuiltinColumn, Filter, ListColumns, ListSpec, ListState, StatusKind};
use serde_json::Value;
use std::{
    collections::{BTreeSet, HashMap},
    sync::{Arc, LazyLock},
};

pub(super) const PAGE_SIZES: [u64; 3] = [25, 50, 100];
static SPEC: LazyLock<Arc<ListSpec>> = LazyLock::new(|| {
    ListSpec {
        page_sizes: PAGE_SIZES.to_vec(),
        filters: [
            ("tab".into(), Filter::one_of(&["", "sales_orders"], "")),
            (
                "status".into(),
                Filter::one_of(&["", "created", "released", "started", "ended"], ""),
            ),
            ("kind".into(), Filter::one_of(&["", "order", "batch"], "")),
        ]
        .into(),
        omit_defaults: true,
        omit_blank: vec!["search".into()],
        ..ListSpec::default()
    }
    .shared()
    .expect("production orders list spec")
});

pub(super) struct OrdersList {
    pub(super) pages: Pages,
    pub(super) framed: bool,
    pub(super) list: ListState,
    pub(super) columns: ListColumns,
    pub(super) sales_columns: ListColumns,
    pub(super) orders: Vec<Order>,
    pub(super) total: u64,
    pub(super) staged_lines: Vec<StagedSalesOrderLine>,
    pub(super) modal_sales_lines: Vec<StagedSalesOrderLine>,
    pub(super) sales_total: u64,
    pub(super) sales_needs_company: bool,
    pub(super) sales_linked_orders: Vec<Order>,
    pub(super) product_names: HashMap<i64, (String, String)>,
    pub(super) definitions: Vec<Definition>,
    pub(super) definition_names: HashMap<i64, (String, String)>,
    pub(super) formulas: Vec<FormulaRevision>,
    pub(super) routings: Vec<RoutingRevision>,
    pub(super) units: Vec<Unit>,
    pub(super) selected_unit: Option<Unit>,
    pub(super) can_manage: bool,
    pub(super) draft: CreateDraft,
    pub(super) error: Option<String>,
    pub(super) redirect: Option<String>,
    pub(super) redirect_flash: Option<(StatusKind, String)>,
}

impl OrdersList {
    pub(super) fn new(
        pages: &Pages,
        query: &HashMap<String, String>,
        framed: bool,
    ) -> Result<Self> {
        let columns = ListColumns::mount(
            "orders-table",
            vec![
                BuiltinColumn::new("code", "Order"),
                BuiltinColumn::new("kind", "Kind"),
                BuiltinColumn::new("status", "Status"),
                BuiltinColumn::new("product", "Item or description"),
                BuiltinColumn::new("revisions", "Revisions"),
                BuiltinColumn::new("demand_ref", "Demand ref"),
            ],
        )
        .map_err(|_| Error::Internal)?;
        let sales_columns = ListColumns::mount(
            "confirmed-sales-lines-table",
            vec![
                BuiltinColumn::new("sales_order", "Sales order"),
                BuiltinColumn::new("line", "Line"),
                BuiltinColumn::new("customer", "Customer"),
                BuiltinColumn::new("description", "Item or description"),
                BuiltinColumn::new("quantity", "Ordered"),
                BuiltinColumn::new("eta", "Due"),
                BuiltinColumn::new("production_orders", "Production orders"),
            ],
        )
        .map_err(|_| Error::Internal)?;
        Ok(Self {
            pages: pages.clone(),
            framed,
            list: ListState::parse(query, SPEC.clone()).map_err(|_| Error::Invalid)?,
            columns,
            sales_columns,
            orders: Vec::new(),
            total: 0,
            staged_lines: Vec::new(),
            modal_sales_lines: Vec::new(),
            sales_total: 0,
            sales_needs_company: false,
            sales_linked_orders: Vec::new(),
            product_names: HashMap::new(),
            definitions: Vec::new(),
            definition_names: HashMap::new(),
            formulas: Vec::new(),
            routings: Vec::new(),
            units: Vec::new(),
            selected_unit: None,
            can_manage: false,
            draft: CreateDraft {
                mode: "custom".into(),
                kind: "order".into(),
                ..CreateDraft::default()
            },
            error: None,
            redirect: None,
            redirect_flash: None,
        })
    }

    pub(super) fn active_tab(&self) -> &str {
        match self.list.filters.get("tab").map(String::as_str) {
            Some("sales_orders") => "sales_orders",
            _ => "orders",
        }
    }

    pub(super) fn query(&self) -> HashMap<String, String> {
        self.list.to_params()
    }

    pub(super) async fn params(
        &mut self,
        db: &Db,
        scope: &Scope,
        query: &HashMap<String, String>,
    ) -> Result<()> {
        self.list = ListState::parse(query, SPEC.clone()).map_err(|_| Error::Invalid)?;
        self.load(db, scope).await
    }

    pub(super) async fn load(&mut self, db: &Db, scope: &Scope) -> Result<()> {
        self.error = None;
        self.orders.clear();
        self.total = 0;
        self.staged_lines.clear();
        self.sales_total = 0;
        self.sales_needs_company = false;
        self.sales_linked_orders.clear();
        self.product_names.clear();
        self.can_manage = s::can(db, scope, caps::MANAGE).await?;
        if !self.can_manage {
            self.clear_create_state();
        }
        let companies = s::companies(db, scope, caps::FLOOR_VIEW).await?;
        if companies.is_empty() {
            self.clear_create_state();
            return Ok(());
        }
        let posted = self
            .list
            .filters
            .get("company")
            .and_then(|value| value.parse::<i64>().ok())
            .filter(|id| companies.contains(id));
        let listed: Vec<i64> = posted
            .map(|id| vec![id])
            .unwrap_or_else(|| companies.clone());
        let search = {
            let text = self.list.search.trim();
            (!text.is_empty()).then(|| text.to_owned())
        };
        let status = OrderStatus::parse(
            self.list
                .filters
                .get("status")
                .map(String::as_str)
                .unwrap_or(""),
        );
        let kind = OrderKind::parse(
            self.list
                .filters
                .get("kind")
                .map(String::as_str)
                .unwrap_or(""),
        );
        let limit = self.list.page_size as i64;
        let offset = ((self.list.page.saturating_sub(1)) * self.list.page_size) as i64;
        let filter = OrderListFilter {
            status,
            kind,
            search: search.clone(),
            limit: Some(limit),
            offset,
        };
        match os::refusal(
            self.pages
                .execution
                .list_orders_filtered(db, scope, &listed, &filter)
                .await,
        )? {
            Ok(page) => {
                self.orders = page.orders;
                self.total = page.total.max(0) as u64;
                self.columns.load(&self.orders, |o| o.id.to_string());
                let ids: Vec<i64> = self.orders.iter().filter_map(|o| o.product_id).collect();
                self.product_names =
                    os::load_product_names_for(db, &self.pages.products, scope, &ids).await?;
            }
            Err(message) => {
                self.orders.clear();
                self.total = 0;
                self.product_names.clear();
                self.clear_create_state();
                self.error = Some(message);
                return Ok(());
            }
        }

        if let Some(company) = s::one_company(scope, &companies) {
            self.load_sales_lines(db, scope, company, search.as_deref())
                .await?;
        } else {
            self.sales_needs_company = true;
        }
        Ok(())
    }

    async fn load_sales_lines(
        &mut self,
        db: &Db,
        scope: &Scope,
        company: i64,
        search: Option<&str>,
    ) -> Result<()> {
        let on_sales = self.active_tab() == "sales_orders";
        let line_search = on_sales.then_some(search).flatten();
        let limit = if on_sales {
            self.list.page_size as i64
        } else {
            1
        };
        let Some(page) = os::refusal(
            self.pages
                .execution
                .page_staged_sales_order_lines(
                    db,
                    scope,
                    company,
                    line_search,
                    limit,
                    if on_sales {
                        self.list.offset() as i64
                    } else {
                        0
                    },
                )
                .await,
        )?
        .ok() else {
            return Ok(());
        };
        self.sales_total = page.total.max(0) as u64;
        if !on_sales {
            return Ok(());
        }
        let pages = self.sales_total.div_ceil(self.list.page_size.max(1));
        let lines = if self.list.clamp_to_last_page(pages, true) && self.sales_total > 0 {
            let Some(again) = os::refusal(
                self.pages
                    .execution
                    .page_staged_sales_order_lines(
                        db,
                        scope,
                        company,
                        line_search,
                        limit,
                        self.list.offset() as i64,
                    )
                    .await,
            )?
            .ok() else {
                self.sales_total = 0;
                return Ok(());
            };
            self.sales_total = again.total.max(0) as u64;
            again.lines
        } else {
            page.lines
        };
        let so_ids: Vec<i64> = lines
            .iter()
            .map(|l| l.sales_order_id)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        for so_id in so_ids {
            if let Ok(ords) = os::refusal(
                self.pages
                    .execution
                    .list_orders_for_sales_order(db, scope, company, so_id)
                    .await,
            )? {
                self.sales_linked_orders.extend(ords);
            }
        }
        self.sales_columns.load(&lines, |l| {
            format!("{}:{}", l.sales_order_id, l.line_number)
        });
        self.staged_lines = lines;
        Ok(())
    }

    pub(super) async fn event(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        payload: &Value,
    ) -> Result<()> {
        self.redirect = None;
        self.redirect_flash = None;
        let kind = s::text(payload, "type");
        match kind {
            "clear-flash" => return Ok(()),
            "grid" => {
                let _ = self.columns.handle(
                    &bilibi_ui::params::string_values_checked(
                        payload,
                        bilibi_ui::params::FIELD_LIMIT,
                    )
                    .map_err(Error::refused)?,
                );
                return Ok(());
            }
            "sales_grid" => {
                let _ = self.sales_columns.handle(
                    &bilibi_ui::params::string_values_checked(
                        payload,
                        bilibi_ui::params::FIELD_LIMIT,
                    )
                    .map_err(Error::refused)?,
                );
                return Ok(());
            }
            "switch_tab" => {
                let tab = match s::text(payload, "value") {
                    "sales_orders" => "sales_orders",
                    _ => "",
                };
                let mut filters = HashMap::new();
                filters.insert("tab".into(), tab.into());
                self.list.apply_filters(&filters);
                return self.load(db, scope).await;
            }
            "filters" => {
                let mut values = s::form(payload, "filters")?;
                if !values.contains_key("tab") && self.active_tab() == "sales_orders" {
                    values.insert("tab".into(), "sales_orders".into());
                }
                self.list.apply_filters(&values);
                return self.load(db, scope).await;
            }
            "page" => {
                let page_str = payload["page"]
                    .as_str()
                    .map(str::to_owned)
                    .or_else(|| payload["page"].as_u64().map(|n| n.to_string()));
                self.list.put_page(page_str.as_deref());
                return self.load(db, scope).await;
            }
            "close_create" => {
                self.clear_create_state();
                return Ok(());
            }
            "open_create" | "change_create" | "create_order" | "open_sales_line_order" => {}
            _ => return Err(Error::Invalid),
        }
        if !s::can(db, scope, caps::MANAGE).await? {
            self.clear_create_state();
            self.load(db, scope).await?;
            self.error = Some(bilibi_ui::forbidden("create production orders"));
            return Ok(());
        }
        let companies = s::companies(db, scope, caps::MANAGE).await?;
        let Some(company) = s::one_company(scope, &companies) else {
            self.error = Some("Choose a company first.".into());
            return Ok(());
        };
        match kind {
            "open_sales_line_order" => {
                let key = s::text(payload, "sales_line").to_owned();
                self.open_from_sales_line_key(db, scope, credential, company, &key)
                    .await?;
            }
            "open_create" => {
                self.draft.reset("custom");
                self.draft.open = true;
                self.load_create_choices(db, scope, company, true, true, true)
                    .await?;
                if !self.definitions.is_empty() && self.active_tab() != "sales_orders" {
                    self.draft.mode = "defined".into();
                }
            }
            "change_create" => {
                let posted = s::form(payload, "order")?;
                let prev_product = self.draft.product_id.clone();
                let prev_query = self.draft.product_query.clone();
                let prev_unit = self.draft.unit_query.clone();
                let prev_sales_line = self.draft.sales_line.clone();
                self.apply_create_form(&posted);
                if self.draft.sales_line != prev_sales_line {
                    if self.draft.sales_line.is_empty() {
                        self.draft.target_unit_code.clear();
                    }
                    self.prefill_from_selected_sales_line(db, scope, company)
                        .await?;
                }
                if self.draft.product_id != prev_product {
                    self.draft.formula_version.clear();
                    self.draft.routing_version.clear();
                }
                let refresh_products =
                    self.draft.product_id != prev_product || self.draft.product_query != prev_query;
                let refresh_units = self.draft.unit_query != prev_unit;
                if refresh_products || refresh_units {
                    self.load_create_choices(
                        db,
                        scope,
                        company,
                        refresh_products,
                        refresh_units,
                        false,
                    )
                    .await?;
                }
            }
            "create_order" => {
                let posted = s::form(payload, "order")?;
                self.apply_create_form(&posted);
                self.submit_create(db, scope, credential, company).await?;
                if self.draft.open {
                    self.load_create_choices(db, scope, company, true, true, true)
                        .await?;
                }
            }
            _ => {}
        }
        Ok(())
    }
}
