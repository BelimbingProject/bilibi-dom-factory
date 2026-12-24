//! `/factory/orders`: Production Orders list state, filtering, and Create Order
//! contract submission (`factory.production_execution.order.create`).
use super::{
    order_shared::{self as os, push_error},
    shared as s, Pages,
};
use crate::{contributions as caps, Order, OrderKind, OrderListFilter, OrderStatus};
use bilibi_database::{Db, Error, Result};
use bilibi_factory_inventory::Unit;
use bilibi_factory_product_definition::{Definition, FormulaRevision, RoutingRevision};
use bilibi_tenancy::Scope;
use bilibi_ui::{
    BuiltinColumn, ErrorSummary, Filter, ListColumns, ListSpec, ListState, StatusKind,
};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    sync::{Arc, LazyLock},
};

pub(super) const PAGE_SIZES: [u64; 3] = [25, 50, 100];
const CHOICE_PAGE: i64 = 50;
const CORE_SCAN_CAP: i64 = 2_000;
static SPEC: LazyLock<Arc<ListSpec>> = LazyLock::new(|| {
    ListSpec {
        page_sizes: PAGE_SIZES.to_vec(),
        filters: [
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

#[derive(Clone, Debug, Default)]
pub(super) struct CreateDraft {
    pub(super) open: bool,
    pub(super) code: String,
    pub(super) kind: String,
    pub(super) product_id: String,
    pub(super) product_query: String,
    pub(super) formula_version: String,
    pub(super) routing_version: String,
    pub(super) demand_ref: String,
    pub(super) target_quantity: String,
    pub(super) target_unit_id: String,
    pub(super) unit_query: String,
    pub(super) due_on: String,
    pub(super) errors: HashMap<String, Vec<String>>,
    pub(super) summary: ErrorSummary,
}

impl CreateDraft {
    fn reset(&mut self) {
        self.code.clear();
        self.kind = "order".into();
        self.product_id.clear();
        self.product_query.clear();
        self.formula_version.clear();
        self.routing_version.clear();
        self.demand_ref.clear();
        self.target_quantity.clear();
        self.target_unit_id.clear();
        self.unit_query.clear();
        self.due_on.clear();
        self.clear_errors();
    }

    fn clear_errors(&mut self) {
        self.errors.clear();
        self.summary = ErrorSummary::new("create-order-errors");
    }
}

pub(super) struct OrdersList {
    pub(super) pages: Pages,
    pub(super) framed: bool,
    pub(super) list: ListState,
    pub(super) columns: ListColumns,
    pub(super) orders: Vec<Order>,
    pub(super) total: u64,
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
                BuiltinColumn::new("product", "Product"),
                BuiltinColumn::new("revisions", "Revisions"),
                BuiltinColumn::new("demand_ref", "Demand ref"),
            ],
        )
        .map_err(|_| Error::Internal)?;
        Ok(Self {
            pages: pages.clone(),
            framed,
            list: ListState::parse(query, SPEC.clone()).map_err(|_| Error::Invalid)?,
            columns,
            orders: Vec::new(),
            total: 0,
            product_names: HashMap::new(),
            definitions: Vec::new(),
            definition_names: HashMap::new(),
            formulas: Vec::new(),
            routings: Vec::new(),
            units: Vec::new(),
            selected_unit: None,
            can_manage: false,
            draft: CreateDraft {
                kind: "order".into(),
                ..CreateDraft::default()
            },
            error: None,
            redirect: None,
            redirect_flash: None,
        })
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

    fn clear_create_state(&mut self) {
        self.draft.open = false;
        self.draft.clear_errors();
        self.definitions.clear();
        self.definition_names.clear();
        self.formulas.clear();
        self.routings.clear();
        self.units.clear();
        self.selected_unit = None;
    }

    pub(super) async fn load(&mut self, db: &Db, scope: &Scope) -> Result<()> {
        self.error = None;
        self.orders.clear();
        self.total = 0;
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
        let listed: Vec<i64> = posted.map(|id| vec![id]).unwrap_or(companies);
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
        let search = {
            let text = self.list.search.trim();
            (!text.is_empty()).then(|| text.to_owned())
        };
        let limit = self.list.page_size as i64;
        let offset = ((self.list.page.saturating_sub(1)) * self.list.page_size) as i64;
        let filter = OrderListFilter {
            status,
            kind,
            search,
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
                let ids: Vec<i64> = self.orders.iter().map(|o| o.product_id).collect();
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
        Ok(())
    }

    async fn load_create_choices(
        &mut self,
        db: &Db,
        scope: &Scope,
        company: i64,
        refresh_products: bool,
        refresh_units: bool,
    ) -> Result<()> {
        if refresh_products {
            self.definitions.clear();
            self.definition_names.clear();
        }
        if refresh_units {
            self.units.clear();
        }
        let selected = self
            .draft
            .product_id
            .trim()
            .parse::<i64>()
            .ok()
            .filter(|id| *id > 0);
        let query = self.draft.product_query.trim().to_owned();
        if refresh_products && query.is_empty() {
            if let Ok(defs) = os::refusal(
                self.pages
                    .product_definition
                    .list_definitions_after(db, scope, company, None, Some(CHOICE_PAGE))
                    .await
                    .map_err(crate::Error::from),
            )? {
                self.definitions = defs;
            }
        } else if refresh_products {
            const CORE_PAGE: i64 = 500;
            let mut offset = 0i64;
            while (self.definitions.len() as i64) < CHOICE_PAGE && offset < CORE_SCAN_CAP {
                let listed = bilibi_product::ProductQuery {
                    search: &query,
                    status: "",
                    category: "",
                    sort: "",
                    desc: false,
                    limit: CORE_PAGE,
                    offset,
                };
                let found = {
                    let client = db.get().await?;
                    self.pages.products.list(&**client, scope, &listed).await
                };
                match found {
                    Ok((products, total)) => {
                        let count = products.len() as i64;
                        if count == 0 {
                            break;
                        }
                        let ids: Vec<i64> = products.iter().map(|product| product.id).collect();
                        let names: HashMap<i64, (String, String)> = products
                            .into_iter()
                            .map(|product| (product.id, (product.code, product.name)))
                            .collect();
                        match os::refusal(
                            self.pages
                                .product_definition
                                .list_definitions_by_ids(db, scope, company, &ids)
                                .await
                                .map_err(crate::Error::from),
                        )? {
                            Ok(defs) => {
                                for def in defs {
                                    if !self
                                        .definitions
                                        .iter()
                                        .any(|held| held.product_id == def.product_id)
                                    {
                                        if let Some(pair) = names.get(&def.product_id) {
                                            self.definition_names
                                                .insert(def.product_id, pair.clone());
                                        }
                                        self.definitions.push(def);
                                        if (self.definitions.len() as i64) >= CHOICE_PAGE {
                                            break;
                                        }
                                    }
                                }
                            }
                            Err(message) => {
                                self.error = Some(message);
                                break;
                            }
                        }
                        offset += count;
                        if count < CORE_PAGE || offset >= total {
                            break;
                        }
                    }
                    Err(Error::Forbidden) => {
                        if let Ok(defs) = os::refusal(
                            self.pages
                                .product_definition
                                .list_definitions_after(db, scope, company, None, Some(CHOICE_PAGE))
                                .await
                                .map_err(crate::Error::from),
                        )? {
                            self.definitions = defs;
                        }
                        break;
                    }
                    Err(error) => return Err(error),
                }
            }
        }
        if refresh_products {
            let mut missing = Vec::new();
            if let Some(product_id) = selected {
                if !self
                    .definitions
                    .iter()
                    .any(|definition| definition.product_id == product_id)
                    && !self.definition_names.contains_key(&product_id)
                {
                    match self
                        .pages
                        .product_definition
                        .get_definition(db, scope, company, product_id)
                        .await
                    {
                        Ok(_) => missing.push(product_id),
                        Err(bilibi_factory_product_definition::Error::DefinitionNotFound) => {}
                        Err(error) => {
                            if let Err(message) = os::refusal::<()>(Err(crate::Error::from(error)))?
                            {
                                self.error = Some(message);
                            }
                        }
                    }
                }
            }
            for definition in &self.definitions {
                let id = definition.product_id;
                if self.definition_names.contains_key(&id) {
                    continue;
                }
                if let Some(pair) = self.product_names.get(&id) {
                    self.definition_names.insert(id, pair.clone());
                } else {
                    missing.push(id);
                }
            }
            let extra =
                os::load_product_names_for(db, &self.pages.products, scope, &missing).await?;
            self.definition_names.extend(extra);
        }
        if refresh_units {
            self.selected_unit = None;
            let selected_unit = self
                .draft
                .target_unit_id
                .trim()
                .parse::<i64>()
                .ok()
                .filter(|id| *id > 0);
            let unit_query = self.draft.unit_query.clone();
            if let Ok(units) = os::refusal(
                self.pages
                    .inventory
                    .search_unit_choices(db, scope, company, &unit_query, &[], CHOICE_PAGE)
                    .await
                    .map_err(crate::Error::from),
            )? {
                self.units = units;
            }
            if let Some(id) =
                selected_unit.filter(|id| !self.units.iter().any(|unit| unit.id == *id))
            {
                match self.pages.inventory.get_unit(db, scope, company, id).await {
                    Ok(unit) => self.selected_unit = Some(unit),
                    Err(bilibi_factory_inventory::Error::UnitNotFound) => {}
                    Err(error) => {
                        if let Err(message) = os::refusal::<()>(Err(crate::Error::from(error)))? {
                            self.error = Some(message);
                        }
                    }
                }
            }
        }
        if refresh_products {
            self.load_revisions_for_selected_product(db, scope, company)
                .await?;
        }
        Ok(())
    }

    async fn load_revisions_for_selected_product(
        &mut self,
        db: &Db,
        scope: &Scope,
        company: i64,
    ) -> Result<()> {
        self.formulas.clear();
        self.routings.clear();
        let Some(product_id) = self
            .draft
            .product_id
            .trim()
            .parse::<i64>()
            .ok()
            .filter(|id| *id > 0)
        else {
            self.draft.formula_version.clear();
            self.draft.routing_version.clear();
            return Ok(());
        };
        if let Ok(formulas) = os::refusal(
            self.pages
                .product_definition
                .list_latest_formula_revisions(db, scope, company, product_id, Some(500))
                .await
                .map_err(crate::Error::from),
        )? {
            self.formulas = formulas;
            if self.draft.formula_version.is_empty()
                || !self
                    .formulas
                    .iter()
                    .any(|f| f.version.to_string() == self.draft.formula_version)
            {
                self.draft.formula_version = self
                    .formulas
                    .last()
                    .map(|f| f.version.to_string())
                    .unwrap_or_default();
            }
        }
        if let Ok(routings) = os::refusal(
            self.pages
                .product_definition
                .list_latest_routing_revisions(db, scope, company, product_id, Some(500))
                .await
                .map_err(crate::Error::from),
        )? {
            self.routings = routings;
            if self.draft.routing_version.is_empty()
                || !self
                    .routings
                    .iter()
                    .any(|r| r.version.to_string() == self.draft.routing_version)
            {
                self.draft.routing_version = self
                    .routings
                    .last()
                    .map(|r| r.version.to_string())
                    .unwrap_or_default();
            }
        }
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
            "filters" => {
                let values = s::form(payload, "filters")?;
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
            "open_create" | "change_create" | "create_order" => {}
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
            // TODO(copy): several reachable companies and no single company to file the order under.
            self.error = Some("Choose a company first.".into());
            return Ok(());
        };
        match kind {
            "open_create" => {
                self.draft.reset();
                self.draft.open = true;
                self.load_create_choices(db, scope, company, true, true)
                    .await?;
            }
            "change_create" => {
                let posted = s::form(payload, "order")?;
                let prev_product = self.draft.product_id.clone();
                let prev_query = self.draft.product_query.clone();
                let prev_unit = self.draft.unit_query.clone();
                self.apply_create_form(&posted);
                if self.draft.product_id != prev_product {
                    self.draft.formula_version.clear();
                    self.draft.routing_version.clear();
                }
                let refresh_products =
                    self.draft.product_id != prev_product || self.draft.product_query != prev_query;
                let refresh_units = self.draft.unit_query != prev_unit;
                if refresh_products || refresh_units {
                    self.load_create_choices(db, scope, company, refresh_products, refresh_units)
                        .await?;
                }
            }
            "create_order" => {
                let posted = s::form(payload, "order")?;
                self.apply_create_form(&posted);
                self.submit_create(db, scope, credential, company).await?;
                if self.draft.open {
                    self.load_create_choices(db, scope, company, true, true)
                        .await?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn apply_create_form(&mut self, posted: &HashMap<String, String>) {
        if let Some(v) = posted.get("code") {
            self.draft.code = v.clone();
        }
        if let Some(v) = posted.get("kind") {
            self.draft.kind = v.clone();
        }
        if let Some(v) = posted.get("product_id") {
            self.draft.product_id = v.clone();
        }
        if let Some(v) = posted.get("product_query") {
            self.draft.product_query = v.clone();
        }
        if let Some(v) = posted.get("formula_version") {
            self.draft.formula_version = v.clone();
        }
        if let Some(v) = posted.get("routing_version") {
            self.draft.routing_version = v.clone();
        }
        if let Some(v) = posted.get("demand_ref") {
            self.draft.demand_ref = v.clone();
        }
        if let Some(v) = posted.get("target_quantity") {
            self.draft.target_quantity = v.clone();
        }
        if let Some(v) = posted.get("target_unit_id") {
            self.draft.target_unit_id = v.clone();
        }
        if let Some(v) = posted.get("unit_query") {
            self.draft.unit_query = v.clone();
        }
        if let Some(v) = posted.get("due_on") {
            self.draft.due_on = v.clone();
        }
    }

    async fn submit_create(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        company: i64,
    ) -> Result<()> {
        self.draft.clear_errors();
        let code = self.draft.code.trim().to_owned();
        if code.is_empty() {
            push_error(
                &mut self.draft.summary,
                &mut self.draft.errors,
                "order-code",
                "Order code cannot be blank.",
            );
        }
        let kind = if self.draft.kind == "batch" {
            "batch"
        } else {
            "order"
        };
        let product_id = self
            .draft
            .product_id
            .trim()
            .parse::<i64>()
            .ok()
            .filter(|v| *v > 0);
        if product_id.is_none() {
            push_error(
                &mut self.draft.summary,
                &mut self.draft.errors,
                "order-product-id",
                "Choose a product with a manufacturing definition.",
            );
        }
        let formula_version = self
            .draft
            .formula_version
            .trim()
            .parse::<i32>()
            .ok()
            .filter(|v| *v > 0);
        if formula_version.is_none() {
            push_error(
                &mut self.draft.summary,
                &mut self.draft.errors,
                "order-formula-version",
                "Choose a published formula revision.",
            );
        }
        let routing_version = self
            .draft
            .routing_version
            .trim()
            .parse::<i32>()
            .ok()
            .filter(|v| *v > 0);
        if routing_version.is_none() {
            push_error(
                &mut self.draft.summary,
                &mut self.draft.errors,
                "order-routing-version",
                "Choose a published routing revision.",
            );
        }
        let target_qty = self.draft.target_quantity.trim();
        let target_unit = self
            .draft
            .target_unit_id
            .trim()
            .parse::<i64>()
            .ok()
            .filter(|v| *v > 0);
        if !target_qty.is_empty() && target_unit.is_none() {
            push_error(
                &mut self.draft.summary,
                &mut self.draft.errors,
                "order-target-unit-id",
                "Choose a target unit when a target quantity is entered.",
            );
        } else if target_qty.is_empty() && target_unit.is_some() {
            push_error(
                &mut self.draft.summary,
                &mut self.draft.errors,
                "order-target-quantity",
                "Enter a target quantity when a target unit is chosen.",
            );
        }
        if !self.draft.summary.items.is_empty() {
            return Ok(());
        }
        let mut input = json!({
            "company_id": company,
            "code": code,
            "kind": kind,
            "product_id": product_id.unwrap(),
            "formula_version": formula_version.unwrap(),
            "routing_version": routing_version.unwrap(),
        });
        let demand = self.draft.demand_ref.trim();
        if !demand.is_empty() {
            input["demand_ref"] = json!(demand);
        }
        let mut work_plan = serde_json::Map::new();
        if !target_qty.is_empty() {
            work_plan.insert("target_quantity".into(), json!(target_qty));
        }
        if let Some(unit_id) = target_unit {
            work_plan.insert("target_unit_id".into(), json!(unit_id));
        }
        let due_on = self.draft.due_on.trim();
        if !due_on.is_empty() {
            work_plan.insert("due_on".into(), json!(due_on));
        }
        if !work_plan.is_empty() {
            input["work_plan"] = Value::Object(work_plan);
        }
        match os::submit_contract(
            &self.pages.contracts,
            db,
            scope,
            credential,
            "create_order",
            "factory.production_execution.order.create",
            &input,
        )
        .await?
        {
            Ok(result) => {
                let order_id = result["result"]["order"]["id"]
                    .as_i64()
                    .or_else(|| result["order"]["id"].as_i64());
                self.draft.open = false;
                if let Some(id) = order_id {
                    self.redirect = Some(format!("/factory/orders/{id}"));
                    self.redirect_flash =
                        Some((StatusKind::Success, "Production order created.".into()));
                } else {
                    self.load(db, scope).await?;
                }
            }
            Err(message) => {
                push_error(
                    &mut self.draft.summary,
                    &mut self.draft.errors,
                    "order-code",
                    message,
                );
            }
        }
        Ok(())
    }
}
