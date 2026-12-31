//! `/factory/valuation` state, query parameters, data loading and live events
//! (`save_cost_basis` invokes `factory.inventory.cost_basis.record` via
//! `PageContracts`). Rendering lives in `valuation_view.rs`.
use super::{
    event, grid,
    valuation_shared::{contract_call, next_request_id, ModalErrors},
    Ctx, Notice,
};
use crate::{
    agent_valuation::COST_BASIS_CONTRACT, money::StockMoney, CostEntry, CostEntryFilter,
    CostEntryKind, MaterialValuation, MaterialValuationDetail,
};
use bilibi_database::{Db, Error, Result};
use bilibi_ui::{
    list_state::{InvalidPageSize, FILTERS_FORM},
    params, BuiltinColumn, ColumnType, Filter as ListFilter, ListColumns, ListSpec, ListState,
};
use serde_json::{Map, Value};
use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, LazyLock},
};

pub(super) const DESCRIPTION: &str = "";

pub(super) const PAGE_SIZES: [u64; 3] = [25, 50, 100];

pub(super) const COST_BASIS_FIELDS: &[(&str, &str, &str)] = &[
    ("unit_cost", "cost_basis_unit_cost", "Settled unit cost"),
    (
        "extended_cost",
        "cost_basis_extended_cost",
        "Settled total cost",
    ),
    (
        "evidence",
        "cost_basis_evidence",
        "Invoice or cost reference",
    ),
    (
        "reason",
        "cost_basis_reason",
        "Reason for closed-period revision",
    ),
];

static SPEC: LazyLock<Arc<ListSpec>> = LazyLock::new(|| {
    ListSpec {
        sortable: BTreeMap::new(),
        page_sizes: PAGE_SIZES.to_vec(),
        default_page_size: 25,
        page_size_param: "per_page".into(),
        invalid_page_size: InvalidPageSize::Default,
        filters: BTreeMap::from([
            (
                "tab".into(),
                ListFilter::one_of(&["balances", "ledger"], "balances"),
            ),
            ("as_of".into(), ListFilter::string("")),
            (
                "entry_kind".into(),
                ListFilter::one_of(
                    &[
                        "all",
                        "posting",
                        "cost_basis",
                        "revaluation",
                        "period_adjustment",
                        "landed_cost",
                    ],
                    "all",
                ),
            ),
            ("item".into(), ListFilter::string("")),
        ]),
        omit_blank: vec!["search".into(), "as_of".into(), "item".into()],
        omit_defaults: true,
        ..ListSpec::default()
    }
    .shared()
    .expect("valuation list spec")
});

#[derive(Clone, Debug)]
pub(super) struct CostBasisDraft {
    pub(super) request_id: String,
    pub(super) transaction_entry_id: i64,
    pub(super) sku: String,
    pub(super) native_quantity: String,
    pub(super) unit_code: String,
    pub(super) currency_code: String,
    pub(super) effective_date: String,
    pub(super) unit_cost: String,
    pub(super) extended_cost: String,
    pub(super) evidence: String,
    pub(super) reason: String,
    pub(super) errors: ModalErrors,
}

impl CostBasisDraft {
    fn from_entry(entry: &CostEntry) -> Self {
        Self {
            request_id: next_request_id("cost-basis"),
            transaction_entry_id: entry.transaction_entry_id,
            sku: entry.sku.clone(),
            native_quantity: entry.native_quantity.clone(),
            unit_code: entry.native_unit.code.clone(),
            currency_code: entry.currency_code.clone(),
            effective_date: entry.effective_date.clone(),
            unit_cost: String::new(),
            extended_cost: String::new(),
            evidence: String::new(),
            reason: String::new(),
            errors: ModalErrors::default(),
        }
    }
}

pub(super) struct Valuation {
    pub(super) notice: Notice,
    pub(super) list: ListState,
    pub(super) balance_columns: ListColumns,
    pub(super) location_columns: ListColumns,
    pub(super) detail_entry_columns: ListColumns,
    pub(super) ledger_columns: ListColumns,
    pub(super) valuations: Vec<MaterialValuation>,
    pub(super) detail: Option<MaterialValuationDetail>,
    pub(super) detail_entries: Vec<CostEntry>,
    pub(super) total_rows: u64,
    pub(super) ledger_entries: Vec<CostEntry>,
    pub(super) modal: Option<CostBasisDraft>,
    pub(super) money: StockMoney,
}

fn decimal_column(id: &str, label: &str) -> BuiltinColumn {
    let mut col = BuiltinColumn::new(id, label).right();
    col.kind = ColumnType::Decimal;
    col
}

fn date_column(id: &str, label: &str) -> BuiltinColumn {
    let mut col = BuiltinColumn::new(id, label);
    col.kind = ColumnType::Date;
    col
}

fn ledger_builtin_columns() -> Vec<BuiltinColumn> {
    vec![
        date_column("effective_date", "Effective date"),
        BuiltinColumn::new("sku", "SKU"),
        BuiltinColumn::new("location", "Location"),
        BuiltinColumn::new("entry_kind", "Entry kind"),
        BuiltinColumn::new("cost_source", "Cost source"),
        decimal_column("quantity", "Quantity"),
        decimal_column("unit_cost", "Unit cost"),
        decimal_column("extended_cost", "Extended cost"),
        BuiltinColumn::new("evidence", "Reference"),
    ]
}

