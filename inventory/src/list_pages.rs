//! Paged reads for lots and stock movements. The older list methods stay
//! capped. A page walks the rest with search, limit and offset, and the count
//! is every matching row.
use crate::{
    access, ledger, ledger_math, needle, ListedIdentity, MaterialTransaction, MAXIMUM_LIMIT,
};
use bilibi_database::Error;
use bilibi_tenancy::Scope;
use tokio_postgres::GenericClient;

type Result<T> = std::result::Result<T, crate::Error>;

fn listed_identity(row: &tokio_postgres::Row) -> Result<ListedIdentity> {
    let company: i64 = row.get("company_id");
    if company < 1 {
        return Err(crate::Error::CompanyNotFound);
    }
    let kind = if row.get::<_, &str>("kind") == "lot" {
        crate::IdentityKind::Lot
    } else {
        crate::IdentityKind::Unit
    };
    Ok(ListedIdentity {
        company_id: company,
        identity: crate::Identity {
            id: row.get("id"),
            item_id: row.get("item_id"),
            kind,
            code: row.get("code"),
            source_transaction_id: row.get("source_transaction_id"),
            dimensions: serde_json::from_value(row.get("dimensions"))
                .map_err(|_| Error::Invalid)?,
        },
        sku: row.get("sku"),
        title: row.get("title"),
        on_hand: row.get("on_hand"),
        unit_code: row.get("unit_code"),
        status: row.get("status"),
        location: row.get("location"),
    })
}

const IDENTITY_INNER: &str = "SELECT i.company_id, i.id, m.item_id, i.kind, i.code, i.source_transaction_id, i.dimensions, it.sku, it.title, COALESCE(sum(e.native_quantity) FILTER (WHERE e.role='stock'), 0)::text AS on_hand, u.code AS unit_code, CASE WHEN COALESCE(sum(e.native_quantity) FILTER (WHERE e.role='stock'), 0) > 0 THEN 'available' ELSE 'depleted' END AS status FROM factory_inventory_identities i JOIN factory_inventory_materials m ON m.company_id=i.company_id AND m.id=i.material_id JOIN commerce_inventory_items it ON it.company_id=m.company_id AND it.id=m.item_id JOIN factory_inventory_units u ON u.company_id=m.company_id AND u.id=m.native_unit_id LEFT JOIN factory_inventory_transaction_entries e ON e.tenant_id=i.tenant_id AND e.company_id=i.company_id AND e.identity_id=i.id WHERE i.tenant_id=$1 AND i.company_id = ANY($2) AND i.company_id > 0 AND ($3::bigint IS NULL OR m.item_id=$3) AND ($4::text IS NULL OR i.kind=$4) GROUP BY i.company_id, i.id, m.item_id, i.kind, i.code, i.source_transaction_id, i.dimensions, it.sku, it.title, u.code";

const IDENTITY_OUTER: &str = "SELECT listed.company_id, listed.id, listed.item_id, listed.kind, listed.code, listed.source_transaction_id, listed.dimensions, listed.sku, listed.title, listed.on_hand, listed.unit_code, listed.status, COALESCE((SELECT string_agg(label, ', ' ORDER BY label) FROM (SELECT DISTINCT COALESCE(NULLIF(btrim(l.name), ''), l.code) AS label FROM factory_inventory_transaction_entries pe JOIN factory_inventory_locations l ON l.tenant_id=pe.tenant_id AND l.company_id=pe.company_id AND l.id=pe.location_id WHERE pe.tenant_id=$1 AND pe.company_id=listed.company_id AND pe.identity_id=listed.id AND pe.role='stock' GROUP BY pe.location_id, l.name, l.code HAVING sum(pe.native_quantity) > 0) locs), '') AS location FROM ({inner}) listed";

const IDENTITY_LOCATION_SEARCH: &str = "EXISTS (SELECT 1 FROM factory_inventory_transaction_entries pe JOIN factory_inventory_locations l ON l.tenant_id=pe.tenant_id AND l.company_id=pe.company_id AND l.id=pe.location_id WHERE pe.tenant_id=$1 AND pe.company_id=listed.company_id AND pe.identity_id=listed.id AND pe.role='stock' GROUP BY pe.location_id, l.name, l.code HAVING sum(pe.native_quantity) > 0 AND (strpos(lower(l.name), $6) > 0 OR strpos(lower(l.code), $6) > 0))";

fn identity_where(choice_id: bool) -> String {
    let choice = if choice_id { " OR listed.id = $7" } else { "" };
    format!(
        "WHERE ($5::text IS NULL OR listed.status=$5) AND ($6 = '' OR strpos(lower(listed.code), $6) > 0 OR strpos(lower(listed.sku), $6) > 0 OR strpos(lower(listed.title), $6) > 0 OR {IDENTITY_LOCATION_SEARCH}{choice})"
    )
}

