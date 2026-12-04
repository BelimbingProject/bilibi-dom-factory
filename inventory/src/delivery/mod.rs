//! Stock leaving when a tracked finished good is delivered.
//!
//! Commerce records `commerce/sales.delivery_delivered` version 1, one event
//! per line. This module subscribes by that name. It does not name Commerce's
//! crate or read Commerce's tables. Product Definition records which item a
//! product yields; a delivery of any other product is acknowledged and does
//! not move stock.
use crate::{
    access, agent_operations, contributions, ledger, Decimal, Error, FieldError, Inventory,
};
use bilibi_authz::SystemScope;
use bilibi_database::{Change, Db, MutationTransaction};
use bilibi_events::{Event, Handoff, On, Subscribe, Subscriber, SubscriberFuture, SUBSCRIBERS};
use bilibi_module_registry::{Contribution, Provenance};
use bilibi_party_ids::OrganisationId;
use bilibi_queue::{HandlerBinding, Worker as QueueWorker, HANDLERS, WORKERS};
use bilibi_settings::Target;
use bilibi_tenancy::Scope;
use rust_decimal::prelude::FromStr;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use tokio_postgres::Transaction;

mod posting;
pub(crate) use posting::worker_service;

pub const EVENT: &str = "commerce/sales.delivery_delivered";
pub const SUBSCRIBER: &str = "factory/inventory.delivery_issues";
pub const WORKER_ID: &str = "factory/inventory/delivery-deduction";
pub(crate) const WORKER_SERVICE: &str = "factory/inventory.delivery_deduction";
const DEDUCTION: &str = "factory_inventory_delivery_deductions";
const YIELD: &str = "factory_inventory_finished_yields";
/// The capability Product Definition already decided, rechecked here so a
/// definition and its yield commit together. Not Inventory's own manage key:
/// deciding both would record a denial for a role that only defines products.
const DEFINITION_MANAGE: &str = "factory.product-definition.configuration.manage";

inventory::submit! { Contribution::new(SUBSCRIBERS, SUBSCRIBER, Provenance { module: "factory/inventory", source: file!(), line: line!() }, &Subscriber {
    events: &[On { event: EVENT, versions: &[1] }],
    handler: &DeliveryIssues,
}) }
inventory::submit! { Contribution::new(WORKERS, WORKER_ID, Provenance { module: "factory/inventory", source: file!(), line: line!() }, &QueueWorker {
    max_attempts: 100,
    validate: deduction_arguments,
}) }
inventory::submit! { Contribution::new(HANDLERS, WORKER_ID, Provenance { module: "factory/inventory", source: file!(), line: line!() }, &HandlerBinding {
    service: WORKER_SERVICE,
    capability: contributions::CONFIGURATION_MANAGE,
}) }

fn deduction_arguments(args: Value) -> bilibi_database::Result<Value> {
    if args.as_object().is_some_and(|object| {
        object.len() == 1
            && object
                .get("deduction_id")
                .and_then(Value::as_i64)
                .is_some_and(|id| id > 0)
    }) {
        Ok(args)
    } else {
        Err(bilibi_database::Error::Invalid)
    }
}

struct DeliveryIssues;
impl Subscribe for DeliveryIssues {
    fn handle<'a>(
        &'a self,
        tx: &'a Transaction<'_>,
        scope: &'a SystemScope,
        event: &'a Event,
    ) -> SubscriberFuture<'a> {
        Box::pin(async move {
            let inventory =
                agent_operations::inventory().map_err(|_| bilibi_database::Error::Internal)?;
            inventory
                .accept_event(tx, scope.tenant(), &event.payload, &event.key)
                .await
                .map_err(database_error)
        })
    }
    fn handoff(&self, _event: &Event, changes: &[Change]) -> Option<Handoff> {
        let id = changes.iter().find_map(|change| {
            (change.kind == DEDUCTION)
                .then(|| change.new.get("deduction_id").and_then(Value::as_i64))
                .flatten()
                .filter(|id| *id > 0)
        })?;
        Some(Handoff {
            worker: WORKER_ID,
            principal: contributions::DELIVERY_PRINCIPAL,
            args: json!({ "deduction_id": id }),
        })
    }
}

