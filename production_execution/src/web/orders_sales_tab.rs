//! Confirmed sales orders tab on `/factory/orders?tab=sales_orders` and
//! one-click job opening from staged customer order lines.
use super::{order_shared as os, orders_list::OrdersList, orders_list::PAGE_SIZES, shared as s};
use crate::{Order, StagedSalesOrderLine};
use bilibi_database::{Db, Result};
use bilibi_tenancy::Scope;
use bilibi_ui::{
    Button, ButtonVariant, Card, Cell, EmptyState, FilterToolbar, FlexRow, FlexTable, Html,
    PageCounts, Pagination, RecordLink, StatusKind, TableEmpty, ToolbarControl,
};
use serde_json::json;

/// Suggests a clean, unique manufacturing order code (`MO-<so>-<line>`) for a
/// customer sales order line, adding `-2`, `-3`, ... when earlier jobs exist on
/// the same line.
pub(super) fn suggest_sales_line_code(
    sales_order_number: &str,
    line_number: i32,
    existing_on_order: &[Order],
) -> String {
    let clean_so = sales_order_number.trim().trim_start_matches('#');
    let base = format!("MO-{clean_so}-{line_number}");
    let count_on_line = existing_on_order
        .iter()
        .filter(|o| o.sales_order_line_number == Some(line_number))
        .count();
    if count_on_line == 0 && !existing_on_order.iter().any(|o| o.code == base) {
        return base;
    }
    let mut seq = count_on_line + 1;
    loop {
        let candidate = format!("{base}-{seq}");
        if !existing_on_order.iter().any(|o| o.code == candidate) {
            return candidate;
        }
        seq += 1;
    }
}

pub(super) fn sales_line_description(line: &StagedSalesOrderLine) -> &str {
    line.description
        .as_deref()
        .filter(|d| !d.trim().is_empty())
        .or(line.product_code.as_deref())
        .unwrap_or("Custom line")
}

pub(super) fn linked_order_links(framed: bool, orders: &[&Order]) -> Result<Html> {
    if orders.is_empty() {
        return Ok(Html::text("None yet"));
    }
    let mut links = Html::EMPTY;
    for (idx, order) in orders.iter().enumerate() {
        if idx > 0 {
            links.push(&Html::text(" · "));
        }
        let oid = order.id.to_string();
        let href = format!("/factory/orders/{oid}");
        links.push(&s::render(RecordLink {
            workspace: framed,
            kind: crate::records::ORDER_RECORD_KIND,
            record_id: &oid,
            href: &href,
            class: "font-medium text-link hover:underline",
            body: Html::text(&order.code),
        })?);
        links.push(&Html::text(" "));
        links.push(&os::order_status_badge(order)?);
    }
    Ok(links)
}

pub(super) fn sales_line_key(sales_order_id: i64, line_number: i32) -> String {
    format!("{sales_order_id}:{line_number}")
}

pub(super) fn parse_sales_line_key(raw: &str) -> Option<(i64, i32)> {
    let (so, line) = raw.trim().split_once(':')?;
    let so_id = so.parse::<i64>().ok().filter(|n| *n > 0)?;
    let line_no = line.parse::<i32>().ok().filter(|n| *n > 0)?;
    Some((so_id, line_no))
}

pub(super) fn sales_line_choice_label(line: &StagedSalesOrderLine) -> String {
    let desc = line
        .description
        .as_deref()
        .filter(|d| !d.trim().is_empty())
        .or(line.product_code.as_deref())
        .unwrap_or("Custom line");
    format!(
        "#{} · Line {} — {} ({} {})",
        line.sales_order_number,
        line.line_number,
        desc,
        s::quantity(&line.ordered_quantity),
        line.unit
    )
}

