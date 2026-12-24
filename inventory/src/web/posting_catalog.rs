//! Choices and labels shared by the stock and lot pages.
use super::{valuation_shared::quantity_with_unit, Ctx, Notice};
use crate::{ledger_request::Observation, IdentityKind, Location, MaterialTransaction, Unit};
use bilibi_database::{Db, Error, Result};
use bilibi_ui::Choice;
use std::collections::HashMap;

const CHOICE_PAGE: i64 = 50;

#[derive(Clone, Debug, Default)]
pub(super) struct MaterialChoices {
    pub(super) hits: Vec<MaterialChoice>,
    pub(super) selected: Option<MaterialChoice>,
}

impl MaterialChoices {
    pub(super) async fn load(
        &mut self,
        db: &Db,
        ctx: &Ctx<'_>,
        company_id: i64,
        query: &str,
        selected_id: Option<i64>,
        notice: &mut Notice,
    ) -> Result<()> {
        self.hits.clear();
        self.selected = None;
        let inventory = ctx.inventory();
        if let Some(rows) = notice.take(
            inventory
                .search_material_choices(db, ctx.scope, company_id, query, None, CHOICE_PAGE)
                .await,
        )? {
            self.hits = rows.into_iter().map(MaterialChoice::from_listed).collect();
        }
        if let Some(id) = selected_id.filter(|id| *id > 0) {
            if !self.hits.iter().any(|row| row.item_id == id) {
                if let Some(rows) = notice.take(
                    inventory
                        .list_materials_by_ids_in(db, ctx.scope, &[company_id], &[id])
                        .await,
                )? {
                    self.selected = rows.into_iter().next().map(MaterialChoice::from_listed);
                }
            }
        }
        Ok(())
    }

    pub(super) fn choices(&self) -> Vec<Choice> {
        self.hits.iter().map(MaterialChoice::to_choice).collect()
    }

    pub(super) fn label(&self, value: &str) -> Option<String> {
        let id = value.trim().parse::<i64>().ok().filter(|id| *id > 0)?;
        self.hits
            .iter()
            .chain(self.selected.iter())
            .find(|row| row.item_id == id)
            .map(|row| row.to_choice().text())
    }
}

#[derive(Clone, Debug, Default)]
pub(super) struct LocationChoices {
    pub(super) hits: Vec<Location>,
    pub(super) selected: Option<Location>,
}

impl LocationChoices {
    pub(super) async fn load_by_id(
        &mut self,
        db: &Db,
        ctx: &Ctx<'_>,
        company_id: i64,
        query: &str,
        selected_id: Option<i64>,
        notice: &mut Notice,
    ) -> Result<()> {
        self.hits.clear();
        self.selected = None;
        let inventory = ctx.inventory();
        if let Some(rows) = notice.take(
            inventory
                .search_location_choices(db, ctx.scope, company_id, query, &[], CHOICE_PAGE)
                .await,
        )? {
            self.hits = rows;
        }
        if let Some(id) = selected_id.filter(|id| *id > 0) {
            if !self.hits.iter().any(|loc| loc.id == id) {
                match inventory.get_location(db, ctx.scope, company_id, id).await {
                    Ok(loc) => self.selected = Some(loc),
                    Err(crate::Error::LocationNotFound) => {}
                    Err(error) => {
                        let _ = notice.take(Err::<(), _>(error))?;
                    }
                }
            }
        }
        Ok(())
    }

    pub(super) async fn load_by_code(
        &mut self,
        db: &Db,
        ctx: &Ctx<'_>,
        company_id: i64,
        query: &str,
        selected_code: &str,
        notice: &mut Notice,
    ) -> Result<()> {
        self.hits.clear();
        self.selected = None;
        let inventory = ctx.inventory();
        if let Some(rows) = notice.take(
            inventory
                .search_location_choices(db, ctx.scope, company_id, query, &[], CHOICE_PAGE)
                .await,
        )? {
            self.hits = rows;
        }
        let code = selected_code.trim().to_uppercase();
        if !code.is_empty() && !self.hits.iter().any(|loc| loc.code == code) {
            if let Some(found) = notice.take(
                inventory
                    .get_location_by_code(db, ctx.scope, company_id, &code)
                    .await,
            )? {
                self.selected = found;
            }
        }
        Ok(())
    }

