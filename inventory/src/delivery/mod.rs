//! Stock leaving when stocked goods are delivered.
//!
//! Commerce records `commerce/sales.delivery_delivered` versions 1 and 2, one
//! event per line. This module subscribes by that name. It does not name Commerce's
//! crate or read Commerce's tables. Manufactured and bought-in goods
//! share the same lot selection, posting and retry path.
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
use std::{collections::BTreeMap, time::SystemTime};
use tokio_postgres::{Row, Transaction};

mod lots;
mod posting;
pub(crate) mod shortages;
pub(crate) use lots::posted_unit;
pub use lots::DeliveryLot;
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
    events: &[On { event: EVENT, versions: &[1, 2] }],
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
                .accept_event(tx, scope, event)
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
        Error::CompanyArchived => bilibi_database::Error::Conflict,
        _ => bilibi_database::Error::Invalid,
    }
}

#[derive(Clone, Debug)]
pub struct DeliveryDeduction {
    pub id: i64,
    pub company_id: i64,
    pub delivery_id: i64,
    pub line_number: i32,
    pub event_key: String,
    pub product_id: i64,
    pub item_id: i64,
    pub location_id: Option<i64>,
    pub quantity: String,
    pub unit_code: String,
    pub unit_id: Option<i64>,
    pub delivery_number: Option<String>,
    pub order_id: Option<i64>,
    pub order_number: Option<String>,
    pub lots: Vec<DeliveryLot>,
    pub last_error: Option<String>,
    pub error_message: Option<String>,
    pub transaction_id: Option<i64>,
    pub created_at: SystemTime,
    pub updated_at: SystemTime,
}

const DEDUCTION_COLUMNS: &str =
    "id,company_id,delivery_id,line_number,event_key,product_id,item_id,\
    location_id,quantity::text AS quantity,unit_code,unit_id,delivery_number,order_id,\
    order_number,lots,last_error,error_message,transaction_id,created_at,updated_at";

fn read_deduction_row(row: &Row) -> DeliveryDeduction {
    DeliveryDeduction {
        id: row.get("id"),
        company_id: row.get("company_id"),
        delivery_id: row.get("delivery_id"),
        line_number: row.get("line_number"),
        event_key: row.get("event_key"),
        product_id: row.get("product_id"),
        item_id: row.get("item_id"),
        location_id: row.get("location_id"),
        quantity: row.get("quantity"),
        unit_code: row.get("unit_code"),
        unit_id: row.get("unit_id"),
        delivery_number: row.get("delivery_number"),
        order_id: row.get("order_id"),
        order_number: row.get("order_number"),
        lots: lots::from_json(row.get("lots")),
        last_error: row.get("last_error"),
        error_message: row.get("error_message"),
        transaction_id: row.get("transaction_id"),
        created_at: row.get("created_at"),
        updated_at: row.get("updated_at"),
    }
}

struct Accepted {
    company_id: i64,
    delivery_id: i64,
    line_number: i32,
    event_key: String,
    product_id: i64,
    item_id: i64,
    quantity: Decimal,
    unit_code: String,
    delivery_number: Option<String>,
    order_id: Option<i64>,
    order_number: Option<String>,
    lots: Vec<DeliveryLot>,
}

impl Inventory {
    /// Records the product-to-item link, authorized with Product Definition's
    /// manage capability. Creating a definition is the only caller: that path
    /// has already chosen this capability, and checking Inventory's key as
    /// well would deny a role that can define products.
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

    /// Lists recorded delivery deductions (newest first).
    pub async fn list_delivery_deductions(
        &self,
        db: &Db,
        scope: &Scope,
        company_id: i64,
        pending_only: bool,
        requested_limit: Option<i64>,
    ) -> Result<Vec<DeliveryDeduction>, Error> {
        let client = db.get().await.map_err(bilibi_database::Error::from)?;
        access::readable(&**client, scope, company_id).await?;
        let limit = crate::limit(requested_limit)?;
        let rows = client
            .query(
                &format!(
                    "SELECT {DEDUCTION_COLUMNS} FROM {DEDUCTION} \
                     WHERE tenant_id=$1 AND company_id=$2 AND (NOT $3 OR transaction_id IS NULL) \
                     ORDER BY id DESC LIMIT $4"
                ),
                &[&scope.tenant(), &company_id, &pending_only, &limit],
            )
            .await?;
        Ok(rows.iter().map(read_deduction_row).collect())
    }

