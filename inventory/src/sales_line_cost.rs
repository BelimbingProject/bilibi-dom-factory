//! The read port `factory/inventory.sales_line_cost`: what one unit of a sales
//! line costs, so the selling module can show its margin. The documented
//! request and answer are the contract (`README.md`, "Sales line cost port").
//!
//! The caller needs only the selling module's margin right in the company. A cost that cannot be established is answered as `missing` with a
//! reason, never as zero: a price set against a cost of zero sells at a loss.
use crate::{agent_operations, delivery::posted_unit, settings, Error, Inventory};
use bilibi_company::authorize_work_target;
use bilibi_database::Error as DatabaseError;
use bilibi_module_registry::{Contribution, Provenance};
use bilibi_ports::{answer, on_client, request, Port, PortClient, PortFuture, PortProvider, PORTS};
use bilibi_tenancy::Scope;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::LazyLock;
use tokio_postgres::GenericClient;

/// Declared by the selling module, not by Inventory: it decides who sees
/// margin, and without it nobody holds the right and nobody is answered.
const MARGIN_VIEW: &str = "commerce.sales.margin.view";
const BASIS: &str = "Inventory weighted average";
/// The most lines one batch request may carry; a sales document caps lines at 100.
const MAX_BATCH_LINES: usize = 100;

#[derive(Deserialize)]
struct LineRequest {
    company_id: i64,
    product_id: i64,
    unit: String,
    quantity: String,
    price_on: String,
    currency_code: String,
}

impl LineRequest {
    fn valid(&self) -> bool {
        self.company_id > 0
            && valid_fields(
                self.product_id,
                &self.unit,
                &self.quantity,
                &self.price_on,
                &self.currency_code,
            )
    }
}

#[derive(Deserialize)]
struct BatchLine {
    product_id: i64,
    unit: String,
    quantity: String,
    price_on: String,
    currency_code: String,
}

impl BatchLine {
    fn valid(&self) -> bool {
        valid_fields(
            self.product_id,
            &self.unit,
            &self.quantity,
            &self.price_on,
            &self.currency_code,
        )
    }
}

#[derive(Deserialize)]
struct BatchRequest {
    company_id: i64,
    lines: Vec<BatchLine>,
}

impl BatchRequest {
    fn valid(&self) -> bool {
        self.company_id > 0
            && !self.lines.is_empty()
            && self.lines.len() <= MAX_BATCH_LINES
            && self.lines.iter().all(BatchLine::valid)
    }
}

fn valid_fields(
    product_id: i64,
    unit: &str,
    quantity: &str,
    price_on: &str,
    currency_code: &str,
) -> bool {
    product_id > 0
        && !unit.trim().is_empty()
        && quantity
            .parse::<Decimal>()
            .is_ok_and(|quantity| quantity > Decimal::ZERO)
        && price_on.len() == 10
        && price_on
            .parse::<jiff::civil::Date>()
            .is_ok_and(|date| date.year() > 0)
        && currency_code.len() == 3
        && currency_code.bytes().all(|byte| byte.is_ascii_uppercase())
}

#[derive(Serialize)]
#[serde(untagged)]
enum LineCost {
    Known {
        unit_cost: String,
        currency_code: String,
        unit: String,
        effective_on: String,
        basis: &'static str,
    },
    Missing {
        missing: &'static str,
    },
}

const fn missing(reason: &'static str) -> LineCost {
    LineCost::Missing { missing: reason }
}

