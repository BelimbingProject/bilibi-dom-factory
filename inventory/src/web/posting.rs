//! Shared receipt, transfer, issue and count forms. Each submit event calls
//! the same agent contract the AI door uses.
use super::{
    event,
    valuation_shared::{contract_call, next_request_id, ModalErrors},
    Ctx, Notice,
};
use bilibi_database::{Db, Error, Result};
use bilibi_ui::{choices, params, Choice};
use serde_json::{json, Map, Value};

pub(super) use super::posting_catalog::{kind_label, movement_label, movement_summary, Catalog};
use super::posting_location::commit_location;
pub(super) use super::posting_location::{LocationForm, LOCATION_FIELDS};

pub(super) const POST_FIELDS: &[(&str, &str, &str)] = &[
    ("item_id", "posting_item_id", "Material"),
    ("quantity", "posting_quantity", "Quantity"),
    ("location_id", "posting_location_id", "Location"),
    (
        "from_location_id",
        "posting_from_location_id",
        "From location",
    ),
    ("to_location_id", "posting_to_location_id", "To location"),
    ("identity_id", "posting_identity_id", "Lot or unit"),
    ("identity_code", "posting_identity_code", "Lot or unit code"),
    ("evidence", "posting_evidence", "Source reference"),
    ("reason", "posting_reason", "Reason"),
    (
        "counted_quantity",
        "posting_counted_quantity",
        "Counted quantity",
    ),
    (
        "corrects_transaction_id",
        "posting_corrects_transaction_id",
        "Movement to correct",
    ),
    ("unit_cost", "posting_unit_cost", "Unit cost"),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PostAction {
    Receipt,
    Transfer,
    Issue,
    Count,
}

impl PostAction {
    pub(super) fn title(self) -> &'static str {
        match self {
            Self::Receipt => "Receive stock",
            Self::Transfer => "Transfer stock",
            Self::Issue => "Issue stock",
            Self::Count => "Record a count",
        }
    }

    pub(super) fn event(self) -> &'static str {
        match self {
            Self::Receipt => "record_receipt",
            Self::Transfer => "record_transfer",
            Self::Issue => "record_consumption",
            Self::Count => "record_count",
        }
    }

    pub(super) fn contract(self) -> &'static str {
        match self {
            Self::Receipt => "factory.inventory.receipt.record",
            Self::Transfer => "factory.inventory.transfer.record",
            Self::Issue => "factory.inventory.consumption.record",
            Self::Count => "factory.inventory.correction.record",
        }
    }

    pub(super) fn saved(self) -> &'static str {
        match self {
            Self::Receipt => "Receipt recorded.",
            Self::Transfer => "Transfer recorded.",
            Self::Issue => "Issue recorded.",
            Self::Count => "Count recorded.",
        }
    }

    pub(super) fn observation(self) -> &'static str {
        match self {
            Self::Receipt => "measured",
            Self::Transfer | Self::Issue => "declared",
            Self::Count => "counted",
        }
    }
}

#[derive(Clone, Debug, Default)]
pub(super) struct Preset {
    pub(super) item_id: Option<i64>,
    pub(super) location_id: Option<i64>,
    pub(super) from_location_id: Option<i64>,
    pub(super) identity_id: Option<i64>,
    pub(super) corrects_transaction_id: Option<i64>,
}

#[derive(Clone, Debug)]
pub(super) struct PostForm {
    pub(super) action: PostAction,
    pub(super) item_id: String,
    pub(super) item_query: String,
    pub(super) quantity: String,
    pub(super) location_id: String,
    pub(super) from_location_id: String,
    pub(super) to_location_id: String,
    pub(super) identity_id: String,
    pub(super) identity_query: String,
    pub(super) identity_kind: String,
    pub(super) identity_code: String,
    pub(super) observation: String,
    pub(super) unit_cost: String,
    pub(super) evidence: String,
    pub(super) reason: String,
    pub(super) counted_quantity: String,
    pub(super) corrects_transaction_id: String,
    pub(super) movement_query: String,
    pub(super) book_quantity: String,
    pub(super) book_unit: String,
    pub(super) errors: ModalErrors,
}