impl Valuation {
    pub(super) async fn open(
        db: &Db,
        ctx: &Ctx<'_>,
        query: &HashMap<String, String>,
    ) -> Result<Self> {
        let mut page = Self {
            notice: Notice::default(),
            list: ListState::parse(query, SPEC.clone()).map_err(|_| Error::Internal)?,
            balance_columns: ListColumns::mount(
                "valuation-balances",
                vec![
                    BuiltinColumn::new("sku", "SKU"),
                    BuiltinColumn::new("title", "Material"),
                    decimal_column("on_hand", "On hand"),
                    decimal_column("unit_cost", "Unit cost"),
                    decimal_column("total_value", "Total value"),
                    date_column("last_movement", "Last movement"),
                    BuiltinColumn::new("status", "Status"),
                ],
            )
            .map_err(|_| Error::Internal)?,
            location_columns: ListColumns::mount(
                "valuation-locations",
                vec![
                    BuiltinColumn::new("code", "Location code"),
                    BuiltinColumn::new("name", "Location"),
                    decimal_column("on_hand", "On hand"),
                    decimal_column("total_value", "Total value"),
                ],
            )
            .map_err(|_| Error::Internal)?,
            detail_entry_columns: ListColumns::mount(
                "valuation-detail-entries",
                ledger_builtin_columns(),
            )
            .map_err(|_| Error::Internal)?,
            ledger_columns: ListColumns::mount("valuation-ledger", ledger_builtin_columns())
                .map_err(|_| Error::Internal)?,
            valuations: Vec::new(),
            detail: None,
            detail_entries: Vec::new(),
            total_rows: 0,
            ledger_entries: Vec::new(),
            modal: None,
            money: StockMoney::default(),
        };
        page.load(db, ctx).await?;
        Ok(page)
    }

    pub(super) fn query(&self) -> HashMap<String, String> {
        self.list.to_params()
    }

    pub(super) fn is_ledger_tab(&self) -> bool {
        self.list.filters.get("tab").map(String::as_str) == Some("ledger")
    }

    pub(super) fn as_of(&self) -> Option<&str> {
        self.list
            .filters
            .get("as_of")
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
    }

