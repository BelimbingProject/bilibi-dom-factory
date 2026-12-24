//! Revision label and searchable chooser loading for Factory's product panel.
use super::panel::ProductPanel;
use super::shared::{self as s, Result};
use bilibi_database::Db;
use bilibi_factory_inventory::{Item, Unit};
use bilibi_tenancy::Scope;

const CHOICE_PAGE: i64 = 50;

impl ProductPanel {
    pub(super) async fn load_labels(&mut self, db: &Db, scope: &Scope, company: i64) -> Result<()> {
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

    pub(super) async fn default_active_unit(&self, db: &Db, scope: &Scope) -> Result<Option<i64>> {
        let Some(company) = s::company(scope) else {
            return Ok(None);
        };
        let found = self
            .pages
            .inventory
            .search_unit_choices(db, scope, company, "", &[], 1)
            .await
            .map_err(crate::Error::from);
        Ok(s::refusal(found)?
            .ok()
            .and_then(|units| units.into_iter().find(|u| !u.retired))
            .map(|u| u.id))
    }

    pub(super) async fn default_active_resource(
        &self,
        db: &Db,
        scope: &Scope,
    ) -> Result<Option<i64>> {
        let Some(company) = s::company(scope) else {
            return Ok(None);
        };
        let found = self
            .pages
            .definitions
            .search_resources(db, scope, company, "", &[], 1)
            .await;
        Ok(s::refusal(found)?
            .ok()
            .and_then(|resources| resources.into_iter().find(|r| !r.retired))
            .map(|r| r.id))
    }

    pub(super) async fn load_choices(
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
}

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
