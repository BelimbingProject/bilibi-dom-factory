//! Product Definition's pages (Bilimbi `ProductDefinition.Web.*Live`): resource
//! types and resources, plus Factory's panel on the Core product page for the
//! product's formulas & routings. Each is a live screen over the facade; the route guard checks the view capability on every request and live
//! event, each write-shaped event asks for manage again, and the facade asks a
//! last time inside its transaction.
mod panel;
mod resources;
mod shared;
mod types;

use crate::ProductDefinition;
use bilibi_database::{Error, Result};
use bilibi_factory_inventory::Inventory;
use bilibi_tenancy::Scope;
use bilibi_ui::page::{
    LiveBody, LiveFuture, LiveInput, LiveRequest, LiveState, MountFuture, Page, PageBody,
    PageFuture, PageRequest,
};
use std::sync::Arc;

/// The page adapter; every field is shared by the mounted screens.
#[derive(Clone)]
pub(crate) struct Pages {
    pub(crate) definitions: Arc<ProductDefinition>,
    pub(crate) inventory: Arc<Inventory>,
}

enum Screen {
    Types(types::Types),
    Resources(resources::Resources),
    Product(Box<panel::ProductPanel>),
}

impl Screen {
    fn open(pages: &Pages, request: &PageRequest<'_, Scope>) -> Result<Self> {
        match request.operation {
            "resource-types" => Ok(Self::Types(types::Types::new(pages)?)),
            "resources" => Ok(Self::Resources(resources::Resources::new(pages)?)),
            // The Core product page mounts this panel with its product's ID.
            "product-panel" => {
                let product = bilibi_ui::params::positive_id(
                    request.path.get("product_id").map(String::as_str),
                )
                .ok_or(Error::NotFound)?;
                Ok(Self::Product(Box::new(panel::ProductPanel::new(
                    pages, product,
                )?)))
            }
            _ => Err(Error::NotFound),
        }
    }

    async fn refresh(&mut self, db: &bilibi_database::Db, scope: &Scope) -> Result<()> {
        match self {
            Self::Types(screen) => screen.refresh(db, scope).await,
            Self::Resources(screen) => screen.refresh(db, scope).await,
            Self::Product(screen) => screen.refresh(db, scope).await,
        }
    }

    async fn event(
        &mut self,
        db: &mut bilibi_database::Db,
        scope: &Scope,
        payload: &serde_json::Value,
    ) -> Result<()> {
        match self {
            Self::Types(screen) => screen.event(db, scope, payload).await,
            Self::Resources(screen) => screen.event(db, scope, payload).await,
            Self::Product(screen) => screen.event(db, scope, payload).await,
        }
    }

    fn view(&self) -> Result<String> {
        match self {
            Self::Types(screen) => screen.view(),
            Self::Resources(screen) => screen.view(),
            Self::Product(screen) => screen.view(),
        }
    }
}

impl Page<Scope, Error> for Pages {
    fn title(&self, operation: &str) -> Option<&'static str> {
        match operation {
            "resource-types" => Some("Resource types"),
            "resources" => Some("Resources"),
            "product-panel" => Some("Product"),
            _ => None,
        }
    }

    fn render<'a>(&'a self, request: PageRequest<'a, Scope>) -> PageFuture<'a, Error> {
        Box::pin(async move {
            let scope = request.scope.ok_or(Error::Unauthorized)?;
            let mut screen = Screen::open(self, &request)?;
            screen.refresh(request.db, scope).await?;
            Ok(PageBody {
                html: screen.view()?,
                live: true,
                title: None,
            })
        })
    }

    fn mount<'a>(&'a self, request: PageRequest<'a, Scope>) -> MountFuture<'a, Scope, Error> {
        Box::pin(async move {
            let state: Box<dyn LiveState<Scope, Error>> =
                Box::new(Live(Screen::open(self, &request)?));
            Ok(Some(state))
        })
    }
}

struct Live(Screen);

impl LiveState<Scope, Error> for Live {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            match request.input {
                LiveInput::Refresh | LiveInput::Params(_) => {
                    self.0.refresh(request.db, request.scope).await?
                }
                LiveInput::Event(payload) => {
                    self.0.event(request.db, request.scope, payload).await?
                }
            }
            Ok(LiveBody {
                html: self.0.view()?,
                ..LiveBody::default()
            })
        })
    }
}
