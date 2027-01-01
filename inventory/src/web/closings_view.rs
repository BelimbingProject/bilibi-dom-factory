//! HTML rendering for `/factory/closings` (`Closings`): live WACD closing
//! preview, Close period / Post recalculation modal, recorded runs list and
//! immutable closing-run detail inspection.
use super::{
    action, buttons,
    closings::{
        CloseModalDraft, Closings, PriorBlock, CLOSING_FIELDS, DESCRIPTION, MONTHS, PAGE_SIZES,
    },
    primary, render, text,
    valuation_shared::{
        date_cell, display_context, format_money, format_unit_cost, format_value, instant_cell,
        instant_view, month_label, period_label, quantity_with_unit, shown_totals,
    },
    Ctx,
};
use crate::{money::StockMoney, ClosingPreviewLine, PeriodClosing};
use bilibi_database::{Db, Result};
use bilibi_datetime::DisplayContext;
use bilibi_ui::{
    choices, list_state::PageCounts, status_badge, Alert, BackLink, BadgeKind, Button,
    ButtonVariant, Card, Cell, EmptyState, Fact, Facts, Field, FlashGroup, FlexRow, FlexTable,
    Form, Header, Html, IconButton, InputKind, Modal, ModalWidth, PageVariant, Pagination,
    SectionHeading, StatItem, StatStrip, StatusKind, TableEmpty,
};
use std::collections::BTreeSet;

impl Closings {
    pub(super) async fn render(&mut self, db: &Db, ctx: &Ctx<'_>) -> Result<String> {
        let manage = ctx.can_enter_costs(db).await?;
        let display = display_context(ctx.pages, db, ctx.scope).await?;

        let mut content = render(BackLink {
            href: "/factory/valuation",
            id: "closings-back",
            title: "Inventory valuation",
            class: "mb-2",
        })?;
        content.push(&render(Header {
            title: text("Period closings"),
            subtitle: DESCRIPTION,
            ..Header::default()
        })?);
        if let Some(err) = &self.notice.error {
            content.push(&render(Alert {
                kind: StatusKind::Error,
                id: "closings-error",
                class: "mt-4",
                body: text(err),
            })?);
        }

        content.push(&self.render_period_selector()?);
        content.push(&self.render_preview_section(&display, manage)?);
        content.push(&self.render_runs_section(&display)?);

        if let Some(closing) = &self.inspected.clone() {
            content.push(&self.render_inspected_closing(&display, closing)?);
        }
        if let Some(draft) = &self.modal {
            content.push(&Self::render_close_modal(&display, &self.money, draft)?);
        }

        let mut html = render(FlashGroup {
            id: "flash-group",
            flash: self.notice.flash_map(),
        })?;
        html.push(&render(bilibi_ui::Page {
            id: "closings-index",
            variant: PageVariant::List,
            body: content,
            ..bilibi_ui::Page::default()
        })?);
        Ok(html.as_str().to_owned())
    }

    fn render_period_selector(&self) -> Result<Html> {
        let (last_year, last_month) = self.latest_completed;
        let today_year = last_year + i32::from(last_month == 12);
        let mut years: BTreeSet<i32> = ((today_year - 3)..=today_year).collect();
        years.insert(self.period_year);
        for run in &self.runs {
            years.insert(run.period_year);
        }
        let year_choices: Vec<(String, String)> = years
            .into_iter()
            .map(|y| (y.to_string(), y.to_string()))
            .collect();

        let mut fields = render(
            Field::in_form("period", "year")
                .label("Year")
                .kind(InputKind::Select)
                .value(self.period_year.to_string())
                .options(choices(&year_choices))
                .wrapper_class("mb-0"),
        )?;
        fields.push(&render(
            Field::in_form("period", "month")
                .label("Month")
                .kind(InputKind::Select)
                .value(self.period_month.to_string())
                .options(choices(&MONTHS))
                .wrapper_class("mb-0"),
        )?);

        let form = render(Form {
            id: "closings-period-form",
            event: "select_period",
            change: true,
            class: "grid grid-cols-1 gap-3 sm:grid-cols-2",
            body: fields,
            ..Form::default()
        })?;
        render(Card {
            id: "closings-period-card",
            title: "Selected period",
            class: "mt-4",
            body: form,
            ..Card::default()
        })
    }