#[allow(clippy::too_many_arguments)]
async fn identities_query(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    companies: &[i64],
    item: Option<i64>,
    kind: Option<&str>,
    status: Option<&str>,
    search: &str,
    limit: i64,
    offset: i64,
) -> Result<(Vec<ListedIdentity>, i64)> {
    if companies.is_empty() {
        return Ok((Vec::new(), 0));
    }
    let kind = match kind.map(str::trim).filter(|value| !value.is_empty()) {
        None => None,
        Some(value @ ("lot" | "unit")) => Some(value),
        Some(_) => {
            return Err(crate::Error::Invalid(vec![crate::FieldError {
                field: "kind",
                message: "is not an allowed value".into(),
            }]))
        }
    };
    let status = match status.map(str::trim).filter(|value| !value.is_empty()) {
        None => None,
        Some(value @ ("available" | "depleted")) => Some(value),
        Some(_) => {
            return Err(crate::Error::Invalid(vec![crate::FieldError {
                field: "status",
                message: "is not an allowed value".into(),
            }]))
        }
    };
    let limit = limit.clamp(1, MAXIMUM_LIMIT);
    let offset = offset.max(0);
    let search = needle(search);
    let from = format!(
        "{outer} {filter}",
        outer = IDENTITY_OUTER.replace("{inner}", IDENTITY_INNER),
        filter = identity_where(false),
    );
    let tenant = scope.tenant();
    let total: i64 = client
        .query_one(
            &format!("SELECT count(*) FROM ({from}) counted"),
            &[&tenant, &companies, &item, &kind, &status, &search],
        )
        .await?
        .get(0);
    let rows = client
        .query(
            &format!("{from} ORDER BY listed.code, listed.id LIMIT $7 OFFSET $8"),
            &[
                &tenant, &companies, &item, &kind, &status, &search, &limit, &offset,
            ],
        )
        .await?;
    let listed = rows
        .iter()
        .map(listed_identity)
        .collect::<Result<Vec<_>>>()?;
    Ok((listed, total))
}

/// Lots and units in one company, one page at a time. Requires a desk.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn identities(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    company_id: i64,
    item: Option<i64>,
    kind: Option<&str>,
    status: Option<&str>,
    search: &str,
    limit: i64,
    offset: i64,
) -> Result<(Vec<ListedIdentity>, i64)> {
    access::readable(client, scope, company_id).await?;
    identities_query(
        client,
        scope,
        &[company_id],
        item,
        kind,
        status,
        search,
        limit,
        offset,
    )
    .await
}

/// Lots and units across companies, one page at a time. Search matches the
/// code, SKU, item title or active stock location. The total counts every match.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn identities_in(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    companies: &[i64],
    item: Option<i64>,
    kind: Option<&str>,
    status: Option<&str>,
    search: &str,
    limit: i64,
    offset: i64,
) -> Result<(Vec<ListedIdentity>, i64)> {
    access::require_listed_companies(client, scope, companies).await?;
    identities_query(
        client, scope, companies, item, kind, status, search, limit, offset,
    )
    .await
}

/// Chooser page: matches for one item, always keeping `selected` on the page.
pub(crate) async fn identity_choices(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    company_id: i64,
    item: Option<i64>,
    search: &str,
    selected: Option<i64>,
    limit: i64,
) -> Result<Vec<ListedIdentity>> {
    access::readable(client, scope, company_id).await?;
    let limit = limit.clamp(1, MAXIMUM_LIMIT);
    let search = needle(search);
    let selected = selected.filter(|id| *id > 0);
    let companies = vec![company_id];
    let from = format!(
        "{outer} {filter}",
        outer = IDENTITY_OUTER.replace("{inner}", IDENTITY_INNER),
        filter = identity_where(true),
    );
    let kind: Option<&str> = None;
    let status: Option<&str> = None;
    let rows = client
        .query(
            &format!("{from} ORDER BY (listed.id = $7) DESC, listed.code, listed.id LIMIT $8"),
            &[
                &scope.tenant(),
                &companies,
                &item,
                &kind,
                &status,
                &search,
                &selected,
                &limit,
            ],
        )
        .await?;
    rows.iter().map(listed_identity).collect()
}

const TX_KIND: &str = "($4::text IS NULL OR ($4 <> 'count' AND t.kind = $4) OR ($4 = 'count' AND t.kind = 'correction' AND EXISTS (SELECT 1 FROM factory_inventory_transaction_entries ce WHERE ce.tenant_id=t.tenant_id AND ce.company_id=t.company_id AND ce.transaction_id=t.id AND ce.observation='counted')))";

const TX_ITEM: &str = "($3::bigint IS NULL OR EXISTS(SELECT 1 FROM factory_inventory_transaction_entries e JOIN factory_inventory_materials m ON m.company_id=e.company_id AND m.id=e.material_id WHERE e.tenant_id=t.tenant_id AND e.company_id=t.company_id AND e.transaction_id=t.id AND m.item_id=$3))";

