//! Private work order travels with its saved routing or custom steps and the recorded plan.
use crate::{
    contributions::FLOOR_VIEW,
    orders,
    traveller::Traveller,
    traveller_layout::{ACCEPTED, CONTRACT, KEY},
    NewOrder, OrderKind, ProductionExecution,
};
use bilibi_artifacts::Artifacts;
use bilibi_branding::Branding;
use bilibi_database::{Error, Result};
use bilibi_datetime::{DisplayPolicy, Format, Mode, Precision};
use bilibi_locale::Locales;
use bilibi_module_registry::{
    contributions::{Access, Download as Route, DOWNLOADS},
    Contribution, Provenance,
};
use bilibi_party_ids::OrganisationId;
use bilibi_product::Products;
use bilibi_settings::{Settings, Target};
use bilibi_templates::{CompiledPrint, Origin, PrintFacts, PrintValue, Problem, Templates};
use bilibi_tenancy::{ReadClient, Scope};
use bilibi_ui::download::{Download, DownloadFuture, DownloadRequest, FileBody};
use std::sync::Arc;

pub(crate) const SERVICE: &str = "factory/production_execution.traveller_download";
const KIND: &str = "work-order-traveller";

pub(crate) struct TravellerDownload {
    pub(crate) production: Arc<ProductionExecution>,
    pub(crate) artifacts: Arc<Artifacts>,
    pub(crate) display: Arc<DisplayPolicy>,
    pub(crate) locales: Arc<Locales>,
}

pub(crate) struct TravellerLayouts {
    pub(crate) branding: Arc<Branding>,
    pub(crate) templates: Arc<Templates>,
    pub(crate) settings: Arc<Settings>,
    pub(crate) products: Arc<Products>,
}

struct AcceptedPrint {
    remaining_quantity: String,
    unit_code: String,
    live_from: String,
}

struct PrintOrder<'a> {
    code: &'a str,
    kind: OrderKind,
    item_label: &'a str,
    formula_version: Option<i32>,
    routing_version: Option<i32>,
    demand_ref: Option<&'a str>,
    acceptance: Option<AcceptedPrint>,
    accent: bilibi_ui::Accent,
}

impl TravellerLayouts {
    async fn resolve_item_label(
        &self,
        client: &(impl tokio_postgres::GenericClient + Sync),
        scope: &Scope,
        product_id: Option<i64>,
        description: Option<&str>,
    ) -> Result<String> {
        let desc = description.map(str::trim).filter(|text| !text.is_empty());
        if let Some(id) = product_id {
            match self.products.get(client, scope, id).await {
                Ok(product) => {
                    return Ok(match desc {
                        Some(extra) => format!("{} — {} ({extra})", product.code, product.name),
                        None => format!("{} — {}", product.code, product.name),
                    });
                }
                Err(Error::Forbidden | Error::NotFound) => {
                    return Ok(desc
                        .map(str::to_owned)
                        .unwrap_or_else(|| format!("Product #{id}")));
                }
                Err(error) => return Err(error),
            }
        }
        Ok(desc
            .map(str::to_owned)
            .unwrap_or_else(|| "Custom order".to_owned()))
    }

    pub(crate) async fn validate(
        &self,
        client: &(impl tokio_postgres::GenericClient + Sync),
        scope: &Scope,
        company: i64,
        new: &NewOrder,
        resolved_description: Option<&str>,
        resolved_demand: Option<&str>,
        plan: &Traveller,
    ) -> crate::Result<()> {
        let item_label = self
            .resolve_item_label(client, scope, new.product_id, resolved_description)
            .await?;
        let order = PrintOrder {
            code: &new.code,
            kind: new.kind,
            item_label: &item_label,
            formula_version: new.formula_version,
            routing_version: new.routing_version,
            demand_ref: resolved_demand,
            acceptance: None,
            accent: self.branding.accent(client).await?,
        };
        let limit = self.html_limit(client).await?;
        let invalid = || crate::Error::Invalid {
            field: "Traveller",
            message: "exceeds the print contract or contains invalid facts",
        };
        for default in CONTRACT.defaults {
            let layout = CONTRACT
                .compile(default.language, default.layout)
                .map_err(|_| invalid())?;
            let document =
                inline(&layout, &order, plan, default.language).map_err(|_| invalid())?;
            if document.html().len() > limit {
                return Err(invalid());
            }
        }
        let company = OrganisationId::new(company).map_err(|_| Error::Invalid)?;
        self.document(client, scope, company, &order, plan, limit)
            .await
            .map_err(|error| match error {
                Error::Invalid => invalid(),
                error => error.into(),
            })?;
        Ok(())
    }

