//! Selection and capture intents of Bilimbi `FloorLive`; SQL stays in facades.
use super::{order_shared as os, shared as s, Pages};
use crate::{contributions as caps, Execution, Order, OrderListFilter, RunYield};
use bilibi_database::{Db, Error, Result};
use bilibi_datetime::DisplayContext;
use bilibi_factory_inventory::Location;
use bilibi_tenancy::Scope;
use bilibi_ui::{BuiltinColumn, ListColumns, ListSpec, ListState};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock};

pub(super) const PAGE_SIZES: [u64; 3] = [25, 50, 100];
static SPEC: LazyLock<Arc<ListSpec>> = LazyLock::new(|| {
    ListSpec {
        page_sizes: PAGE_SIZES.to_vec(),
        omit_defaults: true,
        omit_blank: vec!["search".into()],
        ..ListSpec::default()
    }
    .shared()
    .expect("shop floor order list spec")
});

pub(super) struct Line {
    pub(super) key: String,
    pub(super) source: i64,
    pub(super) bin: String,
    pub(super) label: String,
    pub(super) item: i64,
    pub(super) identity: Option<i64>,
    pub(super) location: Option<i64>,
    pub(super) quantity: String,
    pub(super) unit: String,
    pub(super) output: bool,
}
pub(super) struct Floor {
    pub(super) pages: Pages,
    pub(super) labour: super::labour::Labour,
    pub(super) list: ListState,
    pub(super) orders: Vec<Order>,
    pub(super) order_total: u64,
    pub(super) order: Option<Order>,
    pub(super) runs: Vec<Execution>,
    pub(super) run: Option<Execution>,
    pub(super) lines: Vec<Line>,
    pub(super) locations: Vec<Location>,
    pub(super) reasons: Vec<Value>,
    pub(super) types: Vec<Value>,
    pub(super) wastage: Vec<Value>,
    pub(super) measurements: Vec<Value>,
    pub(super) run_yield: Option<RunYield>,
    pub(super) waste_draft: HashMap<String, String>,
    pub(super) measure_draft: HashMap<String, String>,
    pub(super) correction: Option<Value>,
    pub(super) correction_draft: HashMap<String, String>,
    pub(super) measure_correction: Option<Value>,
    pub(super) measure_correction_draft: HashMap<String, String>,
    pub(super) waste_columns: ListColumns,
    pub(super) measure_columns: ListColumns,
    pub(super) allowed: HashSet<&'static str>,
    pub(super) display: DisplayContext,
    pub(super) error: Option<String>,
    pub(super) success: Option<String>,
}
impl Floor {
    pub(super) fn new(pages: &Pages) -> Result<Self> {
        let columns = |id, cols: Vec<(&str, &str)>| {
            ListColumns::mount(
                id,
                cols.into_iter()
                    .map(|(id, label)| BuiltinColumn::new(id, label))
                    .collect(),
            )
            .map_err(|_| Error::Internal)
        };
        Ok(Self {
            pages: pages.clone(),
            labour: super::labour::Labour::new()?,
            list: ListState::parse(&HashMap::new(), SPEC.clone()).map_err(|_| Error::Invalid)?,
            orders: vec![],
            order_total: 0,
            order: None,
            runs: vec![],
            run: None,
            lines: vec![],
            locations: vec![],
            reasons: vec![],
            types: vec![],
            wastage: vec![],
            measurements: vec![],
            run_yield: None,
            waste_draft: Self::waste_draft(),
            measure_draft: Self::measure_draft(),
            correction: None,
            correction_draft: HashMap::new(),
            measure_correction: None,
            measure_correction_draft: HashMap::new(),
            waste_columns: columns(
                "wastage-table",
                vec![
                    ("material", "Material"),
                    ("quantity", "Quantity"),
                    ("reason", "Reason"),
                    ("when", "When"),
                    ("note", "Note"),
                    ("corrected", "Corrected"),
                ],
            )?,
            measure_columns: columns(
                "measurements-table",
                vec![
                    ("measured", "Measured"),
                    ("output", "Output"),
                    ("value", "Value"),
                    ("limits", "Limits"),
                    ("check", "Check"),
                    ("when", "When"),
                    ("corrected", "Corrected"),
                ],
            )?,
            allowed: HashSet::new(),
            display: DisplayContext::anonymous(),
            error: None,
            success: None,
        })
    }
    fn waste_draft() -> HashMap<String, String> {
        s::draft(&[
            ("line", ""),
            ("location_id", ""),
            ("quantity", ""),
            ("observation", "measured"),
            ("reason_id", ""),
            ("note", ""),
        ])
    }
    fn measure_draft() -> HashMap<String, String> {
        s::draft(&[
            ("measurement_type_id", ""),
            ("identity_id", ""),
            ("value", ""),
            ("note", ""),
        ])
    }
    pub(super) fn query(&self) -> HashMap<String, String> {
        let mut q = self.list.to_params();
        if let Some(o) = &self.order {
            q.insert("order".into(), o.id.to_string());
        }
        if let Some(r) = &self.run {
            q.insert("run".into(), r.id.to_string());
        }
        q
    }
    pub(super) async fn select(
        &mut self,
        db: &bilibi_database::Db,
        scope: &Scope,
        q: &HashMap<String, String>,
    ) -> Result<()> {
        self.list = ListState::parse(q, SPEC.clone()).map_err(|_| Error::Invalid)?;
        self.error = None;
        self.success = None;
        self.correction = None;
        self.measure_correction = None;
        self.order = None;
        self.run = None;
        self.labour.reset_drafts();
        self.runs.clear();
        self.clear_run();
        let companies = s::companies(db, scope, caps::FLOOR_VIEW).await?;
        let Some(company) = s::one_company(scope, &companies) else {
            if !companies.is_empty() {
                // TODO(copy): several reachable companies and no desk.
                self.error = Some("Choose a company first.".into());
            }
            return Ok(());
        };
        if let Some(order) = bilibi_ui::params::positive_id(q.get("order").map(String::as_str)) {
            match self
                .pages
                .execution
                .get_order(db, scope, company, order)
                .await
            {
                Ok(order) => self.order = Some(order),
                Err(e) => self.error = Some(e.to_string()),
            }
        }
        let run = bilibi_ui::params::positive_id(q.get("run").map(String::as_str));
        self.load_selected(db, scope, run).await?;
        self.waste_draft = Self::waste_draft();
        self.measure_draft = Self::measure_draft();
        Ok(())
    }
    fn clear_run(&mut self) {
        self.lines.clear();
        self.locations.clear();
        self.reasons.clear();
        self.types.clear();
        self.wastage.clear();
        self.measurements.clear();
        self.run_yield = None;
    }
    pub(super) async fn load(&mut self, db: &Db, scope: &Scope) -> Result<()> {
        self.load_selected(db, scope, None).await
    }
    async fn load_selected(&mut self, db: &Db, scope: &Scope, run: Option<i64>) -> Result<()> {
        self.allowed.clear();
        for cap in [
            caps::WASTAGE_RECORD,
            caps::WASTAGE_CORRECT,
            caps::MEASUREMENT_RECORD,
            caps::MEASUREMENT_CORRECT,
            caps::LABOUR_RECORD,
            caps::LABOUR_MANAGE,
            caps::FAULT_RECORD,
            caps::ENTER_COSTS,
        ] {
            if s::can(db, scope, cap).await? {
                self.allowed.insert(cap);
            }
        }
        let companies = s::companies(db, scope, caps::FLOOR_VIEW).await?;
        let Some(company) = s::one_company(scope, &companies) else {
            self.orders.clear();
            self.order_total = 0;
            self.runs.clear();
            self.order = None;
            self.run = None;
            self.clear_run();
            if !companies.is_empty() {
                // TODO(copy): several reachable companies and no desk.
                self.error = Some("Choose a company first.".into());
            }
            return Ok(());
        };
        {
            let c = db.get().await?;
            let locale = self.pages.locales.resolve(&**c, scope, None).await?.locale;
            self.display = self
                .pages
                .display
                .display(&**c, scope, scope.current_company(), locale)
                .await?;
        }
        if self.order.is_none() {
            let search = {
                let text = self.list.search.trim();
                (!text.is_empty()).then(|| text.to_owned())
            };
            let mut filter = OrderListFilter {
                search,
                limit: Some(self.list.page_size as i64),
                offset: self.list.offset() as i64,
                ..OrderListFilter::default()
            };
            match self
                .pages
                .execution
                .list_orders_filtered(db, scope, &[company], &filter)
                .await
            {
                Ok(page) => {
                    self.order_total = page.total.max(0) as u64;
                    let pages = self.order_total.div_ceil(self.list.page_size.max(1));
                    if self.list.clamp_to_last_page(pages, true)
                        && self.list.offset() as i64 != filter.offset
                    {
                        filter.offset = self.list.offset() as i64;
                        match self
                            .pages
                            .execution
                            .list_orders_filtered(db, scope, &[company], &filter)
                            .await
                        {
                            Ok(page) => self.orders = page.orders,
                            Err(e) => {
                                self.orders.clear();
                                self.order_total = 0;
                                self.error = Some(e.to_string());
                            }
                        }
                    } else {
                        self.orders = page.orders;
                    }
                }
                Err(e) => {
                    self.orders.clear();
                    self.order_total = 0;
                    self.error = Some(e.to_string());
                }
            }
        } else {
            self.orders.clear();
            self.order_total = 0;
        }
        if let Some(order) = &self.order {
            match self
                .pages
                .execution
                .list_executions(db, scope, company, order.id, None)
                .await
            {
                Ok(v) => self.runs = v,
                Err(e) => {
                    self.runs.clear();
                    self.run = None;
                    self.clear_run();
                    self.error = Some(e.to_string());
                }
            }
        }
        if let Some(selected) = run {
            self.run = self.runs.iter().find(|r| r.id == selected).cloned();
        } else if let Some(current) = &self.run {
            self.run = self.runs.iter().find(|r| r.id == current.id).cloned();
        }
        self.load_labour(db, scope, company).await?;
        self.load_run(db, scope, company).await
    }
    async fn load_run(
        &mut self,
        db: &bilibi_database::Db,
        scope: &Scope,
        company: i64,
    ) -> Result<()> {
        let Some(run) = self.run.clone() else {
            return Ok(());
        };
        let result = self.read_run(db, scope, company, &run).await;
        if let Err(e) = result {
            self.clear_run();
            self.error = Some(e.to_string());
        }
        self.waste_columns
            .load(&self.wastage, |v| v["id"].to_string());
        self.measure_columns
            .load(&self.measurements, |v| v["id"].to_string());
        Ok(())
    }
    async fn read_run(
        &mut self,
        db: &bilibi_database::Db,
        scope: &Scope,
        company: i64,
        run: &Execution,
    ) -> std::result::Result<(), crate::Error> {
        let id = run.id;
        let inv = &self.pages.inventory;
        let entries = self
            .pages
            .execution
            .run_sources(db, scope, company, run.inventory_transaction_id)
            .await?;
        let mut item_ids = Vec::new();
        let mut identity_ids = Vec::new();
        let mut unit_ids = Vec::new();
        for (e, _) in &entries {
            if e.item_id.is_some() && e.location_id.is_some() {
                if let Some(item) = e.item_id {
                    item_ids.push(item);
                }
                if let Some(identity) = e.identity_id {
                    identity_ids.push(identity);
                }
                unit_ids.push(e.native_unit_id);
            }
        }
        for ids in [&mut item_ids, &mut identity_ids, &mut unit_ids] {
            ids.sort_unstable();
            ids.dedup();
        }
        let items: HashMap<_, _> = if item_ids.is_empty() {
            HashMap::new()
        } else {
            inv.view_items_by_ids(db, scope, company, &item_ids)
                .await?
                .into_iter()
                .map(|item| (item.id, item))
                .collect()
        };
        let identities: HashMap<_, _> = if identity_ids.is_empty() {
            HashMap::new()
        } else {
            inv.list_identities_by_ids(db, scope, company, &identity_ids)
                .await?
                .into_iter()
                .map(|identity| (identity.id, identity))
                .collect()
        };
        let units: HashMap<_, _> = if unit_ids.is_empty() {
            HashMap::new()
        } else {
            inv.list_units_by_ids(db, scope, company, &unit_ids)
                .await?
                .into_iter()
                .map(|unit| (unit.id, unit))
                .collect()
        };
        let mut lines = vec![];
        self.locations = inv.list_locations(db, scope, company, Some(500)).await?;
        for (e, quantity) in entries {
            let (Some(item), Some(location)) = (e.item_id, e.location_id) else {
                continue;
            };
            let bin = match self.locations.iter().find(|l| l.id == location) {
                Some(l) => l.code.clone(),
                None => inv.get_location(db, scope, company, location).await?.code,
            };
            let item_row = items
                .get(&item)
                .ok_or(bilibi_factory_inventory::Error::ItemNotFound)?;
            let mut label = format!("{} · {}", item_row.sku, item_row.title);
            if let Some(identity) = e.identity_id {
                let identity = identities
                    .get(&identity)
                    .ok_or(bilibi_factory_inventory::Error::IdentityNotFound)?;
                label.push_str(&format!(" · {}", identity.code));
            }
            let unit = units
                .get(&e.native_unit_id)
                .ok_or(bilibi_factory_inventory::Error::UnitNotFound)?;
            lines.push(Line {
                key: e.id.to_string(),
                source: e.id,
                bin,
                label,
                item,
                identity: e.identity_id,
                location: e.location_id,
                quantity,
                unit: unit.code.clone(),
                output: !e.native_quantity.starts_with('-'),
            });
        }
        self.lines = lines;
        self.reasons = self
            .pages
            .execution
            .list_wastage_reasons(db, scope, company, None)
            .await?;
        self.wastage = self
            .pages
            .execution
            .list_wastage(db, scope, company, id)
            .await?;
        self.run_yield = Some(
            self.pages
                .execution
                .summarize_yield(db, scope, company, run.clone(), None, None)
                .await?,
        );
        self.types = self
            .pages
            .execution
            .list_measurement_types(db, scope, company, None)
            .await?;
        self.measurements = self
            .pages
            .execution
            .list_measurements(db, scope, company, id)
            .await?;
        Ok(())
    }
    pub(super) async fn event(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        p: &Value,
    ) -> Result<()> {
        self.success = None;
        // Shared flashes emit this on dismissal, including the success timer.
        if s::text(p, "type") == "clear-flash" {
            return Ok(());
        }
        if self.labour_event(db, scope, credential, p).await? {
            return Ok(());
        }
        let kind = s::text(p, "type");
        match kind {
            "wastage_grid" => {
                let _ = self.waste_columns.handle(
                    &bilibi_ui::params::string_values_checked(p, bilibi_ui::params::FIELD_LIMIT)
                        .map_err(bilibi_database::Error::refused)?,
                );
                return Ok(());
            }
            "measurement_grid" => {
                let _ = self.measure_columns.handle(
                    &bilibi_ui::params::string_values_checked(p, bilibi_ui::params::FIELD_LIMIT)
                        .map_err(bilibi_database::Error::refused)?,
                );
                return Ok(());
            }
            "filters" => {
                let values = s::form(p, "filters")?;
                self.list.apply_filters(&values);
                let q = self.query();
                return self.select(db, scope, &q).await;
            }
            "page" => {
                let page_str = p["page"]
                    .as_str()
                    .map(str::to_owned)
                    .or_else(|| p["page"].as_u64().map(|n| n.to_string()));
                self.list.put_page(page_str.as_deref());
                let q = self.query();
                return self.select(db, scope, &q).await;
            }
            "clear_filters" => {
                self.list.search.clear();
                self.list.page = 1;
                let q = self.query();
                return self.select(db, scope, &q).await;
            }
            "pick_order" | "pick_run" | "back_to_orders" | "back_to_runs" => {
                let mut q = self.query();
                match kind {
                    "pick_order" => {
                        q.remove("order");
                        q.remove("run");
                        if let Some(id) = s::id(p, "id") {
                            q.insert("order".into(), id.to_string());
                        }
                    }
                    "pick_run" => {
                        if let Some(id) = s::id(p, "id") {
                            q.insert("run".into(), id.to_string());
                        }
                    }
                    "back_to_orders" => {
                        q.remove("order");
                        q.remove("run");
                    }
                    _ => {
                        q.remove("run");
                    }
                }
                return self.select(db, scope, &q).await;
            }
            "cancel_correction" => {
                self.correction = None;
                return Ok(());
            }
            "cancel_measurement_correction" => {
                self.measure_correction = None;
                return Ok(());
            }
            _ => {}
        }
        let (cap, action) = match kind {
            "pick_reason" | "change_wastage" | "save_wastage" => {
                (caps::WASTAGE_RECORD, "record wastage")
            }
            "start_correction" | "save_wastage_correction" => {
                (caps::WASTAGE_CORRECT, "correct wastage")
            }
            "pick_measurement_type" | "change_measurement" | "save_measurement" => {
                (caps::MEASUREMENT_RECORD, "record measurements")
            }
            "start_measurement_correction" | "save_measurement_correction" => {
                (caps::MEASUREMENT_CORRECT, "correct measurements")
            }
            _ => return Err(Error::Invalid),
        };
        if !s::can(db, scope, cap).await? {
            self.error = Some(bilibi_ui::forbidden(action));
            return self.load(db, scope).await;
        }
        self.error = None;
        match kind {
            "pick_reason" => {
                self.waste_draft
                    .insert("reason_id".into(), s::text(p, "id").into());
            }
            "pick_measurement_type" => {
                self.measure_draft
                    .insert("measurement_type_id".into(), s::text(p, "id").into());
                self.measure_draft.insert("value".into(), String::new());
            }
            "change_wastage" => self.waste_draft.extend(s::form(p, "wastage")?),
            "change_measurement" => self.measure_draft.extend(s::form(p, "measurement")?),
            "start_correction" => {
                self.correction = self
                    .wastage
                    .iter()
                    .find(|v| s::id(v, "id") == s::id(p, "id") && v["corrected_by_id"].is_null())
                    .cloned();
                if let Some(row) = &self.correction {
                    self.correction_draft = s::draft(&[
                        ("quantity", s::text(row, "quantity")),
                        ("note", s::text(row, "note")),
                        ("correction_reason", ""),
                    ]);
                    self.correction_draft
                        .insert("reason_id".into(), row["reason_id"].to_string());
                } else {
                    self.error = Some("Wastage record not found.".into());
                }
            }
            "start_measurement_correction" => {
                self.measure_correction = self
                    .measurements
                    .iter()
                    .find(|v| s::id(v, "id") == s::id(p, "id") && v["corrected_by_id"].is_null())
                    .cloned();
                if let Some(row) = &self.measure_correction {
                    self.measure_correction_draft = s::draft(&[
                        ("value", s::text(row, "value")),
                        ("note", s::text(row, "note")),
                        ("correction_reason", ""),
                    ]);
                } else {
                    self.error = Some("Measurement not found.".into());
                }
            }
            _ => self.save(db, scope, credential, kind, p).await?,
        }
        Ok(())
    }
    async fn save(
        &mut self,
        db: &mut bilibi_database::Db,
        scope: &Scope,
        credential: &str,
        kind: &str,
        p: &Value,
    ) -> Result<()> {
        let companies = s::companies(db, scope, caps::FLOOR_VIEW).await?;
        let Some(company) = s::one_company(scope, &companies) else {
            self.error = Some(if companies.is_empty() {
                "Company not found".into()
            } else {
                // TODO(copy): several reachable companies and no desk.
                "Choose a company first.".into()
            });
            return Ok(());
        };
        let Some(run) = self.run.as_ref().map(|r| r.id) else {
            self.error = Some("Execution not found".into());
            return Ok(());
        };
        let (result, message) = match kind {
            "save_wastage" => {
                self.waste_draft.extend(s::form(p, "wastage")?);
                let d = &self.waste_draft;
                let Some(line) = self.lines.iter().find(|l| l.key == s::get(d, "line")) else {
                    self.error = Some("Choose the material that was scrapped.".into());
                    return Ok(());
                };
                let Some(reason) = bilibi_ui::params::positive_id(Some(s::get(d, "reason_id")))
                else {
                    self.error = Some("Choose a wastage reason.".into());
                    return Ok(());
                };
                let input = json!({"company_id":company,"execution_id":run,"request_id":s::get(d,"request_id"),"reason_id":reason,"item_id":line.item,"source_entry_id":line.source,"identity_id":line.identity,"location_id":bilibi_ui::params::positive_id(Some(s::get(d,"location_id"))).or(line.location),"quantity":s::get(d,"quantity"),"observation":s::get(d,"observation"),"note":s::get(d,"note")});
                (
                    os::submit_contract(
                        &self.pages.contracts,
                        db,
                        scope,
                        credential,
                        "save_wastage",
                        "factory.production_execution.wastage.record",
                        &input,
                    )
                    .await,
                    "Wastage recorded.",
                )
            }
            "save_wastage_correction" => {
                self.correction_draft.extend(s::form(p, "correction")?);
                let d = &self.correction_draft;
                let Some(id) = self.correction.as_ref().and_then(|v| s::id(v, "id")) else {
                    self.error = Some("Wastage record not found.".into());
                    return Ok(());
                };
                let input = json!({"company_id":company,"wastage_id":id,"request_id":s::get(d,"request_id"),"quantity":s::get(d,"quantity"),"extended_cost":s::get(d,"extended_cost"),"reason_id":bilibi_ui::params::positive_id(Some(s::get(d,"reason_id"))),"note":s::get(d,"note"),"correction_reason":s::get(d,"correction_reason")});
                (
                    os::submit_contract(
                        &self.pages.contracts,
                        db,
                        scope,
                        credential,
                        "save_wastage_correction",
                        "factory.production_execution.wastage.correct",
                        &input,
                    )
                    .await,
                    "Wastage corrected.",
                )
            }
            "save_measurement" => {
                self.measure_draft.extend(s::form(p, "measurement")?);
                let d = &self.measure_draft;
                let Some(ty) = self.types.iter().find(|t| {
                    t["id"].as_i64()
                        == bilibi_ui::params::positive_id(Some(s::get(d, "measurement_type_id")))
                }) else {
                    self.error = Some("Choose what was measured.".into());
                    return Ok(());
                };
                let input = json!({"company_id":company,"execution_id":run,"request_id":s::get(d,"request_id"),"measurement_type_id":ty["id"],"identity_id":bilibi_ui::params::positive_id(Some(s::get(d,"identity_id"))),"value":s::get(d,"value"),"note":s::get(d,"note")});
                (
                    os::submit_contract(
                        &self.pages.contracts,
                        db,
                        scope,
                        credential,
                        "save_measurement",
                        "factory.production_execution.measurement.record",
                        &input,
                    )
                    .await,
                    "Measurement recorded.",
                )
            }
            _ => {
                self.measure_correction_draft
                    .extend(s::form(p, "measurement_correction")?);
                let d = &self.measure_correction_draft;
                let Some(row) = &self.measure_correction else {
                    self.error = Some("Measurement not found.".into());
                    return Ok(());
                };
                let measurement_id = s::id(row, "id").ok_or(Error::Invalid)?;
                let input = json!({"company_id":company,"measurement_id":measurement_id,"request_id":s::get(d,"request_id"),"value":s::get(d,"value"),"note":s::get(d,"note"),"correction_reason":s::get(d,"correction_reason")});
                (
                    os::submit_contract(
                        &self.pages.contracts,
                        db,
                        scope,
                        credential,
                        "save_measurement_correction",
                        "factory.production_execution.measurement.correct",
                        &input,
                    )
                    .await,
                    "Measurement corrected.",
                )
            }
        };
        match result? {
            Ok(_) => {
                self.success = Some(message.into());
                self.correction = None;
                self.measure_correction = None;
                self.waste_draft = Self::waste_draft();
                self.measure_draft = Self::measure_draft();
                self.load(db, scope).await?;
            }
            Err(message) => self.error = Some(message),
        }
        Ok(())
    }
}
