//! The Inventory pages (`factory/inventory.pages`), ported from Bilimbi's
//! `Bilimbi.Factory.Inventory.Web.{Units,MaterialTypes,Materials,Conversions}Live`:
//! `/factory/units`, `/factory/material-types`, `/factory/materials` and
//! `/factory/conversions`. Stock and Lots add `/factory/stock`,
//! `/factory/stock/{id}`, `/factory/lots` and `/factory/lots/{id}`.
//!
//! Every page is a mounted state over the [`Inventory`] facade. The route guard
//! checks the page read key. Each write checks its action and calls the shared
//! operation. The owner rechecks that capability inside the transaction. Lists
//! are the shared `FlexTable` over built-in `ListColumns`. Units, material types
//! and conversions have no sort. Conversions, Materials, Stock
//! and Lots search and page over every matching row. A retirement waits for a
//! `ConfirmDialog`, which replaces `data-confirm`.
use crate::{
    contributions::{CONFIGURATION_MANAGE, CONFIGURATION_VIEW},
    money::StockMoney,
    Error as InventoryError, Inventory,
};
use askama::Template;
use bilibi_agent_api::page::{Call, PageContracts};
use bilibi_database::{Db, Error, Result};
use bilibi_tenancy::Scope;
use bilibi_ui::{
    page::{
        LiveBody, LiveFuture, LiveInput, LiveRequest, LiveState, MountFuture, Page, PageBody,
        PageFuture, PageRequest,
    },
    params, Button, ButtonVariant, Card, ColumnsOutcome, ConfirmDialog, EmptyState, FlashGroup,
    FlashMap, FlexRow, FlexTable, Header, Html, ListColumns, PageVariant, StatusKind, TableEmpty,
};
use serde_json::Value;
use std::sync::Arc;

mod closings;
mod closings_view;
mod conversions;
mod lot;
mod lot_view;
mod lots;
mod lots_view;
mod material_types;
mod materials;
mod movement;
mod movement_display;
mod movement_view;
mod posting;
mod posting_catalog;
mod posting_location;
mod posting_view;
mod receipt_stock;
mod stock;
mod stock_exceptions;
mod stock_exceptions_view;
mod stock_landed_costs;
mod stock_landed_costs_view;
mod stock_returns;
mod stock_returns_view;
mod stock_status;
mod stock_transfers;
mod stock_transfers_view;
mod stock_view;
mod units;
mod valuation;
mod valuation_shared;
mod valuation_view;

/// The service ID of the page adapter.
pub(crate) const SERVICE: &str = "factory/inventory.pages";

/// The rows a list loads: Bilimbi asks for the facade's maximum.
use crate::CATALOG_ROWS as ROWS;

/// The module's page adapter; every field is shared by mounted states.
#[derive(Clone)]
pub(crate) struct Pages {
    pub(crate) inventory: Arc<Inventory>,
    pub(crate) contracts: Arc<PageContracts>,
    pub(crate) display: Arc<bilibi_datetime::DisplayPolicy>,
    pub(crate) locales: Arc<bilibi_locale::Locales>,
}

/// What one update works with: the adapter, the freshly guarded scope and the
/// session's current company. A missing desk is not company 0: that id fails
/// company proof as invalid input and the page says "Invalid input".
struct Ctx<'a> {
    pages: &'a Pages,
    scope: &'a Scope,
    /// The current desk when there is one. Never 0.
    desk: Option<i64>,
}

impl<'a> Ctx<'a> {
    fn new(pages: &'a Pages, scope: &'a Scope) -> Self {
        Self {
            pages,
            scope,
            desk: scope
                .current_company()
                .map(|company| company.get())
                .filter(|id| *id > 0),
        }
    }

    /// The desk's company. `-1` is not a company: callers that still require a
    /// desk fail company proof as not found instead of querying company 0.
    fn company(&self) -> i64 {
        self.desk.unwrap_or(-1)
    }

