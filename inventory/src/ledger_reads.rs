//! Ledger, balance, stock-position and genealogy read facade methods on [`Inventory`].
use crate::{
    balance, connection, genealogy, ledger, ledger_math, Balance, Identity, IdentityPosition,
    Inventory, ListedIdentity, MaterialTransaction, Result, StockPosition, Trace,
};
use bilibi_database::Db;
use bilibi_tenancy::Scope;

impl Inventory {
    /// One lot or unit identity inside the company.
    pub async fn get_identity(
        &self,
        db: &Db,
        scope: &Scope,
        company_id: i64,
        identity_id: i64,
    ) -> Result<Identity> {
        connection!(db, client);
        self.get_identity_on(client, scope, company_id, identity_id)
            .await
    }

    /// Reads an identity on a sibling's mutation connection, retaining scope
    /// and authorization and seeing any earlier posting in that transaction.
    pub async fn get_identity_on(
        &self,
        client: &(impl tokio_postgres::GenericClient + Sync),
        scope: &Scope,
        company_id: i64,
        identity_id: i64,
    ) -> Result<Identity> {
        genealogy::get(client, scope, company_id, identity_id).await
    }

    /// The latest effective time at or before `until` at which stock of the
    /// identity was added by a receipt, output or transform, on a sibling's
    /// mutation connection; a hold ages from it, not from the identity's source.
    pub async fn get_identity_last_added_on(
        &self,
        client: &(impl tokio_postgres::GenericClient + Sync),
        scope: &Scope,
        company_id: i64,
        identity_id: i64,
        until: std::time::SystemTime,
    ) -> Result<Option<std::time::SystemTime>> {
        genealogy::last_added(client, scope, company_id, identity_id, until).await
    }

    /// The identity's positive stock positions by location; empty once none
    /// remains in stock.
    pub async fn get_identity_positions(
        &self,
        db: &Db,
        scope: &Scope,
        company_id: i64,
        identity_id: i64,
    ) -> Result<Vec<IdentityPosition>> {
        connection!(db, client);
        self.get_identity_positions_on(client, scope, company_id, identity_id)
            .await
    }

    pub(crate) async fn get_identity_positions_on(
        &self,
        client: &tokio_postgres::Client,
        scope: &Scope,
        company_id: i64,
        identity_id: i64,
    ) -> Result<Vec<IdentityPosition>> {
        genealogy::positions(client, scope, company_id, identity_id).await
    }

    /// Follows transform links from an output toward its source receipts.
    pub async fn trace_backward(
        &self,
        db: &Db,
        scope: &Scope,
        company_id: i64,
        identity_id: i64,
    ) -> Result<Trace> {
        connection!(db, client);
        self.trace_backward_on(client, scope, company_id, identity_id)
            .await
    }

    /// Backward trace on the caller's connection, with ordinary read authorization.
    pub async fn trace_backward_on(
        &self,
        client: &(impl tokio_postgres::GenericClient + Sync),
        scope: &Scope,
        company_id: i64,
        identity_id: i64,
    ) -> Result<Trace> {
        genealogy::trace(
            client,
            scope,
            company_id,
            identity_id,
            genealogy::Direction::Backward,
        )
        .await
    }

    /// Follows transform links from a receipt toward descendant outputs.
    pub async fn trace_forward(
        &self,
        db: &Db,
        scope: &Scope,
        company_id: i64,
        identity_id: i64,
    ) -> Result<Trace> {
        connection!(db, client);
        self.trace_forward_on(client, scope, company_id, identity_id)
            .await
    }

    pub(crate) async fn trace_forward_on(
        &self,
        client: &tokio_postgres::Client,
        scope: &Scope,
        company_id: i64,
        identity_id: i64,
    ) -> Result<Trace> {
        genealogy::trace(
            client,
            scope,
            company_id,
            identity_id,
            genealogy::Direction::Forward,
        )
        .await
    }

    /// The consumptions and transforms that drew the identity, in ID order,
    /// including consumption that created no link.
    pub async fn list_identity_draws(
        &self,
        db: &Db,
        scope: &Scope,
        company_id: i64,
        identity_id: i64,
    ) -> Result<Vec<MaterialTransaction>> {
        connection!(db, client);
        self.list_identity_draws_on(client, scope, company_id, identity_id)
            .await
    }

    pub(crate) async fn list_identity_draws_on(
        &self,
        client: &tokio_postgres::Client,
        scope: &Scope,
        company_id: i64,
        identity_id: i64,
    ) -> Result<Vec<MaterialTransaction>> {
        genealogy::draws(client, scope, company_id, identity_id).await
    }

