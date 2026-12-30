//! Production Execution pages: Production Orders lifecycle (`/factory/orders`,
//! `/factory/orders/{id}`), Sales Order production embed, Shop floor
//! (`/factory/floor`), and configuration code pages, behind one page adapter.
mod codes;
mod fault_page;
mod fault_setup;
mod fault_setup_view;
mod fault_shared;
mod fault_widget;
mod faults;
mod faults_view;
mod floor;
mod labour;
mod order_acceptance;
mod order_detail;
mod order_detail_view;
mod order_exec_page;
mod order_execution;
mod order_execution_error;
mod order_execution_view;
mod order_shared;
mod order_spec_view;
mod order_time;
mod orders_create;
mod orders_list;
mod orders_list_view;
mod orders_sales_tab;
mod sales_order_panel;
mod shared;
mod time;
mod view;

use bilibi_agent_api::page::PageContracts;
use bilibi_database::Error;
use bilibi_datetime::DisplayPolicy;
use bilibi_factory_inventory::Inventory;
use bilibi_factory_product_definition::ProductDefinition;
use bilibi_module_registry::{
    contributions::{Access, Embed, EmbedContext, EMBEDS},
    Contribution,
};
use bilibi_product::Products;
use bilibi_tenancy::Scope;
use bilibi_ui::page::{
    LiveBody, LiveFuture, LiveInput, LiveRequest, LiveState, MountFuture, Page, PageBody,
    PageFuture, PageRequest, PanelSpec, Subscription,
};
pub(crate) use fault_widget::FaultWidget;
pub(crate) use shared::quantity;
use std::sync::Arc;

#[derive(Clone)]
pub(crate) struct RecordPanel {
    pub(crate) id: String,
    pub(crate) slot: &'static str,
    pub(crate) embed: &'static str,
    pub(crate) access: Access,
}

pub(crate) fn record_panels() -> bilibi_module_registry::Result<Vec<RecordPanel>> {
    panels_for(
        "production-order-panel",
        &["factory/production_order", "factory_production_orders"],
    )
}

pub(crate) fn fault_panels() -> bilibi_module_registry::Result<Vec<RecordPanel>> {
    panels_for("fault-panel", &[crate::records::FAULT_RECORD_KIND])
}

/// The panels other modules put on one kind of record page.
fn panels_for(prefix: &str, kinds: &[&str]) -> bilibi_module_registry::Result<Vec<RecordPanel>> {
    let mut panels = Vec::new();
    for entry in inventory::iter::<Contribution>
        .into_iter()
        .filter(|entry| entry.consumer == EMBEDS)
    {
        let embed = entry.get::<Embed>()?;
        let include = match embed.context {
            EmbedContext::Record { kind: "*" } => {
                matches!(embed.slot, "record.documents" | "record.activities")
            }
            EmbedContext::Record { kind } => kinds.contains(&kind),
            _ => false,
        };
        if include {
            panels.push(RecordPanel {
                id: format!("{prefix}-{}", entry.id.replace(['.', '/'], "-")),
                slot: embed.slot,
                embed: entry.id,
                access: embed.access,
            });
        }
    }
    panels.sort_by(|a, b| a.embed.cmp(b.embed));
    Ok(panels)
}

#[derive(Clone)]
pub(crate) struct Pages {
    pub(crate) execution: Arc<crate::ProductionExecution>,
    pub(crate) inventory: Arc<Inventory>,
    pub(crate) product_definition: Arc<ProductDefinition>,
    pub(crate) products: Arc<Products>,
    pub(crate) contracts: Arc<PageContracts>,
    pub(crate) panels: Vec<RecordPanel>,
    pub(crate) fault_panels: Vec<RecordPanel>,
    pub(crate) directory: Arc<bilibi_principal_directory::PrincipalDirectory>,
    pub(crate) display: Arc<DisplayPolicy>,
    pub(crate) locales: Arc<bilibi_locale::Locales>,
}

