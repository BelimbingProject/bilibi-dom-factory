//! Ledger posting and production posting-authority facade methods on [`Inventory`].
use crate::{
    ledger, ledger_request::TransactionKind, Error, Inventory, MaterialTransaction,
    PostingAuthority, PostingRequest, Result,
};
use bilibi_database::{Db, MutationTransaction};
use bilibi_tenancy::Scope;

impl Inventory {
    /// One posting in one audited transaction; `authority` is already proven
    /// registered when present.
    async fn post(
        &self,
        db: &mut Db,
        scope: &Scope,
        company_id: i64,
        kind: TransactionKind,
        request: &PostingRequest,
        authority: Option<&'static PostingAuthority>,
    ) -> Result<MaterialTransaction> {
        let action = match (kind, authority.is_some()) {
            (TransactionKind::Receipt, _) => "factory.inventory.record_receipt",
            (TransactionKind::Transfer, _) => "factory.inventory.record_transfer",
            (TransactionKind::Consumption, false) => "factory.inventory.record_consumption",
            (TransactionKind::Consumption, true) => {
                "factory.inventory.record_production_consumption"
            }
            (TransactionKind::Output, _) => "factory.inventory.record_output",
            (TransactionKind::Correction, false) => "factory.inventory.record_correction",
            (TransactionKind::Correction, true) => "factory.inventory.record_production_correction",
            (TransactionKind::Transform, _) => "factory.inventory.record_transform",
        };
        let client = db.get_mut().await.map_err(bilibi_database::Error::from)?;
        let mut tx = self
            .mutations
            .begin(client, scope.mutation_context(action))
            .await?;
        match ledger::post(
            &mut tx,
            &self.settings,
            &self.events,
            &self.currencies,
            scope,
            company_id,
            kind,
            request,
            authority,
            None,
        )
        .await
        {
            Ok(saved) => {
                tx.commit().await?;
                Ok(saved)
            }
            Err(error) => {
                tx.rollback().await?;
                Err(error)
            }
        }
    }

    /// The four production postings on the caller's open audited transaction,
    /// for a module whose own record must commit with the posting or not at
    /// all (Production Execution's operation completion). The caller began
    /// `tx` with its own audit action; Inventory still checks its own write
    /// capability and company lock, and `authority` must be registered.
    async fn post_on(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        company_id: i64,
        kind: TransactionKind,
        request: &PostingRequest,
        authority: &'static PostingAuthority,
        custom_job: bool,
    ) -> Result<MaterialTransaction> {
        let authority = self.registered(authority)?;
        ledger::post(
            tx,
            &self.settings,
            &self.events,
            &self.currencies,
            scope,
            company_id,
            kind,
            request,
            authority,
            custom_job.then_some(ledger::PostingOrigin::CustomJob),
        )
        .await
    }

    /// [`Inventory::record_production_consumption`] on the caller's transaction.
    pub async fn record_production_consumption_on(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        company_id: i64,
        request: &PostingRequest,
        authority: &'static PostingAuthority,
    ) -> Result<MaterialTransaction> {
        self.post_on(
            tx,
            scope,
            company_id,
            TransactionKind::Consumption,
            request,
            authority,
            false,
        )
        .await
    }

    /// [`Inventory::record_output`] on the caller's transaction.
    pub async fn record_output_on(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        company_id: i64,
        request: &PostingRequest,
        authority: &'static PostingAuthority,
        custom_job: bool,
    ) -> Result<MaterialTransaction> {
        self.post_on(
            tx,
            scope,
            company_id,
            TransactionKind::Output,
            request,
            authority,
            custom_job,
        )
        .await
    }

    /// [`Inventory::record_production_correction`] on the caller's transaction.
    pub async fn record_production_correction_on(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        company_id: i64,
        request: &PostingRequest,
        authority: &'static PostingAuthority,
    ) -> Result<MaterialTransaction> {
        self.post_on(
            tx,
            scope,
            company_id,
            TransactionKind::Correction,
            request,
            authority,
            false,
        )
        .await
    }

    /// [`Inventory::record_transform`] on the caller's transaction.
    pub async fn record_transform_on(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        company_id: i64,
        request: &PostingRequest,
        authority: &'static PostingAuthority,
        custom_job: bool,
    ) -> Result<MaterialTransaction> {
        self.post_on(
            tx,
            scope,
            company_id,
            TransactionKind::Transform,
            request,
            authority,
            custom_job,
        )
        .await
    }