impl PostForm {
    pub(super) fn open(action: PostAction, preset: Preset) -> Self {
        let id = |value: Option<i64>| value.map(|n| n.to_string()).unwrap_or_default();
        Self {
            action,
            item_id: id(preset.item_id),
            item_query: String::new(),
            quantity: String::new(),
            location_id: id(preset.location_id),
            from_location_id: id(preset.from_location_id.or(preset.location_id)),
            to_location_id: String::new(),
            identity_id: id(preset.identity_id),
            identity_query: String::new(),
            identity_kind: "lot".into(),
            identity_code: String::new(),
            observation: action.observation().into(),
            unit_cost: String::new(),
            evidence: String::new(),
            reason: String::new(),
            counted_quantity: String::new(),
            corrects_transaction_id: id(preset.corrects_transaction_id),
            movement_query: String::new(),
            book_quantity: String::new(),
            book_unit: String::new(),
            errors: ModalErrors::default(),
        }
    }
}

fn identity_matches_item(catalog: &Catalog, identity_id: &str, item_id: Option<i64>) -> bool {
    let (Some(item), Some(id)) = (item_id, params::positive_id(Some(identity_id))) else {
        return false;
    };
    catalog
        .identities
        .iter()
        .any(|row| row.identity.id == id && row.identity.item_id == item)
}

fn movement_matches_item(catalog: &Catalog, transaction_id: &str, item_id: Option<i64>) -> bool {
    let (Some(item), Some(id)) = (item_id, params::positive_id(Some(transaction_id))) else {
        return false;
    };
    catalog
        .transactions
        .iter()
        .any(|tx| tx.id == id && tx.entries.iter().any(|entry| entry.item_id == Some(item)))
}

async fn fill_choices(
    catalog: &mut Catalog,
    db: &Db,
    ctx: &Ctx<'_>,
    form: &PostForm,
    notice: &mut Notice,
) -> Result<()> {
    if let Some(company_id) = ctx.desk {
        catalog
            .fill_posting(db, ctx, company_id, form, notice)
            .await?;
    }
    Ok(())
}

/// Applies posted fields to `form` and returns `true` when any chooser input changed.
fn take_form(form: &mut PostForm, catalog: &Catalog, value: &Value) -> Result<bool> {
    let posted = params::form_values_checked(value, "posting", 10_000).map_err(Error::refused)?;
    let set = |slot: &mut String, key: &str| -> bool {
        posted.get(key).is_some_and(|next| {
            let changed = slot.as_str() != next.as_str();
            if changed {
                *slot = next.clone();
            }
            changed
        })
    };
    let previous_item = form.item_id.clone();
    let mut refresh = set(&mut form.item_id, "item_id");
    refresh |= set(&mut form.item_query, "item_query");
    set(&mut form.quantity, "quantity");
    let mut book_stale = set(&mut form.location_id, "location_id");
    set(&mut form.from_location_id, "from_location_id");
    set(&mut form.to_location_id, "to_location_id");
    let identity_changed = set(&mut form.identity_id, "identity_id");
    refresh |= identity_changed;
    book_stale |= identity_changed;
    refresh |= set(&mut form.identity_query, "identity_query");
    set(&mut form.identity_kind, "identity_kind");
    set(&mut form.identity_code, "identity_code");
    set(&mut form.observation, "observation");
    set(&mut form.unit_cost, "unit_cost");
    set(&mut form.evidence, "evidence");
    set(&mut form.reason, "reason");
    set(&mut form.counted_quantity, "counted_quantity");
    refresh |= set(&mut form.corrects_transaction_id, "corrects_transaction_id");
    refresh |= set(&mut form.movement_query, "movement_query");
    if form.item_id != previous_item {
        let keep = if previous_item.is_empty() {
            params::positive_id(Some(form.item_id.as_str()))
        } else {
            None
        };
        if !identity_matches_item(catalog, &form.identity_id, keep) {
            form.identity_id.clear();
        }
        form.identity_query.clear();
        if !movement_matches_item(catalog, &form.corrects_transaction_id, keep) {
            form.corrects_transaction_id.clear();
        }
        form.movement_query.clear();
        book_stale = true;
    }
    if book_stale {
        form.book_quantity.clear();
        form.book_unit.clear();
    }
    Ok(refresh)
}

