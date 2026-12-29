//! Exact PostgreSQL material cost and unabsorbed Work in Progress summaries
//! for a production order or batch (`order_or_batch_ref`).
//!
//! All arithmetic runs in PostgreSQL `numeric` and rounds through
//! [`StockMoney`] (Core currency decimal places, Platform ADR 48), classifying
//! every cost entry with the same account-role and counterpart-role rules as
//! [`crate::accounting_events`].
use crate::{
    access, accounting_events::InventoryRole, error::company as map_company, money::StockMoney,
    settings, Error, Inventory, PostingAuthority,
};
use bilibi_company::require_live;
use bilibi_database::Db;
use bilibi_tenancy::Scope;
use serde::{Deserialize, Serialize};
use tokio_postgres::GenericClient;

/// Material cost consumed onto a production order and net Work in Progress not
/// absorbed into a finished-goods stock item, in one currency's units.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrderCostSummary {
    pub currency_code: String,
    /// Net value of non-finished-good materials drawn onto the order (net of
    /// any raw-material offcut remnants or corrections returned to stock).
    pub material_cost: String,
    /// Net value sitting in `work_in_progress` that has not been absorbed into
    /// a `finished_goods` stock output on this order.
    pub unabsorbed_wip: String,
}

const ORDER_COST_SQL: &str = "
WITH RECURSIVE seed_txs AS (
  SELECT id
  FROM factory_inventory_transactions
  WHERE tenant_id = $1 AND company_id = $2 AND order_or_batch_ref = $3
),
down_txs(id) AS (
  SELECT id FROM seed_txs
  UNION
  SELECT t.id
  FROM down_txs d
  JOIN factory_inventory_transactions t
    ON t.tenant_id = $1 AND t.company_id = $2 AND t.corrects_transaction_id = d.id
),
root_chain(orig_tx_id, tx_id, corrects_id, kind, posting_authority, work_centre_ref, order_or_batch_ref, operation_execution_ref, shipment_ref) AS (
  SELECT t.id, t.id, t.corrects_transaction_id, t.kind, t.posting_authority,
         t.work_centre_ref, t.order_or_batch_ref, t.operation_execution_ref, t.shipment_ref
  FROM factory_inventory_transactions t
  JOIN down_txs dt ON dt.id = t.id
  WHERE t.tenant_id = $1 AND t.company_id = $2
  UNION ALL
  SELECT rc.orig_tx_id, p.id, p.corrects_transaction_id, p.kind, p.posting_authority,
         p.work_centre_ref, p.order_or_batch_ref, p.operation_execution_ref, p.shipment_ref
  FROM root_chain rc
  JOIN factory_inventory_transactions p
    ON p.tenant_id = $1 AND p.company_id = $2 AND p.id = rc.corrects_id
),
roots AS (
  SELECT orig_tx_id, tx_id AS root_tx_id, kind AS root_kind,
         posting_authority AS root_posting_authority,
         work_centre_ref AS root_work_centre_ref,
         order_or_batch_ref AS root_order_or_batch_ref,
         operation_execution_ref AS root_operation_execution_ref,
         shipment_ref AS root_shipment_ref
  FROM root_chain
  WHERE corrects_id IS NULL
),
entries AS (
  SELECT
    c.currency_code,
    c.extended_cost,
    c.counterpart_role AS explicit_counterpart_role,
    t.kind AS tx_kind,
    e.observation,
    m.inventory_role AS material_inventory_role,
    mt.inventory_role AS material_type_inventory_role,
    EXISTS(
      SELECT 1 FROM factory_inventory_finished_yields fy
      WHERE fy.tenant_id = c.tenant_id AND fy.company_id = c.company_id AND fy.item_id = m.item_id
    ) AS is_finished_yield,
    (t.posting_authority IS NOT NULL OR t.work_centre_ref IS NOT NULL
      OR t.order_or_batch_ref IS NOT NULL OR t.operation_execution_ref IS NOT NULL) AS is_production,
    (t.kind = 'consumption'
      AND NOT (t.posting_authority IS NOT NULL OR t.work_centre_ref IS NOT NULL
        OR t.order_or_batch_ref IS NOT NULL OR t.operation_execution_ref IS NOT NULL)
      AND (t.shipment_ref IS NOT NULL OR EXISTS(
        SELECT 1 FROM factory_inventory_delivery_deductions dd
        WHERE dd.tenant_id = c.tenant_id AND dd.company_id = c.company_id
          AND (dd.transaction_id = t.id OR dd.event_key = t.request_id)
      ))) AS is_delivery,
    r.root_kind,
    (r.root_posting_authority IS NOT NULL OR r.root_work_centre_ref IS NOT NULL
      OR r.root_order_or_batch_ref IS NOT NULL OR r.root_operation_execution_ref IS NOT NULL) AS root_is_production,
    (r.root_kind = 'consumption'
      AND NOT (r.root_posting_authority IS NOT NULL OR r.root_work_centre_ref IS NOT NULL
        OR r.root_order_or_batch_ref IS NOT NULL OR r.root_operation_execution_ref IS NOT NULL)
      AND (r.root_shipment_ref IS NOT NULL OR EXISTS(
        SELECT 1 FROM factory_inventory_delivery_deductions dd
        JOIN factory_inventory_transactions rt
          ON rt.tenant_id = c.tenant_id AND rt.company_id = c.company_id AND rt.id = r.root_tx_id
        WHERE dd.tenant_id = c.tenant_id AND dd.company_id = c.company_id
          AND (dd.transaction_id = rt.id OR dd.event_key = rt.request_id)
      ))) AS root_is_delivery
  FROM factory_inventory_cost_entries c
  JOIN down_txs dt ON dt.id = c.transaction_id
  JOIN factory_inventory_transactions t
    ON t.company_id = c.company_id AND t.id = c.transaction_id
  JOIN factory_inventory_transaction_entries e
    ON e.company_id = c.company_id AND e.id = c.transaction_entry_id
  JOIN factory_inventory_materials m
    ON m.company_id = c.company_id AND m.id = c.material_id
  LEFT JOIN factory_inventory_material_types mt
    ON mt.company_id = m.company_id AND mt.id = m.material_type_id
  LEFT JOIN roots r
    ON r.orig_tx_id = t.id
  WHERE c.tenant_id = $1
    AND c.company_id = $2
    AND c.extended_cost <> 0
),
classified AS (
  SELECT
    currency_code,
    extended_cost,
    CASE
      WHEN material_inventory_role IN ('raw_material', 'work_in_progress', 'finished_goods')
        THEN material_inventory_role
      WHEN material_type_inventory_role IN ('raw_material', 'work_in_progress', 'finished_goods')
        THEN material_type_inventory_role
      WHEN is_finished_yield THEN 'finished_goods'
      ELSE 'raw_material'
    END AS account_role,
    CASE
      WHEN explicit_counterpart_role IS NOT NULL THEN
        CASE explicit_counterpart_role
          WHEN 'goods_received_not_invoiced' THEN 'goods_received_not_invoiced'
          WHEN 'work_in_progress' THEN 'work_in_progress'
          WHEN 'cost_of_goods_sold' THEN 'cost_of_goods_sold'
          WHEN 'inventory_transfer' THEN 'inventory_transfer'
          ELSE 'variance'
        END
      WHEN tx_kind IN ('output', 'transform') THEN 'work_in_progress'
      WHEN tx_kind = 'consumption' THEN
        CASE
          WHEN is_delivery THEN 'cost_of_goods_sold'
          WHEN is_production THEN 'work_in_progress'
          ELSE 'variance'
        END
      WHEN tx_kind = 'correction' THEN
        CASE
          WHEN observation = 'counted' THEN 'variance'
          WHEN root_kind IN ('output', 'transform') THEN 'work_in_progress'
          WHEN root_kind = 'consumption' THEN
            CASE
              WHEN root_is_delivery THEN 'cost_of_goods_sold'
              WHEN root_is_production THEN 'work_in_progress'
              ELSE 'variance'
            END
          ELSE 'variance'
        END
      ELSE 'variance'
    END AS counterpart_role
  FROM entries
),
summed AS (
  SELECT
    currency_code,
    COALESCE(
      sum(-extended_cost) FILTER (
        WHERE counterpart_role = 'work_in_progress' AND account_role <> $4
      ),
      0::numeric
    ) AS raw_material_cost,
    COALESCE(
      sum(-extended_cost) FILTER (WHERE counterpart_role = 'work_in_progress'),
      0::numeric
    ) AS raw_unabsorbed_wip
  FROM classified
  GROUP BY currency_code
)
SELECT
  currency_code,
  round(raw_material_cost, COALESCE(($5::jsonb ->> currency_code)::integer, 12))::text AS material_cost,
  round(raw_unabsorbed_wip, COALESCE(($5::jsonb ->> currency_code)::integer, 12))::text AS unabsorbed_wip