/// The company-wide weighted average as of `$4`, per one unit of `$6` (the
/// native unit when null), as the Valuation page reads it: value over quantity
/// while there is stock, else the last booked rate.
///
/// `unpriced` finds an inflow still booked at no cost in the stock held since
/// the company last ran out: its zero is in the average, which would then
/// understate the cost. Only the kinds `record_cost_basis` can settle count,
/// so there is always a way to clear it, and one taken back in full does not.
const COST: &str = "
WITH RECURSIVE moved AS MATERIALIZED (
  SELECT e.id, e.transaction_id, e.location_id, e.identity_id, e.native_quantity,
         t.kind, (t.effective_at AT TIME ZONE $5)::date AS day
  FROM factory_inventory_transaction_entries e
  JOIN factory_inventory_transactions t ON t.company_id=e.company_id AND t.id=e.transaction_id
  WHERE e.tenant_id=$1 AND e.company_id=$2 AND e.material_id=$3 AND e.role='stock'
    AND (t.effective_at AT TIME ZONE $5)::date <= $4::text::date
), costs AS MATERIALIZED (
  SELECT c.id, c.transaction_entry_id, c.unit_cost, c.extended_cost,
         c.entry_kind <> 'landed_cost' AND c.counterpart_role IS NULL AS is_rate,
         (COALESCE(c.effective_at, t.effective_at) AT TIME ZONE $5)::date AS day
  FROM factory_inventory_cost_entries c
  JOIN factory_inventory_transactions t ON t.company_id=c.company_id AND t.id=c.transaction_id
  WHERE c.tenant_id=$1 AND c.company_id=$2 AND c.material_id=$3
    AND (COALESCE(c.effective_at, t.effective_at) AT TIME ZONE $5)::date <= $4::text::date
), balances AS (
  SELECT day, sum(sum(native_quantity)) OVER (ORDER BY day) AS qty FROM moved GROUP BY day
), pool AS (
  SELECT COALESCE((SELECT qty FROM balances ORDER BY day DESC LIMIT 1), 0) AS qty,
         (SELECT max(day) FROM balances
          WHERE qty <= 0 AND day < (SELECT max(day) FROM balances)) AS emptied_on,
         (SELECT GREATEST(0::numeric, sum(extended_cost)) FROM costs) AS value,
         (SELECT unit_cost FROM costs WHERE is_rate ORDER BY day DESC, id DESC LIMIT 1) AS last_rate,
         (SELECT max(day)::text FROM costs) AS effective_on,
         COALESCE((SELECT factor FROM factory_inventory_unit_conversions
                   WHERE tenant_id=$1 AND company_id=$2 AND material_id=$3 AND unit_id=$6
                   ORDER BY version DESC LIMIT 1), 1) AS factor
), rates AS (
  SELECT DISTINCT ON (transaction_entry_id) transaction_entry_id, unit_cost
  FROM costs WHERE is_rate ORDER BY transaction_entry_id, id DESC
), unpriced_inflows AS MATERIALIZED (
  SELECT m.transaction_id, m.location_id, m.identity_id,
         sum(m.native_quantity) AS native_quantity
  FROM moved m
  CROSS JOIN pool
  LEFT JOIN rates r ON r.transaction_entry_id=m.id
  WHERE m.kind IN ('receipt','output','transform') AND m.native_quantity > 0
    AND (pool.emptied_on IS NULL OR m.day > pool.emptied_on)
    AND COALESCE(r.unit_cost, 0) = 0
    AND NOT EXISTS (
      SELECT 1 FROM factory_inventory_purchase_receipts receipt
      WHERE receipt.tenant_id=$1 AND receipt.company_id=$2
        AND receipt.transaction_id=m.transaction_id AND receipt.kind='receipt'
        AND receipt.status='posted' AND receipt.resolved_unit_cost IS NULL
        AND receipt.event_unit_cost > 0
    )
  GROUP BY m.transaction_id, m.location_id, m.identity_id
), corrections(root_id, id) AS (
  SELECT u.transaction_id, t.id
  FROM (SELECT DISTINCT transaction_id FROM unpriced_inflows) u
  JOIN factory_inventory_transactions t
    ON t.tenant_id=$1 AND t.company_id=$2 AND t.kind='correction'
   AND t.corrects_transaction_id=u.transaction_id
   AND (t.effective_at AT TIME ZONE $5)::date <= $4::text::date
  UNION
  SELECT c.root_id, t.id
  FROM corrections c
  JOIN factory_inventory_transactions t
    ON t.tenant_id=$1 AND t.company_id=$2 AND t.kind='correction'
   AND t.corrects_transaction_id=c.id
   AND (t.effective_at AT TIME ZONE $5)::date <= $4::text::date
), priced AS (
  SELECT effective_on,
         round(CASE WHEN qty > 0 THEN value * factor / qty ELSE last_rate * factor END, 12) AS unit_cost,
         EXISTS (
           SELECT FROM unpriced_inflows u
           WHERE u.native_quantity + COALESCE((
             SELECT sum(x.native_quantity)
             FROM moved x
             JOIN corrections c ON c.root_id=u.transaction_id AND c.id=x.transaction_id
             WHERE x.location_id=u.location_id
               AND x.identity_id IS NOT DISTINCT FROM u.identity_id
           ), 0) > 0
         ) AS unpriced
  FROM pool
)
SELECT i.currency_code::text AS currency_code, p.effective_on,
       trim_scale(p.unit_cost)::text AS unit_cost,
       p.unpriced OR COALESCE(p.unit_cost, 0) <= 0 AS unpriced