    /// The corrections of a transaction, following corrections of
    /// corrections, in ID order.
    pub async fn list_corrections(
        &self,
        db: &Db,
        scope: &Scope,
        company_id: i64,
        transaction_id: i64,
    ) -> Result<Vec<MaterialTransaction>> {
        connection!(db, client);
        self.list_corrections_on(client, scope, company_id, transaction_id)
            .await
    }

    pub(crate) async fn list_corrections_on(
        &self,
        client: &tokio_postgres::Client,
        scope: &Scope,
        company_id: i64,
        transaction_id: i64,
    ) -> Result<Vec<MaterialTransaction>> {
        ledger::corrections(client, scope, company_id, transaction_id).await
    }

    /// A transaction's material balance net of its corrections, per native
    /// unit and across units; see [`Balance`].
    pub async fn get_transaction_balance(
        &self,
        db: &Db,
        scope: &Scope,
        company_id: i64,
        transaction_id: i64,
    ) -> Result<Balance> {
        connection!(db, client);
        self.get_transaction_balance_on(client, scope, company_id, transaction_id)
            .await
    }

    pub(crate) async fn get_transaction_balance_on(
        &self,
        client: &tokio_postgres::Client,
        scope: &Scope,
        company_id: i64,
        transaction_id: i64,
    ) -> Result<Balance> {
        balance::read(client, scope, company_id, transaction_id).await
    }

    pub async fn get_transaction(
        &self,
        db: &Db,
        scope: &Scope,
        company_id: i64,
        transaction_id: i64,
    ) -> Result<MaterialTransaction> {
        connection!(db, client);
        self.get_transaction_on(client, scope, company_id, transaction_id)
            .await
    }

    /// Reads immutable posting evidence on a sibling's mutation connection,
    /// retaining authorization without acquiring a second pooled connection.
    pub async fn get_transaction_on(
        &self,
        client: &(impl tokio_postgres::GenericClient + Sync),
        scope: &Scope,
        company_id: i64,
        transaction_id: i64,
    ) -> Result<MaterialTransaction> {
        ledger::get(client, scope, company_id, transaction_id).await
    }

    /// Most recent IDs first, optionally containing one item and one movement
    /// kind (`count` is a correction posted from a counted quantity). 100 by
    /// default, 500 at most.
    pub async fn list_transactions(
        &self,
        db: &Db,
        scope: &Scope,
        company_id: i64,
        item_id: Option<i64>,
        kind: Option<&str>,
        limit: Option<i64>,
    ) -> Result<Vec<MaterialTransaction>> {
        connection!(db, client);
        self.list_transactions_on(client, scope, company_id, item_id, kind, limit)
            .await
    }

    /// Movements across the companies the role allows. An empty slice returns
    /// no rows. Company 0 is never queried, and each company needs a desk.
    pub async fn list_transactions_in(
        &self,
        db: &Db,
        scope: &Scope,
        companies: &[i64],
        item_id: Option<i64>,
        kind: Option<&str>,
        limit: Option<i64>,
    ) -> Result<Vec<MaterialTransaction>> {
        connection!(db, client);
        ledger::list_in(client, scope, companies, item_id, kind, limit).await
    }

    pub(crate) async fn list_transactions_on(
        &self,
        client: &tokio_postgres::Client,
        scope: &Scope,
        company_id: i64,
        item_id: Option<i64>,
        kind: Option<&str>,
        limit: Option<i64>,
    ) -> Result<Vec<MaterialTransaction>> {
        ledger::list(client, scope, company_id, item_id, kind, limit).await
    }

    /// Lots and units ordered by code. Status is available or depleted from
    /// stock positions, never a stored flag.
    pub async fn list_identities(
        &self,
        db: &Db,
        scope: &Scope,
        company_id: i64,
        item_id: Option<i64>,
        kind: Option<&str>,
        status: Option<&str>,
        limit: Option<i64>,
    ) -> Result<Vec<ListedIdentity>> {
        connection!(db, client);
        self.list_identities_on(client, scope, company_id, item_id, kind, status, limit)
            .await
    }

    pub(crate) async fn list_identities_on(
        &self,
        client: &tokio_postgres::Client,
        scope: &Scope,
        company_id: i64,
        item_id: Option<i64>,
        kind: Option<&str>,
        status: Option<&str>,
        limit: Option<i64>,
    ) -> Result<Vec<ListedIdentity>> {
        genealogy::list_identities(client, scope, company_id, item_id, kind, status, limit).await
    }

