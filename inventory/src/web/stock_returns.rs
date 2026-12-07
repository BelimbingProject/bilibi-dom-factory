//! Sales return exceptions tab state and contract submissions for `/factory/stock`.
use super::{
    event, field, grid,
    posting::Catalog,
    record_id,
    valuation_shared::{contract_call, ModalErrors},
    Ctx, Notice,
};
use crate::{
    agent_sales_return::{RETURN_LOCATION_CONFIGURE, SALES_RETURN_ACKNOWLEDGE, SALES_RETURN_RETRY},
    SalesReturn, SalesReturnStatus,
};
use bilibi_database::{Db, Error, Result};
use bilibi_ui::{params, BuiltinColumn, ColumnType, ListColumns};
use serde_json::{json, Value};

pub(super) const RESOLVE_FIELDS: &[(&str, &str, &str)] = &[
    ("item_id", "resolve_return_item_id", "Material"),
    ("location_id", "resolve_return_location_id", "Location"),
    ("unit_id", "resolve_return_unit_id", "Unit"),
    ("lot_code", "resolve_return_lot_code", "Lot code"),
    ("unit_cost", "resolve_return_unit_cost", "Unit cost"),
];

pub(super) const ACKNOWLEDGE_FIELDS: &[(&str, &str, &str)] =
    &[("reason", "acknowledge_return_reason", "Reason")];

pub(super) const RETURN_LOCATION_FIELDS: &[(&str, &str, &str)] = &[(
    "location_code",
    "return_location_code",
    "Sales return location",
)];

#[derive(Clone, Debug)]
pub(super) struct ResolveReturnForm {
    pub(super) id: i64,
    pub(super) return_number: String,
    pub(super) line_number: i32,
    pub(super) order_number: String,
    pub(super) description: String,
    pub(super) unit_code: String,
    pub(super) quantity: String,
    pub(super) exception_message: String,
    pub(super) item_id: String,
    pub(super) location_id: String,
    pub(super) unit_id: String,
    pub(super) lot_code: String,
    pub(super) unit_cost: String,
    pub(super) errors: ModalErrors,
}

#[derive(Clone, Debug)]
pub(super) struct AcknowledgeReturnForm {
    pub(super) id: i64,
    pub(super) return_number: String,
    pub(super) line_number: i32,
    pub(super) reason: String,
    pub(super) errors: ModalErrors,
}

#[derive(Clone, Debug)]
pub(super) struct ReturnLocationForm {
    pub(super) location_code: String,
    pub(super) errors: ModalErrors,
}

pub(super) struct ReturnExceptions {
    pub(super) columns: ListColumns,
    pub(super) rows: Vec<SalesReturn>,
    pub(super) total: u64,
    pub(super) open_count: usize,
    pub(super) company_id: Option<i64>,
    pub(super) default_location: Option<String>,
    pub(super) resolve_modal: Option<ResolveReturnForm>,
    pub(super) acknowledge_modal: Option<AcknowledgeReturnForm>,
    pub(super) location_modal: Option<ReturnLocationForm>,
}

