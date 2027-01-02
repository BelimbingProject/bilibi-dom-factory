//! Transfer exceptions tab state and contract submissions for `/factory/stock`.
use super::{
    event, field, grid,
    posting_catalog::{
        lookup_location_id, lookup_material_by_sku, LocationChoices, LotChoices, MaterialChoices,
        UnitChoices,
    },
    record_id,
    valuation_shared::{contract_call, ModalErrors},
    Ctx, Notice,
};
use crate::{
    agent_transfer::{WAREHOUSE_TRANSFER_ACKNOWLEDGE, WAREHOUSE_TRANSFER_RETRY},
    WarehouseTransfer, WarehouseTransferKind, WarehouseTransferStatus,
};
use bilibi_database::{Db, Error, Result};
use bilibi_ui::{params, BuiltinColumn, ColumnType, ListColumns};
use serde_json::{json, Value};

pub(super) const RESOLVE_TRANSFER_FIELDS: &[(&str, &str, &str)] = &[
    ("item_id", "resolve_transfer_item_id", "Material"),
    (
        "from_location_id",
        "resolve_transfer_from_location_id",
        "From location",
    ),
    (
        "to_location_id",
        "resolve_transfer_to_location_id",
        "To location",
    ),
    ("unit_id", "resolve_transfer_unit_id", "Unit"),
    ("lot_code", "resolve_transfer_lot_code", "Lot code"),
];

pub(super) const ACKNOWLEDGE_TRANSFER_FIELDS: &[(&str, &str, &str)] =
    &[("reason", "acknowledge_transfer_reason", "Reason")];

#[derive(Clone, Debug)]
pub(super) struct ResolveTransferForm {
    pub(super) id: i64,
    pub(super) kind: WarehouseTransferKind,
    pub(super) transfer_number: i64,
    pub(super) line_number: i32,
    pub(super) unit_code: String,
    pub(super) quantity: String,
    pub(super) exception_message: String,
    pub(super) item_id: String,
    pub(super) item_query: String,
    pub(super) from_location_id: String,
    pub(super) from_location_query: String,
    pub(super) to_location_id: String,
    pub(super) to_location_query: String,
    pub(super) unit_id: String,
    pub(super) unit_query: String,
    pub(super) lot_code: String,
    pub(super) lot_query: String,
    pub(super) materials: MaterialChoices,
    pub(super) from_locations: LocationChoices,
    pub(super) to_locations: LocationChoices,
    pub(super) units: UnitChoices,
    pub(super) lots: LotChoices,
    pub(super) errors: ModalErrors,
}

impl ResolveTransferForm {
    async fn load_choices(
        &mut self,
        db: &Db,
        ctx: &Ctx<'_>,
        company_id: i64,
        notice: &mut Notice,
    ) -> Result<()> {
        let item_id = params::positive_id(Some(self.item_id.trim()));
        let from_id = params::positive_id(Some(self.from_location_id.trim()));
        let to_id = params::positive_id(Some(self.to_location_id.trim()));
        let unit_id = params::positive_id(Some(self.unit_id.trim()));
        self.materials
            .load(db, ctx, company_id, &self.item_query, item_id, notice)
            .await?;
        self.from_locations
            .load_by_id(
                db,
                ctx,
                company_id,
                &self.from_location_query,
                from_id,
                notice,
            )
            .await?;
        if self.kind != WarehouseTransferKind::Close {
            self.to_locations
                .load_by_id(db, ctx, company_id, &self.to_location_query, to_id, notice)
                .await?;
        }
        self.units
            .load(db, ctx, company_id, &self.unit_query, unit_id, notice)
            .await?;
        self.lots
            .load(db, ctx, company_id, item_id, &self.lot_query, notice)
            .await
    }

    fn apply_form(&mut self, posted: &std::collections::HashMap<String, String>) {
        let set = |slot: &mut String, key: &str| {
            if let Some(value) = posted.get(key) {
                *slot = value.clone();
            }
        };
        let previous_item = self.item_id.clone();
        set(&mut self.item_id, "item_id");
        set(&mut self.item_query, "item_query");
        set(&mut self.from_location_id, "from_location_id");
        set(&mut self.from_location_query, "from_location_query");
        if self.kind != WarehouseTransferKind::Close {
            set(&mut self.to_location_id, "to_location_id");
            set(&mut self.to_location_query, "to_location_query");
        }
        set(&mut self.unit_id, "unit_id");
        set(&mut self.unit_query, "unit_query");
        set(&mut self.lot_code, "lot_code");
        set(&mut self.lot_query, "lot_query");
        if self.item_id != previous_item {
            self.lot_code.clear();
            self.lot_query.clear();
        }
    }
}