FROM summed
WHERE raw_material_cost <> 0 OR raw_unabsorbed_wip <> 0
ORDER BY currency_code ASC
";

async fn query_order_costs(
    inventory: &Inventory,
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    company_id: i64,
    order_code: &str,
) -> Result<Vec<OrderCostSummary>, Error> {
    if order_code.is_empty() {
        return Ok(Vec::new());
    }
    let money = StockMoney::load(client, &inventory.currencies, scope, company_id).await?;
    let scales = money.json();
    let fg = InventoryRole::FinishedGoods.name();
    let rows = client
        .query(
            ORDER_COST_SQL,
            &[&scope.tenant(), &company_id, &order_code, &fg, &scales],
        )
        .await?;
    Ok(rows
        .into_iter()
        .map(|row| OrderCostSummary {
            currency_code: row.get("currency_code"),
            material_cost: row.get("material_cost"),
            unabsorbed_wip: row.get("unabsorbed_wip"),
        })
        .collect())
}

impl Inventory {
    /// Per-currency material cost consumed onto `order_code` and net Work in
    /// Progress not absorbed into finished-goods stock. Requires
    /// `factory.inventory.valuation.view` and a live company.
    pub async fn order_cost_summary(
        &self,
        db: &Db,
        scope: &Scope,
        company_id: i64,
        order_code: &str,
    ) -> Result<Vec<OrderCostSummary>, Error> {
        crate::connection!(db, client);
        self.order_cost_summary_on(client, scope, company_id, order_code)
            .await
    }

