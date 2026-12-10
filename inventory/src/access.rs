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

/// Whether `scope` holds `capability` in `company` without a current desk.
/// Company 0 is never held. Impersonation is intersected the same way as
/// `effective_grants`.
pub(crate) async fn holds_without_desk(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    company: i64,
    capability: &str,
) -> Result<bool, Error> {
    if company < 1 {
        return Ok(false);
    }
    let effective = if let Some(principal) = scope.principal() {
        bilibi_authz::effective_system(client, scope.tenant(), principal).await?
    } else {
        let mut effective = bilibi_authz::effective_capabilities_in_company(
            client,
            scope,
            scope.user(),
            Some(company),
        )
        .await?;
        if let Some(impersonator) = scope.impersonator() {
            let operator = bilibi_authz::effective_capabilities_in_company(
                client,
                scope,
                impersonator.user(),
                Some(company),
            )
            .await?;
            effective
                .allowed
                .retain(|key| operator.reach_of(key) == Some(bilibi_authz::Reach::All));
        }
        effective
    };
    Ok(effective.allowed.contains(capability))
}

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
    for company in companies {
        if !holds_without_desk(client, scope, *company, CONFIGURATION_VIEW).await? {
            return Err(Error::CompanyNotFound);
        }
    }
    Ok(())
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
