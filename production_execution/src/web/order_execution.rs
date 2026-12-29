//! State, draft events, and validation for the Record Operation Execution modal.
//! Submits through `PageContracts` -> `factory.production_execution.operation.complete`.
use super::{order_shared::push_error, shared as s, time};
use crate::traveller::Traveller;
use bilibi_database::Result;
use bilibi_datetime::DisplayContext;
use bilibi_factory_inventory::{Location, Material};
use bilibi_factory_product_definition::SelectedRevisions;
use bilibi_ui::ErrorSummary;
use rust_decimal::Decimal;
use serde_json::{json, Map, Value};
use std::{
    collections::{BTreeMap, HashMap},
    str::FromStr,
};

#[derive(Clone, Debug, Default)]
pub(super) struct StockLineDraft {
    pub(super) item_id: String,
    pub(super) location_id: String,
    pub(super) quantity: String,
    pub(super) observation: String,
    pub(super) identity_id: String,
    pub(super) output_role: String,
    pub(super) unit_cost: String,
    pub(super) extended_cost: String,
    pub(super) new_identity_kind: String,
    pub(super) new_identity_code: String,
}

#[derive(Clone, Debug, Default)]
pub(super) struct ExecutionDraft {
    pub(super) open: bool,
    pub(super) opened_at: Option<jiff::Timestamp>,
    pub(super) request_id: String,
    pub(super) operation_code: String,
    pub(super) resource_id: String,
    pub(super) started_at: String,
    pub(super) completed_at: String,
    pub(super) evidence: String,
    pub(super) inputs: Vec<StockLineDraft>,
    pub(super) outputs: Vec<StockLineDraft>,
    pub(super) variance_evidence: String,
    pub(super) variance_basis: String,
    pub(super) hold_override_reason: String,
    pub(super) errors: HashMap<String, Vec<String>>,
    pub(super) summary: ErrorSummary,
}

impl ExecutionDraft {
    pub(super) fn open_fresh(
        &mut self,
        selected: Option<&SelectedRevisions>,
        traveller: Option<&Traveller>,
        locations: &[Location],
        materials: &[Material],
        display: &DisplayContext,
    ) {
        self.open = true;
        self.request_id = format!("exec:{}", jiff::Timestamp::now().as_nanosecond());
        let now = jiff::Timestamp::now();
        let started = now.checked_sub(jiff::Span::new().minutes(5)).unwrap_or(now);
        self.opened_at = Some(now);
        self.started_at = time::input(display, started).unwrap_or_default();
        self.completed_at = time::input(display, now).unwrap_or_default();
        self.evidence.clear();
        self.variance_evidence.clear();
        self.variance_basis.clear();
        self.hold_override_reason.clear();
        self.clear_errors();
        let default_loc = locations
            .first()
            .map(|l| l.id.to_string())
            .unwrap_or_default();
        if let Some(sel) = selected {
            if let Some(first_op) = sel.routing.operations.first() {
                self.operation_code = first_op.code.clone();
                self.seed_for_operation(sel, &first_op.code, &default_loc, materials);
                return;
            }
        }
        self.operation_code = traveller
            .and_then(|t| t.operations.first())
            .map(|step| step.code.clone())
            .unwrap_or_default();
        self.resource_id.clear();
        self.inputs = vec![StockLineDraft {
            location_id: default_loc,
            observation: "measured".into(),
            ..StockLineDraft::default()
        }];
        self.outputs.clear();
    }

    pub(super) fn clear_errors(&mut self) {
        self.errors.clear();
        self.summary = ErrorSummary::new("exec-error-summary");
    }

    fn clear_variance_errors(&mut self) {
        self.errors.remove("exec-variance-evidence");
        self.errors.remove("exec-variance-basis");
        self.summary
            .items
            .retain(|i| i.target != "exec-variance-evidence" && i.target != "exec-variance-basis");
    }

