-- Puts back the orders 003-traveller-before.sql kept, each with the traveller
-- its own frozen routing version gives: no plan was recorded with these orders,
-- so quantity, unit, due date and instructions are empty.
DO $$
BEGIN
  IF to_regclass('factory_production_orders_kept') IS NULL THEN
    RETURN;
  END IF;
  DROP TABLE factory_production_orders;
  ALTER TABLE factory_production_orders_kept RENAME TO factory_production_orders;
  ALTER TABLE factory_production_orders ADD COLUMN traveller jsonb;
  UPDATE factory_production_orders o SET traveller = jsonb_build_object(
    'issuer', (
      SELECT CASE WHEN btrim(c.legal_name) <> '' THEN c.legal_name ELSE c.name END
      FROM companies c WHERE c.tenant_id = o.tenant_id AND c.id = o.company_id
    ),
    'quantity', NULL,
    'unit', NULL,
    'due_on', NULL,
    'operations', COALESCE((
      SELECT jsonb_agg(
        jsonb_build_object(
          'sequence', s.step->'sequence', 'code', s.step->'code', 'instructions', NULL
        ) ORDER BY (s.step->>'sequence')::bigint
      )
      FROM factory_routing_revisions r, jsonb_array_elements(r.operations) AS s(step)
      WHERE r.tenant_id = o.tenant_id AND r.company_id = o.company_id
        AND r.product_id = o.product_id AND r.version = o.routing_version
    ), '[]'::jsonb)
  );
  ALTER TABLE factory_production_orders
    ALTER COLUMN traveller SET NOT NULL,
    ADD CONSTRAINT factory_production_orders_traveller_check
      CHECK (jsonb_typeof(traveller) = 'object');
END $$;
