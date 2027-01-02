//! Landed cost exceptions tab state and contract submissions for `/factory/stock`.
use super::{
    event, field, grid, record_id,
    valuation_shared::{contract_call, ModalErrors},
    Ctx, Notice,
};
use crate::{
    agent_landed_cost::{LANDED_COST_ACKNOWLEDGE, LANDED_COST_RETRY},
    money::StockMoney,
    LandedCostEvent, LandedCostEventKind, LandedCostEventStatus,
};
use bilibi_database::{Db, Error, Result};
use bilibi_ui::{params, BuiltinColumn, ColumnType, ListColumns};
use serde_json::{json, Value};

pub(super) const ACKNOWLEDGE_LANDED_COST_FIELDS: &[(&str, &str, &str)] =
    &[("reason", "acknowledge_landed_cost_reason", "Reason")];

#[derive(Clone, Debug)]
pub(super) struct AcknowledgeLandedCostForm {
    pub(super) id: i64,
    pub(super) landed_cost_number: i64,
    pub(super) kind: LandedCostEventKind,
    pub(super) receipt_line_id: i64,
    pub(super) reason: String,
    pub(super) errors: ModalErrors,
}

pub(super) struct LandedCostExceptions {
    pub(super) columns: ListColumns,
    pub(super) rows: Vec<LandedCostEvent>,
    pub(super) total: u64,
    pub(super) open_count: usize,
    pub(super) company_id: Option<i64>,
    pub(super) acknowledge_modal: Option<AcknowledgeLandedCostForm>,
    pub(super) money: StockMoney,
}

