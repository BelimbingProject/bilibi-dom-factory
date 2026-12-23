-- Where an order was created. An imported order keeps its stage and is not
-- released here. Existing rows stay live unless every recorded execution was
-- an import.
ALTER TABLE factory_production_orders
 ADD COLUMN origin varchar(16) NOT NULL DEFAULT 'live'
  CHECK (origin IN ('live', 'import'));

UPDATE factory_production_orders AS orders
   SET origin = 'import'
 WHERE EXISTS (
         SELECT 1 FROM factory_operation_executions AS runs
          WHERE runs.tenant_id = orders.tenant_id
            AND runs.company_id = orders.company_id
            AND runs.order_id = orders.id
       )
   AND NOT EXISTS (
         SELECT 1 FROM factory_operation_executions AS runs
          WHERE runs.tenant_id = orders.tenant_id
            AND runs.company_id = orders.company_id
            AND runs.order_id = orders.id
            AND runs.source <> 'import'
       );
