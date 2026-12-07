//! Reviewed monthly inventory closing and Weighted Average Date (WACD)
//! recalculation: dry-run previews, append-only `period_adjustment` cost
//! postings, immutable closing snapshots and sequential period guards.
use crate::{
    access, closing_read, ledger_request::invalid, revaluation, settings, ClosePeriodRequest,
    ClosingPreview, ClosingPreviewLine, CurrencyClosingTotal, Error, Inventory, PeriodClosing,
    PeriodClosingSummary, PlannedCostAdjustment, Unit,
};
use bilibi_database::{Change, Db, MutationTransaction};
use bilibi_settings::Settings;
use bilibi_tenancy::Scope;
use serde_json::{json, Value};
use tokio_postgres::GenericClient;

fn validate_period(year: i32, month: i32) -> Result<(), Error> {
    if !(1970..=9999).contains(&year) {
        return Err(invalid("period_year", "must be between 1970 and 9999"));
    }
    if !(1..=12).contains(&month) {
        return Err(invalid("period_month", "must be between 1 and 12"));
    }
    Ok(())
}

fn validate_request(request: &ClosePeriodRequest) -> Result<ClosePeriodRequest, Error> {
    let mut r = request.clone();
    if r.request_id.trim().is_empty() {
        return Err(invalid("request_id", "can't be blank"));
    }
    if r.request_id.chars().count() > 255 {
        return Err(invalid("request_id", "should be at most 255 character(s)"));
    }
    validate_period(r.period_year, r.period_month)?;
    if r.preview_digest.len() != 64
        || !r
            .preview_digest
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err(invalid(
            "preview_digest",
            "must be a 64-character lowercase SHA-256 digest",
        ));
    }
    r.note = r
        .note
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    if r.note.as_ref().is_some_and(|s| s.chars().count() > 10_000) {
        return Err(invalid("note", "should be at most 10000 character(s)"));
    }
    Ok(r)
}

pub(crate) const NEEDS_RECALC_SQL: &str = "
 EXISTS(
   SELECT 1 FROM factory_inventory_cost_entries cb
   JOIN factory_inventory_transactions t ON t.company_id=cb.company_id AND t.id=cb.transaction_id
   WHERE cb.tenant_id = c.tenant_id AND cb.company_id = c.company_id
     AND cb.entry_kind = 'cost_basis'
     AND (t.effective_at AT TIME ZONE c.timezone)::date <= c.period_end
     AND cb.recorded_at > c.recorded_at
 )
 OR EXISTS(
   SELECT 1 FROM factory_inventory_closings earlier
   WHERE earlier.tenant_id = c.tenant_id AND earlier.company_id = c.company_id
     AND (earlier.period_year, earlier.period_month) < (c.period_year, c.period_month)
     AND earlier.recorded_at > c.recorded_at
 )
";

struct RawPreviewLine {
    material_id: i64,
    line: ClosingPreviewLine,
}

pub(crate) async fn ensure_materials_current(
    client: &(impl GenericClient + Sync),
    tenant: i64,
    company: i64,
    materials: &[i64],
) -> Result<(), Error> {
    if let Some(period) = pending_material_closings(
        client,
        tenant,
        company,
        Some(materials),
        PendingPeriods::All,
    )
    .await?
    .into_iter()
    .map(|(_, period)| period)
    .min()
    {
        return Err(Error::PostingNeedsRecalculation(period));
    }
    Ok(())
}

