-- A delivered or received line is final. Preserve every staged event because
-- append-only WIP relief entries can reference even a second publication.
ALTER TABLE factory_production_sales_deliveries
 ADD COLUMN is_replay boolean NOT NULL DEFAULT false;

WITH publications AS (
 SELECT id, row_number() OVER (
  PARTITION BY tenant_id, company_id, kind, document_id, line_number
  ORDER BY id
 ) AS occurrence
 FROM factory_production_sales_deliveries
)
UPDATE factory_production_sales_deliveries d
 SET is_replay = true
 FROM publications p
 WHERE d.id = p.id AND p.occurrence > 1;

CREATE UNIQUE INDEX factory_production_sales_document_line_unique
 ON factory_production_sales_deliveries(tenant_id, company_id, kind, document_id, line_number)
 WHERE NOT is_replay;