fn database_error(error: Error) -> bilibi_database::Error {
    match error {
        Error::Access(error) => error,
        Error::CompanyNotFound => bilibi_database::Error::NotFound,
        Error::CompanyArchived
        | Error::InsufficientStock
        | Error::InsufficientUnidentifiedStock => bilibi_database::Error::Conflict,
        Error::Invalid(fields)
            if fields
                .iter()
                .any(|field| field.field == "delivery_location" || field.field == "unit") =>
        {
            bilibi_database::Error::Conflict
        }
        _ => bilibi_database::Error::Invalid,
    }
}

struct Accepted {
    company_id: i64,
    delivery_id: i64,
    line_number: i32,
    event_key: String,
    product_id: i64,
    item_id: i64,
    location_id: i64,
    quantity: Decimal,
    unit_id: Option<i64>,
    delivery_number: Option<String>,
    order_id: Option<i64>,
    order_number: Option<String>,
}

impl Inventory {
    /// Records that `product_id` is finished as `item_id`. The caller must
    /// already hold `factory.inventory.configuration.manage`.
    pub async fn record_finished_yield(
        &self,
        db: &mut Db,
        scope: &Scope,
        company_id: i64,
        product_id: i64,
        item_id: i64,
    ) -> Result<(), Error> {
        let client = db.get_mut().await.map_err(bilibi_database::Error::from)?;
        let mut tx = self
            .mutations
            .begin(
                client,
                scope.mutation_context("factory.inventory.record_finished_yield"),
            )
            .await?;
        match self
            .record_finished_yield_on(&mut tx, scope, company_id, product_id, item_id)
            .await
        {
            Ok(()) => {
                tx.commit().await?;
                Ok(())
            }
            Err(error) => {
                tx.rollback().await?;
                Err(error)
            }
        }
    }

    pub async fn record_finished_yield_on(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        company_id: i64,
        product_id: i64,
        item_id: i64,
    ) -> Result<(), Error> {
        access::writable(tx.sql(), scope, company_id).await?;
        self.insert_yield(tx, scope, company_id, product_id, item_id)
            .await
    }

    /// Same insert as [`Inventory::record_finished_yield_on`], authorized with
    /// Product Definition's manage capability. Creating a definition is the
    /// only caller: that path has already chosen this capability, and checking
    /// Inventory's key as well would deny a role that can define products.
    pub async fn finished_yield_on(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        company_id: i64,
        product_id: i64,
        item_id: i64,
    ) -> Result<(), Error> {
        access::writable_for(tx.sql(), scope, company_id, DEFINITION_MANAGE).await?;
        self.insert_yield(tx, scope, company_id, product_id, item_id)
            .await
    }

    /// Saves the finished-goods issue location for this company. Empty clears it.
    pub async fn configure_delivery_location(
        &self,
        db: &mut Db,
        scope: &Scope,
        company_id: i64,
        code: Option<&str>,
    ) -> Result<(), Error> {
        let value = match code {
            Some(code) => json!(code),
            None => Value::Null,
        };
        let client = db.get_mut().await.map_err(bilibi_database::Error::from)?;
        let mut tx = self
            .mutations
            .begin(
                client,
                scope.mutation_context("factory.inventory.configure_delivery_location"),
            )
            .await?;
        let saved = async {
            access::writable(tx.sql(), scope, company_id).await?;
            let company = OrganisationId::new(company_id).map_err(|_| Error::CompanyNotFound)?;
            self.settings
                .put(
                    &mut tx,
                    scope,
                    Target::Company(company),
                    contributions::DELIVERY_LOCATION_KEY,
                    value,
                )
                .await
                .map_err(Error::Access)
        }
        .await;
        match saved {
            Ok(()) => {
                tx.commit().await?;
                Ok(())
            }
            Err(error) => {
                tx.rollback().await?;
                Err(error)
            }
        }
    }

