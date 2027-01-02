//! Proves migration 022 changed no figure. On a ledger another walkthrough
//! built, it replays every company with migration 021's function and with 022's
//! and exits non-zero unless every answer is the same text. It does so as
//! posted; after spreading the movements over earlier days, because a
//! walkthrough posts in one day and the maps 022 split are per day; and after
//! revising every inflow cost, so that adjustments appear. Nothing is kept: all
//! of it runs in one transaction that is rolled back, which is also the only
//! way the append-only ledger can be rearranged (a superuser's connection).
//!
//! `REPLAY_REQUIRE` names what the ledger must hold for the run to count:
//! any of `correction`, `transform`, `follows_draws`, `landed_cost`.

type Error = Box<dyn std::error::Error>;

const BEFORE: &str = include_str!("../../../inventory/migrations/021-returns-follow-draws.sql");
const AFTER: &str = include_str!("../../../inventory/migrations/022-replay-day-maps.sql");

/// The replay function of one migration file, as a temporary function.
fn temporary(migration: &str, name: &str) -> Result<String, Error> {
    const HEAD: &str = "CREATE OR REPLACE FUNCTION factory_inventory_calculate_period_wacd(";
    let (_, body) = migration
        .split_once(HEAD)
        .ok_or("a migration no longer holds the replay function")?;
    Ok(format!("CREATE FUNCTION pg_temp.{name}({body}"))
}

/// Replays every case with both functions. A case is a company, a valuation
/// timezone, the currencies' decimals (2, 0 or unknown) and a date range: each
/// month, the whole ledger, and the later months given the earlier months'
/// adjustments, as the open-period plan is.
const COMPARE: &str = r#"
CREATE FUNCTION pg_temp.compare(p_pass text) RETURNS void LANGUAGE plpgsql AS $$
DECLARE
 c record; r record; z text; p jsonb; v_old text; v_new text; v_prior jsonb;
BEGIN
 FOR c IN
  SELECT t.tenant_id, t.company_id, min(t.effective_at)::date - 1 AS first, max(t.effective_at)::date + 1 AS last,
         (SELECT jsonb_object_agg(DISTINCT i.currency_code, 2) FROM commerce_inventory_items i
          WHERE i.company_id = t.company_id) AS cents
  FROM factory_inventory_transactions t
  GROUP BY t.tenant_id, t.company_id
 LOOP
  FOREACH z IN ARRAY ARRAY['UTC', 'Pacific/Kiritimati', 'Pacific/Pago_Pago'] LOOP
   FOR p IN SELECT * FROM unnest(ARRAY[
     c.cents,
     (SELECT jsonb_object_agg(key, 0) FROM jsonb_each(c.cents)),
     '{}'::jsonb])
   LOOP
    FOR r IN
     SELECT m::date AS first, (m + interval '1 month - 1 day')::date AS last, false AS chained
     FROM generate_series(date_trunc('month', c.first::timestamp), c.last::timestamp, interval '1 month') m
     UNION ALL SELECT c.first, c.last, false
     UNION ALL
     SELECT (m + interval '1 month')::date, c.last, true
     FROM generate_series(date_trunc('month', c.first::timestamp), c.last::timestamp, interval '1 month') m
    LOOP
     v_prior := '[]'::jsonb;
     IF r.chained THEN
      BEGIN
       v_prior := pg_temp.replay_before(c.tenant_id, c.company_id, c.first, r.first - 1, z, p)->'adjustments';
      EXCEPTION WHEN check_violation THEN CONTINUE;
      END;
     END IF;
     BEGIN
      v_old := pg_temp.replay_before(c.tenant_id, c.company_id, r.first, r.last, z, p, v_prior)::text;
     EXCEPTION WHEN check_violation THEN v_old := 'refused: ' || SQLERRM;
     END;
     BEGIN
      v_new := pg_temp.replay_after(c.tenant_id, c.company_id, r.first, r.last, z, p, v_prior)::text;
     EXCEPTION WHEN check_violation THEN v_new := 'refused: ' || SQLERRM;
     END;
     INSERT INTO replay_proof VALUES (
      p_pass, v_old IS NOT DISTINCT FROM v_new, v_old LIKE 'refused: %',
      CASE WHEN v_old LIKE 'refused: %' THEN 0 ELSE jsonb_array_length(v_old::jsonb->'adjustments') END,
      jsonb_array_length(v_prior),
      format('company %s, %s, %s, %s to %s', c.company_id, z, p, r.first, r.last));
    END LOOP;
   END LOOP;
  END LOOP;
 END LOOP;
END $$;
"#;

/// A day for each movement, ending on the latest one's day and in the order
/// posted, so that a job's draws and returns fall on different days and the
/// ledger spans months. Triggers are off until the rollback.
const SPREAD: &str = "
SET LOCAL session_replication_role = replica;
CREATE TEMP TABLE spread AS
 SELECT id, make_interval(days => (count(*) OVER (PARTITION BY company_id)
   - row_number() OVER (PARTITION BY company_id ORDER BY effective_at, id))::integer) AS back
 FROM factory_inventory_transactions;