    fn render_preview_section(&mut self, display: &DisplayContext, manage: bool) -> Result<Html> {
        let selected_label = month_label(display, self.period_year, self.period_month);
        if let Some(block) = &self.prior_block {
            let (badge, alert_kind, target_period, message) = match block {
                PriorBlock::Open(period) => {
                    let p_label = period_label(display, period);
                    (
                        status_badge(BadgeKind::Warning, "Blocked by earlier month"),
                        StatusKind::Warning,
                        period.clone(),
                        format!(
                            "Close {p_label} before closing {selected_label}, because closing stock values carry forward month by month."
                        ),
                    )
                }
                PriorBlock::NeedsRecalculation(period) => {
                    let p_label = period_label(display, period);
                    (
                        status_badge(BadgeKind::Warning, "Blocked by earlier month"),
                        StatusKind::Warning,
                        period.clone(),
                        format!(
                            "Recalculate {p_label} before closing {selected_label}, because a back-dated cost entry changed the opening stock value."
                        ),
                    )
                }
                PriorBlock::NotEnded => {
                    let (ly, lm) = self.latest_completed;
                    (
                        status_badge(BadgeKind::Neutral, "Not ended yet"),
                        StatusKind::Info,
                        format!("{ly:04}-{lm:02}"),
                        format!(
                            "{selected_label} has not ended yet. Only completed calendar months can be closed."
                        ),
                    )
                }
            };
            let jump_label = format!("Open {}", period_label(display, &target_period));
            let jump = render(Button {
                id: "closings-open-prior",
                button_type: "button",
                event: "jump_period",
                name: "period",
                value: &target_period,
                class: "mt-2",
                body: text(&jump_label),
                ..Button::default()
            })?;
            let mut alert_body = Html::text(&message);
            alert_body.push(&Html::text(" "));
            alert_body.push(&jump);
            let mut out = render(SectionHeading {
                id: "closings-preview-heading",
                title: &format!("Closing preview · {selected_label}"),
                class: "mt-6",
                title_actions: badge,
                ..SectionHeading::default()
            })?;
            out.push(&render(Alert {
                kind: alert_kind,
                id: "closings-prior-period-alert",
                class: "mt-3",
                body: alert_body,
            })?);
            return Ok(out);
        }

        let Some(preview) = &self.preview.clone() else {
            return Ok(Html::EMPTY);
        };

        let badge = if preview.already_current {
            status_badge(
                BadgeKind::Success,
                &format!(
                    "Closed · Run #{}",
                    preview.next_run_number.saturating_sub(1)
                ),
            )
        } else if preview.needs_recalculation {
            status_badge(
                BadgeKind::Warning,
                &format!("Needs recalculation · Run #{}", preview.next_run_number),
            )
        } else {
            status_badge(BadgeKind::Neutral, "Open")
        };

        let can_close = manage && !preview.already_current;
        let heading_actions = if can_close {
            primary(
                "open-close-period",
                if preview.next_run_number > 1 {
                    "Post recalculation"
                } else {
                    "Close period"
                },
                "open_close_modal",
            )?
        } else {
            Html::EMPTY
        };

        let mut out = render(SectionHeading {
            id: "closings-preview-heading",
            title: &format!("Closing preview · {selected_label}"),
            class: "mt-6",
            title_actions: badge,
            actions: heading_actions,
            ..SectionHeading::default()
        })?;

        let closing_totals_text = shown_totals(
            &self.money,
            preview
                .lines
                .iter()
                .map(|l| (l.currency_code.as_str(), l.closing_value.as_str())),
        )?;
        out.push(&render(StatStrip {
            id: "closings-preview-stats",
            title: "Preview figures",
            items: vec![
                StatItem::number("Materials in scope", preview.lines.len()),
                StatItem::number("Planned adjustments", preview.adjustments.len()),
                StatItem::number("Closing stock value", closing_totals_text),
            ],
            ..StatStrip::default()
        })?);

        let _ = self
            .preview_columns
            .load(&preview.lines, |l| l.item_id.to_string());
        let line_rows = preview
            .lines
            .iter()
            .map(|l| Self::preview_line_row(&self.money, l, "preview"))
            .collect::<Vec<_>>();
        let mut line_table = FlexTable::new(
            "closing-preview-lines-table",
            self.preview_columns.flex_columns(),
            line_rows,
        )
        .phone_columns(&[
            "title",
            "sku",
            "closing_qty",
            "closing_unit_cost",
            "closing_value",
        ]);
        line_table.event = "preview_grid";
        line_table.zoom = self.preview_columns.zoom;
        line_table.suggestions = self.preview_columns.flex_suggestions();
        line_table.caption = "Monthly material valuation preview";
        line_table.framed = false;
        if preview.lines.is_empty() {
            line_table.empty = Some(TableEmpty::State(EmptyState::missing(
                "No stock activity in this period",
                if can_close {
                    "Select a completed month with stock balances or movements, or close this empty month to advance the calendar."
                } else {
                    "Select a completed month with stock balances or movements."
                },
            )));
        }
        out.push(&render(Card {
            id: "closing-preview-lines-card",
            title: "Material valuation preview",
            inner_class: "p-0",
            class: "mt-4",
            body: render(line_table)?,
            ..Card::default()
        })?);

        let planned: Vec<_> = preview
            .adjustments
            .iter()
            .map(|a| (a, "Period adjustment"))
            .chain(
                preview
                    .open_revaluations
                    .iter()
                    .map(|a| (a, "Open-period revaluation")),
            )
            .collect();
        if !planned.is_empty() {
            let _ = self
                .planned_adj_columns
                .load(&planned, |(a, _)| a.transaction_entry_id.to_string());
            let adj_rows = planned
                .iter()
                .map(|(a, effect)| {
                    let mut row = FlexRow::new(a.transaction_entry_id.to_string())
                        .cell("effect", Cell::text(*effect))
                        .cell("effective_date", date_cell(display, &a.effective_date))
                        .cell("sku", Cell::text(&a.sku))
                        .cell("location", Cell::text(&a.location_code))
                        .cell(
                            "entry",
                            Cell::text(format!(
                                "Tx #{} · Entry #{}",
                                a.transaction_id, a.transaction_entry_id
                            )),
                        )
                        .cell(
                            "booked",
                            Cell::text(format_money(
                                &self.money,
                                &a.booked_extended_cost,
                                &a.currency_code,
                            )),
                        )
                        .cell(
                            "recalculated",
                            Cell::text(format_money(
                                &self.money,
                                &a.recalculated_extended_cost,
                                &a.currency_code,
                            )),
                        )
                        .cell(
                            "delta",
                            Cell::text(format_money(
                                &self.money,
                                &a.adjustment_extended_cost,
                                &a.currency_code,
                            )),
                        );
                    row.dom_id = Some(format!("planned-adj-{}", a.transaction_entry_id));
                    row
                })
                .collect::<Vec<_>>();
            let mut adj_table = FlexTable::new(
                "closing-planned-adjustments-table",
                self.planned_adj_columns.flex_columns(),
                adj_rows,
            )
            .phone_columns(&["sku", "delta", "location", "effective_date", "effect"]);
            adj_table.event = "planned_adj_grid";
            adj_table.zoom = self.planned_adj_columns.zoom;
            adj_table.suggestions = self.planned_adj_columns.flex_suggestions();
            adj_table.caption = "Planned period adjustments and open-period revaluations";
            adj_table.framed = false;
            out.push(&render(Card {
                id: "closing-planned-adjustments-card",
                title: "Planned cost changes",
                inner_class: "p-0",
                class: "mt-4",
                body: render(adj_table)?,
                ..Card::default()
            })?);
        }
        Ok(out)
    }