impl OrdersList {
    pub(super) async fn open_from_sales_line_key(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        company: i64,
        raw_key: &str,
    ) -> Result<()> {
        let Some((so_id, line_no)) = parse_sales_line_key(raw_key) else {
            self.error = Some("Choose a confirmed sales order line.".into());
            return Ok(());
        };
        let Some(line) = self
            .staged_lines
            .iter()
            .find(|l| l.sales_order_id == so_id && l.line_number == line_no)
            .cloned()
        else {
            self.error = Some("Confirmed sales order line was not found.".into());
            return Ok(());
        };
        let existing = os::refusal(
            self.pages
                .execution
                .list_orders_for_sales_order(db, scope, company, so_id)
                .await,
        )?
        .unwrap_or_default();
        let code = suggest_sales_line_code(&line.sales_order_number, line.line_number, &existing);
        let input = json!({
            "company_id": company,
            "code": code,
            "kind": "order",
            "sales_order_id": so_id,
            "sales_order_line_number": line_no,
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
            Ok(result) => {
                let order_id = result["result"]["order"]["id"]
                    .as_i64()
                    .or_else(|| result["order"]["id"].as_i64());
                if let Some(id) = order_id {
                    self.redirect = Some(format!("/factory/orders/{id}"));
                    self.redirect_flash =
                        Some((StatusKind::Success, "Production order created.".into()));
                } else {
                    self.load(db, scope).await?;
                }
            }
            Err(message) => {
                self.error = Some(message);
            }
        }
        Ok(())
    }

    pub(super) fn render_sales_orders_tab(&self) -> Result<Vec<Html>> {
        let mut parts = Vec::new();
        parts.push(s::render(FilterToolbar::new(
            "sales-orders-filters",
            vec![ToolbarControl::search(
                "orders-search",
                "search",
                "Search",
                &self.list.search,
                "Search sales order, customer or description…",
            )],
        ))?);

        let mut rows = Vec::with_capacity(self.staged_lines.len());
        for line in &self.staged_lines {
            let key = sales_line_key(line.sales_order_id, line.line_number);
            let so_id_str = line.sales_order_id.to_string();
            let so_href = format!("/commerce/sales-orders/{so_id_str}");
            let so_link = s::render(RecordLink {
                workspace: self.framed,
                kind: "commerce.sales.order",
                record_id: &so_id_str,
                href: &so_href,
                class: "font-medium text-link hover:underline",
                body: Html::text(&format!("#{}", line.sales_order_number)),
            })?;
            let desc = sales_line_description(line);
            let linked: Vec<&Order> = self
                .sales_linked_orders
                .iter()
                .filter(|o| {
                    o.sales_order_id == Some(line.sales_order_id)
                        && o.sales_order_line_number == Some(line.line_number)
                })
                .collect();
            let linked_html = linked_order_links(self.framed, &linked)?;
            let due_text = line.eta.as_deref().unwrap_or("—");
            let mut row = FlexRow::new(&key)
                .slot("sales_order", so_link)
                .cell("line", Cell::text(format!("#{}", line.line_number)))
                .cell(
                    "customer",
                    Cell::text(line.customer_code.as_deref().unwrap_or("—")),
                )
                .cell("description", Cell::text(desc))
                .cell(
                    "quantity",
                    Cell::text(format!(
                        "{} {}",
                        s::quantity(&line.ordered_quantity),
                        line.unit
                    )),
                )
                .cell("eta", Cell::text(due_text))
                .slot("production_orders", linked_html);
            row.dom_id = Some(format!(
                "staged-sales-line-{}-{}",
                line.sales_order_id, line.line_number
            ));
            if self.can_manage {
                row.actions = s::render(Button {
                    id: &format!(
                        "open-order-sales-{}-{}",
                        line.sales_order_id, line.line_number
                    ),
                    variant: if linked.is_empty() {
                        ButtonVariant::Primary
                    } else {
                        ButtonVariant::Secondary
                    },
                    button_type: "button",
                    event: "open_sales_line_order",
                    name: "sales_line",
                    value: &key,
                    body: Html::text(if linked.is_empty() {
                        "Create order"
                    } else {
                        "New order"
                    }),
                    ..Button::default()
                })?;
            }
            rows.push(row);
        }
        let none = rows.is_empty();
        let mut table = FlexTable::new(
            "confirmed-sales-lines-table",
            self.sales_columns.flex_columns(),
            rows,
        )
        .phone_columns(&[
            "sales_order",
            "line",
            "description",
            "quantity",
            "production_orders",
        ]);
        table.zoom = self.sales_columns.zoom;
        table.suggestions = self.sales_columns.flex_suggestions();
        table.framed = false;
        table.event = "sales_grid";
        table.actions = self.can_manage;
        table.caption = "Confirmed sales order lines";
        let mut table = table.pagination(Pagination::new(
            "sales-orders-pagination",
            PageCounts::new(self.list.page, self.list.page_size, self.sales_total),
            &PAGE_SIZES,
        ));
        if none {
            let empty = if self.sales_needs_company {
                EmptyState::missing(
                    "Choose a company",
                    "Switch to one company to see the confirmed sales orders.",
                )
            } else if self.list.search.trim().is_empty() {
                EmptyState::missing(
                    "No confirmed sales orders",
                    "Confirm a customer sales order, or click New order to open a standalone custom job.",
                )
            } else {
                EmptyState::missing(
                    "No matching sales order lines",
                    "Try a different sales order number, customer or description.",
                )
            };
            table.empty = Some(TableEmpty::State(empty));
        }
        parts.push(s::render(Card {
            id: "confirmed-sales-orders-card",
            inner_class: "p-0",
            body: s::render(table)?,
            ..Card::default()
        })?);
        Ok(parts)
    }
}