    fn seed_for_operation(
        &mut self,
        selected: &SelectedRevisions,
        op_code: &str,
        default_loc: &str,
        materials: &[Material],
    ) {
        self.clear_errors();
        let Some(op) = selected
            .routing
            .operations
            .iter()
            .find(|o| o.code == op_code)
        else {
            return;
        };
        self.resource_id = op
            .allowed_resource_ids
            .first()
            .map(i64::to_string)
            .unwrap_or_default();
        let drafts = |role: &str, items: &[i64]| {
            let mut drafts = Vec::new();
            let mut seen = std::collections::BTreeSet::new();
            for &item_id in items {
                if !seen.insert(item_id) {
                    continue;
                }
                let native = materials
                    .iter()
                    .find(|m| m.item_id == item_id)
                    .map(|m| m.native_unit.id);
                // A named output and a different output of the same material
                // must stay separate. Never suggest only part of a mixed-unit group.
                let mut totals = BTreeMap::new();
                for line in selected
                    .formula
                    .lines
                    .iter()
                    .filter(|l| l.role == role && l.item_id == item_id)
                {
                    let total = totals
                        .entry(line.output_role.clone().unwrap_or_default())
                        .or_insert(Some(Decimal::ZERO));
                    *total = total.and_then(|sum| {
                        if native != Some(line.unit_id) {
                            return None;
                        }
                        sum.checked_add(Decimal::from_str_exact(line.quantity.trim()).ok()?)
                    });
                }
                if totals.is_empty() {
                    totals.insert(String::new(), None);
                }
                for (output_role, total) in totals {
                    drafts.push(StockLineDraft {
                        item_id: item_id.to_string(),
                        location_id: default_loc.to_owned(),
                        quantity: total.map(|q| q.normalize().to_string()).unwrap_or_default(),
                        observation: "measured".into(),
                        output_role,
                        ..StockLineDraft::default()
                    });
                }
            }
            drafts
        };
        self.inputs = drafts("input", &op.inputs);
        self.outputs = drafts("output", &op.outputs);
    }

