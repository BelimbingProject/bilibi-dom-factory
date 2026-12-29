//! `/factory/orders/{id}`: Production Order document state, loading,
//! lifecycle transition contracts (`release`, `start`, `end`), operation
//! execution submission (`operation.complete`), material cost summaries, and
//! inline worker time logging.
use super::{
    order_execution::ExecutionDraft, order_shared as os, order_time::OrderTime, shared as s, Pages,
};
use crate::{contributions as caps, traveller::Traveller, Execution, Order, WipRelief};
use bilibi_database::{Db, Error, Result};
use bilibi_datetime::DisplayContext;
use bilibi_factory_inventory::{Item, Location, Material, OrderCostSummary, Unit};
use bilibi_factory_product_definition::{Resource, SelectedRevisions};
use bilibi_module_registry::contributions::Viewer;
use bilibi_principal_directory::{PrincipalKind, PrincipalRef, Query};
use bilibi_tenancy::Scope;
use bilibi_ui::{page::PanelSpec, BuiltinColumn, ListColumns, ListState};
use bilibi_workflow::HistoryFact;
use serde_json::{json, Value};
use std::collections::HashMap;

pub(super) const HEADER_ACTION_SLOT: &str = "record.production_order.actions";

#[derive(Clone)]
pub(super) struct OrderPanel {
    pub(super) spec: PanelSpec,
    pub(super) slot: &'static str,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum PendingTransition {
    Release,
    Start,
    End,
}

pub(super) struct OrderDetail {
    pub(super) pages: Pages,
    pub(super) framed: bool,
    pub(super) order_id: i64,
    pub(super) order: Option<Order>,
    pub(super) acceptance: Option<super::order_acceptance::Accepted>,
    pub(super) traveller: Option<Traveller>,
    pub(super) selected: Option<SelectedRevisions>,
    pub(super) executions: Vec<Execution>,
    pub(super) execution_total: u64,
    pub(super) execution_refs: Vec<(i64, String)>,
    pub(super) exec_list: ListState,
    pub(super) history: Vec<HistoryFact>,
    pub(super) history_actors: HashMap<PrincipalRef, String>,
    pub(super) product_names: HashMap<i64, (String, String)>,
    pub(super) items: Vec<Item>,
    pub(super) materials: Vec<Material>,
    pub(super) units: Vec<Unit>,
    pub(super) locations: Vec<Location>,
    pub(super) resources: Vec<Resource>,
    pub(super) cost_summaries: Option<Vec<OrderCostSummary>>,
    pub(super) default_currency: Option<String>,
    pub(super) wip_reliefs: Vec<WipRelief>,
    pub(super) exec_columns: ListColumns,
    pub(super) routing_columns: ListColumns,
    pub(super) formula_columns: ListColumns,
    pub(super) custom_step_columns: ListColumns,
    pub(super) time: OrderTime,
    pub(super) panels: Vec<OrderPanel>,
    pub(super) can_manage: bool,
    pub(super) can_complete: bool,
    pub(super) can_cost: bool,
    pub(super) can_override: bool,
    pub(super) display: DisplayContext,
    pub(super) pending_transition: Option<PendingTransition>,
    pub(super) execution_draft: ExecutionDraft,
    pub(super) error: Option<String>,
    pub(super) success: Option<String>,
    company: Option<i64>,
}

