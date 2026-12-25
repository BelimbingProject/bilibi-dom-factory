//! Factory embed panel mounted on `/commerce/sales-orders/{id}`
//! (`EmbedContext::Record { kind: "commerce/sales.order" }`).
//!
//! Shows each staged line of a confirmed customer sales order, any linked
//! production orders (`RecordLink` + live status badge), and a one-click
//! **Open production order** action calling
//! `factory.production_execution.order.create` through `PageContracts`.
use super::{
    order_shared::{self as os, Stack},
    orders_sales_tab::suggest_sales_line_code,
    shared as s, Pages,
};
use crate::{contributions as caps, Order, StagedSalesOrderLine};
use bilibi_database::{Db, Error, Result};
use bilibi_tenancy::Scope;
use bilibi_ui::{
    Alert, BuiltinColumn, Button, ButtonVariant, Card, Cell, EmptyState, FlexRow, FlexTable, Html,
    ListColumns, RecordLink, SectionHeading, StatusKind, TableEmpty, NO_FLASH,
};
use serde_json::{json, Value};
use std::collections::HashMap;

pub(super) struct SalesOrderPanel {
    pages: Pages,
    framed: bool,
    sales_order_id: i64,
    company_id: Option<i64>,
    sales_status: String,
    lines: Vec<StagedSalesOrderLine>,
    linked_orders: Vec<Order>,
    columns: ListColumns,
    can_manage: bool,
    error: Option<String>,
    success: Option<String>,
}

impl SalesOrderPanel {
    pub(super) fn new(pages: &Pages, path: &HashMap<String, String>, framed: bool) -> Result<Self> {
        let sales_order_id = bilibi_ui::params::positive_id(path.get("id").map(String::as_str))
            .ok_or(Error::NotFound)?;
        let company_id = bilibi_ui::params::positive_id(path.get("company_id").map(String::as_str));
        let sales_status = path.get("status").cloned().unwrap_or_default();
        let columns = ListColumns::mount(
            "sales-order-production-table",
            vec![
                BuiltinColumn::new("line", "Line"),
                BuiltinColumn::new("description", "Item or description"),
                BuiltinColumn::new("quantity", "Ordered"),
                BuiltinColumn::new("orders", "Production orders"),
            ],
        )
        .map_err(|_| Error::Internal)?;
        Ok(Self {
            pages: pages.clone(),
            framed,
            sales_order_id,
            company_id,
            sales_status,
            lines: Vec::new(),
            linked_orders: Vec::new(),
            columns,
            can_manage: false,
            error: None,
            success: None,
        })
    }

    pub(super) async fn load(&mut self, db: &Db, scope: &Scope) -> Result<()> {
        self.error = None;
        self.lines.clear();
        self.linked_orders.clear();
        self.can_manage = s::can(db, scope, caps::MANAGE).await?;
        let reachable = s::companies(db, scope, caps::FLOOR_VIEW).await?;
        let company = self
            .company_id
            .filter(|id| reachable.contains(id))
            .or_else(|| s::one_company(scope, &reachable));
        let Some(company) = company else {
            return Ok(());
        };
        self.company_id = Some(company);
        if let Ok(lines) = os::refusal(
            self.pages
                .execution
                .list_staged_sales_order_lines(
                    db,
                    scope,
                    company,
                    Some(self.sales_order_id),
                    None,
                    true,
                    Some(200),
                )
                .await,
        )? {
            self.lines = lines;
        }
        if let Ok(orders) = os::refusal(
            self.pages
                .execution
                .list_orders_for_sales_order(db, scope, company, self.sales_order_id)
                .await,
        )? {
            self.linked_orders = orders;
        }
        self.columns
            .load(&self.lines, |l| l.line_number.to_string());
        Ok(())
    }

    pub(super) async fn event(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        payload: &Value,
    ) -> Result<()> {
        self.success = None;
        let kind = s::text(payload, "type");
        match kind {
            "clear-flash" => return Ok(()),
            "sales_prod_grid" => {
                let _ = self.columns.handle(
                    &bilibi_ui::params::string_values_checked(
                        payload,
                        bilibi_ui::params::FIELD_LIMIT,
                    )
                    .map_err(Error::refused)?,
                );
                return Ok(());
            }
            "open_sales_line_order" => {}
            _ => return Err(Error::Invalid),
        }
        if !s::can(db, scope, caps::MANAGE).await? {
            self.load(db, scope).await?;
            self.error = Some(bilibi_ui::forbidden("create production orders"));
            return Ok(());
        }
        let Some(company) = self.company_id else {
            self.error = Some("Choose a company first.".into());
            return Ok(());
        };
        let Some(line_no) = s::text(payload, "line")
            .parse::<i32>()
            .ok()
            .filter(|n| *n > 0)
        else {
            self.error = Some("Choose a sales order line.".into());
            return Ok(());
        };
        let Some(line) = self
            .lines
            .iter()
            .find(|l| l.line_number == line_no)
            .cloned()
        else {
            self.error = Some("Confirm the sales order before opening a production order.".into());
            return Ok(());
        };
        let code = suggest_sales_line_code(
            &line.sales_order_number,
            line.line_number,
            &self.linked_orders,
        );
        let input = json!({
            "company_id": company,
            "code": code,
            "kind": "order",
            "sales_order_id": line.sales_order_id,
            "sales_order_line_number": line.line_number,
        });
        match os::submit_contract(
            &self.pages.contracts,
            db,
            scope,
            credential,
            "open_sales_line_order",
            "factory.production_execution.order.create",
            &input,
        )
        .await?
        {
            Ok(_) => {
                self.load(db, scope).await?;
                self.success = Some(format!("Opened production order {code}."));
            }
            Err(message) => {
                self.load(db, scope).await?;
                self.error = Some(message);
            }
        }
        Ok(())
    }

