//! Choices and labels shared by the stock and lot pages.
use super::{valuation_shared::quantity_with_unit, Ctx, Notice};
use crate::{ledger_request::Observation, IdentityKind, Location, MaterialTransaction, Unit};
use bilibi_database::{Db, Result};
use bilibi_ui::Choice;
use std::collections::HashMap;

#[derive(Clone, Debug)]
pub(super) struct MaterialChoice {
    pub(super) item_id: i64,
    pub(super) sku: String,
    pub(super) title: String,
    pub(super) unit_code: String,
    pub(super) lot_tracked: bool,
}

#[derive(Clone, Debug)]
pub(super) struct Catalog {
    pub(super) has_materials: bool,
    pub(super) materials: Vec<MaterialChoice>,
    pub(super) material_labels: HashMap<i64, MaterialChoice>,
    pub(super) identity_labels: HashMap<i64, String>,
    pub(super) locations: Vec<Location>,
    pub(super) units: Vec<Unit>,
    pub(super) identities: Vec<crate::ListedIdentity>,
    pub(super) transactions: Vec<MaterialTransaction>,
}

impl Catalog {
    pub(super) fn empty() -> Self {
        Self {
            has_materials: false,
            materials: Vec::new(),
            material_labels: HashMap::new(),
            identity_labels: HashMap::new(),
            locations: Vec::new(),
            units: Vec::new(),
            identities: Vec::new(),
            transactions: Vec::new(),
        }
    }

    pub(super) async fn load(db: &Db, ctx: &Ctx<'_>, notice: &mut Notice) -> Result<Option<Self>> {
        Self::load_shell(db, ctx, ctx.company(), notice).await
    }

    /// Locations and units for labels and location choosers. Materials, lots
    /// and movements are loaded for the rows on the page, or by search.
    pub(super) async fn load_shell(
        db: &Db,
        ctx: &Ctx<'_>,
        company_id: i64,
        notice: &mut Notice,
    ) -> Result<Option<Self>> {
        let inventory = ctx.inventory();
        let Some(locations) = notice.take(
            inventory
                .list_locations(db, ctx.scope, company_id, Some(500))
                .await,
        )?
        else {
            return Ok(None);
        };
        let Some(units) = notice.take(
            inventory
                .list_units(db, ctx.scope, company_id, Some(500))
                .await,
        )?
        else {
            return Ok(None);
        };
        let Some(any_material) = notice.take(
            inventory
                .list_materials(db, ctx.scope, company_id, Some(1))
                .await,
        )?
        else {
            return Ok(None);
        };
        Ok(Some(Self {
            has_materials: !any_material.is_empty(),
            materials: Vec::new(),
            material_labels: HashMap::new(),
            identity_labels: HashMap::new(),
            locations,
            units,
            identities: Vec::new(),
            transactions: Vec::new(),
        }))
    }

    pub(super) async fn fill_exceptions(
        &mut self,
        db: &Db,
        ctx: &Ctx<'_>,
        company_id: i64,
        include_identities: bool,
        notice: &mut Notice,
    ) -> Result<()> {
        let inventory = ctx.inventory();
        if let Some((materials, total)) = notice.take(
            inventory
                .list_materials_page(db, ctx.scope, company_id, "", 500, 0)
                .await,
        )? {
            self.has_materials = total > 0;
            self.materials = materials
                .into_iter()
                .map(|row| MaterialChoice {
                    item_id: row.material.item_id,
                    sku: row.material.sku,
                    title: row.title,
                    unit_code: row.material.native_unit.code,
                    lot_tracked: row.material.lot_tracked,
                })
                .collect();
        }
        if include_identities {
            if let Some(identities) = notice.take(
                inventory
                    .list_identities(db, ctx.scope, company_id, None, None, None, Some(500))
                    .await,
            )? {
                self.identities = identities;
            }
        }
        Ok(())
    }

    pub(super) async fn include_materials(
        &mut self,
        db: &Db,
        ctx: &Ctx<'_>,
        companies: &[i64],
        ids: &[i64],
        notice: &mut Notice,
    ) -> Result<()> {
        if companies.is_empty() || ids.is_empty() {
            return Ok(());
        }
        let Some(materials) = notice.take(
            ctx.inventory()
                .list_materials_by_ids_in(db, ctx.scope, companies, ids)
                .await,
        )?
        else {
            return Ok(());
        };
        for row in materials {
            self.material_labels.insert(
                row.material.item_id,
                MaterialChoice {
                    item_id: row.material.item_id,
                    sku: row.material.sku,
                    title: row.title,
                    unit_code: row.material.native_unit.code,
                    lot_tracked: row.material.lot_tracked,
                },
            );
        }
        Ok(())
    }

    pub(super) async fn include_identities(
        &mut self,
        db: &Db,
        ctx: &Ctx<'_>,
        company_id: i64,
        ids: &[i64],
        notice: &mut Notice,
    ) -> Result<()> {
        if ids.is_empty() || company_id < 1 {
            return Ok(());
        }
        let Some(identities) = notice.take(
            ctx.inventory()
                .list_identities_by_ids(db, ctx.scope, company_id, ids)
                .await,
        )?
        else {
            return Ok(());
        };
        for identity in identities {
            self.identity_labels.insert(identity.id, identity.code);
        }
        Ok(())
    }

