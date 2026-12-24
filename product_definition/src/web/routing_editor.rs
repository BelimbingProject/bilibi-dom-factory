//! Guided visual Routing Steps & Resources editor for Factory's product panel.
//! Replaces raw JSON editing with structured, validated operation step forms
//! using Platform base/ui components only (`RecordPicker`, `Field`, `MultiSelect`,
//! `Form`, `ErrorSummary`, `Fold`, `Alert`).
use super::shared::{
    self as s, errors_for, grid_field, hidden_row, icon_action, push_error, render, ButtonRow,
    Grid2, PickerChoices, ProcessConfigDraft, ProcessEvents, PropertyDraft, Result, RowBox, Stack,
    SubSection, ToleranceDraft,
};
use crate::{Definition, FormulaRevision, Resource, RoutingRevision};
use bilibi_factory_inventory::Item;
use bilibi_ui::{
    Alert, Button, ButtonVariant, Choice, EmptyState, ErrorSummary, FlexRow, Html, MultiSelect,
    StatusKind,
};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};

#[derive(Clone, Debug, Default)]
pub(super) struct StepDraft {
    pub(super) sequence: String,
    pub(super) code: String,
    pub(super) inputs: Vec<String>,
    pub(super) outputs: Vec<String>,
    pub(super) allowed_resource_ids: Vec<String>,
}

#[derive(Clone, Debug, Default)]
pub(super) struct RoutingEditor {
    pub(super) open: bool,
    pub(super) based_on: Option<i32>,
    pub(super) steps: Vec<StepDraft>,
    pub(super) process: ProcessConfigDraft,
    pub(super) item_query: String,
    pub(super) resource_query: String,
    pub(super) errors: HashMap<String, Vec<String>>,
    pub(super) summary: ErrorSummary,
}

