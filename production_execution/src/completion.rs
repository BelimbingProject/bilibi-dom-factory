//! Operation completion: validation against the order's selected revisions (or
//! ad-hoc step and material checks on custom orders), material hold checks,
//! and the one transaction that posts the material effects through Inventory
//! and records the execution with its override evidence.
use crate::{
    completion_holds::{hold_rules, override_request, Applied, Override},
    contributions::COMPLETE,
    model::{Completion, Order, Source},
    orders, wip_relief, Error, Result, AUTHORITY,
};
use bilibi_currency::Currencies;
use bilibi_database::{Change, Db, MutationBoundary};
use bilibi_events::Events;
use bilibi_factory_inventory::{
    Decimal, Inventory, MaterialTransaction, PostingRequest, StockLine,
};
use bilibi_factory_product_definition::{ProductDefinition, SelectedRevisions};
use bilibi_tenancy::Scope;
use serde::Serialize;
use serde_json::json;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
    time::SystemTime,
};

const ACTION: &str = "factory.production_execution.complete_operation";

/// A request that passed validation, in canonical form.
#[derive(Clone, Debug, Serialize)]
pub(crate) struct Request {
    pub(crate) request_id: String,
    pub(crate) source: Source,
    pub(crate) operation_code: String,
    pub(crate) resource_id: Option<i64>,
    /// Excluded from the retry fingerprint so code edits keep retries valid.
    #[serde(skip)]
    pub(crate) resource_code: String,
    pub(crate) operator_type: String,
    pub(crate) operator_id: i64,
    pub(crate) started_at: SystemTime,
    pub(crate) completed_at: SystemTime,
    pub(crate) inputs: Vec<StockLine>,
    pub(crate) outputs: Vec<StockLine>,
    pub(crate) variance: Option<bilibi_factory_inventory::Variance>,
    /// Whether `variance` was derived from the formula instead of sent. It
    /// stays out of the retry fingerprint, so a replay matches the original
    /// even after a conversion changes.
    #[serde(skip)]
    pub(crate) derived_variance: bool,
    pub(crate) hold_override: Option<Override>,
    pub(crate) evidence: String,
    /// Input line index and the minimum hold in hours that governs it.
    #[serde(skip)]
    pub(crate) holds: Vec<(usize, i64)>,
}

pub(crate) struct Completer {
    pub mutations: Arc<MutationBoundary>,
    pub inventory: Arc<Inventory>,
    pub product_definition: Arc<ProductDefinition>,
    pub events: Arc<Events>,
    pub currencies: Arc<Currencies>,
}

/// Lines must name an allowed item (when `allowed` is `Some`), a location and a
/// positive quantity. Only the fields an execution line carries are kept.
fn lines(lines: &[StockLine], allowed: Option<&[i64]>) -> Result<Vec<StockLine>> {
    lines
        .iter()
        .map(|line| {
            if line.item_id <= 0
                || allowed.is_some_and(|list| !list.contains(&line.item_id))
                || line.location_id.is_none_or(|id| id <= 0)
                || line.quantity <= Decimal::ZERO
            {
                return Err(Error::InvalidLines);
            }
            Ok(StockLine {
                from_location_id: None,
                to_location_id: None,
                quantity: line.quantity.normalize(),
                ..line.clone()
            })
        })
        .collect()
}

