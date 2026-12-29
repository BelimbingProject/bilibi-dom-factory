//! `/factory/faults`: the fault list, reporting one, and the Sensors and
//! Technicians tabs (`fault_setup`).
use super::{fault_setup::Setup, fault_shared as f, order_shared as os, shared as s, Pages};
use crate::{contributions as caps, Fault, FaultFilter, FaultStatus};
use bilibi_database::{Db, Error, Result};
use bilibi_datetime::DisplayContext;
use bilibi_factory_product_definition::Resource;
use bilibi_tenancy::Scope;
use bilibi_ui::{BuiltinColumn, Filter, ListColumns, ListSpec, ListState, StatusKind};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    sync::{Arc, LazyLock},
};

pub(super) const PAGE_SIZES: [u64; 3] = [25, 50, 100];
const CHOICES: i64 = 20;
static SPEC: LazyLock<Arc<ListSpec>> = LazyLock::new(|| {
    ListSpec {
        page_sizes: PAGE_SIZES.to_vec(),
        filters: [
            (
                "tab".into(),
                Filter::one_of(&["", "sensors", "technicians"], ""),
            ),
            ("status".into(), Filter::one_of(&["", "fixed", "all"], "")),
            ("mine".into(), Filter::one_of(&["", "1"], "")),
            // Which company the report, sensors and technicians are for.
            ("company".into(), Filter::string("")),
        ]
        .into(),
        omit_defaults: true,
        omit_blank: vec!["search".into()],
        ..ListSpec::default()
    }
    .shared()
    .expect("line faults list spec")
});

/// The report dialog while it is open.
#[derive(Default)]
pub(super) struct Report {
    pub(super) resource_id: String,
    pub(super) query: String,
    pub(super) description: String,
    request_id: String,
    pub(super) hits: Vec<Resource>,
    /// Where the reader may report, and the one this report is for.
    pub(super) companies: Vec<(i64, String)>,
    pub(super) company: Option<i64>,
    /// The chosen resource's open fault, so it is not reported twice.
    pub(super) already: Option<Fault>,
    pub(super) resource_error: Option<String>,
    pub(super) error: Option<String>,
}

pub(super) struct FaultsList {
    /// The companies the reader may see, and the one the setup tabs work in.
    pub(super) companies: Vec<(i64, String)>,
    pub(super) company: Option<i64>,
    pub(super) pages: Pages,
    pub(super) framed: bool,
    pub(super) list: ListState,
    pub(super) columns: ListColumns,
    pub(super) can_record: bool,
    pub(super) faults: Vec<Fault>,
    pub(super) total: u64,
    pub(super) people: HashMap<i64, String>,
    pub(super) resources: HashMap<i64, String>,
    pub(super) display: DisplayContext,
    pub(super) report: Option<Report>,
    return_to: Option<String>,
    pub(super) setup: Setup,
    pub(super) error: Option<String>,
    redirect: Option<String>,
    flash: Option<(StatusKind, String)>,
}

impl FaultsList {
    pub(super) fn new(
        pages: &Pages,
        query: &HashMap<String, String>,
        framed: bool,
    ) -> Result<Self> {
        // no table: faults come typed from the Production Execution facade, not as stored rows
        let columns = ListColumns::mount(
            "faults-table",
            vec![
                BuiltinColumn::new("company", "Company"),
                BuiltinColumn::new("resource", "Resource"),
                BuiltinColumn::new("problem", "What is wrong"),
                BuiltinColumn::new("status", "Status"),
                BuiltinColumn::new("technician", "Technician"),
                BuiltinColumn::new("reported_by", "Reported by"),
                BuiltinColumn::new("opened", "Since"),
            ],
        )
        .map_err(|_| Error::Internal)?;
        Ok(Self {
            companies: Vec::new(),
            company: None,
            pages: pages.clone(),
            framed,
            list: ListState::parse(query, SPEC.clone()).map_err(|_| Error::Invalid)?,
            columns,
            can_record: false,
            faults: Vec::new(),
            total: 0,
            people: HashMap::new(),
            resources: HashMap::new(),
            display: DisplayContext::anonymous(),
            report: query.contains_key("report").then(new_report),
            return_to: local_path(query.get("return_to")),
            setup: Setup::new()?,
            error: None,
            redirect: None,
            flash: None,
        })
    }