    fn render_runs_section(&mut self, display: &DisplayContext) -> Result<Html> {
        let mut out = render(SectionHeading {
            id: "closing-runs-heading",
            title: "Closing runs",
            count: Some(self.total_runs as usize),
            class: "mt-8",
            ..SectionHeading::default()
        })?;

        let counts = PageCounts::new(self.list.page, self.list.page_size, self.total_runs);
        let _ = self.runs_columns.load(&self.runs, |r| r.id.to_string());

        let rows = self
            .runs
            .iter()
            .map(|r| {
                let status = if r.superseded_by_closing_id.is_some() {
                    status_badge(BadgeKind::Neutral, "Superseded")
                } else if r.needs_recalculation {
                    status_badge(BadgeKind::Warning, "Needs recalculation")
                } else {
                    status_badge(BadgeKind::Success, "Current")
                };
                let totals = shown_totals(
                    &self.money,
                    self.run_values
                        .iter()
                        .filter(|(id, ..)| *id == r.id)
                        .map(|(_, code, value)| (code.as_str(), value.as_str())),
                )?;
                let mut row = FlexRow::new(r.id.to_string())
                    .cell(
                        "period",
                        Cell::text(month_label(display, r.period_year, r.period_month)),
                    )
                    .cell("run", Cell::text(format!("#{}", r.run_number)))
                    .slot("status", status)
                    .cell("lines", Cell::text(r.line_count.to_string()))
                    .cell("adjustments", Cell::text(r.adjustment_count.to_string()))
                    .cell("closing_totals", Cell::text(totals))
                    .cell("recorded_at", instant_cell(display, r.recorded_at));
                row.dom_id = Some(format!("closing-run-{}", r.id));
                row.actions = render(IconButton {
                    id: &format!("inspect-closing-{}", r.id),
                    event: "inspect_closing",
                    name: "id",
                    value: &r.id.to_string(),
                    ..IconButton::new("eye", "Inspect closing run")
                })?;
                Ok(row)
            })
            .collect::<Result<Vec<_>>>()?;

        let mut flex = FlexTable::new("closing-runs-table", self.runs_columns.flex_columns(), rows)
            .phone_columns(&[
                "period",
                "status",
                "closing_totals",
                "run",
                "lines",
                "adjustments",
            ])
            .pagination(Pagination {
                filters_event: "runs_page_size",
                ..Pagination::new("closing-runs-pagination", counts, &PAGE_SIZES)
            });
        flex.event = "runs_grid";
        flex.zoom = self.runs_columns.zoom;
        flex.suggestions = self.runs_columns.flex_suggestions();
        flex.caption = "Recorded monthly closing runs";
        flex.framed = false;
        flex.actions = true;
        if self.runs.is_empty() {
            flex.empty = Some(TableEmpty::State(EmptyState::missing(
                "No closing runs recorded",
                "Close a finished month to record stock value.",
            )));
        }

        out.push(&render(Card {
            id: "closing-runs-card",
            inner_class: "p-0",
            class: "mt-4",
            body: render(flex)?,
            ..Card::default()
        })?);
        Ok(out)
    }