impl OrderDetail {
    pub(super) fn new(
        pages: &Pages,
        order_id: i64,
        framed: bool,
        query: &HashMap<String, String>,
    ) -> Result<Self> {
        let mount = |id, cols: Vec<(&str, &str)>| {
            ListColumns::mount(
                id,
                cols.into_iter()
                    .map(|(k, label)| BuiltinColumn::new(k, label))
                    .collect(),
            )
            .map_err(|_| Error::Internal)
        };
        Ok(Self {
            pages: pages.clone(),
            framed,
            order_id,
            order: None,
            acceptance: None,
            traveller: None,
            selected: None,
            executions: Vec::new(),
            execution_total: 0,
            execution_refs: Vec::new(),
            exec_list: super::order_exec_page::list_state(query)?,
            history: Vec::new(),
            history_actors: HashMap::new(),
            product_names: HashMap::new(),
            items: Vec::new(),
            materials: Vec::new(),
            units: Vec::new(),
            locations: Vec::new(),
            resources: Vec::new(),
            cost_summaries: None,
            default_currency: None,
            wip_reliefs: Vec::new(),
            exec_columns: mount(
                "order-executions-table",
                vec![
                    ("operation", "Operation"),
                    ("resource", "Resource"),
                    ("completed", "Completed"),
                    ("source", "Source"),
                    ("inputs", "Inputs"),
                    ("outputs", "Outputs"),
                    ("evidence", "Evidence"),
                ],
            )?,
            routing_columns: mount(
                "order-routing-table",
                vec![
                    ("sequence", "Seq"),
                    ("code", "Operation"),
                    ("inputs", "Inputs"),
                    ("outputs", "Outputs"),
                    ("resources", "Allowed resources"),
                    ("runs", "Runs"),
                    ("instructions", "Instructions"),
                ],
            )?,
            formula_columns: mount(
                "order-formula-table",
                vec![
                    ("role", "Role"),
                    ("item", "Item"),
                    ("quantity", "Quantity"),
                    ("unit", "Unit"),
                    ("details", "Details"),
                ],
            )?,
            custom_step_columns: mount(
                "order-custom-steps-table",
                vec![
                    ("sequence", "Seq"),
                    ("code", "Operation"),
                    ("runs", "Runs"),
                    ("instructions", "Instructions"),
                ],
            )?,
            time: OrderTime::new()?,
            panels: Vec::new(),
            can_manage: false,
            can_complete: false,
            can_cost: false,
            can_override: false,
            display: DisplayContext::anonymous(),
            pending_transition: None,
            execution_draft: ExecutionDraft::default(),
            error: None,
            success: None,
            company: None,
        })
    }

    pub(super) fn company_id(&self) -> Option<i64> {
        self.company
    }

    pub(super) fn panel_specs(&self) -> Vec<PanelSpec> {
        self.panels.iter().map(|panel| panel.spec.clone()).collect()
    }

    pub(super) fn title_name(&self) -> Option<String> {
        self.order.as_ref().map(|o| o.code.clone())
    }

