//! A goods receipt and the receiving log share their material lookup and retry.
use super::{render, submit, text, Ctx};
use crate::{contributions, receiving, stock_status::ReceiptIssue};
use bilibi_database::{Db, Result};
use bilibi_ui::{params, Button, Cluster, Html, StatusKind};
use serde_json::json;

pub(super) fn material_link(company: i64, code: &str, sku: Option<&str>) -> Result<Option<Html>> {
    if !matches!(
        code,
        "item_unresolved" | "material_not_found" | "material_retired"
    ) {
        return Ok(None);
    }
    let Some(sku) = sku.filter(|sku| !sku.trim().is_empty()) else {
        return Ok(None);
    };
    let mut query = std::collections::HashMap::from([
        ("company".into(), company.to_string()),
        ("search".into(), sku.trim().to_uppercase()),
    ]);
    if code == "item_unresolved" {
        query.insert("new".into(), "1".into());
    }
    let href = params::address("/factory/materials", &query);
    let button = Button {
        href: &href,
        body: text("Materials"),
        ..Button::default()
    };
    let link = render(button.in_new_tab())?;
    Ok(Some(link))
}

pub(super) fn retry_button(id: i64, event: &str, label: &str) -> Result<Html> {
    render(Button {
        id: &format!("retry-exception-{id}"),
        event,
        name: "id",
        value: &id.to_string(),
        working: "Retrying…",
        body: text(label),
        ..Button::default()
    })
}

pub(super) fn issue(
    line: &ReceiptIssue,
    company: i64,
    post: bool,
    can_open_materials: bool,
    can_create: bool,
) -> Result<Html> {
    let quantity = super::valuation_shared::format_quantity(&line.quantity);
    let mut reason = receiving::receipt_reason(&line.code, line.sku.as_deref());
    let mut parts = Vec::new();
    if let Some(sku) = line
        .sku
        .as_deref()
        .filter(|_| line.code == "item_unresolved")
    {
        if line.matched {
            reason = format!("Material {sku} is now available.");
        } else if !can_create {
            reason.push_str(" Ask Engineering to add the material.");
            let request = format!(
                "Please add {} with SKU {sku} and unit {} for goods receipt #{} (line {}).",
                line.description, line.unit, line.receipt_number, line.line
            );
            parts.push(render(bilibi_ui::CopyButton {
                id: &format!("copy-material-request-{}", line.id),
                text: &request,
                label: "Copy request for Engineering",
            })?);
        }
    }
    parts.insert(
        0,
        text(&format!(
            "Line {} · {} · {quantity} {}. {reason}",
            line.line, line.description, line.unit
        )),
    );
    if can_open_materials {
        if let Some(link) = material_link(company, &line.code, line.sku.as_deref())? {
            parts.push(link);
        }
    }
    if post {
        parts.push(retry_button(
            line.id,
            "retry_stock_line",
            "Retry stock posting",
        )?);
    }
    render(Cluster { parts })
}

pub(super) async fn retry(
    db: &mut Db,
    ctx: &Ctx<'_>,
    credential: &str,
    company: i64,
    kind: &str,
    id: i64,
) -> Result<(StatusKind, String)> {
    if !ctx
        .can_in(db, Some(company), contributions::STOCK_POST)
        .await?
    {
        return Ok((
            StatusKind::Error,
            bilibi_ui::forbidden("retry stock posting"),
        ));
    }
    let input = json!({"company_id":company,"kind":kind,"id":id});
    Ok(
        match submit(
            ctx,
            db,
            credential,
            "retry_stock_line",
            crate::agent_receiving::RETRY_STOCK_LINE,
            &input,
        )
        .await?
        {
            Ok(_) => (StatusKind::Success, "Stock posting queued.".into()),
            Err(message) => (StatusKind::Error, message),
        },
    )
}
