//! Reading and submitting executions on `/factory/orders/{id}`.
use super::{order_detail::OrderDetail, order_shared as os, shared as s};
use crate::Order;
use bilibi_database::{Db, Error, Result};
use bilibi_tenancy::Scope;
use bilibi_ui::{ListSpec, ListState};
use serde_json::Value;
use std::{
    collections::HashMap,
    sync::{Arc, LazyLock},
};

pub(super) const PAGE_SIZES: [u64; 3] = [25, 50, 100];

static SPEC: LazyLock<Arc<ListSpec>> = LazyLock::new(|| {
    ListSpec {
        page_sizes: PAGE_SIZES.to_vec(),
        omit_defaults: true,
        ..ListSpec::default()
    }
    .shared()
    .expect("execution list spec")
});

pub(super) fn list_state(query: &HashMap<String, String>) -> Result<ListState> {
    ListState::parse(query, SPEC.clone()).map_err(|_| Error::Invalid)
}

pub(super) fn apply(detail: &mut OrderDetail, kind: &str, payload: &Value) -> Result<()> {
    match kind {
        "page" => {
            let page_str = payload["page"]
                .as_str()
                .map(str::to_owned)
                .or_else(|| payload["page"].as_u64().map(|n| n.to_string()));
            detail.exec_list.put_page(page_str.as_deref());
            Ok(())
        }
        "filters" => {
            detail
                .exec_list
                .apply_filters(&s::form(payload, "filters")?);
            Ok(())
        }
        _ => Err(Error::Invalid),
    }
}

pub(super) async fn load(
    detail: &mut OrderDetail,
    db: &Db,
    scope: &Scope,
    company: i64,
    order_id: i64,
) -> Result<()> {
    let limit = detail.exec_list.page_size as i64;
    let window = os::refusal(
        detail
            .pages
            .execution
            .list_execution_window(
                db,
                scope,
                company,
                order_id,
                limit,
                detail.exec_list.offset() as i64,
            )
            .await,
    )?
    .unwrap_or_default();
    let total = window.total.max(0) as u64;
    let pages = total.div_ceil(detail.exec_list.page_size.max(1));
    let window = if detail.exec_list.clamp_to_last_page(pages, true) && total > 0 {
        os::refusal(
            detail
                .pages
                .execution
                .list_execution_window(
                    db,
                    scope,
                    company,
                    order_id,
                    limit,
                    detail.exec_list.offset() as i64,
                )
                .await,
        )?
        .unwrap_or_default()
    } else {
        window
    };
    detail.execution_total = window.total.max(0) as u64;
    detail.execution_refs = window.refs;
    detail.executions = window.executions;
    Ok(())
}

impl OrderDetail {
    pub(super) async fn run_progress(&self, db: &Db, scope: &Scope) -> Result<String> {
        let order = self.order.as_ref().ok_or(Error::NotFound)?;
        let Some((target, unit)) = self
            .traveller
            .as_ref()
            .and_then(|t| t.quantity.as_deref().zip(t.unit.as_deref()))
        else {
            return Ok(format!(
                "No target set · {} runs recorded",
                self.execution_total
            ));
        };
        let output = self
            .pages
            .inventory
            .order_output(
                db,
                scope,
                order.company_id,
                (&order.code, order.product_id),
                (target, unit),
                &crate::AUTHORITY,
            )
            .await;
        let target = s::quantity(target);
        Ok(match os::refusal(output.map_err(crate::Error::from))? {
            Ok((made, left)) => format!(
                "Target {target} {unit} · Recorded {} {unit} · Outstanding {} {unit}",
                s::quantity(&made),
                s::quantity(&left)
            ),
            Err(_) => format!("Target {target} {unit} · Recorded quantity unavailable"),
        })
    }

    pub(super) async fn submit_execution(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
    ) -> Result<()> {
        let Some(company) = self.company_id() else {
            self.error = Some("Company not found".into());
            return Ok(());
        };
        let is_custom = self.order.as_ref().is_some_and(Order::is_custom);
        let Some(input) =
            self.execution_draft
                .build_input(company, self.order_id, is_custom, &self.display)
        else {
            return Ok(());
        };
        match os::submit_contract(
            &self.pages.contracts,
            db,
            scope,
            credential,
            "save_execution",
            "factory.production_execution.operation.complete",
            &input,
        )
        .await?
        {
            Ok(_) => {
                self.execution_draft.open = false;
                self.load(db, scope).await?;
                self.success = Some("Operation execution recorded.".into());
            }
            Err(message) => {
                let message = self.execution_draft.apply_submit_error(
                    &message,
                    self.can_override,
                    &self.items,
                    &self.locations,
                    &self.materials,
                );
                self.error = Some(message);
            }
        }
        Ok(())
    }
}
