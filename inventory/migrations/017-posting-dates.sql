-- Posted deductions are frozen. Only recover dates supported by retained evidence.
ALTER TABLE factory_inventory_delivery_deductions ADD COLUMN delivered_at timestamptz;

UPDATE factory_inventory_delivery_deductions d
SET delivered_at = (
    SELECT e.recorded_at
    FROM base_events e
    WHERE e.tenant_id = d.tenant_id
      AND e.publisher = 'commerce/sales' AND e.name = 'commerce/sales.delivery_delivered'
      AND e.version IN (1, 2)
      AND e.payload->'company_id' = to_jsonb(d.company_id)
      AND e.payload->'delivery_id' = to_jsonb(d.delivery_id)
      AND e.payload #> '{lines,0,line_number}' = to_jsonb(d.line_number)
      AND jsonb_typeof(e.payload->'lines') = 'array'
      AND e.payload #> '{lines,1}' IS NULL
    ORDER BY e.id
    LIMIT 1
)
WHERE d.transaction_id IS NULL;

UPDATE factory_inventory_delivery_deductions
SET last_error = 'delivery_date_missing',
    error_message = 'Check the original delivery date with your accounts team before retrying.'
WHERE transaction_id IS NULL AND delivered_at IS NULL;

CREATE INDEX factory_inventory_receipts_order_line
 ON factory_inventory_purchase_receipts(tenant_id, company_id, order_line_id)
 WHERE status = 'posted';
CREATE INDEX factory_inventory_receipts_reversed
 ON factory_inventory_purchase_receipts(company_id, reverses_purchase_receipt_id)
 WHERE status = 'posted' AND reverses_purchase_receipt_id IS NOT NULL;
