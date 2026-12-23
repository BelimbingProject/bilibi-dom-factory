//! Shared presentation, date/money formatting and contract-refusal helpers for
//! the Inventory Valuation and Period Closings pages.
use super::{render, Pages};
use crate::{money::StockMoney, CostEntryKind, CostSource, Decimal};
use bilibi_agent_api::page::Call;
use bilibi_database::{Db, Error, Result};
use bilibi_datetime::{DisplayContext, Format, Precision};
use bilibi_tenancy::Scope;
use bilibi_ui::{
    error_sentence, status_badge, Alert, BadgeKind, Cell, ErrorSummary, Html, Instant, InstantView,
    StatusKind,
};
use std::{collections::BTreeMap, time::SystemTime};

pub(super) async fn display_context(
    pages: &Pages,
    db: &Db,
    scope: &Scope,
) -> Result<DisplayContext> {
    let client = db.get().await?;
    let locale = pages.locales.resolve(&**client, scope, None).await?.locale;
    pages
        .display
        .display(&**client, scope, scope.current_company(), locale)
        .await
}

pub(super) fn contract_call<'a>(
    scope: &'a Scope,
    credential: &'a str,
    event: &'a str,
    contract: &'static str,
) -> Call<'a> {
    Call {
        scope,
        credential,
        service: super::SERVICE,
        event,
        contract,
    }
}

pub(super) fn next_request_id(prefix: &str) -> String {
    format!("{prefix}:{}", jiff::Timestamp::now().as_nanosecond())
}

/// Arbitrary-precision decimal string stripped of trailing fractional zeros
/// with thousands `,` grouping so 36-digit ledger quantities display cleanly
/// without `Decimal` overflow.
pub(super) fn format_quantity(raw: &str) -> String {
    let trimmed = raw.trim();
    let normalized = if trimmed.contains('.') {
        let stripped = trimmed.trim_end_matches('0').trim_end_matches('.');
        if stripped.is_empty() || stripped == "-0" {
            "0"
        } else {
            stripped
        }
    } else if trimmed == "-0" || trimmed.is_empty() {
        "0"
    } else {
        trimmed
    };
    group_quantity(normalized)
}

fn group_quantity(normalized: &str) -> String {
    let (sign, rest) = if let Some(s) = normalized.strip_prefix('-') {
        ("-", s)
    } else if let Some(s) = normalized.strip_prefix('+') {
        ("+", s)
    } else {
        ("", normalized)
    };
    let (int_part, frac_part) = match rest.split_once('.') {
        Some((i, f)) => (i, Some(f)),
        None => (rest, None),
    };
    let mut out = String::with_capacity(
        sign.len() + int_part.len() + int_part.len() / 3 + frac_part.map_or(0, |f| f.len() + 1),
    );
    out.push_str(sign);
    if int_part.len() > 3 && int_part.bytes().all(|b| b.is_ascii_digit()) {
        for (idx, ch) in int_part.chars().enumerate() {
            if idx > 0 && (int_part.len() - idx).is_multiple_of(3) {
                out.push(',');
            }
            out.push(ch);
        }
    } else {
        out.push_str(int_part);
    }
    if let Some(frac) = frac_part {
        out.push('.');
        out.push_str(frac);
    }
    out
}

pub(super) fn quantity_with_unit(raw: &str, unit_code: &str) -> String {
    let qty = format_quantity(raw);
    if unit_code.is_empty() {
        qty
    } else {
        format!("{qty} {unit_code}")
    }
}

/// A stock value as it stands, in its currency's units.
pub(super) fn format_value(money: &StockMoney, raw: &str, currency: &str) -> String {
    format_amount(money, raw, currency, bilibi_locale::money)
}

/// A booked figure, or a change to one: never rounded again, so one booked
/// before stock values were rounded shows every digit it holds.
pub(super) fn format_money(money: &StockMoney, raw: &str, currency: &str) -> String {
    format_amount(money, raw, currency, bilibi_locale::money_in_full)
}

fn format_amount(
    money: &StockMoney,
    raw: &str,
    currency: &str,
    shown: fn(Decimal, u32) -> String,
) -> String {
    let formatted = match (Decimal::from_str_exact(raw.trim()), money.places(currency)) {
        (Ok(amount), Some(places)) => shown(amount, places.get()),
        // money-rounding: a code the currency list does not hold has no decimals, so every digit held is shown.
        (Ok(amount), None) => bilibi_locale::money_in_full(amount, 0),
        (Err(_), _) => format_quantity(raw),
    };
    if currency.is_empty() {
        formatted
    } else {
        format!("{formatted} {currency}")
    }
}

pub(super) fn format_unit_cost(
    money: &StockMoney,
    raw: &str,
    currency: &str,
    unit_code: &str,
) -> String {
    let formatted = format_amount(money, raw, currency, bilibi_locale::unit_price);
    if unit_code.is_empty() {
        formatted
    } else {
        format!("{formatted} / {unit_code}")
    }
}

pub(super) fn format_date(display: &DisplayContext, iso: &str) -> String {
    iso.parse::<jiff::civil::Date>()
        .map(|date| display.render_date(date))
        .unwrap_or_else(|_| iso.to_owned())
}

pub(super) fn date_cell(display: &DisplayContext, iso: &str) -> Cell {
    match iso.parse::<jiff::civil::Date>() {
        Ok(date) => Cell::date(iso, &display.render_date(date)),
        Err(_) => Cell::text(iso),
    }
}

