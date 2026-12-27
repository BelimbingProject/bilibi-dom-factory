//! Durable, versioned accounting events emitted from Factory Inventory's WACD
//! cost ledger (`factory/inventory.cost_posted` v1 and
//! `factory/inventory.cost_reversed` v1).
//!
//! Every non-zero row inserted into `factory_inventory_cost_entries`
//! (`posting`, `cost_basis`, `revaluation`, `period_adjustment`, `landed_cost`)
//! emits one event inside the same `MutationTransaction`, keyed by
//! `cost_entry:{id}` and ordered per material
//! (`subject = "material:{company_id}:{item_id}"`). Finance (or any other
//! Domain) can subscribe without calling back into Factory.
use crate::{sales_return::LATER_CORRECTION, Error, PostingAuthority};
use bilibi_database::MutationTransaction;
use bilibi_events::{EventType, Events, NewEvent, EVENTS};
use bilibi_module_registry::{Contribution, Provenance};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{collections::BTreeSet, sync::Arc};

/// Event recorded for valued inventory postings, cost-basis settlements,
/// landed-cost adjustments, open-period revaluations and monthly closing
/// adjustments.
pub const COST_POSTED_EVENT: &str = "factory/inventory.cost_posted";

/// Event recorded for valued correction transactions that reverse or adjust an
/// earlier stock transaction (`corrects_transaction_id IS NOT NULL`).
pub const COST_REVERSED_EVENT: &str = "factory/inventory.cost_reversed";

macro_rules! provenance {
    () => {
        Provenance {
            module: "factory/inventory",
            source: file!(),
            line: line!(),
        }
    };
}

inventory::submit! {
    Contribution::new(EVENTS, COST_POSTED_EVENT, provenance!(), &EventType { version: 1 })
}
inventory::submit! {
    Contribution::new(EVENTS, COST_REVERSED_EVENT, provenance!(), &EventType { version: 1 })
}

/// Inventory asset account role configured on a material type (group default)
/// or overridden on an individual material. When unset on both, Factory falls
/// back to `FinishedGoods` if the item is linked in
/// `factory_inventory_finished_yields`, and `RawMaterial` otherwise.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InventoryRole {
    RawMaterial,
    WorkInProgress,
    FinishedGoods,
}

impl InventoryRole {
    pub const ALL: [Self; 3] = [Self::RawMaterial, Self::WorkInProgress, Self::FinishedGoods];

    pub fn name(self) -> &'static str {
        match self {
            Self::RawMaterial => "raw_material",
            Self::WorkInProgress => "work_in_progress",
            Self::FinishedGoods => "finished_goods",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::RawMaterial => "Raw material",
            Self::WorkInProgress => "Work in progress",
            Self::FinishedGoods => "Finished goods",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "raw_material" => Some(Self::RawMaterial),
            "work_in_progress" => Some(Self::WorkInProgress),
            "finished_goods" => Some(Self::FinishedGoods),
            _ => None,
        }
    }
}

struct CostEventRow {
    cost_entry_id: i64,
    company_id: i64,
    transaction_id: i64,
    transaction_entry_id: i64,
    tx_kind: String,
    entry_kind: String,
    cost_source: String,
    explicit_counterpart_role: Option<String>,
    item_id: i64,
    sku: String,
    lot_id: Option<i64>,
    lot_code: Option<String>,
    lot_kind: Option<String>,
    quantity: String,
    native_unit_code: String,
    unit_cost: String,
    amount: String,
    currency_code: String,
    effective_date: String,
    effective_period: String,
    closing_id: Option<i64>,
    closing_period: Option<String>,
    closing_run_number: Option<i32>,
    material_inventory_role: Option<String>,
    material_type_inventory_role: Option<String>,
    is_finished_yield: bool,
    is_delivery_issue: bool,
    is_sales_return: bool,
    observation: Option<String>,
    entry_native_qty_negative: bool,
    tx_request_id: String,
    cost_request_id: Option<String>,
    tx_evidence: String,
    cost_evidence: Option<String>,
    tx_reason: Option<String>,
    cost_reason: Option<String>,
    posting_authority: Option<String>,
    operation_execution_ref: Option<String>,
    order_or_batch_ref: Option<String>,
    work_centre_ref: Option<String>,
    shipment_ref: Option<String>,
    destination_ref: Option<String>,
    output_role: Option<String>,
    location_id: i64,
    location_code: String,
    location_cost_center: Option<String>,
    corrects_transaction_id: Option<i64>,
    reverses_cost_entry_id: Option<i64>,
    root_kind: Option<String>,
    root_posting_authority: Option<String>,
    root_work_centre_ref: Option<String>,
    root_order_or_batch_ref: Option<String>,
    root_operation_execution_ref: Option<String>,
    root_shipment_ref: Option<String>,
    root_is_delivery_issue: bool,
    root_is_sales_return: bool,
}

