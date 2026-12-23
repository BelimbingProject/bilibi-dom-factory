//! `factory.inventory.identity.list`, the read the Lots page and agents share.
use crate::{
    agent_operations::{
        company_schema, id_schema, identity_json, integer, limit, limit_schema, object, offset,
        optional, refuse,
    },
    contributions::CONFIGURATION_VIEW,
    ListedIdentity,
};
use bilibi_agent_api::{
    Channels, Definitions, Handler, Operation, OperationClient, OperationFuture, ReadHandler,
    DEFINITIONS,
};
use bilibi_module_registry::{Contribution, Provenance};
use bilibi_tenancy::Scope;
use serde_json::{json, Value};

fn listed_json(row: &ListedIdentity) -> Value {
    let mut value = identity_json(&row.identity);
    if let Value::Object(map) = &mut value {
        map.insert("sku".into(), json!(row.sku));
        map.insert("title".into(), json!(row.title));
        map.insert("on_hand".into(), json!(row.on_hand));
        map.insert("unit_code".into(), json!(row.unit_code));
        map.insert("location".into(), json!(row.location));
        map.insert("status".into(), json!(row.status));
    }
    value
}

enum Read {
    List,
}
impl ReadHandler for Read {
    fn owner(&self) -> &'static str {
        "factory/inventory"
    }
    fn call<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let Read::List = self;
            let connection = client.sql_client().await?;
            let company = integer(input, "company_id")?;
            let search = bilibi_agent_api::optional_text_field(input, "search").unwrap_or_default();
            let off = offset(input)?;
            let lim = limit(input)?.unwrap_or(100);
            let (rows, _) = crate::list_pages::identities(
                connection,
                scope,
                company,
                optional(input, "item_id")?,
                bilibi_agent_api::optional_text_field(input, "kind").as_deref(),
                bilibi_agent_api::optional_text_field(input, "status").as_deref(),
                &search,
                lim,
                off,
            )
            .await
            .map_err(refuse)?;
            Ok(Value::Array(rows.iter().map(listed_json).collect()).into())
        })
    }
}

fn schema() -> Value {
    object(
        &["company_id"],
        json!({
            "company_id": company_schema(),
            "item_id": id_schema(),
            "kind": {"type":"string","enum":["lot","unit"]},
            "status": {"type":"string","enum":["available","depleted"],"description":"Available means the lot or unit still has stock. Depleted means its positions sum to zero. Status changes only when a receipt, transfer, consumption or correction moves it."},
            "search": {"type":"string","maxLength":200,"description":"Matches the code, SKU, name or location."},
            "limit": limit_schema(),
            "offset": {"type":"integer","minimum":0,"description":"Rows to skip. 0 when omitted."},
        }),
    )
}
fn output() -> Value {
    json!({"type":"array","description":"Identities with sku, title, on_hand, unit_code, location and status available or depleted."})
}

macro_rules! read {
    ($key:literal, $title:literal, $summary:literal, [$($keyword:literal),*], $input:ident, $output:ident, $handler:expr) => {
        Operation { key:$key, title:$title, summary:$summary, keywords:&[$($keyword),*], capability:CONFIGURATION_VIEW, input:$input, output:$output, handler:Handler::Read(&$handler), channels:Channels::Every, step_up:&[] }
    };
}

inventory::submit! { Contribution::new(DEFINITIONS, "factory/inventory.identity.list", Provenance { module: "factory/inventory", source: file!(), line: line!() }, &Definitions {
    operations: &[
        read!("factory.inventory.identity.list", "List lots and units", "List lot and unit identities ordered by code, with on-hand quantity and available or depleted status. Search and offset reach every match.", ["lot","unit","identity","status","available","depleted","genealogy"], schema, output, Read::List),
    ],
    guides: &[],
}) }
