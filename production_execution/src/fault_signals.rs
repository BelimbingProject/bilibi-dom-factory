//! Sensors that report line faults over the signed webhook
//! `POST /webhooks/factory-line-fault`, and the log of everything they sent.
//! Every delivery carrying a live sensor's key is recorded, whatever it says.
use crate::{
    contributions::{FAULT_SIGNAL, FLOOR_VIEW, MANAGE, SIGNAL_PRINCIPAL},
    fault_alerts, fault_technicians,
    faults::{self, write_fault},
    Error, ProductionExecution, Result,
};
use bilibi_database::{Change, Db, Error as DatabaseError, MutationTransaction};
use bilibi_integration::webhooks::{
    Delivery, DeliveryError, Verified, Webhook, WebhookFuture, WebhookHandler, WEBHOOKS,
};
use bilibi_module_registry::{Contribution, Provenance};
use bilibi_tenancy::Scope;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{sync::Arc, time::SystemTime};
use tokio_postgres::GenericClient;

pub(crate) const WEBHOOK_SERVICE: &str = "factory/production_execution.fault-webhook";
const KEY_PREFIX: &str = "fs_";
const BODY_LIMIT: usize = 4096;
const MESSAGE_LIMIT: usize = 2000;
const CODE_LIMIT: usize = 64;
const EVENT_LIMIT: usize = 128;

#[derive(Clone, Debug)]
pub struct Sensor {
    pub id: i64,
    pub company_id: i64,
    pub name: String,
    /// Off, its key is refused.
    pub active: bool,
    pub last_received_at: Option<SystemTime>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Outcome {
    /// Opened a fault and alerted.
    Opened,
    /// A fault was already open for the resource.
    Repeated,
    /// Closed what sensors had opened.
    Cleared,
    /// Said "clear" with nothing of a sensor's open.
    NothingOpen,
    /// This event ID was received before.
    Duplicate,
    /// Not a signal this webhook reads.
    Unreadable,
}
impl Outcome {
    pub fn code(self) -> &'static str {
        match self {
            Self::Opened => "opened",
            Self::Repeated => "repeated",
            Self::Cleared => "cleared",
            Self::NothingOpen => "nothing_open",
            Self::Duplicate => "duplicate",
            Self::Unreadable => "unreadable",
        }
    }
    fn parse(code: &str) -> Self {
        match code {
            "opened" => Self::Opened,
            "repeated" => Self::Repeated,
            "cleared" => Self::Cleared,
            "nothing_open" => Self::NothingOpen,
            "duplicate" => Self::Duplicate,
            _ => Self::Unreadable,
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            Self::Opened => "Opened a fault",
            Self::Repeated => "Fault already open",
            Self::Cleared => "Cleared",
            Self::NothingOpen => "Nothing to clear",
            Self::Duplicate => "Sent twice",
            Self::Unreadable => "Not understood",
        }
    }
}

/// One delivery as received.
#[derive(Clone, Debug)]
pub struct Signal {
    pub id: i64,
    pub sensor_name: String,
    pub received_at: SystemTime,
    pub resource_code: String,
    pub outcome: Outcome,
    pub fault_id: Option<i64>,
    pub body: String,
}

#[derive(Clone, Debug)]
pub struct SignalPage {
    pub signals: Vec<Signal>,
    pub total: i64,
}

fn digest(key: &str) -> String {
    data_encoding::HEXLOWER.encode(&Sha256::digest(key.as_bytes()))
}

fn new_key() -> Result<String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|_| Error::Access(DatabaseError::Internal))?;
    Ok(format!(
        "{KEY_PREFIX}{}",
        data_encoding::HEXLOWER.encode(&bytes)
    ))
}

const SENSOR: &str = "SELECT s.id,s.company_id,s.name::text,s.active,\
    (SELECT max(g.received_at) FROM factory_fault_signals g WHERE g.tenant_id=s.tenant_id AND g.company_id=s.company_id AND g.sensor_id=s.id) \
    FROM factory_fault_sensors s";

fn sensor(row: &tokio_postgres::Row) -> Sensor {
    Sensor {
        id: row.get(0),
        company_id: row.get(1),
        name: row.get(2),
        active: row.get(3),
        last_received_at: row.get(4),
    }
}