    /// Same as [`Self::order_cost_summary`] on the caller's connection.
    pub async fn order_cost_summary_on(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        company_id: i64,
        order_code: &str,
    ) -> Result<Vec<OrderCostSummary>, Error> {
        access::valuation(client, scope, company_id).await?;
        require_live(client, scope, company_id)
            .await
            .map_err(map_company)?;
        query_order_costs(self, client, scope, company_id, order_code).await
    }

    /// Reads per-currency order cost summaries for a registered production
    /// [`PostingAuthority`] inside its own WIP relief settlement or order-close
    /// transaction, together with the earliest open valuation date covering
    /// the sales event, any posted stock movement, job costs and job end.
    pub async fn wip_relief_basis_on(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        company_id: i64,
        order_code: &str,
        event_keys: &[String],
        trigger_at: Option<std::time::SystemTime>,
        authority: &'static PostingAuthority,
    ) -> Result<(String, Vec<OrderCostSummary>), Error> {
        if !self.posting_authority_registered(authority) {
            return Err(Error::UnregisteredPostingAuthority);
        }
        if company_id < 1 {
            return Err(Error::CompanyNotFound);
        }
        require_live(client, scope, company_id)
            .await
            .map_err(map_company)?;
        let timezone =
            settings::valuation_timezone(client, &self.settings, scope, company_id).await?;
        let summaries = query_order_costs(self, client, scope, company_id, order_code).await?;
        // Commerce supplies no delivery timestamp. Its event dates the
        // sale, but stock can leave later. A subsequent cost revision dates
        // its own delta, not the original draw. Never reopen a closed month.
        let date = client.query_one(
            "WITH RECURSIVE job(id) AS (
               SELECT id FROM factory_inventory_transactions
               WHERE tenant_id=$1 AND company_id=$2 AND order_or_batch_ref=$3
               UNION
               SELECT t.id FROM factory_inventory_transactions t JOIN job j ON t.corrects_transaction_id=j.id
               WHERE t.tenant_id=$1 AND t.company_id=$2
             ), basis AS (
               SELECT greatest($4::timestamptz,
                 (SELECT max(t.effective_at) FROM factory_inventory_transactions t
                  WHERE t.tenant_id=$1 AND t.company_id=$2 AND t.request_id=ANY($5::varchar[])),
                 (SELECT max(CASE WHEN c.entry_kind='posting' THEN t.effective_at
                                  ELSE coalesce(c.effective_at,c.recorded_at) END)
                  FROM job j JOIN factory_inventory_transactions t ON t.id=j.id
                  JOIN factory_inventory_cost_entries c ON c.transaction_id=t.id
                  WHERE t.tenant_id=$1 AND t.company_id=$2 AND c.tenant_id=$1 AND c.company_id=$2
                    AND c.extended_cost<>0)) AS at_time
             )
             SELECT greatest(
                (least(at_time,statement_timestamp()) AT TIME ZONE $6)::date,
                (SELECT max(period_end)+1 FROM factory_inventory_closings WHERE tenant_id=$1 AND company_id=$2)
             )::text FROM basis",
            &[&scope.tenant(), &company_id, &order_code, &trigger_at, &event_keys, &timezone],
        ).await?.get(0);
        Ok((date, summaries))
    }

    /// Current unit cost (per native unit) of what `order_code` has drawn of
    /// `item_id`, or `None` when it has drawn none. Sealed to a registered
    /// [`PostingAuthority`] so a later output-only return is valued as drawn.
    pub async fn order_drawn_item_unit_cost_for_authority_on(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        company_id: i64,
        order_code: &str,
        item_id: i64,
        authority: &'static PostingAuthority,
    ) -> Result<Option<rust_decimal::Decimal>, Error> {
        if !self.posting_authority_registered(authority) {
            return Err(Error::UnregisteredPostingAuthority);
        }
        if company_id < 1 {
            return Err(Error::CompanyNotFound);
        }
        require_live(client, scope, company_id)
            .await
            .map_err(map_company)?;
        let unit_cost: Option<String> = client
            .query_one(
                "WITH draws AS (
                   SELECT -e.native_quantity AS quantity,
                          COALESCE((
                            SELECT -sum(c.extended_cost)
                            FROM factory_inventory_cost_entries c
                            WHERE c.tenant_id = e.tenant_id AND c.company_id = e.company_id
                              AND c.transaction_entry_id = e.id
                          ), 0) AS cost
                   FROM factory_inventory_transaction_entries e
                   JOIN factory_inventory_transactions t
                     ON t.company_id = e.company_id AND t.id = e.transaction_id
                   JOIN factory_inventory_materials m
                     ON m.company_id = e.company_id AND m.id = e.material_id
                   WHERE e.tenant_id = $1 AND e.company_id = $2
                     AND t.order_or_batch_ref = $3 AND m.item_id = $4
                     AND e.role = 'stock' AND e.native_quantity < 0
                 )
                 SELECT CASE WHEN sum(quantity) > 0 AND sum(cost) >= 0
                             THEN round(sum(cost) / sum(quantity), 12)::text END
                 FROM draws",
                &[&scope.tenant(), &company_id, &order_code, &item_id],
            )
            .await?
            .get(0);
        unit_cost
            .map(|value| {
                value
                    .parse()
                    .map_err(|_| bilibi_database::Error::Internal.into())
            })
            .transpose()
    }

    /// Whether `product_id` has a stocked finished-goods yield in `company_id`
    /// (meaning `factory/inventory.delivery_issues` owns delivery COGS for lines
    /// of that product). Sealed to a registered [`PostingAuthority`].
    pub async fn has_finished_yield_for_authority_on(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        company_id: i64,
        product_id: i64,
        authority: &'static PostingAuthority,
    ) -> Result<bool, Error> {
        if !self.posting_authority_registered(authority) {
            return Err(Error::UnregisteredPostingAuthority);
        }
        if company_id < 1 {
            return Err(Error::CompanyNotFound);
        }
        require_live(client, scope, company_id)
            .await
            .map_err(map_company)?;
        if product_id < 1 {
            return Ok(false);
        }
        let exists: bool = client
            .query_one(
                "SELECT EXISTS(
                   SELECT 1 FROM factory_inventory_finished_yields
                   WHERE tenant_id = $1 AND company_id = $2 AND product_id = $3
                 )",
                &[&scope.tenant(), &company_id, &product_id],
            )
            .await?
            .get(0);
        Ok(exists)
    }

    /// Effective-date WACD unit cost (per native unit) of `item_id` at
    /// `effective_at`, sealed to a registered [`PostingAuthority`] so custom
    /// production runs returning same-material offcut remnants value the
    /// remnant at the material's drawn WACD rate when no explicit cost is given.
    pub async fn item_wacd_unit_cost_for_authority_on(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        company_id: i64,
        item_id: i64,
        effective_at: std::time::SystemTime,
        authority: &'static PostingAuthority,
    ) -> Result<rust_decimal::Decimal, Error> {
        if !self.posting_authority_registered(authority) {
            return Err(Error::UnregisteredPostingAuthority);
        }
        if company_id < 1 {
            return Err(Error::CompanyNotFound);
        }
        require_live(client, scope, company_id)
            .await
            .map_err(map_company)?;
        let row = client
            .query_opt(
                "SELECT id FROM factory_inventory_materials
                 WHERE tenant_id = $1 AND company_id = $2 AND item_id = $3",
                &[&scope.tenant(), &company_id, &item_id],
            )
            .await?
            .ok_or(Error::ItemNotFound)?;
        let material_id: i64 = row.get("id");
        crate::posting_cost::material_wacd_unit_cost(
            client,
            &self.settings,
            scope,
            company_id,
            material_id,
            Some(effective_at),
        )
        .await
    }
}