    fn render_inspected_closing(
        &mut self,
        display: &DisplayContext,
        closing: &PeriodClosing,
    ) -> Result<Html> {
        let s = &closing.summary;
        let label = month_label(display, s.period_year, s.period_month);
        let status = if s.superseded_by_closing_id.is_some() {
            status_badge(BadgeKind::Neutral, "Superseded")
        } else if s.needs_recalculation {
            status_badge(BadgeKind::Warning, "Needs recalculation")
        } else {
            status_badge(BadgeKind::Success, "Current")
        };

        let mut out = render(SectionHeading {
            id: "closing-detail-heading",
            title: &format!("{label} · Run #{}", s.run_number),
            class: "mt-8",
            title_actions: status,
            actions: action(
                "closing-detail-close",
                "Close run detail",
                "close_closing_detail",
                None,
            )?,
            ..SectionHeading::default()
        })?;

        let recorded_html = instant_view(display, "closing-detail-recorded-at", s.recorded_at)?;
        let lineage = match (s.supersedes_closing_id, s.superseded_by_closing_id) {
            (None, None) => "Initial run (current)".to_owned(),
            (Some(prev), None) => format!("Supersedes closing #{prev} (current)"),
            (None, Some(next)) => format!("Superseded by closing #{next}"),
            (Some(prev), Some(next)) => {
                format!("Supersedes closing #{prev} · Superseded by closing #{next}")
            }
        };
        let facts = Facts {
            id: "closing-detail-facts",
            items: vec![
                Fact {
                    title: "Period",
                    id: "closing-detail-period",
                    value: text(&label),
                },
                Fact {
                    title: "Run",
                    id: "closing-detail-run",
                    value: text(&format!("Run #{}", s.run_number)),
                },
                Fact {
                    title: "Lineage",
                    id: "closing-detail-lineage",
                    value: text(&lineage),
                },
                Fact {
                    title: "Timezone",
                    id: "closing-detail-timezone",
                    value: text(&s.timezone),
                },
                Fact {
                    title: "Recorded at",
                    id: "closing-detail-recorded",
                    value: recorded_html,
                },
                Fact {
                    title: "Request ID",
                    id: "closing-detail-request-id",
                    value: text(&s.request_id),
                },
                Fact {
                    title: "Note",
                    id: "closing-detail-note",
                    value: text(s.note.as_deref().unwrap_or("—")),
                },
            ],
        };
        out.push(&render(Card {
            id: "closing-detail-facts-card",
            title: "Closing run details",
            class: "mt-4",
            body: render(facts)?,
            ..Card::default()
        })?);

        let _ = self
            .run_lines_columns
            .load(&closing.lines, |l| l.id.to_string());
        let line_rows = closing
            .lines
            .iter()
            .map(|l| Self::preview_line_row(&self.money, &l.line, "run"))
            .collect::<Vec<_>>();
        let mut line_table = FlexTable::new(
            "closing-run-lines-table",
            self.run_lines_columns.flex_columns(),
            line_rows,
        )
        .phone_columns(&[
            "title",
            "sku",
            "closing_qty",
            "closing_unit_cost",
            "closing_value",
        ]);
        line_table.event = "closing_lines_grid";
        line_table.zoom = self.run_lines_columns.zoom;
        line_table.suggestions = self.run_lines_columns.flex_suggestions();
        line_table.caption = "Recorded material summary lines";
        line_table.framed = false;
        out.push(&render(Card {
            id: "closing-run-lines-card",
            title: "Material summary",
            inner_class: "p-0",
            class: "mt-4",
            body: render(line_table)?,
            ..Card::default()
        })?);

        let _ = self
            .run_adj_columns
            .load(&closing.adjustments, |a| a.id.to_string());
        let adj_rows = closing
            .adjustments
            .iter()
            .map(|a| {
                let mut row = FlexRow::new(a.id.to_string())
                    .cell("effective_date", date_cell(display, &a.effective_date))
                    .cell("sku", Cell::text(&a.sku))
                    .cell("location", Cell::text(&a.location_code))
                    .cell(
                        "entry",
                        Cell::text(format!(
                            "Tx #{} · Entry #{}",
                            a.transaction_id, a.transaction_entry_id
                        )),
                    )
                    .cell(
                        "unit_cost",
                        Cell::text(format_unit_cost(
                            &self.money,
                            &a.unit_cost,
                            &a.currency_code,
                            &a.native_unit.code,
                        )),
                    )
                    .cell(
                        "delta",
                        Cell::text(format_money(
                            &self.money,
                            &a.extended_cost,
                            &a.currency_code,
                        )),
                    );
                row.dom_id = Some(format!("closing-adj-{}", a.id));
                row
            })
            .collect::<Vec<_>>();
        let mut adj_table = FlexTable::new(
            "closing-run-adjustments-table",
            self.run_adj_columns.flex_columns(),
            adj_rows,
        )
        .phone_columns(&["sku", "delta", "unit_cost", "location", "effective_date"]);
        adj_table.event = "closing_adj_grid";
        adj_table.zoom = self.run_adj_columns.zoom;
        adj_table.suggestions = self.run_adj_columns.flex_suggestions();
        adj_table.caption = "Posted period cost adjustments";
        adj_table.framed = false;
        if closing.adjustments.is_empty() {
            adj_table.empty = Some(TableEmpty::State(EmptyState::missing(
                "No period adjustments posted",
                "Booked stock values already matched recalculated average cost values for every entry in this run.",
            )));
        }
        out.push(&render(Card {
            id: "closing-run-adjustments-card",
            title: "Posted adjustments",
            inner_class: "p-0",
            class: "mt-4",
            body: render(adj_table)?,
            ..Card::default()
        })?);
        Ok(out)
    }