    /// The subscriber's decision for one delivered line, on the caller's
    /// transaction. `Ok(None)` means the line was acknowledged without a
    /// deduction (not a finished good, not tracked, already deducted). A
    /// missing issue location or unusable unit is refused so delivery can
    /// try again. Posting the stock movement is [`Inventory::post_delivery_deduction`].
    pub async fn accept_delivered_line(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        payload: &Value,
        event_key: &str,
    ) -> Result<Option<i64>, Error> {
        let Some(accepted) = self
            .prepare(tx.sql(), scope.tenant(), payload, event_key)
            .await?
        else {
            return Ok(None);
        };
        if already_recorded(tx.sql(), scope.tenant(), &accepted).await? {
            return Ok(None);
        }
        let tenant = scope.tenant();
        let id = tx
            .mutate(move |sql| {
                Box::pin(async move {
                    let change = insert_row(sql, tenant, &accepted)
                        .await
                        .map_err(database_error)?
                        .ok_or(bilibi_database::Error::Conflict)?;
                    let id = change.id;
                    Ok((id, vec![change]))
                })
            })
            .await?;
        Ok(Some(id))
    }

    /// Posts the consumption for a deduction the subscriber recorded, or
    /// returns the posting already recorded for it. Safe to call again.
    pub async fn post_delivery_deduction(
        &self,
        db: &mut Db,
        scope: &Scope,
        deduction_id: i64,
    ) -> Result<crate::MaterialTransaction, Error> {
        let client = db.get_mut().await.map_err(bilibi_database::Error::from)?;
        let mut tx = self
            .mutations
            .begin(
                client,
                scope.mutation_context("factory.inventory.deliver_finished_goods"),
            )
            .await?;
        match self.settle_deduction(&mut tx, scope, deduction_id).await {
            Ok(saved) => {
                tx.commit().await?;
                Ok(saved)
            }
            Err(error) => {
                tx.rollback().await?;
                Err(error)
            }
        }
    }

    async fn accept_event(
        &self,
        tx: &Transaction<'_>,
        tenant: i64,
        payload: &Value,
        event_key: &str,
    ) -> Result<Vec<Change>, Error> {
        let Some(accepted) = self.prepare(tx, tenant, payload, event_key).await? else {
            return Ok(Vec::new());
        };
        Ok(insert_row(tx, tenant, &accepted)
            .await?
            .into_iter()
            .collect())
    }

