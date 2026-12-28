ALTER TABLE factory_inventory_sales_returns
 ADD CONSTRAINT factory_inventory_sales_returns_scope_unique UNIQUE(tenant_id, company_id, id);

ALTER TABLE factory_inventory_transactions
 ADD COLUMN sales_return_id bigint,
 ADD CONSTRAINT factory_inventory_transactions_sales_return_foreign
  FOREIGN KEY(tenant_id, company_id, sales_return_id)
  REFERENCES factory_inventory_sales_returns(tenant_id, company_id, id) ON DELETE RESTRICT;

CREATE INDEX factory_inventory_transactions_sales_return_index
 ON factory_inventory_transactions(tenant_id, company_id, sales_return_id)
 WHERE sales_return_id IS NOT NULL;