const SIGNAL: &str = "SELECT g.id,s.name::text,g.received_at,g.resource_code::text,g.outcome::text,g.fault_id,g.body \
    FROM factory_fault_signals g JOIN factory_fault_sensors s \
    ON s.tenant_id=g.tenant_id AND s.company_id=g.company_id AND s.id=g.sensor_id";

fn signal(row: &tokio_postgres::Row) -> Signal {
    Signal {
        id: row.get(0),
        sensor_name: row.get(1),
        received_at: row.get(2),
        resource_code: row.get(3),
        outcome: Outcome::parse(row.get::<_, &str>(4)),
        fault_id: row.get(5),
        body: row.get(6),
    }
}

impl ProductionExecution {
    pub async fn list_fault_sensors(
        &self,
        db: &Db,
        scope: &Scope,
        company: i64,
    ) -> Result<Vec<Sensor>> {
        let client = db.get().await.map_err(DatabaseError::from)?;
        self.list_fault_sensors_on(&**client, scope, company).await
    }

    pub(crate) async fn list_fault_sensors_on(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        company: i64,
    ) -> Result<Vec<Sensor>> {
        bilibi_company::authorize_work_target(client, scope, company, FLOOR_VIEW).await?;
        Ok(client
            .query(
                &format!("{SENSOR} WHERE s.tenant_id=$1 AND s.company_id=$2 ORDER BY s.name"),
                &[&scope.tenant(), &company],
            )
            .await?
            .iter()
            .map(sensor)
            .collect())
    }

    /// Connects a sensor. The key is returned here only; Bilibi keeps a digest.
    pub async fn create_fault_sensor(
        &self,
        db: &mut Db,
        scope: &Scope,
        company: i64,
        name: &str,
    ) -> Result<(Sensor, String)> {
        write_fault!(
            self,
            db,
            scope,
            "factory.production_execution.create_fault_sensor",
            |tx| self
                .create_fault_sensor_on(&mut tx, scope, company, name)
                .await
        )
    }

    pub(crate) async fn create_fault_sensor_on(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        company: i64,
        name: &str,
    ) -> Result<(Sensor, String)> {
        crate::capture::writable(tx.sql(), scope, company, MANAGE).await?;
        let name = name.trim().to_owned();
        if name.is_empty() || name.chars().count() > 128 {
            return Err(Error::Invalid {
                field: "name",
                message: "must be 1 to 128 characters",
            });
        }
        let tenant = scope.tenant();
        if tx
            .sql()
            .query_opt(
                "SELECT 1 FROM factory_fault_sensors WHERE tenant_id=$1 AND company_id=$2 AND name=$3",
                &[&tenant, &company, &name],
            )
            .await?
            .is_some()
        {
            return Err(Error::Invalid {
                field: "name",
                message: "is already a sensor's name",
            });
        }
        let key = new_key()?;
        let stored = digest(&key);
        let id = tx
            .mutate(move |c| {
                Box::pin(async move {
                    let row = c
                        .query_one(
                            "INSERT INTO factory_fault_sensors AS s(tenant_id,company_id,name,key_digest) VALUES($1,$2,$3,$4) \
                             RETURNING id, to_jsonb(s) - 'key_digest'",
                            &[&tenant, &company, &name, &stored],
                        )
                        .await?;
                    let id: i64 = row.get(0);
                    Ok((
                        id,
                        vec![Change {
                            kind: "factory_fault_sensors".into(),
                            id,
                            old: json!({}),
                            new: row.get(1),
                        }],
                    ))
                })
            })
            .await?;
        let row = tx
            .sql()
            .query_one(
                &format!("{SENSOR} WHERE s.tenant_id=$1 AND s.company_id=$2 AND s.id=$3"),
                &[&tenant, &company, &id],
            )
            .await?;
        self.notify_faults_after_commit(tx, tenant);
        Ok((sensor(&row), key))
    }

