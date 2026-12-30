//! The Home panel "Open faults": what is stopped now, newest first.
use super::{fault_shared as f, order_shared as os, shared as s};
use crate::{contributions as caps, FaultFilter, FaultStatus};
use askama::Template;
use bilibi_dashboard::{PanelArgs, PanelCache};
use bilibi_database::{Db, Error, Result};
use bilibi_datetime::DisplayPolicy;
use bilibi_factory_product_definition::ProductDefinition;
use bilibi_tenancy::Scope;
use bilibi_ui::{
    page::*, params, BuiltinColumn, Cell, EmptyState, FlexRow, FlexTable, Html, IconButton,
    IconContext, ListColumns, SectionHeading, TableEmpty,
};
use std::sync::Arc;

const SHOW: i64 = 6;

#[derive(Clone)]
pub(crate) struct FaultWidget {
    pub(crate) execution: Arc<crate::ProductionExecution>,
    pub(crate) product_definition: Arc<ProductDefinition>,
    pub(crate) directory: Arc<bilibi_principal_directory::PrincipalDirectory>,
    pub(crate) display: Arc<DisplayPolicy>,
    pub(crate) locales: Arc<bilibi_locale::Locales>,
}

struct Panel {
    widget: FaultWidget,
    args: PanelArgs,
    cache: PanelCache,
    revision: u64,
    last_rows: usize,
    columns: ListColumns,
    framed: bool,
}

#[derive(Template)]
#[template(
    source = r#"<div id="{{ id }}" data-target="{{ id }}">{{ body }}</div>"#,
    ext = "html"
)]
struct Shell<'a> {
    id: &'a str,
    body: Html,
}

impl Panel {
    fn new(widget: &FaultWidget, request: &PageRequest<'_, Scope>) -> Result<Self> {
        Ok(Self {
            widget: widget.clone(),
            args: PanelArgs::from_request(request)?,
            cache: PanelCache::default(),
            revision: widget.execution.fault_revision(),
            last_rows: 0,
            // no table: faults come typed from the Production Execution facade, not as stored rows
            columns: ListColumns::mount(
                "open-faults",
                vec![
                    BuiltinColumn::new("resource", "Resource"),
                    BuiltinColumn::new("problem", "What is wrong"),
                    BuiltinColumn::new("technician", "Technician"),
                    BuiltinColumn::new("opened", "Since"),
                ],
            )
            .map_err(|_| Error::Internal)?,
            framed: request.framed,
        })
    }