    /// The authority itself when it is a registered contribution's payload.
    pub(crate) fn registered(
        &self,
        authority: &'static PostingAuthority,
    ) -> Result<Option<&'static PostingAuthority>> {
        if self.posting_authority_registered(authority) {
            Ok(Some(authority))
        } else {
            Err(Error::UnregisteredPostingAuthority)
        }
    }

    /// Whether `authority` is a production posting authority contributed to
    /// [`crate::POSTING_AUTHORITIES`]: the contributed static itself, never an
    /// equal value built elsewhere. Only a module of Inventory's own
    /// container may contribute one; any other fails boot.
    pub fn posting_authority_registered(&self, authority: &PostingAuthority) -> bool {
        self.authorities
            .iter()
            .any(|registered| std::ptr::eq(*registered, authority))
    }

    /// Reads a production transaction posted by `authority` on a sibling's
    /// already-authorized write connection without requiring `configuration.view`.
    pub async fn get_production_transaction_on(
        &self,
        client: &(impl tokio_postgres::GenericClient + Sync),
        scope: &Scope,
        company_id: i64,
        transaction_id: i64,
        authority: &'static PostingAuthority,
    ) -> Result<MaterialTransaction> {
        let _ = self.registered(authority)?;
        if company_id < 1 {
            return Err(Error::CompanyNotFound);
        }
        bilibi_company::require_live(client, scope, company_id).await?;
        let tx = ledger::read(
            client,
            scope.tenant(),
            company_id,
            transaction_id,
            crate::access::show_costs(client, scope).await?,
        )
        .await?;
        if tx.posting_authority.as_deref() != Some(authority.module()) {
            return Err(Error::TransactionNotFound);
        }
        Ok(tx)
    }

    /// Receives stock with source evidence and an optional weigh ticket. A
    /// line may create a lot or unit identity (`identity`).
    pub async fn record_receipt(
        &self,
        db: &mut Db,
        scope: &Scope,
        company_id: i64,
        request: &PostingRequest,
    ) -> Result<MaterialTransaction> {
        self.post(
            db,
            scope,
            company_id,
            TransactionKind::Receipt,
            request,
            None,
        )
        .await
    }

    /// Moves stock between distinct locations, preserving its recorded basis
    /// and any identity a line cites.
    pub async fn record_transfer(
        &self,
        db: &mut Db,
        scope: &Scope,
        company_id: i64,
        request: &PostingRequest,
    ) -> Result<MaterialTransaction> {
        self.post(
            db,
            scope,
            company_id,
            TransactionKind::Transfer,
            request,
            None,
        )
        .await
    }

    /// Draws stock under locks; concurrent requests cannot spend it twice.
    /// Consumption against production context goes through
    /// [`Inventory::record_production_consumption`].
    pub async fn record_consumption(
        &self,
        db: &mut Db,
        scope: &Scope,
        company_id: i64,
        request: &PostingRequest,
    ) -> Result<MaterialTransaction> {
        self.post(
            db,
            scope,
            company_id,
            TransactionKind::Consumption,
            request,
            None,
        )
        .await
    }

    /// Consumption that may carry production context, posted by a
    /// registered `authority`.
    pub async fn record_production_consumption(
        &self,
        db: &mut Db,
        scope: &Scope,
        company_id: i64,
        request: &PostingRequest,
        authority: &'static PostingAuthority,
    ) -> Result<MaterialTransaction> {
        let authority = self.registered(authority)?;
        self.post(
            db,
            scope,
            company_id,
            TransactionKind::Consumption,
            request,
            authority,
        )
        .await
    }

    /// Production output into stock, posted by a registered `authority`. A
    /// line may create a lot or unit identity.
    pub async fn record_output(
        &self,
        db: &mut Db,
        scope: &Scope,
        company_id: i64,
        request: &PostingRequest,
        authority: &'static PostingAuthority,
    ) -> Result<MaterialTransaction> {
        let authority = self.registered(authority)?;
        self.post(
            db,
            scope,
            company_id,
            TransactionKind::Output,
            request,
            authority,
        )
        .await
    }

    /// Appends signed adjustments with a reason and an original transaction.
    /// Corrections may adjust a retired material; ordinary postings may not.
    /// A transaction that needed a posting authority is corrected through
    /// [`Inventory::record_production_correction`].
    pub async fn record_correction(
        &self,
        db: &mut Db,
        scope: &Scope,
        company_id: i64,
        request: &PostingRequest,
    ) -> Result<MaterialTransaction> {
        self.post(
            db,
            scope,
            company_id,
            TransactionKind::Correction,
            request,
            None,
        )
        .await
    }

    /// Corrects any recorded transaction, including one that needed a
    /// posting authority, posted by a registered `authority`.
    pub async fn record_production_correction(
        &self,
        db: &mut Db,
        scope: &Scope,
        company_id: i64,
        request: &PostingRequest,
        authority: &'static PostingAuthority,
    ) -> Result<MaterialTransaction> {
        let authority = self.registered(authority)?;
        self.post(
            db,
            scope,
            company_id,
            TransactionKind::Correction,
            request,
            authority,
        )
        .await
    }

    /// A material transform: `inputs` drawn from stock and `outputs` put
    /// into stock, committed with their genealogy links as one transaction,
    /// posted by a registered `authority`. Each native unit balances on its
    /// own; one whose inputs and outputs differ records the difference as a
    /// variance entry and needs `variance` evidence (`Variance required`),
    /// and evidence no difference uses is `No variance`.
    pub async fn record_transform(
        &self,
        db: &mut Db,
        scope: &Scope,
        company_id: i64,
        request: &PostingRequest,
        authority: &'static PostingAuthority,
    ) -> Result<MaterialTransaction> {
        let authority = self.registered(authority)?;
        self.post(
            db,
            scope,
            company_id,
            TransactionKind::Transform,
            request,
            authority,
        )
        .await
    }
}
