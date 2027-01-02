//! Receiving exceptions tab state and contract submissions for `/factory/stock`.
use super::{
    event, field, grid,
    posting_catalog::{
        lookup_location_id, lookup_material_by_sku, lookup_material_lot_tracked, LocationChoices,
        MaterialChoices, UnitChoices,
    },
    record_id,
    valuation_shared::{contract_call, ModalErrors},
    Ctx, Notice,
};
use crate::{
    agent_receiving::{
        PURCHASE_RECEIPT_ACKNOWLEDGE, PURCHASE_RECEIPT_RETRY, RECEIVING_LOCATION_CONFIGURE,
    },
    PurchaseReceipt, PurchaseReceiptStatus,
};
use bilibi_database::{Db, Error, Result};
use bilibi_ui::{params, BuiltinColumn, ColumnType, ListColumns};
use serde_json::{json, Value};

pub(super) const RESOLVE_FIELDS: &[(&str, &str, &str)] = &[
    ("item_id", "resolve_item_id", "Material"),
    ("location_id", "resolve_location_id", "Location"),
    ("unit_id", "resolve_unit_id", "Unit"),
    ("lot_code", "resolve_lot_code", "Lot code"),
    ("unit_cost", "resolve_unit_cost", "Unit cost"),
];

pub(super) const ACKNOWLEDGE_FIELDS: &[(&str, &str, &str)] =
    &[("reason", "acknowledge_reason", "Reason")];

pub(super) const RECEIVING_LOCATION_FIELDS: &[(&str, &str, &str)] =
    &[("location_code", "receiving_location_code", "Location")];

#[derive(Clone, Debug)]
pub(super) struct ResolveForm {
    pub(super) id: i64,
    pub(super) receipt_number: i64,
    pub(super) line_number: i32,
    pub(super) order_number: i64,
    pub(super) description: String,
    pub(super) unit_code: String,
    pub(super) received_quantity: String,
    pub(super) exception_message: String,
    pub(super) item_id: String,
    pub(super) item_query: String,
    pub(super) location_id: String,
    pub(super) location_query: String,
    pub(super) unit_id: String,
    pub(super) unit_query: String,
    pub(super) lot_code: String,
    pub(super) unit_cost: String,
    pub(super) materials: MaterialChoices,
    pub(super) locations: LocationChoices,
    pub(super) units: UnitChoices,
    pub(super) errors: ModalErrors,
}

impl ResolveForm {
    async fn load_choices(
        &mut self,
        db: &Db,
        ctx: &Ctx<'_>,
        company_id: i64,
        notice: &mut Notice,
    ) -> Result<()> {
        let item_id = params::positive_id(Some(self.item_id.trim()));
        let location_id = params::positive_id(Some(self.location_id.trim()));
        let unit_id = params::positive_id(Some(self.unit_id.trim()));
        self.materials
            .load(db, ctx, company_id, &self.item_query, item_id, notice)
            .await?;
        self.locations
            .load_by_id(
                db,
                ctx,
                company_id,
                &self.location_query,
                location_id,
                notice,
            )
            .await?;
        self.units
            .load(db, ctx, company_id, &self.unit_query, unit_id, notice)
            .await
    }

    fn apply_form(&mut self, posted: &std::collections::HashMap<String, String>) {
        let set = |slot: &mut String, key: &str| {
            if let Some(value) = posted.get(key) {
                *slot = value.clone();
            }
        };
        set(&mut self.item_id, "item_id");
        set(&mut self.item_query, "item_query");
        set(&mut self.location_id, "location_id");
        set(&mut self.location_query, "location_query");
        set(&mut self.unit_id, "unit_id");
        set(&mut self.unit_query, "unit_query");
        set(&mut self.lot_code, "lot_code");
        set(&mut self.unit_cost, "unit_cost");
    }
}

#[derive(Clone, Debug)]
pub(super) struct AcknowledgeForm {
    pub(super) id: i64,
    pub(super) document: String,
    pub(super) reason: String,
    pub(super) errors: ModalErrors,
}

#[derive(Clone, Debug)]
pub(super) struct ReceivingLocationForm {
    pub(super) issue: bool,
    pub(super) location_code: String,
    pub(super) location_query: String,
    pub(super) locations: LocationChoices,
    pub(super) errors: ModalErrors,
}

