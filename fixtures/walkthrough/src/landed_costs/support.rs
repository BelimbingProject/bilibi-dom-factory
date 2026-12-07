//! Helper types, event publishers, queue runner, and payload builders for the
//! landed-cost walkthrough.

use bilibi_agent_api::plans::{PlanAuthority, PlanIdentity, PlannedOperation, Plans};
use bilibi_database_pool::Pool;
use bilibi_events::Recorded;
use bilibi_factory_inventory::{
    Inventory, LandedCostEvent, LandedCostEventStatus, PurchaseReceiptStatus,
};
use bilibi_tenancy::{ProofFuture, Scope};
use bilibi_ui::page::{LiveInput, LiveRequest, PageRequest, PageService};
use serde_json::{json, Value};
use std::{collections::HashMap, sync::Arc, time::Duration};
use tokio_postgres::Transaction;

pub type Error = Box<dyn std::error::Error>;

pub fn check(label: &str, correct: bool) -> Result<(), Error> {
    if !correct {
        return Err(format!("{label}: unexpected result").into());
    }
    println!("{label}: verified");
    Ok(())
}

pub struct Browser {
    pub app: &'static bilibi_web::App,
    pub token: String,
}

impl PlanAuthority for Browser {
    fn verify<'a>(&'a self, tx: &'a Transaction<'_>) -> ProofFuture<'a, PlanIdentity> {
        Box::pin(async move {
            let scope = self.app.security.sessions.hold(tx, &self.token).await?;
            Ok(PlanIdentity {
                scope,
                credential_binding: format!("browser:{}", self.token),
            })
        })
    }
}

pub struct Actor {
    pub scope: Scope,
    pub browser: Browser,
}

pub async fn login_actor(
    db: &mut bilibi_database::Db,
    app: &'static bilibi_web::App,
    email: &str,
) -> Result<Actor, Error> {
    let login = app
        .user
        .login(db, email, bilibi_walkthrough_fixture::PASSWORD)
        .await?;
    Ok(Actor {
        scope: app.security.guard(db, &login.token).await?,
        browser: Browser {
            app,
            token: login.token,
        },
    })
}

pub fn spawn_jobs(
    app: &bilibi_web::App,
    pool: &Pool,
) -> (
    tokio::sync::watch::Sender<bool>,
    tokio::task::JoinHandle<bilibi_database::Result<()>>,
) {
    let (shutdown, receiver) = tokio::sync::watch::channel(false);
    let executor = bilibi_queue::Executor::from_services(
        &app.services,
        pool,
        bilibi_queue::Config {
            concurrency: 2,
            poll_interval: Duration::from_millis(50),
            lease_seconds: 30,
            max_runtime: Duration::from_secs(60),
        },
    )
    .expect("queue executor");
    let running = tokio::spawn(async move { executor.run(receiver).await });
    (shutdown, running)
}