    pub(super) fn id_choices(&self) -> Vec<Choice> {
        self.hits
            .iter()
            .map(|loc| Choice::new(&loc.name, loc.id.to_string()).detail(&loc.code))
            .collect()
    }

    pub(super) fn id_label(&self, value: &str) -> Option<String> {
        let id = value.trim().parse::<i64>().ok().filter(|id| *id > 0)?;
        self.hits
            .iter()
            .chain(self.selected.iter())
            .find(|loc| loc.id == id)
            .map(|loc| {
                Choice::new(&loc.name, loc.id.to_string())
                    .detail(&loc.code)
                    .text()
            })
    }

    pub(super) fn code_choices(&self) -> Vec<Choice> {
        self.hits
            .iter()
            .map(|loc| Choice::new(&loc.name, &loc.code).detail(&loc.code))
            .collect()
    }

    pub(super) fn code_label(&self, value: &str) -> Option<String> {
        let code = value.trim().to_uppercase();
        if code.is_empty() {
            return None;
        }
        self.hits
            .iter()
            .chain(self.selected.iter())
            .find(|loc| loc.code == code)
            .map(|loc| Choice::new(&loc.name, &loc.code).detail(&loc.code).text())
            .or(Some(code))
    }
}

#[derive(Clone, Debug, Default)]
pub(super) struct UnitChoices {
    pub(super) hits: Vec<Unit>,
    pub(super) selected: Option<Unit>,
}

impl UnitChoices {
    pub(super) async fn load(
        &mut self,
        db: &Db,
        ctx: &Ctx<'_>,
        company_id: i64,
        query: &str,
        selected_id: Option<i64>,
        notice: &mut Notice,
    ) -> Result<()> {
        self.hits.clear();
        self.selected = None;
        let inventory = ctx.inventory();
        if let Some(rows) = notice.take(
            inventory
                .search_unit_choices(db, ctx.scope, company_id, query, &[], CHOICE_PAGE)
                .await,
        )? {
            self.hits = rows;
        }
        if let Some(id) = selected_id.filter(|id| *id > 0) {
            if !self.hits.iter().any(|u| u.id == id) {
                match inventory.get_unit(db, ctx.scope, company_id, id).await {
                    Ok(unit) => self.selected = Some(unit),
                    Err(crate::Error::UnitNotFound) => {}
                    Err(error) => {
                        let _ = notice.take(Err::<(), _>(error))?;
                    }
                }
            }
        }
        Ok(())
    }

    pub(super) fn choices(&self) -> Vec<Choice> {
        self.hits
            .iter()
            .filter(|u| !u.retired)
            .map(|u| {
                Choice::new(format!("{} ({})", u.name, u.code), u.id.to_string()).detail(&u.code)
            })
            .collect()
    }

    pub(super) fn label(&self, value: &str) -> Option<String> {
        let id = value.trim().parse::<i64>().ok().filter(|id| *id > 0)?;
        self.hits
            .iter()
            .chain(self.selected.iter())
            .find(|u| u.id == id)
            .map(|u| {
                Choice::new(format!("{} ({})", u.name, u.code), u.id.to_string())
                    .detail(&u.code)
                    .text()
            })
    }
}

#[derive(Clone, Debug, Default)]
pub(super) struct LotChoices {
    pub(super) hits: Vec<crate::ListedIdentity>,
}

impl LotChoices {
    pub(super) async fn load(
        &mut self,
        db: &Db,
        ctx: &Ctx<'_>,
        company_id: i64,
        item_id: Option<i64>,
        query: &str,
        notice: &mut Notice,
    ) -> Result<()> {
        self.hits.clear();
        if let Some(rows) = notice.take(
            ctx.inventory()
                .search_identity_choices(
                    db,
                    ctx.scope,
                    company_id,
                    item_id,
                    query,
                    None,
                    CHOICE_PAGE,
                )
                .await,
        )? {
            self.hits = rows;
        }
        Ok(())
    }

