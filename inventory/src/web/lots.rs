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

pub(super) const DESCRIPTION: &str = "";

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
    pub(super) companies: Vec<(i64, String)>,
    /// `None` when the request did not name `company`. `Some("")` lists every
    /// allowed company.
    pub(super) company_query: Option<String>,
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
                    BuiltinColumn::new("company", "Company"),
                    BuiltinColumn::new("code", "Code"),
                    BuiltinColumn::new("kind", "Kind"),
                    BuiltinColumn::new("material", "Material"),
                    BuiltinColumn::new("on_hand", "On hand").right(),
                    BuiltinColumn::new("location", "Location"),
                    BuiltinColumn::new("status", "Status"),
                ],
            )
            .map_err(|_| Error::Internal)?,
            rows: Vec::new(),
            companies: Vec::new(),
            company_query: query.get("company").cloned(),
            total: 0,
            notice: Notice::default(),
        };
        page.load(db, ctx).await?;
        Ok(page)
    }

    pub(super) fn query(&self) -> HashMap<String, String> {
        let mut query = self.list.to_params();
        if let Some(company) = &self.company_query {
            query.insert("company".into(), company.clone());
        }
        query
    }

    fn filter<'a>(&'a self, key: &str) -> Option<&'a str> {
        self.list
            .filters
            .get(key)
            .map(String::as_str)
            .filter(|value| !value.is_empty())
    }

    pub(super) async fn load(&mut self, db: &Db, ctx: &Ctx<'_>) -> Result<()> {
        self.companies = super::stock::allowed_companies(db, ctx.scope).await?;
        let allowed: Vec<i64> = self.companies.iter().map(|(id, _)| *id).collect();
        let selected = super::pick_company(
            self.company_query.is_some(),
            self.company_query.as_deref().unwrap_or(""),
            ctx.desk,
            &allowed,
        );
        self.company_query = Some(selected.map(|id| id.to_string()).unwrap_or_default());
        let listed = match selected {
            Some(id) => vec![id],
            None => allowed,
        };
        let limit = self.list.page_size as i64;
        let offset = self.list.offset() as i64;
        let Some((mut rows, total)) = self.notice.take(
            ctx.inventory()
                .list_identities_page_in(
                    db,
                    ctx.scope,
                    &listed,
                    None,
                    self.filter("kind"),
                    self.filter("status"),
                    &self.list.search,
                    limit,
                    offset,
                )
                .await,
        )?
        else {
            self.rows.clear();
            self.total = 0;
            return Ok(());
        };
        self.total = total.max(0) as u64;
        let pages = self.total.div_ceil(self.list.page_size.max(1));
        if self.list.clamp_to_last_page(pages, true)
            && self.total > 0
            && self.list.offset() as i64 != offset
        {
            let clamped = self.list.offset() as i64;
            let Some((clamped_rows, _)) = self.notice.take(
                ctx.inventory()
                    .list_identities_page_in(
                        db,
                        ctx.scope,
                        &listed,
                        None,
                        self.filter("kind"),
                        self.filter("status"),
                        &self.list.search,
                        limit,
                        clamped,
                    )
                    .await,
            )?
            else {
                self.rows.clear();
                self.total = 0;
                return Ok(());
            };
            rows = clamped_rows;
        }
        self.rows = rows;
        Ok(())
    }

    pub(super) async fn apply_params(
        &mut self,
        db: &Db,
        ctx: &Ctx<'_>,
        query: &HashMap<String, String>,
    ) -> Result<()> {
        self.company_query = query.get("company").cloned();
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
                if let Some(value) = posted.get("company") {
                    self.company_query = Some(value.clone());
                }
                self.list.apply_filters(&posted);
                self.notice.error = None;
                self.load(db, ctx).await?;
            }
            "clear_filters" => {
                self.company_query = Some(String::new());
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
