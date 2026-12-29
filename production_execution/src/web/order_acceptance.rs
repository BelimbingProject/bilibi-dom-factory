//! The approved remaining work of an imported order that was accepted here,
//! shown on `/factory/orders/{id}` beside the plan it came with.
use super::{order_detail::OrderDetail, order_shared as os, shared as s};
use bilibi_database::{Db, Error, Result};
use bilibi_principal_directory::{PrincipalKind, PrincipalRef, Query};
use bilibi_tenancy::Scope;
use bilibi_ui::{Fact, Html};

pub(super) struct Accepted {
    record: crate::OrderAcceptance,
    by: String,
}

impl OrderDetail {
    pub(super) async fn load_acceptance(
        &mut self,
        db: &Db,
        scope: &Scope,
        order: &crate::Order,
    ) -> Result<()> {
        self.acceptance = None;
        let found = os::refusal(
            self.pages
                .execution
                .get_order_acceptance(db, scope, order.company_id, order.id)
                .await,
        )?;
        let Ok(Some(record)) = found else {
            return Ok(());
        };
        let user = record.actor.acting_for_user_id.unwrap_or(record.actor.id);
        let person = PrincipalRef::new(PrincipalKind::User, user).map_err(|_| Error::Internal)?;
        let client = db.get().await?;
        let name = self
            .pages
            .directory
            .rank(&**client, scope, &[person], &Query::default())
            .await
            .map_err(|_| Error::Internal)?
            .label(person);
        let by = if record.actor.acting_for_user_id.is_some() {
            format!("{name}, using AI")
        } else {
            name
        };
        self.acceptance = Some(Accepted { record, by });
        Ok(())
    }

    pub(super) fn acceptance_facts(&self) -> Result<Vec<Fact<'static>>> {
        let Some(Accepted { record, by }) = &self.acceptance else {
            return Ok(Vec::new());
        };
        Ok(vec![
            Fact {
                title: "Approved remaining",
                id: "order-fact-remaining",
                value: Html::text(&format!(
                    "{} {}",
                    s::quantity(&record.remaining_quantity),
                    record.unit_code
                )),
            },
            Fact {
                title: "New work from",
                id: "order-fact-live-from",
                value: os::render_instant(&self.display, "order-live-from", record.live_from)?,
            },
            Fact {
                title: "Accepted at",
                id: "order-fact-accepted",
                value: os::render_instant(&self.display, "order-accepted-at", record.accepted_at)?,
            },
            Fact {
                title: "Accepted by",
                id: "order-fact-accepted-by",
                value: Html::text(by),
            },
            Fact {
                title: "Reason for accepting",
                id: "order-fact-accepted-reason",
                value: Html::text(&record.reason),
            },
        ])
    }
}