    fn inventory(&self) -> &Inventory {
        &self.pages.inventory
    }

    /// The currencies of the figures a page is about to show.
    async fn money(&self, db: &Db, codes: Vec<String>) -> Result<StockMoney> {
        let client = db.get().await?;
        StockMoney::of(
            &**client,
            &self.pages.inventory.currencies,
            self.scope,
            codes,
        )
        .await
        .map_err(|_| Error::Internal)
    }

    async fn can(&self, db: &Db, capability: &str) -> Result<bool> {
        let client = db.get().await?;
        Ok(bilibi_authz::decide(&**client, self.scope, capability)
            .await?
            .allowed)
    }

    async fn can_in(&self, db: &Db, company_id: Option<i64>, capability: &str) -> Result<bool> {
        let Some(company_id) = company_id.filter(|id| *id > 0) else {
            return Ok(false);
        };
        let client = db.get().await?;
        match bilibi_company::authorize_work_target(&**client, self.scope, company_id, capability)
            .await
        {
            Ok(_) => Ok(true),
            Err(Error::Forbidden | Error::NotFound | Error::Invalid) => Ok(false),
            Err(error) => Err(error),
        }
    }

    async fn can_view(&self, db: &bilibi_database::Db) -> Result<bool> {
        self.can(db, CONFIGURATION_VIEW).await
    }

    async fn can_manage(&self, db: &bilibi_database::Db) -> Result<bool> {
        self.can(db, CONFIGURATION_MANAGE).await
    }

    /// May type a cost, settle one, or close a period.
    async fn can_enter_costs(&self, db: &bilibi_database::Db) -> Result<bool> {
        self.can(db, crate::contributions::VALUATION_MANAGE).await
    }
}

/// The page write and the agent write. The contract rechecks the capability
/// inside the owner transaction; a lapsed session or a required step-up
/// leaves the page so the host can send the person back.
async fn submit(
    ctx: &Ctx<'_>,
    db: &mut Db,
    credential: &str,
    event: &str,
    contract: &'static str,
    input: &Value,
) -> Result<std::result::Result<Value, String>> {
    let call = Call {
        scope: ctx.scope,
        credential,
        service: SERVICE,
        event,
        contract,
    };
    match ctx.pages.contracts.submit(db, &call, input.clone()).await {
        Ok(value) => Ok(Ok(value)),
        Err(bilibi_agent_api::Error::Backend(Error::Unauthorized)) => Err(Error::Unauthorized),
        Err(bilibi_agent_api::Error::Backend(error @ Error::StepUpRequired { .. })) => Err(error),
        Err(
            bilibi_agent_api::Error::Forbidden | bilibi_agent_api::Error::Backend(Error::Forbidden),
        ) => Ok(Err(bilibi_ui::forbidden("do that"))),
        Err(bilibi_agent_api::Error::Backend(Error::Conflict)) => {
            Ok(Err(bilibi_ui::stale_record().into()))
        }
        Err(bilibi_agent_api::Error::InvalidInput(fields)) => {
            let message = fields
                .into_values()
                .flatten()
                .collect::<Vec<_>>()
                .join("; ");
            Ok(Err(if message.is_empty() {
                "Invalid input".into()
            } else {
                message
            }))
        }
        Err(error) => Ok(Err(error.to_string())),
    }
}

/// The page's alert line and its flash message.
#[derive(Default)]
struct Notice {
    error: Option<String>,
    flash: Option<(StatusKind, String)>,
}

impl Notice {
    /// A completed write: the flash, and no alert line left over.
    fn saved(&mut self, message: &str) {
        self.error = None;
        self.flash = Some((StatusKind::Success, message.to_owned()));
    }

    fn say(&mut self, message: &str) {
        self.error = Some(message.to_owned());
    }

    fn denied(&mut self, what: &str) {
        self.say(&bilibi_ui::forbidden(what));
    }