    pub(super) fn view(&self) -> Result<String> {
        if self.lines.is_empty()
            && self.linked_orders.is_empty()
            && matches!(self.sales_status.as_str(), "draft" | "")
        {
            return Ok(String::new());
        }
        let mut flash = NO_FLASH;
        if let Some(success) = &self.success {
            flash.success = success;
        }
        let mut parts = Vec::new();
        if let Some(error) = &self.error {
            parts.push(s::render(Alert {
                kind: StatusKind::Error,
                id: "sales-order-production-error",
                class: "",
                body: Html::text(error),
            })?);
        }
        let mut rows = Vec::with_capacity(self.lines.len());
        for line in &self.lines {
            let line_key = line.line_number.to_string();
            let desc = line
                .description
                .as_deref()
                .filter(|d| !d.trim().is_empty())
                .or(line.product_code.as_deref())
                .unwrap_or("Custom line");
            let mut order_links = Html::EMPTY;
            let mut any_linked = false;
            for order in self
                .linked_orders
                .iter()
                .filter(|o| o.sales_order_line_number == Some(line.line_number))
            {
                if any_linked {
                    order_links.push(&Html::text(" · "));
                }
                any_linked = true;
                let oid = order.id.to_string();
                let href = format!("/factory/orders/{oid}");
                order_links.push(&s::render(RecordLink {
                    workspace: self.framed,
                    kind: crate::records::ORDER_RECORD_KIND,
                    record_id: &oid,
                    href: &href,
                    class: "font-medium text-link hover:underline",
                    body: Html::text(&order.code),
                })?);
                order_links.push(&Html::text(" "));
                order_links.push(&os::order_status_badge(order)?);
            }
            if !any_linked {
                order_links = Html::text("None yet");
            }
            let mut row = FlexRow::new(&line_key)
                .cell("line", Cell::text(format!("#{}", line.line_number)))
                .cell("description", Cell::text(desc))
                .cell(
                    "quantity",
                    Cell::text(format!(
                        "{} {}",
                        s::quantity(&line.ordered_quantity),
                        line.unit
                    )),
                )
                .slot("orders", order_links);
            row.dom_id = Some(format!("sales-order-prod-line-{}", line.line_number));
            if self.can_manage && line.sales_order_status != "cancelled" {
                row.actions = s::render(Button {
                    id: &format!("open-prod-order-line-{}", line.line_number),
                    variant: if any_linked {
                        ButtonVariant::Secondary
                    } else {
                        ButtonVariant::Primary
                    },
                    button_type: "button",
                    event: "open_sales_line_order",
                    name: "line",
                    value: &line_key,
                    body: Html::text(if any_linked {
                        "New production order"
                    } else {
                        "Create production order"
                    }),
                    ..Button::default()
                })?;
            }
            rows.push(row);
        }
        let none = rows.is_empty();
        let mut table = FlexTable::new(
            "sales-order-production-table",
            self.columns.flex_columns(),
            rows,
        )
        .phone_columns(&["line", "description", "quantity", "orders"]);
        table.zoom = self.columns.zoom;
        table.suggestions = self.columns.flex_suggestions();
        table.framed = false;
        table.event = "sales_prod_grid";
        table.actions = self.can_manage;
        table.caption = "Production orders for this sales order";
        if none {
            table.empty = Some(TableEmpty::State(EmptyState::missing(
                "No confirmed lines yet",
                "Confirm the sales order to open production orders from each line.",
            )));
        }
        parts.push(s::render(SectionHeading {
            id: "sales-order-production-heading",
            title: "Production orders",
            count: Some(self.linked_orders.len()),
            ..SectionHeading::default()
        })?);
        parts.push(s::render(Card {
            id: "sales-order-production-card",
            inner_class: "p-0",
            body: s::render(table)?,
            ..Card::default()
        })?);
        Ok(s::render(s::PageView {
            body: s::render(Stack { parts })?,
            error: Html::EMPTY,
            flash,
        })?
        .as_str()
        .to_owned())
    }
}