impl CostEventRow {
    fn is_production(&self) -> bool {
        self.posting_authority.is_some()
            || self.work_centre_ref.is_some()
            || self.order_or_batch_ref.is_some()
            || self.operation_execution_ref.is_some()
    }

    fn is_delivery(&self) -> bool {
        self.tx_kind == "consumption"
            && !self.is_production()
            && (self.is_delivery_issue || self.shipment_ref.is_some())
    }

    fn root_is_production(&self) -> bool {
        self.root_posting_authority.is_some()
            || self.root_work_centre_ref.is_some()
            || self.root_order_or_batch_ref.is_some()
            || self.root_operation_execution_ref.is_some()
    }

    fn root_is_delivery(&self) -> bool {
        self.root_kind.as_deref() == Some("consumption")
            && !self.root_is_production()
            && (self.root_is_delivery_issue || self.root_shipment_ref.is_some())
    }

    fn account_role(&self) -> &'static str {
        if let Some(role) = self
            .material_inventory_role
            .as_deref()
            .and_then(InventoryRole::parse)
        {
            return role.name();
        }
        if let Some(role) = self
            .material_type_inventory_role
            .as_deref()
            .and_then(InventoryRole::parse)
        {
            return role.name();
        }
        if self.is_finished_yield {
            InventoryRole::FinishedGoods.name()
        } else {
            InventoryRole::RawMaterial.name()
        }
    }

    fn counterpart_role(&self) -> &'static str {
        if let Some(role) = self.explicit_counterpart_role.as_deref() {
            return match role {
                "goods_received_not_invoiced" => "goods_received_not_invoiced",
                "work_in_progress" => "work_in_progress",
                "cost_of_goods_sold" => "cost_of_goods_sold",
                "inventory_transfer" => "inventory_transfer",
                _ => "variance",
            };
        }
        match self.tx_kind.as_str() {
            "receipt" => {
                if self.is_sales_return {
                    "cost_of_goods_sold"
                } else {
                    "goods_received_not_invoiced"
                }
            }
            "transfer" => "inventory_transfer",
            "output" | "transform" => "work_in_progress",
            "consumption" => {
                if self.is_delivery() {
                    "cost_of_goods_sold"
                } else if self.is_production() {
                    "work_in_progress"
                } else {
                    "variance"
                }
            }
            "correction" => {
                if self.observation.as_deref() == Some("counted") {
                    return "variance";
                }
                match self.root_kind.as_deref() {
                    Some("receipt") => {
                        if self.root_is_sales_return {
                            "cost_of_goods_sold"
                        } else {
                            "goods_received_not_invoiced"
                        }
                    }
                    Some("transfer") => "inventory_transfer",
                    Some("output" | "transform") => "work_in_progress",
                    Some("consumption") => {
                        if self.root_is_delivery() {
                            "cost_of_goods_sold"
                        } else if self.root_is_production() {
                            "work_in_progress"
                        } else {
                            "variance"
                        }
                    }
                    _ => "variance",
                }
            }
            _ => "variance",
        }
    }

    fn movement_kind(&self) -> &'static str {
        match self.entry_kind.as_str() {
            "cost_basis" | "landed_cost" => "cost_basis_adjustment",
            "revaluation" => "revaluation",
            "period_adjustment" => "period_adjustment",
            _ => match self.tx_kind.as_str() {
                "receipt" => {
                    if self.is_sales_return {
                        "sales_return"
                    } else {
                        "receipt"
                    }
                }
                "transfer" => "transfer",
                "output" => "production_output",
                "transform" => {
                    if self.entry_native_qty_negative {
                        "transform_input"
                    } else {
                        "transform_output"
                    }
                }
                "consumption" => {
                    if self.is_delivery() {
                        "delivery_issue"
                    } else if self.is_production() {
                        "production_consumption"
                    } else {
                        "consumption"
                    }
                }
                "correction" => {
                    if self.observation.as_deref() == Some("counted") {
                        "count_adjustment"
                    } else if self.is_sales_return {
                        "sales_return"
                    } else {
                        "correction"
                    }
                }
                _ => "adjustment",
            },
        }
    }

    fn event_name(&self) -> &'static str {
        if self.entry_kind == "posting"
            && self.tx_kind == "correction"
            && self.corrects_transaction_id.is_some()
        {
            COST_REVERSED_EVENT
        } else {
            COST_POSTED_EVENT
        }
    }

    fn cost_center(&self) -> Option<&str> {
        let is_counted_correction =
            self.tx_kind == "correction" && self.observation.as_deref() == Some("counted");
        if is_counted_correction {
            self.work_centre_ref
                .as_deref()
                .or(self.location_cost_center.as_deref())
        } else if self.is_production()
            || (self.tx_kind == "correction" && self.root_is_production())
        {
            self.work_centre_ref
                .as_deref()
                .or(self.root_work_centre_ref.as_deref())
                .or(self.location_cost_center.as_deref())
        } else {
            self.location_cost_center.as_deref()
        }
    }

    fn period(&self) -> &str {
        self.closing_period
            .as_deref()
            .unwrap_or(self.effective_period.as_str())
    }

    fn payload(&self) -> Value {
        let movement_id = format!("cost_entry:{}", self.cost_entry_id);
        let evidence = self
            .cost_evidence
            .as_deref()
            .unwrap_or(self.tx_evidence.as_str());
        let reason = self.cost_reason.as_deref().or(self.tx_reason.as_deref());
        let request_id = self
            .cost_request_id
            .as_deref()
            .unwrap_or(self.tx_request_id.as_str());
        let mut obj = json!({
            "movement_id": movement_id,
            "cost_entry_id": self.cost_entry_id,
            "company_id": self.company_id,
            "transaction_id": self.transaction_id,
            "transaction_entry_id": self.transaction_entry_id,
            "movement_kind": self.movement_kind(),
            "transaction_kind": self.tx_kind,
            "entry_kind": self.entry_kind,
            "cost_source": self.cost_source,
            "item_id": self.item_id,
            "sku": self.sku,
            "lot_id": self.lot_id,
            "lot_code": self.lot_code,
            "lot_kind": self.lot_kind,
            "quantity": self.quantity,
            "native_unit_code": self.native_unit_code,
            "unit_cost": self.unit_cost,
            "amount": self.amount,
            "currency_code": self.currency_code,
            "effective_date": self.effective_date,
            "period": self.period(),
            "closing_id": self.closing_id,
            "closing_run_number": self.closing_run_number,
            "account_role": self.account_role(),
            "counterpart_role": self.counterpart_role(),
            "cost_center": self.cost_center(),
            "source_reference": {
                "request_id": request_id,
                "evidence": evidence,
                "reason": reason,
                "posting_authority": self.posting_authority,
                "shipment_ref": self.shipment_ref,
                "order_or_batch_ref": self.order_or_batch_ref,
                "operation_execution_ref": self.operation_execution_ref,
            },
            "analytical_dimensions": {
                "location_id": self.location_id,
                "location_code": self.location_code,
                "location_cost_center": self.location_cost_center,
                "work_centre_ref": self.work_centre_ref,
                "order_or_batch_ref": self.order_or_batch_ref,
                "operation_execution_ref": self.operation_execution_ref,
                "shipment_ref": self.shipment_ref,
                "destination_ref": self.destination_ref,
                "output_role": self.output_role,
            },
        });
        if self.event_name() == COST_REVERSED_EVENT {
            if let Some(map) = obj.as_object_mut() {
                map.insert(
                    "reverses_transaction_id".into(),
                    json!(self.corrects_transaction_id),
                );
                map.insert(
                    "reverses_movement_id".into(),
                    json!(self
                        .reverses_cost_entry_id
                        .map(|id| format!("cost_entry:{id}"))),
                );
                map.insert("reversal_reason".into(), json!(self.tx_reason));
            }
        }
        obj
    }
}