    pub(super) fn handle_event(
        &mut self,
        kind: &str,
        payload: &Value,
        selected: Option<&SelectedRevisions>,
        locations: &[Location],
        materials: &[Material],
    ) -> Result<bool> {
        let default_loc = locations
            .first()
            .map(|l| l.id.to_string())
            .unwrap_or_default();
        match kind {
            "close_execution" => {
                self.open = false;
                self.clear_errors();
            }
            "exec_change_head" => {
                let posted = s::form(payload, "exec")?;
                let prev_op = self.operation_code.clone();
                if let Some(v) = posted.get("operation_code") {
                    self.operation_code = v.strip_prefix("new:").unwrap_or(v).trim().to_owned();
                }
                for (key, target) in [
                    ("resource_id", &mut self.resource_id),
                    ("started_at", &mut self.started_at),
                    ("completed_at", &mut self.completed_at),
                    ("evidence", &mut self.evidence),
                ] {
                    if let Some(v) = posted.get(key) {
                        *target = v.clone();
                    }
                }
                if self.operation_code != prev_op {
                    if let Some(sel) = selected {
                        let code = self.operation_code.clone();
                        self.seed_for_operation(sel, &code, &default_loc, materials);
                    }
                }
            }
            "exec_add_input" => {
                self.inputs.push(StockLineDraft {
                    location_id: default_loc,
                    observation: "measured".into(),
                    ..StockLineDraft::default()
                });
            }
            "exec_remove_input" => {
                if let Some(idx) = s::text(payload, "row")
                    .parse::<usize>()
                    .ok()
                    .filter(|i| *i < self.inputs.len())
                {
                    self.inputs.remove(idx);
                    self.clear_errors();
                }
            }
            "exec_change_input" => {
                let posted = s::form(payload, "ein")?;
                if let Some(line) = posted
                    .get("row")
                    .and_then(|v| v.parse::<usize>().ok())
                    .and_then(|idx| self.inputs.get_mut(idx))
                {
                    line.item_id = s::get(&posted, "item_id").into();
                    line.location_id = s::get(&posted, "location_id").into();
                    line.quantity = s::get(&posted, "quantity").into();
                    if let Some(obs) = posted.get("observation").filter(|v| !v.is_empty()) {
                        line.observation = obs.clone();
                    }
                    if let Some(ident) = posted.get("identity_id") {
                        line.identity_id = ident.clone();
                    }
                }
                self.clear_variance_errors();
            }
            "exec_add_output" => {
                self.outputs.push(StockLineDraft {
                    location_id: default_loc,
                    observation: "measured".into(),
                    ..StockLineDraft::default()
                });
            }
            "exec_remove_output" => {
                if let Some(idx) = s::text(payload, "row")
                    .parse::<usize>()
                    .ok()
                    .filter(|i| *i < self.outputs.len())
                {
                    self.outputs.remove(idx);
                    self.clear_errors();
                }
            }
            "exec_change_output" => {
                let posted = s::form(payload, "eout")?;
                if let Some(idx) = posted.get("row").and_then(|v| v.parse::<usize>().ok()) {
                    if let Some(line) = self.outputs.get_mut(idx) {
                        line.item_id = s::get(&posted, "item_id").into();
                        line.location_id = s::get(&posted, "location_id").into();
                        line.quantity = s::get(&posted, "quantity").into();
                        if let Some(obs) = posted.get("observation").filter(|v| !v.is_empty()) {
                            line.observation = obs.clone();
                        }
                        for (key, target) in [
                            ("output_role", &mut line.output_role),
                            ("unit_cost", &mut line.unit_cost),
                            ("extended_cost", &mut line.extended_cost),
                            ("new_identity_kind", &mut line.new_identity_kind),
                            ("new_identity_code", &mut line.new_identity_code),
                        ] {
                            if let Some(v) = posted.get(key) {
                                *target = v.clone();
                            }
                        }
                    }
                }
                self.clear_variance_errors();
            }
            "exec_change_extra" => {
                let posted = s::form(payload, "extra")?;
                for (key, target) in [
                    ("variance_evidence", &mut self.variance_evidence),
                    ("variance_basis", &mut self.variance_basis),
                    ("hold_override_reason", &mut self.hold_override_reason),
                ] {
                    if let Some(v) = posted.get(key) {
                        *target = v.clone();
                    }
                }
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    pub(super) fn build_input(
        &mut self,
        company_id: i64,
        order_id: i64,
        is_custom: bool,
        display: &DisplayContext,
    ) -> Option<Value> {
        self.clear_errors();
        if self.operation_code.trim().is_empty() {
            push_error(
                &mut self.summary,
                &mut self.errors,
                "exec-operation-code",
                if is_custom {
                    "Enter an operation step."
                } else {
                    "Choose a routing operation."
                },
            );
        }
        let resource_id = self
            .resource_id
            .trim()
            .parse::<i64>()
            .ok()
            .filter(|v| *v > 0);
        if !is_custom && resource_id.is_none() {
            push_error(
                &mut self.summary,
                &mut self.errors,
                "exec-resource-id",
                "Choose an allowed resource.",
            );
        }
        let started = time::parse(display, self.started_at.trim());
        if started.is_none() {
            push_error(
                &mut self.summary,
                &mut self.errors,
                "exec-started-at",
                "Enter a valid start date and time.",
            );
        }
        let completed = if self
            .opened_at
            .and_then(|t| time::input(display, t))
            .as_deref()
            == Some(self.completed_at.trim())
        {
            self.opened_at
        } else {
            time::parse(display, self.completed_at.trim())
        };
        if completed.is_none() {
            push_error(
                &mut self.summary,
                &mut self.errors,
                "exec-completed-at",
                "Enter a valid completion date and time.",
            );
        }
        if let (Some(s_ts), Some(c_ts)) = (started, completed) {
            if s_ts > c_ts {
                push_error(
                    &mut self.summary,
                    &mut self.errors,
                    "exec-completed-at",
                    "Completion time cannot be earlier than start time.",
                );
            }
        }
        if self.evidence.trim().is_empty() {
            push_error(
                &mut self.summary,
                &mut self.errors,
                "exec-evidence",
                "Run log or reference cannot be blank.",
            );
        }

        let ident_of = |s: &str| s.trim().parse::<i64>().ok().filter(|v| *v > 0);
        let mut inputs = Vec::new();
        for (idx, row) in self.inputs.iter().enumerate() {
            if row.item_id.trim().is_empty() && row.quantity.trim().is_empty() {
                continue;
            }
            let dom = format!("exec-in-{idx}");
            let item = ident_of(&row.item_id);
            if item.is_none() {
                push_error(
                    &mut self.summary,
                    &mut self.errors,
                    &format!("{dom}-item"),
                    format!("Input {}: choose a material.", idx + 1),
                );
            }
            let loc = ident_of(&row.location_id);
            if loc.is_none() {
                push_error(
                    &mut self.summary,
                    &mut self.errors,
                    &format!("{dom}-loc"),
                    format!("Input {}: choose a stock location.", idx + 1),
                );
            }
            let qty = Decimal::from_str(row.quantity.trim())
                .ok()
                .filter(|d| *d > Decimal::ZERO);
            if qty.is_none() {
                push_error(
                    &mut self.summary,
                    &mut self.errors,
                    &format!("{dom}-qty"),
                    format!("Input {}: quantity must be greater than zero.", idx + 1),
                );
            }
            let ident = if row.identity_id.trim().is_empty() {
                None
            } else {
                match ident_of(&row.identity_id) {
                    Some(id) => Some(id),
                    None => {
                        push_error(
                            &mut self.summary,
                            &mut self.errors,
                            &format!("{dom}-ident"),
                            format!("Input {}: identity ID must be a positive integer.", idx + 1),
                        );
                        None
                    }
                }
            };
            if let (Some(item_id), Some(location_id), Some(quantity)) = (item, loc, qty) {
                let obs = if row.observation.is_empty() {
                    "measured"
                } else {
                    row.observation.as_str()
                };
                let mut obj = Map::new();
                obj.insert("item_id".into(), json!(item_id));
                obj.insert("location_id".into(), json!(location_id));
                obj.insert("quantity".into(), json!(quantity.to_string()));
                obj.insert("observation".into(), json!(obs));
                if let Some(id) = ident {
                    obj.insert("identity_id".into(), json!(id));
                }
                inputs.push(Value::Object(obj));
            }
        }

        let mut outputs = Vec::new();
        for (idx, row) in self.outputs.iter().enumerate() {
            if row.item_id.trim().is_empty()
                && row.quantity.trim().is_empty()
                && row.unit_cost.trim().is_empty()
                && row.extended_cost.trim().is_empty()
            {
                continue;
            }
            let dom = format!("exec-out-{idx}");
            let item = ident_of(&row.item_id);
            let loc = ident_of(&row.location_id);
            let qty = Decimal::from_str(row.quantity.trim())
                .ok()
                .filter(|d| *d > Decimal::ZERO);
            for (bad, field, msg) in [
                (item.is_none(), "item", "choose a material."),
                (loc.is_none(), "loc", "choose a stock location."),
                (qty.is_none(), "qty", "quantity must be greater than zero."),
            ] {
                if bad {
                    push_error(
                        &mut self.summary,
                        &mut self.errors,
                        &format!("{dom}-{field}"),
                        format!("Output {}: {msg}", idx + 1),
                    );
                }
            }
            let new_ident = match (row.new_identity_kind.trim(), row.new_identity_code.trim()) {
                ("", "") => None,
                (kind @ ("lot" | "unit"), code) if !code.is_empty() => {
                    Some(json!({"kind": kind, "code": code}))
                }
                _ => {
                    push_error(
                        &mut self.summary,
                        &mut self.errors,
                        &format!("{dom}-ident-code"),
                        format!(
                            "Output {}: fill in both the lot/unit type and code, or neither.",
                            idx + 1
                        ),
                    );
                    None
                }
            };
            if let (Some(item_id), Some(location_id), Some(quantity)) = (item, loc, qty) {
                let obs = if row.observation.is_empty() {
                    "measured"
                } else {
                    row.observation.as_str()
                };
                let mut obj = Map::new();
                obj.insert("item_id".into(), json!(item_id));
                obj.insert("location_id".into(), json!(location_id));
                obj.insert("quantity".into(), json!(quantity.to_string()));
                obj.insert("observation".into(), json!(obs));
                for (name, value) in [
                    ("unit_cost", row.unit_cost.trim()),
                    ("extended_cost", row.extended_cost.trim()),
                ] {
                    if !value.is_empty() {
                        obj.insert(name.into(), json!(value));
                    }
                }
                let role = row.output_role.trim();
                if !role.is_empty() {
                    obj.insert("output_role".into(), json!(role));
                }
                if let Some(ident) = new_ident {
                    obj.insert("identity".into(), ident);
                }
                outputs.push(Value::Object(obj));
            }
        }

        if inputs.is_empty() && outputs.is_empty() {
            push_error(
                &mut self.summary,
                &mut self.errors,
                "exec-add-output",
                "Add at least one input or output stock line.",
            );
        }

        let variance = match (self.variance_evidence.trim(), self.variance_basis.trim()) {
            ("", "") => None,
            (ev, basis) if !ev.is_empty() && !basis.is_empty() => Some(json!({
                "shared": {
                    "evidence": ev,
                    "reconciliation_basis": basis,
                }
            })),
            (ev, basis) => {
                if ev.is_empty() {
                    push_error(
                        &mut self.summary,
                        &mut self.errors,
                        "exec-variance-evidence",
                        "Enter variance evidence, or leave both blank.",
                    );
                }
                if basis.is_empty() {
                    push_error(
                        &mut self.summary,
                        &mut self.errors,
                        "exec-variance-basis",
                        "Enter a variance reason, or leave both blank.",
                    );
                }
                None
            }
        };

        if !self.summary.items.is_empty() {
            return None;
        }
        let mut payload = json!({
            "company_id": company_id,
            "order_id": order_id,
            "request_id": self.request_id,
            "operation_code": self.operation_code.trim(),
            "started_at": started.unwrap().to_string(),
            "completed_at": completed.unwrap().to_string(),
            "evidence": self.evidence.trim(),
            "inputs": inputs,
            "outputs": outputs,
        });
        if let Some(res_id) = resource_id {
            payload["resource_id"] = json!(res_id);
        }
        if let Some(var) = variance {
            payload["variance"] = var;
        }
        let reason = self.hold_override_reason.trim();
        if !reason.is_empty() {
            payload["hold_override"] = json!({"reason": reason});
        }
        Some(payload)
    }

    pub(super) fn apply_submit_error(&mut self, message: &str, can_override: bool) -> String {
        let lower = message.to_lowercase();
        if message.starts_with("No variance") {
            let human = "Quantities already balance, so no variance is needed. Clear the variance fields and try again.".to_owned();
            self.summary.push("exec-variance-evidence", &human);
            self.errors
                .entry("exec-variance-evidence".into())
                .or_default()
                .push("Clear variance evidence when quantities already balance.".into());
            if !self.variance_basis.trim().is_empty() {
                self.errors
                    .entry("exec-variance-basis".into())
                    .or_default()
                    .push("Clear the variance reason when quantities already balance.".into());
            }
            return human;
        }
        if message.contains("Variance required") || lower.contains("variance") {
            let human = "Input and output quantities differ. Enter variance evidence and a variance reason below.".to_owned();
            self.summary.push("exec-variance-evidence", &human);
            let missing_ev = self.variance_evidence.trim().is_empty();
            let missing_basis = self.variance_basis.trim().is_empty();
            if missing_ev {
                self.errors
                    .entry("exec-variance-evidence".into())
                    .or_default()
                    .push("Enter variance evidence for the quantity difference.".into());
            }
            if missing_basis {
                self.errors
                    .entry("exec-variance-basis".into())
                    .or_default()
                    .push("Enter a variance reason.".into());
            }
            if !missing_ev && !missing_basis {
                self.errors
                    .entry("exec-variance-evidence".into())
                    .or_default()
                    .push(human.clone());
            }
            return human;
        }
        if message.contains("Material held")
            || lower.contains("hold override")
            || lower.contains("override refused")
        {
            let human = if lower.contains("impersonation") {
                "Material hold overrides cannot be recorded while impersonating another user."
                    .to_owned()
            } else if lower.contains("denied") {
                bilibi_ui::forbidden("override a material hold")
            } else if !can_override {
                "This input lot is on material hold. Ask your administrator if you need access to draw it early."
                    .to_owned()
            } else if message.contains("Invalid hold override") {
                "Enter a valid hold override reason to draw held material early.".to_owned()
            } else {
                "This input lot is on material hold. Enter a hold override reason below to draw it early."
                    .to_owned()
            };
            if can_override {
                push_error(
                    &mut self.summary,
                    &mut self.errors,
                    "exec-hold-override-reason",
                    human.clone(),
                );
            } else {
                self.summary.push("exec-evidence", &human);
            }
            return human;
        }
        if message.starts_with("Start time") {
            push_error(
                &mut self.summary,
                &mut self.errors,
                "exec-started-at",
                message,
            );
            return message.to_owned();
        }
        self.summary.push("exec-evidence", message);
        message.to_owned()
    }

    pub(super) fn needs_variance(
        &self,
        selected: Option<&SelectedRevisions>,
        materials: &[Material],
    ) -> bool {
        let clear_hint = self
            .errors
            .get("exec-variance-evidence")
            .is_some_and(|errs| errs.iter().any(|m| m.starts_with("Clear")));
        if clear_hint {
            return false;
        }
        if self.errors.contains_key("exec-variance-evidence")
            || self.errors.contains_key("exec-variance-basis")
        {
            return true;
        }
        let has_in = self
            .inputs
            .iter()
            .any(|l| !l.item_id.trim().is_empty() && !l.quantity.trim().is_empty());
        let has_out = self
            .outputs
            .iter()
            .any(|l| !l.item_id.trim().is_empty() && !l.quantity.trim().is_empty());
        if !has_in || !has_out {
            return false;
        }
        let native_unit_id = |item_id: i64| -> Option<i64> {
            materials
                .iter()
                .find(|m| m.item_id == item_id)
                .map(|m| m.native_unit.id)
        };
        let mut by_unit: BTreeMap<i64, Decimal> = BTreeMap::new();
        let mut actual_by_role: BTreeMap<(&str, i64), Decimal> = BTreeMap::new();
        let mut any_line = false;
        for (role, sign, lines) in [
            ("input", Decimal::ONE, &self.inputs),
            ("output", -Decimal::ONE, &self.outputs),
        ] {
            for line in lines {
                let Ok(item_id) = line.item_id.trim().parse::<i64>() else {
                    continue;
                };
                let Ok(qty) = Decimal::from_str(line.quantity.trim()) else {
                    continue;
                };
                if qty <= Decimal::ZERO {
                    continue;
                }
                let Some(unit_id) = native_unit_id(item_id) else {
                    continue;
                };
                any_line = true;
                *by_unit.entry(unit_id).or_default() += sign * qty;
                *actual_by_role.entry((role, item_id)).or_default() += qty;
            }
        }
        if !any_line || by_unit.values().all(Decimal::is_zero) {
            return false;
        }
        if let Some(sel) = selected {
            if let Some(op) = sel
                .routing
                .operations
                .iter()
                .find(|o| o.code == self.operation_code)
            {
                let mut formula_by_role: BTreeMap<(&str, i64), Decimal> = BTreeMap::new();
                let mut comparable = true;
                for line in &sel.formula.lines {
                    let in_op = match line.role.as_str() {
                        "input" => op.inputs.contains(&line.item_id),
                        "output" => op.outputs.contains(&line.item_id),
                        _ => false,
                    };
                    if !in_op {
                        continue;
                    }
                    let Some(native) = native_unit_id(line.item_id) else {
                        comparable = false;
                        break;
                    };
                    if line.unit_id != native {
                        comparable = false;
                        break;
                    }
                    let Ok(qty) = Decimal::from_str(line.quantity.trim()) else {
                        comparable = false;
                        break;
                    };
                    let key = if line.role == "input" {
                        ("input", line.item_id)
                    } else {
                        ("output", line.item_id)
                    };
                    *formula_by_role.entry(key).or_default() += qty;
                }
                if comparable && !formula_by_role.is_empty() && formula_by_role == actual_by_role {
                    return false;
                }
            }
        }
        true
    }
}