    pub(super) async fn fill_posting(
        &mut self,
        db: &Db,
        ctx: &Ctx<'_>,
        company_id: i64,
        form: &super::posting::PostForm,
        notice: &mut Notice,
    ) -> Result<()> {
        let inventory = ctx.inventory();
        let item_id = form.item_id.parse::<i64>().ok().filter(|id| *id > 0);
        let identity_id = form.identity_id.parse::<i64>().ok().filter(|id| *id > 0);
        let movement_id = form
            .corrects_transaction_id
            .parse::<i64>()
            .ok()
            .filter(|id| *id > 0);
        let Some(materials) = notice.take(
            inventory
                .search_material_choices(db, ctx.scope, company_id, &form.item_query, item_id, 50)
                .await,
        )?
        else {
            return Ok(());
        };
        self.materials = materials
            .into_iter()
            .map(|row| MaterialChoice {
                item_id: row.material.item_id,
                sku: row.material.sku,
                title: row.title,
                unit_code: row.material.native_unit.code,
                lot_tracked: row.material.lot_tracked,
            })
            .collect();
        if let Some(identities) = notice.take(
            inventory
                .search_identity_choices(
                    db,
                    ctx.scope,
                    company_id,
                    item_id,
                    &form.identity_query,
                    identity_id,
                    50,
                )
                .await,
        )? {
            self.identities = identities;
        }
        if form.action == super::posting::PostAction::Count {
            if let Some(transactions) = notice.take(
                inventory
                    .search_transaction_choices(
                        db,
                        ctx.scope,
                        company_id,
                        item_id,
                        &form.movement_query,
                        movement_id,
                        50,
                    )
                    .await,
            )? {
                self.transactions = transactions;
            }
        }
        Ok(())
    }

    pub(super) fn sku(&self, item_id: i64) -> String {
        self.material_labels
            .get(&item_id)
            .or_else(|| {
                self.materials
                    .iter()
                    .find(|material| material.item_id == item_id)
            })
            .map(|material| material.sku.clone())
            .unwrap_or_else(|| format!("Item {item_id}"))
    }

    pub(super) fn unit_code(&self, item_id: i64) -> String {
        self.material_labels
            .get(&item_id)
            .or_else(|| {
                self.materials
                    .iter()
                    .find(|material| material.item_id == item_id)
            })
            .map(|material| material.unit_code.clone())
            .unwrap_or_default()
    }

    pub(super) fn identity_code(&self, id: i64) -> String {
        self.identity_labels
            .get(&id)
            .cloned()
            .or_else(|| {
                self.identities
                    .iter()
                    .find(|row| row.identity.id == id)
                    .map(|row| row.identity.code.clone())
            })
            .unwrap_or_else(|| format!("#{id}"))
    }

    pub(super) fn location_label(&self, id: i64) -> String {
        self.locations
            .iter()
            .find(|location| location.id == id)
            .map(|location| format!("{} · {}", location.code, location.name))
            .unwrap_or_else(|| format!("Location {id}"))
    }

    pub(super) fn material_choices(&self) -> Vec<Choice> {
        self.materials
            .iter()
            .map(|material| {
                Choice::new(
                    format!("{} · {}", material.sku, material.title),
                    material.item_id.to_string(),
                )
                .detail(&material.unit_code)
            })
            .collect()
    }

    pub(super) fn location_choices(&self) -> Vec<Choice> {
        self.locations
            .iter()
            .map(|location| {
                Choice::new(&location.name, location.id.to_string()).detail(&location.code)
            })
            .collect()
    }

    pub(super) fn identity_choices(&self, item_id: Option<i64>) -> Vec<Choice> {
        self.identities
            .iter()
            .filter(|row| item_id.is_none_or(|item| row.identity.item_id == item))
            .map(|row| {
                Choice::new(&row.identity.code, row.identity.id.to_string()).detail(format!(
                    "{} · {}",
                    row.sku,
                    kind_label(row.identity.kind)
                ))
            })
            .collect()
    }

    pub(super) fn transaction_choices(&self, item_id: Option<i64>) -> Vec<Choice> {
        self.transactions
            .iter()
            .filter(|transaction| {
                item_id.is_none_or(|item| {
                    transaction
                        .entries
                        .iter()
                        .any(|entry| entry.item_id == Some(item))
                })
            })
            .map(|transaction| {
                let evidence = transaction.evidence.chars().take(60).collect::<String>();
                Choice::new(
                    format!("{} #{}", movement_label(transaction), transaction.id),
                    transaction.id.to_string(),
                )
                .detail(evidence)
            })
            .collect()
    }
}

pub(super) fn kind_label(kind: IdentityKind) -> &'static str {
    match kind {
        IdentityKind::Lot => "Lot",
        IdentityKind::Unit => "Unit",
    }
}

pub(super) fn movement_label(transaction: &MaterialTransaction) -> &'static str {
    if transaction.kind == "correction"
        && transaction
            .entries
            .iter()
            .any(|entry| entry.observation == Some(Observation::Counted))
    {
        "Count"
    } else if transaction.kind == "consumption" {
        "Issue"
    } else {
        super::valuation_shared::tx_kind_label(&transaction.kind)
    }
}

pub(super) fn movement_summary(transaction: &MaterialTransaction, catalog: &Catalog) -> String {
    let mut parts = Vec::new();
    for entry in transaction
        .entries
        .iter()
        .filter(|entry| entry.role == "stock")
    {
        let Some(item_id) = entry.item_id else {
            continue;
        };
        let place = entry
            .location_id
            .map(|id| catalog.location_label(id))
            .unwrap_or_else(|| "—".into());
        parts.push(format!(
            "{} {} at {}",
            catalog.sku(item_id),
            quantity_with_unit(&entry.native_quantity, &catalog.unit_code(item_id)),
            place
        ));
    }
    if parts.is_empty() {
        transaction.evidence.clone()
    } else {
        parts.join("; ")
    }
}