    /// A refused facade call becomes the alert line; only a lapsed session
    /// ends the page.
    fn refused(&mut self, error: &InventoryError) -> Result<()> {
        match error {
            InventoryError::Access(Error::Unauthorized) => return Err(Error::Unauthorized),
            InventoryError::Access(Error::Forbidden) => self.denied("do that"),
            InventoryError::Access(Error::Conflict) => self.say(bilibi_ui::stale_record()),
            _ => self.error = Some(error.to_string()),
        }
        Ok(())
    }

    /// The facade's answer, or `None` after recording its refusal.
    fn take<T>(&mut self, result: std::result::Result<T, InventoryError>) -> Result<Option<T>> {
        match result {
            Ok(value) => Ok(Some(value)),
            Err(error) => self.refused(&error).map(|()| None),
        }
    }

    fn flash_map(&self) -> FlashMap<'_> {
        let mut flash = FlashMap::default();
        if let Some((kind, message)) = &self.flash {
            match kind {
                StatusKind::Success => flash.success = message,
                StatusKind::Error => flash.error = message,
                StatusKind::Warning => flash.warning = message,
                StatusKind::Info => flash.info = message,
            }
        }
        flash
    }
}

/// Which record an editor is open on.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Edit {
    #[default]
    Closed,
    New,
    Record(i64),
}

impl Edit {
    fn is_new(self) -> bool {
        self == Self::New
    }
}

fn render(fragment: impl Template) -> Result<Html> {
    Html::render(&fragment).map_err(|_| Error::Internal)
}

fn text(value: &str) -> Html {
    Html::text(value)
}

fn event(value: &Value) -> Result<&str> {
    value
        .get("type")
        .and_then(Value::as_str)
        .ok_or(Error::Invalid)
}

/// A string field of the event, as Bilimbi's `phx-value-*`.
fn field<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

/// A record ID the event names; anything else is the page's "not found".
fn record_id(value: &Value) -> Option<i64> {
    params::positive_id(field(value, "id"))
}

fn buttons(buttons: Vec<Html>) -> Result<Html> {
    #[derive(Template)]
    #[template(path = "button_row.html")]
    struct Row {
        buttons: Vec<Html>,
    }
    render(Row { buttons })
}

/// A button that raises `event`, carrying a record's `id` when it has one.
fn action(id: &str, label: &str, event: &str, record: Option<i64>) -> Result<Html> {
    let value = record.map(|record| record.to_string()).unwrap_or_default();
    render(Button {
        id,
        button_type: "button",
        event,
        name: if record.is_some() { "id" } else { "" },
        value: &value,
        body: text(label),
        ..Button::default()
    })
}

fn primary(id: &str, label: &str, event: &str) -> Result<Html> {
    render(Button {
        variant: ButtonVariant::Primary,
        id,
        button_type: "button",
        event,
        body: text(label),
        ..Button::default()
    })
}

fn link(label: &str, href: &str) -> Result<Html> {
    render(Button {
        href,
        body: text(label),
        ..Button::default()
    })
}

/// The Edit and Retire buttons of an active row (a retired row has none).
fn row_actions(prefix: &str, id: i64) -> Result<Html> {
    buttons(vec![
        action(&format!("{prefix}-edit-{id}"), "Edit", "edit", Some(id))?,
        action(
            &format!("{prefix}-retire-{id}"),
            "Retire",
            "retire",
            Some(id),
        )?,
    ])
}

/// A form's Save and Cancel, and its controls, inside a titled card.
fn editor(card: &str, title: &str, form: &str, submit: &str, fields: Vec<Html>) -> Result<Html> {
    #[derive(Template)]
    #[template(path = "editor.html")]
    struct Form<'a> {
        id: &'a str,
        event: &'a str,
        fields: Vec<Html>,
        save: Html,
        cancel: Html,
    }
    let save = render(Button {
        variant: ButtonVariant::Primary,
        button_type: "submit",
        body: text("Save"),
        ..Button::default()
    })?;
    let cancel = action("", "Cancel", "cancel", None)?;
    let body = render(Form {
        id: form,
        event: submit,
        fields,
        save,
        cancel,
    })?;
    render(Card {
        id: card,
        title,
        class: "mt-5",
        body,
        ..Card::default()
    })
}