    fn preview_line_row(money: &StockMoney, l: &ClosingPreviewLine, prefix: &str) -> FlexRow {
        let title = if l.title.trim().is_empty() {
            &l.sku
        } else {
            &l.title
        };
        let mut row = FlexRow::new(l.item_id.to_string())
            .cell("sku", Cell::text(&l.sku))
            .cell("title", Cell::text(title))
            .cell(
                "opening",
                Cell::text(format_value(money, &l.opening_value, &l.currency_code)),
            )
            .cell(
                "inflows",
                Cell::text(format_money(money, &l.inflow_value, &l.currency_code)),
            )
            .cell(
                "issues",
                Cell::text(format_money(money, &l.issue_value, &l.currency_code)),
            )
            .cell(
                "adjustment",
                Cell::text(format_money(money, &l.adjustment_value, &l.currency_code)),
            )
            .cell(
                "closing_qty",
                Cell::text(quantity_with_unit(&l.closing_quantity, &l.native_unit.code)),
            )
            .cell(
                "closing_unit_cost",
                Cell::text(format_unit_cost(
                    money,
                    &l.closing_unit_cost,
                    &l.currency_code,
                    &l.native_unit.code,
                )),
            )
            .cell(
                "closing_value",
                Cell::text(format_value(money, &l.closing_value, &l.currency_code)),
            );
        row.dom_id = Some(format!("closing-{prefix}-line-{}", l.item_id));
        row
    }