pub(crate) enum PendingPeriods<'a> {
    All,
    Only(&'a str),
    Except(&'a str),
}

pub(crate) async fn pending_material_closings(
    client: &(impl GenericClient + Sync),
    tenant: i64,
    company: i64,
    materials: Option<&[i64]>,
    periods: PendingPeriods<'_>,
) -> Result<Vec<(i64, String)>, bilibi_database::Error> {
    if materials.is_some_and(<[i64]>::is_empty) {
        return Ok(Vec::new());
    }
    let (period_end, include_period) = match periods {
        PendingPeriods::All => (None, false),
        PendingPeriods::Only(end) => (Some(end), true),
        PendingPeriods::Except(end) => (Some(end), false),
    };
    let downstream = revaluation::DOWNSTREAM_TRANSFORM_JOINS;
    Ok(client
        .query(
            &format!(
                "WITH RECURSIVE affected(material_id, from_date, timezone, period_start) AS (
                SELECT e.material_id, (t.effective_at AT TIME ZONE c.timezone)::date,
                       c.timezone::text, c.period_start
                FROM factory_inventory_closings c
                JOIN factory_inventory_cost_entries cb ON cb.tenant_id=c.tenant_id
                  AND cb.company_id=c.company_id AND cb.entry_kind='cost_basis'
                  AND cb.recorded_at > c.recorded_at
                JOIN factory_inventory_transactions t ON t.company_id=cb.company_id
                  AND t.id=cb.transaction_id
                JOIN factory_inventory_transaction_entries e ON e.company_id=t.company_id
                  AND e.transaction_id=t.id AND e.role='stock' AND e.native_quantity > 0
                  AND (t.kind='transform' OR e.id=cb.transaction_entry_id)
                WHERE c.tenant_id=$1 AND c.company_id=$2
                  AND ($4::text IS NULL OR (c.period_end = $4::text::date) = $5::boolean)
                  AND (t.effective_at AT TIME ZONE c.timezone)::date <= c.period_end
                  AND NOT EXISTS (
                      SELECT 1 FROM factory_inventory_closings next
                      WHERE next.company_id=c.company_id AND next.supersedes_closing_id=c.id
                  )
                UNION
                SELECT out_e.material_id, a.from_date, a.timezone, a.period_start
                FROM affected a
                {downstream}
             )
             SELECT material_id, to_char(min(period_start), 'YYYY-MM') FROM affected
             WHERE $3::bigint[] IS NULL OR material_id=ANY($3)
             GROUP BY material_id"
            ),
            &[&tenant, &company, &materials, &period_end, &include_period],
        )
        .await?
        .into_iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect())
}

async fn check_period_sequence(
    client: &(impl GenericClient + Sync),
    tenant: i64,
    company: i64,
    year: i32,
    month: i32,
    period_start: &str,
    timezone: &str,
) -> Result<(), Error> {
    if let Some(open) = client
        .query_opt(
            "WITH months AS (
               SELECT DISTINCT
                 EXTRACT(YEAR FROM (t.effective_at AT TIME ZONE $4)::date)::integer AS yr,
                 EXTRACT(MONTH FROM (t.effective_at AT TIME ZONE $4)::date)::integer AS mo
               FROM factory_inventory_transactions t
               JOIN factory_inventory_transaction_entries e ON e.company_id=t.company_id AND e.transaction_id=t.id
               WHERE t.tenant_id=$1 AND t.company_id=$2 AND e.role='stock'
                 AND (t.effective_at AT TIME ZONE $4)::date < $3::text::date
               UNION
               SELECT DISTINCT
                 EXTRACT(YEAR FROM (c.effective_at AT TIME ZONE $4)::date)::integer AS yr,
                 EXTRACT(MONTH FROM (c.effective_at AT TIME ZONE $4)::date)::integer AS mo
               FROM factory_inventory_cost_entries c
               WHERE c.tenant_id=$1 AND c.company_id=$2 AND c.entry_kind='landed_cost'
                 AND (c.effective_at AT TIME ZONE $4)::date < $3::text::date
             )
             SELECT m.yr, m.mo
             FROM months m
             WHERE NOT EXISTS(
               SELECT 1 FROM factory_inventory_closings c
               WHERE c.tenant_id=$1 AND c.company_id=$2 AND c.period_year=m.yr AND c.period_month=m.mo
             )
             ORDER BY m.yr, m.mo
             LIMIT 1",
            &[&tenant, &company, &period_start, &timezone],
        )
        .await?
    {
        let (yr, mo): (i32, i32) = (open.get(0), open.get(1));
        return Err(Error::PriorPeriodOpen(format!("{yr:04}-{mo:02}")));
    }

    let stale_sql = format!(
        "WITH latest AS (
           SELECT DISTINCT ON (period_year, period_month)
             id, tenant_id, company_id, period_year, period_month, period_end, timezone, recorded_at
           FROM factory_inventory_closings
           WHERE tenant_id=$1 AND company_id=$2
             AND (period_year, period_month) < ($3::integer, $4::integer)
           ORDER BY period_year, period_month, run_number DESC
         )
         SELECT c.period_year, c.period_month
         FROM latest c
         WHERE {NEEDS_RECALC_SQL}
         ORDER BY c.period_year, c.period_month
         LIMIT 1"
    );
    if let Some(stale) = client
        .query_opt(&stale_sql, &[&tenant, &company, &year, &month])
        .await?
    {
        let (yr, mo): (i32, i32) = (stale.get(0), stale.get(1));
        return Err(Error::PriorPeriodNeedsRecalculation(format!(
            "{yr:04}-{mo:02}"
        )));
    }
    Ok(())
}

