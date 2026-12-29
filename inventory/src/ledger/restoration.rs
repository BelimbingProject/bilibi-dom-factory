use super::{invalid, Error, MaterialTransaction, Planned, TransactionKind};

// The return resolver allocates the booked money and selects an exact
// observation for each slice before posting. Never expand a slice to the
// original entry's full quantity.
pub(super) fn restore_source_entries<'a>(
    kind: TransactionKind,
    entries: &[Planned],
    original: Option<&'a MaterialTransaction>,
    source_ids: &[i64],
    amounts: Option<&'a [String]>,
) -> Result<Vec<&'a str>, Error> {
    if amounts.is_some_and(|amounts| entries.len() != 2 * amounts.len()) {
        return Err(invalid("lines", "must match the allocated amounts"));
    }
    if kind == TransactionKind::Receipt && source_ids.is_empty() {
        return Ok(amounts
            .ok_or(Error::CorrectionCostRequired)?
            .iter()
            .map(String::as_str)
            .collect());
    }
    let original = original
        .filter(|tx| tx.kind == "consumption" && kind == TransactionKind::Correction)
        .ok_or_else(|| invalid("corrects_transaction_id", "must identify a stock issue"))?;
    if entries.len() != 2 * source_ids.len() {
        return Err(invalid("lines", "must match the original stock entries"));
    }
    let mut restored = Vec::with_capacity(source_ids.len());
    for (pair, id) in entries.chunks_exact(2).zip(source_ids) {
        let stock = &pair[0];
        let source = original
            .entries
            .iter()
            .find(|entry| {
                entry.id == *id
                    && entry.role == "stock"
                    && entry.native_quantity.starts_with('-')
                    && entry.identity_id == stock.identity_id
                    && entry.native_unit_id == stock.native_unit_id
                    && ((entry.recorded_unit_id == stock.recorded_unit_id
                        && entry.conversion_id == stock.conversion_id
                        && stock.recorded_quantity <= entry.recorded_quantity)
                        || stock.recorded_unit_id == Some(entry.native_unit_id))
            })
            .ok_or(Error::TransactionEntryNotFound)?;
        // A preceding correction can revalue a later issue in this same
        // transaction. Read each whole undo at the point of posting.
        restored.push(match amounts {
            Some(values) => values[restored.len()].as_str(),
            None if source.native_quantity.strip_prefix('-')
                == Some(stock.native_quantity.as_str()) =>
            {
                source
                    .extended_cost
                    .as_deref()
                    .ok_or(Error::CorrectionCostRequired)?
                    .trim_start_matches('-')
            }
            None => return Err(Error::CorrectionCostRequired),
        });
    }
    Ok(restored)
}
