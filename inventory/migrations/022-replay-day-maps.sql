-- The replay kept each recalculated entry cost in one `jsonb` map for the whole
-- period, and each planned adjustment in one `jsonb` list. Writing to either
-- copies all of it, so a replay's time grew with the square of the period's
-- entries. Each day now fills its own maps, joined to the period's once, and the
-- adjustments are collected in an array. No figure changes: the function is
-- migration 021's with only those containers changed.
CREATE OR REPLACE FUNCTION factory_inventory_calculate_period_wacd(
 p_tenant_id bigint,
 p_company_id bigint,
 p_period_start date,
 p_period_end date,
 p_timezone text,
 p_places jsonb,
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
 -- The entries of the day being walked, merged into the period's maps once.
 v_day_uc jsonb; v_day_ec jsonb;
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
 v_places jsonb; v_booked_map jsonb; v_split_places integer; v_split_scale integer;
 v_adjustments jsonb[] := '{}'; v_lines jsonb := '[]'::jsonb; v_totals jsonb := '[]'::jsonb;
BEGIN
 -- Decimals of each material's currency; NULL when p_places lacks the code.
 SELECT COALESCE(jsonb_object_agg(m.id::text, (p_places->>i.currency_code)::integer), '{}'::jsonb)
 INTO v_places
 FROM factory_inventory_materials m
 JOIN commerce_inventory_items i ON i.company_id = m.company_id AND i.id = m.item_id
 WHERE m.tenant_id = p_tenant_id AND m.company_id = p_company_id;
 -- What each stock entry of the period is booked at now.
 SELECT COALESCE(jsonb_object_agg(b.entry_id::text, b.booked::text), '{}'::jsonb)
 INTO v_booked_map
 FROM (
  SELECT c.transaction_entry_id AS entry_id, sum(c.extended_cost) AS booked
  FROM factory_inventory_cost_entries c
  JOIN factory_inventory_transactions t ON t.company_id = c.company_id AND t.id = c.transaction_id
  WHERE c.tenant_id = p_tenant_id AND c.company_id = p_company_id
    AND c.entry_kind <> 'landed_cost' AND c.counterpart_role IS NULL
    AND (t.effective_at AT TIME ZONE p_timezone)::date BETWEEN p_period_start AND p_period_end
  GROUP BY c.transaction_entry_id
 ) b;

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
  v_day_uc := '{}'::jsonb;
  v_day_ec := '{}'::jsonb;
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
     -- A return that follows its job's draws is priced after them, in 2b.
     AND NOT (p.follows_draws IS TRUE AND factory_inventory_follows_draws(p_company_id, e.id))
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
   v_ec := GREATEST(0::numeric, factory_inventory_stock_value(r_ent.basis_ec, (v_booked_map->>v_ekey)::numeric, (v_places->>v_mkey)::integer));
   v_uc := round(v_ec / r_ent.native_quantity, 12);
   v_cur_q := v_cur_q + r_ent.native_quantity;
   v_cur_v := CASE WHEN v_cur_q <= 0 THEN 0 ELSE GREATEST(0::numeric, v_cur_v + v_ec) END;
   v_pool_qty := jsonb_set(v_pool_qty, ARRAY[v_mkey], to_jsonb(v_cur_q::text));
   v_pool_val := jsonb_set(v_pool_val, ARRAY[v_mkey], to_jsonb(v_cur_v::text));
   IF v_cur_q > 0 THEN
    v_carry_uc := jsonb_set(v_carry_uc, ARRAY[v_mkey], to_jsonb(round(v_cur_v / v_cur_q, 12)::text));
   END IF;
   v_day_uc := jsonb_set(v_day_uc, ARRAY[v_ekey], to_jsonb(v_uc::text));
   v_day_ec := jsonb_set(v_day_ec, ARRAY[v_ekey], to_jsonb(v_ec::text));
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
   SELECT id, kind, effective_at, sort_order, settle_order, material_id, lc_kind, target_qty, target_amt, grni_sum, identity_id, booked_lc FROM (
    SELECT t.id, t.kind::text AS kind, t.effective_at, 0 AS sort_order, 0::bigint AS settle_order,
           NULL::bigint AS material_id, NULL::text AS lc_kind, 0::numeric AS target_qty,
           0::numeric AS target_amt, 0::numeric AS grni_sum, NULL::bigint AS identity_id,
           NULL::numeric AS booked_lc
    FROM factory_inventory_transactions t
    WHERE t.tenant_id = p_tenant_id AND t.company_id = p_company_id
      AND (t.kind IN ('transform', 'transfer', 'consumption', 'correction')
       OR (t.kind = 'output' AND EXISTS(
        SELECT 1 FROM factory_inventory_transaction_entries e
        JOIN factory_inventory_cost_entries p
          ON p.company_id = e.company_id AND p.transaction_entry_id = e.id AND p.entry_kind = 'posting'
        WHERE e.company_id = t.company_id AND e.transaction_id = t.id AND p.follows_draws
       )))
      AND (t.effective_at AT TIME ZONE p_timezone)::date = v_day
    UNION ALL
    SELECT lc.id, 'landed_cost'::text AS kind, lc.effective_at, 1 AS sort_order, lc.grni_cost_entry_id AS settle_order,
           lc.material_id, lc.kind AS lc_kind, lc.on_hand_quantity AS target_qty,
           lc.on_hand_amount AS target_amt, grni.extended_cost AS grni_sum, rcpt_e.identity_id,
           grni.extended_cost + COALESCE((
            SELECT v.extended_cost FROM factory_inventory_cost_entries v
            WHERE v.company_id = lc.company_id AND v.id = lc.variance_cost_entry_id
           ), 0) + COALESCE((
            SELECT sum(c.extended_cost) FROM factory_inventory_cost_entries c
            WHERE c.company_id = lc.company_id AND c.landed_cost_event_id = lc.id
           ), 0) AS booked_lc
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
      ELSE LEAST(r_tx.target_amt, factory_inventory_stock_value(r_tx.target_amt * v_avail_q / r_tx.target_qty, r_tx.booked_lc, (v_places->>v_mkey)::integer))
     END;
    ELSE
     v_net_lc := CASE
      WHEN v_avail_q <= 0 OR v_avail_v <= 0 OR r_tx.target_qty <= 0 OR r_tx.target_amt <= 0 THEN 0
      WHEN v_avail_q >= r_tx.target_qty THEN -LEAST(v_avail_v, r_tx.target_amt)
      ELSE -LEAST(v_avail_v, r_tx.target_amt, factory_inventory_stock_value(r_tx.target_amt * v_avail_q / r_tx.target_qty, -r_tx.booked_lc, (v_places->>v_mkey)::integer))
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
   ELSIF r_tx.kind IN ('transform', 'output') THEN
    -- An output here draws nothing: only its returns are priced.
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
      v_ec := GREATEST(-v_cur_v, LEAST(0::numeric, factory_inventory_stock_value(r_ent.native_quantity * v_uc, (v_booked_map->>v_ekey)::numeric, (v_places->>v_mkey)::integer)));
     END IF;
     v_cur_q := v_cur_q + r_ent.native_quantity;
     v_cur_v := CASE WHEN v_cur_q <= 0 THEN 0 ELSE GREATEST(0::numeric, v_cur_v + v_ec) END;
     v_pool_qty := jsonb_set(v_pool_qty, ARRAY[v_mkey], to_jsonb(v_cur_q::text));
     v_pool_val := jsonb_set(v_pool_val, ARRAY[v_mkey], to_jsonb(v_cur_v::text));
     v_carry_uc := jsonb_set(v_carry_uc, ARRAY[v_mkey], to_jsonb((CASE WHEN v_cur_q > 0 THEN round(v_cur_v / v_cur_q, 12) ELSE v_uc END)::text));
     v_day_uc := jsonb_set(v_day_uc, ARRAY[v_ekey], to_jsonb(v_uc::text));
     v_day_ec := jsonb_set(v_day_ec, ARRAY[v_ekey], to_jsonb(v_ec::text));
     v_iss_qty := jsonb_set(v_iss_qty, ARRAY[v_mkey], to_jsonb((COALESCE((v_iss_qty->>v_mkey)::numeric, 0) + r_ent.native_quantity)::text));
     v_iss_val := jsonb_set(v_iss_val, ARRAY[v_mkey], to_jsonb((COALESCE((v_iss_val->>v_mkey)::numeric, 0) + v_ec)::text));
     v_absorbed := v_absorbed + (-v_ec);
     IF r_ent.identity_id IS NOT NULL THEN
      v_lkey := r_ent.identity_id::text;
      v_lot_qty := jsonb_set(v_lot_qty, ARRAY[v_lkey], to_jsonb((COALESCE((v_lot_qty->>v_lkey)::numeric, 0) + r_ent.native_quantity)::text));
     END IF;
    END LOOP;

    -- Returns take their share of what the job's draws now cost.
    IF EXISTS(
     SELECT 1 FROM factory_inventory_transaction_entries e
     WHERE e.tenant_id = p_tenant_id AND e.company_id = p_company_id
       AND e.transaction_id = r_tx.id AND e.role = 'stock' AND e.native_quantity > 0
       AND factory_inventory_follows_draws(p_company_id, e.id)
    ) THEN
     FOR r_ent IN
      SELECT * FROM factory_inventory_return_amounts(p_tenant_id, p_company_id, r_tx.id, v_entry_ec || v_day_ec, v_places, p_prior_adjustments)
     LOOP
      v_mkey := r_ent.material_id::text;
      v_ekey := r_ent.entry_id::text;
      v_ec := COALESCE(r_ent.amount, (v_booked_map->>v_ekey)::numeric, 0);
      v_uc := round(v_ec / r_ent.native_quantity, 12);
      v_cur_q := COALESCE((v_pool_qty->>v_mkey)::numeric, 0) + r_ent.native_quantity;
      v_cur_v := COALESCE((v_pool_val->>v_mkey)::numeric, 0) + v_ec;
      v_pool_qty := jsonb_set(v_pool_qty, ARRAY[v_mkey], to_jsonb(v_cur_q::text));
      v_pool_val := jsonb_set(v_pool_val, ARRAY[v_mkey], to_jsonb(v_cur_v::text));
      IF v_cur_q > 0 THEN
       v_carry_uc := jsonb_set(v_carry_uc, ARRAY[v_mkey], to_jsonb(round(v_cur_v / v_cur_q, 12)::text));
      END IF;
      v_day_uc := jsonb_set(v_day_uc, ARRAY[v_ekey], to_jsonb(v_uc::text));
      v_day_ec := jsonb_set(v_day_ec, ARRAY[v_ekey], to_jsonb(v_ec::text));
      v_out_qty := jsonb_set(v_out_qty, ARRAY[v_mkey], to_jsonb((COALESCE((v_out_qty->>v_mkey)::numeric, 0) + r_ent.native_quantity)::text));
      v_out_val := jsonb_set(v_out_val, ARRAY[v_mkey], to_jsonb((COALESCE((v_out_val->>v_mkey)::numeric, 0) + v_ec)::text));
      IF r_ent.identity_id IS NOT NULL THEN
       v_lkey := r_ent.identity_id::text;
       v_lot_qty := jsonb_set(v_lot_qty, ARRAY[v_lkey], to_jsonb((COALESCE((v_lot_qty->>v_lkey)::numeric, 0) + r_ent.native_quantity)::text));
      END IF;
     END LOOP;
    END IF;

    SELECT count(DISTINCT i.currency_code)::integer, min(i.currency_code)
    INTO v_input_currencies, v_input_curr
    FROM factory_inventory_transaction_entries e
    JOIN factory_inventory_materials m ON m.company_id=e.company_id AND m.id=e.material_id
    JOIN commerce_inventory_items i ON i.company_id=m.company_id AND i.id=m.item_id
    WHERE e.tenant_id=p_tenant_id AND e.company_id=p_company_id
      AND e.transaction_id=r_tx.id AND e.role='stock' AND e.native_quantity < 0;

    SELECT COALESCE(sum(e.native_quantity) FILTER (WHERE NOT (v_day_ec ? e.id::text)), 0),
           count(*) FILTER (WHERE NOT (v_day_ec ? e.id::text)),
           min(i.currency_code) FILTER (WHERE NOT (v_day_ec ? e.id::text)),
           count(DISTINCT e.native_unit_id),
           count(*) FILTER (WHERE NOT (v_day_ec ? e.id::text)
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
     SELECT COALESCE(sum((v_day_ec->>(e.id::text))::numeric), 0)
     INTO v_explicit_out
     FROM factory_inventory_transaction_entries e
     JOIN factory_inventory_materials m ON m.company_id = e.company_id AND m.id = e.material_id
     JOIN commerce_inventory_items i ON i.company_id = m.company_id AND i.id = m.item_id
     WHERE e.tenant_id = p_tenant_id AND e.company_id = p_company_id
       AND e.transaction_id = r_tx.id AND e.role = 'stock' AND e.native_quantity > 0
       AND i.currency_code = v_derived_curr
       AND (v_day_ec ? (e.id::text));
     v_absorbed := GREATEST(0::numeric, v_absorbed - v_explicit_out);

     v_split_places := (p_places->>v_derived_curr)::integer;
     SELECT CASE WHEN v_split_places IS NULL OR bool_or(
              (v_booked_map->>(e.id::text))::numeric <> round((v_booked_map->>(e.id::text))::numeric, v_split_places)
            ) THEN 12 ELSE v_split_places END
     INTO v_split_scale
     FROM factory_inventory_transaction_entries e
     WHERE e.tenant_id=p_tenant_id AND e.company_id=p_company_id
       AND e.transaction_id=r_tx.id AND e.role='stock' AND e.native_quantity > 0
       AND NOT (v_day_ec ? e.id::text);
     v_cumulative_qty := 0;
     v_allocated := 0;
     FOR r_ent IN
      SELECT e.id AS entry_id, e.material_id, e.identity_id, e.native_quantity
      FROM factory_inventory_transaction_entries e
      WHERE e.tenant_id=p_tenant_id AND e.company_id=p_company_id
        AND e.transaction_id=r_tx.id AND e.role='stock' AND e.native_quantity > 0
        AND NOT (v_day_ec ? e.id::text)
      ORDER BY e.id
     LOOP
      v_mkey := r_ent.material_id::text;
      v_ekey := r_ent.entry_id::text;
      v_cumulative_qty := v_cumulative_qty + r_ent.native_quantity;
      v_cumulative_cost := round(v_absorbed * v_cumulative_qty / v_tot_derived_q, v_split_scale);
      v_ec := v_cumulative_cost - v_allocated;
      v_allocated := v_cumulative_cost;
      IF v_split_scale = 12 THEN
       v_ec := factory_inventory_stock_value(v_ec, (v_booked_map->>v_ekey)::numeric, v_split_places);
      END IF;
      v_uc := round(v_ec / r_ent.native_quantity, 12);
      v_cur_q := COALESCE((v_pool_qty->>v_mkey)::numeric, 0) + r_ent.native_quantity;
      v_cur_v := COALESCE((v_pool_val->>v_mkey)::numeric, 0) + v_ec;
      v_pool_qty := jsonb_set(v_pool_qty, ARRAY[v_mkey], to_jsonb(v_cur_q::text));
      v_pool_val := jsonb_set(v_pool_val, ARRAY[v_mkey], to_jsonb(v_cur_v::text));
      IF v_cur_q > 0 THEN
       v_carry_uc := jsonb_set(v_carry_uc, ARRAY[v_mkey], to_jsonb(round(v_cur_v / v_cur_q, 12)::text));
      END IF;
      v_day_uc := jsonb_set(v_day_uc, ARRAY[v_ekey], to_jsonb(v_uc::text));
      v_day_ec := jsonb_set(v_day_ec, ARRAY[v_ekey], to_jsonb(v_ec::text));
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
     v_ec := factory_inventory_stock_value(r_ent.native_quantity * v_uc, (v_booked_map->>v_ekey)::numeric, (v_places->>v_mkey)::integer);
     v_day_uc := jsonb_set(v_day_uc, ARRAY[v_ekey], to_jsonb(v_uc::text));
     v_day_ec := jsonb_set(v_day_ec, ARRAY[v_ekey], to_jsonb(v_ec::text));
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
      v_ec := GREATEST(-v_cur_v, LEAST(0::numeric, factory_inventory_stock_value(r_ent.native_quantity * v_uc, (v_booked_map->>v_ekey)::numeric, (v_places->>v_mkey)::integer)));
     END IF;
     v_cur_q := v_cur_q + r_ent.native_quantity;
     v_cur_v := CASE WHEN v_cur_q <= 0 THEN 0 ELSE GREATEST(0::numeric, v_cur_v + v_ec) END;
     v_pool_qty := jsonb_set(v_pool_qty, ARRAY[v_mkey], to_jsonb(v_cur_q::text));
     v_pool_val := jsonb_set(v_pool_val, ARRAY[v_mkey], to_jsonb(v_cur_v::text));
     v_carry_uc := jsonb_set(v_carry_uc, ARRAY[v_mkey], to_jsonb((CASE WHEN v_cur_q > 0 THEN round(v_cur_v / v_cur_q, 12) ELSE v_uc END)::text));
     v_day_uc := jsonb_set(v_day_uc, ARRAY[v_ekey], to_jsonb(v_uc::text));
     v_day_ec := jsonb_set(v_day_ec, ARRAY[v_ekey], to_jsonb(v_ec::text));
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
       AND NOT (v_day_ec ? (e.id::text))
     ORDER BY (e.native_quantity > 0) DESC, e.id
    LOOP
     v_mkey := r_ent.material_id::text;
     v_ekey := r_ent.entry_id::text;
     v_cur_q := COALESCE((v_pool_qty->>v_mkey)::numeric, 0);
     v_cur_v := COALESCE((v_pool_val->>v_mkey)::numeric, 0);
     v_ec := r_ent.explicit_extended_cost;
     v_uc := round(abs(v_ec / r_ent.native_quantity), 12);
     v_ec := factory_inventory_stock_value(v_ec, (v_booked_map->>v_ekey)::numeric, (v_places->>v_mkey)::integer);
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
     v_day_uc := jsonb_set(v_day_uc, ARRAY[v_ekey], to_jsonb(v_uc::text));
     v_day_ec := jsonb_set(v_day_ec, ARRAY[v_ekey], to_jsonb(v_ec::text));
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
  v_entry_uc := v_entry_uc || v_day_uc;
  v_entry_ec := v_entry_ec || v_day_ec;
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
   v_adjustments := array_append(v_adjustments, jsonb_build_object(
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
   v_adjustments := array_append(v_adjustments, jsonb_build_object(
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

 RETURN jsonb_build_object('lines', v_lines, 'adjustments', to_jsonb(v_adjustments), 'totals', v_totals);
END $$;
