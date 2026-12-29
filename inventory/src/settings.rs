//! A company's item master settings (Bilimbi `Inventory.item_settings/2`,
//! `configure_item_settings/3`, `item_setting_overrides/2`), resolved through
//! Base Settings for the company, then its tenant.
use crate::{
    access::{readable, writable},
    contributions::{currency_valid, statuses_valid, DEFAULT_CURRENCY_KEY, ITEM_STATUSES_KEY},
    error::Error,
    Inventory,
};
use bilibi_database::{Db, Error as DatabaseError, MutationTransaction};
use bilibi_party_ids::OrganisationId;
use bilibi_settings::{Resolved, Settings, Target};
use bilibi_tenancy::Scope;
use serde_json::Value;
use tokio_postgres::GenericClient;

/// The company's item settings.
///
/// * `statuses`: the status vocabulary, an ordered list whose first entry is
///   the default status, or `None` when none is configured and any non-blank
///   status is accepted.
/// * `default_currency_code`: the currency an item takes when none is given,
///   or `None`.
///
/// Inventory holds no vocabulary or currency of its own; both are the
/// company's configuration.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ItemSettings {
    pub statuses: Option<Vec<String>>,
    pub default_currency_code: Option<String>,
}

fn target(company_id: i64) -> Result<Target, Error> {
    OrganisationId::new(company_id)
        .map(Target::Company)
        .map_err(|_| Error::CompanyNotFound)
}

fn statuses_of(value: &Value) -> Result<Option<Vec<String>>, Error> {
    if !statuses_valid(value) {
        return Err(DatabaseError::Internal.into());
    }
    Ok(value.as_array().map(|statuses| {
        statuses
            .iter()
            .filter_map(|status| status.as_str().map(str::to_owned))
            .collect()
    }))
}
fn currency_of(value: &Value) -> Result<Option<String>, Error> {
    if !currency_valid(value) {
        return Err(DatabaseError::Internal.into());
    }
    Ok(value.as_str().map(str::to_owned))
}

async fn resolve(
    client: &(impl GenericClient + Sync),
    settings: &Settings,
    scope: &Scope,
    company_id: i64,
) -> Result<(Resolved, Resolved), Error> {
    let target = target(company_id)?;
    Ok((
        settings
            .get(client, scope, target, ITEM_STATUSES_KEY)
            .await?,
        settings
            .get(client, scope, target, DEFAULT_CURRENCY_KEY)
            .await?,
    ))
}

fn resolve_pair(
    statuses: Resolved,
    currency: Resolved,
) -> Result<(ItemSettings, ItemSettings), Error> {
    let effective_statuses = statuses_of(&statuses.value)?;
    let effective_currency = currency_of(&currency.value)?;
    let effective = ItemSettings {
        statuses: effective_statuses.clone(),
        default_currency_code: effective_currency.clone(),
    };
    let overrides = ItemSettings {
        statuses: if statuses.overridden {
            effective_statuses
        } else {
            None
        },
        default_currency_code: if currency.overridden {
            effective_currency
        } else {
            None
        },
    };
    Ok((effective, overrides))
}

pub(crate) async fn effective(
    client: &(impl GenericClient + Sync),
    settings: &Settings,
    scope: &Scope,
    company_id: i64,
) -> Result<ItemSettings, Error> {
    let (statuses, currency) = resolve(client, settings, scope, company_id).await?;
    Ok(resolve_pair(statuses, currency)?.0)
}

pub(crate) async fn read_both(
    client: &(impl GenericClient + Sync),
    settings: &Settings,
    scope: &Scope,
    company_id: i64,
) -> Result<(ItemSettings, ItemSettings), Error> {
    readable(client, scope, company_id).await?;
    let (statuses, currency) = resolve(client, settings, scope, company_id).await?;
    resolve_pair(statuses, currency)
}

pub(crate) async fn read(
    client: &(impl GenericClient + Sync),
    settings: &Settings,
    scope: &Scope,
    company_id: i64,
) -> Result<ItemSettings, Error> {
    Ok(read_both(client, settings, scope, company_id).await?.0)
}

/// The company's own overrides: each field is the company's value, or `None`
/// where the company inherits its tenant's setting.
pub(crate) async fn overrides(
    client: &(impl GenericClient + Sync),
    settings: &Settings,
    scope: &Scope,
    company_id: i64,
) -> Result<ItemSettings, Error> {
    Ok(read_both(client, settings, scope, company_id).await?.1)
}

/// Configures the company's item statuses and default currency as one write.
/// `None` removes the company's override.
pub(crate) async fn configure(
    tx: &mut MutationTransaction<'_>,
    settings: &Settings,
    scope: &Scope,
    company_id: i64,
    new: &ItemSettings,
) -> Result<ItemSettings, Error> {
    writable(tx.sql(), scope, company_id).await?;
    let statuses = new
        .statuses
        .as_ref()
        .map_or(Value::Null, |statuses| Value::from(statuses.clone()));
    if !statuses_valid(&statuses) {
        return Err(Error::InvalidItemStatuses);
    }
    let currency = new
        .default_currency_code
        .as_ref()
        .map_or(Value::Null, |code| Value::from(code.clone()));
    if !currency_valid(&currency) {
        return Err(Error::InvalidDefaultCurrency);
    }
    let target = target(company_id)?;
    for (key, value) in [
        (ITEM_STATUSES_KEY, statuses),
        (DEFAULT_CURRENCY_KEY, currency),
    ] {
        if value.is_null() {
            settings.delete(tx, scope, target, key).await?;
        } else {
            settings.put(tx, scope, target, key, value).await?;
        }
    }
    effective(tx.sql(), settings, scope, company_id).await
}

