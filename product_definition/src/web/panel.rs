//! Factory's panel on the Core product page: the product's manufacturing
//! definition and its guided visual Formula & Routing revision editors.
use super::formula_editor::{self, FormulaEditor};
use super::routing_editor::{self, RoutingEditor};
use super::shared::{self as s, Notice, Result, Stack};
use super::Pages;
use crate::{contributions::MANAGE, Definition, FormulaRevision, Resource, RoutingRevision};
use askama::Template;
use bilibi_database::Db;
use bilibi_factory_inventory::{Item, Unit};
use bilibi_tenancy::Scope;
use bilibi_ui::{
    Alert, Button, ButtonVariant, Card, EmptyState, Fact, Facts, Form, Html, ListColumns,
    SectionHeading, StatusKind,
};
use serde_json::{json, Value};

const PRODUCT: &str = "product";
/// The root element the Core product page gives this embed: `product-panel-` and
/// the contribution ID (`factory/product_definition.product`) with `.` and `/` as `-`.
const PANEL: &str = "product-panel-factory-product_definition-product";

pub(super) struct ProductPanel {
    pages: Pages,
    product_id: i64,
    formulas_columns: ListColumns,
    routings_columns: ListColumns,
    definition: Option<Definition>,
    item: Option<Item>,
    /// Labels for revision rows. Loaded by id so a search page cannot hide them.
    label_items: Vec<Item>,
    label_units: Vec<Unit>,
    label_resources: Vec<Resource>,
    /// Chooser pages: search matches plus the values already chosen.
    definition_items: s::PickerChoices<Item>,
    formula_items: s::PickerChoices<Item>,
    formula_units: s::PickerChoices<Unit>,
    routing_items: Vec<Item>,
    routing_hold_items: s::PickerChoices<Item>,
    resources: Vec<Resource>,
    definition_item_query: String,
    formulas: Vec<FormulaRevision>,
    routings: Vec<RoutingRevision>,
    definition_draft: String,
    formula_editor: FormulaEditor,
    routing_editor: RoutingEditor,
    can_manage: bool,
    notice: Notice,
    saved: Option<&'static str>,
}

impl ProductPanel {
    pub(super) fn new(pages: &Pages, product_id: i64) -> Result<Self> {
        let revisions = |id: &str, body: &str| {
            s::mount_columns(
                id,
                vec![
                    s::column("version", "Version"),
                    s::column("body", body),
                    s::column("process_config", "Properties & config"),
                ],
            )
        };
        Ok(Self {
            pages: pages.clone(),
            product_id,
            formulas_columns: revisions("formula-revisions-table", "Ingredients & outputs")?,
            routings_columns: revisions("routing-revisions-table", "Operations & resources")?,
            definition: None,
            item: None,
            label_items: Vec::new(),
            label_units: Vec::new(),
            label_resources: Vec::new(),
            definition_items: s::PickerChoices::default(),
            formula_items: s::PickerChoices::default(),
            formula_units: s::PickerChoices::default(),
            routing_items: Vec::new(),
            routing_hold_items: s::PickerChoices::default(),
            resources: Vec::new(),
            definition_item_query: String::new(),
            formulas: Vec::new(),
            routings: Vec::new(),
            definition_draft: String::new(),
            formula_editor: FormulaEditor::default(),
            routing_editor: RoutingEditor::default(),
            can_manage: false,
            notice: Notice::default(),
            saved: None,
        })
    }

