//! Display formatting for stock movement rows and locations.
use super::{
    posting::Catalog,
    valuation_shared::{format_quantity, quantity_with_unit},
};
use crate::{Entry, MaterialTransaction};
use bilibi_ui::{BuiltinColumn, ColumnType};

pub(super) struct MovementDisplay {
    pub(super) item: String,
    pub(super) quantity: String,
    pub(super) location: String,
}

pub(super) fn movement_columns() -> Vec<BuiltinColumn> {
    let mut when = BuiltinColumn::new("when", "When");
    when.kind = ColumnType::Date;
    vec![
        BuiltinColumn::new("company", "Company"),
        BuiltinColumn::new("movement", "Movement"),
        when,
        BuiltinColumn::new("kind", "Kind"),
        BuiltinColumn::new("item", "Item"),
        BuiltinColumn::new("quantity", "Quantity").right(),
        BuiltinColumn::new("location", "Location"),
        BuiltinColumn::new("evidence", "Source"),
    ]
}

/// Shows a location code and name without repeating when they match.
pub(super) fn format_location(code: &str, name: &str) -> String {
    let code = code.trim();
    let name = name.trim();
    if name.is_empty() {
        code.to_owned()
    } else if code.is_empty() || code.eq_ignore_ascii_case(name) {
        name.to_owned()
    } else {
        format!("{code} · {name}")
    }
}

/// Shows a material SKU and title without repeating when they match.
pub(super) fn format_material(sku: &str, title: &str) -> String {
    let sku = sku.trim();
    let title = title.trim();
    if title.is_empty() || sku.eq_ignore_ascii_case(title) {
        sku.to_owned()
    } else if sku.is_empty() {
        title.to_owned()
    } else {
        format!("{sku} · {title}")
    }
}

/// Shows a from-to route without repeating identical endpoints.
pub(super) fn format_route(from: &str, to: &str) -> String {
    let from = from.trim();
    let to = to.trim();
    if from.is_empty() {
        to.to_owned()
    } else if to.is_empty() || from.eq_ignore_ascii_case(to) {
        from.to_owned()
    } else {
        format!("{from} → {to}")
    }
}

/// Formats a quantity with its unit and an explicit `+` or `-` sign.
pub(super) fn signed_quantity_with_unit(raw: &str, unit_code: &str) -> String {
    let base = quantity_with_unit(raw, unit_code);
    let qty = format_quantity(raw);
    if qty == "0" || qty.starts_with('-') {
        base
    } else {
        format!("+{base}")
    }
}

/// Formats a quantity magnitude with its unit (no leading sign).
pub(super) fn unsigned_quantity_with_unit(raw: &str, unit_code: &str) -> String {
    let trimmed = raw.trim();
    let abs = trimmed.strip_prefix('-').unwrap_or(trimmed);
    quantity_with_unit(abs, unit_code)
}

pub(super) fn describe_movement(
    transaction: &MaterialTransaction,
    catalog: &Catalog,
) -> MovementDisplay {
    let stock: Vec<&Entry> = transaction
        .entries
        .iter()
        .filter(|entry| entry.role == "stock" && entry.item_id.is_some())
        .collect();
    if stock.is_empty() {
        let item = if transaction.evidence.trim().is_empty() {
            format!("Movement #{}", transaction.id)
        } else {
            transaction.evidence.clone()
        };
        return MovementDisplay {
            item,
            quantity: "—".into(),
            location: "—".into(),
        };
    }
    match transaction.kind.as_str() {
        "transfer" => describe_transfer(&stock, catalog),
        "transform" => describe_transform(&stock, catalog),
        _ => describe_directional(&stock, catalog),
    }
}

fn is_negative(raw: &str) -> bool {
    format_quantity(raw).starts_with('-')
}

fn abs_quantity(raw: &str) -> String {
    let trimmed = raw.trim();
    format_quantity(trimmed.strip_prefix('-').unwrap_or(trimmed))
}

fn entry_location(entry: &Entry, catalog: &Catalog) -> Option<String> {
    entry.location_id.map(|id| catalog.location_label(id))
}

fn push_unique(items: &mut Vec<String>, value: String) {
    if !value.is_empty()
        && !items
            .iter()
            .any(|existing| existing.eq_ignore_ascii_case(&value))
    {
        items.push(value);
    }
}

fn summarize_primary(items: &[String]) -> String {
    match items {
        [] => "—".into(),
        [only] => only.clone(),
        [first, rest @ ..] => format!("{first} (+{} more)", rest.len()),
    }
}

fn summarize_pair_or_more(items: &[String]) -> String {
    match items {
        [] => "—".into(),
        [only] => only.clone(),
        [first, second] => format!("{first}, {second}"),
        [first, rest @ ..] => format!("{first} (+{} more)", rest.len()),
    }
}

