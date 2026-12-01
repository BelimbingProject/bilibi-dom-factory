-- Production order lifecycle status, version fence, and stage timestamps.
ALTER TABLE factory_production_orders
 ADD COLUMN status varchar(32) NOT NULL DEFAULT 'created'
  CHECK (status IN ('created', 'released', 'started', 'ended')),
 ADD COLUMN version integer NOT NULL DEFAULT 1 CHECK (version > 0),
 ADD COLUMN released_at timestamptz,
 ADD COLUMN started_at timestamptz,
 ADD COLUMN ended_at timestamptz;

CREATE INDEX factory_production_orders_status_index
 ON factory_production_orders(tenant_id, company_id, status, id DESC);
