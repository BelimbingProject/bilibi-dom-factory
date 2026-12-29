//! Material hold rule evaluation, override shape checks, and source-transaction
//! age checks for [`crate::completion::Completer`].
use crate::{
    completion::{Completer, Request},
    contributions::HOLD_OVERRIDE,
    model::{Approver, HoldOverrideRequest, Source},
    orders, Error, Result, AUTHORITY,
};
use bilibi_factory_inventory::StockLine;
use bilibi_factory_product_definition::SelectedRevisions;
use bilibi_tenancy::Scope;
use serde::Serialize;
use serde_json::Value;
use std::{
    collections::HashSet,
    time::{Duration, SystemTime},
};

/// Who is recording, from the Scope alone: the user, or an agent acting for
/// the user. Callers cannot name a recorder.
#[derive(Clone, Debug, Serialize)]
pub(crate) struct Recorder {
    pub(crate) kind: &'static str,
    pub(crate) id: i64,
    pub(crate) acting_for_user_id: Option<i64>,
}

pub(crate) fn recorder(scope: &Scope) -> Recorder {
    match scope.agent() {
        Some(agent) => Recorder {
            kind: "agent",
            id: agent.connection(),
            acting_for_user_id: Some(scope.user()),
        },
        None => Recorder {
            kind: "user",
            id: scope.user(),
            acting_for_user_id: None,
        },
    }
}

/// A hold override that passed shape checks, before Authz decides it.
#[derive(Clone, Debug, Serialize)]
pub(crate) struct Override {
    pub(crate) approver: Option<Approver>,
    pub(crate) recorder: Recorder,
    pub(crate) reason: String,
    pub(crate) evidence: Option<String>,
    pub(crate) occurred_at: Option<SystemTime>,
}

/// The override evidence one held input needs recorded.
#[derive(Clone)]
pub(crate) struct Applied {
    pub(crate) approver: Option<Approver>,
    pub(crate) recorder: Recorder,
    pub(crate) reason: String,
    pub(crate) evidence: Option<String>,
    pub(crate) occurred_at: SystemTime,
    pub(crate) source_transaction_id: i64,
    pub(crate) identity_id: i64,
    pub(crate) item_id: i64,
}

fn nonblank(text: &str) -> bool {
    !text.trim().is_empty()
}

/// A Formula input's `material_hold_rule`, or a Formula or routing
/// `process_config.material_hold_rules` entry keyed by the input's item ID;
/// the longest applicable minimum governs.
pub(crate) fn hold_rules(
    selected: &SelectedRevisions,
    inputs: &[StockLine],
) -> Result<Vec<(usize, i64)>> {
    let mut holds = Vec::new();
    for (index, input) in inputs.iter().enumerate() {
        let mut rules: Vec<Value> = selected
            .formula
            .lines
            .iter()
            .filter(|line| line.role == "input" && line.item_id == input.item_id)
            .filter_map(|line| line.material_hold_rule.clone().map(Value::Object))
            .collect();
        let key = input.item_id.to_string();
        for config in [
            &selected.formula.process_config,
            &selected.routing.process_config,
        ] {
            match config
                .get("material_hold_rules")
                .and_then(Value::as_object)
                .and_then(|rules| rules.get(&key))
            {
                None | Some(Value::Null) => {}
                Some(Value::Array(list)) => rules.extend(list.iter().cloned()),
                Some(rule) => rules.push(rule.clone()),
            }
        }
        if rules.is_empty() {
            continue;
        }
        let hours = rules
            .iter()
            .map(|rule| {
                rule.as_object()
                    .and_then(|rule| rule.get("hours"))
                    .and_then(Value::as_i64)
                    .filter(|hours| *hours > 0)
            })
            .collect::<Option<Vec<_>>>()
            .ok_or(Error::InvalidMaterialHoldRule)?;
        holds.push((index, hours.into_iter().max().unwrap_or_default()));
    }
    Ok(holds)
}

/// Shape and recorder checks for a hold override; Authz decides it later.
pub(crate) fn override_request(
    scope: &Scope,
    source: Source,
    completed_at: SystemTime,
    request: &HoldOverrideRequest,
) -> Result<Override> {
    if !nonblank(&request.reason) {
        return Err(Error::InvalidHoldOverride);
    }
    if scope.impersonator().is_some() {
        return Err(Error::OverrideRefusedUnderImpersonation);
    }
    let recorder = recorder(scope);
    let (approver, evidence) = match source {
        Source::Live => {
            if request.approver.is_some()
                || request.evidence.is_some()
                || request.occurred_at.is_some()
            {
                return Err(Error::InvalidHoldOverride);
            }
            (
                Some(Approver {
                    kind: recorder.kind.into(),
                    id: recorder.id,
                    acting_for_user_id: recorder.acting_for_user_id,
                }),
                None,
            )
        }
        Source::Import => {
            let evidence = request
                .evidence
                .as_deref()
                .filter(|evidence| nonblank(evidence))
                .ok_or(Error::InvalidHoldOverride)?;
            if request.occurred_at.is_none_or(|at| at > completed_at) {
                return Err(Error::InvalidHoldOverride);
            }
            if request
                .approver
                .as_ref()
                .is_some_and(|approver| !approver.valid())
            {
                return Err(Error::InvalidHoldOverride);
            }
            (request.approver.clone(), Some(evidence.trim().to_owned()))
        }
    };
    Ok(Override {
        approver,
        recorder,
        reason: request.reason.trim().to_owned(),
        evidence,
        occurred_at: request.occurred_at,
    })
}

