//! Routing, formula, BOM property, and custom step cards for `/factory/orders/{id}`.
use super::{order_detail::OrderDetail, order_shared::Stack, shared as s};
use bilibi_database::Result;
use bilibi_ui::{Card, Cell, Fact, Facts, FlexRow, FlexTable, Html};
use serde_json::Value;

impl OrderDetail {
    pub(super) fn custom_steps_card(&self) -> Result<Html> {
        if self.selected.is_some() {
            return Ok(Html::EMPTY);
        }
        let Some(traveller) = &self.traveller else {
            return Ok(Html::EMPTY);
        };
        if traveller.operations.is_empty() {
            return Ok(Html::EMPTY);
        }
        let mut rows = Vec::with_capacity(traveller.operations.len());
        for step in &traveller.operations {
            let run_count = self
                .execution_refs
                .iter()
                .filter(|(_, code)| code == &step.code)
                .count();
            let mut row = FlexRow::new(&step.code)
                .cell("sequence", Cell::text(step.sequence.to_string()))
                .cell("code", Cell::text(&step.code))
                .cell("runs", Cell::text(run_count.to_string()))
                .cell(
                    "instructions",
                    Cell::text(step.instructions.as_deref().unwrap_or("—")),
                );
            row.dom_id = Some(format!("order-custom-step-{}", step.code));
            rows.push(row);
        }
        let mut table = FlexTable::new(
            "order-custom-steps-table",
            self.custom_step_columns.flex_columns(),
            rows,
        )
        .phone_columns(&["code", "sequence", "runs", "instructions"]);
        table.zoom = self.custom_step_columns.zoom;
        table.suggestions = self.custom_step_columns.flex_suggestions();
        table.framed = false;
        table.event = "custom_steps_grid";
        table.caption = "Planned job steps";
        s::render(Card {
            id: "order-custom-steps",
            title: "Planned steps",
            inner_class: "p-0",
            body: s::render(table)?,
            ..Card::default()
        })
    }

    pub(super) fn routing_card(&self) -> Result<Html> {
        let Some(selected) = &self.selected else {
            return Ok(Html::EMPTY);
        };
        let mut rows = Vec::new();
        for op in &selected.routing.operations {
            let ins: Vec<_> = op.inputs.iter().map(|id| self.item_sku(*id)).collect();
            let outs: Vec<_> = op.outputs.iter().map(|id| self.item_sku(*id)).collect();
            let res: Vec<_> = op
                .allowed_resource_ids
                .iter()
                .map(|id| self.resource_label(*id))
                .collect();
            let run_count = self
                .execution_refs
                .iter()
                .filter(|(_, code)| code == &op.code)
                .count();
            let instructions = self
                .traveller
                .as_ref()
                .and_then(|t| t.operations.iter().find(|s| s.code == op.code))
                .and_then(|s| s.instructions.as_deref())
                .unwrap_or("—");
            let mut row = FlexRow::new(&op.code)
                .cell("sequence", Cell::text(op.sequence.to_string()))
                .cell("code", Cell::text(&op.code))
                .cell(
                    "inputs",
                    Cell::text(if ins.is_empty() {
                        "—".into()
                    } else {
                        ins.join(", ")
                    }),
                )
                .cell("outputs", Cell::text(outs.join(", ")))
                .cell("resources", Cell::text(res.join(", ")))
                .cell("runs", Cell::text(run_count.to_string()))
                .cell("instructions", Cell::text(instructions));
            row.dom_id = Some(format!("order-routing-op-{}", op.code));
            rows.push(row);
        }
        let mut table = FlexTable::new(
            "order-routing-table",
            self.routing_columns.flex_columns(),
            rows,
        )
        .phone_columns(&["code", "sequence", "resources", "runs"]);
        table.zoom = self.routing_columns.zoom;
        table.suggestions = self.routing_columns.flex_suggestions();
        table.framed = false;
        table.event = "routing_grid";
        table.caption = "Saved routing steps";
        s::render(Card {
            id: "order-routing",
            title: &format!("Saved routing (v{})", selected.routing.version),
            inner_class: "p-0",
            body: s::render(table)?,
            ..Card::default()
        })
    }