    /// Supply the original delivery day only when the source time is missing.
    pub async fn retry_delivery_deduction(
        &self,
        db: &mut Db,
        scope: &Scope,
        company_id: i64,
        deduction_id: i64,
        delivery_date: Option<jiff::civil::Date>,
    ) -> Result<crate::MaterialTransaction, Error> {
        crate::audited!(
            self,
            db,
            scope,
            "factory.inventory.retry_delivery_deduction",
            |tx| self
                .settle_deduction(
                    &mut tx,
                    scope,
                    deduction_id,
                    Some(company_id),
                    delivery_date
                )
                .await
        )
    }

    async fn accept_event(
        &self,
        tx: &Transaction<'_>,
        scope: &SystemScope,
        event: &Event,
    ) -> Result<Vec<Change>, Error> {
        let Some(accepted) = self.prepare(tx, scope, &event.payload, &event.key).await? else {
            return Ok(Vec::new());
        };
        Ok(
            insert_row(tx, scope.tenant(), &accepted, &event.recorded_at)
                .await?
                .into_iter()
                .collect(),
        )
    }

    async fn prepare(
        &self,
        sql: &Transaction<'_>,
        scope: &SystemScope,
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
        let Some(material) = self
            .sales_material(
                sql,
                scope,
                company_id,
                product_id,
                line.get("product_code").and_then(Value::as_str),
            )
            .await?
        else {
            return Ok(None);
        };
        if material.retired {
            return Ok(None);
        }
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
        if unit_code.chars().count() > 32 {
            return Err(invalid("unit", "should be at most 32 character(s)"));
        }
        let lots = lots::parse_event_lots(line, quantity)?;
        bilibi_company::require_writable_in(sql, scope.tenant(), company_id, true).await?;
        Ok(Some(Accepted {
            company_id,
            delivery_id,
            line_number,
            event_key: event_key.to_owned(),
            product_id,
            item_id: material.item_id,
            quantity,
            unit_code: unit_code.to_owned(),
            delivery_number: label(payload.get("delivery_number")),
            order_id: present_id(payload.get("order_id"), "order_id")?,
            order_number: label(payload.get("order_number")),
            lots,
        }))
    }

