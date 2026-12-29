//! Create Production Order modal draft state, choice loading, and shared
//! `factory.production_execution.order.create` submission.
use super::{
    order_shared::{self as os, push_error},
    orders_list::OrdersList,
    orders_sales_tab::{parse_sales_line_key, suggest_sales_line_code},
};
use bilibi_database::{Db, Error, Result};
use bilibi_tenancy::Scope;
use bilibi_ui::{ErrorSummary, StatusKind};
use serde_json::{json, Value};
use std::collections::HashMap;

const CHOICE_PAGE: i64 = 50;
const CORE_SCAN_CAP: i64 = 2_000;

#[derive(Clone, Debug, Default)]
pub(super) struct CreateDraft {
    pub(super) open: bool,
    /// `"custom"` or `"defined"`.
    pub(super) mode: String,
    pub(super) code: String,
    pub(super) kind: String,
    pub(super) sales_line: String,
    pub(super) description: String,
    pub(super) product_id: String,
    pub(super) product_query: String,
    pub(super) formula_version: String,
    pub(super) routing_version: String,
    pub(super) demand_ref: String,
    pub(super) target_quantity: String,
    pub(super) target_unit_id: String,
    pub(super) target_unit_code: String,
    pub(super) unit_query: String,
    pub(super) due_on: String,
    pub(super) steps_text: String,
    pub(super) errors: HashMap<String, Vec<String>>,
    pub(super) summary: ErrorSummary,
}

impl CreateDraft {
    pub(super) fn reset(&mut self, default_mode: &str) {
        self.mode = default_mode.into();
        self.code.clear();
        self.kind = "order".into();
        self.sales_line.clear();
        self.description.clear();
        self.product_id.clear();
        self.product_query.clear();
        self.formula_version.clear();
        self.routing_version.clear();
        self.demand_ref.clear();
        self.target_quantity.clear();
        self.target_unit_id.clear();
        self.target_unit_code.clear();
        self.unit_query.clear();
        self.due_on.clear();
        self.steps_text.clear();
        self.clear_errors();
    }

    pub(super) fn clear_errors(&mut self) {
        self.errors.clear();
        self.summary = ErrorSummary::new("create-order-errors");
    }
}

impl OrdersList {
    pub(super) fn clear_create_state(&mut self) {
        self.draft.open = false;
        self.draft.clear_errors();
        self.definitions.clear();
        self.definition_names.clear();
        self.formulas.clear();
        self.routings.clear();
        self.units.clear();
        self.selected_unit = None;
        self.modal_sales_lines.clear();
    }

