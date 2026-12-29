//! Paged recorded executions on `/factory/orders/{id}`.
use super::{order_detail::OrderDetail, order_shared as os, shared as s};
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
