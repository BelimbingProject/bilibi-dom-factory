//! Company stock locations (Bilimbi `Inventory.list_locations/3`,
//! `get_location/3`, `create_location/3`). Locations have no page: the
//! Material Transaction ledger names them in postings.
use crate::{
    access::{readable, writable},
    error::{Error, FieldError},
    limit,
};
use bilibi_database::{Change, MutationTransaction};
use bilibi_tenancy::Scope;
use serde_json::json;
use tokio_postgres::{GenericClient, Row};

/// One company's stock location.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Location {
    pub id: i64,
    pub company_id: i64,
    pub code: String,
    pub name: String,
    pub cost_center: Option<String>,
}

/// The attributes of a new location: `code` (upper-cased, unique in the
/// company), `name`, and an optional default `cost_center` for non-production
/// inventory movements.
#[derive(Clone, Debug, Default)]
pub struct NewLocation {
    pub code: String,
    pub name: String,
    pub cost_center: Option<String>,
}

const COLUMNS: &str = "id,company_id,code,name,cost_center";
fn read(row: &Row) -> Location {
    Location {
        id: row.get("id"),
        company_id: row.get("company_id"),
        code: row.get("code"),
        name: row.get("name"),
        cost_center: row.get("cost_center"),
    }
}

pub(crate) async fn search_choices(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    company_id: i64,
    search: &str,
    selected: &[i64],
    limit: i64,
) -> Result<Vec<Location>, Error> {
    readable(client, scope, company_id).await?;
    let limit = limit.clamp(1, crate::MAXIMUM_LIMIT);
    let search = crate::needle(search);
    let sql = format!(
        "SELECT {COLUMNS} FROM factory_inventory_locations
         WHERE tenant_id=$1 AND company_id=$2
           AND (($3 = '' OR strpos(lower(code), $3) > 0 OR strpos(lower(name), $3) > 0)
                OR id = ANY($4))
         ORDER BY (id = ANY($4)) DESC, code
         LIMIT $5"
    );
    Ok(client
        .query(
            &sql,
            &[&scope.tenant(), &company_id, &search, &selected, &limit],
        )
        .await?
        .iter()
        .map(read)
        .collect())
}

pub(crate) async fn get_by_code(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    company_id: i64,
    code: &str,
) -> Result<Option<Location>, Error> {
    readable(client, scope, company_id).await?;
    let code = code.trim().to_uppercase();
    if code.is_empty() {
        return Ok(None);
    }
    Ok(client
        .query_opt(
            &format!(
                "SELECT {COLUMNS} FROM factory_inventory_locations
                 WHERE tenant_id=$1 AND company_id=$2 AND code=$3"
            ),
            &[&scope.tenant(), &company_id, &code],
        )
        .await?
        .as_ref()
        .map(read))
}

pub(crate) async fn list(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    company_id: i64,
    requested: Option<i64>,
) -> Result<Vec<Location>, Error> {
    let limit = limit(requested)?;
    readable(client, scope, company_id).await?;
    let sql = format!(
        "SELECT {COLUMNS} FROM factory_inventory_locations WHERE tenant_id=$1 AND company_id=$2 ORDER BY code LIMIT $3"
    );
    Ok(client
        .query(&sql, &[&scope.tenant(), &company_id, &limit])
        .await?
        .iter()
        .map(read)
        .collect())
}

pub(crate) async fn get(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    company_id: i64,
    location_id: i64,
) -> Result<Location, Error> {
    readable(client, scope, company_id).await?;
    client
        .query_opt(
            &format!("SELECT {COLUMNS} FROM factory_inventory_locations WHERE tenant_id=$1 AND company_id=$2 AND id=$3"),
            &[&scope.tenant(), &company_id, &location_id],
        )
        .await?
        .as_ref()
        .map(read)
        .ok_or(Error::LocationNotFound)
}

pub(crate) async fn create(
    inventory: &crate::Inventory,
    tx: &mut MutationTransaction<'_>,
    scope: &Scope,
    company_id: i64,
    new: &NewLocation,
) -> Result<Location, Error> {
    writable(tx.sql(), scope, company_id).await?;
    let code = new.code.trim().to_uppercase();
    let name = new.name.clone();
    let mut errors = Vec::new();
    if code.is_empty() {
        errors.push(FieldError {
            field: "code",
            message: "can't be blank".into(),
        });
    } else if code.chars().count() > 64 {
        errors.push(FieldError {
            field: "code",
            message: "should be at most 64 character(s)".into(),
        });
    } else if tx
        .sql()
        .query_opt(
            "SELECT 1 FROM factory_inventory_locations WHERE company_id=$1 AND code=$2",
            &[&company_id, &code],
        )
        .await?
        .is_some()
    {
        errors.push(FieldError {
            field: "code",
            message: "has already been taken".into(),
        });
    }
    if name.trim().is_empty() {
        errors.push(FieldError {
            field: "name",
            message: "can't be blank".into(),
        });
    } else if name.chars().count() > 255 {
        errors.push(FieldError {
            field: "name",
            message: "should be at most 255 character(s)".into(),
        });
    }
    let cost_center = new
        .cost_center
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    if let Some(ref cc) = cost_center {
        if cc.chars().count() > 64 {
            errors.push(FieldError {
                field: "cost_center",
                message: "should be at most 64 character(s)".into(),
            });
        } else if cc.chars().any(char::is_control) {
            errors.push(FieldError {
                field: "cost_center",
                message: "contains invalid control characters".into(),
            });
        }
    }
    if !errors.is_empty() {
        return Err(Error::Invalid(errors));
    }
    let tenant = scope.tenant();
    let location = tx
        .mutate(move |sql| {
            Box::pin(async move {
                let row = sql
                    .query_one(
                        &format!("INSERT INTO factory_inventory_locations(tenant_id,company_id,code,name,cost_center) VALUES($1,$2,$3,$4,$5) RETURNING {COLUMNS}"),
                        &[&tenant, &company_id, &code, &name, &cost_center],
                    )
                    .await?;
                let location = read(&row);
                let change = Change {
                    kind: "factory_inventory_locations".into(),
                    id: location.id,
                    old: json!({}),
                    new: json!({"company_id":location.company_id,"code":location.code,"name":location.name,"cost_center":location.cost_center}),
                };
                Ok((location, vec![change]))
            })
        })
        .await?;
    inventory
        .retry_held(tx, scope, company_id, true, true)
        .await?;
    Ok(location)
}