    pub(super) fn formula_card(&self) -> Result<Html> {
        let Some(selected) = &self.selected else {
            return Ok(Html::EMPTY);
        };
        let mut rows = Vec::new();
        for (idx, line) in selected.formula.lines.iter().enumerate() {
            let mut details = Vec::new();
            if let Some(role) = &line.output_role {
                details.push(format!("Role: {role}"));
            }
            if let Some(hours) = line
                .material_hold_rule
                .as_ref()
                .and_then(|r| r.get("hours"))
                .and_then(Value::as_i64)
            {
                details.push(format!("Hold: {hours}h"));
            }
            let mut row = FlexRow::new(format!("{idx}"))
                .cell(
                    "role",
                    Cell::text(if line.role == "input" {
                        "Input"
                    } else {
                        "Output"
                    }),
                )
                .cell("item", Cell::text(self.item_label(line.item_id)))
                .cell("quantity", Cell::text(&line.quantity))
                .cell("unit", Cell::text(self.unit_code(line.unit_id)))
                .cell(
                    "details",
                    Cell::text(if details.is_empty() {
                        "—".into()
                    } else {
                        details.join(" · ")
                    }),
                );
            row.dom_id = Some(format!("order-formula-line-{idx}"));
            rows.push(row);
        }
        let mut table = FlexTable::new(
            "order-formula-table",
            self.formula_columns.flex_columns(),
            rows,
        )
        .phone_columns(&["item", "role", "quantity", "unit"]);
        table.zoom = self.formula_columns.zoom;
        table.suggestions = self.formula_columns.flex_suggestions();
        table.framed = false;
        table.event = "formula_grid";
        table.caption = "Saved formula lines";

        let mut parts = vec![s::render(Card {
            id: "order-formula",
            title: &format!("Saved formula (v{})", selected.formula.version),
            inner_class: "p-0",
            body: s::render(table)?,
            ..Card::default()
        })?];

        if let Some(props) = selected
            .formula
            .process_config
            .get("properties")
            .and_then(Value::as_object)
        {
            if !props.is_empty() {
                let mut formatted: Vec<(String, String, String)> = Vec::new();
                for (key, val) in props {
                    let (label, text) = format_property_spec(key, val);
                    formatted.push((format!("order-prop-{key}"), label, text));
                }
                let facts: Vec<Fact<'_>> = formatted
                    .iter()
                    .map(|(id, label, text)| Fact {
                        title: label,
                        id,
                        value: Html::text(text),
                    })
                    .collect();
                parts.push(s::render(Card {
                    id: "order-bom-properties",
                    title: "BOM physical & technical properties",
                    body: s::render(Facts {
                        id: "order-bom-properties-facts",
                        items: facts,
                    })?,
                    ..Card::default()
                })?);
            }
        }
        s::render(Stack { parts })
    }
}

fn format_property_spec(key: &str, val: &Value) -> (String, String) {
    match val {
        Value::Object(spec) => {
            let label = spec
                .get("label")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(key)
                .to_owned();
            let v = spec
                .get("value")
                .filter(|x| !x.is_null())
                .map(|x| {
                    x.as_str()
                        .map(str::to_owned)
                        .unwrap_or_else(|| x.to_string())
                })
                .unwrap_or_default();
            let unit = spec
                .get("unit")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty());
            let bound = |k: &str| match spec.get(k) {
                Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
                Some(Value::Number(n)) => Some(n.to_string()),
                _ => None,
            };
            let min = bound("min");
            let max = bound("max");
            let mut out = v;
            if let Some(u) = unit {
                if !out.is_empty() {
                    out.push(' ');
                }
                out.push_str(u);
            }
            if min.is_some() || max.is_some() {
                if !out.is_empty() {
                    out.push(' ');
                }
                out.push_str(&format!(
                    "({}..{})",
                    min.as_deref().unwrap_or("—"),
                    max.as_deref().unwrap_or("—")
                ));
            }
            (label, out)
        }
        Value::String(s) => (key.to_owned(), s.clone()),
        other => (key.to_owned(), other.to_string()),
    }
}