    async fn prepare(
        &self,
        sql: &Transaction<'_>,
        tenant: i64,
        payload: &Value,
        event_key: &str,
    ) -> Result<Option<Accepted>, Error> {
        if event_key.is_empty() || event_key.len() > 200 || event_key.chars().any(char::is_control)
        {
            return Err(invalid("event_key", "is not a delivery event key"));
        }
        let lines = payload
            .get("lines")
            .and_then(Value::as_array)
            .ok_or_else(|| invalid("lines", "must be one delivered line"))?;
        if lines.len() != 1 {
            return Err(invalid("lines", "must be one delivered line"));
        }
        let line = lines[0]
            .as_object()
            .ok_or_else(|| invalid("lines", "must be one delivered line"))?;
        let Some(product_id) = present_id(line.get("product_id"), "product_id")? else {
            return Ok(None);
        };
        let company_id = required_id(payload.get("company_id"), "company_id")?;
        let delivery_id = required_id(payload.get("delivery_id"), "delivery_id")?;
        let line_number = i32::try_from(required_id(line.get("line_number"), "line_number")?)
            .map_err(|_| invalid("line_number", "is too large"))?;
        let yield_item: Option<i64> = sql
            .query_opt(
                "SELECT item_id FROM factory_inventory_finished_yields WHERE tenant_id=$1 AND company_id=$2 AND product_id=$3",
                &[&tenant, &company_id, &product_id],
            )
            .await?
            .map(|row| row.get(0));
        let Some(item_id) = yield_item else {
            return Ok(None);
        };
        let material = sql
            .query_opt(
                "SELECT id, retired_at IS NOT NULL AS retired FROM factory_inventory_materials WHERE tenant_id=$1 AND company_id=$2 AND item_id=$3",
                &[&tenant, &company_id, &item_id],
            )
            .await?;
        let Some(material) = material else {
            return Ok(None);
        };
        if material.get::<_, bool>("retired") {
            return Ok(None);
        }
        let material_id: i64 = material.get("id");
        let quantity = line
            .get("quantity")
            .and_then(Value::as_str)
            .and_then(|text| Decimal::from_str(text.trim()).ok())
            .filter(|quantity| quantity.is_sign_positive() && !quantity.is_zero())
            .ok_or_else(|| invalid("quantity", "must be a positive decimal"))?;
        let unit_code = line
            .get("unit")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|code| !code.is_empty())
            .ok_or_else(|| invalid("unit", "can't be blank"))?;
        bilibi_company::require_writable_in(sql, tenant, company_id, true).await?;
        let location_id = self.issue_location(sql, tenant, company_id).await?;
        let unit_id = posted_unit(sql, tenant, company_id, material_id, unit_code).await?;
        Ok(Some(Accepted {
            company_id,
            delivery_id,
            line_number,
            event_key: event_key.to_owned(),
            product_id,
            item_id,
            location_id,
            quantity,
            unit_id,
            delivery_number: label(payload.get("delivery_number")),
            order_id: present_id(payload.get("order_id"), "order_id")?,
            order_number: label(payload.get("order_number")),
        }))
    }

    async fn issue_location(
        &self,
        sql: &Transaction<'_>,
        tenant: i64,
        company_id: i64,
    ) -> Result<i64, Error> {
        let actor = self
            .authentication
            .for_principal(sql, tenant, contributions::DELIVERY_PRINCIPAL)
            .await
            .map_err(Error::Access)?;
        let company = OrganisationId::new(company_id).map_err(|_| Error::CompanyNotFound)?;
        let resolved = self
            .settings
            .get(
                sql,
                &actor,
                Target::Company(company),
                contributions::DELIVERY_LOCATION_KEY,
            )
            .await
            .map_err(Error::Access)?;
        let Some(code) = resolved
            .value
            .as_str()
            .map(str::trim)
            .filter(|code| !code.is_empty())
        else {
            return Err(invalid(
                "delivery_location",
                "is not set. Choose the location finished goods leave from, then deliver again",
            ));
        };
        sql.query_opt(
            "SELECT id FROM factory_inventory_locations WHERE tenant_id=$1 AND company_id=$2 AND code=$3",
            &[&tenant, &company_id, &code],
        )
        .await?
        .map(|row| row.get(0))
        .ok_or_else(|| invalid("delivery_location", "does not match a location"))
    }

    async fn insert_yield(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        company_id: i64,
        product_id: i64,
        item_id: i64,
    ) -> Result<(), Error> {
        if product_id <= 0 || item_id <= 0 {
            return Err(invalid("product_id", "must name a product and an item"));
        }
        let tenant = scope.tenant();
        if tx
            .sql()
            .query_opt(
                "SELECT 1 FROM commerce_inventory_items WHERE tenant_id=$1 AND company_id=$2 AND id=$3",
                &[&tenant, &company_id, &item_id],
            )
            .await?
            .is_none()
        {
            return Err(Error::ItemNotFound);
        }
        if tx
            .sql()
            .query_opt(
                "SELECT 1 FROM factory_inventory_finished_yields WHERE tenant_id=$1 AND company_id=$2 AND (product_id=$3 OR item_id=$4)",
                &[&tenant, &company_id, &product_id, &item_id],
            )
            .await?
            .is_some()
        {
            return Err(invalid("product_id", "has already been taken"));
        }
        tx.mutate(move |sql| {
            Box::pin(async move {
                let id: i64 = sql
                    .query_one(
                        "INSERT INTO factory_inventory_finished_yields(tenant_id,company_id,product_id,item_id) VALUES($1,$2,$3,$4) RETURNING id",
                        &[&tenant, &company_id, &product_id, &item_id],
                    )
                    .await?
                    .get(0);
                Ok((
                    (),
                    vec![Change {
                        kind: YIELD.into(),
                        id,
                        old: Value::Null,
                        new: json!({
                            "company_id": company_id,
                            "product_id": product_id,
                            "item_id": item_id,
                        }),
                    }],
                ))
            })
        })
        .await?;
        Ok(())
    }

    async fn settle_deduction(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        deduction_id: i64,
    ) -> Result<crate::MaterialTransaction, Error> {
        let tenant = scope.tenant();
        let row = tx
            .sql()
            .query_opt(
                "SELECT company_id,item_id,location_id,quantity::text AS quantity,unit_id,event_key,delivery_id,delivery_number,line_number,order_id,order_number,transaction_id FROM factory_inventory_delivery_deductions WHERE tenant_id=$1 AND id=$2 FOR UPDATE",
                &[&tenant, &deduction_id],
            )
            .await?
            .ok_or(Error::TransactionNotFound)?;
        let company_id: i64 = row.get("company_id");
        access::writable(tx.sql(), scope, company_id).await?;
        if let Some(transaction_id) = row.get::<_, Option<i64>>("transaction_id") {
            return ledger::read(tx.sql(), tenant, company_id, transaction_id).await;
        }
        let quantity = Decimal::from_str(row.get::<_, String>("quantity").trim())
            .map_err(|_| invalid("quantity", "must be a positive decimal"))?;
        let delivery_id: i64 = row.get("delivery_id");
        let delivery_number: Option<String> = row.get("delivery_number");
        let line_number: i32 = row.get("line_number");
        let order_id: Option<i64> = row.get("order_id");
        let order_number: Option<String> = row.get("order_number");
        let event_key: String = row.get("event_key");
        let mut context = BTreeMap::new();
        context.insert(
            "shipment".into(),
            shipment_ref(&delivery_number, delivery_id),
        );
        let request = crate::PostingRequest {
            request_id: event_key,
            evidence: deduction_evidence(
                &delivery_number,
                delivery_id,
                line_number,
                &order_number,
                order_id,
            ),
            context,
            lines: vec![crate::StockLine {
                item_id: row.get("item_id"),
                location_id: Some(row.get("location_id")),
                quantity,
                unit_id: row.get("unit_id"),
                observation: crate::Observation::Declared,
                ..crate::StockLine::default()
            }],
            ..crate::PostingRequest::default()
        };
        let posted = ledger::post(
            tx,
            &self.settings,
            scope,
            company_id,
            crate::TransactionKind::Consumption,
            &request,
            None,
            None,
        )
        .await?;
        let transaction_id = posted.id;
        tx.mutate(move |sql| {
            Box::pin(async move {
                let rows = sql
                    .execute(
                        "UPDATE factory_inventory_delivery_deductions SET transaction_id=$3 WHERE tenant_id=$1 AND id=$2 AND transaction_id IS NULL",
                        &[&tenant, &deduction_id, &transaction_id],
                    )
                    .await?;
                if rows != 1 {
                    return Err(bilibi_database::Error::Conflict);
                }
                Ok((
                    (),
                    vec![Change {
                        kind: DEDUCTION.into(),
                        id: deduction_id,
                        old: json!({ "transaction_id": null }),
                        new: json!({ "transaction_id": transaction_id }),
                    }],
                ))
            })
        })
        .await?;
        Ok(posted)
    }
}

