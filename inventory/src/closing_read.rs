//! Read queries for recorded monthly inventory closing runs, material summary
//! lines and posted `period_adjustment` cost entries.
use crate::{
    access,
    closing::NEEDS_RECALC_SQL,
    ledger_request::invalid,
    valuation::{read_cost_entry, COST_ENTRY_COLUMNS, COST_ENTRY_FROM},
    ClosingLine, ClosingPreviewLine, CurrencyClosingTotal, Error, PeriodClosing,
    PeriodClosingSummary, Unit,
};
use bilibi_tenancy::Scope;
use serde_json::Value;
use tokio_postgres::{GenericClient, Row};

fn summary_sql(where_clause: &str) -> String {
    format!(
        "SELECT
           c.id, c.company_id, c.period_year, c.period_month,
           c.period_start::text AS period_start, c.period_end::text AS period_end,
           c.run_number, c.supersedes_closing_id,
           (SELECT s.id FROM factory_inventory_closings s
            WHERE s.tenant_id=c.tenant_id AND s.company_id=c.company_id AND s.supersedes_closing_id=c.id
            LIMIT 1) AS superseded_by_closing_id,
           (NOT EXISTS(
              SELECT 1 FROM factory_inventory_closings s
              WHERE s.tenant_id=c.tenant_id AND s.company_id=c.company_id AND s.supersedes_closing_id=c.id
            ) AND ({NEEDS_RECALC_SQL})) AS needs_recalculation,
           c.request_id, c.timezone, c.actor_type, c.actor_id, c.note, c.recorded_at,
           (SELECT count(*) FROM factory_inventory_closing_lines l
            WHERE l.company_id=c.company_id AND l.closing_id=c.id) AS line_count,
           (SELECT count(*) FROM factory_inventory_cost_entries a
            WHERE a.company_id=c.company_id AND a.closing_id=c.id) AS adjustment_count,
           COALESCE((
             SELECT jsonb_agg(jsonb_build_object(
               'currency_code', t.currency_code,
               'opening_value', t.opening_value,
               'adjustment_value', t.adjustment_value,
               'closing_value', t.closing_value
             ) ORDER BY t.currency_code)
             FROM (
               SELECT
                 currency_code,
                 sum(opening_value)::numeric(48,12)::text AS opening_value,
                 sum(adjustment_value)::numeric(48,12)::text AS adjustment_value,
                 sum(closing_value)::numeric(48,12)::text AS closing_value
               FROM factory_inventory_closing_lines l
               WHERE l.company_id=c.company_id AND l.closing_id=c.id
               GROUP BY currency_code
             ) t
           ), '[]'::jsonb) AS totals
         FROM factory_inventory_closings c
         WHERE {where_clause}"
    )
}

fn read_summary(row: &Row) -> Result<PeriodClosingSummary, Error> {
    let year: i32 = row.get("period_year");
    let month: i32 = row.get("period_month");
    let totals_json: Value = row.get("totals");
    let totals: Vec<CurrencyClosingTotal> =
        serde_json::from_value(totals_json).map_err(|_| bilibi_database::Error::Invalid)?;
    Ok(PeriodClosingSummary {
        id: row.get("id"),
        company_id: row.get("company_id"),
        period_year: year,
        period_month: month,
        period: format!("{year:04}-{month:02}"),
        period_start: row.get("period_start"),
        period_end: row.get("period_end"),
        run_number: row.get("run_number"),
        supersedes_closing_id: row.get("supersedes_closing_id"),
        superseded_by_closing_id: row.get("superseded_by_closing_id"),
        needs_recalculation: row.get("needs_recalculation"),
        request_id: row.get("request_id"),
        timezone: row.get("timezone"),
        actor_type: row.get("actor_type"),
        actor_id: row.get("actor_id"),
        note: row.get("note"),
        recorded_at: row.get("recorded_at"),
        line_count: row.get("line_count"),
        adjustment_count: row.get("adjustment_count"),
        totals,
    })
}

