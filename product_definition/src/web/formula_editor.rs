//! Guided visual Formula & BOM Properties editor for Factory's product panel.
//! Replaces raw JSON editing with structured, validated row forms using Platform
//! base/ui components only (`RecordPicker`, `Field`, `Form`, `ErrorSummary`, `Fold`).
use super::shared::{
    self as s, errors_for, grid_field, hidden_row, icon_action, push_error, render, search_picker,
    ButtonRow, Grid2, PickerChoices, ProcessConfigDraft, ProcessEvents, PropertyDraft, Result,
    RowBox, Stack, SubSection, ToleranceDraft,
};
use crate::{Definition, FormulaRevision};
use bilibi_factory_inventory::{Item, Unit};
use bilibi_ui::{Button, ButtonVariant, EmptyState, ErrorSummary, FlexRow, Html};
use rust_decimal::Decimal;
use serde_json::{json, Map, Value};
use std::{collections::HashMap, str::FromStr};

#[derive(Clone, Debug, Default)]
pub(super) struct LineDraft {
    pub(super) item_id: String,
    pub(super) item_query: String,
    pub(super) unit_id: String,
    pub(super) unit_query: String,
    pub(super) quantity: String,
    pub(super) output_role: String,
    pub(super) hold_hours: String,
}

#[derive(Clone, Debug, Default)]
pub(super) struct FormulaEditor {
    pub(super) open: bool,
    pub(super) based_on: Option<i32>,
    pub(super) inputs: Vec<LineDraft>,
    pub(super) outputs: Vec<LineDraft>,
    pub(super) process: ProcessConfigDraft,
    pub(super) errors: HashMap<String, Vec<String>>,
    pub(super) summary: ErrorSummary,
}

impl FormulaEditor {
    pub(super) fn seed_blank(&mut self, definition: &Definition, default_unit: Option<i64>) {
        self.based_on = None;
        self.inputs = vec![LineDraft {
            unit_id: default_unit.map(|u| u.to_string()).unwrap_or_default(),
            ..LineDraft::default()
        }];
        self.outputs = vec![LineDraft {
            item_id: definition.item_id.to_string(),
            unit_id: default_unit.map(|u| u.to_string()).unwrap_or_default(),
            quantity: "1".into(),
            output_role: "primary".into(),
            ..LineDraft::default()
        }];
        self.process = ProcessConfigDraft::default();
        self.clear_errors();
    }

    pub(super) fn load_from_revision(&mut self, revision: &FormulaRevision) {
        self.open = true;
        self.based_on = Some(revision.version);
        self.inputs.clear();
        self.outputs.clear();
        for line in &revision.lines {
            let hold_hours = line
                .material_hold_rule
                .as_ref()
                .and_then(|rule| rule.get("hours"))
                .and_then(Value::as_i64)
                .map(|h| h.to_string())
                .unwrap_or_default();
            let draft = LineDraft {
                item_id: line.item_id.to_string(),
                unit_id: line.unit_id.to_string(),
                quantity: line.quantity.clone(),
                output_role: line.output_role.clone().unwrap_or_default(),
                hold_hours,
                ..LineDraft::default()
            };
            if line.role == "input" {
                self.inputs.push(draft);
            } else {
                self.outputs.push(draft);
            }
        }
        self.process = ProcessConfigDraft::from_map(&revision.process_config);
        self.clear_errors();
    }

    pub(super) fn clear_errors(&mut self) {
        self.errors.clear();
        self.summary = ErrorSummary::new("formula-error-summary");
    }