    async fn html_limit(&self, client: &dyn ReadClient) -> Result<usize> {
        self.settings
            .get_global(client, "artifacts.max_bytes")
            .await?
            .as_u64()
            .and_then(|limit| usize::try_from(limit).ok())
            .filter(|limit| *limit > 0)
            .ok_or(Error::Invalid)
    }

    async fn document(
        &self,
        client: &dyn ReadClient,
        scope: &Scope,
        company: OrganisationId,
        order: &PrintOrder<'_>,
        plan: &Traveller,
        limit: usize,
    ) -> Result<bilibi_artifacts::InlineDocument> {
        let language = self
            .settings
            .get(
                client,
                scope,
                Target::Company(company),
                bilibi_templates::LANGUAGE,
            )
            .await?;
        let requested = language.value.as_str().unwrap_or("en");
        let selected = self
            .templates
            .resolve_print(client, scope, KEY, Some(company), requested, None)
            .await?;
        let contract = if order.acceptance.is_some() {
            &ACCEPTED
        } else {
            &CONTRACT
        };
        let layout = contract
            .compile(&selected.language, &selected.layout)
            .map_err(|_| Error::Invalid)?;
        match inline(&layout, order, plan, &selected.language) {
            Ok(document) if document.html().len() <= limit => return Ok(document),
            Err(problem) if problem.field != "layout" => return Err(Error::Invalid),
            _ => {}
        }
        if matches!(selected.origin, Origin::Packaged { .. }) {
            return Err(Error::Invalid);
        }
        let packaged = contract
            .packaged(requested, None)
            .map_err(|_| Error::Invalid)?;
        let layout = contract
            .compile(&packaged.language, &packaged.layout)
            .map_err(|_| Error::Invalid)?;
        let document =
            inline(&layout, order, plan, &packaged.language).map_err(|_| Error::Invalid)?;
        if document.html().len() > limit {
            return Err(Error::Invalid);
        }
        Ok(document)
    }
}

fn inline(
    layout: &CompiledPrint<'_>,
    order: &PrintOrder<'_>,
    plan: &Traveller,
    language: &str,
) -> std::result::Result<bilibi_artifacts::InlineDocument, Problem> {
    let malay = language.split('-').next() == Some("ms");
    let kind = match (malay, order.kind) {
        (false, OrderKind::Order) => "Production order",
        (false, OrderKind::Batch) => "Production batch",
        (true, OrderKind::Order) => "Pesanan pengeluaran",
        (true, OrderKind::Batch) => "Kelompok pengeluaran",
    };
    let rows: Vec<_> = plan
        .operations
        .iter()
        .map(|operation| {
            let mut row = vec![
                ("sequence", PrintValue::Integer(operation.sequence)),
                ("operation", PrintValue::Text(operation.code.as_str())),
            ];
            if let Some(text) = operation.instructions.as_deref() {
                row.push(("instructions", PrintValue::Text(text)));
            }
            row
        })
        .collect();
    let rows: Vec<PrintFacts<'_>> = rows.iter().map(|row| row.as_slice()).collect();
    let mut facts = vec![
        ("number", PrintValue::Text(order.code)),
        ("kind", PrintValue::Text(kind)),
        ("issuer", PrintValue::Text(&plan.issuer)),
        ("product", PrintValue::Text(order.item_label)),
    ];
    if let Some(formula) = order.formula_version {
        facts.push(("formula", PrintValue::Integer(i64::from(formula))));
    }
    if let Some(routing) = order.routing_version {
        facts.push(("routing", PrintValue::Integer(i64::from(routing))));
    }
    if !rows.is_empty() {
        facts.push(("operations", PrintValue::Rows(&rows)));
    }
    let quantity = if let Some(approval) = &order.acceptance {
        let from = if malay {
            "Kerja baharu mulai"
        } else {
            "New work from"
        };
        Some(format!(
            "{} {}\n{from} {}",
            approval.remaining_quantity, approval.unit_code, approval.live_from
        ))
    } else {
        plan.quantity
            .as_ref()
            .zip(plan.unit.as_ref())
            .map(|(quantity, unit)| format!("{quantity} {unit}"))
    };
    if let Some(quantity) = quantity.as_deref() {
        facts.push(("quantity", PrintValue::Text(quantity)));
    }
    if let Some(due) = plan.due_on.as_deref() {
        facts.push((
            "due_on",
            PrintValue::Date(due.parse().map_err(|_| Problem {
                field: "due_on".into(),
                message: "Invalid due date".into(),
            })?),
        ));
    }
    if let Some(demand) = order.demand_ref.filter(|text| !text.trim().is_empty()) {
        facts.push(("demand", PrintValue::Text(demand)));
    }
    layout.document(order.kind.name(), &facts, order.accent)
}