impl Page<Scope, Error> for Pages {
    fn title(&self, operation: &str) -> Option<&'static str> {
        match operation {
            "orders" | "sales-order-panel" => Some("Production orders"),
            "order" => Some("Production order"),
            "floor" => Some("Shop floor"),
            "faults" => Some("Faults"),
            "fault" => Some("Fault"),
            _ => codes::Kind::for_operation(operation)
                .ok()
                .map(|kind| kind.title()),
        }
    }

    fn render<'a>(&'a self, request: PageRequest<'a, Scope>) -> PageFuture<'a, Error> {
        Box::pin(async move {
            let scope = request.scope.ok_or(Error::Unauthorized)?;
            match request.operation {
                "orders" => {
                    let mut list =
                        orders_list::OrdersList::new(self, request.query, request.framed)?;
                    list.load(request.db, scope).await?;
                    Ok(PageBody {
                        html: list.view()?,
                        live: true,
                        title: None,
                    })
                }
                "order" => {
                    let id =
                        bilibi_ui::params::positive_id(request.path.get("id").map(String::as_str))
                            .ok_or(Error::NotFound)?;
                    let mut detail =
                        order_detail::OrderDetail::new(self, id, request.framed, request.query)?;
                    detail.load(request.db, scope).await?;
                    Ok(PageBody {
                        html: detail.view()?,
                        live: true,
                        title: detail.title_name(),
                    })
                }
                "sales-order-panel" => {
                    let mut panel = sales_order_panel::SalesOrderPanel::new(
                        self,
                        request.path,
                        request.framed,
                    )?;
                    panel.load(request.db, scope).await?;
                    Ok(PageBody {
                        html: panel.view()?,
                        live: true,
                        title: None,
                    })
                }
                "floor" => {
                    let mut floor = floor::Floor::new(self)?;
                    floor.select(request.db, scope, request.query).await?;
                    Ok(PageBody {
                        html: floor.view()?,
                        live: true,
                        title: None,
                    })
                }
                "faults" => {
                    let mut list = faults::FaultsList::new(self, request.query, request.framed)?;
                    list.load(request.db, scope).await?;
                    Ok(PageBody {
                        html: list.view()?,
                        live: true,
                        title: None,
                    })
                }
                "fault" => {
                    let id =
                        bilibi_ui::params::positive_id(request.path.get("id").map(String::as_str))
                            .ok_or(Error::NotFound)?;
                    let mut record = fault_page::FaultRecord::new(self, id)?;
                    record.load(request.db, scope).await?;
                    Ok(PageBody {
                        html: record.view()?,
                        live: true,
                        title: record.title_name(),
                    })
                }
                _ => {
                    let mut codes = codes::Codes::new(self, request.operation)?;
                    codes.load(request.db, scope).await?;
                    Ok(PageBody {
                        html: codes.view()?,
                        live: true,
                        title: None,
                    })
                }
            }
        })
    }

    fn mount<'a>(&'a self, request: PageRequest<'a, Scope>) -> MountFuture<'a, Scope, Error> {
        Box::pin(async move {
            let scope = request.scope.ok_or(Error::Unauthorized)?;
            match request.operation {
                "orders" => {
                    let mut list =
                        orders_list::OrdersList::new(self, request.query, request.framed)?;
                    list.load(request.db, scope).await?;
                    Ok(Some(Box::new(list) as Box<dyn LiveState<Scope, Error>>))
                }
                "order" => {
                    let id =
                        bilibi_ui::params::positive_id(request.path.get("id").map(String::as_str))
                            .ok_or(Error::NotFound)?;
                    let mut detail =
                        order_detail::OrderDetail::new(self, id, request.framed, request.query)?;
                    detail.load(request.db, scope).await?;
                    Ok(Some(Box::new(detail) as Box<dyn LiveState<Scope, Error>>))
                }
                "sales-order-panel" => {
                    let mut panel = sales_order_panel::SalesOrderPanel::new(
                        self,
                        request.path,
                        request.framed,
                    )?;
                    panel.load(request.db, scope).await?;
                    Ok(Some(Box::new(panel) as Box<dyn LiveState<Scope, Error>>))
                }
                "floor" => {
                    let mut floor = floor::Floor::new(self)?;
                    floor.select(request.db, scope, request.query).await?;
                    Ok(Some(Box::new(floor) as Box<dyn LiveState<Scope, Error>>))
                }
                "faults" => {
                    let mut list = faults::FaultsList::new(self, request.query, request.framed)?;
                    list.load(request.db, scope).await?;
                    Ok(Some(Box::new(list) as Box<dyn LiveState<Scope, Error>>))
                }
                "fault" => {
                    let id =
                        bilibi_ui::params::positive_id(request.path.get("id").map(String::as_str))
                            .ok_or(Error::NotFound)?;
                    let mut record = fault_page::FaultRecord::new(self, id)?;
                    record.load(request.db, scope).await?;
                    Ok(Some(Box::new(record) as Box<dyn LiveState<Scope, Error>>))
                }
                _ => {
                    let mut codes = codes::Codes::new(self, request.operation)?;
                    codes.load(request.db, scope).await?;
                    Ok(Some(Box::new(codes) as Box<dyn LiveState<Scope, Error>>))
                }
            }
        })
    }
}