fn say(form: &mut PostForm, key: &str, message: &str) {
    form.errors
        .fields
        .entry(key.into())
        .or_default()
        .push(message.into());
}

/// The book lookup submits `record_count` with this flag so the combobox
/// values travel with the form. A button click event would not include them.
fn count_refresh(value: &Value) -> bool {
    params::form_values_checked(value, "posting", 10_000)
        .ok()
        .is_some_and(|posted| posted.get("refresh").is_some_and(|flag| flag == "1"))
}

async fn refresh_book(form: &mut PostForm, db: &Db, ctx: &Ctx<'_>) -> Result<()> {
    form.errors = ModalErrors::default();
    let Some(item_id) = params::positive_id(Some(form.item_id.as_str())) else {
        say(form, "item_id", "Choose a material.");
        return Ok(());
    };
    let Some(location_id) = params::positive_id(Some(form.location_id.as_str())) else {
        say(form, "location_id", "Choose a location.");
        return Ok(());
    };
    load_book(form, db, ctx, item_id, location_id).await
}

async fn load_book(
    form: &mut PostForm,
    db: &Db,
    ctx: &Ctx<'_>,
    item_id: i64,
    location_id: i64,
) -> Result<()> {
    let inventory = ctx.inventory();
    if let Some(identity_id) = params::positive_id(Some(form.identity_id.as_str())) {
        match inventory
            .get_identity_positions(db, ctx.scope, ctx.company(), identity_id)
            .await
        {
            Ok(positions) => {
                let found = positions
                    .into_iter()
                    .find(|position| position.location.id == location_id);
                form.book_quantity = found
                    .as_ref()
                    .map(|position| position.quantity.clone())
                    .unwrap_or_else(|| "0".into());
                form.book_unit = found.map(|position| position.unit.code).unwrap_or_default();
            }
            Err(error) => {
                form.errors = modal_from_inventory(error)?;
            }
        }
        return Ok(());
    }
    match inventory
        .get_unidentified_stock_position(db, ctx.scope, ctx.company(), item_id, location_id)
        .await
    {
        Ok(position) => {
            form.book_quantity = position.quantity;
            form.book_unit = position.unit.code;
        }
        Err(error) => form.errors = modal_from_inventory(error)?,
    }
    Ok(())
}

fn modal_from_inventory(error: crate::Error) -> Result<ModalErrors> {
    if matches!(error, crate::Error::Access(Error::Unauthorized)) {
        return Err(Error::Unauthorized);
    }
    Ok(ModalErrors {
        banner: Some(error.to_string()),
        fields: std::collections::BTreeMap::new(),
    })
}

async fn commit(form: &mut PostForm, db: &mut Db, ctx: &Ctx<'_>, credential: &str) -> Result<bool> {
    form.errors = ModalErrors::default();
    if !ctx.can_manage(db).await? {
        form.errors.banner = Some(bilibi_ui::forbidden(&form.action.title().to_lowercase()));
        return Ok(false);
    }
    let Some(payload) = build_payload(form, db, ctx).await? else {
        return Ok(false);
    };
    let call = contract_call(
        ctx.scope,
        credential,
        form.action.event(),
        form.action.contract(),
    );
    match ctx.pages.contracts.submit(db, &call, payload).await {
        Ok(_) => Ok(true),
        Err(error) => {
            form.errors = ModalErrors::from_contract_error(
                error,
                POST_FIELDS,
                &form.action.title().to_lowercase(),
            )?;
            Ok(false)
        }
    }
}