    fn selected_item_id(&self) -> Option<i64> {
        params::positive_id(self.list.filters.get("item").map(String::as_str))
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

    pub(super) async fn load(&mut self, db: &Db, ctx: &Ctx<'_>) -> Result<()> {
        self.valuations.clear();
        self.detail = None;
        self.detail_entries.clear();
        self.ledger_entries.clear();
        self.total_rows = 0;

        if !ctx.can(db, crate::contributions::VALUATION_VIEW).await? {
            self.notice.denied("view inventory valuation");
            return Ok(());
        }

        let inv = ctx.inventory();
        let page = Some((self.list.search.as_str(), self.list.offset() as i64));
        let limit = self.list.page_size as i64;
        if self.is_ledger_tab() {
            let entry_kind = self
                .list
                .filters
                .get("entry_kind")
                .and_then(|k| CostEntryKind::parse(k));
            let filter = CostEntryFilter {
                entry_kind,
                limit: Some(limit),
                ..CostEntryFilter::default()
            };
            let client = db.get().await?;
            if let Some((entries, total)) = self.notice.take(
                inv.list_entries_on(&**client, ctx.scope, ctx.company(), &filter, page)
                    .await,
            )? {
                self.ledger_entries = entries;
                self.total_rows = total;
            }
        } else {
            let as_of = self.as_of().map(str::to_owned);
            let result = {
                let client = db.get().await?;
                inv.list_valuations_on(
                    &**client,
                    ctx.scope,
                    ctx.company(),
                    as_of.as_deref(),
                    limit,
                    page,
                )
                .await
            };
            if let Some((rows, total)) = self.notice.take(result)? {
                self.valuations = rows;
                self.total_rows = total;
            }
            if let Some(item_id) = self.selected_item_id() {
                let loaded_detail = inv
                    .get_material_valuation(db, ctx.scope, ctx.company(), item_id, as_of.as_deref())
                    .await;
                if let Ok(detail) = loaded_detail {
                    let filter = CostEntryFilter {
                        item_id: Some(item_id),
                        to_date: as_of,
                        limit: Some(100),
                        ..CostEntryFilter::default()
                    };
                    if let Ok(entries) = inv
                        .list_cost_entries(db, ctx.scope, ctx.company(), &filter)
                        .await
                    {
                        self.detail_entries = entries;
                    }
                    self.detail = Some(detail);
                } else {
                    self.list.filters.insert("item".into(), String::new());
                }
            }
        }
        self.list
            .clamp_to_last_page(self.total_rows.div_ceil(self.list.page_size), true);
        let entries = self.ledger_entries.iter().chain(&self.detail_entries);
        let codes: Vec<String> = entries
            .map(|entry| &entry.currency_code)
            .chain(self.valuations.iter().map(|row| &row.currency_code))
            .chain(self.detail.iter().map(|d| &d.summary.currency_code))
            .cloned()
            .collect();
        self.money = ctx.money(db, codes).await?;
        Ok(())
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
            "grid" => grid(&mut self.balance_columns, value)?,
            "location_grid" => grid(&mut self.location_columns, value)?,
            "detail_entry_grid" => grid(&mut self.detail_entry_columns, value)?,
            "ledger_grid" => grid(&mut self.ledger_columns, value)?,
            "filters" => {
                let posted = params::form_values_checked(value, FILTERS_FORM, params::FIELD_LIMIT)
                    .map_err(Error::refused)?;
                self.list.apply_filters(&posted);
                self.notice.error = None;
                self.load(db, ctx).await?;
            }
            "clear_filters" => {
                self.list.apply_filters(&HashMap::from([
                    ("search".into(), String::new()),
                    ("as_of".into(), String::new()),
                    ("entry_kind".into(), "all".into()),
                ]));
                self.notice.error = None;
                self.load(db, ctx).await?;
            }
            "page" => {
                self.list
                    .put_page(value.get("page").and_then(Value::as_str));
                self.load(db, ctx).await?;
            }
            "inspect_material" => {
                if let Some(id) = params::positive_id(value.get("id").and_then(Value::as_str)) {
                    self.list.filters.insert("item".into(), id.to_string());
                    self.load(db, ctx).await?;
                }
            }
            "close_material" => {
                self.list.filters.insert("item".into(), String::new());
                self.detail = None;
                self.detail_entries.clear();
            }
            "cancel_cost_basis" => {
                self.modal = None;
            }
            "open_cost_basis" => {
                if !ctx.can_enter_costs(db).await? {
                    self.notice.denied("settle cost basis");
                    return Ok(());
                }
                let Some(entry_id) = params::positive_id(value.get("id").and_then(Value::as_str))
                else {
                    self.notice.say("Stock entry not found.");
                    return Ok(());
                };
                let found = self
                    .detail_entries
                    .iter()
                    .chain(self.ledger_entries.iter())
                    .find(|e| {
                        e.transaction_entry_id == entry_id && e.entry_kind == CostEntryKind::Posting
                    })
                    .cloned();
                match found {
                    Some(entry) => self.modal = Some(CostBasisDraft::from_entry(&entry)),
                    None => self.notice.say("Stock entry not found."),
                }
            }
            "save_cost_basis" => {
                self.save_cost_basis(db, ctx, credential, value).await?;
            }
            _ => return Err(Error::Invalid),
        }
        Ok(())
    }

    async fn save_cost_basis(
        &mut self,
        db: &mut Db,
        ctx: &Ctx<'_>,
        credential: &str,
        value: &Value,
    ) -> Result<()> {
        if !ctx.can_enter_costs(db).await? {
            self.modal = None;
            self.notice.denied("settle cost basis");
            return Ok(());
        }
        let posted =
            params::form_values_checked(value, "cost_basis", 10_000).map_err(Error::refused)?;
        let Some(mut draft) = self.modal.take() else {
            return Ok(());
        };
        if let Some(v) = posted.get("unit_cost") {
            draft.unit_cost = v.clone();
        }
        if let Some(v) = posted.get("extended_cost") {
            draft.extended_cost = v.clone();
        }
        if let Some(v) = posted.get("evidence") {
            draft.evidence = v.clone();
        }
        if let Some(v) = posted.get("reason") {
            draft.reason = v.clone();
        }

        let mut payload = Map::new();
        payload.insert("company_id".into(), Value::from(ctx.company()));
        payload.insert("request_id".into(), Value::from(draft.request_id.clone()));
        payload.insert(
            "transaction_entry_id".into(),
            Value::from(draft.transaction_entry_id),
        );
        payload.insert("evidence".into(), Value::from(draft.evidence.trim()));
        if let Some(unit_cost) = params::blank_to_none(Some(&draft.unit_cost)) {
            payload.insert("unit_cost".into(), Value::from(unit_cost));
        }
        if let Some(extended_cost) = params::blank_to_none(Some(&draft.extended_cost)) {
            payload.insert("extended_cost".into(), Value::from(extended_cost));
        }
        if let Some(reason) = params::blank_to_none(Some(&draft.reason)) {
            payload.insert("reason".into(), Value::from(reason));
        }

        let call = contract_call(
            ctx.scope,
            credential,
            "save_cost_basis",
            COST_BASIS_CONTRACT,
        );
        match ctx
            .pages
            .contracts
            .submit(db, &call, Value::Object(payload))
            .await
        {
            Ok(_) => {
                self.notice.saved("Cost basis recorded.");
                self.load(db, ctx).await?;
            }
            Err(error) => {
                draft.errors = ModalErrors::from_contract_error(
                    error,
                    COST_BASIS_FIELDS,
                    "settle cost basis",
                )?;
                self.modal = Some(draft);
            }
        }
        Ok(())
    }
}
