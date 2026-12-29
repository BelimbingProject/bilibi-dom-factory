//! Record references and Grid tables for `factory_production_orders` and
//! `factory_faults`, enabling Core Document attachments (`record.documents`), Core Activity notes
//! (`record.activities`), global search, and cross-module record pills.
use crate::contributions::FLOOR_VIEW;
use bilibi_database::Error;
use bilibi_grid::{Field, FieldType, GridContribution, Source, TableDecl};
use bilibi_records::{Access, RecordKind, RecordOwner};
use bilibi_tenancy::{ProofClient, ProofFuture, ReadClient, Scope};
use std::collections::BTreeSet;

pub(crate) const ORDER_RECORD_KIND: &str = "factory_production_orders";

struct OrderOwner;
static ORDER_OWNER: OrderOwner = OrderOwner;

impl RecordOwner for OrderOwner {
    fn authorize<'a>(
        &'a self,
        client: &'a dyn ProofClient,
        scope: &'a Scope,
        id: &'a str,
    ) -> ProofFuture<'a, Access> {
        Box::pin(async move {
            let Some(id) = id.parse::<i64>().ok().filter(|id| *id > 0) else {
                return Ok(Access::NotFound);
            };
            let row = client
                .query_opt(
                    "SELECT company_id FROM factory_production_orders WHERE tenant_id = $1 AND id = $2",
                    &[&scope.tenant(), &id],
                )
                .await?;
            let Some(row) = row else {
                return Ok(Access::NotFound);
            };
            let company_id: i64 = row.try_get("company_id")?;
            match bilibi_company::authorize_work_target(client, scope, company_id, FLOOR_VIEW).await
            {
                Ok(_) => Ok(Access::Readable),
                Err(Error::NotFound) => Ok(Access::NotFound),
                Err(Error::Forbidden) => Ok(Access::Forbidden),
                Err(error) => Err(error),
            }
        })
    }

    fn authorize_many<'a>(
        &'a self,
        client: &'a dyn ReadClient,
        scope: &'a Scope,
        ids: &'a [String],
    ) -> ProofFuture<'a, BTreeSet<String>> {
        Box::pin(async move {
            if ids.is_empty() {
                return Ok(BTreeSet::new());
            }
            let parsed: Vec<i64> = ids
                .iter()
                .filter_map(|raw| raw.parse::<i64>().ok().filter(|id| *id > 0))
                .collect();
            if parsed.is_empty() {
                return Ok(BTreeSet::new());
            }
            let companies: Vec<i64> = bilibi_company::work_companies(client, scope, &[FLOOR_VIEW])
                .await?
                .into_iter()
                .map(|c| c.id.get())
                .collect();
            if companies.is_empty() {
                return Ok(BTreeSet::new());
            }
            let rows = client
                .query(
                    "SELECT id::text FROM factory_production_orders
                     WHERE tenant_id = $1 AND id = ANY($2) AND company_id = ANY($3)",
                    &[&scope.tenant(), &parsed, &companies],
                )
                .await?;
            Ok(rows.into_iter().map(|row| row.get(0)).collect())
        })
    }

    fn select_many<'a>(
        &'a self,
        client: &'a dyn ReadClient,
        scope: &'a Scope,
        ids: &'a [String],
    ) -> ProofFuture<'a, BTreeSet<String>> {
        self.authorize_many(client, scope, ids)
    }
}

bilibi_records::declare!(
    "factory/production_execution",
    RecordKind::new(ORDER_RECORD_KIND, ORDER_RECORD_KIND, &ORDER_OWNER)
        .singular("production order")
        .searches(&["description", "demand_ref", "sales_order_number"])
        .page("/factory/orders/{id}")
);

pub(crate) const FAULT_RECORD_KIND: &str = "factory_faults";

struct FaultOwner;
static FAULT_OWNER: FaultOwner = FaultOwner;

