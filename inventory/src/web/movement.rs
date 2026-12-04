//! `/factory/stock/{id}`: one material movement. Count, transfer and issue
//! from here call the same contracts as the stock list.
use super::{
    event,
    posting::{self, Catalog, LocationForm, PostForm, Preset},
    Ctx, Notice, Pages,
};
use crate::{Balance, MaterialTransaction};
use bilibi_database::{Db, Result};
use serde_json::Value;

pub(super) const DESCRIPTION: &str = "The entries posted for this movement. A count, transfer or issue from here uses the same posting as the stock list.";

pub(super) struct Movement {
    pub(super) pages: Pages,
    pub(super) id: i64,
    pub(super) framed: bool,
    pub(super) transaction: Option<MaterialTransaction>,
    pub(super) corrections: Vec<MaterialTransaction>,
    pub(super) balance: Option<Balance>,
    pub(super) catalog: Catalog,
    pub(super) posting: Option<PostForm>,
    pub(super) location: Option<LocationForm>,
    pub(super) notice: Notice,
}

impl Movement {
    pub(super) async fn open(
        pages: &Pages,
        db: &Db,
        ctx: &Ctx<'_>,
        id: i64,
        framed: bool,
    ) -> Result<Self> {
        let mut page = Self {
            pages: pages.clone(),
            id,
            framed,
            transaction: None,
            corrections: Vec::new(),
            balance: None,
            catalog: Catalog::empty(),
            posting: None,
            location: None,
            notice: Notice::default(),
        };
        page.load(db, ctx).await?;
        Ok(page)
    }

    pub(super) async fn load(&mut self, db: &Db, ctx: &Ctx<'_>) -> Result<()> {
        self.catalog = Catalog::load(db, ctx, &mut self.notice)
            .await?
            .unwrap_or_else(Catalog::empty);
        self.transaction = self.notice.take(
            ctx.inventory()
                .get_transaction(db, ctx.scope, ctx.company, self.id)
                .await,
        )?;
        if self.transaction.is_some() {
            self.corrections = self
                .notice
                .take(
                    ctx.inventory()
                        .list_corrections(db, ctx.scope, ctx.company, self.id)
                        .await,
                )?
                .unwrap_or_default();
            self.balance = self.notice.take(
                ctx.inventory()
                    .get_transaction_balance(db, ctx.scope, ctx.company, self.id)
                    .await,
            )?;
        }
        Ok(())
    }

    fn preset(&self) -> Preset {
        let Some(transaction) = &self.transaction else {
            return Preset {
                corrects_transaction_id: Some(self.id),
                ..Preset::default()
            };
        };
        let entry = transaction
            .entries
            .iter()
            .find(|entry| entry.role == "stock");
        Preset {
            item_id: entry.and_then(|entry| entry.item_id),
            location_id: entry.and_then(|entry| entry.location_id),
            from_location_id: entry.and_then(|entry| entry.location_id),
            identity_id: entry.and_then(|entry| entry.identity_id),
            corrects_transaction_id: Some(transaction.id),
        }
    }

    pub(super) async fn event(
        &mut self,
        db: &mut Db,
        ctx: &Ctx<'_>,
        credential: &str,
        value: &Value,
    ) -> Result<()> {
        match event(value)? {
            "clear-flash" => self.notice.flash = None,
            name if posting::is_post_event(name) => {
                let preset = self.preset();
                if posting::on_event(
                    &mut self.posting,
                    &mut self.location,
                    &mut self.notice,
                    preset,
                    db,
                    ctx,
                    credential,
                    value,
                )
                .await?
                {
                    self.load(db, ctx).await?;
                }
            }
            _ => {}
        }
        Ok(())
    }
}

impl Movement {
    pub(super) async fn render(&self, db: &Db, ctx: &Ctx<'_>) -> Result<String> {
        super::movement_view::render(self, db, ctx).await
    }
}