/// A list of rows in a flexible table inside a card with no padding of its own.
fn list(
    card: &str,
    table: &str,
    caption: &str,
    columns: &ListColumns,
    grid_event: &str,
    rows: Vec<FlexRow>,
    empty: EmptyState,
    actions: bool,
) -> Result<Html> {
    let none = rows.is_empty();
    let mut flex = FlexTable::new(table, columns.flex_columns(), rows);
    flex.event = grid_event;
    flex.zoom = columns.zoom;
    flex.suggestions = columns.flex_suggestions();
    flex.caption = caption;
    flex.framed = false;
    flex.actions = actions;
    if none {
        flex.empty = Some(TableEmpty::State(empty));
    }
    render(Card {
        id: card,
        inner_class: "p-0",
        class: "mt-5",
        body: render(flex)?,
        ..Card::default()
    })
}

/// A flex table's own `grid` event (column settings, row height).
fn grid(columns: &mut ListColumns, value: &Value) -> Result<()> {
    // No column of these lists sorts, so only the arrangement can change.
    let _: ColumnsOutcome = columns.handle(
        &params::string_values_checked(value, params::FIELD_LIMIT)
            .map_err(bilibi_database::Error::refused)?,
    );
    Ok(())
}

fn confirm(
    id: &str,
    consequence: &str,
    confirm: &str,
    working: &str,
    confirm_event: &'static str,
) -> Result<Html> {
    render(ConfirmDialog {
        id,
        consequence,
        detail: "",
        confirm,
        working,
        confirm_event,
        cancel_event: "cancel_retire",
    })
}

/// The page: flash, header, alert line and body, in Bilimbi's order.
fn layout(
    id: &str,
    variant: PageVariant,
    header: Header<'_>,
    error_id: &str,
    notice: &Notice,
    body: Html,
) -> Result<String> {
    #[derive(Template)]
    #[template(path = "error_line.html")]
    struct Line<'a> {
        id: &'a str,
        error: Option<&'a str>,
    }
    let mut content = render(header)?;
    content.push(&render(Line {
        id: error_id,
        error: notice.error.as_deref(),
    })?);
    content.push(&body);
    let mut html = render(FlashGroup {
        id: "flash-group",
        flash: notice.flash_map(),
    })?;
    html.push(&render(bilibi_ui::Page {
        id,
        variant,
        body: content,
        ..bilibi_ui::Page::default()
    })?);
    Ok(html.as_str().to_owned())
}

/// A mounted page.
enum Screen {
    Status(stock_status::Panel),
    Units(units::Units),
    MaterialTypes(material_types::MaterialTypes),
    Materials(materials::Materials),
    Conversions(conversions::Conversions),
    Valuation(Box<valuation::Valuation>),
    Closings(Box<closings::Closings>),
    Stock(Box<stock::Stock>),
    Movement(Box<movement::Movement>),
    Lots(Box<lots::Lots>),
    Lot(Box<lot::Lot>),
}

