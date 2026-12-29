//! Private persistence for ProductDefinition. Identifiers come only from Kind,
//! never request data; every statement carries tenant and company predicates.
use crate::{Error, Result};
use bilibi_database::{Change, MutationTransaction};
use bilibi_tenancy::Scope;
use serde::de::DeserializeOwned;
use serde_json::{json, Value};
use tokio_postgres::GenericClient;

#[derive(Clone, Copy)]
pub(crate) enum Kind {
    Definition,
    ResourceType,
    Resource,
    Formula,
    Routing,
}
impl Kind {
    fn table(self) -> &'static str {
        match self {
            Self::Definition => "factory_product_definitions",
            Self::ResourceType => "factory_resource_types",
            Self::Resource => "factory_resources",
            Self::Formula => "factory_formula_revisions",
            Self::Routing => "factory_routing_revisions",
        }
    }
    /// A definition is addressed by its Core product ID; every other row by its own.
    fn key(self) -> &'static str {
        match self {
            Self::Definition => "product_id",
            _ => "id",
        }
    }
    fn projection(self) -> &'static str {
        match self {
            Self::ResourceType | Self::Resource => {
                "to_jsonb(t) || jsonb_build_object('retired',t.retired_at IS NOT NULL)"
            }
            _ => "to_jsonb(t)",
        }
    }
    fn missing(self) -> Error {
        match self {
            Self::Definition => Error::DefinitionNotFound,
            Self::ResourceType => Error::ResourceTypeNotFound,
            Self::Resource => Error::ResourceNotFound,
            Self::Formula => Error::FormulaRevisionNotFound,
            Self::Routing => Error::RoutingRevisionNotFound,
        }
    }
}

pub(crate) async fn fetch<T: DeserializeOwned>(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    company: i64,
    kind: Kind,
    id: i64,
) -> Result<T> {
    let sql = format!(
        "SELECT {} FROM {} t WHERE tenant_id=$1 AND company_id=$2 AND {}=$3",
        kind.projection(),
        kind.table(),
        kind.key()
    );
    let row = client
        .query_opt(&sql, &[&scope.tenant(), &company, &id])
        .await?
        .ok_or_else(|| kind.missing())?;
    Ok(serde_json::from_value(row.get(0))?)
}

pub(crate) async fn list<T: DeserializeOwned>(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    company: i64,
    kind: Kind,
    product: Option<i64>,
    limit: i64,
) -> Result<Vec<T>> {
    let suffix = if product.is_some() {
        "AND product_id=$4 ORDER BY version"
    } else if matches!(kind, Kind::Definition) {
        "ORDER BY product_id"
    } else {
        "ORDER BY code"
    };
    let sql = format!(
        "SELECT {} FROM {} t WHERE tenant_id=$1 AND company_id=$2 {suffix} LIMIT $3",
        kind.projection(),
        kind.table()
    );
    let tenant = scope.tenant();
    let mut params: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> =
        vec![&tenant, &company, &limit];
    if let Some(ref product) = product {
        params.push(product);
    }
    client
        .query(&sql, &params)
        .await?
        .iter()
        .map(|row| Ok(serde_json::from_value(row.get(0))?))
        .collect()
}

/// Resources for a chooser. `search` matches active resources by code or name.
/// Every `selected` id stays in the result even when retired or outside the
/// first `limit` matches.
pub(crate) async fn search_resources<T: DeserializeOwned>(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    company: i64,
    search: &str,
    selected: &[i64],
    limit: i64,
) -> Result<Vec<T>> {
    let search = search
        .trim()
        .to_lowercase()
        .chars()
        .take(200)
        .collect::<String>();
    let sql = format!(
        "SELECT {} FROM {} t WHERE tenant_id=$1 AND company_id=$2
           AND ((retired_at IS NULL AND ($3 = '' OR strpos(lower(code), $3) > 0 OR strpos(lower(name), $3) > 0))
                OR id = ANY($4))
         ORDER BY (id = ANY($4)) DESC, code
         LIMIT $5",
        Kind::Resource.projection(),
        Kind::Resource.table()
    );
    client
        .query(
            &sql,
            &[&scope.tenant(), &company, &search, &selected, &limit],
        )
        .await?
        .iter()
        .map(|row| Ok(serde_json::from_value(row.get(0))?))
        .collect()
}

