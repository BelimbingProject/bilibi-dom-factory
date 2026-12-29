//! Work instructions frozen with the order's exact published routing, or ad-hoc
//! steps recorded on a custom make-to-order job.
use crate::{Error, ProductionExecution, Result};
use bilibi_factory_inventory::ProductionImport;
use bilibi_factory_product_definition::SelectedRevisions;
use bilibi_tenancy::Scope;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use tokio_postgres::Transaction;

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkPlan {
    pub target_quantity: Option<String>,
    pub target_unit_id: Option<i64>,
    /// Unit label for a custom job when the customer order line names a unit
    /// without an Inventory `target_unit_id`.
    #[serde(default)]
    pub target_unit_code: Option<String>,
    pub due_on: Option<String>,
    #[serde(default)]
    pub instructions: Vec<WorkInstruction>,
    /// Optional ad-hoc steps for a custom order that has no published routing.
    #[serde(default)]
    pub steps: Vec<WorkStep>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkInstruction {
    pub operation: String,
    pub instructions: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WorkStep {
    pub code: String,
    #[serde(default)]
    pub instructions: Option<String>,
}

/// Frozen work traveller snapshot stored on a production order at creation.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct Traveller {
    pub issuer: String,
    pub quantity: Option<String>,
    pub unit: Option<String>,
    pub due_on: Option<String>,
    pub operations: Vec<TravellerStep>,
}

/// One step in a frozen work traveller snapshot.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct TravellerStep {
    pub sequence: i64,
    pub code: String,
    pub instructions: Option<String>,
}

fn invalid(field: &'static str, message: &'static str) -> Error {
    Error::Invalid { field, message }
}

/// An exact positive decimal that fits `numeric(36,12)`, as typed.
pub(crate) async fn positive_quantity(
    client: &Transaction<'_>,
    field: &'static str,
    raw: &str,
) -> Result<String> {
    let text = raw.trim();
    let valid: bool = client
        .query_one(
            "SELECT CASE WHEN $1 ~ '^[0-9]{1,24}([.][0-9]{1,12})?$'
                           THEN $1::numeric > 0 ELSE false END",
            &[&text],
        )
        .await?
        .get(0);
    if !valid {
        return Err(invalid(field, "must be a positive decimal"));
    }
    Ok(text.to_owned())
}

impl ProductionExecution {
    pub(crate) async fn freeze_traveller(
        &self,
        client: &Transaction<'_>,
        scope: &Scope,
        company: i64,
        import: Option<&ProductionImport<'_>>,
        picked: Option<SelectedRevisions>,
        plan: &WorkPlan,
    ) -> Result<Traveller> {
        let issuer = bilibi_company::identity(client, scope, company)
            .await?
            .ok_or(bilibi_database::Error::NotFound)?;
        let unit_code = plan
            .target_unit_code
            .as_deref()
            .map(str::trim)
            .filter(|code| !code.is_empty());
        if plan.target_unit_id.is_some() && unit_code.is_some() {
            return Err(invalid(
                "Target unit",
                "cannot combine target_unit_id and target_unit_code",
            ));
        }
        let (quantity, unit) = match (&plan.target_quantity, plan.target_unit_id, unit_code) {
            (None, None, None) => (None, None),
            (Some(quantity), Some(id), None) => {
                let text = positive_quantity(client, "Target quantity", quantity).await?;
                let inventory = &self.completer.inventory;
                let unit = match import {
                    Some(import) => inventory.get_import_unit_on(client, import, id).await?,
                    None => inventory.get_unit_on(client, scope, company, id).await?,
                };
                if unit.retired {
                    return Err(invalid("Target unit", "must be active"));
                }
                (Some(text), Some(unit.code))
            }
            (Some(quantity), None, Some(code)) if picked.is_none() => {
                if code.chars().count() > 32 || code.contains('\0') {
                    return Err(invalid("Target unit", "should be at most 32 character(s)"));
                }
                let text = positive_quantity(client, "Target quantity", quantity).await?;
                (Some(text), Some(code.to_owned()))
            }
            (_, None, Some(_)) => {
                return Err(invalid(
                    "Target unit",
                    "must use target_unit_id on a defined product order",
                ))
            }
            _ => {
                return Err(invalid(
                    "Target quantity",
                    "and unit must be provided together",
                ))
            }
        };
        let due_on = plan
            .due_on
            .as_deref()
            .map(|date| {
                date.parse::<jiff::civil::Date>()
                    .map(|date| date.to_string())
                    .map_err(|_| invalid("Due date", "must be a calendar date"))
            })
            .transpose()?;
        let operations = if let Some(picked) = picked {
            if !plan.steps.is_empty() {
                return Err(invalid(
                    "Steps",
                    "are only used on custom orders without a routing revision",
                ));
            }
            let known: BTreeSet<_> = picked
                .routing
                .operations
                .iter()
                .map(|op| op.code.as_str())
                .collect();
            let mut notes = BTreeMap::new();
            for item in &plan.instructions {
                let instructions = item.instructions.trim();
                if instructions.is_empty()
                    || instructions.len() > 12_000
                    || instructions.contains('\0')
                {
                    return Err(invalid(
                        "Instructions",
                        "must contain between 1 and 12,000 bytes",
                    ));
                }
                if !known.contains(item.operation.as_str())
                    || notes
                        .insert(item.operation.as_str(), instructions)
                        .is_some()
                {
                    return Err(invalid(
                        "Instructions",
                        "must name each published routing operation at most once",
                    ));
                }
            }
            let mut operations: Vec<_> = picked
                .routing
                .operations
                .into_iter()
                .map(|operation| {
                    let instructions = notes
                        .get(operation.code.as_str())
                        .map(|text| (*text).to_owned());
                    TravellerStep {
                        sequence: operation.sequence,
                        code: operation.code,
                        instructions,
                    }
                })
                .collect();
            operations.sort_by_key(|operation| operation.sequence);
            operations
        } else {
            if !plan.instructions.is_empty() {
                return Err(invalid(
                    "Instructions",
                    "use steps on custom orders without a routing revision",
                ));
            }
            if plan.steps.len() > 200 {
                return Err(invalid("Steps", "cannot exceed 200 steps"));
            }
            let mut seen = BTreeSet::new();
            let mut operations = Vec::with_capacity(plan.steps.len());
            for (idx, step) in plan.steps.iter().enumerate() {
                let code = step.code.trim();
                if code.is_empty() || code.chars().count() > 64 || code.contains('\0') {
                    return Err(invalid(
                        "Steps",
                        "each step code must be between 1 and 64 characters",
                    ));
                }
                if !seen.insert(code.to_owned()) {
                    return Err(invalid("Steps", "step codes must be unique"));
                }
                let instructions = match step.instructions.as_deref().map(str::trim) {
                    None | Some("") => None,
                    Some(text) => {
                        if text.len() > 12_000 || text.contains('\0') {
                            return Err(invalid(
                                "Instructions",
                                "must contain between 1 and 12,000 bytes",
                            ));
                        }
                        Some(text.to_owned())
                    }
                };
                operations.push(TravellerStep {
                    sequence: (idx as i64) + 1,
                    code: code.to_owned(),
                    instructions,
                });
            }
            operations
        };
        Ok(Traveller {
            issuer: issuer.display_name,
            quantity,
            unit,
            due_on,
            operations,
        })
    }
}
