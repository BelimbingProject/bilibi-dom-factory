//! The two gates every operation passes, in the facade, before its own work:
//! a read needs its view capability and a live company of the scope's tenant
//! (Bilimbi `live_company/2`); a write needs its manage capability, the
//! company as an authorized target, and takes the company row so an archived
//! company is judged as the write will see it (`lock_writable_company`).
//!
//! Units, locations, material types, materials, conversions and item
//! settings are configuration (`factory.inventory.configuration.*`); the item
//! master is gated by Belimbing's `commerce.inventory.item.*` keys. An
//! operation that writes both, such as creating a material with its item,
//! needs both.
use crate::{
    contributions::{CONFIGURATION_MANAGE, CONFIGURATION_VIEW},
    error::{company, Error},
};
use bilibi_company::{authorize_work_target, require_writable};
use bilibi_tenancy::Scope;
use tokio_postgres::GenericClient;

/// Every id is a positive company the role may view without a current desk.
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
    // One question for the whole list, never one per company. A role bound to
    // one company does not count: this capability is not company-scoped.
    let held = bilibi_authz::companies_holding_any(client, scope, companies, &[CONFIGURATION_VIEW])
        .await?;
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