    async fn load(&mut self, db: &Db, scope: &Scope) -> Result<()> {
        self.can_manage = s::can(db, scope, MANAGE).await?;
        if !self.can_manage {
            self.formula_editor.open = false;
            self.formula_editor.clear_errors();
            self.routing_editor.open = false;
            self.routing_editor.clear_errors();
        }
        self.definition = None;
        self.item = None;
        self.label_items = Vec::new();
        self.label_units = Vec::new();
        self.label_resources = Vec::new();
        self.definition_items.clear();
        self.formula_items.clear();
        self.formula_units.clear();
        self.routing_items = Vec::new();
        self.routing_hold_items.clear();
        self.resources = Vec::new();
        self.formulas = Vec::new();
        self.routings = Vec::new();
        let Some(company) = s::company(scope) else {
            self.notice.fail("Company not found");
            return Ok(());
        };
        let facade = &self.pages.definitions;
        match facade
            .get_definition(db, scope, company, self.product_id)
            .await
        {
            Ok(definition) => self.definition = Some(definition),
            Err(crate::Error::DefinitionNotFound) => {}
            Err(error) => {
                if let Err(message) = s::refusal::<()>(Err(error))? {
                    self.notice.fail(message);
                }
                return Ok(());
            }
        }
        let Some(definition) = self.definition.clone() else {
            self.load_choices(db, scope, false, false).await?;
            return Ok(());
        };
        let item = self
            .pages
            .inventory
            .get_item(db, scope, company, definition.item_id)
            .await
            .map_err(crate::Error::from);
        self.item = s::refusal(item)?.ok();
        let formulas = facade
            .list_latest_formula_revisions(db, scope, company, self.product_id, Some(500))
            .await;
        let routings = facade
            .list_latest_routing_revisions(db, scope, company, self.product_id, Some(500))
            .await;
        match (s::refusal(formulas)?, s::refusal(routings)?) {
            (Ok(formulas), Ok(routings)) => {
                self.formulas = formulas;
                self.routings = routings;
                self.formulas_columns
                    .load(&self.formulas, |f| f.version.to_string());
                self.routings_columns
                    .load(&self.routings, |r| r.version.to_string());
            }
            (Err(message), _) | (_, Err(message)) => self.notice.fail(message),
        }
        self.load_labels(db, scope, company).await?;
        self.load_choices(
            db,
            scope,
            self.formula_editor.open,
            self.routing_editor.open,
        )
        .await?;
        Ok(())
    }

    pub(super) async fn refresh(&mut self, db: &bilibi_database::Db, scope: &Scope) -> Result<()> {
        self.load(db, scope).await
    }

    fn default_unit_id(&self) -> Option<i64> {
        self.formula_units
            .by_query
            .get("")
            .and_then(|units| units.iter().find(|u| !u.retired))
            .map(|u| u.id)
    }

    fn capture_queries(&mut self, kind: &str, payload: &Value) -> Result<()> {
        match kind {
            "search_definition_item" => {
                let posted = s::form(payload, PRODUCT)?;
                self.definition_item_query = s::pick(&posted, "item_query");
                self.definition_draft = s::pick(&posted, "item_id");
            }
            "routing_search" => {
                let posted = s::form(payload, "routing_search")?;
                self.routing_editor.item_query = s::pick(&posted, "item_query");
                self.routing_editor.resource_query = s::pick(&posted, "resource_query");
            }
            _ => {}
        }
        Ok(())
    }

    async fn load_labels(&mut self, db: &Db, scope: &Scope, company: i64) -> Result<()> {
        let mut item_ids = Vec::new();
        let mut unit_ids = Vec::new();
        let mut resource_ids = Vec::new();
        if let Some(definition) = &self.definition {
            push_id(&mut item_ids, definition.item_id);
        }
        for formula in &self.formulas {
            for line in &formula.lines {
                push_id(&mut item_ids, line.item_id);
                push_id(&mut unit_ids, line.unit_id);
            }
            hold_ids(&formula.process_config, &mut item_ids);
        }
        for routing in &self.routings {
            for step in &routing.operations {
                for id in step.inputs.iter().chain(&step.outputs) {
                    push_id(&mut item_ids, *id);
                }
                for id in &step.allowed_resource_ids {
                    push_id(&mut resource_ids, *id);
                }
            }
            hold_ids(&routing.process_config, &mut item_ids);
        }
        if !item_ids.is_empty() {
            let found = self
                .pages
                .inventory
                .list_items_by_ids(db, scope, company, &item_ids)
                .await
                .map_err(crate::Error::from);
            if let Ok(items) = s::refusal(found)? {
                self.label_items = items;
            }
        }
        if !unit_ids.is_empty() {
            let limit = i64::try_from(unit_ids.len()).unwrap_or(500).clamp(1, 500);
            let found = self
                .pages
                .inventory
                .search_unit_choices(db, scope, company, "", &unit_ids, limit)
                .await
                .map_err(crate::Error::from);
            if let Ok(units) = s::refusal(found)? {
                self.label_units = units;
            }
        }
        if !resource_ids.is_empty() {
            let found = self
                .pages
                .definitions
                .list_resources_by_ids(db, scope, company, &resource_ids)
                .await;
            if let Ok(resources) = s::refusal(found)? {
                self.label_resources = resources;
            }
        }
        Ok(())
    }

