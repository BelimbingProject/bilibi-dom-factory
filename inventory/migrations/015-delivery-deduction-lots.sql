-- Optional explicit lot allocations carried on commerce/sales.delivery_delivered lines.
-- NULL means resolve oldest available lot(s) first, then unidentified stock.
ALTER TABLE factory_inventory_delivery_deductions
 ADD COLUMN lots jsonb
  CONSTRAINT factory_inventory_delivery_deductions_lots_shape
   CHECK(lots IS NULL OR jsonb_typeof(lots) = 'array');