async fn calculate(
    client: &(impl GenericClient + Sync),
    settings: &Settings,
    scope: &Scope,
    company: i64,
    year: i32,
    month: i32,
) -> Result<
    (
        ClosingPreview,
        Vec<RawPreviewLine>,
        Vec<revaluation::ReplayAdjustment>,
    ),
    Error,
> {
    validate_period(year, month)?;
    let tenant = scope.tenant();
    let timezone = settings::valuation_timezone(client, settings, scope, company).await?;
    let bounds = client
        .query_one(
            "SELECT
               make_date($1,$2,1)::text AS p_start,
               (make_date($1,$2,1) + interval '1 month - 1 day')::date::text AS p_end,
               (make_date($1,$2,1) + interval '1 month - 1 day')::date >= (clock_timestamp() AT TIME ZONE $3)::date AS not_ended",
            &[&year, &month, &timezone],
        )
        .await?;
    let not_ended: bool = bounds.get("not_ended");
    if not_ended {
        return Err(Error::FuturePeriod(format!("{year:04}-{month:02}")));
    }
    let period_start: String = bounds.get("p_start");
    let period_end: String = bounds.get("p_end");
    check_period_sequence(
        client,
        tenant,
        company,
        year,
        month,
        &period_start,
        &timezone,
    )
    .await?;

    let latest_sql = format!(
        "SELECT c.id, c.run_number, ({NEEDS_RECALC_SQL}) AS needs_recalc
         FROM factory_inventory_closings c
         WHERE c.tenant_id=$1 AND c.company_id=$2 AND c.period_year=$3 AND c.period_month=$4
         ORDER BY c.run_number DESC
         LIMIT 1"
    );
    let latest = client
        .query_opt(&latest_sql, &[&tenant, &company, &year, &month])
        .await?;
    let (supersedes_closing_id, next_run_number, needs_recalculation) = match latest {
        None => (None, 1, false),
        Some(row) => (
            Some(row.get::<_, i64>("id")),
            row.get::<_, i32>("run_number") + 1,
            row.get::<_, bool>("needs_recalc"),
        ),
    };

    let calculated: Value = client
        .query_one(
            "SELECT factory_inventory_calculate_period_wacd($1, $2, $3::text::date, $4::text::date, $5)",
            &[&tenant, &company, &period_start, &period_end, &timezone],
        )
        .await?
        .get(0);

    let str_of = |v: &Value, k: &str| v[k].as_str().unwrap_or("0").to_owned();
    let i64_of = |v: &Value, k: &str| v[k].as_i64().unwrap_or_default();

    let mut raw_lines = Vec::new();
    if let Some(items) = calculated["lines"].as_array() {
        for item in items {
            let line = ClosingPreviewLine {
                item_id: i64_of(item, "item_id"),
                sku: str_of(item, "sku"),
                title: str_of(item, "title"),
                native_unit: Unit {
                    id: i64_of(item, "native_unit_id"),
                    company_id: company,
                    code: str_of(item, "unit_code"),
                    name: str_of(item, "unit_name"),
                    retired: item["unit_retired"].as_bool().unwrap_or(false),
                },
                currency_code: str_of(item, "currency_code"),
                opening_quantity: str_of(item, "opening_quantity"),
                opening_value: str_of(item, "opening_value"),
                receipt_quantity: str_of(item, "receipt_quantity"),
                receipt_value: str_of(item, "receipt_value"),
                output_quantity: str_of(item, "output_quantity"),
                output_value: str_of(item, "output_value"),
                inflow_value: str_of(item, "inflow_value"),
                issue_quantity: str_of(item, "issue_quantity"),
                issue_value: str_of(item, "issue_value"),
                prior_booked_value: str_of(item, "prior_booked_value"),
                adjustment_value: str_of(item, "adjustment_value"),
                closing_quantity: str_of(item, "closing_quantity"),
                closing_value: str_of(item, "closing_value"),
                closing_unit_cost: str_of(item, "closing_unit_cost"),
            };
            raw_lines.push(RawPreviewLine {
                material_id: i64_of(item, "material_id"),
                line,
            });
        }
    }

    let adjustments: Vec<PlannedCostAdjustment> =
        serde_json::from_value(calculated["adjustments"].clone())
            .map_err(|_| bilibi_database::Error::Invalid)?;
    let totals: Vec<CurrencyClosingTotal> = serde_json::from_value(calculated["totals"].clone())
        .map_err(|_| bilibi_database::Error::Invalid)?;
    let already_current =
        supersedes_closing_id.is_some() && !needs_recalculation && adjustments.is_empty();
    let needs_recalc_flag =
        needs_recalculation || (supersedes_closing_id.is_some() && !adjustments.is_empty());
    let open_revaluations = if already_current {
        Vec::new()
    } else {
        let has_closing = supersedes_closing_id.is_some()
            || client
                .query_one(
                    "SELECT EXISTS(SELECT 1 FROM factory_inventory_closings WHERE tenant_id=$1 AND company_id=$2)",
                    &[&tenant, &company],
                )
                .await?
                .get::<_, bool>(0);
        let mut seeds: Vec<i64> = if supersedes_closing_id.is_some() {
            pending_material_closings(
                client,
                tenant,
                company,
                None,
                PendingPeriods::Only(&period_end),
            )
            .await?
            .into_iter()
            .map(|(material, _)| material)
            .collect()
        } else {
            Vec::new()
        };
        seeds.extend(
            calculated["adjustments"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|a| a["material_id"].as_i64()),
        );
        revaluation::plan_open_wacd(
            client,
            (tenant, company),
            &timezone,
            Some(&period_end),
            has_closing.then_some(seeds.as_slice()),
            &calculated["adjustments"],
        )
        .await?
    };
    let preview_digest: String = client
        .query_one(
            "SELECT encode(sha256(convert_to($1::jsonb::text,'UTF8')),'hex')",
            &[&json!({
                "company_id": company,
                "period_year": year,
                "period_month": month,
                "period_start": period_start,
                "period_end": period_end,
                "timezone": timezone,
                "next_run_number": next_run_number,
                "supersedes_closing_id": supersedes_closing_id,
                "needs_recalculation": needs_recalc_flag,
                "already_current": already_current,
                "totals": totals,
                "lines": calculated["lines"],
                "adjustments": calculated["adjustments"],
                "open_revaluations": open_revaluations,
            })],
        )
        .await?
        .get(0);
    let lines = raw_lines.iter().map(|r| r.line.clone()).collect();
    Ok((
        ClosingPreview {
            company_id: company,
            period_year: year,
            period_month: month,
            period: format!("{year:04}-{month:02}"),
            period_start,
            period_end,
            timezone,
            preview_digest,
            next_run_number,
            supersedes_closing_id,
            needs_recalculation: needs_recalc_flag,
            already_current,
            totals,
            lines,
            adjustments,
            open_revaluations: open_revaluations
                .iter()
                .map(|row| row.adjustment.clone())
                .collect(),
        },
        raw_lines,
        open_revaluations,
    ))
}

