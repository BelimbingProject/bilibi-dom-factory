-- Keep unposted delivery deductions retryable until a stock transaction posts.
-- Once transaction_id is set, the row is frozen and never deducted again.
ALTER TABLE factory_inventory_delivery_deductions
 ALTER COLUMN location_id DROP NOT NULL,
 ADD COLUMN unit_code varchar(32) NOT NULL,
 ADD COLUMN last_error varchar(64),
 ADD COLUMN error_message text,
 ADD COLUMN updated_at timestamptz NOT NULL DEFAULT now(),
 ADD CONSTRAINT factory_inventory_delivery_deductions_unit_code_shape
  CHECK(length(btrim(unit_code)) BETWEEN 1 AND 32),
 ADD CONSTRAINT factory_inventory_delivery_deductions_posted_shape
  CHECK(transaction_id IS NULL OR (location_id IS NOT NULL AND last_error IS NULL AND error_message IS NULL));

CREATE INDEX factory_inventory_delivery_deductions_pending_index
 ON factory_inventory_delivery_deductions(tenant_id,company_id,id DESC)
 WHERE transaction_id IS NULL;

CREATE OR REPLACE FUNCTION factory_inventory_delivery_deduction_freeze() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
 IF TG_OP = 'DELETE' OR TG_OP = 'TRUNCATE' THEN
  RAISE EXCEPTION 'a delivery deduction cannot be deleted' USING ERRCODE = 'restrict_violation';
 END IF;
 IF OLD.transaction_id IS NOT NULL THEN
  RAISE EXCEPTION 'a delivery deduction is frozen once posted' USING ERRCODE = 'restrict_violation';
 END IF;
 IF (NEW.tenant_id, NEW.company_id, NEW.delivery_id, NEW.line_number, NEW.created_at)
    IS DISTINCT FROM
    (OLD.tenant_id, OLD.company_id, OLD.delivery_id, OLD.line_number, OLD.created_at)
 THEN
  RAISE EXCEPTION 'a delivery deduction identity is immutable' USING ERRCODE = 'restrict_violation';
 END IF;
 RETURN NEW;
END $$;