FROM priced p
JOIN factory_inventory_materials m ON m.tenant_id=$1 AND m.company_id=$2 AND m.id=$3
JOIN commerce_inventory_items i ON i.company_id=m.company_id AND i.id=m.item_id";

/// The same cost query for every requested line in one statement, preserving
/// the single-line query's exact arithmetic and missing-cost rules per line.
static BATCH_COST: LazyLock<String> = LazyLock::new(|| {
    let per_line = COST
        .replace("$3", "r.material_id")
        .replace("$4", "r.price_on")
        .replace("$6", "r.unit_id");
    format!(
        "SELECT r.ord, cost.* FROM unnest($3::bigint[], $4::text[], $6::bigint[]) \
         WITH ORDINALITY AS r(material_id, price_on, unit_id, ord) \
         CROSS JOIN LATERAL (\n{per_line}\n) AS cost(currency_code, effective_on, unit_cost, unpriced) \
         ORDER BY r.ord"
    )
});

impl Inventory {
    async fn sales_line_cost(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        line: LineRequest,
    ) -> Result<LineCost, Error> {
        let mut timezone = None;
        self.sales_line_cost_fields(
            client,
            scope,
            line.company_id,
            line.product_id,
            &line.unit,
            &line.price_on,
            &mut timezone,
        )
        .await
    }

    async fn sales_line_cost_fields(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        company: i64,
        product_id: i64,
        line_unit: &str,
        price_on: &str,
        timezone: &mut Option<String>,
    ) -> Result<LineCost, Error> {
        let tenant = scope.tenant();
        let Some(material) = self
            .product_material(client, tenant, company, product_id)
            .await?
        else {
            return Ok(missing("This product has no stock item in Factory."));
        };
        if material.retired {
            return Ok(missing("The stock item for this product is retired."));
        }
        let unit = match posted_unit(client, tenant, company, material.id, line_unit.trim()).await {
            Ok(unit) => unit,
            Err(Error::Invalid(_)) => {
                return Ok(missing("Factory has no conversion for this unit."));
            }
            Err(error) => return Err(error),
        };
        if timezone.is_none() {
            *timezone =
                Some(settings::valuation_timezone(client, &self.settings, scope, company).await?);
        }
        let timezone = timezone.as_deref().unwrap_or_default();
        let row = client
            .query_one(
                COST,
                &[&tenant, &company, &material.id, &price_on, &timezone, &unit],
            )
            .await?;
        let Some(effective_on) = row.get::<_, Option<String>>("effective_on") else {
            return Ok(missing(
                "No stock valuation for this product on the pricing date.",
            ));
        };
        if row.get("unpriced") {
            return Ok(missing("Some stock of this product has no cost yet."));
        }
        Ok(LineCost::Known {
            unit_cost: row.get("unit_cost"),
            currency_code: row.get("currency_code"),
            unit: line_unit.to_owned(),
            effective_on,
            basis: BASIS,
        })
    }