    /// Switches a sensor's key off or on again.
    pub async fn set_fault_sensor_active(
        &self,
        db: &mut Db,
        scope: &Scope,
        company: i64,
        id: i64,
        active: bool,
    ) -> Result<()> {
        write_fault!(
            self,
            db,
            scope,
            "factory.production_execution.set_fault_sensor",
            |tx| self
                .set_fault_sensor_active_on(&mut tx, scope, company, id, active)
                .await
        )
    }

    pub(crate) async fn set_fault_sensor_active_on(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        company: i64,
        id: i64,
        active: bool,
    ) -> Result<()> {
        crate::capture::writable(tx.sql(), scope, company, MANAGE).await?;
        let tenant = scope.tenant();
        let old: Value = tx
            .sql()
            .query_opt(
                "SELECT to_jsonb(s) - 'key_digest' FROM factory_fault_sensors s WHERE tenant_id=$1 AND company_id=$2 AND id=$3 FOR UPDATE",
                &[&tenant, &company, &id],
            )
            .await?
            .ok_or(Error::Fault("Sensor not found"))?
            .get(0);
        if old["active"].as_bool() == Some(active) {
            return Ok(());
        }
        tx.mutate(move |c| {
            Box::pin(async move {
                let new: Value = c
                    .query_one(
                        "UPDATE factory_fault_sensors AS s SET active=$4 WHERE tenant_id=$1 AND company_id=$2 AND id=$3 \
                         RETURNING to_jsonb(s) - 'key_digest'",
                        &[&tenant, &company, &id, &active],
                    )
                    .await?
                    .get(0);
                Ok((
                    (),
                    vec![Change {
                        kind: "factory_fault_sensors".into(),
                        id,
                        old,
                        new,
                    }],
                ))
            })
        })
        .await?;
        self.notify_faults_after_commit(tx, tenant);
        Ok(())
    }

    /// Everything the company's sensors sent, newest first.
    pub async fn list_fault_signals(
        &self,
        db: &Db,
        scope: &Scope,
        company: i64,
        limit: i64,
        offset: i64,
    ) -> Result<SignalPage> {
        let client = db.get().await.map_err(DatabaseError::from)?;
        self.list_fault_signals_on(&**client, scope, company, limit, offset)
            .await
    }

    pub(crate) async fn list_fault_signals_on(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        company: i64,
        limit: i64,
        offset: i64,
    ) -> Result<SignalPage> {
        bilibi_company::authorize_work_target(client, scope, company, FLOOR_VIEW).await?;
        let total = client
            .query_one(
                "SELECT count(*) FROM factory_fault_signals WHERE tenant_id=$1 AND company_id=$2",
                &[&scope.tenant(), &company],
            )
            .await?
            .get(0);
        let signals = client
            .query(
                &format!("{SIGNAL} WHERE g.tenant_id=$1 AND g.company_id=$2 ORDER BY g.id DESC LIMIT $3 OFFSET $4"),
                &[&scope.tenant(), &company, &limit.clamp(1, 100), &offset.max(0)],
            )
            .await?
            .iter()
            .map(signal)
            .collect();
        Ok(SignalPage { signals, total })
    }

    /// The signals that opened, repeated or cleared one fault, newest first.
    pub async fn signals_of_fault(
        &self,
        db: &Db,
        scope: &Scope,
        company: i64,
        fault: i64,
    ) -> Result<Vec<Signal>> {
        let client = db.get().await.map_err(DatabaseError::from)?;
        bilibi_company::authorize_work_target(&**client, scope, company, FLOOR_VIEW).await?;
        Ok(client
            .query(
                &format!("{SIGNAL} WHERE g.tenant_id=$1 AND g.company_id=$2 AND g.fault_id=$3 ORDER BY g.id DESC LIMIT 100"),
                &[&scope.tenant(), &company, &fault],
            )
            .await?
            .iter()
            .map(signal)
            .collect())
    }

    /// Where a sensor sends, on the tenant's public site; none while that site
    /// is off.
    pub async fn fault_signal_address(&self, db: &Db, scope: &Scope) -> Result<Option<String>> {
        let client = db.get().await.map_err(DatabaseError::from)?;
        Ok(self
            .public
            .origin(&**client, scope.tenant())
            .await
            .map_err(|_| Error::Access(DatabaseError::Internal))?
            .map(|origin| format!("{origin}/webhooks/{SIGNAL_PRINCIPAL}")))
    }
}