    async fn issue_location(
        &self,
        sql: &Transaction<'_>,
        scope: &Scope,
        company_id: i64,
    ) -> Result<i64, Error> {
        let tenant = scope.tenant();
        let company = OrganisationId::new(company_id).map_err(|_| Error::CompanyNotFound)?;
        let resolved = self
            .settings
            .get(
                sql,
                scope,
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
                "must be set in Settings under Finished goods issue location",
            ));
        };
        sql.query_opt(
            "SELECT id FROM factory_inventory_locations WHERE tenant_id=$1 AND company_id=$2 AND code=$3",
            &[&tenant, &company_id, &code],
        )
        .await?
        .map(|row| row.get(0))
        .ok_or_else(|| invalid("delivery_location", "must match an existing stock location code"))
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

    pub(crate) async fn settle_deduction(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        deduction_id: i64,
        retry_company: Option<i64>,
        delivery_date: Option<jiff::civil::Date>,
    ) -> Result<crate::MaterialTransaction, Error> {
        let tenant = scope.tenant();
        let company_id = match retry_company {
            Some(company) => company,
            None => tx
                .sql()
                .query_opt(
                    "SELECT company_id FROM factory_inventory_delivery_deductions WHERE tenant_id=$1 AND id=$2",
                    &[&tenant, &deduction_id],
                )
                .await?
                .ok_or(Error::TransactionNotFound)?
                .get(0),
        };
        access::writable(tx.sql(), scope, company_id).await?;
        access::stock_writable(tx.sql(), scope, company_id).await?;
        let row = tx
            .sql()
            .query_opt(
                "SELECT item_id,quantity::text AS quantity,unit_code,event_key,delivery_id,delivery_number,line_number,order_id,order_number,lots,delivered_at,transaction_id FROM factory_inventory_delivery_deductions WHERE tenant_id=$1 AND company_id=$2 AND id=$3 FOR UPDATE",
                &[&tenant, &company_id, &deduction_id],
            )
            .await?
            .ok_or(Error::TransactionNotFound)?;
        if let Some(transaction_id) = row.get::<_, Option<i64>>("transaction_id") {
            if retry_company.is_some() {
                return Err(invalid(
                    "delivery_deduction",
                    "has already been settled and cannot be retried",
                ));
            }
            return ledger::read(
                tx.sql(),
                tenant,
                company_id,
                transaction_id,
                access::show_costs(tx.sql(), scope).await?,
            )
            .await;
        }
        let item_id: i64 = row.get("item_id");
        let material = tx
            .sql()
            .query_opt(
                "SELECT id, retired_at IS NOT NULL AS retired FROM factory_inventory_materials WHERE tenant_id=$1 AND company_id=$2 AND item_id=$3 FOR UPDATE",
                &[&tenant, &company_id, &item_id],
            )
            .await?
            .ok_or(Error::MaterialNotFound)?;
        if material.get::<_, bool>("retired") {
            return Err(Error::MaterialRetired);
        }
        let material_id: i64 = material.get("id");
        let timezone =
            crate::settings::valuation_timezone(tx.sql(), &self.settings, scope, company_id)
                .await?;
        let stored: Option<SystemTime> = row.get("delivered_at");
        let delivered_at = match (stored, delivery_date) {
            (Some(at), None) => at,
            (Some(_), Some(_)) => {
                return Err(invalid(
                    "delivery_date",
                    "This delivery already has a date.",
                ))
            }
            (None, None) => {
                return Err(invalid(
                    "delivery_date",
                    "Enter the original delivery date.",
                ))
            }
            (None, Some(day)) => {
                if day.year() < 1 {
                    return Err(invalid(
                        "delivery_date",
                        "Enter the original delivery date.",
                    ));
                }
                let at: SystemTime = tx
                    .sql()
                    .query_one(
                        "SELECT $1::text::date::timestamp AT TIME ZONE $2",
                        &[&day.to_string(), &timezone],
                    )
                    .await?
                    .get(0);
                if at > SystemTime::now() {
                    return Err(invalid("delivery_date", "Enter today or an earlier date."));
                }
                at
            }
        };
        let delivery_date: String = tx
            .sql()
            .query_one(
                "SELECT ($1::timestamptz AT TIME ZONE $2)::date::text",
                &[&delivered_at, &timezone],
            )
            .await?
            .get(0);
        let earliest = match crate::posting_cost::ensure_period_open(
            tx.sql(),
            tenant,
            company_id,
            &delivery_date,
        )
        .await
        {
            Ok(()) => delivered_at,
            Err(Error::PeriodClosed(_)) => SystemTime::now(),
            Err(error) => return Err(error),
        };
        let location_id = self.issue_location(tx.sql(), scope, company_id).await?;
        let unit_code: String = row.get("unit_code");
        let unit_id =
            lots::posted_unit(tx.sql(), tenant, company_id, material_id, &unit_code).await?;
        let quantity = Decimal::from_str(row.get::<_, String>("quantity").trim())
            .map_err(|_| invalid("quantity", "must be a positive decimal"))?;
        let explicit_lots = lots::from_json(row.get("lots"));
        let (effective_at, lines) = lots::resolve_stock_lines(
            tx.sql(),
            tenant,
            company_id,
            item_id,
            material_id,
            location_id,
            quantity,
            unit_id,
            &explicit_lots,
            earliest,
        )
        .await?;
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
        let mut evidence = deduction_evidence(
            &delivery_number,
            delivery_id,
            line_number,
            &order_number,
            order_id,
        );
        if effective_at > earliest {
            evidence.push_str(" Dated when stock arrived.");
        }
        let request = crate::PostingRequest {
            request_id: event_key,
            effective_at: Some(effective_at),
            evidence,
            context,
            lines,
            ..crate::PostingRequest::default()
        };
        let posted = ledger::post(
            tx,
            &self.settings,
            &self.events,
            &self.currencies,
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
                        "UPDATE factory_inventory_delivery_deductions \
                         SET location_id=$3,unit_id=$4,transaction_id=$5,delivered_at=$6,last_error=NULL,error_message=NULL,updated_at=now() \
                         WHERE tenant_id=$1 AND id=$2 AND transaction_id IS NULL",
                        &[&tenant, &deduction_id, &location_id, &unit_id, &transaction_id, &delivered_at],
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
                        old: json!({ "transaction_id": null, "delivered_at": stored.map(crate::agent_valuation::instant) }),
                        new: json!({
                            "delivered_at": crate::agent_valuation::instant(delivered_at),
                            "location_id": location_id,
                            "unit_id": unit_id,
                            "transaction_id": transaction_id,
                        }),
                    }],
                ))
            })
        })
        .await?;
        Ok(posted)
    }
}