pub async fn stop_jobs(
    shutdown: tokio::sync::watch::Sender<bool>,
    running: tokio::task::JoinHandle<bilibi_database::Result<()>>,
) -> Result<(), Error> {
    let _ = shutdown.send(true);
    running.await??;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub async fn publish_event(
    boundary: &bilibi_database::MutationBoundary,
    db: &mut bilibi_database::Db,
    events: &bilibi_events::Events,
    scope: &Scope,
    name: &str,
    subject: &str,
    key: &str,
    payload: &Value,
) -> Result<Recorded, Error> {
    let client = db.get_mut().await?;
    let mut tx = boundary
        .begin(client, scope.mutation_context("walkthrough.publish_event"))
        .await?;
    let recorded = events
        .record(
            &mut tx,
            bilibi_events::NewEvent {
                name,
                subject,
                key,
                payload: payload.clone(),
            },
        )
        .await?;
    tx.commit().await?;
    Ok(recorded)
}

pub async fn wait_receipt_posted(
    db: &bilibi_database::Db,
    inventory: &Inventory,
    scope: &Scope,
    event_key: &str,
) -> Result<(), Error> {
    for _ in 0..80 {
        let rows = inventory
            .list_purchase_receipts(db, scope, 1, None, Some(200))
            .await?;
        if let Some(found) = rows.into_iter().find(|r| r.event_key == event_key) {
            if found.status == PurchaseReceiptStatus::Posted {
                return Ok(());
            }
            if found.status == PurchaseReceiptStatus::Exception {
                return Err(format!(
                    "receipt {event_key} hit exception: {:?}",
                    found.exception_message
                )
                .into());
            }
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    Err(format!("timed out waiting for purchase receipt {event_key}").into())
}

pub async fn wait_landed_cost_settled(
    db: &bilibi_database::Db,
    inventory: &Inventory,
    scope: &Scope,
    event_key: &str,
) -> Result<LandedCostEvent, Error> {
    for _ in 0..80 {
        let rows = inventory
            .list_landed_costs(db, scope, 1, None, Some(200))
            .await?;
        if let Some(found) = rows.into_iter().find(|r| r.event_key == event_key) {
            if found.status != LandedCostEventStatus::Pending {
                return Ok(found);
            }
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    Err(format!("timed out waiting for landed cost {event_key}").into())
}

#[allow(clippy::too_many_arguments)]
pub fn receipt_event_payload(
    receipt_id: i64,
    receipt_number: i64,
    order_id: i64,
    order_line_id: i64,
    receipt_line_id: i64,
    sku: &str,
    qty: &str,
    unit_cost: &str,
    lot_code: Option<&str>,
    posted_at: &str,
    received_on: &str,
) -> Value {
    json!({
        "company_id": 1,
        "posting_id": receipt_id * 10,
        "posted_at": posted_at,
        "receipt_id": receipt_id,
        "receipt_number": receipt_number,
        "kind": "receipt",
        "reverses_receipt_id": Value::Null,
        "reason": Value::Null,
        "order_id": order_id,
        "order_number": order_id,
        "supplier_id": 1,
        "received_on": received_on,
        "supplier_reference": format!("GR-REF-{receipt_number}"),
        "notes": Value::Null,
        "currency_code": "MYR",
        "part_index": 1,
        "part_count": 1,
        "line": {
            "id": receipt_line_id,
            "line_number": 1,
            "order_line_id": order_line_id,
            "order_line_number": 1,
            "description": format!("Receipt line for {sku}"),
            "unit": "KG",
            "ordered_quantity": qty,
            "received_quantity": qty,
            "rejected_quantity": "0",
            "rejection_reason": Value::Null,
            "sku": sku,
            "location_code": "RECEIVING",
            "unit_cost": unit_cost,
            "lot_code": lot_code,
        }
    })
}

#[allow(clippy::too_many_arguments)]
pub fn landed_cost_payload(
    posting_id: i64,
    landed_cost_id: i64,
    landed_cost_number: i64,
    kind: &str,
    reverses_landed_cost_id: Option<i64>,
    reason: Option<&str>,
    effective_on: &str,
    currency_code: &str,
    receipt_id: i64,
    receipt_number: i64,
    order_id: i64,
    order_line_id: i64,
    receipt_line_id: i64,
    received_quantity: &str,
    allocated_amount: &str,
    unit_cost_delta: &str,
    posted_at: &str,
) -> Value {
    json!({
        "company_id": 1,
        "posting_id": posting_id,
        "posted_at": posted_at,
        "landed_cost_id": landed_cost_id,
        "landed_cost_number": landed_cost_number,
        "kind": kind,
        "reverses_landed_cost_id": reverses_landed_cost_id,
        "reason": reason,
        "effective_on": effective_on,
        "currency_code": currency_code,
        "supplier_id": 2,
        "reference": format!("LC-FREIGHT-{landed_cost_number}"),
        "receipt_id": receipt_id,
        "receipt_number": receipt_number,
        "order_id": order_id,
        "order_number": order_id,
        "order_line_id": order_line_id,
        "receipt_line_id": receipt_line_id,
        "received_quantity": received_quantity,
        "allocated_amount": allocated_amount,
        "unit_cost_delta": unit_cost_delta,
        "charges": [{
            "charge_id": posting_id,
            "description": "Ocean freight",
            "charge_type": "freight",
            "allocation_method": "value",
            "source_currency": currency_code,
            "source_amount": allocated_amount,
            "exchange_rate": "1",
            "allocated_amount": allocated_amount,
            "unit_cost_delta": unit_cost_delta,
        }],
        "part_index": 1,
        "part_count": 1,
    })
}

pub async fn run_plan(
    plans: &Arc<Plans>,
    db: &mut bilibi_database::Db,
    who: &Actor,
    operation: &str,
    input: Value,
) -> Result<Value, Error> {
    let ops = [PlannedOperation {
        key: operation.into(),
        input,
    }];
    let review = plans.preview(db, &who.browser, &ops).await?;
    if review["valid"] != true {
        return Err(format!("plan preview for {operation} refused: {review}").into());
    }
    let committed = plans.commit(db, &who.scope, &who.browser, &ops).await?;
    Ok(committed["results"][0]["result"]["result"].clone())
}

pub async fn open_page(
    db: &mut bilibi_database::Db,
    page: &PageService<Scope, bilibi_database::Error>,
    scope: &Scope,
    operation: &'static str,
    query: &HashMap<String, String>,
) -> Result<String, Error> {
    let path = HashMap::new();
    let mut state = page
        .0
        .mount(PageRequest {
            db,
            operation,
            scope: Some(scope),
            path: &path,
            query,
            body: &[],
            framed: false,
        })
        .await?
        .ok_or("page not live")?;
    let body = state
        .update(LiveRequest {
            db,
            scope,
            credential: "",
            input: LiveInput::Refresh,
        })
        .await?;
    Ok(body.html)
}
