-- Puts back the deductions 010-delivery-deduction-retry-before.sql kept, with
-- the columns, checks and index 010 gave the stand-in. Before 010 a deduction
-- with no unit of its own was in the material's native unit.
DO $$
BEGIN
  IF to_regclass('factory_inventory_delivery_deductions_kept') IS NULL THEN
    RETURN;
  END IF;
  DROP TABLE factory_inventory_delivery_deductions;
  ALTER TABLE factory_inventory_delivery_deductions_kept
    RENAME TO factory_inventory_delivery_deductions;
  ALTER TABLE factory_inventory_delivery_deductions DISABLE TRIGGER USER;
  ALTER TABLE factory_inventory_delivery_deductions
    ALTER COLUMN location_id DROP NOT NULL,
    ADD COLUMN unit_code varchar(32),
    ADD COLUMN last_error varchar(64),
    ADD COLUMN error_message text,
    ADD COLUMN updated_at timestamptz NOT NULL DEFAULT now();
  UPDATE factory_inventory_delivery_deductions d
  SET unit_code = u.code, updated_at = d.created_at
  FROM factory_inventory_materials m
  JOIN factory_inventory_units u ON u.company_id = m.company_id
  WHERE m.company_id = d.company_id AND m.item_id = d.item_id
    AND u.id = COALESCE(d.unit_id, m.native_unit_id);
  ALTER TABLE factory_inventory_delivery_deductions
    ALTER COLUMN unit_code SET NOT NULL,
    ADD CONSTRAINT factory_inventory_delivery_deductions_unit_code_shape
      CHECK(length(btrim(unit_code)) BETWEEN 1 AND 32),
    ADD CONSTRAINT factory_inventory_delivery_deductions_posted_shape
      CHECK(transaction_id IS NULL OR (location_id IS NOT NULL AND last_error IS NULL AND error_message IS NULL));
  CREATE INDEX factory_inventory_delivery_deductions_pending_index
    ON factory_inventory_delivery_deductions(tenant_id,company_id,id DESC)
    WHERE transaction_id IS NULL;
  ALTER TABLE factory_inventory_delivery_deductions ENABLE TRIGGER USER;
END $$;