impl Screen {
    async fn open(
        pages: &Pages,
        db: &bilibi_database::Db,
        operation: &str,
        ctx: &Ctx<'_>,
        path: &std::collections::HashMap<String, String>,
        query: &std::collections::HashMap<String, String>,
        framed: bool,
    ) -> Result<Self> {
        let record = |name: &str| {
            bilibi_ui::params::positive_id(path.get(name).map(String::as_str))
                .ok_or(Error::NotFound)
        };
        Ok(match operation {
            "order-stock" | "delivery-stock" | "receipt-stock" | "receipt-warning"
            | "return-stock" => {
                use crate::stock_status::StockRecord;
                Self::Status(stock_status::Panel {
                    record: match operation {
                        "receipt-stock" | "receipt-warning" => StockRecord::Receipt,
                        "return-stock" => StockRecord::Return,
                        "delivery-stock" => StockRecord::Delivery,
                        _ => StockRecord::Order,
                    },
                    company: record("company_id")?,
                    id: record("id")?,
                    header: operation == "receipt-warning",
                    anchor: path.get("panel").cloned().ok_or(Error::NotFound)?,
                })
            }
            "units" => Self::Units(units::Units::open(db, ctx).await?),
            "material_types" => {
                Self::MaterialTypes(material_types::MaterialTypes::open(db, ctx).await?)
            }
            "materials" => Self::Materials(materials::Materials::open(db, ctx, query).await?),
            "conversions" => {
                Self::Conversions(conversions::Conversions::open(db, ctx, query).await?)
            }
            "valuation" => {
                Self::Valuation(Box::new(valuation::Valuation::open(db, ctx, query).await?))
            }
            "closings" => Self::Closings(Box::new(closings::Closings::open(db, ctx, query).await?)),
            "stock" => Self::Stock(Box::new(
                stock::Stock::open(pages, db, ctx, query, framed).await?,
            )),
            "movement" => Self::Movement(Box::new(
                movement::Movement::open(pages, db, ctx, record("id")?, framed).await?,
            )),
            "lots" => Self::Lots(Box::new(lots::Lots::open(db, ctx, query, framed).await?)),
            "lot" => Self::Lot(Box::new(
                lot::Lot::open(db, ctx, record("id")?, framed).await?,
            )),
            _ => return Err(Error::NotFound),
        })
    }

    fn document_title(&self) -> Option<String> {
        match self {
            Self::Movement(page) => Some(
                page.transaction
                    .as_ref()
                    .map(|transaction| format!("Movement #{}", transaction.id))
                    .unwrap_or_else(|| "Stock movement".into()),
            ),
            Self::Lot(page) => Some(page.document_title()),
            _ => None,
        }
    }

    async fn refresh(&mut self, db: &bilibi_database::Db, ctx: &Ctx<'_>) -> Result<()> {
        match self {
            Self::Units(page) => page.load(db, ctx).await,
            Self::MaterialTypes(page) => page.load(db, ctx).await,
            Self::Materials(page) => page.load(db, ctx).await,
            Self::Conversions(page) => page.refresh(db, ctx).await,
            Self::Valuation(page) => page.load(db, ctx).await,
            Self::Closings(page) => page.load(db, ctx).await,
            Self::Status(_) => Ok(()),
            Self::Stock(page) => page.load(db, ctx).await,
            Self::Movement(page) => page.load(db, ctx).await,
            Self::Lots(page) => page.load(db, ctx).await,
            Self::Lot(page) => page.load(db, ctx).await,
        }
    }

    async fn params(
        &mut self,
        db: &bilibi_database::Db,
        ctx: &Ctx<'_>,
        query: &std::collections::HashMap<String, String>,
    ) -> Result<()> {
        match self {
            Self::Valuation(page) => page.apply_params(db, ctx, query).await,
            Self::Closings(page) => page.apply_params(db, ctx, query).await,
            Self::Stock(page) => page.apply_params(db, ctx, query).await,
            Self::Lots(page) => page.apply_params(db, ctx, query).await,
            Self::Materials(page) => page.apply_params(db, ctx, query).await,
            Self::Conversions(page) => page.apply_params(db, ctx, query).await,
            Self::Movement(_) | Self::Lot(_) => Ok(()),
            _ => Ok(()),
        }
    }

    /// Applies a reload the live event queued, inside the redraw context.
    async fn settle(&mut self, db: &bilibi_database::Db, ctx: &Ctx<'_>) -> Result<()> {
        match self {
            Self::Stock(page) => page.settle(db, ctx).await,
            _ => Ok(()),
        }
    }