    pub(super) fn tab(&self) -> &str {
        self.list.filters.get("tab").map_or("", String::as_str)
    }

    pub(super) fn filter(&self, key: &str) -> &str {
        self.list.filters.get(key).map_or("", String::as_str)
    }

    pub(super) fn query(&self) -> HashMap<String, String> {
        self.list.to_params()
    }

    pub(super) fn take_outcome(&mut self) -> (Option<String>, Option<(StatusKind, String)>) {
        (self.redirect.take(), self.flash.take())
    }

    pub(super) async fn params(
        &mut self,
        db: &Db,
        scope: &Scope,
        query: &HashMap<String, String>,
    ) -> Result<()> {
        let previous_tab = self.tab().to_owned();
        self.list = ListState::parse(query, SPEC.clone()).map_err(|_| Error::Invalid)?;
        if self.tab() != previous_tab {
            self.setup.close();
            self.report = None;
        }
        self.return_to = local_path(query.get("return_to"));
        if query.contains_key("report") && self.report.is_none() {
            self.report = Some(new_report());
        }
        self.load(db, scope).await
    }

    pub(super) async fn load(&mut self, db: &Db, scope: &Scope) -> Result<()> {
        self.error = None;
        self.faults.clear();
        self.total = 0;
        self.can_record = s::can(db, scope, caps::FAULT_RECORD).await?;
        self.companies = named_companies(db, scope, caps::FLOOR_VIEW).await?;
        self.company = pick_company(scope, &self.companies, self.chosen_company());
        let companies: Vec<i64> = self.companies.iter().map(|(id, _)| *id).collect();
        self.display = f::display(&self.pages.display, &self.pages.locales, db, scope).await?;
        match self.tab() {
            "" => self.load_faults(db, scope, &companies).await?,
            tab => {
                let tab = tab.to_owned();
                self.setup
                    .load(
                        &self.pages,
                        db,
                        scope,
                        self.company,
                        &tab,
                        &self.list.search,
                        self.list.page,
                    )
                    .await?;
            }
        }
        if !self.can_record {
            self.report = None;
        }
        if let Some(report) = self.report.as_mut() {
            report.companies = named_companies(db, scope, caps::FAULT_RECORD).await?;
            report.company =
                pick_company(scope, &report.companies, report.company.or(self.company));
        }
        self.find_open_fault(db, scope).await?;
        if let Some(report) = self.report.as_mut() {
            match report.company {
                Some(company) => {
                    let selected: Vec<i64> = report.resource_id.parse().ok().into_iter().collect();
                    report.hits = self
                        .pages
                        .product_definition
                        .search_floor_resources(
                            db,
                            scope,
                            company,
                            &report.query,
                            &selected,
                            CHOICES,
                        )
                        .await
                        .map_err(definition_error)?;
                }
                None => report.error = Some(bilibi_ui::forbidden("report faults")),
            }
        }
        Ok(())
    }

    fn chosen_company(&self) -> Option<i64> {
        self.filter("company").parse().ok()
    }