pub(crate) async fn preview(
    client: &(impl GenericClient + Sync),
    settings: &Settings,
    scope: &Scope,
    company: i64,
    year: i32,
    month: i32,
) -> Result<ClosingPreview, Error> {
    access::readable(client, scope, company).await?;
    Ok(calculate(client, settings, scope, company, year, month)
        .await?
        .0)
}

pub(crate) async fn close_on(
    tx: &mut MutationTransaction<'_>,
    settings: &Settings,
    events: &bilibi_events::Events,
    scope: &Scope,
    company: i64,
    request: &ClosePeriodRequest,
) -> Result<(PeriodClosing, Vec<PlannedCostAdjustment>), Error> {
    access::writable(tx.sql(), scope, company).await?;
    let request = validate_request(request)?;
    let tenant = scope.tenant();
    let actor = scope.actor().user();
    let fingerprint: String = tx
        .sql()
        .query_one(
            "SELECT encode(sha256(convert_to($1::jsonb::text,'UTF8')),'hex')",
            &[&json!({"kind":"close_period","actor_id":actor,"request":request})],
        )
        .await?
        .get(0);
    if let Some(existing) = tx
        .sql()
        .query_opt(
            "SELECT id, request_fingerprint FROM factory_inventory_closings WHERE tenant_id=$1 AND company_id=$2 AND request_id=$3",
            &[&tenant, &company, &request.request_id],
        )
        .await?
    {
        if existing.get::<_, String>("request_fingerprint") != fingerprint {
            return Err(Error::RequestIdConflict);
        }
        return Ok((closing_read::get_authorized(tx.sql(), tenant, company, existing.get("id")).await?, Vec::new()));
    }

    crate::revaluation::lock_all_materials(tx.sql(), tenant, company).await?;

    let (preview, raw_lines, open_revaluations) = calculate(
        tx.sql(),
        settings,
        scope,
        company,
        request.period_year,
        request.period_month,
    )
    .await?;
    if preview.preview_digest != request.preview_digest {
        return Err(Error::ClosingPreviewChanged);
    }
    if preview.already_current {
        return Err(Error::PeriodAlreadyClosed(preview.period));
    }
    if preview.next_run_number > 1 && request.note.is_none() {
        return Err(invalid(
            "note",
            "is required when recalculating a closed period",
        ));
    }

    let adjust_materials: std::collections::BTreeMap<i64, i64> = tx
        .sql()
        .query(
            "SELECT id, material_id FROM factory_inventory_transaction_entries WHERE tenant_id=$1 AND company_id=$2 AND id=ANY($3)",
            &[
                &tenant,
                &company,
                &preview
                    .adjustments
                    .iter()
                    .map(|a| a.transaction_entry_id)
                    .collect::<Vec<_>>(),
            ],
        )
        .await?
        .iter()
        .map(|r| (r.get(0), r.get(1)))
        .collect();

    let reviewed_open = preview.open_revaluations;
    let emit_timezone = preview.timezone.clone();
    let evidence = format!(
        "Period closing {} run {}",
        preview.period, preview.next_run_number
    );
    let (closing_id, cost_entry_ids) = tx
        .mutate(move |sql| {
            Box::pin(async move {
                let row = sql
                    .query_one(
                        "INSERT INTO factory_inventory_closings(tenant_id,company_id,period_year,period_month,period_start,period_end,run_number,supersedes_closing_id,request_id,request_fingerprint,timezone,actor_type,actor_id,note,recorded_at) VALUES($1,$2,$3,$4,$5::text::date,$6::text::date,$7,$8,$9,$10,$11,'user',$12,$13,clock_timestamp()) RETURNING id,to_jsonb(factory_inventory_closings) AS saved",
                        &[
                            &tenant,
                            &company,
                            &preview.period_year,
                            &preview.period_month,
                            &preview.period_start,
                            &preview.period_end,
                            &preview.next_run_number,
                            &preview.supersedes_closing_id,
                            &request.request_id,
                            &fingerprint,
                            &preview.timezone,
                            &actor,
                            &request.note,
                        ],
                    )
                    .await?;
                let id: i64 = row.get("id");
                let mut changes = vec![Change {
                    kind: "factory_inventory_closings".into(),
                    id,
                    old: json!({}),
                    new: row.get("saved"),
                }];
                for raw in &raw_lines {
                    let l = &raw.line;
                    let saved = sql
                        .query_one(
                            "INSERT INTO factory_inventory_closing_lines(tenant_id,company_id,closing_id,material_id,native_unit_id,currency_code,material_title,native_unit_name,native_unit_retired,opening_quantity,opening_value,receipt_quantity,receipt_value,output_quantity,output_value,issue_quantity,issue_value,prior_booked_value,adjustment_value,closing_quantity,closing_value,closing_unit_cost) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10::text::numeric,$11::text::numeric,$12::text::numeric,$13::text::numeric,$14::text::numeric,$15::text::numeric,$16::text::numeric,$17::text::numeric,$18::text::numeric,$19::text::numeric,$20::text::numeric,$21::text::numeric,$22::text::numeric) RETURNING id,to_jsonb(factory_inventory_closing_lines) AS saved",
                            &[
                                &tenant,
                                &company,
                                &id,
                                &raw.material_id,
                                &l.native_unit.id,
                                &l.currency_code,
                                &l.title,
                                &l.native_unit.name,
                                &l.native_unit.retired,
                                &l.opening_quantity,
                                &l.opening_value,
                                &l.receipt_quantity,
                                &l.receipt_value,
                                &l.output_quantity,
                                &l.output_value,
                                &l.issue_quantity,
                                &l.issue_value,
                                &l.prior_booked_value,
                                &l.adjustment_value,
                                &l.closing_quantity,
                                &l.closing_value,
                                &l.closing_unit_cost,
                            ],
                        )
                        .await?;
                    changes.push(Change {
                        kind: "factory_inventory_closing_lines".into(),
                        id: saved.get("id"),
                        old: json!({}),
                        new: saved.get("saved"),
                    });
                }
                let mut cost_entry_ids = Vec::with_capacity(preview.adjustments.len() + open_revaluations.len());
                for adj in &preview.adjustments {
                    let material_id = adjust_materials[&adj.transaction_entry_id];
                    let saved = sql
                        .query_one(
                            "INSERT INTO factory_inventory_cost_entries(tenant_id,company_id,transaction_id,transaction_entry_id,closing_id,material_id,location_id,native_unit_id,currency_code,entry_kind,cost_source,native_quantity,unit_cost,extended_cost,request_id,request_fingerprint,actor_type,actor_id,evidence,reason,recorded_at) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,'period_adjustment','period_recalculation',0,$10::text::numeric,$11::text::numeric,NULL,NULL,'user',$12,$13,$14,clock_timestamp()) RETURNING id,to_jsonb(factory_inventory_cost_entries) AS saved",
                            &[
                                &tenant,
                                &company,
                                &adj.transaction_id,
                                &adj.transaction_entry_id,
                                &id,
                                &material_id,
                                &adj.location_id,
                                &adj.native_unit_id,
                                &adj.currency_code,
                                &adj.recalculated_unit_cost,
                                &adj.adjustment_extended_cost,
                                &actor,
                                &evidence,
                                &request.note,
                            ],
                        )
                        .await?;
                    let cost_id: i64 = saved.get("id");
                    cost_entry_ids.push(cost_id);
                    changes.push(Change {
                        kind: "factory_inventory_cost_entries".into(),
                        id: cost_id,
                        old: json!({}),
                        new: saved.get("saved"),
                    });
                }
                let rev_ids = revaluation::append_open_revaluations(
                    sql, (tenant, company, actor), &evidence, request.note.as_deref(), &open_revaluations, &mut changes,
                ).await?;
                cost_entry_ids.extend(rev_ids);
                Ok(((id, cost_entry_ids), changes))
            })
        })
        .await?;
    crate::accounting_events::emit_for_cost_entries(
        tx,
        events,
        tenant,
        company,
        &emit_timezone,
        &cost_entry_ids,
    )
    .await?;

    Ok((
        closing_read::get_authorized(tx.sql(), tenant, company, closing_id).await?,
        reviewed_open,
    ))
}