    async fn event(
        &mut self,
        db: &mut bilibi_database::Db,
        ctx: &Ctx<'_>,
        credential: &str,
        value: &Value,
    ) -> Result<Option<(StatusKind, String)>> {
        match self {
            Self::Units(page) => page.event(db, ctx, credential, value).await,
            Self::MaterialTypes(page) => page.event(db, ctx, credential, value).await,
            Self::Materials(page) => page.event(db, ctx, credential, value).await,
            Self::Conversions(page) => page.event(db, ctx, credential, value).await,
            Self::Valuation(page) => page.event(db, ctx, credential, value).await,
            Self::Closings(page) => page.event(db, ctx, credential, value).await,
            Self::Status(panel) => return panel.retry(db, ctx, credential, value).await.map(Some),
            Self::Stock(page) => page.event(db, ctx, credential, value).await,
            Self::Movement(page) => page.event(db, ctx, credential, value).await,
            Self::Lots(page) => page.event(db, ctx, credential, value).await,
            Self::Lot(page) => page.event(db, ctx, credential, value).await,
        }?;
        Ok(None)
    }

    async fn render(&mut self, db: &bilibi_database::Db, ctx: &Ctx<'_>) -> Result<String> {
        match self {
            Self::Units(page) => page.render(db, ctx).await,
            Self::MaterialTypes(page) => page.render(db, ctx).await,
            Self::Materials(page) => page.render(db, ctx).await,
            Self::Conversions(page) => page.render(db, ctx).await,
            Self::Valuation(page) => page.render(db, ctx).await,
            Self::Closings(page) => page.render(db, ctx).await,
            Self::Status(panel) => panel.render(db, ctx).await,
            Self::Stock(page) => page.render(db, ctx).await,
            Self::Movement(page) => page.render(db, ctx).await,
            Self::Lots(page) => page.render(db, ctx).await,
            Self::Lot(page) => page.render(db, ctx).await,
        }
    }

    fn query(&self) -> std::collections::HashMap<String, String> {
        match self {
            Self::Valuation(page) => page.query(),
            Self::Closings(page) => page.query(),
            Self::Stock(page) => page.query(),
            Self::Lots(page) => page.query(),
            Self::Materials(page) => page.query(),
            Self::Conversions(page) => page.query(),
            _ => std::collections::HashMap::new(),
        }
    }
}

struct Mounted {
    pages: Pages,
    screen: Screen,
}

impl LiveState<Scope, Error> for Mounted {
    fn subscriptions(&mut self) -> Vec<bilibi_ui::page::Subscription> {
        match &self.screen {
            Screen::Status(panel) if panel.record.purchase() => (),
            Screen::Stock(_) => (),
            _ => return Vec::new(),
        }
        vec![bilibi_ui::page::Subscription {
            receiver: self.pages.inventory.receipt_updates.subscribe(),
        }]
    }

    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            let ctx = Ctx::new(&self.pages, request.scope);
            if ctx.desk.is_none() && !matches!(self.screen, Screen::Status(_)) {
                return Err(Error::Unauthorized);
            }
            let mut notice = None;
            match request.input {
                LiveInput::Refresh => self.screen.refresh(request.db, &ctx).await?,
                LiveInput::Params(query) => self.screen.params(request.db, &ctx, query).await?,
                LiveInput::Event(value) => {
                    notice = self
                        .screen
                        .event(request.db, &ctx, request.credential, value)
                        .await?;
                }
            }
            // The Stock page draws after its event inside one redraw, so
            // nothing asked before a write answers here: the event itself ran
            // outside this page-load context.
            let html = if matches!(self.screen, Screen::Stock(_)) {
                bilibi_database::page_load::redraw(async {
                    self.screen.settle(request.db, &ctx).await?;
                    self.screen.render(request.db, &ctx).await
                })
                .await?
            } else {
                self.screen.render(request.db, &ctx).await?
            };
            Ok(LiveBody {
                html,
                query: self.screen.query(),
                notice,
                ..LiveBody::default()
            })
        })
    }
}

