//! Stock summaries on the source records, with line-level recovery on receipts.
use super::{link, receipt_stock, render, text, Ctx};
use crate::{contributions, stock_status::StockRecord};
use askama::Template;
use bilibi_database::{Db, Error, Result};
use bilibi_ui::{Button, Card, Html, StatusKind};

#[derive(Template)]
#[template(path = "receipt_stock.html")]
struct ReceiptStock<'a> {
    anchor: &'a str,
    parts: Vec<Html>,
}

/// What the panel shows when it has nothing to say.
#[derive(Template)]
#[template(path = "panel_empty.html")]
struct Empty<'a> {
    anchor: &'a str,
}

pub(super) struct Panel {
    pub record: StockRecord,
    pub header: bool,
    pub company: i64,
    pub id: i64,
    /// The host's element for this panel. Every render, empty or not, keeps
    /// this ID, or later updates have nowhere to land.
    pub anchor: String,
}

impl Panel {
    pub(super) async fn render(&self, db: &Db, ctx: &Ctx<'_>) -> Result<String> {
        let purchase = self.record.purchase();
        let stock = ctx
            .can_in(db, Some(self.company), contributions::CONFIGURATION_VIEW)
            .await?;
        if !stock
            && (purchase
                || !ctx
                    .can_in(db, Some(self.company), contributions::DELIVERY_VIEW)
                    .await?)
        {
            return self.empty();
        }
        if self.header {
            let issues = self.issues(db, ctx).await?;
            let label = match issues.as_slice() {
                [] => return self.empty(),
                [line] => format!("Line {} not added to stock", line.line),
                lines => format!("{} lines not added to stock", lines.len()),
            };
            return Button {
                id: &self.anchor,
                href: "#receipt-stock-details",
                variant: bilibi_ui::ButtonVariant::Danger,
                body: text(&label),
                ..Button::default()
            }
            .render()
            .map_err(|_| Error::Internal);
        }
        let status = {
            let client = db.get().await?;
            ctx.inventory()
                .stock_status(&**client, ctx.scope, self.company, &self.record, self.id)
                .await
                .map_err(|_| Error::Internal)?
        };
        if status.posted + status.waiting == 0 {
            return self.empty();
        }
        if matches!(self.record, StockRecord::Receipt) && !status.reversed && status.waiting > 0 {
            let issues = self.issues(db, ctx).await?;
            let post = ctx
                .can_in(db, Some(self.company), contributions::STOCK_POST)
                .await?;
            let mut parts = Vec::new();
            let mut summary = Vec::new();
            if !issues.is_empty() {
                let count = issues.len();
                let unit = if count == 1 { "line" } else { "lines" };
                summary.push(bilibi_ui::status_badge(
                    bilibi_ui::BadgeKind::Danger,
                    &format!("{count} {unit} not added to stock"),
                ));
            }
            if status.posted > 0 {
                let unit = if status.posted == 1 { "line" } else { "lines" };
                let place = status
                    .locations
                    .map(|codes| format!(" at {codes}"))
                    .unwrap_or_default();
                summary.push(text(&format!(
                    "{} {unit} added to stock{place}",
                    status.posted
                )));
            }
            if status.waiting > issues.len() as i64 {
                summary.push(text("Stock posting in progress."));
            }
            parts.push(render(bilibi_ui::Cluster { parts: summary })?);
            if let Some(first) = issues.first() {
                let can_create = ctx.desk == Some(self.company)
                    && ctx.can(db, contributions::CATALOG_MANAGE).await?
                    && ctx.can(db, contributions::ITEM_CREATE).await?;
                for line in &issues {
                    parts.push(receipt_stock::issue(
                        line,
                        self.company,
                        post,
                        ctx.desk.is_some(),
                        can_create,
                    )?);
                }
                let mut actions = Vec::new();
                if !post {
                    actions.push(text("Ask Warehouse to retry the receipt."));
                }
                if ctx.desk.is_some()
                    && (post || ctx.can(db, contributions::VALUATION_VIEW).await?)
                {
                    actions.push(link(
                        "Receiving exceptions",
                        &format!(
                            "/factory/stock?company={}&tab=exceptions&search={}",
                            self.company, first.receipt_number
                        ),
                    )?);
                }
                if !actions.is_empty() {
                    parts.push(render(bilibi_ui::Cluster { parts: actions })?);
                }
            }
            return ReceiptStock {
                anchor: &self.anchor,
                parts,
            }
            .render()
            .map_err(|_| Error::Internal);
        }
        let mut summary = Vec::new();
        if status.posted > 0 {
            let label = match self.record {
                _ if status.reversed => "Receipt reversed",
                StockRecord::Receipt => "Received",
                StockRecord::Return => "Taken out of stock",
                StockRecord::Delivery | StockRecord::Order => "Issued",
            };
            let place = status
                .locations
                .map(|codes| format!(" at {codes}"))
                .unwrap_or_default();
            summary.push(format!("{label}{place}"));
        }
        if status.waiting > 0 {
            let label = match self.record {
                _ if status.reversed => "not reversed",
                StockRecord::Receipt => "not added to stock",
                StockRecord::Return => "not taken out of stock",
                StockRecord::Delivery | StockRecord::Order => "not deducted",
            };
            let unit = if status.waiting == 1 { "line" } else { "lines" };
            summary.push(format!("{} {unit} {label}", status.waiting));
            if let Some(action) = status.action {
                summary.push(action.to_owned());
            }
        }
        let mut parts = vec![text(&summary.join(" · "))];
        if status.waiting > 0 {
            let can_open = stock
                && (!purchase
                    || ctx.can(db, contributions::VALUATION_VIEW).await?
                    || ctx
                        .can_in(db, Some(self.company), contributions::STOCK_POST)
                        .await?);
            if can_open {
                let (label, tab) = if purchase {
                    ("Receiving exceptions", "exceptions")
                } else {
                    ("Delivery shortages", "shortages")
                };
                parts.push(link(
                    label,
                    &format!("/factory/stock?company={}&tab={tab}", self.company),
                )?);
            }
        }
        let html = render(Card {
            id: &self.anchor,
            title: "Stock",
            body: render(bilibi_ui::Cluster { parts })?,
            ..Card::default()
        })?;
        Ok(html.as_str().to_owned())
    }