UPDATE factory_inventory_transactions t SET effective_at = t.effective_at - s.back
 FROM spread s WHERE s.id = t.id;
UPDATE factory_inventory_cost_entries c SET effective_at = c.effective_at - s.back
 FROM spread s WHERE s.id = c.transaction_id AND c.effective_at IS NOT NULL;
UPDATE factory_inventory_landed_costs l SET effective_at = l.effective_at - s.back
 FROM spread s WHERE s.id = l.transaction_id;
SET LOCAL session_replication_role = origin";

/// A later cost on every priced inflow, as a settled supplier bill would add,
/// except a return that follows its job's draws, which a cost would fix.
const REVISE: &str = "
INSERT INTO factory_inventory_cost_entries(tenant_id,company_id,transaction_id,transaction_entry_id,
 material_id,location_id,native_unit_id,currency_code,entry_kind,cost_source,native_quantity,unit_cost,
 extended_cost,request_id,request_fingerprint,actor_type,actor_id,evidence,recorded_at)
SELECT tenant_id,company_id,transaction_id,transaction_entry_id,material_id,location_id,native_unit_id,
 currency_code,'cost_basis','explicit',0,unit_cost,round(extended_cost * 0.37, 2) + 0.01,
 'replay-proof-' || id, repeat('0', 64), actor_type, actor_id, 'replay proof', clock_timestamp()
FROM factory_inventory_cost_entries
WHERE entry_kind = 'posting' AND extended_cost > 0 AND NOT follows_draws
ORDER BY id";

const COVERAGE: &str = "
SELECT 'correction' AS held, count(*) FROM factory_inventory_transactions WHERE kind = 'correction'
UNION ALL SELECT 'transform', count(*) FROM factory_inventory_transactions WHERE kind = 'transform'
UNION ALL SELECT 'follows_draws', count(*) FROM factory_inventory_cost_entries WHERE follows_draws
UNION ALL SELECT 'landed_cost', count(*) FROM factory_inventory_landed_costs WHERE status = 'posted'";

#[tokio::main]
async fn main() -> Result<(), Error> {
    if std::env::var("BILIBI_FACTORY_FIXTURE").as_deref() != Ok("disposable") {
        return Err("set BILIBI_FACTORY_FIXTURE=disposable".into());
    }
    let required = std::env::var("REPLAY_REQUIRE").unwrap_or_default();
    let mut required: Vec<&str> = required.split(',').filter(|s| !s.is_empty()).collect();
    let client = bilibi_walkthrough_fixture::checking().await?;
    client.batch_execute("BEGIN").await?;
    client
        .batch_execute(&temporary(BEFORE, "replay_before")?)
        .await?;
    client
        .batch_execute(&temporary(AFTER, "replay_after")?)
        .await?;
    client
        .batch_execute(
            "CREATE TEMP TABLE replay_proof(pass text, identical boolean, refused boolean,
             adjustments integer, prior integer, detail text)",
        )
        .await?;
    client.batch_execute(COMPARE).await?;

    for row in client.query(COVERAGE, &[]).await? {
        let (held, count): (String, i64) = (row.get(0), row.get(1));
        println!("ledger holds {count} {held}");
        if count > 0 {
            required.retain(|name| *name != held);
        }
    }
    if !required.is_empty() {
        return Err(format!("the ledger holds no {}", required.join(", ")).into());
    }

    client
        .batch_execute("SELECT pg_temp.compare('as posted')")
        .await?;
    client.batch_execute(SPREAD).await?;
    client
        .batch_execute("SELECT pg_temp.compare('spread over days')")
        .await?;
    let revised = client.execute(REVISE, &[]).await?;
    println!("revised {revised} inflow costs");
    client
        .batch_execute("SELECT pg_temp.compare('revised')")
        .await?;

    let mut different = 0_i64;
    for pass in ["as posted", "spread over days", "revised"] {
        let row = client
            .query_one(
                "SELECT count(*), count(*) FILTER (WHERE NOT identical),
                 count(*) FILTER (WHERE refused), COALESCE(sum(adjustments), 0),
                 COALESCE(sum(prior), 0) FROM replay_proof WHERE pass = $1",
                &[&pass],
            )
            .await?;
        let (replays, wrong, refused): (i64, i64, i64) = (row.get(0), row.get(1), row.get(2));
        let (adjustments, prior): (i64, i64) = (row.get(3), row.get(4));
        println!(
            "{pass}: {replays} replays, {wrong} different, {refused} refused, \
             {adjustments} adjustments, {prior} earlier adjustments passed on"
        );
        if replays == refused || (pass == "revised" && (adjustments == 0 || prior == 0)) {
            return Err(format!("{pass}: the ledger gave nothing to compare").into());
        }
        different += wrong;
    }
    for row in client
        .query(
            "SELECT pass || ': ' || detail FROM replay_proof WHERE NOT identical LIMIT 10",
            &[],
        )
        .await?
    {
        println!("DIFFERENT {}", row.get::<_, String>(0));
    }
    client.batch_execute("ROLLBACK").await?;
    if different > 0 {
        return Err(format!("{different} replays differ").into());
    }
    println!("replay proof: every figure is the same");
    Ok(())
}