/// A signal as a sensor words it:
/// `{"resource":"L6","state":"fault","message":"Jammed","id":"e-1"}`.
/// Only `resource` is required.
struct Report {
    code: String,
    clear: bool,
    message: String,
    event: Option<String>,
}

fn clean(text: &str, limit: usize) -> String {
    text.trim()
        .chars()
        .filter(|c| *c != '\0')
        .take(limit)
        .collect()
}

fn parse(body: &[u8]) -> Option<Report> {
    let value: Value = serde_json::from_slice(body).ok()?;
    let code = value["resource"].as_str()?.trim();
    if code.is_empty() || code.chars().count() > CODE_LIMIT || code.contains('\0') {
        return None;
    }
    let clear = match &value["state"] {
        Value::Null => false,
        Value::String(state) if state.eq_ignore_ascii_case("fault") => false,
        Value::String(state) if state.eq_ignore_ascii_case("clear") => true,
        _ => return None,
    };
    let event = match &value["id"] {
        Value::String(id) if !id.trim().is_empty() => Some(clean(id, EVENT_LIMIT)),
        Value::Number(id) => Some(id.to_string()),
        _ => None,
    };
    Some(Report {
        code: code.to_owned(),
        clear,
        message: clean(value["message"].as_str().unwrap_or(""), MESSAGE_LIMIT),
        event,
    })
}

struct Key {
    tenant: i64,
    company: i64,
    sensor: i64,
}

impl ProductionExecution {
    /// Records one authenticated delivery and acts on it, on the caller's
    /// transaction.
    async fn receive_signal(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        key: &Key,
        body: &[u8],
    ) -> Result<Outcome> {
        let (tenant, company, sensor_id) = (scope.tenant(), key.company, key.sensor);
        bilibi_company::authorize_work_target(tx.sql(), scope, company, FAULT_SIGNAL).await?;
        bilibi_company::require_writable_in(tx.sql(), tenant, company, true).await?;
        // The lock keeps one sensor's deliveries in order.
        tx.sql()
            .query_opt(
                "SELECT id FROM factory_fault_sensors WHERE tenant_id=$1 AND company_id=$2 AND id=$3 AND active FOR UPDATE",
                &[&tenant, &company, &sensor_id],
            )
            .await?
            .ok_or(Error::Access(DatabaseError::Forbidden))?;
        let stored: String = String::from_utf8_lossy(body)
            .chars()
            .filter(|c| *c != '\0')
            .take(BODY_LIMIT)
            .collect();
        let Some(report) = parse(body) else {
            log_signal(
                tx,
                key,
                tenant,
                None,
                "",
                Outcome::Unreadable,
                None,
                &stored,
            )
            .await?;
            self.notify_faults_after_commit(tx, tenant);
            return Ok(Outcome::Unreadable);
        };
        let seen = match &report.event {
            Some(event) => tx
                .sql()
                .query_opt(
                    "SELECT fault_id FROM factory_fault_signals WHERE tenant_id=$1 AND sensor_id=$2 AND event_id=$3 ORDER BY id LIMIT 1",
                    &[&tenant, &sensor_id, event],
                )
                .await?
                .map(|row| row.get::<_, Option<i64>>(0)),
            None => None,
        };
        let (outcome, fault) = match seen {
            Some(fault) => (Outcome::Duplicate, fault),
            None => self.act_on(tx, scope, key, &report).await?,
        };
        log_signal(
            tx,
            key,
            tenant,
            report.event.as_deref(),
            &report.code,
            outcome,
            fault,
            &stored,
        )
        .await?;
        self.notify_faults_after_commit(tx, tenant);
        Ok(outcome)
    }