fn validate_common(
    scope: &Scope,
    source: Source,
    completion: &Completion,
    allowed_inputs: Option<&[i64]>,
    allowed_outputs: Option<&[i64]>,
    selected: Option<&SelectedRevisions>,
    operation_code: String,
    resource_id: Option<i64>,
) -> Result<(Request, Option<i64>)> {
    if completion.request_id.is_empty()
        || completion.request_id.len() > 240
        || completion.evidence.is_empty()
        || completion.operator_type.is_empty()
        || completion.operator_id < 0
        || completion.started_at > completion.completed_at
        || completion.completed_at > SystemTime::now()
    {
        return Err(Error::InvalidExecution);
    }
    let inputs = lines(&completion.inputs, allowed_inputs)?;
    let outputs = lines(&completion.outputs, allowed_outputs)?;
    if source == Source::Live && outputs.iter().any(|line| line.identity_id.is_some()) {
        return Err(bilibi_factory_inventory::Error::InvalidIdentity.into());
    }
    let holds = match selected {
        Some(selected) => hold_rules(selected, &inputs)?,
        None => Vec::new(),
    };
    let hold_override = completion
        .hold_override
        .as_ref()
        .map(|request| override_request(scope, source, completion.completed_at, request))
        .transpose()?;
    if (inputs.is_empty() && outputs.is_empty())
        || (completion.variance.is_some() && (inputs.is_empty() || outputs.is_empty()))
    {
        return Err(Error::InvalidExecution);
    }
    Ok((
        Request {
            request_id: completion.request_id.clone(),
            source,
            operation_code,
            resource_id,
            resource_code: String::new(),
            operator_type: completion.operator_type.clone(),
            operator_id: completion.operator_id,
            started_at: completion.started_at,
            completed_at: completion.completed_at,
            inputs,
            outputs,
            variance: completion.variance.clone(),
            derived_variance: false,
            hold_override,
            evidence: completion.evidence.clone(),
            holds,
        },
        resource_id,
    ))
}

fn validate_routed(
    scope: &Scope,
    selected: &SelectedRevisions,
    source: Source,
    completion: &Completion,
) -> Result<(Request, Option<i64>)> {
    let resource_id = completion
        .resource_id
        .filter(|id| *id > 0)
        .ok_or(Error::InvalidExecution)?;
    let operation = selected
        .routing
        .operations
        .iter()
        .find(|operation| operation.code == completion.operation_code)
        .filter(|operation| operation.allowed_resource_ids.contains(&resource_id))
        .ok_or(Error::InvalidExecution)?;
    validate_common(
        scope,
        source,
        completion,
        Some(&operation.inputs),
        Some(&operation.outputs),
        Some(selected),
        completion.operation_code.clone(),
        Some(resource_id),
    )
}

fn validate_unrouted(
    scope: &Scope,
    source: Source,
    completion: &Completion,
) -> Result<(Request, Option<i64>)> {
    let code = completion.operation_code.trim();
    if code.is_empty() || code.chars().count() > 64 || code.contains('\0') {
        return Err(Error::InvalidExecution);
    }
    if completion.resource_id.is_some_and(|id| id <= 0) {
        return Err(Error::InvalidExecution);
    }
    validate_common(
        scope,
        source,
        completion,
        None,
        None,
        None,
        code.to_owned(),
        completion.resource_id,
    )
}

