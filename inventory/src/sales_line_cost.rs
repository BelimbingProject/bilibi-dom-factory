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
use tokio_postgres::GenericClient;

/// Declared by the selling module, not by Inventory: it decides who sees
/// margin, and without it nobody holds the right and nobody is answered.
const MARGIN_VIEW: &str = "commerce.sales.margin.view";
const BASIS: &str = "Inventory weighted average";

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
            && self.product_id > 0
            && !self.unit.trim().is_empty()
            && self
                .quantity
                .parse::<Decimal>()
                .is_ok_and(|quantity| quantity > Decimal::ZERO)
            && self.price_on.len() == 10
            && self
                .price_on
                .parse::<jiff::civil::Date>()
                .is_ok_and(|date| date.year() > 0)
            && self.currency_code.len() == 3
            && self
                .currency_code
                .bytes()
                .all(|byte| byte.is_ascii_uppercase())
    }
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

impl Inventory {
    async fn sales_line_cost(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        line: LineRequest,
    ) -> Result<LineCost, Error> {
        let (tenant, company) = (scope.tenant(), line.company_id);
        let Some(material) = self
            .product_material(client, tenant, company, line.product_id)
            .await?
        else {
            return Ok(missing("This product has no stock item in Factory."));
        };
        if material.retired {
            return Ok(missing("The stock item for this product is retired."));
        }
        let unit = match posted_unit(client, tenant, company, material.id, line.unit.trim()).await {
            Ok(unit) => unit,
            Err(Error::Invalid(_)) => {
                return Ok(missing("Factory has no conversion for this unit."));
            }
            Err(error) => return Err(error),
        };
        let timezone = settings::valuation_timezone(client, &self.settings, scope, company).await?;
        let row = client
            .query_one(
                COST,
                &[
                    &tenant,
                    &company,
                    &material.id,
                    &line.price_on,
                    &timezone,
                    &unit,
                ],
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
            unit: line.unit,
            effective_on,
            basis: BASIS,
        })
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
