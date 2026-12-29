//! What happens to a custom job after its first draw: a cost revised after it
//! ended, an offcut returned in a later run, and a job naming a product with a
//! stocked finished yield.
use crate::{core_products, dec, plan_commit, verify, wip_events_for_order, Actor, Error};
use bilibi_agent_api::plans::Plans;
use bilibi_database::Db;
use bilibi_factory_inventory::{
    CostBasisRequest, Inventory, MaterialTransaction, MaterialTyping, NewItem, Observation,
    OrderCostSummary, PostingRequest, StockLine,
};
use bilibi_factory_product_definition::{NewDefinition, ProductDefinition};
use bilibi_factory_production_execution::ProductionExecution;
use serde_json::{json, Value};
use std::time::Duration;

pub(crate) struct Stores {
    pub(crate) length_unit: i64,
    pub(crate) piece_unit: i64,
    pub(crate) rack: i64,
    pub(crate) offcuts: i64,
}

struct Shop<'a> {
    inventory: std::sync::Arc<Inventory>,
    pe: std::sync::Arc<ProductionExecution>,
    plans: std::sync::Arc<Plans>,
    manager: &'a Actor,
}

impl Shop<'_> {
    async fn material(&self, db: &mut Db, sku: &str, unit: i64) -> Result<i64, Error> {
        Ok(self
            .inventory
            .create_material(
                db,
                &self.manager.scope,
                1,
                &NewItem {
                    sku: sku.into(),
                    title: sku.into(),
                    status: Some("active".into()),
                    currency_code: Some("MYR".into()),
                    ..NewItem::default()
                },
                unit,
                &MaterialTyping::default(),
            )
            .await?
            .item_id)
    }

    async fn receive(
        &self,
        db: &mut Db,
        item: i64,
        location: i64,
        quantity: &str,
        unit_cost: &str,
    ) -> Result<MaterialTransaction, Error> {
        Ok(self
            .inventory
            .record_receipt(
                db,
                &self.manager.scope,
                1,
                &PostingRequest {
                    request_id: format!("rcpt-follow-up-{item}"),
                    evidence: "Supplier delivery".into(),
                    lines: vec![StockLine {
                        item_id: item,
                        location_id: Some(location),
                        quantity: dec(quantity),
                        observation: Observation::Measured,
                        unit_cost: Some(dec(unit_cost)),
                        ..StockLine::default()
                    }],
                    ..PostingRequest::default()
                },
            )
            .await?)
    }

    async fn job(&self, db: &mut Db, code: &str, product: Option<i64>) -> Result<i64, Error> {
        let created = plan_commit(
            db,
            &self.plans,
            self.manager,
            "factory.production_execution.order.create",
            json!({"company_id": 1, "code": code, "description": "Follow-up job", "product_id": product}),
        )
        .await?;
        let id = created["order"]["id"].as_i64().ok_or("missing order id")?;
        self.pe
            .release_order(db, &self.manager.scope, 1, id, None)
            .await?;
        self.pe
            .start_order(db, &self.manager.scope, 1, id, None)
            .await?;
        Ok(id)
    }

    async fn run_job(
        &self,
        db: &mut Db,
        order: i64,
        request: &str,
        inputs: Value,
        outputs: Value,
    ) -> Result<(), Error> {
        let now = jiff::Timestamp::now().to_string();
        plan_commit(
            db,
            &self.plans,
            self.manager,
            "factory.production_execution.operation.complete",
            json!({
                "company_id": 1,
                "order_id": order,
                "request_id": request,
                "operation_code": "TURN",
                "started_at": now,
                "completed_at": now,
                "evidence": request,
                "inputs": inputs,
                "outputs": outputs,
            }),
        )
        .await?;
        Ok(())
    }

    async fn end(&self, db: &mut Db, order: i64) -> Result<(), Error> {
        self.pe
            .end_order(db, &self.manager.scope, 1, order, None)
            .await?;
        Ok(())
    }
}

fn amounts(events: &[Value]) -> Vec<(String, String)> {
    events
        .iter()
        .map(|e| {
            (
                e["reason"].as_str().unwrap_or("").to_owned(),
                e["amount"].as_str().unwrap_or("").to_owned(),
            )
        })
        .collect()
}

fn relief(reason: &str, amount: &str) -> (String, String) {
    (reason.to_owned(), amount.to_owned())
}

fn draw(item: i64, location: i64, quantity: &str) -> Value {
    json!([{"item_id": item, "location_id": location, "quantity": quantity, "observation": "measured"}])
}

