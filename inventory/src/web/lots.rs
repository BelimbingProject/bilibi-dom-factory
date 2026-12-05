//! `/factory/lots`: one list of lot and unit identities. Status is the stock
//! that remains. A receipt on Stock can create one; production output and
//! transforms create theirs on the shop floor.
use super::{event, grid, Ctx, Notice};
use crate::ListedIdentity;
use bilibi_database::{Db, Error, Result};
use bilibi_ui::{params, BuiltinColumn, Filter, ListColumns, ListSpec, ListState};
use serde_json::Value;
use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, LazyLock},
};

pub(super) const DESCRIPTION: &str =
    "Lots and units created on receipts, with stock status from their positions.";

const PAGE_SIZES: [u64; 3] = [25, 50, 100];

static SPEC: LazyLock<Arc<ListSpec>> = LazyLock::new(|| {
    ListSpec {
        page_sizes: PAGE_SIZES.to_vec(),
        default_page_size: 25,
        filters: BTreeMap::from([
            ("kind".into(), Filter::one_of(&["", "lot", "unit"], "")),
            (
                "status".into(),
                Filter::one_of(&["", "available", "depleted"], ""),
            ),
        ]),
        omit_blank: vec!["search".into(), "kind".into(), "status".into()],
        omit_defaults: true,
        ..ListSpec::default()
    }
    .shared()
    .expect("lots list spec")
});

pub(super) struct Lots {
    pub(super) framed: bool,
    pub(super) list: ListState,
    pub(super) columns: ListColumns,
    pub(super) rows: Vec<ListedIdentity>,
    pub(super) total: u64,
    pub(super) notice: Notice,
}

impl Lots {
    pub(super) async fn open(
        db: &Db,
        ctx: &Ctx<'_>,
        query: &HashMap<String, String>,
        framed: bool,
    ) -> Result<Self> {
        let mut page = Self {
            framed,
            list: ListState::parse(query, SPEC.clone()).map_err(|_| Error::Internal)?,
            columns: ListColumns::mount(
                "lots",
                vec![
                    BuiltinColumn::new("code", "Code"),
                    BuiltinColumn::new("kind", "Kind"),
                    BuiltinColumn::new("material", "Material"),
                    BuiltinColumn::new("on_hand", "On hand").right(),
                    BuiltinColumn::new("status", "Status"),
                ],
            )
            .map_err(|_| Error::Internal)?,
            rows: Vec::new(),
            total: 0,
            notice: Notice::default(),
        };
        page.load(db, ctx).await?;
        Ok(page)
    }

    pub(super) fn query(&self) -> HashMap<String, String> {
        self.list.to_params()
    }

    fn filter<'a>(&'a self, key: &str) -> Option<&'a str> {
        self.list
            .filters
            .get(key)
            .map(String::as_str)
            .filter(|value| !value.is_empty())
    }

    pub(super) async fn load(&mut self, db: &Db, ctx: &Ctx<'_>) -> Result<()> {
        let Some(mut rows) = self.notice.take(
            ctx.inventory()
                .list_identities(
                    db,
                    ctx.scope,
                    ctx.company(),
                    None,
                    self.filter("kind"),
                    self.filter("status"),
                    Some(500),
                )
                .await,
        )?
        else {
            self.rows.clear();
            self.total = 0;
            return Ok(());
        };
        let search = self.list.search.trim().to_lowercase();
        if !search.is_empty() {
            rows.retain(|row| {
                row.identity.code.to_lowercase().contains(&search)
                    || row.sku.to_lowercase().contains(&search)
            });
        }
        self.total = rows.len() as u64;
        self.list
            .clamp_to_last_page(self.total.div_ceil(self.list.page_size.max(1)), true);
        let start = ((self.list.page.saturating_sub(1)) * self.list.page_size) as usize;
        self.rows = rows
            .into_iter()
            .skip(start)
            .take(self.list.page_size as usize)
            .collect();
        Ok(())
    }

    pub(super) async fn apply_params(
        &mut self,
        db: &Db,
        ctx: &Ctx<'_>,
        query: &HashMap<String, String>,
    ) -> Result<()> {
        self.list = ListState::parse(query, SPEC.clone()).map_err(|_| Error::Internal)?;
        self.notice.error = None;
        self.load(db, ctx).await
    }

    pub(super) async fn event(
        &mut self,
        db: &mut Db,
        ctx: &Ctx<'_>,
        _credential: &str,
        value: &Value,
    ) -> Result<()> {
        match event(value)? {
            "clear-flash" => self.notice.flash = None,
            "grid" => grid(&mut self.columns, value)?,
            "filters" => {
                let posted = params::form_values_checked(
                    value,
                    bilibi_ui::list_state::FILTERS_FORM,
                    params::FIELD_LIMIT,
                )
                .map_err(Error::refused)?;
                self.list.apply_filters(&posted);
                self.notice.error = None;
                self.load(db, ctx).await?;
            }
            "clear_filters" => {
                self.list.apply_filters(&HashMap::from([
                    ("search".into(), String::new()),
                    ("kind".into(), String::new()),
                    ("status".into(), String::new()),
                ]));
                self.notice.error = None;
                self.load(db, ctx).await?;
            }
            "page" => {
                self.list
                    .put_page(value.get("page").and_then(Value::as_str));
                self.load(db, ctx).await?;
            }
            _ => {}
        }
        Ok(())
    }

    pub(super) async fn render(&mut self, db: &Db, ctx: &Ctx<'_>) -> Result<String> {
        super::lots_view::render(self, db, ctx).await
    }
}

pub(super) fn page_sizes() -> &'static [u64] {
    &PAGE_SIZES
}
