-- 003 adds a required traveller to production orders, so it cannot run once an
-- order exists. It is applied on live databases and never changes, so an empty
-- table of the same shape stands in while it runs, and 003-traveller-after.sql
-- gives the kept orders their travellers. Nothing happens where 003 has run or
-- there are no orders.
DO $$
BEGIN
  IF NOT EXISTS (
    SELECT 1 FROM pg_attribute
    WHERE attrelid = 'factory_production_orders'::regclass AND attname = 'traveller'
  ) AND EXISTS (SELECT 1 FROM factory_production_orders) THEN
    ALTER TABLE factory_production_orders RENAME TO factory_production_orders_kept;
    CREATE TABLE factory_production_orders
      (LIKE factory_production_orders_kept INCLUDING ALL);
  END IF;
END $$;