    /// Lots and units across the companies the role allows. An empty slice
    /// returns no rows. Company 0 is never queried, and each company needs a desk.
    pub async fn list_identities_in(
        &self,
        db: &Db,
        scope: &Scope,
        companies: &[i64],
        item_id: Option<i64>,
        kind: Option<&str>,
        status: Option<&str>,
        limit: Option<i64>,
    ) -> Result<Vec<ListedIdentity>> {
        connection!(db, client);
        genealogy::list_identities_in(client, scope, companies, item_id, kind, status, limit).await
    }

    /// Identities by ID under the company read `get_identity` requires.
    pub async fn list_identities_by_ids(
        &self,
        db: &Db,
        scope: &Scope,
        company_id: i64,
        ids: &[i64],
    ) -> Result<Vec<Identity>> {
        connection!(db, client);
        genealogy::by_ids(client, scope, company_id, ids).await
    }

    /// One page of lots and units. Search matches code, SKU, title or location.
    /// The total counts every match.
    pub async fn list_identities_page_in(
        &self,
        db: &Db,
        scope: &Scope,
        companies: &[i64],
        item_id: Option<i64>,
        kind: Option<&str>,
        status: Option<&str>,
        search: &str,
        limit: i64,
        offset: i64,
    ) -> Result<(Vec<ListedIdentity>, i64)> {
        connection!(db, client);
        crate::list_pages::identities_in(
            client, scope, companies, item_id, kind, status, search, limit, offset,
        )
        .await
    }

    /// One page of stock movements. Search matches the id, evidence, SKU or title.
    pub async fn list_transactions_page_in(
        &self,
        db: &Db,
        scope: &Scope,
        companies: &[i64],
        item_id: Option<i64>,
        kind: Option<&str>,
        search: &str,
        limit: i64,
        offset: i64,
    ) -> Result<(Vec<MaterialTransaction>, i64)> {
        connection!(db, client);
        crate::list_pages::transactions_in(
            client, scope, companies, item_id, kind, search, limit, offset,
        )
        .await
    }

    pub(crate) async fn search_identity_choices(
        &self,
        db: &Db,
        scope: &Scope,
        company_id: i64,
        item_id: Option<i64>,
        search: &str,
        selected: Option<i64>,
        limit: i64,
    ) -> Result<Vec<ListedIdentity>> {
        connection!(db, client);
        crate::list_pages::identity_choices(
            client, scope, company_id, item_id, search, selected, limit,
        )
        .await
    }

    pub(crate) async fn search_transaction_choices(
        &self,
        db: &Db,
        scope: &Scope,
        company_id: i64,
        item_id: Option<i64>,
        search: &str,
        selected: Option<i64>,
        limit: i64,
    ) -> Result<Vec<MaterialTransaction>> {
        connection!(db, client);
        crate::list_pages::transaction_choices(
            client, scope, company_id, item_id, search, selected, limit,
        )
        .await
    }

    /// `counted` minus `book` in PostgreSQL. Both are non-negative decimal strings.
    pub async fn quantity_delta(
        &self,
        db: &Db,
        scope: &Scope,
        company_id: i64,
        counted: &str,
        book: &str,
    ) -> Result<String> {
        connection!(db, client);
        ledger_math::quantity_delta(client, scope, company_id, counted, book).await
    }

    /// Whether two quantity strings are the same number.
    pub async fn same_quantity(
        &self,
        db: &Db,
        scope: &Scope,
        company_id: i64,
        left: &str,
        right: &str,
    ) -> Result<bool> {
        connection!(db, client);
        ledger_math::same_quantity(client, scope, company_id, left, right).await
    }

    pub async fn get_stock_position(
        &self,
        db: &Db,
        scope: &Scope,
        company_id: i64,
        item_id: i64,
        location_id: i64,
    ) -> Result<StockPosition> {
        connection!(db, client);
        self.get_stock_position_on(client, scope, company_id, item_id, location_id)
            .await
    }

    pub(crate) async fn get_stock_position_on(
        &self,
        client: &tokio_postgres::Client,
        scope: &Scope,
        company_id: i64,
        item_id: i64,
        location_id: i64,
    ) -> Result<StockPosition> {
        ledger::position(client, scope, company_id, item_id, location_id).await
    }

    /// Unidentified stock of `item` at `location`: entries whose identity is null.
    pub(crate) async fn get_unidentified_stock_position(
        &self,
        db: &Db,
        scope: &Scope,
        company_id: i64,
        item_id: i64,
        location_id: i64,
    ) -> Result<StockPosition> {
        connection!(db, client);
        ledger::unidentified_position(client, scope, company_id, item_id, location_id).await
    }
}