    pub(super) async fn load(&mut self, db: &mut Db, scope: &Scope) -> Result<()> {
        self.error = None;
        self.order = None;
        self.traveller = None;
        self.selected = None;
        self.executions.clear();
        self.execution_total = 0;
        self.execution_refs.clear();
        self.history.clear();
        self.history_actors.clear();
        self.product_names.clear();
        self.items.clear();
        self.materials.clear();
        self.units.clear();
        self.locations.clear();
        self.resources.clear();
        self.cost_summaries = None;
        self.default_currency = None;
        self.wip_reliefs.clear();
        self.panels.clear();
        self.can_manage = s::can(db, scope, caps::MANAGE).await?;
        self.can_complete = s::can(db, scope, caps::COMPLETE).await?
            && s::can(db, scope, "factory.inventory.production.post").await?;
        self.can_cost = s::can(db, scope, "factory.inventory.configuration.manage").await?;
        self.can_override = s::can(db, scope, caps::HOLD_OVERRIDE).await?;
        if !self.can_manage {
            self.pending_transition = None;
        }
        if !self.can_complete {
            self.execution_draft.open = false;
            self.execution_draft.clear_errors();
        }
        self.company = None;
        let companies = s::companies(db, scope, caps::FLOOR_VIEW).await?;
        let found = {
            let client = db.get().await?;
            crate::orders::company_of(&**client, scope, self.order_id)
                .await
                .map_err(|error| match error {
                    crate::Error::Access(error) => error,
                    _ => Error::Internal,
                })?
        };
        let Some(company) = found.filter(|id| companies.contains(id)) else {
            self.pending_transition = None;
            self.execution_draft.open = false;
            self.execution_draft.clear_errors();
            return Err(Error::NotFound);
        };
        self.company = Some(company);
        let (held, is_operator, is_owner) = {
            let c = db.get().await?;
            let locale = self.pages.locales.resolve(&**c, scope, None).await?.locale;
            self.display = self
                .pages
                .display
                .display(&**c, scope, scope.current_company(), locale)
                .await?;
            let held = bilibi_authz::effective_capabilities(&**c, scope).await?;
            let is_operator = match bilibi_tenancy::prove_operator(&**c, scope).await {
                Ok(_) => true,
                Err(Error::Forbidden) => false,
                Err(error) => return Err(error),
            };
            let is_owner = match bilibi_tenancy::prove_owner(&**c, scope).await {
                Ok(_) => true,
                Err(Error::Forbidden) => false,
                Err(error) => return Err(error),
            };
            (held, is_operator, is_owner)
        };
        let (order, traveller) = match self
            .pages
            .execution
            .get_order_traveller(db, scope, company, self.order_id)
            .await
        {
            Ok(pair) => pair,
            Err(crate::Error::OrderNotFound) => return Err(Error::NotFound),
            Err(error) => {
                if let Err(message) = os::refusal::<()>(Err(error))? {
                    self.pending_transition = None;
                    self.execution_draft.open = false;
                    self.execution_draft.clear_errors();
                    self.error = Some(message);
                }
                return Ok(());
            }
        };
        if order.status != crate::OrderStatus::Started {
            self.execution_draft.open = false;
            self.execution_draft.clear_errors();
        }
        if let Some(pid) = order.product_id {
            self.product_names =
                os::load_product_names_for(db, &self.pages.products, scope, &[pid]).await?;
        }
        self.selected = match (
            order.product_id,
            order.formula_version,
            order.routing_version,
        ) {
            (Some(pid), Some(fv), Some(rv)) => os::refusal(
                self.pages
                    .product_definition
                    .select_revisions(db, scope, company, pid, fv, rv)
                    .await
                    .map_err(crate::Error::from),
            )?
            .ok(),
            _ => None,
        };
        super::order_exec_page::load(self, db, scope, company, order.id).await?;
        self.history = os::refusal(
            self.pages
                .execution
                .order_history(db, scope, company, order.id)
                .await,
        )?
        .unwrap_or_default();
        let actor_ids: Vec<_> = self
            .history
            .iter()
            .flat_map(|fact| {
                let actor = history_principal(&fact.actor_type, &fact.actor_id);
                let operator = fact
                    .impersonator
                    .as_ref()
                    .and_then(|by| history_principal(by["kind"].as_str()?, by["id"].as_str()?));
                [actor, operator]
            })
            .flatten()
            .collect();
        if !actor_ids.is_empty() {
            let client = db.get().await?;
            let ranked = self
                .pages
                .directory
                .rank(&**client, scope, &actor_ids, &Query::default())
                .await
                .map_err(|_| Error::Internal)?;
            for id in actor_ids {
                self.history_actors.insert(id, ranked.label(id));
            }
        }

        if order.is_custom() {
            self.materials = os::refusal(
                self.pages
                    .inventory
                    .list_materials(db, scope, company, Some(500))
                    .await
                    .map_err(crate::Error::from),
            )?
            .unwrap_or_default();
            let mut item_ids: Vec<i64> = self.materials.iter().map(|m| m.item_id).collect();
            for run in &self.executions {
                item_ids.extend(run.inputs.iter().map(|line| line.item_id));
                item_ids.extend(run.outputs.iter().map(|line| line.item_id));
            }
            item_ids.sort_unstable();
            item_ids.dedup();
            if !item_ids.is_empty() {
                self.items = os::refusal(
                    self.pages
                        .inventory
                        .list_items_by_ids(db, scope, company, &item_ids)
                        .await
                        .map_err(crate::Error::from),
                )?
                .unwrap_or_default();
            }
            self.resources = os::refusal(
                self.pages
                    .product_definition
                    .list_resources(db, scope, company, Some(500))
                    .await
                    .map_err(crate::Error::from),
            )?
            .unwrap_or_default();
        } else {
            let mut item_ids: Vec<i64> = Vec::new();
            if let Some(selected) = &self.selected {
                item_ids.extend(selected.formula.lines.iter().map(|line| line.item_id));
            }
            for run in &self.executions {
                item_ids.extend(run.inputs.iter().map(|line| line.item_id));
                item_ids.extend(run.outputs.iter().map(|line| line.item_id));
            }
            item_ids.sort_unstable();
            item_ids.dedup();
            if !item_ids.is_empty() {
                self.items = os::refusal(
                    self.pages
                        .inventory
                        .list_items_by_ids(db, scope, company, &item_ids)
                        .await
                        .map_err(crate::Error::from),
                )?
                .unwrap_or_default();
                self.materials = os::refusal(
                    self.pages
                        .inventory
                        .list_materials_by_ids(db, scope, company, &item_ids)
                        .await
                        .map_err(crate::Error::from),
                )?
                .unwrap_or_default();
            }
            let mut resource_ids: Vec<i64> = self
                .executions
                .iter()
                .filter_map(|run| run.resource_id)
                .collect();
            if let Some(sel) = &self.selected {
                resource_ids.extend(
                    sel.routing
                        .operations
                        .iter()
                        .flat_map(|op| op.allowed_resource_ids.iter().copied()),
                );
            }
            if !resource_ids.is_empty() {
                self.resources = os::refusal(
                    self.pages
                        .product_definition
                        .list_resources_by_ids(db, scope, company, &resource_ids)
                        .await
                        .map_err(crate::Error::from),
                )?
                .unwrap_or_default();
            }
        }

        self.units = os::refusal(
            self.pages
                .inventory
                .list_units(db, scope, company, Some(500))
                .await
                .map_err(crate::Error::from),
        )?
        .unwrap_or_default();
        self.locations = os::refusal(
            self.pages
                .inventory
                .list_locations(db, scope, company, Some(500))
                .await
                .map_err(crate::Error::from),
        )?
        .unwrap_or_default();

        if let Ok(costs) = self
            .pages
            .inventory
            .order_cost_summary(db, scope, company, &order.code)
            .await
        {
            self.cost_summaries = Some(costs);
            if let Ok(settings) = self.pages.inventory.item_settings(db, scope, company).await {
                self.default_currency = settings.default_currency_code;
            }
        }
        self.wip_reliefs = os::refusal(
            self.pages
                .execution
                .list_order_wip_reliefs(db, scope, company, order.id)
                .await,
        )?
        .unwrap_or_default();

        self.load_acceptance(db, scope, &order).await?;
        self.load_time(db, scope, company).await?;

        let viewer = Viewer {
            capabilities: &held,
            operator: is_operator,
            owner: is_owner,
        };
        let record_kind = crate::records::ORDER_RECORD_KIND;
        self.panels = self
            .pages
            .panels
            .iter()
            .filter(|panel| panel.access.admits(&viewer))
            .map(|panel| OrderPanel {
                slot: panel.slot,
                spec: PanelSpec {
                    id: panel.id.clone(),
                    embed: panel.embed.into(),
                    path: [
                        ("id".into(), order.id.to_string()),
                        ("order_id".into(), order.id.to_string()),
                        ("company_id".into(), order.company_id.to_string()),
                        ("panel".into(), panel.id.clone()),
                        ("kind".into(), record_kind.into()),
                        ("kinds".into(), record_kind.into()),
                    ]
                    .into(),
                    query: HashMap::new(),
                },
            })
            .collect();
        self.exec_columns
            .load(&self.executions, |e| e.id.to_string());
        if let Some(sel) = &self.selected {
            self.routing_columns
                .load(&sel.routing.operations, |op| op.code.clone());
            self.formula_columns
                .load(&sel.formula.lines, |l| format!("{}:{}", l.role, l.item_id));
        } else {
            self.custom_step_columns
                .load(&traveller.operations, |step| step.code.clone());
        }
        self.order = Some(order);
        self.traveller = Some(traveller);
        Ok(())
    }

