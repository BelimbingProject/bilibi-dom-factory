//! Stock values are money: each movement is rounded once to its material's
//! currency, so stock value and the amounts sent to the ledger agree (Platform
//! ADR 48). Unit costs are rates and keep their decimals.
use crate::{ledger_request::invalid, Decimal, Error};
use bilibi_currency::{Currencies, Places};
use bilibi_tenancy::Scope;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use tokio_postgres::GenericClient;

/// The decimals of the currencies a company's stock is valued in.
#[derive(Clone, Default)]
pub(crate) struct StockMoney(BTreeMap<String, Places>);

impl StockMoney {
    /// For every currency the company's materials are valued in.
    pub(crate) async fn load(
        client: &(impl GenericClient + Sync),
        currencies: &Currencies,
        scope: &Scope,
        company: i64,
    ) -> Result<Self, Error> {
        let codes: Vec<String> = client
            .query(
                "SELECT DISTINCT i.currency_code::text FROM factory_inventory_materials m JOIN commerce_inventory_items i ON i.company_id=m.company_id AND i.id=m.item_id WHERE m.tenant_id=$1 AND m.company_id=$2",
                &[&scope.tenant(), &company],
            )
            .await?
            .iter()
            .map(|row| row.get(0))
            .collect();
        Self::of(client, currencies, scope, codes).await
    }

    /// For the currencies of figures already at hand.
    pub(crate) async fn of(
        client: &(impl GenericClient + Sync),
        currencies: &Currencies,
        scope: &Scope,
        codes: impl IntoIterator<Item = String>,
    ) -> Result<Self, Error> {
        let codes: BTreeSet<String> = codes.into_iter().collect();
        let mut money = Self::default();
        for code in codes {
            if let Some(currency) = currencies.get(client, scope, &code).await? {
                money.0.insert(code, currency.places());
            }
        }
        Ok(money)
    }

    /// `None` for a code Core's currency list does not hold.
    pub(crate) fn places(&self, code: &str) -> Option<Places> {
        self.0.get(code).copied()
    }

    /// The scale PostgreSQL rounds a value to: the currency's, or the cost
    /// column's own 12 when the currency is unknown.
    pub(crate) fn scale(&self, code: &str) -> i32 {
        self.places(code)
            .and_then(|places| i32::try_from(places.get()).ok())
            .unwrap_or(12)
    }

    /// `amount` rounded to the currency's units.
    pub(crate) fn round(&self, code: &str, amount: Decimal) -> Decimal {
        bilibi_locale::round_money(amount, self.scale(code).unsigned_abs())
    }

    /// Quantity x unit price in the currency's units, as one bill line.
    /// `None` when the figure is too large to hold.
    pub(crate) fn line(
        &self,
        code: &str,
        quantity: Decimal,
        unit_price: Decimal,
    ) -> Option<Decimal> {
        Places::new(self.scale(code).unsigned_abs()).line(quantity, unit_price)
    }

    /// `total` shared by `weights` in the currency's units, adding up to it.
    pub(crate) fn split(
        &self,
        code: &str,
        total: Decimal,
        weights: &[Decimal],
    ) -> Option<Vec<Decimal>> {
        Places::new(self.scale(code).unsigned_abs()).split(total, weights)
    }

    /// `{"code": decimals}`, for `factory_inventory_calculate_period_wacd`.
    pub(crate) fn json(&self) -> Value {
        self.0
            .iter()
            .map(|(code, places)| (code.clone(), json!(places.get())))
            .collect::<serde_json::Map<_, _>>()
            .into()
    }

    /// Refuses a typed total with more decimals than its currency; it is never
    /// rounded for the person.
    pub(crate) fn check_total(
        &self,
        code: &str,
        field: &'static str,
        total: Decimal,
    ) -> Result<(), Error> {
        match self.places(code).map(|places| places.check(total)) {
            Some(Err(refusal)) => Err(invalid(field, refusal.to_string())),
            _ => Ok(()),
        }
    }
}
