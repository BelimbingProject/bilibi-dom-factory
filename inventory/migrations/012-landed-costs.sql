-- Supply Chain landed cost subscription state and open-period landed cost
-- valuation support in the WACD cost ledger.
--
-- Extends `factory_inventory_cost_entries` with optional `effective_at` (for
-- landed cost entries posted in an open period without mutating or invalidating
-- closed periods) and `counterpart_role` (so GRNI and issued-stock variance
-- legs carry distinct GL counterpart roles), updates
-- `factory_inventory_calculate_period_wacd`, and adds
-- `factory_inventory_landed_costs` for idempotent event acceptance and
-- exception handling.

 ALTER TABLE factory_inventory_cost_entries
 ADD COLUMN effective_at timestamptz,
 ADD COLUMN counterpart_role varchar(32),
 ADD COLUMN landed_cost_event_id bigint,
 ADD CONSTRAINT factory_inventory_cost_entries_company_id_id_unique UNIQUE(company_id,id),
 ADD CONSTRAINT factory_inventory_cost_entries_counterpart_role CHECK(
  counterpart_role IS NULL OR counterpart_role IN (
   'goods_received_not_invoiced','work_in_progress','cost_of_goods_sold','variance','inventory_transfer'
  )
 );

ALTER TABLE factory_inventory_cost_entries
 DROP CONSTRAINT factory_inventory_cost_entries_kind,
 ADD CONSTRAINT factory_inventory_cost_entries_kind CHECK(
  entry_kind IN ('posting','cost_basis','revaluation','period_adjustment','landed_cost')
 );

ALTER TABLE factory_inventory_cost_entries
 DROP CONSTRAINT factory_inventory_cost_entries_source,
 ADD CONSTRAINT factory_inventory_cost_entries_source CHECK(
  cost_source IN ('explicit','derived_transform','wacd_issue','transfer','period_recalculation','landed_cost')
 );

ALTER TABLE factory_inventory_cost_entries
 DROP CONSTRAINT factory_inventory_cost_entries_shape,
 ADD CONSTRAINT factory_inventory_cost_entries_shape CHECK(
  CASE entry_kind
   WHEN 'posting' THEN closing_id IS NULL AND request_id IS NULL AND request_fingerprint IS NULL AND native_quantity <> 0 AND cost_source <> 'period_recalculation' AND effective_at IS NULL AND counterpart_role IS NULL AND landed_cost_event_id IS NULL
   WHEN 'cost_basis' THEN closing_id IS NULL AND request_id IS NOT NULL AND request_fingerprint IS NOT NULL AND btrim(COALESCE(evidence,'')) <> '' AND native_quantity = 0 AND extended_cost <> 0 AND cost_source = 'explicit' AND effective_at IS NULL AND counterpart_role IS NULL AND landed_cost_event_id IS NULL
   WHEN 'revaluation' THEN closing_id IS NULL AND request_id IS NULL AND request_fingerprint IS NULL AND native_quantity = 0 AND extended_cost <> 0 AND cost_source = 'period_recalculation' AND (effective_at IS NULL) = (counterpart_role IS NULL) AND (landed_cost_event_id IS NOT NULL) = (effective_at IS NOT NULL)
   WHEN 'period_adjustment' THEN closing_id IS NOT NULL AND request_id IS NULL AND request_fingerprint IS NULL AND native_quantity = 0 AND extended_cost <> 0 AND cost_source = 'period_recalculation' AND (effective_at IS NULL) = (counterpart_role IS NULL) AND (landed_cost_event_id IS NOT NULL) = (effective_at IS NOT NULL)
   WHEN 'landed_cost' THEN closing_id IS NULL AND request_id IS NOT NULL AND request_fingerprint IS NOT NULL AND btrim(COALESCE(evidence,'')) <> '' AND native_quantity = 0 AND extended_cost <> 0 AND cost_source = 'landed_cost' AND effective_at IS NOT NULL AND effective_at <= recorded_at AND counterpart_role IS NOT NULL AND landed_cost_event_id IS NULL
  END
 );

CREATE INDEX factory_inventory_cost_entries_landed_effective_index
 ON factory_inventory_cost_entries(tenant_id,company_id,material_id,effective_at)
 WHERE entry_kind = 'landed_cost';

CREATE OR REPLACE FUNCTION factory_inventory_calculate_period_wacd(
 p_tenant_id bigint,
 p_company_id bigint,
 p_period_start date,
 p_period_end date,
 p_timezone text,
 p_prior_adjustments jsonb DEFAULT '[]'::jsonb
) RETURNS jsonb LANGUAGE plpgsql AS $$
DECLARE
 v_open_qty jsonb := '{}'::jsonb; v_open_val jsonb := '{}'::jsonb;
 v_pool_qty jsonb := '{}'::jsonb; v_pool_val jsonb := '{}'::jsonb;
 v_carry_uc jsonb := '{}'::jsonb;
 v_rcpt_qty jsonb := '{}'::jsonb; v_rcpt_val jsonb := '{}'::jsonb;
 v_out_qty jsonb := '{}'::jsonb; v_out_val jsonb := '{}'::jsonb;
 v_iss_qty jsonb := '{}'::jsonb; v_iss_val jsonb := '{}'::jsonb;
 v_adj_val jsonb := '{}'::jsonb;
 v_entry_uc jsonb := '{}'::jsonb; v_entry_ec jsonb := '{}'::jsonb;
 v_lot_qty jsonb := '{}'::jsonb; v_lc_target jsonb := '{}'::jsonb; v_day_inflows jsonb;
 v_day date; r_mat record; r_ent record; r_tx record;
 v_mkey text; v_ekey text; v_lkey text;
 v_cur_q numeric; v_cur_v numeric; v_avail_q numeric; v_avail_v numeric; v_future_q numeric; v_future_v numeric; v_future_lot_q numeric;
 v_uc numeric; v_ec numeric; v_net_lc numeric;
 v_absorbed numeric; v_explicit_out numeric;
 v_derived_curr text; v_input_curr text; v_input_currencies integer;
 v_tot_derived_q numeric; v_derived_count integer; v_derived_units integer; v_unpriced_outputs integer;
 v_cumulative_qty numeric; v_cumulative_cost numeric; v_allocated numeric;
 v_booked numeric; v_delta numeric; v_prior_booked numeric;
 v_close_q numeric; v_close_v numeric; v_close_uc numeric;
 v_adjustments jsonb := '[]'::jsonb; v_lines jsonb := '[]'::jsonb; v_totals jsonb := '[]'::jsonb;