impl RecordOwner for FaultOwner {
    fn authorize<'a>(
        &'a self,
        client: &'a dyn ProofClient,
        scope: &'a Scope,
        id: &'a str,
    ) -> ProofFuture<'a, Access> {
        Box::pin(async move {
            let Some(id) = id.parse::<i64>().ok().filter(|id| *id > 0) else {
                return Ok(Access::NotFound);
            };
            let row = client
                .query_opt(
                    "SELECT company_id FROM factory_faults WHERE tenant_id = $1 AND id = $2",
                    &[&scope.tenant(), &id],
                )
                .await?;
            let Some(row) = row else {
                return Ok(Access::NotFound);
            };
            let company_id: i64 = row.try_get("company_id")?;
            match bilibi_company::authorize_work_target(client, scope, company_id, FLOOR_VIEW).await
            {
                Ok(_) => Ok(Access::Readable),
                Err(Error::NotFound) => Ok(Access::NotFound),
                Err(Error::Forbidden) => Ok(Access::Forbidden),
                Err(error) => Err(error),
            }
        })
    }

    fn authorize_many<'a>(
        &'a self,
        client: &'a dyn ReadClient,
        scope: &'a Scope,
        ids: &'a [String],
    ) -> ProofFuture<'a, BTreeSet<String>> {
        Box::pin(async move {
            let parsed: Vec<i64> = ids
                .iter()
                .filter_map(|raw| raw.parse::<i64>().ok().filter(|id| *id > 0))
                .collect();
            if parsed.is_empty() {
                return Ok(BTreeSet::new());
            }
            let companies: Vec<i64> = bilibi_company::work_companies(client, scope, &[FLOOR_VIEW])
                .await?
                .into_iter()
                .map(|c| c.id.get())
                .collect();
            if companies.is_empty() {
                return Ok(BTreeSet::new());
            }
            let rows = client
                .query(
                    "SELECT id::text FROM factory_faults
                     WHERE tenant_id = $1 AND id = ANY($2) AND company_id = ANY($3)",
                    &[&scope.tenant(), &parsed, &companies],
                )
                .await?;
            Ok(rows.into_iter().map(|row| row.get(0)).collect())
        })
    }

    fn select_many<'a>(
        &'a self,
        client: &'a dyn ReadClient,
        scope: &'a Scope,
        ids: &'a [String],
    ) -> ProofFuture<'a, BTreeSet<String>> {
        self.authorize_many(client, scope, ids)
    }
}

bilibi_records::declare!(
    "factory/production_execution",
    RecordKind::new(FAULT_RECORD_KIND, FAULT_RECORD_KIND, &FAULT_OWNER)
        .singular("fault")
        .searches(&["resource_code", "description"])
        .page("/factory/faults/{id}")
);

const FAULT_FIELDS: &[Field] = &[
    Field::new("id", "ID", FieldType::Integer),
    Field::new("resource_code", "Resource", FieldType::String),
    Field::new("description", "What is wrong", FieldType::String),
];

static FAULT_GRID: GridContribution = GridContribution {
    tables: &[TableDecl::new(
        FAULT_RECORD_KIND,
        "Faults",
        FLOOR_VIEW,
        Source::tenant(
            "SELECT id, resource_code::text AS resource_code, description::text AS description \
             FROM factory_faults \
             WHERE tenant_id = $1 \
               AND ($2::bigint = 0 OR company_id IN ( \
                 SELECT d.company_id FROM user_desks d \
                 JOIN users u ON u.tenant_id = d.tenant_id AND u.id = d.user_id \
                   AND u.kind = 'staff' AND u.deleted_at IS NULL \
                 WHERE d.tenant_id = $1 AND u.id = $2 \
               ))",
        ),
        "id",
        FAULT_FIELDS,
    )
    .label_field("resource_code")
    .record_types(&[FAULT_RECORD_KIND])],
    record_fields: &[],
    links: &[],
};

bilibi_grid::contribute!(
    "factory/production_execution",
    "factory/production_execution.faults",
    &FAULT_GRID
);

const ORDER_FIELDS: &[Field] = &[
    Field::new("id", "ID", FieldType::Integer),
    Field::new("code", "Order code", FieldType::String),
    Field::new("description", "Description", FieldType::String),
    Field::new("demand_ref", "Demand reference", FieldType::String),
    Field::new("sales_order_number", "Sales order", FieldType::String),
];

static GRID: GridContribution = GridContribution {
    tables: &[TableDecl::new(
        ORDER_RECORD_KIND,
        "Production orders",
        FLOOR_VIEW,
        Source::tenant(
            "SELECT id, code::text AS code, COALESCE(description, '') AS description, \
             COALESCE(demand_ref, '') AS demand_ref, COALESCE(sales_order_number, '') AS sales_order_number \
             FROM factory_production_orders \
             WHERE tenant_id = $1 \
               AND ($2::bigint = 0 OR company_id IN ( \
                 SELECT d.company_id FROM user_desks d \
                 JOIN users u ON u.tenant_id = d.tenant_id AND u.id = d.user_id \
                   AND u.kind = 'staff' AND u.deleted_at IS NULL \
                 WHERE d.tenant_id = $1 AND u.id = $2 \
               ))",
        ),
        "id",
        ORDER_FIELDS,
    )
    .label_field("code")
    .record_types(&[ORDER_RECORD_KIND])],
    record_fields: &[],
    links: &[],
};

bilibi_grid::contribute!(
    "factory/production_execution",
    "factory/production_execution.records",
    &GRID
);