#[derive(Clone, Debug)]
pub(super) struct AcknowledgeTransferForm {
    pub(super) id: i64,
    pub(super) transfer_number: i64,
    pub(super) kind: WarehouseTransferKind,
    pub(super) line_number: i32,
    pub(super) reason: String,
    pub(super) errors: ModalErrors,
}

pub(super) struct TransferExceptions {
    pub(super) columns: ListColumns,
    pub(super) rows: Vec<WarehouseTransfer>,
    pub(super) total: u64,
    pub(super) open_count: usize,
    pub(super) company_id: Option<i64>,
    pub(super) resolve_modal: Option<ResolveTransferForm>,
    pub(super) acknowledge_modal: Option<AcknowledgeTransferForm>,
}

impl TransferExceptions {
    pub(super) fn new() -> Result<Self> {
        let mut when = BuiltinColumn::new("when", "When");
        when.kind = ColumnType::Date;
        Ok(Self {
            columns: ListColumns::mount(
                "stock-transfer-exceptions",
                vec![
                    BuiltinColumn::new("transfer", "Transfer"),
                    when,
                    BuiltinColumn::new("item", "Item"),
                    BuiltinColumn::new("route", "Route"),
                    BuiltinColumn::new("status", "Status"),
                    BuiltinColumn::new("detail", "Detail"),
                ],
            )
            .map_err(|_| Error::Internal)?,
            rows: Vec::new(),
            total: 0,
            open_count: 0,
            company_id: None,
            resolve_modal: None,
            acknowledge_modal: None,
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
        let Some(company_id) = company else {
            return Ok(());
        };
        if let Ok(total) = ctx
            .inventory()
            .warehouse_transfers_count(db, ctx.scope, company_id, Some("exception"), "")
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
            }
            return Ok(());
        };
        let status = match status_filter {
            "all" => None,
            "" => Some("exception"),
            other => Some(other),
        };
        let limit = page_size.max(1) as i64;
        let offset = ((page.saturating_sub(1)) * page_size.max(1)) as i64;
        let Some((rows, total)) = notice.take(
            ctx.inventory()
                .list_warehouse_transfers_page(
                    db, ctx.scope, company_id, status, search, limit, offset,
                )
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
                .warehouse_transfers_count(db, ctx.scope, company_id, Some("exception"), "")
                .await
            {
                self.open_count = count as usize;
            }
        }
        let _ = self.columns.load(&self.rows, |row| row.id.to_string());
        if let Some(modal) = self.resolve_modal.as_mut() {
            modal.load_choices(db, ctx, company_id, notice).await?;
        }
        Ok(())
    }