impl Completer {
    async fn read_client<'db>(&self, db: &'db Db) -> Result<&'db bilibi_database::ClientWrapper> {
        Ok(db.get().await.map_err(bilibi_database::Error::from)?)
    }

    async fn authorize_import(
        &self,
        client: &(impl tokio_postgres::GenericClient + Sync),
        scope: &Scope,
        company: i64,
        source: Source,
    ) -> Result<()> {
        if source == Source::Live {
            return Ok(());
        }
        match bilibi_company::authorize_work_target(
            client,
            scope,
            company,
            crate::contributions::IMPORT,
        )
        .await
        {
            Err(bilibi_database::Error::Forbidden) => Err(Error::ImportNotAuthorized),
            other => Ok(other.map(|_| ())?),
        }
    }

    async fn post(
        &self,
        tx: &mut bilibi_database::MutationTransaction<'_>,
        scope: &Scope,
        company: i64,
        order: &Order,
        request: &Request,
    ) -> Result<MaterialTransaction> {
        let mut context = BTreeMap::from([
            ("operation_execution".to_owned(), request.request_id.clone()),
            ("order_or_batch".to_owned(), order.code.clone()),
        ]);
        if request.resource_id.is_some() {
            context.insert("work_centre".to_owned(), request.resource_code.clone());
        }
        let mut posting = PostingRequest {
            request_id: format!("pe:{}", request.request_id),
            evidence: request.evidence.clone(),
            effective_at: Some(request.completed_at),
            context,
            ..PostingRequest::default()
        };
        let inventory = &self.inventory;
        if request.source == Source::Import {
            posting.variance.clone_from(&request.variance);
            let import = inventory.production_import(scope, company, &AUTHORITY)?;
            return Ok(inventory
                .record_import_on(tx, &import, &request.inputs, &request.outputs, &posting)
                .await?);
        }
        let mut outputs = request.outputs.clone();
        if order.is_custom() {
            for out in outputs
                .iter_mut()
                .filter(|out| out.unit_cost.is_none() && out.extended_cost.is_none())
            {
                out.unit_cost = if request.inputs.iter().any(|inp| inp.item_id == out.item_id) {
                    Some(
                        inventory
                            .item_wacd_unit_cost_for_authority_on(
                                tx.sql(),
                                scope,
                                company,
                                out.item_id,
                                request.completed_at,
                                &AUTHORITY,
                            )
                            .await?,
                    )
                } else {
                    inventory
                        .order_drawn_item_unit_cost_for_authority_on(
                            tx.sql(),
                            scope,
                            company,
                            &order.code,
                            out.item_id,
                            &AUTHORITY,
                        )
                        .await?
                };
            }
        }
        Ok(
            match (request.inputs.is_empty(), request.outputs.is_empty()) {
                (false, false) => {
                    posting.inputs.clone_from(&request.inputs);
                    posting.outputs = outputs;
                    posting.variance.clone_from(&request.variance);
                    inventory
                        .record_transform_on(tx, scope, company, &posting, &AUTHORITY)
                        .await?
                }
                (true, false) => {
                    posting.lines = outputs;
                    inventory
                        .record_output_on(tx, scope, company, &posting, &AUTHORITY)
                        .await?
                }
                _ => {
                    posting.lines.clone_from(&request.inputs);
                    inventory
                        .record_production_consumption_on(tx, scope, company, &posting, &AUTHORITY)
                        .await?
                }
            },
        )
    }

    pub(crate) async fn complete(
        &self,
        db: &mut Db,
        scope: &Scope,
        company: i64,
        order_id: i64,
        source: Source,
        completion: &Completion,
    ) -> Result<crate::Execution> {
        {
            let client = self.read_client(db).await?;
            self.preflight(&**client, scope, company, order_id, source, completion)
                .await?;
        }
        let client = db.get_mut().await.map_err(bilibi_database::Error::from)?;
        let mut tx = self
            .mutations
            .begin(client, scope.mutation_context(ACTION))
            .await?;
        let result = self
            .complete_on(&mut tx, scope, company, order_id, source, completion)
            .await;
        match result {
            Ok((execution, true)) => {
                tx.commit().await?;
                Ok(execution)
            }
            Ok((execution, false)) => {
                tx.rollback().await?;
                Ok(execution)
            }
            Err(error) => {
                tx.rollback().await?;
                Err(error)
            }
        }
    }

    pub(crate) async fn preflight(
        &self,
        client: &(impl tokio_postgres::GenericClient + Sync),
        scope: &Scope,
        company: i64,
        order_id: i64,
        source: Source,
        completion: &Completion,
    ) -> Result<()> {
        let (_, request) = self
            .prepare(client, scope, company, order_id, source, completion)
            .await?;
        self.check_holds(client, scope, company, &request).await?;
        Ok(())
    }

    async fn prepare(
        &self,
        client: &(impl tokio_postgres::GenericClient + Sync),
        scope: &Scope,
        company: i64,
        order_id: i64,
        source: Source,
        completion: &Completion,
    ) -> Result<(Order, Request)> {
        self.authorize_import(client, scope, company, source)
            .await?;
        if source == Source::Live {
            bilibi_company::authorize_work_target(client, scope, company, COMPLETE).await?;
            bilibi_company::authorize_work_target(
                client,
                scope,
                company,
                "factory.inventory.production.post",
            )
            .await?;
            // Only supplied rates are discretionary. The registered posting
            // path derives custom-job return costs after this check.
            if completion
                .inputs
                .iter()
                .chain(&completion.outputs)
                .any(|line| line.unit_cost.is_some() || line.extended_cost.is_some())
            {
                bilibi_company::authorize_work_target(
                    client,
                    scope,
                    company,
                    "factory.inventory.configuration.manage",
                )
                .await?;
            }
            bilibi_company::authorize_work_target(
                client,
                scope,
                company,
                crate::contributions::FLOOR_VIEW,
            )
            .await?;
        }
        bilibi_company::require_live(client, scope, company).await?;
        let order = orders::get_order(client, scope, company, order_id).await?;
        let recorded = orders::recorded(client, scope, company, &completion.request_id).await?;
        if source == Source::Live && !recorded {
            match order.status {
                crate::OrderStatus::Started => {}
                crate::OrderStatus::Ended => return Err(Error::OrderEnded),
                crate::OrderStatus::Created | crate::OrderStatus::Released => {
                    return Err(Error::OrderNotStarted);
                }
            }
        }
        let (mut request, resource) = match (
            order.product_id,
            order.formula_version,
            order.routing_version,
        ) {
            (Some(product_id), Some(formula_version), Some(routing_version)) => {
                let selected = if source == Source::Import {
                    let import = self
                        .inventory
                        .production_import(scope, company, &AUTHORITY)?;
                    self.product_definition
                        .select_import_revisions_on(
                            client,
                            &import,
                            product_id,
                            formula_version,
                            routing_version,
                        )
                        .await?
                } else {
                    self.product_definition
                        .select_revisions_on(
                            client,
                            scope,
                            company,
                            product_id,
                            formula_version,
                            routing_version,
                        )
                        .await?
                };
                let (mut request, resource) =
                    validate_routed(scope, &selected, source, completion)?;
                if source == Source::Live
                    && !recorded
                    && request.variance.is_none()
                    && !request.inputs.is_empty()
                    && !request.outputs.is_empty()
                {
                    let operation = selected
                        .routing
                        .operations
                        .iter()
                        .find(|operation| operation.code == request.operation_code)
                        .ok_or(Error::InvalidExecution)?;
                    request.variance = crate::formula_variance::derive(
                        &self.inventory,
                        client,
                        scope,
                        company,
                        &selected.formula,
                        operation,
                        &request.inputs,
                        &request.outputs,
                    )
                    .await?;
                    request.derived_variance = request.variance.is_some();
                }
                (request, resource)
            }
            (_, None, None) => {
                let (request, resource) = validate_unrouted(scope, source, completion)?;
                if !recorded {
                    let item_ids: Vec<i64> = request
                        .inputs
                        .iter()
                        .chain(&request.outputs)
                        .map(|line| line.item_id)
                        .collect::<BTreeSet<_>>()
                        .into_iter()
                        .collect();
                    for item_id in item_ids {
                        let material = if source == Source::Import {
                            let import = self
                                .inventory
                                .production_import(scope, company, &AUTHORITY)?;
                            self.inventory
                                .get_import_material_on(client, &import, item_id)
                                .await?
                        } else {
                            self.inventory
                                .get_material_on(client, scope, company, item_id)
                                .await?
                        };
                        if source == Source::Live && material.retired {
                            return Err(bilibi_factory_inventory::Error::MaterialRetired.into());
                        }
                    }
                }
                (request, resource)
            }
            _ => return Err(Error::InvalidExecution),
        };
        if let Some(resource) = resource {
            let res = if source == Source::Import {
                let import = self
                    .inventory
                    .production_import(scope, company, &AUTHORITY)?;
                self.product_definition
                    .get_import_resource_on(client, &import, resource)
                    .await?
            } else {
                self.product_definition
                    .get_resource_on(client, scope, company, resource)
                    .await?
            };
            if source == Source::Live && !recorded && res.retired {
                return Err(Error::InvalidExecution);
            }
            request.resource_code = res.code.trim().to_owned();
        }
        Ok((order, request))
    }

    pub(crate) async fn complete_on(
        &self,
        tx: &mut bilibi_database::MutationTransaction<'_>,
        scope: &Scope,
        company: i64,
        order_id: i64,
        source: Source,
        completion: &Completion,
    ) -> Result<(crate::Execution, bool)> {
        self.authorize_import(tx.sql(), scope, company, source)
            .await?;
        bilibi_company::require_writable(tx.sql(), scope, company, true).await?;
        let (order, request) = self
            .prepare(tx.sql(), scope, company, order_id, source, completion)
            .await?;
        let overrides = self.check_holds(tx.sql(), scope, company, &request).await?;
        self.commit(tx, scope, company, &order, &request, &overrides)
            .await
    }

    async fn commit(
        &self,
        tx: &mut bilibi_database::MutationTransaction<'_>,
        scope: &Scope,
        company: i64,
        order: &Order,
        request: &Request,
        overrides: &[Applied],
    ) -> Result<(crate::Execution, bool)> {
        use bilibi_company::{authorize_work_target, require_writable};
        if request.source == Source::Live {
            authorize_work_target(tx.sql(), scope, company, COMPLETE).await?;
        }
        if request.source == Source::Import {
            match authorize_work_target(tx.sql(), scope, company, crate::contributions::IMPORT)
                .await
            {
                Err(bilibi_database::Error::Forbidden) => return Err(Error::ImportNotAuthorized),
                other => other.map(|_| ())?,
            }
        }
        require_writable(tx.sql(), scope, company, true).await?;
        let status_row = tx
            .sql()
            .query_opt(
                "SELECT status FROM factory_production_orders WHERE tenant_id=$1 AND company_id=$2 AND id=$3 FOR UPDATE",
                &[&scope.tenant(), &company, &order.id],
            )
            .await?
            .ok_or(Error::OrderNotFound)?;
        let current_status = crate::OrderStatus::parse(status_row.get("status"))
            .ok_or(bilibi_database::Error::Invalid)?;
        let mut fingerprinted = request.clone();
        if fingerprinted.derived_variance {
            fingerprinted.variance = None;
        }
        let serialized =
            serde_json::to_value(&fingerprinted).map_err(|_| Error::InvalidExecution)?;
        let fingerprint: String = tx
            .sql()
            .query_one(
                "SELECT encode(sha256(convert_to($1::jsonb::text,'UTF8')),'hex')",
                &[&json!({"order_id":order.id,"request":serialized})],
            )
            .await?
            .get(0);
        let existing = tx
            .sql()
            .query_opt(
                &format!("SELECT {} FROM factory_operation_executions WHERE tenant_id=$1 AND company_id=$2 AND request_id=$3", orders::EXECUTION_COLUMNS),
                &[&scope.tenant(), &company, &request.request_id],
            )
            .await?;
        if let Some(row) = existing {
            if request.source == Source::Import
                && request
                    .inputs
                    .iter()
                    .chain(&request.outputs)
                    .any(|line| line.unit_cost.is_some() || line.extended_cost.is_some())
            {
                self.inventory
                    .production_import(scope, company, &AUTHORITY)?
                    .authorize_cost_input_on(tx.sql())
                    .await?;
            }
            let (execution, stored) = orders::execution(&row)?;
            if stored != fingerprint {
                return Err(Error::RequestIdConflict);
            }
            return Ok((execution, false));
        }
        if request.source == Source::Live {
            match current_status {
                crate::OrderStatus::Started => {}
                crate::OrderStatus::Ended => return Err(Error::OrderEnded),
                crate::OrderStatus::Created | crate::OrderStatus::Released => {
                    return Err(Error::OrderNotStarted);
                }
            }
        }
        let transaction = self.post(tx, scope, company, order, request).await?;
        let (tenant, source) = (scope.tenant(), request.source.name());
        let inputs = serde_json::to_value(&request.inputs)?;
        let mut execution_outputs = request.outputs.clone();
        for output in &mut execution_outputs {
            output.unit_cost = None;
            output.extended_cost = None;
        }
        let outputs = serde_json::to_value(&execution_outputs)?;
        let variance = request
            .variance
            .as_ref()
            .map(serde_json::to_value)
            .transpose()?;
        let (request, overrides) = (request.clone(), overrides.to_vec());
        let (order_id, transaction_id) = (order.id, transaction.id);
        let (formula, routing) = (order.formula_version, order.routing_version);
        let execution_id = tx
            .mutate(|sql| {
                Box::pin(async move {
                    let row = sql
                        .query_one(
                            "INSERT INTO factory_operation_executions(tenant_id,company_id,order_id,request_id,request_fingerprint,source,operation_code,resource_id,operator_type,operator_id,started_at,completed_at,inputs,outputs,variance,evidence,inventory_transaction_id,formula_version,routing_version) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,$17,$18,$19) RETURNING id,to_jsonb(factory_operation_executions) AS saved",
                            &[&tenant, &company, &order_id, &request.request_id, &fingerprint, &source, &request.operation_code, &request.resource_id, &request.operator_type, &request.operator_id, &request.started_at, &request.completed_at, &inputs, &outputs, &variance, &request.evidence, &transaction_id, &formula, &routing],
                        )
                        .await?;
                    let id: i64 = row.get("id");
                    let mut changes = vec![Change {
                        kind: "factory_operation_executions".into(),
                        id,
                        old: json!({}),
                        new: row.get("saved"),
                    }];
                    for applied in &overrides {
                        let (actor_type, actor_id, acting_for) = applied.approver.as_ref().map_or((None, None, None), |a| (Some(a.kind.as_str()), Some(a.id), a.acting_for_user_id));
                        let row = sql
                            .query_one(
                                "INSERT INTO factory_material_hold_overrides(tenant_id,company_id,execution_id,inventory_transaction_id,source_transaction_id,identity_id,item_id,source,actor_type,actor_id,acting_for_user_id,recorded_by_type,recorded_by_id,recorded_by_acting_for_user_id,reason,evidence,occurred_at) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,$17) RETURNING id,to_jsonb(factory_material_hold_overrides) AS saved",
                                &[&tenant, &company, &id, &transaction_id, &applied.source_transaction_id, &applied.identity_id, &applied.item_id, &source, &actor_type, &actor_id, &acting_for, &applied.recorder.kind, &applied.recorder.id, &applied.recorder.acting_for_user_id, &applied.reason, &applied.evidence, &applied.occurred_at],
                            )
                            .await?;
                        changes.push(Change {
                            kind: "factory_material_hold_overrides".into(),
                            id: row.get("id"),
                            old: json!({}),
                            new: row.get("saved"),
                        });
                    }
                    Ok((id, changes))
                })
            })
            .await?;
        if order.is_custom() {
            wip_relief::reconcile_order_on(
                tx,
                &self.inventory,
                &self.events,
                &self.currencies,
                scope,
                company,
                order.id,
                "cost_adjustment",
                None,
            )
            .await?;
        }
        Ok((
            orders::get_execution(tx.sql(), scope, company, execution_id).await?,
            true,
        ))
    }
}
