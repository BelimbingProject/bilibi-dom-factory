//! Public values of Bilimbi.Factory.ProductionExecution; persistence stays private.
use bilibi_factory_inventory::{StockLine, Variance};
use serde::{Deserialize, Serialize};
use std::time::SystemTime;

/// What a production order stands for: one customer order or one batch.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OrderKind {
    #[default]
    Order,
    Batch,
}
impl OrderKind {
    pub fn name(self) -> &'static str {
        match self {
            Self::Order => "order",
            Self::Batch => "batch",
        }
    }
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "order" => Some(Self::Order),
            "batch" => Some(Self::Batch),
            _ => None,
        }
    }
}

/// Lifecycle stage of a production order: Created -> Released -> Started -> Ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OrderStatus {
    Created,
    Released,
    Started,
    Ended,
}
impl OrderStatus {
    pub fn name(self) -> &'static str {
        match self {
            Self::Created => "created",
            Self::Released => "released",
            Self::Started => "started",
            Self::Ended => "ended",
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            Self::Created => "Created",
            Self::Released => "Released",
            Self::Started => "Started",
            Self::Ended => "Ended",
        }
    }
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "created" => Some(Self::Created),
            "released" => Some(Self::Released),
            "started" => Some(Self::Started),
            "ended" => Some(Self::Ended),
            _ => None,
        }
    }
}

/// A production order or batch: either bound to exact published formula and
/// routing revisions (`product_id`, `formula_version`, `routing_version`), or
/// a custom make-to-order job carrying a plain `description` and optional
/// confirmed sales order line link.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Order {
    pub id: i64,
    pub company_id: i64,
    pub code: String,
    pub kind: OrderKind,
    pub status: OrderStatus,
    pub version: i32,
    pub product_id: Option<i64>,
    pub formula_version: Option<i32>,
    pub routing_version: Option<i32>,
    pub description: Option<String>,
    pub sales_order_id: Option<i64>,
    pub sales_order_line_number: Option<i32>,
    pub sales_order_number: Option<String>,
    pub demand_ref: Option<String>,
    /// `live` for an order created here, `import` for one brought in from
    /// another system. It never changes. An imported order is released here
    /// only while it is `accepted`.
    pub origin: Source,
    /// Whether an imported order is accepted as local work.
    pub accepted: bool,
    /// How many times this order was accepted or withdrawn; `0` when never.
    pub acceptance_revision: i32,
    pub released_at: Option<SystemTime>,
    pub started_at: Option<SystemTime>,
    pub ended_at: Option<SystemTime>,
}

impl Order {
    /// Whether this order runs without frozen formula and routing revisions.
    pub fn is_custom(&self) -> bool {
        self.formula_version.is_none() && self.routing_version.is_none()
    }

    /// Whether this imported order still waits for acceptance before release.
    pub fn awaits_acceptance(&self) -> bool {
        self.origin == Source::Import && !self.accepted && self.status == OrderStatus::Created
    }
}

/// A supervisor's decision that an imported order continues as local work.
#[derive(Clone, Debug)]
pub struct NewAcceptance {
    /// Company-unique retry key, at most 240 bytes.
    pub acceptance_id: String,
    /// The order's `acceptance_revision` the decision was made on.
    pub expected_revision: i32,
    /// Approved quantity still to make, as an exact positive decimal.
    pub remaining_quantity: String,
    pub unit_id: i64,
    /// Work here starts at or after this time; earlier work belongs to the
    /// system the order came from.
    pub live_from: SystemTime,
    pub reason: String,
    /// Reference to the reviewed source evidence.
    pub evidence: String,
}

/// Taking an acceptance back before the order is released.
#[derive(Clone, Debug)]
pub struct AcceptanceWithdrawal {
    pub acceptance_id: String,
    /// The order's `acceptance_revision` the decision was made on.
    pub expected_revision: i32,
    pub reason: String,
}

/// One saved acceptance, with its withdrawal when there is one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OrderAcceptance {
    pub order_id: i64,
    pub acceptance_id: String,
    pub revision: i32,
    pub remaining_quantity: String,
    pub unit_id: i64,
    pub unit_code: String,
    pub live_from: SystemTime,
    pub reason: String,
    pub evidence: String,
    pub actor: Approver,
    pub accepted_at: SystemTime,
    pub withdrawal: Option<WithdrawnAcceptance>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WithdrawnAcceptance {
    pub revision: i32,
    pub reason: String,
    pub actor: Approver,
    pub withdrawn_at: SystemTime,
}

/// Filter and pagination parameters for listing production orders.
#[derive(Clone, Debug, Default)]
pub struct OrderListFilter {
    pub status: Option<OrderStatus>,
    pub kind: Option<OrderKind>,
    pub search: Option<String>,
    pub limit: Option<i64>,
    pub offset: i64,
}

/// One filtered page of production orders with the matching total.
#[derive(Clone, Debug)]
pub struct OrderPage {
    pub orders: Vec<Order>,
    pub total: i64,
}