impl Page<Scope, Error> for Pages {
    fn title(&self, operation: &str) -> Option<&'static str> {
        Some(match operation {
            "units" => "Units",
            "material_types" => "Material types",
            "materials" => "Materials",
            "conversions" => "Conversions",
            "valuation" => "Inventory valuation",
            "closings" => "Period closings",
            "stock" | "order-stock" | "delivery-stock" | "receipt-stock" | "receipt-warning"
            | "return-stock" => "Stock",
            "movement" => "Stock movement",
            "lots" => "Lots",
            "lot" => "Lot or unit",
            _ => return None,
        })
    }

    fn description(&self, operation: &str) -> Option<&'static str> {
        Some(match operation {
            "valuation" => valuation::DESCRIPTION,
            "closings" => closings::DESCRIPTION,
            "stock" => stock::DESCRIPTION,
            "movement" => movement::DESCRIPTION,
            "lots" => lots::DESCRIPTION,
            "lot" => lot::DESCRIPTION,
            _ => return None,
        })
    }

    fn render<'a>(&'a self, request: PageRequest<'a, Scope>) -> PageFuture<'a, Error> {
        Box::pin(async move {
            let scope = request.scope.ok_or(Error::Unauthorized)?;
            if self.title(request.operation).is_none() {
                return Err(Error::NotFound);
            }
            let ctx = Ctx::new(self, scope);
            if ctx.desk.is_none() && !on_another_record(request.operation) {
                return Err(Error::Unauthorized);
            }
            let mut screen = Screen::open(
                self,
                request.db,
                request.operation,
                &ctx,
                request.path,
                request.query,
                request.framed,
            )
            .await?;
            let html = screen.render(request.db, &ctx).await?;
            Ok(PageBody {
                html,
                live: true,
                title: screen.document_title(),
            })
        })
    }

    fn mount<'a>(&'a self, request: PageRequest<'a, Scope>) -> MountFuture<'a, Scope, Error> {
        Box::pin(async move {
            let scope = request.scope.ok_or(Error::Unauthorized)?;
            if self.title(request.operation).is_none() {
                return Err(Error::NotFound);
            }
            let ctx = Ctx::new(self, scope);
            if ctx.desk.is_none() && !on_another_record(request.operation) {
                return Err(Error::Unauthorized);
            }
            let screen = Screen::open(
                self,
                request.db,
                request.operation,
                &ctx,
                request.path,
                request.query,
                request.framed,
            )
            .await?;
            let state: Box<dyn LiveState<Scope, Error>> = Box::new(Mounted {
                pages: self.clone(),
                screen,
            });
            Ok(Some(state))
        })
    }
}

/// The stock panels drawn on another module's record, whose own page decides who
/// opens it. Every other operation is a page and needs a desk: without one a
/// person works in no company, so an empty list would be untrue. `Unauthorized`
/// makes the host say "No desk assigned yet" and who can assign one.
fn on_another_record(operation: &str) -> bool {
    matches!(
        operation,
        "order-stock" | "delivery-stock" | "receipt-stock" | "receipt-warning" | "return-stock"
    )
}

/// Which company the stock list is narrowed to. A missing query key
/// pre-selects the current desk. An explicit empty value lists every allowed
/// company. The result is never 0.
pub(super) fn pick_company(
    query_has_company: bool,
    raw: &str,
    current: Option<i64>,
    allowed: &[i64],
) -> Option<i64> {
    let allowed_id = |id: i64| id > 0 && allowed.contains(&id);
    if query_has_company {
        raw.parse().ok().filter(|id| allowed_id(*id))
    } else {
        current.filter(|id| allowed_id(*id))
    }
}
