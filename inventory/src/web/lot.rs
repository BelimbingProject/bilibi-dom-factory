//! `/factory/lots/{id}`: one lot or unit. Transfer, issue and count use the
//! same contracts as the stock list. The identity itself is created on a
//! receipt, production output or transform.
use super::{
    event,
    posting::{self, Catalog, LocationForm, PostForm, Preset},
    Ctx, Notice,
};
use crate::{Identity, IdentityPosition, MaterialTransaction, Trace};
use bilibi_database::{Db, Result};
use serde_json::Value;

pub(super) const DESCRIPTION: &str = "";

pub(super) struct Lot {
    pub(super) id: i64,
    pub(super) framed: bool,
    pub(super) identity: Option<Identity>,
    pub(super) positions: Vec<IdentityPosition>,
    pub(super) draws: Vec<MaterialTransaction>,
    pub(super) backward: Option<Trace>,
    pub(super) forward: Option<Trace>,
    pub(super) catalog: Catalog,
    pub(super) posting: Option<PostForm>,
    pub(super) location: Option<LocationForm>,
    pub(super) notice: Notice,
}

impl Lot {
    pub(super) async fn open(db: &Db, ctx: &Ctx<'_>, id: i64, framed: bool) -> Result<Self> {
        let mut page = Self {
            id,
            framed,
            identity: None,
            positions: Vec::new(),
            draws: Vec::new(),
            backward: None,
            forward: None,
            catalog: Catalog::empty(),
            posting: None,
            location: None,
            notice: Notice::default(),
        };
        page.load(db, ctx).await?;
        Ok(page)
    }

    pub(super) fn status(&self) -> &'static str {
        if self.positions.is_empty() {
            "depleted"
        } else {
            "available"
        }
    }

    pub(super) async fn load(&mut self, db: &Db, ctx: &Ctx<'_>) -> Result<()> {
        self.catalog = Catalog::load(db, ctx, &mut self.notice)
            .await?
            .unwrap_or_else(Catalog::empty);
        self.identity = self.notice.take(
            ctx.inventory()
                .get_identity(db, ctx.scope, ctx.company(), self.id)
                .await,
        )?;
        if self.identity.is_none() {
            self.positions.clear();
            self.draws.clear();
            self.backward = None;
            self.forward = None;
            return Ok(());
        }
        self.positions = self
            .notice
            .take(
                ctx.inventory()
                    .get_identity_positions(db, ctx.scope, ctx.company(), self.id)
                    .await,
            )?
            .unwrap_or_default();
        self.draws = self
            .notice
            .take(
                ctx.inventory()
                    .list_identity_draws(db, ctx.scope, ctx.company(), self.id)
                    .await,
            )?
            .unwrap_or_default();
        self.backward = self.notice.take(
            ctx.inventory()
                .trace_backward(db, ctx.scope, ctx.company(), self.id)
                .await,
        )?;
        self.forward = self.notice.take(
            ctx.inventory()
                .trace_forward(db, ctx.scope, ctx.company(), self.id)
                .await,
        )?;
        let mut item_ids = Vec::new();
        if let Some(identity) = &self.identity {
            item_ids.push(identity.item_id);
        }
        for transaction in &self.draws {
            item_ids.extend(transaction.entries.iter().filter_map(|entry| entry.item_id));
        }
        item_ids.sort_unstable();
        item_ids.dedup();
        if let Some(form) = &self.posting {
            self.catalog
                .fill_posting(db, ctx, ctx.company(), form, &mut self.notice)
                .await?;
        }
        self.catalog
            .include_materials(db, ctx, &[ctx.company()], &item_ids, &mut self.notice)
            .await?;
        Ok(())
    }

    fn preset(&self) -> Preset {
        let location = self.positions.first().map(|position| position.location.id);
        Preset {
            item_id: self.identity.as_ref().map(|identity| identity.item_id),
            location_id: location,
            from_location_id: location,
            identity_id: Some(self.id),
            corrects_transaction_id: self
                .identity
                .as_ref()
                .map(|identity| identity.source_transaction_id),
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
                    &mut self.catalog,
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

    pub(super) async fn render(&self, db: &Db, ctx: &Ctx<'_>) -> Result<String> {
        super::lot_view::render(self, db, ctx).await
    }

    pub(super) fn document_title(&self) -> String {
        self.identity
            .as_ref()
            .map(|identity| identity.code.clone())
            .unwrap_or_else(|| "Lot or unit".into())
    }
}
