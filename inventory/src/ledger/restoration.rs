use super::{invalid, negate, Error, MaterialTransaction, Planned, TransactionKind};

pub(super) fn restore_source_entries<'a>(
    kind: TransactionKind,
    entries: &mut [Planned],
    original: Option<&'a MaterialTransaction>,
    source_ids: &[i64],
    use_booked_cost: bool,
) -> Result<Vec<Option<&'a str>>, Error> {
    let original = original
        .filter(|tx| tx.kind == "consumption" && kind == TransactionKind::Correction)
        .ok_or_else(|| invalid("corrects_transaction_id", "must identify a stock issue"))?;
    if entries.len() != 2 * source_ids.len() {
        return Err(invalid("lines", "must match the original stock entries"));
    }
    entries
        .chunks_exact_mut(2)
        .zip(source_ids)
        .map(|(pair, id)| {
            let stock = &mut pair[0];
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
            pair[1].native_quantity.clone_from(&source.native_quantity);
            if use_booked_cost {
                Ok(Some(
                    source
                        .extended_cost
                        .as_deref()
                        .ok_or(Error::CorrectionCostRequired)?
                        .trim_start_matches('-'),
                ))
            } else {
                Ok(None)
            }
        })
        .collect()
}