    pub(super) fn choices(&self) -> Vec<Choice> {
        self.hits
            .iter()
            .map(|row| {
                Choice::new(&row.identity.code, &row.identity.code).detail(format!(
                    "{} · {}",
                    row.sku,
                    kind_label(row.identity.kind)
                ))
            })
            .collect()
    }

    pub(super) fn label(&self, value: &str) -> Option<String> {
        let code = value.trim();
        if code.is_empty() {
            return None;
        }
        self.hits
            .iter()
            .find(|row| row.identity.code == code)
            .map(|row| {
                Choice::new(&row.identity.code, &row.identity.code)
                    .detail(format!("{} · {}", row.sku, kind_label(row.identity.kind)))
                    .text()
            })
            .or_else(|| Some(code.to_owned()))
    }
}

pub(super) async fn lookup_location_id(
    db: &Db,
    ctx: &Ctx<'_>,
    company_id: i64,
    code: Option<&str>,
    notice: &mut Notice,
) -> Result<Option<i64>> {
    let Some(code) = code.map(str::trim).filter(|code| !code.is_empty()) else {
        return Ok(None);
    };
    Ok(notice
        .take(
            ctx.inventory()
                .get_location_by_code(db, ctx.scope, company_id, code)
                .await,
        )?
        .flatten()
        .map(|loc| loc.id))
}

pub(super) async fn lookup_material_by_sku(
    db: &Db,
    ctx: &Ctx<'_>,
    company_id: i64,
    sku: Option<&str>,
    notice: &mut Notice,
) -> Result<Option<crate::Material>> {
    let Some(sku) = sku.map(str::trim).filter(|sku| !sku.is_empty()) else {
        return Ok(None);
    };
    Ok(notice
        .take(
            ctx.inventory()
                .get_material_by_sku(db, ctx.scope, company_id, sku)
                .await,
        )?
        .flatten())
}

pub(super) async fn lookup_material_lot_tracked(
    db: &Db,
    ctx: &Ctx<'_>,
    company_id: i64,
    item_id: i64,
) -> Result<bool> {
    match ctx
        .inventory()
        .get_material(db, ctx.scope, company_id, item_id)
        .await
    {
        Ok(mat) => Ok(mat.lot_tracked),
        Err(crate::Error::Access(Error::Unauthorized)) => Err(Error::Unauthorized),
        Err(_) => Ok(false),
    }
}

#[derive(Clone, Debug)]
pub(super) struct MaterialChoice {
    pub(super) item_id: i64,
    pub(super) sku: String,
    pub(super) title: String,
    pub(super) unit_code: String,
}

impl MaterialChoice {
    fn from_listed(row: crate::materials::ListedMaterial) -> Self {
        Self {
            item_id: row.material.item_id,
            sku: row.material.sku,
            title: row.title,
            unit_code: row.material.native_unit.code,
        }
    }

    fn to_choice(&self) -> Choice {
        Choice::new(
            format!("{} · {}", self.sku, self.title),
            self.item_id.to_string(),
        )
        .detail(&self.unit_code)
    }
}

#[derive(Clone, Debug)]
pub(super) struct Catalog {
    pub(super) has_materials: bool,
    pub(super) materials: Vec<MaterialChoice>,
    pub(super) material_labels: HashMap<i64, MaterialChoice>,
    pub(super) identity_labels: HashMap<i64, String>,
    pub(super) locations: Vec<Location>,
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
            identities: Vec::new(),
            transactions: Vec::new(),
        }
    }

    pub(super) async fn load(db: &Db, ctx: &Ctx<'_>, notice: &mut Notice) -> Result<Option<Self>> {
        Self::load_shell(db, ctx, ctx.company(), notice).await
    }

    /// Locations for labels and posting location choosers. Materials, lots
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
            identities: Vec::new(),
            transactions: Vec::new(),
        }))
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
            self.material_labels
                .insert(row.material.item_id, MaterialChoice::from_listed(row));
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
            .map(MaterialChoice::from_listed)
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