pub(crate) async fn read_location_setting(
    client: &(impl GenericClient + Sync),
    settings: &Settings,
    scope: &Scope,
    company_id: i64,
    key: &str,
) -> Result<Option<String>, Error> {
    let resolved = settings
        .get(client, scope, target(company_id)?, key)
        .await
        .map_err(Error::Access)?;
    let code = resolved
        .value
        .as_str()
        .map(str::trim)
        .filter(|code| !code.is_empty());
    if code.is_some()
        || !matches!(
            key,
            crate::contributions::DELIVERY_LOCATION_KEY
                | crate::contributions::RECEIVING_LOCATION_KEY
        )
    {
        return Ok(code.map(str::to_owned));
    }
    // Never guess between two stores or override an explicit (even invalid) code.
    let rows = client.query(
        "SELECT code FROM factory_inventory_locations WHERE tenant_id=$1 AND company_id=$2 LIMIT 2",
        &[&scope.tenant(), &company_id],
    ).await?;
    Ok((rows.len() == 1).then(|| rows[0].get(0)))
}

pub(crate) async fn configure_location_setting_on(
    tx: &mut MutationTransaction<'_>,
    settings: &Settings,
    scope: &Scope,
    company_id: i64,
    key: &str,
    code: Option<&str>,
) -> Result<Option<String>, Error> {
    writable(tx.sql(), scope, company_id).await?;
    let target = target(company_id)?;
    let normalized = code
        .map(|value| value.trim().to_uppercase())
        .filter(|value| !value.is_empty());
    let value = match &normalized {
        Some(code) => Value::String(code.clone()),
        None => Value::Null,
    };
    if !crate::contributions::delivery_location_valid(&value) {
        return Err(Error::Invalid(vec![crate::FieldError {
            field: "location_code",
            message: "must be 1 to 64 uppercase characters without control characters".into(),
        }]));
    }
    if let Some(ref code) = normalized {
        let exists = tx
            .sql()
            .query_opt(
                "SELECT 1 FROM factory_inventory_locations WHERE tenant_id=$1 AND company_id=$2 AND code=$3",
                &[&scope.tenant(), &company_id, code],
            )
            .await?;
        if exists.is_none() {
            return Err(Error::Invalid(vec![crate::FieldError {
                field: "location_code",
                message: "does not match a location".into(),
            }]));
        }
    }
    if value.is_null() {
        settings
            .delete(tx, scope, target, key)
            .await
            .map_err(Error::Access)?;
    } else {
        settings
            .put(tx, scope, target, key, value)
            .await
            .map_err(Error::Access)?;
    }
    read_location_setting(tx.sql(), settings, scope, company_id, key).await
}

pub(crate) async fn valuation_timezone(
    client: &(impl GenericClient + Sync),
    settings: &Settings,
    scope: &Scope,
    company_id: i64,
) -> Result<String, Error> {
    if let Some(row) = client.query_opt(
        "SELECT timezone FROM factory_inventory_closings WHERE tenant_id=$1 AND company_id=$2 ORDER BY id LIMIT 1",
        &[&scope.tenant(), &company_id],
    ).await? {
        return Ok(row.get(0));
    }
    let resolved = settings
        .get(client, scope, target(company_id)?, "localization.timezone")
        .await?;
    Ok(resolved
        .value
        .as_str()
        .filter(|zone| bilibi_datetime::valid_timezone(zone))
        .unwrap_or("UTC")
        .to_owned())
}

impl Inventory {
    /// The company's item settings: its own overrides, else its tenant's.
    pub async fn item_settings(
        &self,
        db: &Db,
        scope: &Scope,
        company_id: i64,
    ) -> Result<ItemSettings, Error> {
        let client = db.get().await.map_err(DatabaseError::from)?;
        read(&**client, &self.settings, scope, company_id).await
    }

    /// The company's own overrides; a field the company inherits is `None`.
    pub async fn item_setting_overrides(
        &self,
        db: &Db,
        scope: &Scope,
        company_id: i64,
    ) -> Result<ItemSettings, Error> {
        let client = db.get().await.map_err(DatabaseError::from)?;
        overrides(&**client, &self.settings, scope, company_id).await
    }

    /// The company's effective item settings and its own overrides, derived
    /// together from one resolved value per setting.
    pub async fn item_settings_and_overrides(
        &self,
        db: &Db,
        scope: &Scope,
        company_id: i64,
    ) -> Result<(ItemSettings, ItemSettings), Error> {
        let client = db.get().await.map_err(DatabaseError::from)?;
        read_both(&**client, &self.settings, scope, company_id).await
    }

    /// Configures the company's item statuses and default currency as one
    /// write. `None` removes an override.
    pub async fn configure_item_settings(
        &self,
        db: &mut Db,
        scope: &Scope,
        company_id: i64,
        new: &ItemSettings,
    ) -> Result<ItemSettings, Error> {
        let client = db.get_mut().await.map_err(DatabaseError::from)?;
        let mut tx = self
            .mutations
            .begin(
                client,
                scope.mutation_context("factory.inventory.configure_item_settings"),
            )
            .await?;
        match configure(&mut tx, &self.settings, scope, company_id, new).await {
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
}