pub(crate) async fn list(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    company: i64,
    period_year: Option<i32>,
    period_month: Option<i32>,
    requested_limit: Option<i64>,
    page_offset: Option<i64>,
) -> Result<(Vec<PeriodClosingSummary>, u64), Error> {
    let limit = crate::limit(requested_limit)?;
    if let Some(y) = period_year {
        if !(1970..=9999).contains(&y) {
            return Err(invalid("period_year", "must be between 1970 and 9999"));
        }
    }
    if let Some(m) = period_month {
        if !(1..=12).contains(&m) {
            return Err(invalid("period_month", "must be between 1 and 12"));
        }
    }
    access::valuation(client, scope, company).await?;
    let predicate = "c.tenant_id=$1 AND c.company_id=$2
        AND ($3::integer IS NULL OR c.period_year=$3)
        AND ($4::integer IS NULL OR c.period_month=$4)";
    let tenant = scope.tenant();
    let total: i64 = if page_offset.is_some() {
        client
            .query_one(
                &format!("SELECT count(*) FROM factory_inventory_closings c WHERE {predicate}"),
                &[&tenant, &company, &period_year, &period_month],
            )
            .await?
            .get(0)
    } else {
        0
    };
    let offset = page_offset
        .unwrap_or(0)
        .min(total.saturating_sub(1).max(0) / limit * limit);
    let sql = format!(
        "{} ORDER BY c.period_year DESC, c.period_month DESC, c.run_number DESC LIMIT $5 OFFSET $6",
        summary_sql(predicate)
    );
    let rows = client
        .query(
            &sql,
            &[
                &tenant,
                &company,
                &period_year,
                &period_month,
                &limit,
                &offset,
            ],
        )
        .await?;
    Ok((
        rows.iter().map(read_summary).collect::<Result<_, _>>()?,
        total as u64,
    ))
}

/// `(closing_id, currency_code, closing_value)` of every line of these runs.
pub(crate) async fn line_values(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    company: i64,
    closing_ids: &[i64],
) -> Result<Vec<(i64, String, String)>, Error> {
    access::valuation(client, scope, company).await?;
    let rows = client
        .query(
            "SELECT closing_id, currency_code::text, closing_value::numeric(48,12)::text
             FROM factory_inventory_closing_lines
             WHERE tenant_id=$1 AND company_id=$2 AND closing_id=ANY($3)",
            &[&scope.tenant(), &company, &closing_ids],
        )
        .await?;
    Ok(rows
        .iter()
        .map(|row| (row.get(0), row.get(1), row.get(2)))
        .collect())
}

pub(crate) async fn default_period(
    client: &(impl GenericClient + Sync),
    tenant: i64,
    company: i64,
    timezone: &str,
) -> Result<(String, String), Error> {
    let row = client.query_one(
        &format!("WITH current_runs AS (
            SELECT DISTINCT ON (period_start) c.*
            FROM factory_inventory_closings c
            WHERE tenant_id=$1 AND company_id=$2
            ORDER BY period_start, run_number DESC
         ), bounds AS (
            SELECT min((t.effective_at AT TIME ZONE $3)::date) AS first_date,
                   max((t.effective_at AT TIME ZONE $3)::date) AS last_date,
                   date_trunc('month', clock_timestamp() AT TIME ZONE $3)::date - 1 AS latest_completed
            FROM factory_inventory_transactions t WHERE tenant_id=$1 AND company_id=$2
         ), latest AS (
            SELECT max(period_end) AS period_end, max(period_start) AS period_start FROM current_runs
         )
         SELECT to_char(COALESCE(
            (SELECT min(period_start) FROM current_runs c WHERE {NEEDS_RECALC_SQL}),
            CASE WHEN latest.period_end + 1 <= bounds.last_date
                      AND latest.period_end + 1 <= bounds.latest_completed
                 THEN latest.period_end + 1 ELSE latest.period_start END,
            LEAST(bounds.first_date, bounds.latest_completed),
            bounds.latest_completed
         ), 'YYYY-MM'), to_char(bounds.latest_completed, 'YYYY-MM')
         FROM bounds CROSS JOIN latest"),
        &[&tenant, &company, &timezone],
    ).await?;
    Ok((row.get(0), row.get(1)))
}

pub(crate) async fn get(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    company: i64,
    closing_id: i64,
) -> Result<PeriodClosing, Error> {
    access::valuation(client, scope, company).await?;
    get_authorized(client, scope.tenant(), company, closing_id).await
}