    pub(super) async fn event(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        payload: &Value,
    ) -> Result<()> {
        self.success = None;
        let kind = s::text(payload, "type");
        match kind {
            "clear-flash" => return Ok(()),
            "page" | "filters" => {
                super::order_exec_page::apply(self, kind, payload)?;
                return self.load(db, scope).await;
            }
            "exec_grid" => {
                let _ = self.exec_columns.handle(
                    &bilibi_ui::params::string_values_checked(
                        payload,
                        bilibi_ui::params::FIELD_LIMIT,
                    )
                    .map_err(Error::refused)?,
                );
                return Ok(());
            }
            "routing_grid" => {
                let _ = self.routing_columns.handle(
                    &bilibi_ui::params::string_values_checked(
                        payload,
                        bilibi_ui::params::FIELD_LIMIT,
                    )
                    .map_err(Error::refused)?,
                );
                return Ok(());
            }
            "formula_grid" => {
                let _ = self.formula_columns.handle(
                    &bilibi_ui::params::string_values_checked(
                        payload,
                        bilibi_ui::params::FIELD_LIMIT,
                    )
                    .map_err(Error::refused)?,
                );
                return Ok(());
            }
            "custom_steps_grid" => {
                let _ = self.custom_step_columns.handle(
                    &bilibi_ui::params::string_values_checked(
                        payload,
                        bilibi_ui::params::FIELD_LIMIT,
                    )
                    .map_err(Error::refused)?,
                );
                return Ok(());
            }
            "cancel_transition" => {
                self.pending_transition = None;
                return Ok(());
            }
            _ => {}
        }
        if self
            .handle_time_event(db, scope, credential, kind, payload)
            .await?
        {
            return Ok(());
        }
        let transition = matches!(
            kind,
            "request_release"
                | "request_start"
                | "request_end"
                | "confirm_release"
                | "confirm_start"
                | "confirm_end"
        );
        let permitted = if transition {
            s::can(db, scope, caps::MANAGE).await?
        } else {
            s::can(db, scope, caps::COMPLETE).await?
                && s::can(db, scope, "factory.inventory.production.post").await?
        };
        if !permitted {
            self.pending_transition = None;
            self.execution_draft.open = false;
            self.execution_draft.clear_errors();
            self.load(db, scope).await?;
            self.error = Some(bilibi_ui::forbidden(if transition {
                "manage production orders"
            } else {
                "record an execution"
            }));
            return Ok(());
        }
        self.error = None;
        match kind {
            "request_release" => {
                self.pending_transition = Some(PendingTransition::Release);
                return Ok(());
            }
            "request_start" => {
                self.pending_transition = Some(PendingTransition::Start);
                return Ok(());
            }
            "request_end" => {
                self.pending_transition = Some(PendingTransition::End);
                return Ok(());
            }
            "confirm_release" => {
                self.run_transition(
                    db,
                    scope,
                    credential,
                    "confirm_release",
                    "factory.production_execution.order.release",
                    "Production order released.",
                )
                .await?;
                return Ok(());
            }
            "confirm_start" => {
                self.run_transition(
                    db,
                    scope,
                    credential,
                    "confirm_start",
                    "factory.production_execution.order.start",
                    "Production order started.",
                )
                .await?;
                return Ok(());
            }
            "confirm_end" => {
                self.run_transition(
                    db,
                    scope,
                    credential,
                    "confirm_end",
                    "factory.production_execution.order.end",
                    "Production order ended and closed.",
                )
                .await?;
                return Ok(());
            }
            "open_execution" => {
                if self
                    .order
                    .as_ref()
                    .is_some_and(|o| o.status == crate::OrderStatus::Started)
                {
                    self.execution_draft.open_fresh(
                        self.selected.as_ref(),
                        self.traveller.as_ref(),
                        &self.locations,
                        &self.materials,
                        &self.display,
                    );
                } else {
                    self.execution_draft.open = false;
                    self.execution_draft.clear_errors();
                    self.error = Some(
                        "Start the production order before recording an operation execution."
                            .into(),
                    );
                }
                return Ok(());
            }
            "save_execution" => {
                if !self
                    .order
                    .as_ref()
                    .is_some_and(|o| o.status == crate::OrderStatus::Started)
                {
                    self.execution_draft.open = false;
                    self.execution_draft.clear_errors();
                    self.error = Some(
                        "Start the production order before recording an operation execution."
                            .into(),
                    );
                    return Ok(());
                }
                self.submit_execution(db, scope, credential).await?;
                return Ok(());
            }
            _ => {}
        }
        if self.execution_draft.handle_event(
            kind,
            payload,
            self.selected.as_ref(),
            &self.locations,
            &self.materials,
        )? {
            return Ok(());
        }
        Err(Error::Invalid)
    }