impl Inventory {
    /// Computes the deterministic WACD closing and recalculation preview for a
    /// calendar month without writing any records.
    pub async fn preview_period_closing(
        &self,
        db: &Db,
        scope: &Scope,
        company_id: i64,
        period_year: i32,
        period_month: i32,
    ) -> Result<ClosingPreview, Error> {
        let client = db.get().await.map_err(bilibi_database::Error::from)?;
        self.preview_period_closing_on(&**client, scope, company_id, period_year, period_month)
            .await
    }

    pub async fn preview_period_closing_on(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        company_id: i64,
        period_year: i32,
        period_month: i32,
    ) -> Result<ClosingPreview, Error> {
        preview(
            client,
            &self.settings,
            scope,
            company_id,
            period_year,
            period_month,
        )
        .await
    }

    /// Closes or recalculates one calendar month, posting append-only
    /// `period_adjustment` cost entries and recording an immutable closing run.
    pub async fn close_period(
        &self,
        db: &mut Db,
        scope: &Scope,
        company_id: i64,
        request: &ClosePeriodRequest,
    ) -> Result<PeriodClosing, Error> {
        let client = db.get_mut().await.map_err(bilibi_database::Error::from)?;
        let mut tx = self
            .mutations
            .begin(
                client,
                scope.mutation_context("factory.inventory.close_period"),
            )
            .await?;
        match self
            .close_period_on(&mut tx, scope, company_id, request)
            .await
        {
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

    /// [`Inventory::close_period`] on the caller's open transaction.
    pub async fn close_period_on(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        company_id: i64,
        request: &ClosePeriodRequest,
    ) -> Result<PeriodClosing, Error> {
        Ok(
            close_on(tx, &self.settings, &self.events, scope, company_id, request)
                .await?
                .0,
        )
    }

    /// Lists recorded monthly inventory closing runs, newest period and run
    /// first, optionally filtered to one `(year, month)`.
    pub async fn list_period_closings(
        &self,
        db: &Db,
        scope: &Scope,
        company_id: i64,
        period_year: Option<i32>,
        period_month: Option<i32>,
        limit: Option<i64>,
    ) -> Result<Vec<PeriodClosingSummary>, Error> {
        let client = db.get().await.map_err(bilibi_database::Error::from)?;
        self.list_period_closings_on(
            &**client,
            scope,
            company_id,
            period_year,
            period_month,
            limit,
        )
        .await
    }

    pub(crate) async fn list_period_closings_page_on(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        company: i64,
        limit: i64,
        offset: i64,
    ) -> Result<(Vec<PeriodClosingSummary>, u64), Error> {
        closing_read::list(
            client,
            scope,
            company,
            None,
            None,
            Some(limit),
            Some(offset),
        )
        .await
    }

    pub(crate) async fn default_closing_period_on(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        company: i64,
    ) -> Result<(String, String), Error> {
        access::readable(client, scope, company).await?;
        let timezone = settings::valuation_timezone(client, &self.settings, scope, company).await?;
        closing_read::default_period(client, scope.tenant(), company, &timezone).await
    }

    pub async fn list_period_closings_on(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        company_id: i64,
        period_year: Option<i32>,
        period_month: Option<i32>,
        limit: Option<i64>,
    ) -> Result<Vec<PeriodClosingSummary>, Error> {
        Ok(closing_read::list(
            client,
            scope,
            company_id,
            period_year,
            period_month,
            limit,
            None,
        )
        .await?
        .0)
    }

    /// Reads one immutable monthly closing run with its material summary lines
    /// and posted `period_adjustment` cost entries.
    pub async fn get_period_closing(
        &self,
        db: &Db,
        scope: &Scope,
        company_id: i64,
        closing_id: i64,
    ) -> Result<PeriodClosing, Error> {
        let client = db.get().await.map_err(bilibi_database::Error::from)?;
        self.get_period_closing_on(&**client, scope, company_id, closing_id)
            .await
    }

    pub async fn get_period_closing_on(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        company_id: i64,
        closing_id: i64,
    ) -> Result<PeriodClosing, Error> {
        closing_read::get(client, scope, company_id, closing_id).await
    }
}