fn describe_transfer(stock: &[&Entry], catalog: &Catalog) -> MovementDisplay {
    let mut negs = Vec::new();
    let mut poss = Vec::new();
    for &entry in stock {
        if is_negative(&entry.native_quantity) {
            negs.push(entry);
        } else {
            poss.push(entry);
        }
    }
    let mut used_pos = vec![false; poss.len()];
    let mut items = Vec::new();
    let mut quantities = Vec::new();
    let mut routes = Vec::new();

    for neg in &negs {
        let Some(item_id) = neg.item_id else { continue };
        let neg_abs = abs_quantity(&neg.native_quantity);
        let matched = poss
            .iter()
            .enumerate()
            .find(|(idx, pos)| {
                !used_pos[*idx]
                    && pos.item_id == Some(item_id)
                    && abs_quantity(&pos.native_quantity) == neg_abs
            })
            .or_else(|| {
                poss.iter()
                    .enumerate()
                    .find(|(idx, pos)| !used_pos[*idx] && pos.item_id == Some(item_id))
            })
            .map(|(idx, _)| idx);
        let Some(pos_idx) = matched else {
            return describe_directional(stock, catalog);
        };
        used_pos[pos_idx] = true;
        let pos = poss[pos_idx];
        push_unique(&mut items, catalog.material_label(item_id));
        quantities.push(unsigned_quantity_with_unit(
            &pos.native_quantity,
            &catalog.unit_code(item_id),
        ));
        let from = entry_location(neg, catalog).unwrap_or_default();
        let to = entry_location(pos, catalog).unwrap_or_default();
        let route = format_route(&from, &to);
        push_unique(&mut routes, route);
    }

    if used_pos.iter().any(|used| !used) || quantities.is_empty() {
        return describe_directional(stock, catalog);
    }

    MovementDisplay {
        item: summarize_primary(&items),
        quantity: summarize_pair_or_more(&quantities),
        location: summarize_pair_or_more(&routes),
    }
}

fn describe_transform(stock: &[&Entry], catalog: &Catalog) -> MovementDisplay {
    let mut in_items = Vec::new();
    let mut out_items = Vec::new();
    let mut in_qtys = Vec::new();
    let mut out_qtys = Vec::new();
    let mut in_locs = Vec::new();
    let mut out_locs = Vec::new();

    for &entry in stock {
        let Some(item_id) = entry.item_id else {
            continue;
        };
        let qty = unsigned_quantity_with_unit(&entry.native_quantity, &catalog.unit_code(item_id));
        let loc = entry_location(entry, catalog).unwrap_or_default();
        if is_negative(&entry.native_quantity) {
            push_unique(&mut in_items, catalog.material_label(item_id));
            in_qtys.push(qty);
            push_unique(&mut in_locs, loc);
        } else {
            push_unique(&mut out_items, catalog.material_label(item_id));
            out_qtys.push(qty);
            push_unique(&mut out_locs, loc);
        }
    }

    let item = match (in_items.is_empty(), out_items.is_empty()) {
        (false, false) => format_route(
            &summarize_primary(&in_items),
            &summarize_primary(&out_items),
        ),
        (false, true) => summarize_primary(&in_items),
        (true, false) => summarize_primary(&out_items),
        (true, true) => "—".into(),
    };
    let quantity = match (in_qtys.is_empty(), out_qtys.is_empty()) {
        (false, false) => format!(
            "{} → {}",
            summarize_pair_or_more(&in_qtys),
            summarize_pair_or_more(&out_qtys)
        ),
        (false, true) => summarize_pair_or_more(&in_qtys),
        (true, false) => summarize_pair_or_more(&out_qtys),
        (true, true) => "—".into(),
    };
    let location = match (in_locs.is_empty(), out_locs.is_empty()) {
        (false, false) => {
            let from = summarize_pair_or_more(&in_locs);
            let to = summarize_pair_or_more(&out_locs);
            if from.eq_ignore_ascii_case(&to) {
                format!("At {to}")
            } else {
                format!("{from} → {to}")
            }
        }
        (false, true) => format!("From {}", summarize_pair_or_more(&in_locs)),
        (true, false) => format!("To {}", summarize_pair_or_more(&out_locs)),
        (true, true) => "—".into(),
    };

    MovementDisplay {
        item,
        quantity,
        location,
    }
}

fn describe_directional(stock: &[&Entry], catalog: &Catalog) -> MovementDisplay {
    let mut items = Vec::new();
    let mut quantities = Vec::new();
    let mut from_locs = Vec::new();
    let mut to_locs = Vec::new();

    for &entry in stock {
        let Some(item_id) = entry.item_id else {
            continue;
        };
        push_unique(&mut items, catalog.material_label(item_id));
        quantities.push(signed_quantity_with_unit(
            &entry.native_quantity,
            &catalog.unit_code(item_id),
        ));
        if let Some(loc) = entry_location(entry, catalog) {
            if is_negative(&entry.native_quantity) {
                push_unique(&mut from_locs, loc);
            } else {
                push_unique(&mut to_locs, loc);
            }
        }
    }

    let location = match (from_locs.is_empty(), to_locs.is_empty()) {
        (true, false) => format!("To {}", summarize_pair_or_more(&to_locs)),
        (false, true) => format!("From {}", summarize_pair_or_more(&from_locs)),
        (false, false) => {
            let from = summarize_pair_or_more(&from_locs);
            let to = summarize_pair_or_more(&to_locs);
            if from.eq_ignore_ascii_case(&to) {
                format!("At {to}")
            } else {
                format!("{from} → {to}")
            }
        }
        (true, true) => "—".into(),
    };

    MovementDisplay {
        item: summarize_primary(&items),
        quantity: summarize_pair_or_more(&quantities),
        location,
    }
}
