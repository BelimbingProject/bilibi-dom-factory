-- Frozen posted returns predate entry allocation. Their stock movements
-- remain the record of how much was returned.
ALTER TABLE factory_inventory_sales_returns ADD COLUMN issue_allocations jsonb;