/// A stock entry that moved stock into the identity: positive, not a
/// reversal or a variance.
fn positive(quantity: &str) -> bool {
    !quantity.starts_with('-') && quantity.bytes().any(|byte| matches!(byte, b'1'..=b'9'))
}

impl Completer {
    /// Checks every held input against its immutable source transaction. The
    /// Authz decision for an override runs here, before the posting
    /// transaction, so a refused attempt keeps its decision log.
    pub(crate) async fn check_holds(
        &self,
        client: &(impl tokio_postgres::GenericClient + Sync),
        scope: &Scope,
        company: i64,
        request: &Request,
    ) -> Result<Vec<Applied>> {
        if request.holds.is_empty()
            || orders::recorded(client, scope, company, &request.request_id).await?
        {
            return Ok(Vec::new());
        }
        let mut seen = HashSet::new();
        let mut applied = Vec::new();
        for (index, hours) in &request.holds {
            let line = &request.inputs[*index];
            if !seen.insert((line.identity_id, line.item_id)) {
                continue;
            }
            if let Some(override_) = self
                .check_hold(client, scope, company, request, line, *hours)
                .await?
            {
                applied.push(override_);
            }
        }
        Ok(applied)
    }

    async fn check_hold(
        &self,
        client: &(impl tokio_postgres::GenericClient + Sync),
        scope: &Scope,
        company: i64,
        request: &Request,
        line: &StockLine,
        hours: i64,
    ) -> Result<Option<Applied>> {
        let identity_id = line
            .identity_id
            .filter(|id| *id > 0)
            .ok_or(Error::InvalidHoldSource)?;
        let identity_result = if request.source == Source::Import {
            let import = self
                .inventory
                .production_import(scope, company, &AUTHORITY)?;
            self.inventory
                .get_import_identity_on(client, &import, identity_id)
                .await
        } else {
            self.inventory
                .get_identity_on(client, scope, company, identity_id)
                .await
        };
        let identity = match identity_result {
            Ok(identity) => identity,
            Err(bilibi_factory_inventory::Error::Access(error)) => return Err(error.into()),
            Err(_) => return Err(Error::InvalidHoldSource),
        };
        if identity.item_id != line.item_id {
            return Err(Error::InvalidHoldSource);
        }
        let source_result = if request.source == Source::Import {
            let import = self
                .inventory
                .production_import(scope, company, &AUTHORITY)?;
            self.inventory
                .get_import_transaction_on(client, &import, identity.source_transaction_id)
                .await
        } else {
            self.inventory
                .get_transaction_on(client, scope, company, identity.source_transaction_id)
                .await
        };
        let source = match source_result {
            Ok(source) => source,
            Err(bilibi_factory_inventory::Error::Access(error)) => return Err(error.into()),
            Err(_) => return Err(Error::InvalidHoldSource),
        };
        if !["receipt", "output", "transform"].contains(&source.kind.as_str())
            || !source.entries.iter().any(|entry| {
                entry.identity_id == Some(identity_id)
                    && entry.role == "stock"
                    && entry.item_id == Some(line.item_id)
                    && positive(&entry.native_quantity)
            })
            || source.effective_at > request.completed_at
        {
            return Err(Error::InvalidHoldSource);
        }
        let last_added = if request.source == Source::Import {
            let import = self
                .inventory
                .production_import(scope, company, &AUTHORITY)?;
            self.inventory
                .get_import_identity_last_added_on(
                    client,
                    &import,
                    identity_id,
                    request.completed_at,
                )
                .await?
        } else {
            self.inventory
                .get_identity_last_added_on(
                    client,
                    scope,
                    company,
                    identity_id,
                    request.completed_at,
                )
                .await?
        };
        let added_at = last_added.unwrap_or(source.effective_at);
        let age = request
            .completed_at
            .duration_since(added_at)
            .unwrap_or_default();
        if age >= Duration::from_secs(hours as u64 * 3600) {
            return Ok(None);
        }
        let override_ = request.hold_override.as_ref().ok_or(Error::MaterialHeld)?;
        match bilibi_company::authorize_work_target(client, scope, company, HOLD_OVERRIDE).await {
            Ok(_) => Ok(Some(Applied {
                approver: override_.approver.clone(),
                recorder: override_.recorder.clone(),
                reason: override_.reason.clone(),
                evidence: override_.evidence.clone(),
                occurred_at: override_.occurred_at.unwrap_or_else(SystemTime::now),
                source_transaction_id: identity.source_transaction_id,
                identity_id,
                item_id: line.item_id,
            })),
            Err(bilibi_database::Error::Forbidden) => Err(Error::HoldOverrideDenied),
            Err(error) => Err(error.into()),
        }
    }
}