    async fn act_on(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        key: &Key,
        report: &Report,
    ) -> Result<(Outcome, Option<i64>)> {
        let (tenant, company, sensor_id) = (scope.tenant(), key.company, key.sensor);
        let resource = self
            .product_definition
            .floor_resource_by_code_on(tx.sql(), scope, company, &report.code)
            .await?;
        let resource_id = resource.as_ref().map(|resource| resource.id);
        let code = resource.map_or_else(|| report.code.clone(), |resource| resource.code);
        tx.sql()
            .query_one(
                "SELECT pg_advisory_xact_lock(hashtextextended($1,0))",
                &[&format!(
                    "factory-fault:{tenant}:{company}:{}",
                    code.to_lowercase()
                )],
            )
            .await?;
        let open: Vec<(i64, bool)> = tx
            .sql()
            .query(
                "SELECT id, sensor_id IS NOT NULL FROM factory_faults WHERE tenant_id=$1 AND company_id=$2 AND fixed_at IS NULL \
                 AND CASE WHEN $3::bigint IS NULL THEN lower(resource_code)=lower($4) \
                 ELSE resource_id=$3 OR (resource_id IS NULL AND lower(resource_code)=lower($4)) END \
                 ORDER BY id FOR UPDATE",
                &[&tenant, &company, &resource_id, &code],
            )
            .await?
            .iter()
            .map(|row| (row.get(0), row.get(1)))
            .collect();
        if report.clear {
            let mut cleared = None;
            for (id, _) in open.into_iter().filter(|(_, by_sensor)| *by_sensor) {
                let old = faults::snapshot(tx.sql(), scope, company, id).await?;
                tx.mutate(move |c| {
                    Box::pin(async move {
                        let new: Value = c
                            .query_one(
                                "UPDATE factory_faults AS f SET fixed_at=now(),fixed_by_sensor_id=$4,version=version+1 \
                                 WHERE tenant_id=$1 AND company_id=$2 AND id=$3 RETURNING to_jsonb(f) - 'request_fingerprint'",
                                &[&tenant, &company, &id, &sensor_id],
                            )
                            .await?
                            .get(0);
                        Ok(((), vec![faults::change(id, old, new)]))
                    })
                })
                .await?;
                cleared = Some(id);
            }
            return Ok(match cleared {
                Some(id) => (Outcome::Cleared, Some(id)),
                None => (Outcome::NothingOpen, None),
            });
        }
        if let Some((id, _)) = open.first() {
            return Ok((Outcome::Repeated, Some(*id)));
        }
        let technician = match resource_id {
            Some(resource) => {
                fault_technicians::available_technician(tx.sql(), scope, company, resource).await?
            }
            None => None,
        };
        let message = report.message.clone();
        let id = tx
            .mutate(move |c| {
                Box::pin(async move {
                    let row = c
                        .query_one(
                            "INSERT INTO factory_faults AS f(tenant_id,company_id,resource_id,resource_code,description,technician_user_id,sensor_id) \
                             VALUES($1,$2,$3,$4,$5,$6,$7) RETURNING id, to_jsonb(f) - 'request_fingerprint'",
                            &[&tenant, &company, &resource_id, &code, &message, &technician, &sensor_id],
                        )
                        .await?;
                    let id: i64 = row.get(0);
                    Ok((id, vec![faults::change(id, json!({}), row.get(1))]))
                })
            })
            .await?;
        let opened = faults::fetch(tx.sql(), scope, company, id).await?;
        fault_alerts::opened(&self.notices, tx, scope, &opened, None).await?;
        Ok((Outcome::Opened, Some(id)))
    }
}

async fn log_signal(
    tx: &mut MutationTransaction<'_>,
    key: &Key,
    tenant: i64,
    event: Option<&str>,
    code: &str,
    outcome: Outcome,
    fault: Option<i64>,
    body: &str,
) -> Result<()> {
    let (company, sensor) = (key.company, key.sensor);
    let (event, code, body) = (event.map(str::to_owned), code.to_owned(), body.to_owned());
    tx.mutate(move |c| {
        Box::pin(async move {
            let row = c
                .query_one(
                    "INSERT INTO factory_fault_signals AS g(tenant_id,company_id,sensor_id,event_id,resource_code,outcome,fault_id,body) \
                     VALUES($1,$2,$3,$4,$5,$6,$7,$8) RETURNING id, to_jsonb(g) - 'body'",
                    &[&tenant, &company, &sensor, &event, &code, &outcome.code(), &fault, &body],
                )
                .await?;
            Ok((
                (),
                vec![Change {
                    kind: "factory_fault_signals".into(),
                    id: row.get(0),
                    old: json!({}),
                    new: row.get(1),
                }],
            ))
        })
    })
    .await?;
    Ok(())
}