async fn build_payload(form: &mut PostForm, db: &Db, ctx: &Ctx<'_>) -> Result<Option<Value>> {
    let item_id = params::positive_id(Some(form.item_id.as_str()));
    if item_id.is_none() {
        say(form, "item_id", "Choose a material.");
    }
    let evidence = form.evidence.trim().to_owned();
    if evidence.is_empty() {
        say(
            form,
            "evidence",
            "Give the source document or note for this movement.",
        );
    }
    let mut line = Map::new();
    if let Some(item_id) = item_id {
        line.insert("item_id".into(), json!(item_id));
    }
    let observation = if form.action == PostAction::Count {
        "counted"
    } else if matches!(
        form.observation.as_str(),
        "measured" | "declared" | "counted" | "derived"
    ) {
        form.observation.as_str()
    } else {
        form.action.observation()
    };
    line.insert("observation".into(), json!(observation));
    match form.action {
        PostAction::Transfer => {
            let from_location = form.from_location_id.clone();
            let to_location = form.to_location_id.clone();
            let quantity = form.quantity.clone();
            require_id(
                form,
                &from_location,
                "from_location_id",
                "Choose the location the stock leaves.",
            );
            require_id(
                form,
                &to_location,
                "to_location_id",
                "Choose the location the stock arrives at.",
            );
            if !from_location.is_empty() && from_location == to_location {
                say(
                    form,
                    "to_location_id",
                    "Choose a different location from the one it leaves.",
                );
            }
            put_id(&mut line, "from_location_id", &from_location);
            put_id(&mut line, "to_location_id", &to_location);
            put_quantity(
                form,
                &mut line,
                &quantity,
                "quantity",
                "Give the quantity to move.",
            );
        }
        PostAction::Count => {
            let location = form.location_id.clone();
            let corrects = form.corrects_transaction_id.clone();
            let reason = form.reason.clone();
            require_id(
                form,
                &location,
                "location_id",
                "Choose the location you counted.",
            );
            require_id(
                form,
                &corrects,
                "corrects_transaction_id",
                "Choose the movement this count corrects.",
            );
            if reason.trim().is_empty() {
                say(form, "reason", "Say what the count found.");
            }
            put_id(&mut line, "location_id", &location);
            if let (Some(item_id), Some(location_id)) =
                (item_id, params::positive_id(Some(location.as_str())))
            {
                if form.errors.fields.is_empty() {
                    load_book(form, db, ctx, item_id, location_id).await?;
                }
            }
            let counted = form.counted_quantity.clone();
            let book = form.book_quantity.clone();
            let clear = form.errors.banner.is_none() && form.errors.fields.is_empty();
            if counted.trim().is_empty() {
                say(form, "counted_quantity", "Give the quantity you counted.");
            } else if clear && !book.is_empty() {
                match ctx
                    .inventory()
                    .quantity_delta(db, ctx.scope, ctx.company(), counted.trim(), book.trim())
                    .await
                {
                    Ok(delta) => match ctx
                        .inventory()
                        .same_quantity(db, ctx.scope, ctx.company(), delta.trim(), "0")
                        .await
                    {
                        Ok(true) => {
                            form.errors.banner = Some(
                                "The counted quantity matches the book. Nothing to record.".into(),
                            );
                        }
                        Ok(false) => {
                            line.insert("quantity".into(), json!(delta));
                        }
                        Err(error) => form.errors = modal_from_inventory(error)?,
                    },
                    Err(error) => form.errors = modal_from_inventory(error)?,
                }
            }
        }
        PostAction::Receipt | PostAction::Issue => {
            let location = form.location_id.clone();
            let quantity = form.quantity.clone();
            require_id(form, &location, "location_id", "Choose a location.");
            put_id(&mut line, "location_id", &location);
            put_quantity(form, &mut line, &quantity, "quantity", "Give the quantity.");
        }
    }
    if form.action == PostAction::Receipt {
        let identity_code = form.identity_code.clone();
        let identity_kind = form.identity_kind.clone();
        let unit_cost = form.unit_cost.clone();
        if let Some(code) = params::blank_to_none(Some(identity_code.trim())) {
            let kind = if identity_kind == "unit" {
                "unit"
            } else {
                "lot"
            };
            line.insert("identity".into(), json!({"kind": kind, "code": code}));
        }
        if let Some(cost) = params::blank_to_none(Some(unit_cost.trim())) {
            line.insert("unit_cost".into(), json!(cost));
        }
    } else {
        let identity_id = form.identity_id.clone();
        if let Some(identity_id) = params::positive_id(Some(identity_id.as_str())) {
            line.insert("identity_id".into(), json!(identity_id));
        }
    }
    if form.action == PostAction::Count {
        let unit_cost = form.unit_cost.clone();
        let cost = params::blank_to_none(Some(unit_cost.trim())).unwrap_or_else(|| "0".into());
        line.insert("unit_cost".into(), json!(cost));
    }
    if form.errors.banner.is_some() || !form.errors.fields.is_empty() {
        return Ok(None);
    }
    let Some(item_ready) = line.get("item_id") else {
        return Ok(None);
    };
    let _ = item_ready;
    let mut payload = Map::new();
    payload.insert("company_id".into(), json!(ctx.company()));
    payload.insert(
        "request_id".into(),
        json!(next_request_id(form.action.event())),
    );
    payload.insert("evidence".into(), json!(evidence));
    payload.insert("lines".into(), json!([Value::Object(line)]));
    if form.action == PostAction::Count {
        payload.insert("reason".into(), json!(form.reason.trim()));
        if let Some(id) = params::positive_id(Some(form.corrects_transaction_id.as_str())) {
            payload.insert("corrects_transaction_id".into(), json!(id));
        }
    }
    Ok(Some(Value::Object(payload)))
}