    pub(super) async fn load_create_choices(
        &mut self,
        db: &Db,
        scope: &Scope,
        company: i64,
        refresh_products: bool,
        refresh_units: bool,
        refresh_sales_lines: bool,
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
        if refresh_sales_lines {
            self.modal_sales_lines.clear();
            if let Ok(lines) = os::refusal(
                self.pages
                    .execution
                    .list_staged_sales_order_lines(
                        db,
                        scope,
                        company,
                        None,
                        None,
                        false,
                        Some(crate::MAXIMUM_LIMIT),
                    )
                    .await,
            )? {
                self.modal_sales_lines = lines;
            }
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

    pub(super) async fn prefill_from_selected_sales_line(
        &mut self,
        db: &Db,
        scope: &Scope,
        company: i64,
    ) -> Result<()> {
        let Some((so_id, line_no)) = parse_sales_line_key(&self.draft.sales_line) else {
            return Ok(());
        };
        let Some(line) = self
            .modal_sales_lines
            .iter()
            .find(|l| l.sales_order_id == so_id && l.line_number == line_no)
            .cloned()
        else {
            return Ok(());
        };
        let same_so = os::refusal(
            self.pages
                .execution
                .list_orders_for_sales_order(db, scope, company, so_id)
                .await,
        )?
        .unwrap_or_default();
        if self.draft.code.trim().is_empty() {
            self.draft.code =
                suggest_sales_line_code(&line.sales_order_number, line.line_number, &same_so);
        }
        if let Some(desc) = line.description.as_deref().filter(|d| !d.trim().is_empty()) {
            self.draft.description = desc.to_owned();
        }
        self.draft.target_quantity = line.ordered_quantity.clone();
        if let Some(unit) = self
            .units
            .iter()
            .find(|u| !u.retired && u.code.eq_ignore_ascii_case(line.unit.trim()))
        {
            self.draft.target_unit_id = unit.id.to_string();
            self.draft.target_unit_code.clear();
        } else {
            self.draft.target_unit_id.clear();
            self.draft.target_unit_code = line.unit.clone();
        }
        if let Some(eta) = &line.eta {
            self.draft.due_on = eta.clone();
        }
        self.draft.demand_ref = format!("#{} · Line {}", line.sales_order_number, line.line_number);
        Ok(())
    }

    pub(super) fn apply_create_form(&mut self, posted: &HashMap<String, String>) {
        if let Some(v) = posted.get("mode") {
            self.draft.mode = if v == "defined" {
                "defined".into()
            } else {
                "custom".into()
            };
        } else if posted
            .get("product_id")
            .is_some_and(|v| !v.trim().is_empty())
            || posted
                .get("formula_version")
                .is_some_and(|v| !v.trim().is_empty())
        {
            self.draft.mode = "defined".into();
        } else if posted
            .get("description")
            .is_some_and(|v| !v.trim().is_empty())
            || posted
                .get("sales_line")
                .is_some_and(|v| !v.trim().is_empty())
        {
            self.draft.mode = "custom".into();
        }
        for (key, target) in [
            ("code", &mut self.draft.code),
            ("kind", &mut self.draft.kind),
            ("sales_line", &mut self.draft.sales_line),
            ("description", &mut self.draft.description),
            ("product_id", &mut self.draft.product_id),
            ("product_query", &mut self.draft.product_query),
            ("formula_version", &mut self.draft.formula_version),
            ("routing_version", &mut self.draft.routing_version),
            ("demand_ref", &mut self.draft.demand_ref),
            ("target_quantity", &mut self.draft.target_quantity),
            ("target_unit_id", &mut self.draft.target_unit_id),
            ("target_unit_code", &mut self.draft.target_unit_code),
            ("unit_query", &mut self.draft.unit_query),
            ("due_on", &mut self.draft.due_on),
            ("steps_text", &mut self.draft.steps_text),
        ] {
            if let Some(v) = posted.get(key) {
                *target = v.clone();
            }
        }
    }

    pub(super) async fn submit_create(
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
        let is_custom = self.draft.mode == "custom";
        let target_qty = self.draft.target_quantity.trim();
        let target_unit = self
            .draft
            .target_unit_id
            .trim()
            .parse::<i64>()
            .ok()
            .filter(|v| *v > 0);
        let target_unit_code = self.draft.target_unit_code.trim();
        let has_unit = target_unit.is_some() || (is_custom && !target_unit_code.is_empty());
        if !target_qty.is_empty() && !has_unit {
            push_error(
                &mut self.draft.summary,
                &mut self.draft.errors,
                "order-target-unit-id",
                "Choose a target unit when a target quantity is entered.",
            );
        } else if target_qty.is_empty() && has_unit {
            push_error(
                &mut self.draft.summary,
                &mut self.draft.errors,
                "order-target-quantity",
                "Enter a target quantity when a target unit is chosen.",
            );
        }

        let mut input = json!({
            "company_id": company,
            "code": code,
            "kind": kind,
        });

        if is_custom {
            let sales_pair = parse_sales_line_key(&self.draft.sales_line);
            let desc = self.draft.description.trim();
            if desc.is_empty() && sales_pair.is_none() {
                push_error(
                    &mut self.draft.summary,
                    &mut self.draft.errors,
                    "order-description",
                    "Enter what is being made, or choose a confirmed sales order line.",
                );
            }
            if !self.draft.summary.items.is_empty() {
                return Ok(());
            }
            if let Some((so_id, line_no)) = sales_pair {
                input["sales_order_id"] = json!(so_id);
                input["sales_order_line_number"] = json!(line_no);
            }
            if !desc.is_empty() {
                input["description"] = json!(desc);
            }
        } else {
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
            if !self.draft.summary.items.is_empty() {
                return Ok(());
            }
            input["product_id"] = json!(product_id.unwrap());
            input["formula_version"] = json!(formula_version.unwrap());
            input["routing_version"] = json!(routing_version.unwrap());
        }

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
        } else if is_custom && !target_unit_code.is_empty() {
            work_plan.insert("target_unit_code".into(), json!(target_unit_code));
        }
        let due_on = self.draft.due_on.trim();
        if !due_on.is_empty() {
            work_plan.insert("due_on".into(), json!(due_on));
        }
        if is_custom {
            let steps: Vec<Value> = self
                .draft
                .steps_text
                .lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .map(|line| match line.split_once(':') {
                    Some((step_code, instr)) if !instr.trim().is_empty() => json!({
                        "code": step_code.trim(),
                        "instructions": instr.trim(),
                    }),
                    _ => json!({ "code": line }),
                })
                .collect();
            if !steps.is_empty() {
                work_plan.insert("steps".into(), Value::Array(steps));
            }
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
