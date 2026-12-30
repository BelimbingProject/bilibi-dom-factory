//! Modal rendering for the guided Record Operation Execution form.
use super::{
    order_execution::ExecutionDraft,
    order_shared::{
        errors_for, grid_combobox, grid_field, hidden_row, icon_action, ButtonRow, Grid2, Grid3,
        RowBox, Stack, SubSection,
    },
    shared as s,
};
use crate::traveller::Traveller;
use bilibi_database::Result;
use bilibi_factory_inventory::{Item, Location, Material};
use bilibi_factory_product_definition::{Resource, SelectedRevisions};
use bilibi_ui::{
    Button, ButtonVariant, Choice, EmptyState, Fold, Form, Html, InputKind, Modal, ModalWidth,
};

impl ExecutionDraft {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn render_modal(
        &self,
        selected: Option<&SelectedRevisions>,
        traveller: Option<&Traveller>,
        items: &[Item],
        materials: &[Material],
        locations: &[Location],
        resources: &[Resource],
        can_override: bool,
        can_cost: bool,
        display: &bilibi_datetime::DisplayContext,
    ) -> Result<Html> {
        if !self.open {
            return Ok(Html::EMPTY);
        }
        let is_custom = selected.is_none();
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
        let op_choices: Vec<Choice> = match selected {
            Some(sel) => sel
                .routing
                .operations
                .iter()
                .map(|o| Choice::new(&o.code, &o.code).detail(format!("Step {}", o.sequence)))
                .collect(),
            None => traveller
                .map(|t| {
                    t.operations
                        .iter()
                        .map(|o| {
                            Choice::new(&o.code, &o.code).detail(format!("Step {}", o.sequence))
                        })
                        .collect()
                })
                .unwrap_or_default(),
        };
        let resource_choices: Vec<Choice> = if is_custom {
            resources
                .iter()
                .filter(|r| !r.retired)
                .map(|res| Choice::new(&res.name, res.id.to_string()).detail(&res.code))
                .collect()
        } else {
            op.map(|operation| {
                operation
                    .allowed_resource_ids
                    .iter()
                    .map(|id| match resources.iter().find(|r| r.id == *id) {
                        Some(res) => Choice::new(&res.name, res.id.to_string()).detail(&res.code),
                        None => Choice::new(format!("Resource #{id}"), id.to_string()),
                    })
                    .collect()
            })
            .unwrap_or_default()
        };
        let item_choices_for = |allowed: &[i64]| -> Vec<Choice> {
            allowed
                .iter()
                .map(|id| match items.iter().find(|i| i.id == *id) {
                    Some(item) => Choice::new(&item.title, item.id.to_string()).detail(&item.sku),
                    None => Choice::new(format!("Item #{id}"), id.to_string()),
                })
                .collect()
        };
        let active_company_material_choices = || -> Vec<Choice> {
            materials
                .iter()
                .filter(|m| !m.retired)
                .map(|m| match items.iter().find(|i| i.id == m.item_id) {
                    Some(item) => Choice::new(&item.title, item.id.to_string()).detail(&item.sku),
                    None => Choice::new(format!("Item #{}", m.item_id), m.item_id.to_string()),
                })
                .collect()
        };
        let input_item_choices = if is_custom {
            active_company_material_choices()
        } else {
            op.map(|o| item_choices_for(&o.inputs)).unwrap_or_default()
        };
        let output_item_choices = if is_custom {
            active_company_material_choices()
        } else {
            op.map(|o| item_choices_for(&o.outputs)).unwrap_or_default()
        };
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

        if !self.progress.is_empty() {
            parts.push(Html::text(&self.progress));
        }
        let mut head = Html::EMPTY;
        let op_html = if is_custom && op_choices.is_empty() {
            let mut op_field = grid_field(
                "exec-operation-code".into(),
                "exec[operation_code]".into(),
                "Operation",
                &self.operation_code,
            )
            .required()
            .placeholder("Example: SAW, TURN, HOB");
            op_field.errors = errors_for(&self.errors, "exec-operation-code");
            s::render(op_field)?
        } else {
            let mut op_box = grid_combobox(
                "exec-operation-code".into(),
                "exec[operation_code]".into(),
                "Operation",
                &self.operation_code,
                if is_custom {
                    "Choose or type step…"
                } else {
                    "Choose operation…"
                },
                op_choices,
            );
            if is_custom {
                op_box = op_box.create("new:", "Use step");
            }
            op_box.errors = errors_for(&self.errors, "exec-operation-code");
            s::render(op_box)?
        };
        let mut res_box = grid_combobox(
            "exec-resource-id".into(),
            "exec[resource_id]".into(),
            if is_custom {
                "Resource (optional)"
            } else {
                "Resource"
            },
            &self.resource_id,
            if is_custom {
                "None (bench or hand work)"
            } else {
                "Choose allowed resource…"
            },
            resource_choices,
        );
        res_box.errors = errors_for(&self.errors, "exec-resource-id");
        head.push(&s::render(Grid2 {
            parts: vec![op_html, s::render(res_box)?],
        })?);

        if locations.len() != 1 {
            head.push(&s::render(
                grid_combobox(
                    "exec-location".into(),
                    "exec[location_id]".into(),
                    "Work location",
                    &self.location_id,
                    "Choose for all lines…",
                    loc_choices.clone(),
                )
                .hint("You can change the location on individual lines."),
            )?);
        }
        let zone = super::time::zone_name(display);
        let mut started = grid_field(
            "exec-started-at".into(),
            "exec[started_at]".into(),
            &format!("Started at ({zone})"),
            &self.started_at,
        )
        .kind(InputKind::DatetimeLocal)
        .required();
        started.errors = errors_for(&self.errors, "exec-started-at");
        let mut completed = grid_field(
            "exec-completed-at".into(),
            "exec[completed_at]".into(),
            &format!("Completed at ({zone})"),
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
                "Input material",
                &line.item_id,
                "Choose material…",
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
            if !line.formula.is_empty() {
                qty = qty.hint(format!("Formula for one batch: {}", line.formula));
            }
            qty.attrs.extra.push(("inputmode".into(), "decimal".into()));
            qty.errors = errors_for(&self.errors, &format!("{dom}-qty"));
            body.push(&s::render(Grid3 {
                parts: vec![s::render(item)?, s::render(loc)?, s::render(qty)?],
            })?);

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
            let adv_in_open = (!line.observation.is_empty() && line.observation != "measured")
                || !line.identity_id.trim().is_empty()
                || self.errors.contains_key(&format!("{dom}-ident"));
            body.push(&s::render(Fold {
                id: &format!("{dom}-advanced"),
                title: "Lot or observation options",
                summary: "",
                open: adv_in_open,
                body: s::render(Grid2 {
                    parts: vec![s::render(obs)?, s::render(ident)?],
                })?,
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
        let add_in = if is_custom || !input_item_choices.is_empty() {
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
            hint: "",
            action: add_in,
            body: if in_rows.is_empty() {
                s::render(EmptyState::missing(
                    "No input lines",
                    "Add an input line if this step consumes stocked material.",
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
                "Output material",
                &line.item_id,
                "Choose material…",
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
            if !line.formula.is_empty() {
                qty = qty.hint(format!("Formula for one batch: {}", line.formula));
            }
            qty.attrs.extra.push(("inputmode".into(), "decimal".into()));
            qty.errors = errors_for(&self.errors, &format!("{dom}-qty"));
            body.push(&s::render(Grid3 {
                parts: vec![s::render(item)?, s::render(loc)?, s::render(qty)?],
            })?);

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
            let adv_out_open = (!line.observation.is_empty() && line.observation != "measured")
                || !line.output_role.trim().is_empty()
                || !line.unit_cost.trim().is_empty()
                || !line.extended_cost.trim().is_empty()
                || !line.new_identity_kind.trim().is_empty()
                || !line.new_identity_code.trim().is_empty()
                || self.errors.contains_key(&format!("{dom}-ident-code"));
            let adv_out_body = s::render(Stack {
                parts: vec![
                    s::render(Grid2 {
                        parts: vec![s::render(obs)?, s::render(role)?],
                    })?,
                    s::render(Grid2 {
                        parts: vec![s::render(ident_kind)?, s::render(ident_code)?],
                    })?,
                    if can_cost {
                        s::render(Grid2 {
                            parts: vec![s::render(unit_cost)?, s::render(extended_cost)?],
                        })?
                    } else {
                        Html::EMPTY
                    },
                ],
            })?;
            body.push(&s::render(Fold {
                id: &format!("{dom}-advanced"),
                title: if can_cost {
                    "Identity, role or cost options"
                } else {
                    "Identity and output role"
                },
                summary: "",
                open: adv_out_open,
                body: adv_out_body,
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
            hint: "",
            action: add_out,
            body: if out_rows.is_empty() {
                s::render(EmptyState::missing(
                    "No output lines",
                    if is_custom {
                        "Add an output only when returning an offcut or stocked item."
                    } else {
                        "Add at least one output or input line."
                    },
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
            var_ev = var_ev.required();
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
            var_basis = var_basis.required();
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
            title: if can_override {
                "Variance or hold override"
            } else {
                "Variance"
            },
            summary: if variance_required {
                "Required because input and output quantities differ"
            } else {
                ""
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
            button_type: "submit",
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
        // A submit lets the shared live handler reveal the first error in the dialog.
        parts.push(s::render(Form {
            id: "exec-submit-form",
            event: "save_execution",
            body: s::render(ButtonRow { body: actions })?,
            ..Form::default()
        })?);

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
