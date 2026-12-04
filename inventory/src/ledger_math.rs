//! PostgreSQL quantity arithmetic for the stock pages. Native `numeric(36,12)`
//! values are subtracted here, never in Rust.
use crate::{access, error::FieldError, Error};
use bilibi_tenancy::Scope;
use tokio_postgres::GenericClient;

const QUANTITY: &str = "^[0-9]{1,12}(\\.[0-9]{1,12})?$";
/// A difference can be negative. The pattern stays on the text, never on a
/// `numeric` parameter: `$1::numeric` would type `$1` as numeric for the whole
/// statement and `numeric ~ text` does not exist.
const SIGNED_QUANTITY: &str = "^-?[0-9]{1,12}(\\.[0-9]{1,12})?$";

pub(crate) fn movement_kind(kind: Option<&str>) -> Result<Option<&str>, Error> {
    let Some(kind) = kind.map(str::trim).filter(|kind| !kind.is_empty()) else {
        return Ok(None);
    };
    if matches!(
        kind,
        "receipt" | "transfer" | "consumption" | "correction" | "output" | "transform" | "count"
    ) {
        Ok(Some(kind))
    } else {
        Err(Error::Invalid(vec![FieldError {
            field: "kind",
            message: "is not a movement kind".into(),
        }]))
    }
}

fn quantity_error(field: &'static str) -> Error {
    Error::Invalid(vec![FieldError {
        field,
        message: "must be a non-negative quantity with at most 12 decimal places".into(),
    }])
}

/// `counted` minus `book`, both non-negative decimal strings, as exact text.
pub(crate) async fn quantity_delta(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    company: i64,
    counted: &str,
    book: &str,
) -> Result<String, Error> {
    access::readable(client, scope, company).await?;
    let row = client
        .query_opt(
            "SELECT delta FROM (SELECT CASE \
                WHEN counted ~ pattern AND book ~ pattern \
                THEN (counted::numeric - book::numeric)::text \
             END AS delta \
             FROM (SELECT $1::text AS counted, $2::text AS book, $3::text AS pattern) AS input) AS checked \
             WHERE delta IS NOT NULL",
            &[&counted.trim(), &book.trim(), &QUANTITY],
        )
        .await?;
    row.map(|row| row.get(0))
        .ok_or_else(|| quantity_error("quantity"))
}

/// Numeric equality of two decimal strings. A leading minus is allowed, so a
/// count difference can be compared with zero.
pub(crate) async fn same_quantity(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    company: i64,
    left: &str,
    right: &str,
) -> Result<bool, Error> {
    access::readable(client, scope, company).await?;
    let row = client
        .query_opt(
            "SELECT same FROM (SELECT CASE \
                WHEN left_text ~ pattern AND right_text ~ pattern \
                THEN left_text::numeric = right_text::numeric \
             END AS same \
             FROM (SELECT $1::text AS left_text, $2::text AS right_text, $3::text AS pattern) AS input) AS checked \
             WHERE same IS NOT NULL",
            &[&left.trim(), &right.trim(), &SIGNED_QUANTITY],
        )
        .await?;
    row.map(|row| row.get(0))
        .ok_or_else(|| quantity_error("quantity"))
}
