//! What happens to a custom job after its first draw: a cost revised after it
//! ended, an offcut returned in a later run, a job naming a product with a
//! stocked finished yield, and returned offcuts repriced with their draws.
use crate::{core_products, dec, plan_commit, verify, wip_events_for_order, Actor, Error};
use bilibi_agent_api::plans::Plans;
use bilibi_database::Db;
use bilibi_factory_inventory::{
    ClosePeriodRequest, CostBasisRequest, Inventory, MaterialTransaction, MaterialTyping, NewItem,
    Observation, OrderCostSummary, PostingRequest, StockLine,
};
use bilibi_factory_product_definition::{NewDefinition, ProductDefinition};
use bilibi_factory_production_execution::ProductionExecution;
use serde_json::{json, Value};
use std::time::{Duration, SystemTime};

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
        effective_at: Option<SystemTime>,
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
                    effective_at,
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
        self.run_job_at(db, order, request, &now, inputs, outputs)
            .await
    }

    async fn run_job_at(
        &self,
        db: &mut Db,
        order: i64,
        request: &str,
        at: &str,
        inputs: Value,
        outputs: Value,
    ) -> Result<(), Error> {
        let mut run = json!({
            "company_id": 1,
            "order_id": order,
            "request_id": request,
            "operation_code": "TURN",
            "started_at": at,
            "completed_at": at,
            "evidence": request,
            "inputs": inputs,
            "outputs": outputs,
        });
        // A draw and its return in one run leave a measured difference.
        let empty = |side: &Value| side.as_array().is_none_or(Vec::is_empty);
        if !empty(&run["inputs"]) && !empty(&run["outputs"]) {
            run["variance"] =
                json!({"shared": {"evidence": "Cut and kerf", "reconciliation_basis": "measured"}});
        }
        plan_commit(
            db,
            &self.plans,
            self.manager,
            "factory.production_execution.operation.complete",
            run,
        )
        .await?;
        Ok(())
    }

    async fn revise(
        &self,
        db: &mut Db,
        request: &str,
        receipt: &MaterialTransaction,
        unit_cost: &str,
        reason: Option<&str>,
    ) -> Result<(), Error> {
        self.inventory
            .record_cost_basis(
                db,
                &self.manager.scope,
                1,
                &CostBasisRequest {
                    request_id: request.into(),
                    transaction_entry_id: receipt.entries[0].id,
                    unit_cost: Some(dec(unit_cost)),
                    extended_cost: None,
                    evidence: "Supplier invoice".into(),
                    reason: reason.map(str::to_owned),
                },
            )
            .await?;
        Ok(())
    }

    /// Stock value of `item` and the job's material cost, in MYR.
    async fn figures(&self, db: &mut Db, item: i64, job: i64) -> Result<Figures, Error> {
        let value = self
            .inventory
            .get_material_valuation(db, &self.manager.scope, 1, item, None)
            .await?
            .summary
            .total_value;
        let cost = self
            .pe
            .order_cost_summary(db, &self.manager.scope, 1, job)
            .await?
            .into_iter()
            .map(|c| c.material_cost)
            .collect();
        Ok((dec(&value), cost))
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
    let receipt = shop
        .receive(db, brass, stores.rack, "100", "1.00", None)
        .await?;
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
    shop.receive(db, bar, stores.rack, "4000", "0.20", None)
        .await?;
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

    revised_draws(db, &shop, stores).await?;
    closed_month(db, &shop, stores).await
}

fn offcut(item: i64, location: i64, quantity: &str) -> Value {
    json!([{"item_id": item, "location_id": location, "quantity": quantity, "observation": "measured", "output_role": "offcut"}])
}

/// Stock value and the job's material cost.
type Figures = (bilibi_factory_inventory::Decimal, String);

fn figures(value: &str, cost: &str) -> Figures {
    (dec(value), cost.to_owned())
}