impl RoutingEditor {
    pub(super) fn seed_blank(
        &mut self,
        definition: &Definition,
        latest_formula: Option<&FormulaRevision>,
        resources: &[Resource],
    ) {
        self.based_on = None;
        let inputs = latest_formula
            .map(|f| {
                f.lines
                    .iter()
                    .filter(|l| l.role == "input")
                    .map(|l| l.item_id.to_string())
                    .collect::<HashSet<_>>()
                    .into_iter()
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let default_resource = resources
            .iter()
            .find(|r| !r.retired)
            .map(|r| vec![r.id.to_string()])
            .unwrap_or_default();
        self.steps = vec![StepDraft {
            sequence: "10".into(),
            code: String::new(),
            inputs,
            outputs: vec![definition.item_id.to_string()],
            allowed_resource_ids: default_resource,
        }];
        self.process = ProcessConfigDraft::default();
        self.clear_errors();
    }

    pub(super) fn load_from_revision(&mut self, revision: &RoutingRevision) {
        self.open = true;
        self.based_on = Some(revision.version);
        self.steps = revision
            .operations
            .iter()
            .map(|op| StepDraft {
                sequence: op.sequence.to_string(),
                code: op.code.clone(),
                inputs: op.inputs.iter().map(i64::to_string).collect(),
                outputs: op.outputs.iter().map(i64::to_string).collect(),
                allowed_resource_ids: op.allowed_resource_ids.iter().map(i64::to_string).collect(),
            })
            .collect();
        self.process = ProcessConfigDraft::from_map(&revision.process_config);
        self.clear_errors();
    }

    pub(super) fn clear_errors(&mut self) {
        self.errors.clear();
        self.summary = ErrorSummary::new("routing-error-summary");
    }

    fn next_sequence(&self) -> i64 {
        self.steps
            .iter()
            .filter_map(|step| step.sequence.trim().parse::<i64>().ok())
            .max()
            .map_or(10, |max| max + 10)
    }

    pub(super) fn handle_draft_event(
        &mut self,
        kind: &str,
        payload: &Value,
        definition: &Definition,
        latest_formula: Option<&FormulaRevision>,
        resources: &[Resource],
        revisions: &[RoutingRevision],
    ) -> Result<bool> {
        match kind {
            "routing_open" => {
                self.open = true;
                if self.steps.is_empty() {
                    self.seed_blank(definition, latest_formula, resources);
                }
                self.clear_errors();
            }
            "routing_close" => {
                self.open = false;
                self.clear_errors();
            }
            "routing_clone" => {
                let version = s::id(payload).and_then(|v| i32::try_from(v).ok());
                if let Some(rev) = version.and_then(|v| revisions.iter().find(|r| r.version == v)) {
                    self.load_from_revision(rev);
                }
            }
            "routing_add_step" => {
                let seq = self.next_sequence();
                self.steps.push(StepDraft {
                    sequence: seq.to_string(),
                    ..StepDraft::default()
                });
            }
            "routing_remove_step" => {
                if let Some(idx) = s::row_index(payload, "row") {
                    if idx < self.steps.len() {
                        self.steps.remove(idx);
                        self.clear_errors();
                    }
                }
            }
            "routing_move_up" => {
                if let Some(idx) = s::row_index(payload, "row") {
                    if idx > 0 && idx < self.steps.len() {
                        self.steps.swap(idx - 1, idx);
                        let (left, right) = self.steps.split_at_mut(idx);
                        std::mem::swap(&mut left[idx - 1].sequence, &mut right[0].sequence);
                        self.clear_errors();
                    }
                }
            }
            "routing_move_down" => {
                if let Some(idx) = s::row_index(payload, "row") {
                    if idx + 1 < self.steps.len() {
                        self.steps.swap(idx, idx + 1);
                        let (left, right) = self.steps.split_at_mut(idx + 1);
                        std::mem::swap(&mut left[idx].sequence, &mut right[0].sequence);
                        self.clear_errors();
                    }
                }
            }
            "routing_change_step" => {
                let posted = s::form(payload, "step")?;
                if let Some(idx) = posted.get("row").and_then(|v| v.parse::<usize>().ok()) {
                    if let Some(step) = self.steps.get_mut(idx) {
                        step.sequence = s::pick(&posted, "sequence");
                        step.code = s::pick(&posted, "code");
                        step.inputs = s::form_list(payload, "step[inputs][]");
                        step.outputs = s::form_list(payload, "step[outputs][]");
                        step.allowed_resource_ids =
                            s::form_list(payload, "step[allowed_resource_ids][]");
                    }
                }
            }
            "routing_add_prop" => {
                self.process.properties.push(PropertyDraft::default());
            }
            "routing_remove_prop" => {
                if let Some(idx) = s::row_index(payload, "row") {
                    if idx < self.process.properties.len() {
                        self.process.properties.remove(idx);
                        self.clear_errors();
                    }
                }
            }
            "routing_change_prop" => {
                let posted = s::form(payload, "prop")?;
                if let Some(idx) = posted.get("row").and_then(|v| v.parse::<usize>().ok()) {
                    if let Some(row) = self.process.properties.get_mut(idx) {
                        row.key = s::pick(&posted, "key");
                        row.label = s::pick(&posted, "label");
                        row.value = s::pick(&posted, "value");
                        row.unit = s::pick(&posted, "unit");
                        row.min = s::pick(&posted, "min");
                        row.max = s::pick(&posted, "max");
                    }
                }
            }
            "routing_change_family" => {
                let posted = s::form(payload, "cfg")?;
                self.process.process_family = s::pick(&posted, "process_family");
            }
            "routing_add_tol" => {
                self.process.tolerances.push(ToleranceDraft::default());
            }
            "routing_remove_tol" => {
                if let Some(idx) = s::row_index(payload, "row") {
                    if idx < self.process.tolerances.len() {
                        self.process.tolerances.remove(idx);
                        self.clear_errors();
                    }
                }
            }
            "routing_change_tol" => {
                let posted = s::form(payload, "tol")?;
                if let Some(idx) = posted.get("row").and_then(|v| v.parse::<usize>().ok()) {
                    if let Some(row) = self.process.tolerances.get_mut(idx) {
                        row.key = s::pick(&posted, "key");
                        row.value = s::pick(&posted, "value");
                    }
                }
            }
            "routing_add_hold" => {
                self.process.hold_rules.push(s::HoldRuleDraft::default());
            }
            "routing_remove_hold" => {
                if let Some(idx) = s::row_index(payload, "row") {
                    if idx < self.process.hold_rules.len() {
                        self.process.hold_rules.remove(idx);
                        self.clear_errors();
                    }
                }
            }
            "routing_search" => {}
            "routing_change_hold" => {
                let posted = s::form(payload, "hold")?;
                if let Some(idx) = posted.get("row").and_then(|v| v.parse::<usize>().ok()) {
                    if let Some(row) = self.process.hold_rules.get_mut(idx) {
                        row.item_id = s::pick(&posted, "item_id");
                        if posted.contains_key("item_query") {
                            row.item_query = s::pick(&posted, "item_query");
                        }
                        row.hours = s::pick(&posted, "hours");
                    }
                }
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    pub(super) fn build_publish_input(
        &mut self,
        company_id: i64,
        definition: &Definition,
    ) -> Option<Value> {
        self.clear_errors();
        if self.steps.is_empty() {
            push_error(
                &mut self.summary,
                &mut self.errors,
                "routing-add-step",
                "Add at least one operation step before publishing.",
            );
            return None;
        }
        let mut operations = Vec::new();
        let mut seen_codes = HashSet::new();
        let mut seen_seqs = HashSet::new();
        for (idx, step) in self.steps.iter().enumerate() {
            let dom = format!("routing-step-{idx}");
            let code = step.code.trim();
            if code.is_empty() {
                push_error(
                    &mut self.summary,
                    &mut self.errors,
                    &format!("{dom}-code"),
                    format!("Step {}: operation code cannot be blank.", idx + 1),
                );
            } else if !seen_codes.insert(code.to_owned()) {
                push_error(
                    &mut self.summary,
                    &mut self.errors,
                    &format!("{dom}-code"),
                    format!("Step {}: operation code '{code}' is duplicated.", idx + 1),
                );
            }
            let seq = match step.sequence.trim().parse::<i64>().ok().filter(|v| *v > 0) {
                Some(seq) => {
                    if !seen_seqs.insert(seq) {
                        push_error(
                            &mut self.summary,
                            &mut self.errors,
                            &format!("{dom}-seq"),
                            format!("Step {}: sequence {seq} is duplicated.", idx + 1),
                        );
                        None
                    } else {
                        Some(seq)
                    }
                }
                None => {
                    push_error(
                        &mut self.summary,
                        &mut self.errors,
                        &format!("{dom}-seq"),
                        format!("Step {}: sequence must be a positive integer.", idx + 1),
                    );
                    None
                }
            };
            let parse_ids = |values: &[String]| -> Vec<i64> {
                let mut seen = HashSet::new();
                values
                    .iter()
                    .filter_map(|v| v.trim().parse::<i64>().ok().filter(|id| *id > 0))
                    .filter(|id| seen.insert(*id))
                    .collect()
            };
            let inputs = parse_ids(&step.inputs);
            let outputs = parse_ids(&step.outputs);
            let allowed = parse_ids(&step.allowed_resource_ids);
            if outputs.is_empty() {
                push_error(
                    &mut self.summary,
                    &mut self.errors,
                    &format!("{dom}-outputs"),
                    format!("Step {}: select at least one output item.", idx + 1),
                );
            }
            if allowed.is_empty() {
                push_error(
                    &mut self.summary,
                    &mut self.errors,
                    &format!("{dom}-resources"),
                    format!("Step {}: select at least one allowed resource.", idx + 1),
                );
            }
            if let Some(sequence) = seq {
                if !code.is_empty() && !outputs.is_empty() && !allowed.is_empty() {
                    operations.push(json!({
                        "code": code,
                        "sequence": sequence,
                        "inputs": inputs,
                        "outputs": outputs,
                        "allowed_resource_ids": allowed,
                    }));
                }
            }
        }
        let process_config = self
            .process
            .to_value("routing", &mut self.summary, &mut self.errors);
        if !self.summary.items.is_empty() {
            return None;
        }
        Some(json!({
            "company_id": company_id,
            "product_id": definition.product_id,
            "operations": operations,
            "process_config": process_config,
        }))
    }

    fn compatibility_warning(
        &self,
        definition: &Definition,
        latest_formula: Option<&FormulaRevision>,
    ) -> Option<String> {
        let formula = latest_formula?;
        let f_inputs: HashSet<i64> = formula
            .lines
            .iter()
            .filter(|l| l.role == "input")
            .map(|l| l.item_id)
            .collect();
        let f_outputs: HashSet<i64> = formula
            .lines
            .iter()
            .filter(|l| l.role == "output")
            .map(|l| l.item_id)
            .collect();
        let mut produces_product = false;
        let mut extra_input = false;
        let mut extra_output = false;
        for step in &self.steps {
            for id in step.inputs.iter().filter_map(|v| v.parse::<i64>().ok()) {
                if !f_inputs.contains(&id) {
                    extra_input = true;
                }
            }
            for id in step.outputs.iter().filter_map(|v| v.parse::<i64>().ok()) {
                if id == definition.item_id {
                    produces_product = true;
                }
                if !f_outputs.contains(&id) {
                    extra_output = true;
                }
            }
        }
        let mut issues = Vec::new();
        if !produces_product {
            issues.push("no operation outputs the output item of this product definition");
        }
        if extra_input {
            issues.push("a step uses an input item not listed in the latest formula");
        }
        if extra_output {
            issues.push("a step produces an output item not listed in the latest formula");
        }
        if issues.is_empty() {
            None
        } else {
            Some(format!(
                "Formula v{} compatibility note: {}.",
                formula.version,
                issues.join("; ")
            ))
        }
    }

    pub(super) fn render_editor(
        &self,
        definition: &Definition,
        items: &[Item],
        hold_items: &PickerChoices<Item>,
        resources: &[Resource],
        latest_formula: Option<&FormulaRevision>,
    ) -> Result<Html> {
        if !self.open {
            return Ok(Html::EMPTY);
        }
        let item_choices: Vec<Choice> = items
            .iter()
            .map(|item| Choice::new(&item.title, item.id.to_string()).detail(&item.sku))
            .collect();
        let resource_choices: Vec<Choice> = resources
            .iter()
            .filter(|res| !res.retired)
            .map(|res| Choice::new(&res.name, res.id.to_string()).detail(&res.code))
            .collect();

        let mut parts = Vec::new();
        if !self.summary.items.is_empty() {
            parts.push(render(self.summary.clone())?);
        }
        if let Some(warning) = self.compatibility_warning(definition, latest_formula) {
            parts.push(render(Alert {
                kind: StatusKind::Warning,
                id: "routing-compatibility-warning",
                class: "",
                body: Html::text(&warning),
            })?);
        }

        let mut step_rows = Vec::new();
        let count = self.steps.len();
        for (idx, step) in self.steps.iter().enumerate() {
            let dom = format!("routing-step-{idx}");
            let mut body = hidden_row("step", &dom, idx)?;
            let mut seq = grid_field(
                format!("{dom}-seq"),
                "step[sequence]".into(),
                "Sequence",
                &step.sequence,
            )
            .required();
            seq.attrs.extra.push(("inputmode".into(), "numeric".into()));
            seq.errors = errors_for(&self.errors, &format!("{dom}-seq"));
            let mut code = grid_field(
                format!("{dom}-code"),
                "step[code]".into(),
                "Operation code",
                &step.code,
            )
            .placeholder("Example: MIX, COAT, PACK")
            .required();
            code.errors = errors_for(&self.errors, &format!("{dom}-code"));
            body.push(&render(Grid2 {
                parts: vec![render(seq)?, render(code)?],
            })?);

            let mut inputs_picker = MultiSelect::new(format!("{dom}-inputs"), "step[inputs]")
                .label("Input items (optional)")
                .placeholder("Select input items")
                .wrap_chips()
                .options(item_choices.clone())
                .values(step.inputs.clone());
            inputs_picker.wrapper_class = String::new();

            let mut outputs_picker = MultiSelect::new(format!("{dom}-outputs"), "step[outputs]")
                .label("Output items")
                .placeholder("Select output items")
                .wrap_chips()
                .required()
                .options(item_choices.clone())
                .values(step.outputs.clone());
            outputs_picker.wrapper_class = String::new();
            outputs_picker.errors = errors_for(&self.errors, &format!("{dom}-outputs"));

            body.push(&render(Grid2 {
                parts: vec![render(inputs_picker)?, render(outputs_picker)?],
            })?);

            let mut resources_picker =
                MultiSelect::new(format!("{dom}-resources"), "step[allowed_resource_ids]")
                    .label("Allowed resources")
                    .placeholder("Select resources that can run this step")
                    .wrap_chips()
                    .required()
                    .options(resource_choices.clone())
                    .values(step.allowed_resource_ids.clone());
            resources_picker.wrapper_class = String::new();
            resources_picker.errors = errors_for(&self.errors, &format!("{dom}-resources"));
            body.push(&render(resources_picker)?);

            let form_html = render(bilibi_ui::Form {
                id: &format!("{dom}-form"),
                event: "routing_change_step",
                change: true,
                body,
                ..bilibi_ui::Form::default()
            })?;

            let mut actions = Html::EMPTY;
            if idx > 0 {
                actions.push(&icon_action(
                    &format!("{dom}-up"),
                    "arrow-up",
                    "Move step up",
                    "routing_move_up",
                    "row",
                    &idx.to_string(),
                )?);
            }
            if idx + 1 < count {
                actions.push(&icon_action(
                    &format!("{dom}-down"),
                    "arrow-down",
                    "Move step down",
                    "routing_move_down",
                    "row",
                    &idx.to_string(),
                )?);
            }
            actions.push(&icon_action(
                &format!("{dom}-remove"),
                "trash",
                "Remove step",
                "routing_remove_step",
                "row",
                &idx.to_string(),
            )?);

            step_rows.push(render(RowBox {
                heading: &format!(
                    "Step {}{}",
                    idx + 1,
                    if step.code.trim().is_empty() {
                        String::new()
                    } else {
                        format!(" · {}", step.code.trim())
                    }
                ),
                actions,
                body: form_html,
            })?);
        }

        let item_search = grid_field(
            "routing-item-query".into(),
            "routing_search[item_query]".into(),
            "Find items",
            &self.item_query,
        )
        .placeholder("Search items…")
        .attr("data-debounce", "300");
        let resource_search = grid_field(
            "routing-resource-query".into(),
            "routing_search[resource_query]".into(),
            "Find resources",
            &self.resource_query,
        )
        .placeholder("Search resources…")
        .attr("data-debounce", "300");
        parts.push(render(bilibi_ui::Form {
            id: "routing-search-form",
            event: "routing_search",
            change: true,
            body: render(Grid2 {
                parts: vec![render(item_search)?, render(resource_search)?],
            })?,
            ..bilibi_ui::Form::default()
        })?);
        let add_step = render(Button {
            id: "routing-add-step",
            button_type: "button",
            event: "routing_add_step",
            body: Html::text("+ Add operation step"),
            ..Button::default()
        })?;
        parts.push(render(SubSection {
            title: "Operation steps",
            hint: "Define ordered steps, their inputs and outputs, and the resources allowed to run each step.",
            action: add_step,
            body: if step_rows.is_empty() {
                render(EmptyState::missing(
                    "No operation steps",
                    "Add at least one operation step to publish a routing revision.",
                ))?
            } else {
                render(Stack { parts: step_rows })?
            },
        })?);

        parts.push(self.process.render_properties_section(
            "routing",
            "routing_add_prop",
            "routing_change_prop",
            "routing_remove_prop",
            &self.errors,
        )?);

        parts.push(self.process.render_process_fold(
            "routing",
            hold_items,
            ProcessEvents {
                change_family: "routing_change_family",
                add_tolerance: "routing_add_tol",
                change_tolerance: "routing_change_tol",
                remove_tolerance: "routing_remove_tol",
                add_hold: "routing_add_hold",
                change_hold: "routing_change_hold",
                remove_hold: "routing_remove_hold",
            },
            &self.errors,
        )?);

        let mut actions = render(Button {
            id: "publish-routing-submit",
            variant: ButtonVariant::Primary,
            button_type: "button",
            event: "publish_routing",
            body: Html::text("Publish routing version"),
            ..Button::default()
        })?;
        actions.push(&render(Button {
            id: "routing-editor-close",
            button_type: "button",
            event: "routing_close",
            body: Html::text("Cancel"),
            ..Button::default()
        })?);
        parts.push(render(ButtonRow { body: actions })?);

        let title = match self.based_on {
            Some(version) => format!("New routing revision (from v{version})"),
            None => "New routing revision".into(),
        };
        render(bilibi_ui::Card {
            id: "routing-editor-card",
            title: &title,
            body: render(Stack { parts })?,
            ..bilibi_ui::Card::default()
        })
    }
}

pub(super) fn revision_rows(
    revisions: &[RoutingRevision],
    items: &[Item],
    resources: &[Resource],
    can_manage: bool,
) -> Result<Vec<FlexRow>> {
    let item_sku = |id: i64| -> String {
        items
            .iter()
            .find(|item| item.id == id)
            .map(|item| item.sku.clone())
            .unwrap_or_else(|| format!("#{id}"))
    };
    let resource_label = |id: i64| -> String {
        resources
            .iter()
            .find(|res| res.id == id)
            .map(|res| format!("{} ({})", res.name, res.code))
            .unwrap_or_else(|| format!("Resource #{id}"))
    };
    revisions
        .iter()
        .map(|routing| {
            let mut row = FlexRow::new(routing.version.to_string());
            row.dom_id = Some(format!("routing-revision-{}", routing.version));
            row = s::slot(row, "version", &format!("v{}", routing.version));
            let steps = routing
                .operations
                .iter()
                .map(|op| {
                    let ins: Vec<_> = op.inputs.iter().map(|id| item_sku(*id)).collect();
                    let outs: Vec<_> = op.outputs.iter().map(|id| item_sku(*id)).collect();
                    let res: Vec<_> = op
                        .allowed_resource_ids
                        .iter()
                        .map(|id| resource_label(*id))
                        .collect();
                    format!(
                        "{}: {} [in: {} → out: {} | {}]",
                        op.sequence,
                        op.code,
                        if ins.is_empty() {
                            "—".into()
                        } else {
                            ins.join(", ")
                        },
                        outs.join(", "),
                        res.join(", ")
                    )
                })
                .collect::<Vec<_>>()
                .join(" → ");
            row = s::slot(row, "body", &steps);
            row = s::slot(
                row,
                "process_config",
                &s::summarize_process_config(&routing.process_config, items),
            );
            if can_manage {
                row.actions = render(Button {
                    id: &format!("routing-v{}-clone", routing.version),
                    button_type: "button",
                    event: "routing_clone",
                    name: "id",
                    value: &routing.version.to_string(),
                    body: Html::text("Draft next"),
                    ..Button::default()
                })?;
            }
            Ok(row)
        })
        .collect()
}