    fn render_close_modal(
        display: &DisplayContext,
        money: &StockMoney,
        draft: &CloseModalDraft,
    ) -> Result<Html> {
        let is_recalc = draft.next_run_number > 1;
        let label = month_label(display, draft.period_year, draft.period_month);
        let title = if is_recalc {
            "Post recalculation"
        } else {
            "Close period"
        };
        let description = format!(
            "{label} · Run #{} ({} timezone) · {} material(s), {} planned adjustment(s), closing value {}. Recording locks this month.",
            draft.next_run_number,
            draft.timezone,
            draft.line_count,
            draft.adjustment_count,
            draft.totals,
        );

        let mut fields = draft.errors.render_feedback(
            "close-period-error-summary",
            "close-period-error-alert",
            CLOSING_FIELDS,
        )?;
        if !draft.open_revaluations.is_empty() {
            fields.push(&render(StatStrip {
                id: "close-period-open-revaluations",
                title: "Open-period revaluations",
                items: draft
                    .open_revaluations
                    .iter()
                    .map(|a| {
                        StatItem::number(
                            format!(
                                "{} · {} · Entry #{}",
                                a.sku, a.effective_date, a.transaction_entry_id
                            ),
                            format_money(money, &a.adjustment_extended_cost, &a.currency_code),
                        )
                    })
                    .collect(),
                ..StatStrip::default()
            })?);
        }
        fields.push(&render(
            Field::in_form("closing", "preview_digest")
                .kind(InputKind::Hidden)
                .value(&draft.preview_digest),
        )?);
        let mut note_field = Field::in_form("closing", "note")
            .label("Closing note")
            .kind(InputKind::Textarea)
            .value(&draft.note)
            .hint(if is_recalc {
                "Required when recalculating an already closed month."
            } else {
                "Optional note recorded on this closing run."
            })
            .errors(draft.errors.field_errors("note", "Closing note"));
        if is_recalc {
            note_field = note_field.required();
        }
        fields.push(&render(note_field)?);

        let form_actions = buttons(vec![
            render(Button {
                variant: ButtonVariant::Primary,
                id: "close-period-submit",
                button_type: "submit",
                working: "Recording…",
                body: text(title),
                ..Button::default()
            })?,
            action("close-period-cancel", "Cancel", "cancel_close_modal", None)?,
        ])?;

        let form = render(Form {
            id: "close-period-form",
            event: "commit_closing",
            body: fields,
            actions: form_actions,
            ..Form::default()
        })?;

        render(Modal {
            id: "close-period-modal",
            title,
            description: &description,
            cancel_event: "cancel_close_modal",
            width: ModalWidth::Narrow,
            close_icon: true,
            body: form,
            ..Modal::default()
        })
    }
}