    async fn run_transition(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        event: &str,
        contract: &'static str,
        success_message: &str,
    ) -> Result<()> {
        self.pending_transition = None;
        let Some(company) = self.company else {
            self.error = Some("Company not found".into());
            return Ok(());
        };
        let mut input = json!({
            "company_id": company,
            "order_id": self.order_id,
        });
        if let Some(order) = &self.order {
            input["version"] = json!(order.version);
        }
        match os::submit_contract(
            &self.pages.contracts,
            db,
            scope,
            credential,
            event,
            contract,
            &input,
        )
        .await?
        {
            Ok(_) => {
                self.load(db, scope).await?;
                self.success = Some(success_message.into());
            }
            Err(message) => {
                self.load(db, scope).await?;
                self.error = Some(message);
            }
        }
        Ok(())
    }

    async fn submit_execution(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
    ) -> Result<()> {
        let Some(company) = self.company else {
            self.error = Some("Company not found".into());
            return Ok(());
        };
        let is_custom = self.order.as_ref().is_some_and(Order::is_custom);
        let Some(input) =
            self.execution_draft
                .build_input(company, self.order_id, is_custom, &self.display)
        else {
            return Ok(());
        };
        match os::submit_contract(
            &self.pages.contracts,
            db,
            scope,
            credential,
            "save_execution",
            "factory.production_execution.operation.complete",
            &input,
        )
        .await?
        {
            Ok(_) => {
                self.execution_draft.open = false;
                self.load(db, scope).await?;
                self.success = Some("Operation execution recorded.".into());
            }
            Err(message) => {
                let message = self
                    .execution_draft
                    .apply_submit_error(&message, self.can_override);
                self.error = Some(message);
            }
        }
        Ok(())
    }
}

pub(super) fn history_principal(kind: &str, id: &str) -> Option<PrincipalRef> {
    (kind == "user")
        .then(|| id.parse::<i64>().ok())
        .flatten()
        .and_then(|id| PrincipalRef::new(PrincipalKind::User, id).ok())
}