/// The active resource with `code`: the exact code, else the only one that
/// differs from it by letter case.
pub(crate) async fn resource_by_code<T: DeserializeOwned>(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    company: i64,
    code: &str,
) -> Result<Option<T>> {
    let sql = format!(
        "SELECT {}, code = $3 FROM {} t WHERE tenant_id=$1 AND company_id=$2
           AND retired_at IS NULL AND lower(code) = lower($3)
         ORDER BY (code = $3) DESC, id LIMIT 2",
        Kind::Resource.projection(),
        Kind::Resource.table()
    );
    let rows = client
        .query(&sql, &[&scope.tenant(), &company, &code.trim()])
        .await?;
    match rows.first() {
        Some(row) if rows.len() == 1 || row.get::<_, bool>(1) => {
            Ok(Some(serde_json::from_value(row.get(0))?))
        }
        _ => Ok(None),
    }
}

/// One keyset page: rows with key greater than `after`, ordered by that key.
pub(crate) async fn list_after<T: DeserializeOwned>(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    company: i64,
    kind: Kind,
    after: i64,
    limit: i64,
) -> Result<Vec<T>> {
    let key = kind.key();
    let sql = format!(
        "SELECT {} FROM {} t WHERE tenant_id=$1 AND company_id=$2 AND {key}>$3 ORDER BY {key} LIMIT $4",
        kind.projection(),
        kind.table()
    );
    client
        .query(&sql, &[&scope.tenant(), &company, &after, &limit])
        .await?
        .iter()
        .map(|row| Ok(serde_json::from_value(row.get(0))?))
        .collect()
}

pub(crate) async fn list_by_ids<T: DeserializeOwned>(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    company: i64,
    kind: Kind,
    ids: &[i64],
) -> Result<Vec<T>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let key = kind.key();
    let sql = format!(
        "SELECT {} FROM {} t WHERE tenant_id=$1 AND company_id=$2 AND {key}=ANY($3) ORDER BY {key}",
        kind.projection(),
        kind.table()
    );
    client
        .query(&sql, &[&scope.tenant(), &company, &ids])
        .await?
        .iter()
        .map(|row| Ok(serde_json::from_value(row.get(0))?))
        .collect()
}

/// Lists the newest `limit` revisions for `product` (`ORDER BY version DESC`)
/// returned in ascending version order so `.last()` is always the latest.
pub(crate) async fn list_latest<T: DeserializeOwned>(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    company: i64,
    kind: Kind,
    product: i64,
    limit: i64,
) -> Result<Vec<T>> {
    let sql = format!(
        "SELECT {} FROM {} t WHERE tenant_id=$1 AND company_id=$2 AND product_id=$4 ORDER BY version DESC LIMIT $3",
        kind.projection(),
        kind.table()
    );
    let mut rows: Vec<T> = client
        .query(&sql, &[&scope.tenant(), &company, &limit, &product])
        .await?
        .iter()
        .map(|row| Ok(serde_json::from_value(row.get(0))?))
        .collect::<Result<Vec<_>>>()?;
    rows.reverse();
    Ok(rows)
}

pub(crate) async fn revision<T: DeserializeOwned>(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    company: i64,
    kind: Kind,
    product: i64,
    version: i32,
) -> Result<T> {
    let sql = format!(
        "SELECT to_jsonb(t) FROM {} t WHERE tenant_id=$1 AND company_id=$2 AND product_id=$3 AND version=$4",
        kind.table()
    );
    let row = client
        .query_opt(&sql, &[&scope.tenant(), &company, &product, &version])
        .await?
        .ok_or_else(|| kind.missing())?;
    Ok(serde_json::from_value(row.get(0))?)
}

pub(crate) async fn next_version(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    company: i64,
    kind: Kind,
    product: i64,
) -> Result<i32> {
    // Publication already holds the company lock, shared with Inventory writes.
    client.query_one("SELECT product_id FROM factory_product_definitions WHERE tenant_id=$1 AND company_id=$2 AND product_id=$3 FOR UPDATE", &[&scope.tenant(),&company,&product]).await?;
    let sql = format!(
        "SELECT COALESCE(max(version),0)+1 FROM {} WHERE tenant_id=$1 AND company_id=$2 AND product_id=$3",
        kind.table()
    );
    Ok(client
        .query_one(&sql, &[&scope.tenant(), &company, &product])
        .await?
        .get(0))
}

