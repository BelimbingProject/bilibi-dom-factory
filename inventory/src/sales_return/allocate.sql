-- The material is locked. Allocate in posting order, within the named lot
-- when supplied. A return lot need not be the lot that covered its cost.
WITH RECURSIVE prior AS (
    SELECT * FROM factory_inventory_sales_returns
    WHERE tenant_id=$1 AND company_id=$2 AND order_id=$3 AND product_id=$4
      AND resolved_item_id=$5 AND status='posted'
), corrections(delivery, id) AS (
    -- Ledger corrections of a delivery deduction, and corrections of those.
    -- A return's own movements are counted below instead.
    SELECT d.transaction_id, t.id
    FROM factory_inventory_delivery_deductions d
    JOIN factory_inventory_transactions t
      ON t.tenant_id=$1 AND t.company_id=$2 AND t.corrects_transaction_id=d.transaction_id
    WHERE d.tenant_id=$1 AND d.company_id=$2 AND d.order_id=$3 AND d.product_id=$4 AND d.item_id=$5
      AND t.kind='correction' AND t.sales_return_id IS NULL
      AND NOT EXISTS (SELECT 1 FROM prior p WHERE t.id=p.transaction_id
          OR t.request_id=p.event_key || ':' || t.corrects_transaction_id)
    UNION
    SELECT c.delivery, t.id
    FROM corrections c
    JOIN factory_inventory_transactions t
      ON t.tenant_id=$1 AND t.company_id=$2 AND t.corrects_transaction_id=c.id AND t.kind='correction'
), corrected AS (
    SELECT c.delivery, e.identity_id, sum(e.native_quantity) AS qty
    FROM corrections c
    JOIN factory_inventory_transaction_entries e
      ON e.tenant_id=$1 AND e.company_id=$2 AND e.transaction_id=c.id
     AND e.role='stock' AND e.material_id=$6
    GROUP BY c.delivery, e.identity_id
), issues AS (
    SELECT e.id, e.transaction_id, t.effective_at, e.identity_id, i.code,
           -e.native_quantity AS issued, e.native_unit_id, e.recorded_unit_id,
           e.recorded_quantity, cv.version, COALESCE(cv.factor, 1) AS factor,
           d.unit_id, d.quantity AS delivered,
           sum(-e.native_quantity) OVER (PARTITION BY e.transaction_id) AS delivery_native,
           (SELECT abs(sum(c.extended_cost)) FROM factory_inventory_cost_entries c
            WHERE c.tenant_id=$1 AND c.company_id=$2 AND c.transaction_entry_id=e.id
              AND c.entry_kind<>'landed_cost' AND c.counterpart_role IS NULL) AS booked
    FROM factory_inventory_delivery_deductions d
    JOIN factory_inventory_transactions t
      ON t.tenant_id=$1 AND t.company_id=$2 AND t.id=d.transaction_id
    JOIN factory_inventory_transaction_entries e
      ON e.tenant_id=$1 AND e.company_id=$2 AND e.transaction_id=t.id
     AND e.role='stock' AND e.native_quantity<0
    LEFT JOIN factory_inventory_identities i
      ON i.tenant_id=$1 AND i.company_id=$2 AND i.id=e.identity_id
    LEFT JOIN factory_inventory_unit_conversions cv
      ON cv.tenant_id=$1 AND cv.company_id=$2 AND cv.id=e.conversion_id
    WHERE d.tenant_id=$1 AND d.company_id=$2 AND d.order_id=$3 AND d.product_id=$4 AND d.item_id=$5
), put_back AS (
    -- A delivery's net correction comes off what it can return, charged to
    -- the lots that got stock back first. It never adds to what it delivered.
    SELECT i.*, least(issued, greatest(0, c.qty)) AS lot_back,
           greatest(0, (SELECT sum(qty) FROM corrected x WHERE x.delivery=i.transaction_id)) AS back
    FROM issues i
    LEFT JOIN corrected c
      ON c.delivery=i.transaction_id AND c.identity_id IS NOT DISTINCT FROM i.identity_id
), lot_first AS (
    SELECT p.*, least(lot_back, greatest(0, back + lot_back -
             sum(lot_back) OVER (PARTITION BY transaction_id ORDER BY id))) AS own_lot
    FROM put_back p
), still_out AS (
    SELECT l.*, own_lot + least(issued-own_lot, greatest(0, back -
             sum(own_lot) OVER (PARTITION BY transaction_id) + issued-own_lot -
             sum(issued-own_lot) OVER (PARTITION BY transaction_id ORDER BY id))) AS reversed
    FROM lot_first l
), allocated AS (
    SELECT a.id, sum(a.quantity) AS used, sum(a.basis) AS restored
    FROM prior p, jsonb_to_recordset(p.issue_allocations) a(id bigint, quantity numeric, basis numeric)
    GROUP BY a.id
), legacy AS (
    -- Older returns have only movement links. Match by lot first, then
    -- charge the unmatched balance against unidentified stock first.
    SELECT e.identity_id, sum(e.native_quantity) AS qty
    FROM prior p
    JOIN factory_inventory_transactions t ON t.tenant_id=$1 AND t.company_id=$2
     AND (t.sales_return_id=p.id OR t.id=p.transaction_id
          OR t.request_id=p.event_key || ':' || t.corrects_transaction_id)
    JOIN factory_inventory_transaction_entries e
      ON e.tenant_id=$1 AND e.company_id=$2 AND e.transaction_id=t.id AND e.role='stock'
    WHERE p.issue_allocations IS NULL GROUP BY e.identity_id
), matched AS (
    SELECT i.*, least(issued-reversed, greatest(0, l.qty + issued-reversed -
             sum(issued-reversed) OVER (PARTITION BY i.identity_id ORDER BY i.id))) AS direct
    FROM still_out i LEFT JOIN legacy l ON l.identity_id=i.identity_id
), history AS (
    SELECT m.*, direct + least(issued-reversed-direct, greatest(0,
             (SELECT sum(qty) FROM legacy) - sum(direct) OVER () + issued-reversed-direct -
             sum(issued-reversed-direct) OVER (ORDER BY identity_id IS NOT NULL, id))) AS old_qty
    FROM matched m
), balances AS (
    SELECT h.*, issued-reversed-old_qty-COALESCE(a.used,0) AS available,
           booked-round(booked*(reversed+old_qty)/issued,$10)-COALESCE(a.restored,0) AS remaining,
           CASE WHEN recorded_unit_id=$7::bigint THEN factor
                WHEN unit_id=$7 THEN delivery_native/delivered
                ELSE COALESCE((SELECT factor FROM factory_inventory_unit_conversions
                    WHERE tenant_id=$1 AND company_id=$2 AND material_id=$6 AND unit_id=$7
                    ORDER BY version DESC LIMIT 1),1) END AS per_unit
    FROM history h LEFT JOIN allocated a USING(id)
), capacity AS (
    SELECT *, CASE WHEN available=issued AND recorded_unit_id=$7 THEN recorded_quantity
                   ELSE round(available/per_unit,12) END AS units FROM balances
    WHERE available>0 AND ($8::bigint IS NULL OR identity_id=$8)
), choice AS (
    SELECT count(DISTINCT identity_id)=1 AND sum(units) FILTER (WHERE identity_id IS NOT NULL)>=$9::text::numeric AS single,
           bool_and(identity_id IS NOT NULL AND available=issued) AND sum(units)=$9::text::numeric
             AND NOT EXISTS (SELECT 1 FROM prior) AS full_undo
    FROM capacity
), candidates AS (
    SELECT *, ($11 AND (single OR full_undo)) AS correct,
           sum(units) OVER (ORDER BY identity_id IS NOT NULL,id) AS through_units,
           sum(units) OVER () AS total_units
    FROM capacity CROSS JOIN choice
    WHERE NOT ($11 AND COALESCE(single,false)) OR identity_id IS NOT NULL
), slices AS (
    SELECT *, CASE WHEN through_units <= $9::text::numeric THEN available
                   ELSE round(($9::text::numeric-through_units+units)*per_unit,12) END AS take
    FROM candidates WHERE through_units-units<$9::text::numeric AND total_units>=$9::text::numeric
), amounts AS (
    SELECT *, greatest(0,round(remaining*take/available,$10)) AS basis,
           sum(take) OVER (ORDER BY id) AS cumulative, sum(take) OVER () AS total,
           round(take/factor,12) AS recorded
    FROM slices
), priced AS (
    SELECT *, round(round(total*$12::numeric,$10)*cumulative/total,$10) AS through_price
    FROM amounts WHERE NOT EXISTS (SELECT 1 FROM amounts WHERE take<=0 OR take>available OR booked IS NULL)
      -- A delivery corrected after its goods came back has less than nothing
      -- left, which the order's other deliveries do not make up.
      AND total<=(SELECT sum(available) FROM balances)
), lines AS (
    SELECT *, COALESCE(through_price-lag(through_price,1,0::numeric) OVER (ORDER BY id),basis) AS price,
           CASE WHEN take=issued THEN recorded_quantity
                WHEN round(recorded*factor,12)=take THEN recorded END AS original
    FROM priced
)
SELECT id, transaction_id, effective_at, identity_id, code, correct, correct AND full_undo AS whole_undo,
       CASE WHEN original IS NULL THEN native_unit_id ELSE recorded_unit_id END AS unit,
       CASE WHEN original IS NOT NULL THEN version END AS conversion,
       COALESCE(original,take)::text AS quantity, price::text AS amount,
       jsonb_build_object('id',id,'quantity',take::text,'basis',basis::text) AS allocation,
       total::text AS native_total, sum(price) OVER ()::text AS total_price
FROM lines ORDER BY id
