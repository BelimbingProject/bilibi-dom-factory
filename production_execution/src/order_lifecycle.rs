//! Order creation (product-defined and custom make-to-order) and Workflow
//! lifecycle transitions (`Created -> Released -> Started -> Ended`).
use crate::{
    contributions,
    model::{NewOrder, Order, OrderStatus, Source},
    orders, sales_orders, traveller, wip_relief, Error, ProductionExecution, Result, AUTHORITY,
};
use bilibi_database::{Db, MutationTransaction};
use bilibi_tenancy::Scope;

impl ProductionExecution {
    /// Creates a production order or batch: either with exact published
    /// formula and routing revisions, or as a custom make-to-order job from a
    /// customer sales order line or plain description.
    pub async fn create_order(
        &self,
        db: &mut Db,
        scope: &Scope,
        company: i64,
        new: &NewOrder,
    ) -> Result<Order> {
        let client = db.get_mut().await.map_err(bilibi_database::Error::from)?;
        let mut tx = self
            .mutations
            .begin(
                client,
                scope.mutation_context("factory.production_execution.create_order"),
            )
            .await?;
        match self.create_order_on(&mut tx, scope, company, new).await {
            Ok((order, _)) => {
                tx.commit().await?;
                Ok(order)
            }
            Err(error) => {
                tx.rollback().await?;
                Err(error)
            }
        }
    }

    pub(crate) async fn create_order_on(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        company: i64,
        new: &NewOrder,
    ) -> Result<(Order, traveller::Traveller)> {
        self.create_order_for_on(tx, scope, company, new, Source::Live)
            .await
    }

