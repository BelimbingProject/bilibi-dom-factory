//! A read-only record panel. The actions live on the shared Stock tabs.
use super::{link, render, text, Ctx};
use crate::{contributions, stock_status::StockRecord};
use askama::Template;
use bilibi_database::{Db, Error, Result};
use bilibi_ui::Card;

/// What the panel shows when it has nothing to say.
#[derive(Template)]
#[template(path = "panel_empty.html")]
struct Empty<'a> {
    anchor: &'a str,
}

pub(super) struct Panel {
    pub record: StockRecord,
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

    fn empty(&self) -> Result<String> {
        Empty {
            anchor: &self.anchor,
        }
        .render()
        .map_err(|_| Error::Internal)
    }
}