impl LiveState<Scope, Error> for orders_list::OrdersList {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            match request.input {
                LiveInput::Params(query) => self.params(request.db, request.scope, query).await?,
                LiveInput::Refresh => self.load(request.db, request.scope).await?,
                LiveInput::Event(payload) => {
                    self.event(request.db, request.scope, request.credential, payload)
                        .await?
                }
            }
            let redirect = self.redirect.take();
            let flash = self.redirect_flash.take();
            Ok(LiveBody {
                html: self.view()?,
                query: self.query(),
                redirect,
                flash,
                ..LiveBody::default()
            })
        })
    }
}

impl LiveState<Scope, Error> for order_detail::OrderDetail {
    fn panels(&self) -> Vec<PanelSpec> {
        self.panel_specs()
    }

    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            match request.input {
                LiveInput::Params(query) => {
                    self.exec_list = order_exec_page::list_state(query)?;
                    self.load(request.db, request.scope).await?
                }
                LiveInput::Refresh => self.load(request.db, request.scope).await?,
                LiveInput::Event(payload) => {
                    self.event(request.db, request.scope, request.credential, payload)
                        .await?
                }
            }
            Ok(LiveBody {
                html: self.view()?,
                query: self.exec_list.to_params(),
                ..LiveBody::default()
            })
        })
    }
}

impl LiveState<Scope, Error> for sales_order_panel::SalesOrderPanel {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            match request.input {
                LiveInput::Params(_) | LiveInput::Refresh => {
                    self.load(request.db, request.scope).await?
                }
                LiveInput::Event(payload) => {
                    self.event(request.db, request.scope, request.credential, payload)
                        .await?
                }
            }
            Ok(LiveBody {
                html: self.view()?,
                ..LiveBody::default()
            })
        })
    }
}

impl LiveState<Scope, Error> for floor::Floor {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            match request.input {
                LiveInput::Params(query) => self.select(request.db, request.scope, query).await?,
                LiveInput::Refresh => self.load(request.db, request.scope).await?,
                LiveInput::Event(payload) => {
                    self.event(request.db, request.scope, request.credential, payload)
                        .await?
                }
            }
            Ok(LiveBody {
                html: self.view()?,
                query: self.query(),
                ..LiveBody::default()
            })
        })
    }
}

impl LiveState<Scope, Error> for codes::Codes {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            match request.input {
                LiveInput::Params(_) | LiveInput::Refresh => {
                    self.load(request.db, request.scope).await?
                }
                LiveInput::Event(payload) => {
                    self.event(request.db, request.scope, request.credential, payload)
                        .await?
                }
            }
            Ok(LiveBody {
                html: self.view()?,
                ..LiveBody::default()
            })
        })
    }
}

impl LiveState<Scope, Error> for faults::FaultsList {
    fn subscriptions(&mut self) -> Vec<Subscription> {
        vec![self.pages.execution.subscribe_faults()]
    }

    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            match request.input {
                LiveInput::Params(query) => self.params(request.db, request.scope, query).await?,
                LiveInput::Refresh => self.load(request.db, request.scope).await?,
                LiveInput::Event(payload) => {
                    self.event(request.db, request.scope, request.credential, payload)
                        .await?
                }
            }
            let (redirect, outcome_flash) = self.take_outcome();
            let (flash, notice) = if redirect.is_some() {
                (outcome_flash, None)
            } else {
                (None, outcome_flash)
            };
            Ok(LiveBody {
                html: self.view()?,
                query: self.query(),
                redirect,
                flash,
                notice,
                ..LiveBody::default()
            })
        })
    }
}

impl LiveState<Scope, Error> for fault_page::FaultRecord {
    fn panels(&self) -> Vec<PanelSpec> {
        self.panel_specs()
    }

    fn subscriptions(&mut self) -> Vec<Subscription> {
        vec![self.subscribe_faults()]
    }

    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            match request.input {
                LiveInput::Params(_) | LiveInput::Refresh => {
                    self.load(request.db, request.scope).await?
                }
                LiveInput::Event(payload) => {
                    self.event(request.db, request.scope, request.credential, payload)
                        .await?
                }
            }
            let notice = self.take_flash();
            Ok(LiveBody {
                html: self.view()?,
                notice,
                ..LiveBody::default()
            })
        })
    }
}