/// Attributes of a new order. Supply either `product_id` + `formula_version` +
/// `routing_version` for a defined product run, or `description` /
/// `sales_order_id` + `sales_order_line_number` for a custom job.
#[derive(Clone, Debug, Default)]
pub struct NewOrder {
    pub code: String,
    pub kind: OrderKind,
    pub product_id: Option<i64>,
    pub formula_version: Option<i32>,
    pub routing_version: Option<i32>,
    pub description: Option<String>,
    pub sales_order_id: Option<i64>,
    pub sales_order_line_number: Option<i32>,
    pub demand_ref: Option<String>,
    pub work_plan: crate::traveller::WorkPlan,
}

/// One confirmed customer sales order line staged from `commerce/sales` events,
/// together with any production orders opened for it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StagedSalesOrderLine {
    pub sales_order_id: i64,
    pub sales_order_number: String,
    pub sales_order_status: String,
    pub customer_code: Option<String>,
    pub eta: Option<String>,
    pub line_number: i32,
    pub product_id: Option<i64>,
    pub product_code: Option<String>,
    pub description: Option<String>,
    pub unit: String,
    pub ordered_quantity: String,
    pub delivered_quantity: String,
}

/// One immutable custom-job Work in Progress relief entry.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WipRelief {
    pub id: i64,
    pub order_id: i64,
    pub order_code: String,
    pub sales_order_id: Option<i64>,
    pub sales_order_line_number: Option<i32>,
    pub reason: String,
    pub currency_code: String,
    /// Positive when WIP relieved to `cost_of_goods_sold`; negative when a
    /// sales return reversed relieved WIP on an open job.
    pub relieved_amount: String,
    pub effective_date: String,
    pub period: String,
    pub recorded_at: SystemTime,
}

/// Where a completion came from. An import needs the import capability.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    Live,
    Import,
}
impl Source {
    pub fn name(self) -> &'static str {
        match self {
            Self::Live => "live",
            Self::Import => "import",
        }
    }
}

/// Who approved something: an imported override's historical approver (source
/// evidence only), or the signed-in person behind an order acceptance.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Approver {
    /// `user`, or `agent` with `acting_for_user_id`.
    pub kind: String,
    pub id: i64,
    pub acting_for_user_id: Option<i64>,
}

/// A request to consume held material early. The recorder is always the
/// Scope's user; a live override is approved by the same user. An import also
/// carries its source `evidence`, the historical `occurred_at` (not after
/// completion) and optionally the historical `approver`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct HoldOverrideRequest {
    pub reason: String,
    pub evidence: Option<String>,
    pub occurred_at: Option<SystemTime>,
    pub approver: Option<Approver>,
}

/// One completed operation, live or imported. `request_id` is the
/// company-unique retry key. On custom orders without a routing revision,
/// `resource_id` is optional.
#[derive(Clone, Debug)]
pub struct Completion {
    pub request_id: String,
    pub operation_code: String,
    pub resource_id: Option<i64>,
    pub operator_type: String,
    pub operator_id: i64,
    pub started_at: SystemTime,
    pub completed_at: SystemTime,
    pub evidence: String,
    pub inputs: Vec<StockLine>,
    pub outputs: Vec<StockLine>,
    pub variance: Option<Variance>,
    pub hold_override: Option<HoldOverrideRequest>,
}

#[derive(Clone, Debug)]
pub struct Execution {
    pub id: i64,
    pub company_id: i64,
    pub order_id: i64,
    pub request_id: String,
    pub source: Source,
    pub operation_code: String,
    pub resource_id: Option<i64>,
    pub operator_type: String,
    pub operator_id: i64,
    pub started_at: SystemTime,
    pub completed_at: SystemTime,
    pub inputs: Vec<StockLine>,
    pub outputs: Vec<StockLine>,
    pub variance: Option<Variance>,
    pub evidence: String,
    pub inventory_transaction_id: i64,
    pub formula_version: Option<i32>,
    pub routing_version: Option<i32>,
}

/// A bounded page of completed executions. Pass `next_cursor` unchanged to
/// continue with the same company and time range.
#[derive(Clone, Debug)]
pub struct ExecutionPage {
    pub executions: Vec<Execution>,
    pub next_cursor: Option<String>,
}

/// Immutable evidence that held material was consumed early.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HoldOverride {
    pub id: i64,
    pub execution_id: i64,
    pub inventory_transaction_id: i64,
    pub source_transaction_id: i64,
    pub identity_id: i64,
    pub item_id: i64,
    pub source: Source,
    pub actor_type: Option<String>,
    pub actor_id: Option<i64>,
    pub acting_for_user_id: Option<i64>,
    pub recorded_by_type: String,
    pub recorded_by_id: i64,
    pub recorded_by_acting_for_user_id: Option<i64>,
    pub reason: String,
    pub evidence: Option<String>,
    pub occurred_at: SystemTime,
}