impl LandedCostExceptions {
    pub(super) fn new() -> Result<Self> {
        let mut when = BuiltinColumn::new("when", "Effective");
        when.kind = ColumnType::Date;
        Ok(Self {
            columns: ListColumns::mount(
                "stock-landed-cost-exceptions",
                vec![
                    BuiltinColumn::new("landed_cost", "Landed cost"),
                    when,
                    BuiltinColumn::new("receipt", "Receipt"),
                    BuiltinColumn::new("amount", "Amount"),
                    BuiltinColumn::new("status", "Status"),
                    BuiltinColumn::new("detail", "Detail"),
                ],
            )
            .map_err(|_| Error::Internal)?,
            rows: Vec::new(),
            total: 0,
            open_count: 0,
            company_id: None,
            acknowledge_modal: None,
            money: StockMoney::default(),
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
            .landed_costs_count(
                db,
                ctx.scope,
                company_id,
                Some(LandedCostEventStatus::Exception),
                None,
            )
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
            "" => Some(LandedCostEventStatus::Exception),
            other => LandedCostEventStatus::parse(other),
        };
        let needle = {
            let trimmed = search.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed)
            }
        };
        let limit = page_size.max(1) as i64;
        let offset = ((page.saturating_sub(1)) * page_size.max(1)) as i64;
        let Some((rows, total)) = notice.take(
            ctx.inventory()
                .list_landed_costs_page(
                    db,
                    ctx.scope,
                    company_id,
                    status,
                    needle,
                    Some(limit),
                    Some(offset),
                )
                .await,
        )?
        else {
            return Ok(());
        };
        self.total = total;
        self.rows = rows;
        if counts {
            if status == Some(LandedCostEventStatus::Exception) && needle.is_none() {
                self.open_count = total as usize;
            } else if let Ok(count) = ctx
                .inventory()
                .landed_costs_count(
                    db,
                    ctx.scope,
                    company_id,
                    Some(LandedCostEventStatus::Exception),
                    None,
                )
                .await
            {
                self.open_count = count as usize;
            }
        }
        let _ = self.columns.load(&self.rows, |row| row.id.to_string());
        let codes: Vec<String> = self
            .rows
            .iter()
            .flat_map(|row| {
                [Some(&row.currency_code), row.settled_currency_code.as_ref()]
                    .into_iter()
                    .flatten()
            })
            .cloned()
            .collect();
        self.money = ctx.money(db, codes).await?;
        Ok(())
    }

    pub(super) fn handles_event(name: &str) -> bool {
        matches!(
            name,
            "landed_costs_grid"
                | "retry_landed_cost"
                | "open_acknowledge_landed_cost_exception"
                | "cancel_acknowledge_landed_cost_exception"
                | "acknowledge_landed_cost"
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
            "landed_costs_grid" => {
                grid(&mut self.columns, value)?;
                return Ok(false);
            }
            "cancel_acknowledge_landed_cost_exception" => {
                self.acknowledge_modal = None;
                return Ok(false);
            }
            _ => {}
        }

        if !ctx.can_enter_costs(db).await?
            || !ctx.can(db, crate::contributions::VALUATION_VIEW).await?
        {
            self.acknowledge_modal = None;
            notice.denied("resolve landed cost exceptions");
            return Ok(false);
        }
        let Some(company_id) = self.company_id.or(ctx.desk) else {
            notice.say("Select a company to manage landed cost exceptions.");
            return Ok(false);
        };

        match name {
            "retry_landed_cost" => {
                let Some(id) = record_id(value) else {
                    notice.say("Landed cost exception not found.");
                    return Ok(false);
                };
                let call = contract_call(
                    ctx.scope,
                    credential,
                    "retry_landed_cost",
                    LANDED_COST_RETRY,
                );
                let input = json!({
                    "company_id": company_id,
                    "landed_cost_event_id": id,
                });
                match ctx.pages.contracts.submit(db, &call, input).await {
                    Ok(_) => {
                        notice.saved("Landed cost retried and posted.");
                        Ok(true)
                    }
                    Err(error) => {
                        let errs = ModalErrors::from_contract_error(
                            error,
                            ACKNOWLEDGE_LANDED_COST_FIELDS,
                            "retry landed cost exceptions",
                        )?;
                        let first_field_msg = errs.fields.values().flatten().next().cloned();
                        if let Some(msg) = errs.banner.or(first_field_msg) {
                            notice.say(&msg);
                        }
                        Ok(false)
                    }
                }
            }
            "open_acknowledge_landed_cost_exception" => {
                let Some(id) = record_id(value) else {
                    notice.say("Landed cost exception not found.");
                    return Ok(false);
                };
                let Some(row) = notice.take(
                    ctx.inventory()
                        .get_landed_cost(db, ctx.scope, company_id, id)
                        .await,
                )?
                else {
                    return Ok(false);
                };
                self.acknowledge_modal = Some(AcknowledgeLandedCostForm {
                    id: row.id,
                    landed_cost_number: row.landed_cost_number,
                    kind: row.kind,
                    receipt_line_id: row.receipt_line_id,
                    reason: field(value, "reason").unwrap_or_default().to_owned(),
                    errors: ModalErrors::default(),
                });
                Ok(false)
            }
            "acknowledge_landed_cost" => {
                let posted = params::form_values_checked(
                    value,
                    "acknowledge_landed_cost",
                    params::FIELD_LIMIT,
                )
                .map_err(Error::refused)?;
                let Some(mut modal) = self.acknowledge_modal.take() else {
                    return Ok(false);
                };
                modal.reason = posted.get("reason").cloned().unwrap_or_default();
                let call = contract_call(
                    ctx.scope,
                    credential,
                    "acknowledge_landed_cost",
                    LANDED_COST_ACKNOWLEDGE,
                );
                let input = json!({
                    "company_id": company_id,
                    "landed_cost_event_id": modal.id,
                    "reason": modal.reason,
                });
                match ctx.pages.contracts.submit(db, &call, input).await {
                    Ok(_) => {
                        notice.saved("Landed cost exception dismissed.");
                        Ok(true)
                    }
                    Err(error) => {
                        modal.errors = ModalErrors::from_contract_error(
                            error,
                            ACKNOWLEDGE_LANDED_COST_FIELDS,
                            "dismiss landed cost exceptions",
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
