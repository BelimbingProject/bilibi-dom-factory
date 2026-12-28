use super::{invalid, negate, Error, MaterialTransaction, Planned, TransactionKind};

pub(super) fn restore_source_entries<'a>(
    kind: TransactionKind,
    entries: &mut [Planned],
    original: Option<&'a MaterialTransaction>,
    source_ids: &[i64],
    override_amounts: Option<&'a [String]>,
) -> Result<Vec<&'a str>, Error> {
    let original = original
        .filter(|tx| tx.kind == "consumption" && kind == TransactionKind::Correction)
        .ok_or_else(|| invalid("corrects_transaction_id", "must identify a stock issue"))?;
    if entries.len() != 2 * source_ids.len()
        || override_amounts.is_some_and(|amounts| amounts.len() != source_ids.len())
    {
        return Err(invalid("lines", "must match the original stock entries"));
    }
    let (pairs, _) = entries.as_chunks_mut::<2>();
    pairs
        .iter_mut()
        .zip(source_ids)
        .enumerate()
        .map(|(index, ([stock, counterpart], id))| {
            let source = original
                .entries
                .iter()
                .find(|entry| {
                    entry.id == *id
                        && entry.role == "stock"
                        && entry.native_quantity.starts_with('-')
                        && entry.identity_id == stock.identity_id
                        && entry.native_unit_id == stock.native_unit_id
                        && entry.recorded_unit_id == stock.recorded_unit_id
                        && entry.recorded_quantity == stock.recorded_quantity
                        && entry.conversion_id == stock.conversion_id
                })
                .ok_or(Error::TransactionEntryNotFound)?;
            stock.native_quantity = negate(&source.native_quantity);
            counterpart
                .native_quantity
                .clone_from(&source.native_quantity);
            match override_amounts {
                Some(amounts) => Ok(amounts[index].as_str()),
                None => Ok(source
                    .extended_cost
                    .as_deref()
                    .ok_or(Error::CorrectionCostRequired)?
                    .trim_start_matches('-')),
            }
        })
        .collect()
}