const TX_SEARCH: &str = "($5 = '' OR strpos(lower(coalesce(t.evidence,'')), $5) > 0 OR strpos(t.id::text, $5) > 0 OR EXISTS (SELECT 1 FROM factory_inventory_transaction_entries se JOIN factory_inventory_materials sm ON sm.company_id=se.company_id AND sm.id=se.material_id JOIN commerce_inventory_items si ON si.company_id=sm.company_id AND si.id=sm.item_id WHERE se.tenant_id=t.tenant_id AND se.company_id=t.company_id AND se.transaction_id=t.id AND (strpos(lower(si.sku), $5) > 0 OR strpos(lower(si.title), $5) > 0)))";

async fn read_hits(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    rows: Vec<tokio_postgres::Row>,
) -> Result<Vec<MaterialTransaction>> {
    let show_costs = access::show_costs(client, scope).await?;
    let mut requested = Vec::with_capacity(rows.len());
    for row in rows {
        let company: i64 = row.get(1);
        if company < 1 {
            return Err(crate::Error::CompanyNotFound);
        }
        requested.push((company, row.get(0)));
    }
    ledger::read_many(client, scope.tenant(), &requested, show_costs).await
}

#[allow(clippy::too_many_arguments)]
async fn transactions_query(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    companies: &[i64],
    item: Option<i64>,
    kind: Option<&str>,
    search: &str,
    limit: i64,
    offset: i64,
) -> Result<(Vec<MaterialTransaction>, i64)> {
    if companies.is_empty() {
        return Ok((Vec::new(), 0));
    }
    let kind = ledger_math::movement_kind(kind)?;
    let limit = limit.clamp(1, MAXIMUM_LIMIT);
    let offset = offset.max(0);
    let search = needle(search);
    let where_sql = format!(
        "WHERE t.tenant_id=$1 AND t.company_id = ANY($2) AND t.company_id > 0 AND {TX_ITEM} AND {TX_KIND} AND {TX_SEARCH}"
    );
    let tenant = scope.tenant();
    let total: i64 = client
        .query_one(
            &format!("SELECT count(*) FROM factory_inventory_transactions t {where_sql}"),
            &[&tenant, &companies, &item, &kind, &search],
        )
        .await?
        .get(0);
    let rows = client
        .query(
            &format!(
                "SELECT t.id, t.company_id FROM factory_inventory_transactions t {where_sql} ORDER BY t.id DESC LIMIT $6 OFFSET $7"
            ),
            &[&tenant, &companies, &item, &kind, &search, &limit, &offset],
        )
        .await?;
    Ok((read_hits(client, scope, rows).await?, total))
}

/// Stock movements in one company, newest first, one page at a time. Requires a desk.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn transactions(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    company_id: i64,
    item: Option<i64>,
    kind: Option<&str>,
    search: &str,
    limit: i64,
    offset: i64,
) -> Result<(Vec<MaterialTransaction>, i64)> {
    access::readable(client, scope, company_id).await?;
    transactions_query(
        client,
        scope,
        &[company_id],
        item,
        kind,
        search,
        limit,
        offset,
    )
    .await
}

/// Stock movements across companies, newest first, one page at a time.
/// Search matches the movement id, its evidence, or an item SKU or title.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn transactions_in(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    companies: &[i64],
    item: Option<i64>,
    kind: Option<&str>,
    search: &str,
    limit: i64,
    offset: i64,
) -> Result<(Vec<MaterialTransaction>, i64)> {
    access::require_listed_companies(client, scope, companies).await?;
    transactions_query(client, scope, companies, item, kind, search, limit, offset).await
}

/// Movements for the count chooser, keeping `selected` even off the first page.
pub(crate) async fn transaction_choices(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    company_id: i64,
    item: Option<i64>,
    search: &str,
    selected: Option<i64>,
    limit: i64,
) -> Result<Vec<MaterialTransaction>> {
    access::readable(client, scope, company_id).await?;
    let limit = limit.clamp(1, MAXIMUM_LIMIT);
    let search = needle(search);
    let selected = selected.filter(|id| *id > 0);
    let companies = vec![company_id];
    let kind: Option<&str> = None;
    let rows = client
        .query(
            &format!(
                "SELECT t.id, t.company_id FROM factory_inventory_transactions t WHERE t.tenant_id=$1 AND t.company_id = ANY($2) AND t.company_id > 0 AND {TX_ITEM} AND {TX_KIND} AND ({TX_SEARCH} OR t.id = $6) ORDER BY (t.id = $6) DESC, t.id DESC LIMIT $7"
            ),
            &[
                &scope.tenant(),
                &companies,
                &item,
                &kind,
                &search,
                &selected,
                &limit,
            ],
        )
        .await?;
    read_hits(client, scope, rows).await
}
