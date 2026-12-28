//! A read-only record panel. The actions live on the shared Stock tabs.
use super::{link, render, text, Ctx};
use crate::{contributions, stock_status::StockRecord};
use bilibi_database::{Db, Error, Result};
use bilibi_ui::Card;

pub(super) struct Panel {
    pub record: StockRecord,
    pub company: i64,
    pub id: i64,
}

impl Panel {
    pub(super) async fn render(&self, db: &Db, ctx: &Ctx<'_>) -> Result<String> {
        let receipt = matches!(self.record, StockRecord::Receipt);
        let stock = ctx
            .can_in(db, Some(self.company), contributions::CONFIGURATION_VIEW)
            .await?;
        if !stock
            && (receipt
                || !ctx
                    .can_in(db, Some(self.company), contributions::DELIVERY_VIEW)
                    .await?)
        {
            return Ok(String::new());
        }
        let status = {
            let client = db.get().await?;
            ctx.inventory()
                .stock_status(&**client, ctx.scope, self.company, &self.record, self.id)
                .await
                .map_err(|_| Error::Internal)?
        };
        if status.posted + status.waiting == 0 {
            return Ok(String::new());
        }
        let mut summary = Vec::new();
        if status.posted > 0 {
            let label = if status.reversed {
                "Receipt reversed"
            } else if receipt {
                "Received"
            } else {
                "Issued"
            };
            let place = status
                .locations
                .map(|codes| format!(" at {codes}"))
                .unwrap_or_default();
            summary.push(format!("{label}{place}"));
        }
        if status.waiting > 0 {
            let label = if status.reversed {
                "not reversed"
            } else if receipt {
                "not added to stock"
            } else {
                "not deducted"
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
                && (!receipt
                    || ctx.can(db, contributions::VALUATION_VIEW).await?
                    || ctx
                        .can_in(db, Some(self.company), contributions::STOCK_POST)
                        .await?);
            if can_open {
                let (label, tab) = if receipt {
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
            id: "record-stock",
            title: "Stock",
            body: render(bilibi_ui::Cluster { parts })?,
            ..Card::default()
        })?;
        Ok(html.as_str().to_owned())
    }
}