/// Where new cost entries are announced: the durable accounting events, and
/// the WIP cost worker a posting authority declares for its own orders.
pub(crate) struct CostOutbox {
    pub(crate) events: Arc<Events>,
    pub(crate) queue: Arc<bilibi_queue::Queue>,
    pub(crate) authorities: Vec<&'static PostingAuthority>,
}

/// Emits durable `factory/inventory.cost_posted` or
/// `factory/inventory.cost_reversed` v1 events for each newly inserted non-zero
/// `factory_inventory_cost_entries` row inside the caller's open
/// `MutationTransaction`, and enqueues the owning authority's WIP cost worker
/// for each order whose Work in Progress a later (non-posting) entry changes.
pub(crate) async fn emit_for_cost_entries(
    tx: &mut MutationTransaction<'_>,
    outbox: &CostOutbox,
    tenant: i64,
    company_id: i64,
    timezone: &str,
    cost_entry_ids: &[i64],
) -> Result<(), Error> {
    if cost_entry_ids.is_empty() {
        return Ok(());
    }
    let rows: Vec<CostEventRow> = tx
        .sql()
        .query(
            &format!("WITH RECURSIVE root_chain(orig_tx_id, tx_id, corrects_id, kind, posting_authority, work_centre_ref, order_or_batch_ref, operation_execution_ref, shipment_ref) AS (
               SELECT t.id, t.id, t.corrects_transaction_id, t.kind, t.posting_authority,
                      t.work_centre_ref, t.order_or_batch_ref, t.operation_execution_ref, t.shipment_ref
               FROM factory_inventory_transactions t
               WHERE t.tenant_id = $1 AND t.company_id = $2
                 AND t.id IN (
                   SELECT DISTINCT c.transaction_id
                   FROM factory_inventory_cost_entries c
                   WHERE c.tenant_id = $1 AND c.company_id = $2 AND c.id = ANY($3)
                 )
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
             )
             SELECT
               c.id AS cost_entry_id,
               c.company_id,
               c.transaction_id,
               c.transaction_entry_id,
               t.kind AS tx_kind,
               c.entry_kind,
               c.cost_source,
               c.counterpart_role AS explicit_counterpart_role,
               m.item_id,
               i.sku,
               e.identity_id AS lot_id,
               iden.code AS lot_code,
               iden.kind AS lot_kind,
               c.native_quantity::text AS quantity,
               u.code AS native_unit_code,
               c.unit_cost::text AS unit_cost,
               c.extended_cost::text AS amount,
               c.currency_code,
               (COALESCE(c.effective_at, t.effective_at) AT TIME ZONE $4)::date::text AS effective_date,
               to_char((COALESCE(c.effective_at, t.effective_at) AT TIME ZONE $4)::date, 'YYYY-MM') AS effective_period,
               c.closing_id,
               CASE WHEN cl.id IS NOT NULL THEN to_char(cl.period_start, 'YYYY-MM') ELSE NULL END AS closing_period,
               cl.run_number AS closing_run_number,
               m.inventory_role AS material_inventory_role,
               mt.inventory_role AS material_type_inventory_role,
               EXISTS(
                 SELECT 1 FROM factory_inventory_finished_yields fy
                 WHERE fy.tenant_id = c.tenant_id AND fy.company_id = c.company_id AND fy.item_id = m.item_id
               ) AS is_finished_yield,
               EXISTS(
                 SELECT 1 FROM factory_inventory_delivery_deductions dd
                 WHERE dd.tenant_id = c.tenant_id AND dd.company_id = c.company_id
                   AND (dd.transaction_id = t.id OR dd.event_key = t.request_id)
               ) AS is_delivery_issue,
               EXISTS(
                 SELECT 1 FROM factory_inventory_sales_returns sr
                 WHERE sr.tenant_id = c.tenant_id AND sr.company_id = c.company_id
                   AND (sr.id = t.sales_return_id OR sr.transaction_id = t.id
                        OR sr.event_key = t.request_id OR {LATER_CORRECTION})
               ) AS is_sales_return,
               e.observation,
               (e.native_quantity < 0) AS entry_native_qty_negative,
               t.request_id AS tx_request_id,
               c.request_id AS cost_request_id,
               t.evidence AS tx_evidence,
               c.evidence AS cost_evidence,
               t.reason AS tx_reason,
               c.reason AS cost_reason,
               t.posting_authority,
               t.operation_execution_ref,
               t.order_or_batch_ref,
               t.work_centre_ref,
               t.shipment_ref,
               t.destination_ref,
               e.output_role,
               l.id AS location_id,
               l.code AS location_code,
               l.cost_center AS location_cost_center,
               t.corrects_transaction_id,
               (
                 SELECT CASE WHEN count(*) = 1 THEN min(oc.id) ELSE NULL END
                 FROM factory_inventory_cost_entries oc
                 JOIN factory_inventory_transaction_entries oe
                   ON oe.company_id = oc.company_id AND oe.id = oc.transaction_entry_id
                 WHERE t.corrects_transaction_id IS NOT NULL
                   AND c.entry_kind = 'posting'
                   AND oc.tenant_id = c.tenant_id
                   AND oc.company_id = c.company_id
                   AND oc.transaction_id = t.corrects_transaction_id
                   AND oc.entry_kind = 'posting'
                   AND oc.extended_cost <> 0
                   AND oc.material_id = c.material_id
                   AND oc.location_id = c.location_id
                   AND oe.identity_id IS NOT DISTINCT FROM e.identity_id
               ) AS reverses_cost_entry_id,
               r.root_kind,
               r.root_posting_authority,
               r.root_work_centre_ref,
               r.root_order_or_batch_ref,
               r.root_operation_execution_ref,
               r.root_shipment_ref,
               EXISTS(
                 SELECT 1 FROM factory_inventory_delivery_deductions dd
                 JOIN factory_inventory_transactions rt
                   ON rt.tenant_id = c.tenant_id AND rt.company_id = c.company_id AND rt.id = r.root_tx_id
                 WHERE dd.tenant_id = c.tenant_id AND dd.company_id = c.company_id
                   AND (dd.transaction_id = rt.id OR dd.event_key = rt.request_id)
               ) AS root_is_delivery_issue,
               EXISTS(
                 SELECT 1 FROM factory_inventory_sales_returns sr
                 JOIN factory_inventory_transactions rt
                   ON rt.tenant_id = c.tenant_id AND rt.company_id = c.company_id AND rt.id = r.root_tx_id
                 WHERE sr.tenant_id = c.tenant_id AND sr.company_id = c.company_id
                   AND (sr.id = rt.sales_return_id OR sr.transaction_id = rt.id
                        OR sr.event_key = rt.request_id
                        OR rt.request_id = sr.event_key || ':' || rt.corrects_transaction_id)
               ) AS root_is_sales_return
             FROM factory_inventory_cost_entries c
             JOIN factory_inventory_transactions t
               ON t.company_id = c.company_id AND t.id = c.transaction_id
             JOIN factory_inventory_transaction_entries e
               ON e.company_id = c.company_id AND e.id = c.transaction_entry_id
             JOIN factory_inventory_materials m
               ON m.company_id = c.company_id AND m.id = c.material_id
             JOIN commerce_inventory_items i
               ON i.company_id = m.company_id AND i.id = m.item_id
             JOIN factory_inventory_units u
               ON u.company_id = c.company_id AND u.id = c.native_unit_id
             JOIN factory_inventory_locations l
               ON l.company_id = c.company_id AND l.id = c.location_id
             LEFT JOIN factory_inventory_material_types mt
               ON mt.company_id = m.company_id AND mt.id = m.material_type_id
             LEFT JOIN factory_inventory_identities iden
               ON iden.company_id = e.company_id AND iden.id = e.identity_id
             LEFT JOIN factory_inventory_closings cl
               ON cl.company_id = c.company_id AND cl.id = c.closing_id
             LEFT JOIN roots r
               ON r.orig_tx_id = t.id
             WHERE c.tenant_id = $1
               AND c.company_id = $2
               AND c.id = ANY($3)
               AND c.extended_cost <> 0
             ORDER BY c.id ASC"),
            &[&tenant, &company_id, &cost_entry_ids, &timezone],
        )
        .await?
        .into_iter()
        .map(|row| CostEventRow {
            cost_entry_id: row.get("cost_entry_id"),
            company_id: row.get("company_id"),
            transaction_id: row.get("transaction_id"),
            transaction_entry_id: row.get("transaction_entry_id"),
            tx_kind: row.get("tx_kind"),
            entry_kind: row.get("entry_kind"),
            cost_source: row.get("cost_source"),
            explicit_counterpart_role: row.get("explicit_counterpart_role"),
            item_id: row.get("item_id"),
            sku: row.get("sku"),
            lot_id: row.get("lot_id"),
            lot_code: row.get("lot_code"),
            lot_kind: row.get("lot_kind"),
            quantity: row.get("quantity"),
            native_unit_code: row.get("native_unit_code"),
            unit_cost: row.get("unit_cost"),
            amount: row.get("amount"),
            currency_code: row.get("currency_code"),
            effective_date: row.get("effective_date"),
            effective_period: row.get("effective_period"),
            closing_id: row.get("closing_id"),
            closing_period: row.get("closing_period"),
            closing_run_number: row.get("closing_run_number"),
            material_inventory_role: row.get("material_inventory_role"),
            material_type_inventory_role: row.get("material_type_inventory_role"),
            is_finished_yield: row.get("is_finished_yield"),
            is_delivery_issue: row.get("is_delivery_issue"),
            is_sales_return: row.get("is_sales_return"),
            observation: row.get("observation"),
            entry_native_qty_negative: row.get("entry_native_qty_negative"),
            tx_request_id: row.get("tx_request_id"),
            cost_request_id: row.get("cost_request_id"),
            tx_evidence: row.get("tx_evidence"),
            cost_evidence: row.get("cost_evidence"),
            tx_reason: row.get("tx_reason"),
            cost_reason: row.get("cost_reason"),
            posting_authority: row.get("posting_authority"),
            operation_execution_ref: row.get("operation_execution_ref"),
            order_or_batch_ref: row.get("order_or_batch_ref"),
            work_centre_ref: row.get("work_centre_ref"),
            shipment_ref: row.get("shipment_ref"),
            destination_ref: row.get("destination_ref"),
            output_role: row.get("output_role"),
            location_id: row.get("location_id"),
            location_code: row.get("location_code"),
            location_cost_center: row.get("location_cost_center"),
            corrects_transaction_id: row.get("corrects_transaction_id"),
            reverses_cost_entry_id: row.get("reverses_cost_entry_id"),
            root_kind: row.get("root_kind"),
            root_posting_authority: row.get("root_posting_authority"),
            root_work_centre_ref: row.get("root_work_centre_ref"),
            root_order_or_batch_ref: row.get("root_order_or_batch_ref"),
            root_operation_execution_ref: row.get("root_operation_execution_ref"),
            root_shipment_ref: row.get("root_shipment_ref"),
            root_is_delivery_issue: row.get("root_is_delivery_issue"),
            root_is_sales_return: row.get("root_is_sales_return"),
        })
        .collect();

    let mut changed_wip = BTreeSet::new();
    for row in rows {
        if row.entry_kind != "posting" && row.counterpart_role() == "work_in_progress" {
            if let (Some(module), Some(code)) = (
                row.posting_authority.as_deref(),
                row.order_or_batch_ref.as_deref().filter(|c| !c.is_empty()),
            ) {
                changed_wip.insert((module.to_owned(), code.to_owned()));
            }
        }
        let subject = format!("material:{}:{}", row.company_id, row.item_id);
        let key = format!("cost_entry:{}", row.cost_entry_id);
        let payload = row.payload();
        outbox
            .events
            .record(
                tx,
                NewEvent {
                    name: row.event_name(),
                    subject: &subject,
                    key: &key,
                    payload,
                },
            )
            .await?;
    }
    for (module, order_code) in changed_wip {
        let Some((worker_id, principal)) = outbox
            .authorities
            .iter()
            .find(|authority| authority.module() == module)
            .and_then(|authority| authority.wip_cost_worker())
        else {
            continue;
        };
        let system =
            bilibi_authz::SystemScope::rehydrate(tx.sql(), tenant, Some(principal)).await?;
        outbox
            .queue
            .enqueue_system_within(
                tx,
                &system,
                worker_id,
                json!({ "company_id": company_id, "order_code": order_code }),
            )
            .await?;
    }
    Ok(())
}