BEGIN
 -- 1. Opening pool before p_period_start for every stocked material.
 FOR r_mat IN
  WITH prior_costs AS (
   SELECT c.id, c.material_id, c.extended_cost, c.unit_cost, c.counterpart_role,
          (COALESCE(c.effective_at, t.effective_at) AT TIME ZONE p_timezone)::date AS effective_date,
          0::bigint AS planned_order
   FROM factory_inventory_cost_entries c
   JOIN factory_inventory_transactions t ON t.company_id=c.company_id AND t.id=c.transaction_id
   WHERE c.tenant_id=p_tenant_id AND c.company_id=p_company_id
     AND (COALESCE(c.effective_at, t.effective_at) AT TIME ZONE p_timezone)::date < p_period_start
   UNION ALL
   SELECT NULL::bigint, (a->>'material_id')::bigint, (a->>'adjustment_extended_cost')::numeric,
          (a->>'recalculated_unit_cost')::numeric, a->>'counterpart_role', (a->>'effective_date')::date, n
   FROM jsonb_array_elements(p_prior_adjustments) WITH ORDINALITY AS planned(a, n)
   WHERE (a->>'effective_date')::date < p_period_start
  ), prior_values AS (
   SELECT material_id, sum(extended_cost) AS total FROM prior_costs GROUP BY material_id
  ), prior_rates AS (
   SELECT DISTINCT ON (material_id) material_id, unit_cost
   FROM prior_costs WHERE counterpart_role IS NULL
   ORDER BY material_id, effective_date DESC, planned_order DESC, id DESC
  )
  SELECT
   m.id AS material_id,
   COALESCE((
    SELECT sum(e.native_quantity)
    FROM factory_inventory_transaction_entries e
    JOIN factory_inventory_transactions t ON t.company_id = e.company_id AND t.id = e.transaction_id
    WHERE e.tenant_id = p_tenant_id AND e.company_id = p_company_id
      AND e.material_id = m.id AND e.role = 'stock'
      AND (t.effective_at AT TIME ZONE p_timezone)::date < p_period_start
   ), 0) AS open_q,
   COALESCE(pv.total, 0) AS open_v,
   COALESCE(pr.unit_cost, 0) AS last_uc
  FROM factory_inventory_materials m
  LEFT JOIN prior_values pv ON pv.material_id=m.id
  LEFT JOIN prior_rates pr ON pr.material_id=m.id
  WHERE m.tenant_id = p_tenant_id AND m.company_id = p_company_id
  ORDER BY m.id
 LOOP
  v_mkey := r_mat.material_id::text;
  v_cur_q := r_mat.open_q;
  v_cur_v := CASE WHEN r_mat.open_q <= 0 THEN 0 ELSE GREATEST(0::numeric, r_mat.open_v) END;
  v_uc := CASE WHEN v_cur_q > 0 THEN round(v_cur_v / v_cur_q, 12) ELSE r_mat.last_uc END;
  v_open_qty := jsonb_set(v_open_qty, ARRAY[v_mkey], to_jsonb(v_cur_q::text));
  v_open_val := jsonb_set(v_open_val, ARRAY[v_mkey], to_jsonb(v_cur_v::text));
  v_pool_qty := jsonb_set(v_pool_qty, ARRAY[v_mkey], to_jsonb(v_cur_q::text));
  v_pool_val := jsonb_set(v_pool_val, ARRAY[v_mkey], to_jsonb(v_cur_v::text));
  v_carry_uc := jsonb_set(v_carry_uc, ARRAY[v_mkey], to_jsonb(v_uc::text));
 END LOOP;

 SELECT COALESCE(jsonb_object_agg(identity_id::text, qty::text), '{}'::jsonb) INTO v_lot_qty FROM (
  SELECT e.identity_id, sum(e.native_quantity) AS qty
  FROM factory_inventory_transaction_entries e
  JOIN factory_inventory_transactions t ON t.company_id = e.company_id AND t.id = e.transaction_id
  WHERE e.tenant_id = p_tenant_id AND e.company_id = p_company_id
    AND e.role = 'stock' AND e.identity_id IS NOT NULL
    AND (t.effective_at AT TIME ZONE p_timezone)::date < p_period_start
  GROUP BY e.identity_id
 ) lot_open;

 -- 2. Walk each distinct effective calendar day in ascending order.
 FOR v_day IN
  SELECT DISTINCT eff_date FROM (
   SELECT (t.effective_at AT TIME ZONE p_timezone)::date AS eff_date
   FROM factory_inventory_transactions t
   JOIN factory_inventory_transaction_entries e ON e.company_id = t.company_id AND e.transaction_id = t.id
   WHERE t.tenant_id = p_tenant_id AND t.company_id = p_company_id
     AND e.role = 'stock'
     AND (t.effective_at AT TIME ZONE p_timezone)::date BETWEEN p_period_start AND p_period_end
   UNION
   SELECT (c.effective_at AT TIME ZONE p_timezone)::date AS eff_date
   FROM factory_inventory_cost_entries c
   WHERE c.tenant_id = p_tenant_id AND c.company_id = p_company_id
     AND c.entry_kind = 'landed_cost'
     AND (c.effective_at AT TIME ZONE p_timezone)::date BETWEEN p_period_start AND p_period_end
  ) days
  ORDER BY eff_date
 LOOP
  v_day_inflows := '[]'::jsonb;
  -- 2a. Direct positive inflows (receipts, standalone outputs, explicit or
  -- settled transform outputs, and positive corrections of receipts, outputs,
  -- or earlier-day transactions) pool BEFORE transforms and day outflows.
  FOR r_ent IN
   WITH RECURSIVE roots(tx_id, root_id, root_kind, root_date) AS (
    SELECT t.id, t.id, t.kind, (t.effective_at AT TIME ZONE p_timezone)::date
    FROM factory_inventory_transactions t
    WHERE t.tenant_id = p_tenant_id AND t.company_id = p_company_id AND t.corrects_transaction_id IS NULL
    UNION ALL
    SELECT c.id, r.root_id, r.root_kind, r.root_date
    FROM factory_inventory_transactions c
    JOIN roots r ON c.corrects_transaction_id = r.tx_id
    WHERE c.tenant_id = p_tenant_id AND c.company_id = p_company_id
   )
   SELECT
    e.id AS entry_id, e.transaction_id, e.material_id, e.identity_id, e.native_quantity, t.kind, rt.root_kind, t.effective_at,
    CASE WHEN t.kind = 'correction' THEN p.explicit_extended_cost ELSE COALESCE((
     SELECT sum(cb.extended_cost) FROM factory_inventory_cost_entries cb
     WHERE cb.company_id = p_company_id AND cb.transaction_entry_id = e.id
       AND cb.entry_kind <> 'landed_cost' AND cb.counterpart_role IS NULL
    ), 0) END AS basis_ec,
    CASE WHEN t.kind = 'correction' AND rt.root_kind = 'transform' THEN
     factory_inventory_correction_root_is_output(p_company_id, rt.root_id, e.material_id, e.location_id, e.identity_id)
    END AS root_is_output
   FROM factory_inventory_transaction_entries e
   JOIN factory_inventory_transactions t ON t.company_id = e.company_id AND t.id = e.transaction_id
   JOIN roots rt ON rt.tx_id = t.id
   LEFT JOIN factory_inventory_cost_entries p
     ON p.company_id = e.company_id AND p.transaction_entry_id = e.id AND p.entry_kind = 'posting'
   WHERE e.tenant_id = p_tenant_id AND e.company_id = p_company_id
     AND e.role = 'stock'
     AND (t.effective_at AT TIME ZONE p_timezone)::date = v_day
     AND e.native_quantity > 0
     AND (
      t.kind IN ('receipt', 'output')
      OR (t.kind = 'transform' AND (p.cost_source = 'explicit' OR EXISTS(
       SELECT 1 FROM factory_inventory_cost_entries cb
       WHERE cb.company_id = p_company_id AND cb.transaction_entry_id = e.id AND cb.entry_kind = 'cost_basis'
      )))
      OR (t.kind = 'correction'
       AND (rt.root_kind IN ('receipt', 'output') OR rt.root_date < v_day)
       AND NOT EXISTS(
        SELECT 1 FROM factory_inventory_transaction_entries neg
        WHERE neg.company_id = e.company_id
          AND neg.transaction_id = e.transaction_id
          AND neg.material_id = e.material_id
          AND neg.role = 'stock'
          AND neg.native_quantity < 0
       ))
     )
   ORDER BY (t.kind = 'correction') ASC, t.effective_at, t.id, e.id
  LOOP
   v_mkey := r_ent.material_id::text;
   v_ekey := r_ent.entry_id::text;
   v_cur_q := COALESCE((v_pool_qty->>v_mkey)::numeric, 0);
   v_cur_v := COALESCE((v_pool_val->>v_mkey)::numeric, 0);
   v_ec := GREATEST(0::numeric, round(r_ent.basis_ec, 12));
   v_uc := round(v_ec / r_ent.native_quantity, 12);
   v_cur_q := v_cur_q + r_ent.native_quantity;
   v_cur_v := CASE WHEN v_cur_q <= 0 THEN 0 ELSE GREATEST(0::numeric, v_cur_v + v_ec) END;
   v_pool_qty := jsonb_set(v_pool_qty, ARRAY[v_mkey], to_jsonb(v_cur_q::text));
   v_pool_val := jsonb_set(v_pool_val, ARRAY[v_mkey], to_jsonb(v_cur_v::text));
   IF v_cur_q > 0 THEN
    v_carry_uc := jsonb_set(v_carry_uc, ARRAY[v_mkey], to_jsonb(round(v_cur_v / v_cur_q, 12)::text));
   END IF;
   v_entry_uc := jsonb_set(v_entry_uc, ARRAY[v_ekey], to_jsonb(v_uc::text));
   v_entry_ec := jsonb_set(v_entry_ec, ARRAY[v_ekey], to_jsonb(v_ec::text));
   v_day_inflows := v_day_inflows || jsonb_build_array(jsonb_build_object('m', r_ent.material_id, 'i', r_ent.identity_id, 'q', r_ent.native_quantity::text, 'v', v_ec::text, 'at', r_ent.effective_at));
   IF r_ent.identity_id IS NOT NULL THEN
    v_lkey := r_ent.identity_id::text;
    v_lot_qty := jsonb_set(v_lot_qty, ARRAY[v_lkey], to_jsonb((COALESCE((v_lot_qty->>v_lkey)::numeric, 0) + r_ent.native_quantity)::text));
   END IF;
   IF r_ent.root_kind = 'receipt' THEN
    v_rcpt_qty := jsonb_set(v_rcpt_qty, ARRAY[v_mkey], to_jsonb((COALESCE((v_rcpt_qty->>v_mkey)::numeric, 0) + r_ent.native_quantity)::text));
    v_rcpt_val := jsonb_set(v_rcpt_val, ARRAY[v_mkey], to_jsonb((COALESCE((v_rcpt_val->>v_mkey)::numeric, 0) + v_ec)::text));
   ELSIF r_ent.root_kind = 'output'
      OR (r_ent.root_kind = 'transform' AND (r_ent.kind <> 'correction' OR COALESCE(r_ent.root_is_output, false))) THEN
    v_out_qty := jsonb_set(v_out_qty, ARRAY[v_mkey], to_jsonb((COALESCE((v_out_qty->>v_mkey)::numeric, 0) + r_ent.native_quantity)::text));
    v_out_val := jsonb_set(v_out_val, ARRAY[v_mkey], to_jsonb((COALESCE((v_out_val->>v_mkey)::numeric, 0) + v_ec)::text));
   ELSE
    v_iss_qty := jsonb_set(v_iss_qty, ARRAY[v_mkey], to_jsonb((COALESCE((v_iss_qty->>v_mkey)::numeric, 0) + r_ent.native_quantity)::text));
    v_iss_val := jsonb_set(v_iss_val, ARRAY[v_mkey], to_jsonb((COALESCE((v_iss_val->>v_mkey)::numeric, 0) + v_ec)::text));
   END IF;
  END LOOP;

  -- 2b. Chronological intra-day pass over transforms, transfers, consumptions,
  -- remaining corrections, and landed cost adjustments on v_day.
  FOR r_tx IN
   SELECT id, kind, effective_at, sort_order, settle_order, material_id, lc_kind, target_qty, target_amt, grni_sum, identity_id FROM (
    SELECT t.id, t.kind::text AS kind, t.effective_at, 0 AS sort_order, 0::bigint AS settle_order,
           NULL::bigint AS material_id, NULL::text AS lc_kind, 0::numeric AS target_qty,
           0::numeric AS target_amt, 0::numeric AS grni_sum, NULL::bigint AS identity_id
    FROM factory_inventory_transactions t
    WHERE t.tenant_id = p_tenant_id AND t.company_id = p_company_id
      AND t.kind IN ('transform', 'transfer', 'consumption', 'correction')
      AND (t.effective_at AT TIME ZONE p_timezone)::date = v_day
    UNION ALL
    SELECT lc.id, 'landed_cost'::text AS kind, lc.effective_at, 1 AS sort_order, lc.grni_cost_entry_id AS settle_order,
           lc.material_id, lc.kind AS lc_kind, lc.on_hand_quantity AS target_qty,
           lc.on_hand_amount AS target_amt, grni.extended_cost AS grni_sum, rcpt_e.identity_id
    FROM factory_inventory_landed_costs lc
    JOIN factory_inventory_cost_entries grni ON grni.company_id = lc.company_id AND grni.id = lc.grni_cost_entry_id
    JOIN factory_inventory_transaction_entries rcpt_e ON rcpt_e.company_id = grni.company_id AND rcpt_e.id = grni.transaction_entry_id
    WHERE lc.tenant_id = p_tenant_id AND lc.company_id = p_company_id
      AND lc.status = 'posted' AND (lc.effective_at AT TIME ZONE p_timezone)::date = v_day
   ) events
   ORDER BY effective_at, sort_order, settle_order, id
  LOOP
   IF r_tx.kind = 'landed_cost' THEN
    v_mkey := r_tx.material_id::text;
    v_cur_q := COALESCE((v_pool_qty->>v_mkey)::numeric, 0);
    v_cur_v := COALESCE((v_pool_val->>v_mkey)::numeric, 0);
    SELECT COALESCE(sum((x->>'q')::numeric), 0),
           COALESCE(sum((x->>'v')::numeric), 0),
           COALESCE(sum((x->>'q')::numeric) FILTER (WHERE (x->>'i')::bigint = r_tx.identity_id), 0)
    INTO v_future_q, v_future_v, v_future_lot_q
    FROM jsonb_array_elements(v_day_inflows) AS x
    WHERE (x->>'m')::bigint = r_tx.material_id AND (x->>'at')::timestamptz > r_tx.effective_at;
    v_avail_q := GREATEST(0::numeric, v_cur_q - v_future_q);
    v_avail_v := GREATEST(0::numeric, v_cur_v - v_future_v);
    IF r_tx.identity_id IS NOT NULL THEN
     v_avail_q := LEAST(v_avail_q, GREATEST(0::numeric, COALESCE((v_lot_qty->>(r_tx.identity_id::text))::numeric, 0) - v_future_lot_q));
    END IF;
    IF r_tx.lc_kind = 'allocation' THEN
     v_net_lc := CASE
      WHEN v_avail_q <= 0 OR r_tx.target_qty <= 0 OR r_tx.target_amt <= 0 THEN 0
      WHEN v_avail_q >= r_tx.target_qty THEN r_tx.target_amt
      ELSE LEAST(r_tx.target_amt, round(r_tx.target_amt * v_avail_q / r_tx.target_qty, 12))
     END;
    ELSE
     v_net_lc := CASE
      WHEN v_avail_q <= 0 OR v_avail_v <= 0 OR r_tx.target_qty <= 0 OR r_tx.target_amt <= 0 THEN 0
      WHEN v_avail_q >= r_tx.target_qty THEN -LEAST(v_avail_v, r_tx.target_amt)
      ELSE -LEAST(v_avail_v, r_tx.target_amt, round(r_tx.target_amt * v_avail_q / r_tx.target_qty, 12))
     END;
    END IF;
    v_cur_v := GREATEST(0::numeric, v_cur_v + v_net_lc);
    v_pool_val := jsonb_set(v_pool_val, ARRAY[v_mkey], to_jsonb(v_cur_v::text));
    IF v_cur_q > 0 THEN
     v_carry_uc := jsonb_set(v_carry_uc, ARRAY[v_mkey], to_jsonb(round(v_cur_v / v_cur_q, 12)::text));
    END IF;
    v_lc_target := jsonb_set(v_lc_target, ARRAY[r_tx.id::text], to_jsonb(v_net_lc::text));
    v_rcpt_val := jsonb_set(v_rcpt_val, ARRAY[v_mkey], to_jsonb((COALESCE((v_rcpt_val->>v_mkey)::numeric, 0) + r_tx.grni_sum)::text));
    v_iss_val := jsonb_set(v_iss_val, ARRAY[v_mkey], to_jsonb((COALESCE((v_iss_val->>v_mkey)::numeric, 0) + (v_net_lc - r_tx.grni_sum))::text));
   ELSIF r_tx.kind = 'transform' THEN
    v_absorbed := 0;
    FOR r_ent IN
     SELECT e.id AS entry_id, e.material_id, e.identity_id, e.native_quantity
     FROM factory_inventory_transaction_entries e
     WHERE e.tenant_id = p_tenant_id AND e.company_id = p_company_id
       AND e.transaction_id = r_tx.id AND e.role = 'stock' AND e.native_quantity < 0
     ORDER BY e.id
    LOOP
     v_mkey := r_ent.material_id::text;
     v_ekey := r_ent.entry_id::text;
     v_cur_q := COALESCE((v_pool_qty->>v_mkey)::numeric, 0);
     v_cur_v := COALESCE((v_pool_val->>v_mkey)::numeric, 0);
     v_uc := CASE WHEN v_cur_q > 0 THEN round(v_cur_v / v_cur_q, 12) ELSE COALESCE((v_carry_uc->>v_mkey)::numeric, 0) END;
     IF v_cur_q + r_ent.native_quantity <= 0 THEN
      v_ec := -v_cur_v;
     ELSE
      v_ec := GREATEST(-v_cur_v, LEAST(0::numeric, round(r_ent.native_quantity * v_uc, 12)));
     END IF;
     v_cur_q := v_cur_q + r_ent.native_quantity;
     v_cur_v := CASE WHEN v_cur_q <= 0 THEN 0 ELSE GREATEST(0::numeric, v_cur_v + v_ec) END;
     v_pool_qty := jsonb_set(v_pool_qty, ARRAY[v_mkey], to_jsonb(v_cur_q::text));
     v_pool_val := jsonb_set(v_pool_val, ARRAY[v_mkey], to_jsonb(v_cur_v::text));
     v_carry_uc := jsonb_set(v_carry_uc, ARRAY[v_mkey], to_jsonb((CASE WHEN v_cur_q > 0 THEN round(v_cur_v / v_cur_q, 12) ELSE v_uc END)::text));
     v_entry_uc := jsonb_set(v_entry_uc, ARRAY[v_ekey], to_jsonb(v_uc::text));
     v_entry_ec := jsonb_set(v_entry_ec, ARRAY[v_ekey], to_jsonb(v_ec::text));
     v_iss_qty := jsonb_set(v_iss_qty, ARRAY[v_mkey], to_jsonb((COALESCE((v_iss_qty->>v_mkey)::numeric, 0) + r_ent.native_quantity)::text));
     v_iss_val := jsonb_set(v_iss_val, ARRAY[v_mkey], to_jsonb((COALESCE((v_iss_val->>v_mkey)::numeric, 0) + v_ec)::text));
     v_absorbed := v_absorbed + (-v_ec);
     IF r_ent.identity_id IS NOT NULL THEN
      v_lkey := r_ent.identity_id::text;
      v_lot_qty := jsonb_set(v_lot_qty, ARRAY[v_lkey], to_jsonb((COALESCE((v_lot_qty->>v_lkey)::numeric, 0) + r_ent.native_quantity)::text));
     END IF;
    END LOOP;

    SELECT count(DISTINCT i.currency_code)::integer, min(i.currency_code)
    INTO v_input_currencies, v_input_curr
    FROM factory_inventory_transaction_entries e
    JOIN factory_inventory_materials m ON m.company_id=e.company_id AND m.id=e.material_id
    JOIN commerce_inventory_items i ON i.company_id=m.company_id AND i.id=m.item_id
    WHERE e.tenant_id=p_tenant_id AND e.company_id=p_company_id
      AND e.transaction_id=r_tx.id AND e.role='stock' AND e.native_quantity < 0;

    SELECT COALESCE(sum(e.native_quantity) FILTER (WHERE NOT (v_entry_ec ? e.id::text)), 0),
           count(*) FILTER (WHERE NOT (v_entry_ec ? e.id::text)),
           min(i.currency_code) FILTER (WHERE NOT (v_entry_ec ? e.id::text)),
           count(DISTINCT e.native_unit_id),
           count(*) FILTER (WHERE NOT (v_entry_ec ? e.id::text)
                              AND (p.cost_source IS DISTINCT FROM 'derived_transform'
                                   OR i.currency_code <> v_input_curr))
    INTO v_tot_derived_q, v_derived_count, v_derived_curr, v_derived_units, v_unpriced_outputs
    FROM factory_inventory_transaction_entries e
    JOIN factory_inventory_materials m ON m.company_id=e.company_id AND m.id=e.material_id
    JOIN commerce_inventory_items i ON i.company_id=m.company_id AND i.id=m.item_id
    LEFT JOIN factory_inventory_cost_entries p
      ON p.company_id=e.company_id AND p.transaction_entry_id=e.id AND p.entry_kind='posting'
    WHERE e.tenant_id=p_tenant_id AND e.company_id=p_company_id
      AND e.transaction_id=r_tx.id AND e.role='stock' AND e.native_quantity > 0;

    IF v_derived_count > 0 THEN
     IF v_derived_units > 1 OR v_input_currencies <> 1 OR v_unpriced_outputs > 0 THEN
      RAISE EXCEPTION 'Enter explicit costs for transform outputs whose costs cannot be derived'
       USING ERRCODE = 'check_violation';
     END IF;
     SELECT COALESCE(sum((v_entry_ec->>(e.id::text))::numeric), 0)
     INTO v_explicit_out
     FROM factory_inventory_transaction_entries e
     JOIN factory_inventory_materials m ON m.company_id = e.company_id AND m.id = e.material_id
     JOIN commerce_inventory_items i ON i.company_id = m.company_id AND i.id = m.item_id
     WHERE e.tenant_id = p_tenant_id AND e.company_id = p_company_id
       AND e.transaction_id = r_tx.id AND e.role = 'stock' AND e.native_quantity > 0
       AND i.currency_code = v_derived_curr
       AND (v_entry_ec ? (e.id::text));
     v_absorbed := GREATEST(0::numeric, v_absorbed - v_explicit_out);

     v_cumulative_qty := 0;
     v_allocated := 0;
     FOR r_ent IN
      SELECT e.id AS entry_id, e.material_id, e.identity_id, e.native_quantity
      FROM factory_inventory_transaction_entries e
      WHERE e.tenant_id=p_tenant_id AND e.company_id=p_company_id
        AND e.transaction_id=r_tx.id AND e.role='stock' AND e.native_quantity > 0
        AND NOT (v_entry_ec ? e.id::text)
      ORDER BY e.id
     LOOP
      v_mkey := r_ent.material_id::text;
      v_ekey := r_ent.entry_id::text;
      v_cumulative_qty := v_cumulative_qty + r_ent.native_quantity;
      v_cumulative_cost := round(v_absorbed * v_cumulative_qty / v_tot_derived_q, 12);
      v_ec := v_cumulative_cost - v_allocated;
      v_allocated := v_cumulative_cost;
      v_uc := round(v_ec / r_ent.native_quantity, 12);
      v_cur_q := COALESCE((v_pool_qty->>v_mkey)::numeric, 0) + r_ent.native_quantity;
      v_cur_v := COALESCE((v_pool_val->>v_mkey)::numeric, 0) + v_ec;
      v_pool_qty := jsonb_set(v_pool_qty, ARRAY[v_mkey], to_jsonb(v_cur_q::text));
      v_pool_val := jsonb_set(v_pool_val, ARRAY[v_mkey], to_jsonb(v_cur_v::text));
      IF v_cur_q > 0 THEN
       v_carry_uc := jsonb_set(v_carry_uc, ARRAY[v_mkey], to_jsonb(round(v_cur_v / v_cur_q, 12)::text));
      END IF;
      v_entry_uc := jsonb_set(v_entry_uc, ARRAY[v_ekey], to_jsonb(v_uc::text));
      v_entry_ec := jsonb_set(v_entry_ec, ARRAY[v_ekey], to_jsonb(v_ec::text));
      v_out_qty := jsonb_set(v_out_qty, ARRAY[v_mkey], to_jsonb((COALESCE((v_out_qty->>v_mkey)::numeric, 0) + r_ent.native_quantity)::text));
      v_out_val := jsonb_set(v_out_val, ARRAY[v_mkey], to_jsonb((COALESCE((v_out_val->>v_mkey)::numeric, 0) + v_ec)::text));
      IF r_ent.identity_id IS NOT NULL THEN
       v_lkey := r_ent.identity_id::text;
       v_lot_qty := jsonb_set(v_lot_qty, ARRAY[v_lkey], to_jsonb((COALESCE((v_lot_qty->>v_lkey)::numeric, 0) + r_ent.native_quantity)::text));
      END IF;
     END LOOP;

    END IF;
   ELSIF r_tx.kind = 'transfer' THEN
    FOR r_ent IN
     SELECT e.id AS entry_id, e.material_id, e.identity_id, e.native_quantity
     FROM factory_inventory_transaction_entries e
     WHERE e.tenant_id = p_tenant_id AND e.company_id = p_company_id
       AND e.transaction_id = r_tx.id AND e.role = 'stock'
     ORDER BY e.id
    LOOP
     v_mkey := r_ent.material_id::text;
     v_ekey := r_ent.entry_id::text;
     v_cur_q := COALESCE((v_pool_qty->>v_mkey)::numeric, 0);
     v_cur_v := COALESCE((v_pool_val->>v_mkey)::numeric, 0);
     v_uc := CASE WHEN v_cur_q > 0 THEN round(v_cur_v / v_cur_q, 12) ELSE COALESCE((v_carry_uc->>v_mkey)::numeric, 0) END;
     v_ec := round(abs(r_ent.native_quantity) * v_uc, 12);
     IF r_ent.native_quantity < 0 THEN
      v_ec := -v_ec;
     END IF;
     v_entry_uc := jsonb_set(v_entry_uc, ARRAY[v_ekey], to_jsonb(v_uc::text));
     v_entry_ec := jsonb_set(v_entry_ec, ARRAY[v_ekey], to_jsonb(v_ec::text));
    END LOOP;
   ELSIF r_tx.kind = 'consumption' THEN
    FOR r_ent IN
     SELECT e.id AS entry_id, e.material_id, e.identity_id, e.native_quantity
     FROM factory_inventory_transaction_entries e
     WHERE e.tenant_id = p_tenant_id AND e.company_id = p_company_id
       AND e.transaction_id = r_tx.id AND e.role = 'stock'
     ORDER BY e.id
    LOOP
     v_mkey := r_ent.material_id::text;
     v_ekey := r_ent.entry_id::text;
     v_cur_q := COALESCE((v_pool_qty->>v_mkey)::numeric, 0);
     v_cur_v := COALESCE((v_pool_val->>v_mkey)::numeric, 0);
     v_uc := CASE WHEN v_cur_q > 0 THEN round(v_cur_v / v_cur_q, 12) ELSE COALESCE((v_carry_uc->>v_mkey)::numeric, 0) END;
     IF v_cur_q + r_ent.native_quantity <= 0 THEN
      v_ec := -v_cur_v;
     ELSE
      v_ec := GREATEST(-v_cur_v, LEAST(0::numeric, round(r_ent.native_quantity * v_uc, 12)));
     END IF;
     v_cur_q := v_cur_q + r_ent.native_quantity;
     v_cur_v := CASE WHEN v_cur_q <= 0 THEN 0 ELSE GREATEST(0::numeric, v_cur_v + v_ec) END;
     v_pool_qty := jsonb_set(v_pool_qty, ARRAY[v_mkey], to_jsonb(v_cur_q::text));
     v_pool_val := jsonb_set(v_pool_val, ARRAY[v_mkey], to_jsonb(v_cur_v::text));
     v_carry_uc := jsonb_set(v_carry_uc, ARRAY[v_mkey], to_jsonb((CASE WHEN v_cur_q > 0 THEN round(v_cur_v / v_cur_q, 12) ELSE v_uc END)::text));
     v_entry_uc := jsonb_set(v_entry_uc, ARRAY[v_ekey], to_jsonb(v_uc::text));
     v_entry_ec := jsonb_set(v_entry_ec, ARRAY[v_ekey], to_jsonb(v_ec::text));
     v_iss_qty := jsonb_set(v_iss_qty, ARRAY[v_mkey], to_jsonb((COALESCE((v_iss_qty->>v_mkey)::numeric, 0) + r_ent.native_quantity)::text));
     v_iss_val := jsonb_set(v_iss_val, ARRAY[v_mkey], to_jsonb((COALESCE((v_iss_val->>v_mkey)::numeric, 0) + v_ec)::text));
     IF r_ent.identity_id IS NOT NULL THEN
      v_lkey := r_ent.identity_id::text;
      v_lot_qty := jsonb_set(v_lot_qty, ARRAY[v_lkey], to_jsonb((COALESCE((v_lot_qty->>v_lkey)::numeric, 0) + r_ent.native_quantity)::text));
     END IF;
    END LOOP;
   ELSE
    FOR r_ent IN
     WITH RECURSIVE anc(id, kind, corrects_transaction_id) AS (
      SELECT t.id, t.kind, t.corrects_transaction_id
      FROM factory_inventory_transactions t
      WHERE t.tenant_id = p_tenant_id AND t.company_id = p_company_id AND t.id = r_tx.id
      UNION ALL
      SELECT p.id, p.kind, p.corrects_transaction_id
      FROM factory_inventory_transactions p
      JOIN anc a ON p.id = a.corrects_transaction_id
      WHERE p.tenant_id = p_tenant_id AND p.company_id = p_company_id
     ), rt AS (
      SELECT id AS root_id, kind AS root_kind
      FROM anc
      WHERE corrects_transaction_id IS NULL
      LIMIT 1
     )
     SELECT
      e.id AS entry_id, e.material_id, e.identity_id, e.native_quantity, rt.root_kind, p.explicit_extended_cost,
      CASE WHEN rt.root_kind = 'transform' THEN
       factory_inventory_correction_root_is_output(p_company_id, rt.root_id, e.material_id, e.location_id, e.identity_id)
      END AS root_is_output
     FROM factory_inventory_transaction_entries e
     CROSS JOIN rt
     LEFT JOIN factory_inventory_cost_entries p
       ON p.company_id = e.company_id AND p.transaction_entry_id = e.id AND p.entry_kind = 'posting'
     WHERE e.tenant_id = p_tenant_id AND e.company_id = p_company_id
       AND e.transaction_id = r_tx.id
       AND e.role = 'stock'
       AND NOT (v_entry_ec ? (e.id::text))
     ORDER BY (e.native_quantity > 0) DESC, e.id
    LOOP
     v_mkey := r_ent.material_id::text;
     v_ekey := r_ent.entry_id::text;
     v_cur_q := COALESCE((v_pool_qty->>v_mkey)::numeric, 0);
     v_cur_v := COALESCE((v_pool_val->>v_mkey)::numeric, 0);
     v_ec := r_ent.explicit_extended_cost;
     v_uc := round(abs(v_ec / r_ent.native_quantity), 12);
     IF r_ent.native_quantity < 0 THEN
      IF v_cur_q + r_ent.native_quantity <= 0 THEN
       v_ec := -v_cur_v;
      ELSIF v_cur_v + v_ec < 0 THEN
       v_ec := -v_cur_v;
      END IF;
     END IF;
     v_cur_q := v_cur_q + r_ent.native_quantity;
     v_cur_v := CASE WHEN v_cur_q <= 0 THEN 0 ELSE GREATEST(0::numeric, v_cur_v + v_ec) END;
     v_pool_qty := jsonb_set(v_pool_qty, ARRAY[v_mkey], to_jsonb(v_cur_q::text));
     v_pool_val := jsonb_set(v_pool_val, ARRAY[v_mkey], to_jsonb(v_cur_v::text));
     IF v_cur_q > 0 THEN
      v_carry_uc := jsonb_set(v_carry_uc, ARRAY[v_mkey], to_jsonb(round(v_cur_v / v_cur_q, 12)::text));
     END IF;
     v_entry_uc := jsonb_set(v_entry_uc, ARRAY[v_ekey], to_jsonb(v_uc::text));
     v_entry_ec := jsonb_set(v_entry_ec, ARRAY[v_ekey], to_jsonb(v_ec::text));
     IF r_ent.root_kind = 'receipt' THEN
      v_rcpt_qty := jsonb_set(v_rcpt_qty, ARRAY[v_mkey], to_jsonb((COALESCE((v_rcpt_qty->>v_mkey)::numeric, 0) + r_ent.native_quantity)::text));
      v_rcpt_val := jsonb_set(v_rcpt_val, ARRAY[v_mkey], to_jsonb((COALESCE((v_rcpt_val->>v_mkey)::numeric, 0) + v_ec)::text));
     ELSIF r_ent.root_kind = 'output' OR (r_ent.root_kind = 'transform' AND COALESCE(r_ent.root_is_output, false)) THEN
      v_out_qty := jsonb_set(v_out_qty, ARRAY[v_mkey], to_jsonb((COALESCE((v_out_qty->>v_mkey)::numeric, 0) + r_ent.native_quantity)::text));
      v_out_val := jsonb_set(v_out_val, ARRAY[v_mkey], to_jsonb((COALESCE((v_out_val->>v_mkey)::numeric, 0) + v_ec)::text));
     ELSE
      v_iss_qty := jsonb_set(v_iss_qty, ARRAY[v_mkey], to_jsonb((COALESCE((v_iss_qty->>v_mkey)::numeric, 0) + r_ent.native_quantity)::text));
      v_iss_val := jsonb_set(v_iss_val, ARRAY[v_mkey], to_jsonb((COALESCE((v_iss_val->>v_mkey)::numeric, 0) + v_ec)::text));
     END IF;
     IF r_ent.identity_id IS NOT NULL THEN
      v_lkey := r_ent.identity_id::text;
      v_lot_qty := jsonb_set(v_lot_qty, ARRAY[v_lkey], to_jsonb((COALESCE((v_lot_qty->>v_lkey)::numeric, 0) + r_ent.native_quantity)::text));
     END IF;
    END LOOP;
   END IF;
  END LOOP;
 END LOOP;

 -- 3. Compare recalculated extended cost of each period entry against its
 -- current booked cost to produce append-only period adjustments.
 FOR r_ent IN
  SELECT
   e.id AS entry_id,
   e.transaction_id,
   e.material_id,
   e.location_id,
   e.native_quantity,
   e.native_unit_id,
   m.item_id,
   i.sku,
   i.currency_code,
   l.code AS location_code,
   (t.effective_at AT TIME ZONE p_timezone)::date AS eff_date,
   COALESCE((
    SELECT sum(c.extended_cost)
    FROM factory_inventory_cost_entries c
    WHERE c.company_id = p_company_id AND c.transaction_entry_id = e.id
      AND c.entry_kind <> 'landed_cost' AND c.counterpart_role IS NULL
   ), 0) AS booked_ec
  FROM factory_inventory_transaction_entries e
  JOIN factory_inventory_transactions t ON t.company_id = e.company_id AND t.id = e.transaction_id
  JOIN factory_inventory_materials m ON m.company_id = e.company_id AND m.id = e.material_id
  JOIN commerce_inventory_items i ON i.company_id = m.company_id AND i.id = m.item_id
  JOIN factory_inventory_locations l ON l.company_id = e.company_id AND l.id = e.location_id
  WHERE e.tenant_id = p_tenant_id AND e.company_id = p_company_id
    AND e.role = 'stock'
    AND (t.effective_at AT TIME ZONE p_timezone)::date BETWEEN p_period_start AND p_period_end
  ORDER BY (t.effective_at AT TIME ZONE p_timezone)::date, t.id, e.id
 LOOP
  v_mkey := r_ent.material_id::text;
  v_ekey := r_ent.entry_id::text;
  v_uc := COALESCE((v_entry_uc->>v_ekey)::numeric, 0)::numeric(36,12);
  v_ec := COALESCE((v_entry_ec->>v_ekey)::numeric, 0)::numeric(48,12);
  v_booked := r_ent.booked_ec::numeric(48,12);
  v_delta := (v_ec - v_booked)::numeric(48,12);
  v_adj_val := jsonb_set(v_adj_val, ARRAY[v_mkey], to_jsonb((COALESCE((v_adj_val->>v_mkey)::numeric, 0) + v_delta)::text));
  IF v_delta <> 0 THEN
   v_adjustments := v_adjustments || jsonb_build_array(jsonb_build_object(
    'transaction_id', r_ent.transaction_id, 'transaction_entry_id', r_ent.entry_id,
    'material_id', r_ent.material_id, 'item_id', r_ent.item_id, 'sku', r_ent.sku,
    'location_id', r_ent.location_id, 'location_code', r_ent.location_code,
    'effective_date', r_ent.eff_date::text, 'native_quantity', r_ent.native_quantity::numeric(36,12)::text,
    'native_unit_id', r_ent.native_unit_id, 'currency_code', r_ent.currency_code,
    'booked_extended_cost', v_booked::text, 'recalculated_unit_cost', v_uc::text,
    'recalculated_extended_cost', v_ec::text, 'adjustment_extended_cost', v_delta::text
   ));
  END IF;
 END LOOP;
 FOR r_ent IN
  SELECT
   lc.id AS lc_id, lc.transaction_id, grni.transaction_entry_id AS entry_id,
   lc.material_id, grni.location_id, grni.native_unit_id, m.item_id, i.sku,
   grni.currency_code, l.code AS location_code,
   to_char(lc.effective_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.US"Z"') AS effective_at_txt,
   (lc.effective_at AT TIME ZONE p_timezone)::date AS eff_date,
   (grni.extended_cost + COALESCE(var.extended_cost, 0) + COALESCE((
    SELECT sum(c.extended_cost) FROM factory_inventory_cost_entries c
    WHERE c.company_id = p_company_id AND c.landed_cost_event_id = lc.id
   ), 0))::numeric(48,12) AS booked_ec
  FROM factory_inventory_landed_costs lc
  JOIN factory_inventory_cost_entries grni ON grni.company_id = lc.company_id AND grni.id = lc.grni_cost_entry_id
  LEFT JOIN factory_inventory_cost_entries var ON var.company_id = lc.company_id AND var.id = lc.variance_cost_entry_id
  JOIN factory_inventory_materials m ON m.company_id = lc.company_id AND m.id = lc.material_id
  JOIN commerce_inventory_items i ON i.company_id = m.company_id AND i.id = m.item_id
  JOIN factory_inventory_locations l ON l.company_id = grni.company_id AND l.id = grni.location_id
  WHERE lc.tenant_id = p_tenant_id AND lc.company_id = p_company_id AND lc.status = 'posted'
    AND (lc.effective_at AT TIME ZONE p_timezone)::date BETWEEN p_period_start AND p_period_end
  ORDER BY lc.effective_at, lc.grni_cost_entry_id, lc.id
 LOOP
  v_mkey := r_ent.material_id::text;
  v_ec := COALESCE((v_lc_target->>(r_ent.lc_id::text))::numeric, 0)::numeric(48,12);
  v_booked := r_ent.booked_ec;
  v_delta := (v_ec - v_booked)::numeric(48,12);
  v_adj_val := jsonb_set(v_adj_val, ARRAY[v_mkey], to_jsonb((COALESCE((v_adj_val->>v_mkey)::numeric, 0) + v_delta)::text));
  IF v_delta <> 0 THEN
   v_adjustments := v_adjustments || jsonb_build_array(jsonb_build_object(
    'transaction_id', r_ent.transaction_id, 'transaction_entry_id', r_ent.entry_id,
    'landed_cost_event_id', r_ent.lc_id, 'effective_at', r_ent.effective_at_txt,
    'counterpart_role', 'cost_of_goods_sold',
    'material_id', r_ent.material_id, 'item_id', r_ent.item_id, 'sku', r_ent.sku,
    'location_id', r_ent.location_id, 'location_code', r_ent.location_code,
    'effective_date', r_ent.eff_date::text, 'native_quantity', '0.000000000000',
    'native_unit_id', r_ent.native_unit_id, 'currency_code', r_ent.currency_code,
    'booked_extended_cost', v_booked::text, 'recalculated_unit_cost', '0.000000000000',
    'recalculated_extended_cost', v_ec::text, 'adjustment_extended_cost', v_delta::text
   ));
  END IF;
 END LOOP;

 -- 4. Build per-material closing summary lines for active or stocked materials.
 FOR r_mat IN
  SELECT
   m.id AS material_id,
   m.item_id,
   m.native_unit_id,
   i.sku,
   i.title,
   i.currency_code,
   u.code AS unit_code,
   u.name AS unit_name,
   u.retired_at IS NOT NULL AS unit_retired,
   (
    EXISTS(
     SELECT 1
     FROM factory_inventory_transaction_entries e
     JOIN factory_inventory_transactions t ON t.company_id = e.company_id AND t.id = e.transaction_id
     WHERE e.tenant_id = p_tenant_id AND e.company_id = p_company_id
       AND e.material_id = m.id AND e.role = 'stock'
       AND (t.effective_at AT TIME ZONE p_timezone)::date BETWEEN p_period_start AND p_period_end
    )
    OR EXISTS(
     SELECT 1
     FROM factory_inventory_cost_entries lc
     WHERE lc.tenant_id = p_tenant_id AND lc.company_id = p_company_id
       AND lc.material_id = m.id AND lc.entry_kind = 'landed_cost'
       AND (lc.effective_at AT TIME ZONE p_timezone)::date BETWEEN p_period_start AND p_period_end
    )
   ) AS has_period_entries
  FROM factory_inventory_materials m
  JOIN commerce_inventory_items i ON i.company_id = m.company_id AND i.id = m.item_id
  JOIN factory_inventory_units u ON u.company_id = m.company_id AND u.id = m.native_unit_id
  WHERE m.tenant_id = p_tenant_id AND m.company_id = p_company_id
  ORDER BY i.sku
 LOOP
  v_mkey := r_mat.material_id::text;
  IF COALESCE((v_open_qty->>v_mkey)::numeric, 0) <> 0
     OR COALESCE((v_open_val->>v_mkey)::numeric, 0) <> 0
     OR r_mat.has_period_entries THEN
   v_close_q := COALESCE((v_pool_qty->>v_mkey)::numeric, 0)::numeric(36,12);
   v_close_v := COALESCE((v_pool_val->>v_mkey)::numeric, 0)::numeric(48,12);
   v_delta := COALESCE((v_adj_val->>v_mkey)::numeric, 0)::numeric(48,12);
   v_prior_booked := (v_close_v - v_delta)::numeric(48,12);
   v_close_uc := (CASE WHEN v_close_q > 0 THEN round(v_close_v / v_close_q, 12) ELSE COALESCE((v_carry_uc->>v_mkey)::numeric, 0) END)::numeric(36,12);
   v_lines := v_lines || jsonb_build_array(jsonb_build_object(
    'material_id', r_mat.material_id, 'item_id', r_mat.item_id, 'sku', r_mat.sku, 'title', r_mat.title,
    'native_unit_id', r_mat.native_unit_id, 'unit_code', r_mat.unit_code, 'unit_name', r_mat.unit_name,
    'unit_retired', r_mat.unit_retired, 'currency_code', r_mat.currency_code,
    'opening_quantity', COALESCE((v_open_qty->>v_mkey)::numeric, 0)::numeric(36,12)::text,
    'opening_value', COALESCE((v_open_val->>v_mkey)::numeric, 0)::numeric(48,12)::text,
    'receipt_quantity', COALESCE((v_rcpt_qty->>v_mkey)::numeric, 0)::numeric(36,12)::text,
    'receipt_value', COALESCE((v_rcpt_val->>v_mkey)::numeric, 0)::numeric(48,12)::text,
    'output_quantity', COALESCE((v_out_qty->>v_mkey)::numeric, 0)::numeric(36,12)::text,
    'output_value', COALESCE((v_out_val->>v_mkey)::numeric, 0)::numeric(48,12)::text,
    'inflow_value', (COALESCE((v_rcpt_val->>v_mkey)::numeric, 0) + COALESCE((v_out_val->>v_mkey)::numeric, 0))::numeric(48,12)::text,
    'issue_quantity', COALESCE((v_iss_qty->>v_mkey)::numeric, 0)::numeric(36,12)::text,
    'issue_value', COALESCE((v_iss_val->>v_mkey)::numeric, 0)::numeric(48,12)::text,
    'prior_booked_value', v_prior_booked::text, 'adjustment_value', v_delta::text,
    'closing_quantity', v_close_q::text, 'closing_value', v_close_v::text, 'closing_unit_cost', v_close_uc::text
   ));
  END IF;
 END LOOP;

 SELECT COALESCE(jsonb_agg(jsonb_build_object(
  'currency_code', t.currency_code,
  'opening_value', t.opening_value,
  'adjustment_value', t.adjustment_value,
  'closing_value', t.closing_value
 ) ORDER BY t.currency_code), '[]'::jsonb)
 INTO v_totals
 FROM (
  SELECT
   x->>'currency_code' AS currency_code,
   sum((x->>'opening_value')::numeric)::numeric(48,12)::text AS opening_value,
   sum((x->>'adjustment_value')::numeric)::numeric(48,12)::text AS adjustment_value,
   sum((x->>'closing_value')::numeric)::numeric(48,12)::text AS closing_value
  FROM jsonb_array_elements(v_lines) AS x
  GROUP BY x->>'currency_code'
 ) t;

 RETURN jsonb_build_object('lines', v_lines, 'adjustments', v_adjustments, 'totals', v_totals);
END $$;

CREATE TABLE factory_inventory_landed_costs (
 id bigint GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY,
 tenant_id bigint NOT NULL, company_id bigint NOT NULL,
 event_id bigint NOT NULL, event_key varchar(200) NOT NULL, event_name varchar(100) NOT NULL,
 kind varchar(16) NOT NULL, posting_id bigint NOT NULL, posted_at timestamptz NOT NULL,
 landed_cost_id bigint NOT NULL, landed_cost_number bigint NOT NULL, reverses_landed_cost_id bigint,
 reason varchar(500), effective_on date NOT NULL, currency_code char(3) NOT NULL,
 supplier_id bigint, reference varchar(100),
 receipt_id bigint NOT NULL, receipt_number bigint, order_id bigint NOT NULL, order_number bigint,
 order_line_id bigint NOT NULL, receipt_line_id bigint NOT NULL,
 received_quantity numeric(20,4), allocated_amount numeric(20,4) NOT NULL, unit_cost_delta numeric(36,12) NOT NULL,
 charges jsonb NOT NULL DEFAULT '[]'::jsonb,
 status varchar(24) NOT NULL DEFAULT 'pending', exception_code varchar(64), exception_message text,
 purchase_receipt_id bigint, reverses_inventory_landed_cost_id bigint,
 transaction_id bigint, material_id bigint,
 settled_currency_code char(3), settled_amount numeric(48,12),
 on_hand_quantity numeric(36,12), issued_quantity numeric(36,12),
 on_hand_amount numeric(48,12), issued_amount numeric(48,12),
 effective_at timestamptz, grni_cost_entry_id bigint, variance_cost_entry_id bigint,
 created_at timestamptz NOT NULL DEFAULT now(), updated_at timestamptz NOT NULL DEFAULT now(),
 CONSTRAINT factory_inventory_landed_costs_company_foreign FOREIGN KEY(tenant_id,company_id) REFERENCES companies(tenant_id,id) ON DELETE RESTRICT,
 CONSTRAINT factory_inventory_landed_costs_purchase_receipt_foreign FOREIGN KEY(company_id,purchase_receipt_id) REFERENCES factory_inventory_purchase_receipts(company_id,id) ON DELETE RESTRICT,
 CONSTRAINT factory_inventory_landed_costs_company_id_id_unique UNIQUE(company_id,id),
 CONSTRAINT factory_inventory_landed_costs_reverses_foreign FOREIGN KEY(company_id,reverses_inventory_landed_cost_id) REFERENCES factory_inventory_landed_costs(company_id,id) ON DELETE RESTRICT,
 CONSTRAINT factory_inventory_landed_costs_transaction_foreign FOREIGN KEY(company_id,transaction_id) REFERENCES factory_inventory_transactions(company_id,id) ON DELETE RESTRICT,
 CONSTRAINT factory_inventory_landed_costs_material_foreign FOREIGN KEY(company_id,material_id) REFERENCES factory_inventory_materials(company_id,id) ON DELETE RESTRICT,
 CONSTRAINT factory_inventory_landed_costs_grni_cost_foreign FOREIGN KEY(company_id,grni_cost_entry_id) REFERENCES factory_inventory_cost_entries(company_id,id) ON DELETE RESTRICT,
 CONSTRAINT factory_inventory_landed_costs_var_cost_foreign FOREIGN KEY(company_id,variance_cost_entry_id) REFERENCES factory_inventory_cost_entries(company_id,id) ON DELETE RESTRICT,
 CONSTRAINT factory_inventory_landed_costs_company_event_id_unique UNIQUE(company_id,event_id),
 CONSTRAINT factory_inventory_landed_costs_company_event_key_unique UNIQUE(company_id,event_key),
 CONSTRAINT factory_inventory_landed_costs_company_lc_line_unique UNIQUE(company_id,landed_cost_id,receipt_line_id),
 CONSTRAINT factory_inventory_landed_costs_kind CHECK(kind IN ('allocation','reversal')),
 CONSTRAINT factory_inventory_landed_costs_status CHECK(status IN ('pending','posted','exception','acknowledged','cancelled')),
 CONSTRAINT factory_inventory_landed_costs_ids CHECK(
  event_id > 0 AND posting_id > 0 AND landed_cost_id > 0 AND landed_cost_number > 0
  AND receipt_id > 0 AND order_id > 0 AND order_line_id > 0 AND receipt_line_id > 0
  AND (supplier_id IS NULL OR supplier_id > 0) AND (receipt_number IS NULL OR receipt_number > 0) AND (order_number IS NULL OR order_number > 0)
 ),
 CONSTRAINT factory_inventory_landed_costs_reversal CHECK((kind = 'allocation' AND reverses_landed_cost_id IS NULL) OR (kind = 'reversal' AND reverses_landed_cost_id IS NOT NULL)),
 CONSTRAINT factory_inventory_landed_costs_amounts CHECK(
  allocated_amount >= 0 AND unit_cost_delta >= 0 AND (received_quantity IS NULL OR received_quantity > 0)
  AND (settled_amount IS NULL OR settled_amount >= 0) AND (on_hand_quantity IS NULL OR on_hand_quantity >= 0)
  AND (issued_quantity IS NULL OR issued_quantity >= 0) AND (on_hand_amount IS NULL OR on_hand_amount >= 0)
  AND (issued_amount IS NULL OR issued_amount >= 0)
 ),
 CONSTRAINT factory_inventory_landed_costs_currency CHECK(currency_code ~ '^[A-Z]{3}$' AND (settled_currency_code IS NULL OR settled_currency_code ~ '^[A-Z]{3}$')),
 CONSTRAINT factory_inventory_landed_costs_state CHECK(
  (status = 'posted' AND purchase_receipt_id IS NOT NULL AND transaction_id IS NOT NULL AND material_id IS NOT NULL
   AND settled_currency_code IS NOT NULL AND settled_amount IS NOT NULL AND on_hand_quantity IS NOT NULL
   AND issued_quantity IS NOT NULL AND on_hand_amount IS NOT NULL AND issued_amount IS NOT NULL
   AND effective_at IS NOT NULL AND grni_cost_entry_id IS NOT NULL AND exception_code IS NULL)
  OR (status = 'exception' AND grni_cost_entry_id IS NULL AND exception_code IS NOT NULL)
  OR (status IN ('pending','acknowledged','cancelled') AND grni_cost_entry_id IS NULL)
 ),
 CONSTRAINT factory_inventory_landed_costs_event_key_shape CHECK(length(event_key) BETWEEN 1 AND 200)
);

CREATE INDEX factory_inventory_landed_costs_status_index ON factory_inventory_landed_costs(tenant_id,company_id,status,id DESC);
CREATE INDEX factory_inventory_landed_costs_receipt_line_index ON factory_inventory_landed_costs(tenant_id,company_id,receipt_line_id,id DESC);
CREATE INDEX factory_inventory_cost_entries_landed_event_index ON factory_inventory_cost_entries(company_id,landed_cost_event_id) WHERE landed_cost_event_id IS NOT NULL;
ALTER TABLE factory_inventory_cost_entries ADD CONSTRAINT factory_inventory_cost_entries_landed_cost_foreign FOREIGN KEY(company_id,landed_cost_event_id) REFERENCES factory_inventory_landed_costs(company_id,id) ON DELETE RESTRICT;

CREATE FUNCTION factory_inventory_landed_costs_freeze() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
 IF TG_OP = 'DELETE' OR TG_OP = 'TRUNCATE' THEN
  RAISE EXCEPTION 'a landed cost record cannot be deleted' USING ERRCODE = 'restrict_violation';
 END IF;
 IF OLD.status IN ('posted', 'acknowledged', 'cancelled') THEN
  RAISE EXCEPTION 'a settled landed cost record is frozen' USING ERRCODE = 'restrict_violation';
 END IF;
 IF (NEW.tenant_id, NEW.company_id, NEW.event_id, NEW.event_key, NEW.event_name, NEW.kind, NEW.posting_id, NEW.posted_at, NEW.landed_cost_id, NEW.landed_cost_number, NEW.reverses_landed_cost_id, NEW.reason, NEW.effective_on, NEW.currency_code, NEW.supplier_id, NEW.reference, NEW.receipt_id, NEW.receipt_number, NEW.order_id, NEW.order_number, NEW.order_line_id, NEW.receipt_line_id, NEW.received_quantity, NEW.allocated_amount, NEW.unit_cost_delta, NEW.charges, NEW.created_at)
    IS DISTINCT FROM
    (OLD.tenant_id, OLD.company_id, OLD.event_id, OLD.event_key, OLD.event_name, OLD.kind, OLD.posting_id, OLD.posted_at, OLD.landed_cost_id, OLD.landed_cost_number, OLD.reverses_landed_cost_id, OLD.reason, OLD.effective_on, OLD.currency_code, OLD.supplier_id, OLD.reference, OLD.receipt_id, OLD.receipt_number, OLD.order_id, OLD.order_number, OLD.order_line_id, OLD.receipt_line_id, OLD.received_quantity, OLD.allocated_amount, OLD.unit_cost_delta, OLD.charges, OLD.created_at)
 THEN
  RAISE EXCEPTION 'a landed cost snapshot is immutable' USING ERRCODE = 'restrict_violation';
 END IF;
 RETURN NEW;
END $$;

CREATE TRIGGER factory_inventory_landed_costs_freeze
 BEFORE UPDATE OR DELETE ON factory_inventory_landed_costs
 FOR EACH ROW EXECUTE FUNCTION factory_inventory_landed_costs_freeze();

CREATE TRIGGER factory_inventory_landed_costs_no_truncate
 BEFORE TRUNCATE ON factory_inventory_landed_costs
 FOR EACH STATEMENT EXECUTE FUNCTION factory_inventory_landed_costs_freeze();