    async fn find_open_fault(&mut self, db: &Db, scope: &Scope) -> Result<()> {
        let Some(report) = self.report.as_mut() else {
            return Ok(());
        };
        report.already = None;
        let (Some(company), Ok(resource)) = (report.company, report.resource_id.parse::<i64>())
        else {
            return Ok(());
        };
        let chosen = self
            .pages
            .product_definition
            .list_resources_by_ids(db, scope, company, &[resource])
            .await
            .map_err(definition_error)?;
        let Some(chosen) = chosen.first() else {
            return Ok(());
        };
        let filter = FaultFilter {
            status: FaultStatus::Open,
            mine: false,
            search: Some(chosen.code.clone()),
            limit: 100,
            offset: 0,
        };
        if let Ok(page) = os::refusal(
            self.pages
                .execution
                .list_faults(db, scope, &[company], &filter)
                .await,
        )? {
            report.already = page
                .faults
                .into_iter()
                .find(|fault| fault.resource_id == Some(resource));
        }
        Ok(())
    }

    async fn load_faults(&mut self, db: &Db, scope: &Scope, companies: &[i64]) -> Result<()> {
        if companies.is_empty() {
            return Ok(());
        }
        let filter = FaultFilter {
            status: FaultStatus::parse(self.filter("status")),
            mine: self.filter("mine") == "1",
            search: Some(self.list.search.clone()),
            limit: self.list.page_size as i64,
            offset: self.list.offset() as i64,
        };
        match os::refusal(
            self.pages
                .execution
                .list_faults(db, scope, companies, &filter)
                .await,
        )? {
            Ok(page) => {
                self.total = page.total.max(0) as u64;
                self.faults = page.faults;
                self.columns
                    .load(&self.faults, |fault| fault.id.to_string());
                let ids = self
                    .faults
                    .iter()
                    .flat_map(|fault| [fault.technician_user_id, fault.reported_by_user_id])
                    .flatten()
                    .collect();
                self.people = f::people(&self.pages.directory, db, scope, ids).await?;
                self.resources =
                    f::resources(&self.pages.product_definition, db, scope, &self.faults).await?;
            }
            Err(message) => self.error = Some(message),
        }
        Ok(())
    }

    pub(super) async fn event(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        payload: &Value,
    ) -> Result<()> {
        match s::text(payload, "type") {
            "clear-flash" => Ok(()),
            "grid" => {
                let values = bilibi_ui::params::string_values_checked(
                    payload,
                    bilibi_ui::params::FIELD_LIMIT,
                )
                .map_err(Error::refused)?;
                let _ = self.columns.handle(&values);
                Ok(())
            }
            "filters" => {
                let values = s::form(payload, "filters")?;
                // A dialog or picker belongs to the company it was opened in.
                self.setup.close();
                self.list.apply_filters(&values);
                self.load(db, scope).await
            }
            "page" => {
                let page = payload["page"]
                    .as_str()
                    .map(str::to_owned)
                    .or_else(|| payload["page"].as_u64().map(|n| n.to_string()));
                self.list.put_page(page.as_deref());
                self.load(db, scope).await
            }
            "open_report" => {
                self.return_to = None;
                self.report = Some(new_report());
                self.load(db, scope).await
            }
            "close_report" => {
                self.report = None;
                if let Some(path) = self.return_to.take() {
                    self.redirect = Some(path);
                }
                Ok(())
            }
            "change_report" => {
                self.put_report(payload)?;
                self.load(db, scope).await
            }
            "report_fault" => {
                self.put_report(payload)?;
                self.submit_report(db, scope, credential).await
            }
            _ => {
                let companies = named_companies(db, scope, caps::FLOOR_VIEW).await?;
                let company = pick_company(scope, &companies, self.chosen_company());
                self.flash = self
                    .setup
                    .event(&self.pages, db, scope, company, credential, payload)
                    .await?;
                self.load(db, scope).await
            }
        }
    }

