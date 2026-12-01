//! Explicit import facade. Bilimbi's import needs no configuration grants;
//! keep that reach here while normal facade and agent paths retain theirs.
use crate::{
    orders, Completion, Execution, NewOrder, Order, ProductionExecution, ProductionTrace, Result,
    RunYield, Source, AUTHORITY,
};
use bilibi_database::{Db, MutationTransaction};
use bilibi_factory_inventory::{
    Conversion, Identity, Material, MaterialTransaction, ProductionImport,
};
use bilibi_tenancy::Scope;

/// An import's preparation reads, orders and result evidence. Every call rechecks the
/// import grant against this scope and company; no general configuration or
/// live production operation is available through this facade.
pub struct Importer<'a> {
    owner: &'a ProductionExecution,
    access: ProductionImport<'a>,
}
impl ProductionExecution {
    /// Open the explicit import path. Authorization is repeated by each call,
    /// including retries and reads, and inside each write transaction.
    pub fn importer<'a>(&'a self, scope: &'a Scope, company: i64) -> Result<Importer<'a>> {
        Ok(Importer {
            owner: self,
            access: self
                .completer
                .inventory
                .production_import(scope, company, &AUTHORITY)?,
        })
    }
}
impl Importer<'_> {
    /// Look up a material by its item ID when preparing an import line.
    pub async fn get_material(&self, db: &Db, item: i64) -> Result<Material> {
        let client = db.get().await.map_err(bilibi_database::Error::from)?;
        self.get_material_on(&**client, item).await
    }

    /// Prepare a material on the caller's transaction, rechecking import access.
    pub async fn get_material_on(
        &self,
        client: &(impl tokio_postgres::GenericClient + Sync),
        item: i64,
    ) -> Result<Material> {
        Ok(self
            .owner
            .completer
            .inventory
            .get_import_material_on(client, &self.access, item)
            .await?)
    }

    /// Read the exact conversion version recorded by the import; never select
    /// a newer version implicitly.
    pub async fn get_conversion(
        &self,
        db: &Db,
        item: i64,
        unit: i64,
        version: i32,
    ) -> Result<Conversion> {
        let client = db.get().await.map_err(bilibi_database::Error::from)?;
        self.get_conversion_on(&**client, item, unit, version).await
    }

    /// Read the exact conversion version on the caller's transaction.
    pub async fn get_conversion_on(
        &self,
        client: &(impl tokio_postgres::GenericClient + Sync),
        item: i64,
        unit: i64,
        version: i32,
    ) -> Result<Conversion> {
        Ok(self
            .owner
            .completer
            .inventory
            .get_import_conversion_on(client, &self.access, item, unit, version)
            .await?)
    }

    pub async fn get_run_yield(
        &self,
        db: &bilibi_database::Db,
        execution: i64,
    ) -> Result<RunYield> {
        let execution = self.get_execution(db, execution).await?;
        self.owner
            .summarize_yield(
                db,
                self.access.scope(),
                self.access.company(),
                execution,
                None,
                Some(&self.access),
            )
            .await
    }

    pub async fn trace_backward(&self, db: &Db, identity: i64) -> Result<ProductionTrace> {
        let client = db.get().await.map_err(bilibi_database::Error::from)?;
        self.trace_backward_on(&**client, identity).await
    }

    /// Trace an imported identity on the caller's transaction.
    pub async fn trace_backward_on(
        &self,
        client: &(impl tokio_postgres::GenericClient + Sync),
        identity: i64,
    ) -> Result<ProductionTrace> {
        self.owner
            .production_trace_backward_on(
                client,
                self.access.scope(),
                self.access.company(),
                identity,
                Some(&self.access),
            )
            .await
    }

    pub async fn create_order(&self, db: &mut Db, new: &NewOrder) -> Result<Order> {
        let client = db.get_mut().await.map_err(bilibi_database::Error::from)?;
        let mut tx = self
            .owner
            .mutations
            .begin(
                client,
                self.access
                    .scope()
                    .mutation_context("factory.production_execution.import_order"),
            )
            .await?;
        let order = self.create_order_in(&mut tx, new).await?;
        tx.commit().await?;
        Ok(order)
    }

    /// Create an import order in the caller's mutation transaction. The caller
    /// owns commit and rollback, including any other work in the transaction.
    pub async fn create_order_in(
        &self,
        tx: &mut MutationTransaction<'_>,
        new: &NewOrder,
    ) -> Result<Order> {
        let (order, _) = self
            .owner
            .create_order_for_on(
                tx,
                self.access.scope(),
                self.access.company(),
                new,
                Source::Import,
            )
            .await?;
        Ok(order)
    }

    pub async fn complete_operation(
        &self,
        db: &mut Db,
        order: i64,
        completion: &Completion,
    ) -> Result<Execution> {
        {
            let client = db.get().await.map_err(bilibi_database::Error::from)?;
            self.owner
                .completer
                .preflight(
                    &**client,
                    self.access.scope(),
                    self.access.company(),
                    order,
                    Source::Import,
                    completion,
                )
                .await?;
        }
        let client = db.get_mut().await.map_err(bilibi_database::Error::from)?;
        let mut tx = self
            .owner
            .mutations
            .begin(
                client,
                self.access
                    .scope()
                    .mutation_context("factory.production_execution.complete_operation"),
            )
            .await?;
        match self.complete_operation_in(&mut tx, order, completion).await {
            Ok((execution, true)) => {
                tx.commit().await?;
                Ok(execution)
            }
            Ok((execution, false)) => {
                tx.rollback().await?;
                Ok(execution)
            }
            Err(error) => {
                tx.rollback().await?;
                Err(error)
            }
        }
    }

    /// Complete an imported operation in the caller's mutation transaction.
    /// The boolean is false for an identical retry that recorded no new work.
    /// The caller owns commit and rollback, including any other work.
    pub async fn complete_operation_in(
        &self,
        tx: &mut MutationTransaction<'_>,
        order: i64,
        completion: &Completion,
    ) -> Result<(Execution, bool)> {
        self.owner
            .completer
            .complete_on(
                tx,
                self.access.scope(),
                self.access.company(),
                order,
                Source::Import,
                completion,
            )
            .await
    }
    /// Order recovery after a separately committed header (including a taken
    /// code). Same bounded listing as the ordinary order facade.
    pub async fn list_orders(&self, db: &Db, limit: Option<i64>) -> Result<Vec<Order>> {
        let client = db.get().await.map_err(bilibi_database::Error::from)?;
        self.access.authorize_on(&**client).await?;
        orders::list_orders(
            &**client,
            self.access.scope(),
            self.access.company(),
            limit
                .unwrap_or(crate::DEFAULT_ORDER_LIMIT)
                .clamp(1, crate::MAXIMUM_LIMIT),
        )
        .await
    }
    pub async fn get_execution(&self, db: &Db, id: i64) -> Result<Execution> {
        let client = db.get().await.map_err(bilibi_database::Error::from)?;
        self.access.authorize_on(&**client).await?;
        orders::get_execution(&**client, self.access.scope(), self.access.company(), id).await
    }
    pub async fn get_transaction(&self, db: &Db, id: i64) -> Result<MaterialTransaction> {
        let client = db.get().await.map_err(bilibi_database::Error::from)?;
        Ok(self
            .owner
            .completer
            .inventory
            .get_import_transaction_on(&**client, &self.access, id)
            .await?)
    }
    pub async fn get_identity(&self, db: &Db, id: i64) -> Result<Identity> {
        let client = db.get().await.map_err(bilibi_database::Error::from)?;
        Ok(self
            .owner
            .completer
            .inventory
            .get_import_identity_on(&**client, &self.access, id)
            .await?)
    }
}