pub(crate) async fn names(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    company: i64,
    kind: Kind,
    except: Option<i64>,
    code: &str,
    name: &str,
) -> Result<()> {
    for (field, value, max) in [("Code", code, 64), ("Name", name, 255)] {
        let message = if value.trim().is_empty() {
            Some("can't be blank")
        } else if value.chars().count() > max {
            Some(if max == 64 {
                "should be at most 64 character(s)"
            } else {
                "should be at most 255 character(s)"
            })
        } else {
            None
        };
        if let Some(message) = message {
            return Err(Error::Invalid { field, message });
        }
    }
    let sql = format!(
        "SELECT 1 FROM {} WHERE tenant_id=$1 AND company_id=$2 AND code=$3 AND id IS DISTINCT FROM $4",
        kind.table()
    );
    if client
        .query_opt(&sql, &[&scope.tenant(), &company, &code, &except])
        .await?
        .is_some()
    {
        return Err(Error::Invalid {
            field: "Code",
            message: "has already been taken",
        });
    }
    Ok(())
}

/// Insert one already validated row; audit the complete stored row.
pub(crate) async fn insert<T: DeserializeOwned>(
    tx: &mut MutationTransaction<'_>,
    scope: &Scope,
    company: i64,
    kind: Kind,
    data: Value,
) -> Result<T> {
    let (columns, values) = match kind {
        Kind::Definition => (
            "product_id,item_id",
            "($3::jsonb->>'product_id')::bigint,($3::jsonb->>'item_id')::bigint",
        ),
        Kind::ResourceType => (
            "code,name,property_definitions",
            "$3::jsonb->>'code',$3::jsonb->>'name',$3::jsonb->'property_definitions'",
        ),
        Kind::Resource => (
            "code,name,resource_type_id,properties",
            "$3::jsonb->>'code',$3::jsonb->>'name',($3::jsonb->>'resource_type_id')::bigint,$3::jsonb->'properties'",
        ),
        Kind::Formula => (
            "product_id,version,lines,process_config",
            "($3::jsonb->>'product_id')::bigint,($3::jsonb->>'version')::integer,$3::jsonb->'lines',$3::jsonb->'process_config'",
        ),
        Kind::Routing => (
            "product_id,version,operations,process_config",
            "($3::jsonb->>'product_id')::bigint,($3::jsonb->>'version')::integer,$3::jsonb->'operations',$3::jsonb->'process_config'",
        ),
    };
    let sql = format!(
        "INSERT INTO {} AS t (tenant_id,company_id,{columns}) VALUES($1,$2,{values}) RETURNING {},{}",
        kind.table(),
        kind.projection(),
        kind.key()
    );
    let tenant = scope.tenant();
    let value = tx
        .mutate(move |client| {
            Box::pin(async move {
                let row = client.query_one(&sql, &[&tenant, &company, &data]).await?;
                let value: Value = row.get(0);
                Ok((
                    value.clone(),
                    vec![Change {
                        kind: kind.table().into(),
                        id: row.get(1),
                        old: json!({}),
                        new: value,
                    }],
                ))
            })
        })
        .await?;
    Ok(serde_json::from_value(value)?)
}

/// Only resource types/resources have an update path. Revisions have none.
pub(crate) async fn update<T: DeserializeOwned>(
    tx: &mut MutationTransaction<'_>,
    scope: &Scope,
    company: i64,
    kind: Kind,
    id: i64,
    data: Value,
) -> Result<T> {
    let fields = match kind {
        Kind::ResourceType => {
            "code=$4::jsonb->>'code',name=$4::jsonb->>'name',property_definitions=$4::jsonb->'property_definitions'"
        }
        Kind::Resource => {
            "code=$4::jsonb->>'code',name=$4::jsonb->>'name',properties=$4::jsonb->'properties'"
        }
        _ => unreachable!("only resource types and resources are mutable"),
    };
    let old: Value = fetch(tx.sql(), scope, company, kind, id).await?;
    let sql = format!(
        "UPDATE {} t SET {fields},retired_at=CASE WHEN ($4->>'retired')::boolean THEN now() ELSE NULL END,updated_at=now() WHERE tenant_id=$1 AND company_id=$2 AND id=$3 RETURNING {}",
        kind.table(),
        kind.projection()
    );
    let tenant = scope.tenant();
    let value = tx
        .mutate(move |client| {
            Box::pin(async move {
                let row = client
                    .query_one(&sql, &[&tenant, &company, &id, &data])
                    .await?;
                let value: Value = row.get(0);
                Ok((
                    value.clone(),
                    vec![Change {
                        kind: kind.table().into(),
                        id,
                        old,
                        new: value,
                    }],
                ))
            })
        })
        .await?;
    Ok(serde_json::from_value(value)?)
}
