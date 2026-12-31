//! Authorize the explicit operating company before reading or locking it.
//! Catalog maintenance, stock movements and production postings have separate
//! grants, and so do seeing costs and entering them. Inventory configuration
//! retains adjustments, settings and exception queues.
use crate::{
    contributions::{CONFIGURATION_MANAGE, CONFIGURATION_VIEW},
    error::{company, Error},
};
use bilibi_company::{authorize_work_target, require_writable};
use bilibi_tenancy::Scope;
use tokio_postgres::GenericClient;

/// Every id is a positive company where the person has a desk and may view.
/// Company 0 is refused and never queried.
pub(crate) async fn require_listed_companies(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    companies: &[i64],
) -> Result<(), Error> {
    if companies.iter().any(|company| *company < 1) {
        return Err(Error::CompanyNotFound);
    }
    if companies.is_empty() {
        return Ok(());
    }
    let held: std::collections::HashSet<_> =
        bilibi_company::work_companies(client, scope, &[CONFIGURATION_VIEW])
            .await?
            .into_iter()
            .map(|c| c.id.get())
            .collect();
    if companies.iter().all(|company| held.contains(company)) {
        Ok(())
    } else {
        Err(Error::CompanyNotFound)
    }
}

pub(crate) async fn readable(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    company_id: i64,
) -> Result<(), Error> {
    readable_for(client, scope, company_id, CONFIGURATION_VIEW).await
}

pub(crate) async fn readable_for(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    company_id: i64,
    capability: &str,
) -> Result<(), Error> {
    if company_id < 1 {
        return Err(Error::CompanyNotFound);
    }
    authorize_work_target(client, scope, company_id, capability)
        .await
        .map_err(company)?;
    Ok(())
}

pub(crate) async fn writable(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    company_id: i64,
) -> Result<(), Error> {
    writable_for(client, scope, company_id, CONFIGURATION_MANAGE).await
}

pub(crate) async fn writable_for(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    company_id: i64,
    capability: &str,
) -> Result<(), Error> {
    if company_id < 1 {
        return Err(Error::CompanyNotFound);
    }
    authorize_work_target(client, scope, company_id, capability)
        .await
        .map_err(company)?;
    require_writable(client, scope, company_id, true).await?;
    Ok(())
}

pub(crate) async fn catalog_writable(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    company_id: i64,
) -> Result<(), Error> {
    writable_for(
        client,
        scope,
        company_id,
        crate::contributions::CATALOG_MANAGE,
    )
    .await
}

pub(crate) async fn valuation(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    company_id: i64,
) -> Result<(), Error> {
    readable_for(
        client,
        scope,
        company_id,
        crate::contributions::VALUATION_VIEW,
    )
    .await
}

/// Type a cost the ledger will book.
pub(crate) async fn cost_input(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    company_id: i64,
) -> Result<(), Error> {
    writable_for(
        client,
        scope,
        company_id,
        crate::contributions::VALUATION_MANAGE,
    )
    .await
}

/// Settle costs and close periods, which needs their figures in view.
pub(crate) async fn valuation_writable(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    company_id: i64,
) -> Result<(), Error> {
    valuation(client, scope, company_id).await?;
    cost_input(client, scope, company_id).await
}

/// Resolve or dismiss a priced exception: it books (or drops) a cost and
/// changes stock records, so it needs both.
pub(crate) async fn priced_exception_writable(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    company_id: i64,
) -> Result<(), Error> {
    valuation_writable(client, scope, company_id).await?;
    writable(client, scope, company_id).await
}

pub(crate) async fn stock_writable(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    company_id: i64,
) -> Result<(), Error> {
    writable_for(client, scope, company_id, crate::contributions::STOCK_POST).await
}

// Valuation is tenant-scoped. Decide once for a whole page of already
// authorized stock records, including a page spanning several companies.
pub(crate) async fn show_costs(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
) -> Result<bool, Error> {
    Ok(
        bilibi_authz::decide(client, scope, crate::contributions::VALUATION_VIEW)
            .await?
            .allowed,
    )
}