    async fn has_fault_or_production(
        &self,
        db: &mut Db,
        scope: &Scope,
        companies: &[i64],
    ) -> Result<bool> {
        if companies.is_empty() {
            return Ok(false);
        }
        let history = FaultFilter {
            status: FaultStatus::All,
            limit: 1,
            ..FaultFilter::default()
        };
        if matches!(
            os::refusal(
                self.widget
                    .execution
                    .list_faults(db, scope, companies, &history)
                    .await
            )?,
            Ok(page) if page.total > 0
        ) {
            return Ok(true);
        }
        let pd = &self.widget.product_definition;
        for &company in companies {
            if matches!(
                os::refusal(self.widget.execution.list_orders(db, scope, company, Some(1)).await)?,
                Ok(orders) if !orders.is_empty()
            ) {
                return Ok(true);
            }
            if matches!(
                os::refusal(
                    pd.list_resources(db, scope, company, Some(1))
                        .await
                        .map_err(crate::Error::ProductDefinition)
                )?,
                Ok(rows) if !rows.is_empty()
            ) || matches!(
                os::refusal(
                    pd.list_resource_types(db, scope, company, Some(1))
                        .await
                        .map_err(crate::Error::ProductDefinition)
                )?,
                Ok(rows) if !rows.is_empty()
            ) || matches!(
                os::refusal(
                    pd.list_definitions(db, scope, company, Some(1))
                        .await
                        .map_err(crate::Error::ProductDefinition)
                )?,
                Ok(rows) if !rows.is_empty()
            ) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    async fn drawn(&mut self, db: &mut Db, scope: &Scope) -> Result<(Html, usize)> {
        let companies = s::companies(db, scope, caps::FLOOR_VIEW).await?;
        let filter = FaultFilter {
            status: FaultStatus::Open,
            mine: false,
            search: None,
            limit: SHOW,
            offset: 0,
        };
        let (faults, total) = if companies.is_empty() {
            (Vec::new(), 0)
        } else {
            match os::refusal(
                self.widget
                    .execution
                    .list_faults(db, scope, &companies, &filter)
                    .await,
            )? {
                Ok(page) => (page.faults, page.total.max(0) as usize),
                Err(_) => return Err(Error::Internal),
            }
        };
        if total == 0
            && !self.args.editing
            && !self.has_fault_or_production(db, scope, &companies).await?
        {
            let id = self.args.id();
            return Ok((
                s::render(Shell {
                    id: &id,
                    body: Html::EMPTY,
                })?,
                0,
            ));
        }
        let names = f::people(
            &self.widget.directory,
            db,
            scope,
            faults
                .iter()
                .filter_map(|fault| fault.technician_user_id)
                .collect(),
        )
        .await?;
        let resources = f::resources(&self.widget.product_definition, db, scope, &faults).await?;
        let display = f::display(&self.widget.display, &self.widget.locales, db, scope).await?;
        let mut rows = Vec::with_capacity(faults.len());
        for fault in &faults {
            let title = f::resource_title(fault, &resources);
            let cell = if self.args.editing {
                Html::text(&title)
            } else {
                f::link(fault, &title, self.framed)?
            };
            let mut row = FlexRow::new(fault.id.to_string())
                .slot("resource", cell)
                .cell("problem", Cell::text(f::problem(fault).to_owned()))
                .cell("technician", Cell::text(f::technician(fault, &names)))
                .cell("opened", os::instant_cell(&display, fault.opened_at)?);
            row.dom_id = Some(format!("open-fault-row-{}", fault.id));
            rows.push(row);
        }
        self.columns.load(&faults, |fault| fault.id.to_string());
        // Withheld while the account customizes the layout, which lays its own
        // controls over this corner.
        let actions = if self.args.editing {
            Html::EMPTY
        } else {
            let mut open = IconButton::new("forward", "Open faults list");
            open.context = IconContext::Inline;
            open.id = "open-faults-all";
            open.href = "/factory/faults";
            s::render(open)?
        };
        let mut body = s::render(SectionHeading {
            id: "open-faults-heading",
            title: "Open faults",
            count: (total > 0).then_some(total),
            actions,
            ..SectionHeading::default()
        })?;
        let mut table = FlexTable::new("open-faults", self.columns.flex_columns(), rows)
            .phone_columns(&["resource", "problem", "opened"]);
        self.columns.apply_to(&mut table);
        table.caption = "Open faults";
        table.framed = false;
        table.empty = Some(TableEmpty::Content(s::render(
            EmptyState::missing("No open faults", "Nothing is reported as stopped.")
                .id("open-faults-empty"),
        )?));
        body.push(&s::render(table)?);
        let id = self.args.id();
        Ok((s::render(Shell { id: &id, body })?, 1))
    }
}

impl Page<Scope, Error> for FaultWidget {
    fn title(&self, _: &str) -> Option<&'static str> {
        None
    }

    fn render<'a>(&'a self, request: PageRequest<'a, Scope>) -> PageFuture<'a, Error> {
        Box::pin(async move {
            let scope = request.scope.ok_or(Error::Unauthorized)?;
            let mut panel = Panel::new(self, &request)?;
            let body = panel
                .update(LiveRequest {
                    db: request.db,
                    scope,
                    credential: "",
                    input: LiveInput::Refresh,
                })
                .await?;
            Ok(PageBody {
                html: body.html,
                live: true,
                title: None,
            })
        })
    }

    fn mount<'a>(&'a self, request: PageRequest<'a, Scope>) -> MountFuture<'a, Scope, Error> {
        Box::pin(async move {
            request.scope.ok_or(Error::Unauthorized)?;
            Ok(Some(
                Box::new(Panel::new(self, &request)?) as Box<dyn LiveState<Scope, Error>>
            ))
        })
    }
}

impl LiveState<Scope, Error> for Panel {
    fn subscriptions(&mut self) -> Vec<Subscription> {
        vec![self.widget.execution.subscribe_faults()]
    }

    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            let revision = self.widget.execution.fault_revision();
            if let LiveInput::Event(value) = request.input {
                if value["type"].as_str() != Some("grid") {
                    return Err(Error::Invalid);
                }
                let values = params::string_values_checked(value, params::FIELD_LIMIT)
                    .map_err(Error::refused)?;
                let _ = self.columns.handle(&values);
            } else if revision == self.revision {
                if let Some(html) = self.cache.fresh(&self.args) {
                    return Ok(LiveBody {
                        html: html.to_owned(),
                        rows: self.last_rows,
                        ..LiveBody::default()
                    });
                }
            }
            self.revision = revision;
            let (html, rows) = self.drawn(request.db, request.scope).await?;
            self.last_rows = rows;
            Ok(LiveBody {
                html: self.cache.store(html.to_string()),
                rows,
                ..LiveBody::default()
            })
        })
    }
}