    pub(super) fn handles_event(name: &str) -> bool {
        matches!(
            name,
            "transfers_grid"
                | "retry_warehouse_transfer"
                | "open_resolve_transfer_exception"
                | "refresh_resolve_transfer_exception"
                | "cancel_resolve_transfer_exception"
                | "resolve_warehouse_transfer"
                | "open_acknowledge_transfer_exception"
                | "cancel_acknowledge_transfer_exception"
                | "acknowledge_warehouse_transfer"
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
            "transfers_grid" => {
                grid(&mut self.columns, value)?;
                return Ok(false);
            }
            "cancel_resolve_transfer_exception" => {
                self.resolve_modal = None;
                return Ok(false);
            }
            "cancel_acknowledge_transfer_exception" => {
                self.acknowledge_modal = None;
                return Ok(false);
            }
            _ => {}
        }

        if !ctx.can_manage(db).await? {
            self.resolve_modal = None;
            self.acknowledge_modal = None;
            notice.denied(
                if matches!(
                    name,
                    "open_acknowledge_transfer_exception" | "acknowledge_warehouse_transfer"
                ) {
                    "dismiss warehouse transfer exceptions"
                } else {
                    "resolve warehouse transfer exceptions"
                },
            );
            return Ok(false);
        }
        let Some(company_id) = self.company_id.or(ctx.desk) else {
            notice.say("Select a company to manage transfer exceptions.");
            return Ok(false);
        };
        if matches!(
            name,
            "retry_warehouse_transfer"
                | "open_resolve_transfer_exception"
                | "refresh_resolve_transfer_exception"
                | "resolve_warehouse_transfer"
        ) && !ctx
            .can_in(db, Some(company_id), crate::contributions::STOCK_POST)
            .await?
        {
            self.resolve_modal = None;
            notice.denied("resolve warehouse transfer exceptions");
            return Ok(false);
        }

        match name {
            "retry_warehouse_transfer" => {
                let Some(id) = record_id(value) else {
                    notice.say("Transfer exception not found.");
                    return Ok(false);
                };
                let call = contract_call(
                    ctx.scope,
                    credential,
                    "retry_warehouse_transfer",
                    WAREHOUSE_TRANSFER_RETRY,
                );
                let input = json!({
                    "company_id": company_id,
                    "warehouse_transfer_id": id,
                });
                match ctx.pages.contracts.submit(db, &call, input).await {
                    Ok(_) => {
                        notice.saved("Warehouse transfer retried and posted.");
                        Ok(true)
                    }
                    Err(error) => {
                        let errs = ModalErrors::from_contract_error(
                            error,
                            RESOLVE_TRANSFER_FIELDS,
                            "retry warehouse transfer exceptions",
                        )?;
                        let first_field_msg = errs.fields.values().flatten().next().cloned();
                        if let Some(msg) = errs.banner.or(first_field_msg) {
                            notice.say(&msg);
                        }
                        Ok(false)
                    }
                }
            }
            "open_resolve_transfer_exception" => {
                let Some(id) = record_id(value) else {
                    notice.say("Transfer exception not found.");
                    return Ok(false);
                };
                let Some(row) = notice.take(
                    ctx.inventory()
                        .get_warehouse_transfer(db, ctx.scope, company_id, id)
                        .await,
                )?
                else {
                    return Ok(false);
                };
                if row.status != WarehouseTransferStatus::Exception {
                    notice.say("This transfer record is already settled.");
                    return Ok(false);
                }
                let prefill_item = match row.resolved_item_id {
                    Some(item_id) => Some(item_id),
                    None => {
                        lookup_material_by_sku(db, ctx, company_id, row.item_ref.as_deref(), notice)
                            .await?
                            .map(|mat| mat.item_id)
                    }
                };
                let (from_code, to_code) = match row.kind {
                    WarehouseTransferKind::Shipment => (
                        row.source_location_code.as_str(),
                        Some(row.in_transit_location_code.as_str()),
                    ),
                    WarehouseTransferKind::Receipt => (
                        row.in_transit_location_code.as_str(),
                        Some(row.destination_location_code.as_str()),
                    ),
                    WarehouseTransferKind::Close => (row.in_transit_location_code.as_str(), None),
                };
                let prefill_from = match row.resolved_from_location_id {
                    Some(loc_id) => Some(loc_id),
                    None => {
                        lookup_location_id(db, ctx, company_id, Some(from_code), notice).await?
                    }
                };
                let prefill_to = match row.resolved_to_location_id {
                    Some(loc_id) => Some(loc_id),
                    None => lookup_location_id(db, ctx, company_id, to_code, notice).await?,
                };
                let lot_code = row.resolved_lot_code.or(row.lot_code).unwrap_or_default();
                let mut modal = ResolveTransferForm {
                    id: row.id,
                    kind: row.kind,
                    transfer_number: row.transfer_number,
                    line_number: row.line_number,
                    unit_code: row.unit_code.unwrap_or_default(),
                    quantity: row.quantity.unwrap_or_default(),
                    exception_message: row.exception_message.unwrap_or_default(),
                    item_id: prefill_item.map(|id| id.to_string()).unwrap_or_default(),
                    item_query: String::new(),
                    from_location_id: prefill_from.map(|id| id.to_string()).unwrap_or_default(),
                    from_location_query: String::new(),
                    to_location_id: prefill_to.map(|id| id.to_string()).unwrap_or_default(),
                    to_location_query: String::new(),
                    unit_id: row
                        .resolved_unit_id
                        .map(|id| id.to_string())
                        .unwrap_or_default(),
                    unit_query: String::new(),
                    lot_code,
                    lot_query: String::new(),
                    materials: MaterialChoices::default(),
                    from_locations: LocationChoices::default(),
                    to_locations: LocationChoices::default(),
                    units: UnitChoices::default(),
                    lots: LotChoices::default(),
                    errors: ModalErrors::default(),
                };
                modal.load_choices(db, ctx, company_id, notice).await?;
                self.resolve_modal = Some(modal);
                Ok(false)
            }
            "refresh_resolve_transfer_exception" => {
                let posted =
                    params::form_values_checked(value, "resolve_transfer", params::FIELD_LIMIT)
                        .map_err(Error::refused)?;
                let Some(modal) = self.resolve_modal.as_mut() else {
                    return Ok(false);
                };
                modal.apply_form(&posted);
                modal.load_choices(db, ctx, company_id, notice).await?;
                Ok(false)
            }
            "resolve_warehouse_transfer" => {
                let posted =
                    params::form_values_checked(value, "resolve_transfer", params::FIELD_LIMIT)
                        .map_err(Error::refused)?;
                let Some(mut modal) = self.resolve_modal.take() else {
                    return Ok(false);
                };
                modal.apply_form(&posted);

                let optional_id = |text: &str| params::positive_id(Some(text.trim()));
                let call = contract_call(
                    ctx.scope,
                    credential,
                    "resolve_warehouse_transfer",
                    WAREHOUSE_TRANSFER_RETRY,
                );
                let mut input = json!({
                    "company_id": company_id,
                    "warehouse_transfer_id": modal.id,
                });
                if let Some(item_id) = optional_id(&modal.item_id) {
                    input["item_id"] = json!(item_id);
                }
                if let Some(from_id) = optional_id(&modal.from_location_id) {
                    input["from_location_id"] = json!(from_id);
                }
                if modal.kind != WarehouseTransferKind::Close {
                    if let Some(to_id) = optional_id(&modal.to_location_id) {
                        input["to_location_id"] = json!(to_id);
                    }
                }
                if let Some(unit_id) = optional_id(&modal.unit_id) {
                    input["unit_id"] = json!(unit_id);
                }
                if !modal.lot_code.trim().is_empty() {
                    input["lot_code"] = json!(modal.lot_code.trim());
                }
                match ctx.pages.contracts.submit(db, &call, input).await {
                    Ok(_) => {
                        notice.saved("Warehouse transfer resolved and posted.");
                        Ok(true)
                    }
                    Err(error) => {
                        modal.errors = ModalErrors::from_contract_error(
                            error,
                            RESOLVE_TRANSFER_FIELDS,
                            "resolve warehouse transfer exceptions",
                        )?;
                        modal.load_choices(db, ctx, company_id, notice).await?;
                        self.resolve_modal = Some(modal);
                        Ok(false)
                    }
                }
            }
            "open_acknowledge_transfer_exception" => {
                let Some(id) = record_id(value) else {
                    notice.say("Transfer exception not found.");
                    return Ok(false);
                };
                let Some(row) = notice.take(
                    ctx.inventory()
                        .get_warehouse_transfer(db, ctx.scope, company_id, id)
                        .await,
                )?
                else {
                    return Ok(false);
                };
                self.acknowledge_modal = Some(AcknowledgeTransferForm {
                    id: row.id,
                    transfer_number: row.transfer_number,
                    kind: row.kind,
                    line_number: row.line_number,
                    reason: field(value, "reason").unwrap_or_default().to_owned(),
                    errors: ModalErrors::default(),
                });
                Ok(false)
            }
            "acknowledge_warehouse_transfer" => {
                let posted =
                    params::form_values_checked(value, "acknowledge_transfer", params::FIELD_LIMIT)
                        .map_err(Error::refused)?;
                let Some(mut modal) = self.acknowledge_modal.take() else {
                    return Ok(false);
                };
                modal.reason = posted.get("reason").cloned().unwrap_or_default();
                let call = contract_call(
                    ctx.scope,
                    credential,
                    "acknowledge_warehouse_transfer",
                    WAREHOUSE_TRANSFER_ACKNOWLEDGE,
                );
                let input = json!({
                    "company_id": company_id,
                    "warehouse_transfer_id": modal.id,
                    "reason": modal.reason,
                });
                match ctx.pages.contracts.submit(db, &call, input).await {
                    Ok(_) => {
                        notice.saved("Warehouse transfer exception dismissed.");
                        Ok(true)
                    }
                    Err(error) => {
                        modal.errors = ModalErrors::from_contract_error(
                            error,
                            ACKNOWLEDGE_TRANSFER_FIELDS,
                            "dismiss warehouse transfer exceptions",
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
