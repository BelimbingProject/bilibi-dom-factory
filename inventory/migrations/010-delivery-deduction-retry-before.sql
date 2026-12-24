-- 010 adds a required unit code to delivery deductions, so it cannot run once
-- one is recorded. It is applied on live databases and never changes, so an
-- empty table of the same shape stands in while it runs, and
-- 010-delivery-deduction-retry-after.sql gives the kept rows their columns.
-- Nothing happens where 010 has run or there are no deductions.
DO $$
BEGIN
  IF NOT EXISTS (
    SELECT 1 FROM pg_attribute
    WHERE attrelid = 'factory_inventory_delivery_deductions'::regclass AND attname = 'unit_code'
  ) AND EXISTS (SELECT 1 FROM factory_inventory_delivery_deductions) THEN
    ALTER TABLE factory_inventory_delivery_deductions
      RENAME TO factory_inventory_delivery_deductions_kept;
    CREATE TABLE factory_inventory_delivery_deductions
      (LIKE factory_inventory_delivery_deductions_kept INCLUDING ALL);
  END IF;
END $$;
