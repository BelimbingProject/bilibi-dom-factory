//! The History of Product Definition's pages (Platform `base/authz`, "History
//! of a page"), shown to whoever the page's own writes would admit.
//!
//! The panel on Core's product page has no History: every write there adds
//! a definition or a new revision, which the panel lists. The History control
//! belongs to Core's product page.
use crate::{
    contributions::{MANAGE, VIEW},
    PAGES,
};
use bilibi_authz::history::{HistoryOwner, Reader, Shows, Trail, TrailSet};
use bilibi_company::WriteError;
use bilibi_database::{Db, Error, Result};
use bilibi_tenancy::{ProofFuture, Scope};
use std::collections::BTreeMap;

bilibi_authz::page_history!(
    "factory/product_definition",
    PAGES,
    ["resources"],
    Shows::Owner {
        owner: &Catalog {
            kind: "factory_resources",
            title: "Resource",
        },
        query: &[],
    }
);
bilibi_authz::page_history!(
    "factory/product_definition",
    PAGES,
    ["resource-types"],
    Shows::Owner {
        owner: &Catalog {
            kind: "factory_resource_types",
            title: "Resource type",
        },
        query: &[],
    }
);

/// One list the page edits in place: the desk company's rows of `kind`.
struct Catalog {
    kind: &'static str,
    title: &'static str,
}

impl HistoryOwner for Catalog {
    fn trail<'a>(
        &'a self,
        db: &'a Db,
        scope: &'a Scope,
        _address: &'a BTreeMap<String, String>,
        reader: Reader,
    ) -> ProofFuture<'a, Option<Trail>> {
        Box::pin(async move {
            let Some(company) = scope.current_company().map(|id| id.get()) else {
                return Ok(None);
            };
            if reader == Reader::Editor && !may_write(db, scope, company).await? {
                return Ok(None);
            }
            Ok(Trail::sets(vec![TrailSet::new(
                self.kind,
                self.title,
                &["code"],
            )
            .holding("company_id", company)]))
        })
    }
}

/// Whether the reader may view and manage definitions with a desk at `company`
/// and the company still takes writes, as the page's writes require.
async fn may_write(db: &Db, scope: &Scope, company: i64) -> Result<bool> {
    let client = db.get().await?;
    for key in [VIEW, MANAGE] {
        let held = bilibi_company::work_companies(&**client, scope, &[key]).await?;
        if !held.iter().any(|held| held.id.get() == company) {
            return Ok(false);
        }
    }
    match bilibi_company::require_writable(&**client, scope, company, false).await {
        Ok(_) => Ok(true),
        Err(WriteError::Access(error)) if !matches!(error, Error::Forbidden | Error::NotFound) => {
            Err(error)
        }
        Err(_) => Ok(false),
    }
}