pub(super) fn month_label(display: &DisplayContext, year: i32, month: i32) -> String {
    match (i16::try_from(year), i8::try_from(month)) {
        (Ok(y), Ok(m)) => jiff::civil::Date::new(y, m, 1)
            .map(|date| display.month_label(date))
            .unwrap_or_else(|_| format!("{year:04}-{month:02}")),
        _ => format!("{year:04}-{month:02}"),
    }
}

pub(super) fn period_label(display: &DisplayContext, period: &str) -> String {
    let Some((y, m)) = period.split_once('-') else {
        return period.to_owned();
    };
    match (y.parse::<i32>(), m.parse::<i32>()) {
        (Ok(year), Ok(month)) => month_label(display, year, month),
        _ => period.to_owned(),
    }
}

pub(super) fn instant_value(display: &DisplayContext, at: SystemTime) -> Option<Instant> {
    let ts = jiff::Timestamp::try_from(at).ok()?;
    let rendered = display.render(ts, Format::DateTime, Precision::Minute);
    Some(Instant::new(
        &rendered.iso,
        &rendered.text,
        &rendered.company,
        &rendered.utc,
        rendered.mode.as_str(),
    ))
}

pub(super) fn instant_cell(display: &DisplayContext, at: SystemTime) -> Cell {
    match instant_value(display, at) {
        Some(instant) => Cell::instant(instant),
        None => Cell::text("—"),
    }
}

pub(super) fn instant_view(display: &DisplayContext, id: &str, at: SystemTime) -> Result<Html> {
    match instant_value(display, at) {
        Some(instant) => render(InstantView {
            id,
            instant: &instant,
        }),
        None => Ok(Html::text("—")),
    }
}

pub(super) fn entry_kind_badge(kind: CostEntryKind) -> Html {
    match kind {
        CostEntryKind::Posting => status_badge(BadgeKind::Neutral, "Posting"),
        CostEntryKind::CostBasis => status_badge(BadgeKind::Success, "Cost basis"),
        CostEntryKind::Revaluation => status_badge(BadgeKind::Warning, "Average cost revaluation"),
        CostEntryKind::PeriodAdjustment => status_badge(BadgeKind::Warning, "Period adjustment"),
        CostEntryKind::LandedCost => status_badge(BadgeKind::Success, "Landed cost"),
    }
}

pub(super) fn cost_source_label(source: CostSource) -> &'static str {
    match source {
        CostSource::Explicit => "Explicit cost",
        CostSource::DerivedTransform => "Derived transform",
        CostSource::WacdIssue => "Average cost issue",
        CostSource::Transfer => "Transfer",
        CostSource::PeriodRecalculation => "Period recalculation",
        CostSource::LandedCost => "Landed cost",
    }
}

pub(super) fn tx_kind_label(kind: &str) -> &'static str {
    match kind {
        "receipt" => "Receipt",
        "output" => "Production output",
        "consumption" => "Consumption",
        "transfer" => "Transfer",
        "transform" => "Transform",
        "correction" => "Correction",
        _ => "Movement",
    }
}

#[derive(Clone, Debug, Default)]
pub(super) struct ModalErrors {
    pub(super) banner: Option<String>,
    pub(super) fields: BTreeMap<String, Vec<String>>,
}

impl ModalErrors {
    pub(super) fn from_contract_error(
        error: bilibi_agent_api::Error,
        known_fields: &[(&str, &str, &str)],
        action: &str,
    ) -> Result<Self> {
        use bilibi_agent_api::Error as E;
        Ok(match error {
            E::Backend(err @ (Error::Unauthorized | Error::StepUpRequired { .. })) => {
                return Err(err);
            }
            E::Forbidden | E::Backend(Error::Forbidden) => Self {
                banner: Some(bilibi_ui::forbidden(action)),
                fields: BTreeMap::new(),
            },
            E::Backend(Error::Conflict) | E::PlanRejected(_) => Self {
                banner: Some(bilibi_ui::stale_record().into()),
                fields: BTreeMap::new(),
            },
            E::NotFound | E::Backend(Error::NotFound) => Self {
                banner: Some("The target record could not be found.".into()),
                fields: BTreeMap::new(),
            },
            E::InvalidInput(map) => {
                let mut fields = BTreeMap::new();
                let mut unmapped = Vec::new();
                for (key, messages) in map {
                    if known_fields.iter().any(|(known, _, _)| *known == key) {
                        fields.insert(key, messages);
                    } else {
                        for msg in messages {
                            unmapped.push(error_sentence("", &msg));
                        }
                    }
                }
                Self {
                    banner: (!unmapped.is_empty()).then(|| unmapped.join(" ")),
                    fields,
                }
            }
            _ => Self {
                banner: Some("Could not save changes. Check your entries and try again.".into()),
                fields: BTreeMap::new(),
            },
        })
    }

    pub(super) fn field_errors(&self, key: &str, label: &str) -> Vec<String> {
        self.fields
            .get(key)
            .into_iter()
            .flatten()
            .map(|msg| error_sentence(label, msg))
            .collect()
    }

    pub(super) fn render_feedback(
        &self,
        summary_id: &str,
        alert_id: &str,
        known_fields: &[(&str, &str, &str)],
    ) -> Result<Html> {
        let mut out = Html::EMPTY;
        if let Some(banner) = &self.banner {
            out.push(&render(Alert {
                kind: StatusKind::Error,
                id: alert_id,
                class: "mb-3",
                body: Html::text(banner),
            })?);
        }
        let mut summary = ErrorSummary::new(summary_id);
        for &(key, dom_id, label) in known_fields {
            for message in self.field_errors(key, label) {
                summary.push(dom_id, message);
            }
        }
        if !summary.is_empty() {
            out.push(&render(summary)?);
        }
        Ok(out)
    }
}
