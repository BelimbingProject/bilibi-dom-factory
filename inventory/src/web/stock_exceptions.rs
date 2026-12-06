//! Receiving exceptions tab state and contract submissions for `/factory/stock`.
use super::{
    event, field, grid,
    posting::Catalog,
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

pub(super) const RECEIVING_LOCATION_FIELDS: &[(&str, &str, &str)] = &[(
    "location_code",
    "receiving_location_code",
    "Receiving location",
)];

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
    pub(super) location_id: String,
    pub(super) unit_id: String,
    pub(super) lot_code: String,
    pub(super) unit_cost: String,
    pub(super) errors: ModalErrors,
}

#[derive(Clone, Debug)]
pub(super) struct AcknowledgeForm {
    pub(super) id: i64,
    pub(super) receipt_number: i64,
    pub(super) line_number: i32,
    pub(super) reason: String,
    pub(super) errors: ModalErrors,
}

#[derive(Clone, Debug)]
pub(super) struct ReceivingLocationForm {
    pub(super) location_code: String,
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
                    BuiltinColumn::new("receipt", "Receipt"),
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
        if let Ok(rows) = ctx
            .inventory()
            .list_purchase_receipts(db, ctx.scope, company_id, Some("exception"), Some(500))
            .await
        {
            self.open_count = rows.len();
        }
        if let Ok(loc) = ctx
            .inventory()
            .receiving_location(db, ctx.scope, company_id)
            .await
        {
            self.default_location = loc;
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
    ) -> Result<()> {
        self.load_counts(db, ctx, company).await?;
        self.rows.clear();
        self.total = 0;
        let Some(company_id) = company else {
            return Ok(());
        };
        let status = match status_filter {
            "all" => None,
            "" => Some("exception"),
            other => Some(other),
        };
        let Some(mut all) = notice.take(
            ctx.inventory()
                .list_purchase_receipts(db, ctx.scope, company_id, status, Some(500))
                .await,
        )?
        else {
            return Ok(());
        };
        let search = search.trim().to_lowercase();
        if !search.is_empty() {
            all.retain(|row| {
                row.receipt_number.to_string().contains(&search)
                    || row.order_number.to_string().contains(&search)
                    || row.description.to_lowercase().contains(&search)
                    || row
                        .event_item_ref
                        .as_deref()
                        .is_some_and(|s| s.to_lowercase().contains(&search))
                    || row
                        .exception_message
                        .as_deref()
                        .is_some_and(|s| s.to_lowercase().contains(&search))
                    || row
                        .supplier_reference
                        .as_deref()
                        .is_some_and(|s| s.to_lowercase().contains(&search))
            });
        }
        self.total = all.len() as u64;
        let start = ((page.saturating_sub(1)) * page_size) as usize;
        self.rows = all
            .into_iter()
            .skip(start)
            .take(page_size as usize)
            .collect();
        let _ = self.columns.load(&self.rows, |row| row.id.to_string());
        Ok(())
    }

    pub(super) fn handles_event(name: &str) -> bool {
        matches!(
            name,
            "exceptions_grid"
                | "open_receiving_location"
                | "cancel_receiving_location"
                | "save_receiving_location"
                | "retry_purchase_receipt"
                | "open_resolve_exception"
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
        catalog: &Catalog,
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

        if !ctx.can_manage(db).await? {
            notice.denied("resolve receiving exceptions");
            return Ok(false);
        }
        let Some(company_id) = self.company_id.or(ctx.desk) else {
            notice.say("Select a company to manage receiving exceptions.");
            return Ok(false);
        };

        match name {
            "open_receiving_location" => {
                self.location_modal = Some(ReceivingLocationForm {
                    location_code: self.default_location.clone().unwrap_or_default(),
                    errors: ModalErrors::default(),
                });
                Ok(false)
            }
            "save_receiving_location" => {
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
                let call = contract_call(
                    ctx.scope,
                    credential,
                    "save_receiving_location",
                    RECEIVING_LOCATION_CONFIGURE,
                );
                let input = json!({
                    "company_id": company_id,
                    "location_code": code,
                });
                match ctx.pages.contracts.submit(db, &call, input).await {
                    Ok(_) => {
                        notice.saved("Default receiving location saved.");
                        Ok(true)
                    }
                    Err(error) => {
                        modal.errors = ModalErrors::from_contract_error(
                            error,
                            RECEIVING_LOCATION_FIELDS,
                            "You do not have permission to configure the receiving location.",
                        )?;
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
                        notice.saved("Purchase receipt retried and stocked.");
                        Ok(true)
                    }
                    Err(error) => {
                        let errs = ModalErrors::from_contract_error(
                            error,
                            RESOLVE_FIELDS,
                            "You do not have permission to retry receiving exceptions.",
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
                let default_loc_id = self
                    .default_location
                    .as_deref()
                    .and_then(|code| catalog.locations.iter().find(|loc| loc.code == code))
                    .map(|loc| loc.id);
                let prefill_loc = row
                    .resolved_location_id
                    .or_else(|| {
                        row.event_location_code.as_deref().and_then(|code| {
                            catalog
                                .locations
                                .iter()
                                .find(|loc| loc.code == code)
                                .map(|loc| loc.id)
                        })
                    })
                    .or(default_loc_id);
                let prefill_item = row.resolved_item_id.or(row.event_item_id).or_else(|| {
                    row.event_item_ref.as_deref().and_then(|sku| {
                        let upper = sku.trim().to_uppercase();
                        catalog
                            .materials
                            .iter()
                            .find(|mat| mat.sku == upper)
                            .map(|mat| mat.item_id)
                    })
                });
                let prefill_lot_tracked = prefill_item.is_some_and(|item_id| {
                    catalog
                        .materials
                        .iter()
                        .find(|mat| mat.item_id == item_id)
                        .is_some_and(|mat| mat.lot_tracked)
                });
                let lot_code = row
                    .resolved_lot_code
                    .or_else(|| prefill_lot_tracked.then_some(row.event_lot_code).flatten())
                    .unwrap_or_default();
                self.resolve_modal = Some(ResolveForm {
                    id: row.id,
                    receipt_number: row.receipt_number,
                    line_number: row.line_number,
                    order_number: row.order_number,
                    description: row.description,
                    unit_code: row.unit_code,
                    received_quantity: row.received_quantity,
                    exception_message: row.exception_message.unwrap_or_default(),
                    item_id: prefill_item.map(|id| id.to_string()).unwrap_or_default(),
                    location_id: prefill_loc.map(|id| id.to_string()).unwrap_or_default(),
                    unit_id: row
                        .resolved_unit_id
                        .map(|id| id.to_string())
                        .unwrap_or_default(),
                    lot_code,
                    unit_cost: row.resolved_unit_cost.unwrap_or_default(),
                    errors: ModalErrors::default(),
                });
                Ok(false)
            }
            "resolve_purchase_receipt" => {
                let posted = params::form_values_checked(value, "resolve", params::FIELD_LIMIT)
                    .map_err(Error::refused)?;
                let Some(mut modal) = self.resolve_modal.take() else {
                    return Ok(false);
                };
                let get = |key: &str| posted.get(key).cloned().unwrap_or_default();
                modal.item_id = get("item_id");
                modal.location_id = get("location_id");
                modal.unit_id = get("unit_id");
                modal.lot_code = get("lot_code");
                modal.unit_cost = get("unit_cost");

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
                            "You do not have permission to resolve receiving exceptions.",
                        )?;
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
                    receipt_number: row.receipt_number,
                    line_number: row.line_number,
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
                            "You do not have permission to dismiss receiving exceptions.",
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