impl Download<Scope, Error> for TravellerDownload {
    fn serve<'a>(&'a self, request: DownloadRequest<'a, Scope>) -> DownloadFuture<'a, Error> {
        Box::pin(async move {
            if request.operation != KIND {
                return Err(Error::NotFound);
            }
            let scope = request.scope;
            let company = scope.current_company().ok_or(Error::Forbidden)?;
            let id = request
                .path
                .get("id")
                .and_then(|id| id.parse::<i64>().ok())
                .filter(|id| *id > 0)
                .ok_or(Error::NotFound)?;
            let client = self
                .production
                .read_client(request.db, scope, company.get())
                .await
                .map_err(download_error)?;
            let (order, plan) = orders::get_traveller(&**client, scope, company.get(), id)
                .await
                .map_err(download_error)?;
            let layouts = &self.production.traveller_layouts;
            let item_label = layouts
                .resolve_item_label(
                    &**client,
                    scope,
                    order.product_id,
                    order.description.as_deref(),
                )
                .await?;
            let accent = layouts.branding.accent(&**client).await?;
            let acceptance = match crate::order_acceptance::current(&**client, scope, &order)
                .await
                .map_err(download_error)?
            {
                Some(approval) => {
                    let locale = self.locales.resolve(&**client, scope, None).await?.locale;
                    let display = self
                        .display
                        .display(&**client, scope, Some(company), locale)
                        .await?;
                    let at = jiff::Timestamp::try_from(approval.live_from)
                        .map_err(|_| Error::Invalid)?;
                    let rendered = display.render(at, Format::DateTime, Precision::Minute);
                    let live_from = if display.mode == Mode::Utc {
                        rendered.utc
                    } else {
                        rendered.company
                    };
                    Some(AcceptedPrint {
                        remaining_quantity: crate::web::quantity(&approval.remaining_quantity),
                        unit_code: approval.unit_code,
                        live_from,
                    })
                }
                None => None,
            };
            let header = PrintOrder {
                code: &order.code,
                kind: order.kind,
                item_label: &item_label,
                formula_version: order.formula_version,
                routing_version: order.routing_version,
                demand_ref: order.demand_ref.as_deref(),
                acceptance,
                accent,
            };
            let limit = layouts.html_limit(&**client).await?;
            let document = layouts
                .document(&**client, scope, company, &header, &plan, limit)
                .await?;
            let pdf = self
                .artifacts
                .print_document(request.db, document)
                .await
                .map_err(artifact_error)?;
            Ok(FileBody::inline(
                pdf,
                "application/pdf",
                &format!("work-order-{id}.pdf"),
            ))
        })
    }
}

fn download_error(error: crate::Error) -> Error {
    match error {
        crate::Error::Access(error) => error,
        crate::Error::OrderNotFound => Error::NotFound,
        _ => Error::Internal,
    }
}

fn artifact_error(error: bilibi_artifacts::Error) -> Error {
    match error {
        bilibi_artifacts::Error::Database(error) => error,
        _ => Error::Internal,
    }
}

inventory::submit! { Contribution::new(DOWNLOADS, "factory/production_execution.traveller",
    Provenance { module:"factory/production_execution",source:file!(),line:line!() }, &Route {
        path:"/factory/orders/{id}/traveller.pdf",service:SERVICE,operation:KIND,access:Access::Capability(FLOOR_VIEW),
    }
) }
