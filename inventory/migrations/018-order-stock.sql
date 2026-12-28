-- The sales order panel looks up all deliveries for one order.
CREATE INDEX factory_inventory_delivery_deductions_order_idx
 ON factory_inventory_delivery_deductions(tenant_id, company_id, order_id)
 WHERE order_id IS NOT NULL;
