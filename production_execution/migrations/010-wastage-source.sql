-- Historical captures identify a material and bin but not the run side.
ALTER TABLE factory_wastage_records ADD COLUMN source_entry_id bigint;
