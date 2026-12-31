//! Bilimbi ProductionExecution.Wastage: capture and material effects commit
//! together. Capture chains point to predecessors; ledger deltas target root.
use crate::{
    capture::{self, Table},
    codes::decimal,
    contributions::{FLOOR_VIEW, WASTAGE_CORRECT, WASTAGE_RECORD},
    orders, Error, ProductionExecution, Result, AUTHORITY,
};
use bilibi_database::Db;
use bilibi_factory_inventory::{Decimal, Observation, PostingRequest, StockLine};
use bilibi_tenancy::Scope;
use serde_json::{json, Value};
use std::collections::BTreeMap;

impl ProductionExecution {
    pub async fn record_wastage(
        &self,
        db: &mut bilibi_database::Db,
        scope: &Scope,
        company: i64,
        execution: i64,
        attrs: &Value,
    ) -> Result<Value> {
        self.wastage(db, scope, company, execution, None, attrs)
            .await
    }
    pub async fn correct_wastage(
        &self,
        db: &mut bilibi_database::Db,
        scope: &Scope,
        company: i64,
        record: i64,
        attrs: &Value,
    ) -> Result<Value> {
        self.wastage(db, scope, company, record, Some(record), attrs)
            .await
    }
    pub async fn list_wastage(
        &self,
        db: &bilibi_database::Db,
        scope: &Scope,
        company: i64,
        execution: i64,
    ) -> Result<Vec<Value>> {
        let c = db.get().await.map_err(bilibi_database::Error::from)?;
        capture::list(&**c, scope, company, Table::Wastage, Some(execution), None).await
    }
    /// Wastage across the company's runs in the half-open range `[from, to)`, one row per
    /// reason, item and native unit, optionally only one reason.
    pub async fn wastage_report(
        &self,
        db: &bilibi_database::Db,
        scope: &Scope,
        company: i64,
        from: std::time::SystemTime,
        to: std::time::SystemTime,
        reason: Option<i64>,
    ) -> Result<Vec<Value>> {
        let client = db.get().await.map_err(bilibi_database::Error::from)?;
        self.wastage_report_on(&**client, scope, company, from, to, reason)
            .await
    }
    /// Wastage across the company's runs in the half-open range `[from, to)`,
    /// one row per reason, item and native unit, optionally only one reason.
    /// Only the latest row of each correction chain counts, so a corrected or
    /// voided capture is not counted twice, and corrections dated outside the
    /// range still settle the capture they correct.
    pub(crate) async fn wastage_report_on(
        &self,
        client: &(impl tokio_postgres::GenericClient + Sync),
        scope: &Scope,
        company: i64,
        from: std::time::SystemTime,
        to: std::time::SystemTime,
        reason: Option<i64>,
    ) -> Result<Vec<Value>> {
        bilibi_company::authorize_work_target(client, scope, company, FLOOR_VIEW).await?;
        bilibi_company::require_live(client, scope, company).await?;
        if to <= from {
            return Err(Error::Capture(
                "The end of the range must be after its start",
            ));
        }
        let rows = client
            .query(
                "SELECT w.reason_id,r.code,r.label,w.item_id,w.unit_id,trim_scale(sum(w.quantity))::text AS quantity,count(*)::bigint AS captures FROM factory_wastage_records w JOIN factory_wastage_reasons r ON r.tenant_id=w.tenant_id AND r.company_id=w.company_id AND r.id=w.reason_id WHERE w.tenant_id=$1 AND w.company_id=$2 AND w.quantity > 0 AND w.occurred_at >= $3 AND w.occurred_at < $4 AND ($5::bigint IS NULL OR w.reason_id=$5) AND NOT EXISTS (SELECT 1 FROM factory_wastage_records later WHERE later.tenant_id=w.tenant_id AND later.company_id=w.company_id AND later.corrects_id=w.id) GROUP BY w.reason_id,r.code,r.label,w.item_id,w.unit_id ORDER BY r.code,w.item_id,w.unit_id",
                &[&scope.tenant(), &company, &from, &to, &reason],
            )
            .await?;
        Ok(rows
            .iter()
            .map(|row| {
                json!({
                    "reason_id": row.get::<_, i64>("reason_id"),
                    "reason_code": row.get::<_, String>("code"),
                    "reason_label": row.get::<_, String>("label"),
                    "item_id": row.get::<_, i64>("item_id"),
                    "unit_id": row.get::<_, i64>("unit_id"),
                    "quantity": row.get::<_, String>("quantity"),
                    "records": row.get::<_, i64>("captures"),
                })
            })
            .collect())
    }
    async fn wastage(
        &self,
        db: &mut Db,
        scope: &Scope,
        company: i64,
        target: i64,
        correction: Option<i64>,
        attrs: &Value,
    ) -> Result<Value> {
        let c = db.get_mut().await.map_err(bilibi_database::Error::from)?;
        let mut tx = self
            .mutations
            .begin(
                c,
                scope.mutation_context(if correction.is_some() {
                    "factory.production_execution.correct_wastage"
                } else {
                    "factory.production_execution.record_wastage"
                }),
            )
            .await?;
        let result = self
            .wastage_on(&mut tx, scope, company, target, correction, attrs)
            .await;
        capture::finish(tx, result).await
    }
    /// The wastage write on the caller's transaction. A replay returns the
    /// recorded row and `false`; the public wrapper rolls that transaction
    /// back, and a plan leaves the decision to its own commit.
    pub(crate) async fn wastage_on(
        &self,
        tx: &mut bilibi_database::MutationTransaction<'_>,
        scope: &Scope,
        company: i64,
        target: i64,
        correction: Option<i64>,
        attrs: &Value,
    ) -> Result<(Value, bool)> {
        let cap = if correction.is_some() {
            WASTAGE_CORRECT
        } else {
            WASTAGE_RECORD
        };
        let recorder = capture::recorded(scope)?;
        bilibi_company::authorize_work_target(tx.sql(), scope, company, cap)
            .await
            .map_err(|_| Error::Capture("Capture not authorized"))?;
        let request = capture::request(attrs)?.to_owned();
        let quantity = decimal(&attrs["quantity"], "Invalid quantity")?;
        if quantity < Decimal::ZERO || (correction.is_none() && quantity.is_zero()) {
            return Err(Error::Capture("Invalid quantity"));
        }
        let result=async{
            capture::writable(tx.sql(),scope,company,cap).await?;
            let mut row=if let Some(id)=correction{
                capture::get(tx.sql(),scope,company,Table::Wastage,id).await?
            }else{
                let execution=orders::get_execution(tx.sql(),scope,company,target).await?;
                let item=capture::id(attrs,"item_id")?;let identity=capture::optional_id(attrs,"identity_id")?;
                let posting=self.completer.inventory.get_transaction_on(tx.sql(),scope,company,execution.inventory_transaction_id).await?;
                let source=capture::optional_id(attrs,"source_entry_id")?;
                let entry=posting.entries.iter().find(|e|e.role=="stock" && e.item_id==Some(item) && e.identity_id==identity && source.is_none_or(|id| e.id==id)).ok_or(Error::Capture("Choose a material from this run."))?;
                let occurred=capture::time(tx.sql(),&attrs["occurred_at"],Some(execution.started_at),"Invalid occurred at").await?;
                json!({"order_id":execution.order_id,"execution_id":target,"item_id":item,"identity_id":identity,"location_id":capture::id(attrs,"location_id")?,"source_entry_id":source,"unit_id":entry.native_unit_id,"observation":attrs["observation"],"occurred_at":occurred})
            };
            let previous_reason=row["reason_id"].as_i64();
            if correction.is_none() || attrs.get("reason_id").is_some(){row["reason_id"]=json!(capture::id(attrs,"reason_id")?);}
            let reason=capture::get(tx.sql(),scope,company,Table::Reasons,capture::id(&row,"reason_id")?).await?;
            if correction.is_none() || attrs.get("note").is_some(){row["note"]=capture::text(attrs,"note",false,"Invalid note")?;}
            let delta=if correction.is_some(){decimal(&row["quantity"],"Invalid quantity")?-quantity}else{quantity};
            let extended_cost = if correction.is_some() && !delta.is_zero() {
                attrs.get("extended_cost").filter(|v| !v.is_null() && v.as_str() != Some(""))
                    .map(|v| serde_json::from_value::<Decimal>(v.clone())
                        .map(|cost| cost.normalize()).map_err(|_| Error::Capture("Invalid correction cost")))
                    .transpose()?
            } else {
                None
            };
            if extended_cost.is_some() {
                bilibi_company::authorize_work_target(tx.sql(), scope, company, crate::contributions::ENTER_COSTS)
                    .await
                    .map_err(|_| Error::Capture("Not allowed to enter costs"))?;
            }
            row["quantity"]=json!(quantity.to_string());row["request_id"]=json!(request);
            row["correction_reason"]=if correction.is_some(){capture::text(attrs,"correction_reason",true,"Correction reason required")?}else{Value::Null};
            let mut command=capture::intent(&row,&["request_id","order_id","execution_id","reason_id","item_id","location_id","identity_id","quantity","unit_id","observation","note","correction_reason"])?;
            if !row["source_entry_id"].is_null() {command["source_entry_id"]=row["source_entry_id"].clone();}
            if let Some(cost) = extended_cost {
                command["extended_cost"] = json!(cost.to_string());
            }
            command["corrects_id"]=json!(correction);
            command["occurred_at"]=if correction.is_none() && attrs["occurred_at"].is_null(){Value::Null}else{row["occurred_at"].clone()};
            let fp=capture::fingerprint(tx.sql(),if correction.is_some(){"wastage_correction"}else{"wastage"},target,&command).await?;
            if let Some(v)=capture::replay(tx.sql(),scope,company,Table::Wastage,&request,&fp).await?{return Ok((v,false));}
            if reason["active"]!=true && previous_reason!=row["reason_id"].as_i64(){return Err(Error::Capture("Wastage reason inactive"));}
            if !row["corrected_by_id"].is_null(){return Err(Error::Capture("Wastage already corrected"));}
            let mut root=row.clone();
            while let Some(previous)=root["corrects_id"].as_i64(){root=capture::get(tx.sql(),scope,company,Table::Wastage,previous).await?;}
            let observation:Observation=serde_json::from_value(row["observation"].clone()).map_err(|_|Error::Capture("Invalid observation"))?;
            let posted=if correction.is_some() && delta.is_zero(){None}else{
                let execution=orders::get_execution(tx.sql(),scope,company,capture::id(&row,"execution_id")?).await?;
                let order=orders::get_order(tx.sql(),scope,company,execution.order_id).await?;
                let mut context=BTreeMap::new();context.insert("operation_execution".into(),execution.request_id);context.insert("order_or_batch".into(),order.code.clone());
                if correction.is_some(){
                    let root_tx_id=capture::id(&root,"inventory_transaction_id")?;
                    let root_tx=self.completer.inventory.get_production_transaction_on(tx.sql(),scope,company,root_tx_id,&AUTHORITY).await?;
                    if let Some(work_centre)=root_tx.context.get("work_centre"){context.insert("work_centre".into(),work_centre.clone());}
                }else if let Some(resource_id)=execution.resource_id{
                    let resource=self.completer.product_definition.get_execution_resource_on(tx.sql(),scope,company,resource_id,&AUTHORITY).await?;
                    context.insert("work_centre".into(),resource.code.trim().to_owned());
                }
                let evidence=format!("Wastage {}: {}{}",reason["code"].as_str().unwrap(),reason["label"].as_str().unwrap(),row["note"].as_str().map(|n|format!(" — {n}")).unwrap_or_default());
                let at=row["occurred_at"].as_str().unwrap();
                let effective_at=tx.sql().query_one("SELECT $1::text::timestamptz",&[&at]).await?.get(0);
                let posting=PostingRequest{request_id:format!("pe-wastage:{request}"),evidence,effective_at:Some(effective_at),context,lines:vec![StockLine{item_id:capture::id(&row,"item_id")?,location_id:Some(capture::id(&row,"location_id")?),quantity:delta,unit_id:Some(capture::id(&row,"unit_id")?),identity_id:row["identity_id"].as_i64(),observation,extended_cost,..Default::default()}],reason:row["correction_reason"].as_str().map(str::to_owned),corrects_transaction_id:if correction.is_some(){Some(capture::id(&root,"inventory_transaction_id")?)}else{None},..Default::default()};
                let saved=if correction.is_some(){self.completer.inventory.record_production_correction_on(tx,scope,company,&posting,&AUTHORITY).await?}else{self.completer.inventory.record_production_consumption_on(tx,scope,company,&posting,&AUTHORITY).await?};
                if order.is_custom() {
                    crate::wip_relief::reconcile_order_on(tx,&self.completer.inventory,&self.completer.events,&self.completer.currencies,scope,company,order.id,"cost_adjustment",None).await?;
                }
                Some(saved.id)
            };
            row["quantity"]=json!(quantity.to_string());row["inventory_transaction_id"]=json!(posted);
            row["corrects_id"]=json!(correction);row["request_fingerprint"]=json!(fp);capture::merge(&mut row,recorder);
            Ok((capture::insert(tx,scope,company,Table::Wastage,row).await?,true))
        }.await;
        result
    }
}