    fn put_report(&mut self, payload: &Value) -> Result<()> {
        let values = s::form(payload, "fault")?;
        let Some(report) = self.report.as_mut() else {
            return Ok(());
        };
        report.error = None;
        report.resource_error = None;
        if let Some(company) = values.get("company_id").and_then(|id| id.parse().ok()) {
            if report.company != Some(company) {
                // Another company's resources: what was picked no longer applies.
                report.company = Some(company);
                report.resource_id.clear();
                report.query.clear();
                if let Some(description) = values.get("description") {
                    report.description = description.clone();
                }
                return Ok(());
            }
        }
        report.query = values.get("resource_query").cloned().unwrap_or_default();
        if let Some(resource) = values.get("resource_id") {
            report.resource_id = resource.clone();
        }
        if let Some(description) = values.get("description") {
            report.description = description.clone();
        }
        Ok(())
    }

    async fn submit_report(&mut self, db: &mut Db, scope: &Scope, credential: &str) -> Result<()> {
        let companies = named_companies(db, scope, caps::FAULT_RECORD).await?;
        let chosen = self.report.as_ref().and_then(|report| report.company);
        let Some(company) = pick_company(scope, &companies, chosen) else {
            if let Some(report) = self.report.as_mut() {
                report.error = Some(bilibi_ui::forbidden("report faults"));
            }
            return Ok(());
        };
        let Some(report) = self.report.as_mut() else {
            return Ok(());
        };
        let Ok(resource) = report.resource_id.parse::<i64>() else {
            report.resource_error = Some("Choose what has stopped.".into());
            return self.load(db, scope).await;
        };
        let input = json!({
            "company_id": company,
            "resource_id": resource,
            "description": report.description,
            "request_id": report.request_id,
        });
        match os::submit_contract(
            &self.pages.contracts,
            db,
            scope,
            credential,
            "report_fault",
            "factory.production_execution.fault.report",
            &input,
        )
        .await?
        {
            Ok(result) => {
                let record = &result["result"]["record"];
                let told = match record["technician_user_id"].as_i64() {
                    Some(user) if user == scope.user() => "It is yours to fix.".to_owned(),
                    Some(user) => {
                        let names = f::people(&self.pages.directory, db, scope, vec![user]).await?;
                        format!(
                            "{} has been alerted.",
                            names.get(&user).map_or("The technician", String::as_str)
                        )
                    }
                    None => "Nobody is assigned. Choose a technician here.".into(),
                };
                self.report = None;
                self.redirect = record["id"]
                    .as_i64()
                    .map(|id| format!("/factory/faults/{id}"));
                self.flash = Some((StatusKind::Success, format!("Fault reported. {told}")));
                Ok(())
            }
            Err(message) => {
                if let Some(report) = self.report.as_mut() {
                    report.error = Some(message);
                }
                self.load(db, scope).await
            }
        }
    }
}

async fn named_companies(db: &Db, scope: &Scope, capability: &str) -> Result<Vec<(i64, String)>> {
    let client = db.get().await?;
    Ok(
        bilibi_company::work_companies(&**client, scope, &[capability])
            .await?
            .into_iter()
            .map(|company| (company.id.get(), company.name))
            .filter(|(id, _)| *id > 0)
            .collect(),
    )
}

/// The company asked for, else the desk or the only one, else the first: a
/// person with several companies and no desk still sees one and can switch.
fn pick_company(scope: &Scope, companies: &[(i64, String)], chosen: Option<i64>) -> Option<i64> {
    let ids: Vec<i64> = companies.iter().map(|(id, _)| *id).collect();
    chosen
        .filter(|id| ids.contains(id))
        .or_else(|| s::one_company(scope, &ids))
        .or_else(|| ids.first().copied())
}

fn local_path(value: Option<&String>) -> Option<String> {
    value
        .filter(|path| path.starts_with('/') && !path.starts_with("//") && !path.contains('\\'))
        .cloned()
}

fn new_report() -> Report {
    Report {
        request_id: s::request(),
        ..Report::default()
    }
}

pub(super) fn definition_error(error: bilibi_factory_product_definition::Error) -> Error {
    match error {
        bilibi_factory_product_definition::Error::Access(error) => error,
        _ => Error::Internal,
    }
}
