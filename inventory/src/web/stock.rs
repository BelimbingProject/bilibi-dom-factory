//! `/factory/stock`: one list of material movements. Receipts, transfers,
//! issues and counts are actions on this list, each calling its agent contract.
use super::{
    event, grid,
    posting::{self, Catalog, LocationForm, PostForm, Preset},
    Ctx, Notice, Pages,
};
use crate::MaterialTransaction;
use bilibi_database::{Db, Error, Result};
use bilibi_ui::{params, BuiltinColumn, ColumnType, Filter, ListColumns, ListSpec, ListState};
use serde_json::Value;
use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, LazyLock},
};

pub(super) const DESCRIPTION: &str = "Receive stock, move it, issue it, and record a count. Production output is listed here and recorded on the shop floor.";

const PAGE_SIZES: [u64; 3] = [25, 50, 100];

static SPEC: LazyLock<Arc<ListSpec>> = LazyLock::new(|| {
    ListSpec {
        page_sizes: PAGE_SIZES.to_vec(),
        default_page_size: 25,
        filters: BTreeMap::from([(
            "kind".into(),
            Filter::one_of(
                &[
                    "",
                    "receipt",
                    "transfer",
                    "consumption",
                    "correction",
                    "count",
                    "output",
                    "transform",
                ],
                "",
            ),
        )]),
        omit_blank: vec!["search".into(), "kind".into()],
        omit_defaults: true,
        ..ListSpec::default()
    }
    .shared()
    .expect("stock list spec")
});

pub(super) struct Stock {
    pub(super) pages: Pages,
    pub(super) framed: bool,
    pub(super) list: ListState,
    pub(super) columns: ListColumns,
    pub(super) rows: Vec<MaterialTransaction>,
    pub(super) total: u64,
    pub(super) catalog: Catalog,
    pub(super) posting: Option<PostForm>,
    pub(super) location: Option<LocationForm>,
    pub(super) notice: Notice,
}

impl Stock {
    pub(super) async fn open(
        pages: &Pages,
        db: &Db,
        ctx: &Ctx<'_>,
        query: &HashMap<String, String>,
        framed: bool,
    ) -> Result<Self> {
        let mut page = Self {
            pages: pages.clone(),
            framed,
            list: ListState::parse(query, SPEC.clone()).map_err(|_| Error::Internal)?,
            columns: ListColumns::mount(
                "stock-movements",
                vec![
                    BuiltinColumn::new("movement", "Movement"),
                    {
                        let mut column = BuiltinColumn::new("when", "When");
                        column.kind = ColumnType::Date;
                        column
                    },
                    BuiltinColumn::new("kind", "Kind"),
                    BuiltinColumn::new("summary", "Stock"),
                    BuiltinColumn::new("evidence", "Source"),
                ],
            )
            .map_err(|_| Error::Internal)?,
            rows: Vec::new(),
            total: 0,
            catalog: Catalog::empty(),
            posting: None,
            location: None,
            notice: Notice::default(),
        };
        page.load(db, ctx).await?;
        Ok(page)
    }

    pub(super) fn query(&self) -> HashMap<String, String> {
        self.list.to_params()
    }

    pub(super) async fn load(&mut self, db: &Db, ctx: &Ctx<'_>) -> Result<()> {
        self.catalog = Catalog::load(db, ctx, &mut self.notice)
            .await?
            .unwrap_or_else(Catalog::empty);
        let kind = self
            .list
            .filters
            .get("kind")
            .map(String::as_str)
            .filter(|kind| !kind.is_empty());
        let Some(mut rows) = self.notice.take(
            ctx.inventory()
                .list_transactions(db, ctx.scope, ctx.company, None, kind, Some(500))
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
                row.evidence.to_lowercase().contains(&search)
                    || row.id.to_string() == search
                    || posting::movement_summary(row, &self.catalog)
                        .to_lowercase()
                        .contains(&search)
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
        credential: &str,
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
                ]));
                self.notice.error = None;
                self.load(db, ctx).await?;
            }
            "page" => {
                self.list
                    .put_page(value.get("page").and_then(Value::as_str));
                self.load(db, ctx).await?;
            }
            name if posting::is_post_event(name) => {
                if let Some(message) = posting::open_refused(
                    name,
                    ctx.company,
                    self.catalog.materials.len(),
                    self.catalog.locations.len(),
                ) {
                    self.notice.say(message);
                    return Ok(());
                }
                let preset = Preset::default();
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

impl Stock {
    pub(super) async fn render(&mut self, db: &Db, ctx: &Ctx<'_>) -> Result<String> {
        super::stock_view::render(self, db, ctx).await
    }
}

pub(super) fn page_sizes() -> &'static [u64] {
    &PAGE_SIZES
}