pub(super) struct ReceivingExceptions {
    pub(super) columns: ListColumns,
    pub(super) rows: Vec<PurchaseReceipt>,
    pub(super) total: u64,
    pub(super) open_count: usize,
    pub(super) company_id: Option<i64>,
    pub(super) default_location: Option<String>,
    pub(super) resolve_modal: Option<ResolveForm>,
    pub(super) acknowledge_modal: Option<AcknowledgeForm>,
    pub(super) location_modal: Option<ReceivingLocationForm>,
}

impl ReceivingExceptions {
    pub(super) fn new() -> Result<Self> {
        let mut when = BuiltinColumn::new("when", "When");
        when.kind = ColumnType::Date;
        Ok(Self {
            columns: ListColumns::mount(
                "stock-receiving-exceptions",
                vec![
                    BuiltinColumn::new("receipt", "Document"),
                    when,
                    BuiltinColumn::new("item", "Item"),
                    BuiltinColumn::new("status", "Status"),
                    BuiltinColumn::new("detail", "Detail"),
                ],
            )
            .map_err(|_| Error::Internal)?,
            rows: Vec::new(),
            total: 0,
            open_count: 0,
            company_id: None,
            default_location: None,
            resolve_modal: None,
            acknowledge_modal: None,
            location_modal: None,
        })
    }

    pub(super) async fn load_counts(
        &mut self,
        db: &Db,
        ctx: &Ctx<'_>,
        company: Option<i64>,
    ) -> Result<()> {
        self.company_id = company;
        self.open_count = 0;
        self.default_location = None;
        let Some(company_id) = company else {
            return Ok(());
        };
        if let Ok(total) = ctx
            .inventory()
            .stock_receipts_count(db, ctx.scope, company_id, Some("exception"), "")
            .await
        {
            self.open_count = total as usize;
        }
        Ok(())
    }

    pub(super) async fn load(
        &mut self,
        db: &Db,
        ctx: &Ctx<'_>,
        notice: &mut Notice,
        company: Option<i64>,
        status_filter: &str,
        search: &str,
        page: u64,
        page_size: u64,
        counts: bool,
    ) -> Result<()> {
        self.company_id = company;
        self.rows.clear();
        self.total = 0;
        let Some(company_id) = company else {
            if counts {
                self.open_count = 0;
                self.default_location = None;
            }
            return Ok(());
        };
        if counts {
            self.open_count = 0;
            self.default_location = None;
            if let Ok(loc) = ctx
                .inventory()
                .receiving_location(db, ctx.scope, company_id)
                .await
            {
                self.default_location = loc;
            }
        }
        let status = match status_filter {
            "all" => None,
            "" => Some("exception"),
            other => Some(other),
        };
        let limit = page_size.max(1) as i64;
        let offset = ((page.saturating_sub(1)) * page_size.max(1)) as i64;
        let Some((rows, total)) = notice.take(
            ctx.inventory()
                .stock_receipts_page(db, ctx.scope, company_id, status, search, (limit, offset))
                .await,
        )?
        else {
            return Ok(());
        };
        self.total = total;
        self.rows = rows;
        if counts {
            if status == Some("exception") && search.trim().is_empty() {
                self.open_count = total as usize;
            } else if let Ok(count) = ctx
                .inventory()
                .stock_receipts_count(db, ctx.scope, company_id, Some("exception"), "")
                .await
            {
                self.open_count = count as usize;
            }
        }
        let _ = self.columns.load(&self.rows, |row| row.id.to_string());
        if let Some(modal) = self.resolve_modal.as_mut() {
            modal.load_choices(db, ctx, company_id, notice).await?;
        }
        if let Some(modal) = self.location_modal.as_mut() {
            modal
                .locations
                .load_by_code(
                    db,
                    ctx,
                    company_id,
                    &modal.location_query,
                    &modal.location_code,
                    notice,
                )
                .await?;
        }
        Ok(())
    }

    pub(super) fn handles_event(name: &str) -> bool {
        matches!(
            name,
            "exceptions_grid"
                | "open_issue_location"
                | "save_issue_location"
                | "open_receiving_location"
                | "refresh_receiving_location"
                | "cancel_receiving_location"
                | "save_receiving_location"
                | "retry_purchase_receipt"
                | "open_resolve_exception"
                | "refresh_resolve_exception"
                | "cancel_resolve_exception"
                | "resolve_purchase_receipt"
                | "open_acknowledge_exception"
                | "cancel_acknowledge_exception"
                | "acknowledge_purchase_receipt"
        )
    }

