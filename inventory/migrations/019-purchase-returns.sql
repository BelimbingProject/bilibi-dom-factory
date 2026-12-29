-- Receipt, reversal and purchase return lines share one immutable inbox.
-- For a return the document id, number and line id belong to Purchasing.
-- Only Receiving publishes the posting, line numbers and order details.
ALTER TABLE factory_inventory_purchase_receipts
 DROP CONSTRAINT factory_inventory_purchase_receipts_kind,
 DROP CONSTRAINT factory_inventory_purchase_receipts_reversal,
 ALTER COLUMN posting_id DROP NOT NULL,
 ALTER COLUMN line_number DROP NOT NULL,
 ALTER COLUMN order_number DROP NOT NULL,
 ALTER COLUMN order_line_number DROP NOT NULL,
 ALTER COLUMN supplier_id DROP NOT NULL,
 ALTER COLUMN received_on DROP NOT NULL,
 ALTER COLUMN ordered_quantity DROP NOT NULL,
 ADD CONSTRAINT factory_inventory_purchase_receipts_source CHECK (
   (kind IN ('receipt','reversal') AND (kind='reversal') = (reverses_receipt_id IS NOT NULL)
    AND posting_id IS NOT NULL AND line_number IS NOT NULL AND order_number IS NOT NULL
    AND order_line_number IS NOT NULL AND supplier_id IS NOT NULL
    AND received_on IS NOT NULL AND ordered_quantity IS NOT NULL)
   OR (kind='return' AND reverses_receipt_id IS NULL AND line_number IS NULL
       AND received_quantity > 0 AND rejected_quantity = 0)
 );

-- Null line numbers leave Receiving's unique document/line constraint intact.
CREATE UNIQUE INDEX factory_inventory_purchase_returns_line
 ON factory_inventory_purchase_receipts(tenant_id,company_id,receipt_id,receipt_line_id)
 WHERE kind='return';
CREATE INDEX factory_inventory_purchase_receipts_order_line
 ON factory_inventory_purchase_receipts(tenant_id,company_id,order_id,order_line_id);
CREATE INDEX factory_inventory_purchase_receipts_source_receipt
 ON factory_inventory_purchase_receipts(tenant_id,company_id,reverses_purchase_receipt_id)
 WHERE status='posted' AND reverses_purchase_receipt_id IS NOT NULL;