fn invalid(field: &'static str, message: &str) -> Error {
    Error::Invalid(vec![FieldError {
        field,
        message: message.to_owned(),
    }])
}

fn required_id(value: Option<&Value>, field: &'static str) -> Result<i64, Error> {
    value
        .and_then(Value::as_i64)
        .filter(|id| *id > 0)
        .ok_or_else(|| invalid(field, "must be a positive id"))
}

/// `Ok(None)` when the field is absent or JSON null. A present value that is
/// not a positive id is refused.
fn present_id(value: Option<&Value>, field: &'static str) -> Result<Option<i64>, Error> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_i64()
            .filter(|id| *id > 0)
            .map(Some)
            .ok_or_else(|| invalid(field, "must be a positive id")),
    }
}

fn label(value: Option<&Value>) -> Option<String> {
    value.and_then(Value::as_str).and_then(|text| {
        let text = text.trim();
        (1..=255)
            .contains(&text.chars().count())
            .then(|| text.to_owned())
    })
}

fn shipment_ref(delivery_number: &Option<String>, delivery_id: i64) -> String {
    match delivery_number {
        Some(number)
            if !number.trim().is_empty()
                && number.chars().count() <= 255
                && !number.chars().any(char::is_control) =>
        {
            number.clone()
        }
        _ => format!("delivery:{delivery_id}"),
    }
}