impl ReturnExceptions {
    pub(super) fn new() -> Result<Self> {
        let mut when = BuiltinColumn::new("when", "When");
        when.kind = ColumnType::Date;
        Ok(Self {
            columns: ListColumns::mount(
                "stock-return-exceptions",
                vec![
                    BuiltinColumn::new("return_doc", "Return"),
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
            .list_sales_returns(db, ctx.scope, company_id, Some("exception"), Some(500))
            .await
        {
            self.open_count = rows.len();
        }
        if let Ok(loc) = ctx
            .inventory()
            .return_location(db, ctx.scope, company_id)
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
                .list_sales_returns(db, ctx.scope, company_id, status, Some(500))
                .await,
        )?
        else {
            return Ok(());
        };
        let search = search.trim().to_lowercase();
        if !search.is_empty() {
            all.retain(|row| {
                row.return_number.to_lowercase().contains(&search)
                    || row.order_number.to_lowercase().contains(&search)
                    || row.description.to_lowercase().contains(&search)
                    || row
                        .exception_message
                        .as_deref()
                        .is_some_and(|s| s.to_lowercase().contains(&search))
                    || row
                        .reference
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
            "return_exceptions_grid"
                | "open_return_location"
                | "cancel_return_location"
                | "save_return_location"
                | "retry_sales_return"
                | "open_resolve_return"
                | "cancel_resolve_return"
                | "resolve_sales_return"
                | "open_acknowledge_return"
                | "cancel_acknowledge_return"
                | "acknowledge_sales_return"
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
            "return_exceptions_grid" => {
                grid(&mut self.columns, value)?;
                return Ok(false);
            }
            "cancel_return_location" => {
                self.location_modal = None;
                return Ok(false);
            }
            "cancel_resolve_return" => {
                self.resolve_modal = None;
                return Ok(false);
            }
            "cancel_acknowledge_return" => {
                self.acknowledge_modal = None;
                return Ok(false);
            }
            _ => {}
        }

        if !ctx.can_manage(db).await? {
            notice.denied("resolve sales return exceptions");
            return Ok(false);
        }
        let Some(company_id) = self.company_id.or(ctx.desk) else {
            notice.say("Select a company to manage sales return exceptions.");
            return Ok(false);
        };

        match name {
            "open_return_location" => {
                self.location_modal = Some(ReturnLocationForm {
                    location_code: self.default_location.clone().unwrap_or_default(),
                    errors: ModalErrors::default(),
                });
                Ok(false)
            }
            "save_return_location" => {
                let posted =
                    params::form_values_checked(value, "return_location", params::FIELD_LIMIT)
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
                    "save_return_location",
                    RETURN_LOCATION_CONFIGURE,
                );
                let input = json!({
                    "company_id": company_id,
                    "location_code": code,
                });
                match ctx.pages.contracts.submit(db, &call, input).await {
                    Ok(_) => {
                        notice.saved("Sales return location saved.");
                        Ok(true)
                    }
                    Err(error) => {
                        modal.errors = ModalErrors::from_contract_error(
                            error,
                            RETURN_LOCATION_FIELDS,
                            "You do not have permission to configure the Sales return location.",
                        )?;
                        self.location_modal = Some(modal);
                        Ok(false)
                    }
                }
            }
            "retry_sales_return" => {
                let Some(id) = record_id(value) else {
                    notice.say("Sales return exception not found.");
                    return Ok(false);
                };
                let call = contract_call(
                    ctx.scope,
                    credential,
                    "retry_sales_return",
                    SALES_RETURN_RETRY,
                );
                let input = json!({
                    "company_id": company_id,
                    "sales_return_id": id,
                });
                match ctx.pages.contracts.submit(db, &call, input).await {
                    Ok(_) => {
                        notice.saved("Sales return retried and stocked.");
                        Ok(true)
                    }
                    Err(error) => {
                        let errs = ModalErrors::from_contract_error(
                            error,
                            RESOLVE_FIELDS,
                            "You do not have permission to retry sales return exceptions.",
                        )?;
                        let first_field_msg = errs.fields.values().flatten().next().cloned();
                        if let Some(msg) = errs.banner.or(first_field_msg) {
                            notice.say(&msg);
                        }
                        Ok(false)
                    }
                }
            }
            "open_resolve_return" => {
                let Some(id) = record_id(value) else {
                    notice.say("Sales return exception not found.");
                    return Ok(false);
                };
                let Some(row) = notice.take(
                    ctx.inventory()
                        .get_sales_return(db, ctx.scope, company_id, id)
                        .await,
                )?
                else {
                    return Ok(false);
                };
                if row.status != SalesReturnStatus::Exception {
                    notice.say("This sales return record is already settled.");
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
                let prefill_item = row.resolved_item_id;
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
                self.resolve_modal = Some(ResolveReturnForm {
                    id: row.id,
                    return_number: row.return_number,
                    line_number: row.line_number,
                    order_number: row.order_number,
                    description: row.description,
                    unit_code: row.unit_code,
                    quantity: row.quantity,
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
            "resolve_sales_return" => {
                let posted =
                    params::form_values_checked(value, "resolve_return", params::FIELD_LIMIT)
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
                    "resolve_sales_return",
                    SALES_RETURN_RETRY,
                );
                let mut input = json!({
                    "company_id": company_id,
                    "sales_return_id": modal.id,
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
                        notice.saved("Sales return resolved and restocked.");
                        Ok(true)
                    }
                    Err(error) => {
                        modal.errors = ModalErrors::from_contract_error(
                            error,
                            RESOLVE_FIELDS,
                            "You do not have permission to resolve sales return exceptions.",
                        )?;
                        self.resolve_modal = Some(modal);
                        Ok(false)
                    }
                }
            }
            "open_acknowledge_return" => {
                let Some(id) = record_id(value) else {
                    notice.say("Sales return exception not found.");
                    return Ok(false);
                };
                let Some(row) = notice.take(
                    ctx.inventory()
                        .get_sales_return(db, ctx.scope, company_id, id)
                        .await,
                )?
                else {
                    return Ok(false);
                };
                self.acknowledge_modal = Some(AcknowledgeReturnForm {
                    id: row.id,
                    return_number: row.return_number,
                    line_number: row.line_number,
                    reason: field(value, "reason").unwrap_or_default().to_owned(),
                    errors: ModalErrors::default(),
                });
                Ok(false)
            }
            "acknowledge_sales_return" => {
                let posted =
                    params::form_values_checked(value, "acknowledge_return", params::FIELD_LIMIT)
                        .map_err(Error::refused)?;
                let Some(mut modal) = self.acknowledge_modal.take() else {
                    return Ok(false);
                };
                modal.reason = posted.get("reason").cloned().unwrap_or_default();
                let call = contract_call(
                    ctx.scope,
                    credential,
                    "acknowledge_sales_return",
                    SALES_RETURN_ACKNOWLEDGE,
                );
                let input = json!({
                    "company_id": company_id,
                    "sales_return_id": modal.id,
                    "reason": modal.reason,
                });
                match ctx.pages.contracts.submit(db, &call, input).await {
                    Ok(_) => {
                        notice.saved("Sales return exception dismissed.");
                        Ok(true)
                    }
                    Err(error) => {
                        modal.errors = ModalErrors::from_contract_error(
                            error,
                            ACKNOWLEDGE_FIELDS,
                            "You do not have permission to dismiss sales return exceptions.",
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
