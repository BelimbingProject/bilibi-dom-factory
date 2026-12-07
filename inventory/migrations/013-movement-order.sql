-- `list_stock_movements` pages a company's ledger by effective time.
CREATE INDEX factory_inventory_transactions_effective_index
    ON factory_inventory_transactions(company_id, effective_at, id);