pub(crate) async fn run(
    app: &'static bilibi_web::App,
    db: &mut Db,
    manager: &Actor,
    stores: &Stores,
) -> Result<(), Error> {
    let shop = Shop {
        inventory: app.services.get(bilibi_factory_inventory::SERVICE)?,
        pe: app
            .services
            .get(bilibi_factory_production_execution::SERVICE)?,
        plans: app.services.get("base/agent_api.plans")?,
        manager,
    };

    println!("== 9. Cost revised after a job ended relieves the added WIP");
    let brass = shop.material(db, "BRASS-20MM", stores.length_unit).await?;
    let receipt = shop.receive(db, brass, stores.rack, "100", "1.00").await?;
    let late = shop.job(db, "MO-LATE-01 ", None).await?;
    shop.run_job(
        db,
        late,
        "mo-late-01",
        draw(brass, stores.rack, "40"),
        json!([]),
    )
    .await?;
    shop.end(db, late).await?;
    shop.inventory
        .record_cost_basis(
            db,
            &manager.scope,
            1,
            &CostBasisRequest {
                request_id: "basis-brass-01".into(),
                transaction_entry_id: receipt.entries[0].id,
                unit_cost: Some(dec("1.25")),
                extended_cost: None,
                evidence: "Supplier invoice".into(),
                reason: None,
            },
        )
        .await?;
    let mut late_events = Vec::new();
    for _ in 0..80 {
        late_events = wip_events_for_order(db, late).await?;
        if late_events.len() > 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    verify(
        "Revised receipt cost after end_order relieves the added -10.00 as cost_adjustment",
        amounts(&late_events)
            == vec![
                relief("order_ended", "-40.00"),
                relief("cost_adjustment", "-10.00"),
            ],
    )?;

    println!("== 10. Offcut returned in a later run is valued as the job drew it");
    let bar = shop.material(db, "BAR-RETURN", stores.length_unit).await?;
    shop.receive(db, bar, stores.rack, "4000", "0.20").await?;
    let ret = shop.job(db, "MO-RET-01", None).await?;
    shop.run_job(
        db,
        ret,
        "mo-ret-01-cut",
        draw(bar, stores.rack, "3000"),
        json!([]),
    )
    .await?;
    shop.run_job(
        db,
        ret,
        "mo-ret-01-return",
        json!([]),
        json!([{"item_id": bar, "location_id": stores.offcuts, "quantity": "1800", "observation": "measured", "output_role": "offcut"}]),
    )
    .await?;
    let valuation = shop
        .inventory
        .get_material_valuation(db, &manager.scope, 1, bar, None)
        .await?;
    let costs = shop
        .pe
        .order_cost_summary(db, &manager.scope, 1, ret)
        .await?;
    verify(
        "Later offcut return: 2,800 mm on hand at MYR 560.00 and job cost MYR 240.00",
        dec(&valuation.summary.on_hand_quantity) == dec("2800")
            && dec(&valuation.summary.total_value) == dec("560.00")
            && costs
                == vec![OrderCostSummary {
                    currency_code: "MYR".into(),
                    material_cost: "240.00".into(),
                    unabsorbed_wip: "240.00".into(),
                }],
    )?;
    let excess = shop.run_job(
        db, ret, "mo-ret-01-excess", json!([]),
        json!([{"item_id": bar, "location_id": stores.offcuts, "quantity": "1201", "observation": "measured", "output_role": "offcut"}]),
    ).await;
    verify(
        "an output-only return cannot draw the same value twice",
        excess.is_err(),
    )?;
    shop.end(db, ret).await?;
    verify(
        "Later offcut return: end_order relieves only the net -240.00",
        amounts(&wip_events_for_order(db, ret).await?) == vec![relief("order_ended", "-240.00")],
    )?;

    println!("== 11. Job naming a product with a finished yield relieves when it ends");
    let finished = shop.material(db, "FG-BUSH", stores.piece_unit).await?;
    let product = {
        let client = db.get().await?;
        core_products::goods(&**client, manager.scope.tenant(), "FG-BUSH", "Bush").await?
    };
    db.release();
    app.services
        .get::<ProductDefinition>(bilibi_factory_product_definition::SERVICE)?
        .create_definition(
            db,
            &manager.scope,
            1,
            &NewDefinition {
                product_id: product,
                item_id: finished,
            },
        )
        .await?;
    let repair = shop.job(db, "MO-REPAIR-01", Some(product)).await?;
    shop.run_job(
        db,
        repair,
        "mo-repair-01",
        draw(brass, stores.rack, "10"),
        json!([]),
    )
    .await?;
    let open_events = wip_events_for_order(db, repair).await?;
    shop.end(db, repair).await?;
    verify(
        "Finished-yield job holds WIP while open and relieves -12.50 on end_order",
        open_events.is_empty()
            && amounts(&wip_events_for_order(db, repair).await?)
                == vec![relief("order_ended", "-12.50")],
    )?;
    Ok(())
}
