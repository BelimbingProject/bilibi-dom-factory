//! Supply the actual run instant in the same local time the page accepts.
pub(crate) async fn now(
    db: &bilibi_database::Db,
    app: &bilibi_web::App,
    scope: &bilibi_tenancy::Scope,
) -> Result<String, crate::Error> {
    let client = db.get().await?;
    let locales = app
        .services
        .get::<bilibi_locale::Locales>("base/locale.locales")?;
    let locale = locales.resolve(&**client, scope, None).await?.locale;
    let policy = app
        .services
        .get::<bilibi_datetime::DisplayPolicy>("base/datetime.display")?;
    let display = policy
        .display(&**client, scope, scope.current_company(), locale)
        .await?;
    let zone = if display.mode == bilibi_datetime::Mode::Utc {
        "UTC"
    } else {
        &display.timezone
    };
    Ok(jiff::Timestamp::now().in_tz(zone)?.datetime().to_string())
}
