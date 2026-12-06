-- Accounting event metadata on the inventory catalog:
--   * optional inventory account role on material types (group default) and
--     materials (per-material override)
--   * optional default cost center on stock locations for non-production
--     movements
-- All columns are nullable so existing catalog rows continue to fall back
-- cleanly (finished_yields -> finished_goods, otherwise raw_material; no cost
-- center when unset).

ALTER TABLE factory_inventory_material_types
  ADD COLUMN inventory_role varchar(32)
  CHECK (inventory_role IS NULL OR inventory_role IN ('raw_material', 'work_in_progress', 'finished_goods'));

ALTER TABLE factory_inventory_materials
  ADD COLUMN inventory_role varchar(32)
  CHECK (inventory_role IS NULL OR inventory_role IN ('raw_material', 'work_in_progress', 'finished_goods'));

ALTER TABLE factory_inventory_locations
  ADD COLUMN cost_center varchar(64)
  CHECK (cost_center IS NULL OR (cost_center = btrim(cost_center) AND length(cost_center) BETWEEN 1 AND 64));
