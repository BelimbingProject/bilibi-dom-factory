//! Modal rendering for the guided Record Operation Execution form.
use super::{
    order_execution::ExecutionDraft,
    order_shared::{
        errors_for, grid_combobox, grid_field, hidden_row, icon_action, ButtonRow, Grid2, Grid3,
        RowBox, Stack, SubSection,
    },
    shared as s,
};
use bilibi_database::Result;
use bilibi_factory_inventory::{Item, Location, Material};
use bilibi_factory_product_definition::{Resource, SelectedRevisions};
use bilibi_ui::{
    Button, ButtonVariant, Choice, EmptyState, Fold, Form, Html, InputKind, Modal, ModalWidth,
};

impl ExecutionDraft {
    pub(super) fn render_modal(
        &self,
        selected: Option<&SelectedRevisions>,
        items: &[Item],
        materials: &[Material],
        locations: &[Location],
        resources: &[Resource],
        can_override: bool,
    ) -> Result<Html> {
        if !self.open {
            return Ok(Html::EMPTY);
        }
        let native_unit_code = |item_id: &str| -> Option<&str> {
            let id = item_id.trim().parse::<i64>().ok()?;
            materials
                .iter()
                .find(|m| m.item_id == id)
                .map(|m| m.native_unit.code.as_str())
        };
        let op = selected.and_then(|sel| {
            sel.routing
                .operations
                .iter()
                .find(|o| o.code == self.operation_code)
        });
        let op_choices: Vec<Choice> = selected
            .map(|sel| {
                sel.routing
                    .operations
                    .iter()
                    .map(|o| Choice::new(&o.code, &o.code).detail(format!("Step {}", o.sequence)))
                    .collect()
            })
            .unwrap_or_default();
        let resource_choices: Vec<Choice> = op
            .map(|operation| {
                operation
                    .allowed_resource_ids
                    .iter()
                    .map(|id| match resources.iter().find(|r| r.id == *id) {
                        Some(res) => Choice::new(&res.name, res.id.to_string()).detail(&res.code),
                        None => Choice::new(format!("Resource #{id}"), id.to_string()),
                    })
                    .collect()
            })
            .unwrap_or_default();
        let item_choices_for = |allowed: &[i64]| -> Vec<Choice> {
            allowed
                .iter()
                .map(|id| match items.iter().find(|i| i.id == *id) {
                    Some(item) => Choice::new(&item.title, item.id.to_string()).detail(&item.sku),
                    None => Choice::new(format!("Item #{id}"), id.to_string()),
                })
                .collect()
        };
        let input_item_choices = op.map(|o| item_choices_for(&o.inputs)).unwrap_or_default();
        let output_item_choices = op.map(|o| item_choices_for(&o.outputs)).unwrap_or_default();
        let loc_choices: Vec<Choice> = locations
            .iter()
            .map(|loc| Choice::new(&loc.name, loc.id.to_string()).detail(&loc.code))
            .collect();
        let obs_choices = || {
            vec![
                Choice::new("Measured", "measured"),
                Choice::new("Declared", "declared"),
                Choice::new("Counted", "counted"),
                Choice::new("Derived", "derived"),
            ]
        };

        let mut parts = Vec::new();
        if !self.summary.items.is_empty() {
            parts.push(s::render(self.summary.clone())?);
        }

        let mut head = Html::EMPTY;
        let mut op_box = grid_combobox(
            "exec-operation-code".into(),
            "exec[operation_code]".into(),
            "Operation",
            &self.operation_code,
            "Choose operation…",
            op_choices,
        );
        op_box.errors = errors_for(&self.errors, "exec-operation-code");
        let mut res_box = grid_combobox(
            "exec-resource-id".into(),
            "exec[resource_id]".into(),
            "Resource",
            &self.resource_id,
            "Choose allowed resource…",
            resource_choices,
        );
        res_box.errors = errors_for(&self.errors, "exec-resource-id");
        head.push(&s::render(Grid2 {
            parts: vec![s::render(op_box)?, s::render(res_box)?],
        })?);

        let mut started = grid_field(
            "exec-started-at".into(),
            "exec[started_at]".into(),
            "Started at",
            &self.started_at,
        )
        .kind(InputKind::DatetimeLocal)
        .required();
        started.errors = errors_for(&self.errors, "exec-started-at");
        let mut completed = grid_field(
            "exec-completed-at".into(),
            "exec[completed_at]".into(),
            "Completed at",
            &self.completed_at,
        )
        .kind(InputKind::DatetimeLocal)
        .required();
        completed.errors = errors_for(&self.errors, "exec-completed-at");
        head.push(&s::render(Grid2 {
            parts: vec![s::render(started)?, s::render(completed)?],
        })?);

        let mut evidence = grid_field(
            "exec-evidence".into(),
            "exec[evidence]".into(),
            "Run log or reference",
            &self.evidence,
        )
        .required()
        .placeholder("Example: Shift A run sheet #12");
        evidence.errors = errors_for(&self.errors, "exec-evidence");
        head.push(&s::render(evidence)?);

        parts.push(s::render(Form {
            id: "exec-head-form",
            event: "exec_change_head",
            change: true,
            body: head,
            ..Form::default()
        })?);

        // Input stock lines
        let mut in_rows = Vec::new();
        for (idx, line) in self.inputs.iter().enumerate() {
            let dom = format!("exec-in-{idx}");
            let mut body = hidden_row("ein", &dom, idx)?;
            let mut item = grid_combobox(
                format!("{dom}-item"),
                "ein[item_id]".into(),
                "Input item",
                &line.item_id,
                "Choose item…",
                input_item_choices.clone(),
            );
            item.errors = errors_for(&self.errors, &format!("{dom}-item"));
            let mut loc = grid_combobox(
                format!("{dom}-loc"),
                "ein[location_id]".into(),
                "From location",
                &line.location_id,
                "Choose location…",
                loc_choices.clone(),
            );
            loc.errors = errors_for(&self.errors, &format!("{dom}-loc"));
            let qty_label = match native_unit_code(&line.item_id) {
                Some(code) => format!("Quantity ({code})"),
                None => "Quantity".into(),
            };
            let mut qty = grid_field(
                format!("{dom}-qty"),
                "ein[quantity]".into(),
                &qty_label,
                &line.quantity,
            );
            qty.attrs.extra.push(("inputmode".into(), "decimal".into()));
            qty.errors = errors_for(&self.errors, &format!("{dom}-qty"));
            let obs = grid_field(
                format!("{dom}-obs"),
                "ein[observation]".into(),
                "Observation",
                &line.observation,
            )
            .kind(InputKind::Select)
            .options(obs_choices());
            let mut ident = grid_field(
                format!("{dom}-ident"),
                "ein[identity_id]".into(),
                "Lot / unit ID (optional)",
                &line.identity_id,
            );
            ident
                .attrs
                .extra
                .push(("inputmode".into(), "numeric".into()));
            ident.errors = errors_for(&self.errors, &format!("{dom}-ident"));
            body.push(&s::render(Grid2 {
                parts: vec![s::render(item)?, s::render(loc)?],
            })?);
            body.push(&s::render(Grid3 {
                parts: vec![s::render(qty)?, s::render(obs)?, s::render(ident)?],
            })?);
            let form_html = s::render(Form {
                id: &format!("{dom}-form"),
                event: "exec_change_input",
                change: true,
                body,
                ..Form::default()
            })?;
            let remove = icon_action(
                &format!("{dom}-remove"),
                "trash",
                "Remove input",
                "exec_remove_input",
                "row",
                &idx.to_string(),
            )?;
            in_rows.push(s::render(RowBox {
                heading: &format!("Input line {}", idx + 1),
                actions: remove,
                body: form_html,
            })?);
        }
        let add_in = if !input_item_choices.is_empty() {
            s::render(Button {
                id: "exec-add-input",
                button_type: "button",
                event: "exec_add_input",
                body: Html::text("+ Add input"),
                ..Button::default()
            })?
        } else {
            Html::EMPTY
        };
        parts.push(s::render(SubSection {
            title: "Inputs consumed",
            hint: "Actual stock consumed by this run.",
            action: add_in,
            body: if in_rows.is_empty() {
                s::render(EmptyState::missing(
                    "No input lines",
                    "This operation has no input lines in this run.",
                ))?
            } else {
                s::render(Stack { parts: in_rows })?
            },
        })?);

        // Output stock lines
        let mut out_rows = Vec::new();
        for (idx, line) in self.outputs.iter().enumerate() {
            let dom = format!("exec-out-{idx}");
            let mut body = hidden_row("eout", &dom, idx)?;
            let mut item = grid_combobox(
                format!("{dom}-item"),
                "eout[item_id]".into(),
                "Output item",
                &line.item_id,
                "Choose item…",
                output_item_choices.clone(),
            );
            item.errors = errors_for(&self.errors, &format!("{dom}-item"));
            let mut loc = grid_combobox(
                format!("{dom}-loc"),
                "eout[location_id]".into(),
                "To location",
                &line.location_id,
                "Choose location…",
                loc_choices.clone(),
            );
            loc.errors = errors_for(&self.errors, &format!("{dom}-loc"));
            let qty_label = match native_unit_code(&line.item_id) {
                Some(code) => format!("Quantity ({code})"),
                None => "Quantity".into(),
            };
            let mut qty = grid_field(
                format!("{dom}-qty"),
                "eout[quantity]".into(),
                &qty_label,
                &line.quantity,
            );
            qty.attrs.extra.push(("inputmode".into(), "decimal".into()));
            qty.errors = errors_for(&self.errors, &format!("{dom}-qty"));
            let obs = grid_field(
                format!("{dom}-obs"),
                "eout[observation]".into(),
                "Observation",
                &line.observation,
            )
            .kind(InputKind::Select)
            .options(obs_choices());
            let role = grid_field(
                format!("{dom}-role"),
                "eout[output_role]".into(),
                "Output role (optional)",
                &line.output_role,
            );
            let unit_cost = grid_field(
                format!("{dom}-unit-cost"),
                "eout[unit_cost]".into(),
                "Cost per native unit (optional)",
                &line.unit_cost,
            );
            let extended_cost = grid_field(
                format!("{dom}-extended-cost"),
                "eout[extended_cost]".into(),
                "Total cost (optional)",
                &line.extended_cost,
            );
            let ident_kind = grid_field(
                format!("{dom}-ident-kind"),
                "eout[new_identity_kind]".into(),
                "New identity kind (optional)",
                &line.new_identity_kind,
            )
            .kind(InputKind::Select)
            .options(vec![
                Choice::new("None", ""),
                Choice::new("Lot", "lot"),
                Choice::new("Unit", "unit"),
            ]);
            let mut ident_code = grid_field(
                format!("{dom}-ident-code"),
                "eout[new_identity_code]".into(),
                "New identity code (optional)",
                &line.new_identity_code,
            );
            ident_code.errors = errors_for(&self.errors, &format!("{dom}-ident-code"));
            body.push(&s::render(Grid2 {
                parts: vec![s::render(item)?, s::render(loc)?],
            })?);
            body.push(&s::render(Grid3 {
                parts: vec![s::render(qty)?, s::render(obs)?, s::render(role)?],
            })?);
            body.push(&s::render(Grid2 {
                parts: vec![s::render(ident_kind)?, s::render(ident_code)?],
            })?);
            body.push(&s::render(Grid2 {
                parts: vec![s::render(unit_cost)?, s::render(extended_cost)?],
            })?);
            let form_html = s::render(Form {
                id: &format!("{dom}-form"),
                event: "exec_change_output",
                change: true,
                body,
                ..Form::default()
            })?;
            let remove = icon_action(
                &format!("{dom}-remove"),
                "trash",
                "Remove output",
                "exec_remove_output",
                "row",
                &idx.to_string(),
            )?;
            out_rows.push(s::render(RowBox {
                heading: &format!("Output line {}", idx + 1),
                actions: remove,
                body: form_html,
            })?);
        }
        let add_out = s::render(Button {
            id: "exec-add-output",
            button_type: "button",
            event: "exec_add_output",
            body: Html::text("+ Add output"),
            ..Button::default()
        })?;
        parts.push(s::render(SubSection {
            title: "Outputs produced",
            hint: "Actual stock produced by this run.",
            action: add_out,
            body: if out_rows.is_empty() {
                s::render(EmptyState::missing(
                    "No output lines",
                    "Add at least one output or input line.",
                ))?
            } else {
                s::render(Stack { parts: out_rows })?
            },
        })?);

        let variance_required = self.needs_variance(selected, materials);
        let mut extra_body = Html::EMPTY;
        let mut var_ev = grid_field(
            "exec-variance-evidence".into(),
            "extra[variance_evidence]".into(),
            if variance_required {
                "Variance evidence"
            } else {
                "Variance evidence (optional)"
            },
            &self.variance_evidence,
        );
        if variance_required {
            var_ev = var_ev
                .required()
                .hint("Required because quantities differ from the formula.");
        }
        var_ev.errors = errors_for(&self.errors, "exec-variance-evidence");
        let mut var_basis = grid_field(
            "exec-variance-basis".into(),
            "extra[variance_basis]".into(),
            if variance_required {
                "Variance reason"
            } else {
                "Variance reason (optional)"
            },
            &self.variance_basis,
        );
        if variance_required {
            var_basis = var_basis
                .required()
                .hint("Required to explain why quantities differ from the formula.");
        }
        var_basis.errors = errors_for(&self.errors, "exec-variance-basis");
        extra_body.push(&s::render(Grid2 {
            parts: vec![s::render(var_ev)?, s::render(var_basis)?],
        })?);
        if can_override {
            let mut override_field = grid_field(
                "exec-hold-override-reason".into(),
                "extra[hold_override_reason]".into(),
                "Material hold override reason (optional)",
                &self.hold_override_reason,
            );
            override_field.errors = errors_for(&self.errors, "exec-hold-override-reason");
            extra_body.push(&s::render(override_field)?);
        }
        let extra_form = s::render(Form {
            id: "exec-extra-form",
            event: "exec_change_extra",
            change: true,
            body: extra_body,
            ..Form::default()
        })?;
        parts.push(s::render(Fold {
            id: "exec-extra-fold",
            title: "Variance or hold override",
            summary: if variance_required {
                "Required because input and output quantities differ from the formula"
            } else {
                "Explain a quantity difference from the formula, or override an active material hold"
            },
            open: variance_required
                || !self.variance_evidence.is_empty()
                || !self.variance_basis.is_empty()
                || !self.hold_override_reason.is_empty()
                || self.errors.contains_key("exec-variance-evidence")
                || self.errors.contains_key("exec-variance-basis")
                || self.errors.contains_key("exec-hold-override-reason"),
            body: extra_form,
        })?);

        let mut actions = s::render(Button {
            id: "exec-submit-button",
            variant: ButtonVariant::Primary,
            button_type: "button",
            event: "save_execution",
            body: Html::text("Record execution"),
            ..Button::default()
        })?;
        actions.push(&s::render(Button {
            id: "exec-cancel-button",
            button_type: "button",
            event: "close_execution",
            body: Html::text("Cancel"),
            ..Button::default()
        })?);
        parts.push(s::render(ButtonRow { body: actions })?);

        s::render(Modal {
            id: "record-execution-modal",
            title: "Record operation execution",
            cancel_event: "close_execution",
            width: ModalWidth::Wide,
            description: "",
            close_icon: true,
            body: s::render(Stack { parts })?,
            ..Modal::default()
        })
    }
}