    pub(super) async fn on_event(
        &mut self,
        db: &mut Db,
        ctx: &Ctx<'_>,
        notice: &mut Notice,
        credential: &str,
        value: &Value,
    ) -> Result<bool> {
        let name = event(value)?;
        match name {
            "exceptions_grid" => {
                grid(&mut self.columns, value)?;
                return Ok(false);
            }
            "cancel_receiving_location" => {
                self.location_modal = None;
                return Ok(false);
            }
            "cancel_resolve_exception" => {
                self.resolve_modal = None;
                return Ok(false);
            }
            "cancel_acknowledge_exception" => {
                self.acknowledge_modal = None;
                return Ok(false);
            }
            _ => {}
        }

        let is_location_event = matches!(
            name,
            "open_issue_location"
                | "save_issue_location"
                | "open_receiving_location"
                | "refresh_receiving_location"
                | "save_receiving_location"
        );
        if !ctx.can_manage(db).await? {
            self.location_modal = None;
            self.resolve_modal = None;
            self.acknowledge_modal = None;
            notice.denied(if is_location_event {
                "set the stock location"
            } else {
                "resolve receiving exceptions"
            });
            return Ok(false);
        }
        let Some(company_id) = self.company_id.or(ctx.desk) else {
            notice.say("Select a company to manage receiving exceptions.");
            return Ok(false);
        };
        if !is_location_event
            && (!ctx.can(db, crate::contributions::VALUATION_VIEW).await?
                || !ctx.can_enter_costs(db).await?)
        {
            self.resolve_modal = None;
            self.acknowledge_modal = None;
            notice.denied(
                if matches!(
                    name,
                    "open_acknowledge_exception" | "acknowledge_purchase_receipt"
                ) {
                    "dismiss receiving exceptions"
                } else {
                    "resolve receiving exceptions"
                },
            );
            return Ok(false);
        }
        if matches!(
            name,
            "open_resolve_exception" | "refresh_resolve_exception" | "resolve_purchase_receipt"
        ) && !ctx
            .can_in(db, Some(company_id), crate::contributions::STOCK_POST)
            .await?
        {
            self.resolve_modal = None;
            notice.denied("resolve receiving exceptions");
            return Ok(false);
        }

        match name {
            "open_receiving_location" | "open_issue_location" => {
                let issue = name == "open_issue_location";
                let current = if issue {
                    let client = db.get().await?;
                    notice
                        .take(
                            ctx.inventory()
                                .issue_location_code(&**client, ctx.scope, company_id)
                                .await,
                        )?
                        .flatten()
                } else {
                    self.default_location.clone()
                };
                let mut modal = ReceivingLocationForm {
                    issue,
                    location_code: current.unwrap_or_default(),
                    location_query: String::new(),
                    locations: LocationChoices::default(),
                    errors: ModalErrors::default(),
                };
                modal
                    .locations
                    .load_by_code(
                        db,
                        ctx,
                        company_id,
                        &modal.location_query,
                        &modal.location_code,
                        notice,
                    )
                    .await?;
                self.location_modal = Some(modal);
                Ok(false)
            }
            "refresh_receiving_location" => {
                let posted =
                    params::form_values_checked(value, "receiving_location", params::FIELD_LIMIT)
                        .map_err(Error::refused)?;
                let Some(modal) = self.location_modal.as_mut() else {
                    return Ok(false);
                };
                if let Some(code) = posted.get("location_code") {
                    modal.location_code = code.trim().to_uppercase();
                }
                if let Some(query) = posted.get("location_query") {
                    modal.location_query = query.clone();
                }
                modal
                    .locations
                    .load_by_code(
                        db,
                        ctx,
                        company_id,
                        &modal.location_query,
                        &modal.location_code,
                        notice,
                    )
                    .await?;
                Ok(false)
            }
            "save_receiving_location" | "save_issue_location" => {
                let posted =
                    params::form_values_checked(value, "receiving_location", params::FIELD_LIMIT)
                        .map_err(Error::refused)?;
                let code = posted
                    .get("location_code")
                    .map(|s| s.trim().to_uppercase())
                    .filter(|s| !s.is_empty());
                let Some(mut modal) = self.location_modal.take() else {
                    return Ok(false);
                };
                modal.location_code = code.clone().unwrap_or_default();
                if let Some(query) = posted.get("location_query") {
                    modal.location_query = query.clone();
                }
                let (event, contract) = if modal.issue {
                    (
                        "save_issue_location",
                        crate::agent_receiving::ISSUE_LOCATION_CONFIGURE,
                    )
                } else {
                    ("save_receiving_location", RECEIVING_LOCATION_CONFIGURE)
                };
                if event != name {
                    return Err(Error::Invalid);
                }
                let call = contract_call(ctx.scope, credential, event, contract);
                let input = json!({
                    "company_id": company_id,
                    "location_code": code,
                });
                match ctx.pages.contracts.submit(db, &call, input).await {
                    Ok(_) => {
                        notice.saved(if modal.issue {
                            "Issue location saved."
                        } else {
                            "Default receiving location saved."
                        });
                        Ok(true)
                    }
                    Err(error) => {
                        modal.errors = ModalErrors::from_contract_error(
                            error,
                            RECEIVING_LOCATION_FIELDS,
                            "set the stock location",
                        )?;
                        modal
                            .locations
                            .load_by_code(
                                db,
                                ctx,
                                company_id,
                                &modal.location_query,
                                &modal.location_code,
                                notice,
                            )
                            .await?;
                        self.location_modal = Some(modal);
                        Ok(false)
                    }
                }
            }
            "retry_purchase_receipt" => {
                let Some(id) = record_id(value) else {
                    notice.say("Receiving exception not found.");
                    return Ok(false);
                };
                let call = contract_call(
                    ctx.scope,
                    credential,
                    "retry_purchase_receipt",
                    PURCHASE_RECEIPT_RETRY,
                );
                let input = json!({
                    "company_id": company_id,
                    "purchase_receipt_id": id,
                });
                match ctx.pages.contracts.submit(db, &call, input).await {
                    Ok(_) => {
                        notice.saved("Stock updated.");
                        Ok(true)
                    }
                    Err(error) => {
                        let errs = ModalErrors::from_contract_error(
                            error,
                            RESOLVE_FIELDS,
                            "retry receiving exceptions",
                        )?;
                        let first_field_msg = errs.fields.values().flatten().next().cloned();
                        if let Some(msg) = errs.banner.or(first_field_msg) {
                            notice.say(&msg);
                        }
                        Ok(false)
                    }
                }
            }
            "open_resolve_exception" => {
                let Some(id) = record_id(value) else {
                    notice.say("Receiving exception not found.");
                    return Ok(false);
                };
                let Some(row) = notice.take(
                    ctx.inventory()
                        .get_purchase_receipt(db, ctx.scope, company_id, id)
                        .await,
                )?
                else {
                    return Ok(false);
                };
                if row.status != PurchaseReceiptStatus::Exception {
                    notice.say("This receiving record is already settled.");
                    return Ok(false);
                }
                if !row.moves_stock() {
                    notice.say("Retry this exception directly without overrides.");
                    return Ok(false);
                }
                let prefill_loc = match row.resolved_location_id {
                    Some(loc_id) => Some(loc_id),
                    None => match lookup_location_id(
                        db,
                        ctx,
                        company_id,
                        row.event_location_code.as_deref(),
                        notice,
                    )
                    .await?
                    {
                        Some(loc_id) => Some(loc_id),
                        None => {
                            lookup_location_id(
                                db,
                                ctx,
                                company_id,
                                self.default_location.as_deref(),
                                notice,
                            )
                            .await?
                        }
                    },
                };
                let (prefill_item, prefill_lot_tracked) = if let Some(item_id) =
                    row.resolved_item_id.or(row.event_item_id)
                {
                    let tracked = lookup_material_lot_tracked(db, ctx, company_id, item_id).await?;
                    (Some(item_id), tracked)
                } else if let Some(mat) = lookup_material_by_sku(
                    db,
                    ctx,
                    company_id,
                    row.event_item_ref.as_deref(),
                    notice,
                )
                .await?
                {
                    (Some(mat.item_id), mat.lot_tracked)
                } else {
                    (None, false)
                };
                let lot_code = row
                    .resolved_lot_code
                    .or_else(|| prefill_lot_tracked.then_some(row.event_lot_code).flatten())
                    .unwrap_or_default();
                let mut modal = ResolveForm {
                    id: row.id,
                    receipt_number: row.receipt_number,
                    line_number: row.line_number.ok_or(Error::Invalid)?,
                    order_number: row.order_number.ok_or(Error::Invalid)?,
                    description: row.description,
                    unit_code: row.unit_code,
                    received_quantity: row.received_quantity,
                    exception_message: row.exception_message.unwrap_or_default(),
                    item_id: prefill_item.map(|id| id.to_string()).unwrap_or_default(),
                    item_query: String::new(),
                    location_id: prefill_loc.map(|id| id.to_string()).unwrap_or_default(),
                    location_query: String::new(),
                    unit_id: row
                        .resolved_unit_id
                        .map(|id| id.to_string())
                        .unwrap_or_default(),
                    unit_query: String::new(),
                    lot_code,
                    unit_cost: row.resolved_unit_cost.unwrap_or_default(),
                    materials: MaterialChoices::default(),
                    locations: LocationChoices::default(),
                    units: UnitChoices::default(),
                    errors: ModalErrors::default(),
                };
                modal.load_choices(db, ctx, company_id, notice).await?;
                self.resolve_modal = Some(modal);
                Ok(false)
            }
            "refresh_resolve_exception" => {
                let posted = params::form_values_checked(value, "resolve", params::FIELD_LIMIT)
                    .map_err(Error::refused)?;
                let Some(modal) = self.resolve_modal.as_mut() else {
                    return Ok(false);
                };
                modal.apply_form(&posted);
                modal.load_choices(db, ctx, company_id, notice).await?;
                Ok(false)
            }
            "resolve_purchase_receipt" => {
                let posted = params::form_values_checked(value, "resolve", params::FIELD_LIMIT)
                    .map_err(Error::refused)?;
                let Some(mut modal) = self.resolve_modal.take() else {
                    return Ok(false);
                };
                modal.apply_form(&posted);

                let optional_id = |text: &str| params::positive_id(Some(text.trim()));
                let call = contract_call(
                    ctx.scope,
                    credential,
                    "resolve_purchase_receipt",
                    PURCHASE_RECEIPT_RETRY,
                );
                let mut input = json!({
                    "company_id": company_id,
                    "purchase_receipt_id": modal.id,
                });
                if let Some(item_id) = optional_id(&modal.item_id) {
                    input["item_id"] = json!(item_id);
                }
                if let Some(location_id) = optional_id(&modal.location_id) {
                    input["location_id"] = json!(location_id);
                }
                if let Some(unit_id) = optional_id(&modal.unit_id) {
                    input["unit_id"] = json!(unit_id);
                }
                if !modal.lot_code.trim().is_empty() {
                    input["lot_code"] = json!(modal.lot_code.trim());
                }
                if !modal.unit_cost.trim().is_empty() {
                    input["unit_cost"] = json!(modal.unit_cost.trim());
                }
                match ctx.pages.contracts.submit(db, &call, input).await {
                    Ok(_) => {
                        notice.saved("Purchase receipt resolved and posted.");
                        Ok(true)
                    }
                    Err(error) => {
                        modal.errors = ModalErrors::from_contract_error(
                            error,
                            RESOLVE_FIELDS,
                            "resolve receiving exceptions",
                        )?;
                        modal.load_choices(db, ctx, company_id, notice).await?;
                        self.resolve_modal = Some(modal);
                        Ok(false)
                    }
                }
            }
            "open_acknowledge_exception" => {
                let Some(id) = record_id(value) else {
                    notice.say("Receiving exception not found.");
                    return Ok(false);
                };
                let Some(row) = notice.take(
                    ctx.inventory()
                        .get_purchase_receipt(db, ctx.scope, company_id, id)
                        .await,
                )?
                else {
                    return Ok(false);
                };
                self.acknowledge_modal = Some(AcknowledgeForm {
                    id: row.id,
                    document: row.document(),
                    reason: field(value, "reason").unwrap_or_default().to_owned(),
                    errors: ModalErrors::default(),
                });
                Ok(false)
            }
            "acknowledge_purchase_receipt" => {
                let posted = params::form_values_checked(value, "acknowledge", params::FIELD_LIMIT)
                    .map_err(Error::refused)?;
                let Some(mut modal) = self.acknowledge_modal.take() else {
                    return Ok(false);
                };
                modal.reason = posted.get("reason").cloned().unwrap_or_default();
                let call = contract_call(
                    ctx.scope,
                    credential,
                    "acknowledge_purchase_receipt",
                    PURCHASE_RECEIPT_ACKNOWLEDGE,
                );
                let input = json!({
                    "company_id": company_id,
                    "purchase_receipt_id": modal.id,
                    "reason": modal.reason,
                });
                match ctx.pages.contracts.submit(db, &call, input).await {
                    Ok(_) => {
                        notice.saved("Receiving exception dismissed.");
                        Ok(true)
                    }
                    Err(error) => {
                        modal.errors = ModalErrors::from_contract_error(
                            error,
                            ACKNOWLEDGE_FIELDS,
                            "dismiss receiving exceptions",
                        )?;
                        self.acknowledge_modal = Some(modal);
                        Ok(false)
                    }
                }
            }
            _ => Ok(false),
        }
    }
}