    async fn sales_line_costs(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        request: &BatchRequest,
    ) -> Result<Vec<LineCost>, Error> {
        let (tenant, company) = (scope.tenant(), request.company_id);
        let mut answers: Vec<Option<LineCost>> = (0..request.lines.len()).map(|_| None).collect();
        let mut materials: HashMap<i64, Option<(i64, bool)>> = HashMap::new();
        let mut pending: Vec<(usize, i64, Option<i64>)> = Vec::new();
        for (index, line) in request.lines.iter().enumerate() {
            let material = if let Some(material) = materials.get(&line.product_id) {
                *material
            } else {
                let material = self
                    .product_material(client, tenant, company, line.product_id)
                    .await?
                    .map(|material| (material.id, material.retired));
                materials.insert(line.product_id, material);
                material
            };
            let Some((material_id, retired)) = material else {
                answers[index] = Some(missing("This product has no stock item in Factory."));
                continue;
            };
            if retired {
                answers[index] = Some(missing("The stock item for this product is retired."));
                continue;
            }
            let unit =
                match posted_unit(client, tenant, company, material_id, line.unit.trim()).await {
                    Ok(unit) => unit,
                    Err(Error::Invalid(_)) => {
                        answers[index] = Some(missing("Factory has no conversion for this unit."));
                        continue;
                    }
                    Err(error) => return Err(error),
                };
            pending.push((index, material_id, unit));
        }
        if !pending.is_empty() {
            let material_ids: Vec<i64> = pending.iter().map(|(_, id, _)| *id).collect();
            let price_ons: Vec<String> = pending
                .iter()
                .map(|(index, _, _)| request.lines[*index].price_on.clone())
                .collect();
            let unit_ids: Vec<Option<i64>> = pending.iter().map(|(_, _, unit)| *unit).collect();
            let timezone =
                settings::valuation_timezone(client, &self.settings, scope, company).await?;
            let rows = client
                .query(
                    BATCH_COST.as_str(),
                    &[
                        &tenant,
                        &company,
                        &material_ids,
                        &price_ons,
                        &timezone,
                        &unit_ids,
                    ],
                )
                .await?;
            for row in rows {
                let ord: i64 = row.get("ord");
                let Some(index) = usize::try_from(ord - 1)
                    .ok()
                    .and_then(|index| pending.get(index).map(|(index, _, _)| *index))
                else {
                    return Err(Error::Invalid(Vec::new()));
                };
                let Some(effective_on) = row.get::<_, Option<String>>("effective_on") else {
                    answers[index] = Some(missing(
                        "No stock valuation for this product on the pricing date.",
                    ));
                    continue;
                };
                if row.get("unpriced") {
                    answers[index] = Some(missing("Some stock of this product has no cost yet."));
                    continue;
                }
                answers[index] = Some(LineCost::Known {
                    unit_cost: row.get("unit_cost"),
                    currency_code: row.get("currency_code"),
                    unit: request.lines[index].unit.clone(),
                    effective_on,
                    basis: BASIS,
                });
            }
        }
        answers
            .into_iter()
            .map(|answer| answer.ok_or_else(|| Error::Invalid(Vec::new())))
            .collect()
    }
}

struct SalesLineCostPort;

impl PortProvider for SalesLineCostPort {
    fn call<'a>(&'a self, client: PortClient<'a>, scope: &'a Scope, body: Value) -> PortFuture<'a> {
        Box::pin(async move {
            let line: LineRequest = request(body)?;
            if !line.valid() {
                return Err(DatabaseError::Invalid);
            }
            let inventory = agent_operations::inventory().map_err(|_| DatabaseError::Internal)?;
            let cost = on_client!(client, |c| {
                authorize_work_target(c, scope, line.company_id, MARGIN_VIEW).await?;
                inventory.sales_line_cost(c, scope, line).await
            });
            answer(&cost.map_err(|error| match error {
                Error::Access(error) => error,
                _ => DatabaseError::Internal,
            })?)
        })
    }
}

inventory::submit! { Contribution::new(
    PORTS,
    "factory/inventory.sales_line_cost",
    Provenance { module: "factory/inventory", source: file!(), line: line!() },
    &Port { provider: &SalesLineCostPort },
) }

struct SalesLineCostsPort;

impl PortProvider for SalesLineCostsPort {
    fn call<'a>(&'a self, client: PortClient<'a>, scope: &'a Scope, body: Value) -> PortFuture<'a> {
        Box::pin(async move {
            let request: BatchRequest = request(body)?;
            if !request.valid() {
                return Err(DatabaseError::Invalid);
            }
            let inventory = agent_operations::inventory().map_err(|_| DatabaseError::Internal)?;
            let costs = on_client!(client, |c| {
                authorize_work_target(c, scope, request.company_id, MARGIN_VIEW).await?;
                inventory.sales_line_costs(c, scope, &request).await
            });
            answer(&costs.map_err(|error| match error {
                Error::Access(error) => error,
                _ => DatabaseError::Internal,
            })?)
        })
    }
}

inventory::submit! { Contribution::new(
    PORTS,
    "factory/inventory.sales_line_costs",
    Provenance { module: "factory/inventory", source: file!(), line: line!() },
    &Port { provider: &SalesLineCostsPort },
) }