async fn revised_draws(db: &mut Db, shop: &Shop<'_>, stores: &Stores) -> Result<(), Error> {
    println!("== 12. A revised draw cost reprices the returned offcuts");
    let bar = shop.material(db, "BAR-REVISE", stores.length_unit).await?;
    let receipt = shop
        .receive(db, bar, stores.rack, "4000", "0.20", None)
        .await?;
    // The return is recorded in a later run than the draw.
    let later = shop.job(db, "MO-REV-01", None).await?;
    let cut = draw(bar, stores.rack, "3000");
    shop.run_job(db, later, "mo-rev-01-cut", cut, json!([]))
        .await?;
    let back = offcut(bar, stores.offcuts, "1800");
    shop.run_job(db, later, "mo-rev-01-return", json!([]), back)
        .await?;
    shop.end(db, later).await?;
    // The return is recorded with the draw.
    let same = shop.job(db, "MO-REV-02", None).await?;
    let cut = draw(bar, stores.rack, "500");
    let back = offcut(bar, stores.offcuts, "200");
    shop.run_job(db, same, "mo-rev-02", cut, back).await?;
    // A return whose cost the person typed keeps it.
    let other = shop.material(db, "BAR-TYPED", stores.length_unit).await?;
    let other_receipt = shop
        .receive(db, other, stores.rack, "1000", "0.20", None)
        .await?;
    let typed = shop.job(db, "MO-REV-03", None).await?;
    let cut = draw(other, stores.rack, "100");
    let mut back = offcut(other, stores.offcuts, "50");
    back[0]["unit_cost"] = json!("0.10");
    shop.run_job(db, typed, "mo-rev-03", cut, back).await?;

    shop.revise(db, "basis-bar-revise", &receipt, "0.25", None)
        .await?;
    let later_figures = shop.figures(db, bar, later).await?;
    verify(
        "Later-run return follows the revised draw: job cost 300.00",
        later_figures.1 == "300.00",
    )?;
    let same_figures = shop.figures(db, bar, same).await?;
    verify(
        "Same-run return follows the revised draw: job cost 75.00",
        same_figures.1 == "75.00",
    )?;
    // 4000 at 0.25, less 3500 drawn, plus 1800 and 200 back at 0.25.
    verify(
        "Stock value is 625.00, the 2,500 mm left at 0.25",
        same_figures.0 == dec("625.00"),
    )?;
    shop.revise(db, "basis-bar-typed", &other_receipt, "0.25", None)
        .await?;
    // The typed 5.00 pools with the day's receipt, so the draw takes 24.29.
    let typed_figures = shop.figures(db, other, typed).await?;
    verify(
        "A typed return keeps 5.00: job cost 19.29 and stock value 230.71",
        typed_figures == figures("230.71", "19.29"),
    )?;
    let mut events = Vec::new();
    for _ in 0..80 {
        events = wip_events_for_order(db, later).await?;
        if events.len() > 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    verify(
        "The ended job relieves only the 60.00 it still carries",
        amounts(&events)
            == vec![
                relief("order_ended", "-240.00"),
                relief("cost_adjustment", "-60.00"),
            ],
    )
}

async fn closed_month(db: &mut Db, shop: &Shop<'_>, stores: &Stores) -> Result<(), Error> {
    println!("== 13. A closed month's recalculation reprices the returned offcut");
    let day = jiff::Zoned::now()
        .date()
        .first_of_month()
        .yesterday()?
        .first_of_month()
        .saturating_add(jiff::Span::new().days(14));
    let (year, month) = (i32::from(day.year()), i32::from(day.month()));
    let at = |hour: i8| format!("{day}T{hour:02}:00:00Z");
    let bar = shop.material(db, "BAR-CLOSED", stores.length_unit).await?;
    let received = SystemTime::from(at(1).parse::<jiff::Timestamp>()?);
    let receipt = shop
        .receive(db, bar, stores.rack, "1000", "0.20", Some(received))
        .await?;
    let job = shop.job(db, "MO-CLOSED-01", None).await?;
    let cut = draw(bar, stores.rack, "600");
    shop.run_job_at(db, job, "mo-closed-01-cut", &at(2), cut, json!([]))
        .await?;
    let back = offcut(bar, stores.offcuts, "400");
    shop.run_job_at(db, job, "mo-closed-01-return", &at(3), json!([]), back)
        .await?;

    for (run, note, expected) in [(1, None, 0), (2, Some("Supplier invoice"), 2)] {
        if run == 2 {
            shop.revise(db, "basis-bar-closed", &receipt, "0.30", Some("Invoice"))
                .await?;
        }
        let preview = shop
            .inventory
            .preview_period_closing(db, &shop.manager.scope, 1, year, month)
            .await?;
        verify(
            &format!("run {run} plans {expected} adjustment(s)"),
            preview.adjustments.len() == expected,
        )?;
        shop.inventory
            .close_period(
                db,
                &shop.manager.scope,
                1,
                &ClosePeriodRequest {
                    request_id: format!("close-follow-up-{run}"),
                    period_year: year,
                    period_month: month,
                    preview_digest: preview.preview_digest,
                    note: note.map(str::to_owned),
                },
            )
            .await?;
    }
    verify(
        "Recalculated month: stock value 240.00 and job cost 60.00",
        shop.figures(db, bar, job).await? == figures("240.00", "60.00"),
    )
}