pub(super) fn invalid(field: &'static str, message: &str) -> Error {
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
    format!("Delivered goods. Delivery {delivery} ({delivery_id}), line {line_number}, order {order} ({order_label}).")
}

async fn insert_row(
    sql: &Transaction<'_>,
    tenant: i64,
    accepted: &Accepted,
    recorded_at: &str,
) -> Result<Option<Change>, Error> {
    let quantity = accepted.quantity.to_string();
    let lots = lots::to_json(&accepted.lots);
    let row = sql
        .query_opt(
            "INSERT INTO factory_inventory_delivery_deductions(\
                tenant_id,company_id,delivery_id,line_number,event_key,product_id,item_id,\
                location_id,quantity,unit_code,unit_id,delivery_number,order_id,order_number,lots,delivered_at\
             ) VALUES($1,$2,$3,$4,$5,$6,$7,NULL,$8::text::numeric,$9,NULL,$10,$11,$12,$13,$14::text::timestamptz) \
             ON CONFLICT (company_id,delivery_id,line_number) DO UPDATE SET \
                event_key=EXCLUDED.event_key,\
                product_id=EXCLUDED.product_id,\
                item_id=EXCLUDED.item_id,\
                location_id=NULL,\
                quantity=EXCLUDED.quantity,\
                unit_code=EXCLUDED.unit_code,\
                unit_id=NULL,\
                delivery_number=EXCLUDED.delivery_number,\
                order_id=EXCLUDED.order_id,\
                order_number=EXCLUDED.order_number,\
                lots=EXCLUDED.lots,\
                last_error=NULL,\
                error_message=NULL,\
                updated_at=now() \
             WHERE factory_inventory_delivery_deductions.transaction_id IS NULL \
             AND factory_inventory_delivery_deductions.delivered_at IS NOT NULL \
             RETURNING id, delivered_at::text, (xmax = 0) AS inserted",
            &[
                &tenant,
                &accepted.company_id,
                &accepted.delivery_id,
                &accepted.line_number,
                &accepted.event_key,
                &accepted.product_id,
                &accepted.item_id,
                &quantity,
                &accepted.unit_code,
                &accepted.delivery_number,
                &accepted.order_id,
                &accepted.order_number,
                &lots,
                &recorded_at,
            ],
        )
        .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let id: i64 = row.get("id");
    let inserted: bool = row.get("inserted");
    Ok(Some(Change {
        kind: DEDUCTION.into(),
        id,
        old: if inserted {
            json!({})
        } else {
            json!({ "transaction_id": null })
        },
        new: json!({
            "deduction_id": id,
            "company_id": accepted.company_id,
            "delivery_id": accepted.delivery_id,
            "line_number": accepted.line_number,
            "event_key": accepted.event_key,
            "delivered_at": row.get::<_, String>("delivered_at"),
        }),
    }))
}
