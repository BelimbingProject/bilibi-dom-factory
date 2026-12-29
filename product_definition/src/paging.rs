//! Keyset-paged and ID-targeted reads of definitions and resources.

use super::{
    contributions, store, store::Kind, Definition, ProductDefinition, Resource, Result, Scope,
};
use serde::de::DeserializeOwned;

const FLOOR_VIEW: &str = "factory.production-execution.floor.view";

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
    /// Definitions for the given Core product IDs, with the same view check as
    /// `list_definitions`. Missing IDs are omitted.
    pub async fn list_definitions_by_ids(
        &self,
        db: &bilibi_database::Db,
        scope: &Scope,
        company: i64,
        ids: &[i64],
    ) -> Result<Vec<Definition>> {
        let client = self.read_client(db, scope, company).await?;
        let mut unique: Vec<i64> = ids.iter().copied().filter(|id| *id > 0).collect();
        unique.sort_unstable();
        unique.dedup();
        store::list_by_ids(&**client, scope, company, Kind::Definition, &unique).await
    }
    /// Resources for a chooser. `search` matches active resources by code or
    /// name, and `selected` stays visible even when retired or past the first
    /// page of matches.
    pub async fn search_resources(
        &self,
        db: &bilibi_database::Db,
        scope: &Scope,
        company: i64,
        search: &str,
        selected: &[i64],
        limit: i64,
    ) -> Result<Vec<Resource>> {
        let limit = match limit {
            n @ 1..=500 => n,
            _ => return Err(bilibi_database::Error::Invalid.into()),
        };
        let client = self.read_client(db, scope, company).await?;
        store::search_resources(&**client, scope, company, search, selected, limit).await
    }
    /// Resources matching `ids`, authorized for viewers holding either
    /// `factory.product-definition.configuration.view` or
    /// `factory.production-execution.floor.view`. Returns every matching
    /// resource regardless of total company resource count.
    pub async fn list_resources_by_ids(
        &self,
        db: &bilibi_database::Db,
        scope: &Scope,
        company: i64,
        ids: &[i64],
    ) -> Result<Vec<Resource>> {
        let client = db.get().await.map_err(bilibi_database::Error::from)?;
        definition_or_floor(&**client, scope, company).await?;
        let mut unique: Vec<i64> = ids.iter().copied().filter(|id| *id > 0).collect();
        unique.sort_unstable();
        unique.dedup();
        store::list_by_ids(&**client, scope, company, Kind::Resource, &unique).await
    }
    /// [`search_resources`](Self::search_resources) for shop-floor work such
    /// as a line fault, which the floor view also allows.
    pub async fn search_floor_resources(
        &self,
        db: &bilibi_database::Db,
        scope: &Scope,
        company: i64,
        search: &str,
        selected: &[i64],
        limit: i64,
    ) -> Result<Vec<Resource>> {
        let limit = match limit {
            n @ 1..=500 => n,
            _ => return Err(bilibi_database::Error::Invalid.into()),
        };
        let client = db.get().await.map_err(bilibi_database::Error::from)?;
        definition_or_floor(&**client, scope, company).await?;
        store::search_resources(&**client, scope, company, search, selected, limit).await
    }
    /// One resource on a sibling's connection, for shop-floor work.
    pub async fn floor_resource_on(
        &self,
        client: &(impl tokio_postgres::GenericClient + Sync),
        scope: &Scope,
        company: i64,
        id: i64,
    ) -> Result<Resource> {
        definition_or_floor(client, scope, company).await?;
        store::fetch(client, scope, company, Kind::Resource, id).await
    }
    /// The active resource a machine or a person named by its code. Letter case
    /// is ignored when only one code matches that way.
    pub async fn floor_resource_by_code_on(
        &self,
        client: &(impl tokio_postgres::GenericClient + Sync),
        scope: &Scope,
        company: i64,
        code: &str,
    ) -> Result<Option<Resource>> {
        definition_or_floor(client, scope, company).await?;
        store::resource_by_code(client, scope, company, code).await
    }
}

async fn definition_or_floor(
    client: &(impl tokio_postgres::GenericClient + Sync),
    scope: &Scope,
    company: i64,
) -> Result<()> {
    match bilibi_company::authorize_work_target(client, scope, company, contributions::VIEW).await {
        Ok(_) => {}
        Err(bilibi_database::Error::Forbidden) => {
            bilibi_company::authorize_work_target(client, scope, company, FLOOR_VIEW).await?;
        }
        Err(error) => return Err(error.into()),
    }
    Ok(())
}