fn require_id(form: &mut PostForm, value: &str, key: &str, message: &str) {
    if params::positive_id(Some(value)).is_none() {
        say(form, key, message);
    }
}

fn put_id(line: &mut Map<String, Value>, key: &str, value: &str) {
    if let Some(id) = params::positive_id(Some(value)) {
        line.insert(key.into(), json!(id));
    }
}

fn put_quantity(
    form: &mut PostForm,
    line: &mut Map<String, Value>,
    value: &str,
    key: &str,
    message: &str,
) {
    match params::blank_to_none(Some(value.trim())) {
        Some(quantity) => line.insert(key.into(), json!(quantity)),
        None => {
            say(form, key, message);
            None
        }
    };
}

/// Why an open button cannot run, using a sentence the forms already show.
/// `None` means the action has what it needs, or this event is not an open.
pub(super) fn open_refused(
    name: &str,
    company: i64,
    materials: usize,
    locations: usize,
) -> Option<&'static str> {
    if !matches!(
        name,
        "open_receipt" | "open_transfer" | "open_issue" | "open_count" | "open_location"
    ) {
        return None;
    }
    if company <= 0 {
        return Some("Company not found");
    }
    if name == "open_location" {
        return None;
    }
    if materials == 0 {
        return Some("Choose a material.");
    }
    let needed = if name == "open_transfer" { 2 } else { 1 };
    if locations < needed {
        return Some("Choose a location.");
    }
    None
}

pub(super) fn handled_open(name: &str) -> Option<PostAction> {
    match name {
        "open_receipt" => Some(PostAction::Receipt),
        "open_transfer" => Some(PostAction::Transfer),
        "open_issue" => Some(PostAction::Issue),
        "open_count" => Some(PostAction::Count),
        _ => None,
    }
}

pub(super) fn is_post_event(name: &str) -> bool {
    matches!(
        name,
        "record_receipt"
            | "record_transfer"
            | "record_consumption"
            | "record_count"
            | "refresh_posting"
            | "refresh_book"
            | "cancel_posting"
            | "open_location"
            | "cancel_location"
            | "create_location"
    ) || handled_open(name).is_some()
}