fn delivery_error(error: Error) -> DeliveryError {
    // The company and product-definition owners wrap the database error in
    // their own; unwrapped, a lost connection would tell the sensor to give up.
    let database = match &error {
        Error::Access(database)
        | Error::Company(bilibi_company::WriteError::Access(database))
        | Error::ProductDefinition(bilibi_factory_product_definition::Error::Access(database)) => {
            Some(database)
        }
        _ => None,
    };
    match database {
        Some(
            DatabaseError::Database(_)
            | DatabaseError::Pool(_)
            | DatabaseError::Busy
            | DatabaseError::Internal
            | DatabaseError::UnrecoveredTransaction(_),
        ) => DeliveryError::Retryable,
        _ => DeliveryError::Refused,
    }
}

pub(crate) struct SignalWebhook {
    pub(crate) owner: Arc<ProductionExecution>,
}

impl WebhookHandler for SignalWebhook {
    fn verify<'a>(
        &'a self,
        db: &'a Db,
        delivery: &'a Delivery<'a>,
        tenant: i64,
    ) -> WebhookFuture<'a, Verified> {
        Box::pin(async move {
            let key = delivery
                .header_str("authorization")
                .and_then(|value| value.split_once(' '))
                .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
                .map(|(_, key)| key.trim())
                .filter(|key| key.starts_with(KEY_PREFIX))
                .ok_or(DeliveryError::Refused)?;
            // The digest of a 256-bit random key is what is looked up.
            let client = db.get().await.map_err(|_| DeliveryError::Retryable)?;
            let row = client
                .query_opt(
                    "SELECT company_id,id FROM factory_fault_sensors WHERE tenant_id=$1 AND key_digest=$2 AND active",
                    &[&tenant, &digest(key)],
                )
                .await
                .map_err(|_| DeliveryError::Retryable)?
                .ok_or(DeliveryError::Refused)?;
            Ok(Box::new(Key {
                tenant,
                company: row.get(0),
                sensor: row.get(1),
            }) as Verified)
        })
    }

    fn handle<'a>(
        &'a self,
        db: &'a mut Db,
        scope: &'a Scope,
        delivery: &'a Delivery<'a>,
        verified: Verified,
    ) -> WebhookFuture<'a, ()> {
        Box::pin(async move {
            let key = verified
                .downcast::<Key>()
                .map_err(|_| DeliveryError::Refused)?;
            if key.tenant != scope.tenant() {
                return Err(DeliveryError::Refused);
            }
            let client = db.get_mut().await.map_err(|_| DeliveryError::Retryable)?;
            let mut tx = self
                .owner
                .mutations
                .begin(
                    client,
                    scope.mutation_context("factory.production_execution.receive_fault_signal"),
                )
                .await
                .map_err(|error| delivery_error(error.into()))?;
            match self
                .owner
                .receive_signal(&mut tx, scope, &key, delivery.body)
                .await
            {
                Ok(outcome) => {
                    tx.commit()
                        .await
                        .map_err(|error| delivery_error(error.into()))?;
                    // Recorded either way; the sender learns it was not understood.
                    match outcome {
                        Outcome::Unreadable => Err(DeliveryError::Refused),
                        _ => Ok(()),
                    }
                }
                Err(error) => {
                    tx.rollback()
                        .await
                        .map_err(|error| delivery_error(error.into()))?;
                    Err(delivery_error(error))
                }
            }
        })
    }
}

inventory::submit! { Contribution::new(WEBHOOKS, "factory/production_execution.fault-signals", Provenance { module: "factory/production_execution", source: file!(), line: line!() }, &Webhook {
    identifier: SIGNAL_PRINCIPAL, name: "Sensors", service: WEBHOOK_SERVICE, receives_deliveries: true,
    default_verified_delivery_limit: None,
}) }
