//! Add-location dialog state and submit helper shared by the stock, movement and lot pages.
use super::{
    valuation_shared::{contract_call, ModalErrors},
    Ctx,
};
use bilibi_database::{Db, Error, Result};
use bilibi_ui::params;
use serde_json::{json, Value};

pub(super) const LOCATION_FIELDS: &[(&str, &str, &str)] = &[
    ("code", "location_code", "Code"),
    ("name", "location_name", "Name"),
    ("cost_center", "location_cost_center", "Cost center"),
];

#[derive(Clone, Debug, Default)]
pub(super) struct LocationForm {
    pub(super) code: String,
    pub(super) name: String,
    pub(super) cost_center: String,
    pub(super) errors: ModalErrors,
}

pub(super) async fn commit_location(
    form: &mut LocationForm,
    db: &mut Db,
    ctx: &Ctx<'_>,
    credential: &str,
    value: &Value,
) -> Result<bool> {
    let posted = params::form_values_checked(value, "location", 255).map_err(Error::refused)?;
    if let Some(code) = posted.get("code") {
        form.code = code.clone();
    }
    if let Some(name) = posted.get("name") {
        form.name = name.clone();
    }
    if let Some(cost_center) = posted.get("cost_center") {
        form.cost_center = cost_center.clone();
    }
    form.errors = ModalErrors::default();
    if !ctx.can_manage(db).await? {
        form.errors.banner = Some(bilibi_ui::forbidden("add a location"));
        return Ok(false);
    }
    if form.code.trim().is_empty() {
        form.errors
            .fields
            .entry("code".into())
            .or_default()
            .push("Give a short code.".into());
    }
    if form.name.trim().is_empty() {
        form.errors
            .fields
            .entry("name".into())
            .or_default()
            .push("Give the location a name.".into());
    }
    if !form.errors.fields.is_empty() {
        return Ok(false);
    }
    let call = contract_call(
        ctx.scope,
        credential,
        "create_location",
        "factory.inventory.location.create",
    );
    match ctx
        .pages
        .contracts
        .submit(
            db,
            &call,
            json!({
                "company_id": ctx.company(),
                "code": form.code.trim(),
                "name": form.name.trim(),
                "cost_center": params::blank_to_none(Some(&form.cost_center)),
            }),
        )
        .await
    {
        Ok(_) => Ok(true),
        Err(error) => {
            form.errors =
                ModalErrors::from_contract_error(error, LOCATION_FIELDS, "add a location")?;
            Ok(false)
        }
    }
}
