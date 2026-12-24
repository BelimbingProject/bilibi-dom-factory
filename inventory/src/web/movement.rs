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

pub(super) const DESCRIPTION: &str = "";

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
                .get_transaction(db, ctx.scope, ctx.company(), self.id)
                .await,
        )?;
        if self.transaction.is_some() {
            self.corrections = self
                .notice
                .take(
                    ctx.inventory()
                        .list_corrections(db, ctx.scope, ctx.company(), self.id)
                        .await,
                )?
                .unwrap_or_default();
            self.balance = self.notice.take(
                ctx.inventory()
                    .get_transaction_balance(db, ctx.scope, ctx.company(), self.id)
                    .await,
            )?;
        }
        let mut item_ids = Vec::new();
        for transaction in self.transaction.iter().chain(self.corrections.iter()) {
            item_ids.extend(transaction.entries.iter().filter_map(|entry| entry.item_id));
        }
        item_ids.sort_unstable();
        item_ids.dedup();
        let mut identity_ids: Vec<i64> = self
            .transaction
            .iter()
            .flat_map(|tx| tx.entries.iter().filter_map(|entry| entry.identity_id))
            .collect();
        identity_ids.sort_unstable();
        identity_ids.dedup();
        if let Some(form) = &self.posting {
            self.catalog
                .fill_posting(db, ctx, ctx.company(), form, &mut self.notice)
                .await?;
        }
        self.catalog
            .include_materials(db, ctx, &[ctx.company()], &item_ids, &mut self.notice)
            .await?;
        self.catalog
            .include_identities(db, ctx, ctx.company(), &identity_ids, &mut self.notice)
            .await?;
        Ok(())
    }

    fn preset(&self) -> Preset {
        preset_from(self.transaction.as_ref(), self.id)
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
}

impl Movement {
    pub(super) async fn render(&self, db: &Db, ctx: &Ctx<'_>) -> Result<String> {
        super::movement_view::render(self, db, ctx).await
    }
}

fn preset_from(transaction: Option<&MaterialTransaction>, id: i64) -> Preset {
    let Some(transaction) = transaction else {
        return Preset {
            corrects_transaction_id: Some(id),
            ..Preset::default()
        };
    };
    let entry = preset_stock_entry(transaction);
    Preset {
        item_id: entry.and_then(|entry| entry.item_id),
        location_id: entry.and_then(|entry| entry.location_id),
        from_location_id: entry.and_then(|entry| entry.location_id),
        identity_id: entry.and_then(|entry| entry.identity_id),
        corrects_transaction_id: Some(transaction.id),
    }
}

fn preset_stock_entry(transaction: &MaterialTransaction) -> Option<&crate::Entry> {
    let mut stock = transaction
        .entries
        .iter()
        .filter(|entry| entry.role == "stock");
    let first = stock.next()?;
    if !first.native_quantity.starts_with('-') {
        return Some(first);
    }
    stock
        .find(|entry| !entry.native_quantity.starts_with('-'))
        .or(Some(first))
}

#[cfg(test)]
fn stock_entry(quantity: &str, location: i64, identity: Option<i64>) -> crate::Entry {
    crate::Entry {
        id: 0,
        role: "stock".into(),
        item_id: Some(7),
        location_id: Some(location),
        native_quantity: quantity.into(),
        native_unit_id: 1,
        recorded_quantity: None,
        recorded_unit_id: None,
        conversion_id: None,
        conversion_version: None,
        observation: None,
        identity_id: identity,
        evidence: None,
        output_role: None,
        reconciliation_basis: None,
        unit_cost: None,
        extended_cost: None,
        currency_code: None,
    }
}

#[cfg(test)]
fn posted(id: i64, entries: Vec<crate::Entry>) -> MaterialTransaction {
    MaterialTransaction {
        id,
        company_id: 1,
        kind: "transfer".into(),
        request_id: String::new(),
        actor_type: "user".into(),
        actor_id: 1,
        evidence: String::new(),
        receipt_measurement: None,
        reason: None,
        corrects_transaction_id: None,
        posting_authority: None,
        effective_at: std::time::SystemTime::UNIX_EPOCH,
        recorded_at: std::time::SystemTime::UNIX_EPOCH,
        context: std::collections::BTreeMap::new(),
        entries,
        genealogy: Vec::new(),
    }
}

#[test]
fn transfer_preset_follows_the_inbound_leg() {
    let movement = posted(
        9,
        vec![
            stock_entry("-10", 1, Some(4)),
            stock_entry("10", 2, Some(4)),
        ],
    );
    let preset = preset_from(Some(&movement), 9);
    assert_eq!(preset.item_id, Some(7));
    assert_eq!(preset.location_id, Some(2));
    assert_eq!(preset.from_location_id, Some(2));
    assert_eq!(preset.identity_id, Some(4));
    assert_eq!(preset.corrects_transaction_id, Some(9));
}

#[test]
fn issue_preset_uses_the_first_draw() {
    let mut boundary = stock_entry("4", 1, Some(4));
    boundary.role = "boundary".into();
    boundary.location_id = None;
    let movement = posted(
        3,
        vec![
            stock_entry("-4", 2, Some(4)),
            stock_entry("-1", 8, Some(4)),
            boundary,
        ],
    );
    let preset = preset_from(Some(&movement), 3);
    assert_eq!(preset.location_id, Some(2));
    assert_eq!(preset.from_location_id, Some(2));
    assert_eq!(preset.identity_id, Some(4));
}

#[test]
fn receipt_preset_uses_the_positive_leg() {
    let movement = posted(5, vec![stock_entry("10", 1, Some(4))]);
    let preset = preset_from(Some(&movement), 5);
    assert_eq!(preset.location_id, Some(1));
    assert_eq!(preset.identity_id, Some(4));
}

#[test]
fn missing_movement_presets_only_the_correction_target() {
    let preset = preset_from(None, 12);
    assert_eq!(preset.corrects_transaction_id, Some(12));
    assert_eq!(preset.item_id, None);
    assert_eq!(preset.location_id, None);
    assert_eq!(preset.from_location_id, None);
    assert_eq!(preset.identity_id, None);
}