    pub(super) fn handle_draft_event(
        &mut self,
        kind: &str,
        payload: &Value,
        definition: &Definition,
        default_unit: Option<i64>,
        revisions: &[FormulaRevision],
    ) -> Result<bool> {
        match kind {
            "formula_open" => {
                self.open = true;
                if self.outputs.is_empty() && self.inputs.is_empty() {
                    self.seed_blank(definition, default_unit);
                }
                self.clear_errors();
            }
            "formula_close" => {
                self.open = false;
                self.clear_errors();
            }
            "formula_clone" => {
                let version = s::id(payload).and_then(|v| i32::try_from(v).ok());
                if let Some(rev) = version.and_then(|v| revisions.iter().find(|r| r.version == v)) {
                    self.load_from_revision(rev);
                }
            }
            "formula_add_input" => {
                self.inputs.push(LineDraft {
                    unit_id: default_unit.map(|u| u.to_string()).unwrap_or_default(),
                    ..LineDraft::default()
                });
            }
            "formula_remove_input" => {
                if let Some(idx) = s::row_index(payload, "row") {
                    if idx < self.inputs.len() {
                        self.inputs.remove(idx);
                        self.clear_errors();
                    }
                }
            }
            "formula_change_input" => {
                let posted = s::form(payload, "fin")?;
                if let Some(idx) = posted.get("row").and_then(|v| v.parse::<usize>().ok()) {
                    if let Some(row) = self.inputs.get_mut(idx) {
                        row.item_id = s::pick(&posted, "item_id");
                        if posted.contains_key("item_query") {
                            row.item_query = s::pick(&posted, "item_query");
                        }
                        row.unit_id = s::pick(&posted, "unit_id");
                        if posted.contains_key("unit_query") {
                            row.unit_query = s::pick(&posted, "unit_query");
                        }
                        row.quantity = s::pick(&posted, "quantity");
                        row.hold_hours = s::pick(&posted, "hold_hours");
                    }
                }
            }
            "formula_add_output" => {
                self.outputs.push(LineDraft {
                    unit_id: default_unit.map(|u| u.to_string()).unwrap_or_default(),
                    ..LineDraft::default()
                });
            }
            "formula_remove_output" => {
                if let Some(idx) = s::row_index(payload, "row") {
                    if idx < self.outputs.len() {
                        self.outputs.remove(idx);
                        self.clear_errors();
                    }
                }
            }
            "formula_change_output" => {
                let posted = s::form(payload, "fout")?;
                if let Some(idx) = posted.get("row").and_then(|v| v.parse::<usize>().ok()) {
                    if let Some(row) = self.outputs.get_mut(idx) {
                        row.item_id = s::pick(&posted, "item_id");
                        if posted.contains_key("item_query") {
                            row.item_query = s::pick(&posted, "item_query");
                        }
                        row.unit_id = s::pick(&posted, "unit_id");
                        if posted.contains_key("unit_query") {
                            row.unit_query = s::pick(&posted, "unit_query");
                        }
                        row.quantity = s::pick(&posted, "quantity");
                        row.output_role = s::pick(&posted, "output_role");
                    }
                }
            }
            "formula_add_prop" => {
                self.process.properties.push(PropertyDraft::default());
            }
            "formula_remove_prop" => {
                if let Some(idx) = s::row_index(payload, "row") {
                    if idx < self.process.properties.len() {
                        self.process.properties.remove(idx);
                        self.clear_errors();
                    }
                }
            }
            "formula_change_prop" => {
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
            "formula_change_family" => {
                let posted = s::form(payload, "cfg")?;
                self.process.process_family = s::pick(&posted, "process_family");
            }
            "formula_add_tol" => {
                self.process.tolerances.push(ToleranceDraft::default());
            }
            "formula_remove_tol" => {
                if let Some(idx) = s::row_index(payload, "row") {
                    if idx < self.process.tolerances.len() {
                        self.process.tolerances.remove(idx);
                        self.clear_errors();
                    }
                }
            }
            "formula_change_tol" => {
                let posted = s::form(payload, "tol")?;
                if let Some(idx) = posted.get("row").and_then(|v| v.parse::<usize>().ok()) {
                    if let Some(row) = self.process.tolerances.get_mut(idx) {
                        row.key = s::pick(&posted, "key");
                        row.value = s::pick(&posted, "value");
                    }
                }
            }
            "formula_add_hold" => {
                self.process.hold_rules.push(s::HoldRuleDraft::default());
            }
            "formula_remove_hold" => {
                if let Some(idx) = s::row_index(payload, "row") {
                    if idx < self.process.hold_rules.len() {
                        self.process.hold_rules.remove(idx);
                        self.clear_errors();
                    }
                }
            }
            "formula_change_hold" => {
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

    /// Validates the structured draft and builds the `factory.product_definition.formula.publish`
    /// contract input. Returns `None` when validation errors are populated.
    pub(super) fn build_publish_input(
        &mut self,
        company_id: i64,
        definition: &Definition,
    ) -> Option<Value> {
        self.clear_errors();
        let mut lines = Vec::new();
        for (idx, row) in self.inputs.iter().enumerate() {
            let dom = format!("formula-in-{idx}");
            if row.item_id.trim().is_empty()
                && row.quantity.trim().is_empty()
                && row.hold_hours.trim().is_empty()
            {
                continue;
            }
            let item_id = match row.item_id.trim().parse::<i64>().ok().filter(|v| *v > 0) {
                Some(id) => Some(id),
                None => {
                    push_error(
                        &mut self.summary,
                        &mut self.errors,
                        &format!("{dom}-item"),
                        format!("Ingredient {}: choose an input item.", idx + 1),
                    );
                    None
                }
            };
            let unit_id = match row.unit_id.trim().parse::<i64>().ok().filter(|v| *v > 0) {
                Some(id) => Some(id),
                None => {
                    push_error(
                        &mut self.summary,
                        &mut self.errors,
                        &format!("{dom}-unit"),
                        format!("Ingredient {}: choose a unit.", idx + 1),
                    );
                    None
                }
            };
            let quantity = match Decimal::from_str(row.quantity.trim())
                .ok()
                .filter(|d| *d > Decimal::ZERO)
            {
                Some(d) => Some(d.to_string()),
                None => {
                    push_error(
                        &mut self.summary,
                        &mut self.errors,
                        &format!("{dom}-qty"),
                        format!(
                            "Ingredient {}: quantity must be greater than zero.",
                            idx + 1
                        ),
                    );
                    None
                }
            };
            let hold_rule = if row.hold_hours.trim().is_empty() {
                None
            } else {
                match row.hold_hours.trim().parse::<i64>().ok().filter(|h| *h > 0) {
                    Some(hours) => Some(json!({"hours": hours})),
                    None => {
                        push_error(
                            &mut self.summary,
                            &mut self.errors,
                            &format!("{dom}-hold"),
                            format!(
                                "Ingredient {}: hold hours must be a positive whole number.",
                                idx + 1
                            ),
                        );
                        None
                    }
                }
            };
            if let (Some(item_id), Some(unit_id), Some(quantity)) = (item_id, unit_id, quantity) {
                let mut obj = Map::new();
                obj.insert("item_id".into(), json!(item_id));
                obj.insert("unit_id".into(), json!(unit_id));
                obj.insert("role".into(), json!("input"));
                obj.insert("quantity".into(), json!(quantity));
                if let Some(rule) = hold_rule {
                    obj.insert("material_hold_rule".into(), rule);
                }
                lines.push(Value::Object(obj));
            }
        }

        let mut has_product_output = false;
        let mut output_count = 0usize;
        for (idx, row) in self.outputs.iter().enumerate() {
            let dom = format!("formula-out-{idx}");
            if row.item_id.trim().is_empty()
                && row.quantity.trim().is_empty()
                && row.output_role.trim().is_empty()
            {
                continue;
            }
            output_count += 1;
            let item_id = match row.item_id.trim().parse::<i64>().ok().filter(|v| *v > 0) {
                Some(id) => Some(id),
                None => {
                    push_error(
                        &mut self.summary,
                        &mut self.errors,
                        &format!("{dom}-item"),
                        format!("Output {}: choose an output item.", idx + 1),
                    );
                    None
                }
            };
            let unit_id = match row.unit_id.trim().parse::<i64>().ok().filter(|v| *v > 0) {
                Some(id) => Some(id),
                None => {
                    push_error(
                        &mut self.summary,
                        &mut self.errors,
                        &format!("{dom}-unit"),
                        format!("Output {}: choose a unit.", idx + 1),
                    );
                    None
                }
            };
            let quantity = match Decimal::from_str(row.quantity.trim())
                .ok()
                .filter(|d| *d > Decimal::ZERO)
            {
                Some(d) => Some(d.to_string()),
                None => {
                    push_error(
                        &mut self.summary,
                        &mut self.errors,
                        &format!("{dom}-qty"),
                        format!("Output {}: quantity must be greater than zero.", idx + 1),
                    );
                    None
                }
            };
            if let (Some(item_id), Some(unit_id), Some(quantity)) = (item_id, unit_id, quantity) {
                if item_id == definition.item_id {
                    has_product_output = true;
                }
                let mut obj = Map::new();
                obj.insert("item_id".into(), json!(item_id));
                obj.insert("unit_id".into(), json!(unit_id));
                obj.insert("role".into(), json!("output"));
                obj.insert("quantity".into(), json!(quantity));
                let role = row.output_role.trim();
                if !role.is_empty() {
                    obj.insert("output_role".into(), json!(role));
                }
                lines.push(Value::Object(obj));
            }
        }
        if output_count == 0 {
            push_error(
                &mut self.summary,
                &mut self.errors,
                "formula-add-output",
                "Add at least one output line matching the output item of this product.",
            );
        } else if !has_product_output && self.summary.items.is_empty() {
            push_error(
                &mut self.summary,
                &mut self.errors,
                "formula-out-0-item",
                "At least one output line must match the output item of this product definition.",
            );
        }

        let process_config = self
            .process
            .to_value("formula", &mut self.summary, &mut self.errors);
        if !self.summary.items.is_empty() {
            return None;
        }
        Some(json!({
            "company_id": company_id,
            "product_id": definition.product_id,
            "lines": lines,
            "process_config": process_config,
        }))
    }

    pub(super) fn render_editor(
        &self,
        items: &PickerChoices<Item>,
        units: &PickerChoices<Unit>,
    ) -> Result<Html> {
        if !self.open {
            return Ok(Html::EMPTY);
        }

        let mut parts = Vec::new();
        if !self.summary.items.is_empty() {
            parts.push(render(self.summary.clone())?);
        }

        // Inputs section
        let mut input_rows = Vec::new();
        for (idx, row) in self.inputs.iter().enumerate() {
            let dom = format!("formula-in-{idx}");
            let mut body = hidden_row("fin", &dom, idx)?;
            let item = search_picker(
                &format!("{dom}-item"),
                "fin",
                "item_id",
                "item_query",
                "Ingredient item",
                &row.item_id,
                &row.item_query,
                items.item_choices(&row.item_query),
                items.item_label(&row.item_id),
                errors_for(&self.errors, &format!("{dom}-item")),
            )?;
            let unit = search_picker(
                &format!("{dom}-unit"),
                "fin",
                "unit_id",
                "unit_query",
                "Unit",
                &row.unit_id,
                &row.unit_query,
                units.unit_choices(&row.unit_query),
                units.unit_label(&row.unit_id),
                errors_for(&self.errors, &format!("{dom}-unit")),
            )?;
            let mut qty = grid_field(
                format!("{dom}-qty"),
                "fin[quantity]".into(),
                "Quantity",
                &row.quantity,
            );
            qty.attrs.extra.push(("inputmode".into(), "decimal".into()));
            qty.errors = errors_for(&self.errors, &format!("{dom}-qty"));
            let mut hold = grid_field(
                format!("{dom}-hold"),
                "fin[hold_hours]".into(),
                "Hold hours (optional)",
                &row.hold_hours,
            );
            hold.attrs
                .extra
                .push(("inputmode".into(), "numeric".into()));
            hold.errors = errors_for(&self.errors, &format!("{dom}-hold"));
            body.push(&render(Grid2 {
                parts: vec![item, unit],
            })?);
            body.push(&render(Grid2 {
                parts: vec![render(qty)?, render(hold)?],
            })?);
            let form_html = render(bilibi_ui::Form {
                id: &format!("{dom}-form"),
                event: "formula_change_input",
                change: true,
                body,
                ..bilibi_ui::Form::default()
            })?;
            let remove = icon_action(
                &format!("{dom}-remove"),
                "trash",
                "Remove ingredient",
                "formula_remove_input",
                "row",
                &idx.to_string(),
            )?;
            input_rows.push(render(RowBox {
                heading: &format!("Ingredient {}", idx + 1),
                actions: remove,
                body: form_html,
            })?);
        }
        let add_input = render(Button {
            id: "formula-add-input",
            button_type: "button",
            event: "formula_add_input",
            body: Html::text("+ Add ingredient"),
            ..Button::default()
        })?;
        parts.push(render(SubSection {
            title: "Ingredients (inputs)",
            hint: "Raw materials and components consumed by this formula.",
            action: add_input,
            body: if input_rows.is_empty() {
                render(EmptyState::missing(
                    "No ingredients yet",
                    "Add input materials consumed to make this product.",
                ))?
            } else {
                render(Stack { parts: input_rows })?
            },
        })?);

        // Outputs section
        let mut output_rows = Vec::new();
        for (idx, row) in self.outputs.iter().enumerate() {
            let dom = format!("formula-out-{idx}");
            let mut body = hidden_row("fout", &dom, idx)?;
            let item = search_picker(
                &format!("{dom}-item"),
                "fout",
                "item_id",
                "item_query",
                "Output item",
                &row.item_id,
                &row.item_query,
                items.item_choices(&row.item_query),
                items.item_label(&row.item_id),
                errors_for(&self.errors, &format!("{dom}-item")),
            )?;
            let unit = search_picker(
                &format!("{dom}-unit"),
                "fout",
                "unit_id",
                "unit_query",
                "Unit",
                &row.unit_id,
                &row.unit_query,
                units.unit_choices(&row.unit_query),
                units.unit_label(&row.unit_id),
                errors_for(&self.errors, &format!("{dom}-unit")),
            )?;
            let mut qty = grid_field(
                format!("{dom}-qty"),
                "fout[quantity]".into(),
                "Quantity",
                &row.quantity,
            );
            qty.attrs.extra.push(("inputmode".into(), "decimal".into()));
            qty.errors = errors_for(&self.errors, &format!("{dom}-qty"));
            let role = grid_field(
                format!("{dom}-role"),
                "fout[output_role]".into(),
                "Output role (optional)",
                &row.output_role,
            )
            .placeholder("Example: primary, trim, waste");
            body.push(&render(Grid2 {
                parts: vec![item, unit],
            })?);
            body.push(&render(Grid2 {
                parts: vec![render(qty)?, render(role)?],
            })?);
            let form_html = render(bilibi_ui::Form {
                id: &format!("{dom}-form"),
                event: "formula_change_output",
                change: true,
                body,
                ..bilibi_ui::Form::default()
            })?;
            let remove = icon_action(
                &format!("{dom}-remove"),
                "trash",
                "Remove output",
                "formula_remove_output",
                "row",
                &idx.to_string(),
            )?;
            output_rows.push(render(RowBox {
                heading: &format!("Output {}", idx + 1),
                actions: remove,
                body: form_html,
            })?);
        }
        let add_output = render(Button {
            id: "formula-add-output",
            button_type: "button",
            event: "formula_add_output",
            body: Html::text("+ Add output"),
            ..Button::default()
        })?;
        parts.push(render(SubSection {
            title: "Outputs",
            hint: "Include at least one output line matching the output item of this product.",
            action: add_output,
            body: render(Stack { parts: output_rows })?,
        })?);

        // BOM physical & technical properties
        parts.push(self.process.render_properties_section(
            "formula",
            "formula_add_prop",
            "formula_change_prop",
            "formula_remove_prop",
            &self.errors,
        )?);

        // Process config fold (family, tolerances, hold rules)
        parts.push(self.process.render_process_fold(
            "formula",
            items,
            ProcessEvents {
                change_family: "formula_change_family",
                add_tolerance: "formula_add_tol",
                change_tolerance: "formula_change_tol",
                remove_tolerance: "formula_remove_tol",
                add_hold: "formula_add_hold",
                change_hold: "formula_change_hold",
                remove_hold: "formula_remove_hold",
            },
            &self.errors,
        )?);

        let mut actions = render(Button {
            id: "publish-formula-submit",
            variant: ButtonVariant::Primary,
            button_type: "button",
            event: "publish_formula",
            body: Html::text("Publish formula version"),
            ..Button::default()
        })?;
        actions.push(&render(Button {
            id: "formula-editor-close",
            button_type: "button",
            event: "formula_close",
            body: Html::text("Cancel"),
            ..Button::default()
        })?);
        parts.push(render(ButtonRow { body: actions })?);

        let title = match self.based_on {
            Some(version) => format!("New formula revision (from v{version})"),
            None => "New formula revision".into(),
        };
        render(bilibi_ui::Card {
            id: "formula-editor-card",
            title: &title,
            body: render(Stack { parts })?,
            ..bilibi_ui::Card::default()
        })
    }
}

pub(super) fn revision_rows(
    revisions: &[FormulaRevision],
    items: &[Item],
    units: &[Unit],
    can_manage: bool,
) -> Result<Vec<FlexRow>> {
    let item_label = |id: i64| -> String {
        items
            .iter()
            .find(|item| item.id == id)
            .map(|item| format!("{} ({})", item.title, item.sku))
            .unwrap_or_else(|| format!("Item #{id}"))
    };
    let unit_code = |id: i64| -> String {
        units
            .iter()
            .find(|unit| unit.id == id)
            .map(|unit| unit.code.clone())
            .unwrap_or_else(|| format!("unit #{id}"))
    };
    revisions
        .iter()
        .map(|formula| {
            let mut row = FlexRow::new(formula.version.to_string());
            row.dom_id = Some(format!("formula-revision-{}", formula.version));
            row = s::slot(row, "version", &format!("v{}", formula.version));
            let line_summary = formula
                .lines
                .iter()
                .map(|line| {
                    let prefix = if line.role == "input" { "In" } else { "Out" };
                    let mut text = format!(
                        "{prefix}: {} {} {}",
                        line.quantity,
                        unit_code(line.unit_id),
                        item_label(line.item_id)
                    );
                    if let Some(role) = &line.output_role {
                        text.push_str(&format!(" [{role}]"));
                    }
                    if let Some(hours) = line
                        .material_hold_rule
                        .as_ref()
                        .and_then(|rule| rule.get("hours"))
                        .and_then(Value::as_i64)
                    {
                        text.push_str(&format!(" (hold {hours}h)"));
                    }
                    text
                })
                .collect::<Vec<_>>()
                .join("; ");
            row = s::slot(row, "body", &line_summary);
            row = s::slot(
                row,
                "process_config",
                &s::summarize_process_config(&formula.process_config, items),
            );
            if can_manage {
                row.actions = render(Button {
                    id: &format!("formula-v{}-clone", formula.version),
                    button_type: "button",
                    event: "formula_clone",
                    name: "id",
                    value: &formula.version.to_string(),
                    body: Html::text("Draft next"),
                    ..Button::default()
                })?;
            }
            Ok(row)
        })
        .collect()
}