    async fn load_item_picker(
        &self,
        db: &Db,
        scope: &Scope,
        company: i64,
        queries: Vec<String>,
        selected_ids: Vec<i64>,
    ) -> Result<s::PickerChoices<Item>> {
        let mut out = s::PickerChoices::default();
        for query in queries {
            let found = self
                .pages
                .inventory
                .search_item_choices(db, scope, company, &query, &[], CHOICE_PAGE)
                .await
                .map_err(crate::Error::from);
            if let Ok(items) = s::refusal(found)? {
                out.by_query.insert(query, items);
            }
        }
        if !selected_ids.is_empty() {
            let found = self
                .pages
                .inventory
                .list_items_by_ids(db, scope, company, &selected_ids)
                .await
                .map_err(crate::Error::from);
            if let Ok(items) = s::refusal(found)? {
                out.selected = items;
            }
        }
        Ok(out)
    }

    async fn load_unit_picker(
        &self,
        db: &Db,
        scope: &Scope,
        company: i64,
        queries: Vec<String>,
        selected_ids: Vec<i64>,
    ) -> Result<s::PickerChoices<Unit>> {
        let mut out = s::PickerChoices::default();
        for query in queries {
            let found = self
                .pages
                .inventory
                .search_unit_choices(db, scope, company, &query, &[], CHOICE_PAGE)
                .await
                .map_err(crate::Error::from);
            if let Ok(units) = s::refusal(found)? {
                out.by_query.insert(query, units);
            }
        }
        if !selected_ids.is_empty() {
            let limit = i64::try_from(selected_ids.len())
                .unwrap_or(500)
                .clamp(1, 500);
            let found = self
                .pages
                .inventory
                .search_unit_choices(db, scope, company, "", &selected_ids, limit)
                .await
                .map_err(crate::Error::from);
            if let Ok(units) = s::refusal(found)? {
                out.selected = units;
            }
        }
        Ok(out)
    }