pub(crate) async fn get_authorized(
    client: &(impl GenericClient + Sync),
    tenant: i64,
    company: i64,
    closing_id: i64,
) -> Result<PeriodClosing, Error> {
    let sql = summary_sql("c.tenant_id=$1 AND c.company_id=$2 AND c.id=$3");
    let row = client
        .query_opt(&sql, &[&tenant, &company, &closing_id])
        .await?
        .ok_or(Error::ClosingNotFound)?;
    let summary = read_summary(&row)?;
    let line_rows = client
        .query(
            "SELECT
               l.id, l.closing_id, m.item_id, i.sku, l.material_title AS title,
               u.id AS unit_id, u.code AS unit_code, l.native_unit_name AS unit_name, l.native_unit_retired AS unit_retired,
               l.currency_code,
               l.opening_quantity::numeric(36,12)::text AS opening_quantity,
               l.opening_value::numeric(48,12)::text AS opening_value,
               l.receipt_quantity::numeric(36,12)::text AS receipt_quantity,
               l.receipt_value::numeric(48,12)::text AS receipt_value,
               l.output_quantity::numeric(36,12)::text AS output_quantity,
               l.output_value::numeric(48,12)::text AS output_value,
               (l.receipt_value + l.output_value)::numeric(48,12)::text AS inflow_value,
               l.issue_quantity::numeric(36,12)::text AS issue_quantity,
               l.issue_value::numeric(48,12)::text AS issue_value,
               l.prior_booked_value::numeric(48,12)::text AS prior_booked_value,
               l.adjustment_value::numeric(48,12)::text AS adjustment_value,
               l.closing_quantity::numeric(36,12)::text AS closing_quantity,
               l.closing_value::numeric(48,12)::text AS closing_value,
               l.closing_unit_cost::numeric(36,12)::text AS closing_unit_cost
             FROM factory_inventory_closing_lines l
             JOIN factory_inventory_materials m ON m.company_id=l.company_id AND m.id=l.material_id
             JOIN commerce_inventory_items i ON i.company_id=m.company_id AND i.id=m.item_id
             JOIN factory_inventory_units u ON u.company_id=l.company_id AND u.id=l.native_unit_id
             WHERE l.tenant_id=$1 AND l.company_id=$2 AND l.closing_id=$3
             ORDER BY i.sku",
            &[&tenant, &company, &closing_id],
        )
        .await?;
    let lines = line_rows
        .iter()
        .map(|r| ClosingLine {
            id: r.get("id"),
            closing_id: r.get("closing_id"),
            line: ClosingPreviewLine {
                item_id: r.get("item_id"),
                sku: r.get("sku"),
                title: r.get("title"),
                native_unit: Unit {
                    id: r.get("unit_id"),
                    company_id: company,
                    code: r.get("unit_code"),
                    name: r.get("unit_name"),
                    retired: r.get("unit_retired"),
                },
                currency_code: r.get("currency_code"),
                opening_quantity: r.get("opening_quantity"),
                opening_value: r.get("opening_value"),
                receipt_quantity: r.get("receipt_quantity"),
                receipt_value: r.get("receipt_value"),
                output_quantity: r.get("output_quantity"),
                output_value: r.get("output_value"),
                inflow_value: r.get("inflow_value"),
                issue_quantity: r.get("issue_quantity"),
                issue_value: r.get("issue_value"),
                prior_booked_value: r.get("prior_booked_value"),
                adjustment_value: r.get("adjustment_value"),
                closing_quantity: r.get("closing_quantity"),
                closing_value: r.get("closing_value"),
                closing_unit_cost: r.get("closing_unit_cost"),
            },
        })
        .collect();

    let adj_rows = client
        .query(
            &format!(
                "SELECT {COST_ENTRY_COLUMNS}, (COALESCE(c.effective_at, t.effective_at) AT TIME ZONE $4)::date::text AS effective_date FROM {COST_ENTRY_FROM}
                 WHERE c.tenant_id=$1 AND c.company_id=$2 AND c.closing_id=$3
                 ORDER BY effective_date, c.transaction_id, c.id"
            ),
            &[&tenant, &company, &closing_id, &summary.timezone],
        )
        .await?;
    let adjustments = adj_rows
        .iter()
        .map(read_cost_entry)
        .collect::<Result<Vec<_>, _>>()?;
    Ok(PeriodClosing {
        summary,
        lines,
        adjustments,
    })
}
