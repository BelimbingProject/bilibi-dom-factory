//! Keyset-paged reads of definitions and resources.

use super::{store, store::Kind, Definition, ProductDefinition, Resource, Result, Scope};
use serde::de::DeserializeOwned;

impl ProductDefinition {
    async fn list_page<T: DeserializeOwned>(
        &self,
        db: &bilibi_database::Db,
        scope: &Scope,
        company: i64,
        kind: Kind,
        after_id: Option<i64>,
        limit: Option<i64>,
    ) -> Result<Vec<T>> {
        let limit = match limit.unwrap_or(100) {
            n @ 1..=500 => n,
            _ => return Err(bilibi_database::Error::Invalid.into()),
        };
        let client = self.read_client(db, scope, company).await?;
        store::list_after(
            &**client,
            scope,
            company,
            kind,
            after_id.unwrap_or(0),
            limit,
        )
        .await
    }
    /// One page of definitions ordered by product ID, after `after_id`
    /// (exclusive). Pass the last row's `product_id` until a page holds fewer
    /// than `limit` rows to read every definition at any count.
    pub async fn list_definitions_after(
        &self,
        db: &bilibi_database::Db,
        scope: &Scope,
        company: i64,
        after_id: Option<i64>,
        limit: Option<i64>,
    ) -> Result<Vec<Definition>> {
        self.list_page(db, scope, company, Kind::Definition, after_id, limit)
            .await
    }
    /// One page of resources ordered by ID, after `after_id` (exclusive). Pass
    /// the last row's `id` until a page holds fewer than `limit` rows to read
    /// every resource at any count.
    pub async fn list_resources_after(
        &self,
        db: &bilibi_database::Db,
        scope: &Scope,
        company: i64,
        after_id: Option<i64>,
        limit: Option<i64>,
    ) -> Result<Vec<Resource>> {
        self.list_page(db, scope, company, Kind::Resource, after_id, limit)
            .await
    }
}