    async fn load_choices(
        &mut self,
        db: &Db,
        scope: &Scope,
        formula: bool,
        routing: bool,
    ) -> Result<()> {
        self.definition_items.clear();
        self.formula_items.clear();
        self.formula_units.clear();
        self.routing_items.clear();
        self.routing_hold_items.clear();
        self.resources.clear();
        let Some(company) = s::company(scope) else {
            return Ok(());
        };
        if self.definition.is_none() {
            let queries = unique_queries([self.definition_item_query.as_str()]);
            let selected = parse_id(&self.definition_draft)
                .into_iter()
                .collect::<Vec<_>>();
            self.definition_items = self
                .load_item_picker(db, scope, company, queries, selected)
                .await?;
            return Ok(());
        }
        if formula {
            let formula_item_queries = unique_queries(
                self.formula_editor
                    .inputs
                    .iter()
                    .chain(&self.formula_editor.outputs)
                    .map(|line| line.item_query.as_str())
                    .chain(
                        self.formula_editor
                            .process
                            .hold_rules
                            .iter()
                            .map(|rule| rule.item_query.as_str()),
                    ),
            );
            let formula_items = draft_ids(
                self.formula_editor
                    .inputs
                    .iter()
                    .chain(&self.formula_editor.outputs)
                    .filter_map(|line| parse_id(&line.item_id))
                    .chain(
                        self.formula_editor
                            .process
                            .hold_rules
                            .iter()
                            .filter_map(|rule| parse_id(&rule.item_id)),
                    ),
            );
            let formula_unit_queries = unique_queries(
                std::iter::once("").chain(
                    self.formula_editor
                        .inputs
                        .iter()
                        .chain(&self.formula_editor.outputs)
                        .map(|line| line.unit_query.as_str()),
                ),
            );
            let formula_units = draft_ids(
                self.formula_editor
                    .inputs
                    .iter()
                    .chain(&self.formula_editor.outputs)
                    .filter_map(|line| parse_id(&line.unit_id)),
            );
            self.formula_items = self
                .load_item_picker(db, scope, company, formula_item_queries, formula_items)
                .await?;
            self.formula_units = self
                .load_unit_picker(db, scope, company, formula_unit_queries, formula_units)
                .await?;
        }
        if routing {
            let routing_step_items = draft_ids(
                self.routing_editor
                    .steps
                    .iter()
                    .flat_map(|step| step.inputs.iter().chain(&step.outputs))
                    .filter_map(|id| parse_id(id)),
            );
            let routing_resources = draft_ids(
                self.routing_editor
                    .steps
                    .iter()
                    .flat_map(|step| step.allowed_resource_ids.iter())
                    .filter_map(|id| parse_id(id)),
            );
            let routing_hold_queries = unique_queries(
                self.routing_editor
                    .process
                    .hold_rules
                    .iter()
                    .map(|rule| rule.item_query.as_str()),
            );
            let routing_hold_ids = draft_ids(
                self.routing_editor
                    .process
                    .hold_rules
                    .iter()
                    .filter_map(|rule| parse_id(&rule.item_id)),
            );
            let routing_item_query = self.routing_editor.item_query.clone();
            let routing_resource_query = self.routing_editor.resource_query.clone();
            let found = self
                .pages
                .inventory
                .search_item_choices(
                    db,
                    scope,
                    company,
                    &routing_item_query,
                    &routing_step_items,
                    choice_limit(routing_step_items.len()),
                )
                .await
                .map_err(crate::Error::from);
            if let Ok(items) = s::refusal(found)? {
                self.routing_items = items;
            }
            self.routing_hold_items = self
                .load_item_picker(db, scope, company, routing_hold_queries, routing_hold_ids)
                .await?;
            let found = self
                .pages
                .definitions
                .search_resources(
                    db,
                    scope,
                    company,
                    &routing_resource_query,
                    &routing_resources,
                    choice_limit(routing_resources.len()),
                )
                .await;
            if let Ok(resources) = s::refusal(found)? {
                self.resources = resources;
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
        self.notice.begin();
        self.notice.error = None;
        self.saved = None;
        let kind = s::text(payload, "type").ok_or(bilibi_database::Error::Invalid)?;
        match kind {
            "clear-flash" => return Ok(()),
            "grid_formulas" => {
                s::grid(&mut self.formulas_columns, payload)?;
                return Ok(());
            }
            "grid_routings" => {
                s::grid(&mut self.routings_columns, payload)?;
                return Ok(());
            }
            _ => {}
        }
        if !s::can(db, scope, MANAGE).await? {
            self.load(db, scope).await?;
            self.notice.fail(bilibi_ui::forbidden("manage definitions"));
            return Ok(());
        }
        self.capture_queries(kind, payload)?;
        let want_formula = self.formula_editor.open || kind.starts_with("formula");
        let want_routing = self.routing_editor.open || kind.starts_with("routing");
        if matches!(
            kind,
            "formula_open"
                | "formula_add_input"
                | "formula_add_output"
                | "routing_open"
                | "search_definition_item"
        ) {
            self.load_choices(db, scope, want_formula, want_routing)
                .await?;
        }
        match kind {
            "search_definition_item" => return Ok(()),
            "create_definition" => {
                self.create_definition(db, scope, credential, payload)
                    .await?;
                return Ok(());
            }
            "publish_formula" => {
                self.publish_formula(db, scope, credential).await?;
                return Ok(());
            }
            "publish_routing" => {
                self.publish_routing(db, scope, credential).await?;
                return Ok(());
            }
            _ => {}
        }
        let Some(definition) = self.definition.clone() else {
            return Err(bilibi_database::Error::Invalid);
        };
        let default_unit = self.default_unit_id();
        if self.formula_editor.handle_draft_event(
            kind,
            payload,
            &definition,
            default_unit,
            &self.formulas,
        )? {
            self.load_choices(
                db,
                scope,
                self.formula_editor.open,
                self.routing_editor.open,
            )
            .await?;
            return Ok(());
        }
        let latest_formula = self.formulas.last();
        if self.routing_editor.handle_draft_event(
            kind,
            payload,
            &definition,
            latest_formula,
            &self.resources,
            &self.routings,
        )? {
            self.load_choices(
                db,
                scope,
                self.formula_editor.open,
                self.routing_editor.open,
            )
            .await?;
            return Ok(());
        }
        Err(bilibi_database::Error::Invalid)
    }

    async fn create_definition(
        &mut self,
        db: &mut bilibi_database::Db,
        scope: &Scope,
        credential: &str,
        payload: &Value,
    ) -> Result<()> {
        let posted = s::form(payload, PRODUCT)?;
        let draft = s::pick(&posted, "item_id");
        let Some(company) = s::company(scope) else {
            self.definition_draft = draft;
            self.notice.fail("Company not found");
            return Ok(());
        };
        let Some(item_id) = draft.trim().parse::<i64>().ok().filter(|id| *id > 0) else {
            self.definition_draft = draft;
            self.load(db, scope).await?;
            self.notice.fail("Item not found");
            return Ok(());
        };
        let input = json!({
            "company_id": company,
            "product_id": self.product_id,
            "item_id": item_id,
        });
        match s::submit_contract(
            &self.pages.contracts,
            db,
            scope,
            credential,
            "create_definition",
            "factory.product_definition.definition.create",
            &input,
        )
        .await?
        {
            Ok(_) => {
                self.definition_draft = String::new();
                self.load(db, scope).await?;
                self.saved = Some("Product definition created.");
            }
            Err(message) => {
                self.definition_draft = draft;
                self.load(db, scope).await?;
                self.notice.fail(message);
            }
        }
        Ok(())
    }

    async fn publish_formula(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
    ) -> Result<()> {
        let Some(company) = s::company(scope) else {
            self.notice.fail("Company not found");
            return Ok(());
        };
        let Some(definition) = self.definition.clone() else {
            self.notice.fail("Product definition not found");
            return Ok(());
        };
        let Some(input) = self
            .formula_editor
            .build_publish_input(company, &definition)
        else {
            return Ok(());
        };
        match s::submit_contract(
            &self.pages.contracts,
            db,
            scope,
            credential,
            "publish_formula",
            "factory.product_definition.formula.publish",
            &input,
        )
        .await?
        {
            Ok(_) => {
                self.formula_editor = FormulaEditor::default();
                self.load(db, scope).await?;
                self.saved = Some("Formula revision published.");
            }
            Err(message) => {
                self.load(db, scope).await?;
                self.notice.fail(message);
            }
        }
        Ok(())
    }

    async fn publish_routing(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
    ) -> Result<()> {
        let Some(company) = s::company(scope) else {
            self.notice.fail("Company not found");
            return Ok(());
        };
        let Some(definition) = self.definition.clone() else {
            self.notice.fail("Product definition not found");
            return Ok(());
        };
        let Some(input) = self
            .routing_editor
            .build_publish_input(company, &definition)
        else {
            return Ok(());
        };
        match s::submit_contract(
            &self.pages.contracts,
            db,
            scope,
            credential,
            "publish_routing",
            "factory.product_definition.routing.publish",
            &input,
        )
        .await?
        {
            Ok(_) => {
                self.routing_editor = RoutingEditor::default();
                self.load(db, scope).await?;
                self.saved = Some("Routing revision published.");
            }
            Err(message) => {
                self.load(db, scope).await?;
                self.notice.fail(message);
            }
        }
        Ok(())
    }

    fn definition_form(&self) -> Result<Html> {
        let picker = s::search_picker(
            "product-item-id",
            PRODUCT,
            "item_id",
            "item_query",
            "Output item",
            &self.definition_draft,
            &self.definition_item_query,
            self.definition_items
                .item_choices(&self.definition_item_query),
            self.definition_items.item_label(&self.definition_draft),
            Vec::new(),
        )?;
        let submit = s::render(Button {
            id: "create-definition-submit",
            variant: ButtonVariant::Primary,
            button_type: "submit",
            body: Html::text("Create product definition"),
            ..Button::default()
        })?;
        let form = Form {
            id: "product-form",
            event: "search_definition_item",
            change: true,
            body: picker,
            actions: submit,
            ..Form::default()
        };
        form.submit_event("create_definition")
            .map_err(|_| bilibi_database::Error::Internal)
    }

    fn definition_card(&self) -> Result<Html> {
        let body = if let Some(definition) = &self.definition {
            let label = match &self.item {
                Some(item) => format!("{} — {}", item.sku, item.title),
                None => format!("Item {}", definition.item_id),
            };
            s::render(Facts {
                id: "product-definition-facts",
                items: vec![
                    Fact {
                        title: "Output item",
                        id: "product-definition-item",
                        value: Html::text(&label),
                    },
                    Fact {
                        title: "Formula revisions",
                        id: "product-definition-formula-count",
                        value: Html::text(&self.formulas.len().to_string()),
                    },
                    Fact {
                        title: "Routing revisions",
                        id: "product-definition-routing-count",
                        value: Html::text(&self.routings.len().to_string()),
                    },
                ],
            })?
        } else if self.can_manage {
            self.definition_form()?
        } else {
            s::render(EmptyState::missing(
                "No product definition",
                "Factory has not defined how this product is made.",
            ))?
        };
        s::render(Card {
            id: "product-definition",
            title: "Factory",
            body,
            ..Card::default()
        })
    }

    fn formulas_card(&self) -> Result<Html> {
        let rows = formula_editor::revision_rows(
            &self.formulas,
            &self.label_items,
            &self.label_units,
            self.can_manage,
        )?;
        let table = s::table_in(
            PANEL,
            "formula-revisions-table",
            "grid_formulas",
            "Formula revisions",
            &self.formulas_columns,
            rows,
            self.can_manage,
            (
                "No formulas",
                "Publish a formula revision to define ingredients, outputs, and BOM properties.",
            ),
        )?;
        let actions = if self.can_manage && !self.formula_editor.open {
            s::render(Button {
                id: "formula-new-revision",
                variant: ButtonVariant::Primary,
                button_type: "button",
                event: "formula_open",
                body: Html::text("New formula revision"),
                ..Button::default()
            })?
        } else {
            Html::EMPTY
        };
        let mut parts = vec![
            s::render(SectionHeading {
                id: "formula-revisions-heading",
                title: "Product formulas",
                count: Some(self.formulas.len()),
                actions,
                ..SectionHeading::default()
            })?,
            s::render(Card {
                id: "formula-revisions",
                inner_class: "p-0",
                body: table,
                ..Card::default()
            })?,
        ];
        if self.can_manage && self.formula_editor.open {
            parts.push(
                self.formula_editor
                    .render_editor(&self.formula_items, &self.formula_units)?,
            );
        }
        s::render(Stack { parts })
    }

    fn routings_card(&self, definition: &Definition) -> Result<Html> {
        let rows = routing_editor::revision_rows(
            &self.routings,
            &self.label_items,
            &self.label_resources,
            self.can_manage,
        )?;
        let table = s::table_in(
            PANEL,
            "routing-revisions-table",
            "grid_routings",
            "Routing revisions",
            &self.routings_columns,
            rows,
            self.can_manage,
            (
                "No routings",
                "Publish a routing revision to define operation steps and allowed resources.",
            ),
        )?;
        let actions = if self.can_manage && !self.routing_editor.open {
            s::render(Button {
                id: "routing-new-revision",
                variant: ButtonVariant::Primary,
                button_type: "button",
                event: "routing_open",
                body: Html::text("New routing revision"),
                ..Button::default()
            })?
        } else {
            Html::EMPTY
        };
        let mut parts = vec![
            s::render(SectionHeading {
                id: "routing-revisions-heading",
                title: "Product routings",
                count: Some(self.routings.len()),
                actions,
                ..SectionHeading::default()
            })?,
            s::render(Card {
                id: "routing-revisions",
                inner_class: "p-0",
                body: table,
                ..Card::default()
            })?,
        ];
        if self.can_manage && self.routing_editor.open {
            parts.push(self.routing_editor.render_editor(
                definition,
                &self.routing_items,
                &self.routing_hold_items,
                &self.resources,
                self.formulas.last(),
            )?);
        }
        s::render(Stack { parts })
    }

    pub(super) fn view(&self) -> Result<String> {
        let mut parts = Vec::new();
        let error = self.notice.alert("definition-error")?;
        if !error.as_str().is_empty() {
            parts.push(error);
        }
        if let Some(message) = self.saved {
            parts.push(s::render(Alert {
                kind: StatusKind::Success,
                id: "definition-saved",
                class: "mt-4",
                body: Html::text(message),
            })?);
        }
        parts.push(self.definition_card()?);
        if let Some(definition) = &self.definition {
            parts.push(self.formulas_card()?);
            parts.push(self.routings_card(definition)?);
        }
        Ok(s::render(Panel {
            id: PANEL,
            body: s::render(Stack { parts })?,
        })?
        .as_str()
        .to_owned())
    }
}

#[derive(Template)]
#[template(
    source = r#"<div id="{{ id }}" data-target="{{ id }}" class="space-y-5">{{ body|safe }}</div>"#,
    ext = "html"
)]
struct Panel<'a> {
    id: &'a str,
    body: Html,
}