fn deduction_evidence(
    delivery_number: &Option<String>,
    delivery_id: i64,
    line_number: i32,
    order_number: &Option<String>,
    order_id: Option<i64>,
) -> String {
    let delivery = delivery_number.as_deref().unwrap_or("");
    let order = order_number.as_deref().unwrap_or("");
    let order_label = order_id
        .map(|id| id.to_string())
        .unwrap_or_else(|| "none".into());
    format!("Delivered finished goods. Delivery {delivery} ({delivery_id}), line {line_number}, order {order} ({order_label}).")
}

async fn posted_unit(
    sql: &Transaction<'_>,
    tenant: i64,
    company_id: i64,
    material_id: i64,
    unit_code: &str,
) -> Result<Option<i64>, Error> {
    let rows = sql
        .query(
            "SELECT u.id, u.id = m.native_unit_id AS native, EXISTS (SELECT 1 FROM factory_inventory_unit_conversions c WHERE c.company_id=m.company_id AND c.material_id=m.id AND c.unit_id=u.id) AS conversion FROM factory_inventory_units u JOIN factory_inventory_materials m ON m.company_id=u.company_id AND m.id=$4 WHERE u.tenant_id=$1 AND u.company_id=$2 AND u.retired_at IS NULL AND lower(u.code)=lower($3)",
            &[&tenant, &company_id, &unit_code, &material_id],
        )
        .await?;
    let row = match rows.as_slice() {
        [row] => row,
        _ => return Err(invalid("unit", "does not match one unit of this material")),
    };
    if row.get::<_, bool>("native") {
        Ok(None)
    } else if row.get::<_, bool>("conversion") {
        Ok(Some(row.get("id")))
    } else {
        Err(invalid("unit", "does not match one unit of this material"))
    }
}

async fn already_recorded(
    sql: &Transaction<'_>,
    tenant: i64,
    accepted: &Accepted,
) -> Result<bool, Error> {
    Ok(sql
        .query_opt(
            "SELECT 1 FROM factory_inventory_delivery_deductions WHERE tenant_id=$1 AND company_id=$2 AND (event_key=$3 OR (delivery_id=$4 AND line_number=$5))",
            &[
                &tenant,
                &accepted.company_id,
                &accepted.event_key,
                &accepted.delivery_id,
                &accepted.line_number,
            ],
        )
        .await?
        .is_some())
}

async fn insert_row(
    sql: &Transaction<'_>,
    tenant: i64,
    accepted: &Accepted,
) -> Result<Option<Change>, Error> {
    let quantity = accepted.quantity.to_string();
    let row = sql
        .query_opt(
            "INSERT INTO factory_inventory_delivery_deductions(tenant_id,company_id,delivery_id,line_number,event_key,product_id,item_id,location_id,quantity,unit_id,delivery_number,order_id,order_number) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9::text::numeric,$10,$11,$12,$13) ON CONFLICT DO NOTHING RETURNING id",
            &[
                &tenant,
                &accepted.company_id,
                &accepted.delivery_id,
                &accepted.line_number,
                &accepted.event_key,
                &accepted.product_id,
                &accepted.item_id,
                &accepted.location_id,
                &quantity,
                &accepted.unit_id,
                &accepted.delivery_number,
                &accepted.order_id,
                &accepted.order_number,
            ],
        )
        .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let id: i64 = row.get(0);
    Ok(Some(Change {
        kind: DEDUCTION.into(),
        id,
        old: Value::Null,
        new: json!({
            "deduction_id": id,
            "company_id": accepted.company_id,
            "delivery_id": accepted.delivery_id,
            "line_number": accepted.line_number,
            "event_key": accepted.event_key,
        }),
    }))
}
