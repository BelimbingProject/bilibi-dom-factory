ALTER TABLE factory_production_sales_deliveries ADD COLUMN occurred_at timestamptz;

-- Retain the staging time as the best available evidence for a purged event.
UPDATE factory_production_sales_deliveries d
 SET occurred_at = COALESCE((
   SELECT e.recorded_at FROM base_events e
   WHERE e.tenant_id=d.tenant_id AND e.id=d.event_id AND e.event_key=d.event_key
     AND e.publisher='commerce/sales'
 ), d.recorded_at);

ALTER TABLE factory_production_sales_deliveries ALTER COLUMN occurred_at SET NOT NULL;