const CHOICE_PAGE: i64 = 50;

fn choice_limit(selected: usize) -> i64 {
    (CHOICE_PAGE + i64::try_from(selected).unwrap_or(500)).clamp(1, 500)
}

fn parse_id(value: &str) -> Option<i64> {
    value.trim().parse::<i64>().ok().filter(|id| *id > 0)
}

fn push_id(ids: &mut Vec<i64>, id: i64) {
    if id > 0 && !ids.contains(&id) {
        ids.push(id);
    }
}

fn draft_ids(values: impl IntoIterator<Item = i64>) -> Vec<i64> {
    let mut ids = Vec::new();
    for id in values {
        push_id(&mut ids, id);
    }
    ids
}

fn hold_ids(config: &serde_json::Map<String, serde_json::Value>, ids: &mut Vec<i64>) {
    let Some(rules) = config
        .get("material_hold_rules")
        .and_then(|value| value.as_object())
    else {
        return;
    };
    for key in rules.keys() {
        if let Ok(id) = key.parse::<i64>() {
            push_id(ids, id);
        }
    }
}

fn unique_queries<'a>(values: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let mut queries = Vec::new();
    for raw in values {
        let key = s::query_key(raw);
        if !queries.contains(&key) {
            queries.push(key);
        }
    }
    queries
}