    pub(crate) async fn create_order_for_on(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        company: i64,
        new: &NewOrder,
        source: Source,
    ) -> Result<(Order, traveller::Traveller)> {
        bilibi_company::authorize_work_target(
            tx.sql(),
            scope,
            company,
            if source == Source::Import {
                contributions::IMPORT
            } else {
                contributions::MANAGE
            },
        )
        .await?;
        bilibi_company::require_writable(tx.sql(), scope, company, true).await?;
        let field = |field, message| Error::Invalid { field, message };
        if new.code.trim().is_empty() {
            return Err(field("Code", "can't be blank"));
        }
        if new.code.chars().count() > 255 {
            return Err(field("Code", "should be at most 255 character(s)"));
        }

        let mut resolved = new.clone();
        let mut sales_order_number: Option<String> = None;
        match (new.sales_order_id, new.sales_order_line_number) {
            (None, None) => {}
            (Some(so_id), Some(line_no)) if so_id > 0 && line_no > 0 => {
                let staged = sales_orders::lookup_staged_line(
                    tx.sql(),
                    scope.tenant(),
                    company,
                    so_id,
                    line_no,
                )
                .await?
                .ok_or_else(|| {
                    field(
                        "Sales order line",
                        "was not found among confirmed sales orders",
                    )
                })?;
                if staged.status == "cancelled" {
                    return Err(field("Sales order", "is cancelled"));
                }
                sales_order_number = Some(staged.sales_order_number.clone());
                if resolved
                    .description
                    .as_deref()
                    .map(str::trim)
                    .unwrap_or("")
                    .is_empty()
                {
                    resolved.description = staged.description.or_else(|| {
                        Some(format!(
                            "Sales order #{} line {}",
                            staged.sales_order_number, line_no
                        ))
                    });
                }
                if resolved
                    .demand_ref
                    .as_deref()
                    .map(str::trim)
                    .unwrap_or("")
                    .is_empty()
                {
                    resolved.demand_ref =
                        Some(format!("#{} · Line {}", staged.sales_order_number, line_no));
                }
                if resolved.work_plan.target_quantity.is_none()
                    && resolved.work_plan.target_unit_id.is_none()
                    && resolved.work_plan.target_unit_code.is_none()
                {
                    resolved.work_plan.target_quantity = Some(staged.ordered_quantity);
                    let matched_unit = self
                        .completer
                        .inventory
                        .search_unit_choices_on(tx.sql(), scope, company, &staged.unit, &[], 20)
                        .await
                        .ok()
                        .and_then(|units| {
                            units.into_iter().find(|u| {
                                !u.retired && u.code.eq_ignore_ascii_case(staged.unit.trim())
                            })
                        });
                    if let Some(unit) = matched_unit {
                        resolved.work_plan.target_unit_id = Some(unit.id);
                    } else {
                        resolved.work_plan.target_unit_code = Some(staged.unit);
                    }
                }
                if resolved.work_plan.due_on.is_none() {
                    resolved.work_plan.due_on = staged.eta;
                }
                if resolved.product_id.is_none()
                    && resolved.formula_version.is_none()
                    && resolved.routing_version.is_none()
                {
                    resolved.product_id = staged.product_id;
                }
            }
            _ => {
                return Err(field(
                    "Sales order line",
                    "sales_order_id and sales_order_line_number must be provided together",
                ));
            }
        }

        let description = resolved
            .description
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        if let Some(desc) = &description {
            if desc.chars().count() > 2_000 || desc.contains('\0') {
                return Err(field("Description", "should be at most 2,000 character(s)"));
            }
        }
        resolved.description = description;
        resolved.demand_ref = resolved
            .demand_ref
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        if resolved
            .demand_ref
            .as_ref()
            .is_some_and(|reference| reference.chars().count() > 255)
        {
            return Err(field("Demand ref", "should be at most 255 character(s)"));
        }

        let import = (source == Source::Import)
            .then(|| {
                self.completer
                    .inventory
                    .production_import(scope, company, &AUTHORITY)
            })
            .transpose()?;

        let picked = match (
            resolved.product_id,
            resolved.formula_version,
            resolved.routing_version,
        ) {
            (Some(product_id), Some(formula_version), Some(routing_version)) => {
                Some(if let Some(import) = &import {
                    self.product_definition
                        .select_import_revisions_on(
                            tx.sql(),
                            import,
                            product_id,
                            formula_version,
                            routing_version,
                        )
                        .await?
                } else {
                    self.product_definition
                        .select_revisions_on(
                            tx.sql(),
                            scope,
                            company,
                            product_id,
                            formula_version,
                            routing_version,
                        )
                        .await?
                })
            }
            (opt_product, None, None) => {
                if opt_product.is_some_and(|id| id <= 0) {
                    return Err(field("Product", "must be a positive integer"));
                }
                if opt_product.is_none() && resolved.description.is_none() {
                    return Err(field(
                        "Description",
                        "can't be blank when no product definition is selected",
                    ));
                }
                None
            }
            _ => {
                return Err(field(
                    "Revisions",
                    "provide product_id, formula_version and routing_version together, or omit formula_version and routing_version for a custom order",
                ));
            }
        };

        if tx
            .sql()
            .query_opt(
                "SELECT 1 FROM factory_production_orders WHERE tenant_id=$1 AND company_id=$2 AND code=$3",
                &[&scope.tenant(), &company, &resolved.code],
            )
            .await?
            .is_some()
        {
            return Err(field("Code", "has already been taken"));
        }
        let traveller = self
            .freeze_traveller(
                tx.sql(),
                scope,
                company,
                import.as_ref(),
                picked,
                &resolved.work_plan,
            )
            .await?;
        self.traveller_layouts
            .validate(
                tx.sql(),
                scope,
                company,
                &resolved,
                resolved.description.as_deref(),
                resolved.demand_ref.as_deref(),
                &traveller,
            )
            .await?;
        let snapshot = serde_json::to_value(&traveller)?;
        let tenant = scope.tenant();
        let origin_name = source.name();
        let id = tx
            .mutate(|sql| {
                Box::pin(async move {
                    let row = sql
                        .query_one(
                            "INSERT INTO factory_production_orders
                             (tenant_id,company_id,code,kind,product_id,formula_version,routing_version,
                              description,sales_order_id,sales_order_line_number,sales_order_number,
                              demand_ref,traveller,origin)
                             VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14)
                             RETURNING id,
                                 (to_jsonb(factory_production_orders) - 'traveller') ||
                                 jsonb_build_object('traveller', jsonb_build_object(
                                     'line_count', jsonb_array_length(traveller->'operations'),
                                     'fingerprint', encode(sha256(convert_to(traveller::text,'UTF8')),'hex')
                                 )) AS saved",
                            &[
                                &tenant,
                                &company,
                                &resolved.code,
                                &resolved.kind.name(),
                                &resolved.product_id,
                                &resolved.formula_version,
                                &resolved.routing_version,
                                &resolved.description,
                                &resolved.sales_order_id,
                                &resolved.sales_order_line_number,
                                &sales_order_number,
                                &resolved.demand_ref,
                                &snapshot,
                                &origin_name,
                            ],
                        )
                        .await?;
                    let id: i64 = row.get("id");
                    Ok((
                        id,
                        vec![bilibi_database::Change {
                            kind: "factory_production_orders".into(),
                            id,
                            old: serde_json::json!({}),
                            new: row.get("saved"),
                        }],
                    ))
                })
            })
            .await?;
        self.workflow
            .adopt_in(tx, scope, orders::ORDER_SUBJECT, id)
            .await?;
        Ok((
            orders::get_order(tx.sql(), scope, company, id).await?,
            traveller,
        ))
    }

    pub async fn release_order(
        &self,
        db: &mut Db,
        scope: &Scope,
        company: i64,
        order_id: i64,
        expected_version: Option<i32>,
    ) -> Result<Order> {
        self.transition_order(
            db,
            scope,
            company,
            order_id,
            "factory.production_execution.release_order",
            OrderStatus::Created,
            OrderStatus::Released,
            expected_version,
        )
        .await
    }

    pub async fn start_order(
        &self,
        db: &mut Db,
        scope: &Scope,
        company: i64,
        order_id: i64,
        expected_version: Option<i32>,
    ) -> Result<Order> {
        self.transition_order(
            db,
            scope,
            company,
            order_id,
            "factory.production_execution.start_order",
            OrderStatus::Released,
            OrderStatus::Started,
            expected_version,
        )
        .await
    }

    pub async fn end_order(
        &self,
        db: &mut Db,
        scope: &Scope,
        company: i64,
        order_id: i64,
        expected_version: Option<i32>,
    ) -> Result<Order> {
        self.transition_order(
            db,
            scope,
            company,
            order_id,
            "factory.production_execution.end_order",
            OrderStatus::Started,
            OrderStatus::Ended,
            expected_version,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn transition_order(
        &self,
        db: &mut Db,
        scope: &Scope,
        company: i64,
        order_id: i64,
        action: &'static str,
        from: OrderStatus,
        to: OrderStatus,
        expected_version: Option<i32>,
    ) -> Result<Order> {
        let client = db.get_mut().await.map_err(bilibi_database::Error::from)?;
        let mut tx = self
            .mutations
            .begin(client, scope.mutation_context(action))
            .await?;
        match self
            .transition_order_on(
                &mut tx,
                scope,
                company,
                order_id,
                from,
                to,
                expected_version,
            )
            .await
        {
            Ok(order) => {
                tx.commit().await?;
                Ok(order)
            }
            Err(error) => {
                tx.rollback().await?;
                Err(error)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn transition_order_on(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        company: i64,
        order_id: i64,
        from: OrderStatus,
        to: OrderStatus,
        expected_version: Option<i32>,
    ) -> Result<Order> {
        bilibi_company::authorize_work_target(tx.sql(), scope, company, contributions::MANAGE)
            .await?;
        bilibi_company::require_writable(tx.sql(), scope, company, true).await?;
        if order_id <= 0 {
            return Err(Error::OrderNotFound);
        }
        let current = orders::get_order(tx.sql(), scope, company, order_id).await?;
        if scope.principal().is_some()
            && current.origin == Source::Import
            && matches!(to, OrderStatus::Released | OrderStatus::Started)
        {
            return Err(bilibi_database::Error::Forbidden.into());
        }
        if expected_version.is_some_and(|v| v <= 0) {
            return Err(bilibi_database::Error::Conflict.into());
        }
        if let Some(expected) = expected_version {
            if current.version != expected {
                return Err(bilibi_database::Error::Conflict.into());
            }
        }
        if current.status != from {
            return Err(Error::InvalidOrderTransition);
        }
        if current.awaits_acceptance() {
            return Err(Error::Invalid {
                field: "Order",
                message: "was imported and cannot be released here.",
            });
        }
        let request = bilibi_workflow::Request {
            expected_version: expected_version.map(i64::from),
            ..bilibi_workflow::Request::default()
        };
        if let Err(error) = self
            .workflow
            .transition_in(
                tx,
                scope,
                orders::ORDER_SUBJECT,
                order_id,
                to.name(),
                request,
            )
            .await
        {
            return Err(match error {
                bilibi_database::Error::NotFound => Error::OrderNotFound,
                bilibi_database::Error::Invalid => Error::InvalidOrderTransition,
                other => Error::Access(other),
            });
        }
        let updated = orders::get_order(tx.sql(), scope, company, order_id).await?;
        if to == OrderStatus::Ended && updated.is_custom() {
            wip_relief::reconcile_order_on(
                tx,
                &self.completer.inventory,
                &self.completer.events,
                &self.completer.currencies,
                scope,
                company,
                order_id,
                "order_ended",
                None,
            )
            .await?;
        }
        Ok(updated)
    }
}