/// Applies a posting or location event. `true` when the caller should reload.
pub(super) async fn on_event(
    posting: &mut Option<PostForm>,
    location: &mut Option<LocationForm>,
    catalog: &mut Catalog,
    notice: &mut Notice,
    preset: Preset,
    db: &mut Db,
    ctx: &Ctx<'_>,
    credential: &str,
    value: &Value,
) -> Result<bool> {
    let name = event(value)?;
    if let Some(action) = handled_open(name) {
        if !ctx.can_manage(db).await? {
            notice.denied(&action.title().to_lowercase());
            return Ok(false);
        }
        *location = None;
        let form = PostForm::open(action, preset);
        fill_choices(catalog, db, ctx, &form, notice).await?;
        *posting = Some(form);
        return Ok(false);
    }
    match name {
        "cancel_posting" => {
            *posting = None;
            Ok(false)
        }
        "open_location" => {
            if !ctx.can_manage(db).await? {
                notice.denied("add a location");
                return Ok(false);
            }
            *location = Some(LocationForm::default());
            Ok(false)
        }
        "cancel_location" => {
            *location = None;
            Ok(false)
        }
        "refresh_posting" => {
            if let Some(form) = posting.as_mut() {
                if take_form(form, catalog, value)? {
                    fill_choices(catalog, db, ctx, form, notice).await?;
                }
            }
            Ok(false)
        }
        "refresh_book" => {
            if let Some(form) = posting.as_mut() {
                if take_form(form, catalog, value)? {
                    fill_choices(catalog, db, ctx, form, notice).await?;
                }
                refresh_book(form, db, ctx).await?;
            }
            Ok(false)
        }
        "create_location" => {
            let Some(form) = location.as_mut() else {
                return Ok(false);
            };
            if commit_location(form, db, ctx, credential, value).await? {
                *location = None;
                notice.saved("Location added.");
                return Ok(true);
            }
            Ok(false)
        }
        "record_receipt" | "record_transfer" | "record_consumption" | "record_count" => {
            let Some(form) = posting.as_mut() else {
                return Ok(false);
            };
            if form.action.event() != name {
                return Ok(false);
            }
            let refresh = take_form(form, catalog, value)?;
            // Show book quantity submits this same event with posting[refresh].
            // A separate button event would omit the combobox values.
            if name == "record_count" && count_refresh(value) {
                if refresh {
                    fill_choices(catalog, db, ctx, form, notice).await?;
                }
                refresh_book(form, db, ctx).await?;
                return Ok(false);
            }
            if commit(form, db, ctx, credential).await? {
                let message = form.action.saved();
                *posting = None;
                notice.saved(message);
                return Ok(true);
            }
            if refresh {
                fill_choices(catalog, db, ctx, form, notice).await?;
            }
            Ok(false)
        }
        _ => Ok(false),
    }
}

pub(super) fn observation_choices() -> Vec<Choice> {
    choices(&[
        ("Measured", "measured"),
        ("Declared", "declared"),
        ("Counted", "counted"),
    ])
}

#[cfg(test)]
mod tests {
    use super::open_refused;

    #[test]
    fn stock_actions_need_a_company_and_a_catalog() {
        assert_eq!(
            open_refused("open_location", 0, 0, 0),
            Some("Company not found")
        );
        assert_eq!(
            open_refused("open_receipt", 0, 1, 1),
            Some("Company not found")
        );
        assert_eq!(open_refused("open_location", 1, 0, 0), None);
        assert_eq!(
            open_refused("open_receipt", 1, 0, 1),
            Some("Choose a material.")
        );
        assert_eq!(
            open_refused("open_issue", 1, 1, 0),
            Some("Choose a location.")
        );
        assert_eq!(
            open_refused("open_count", 1, 1, 0),
            Some("Choose a location.")
        );
        assert_eq!(open_refused("open_receipt", 1, 1, 1), None);
        assert_eq!(
            open_refused("open_transfer", 1, 1, 1),
            Some("Choose a location.")
        );
        assert_eq!(open_refused("open_transfer", 1, 1, 2), None);
        assert_eq!(open_refused("record_receipt", 0, 0, 0), None);
    }
}