    async fn issues(
        &self,
        db: &Db,
        ctx: &Ctx<'_>,
    ) -> Result<Vec<crate::stock_status::ReceiptIssue>> {
        let client = db.get().await?;
        ctx.inventory()
            .receipt_issues(&**client, ctx.scope, self.company, self.id)
            .await
            .map_err(|_| Error::Internal)
    }

    pub(super) async fn retry(
        &self,
        db: &mut Db,
        ctx: &Ctx<'_>,
        credential: &str,
        value: &serde_json::Value,
    ) -> Result<(StatusKind, String)> {
        if self.header
            || !matches!(self.record, StockRecord::Receipt)
            || super::event(value)? != "retry_stock_line"
        {
            return Err(Error::Invalid);
        }
        let id = super::record_id(value).ok_or(Error::Invalid)?;
        if !ctx
            .can_in(db, Some(self.company), contributions::STOCK_POST)
            .await?
            || !ctx
                .can_in(db, Some(self.company), contributions::CONFIGURATION_VIEW)
                .await?
        {
            return Ok((
                StatusKind::Error,
                bilibi_ui::forbidden("retry stock posting"),
            ));
        }
        // Panel paths are host-owned. Never accept a row from another receipt.
        if !self.issues(db, ctx).await?.iter().any(|line| line.id == id) {
            return Ok((StatusKind::Error, bilibi_ui::stale_record().into()));
        }
        receipt_stock::retry(db, ctx, credential, self.company, "receipt", id).await
    }

    fn empty(&self) -> Result<String> {
        Empty {
            anchor: &self.anchor,
        }
        .render()
        .map_err(|_| Error::Internal)
    }
}
