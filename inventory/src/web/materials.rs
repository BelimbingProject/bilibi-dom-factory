//! `/factory/materials` (Bilimbi `Web.MaterialsLive`): register an item with a
//! native unit, a material type and typed values, and edit or retire it.
use super::*;
use crate::{InventoryRole, ItemSettings, Map, Material, MaterialType, Unit};
use bilibi_ui::{
    choices, list_state::PageCounts, BuiltinColumn, Cell, EmptyState, Field, FilterToolbar,
    FlexTable, InputKind, ListSpec, ListState, Pagination, TableEmpty, ToolbarControl,
};
use serde_json::json;
use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, LazyLock},
};

const PAGE_SIZES: [u64; 3] = [25, 50, 100];
static SPEC: LazyLock<Arc<ListSpec>> = LazyLock::new(|| {
    ListSpec {
        page_sizes: PAGE_SIZES.to_vec(),
        default_page_size: 25,
        filters: BTreeMap::new(),
        omit_blank: vec!["search".into()],
        omit_defaults: true,
        ..ListSpec::default()
    }
    .shared()
    .expect("materials list spec")
});

#[derive(Clone)]
struct Form {
    sku: String,
    title: String,
    status: String,
    currency_code: String,
    description: String,
    native_unit_id: String,
    material_type_id: String,
    inventory_role: String,
    lot_tracked: bool,
    properties: String,
}

impl Default for Form {
    fn default() -> Self {
        Self {
            sku: String::new(),
            title: String::new(),
            status: String::new(),
            currency_code: String::new(),
            description: String::new(),
            native_unit_id: String::new(),
            material_type_id: String::new(),
            inventory_role: String::new(),
            lot_tracked: false,
            properties: "{}".into(),
        }
    }
}

pub(super) struct Materials {
    notice: Notice,
    requested_sku: Option<String>,
    edit: Edit,
    form: Form,
    confirming: Option<i64>,
    materials: Vec<Material>,
    units: Vec<Unit>,
    types: Vec<MaterialType>,
    settings: ItemSettings,
    companies: Vec<(i64, String)>,
    /// `None` when the request did not name `company`. `Some("")` lists every
    /// allowed company.
    company_query: Option<String>,
    columns: ListColumns,
    list: ListState,
    total: u64,
    titles: HashMap<(i64, i64), String>,
}

/// Bilimbi's `decode_properties`: a JSON object, else the facade refuses.
fn properties(json: &str) -> std::result::Result<Map<String, Value>, crate::Error> {
    match serde_json::from_str(json) {
        Ok(Value::Object(map)) => Ok(map),
        _ => Err(crate::Error::InvalidProperties),
    }
}

impl Materials {
    pub(super) async fn open(
        db: &bilibi_database::Db,
        ctx: &Ctx<'_>,
        query: &std::collections::HashMap<String, String>,
    ) -> Result<Self> {
        let mut page = Self {
            notice: Notice::default(),
            requested_sku: query
                .get("search")
                .filter(|_| query.get("new").is_some_and(|v| v == "1"))
                .cloned(),
            edit: Edit::Closed,
            form: Form::default(),
            confirming: None,
            materials: Vec::new(),
            units: Vec::new(),
            types: Vec::new(),
            settings: ItemSettings::default(),
            companies: Vec::new(),
            company_query: query.get("company").cloned(),
            list: ListState::parse(query, SPEC.clone()).map_err(|_| Error::Internal)?,
            total: 0,
            titles: HashMap::new(),
            columns: ListColumns::mount(
                "materials",
                vec![
                    BuiltinColumn::new("company", "Company"),
                    BuiltinColumn::new("sku", "SKU"),
                    BuiltinColumn::new("name", "Name"),
                    BuiltinColumn::new("native_unit", "Native unit"),
                    BuiltinColumn::new("type", "Type"),
                    BuiltinColumn::new("inventory_role", "Inventory role"),
                    BuiltinColumn::new("lot_tracked", "Lot tracked"),
                    BuiltinColumn::new("state", "State"),
                ],
            )
            .map_err(|_| Error::Internal)?,
        };
        page.load(db, ctx).await?;
        // A receipt can point straight at a missing SKU. Only open the
        // creator at this desk, and never offer a duplicate after a fix.
        if page.requested_sku.is_some()
            && !page.list.search.is_empty()
            && query.get("company").and_then(|id| id.parse().ok()) == Some(ctx.company())
            && page.companies.iter().any(|(id, _)| *id == ctx.company())
            && ctx.can(db, crate::contributions::CATALOG_MANAGE).await?
            && ctx.can(db, crate::contributions::ITEM_CREATE).await?
        {
            if let Some(None) = page.notice.take(
                ctx.inventory()
                    .get_material_by_sku(db, ctx.scope, ctx.company(), &page.list.search)
                    .await,
            )? {
                page.edit = Edit::New;
                page.form.sku.clone_from(&page.list.search);
            }
        }
        Ok(page)
    }

    pub(super) fn query(&self) -> std::collections::HashMap<String, String> {
        let mut query = self.list.to_params();
        if let Some(company) = &self.company_query {
            query.insert("company".into(), company.clone());
        }
        query
    }

    pub(super) async fn apply_params(
        &mut self,
        db: &bilibi_database::Db,
        ctx: &Ctx<'_>,
        query: &std::collections::HashMap<String, String>,
    ) -> Result<()> {
        self.company_query = query.get("company").cloned();
        self.list = ListState::parse(query, SPEC.clone()).map_err(|_| Error::Internal)?;
        self.notice.error = None;
        self.load(db, ctx).await
    }

    pub(super) async fn load(&mut self, db: &bilibi_database::Db, ctx: &Ctx<'_>) -> Result<()> {
        self.materials.clear();
        self.titles.clear();
        self.total = 0;
        self.units.clear();
        self.types.clear();
        self.settings = ItemSettings::default();
        self.companies = super::stock::allowed_companies(db, ctx.scope).await?;
        let allowed: Vec<i64> = self.companies.iter().map(|(id, _)| *id).collect();
        let selected = super::pick_company(
            self.company_query.is_some(),
            self.company_query.as_deref().unwrap_or(""),
            ctx.desk,
            &allowed,
        );
        self.company_query = Some(selected.map(|id| id.to_string()).unwrap_or_default());
        let listed = match selected {
            Some(id) => vec![id],
            None => allowed,
        };
        if listed.is_empty() {
            if !ctx.can_view(db).await? {
                self.notice.denied("view materials");
            }
        } else {
            let inventory = ctx.inventory();
            let limit = self.list.page_size as i64;
            let offset = self.list.offset() as i64;
            let loaded = async {
                Ok::<_, crate::Error>((
                    inventory
                        .list_materials_page_in(
                            db,
                            ctx.scope,
                            &listed,
                            &self.list.search,
                            limit,
                            offset,
                        )
                        .await?,
                    inventory
                        .list_material_types_in(db, ctx.scope, &listed, ROWS)
                        .await?,
                ))
            }
            .await;
            if let Some(((mut rows, total), types)) = self.notice.take(loaded)? {
                self.total = total.max(0) as u64;
                let pages = self.total.div_ceil(self.list.page_size.max(1));
                if self.list.clamp_to_last_page(pages, true)
                    && self.total > 0
                    && self.list.offset() as i64 != offset
                {
                    let clamped = self.list.offset() as i64;
                    if let Some((clamped_rows, _)) = self.notice.take(
                        inventory
                            .list_materials_page_in(
                                db,
                                ctx.scope,
                                &listed,
                                &self.list.search,
                                limit,
                                clamped,
                            )
                            .await,
                    )? {
                        rows = clamped_rows;
                    } else {
                        rows.clear();
                    }
                }
                self.titles = rows
                    .iter()
                    .map(|row| {
                        (
                            (row.material.company_id, row.material.item_id),
                            row.title.clone(),
                        )
                    })
                    .collect();
                self.materials = rows.into_iter().map(|row| row.material).collect();
                self.types = types;
            }
            if let Some(company) = selected.or(ctx.desk).filter(|id| *id > 0) {
                let catalog = async {
                    Ok::<_, crate::Error>((
                        inventory.list_units(db, ctx.scope, company, ROWS).await?,
                        inventory.item_settings(db, ctx.scope, company).await?,
                    ))
                }
                .await;
                if let Some((units, settings)) = self.notice.take(catalog)? {
                    self.units = units;
                    self.settings = settings;
                }
            }
        }
        self.columns.load(&self.materials, |material| {
            format!("{}-{}", material.company_id, material.item_id)
        });
        Ok(())
    }

    pub(super) async fn event(
        &mut self,
        db: &mut bilibi_database::Db,
        ctx: &Ctx<'_>,
        credential: &str,
        value: &Value,
    ) -> Result<()> {
        match event(value)? {
            "grid" => grid(&mut self.columns, value)?,
            "filters" => {
                let posted = params::form_values_checked(
                    value,
                    bilibi_ui::list_state::FILTERS_FORM,
                    params::FIELD_LIMIT,
                )
                .map_err(Error::refused)?;
                if let Some(company) = posted.get("company") {
                    self.company_query = Some(company.clone());
                }
                self.list.apply_filters(&posted);
                self.notice.error = None;
                self.load(db, ctx).await?;
            }
            "page" => {
                self.list
                    .put_page(value.get("page").and_then(Value::as_str));
                self.load(db, ctx).await?;
            }
            "clear_filters" => {
                self.company_query = Some(String::new());
                self.list.apply_filters(&std::collections::HashMap::from([(
                    "search".into(),
                    String::new(),
                )]));
                self.notice.error = None;
                self.load(db, ctx).await?;
            }
            "clear-flash" => self.notice.flash = None,
            "cancel" => {
                self.edit = Edit::Closed;
                self.notice.error = None;
            }
            "cancel_retire" => self.confirming = None,
            kind @ ("new" | "edit" | "save_material" | "retire" | "retire_material") => {
                if !ctx.can(db, crate::contributions::CATALOG_MANAGE).await? {
                    self.confirming = None;
                    self.notice.denied("manage materials");
                    return Ok(());
                }
                match kind {
                    "new" => {
                        self.edit = Edit::New;
                        self.form = Form::default();
                        self.notice.error = None;
                    }
                    "edit" => self.start_edit(db, ctx, value).await?,
                    "save_material" => self.save(db, ctx, credential, value).await?,
                    "retire" => match record_id(value) {
                        Some(id) => self.confirming = Some(id),
                        None => self.notice.say("Material not found."),
                    },
                    _ => self.retire(db, ctx, credential).await?,
                }
            }
            _ => return Err(Error::Invalid),
        }
        Ok(())
    }

    async fn start_edit(
        &mut self,
        db: &bilibi_database::Db,
        ctx: &Ctx<'_>,
        value: &Value,
    ) -> Result<()> {
        let Some(id) = record_id(value) else {
            self.notice.say("Material not found.");
            return Ok(());
        };
        let inventory = ctx.inventory();
        let found = async {
            Ok::<_, crate::Error>((
                inventory
                    .get_material(db, ctx.scope, ctx.company(), id)
                    .await?,
                inventory.get_item(db, ctx.scope, ctx.company(), id).await?,
            ))
        }
        .await;
        if let Some((material, item)) = self.notice.take(found)? {
            self.form = Form {
                sku: item.sku,
                title: item.title,
                status: item.status,
                currency_code: item.currency_code,
                description: item.description.unwrap_or_default(),
                native_unit_id: material.native_unit.id.to_string(),
                material_type_id: material
                    .material_type_id
                    .map(|id| id.to_string())
                    .unwrap_or_default(),
                inventory_role: material
                    .inventory_role
                    .map(|role| role.name().to_owned())
                    .unwrap_or_default(),
                lot_tracked: material.lot_tracked,
                properties: serde_json::to_string_pretty(&material.properties)
                    .map_err(|_| Error::Internal)?,
            };
            self.edit = Edit::Record(id);
            self.notice.error = None;
        }
        Ok(())
    }

    async fn save(
        &mut self,
        db: &mut bilibi_database::Db,
        ctx: &Ctx<'_>,
        credential: &str,
        value: &Value,
    ) -> Result<()> {
        let posted = params::form_values_checked(value, "material", params::FIELD_LIMIT)
            .map_err(bilibi_database::Error::refused)?;
        let get = |key: &str| posted.get(key).cloned().unwrap_or_default();
        let form = Form {
            sku: get("sku"),
            title: get("title"),
            status: get("status"),
            currency_code: get("currency_code"),
            description: get("description"),
            native_unit_id: get("native_unit_id"),
            material_type_id: get("material_type_id"),
            inventory_role: get("inventory_role"),
            lot_tracked: get("lot_tracked") == "true",
            properties: get("properties"),
        };
        let properties = match properties(&form.properties) {
            Ok(properties) => properties,
            Err(_) => {
                self.form = form;
                self.notice.say("Invalid properties");
                return Ok(());
            }
        };
        let optional = |text: &str| {
            bilibi_ui::params::blank_to_none(Some(text)).map_or(Value::Null, Value::String)
        };
        let (contract, input) = match self.edit {
            Edit::New => {
                let unit = params::positive_id(Some(&form.native_unit_id));
                let kind = match form.material_type_id.as_str() {
                    "" => Some(Value::Null),
                    id => params::positive_id(Some(id)).map(|id| json!(id)),
                };
                let (Some(unit), Some(material_type_id)) = (unit, kind) else {
                    self.notice.say("Invalid material reference");
                    self.form = form;
                    return Ok(());
                };
                (
                    "factory.inventory.material.create",
                    json!({
                        "company_id": ctx.company(),
                        "sku": form.sku,
                        "title": form.title,
                        "status": optional(&form.status),
                        "description": optional(&form.description),
                        "currency_code": optional(&form.currency_code),
                        "native_unit_id": unit,
                        "material_type_id": material_type_id,
                        "inventory_role": optional(&form.inventory_role),
                        "lot_tracked": form.lot_tracked,
                        "properties": properties,
                    }),
                )
            }
            Edit::Record(id) => (
                "factory.inventory.material.update",
                json!({
                    "company_id": ctx.company(),
                    "item_id": id,
                    "title": form.title,
                    "description": form.description,
                    "status": optional(&form.status),
                    "currency_code": optional(&form.currency_code),
                    "inventory_role": optional(&form.inventory_role),
                    "lot_tracked": form.lot_tracked,
                    "properties": properties,
                }),
            ),
            Edit::Closed => {
                self.notice.say("Material not found.");
                return Ok(());
            }
        };
        match submit(ctx, db, credential, "save_material", contract, &input).await? {
            Ok(_) => {
                self.edit = Edit::Closed;
                self.load(db, ctx).await?;
                self.notice.saved("Material saved.");
            }
            Err(message) => {
                self.form = form;
                self.notice.say(&message);
            }
        }
        Ok(())
    }

    async fn retire(
        &mut self,
        db: &mut bilibi_database::Db,
        ctx: &Ctx<'_>,
        credential: &str,
    ) -> Result<()> {
        let Some(id) = self.confirming.take() else {
            return Ok(());
        };
        match submit(
            ctx,
            db,
            credential,
            "retire_material",
            "factory.inventory.material.retire",
            &json!({"company_id": ctx.company(), "item_id": id}),
        )
        .await?
        {
            Ok(_) => {
                self.load(db, ctx).await?;
                self.notice.saved("Material retired.");
            }
            Err(message) => self.notice.say(&message),
        }
        Ok(())
    }

    fn form_fields(&self) -> Result<Vec<Html>> {
        let existing = !self.edit.is_new();
        let mut sku = Field::in_form("material", "sku")
            .label("SKU")
            .value(&self.form.sku);
        if existing {
            sku = sku.readonly();
        }
        let units: Vec<(String, String)> = self
            .units
            .iter()
            .filter(|unit| !unit.retired)
            .map(|unit| {
                (
                    format!("{} ({})", unit.name, unit.code),
                    unit.id.to_string(),
                )
            })
            .collect();
        let types: Vec<(String, String)> = self
            .types
            .iter()
            .filter(|kind| !kind.retired)
            .map(|kind| (kind.name.clone(), kind.id.to_string()))
            .collect();
        let role_options: Vec<(String, String)> = InventoryRole::ALL
            .iter()
            .map(|role| (role.label().to_owned(), role.name().to_owned()))
            .collect();
        let mut unit = Field::in_form("material", "native_unit_id")
            .kind(InputKind::Select)
            .label("Native unit")
            .prompt("Choose a unit")
            .options(choices(&units))
            .value(&self.form.native_unit_id);
        let mut kind = Field::in_form("material", "material_type_id")
            .kind(InputKind::Select)
            .label("Material type")
            .prompt("No type")
            .options(choices(&types))
            .value(&self.form.material_type_id);
        if existing {
            unit = unit.disabled();
            kind = kind.disabled();
        }
        Ok(vec![
            render(sku)?,
            render(
                Field::in_form("material", "title")
                    .label("Title")
                    .value(&self.form.title)
                    .required(),
            )?,
            render(
                Field::in_form("material", "description")
                    .kind(InputKind::Textarea)
                    .label("Description")
                    .value(&self.form.description),
            )?,
            render(
                Field::in_form("material", "status")
                    .label("Status")
                    .hint(format!(
                        "Configured statuses: {}",
                        self.settings
                            .statuses
                            .as_deref()
                            .unwrap_or_default()
                            .join(", ")
                    ))
                    .value(&self.form.status),
            )?,
            render(
                Field::in_form("material", "currency_code")
                    .label("Currency")
                    .hint(format!(
                        "Default: {}",
                        self.settings
                            .default_currency_code
                            .as_deref()
                            .unwrap_or("none")
                    ))
                    .value(&self.form.currency_code),
            )?,
            render(unit)?,
            render(kind)?,
            render(
                Field::in_form("material", "inventory_role")
                    .kind(InputKind::Select)
                    .label("Inventory role")
                    .prompt("Inherit from material type")
                    .hint("Optional per-material override for the inventory asset account role.")
                    .options(choices(&role_options))
                    .value(&self.form.inventory_role),
            )?,
            render(
                Field::in_form("material", "lot_tracked")
                    .kind(InputKind::Switch)
                    .label("Lot tracked")
                    .hint("Require a lot identity on incoming purchase receipts.")
                    .value(if self.form.lot_tracked {
                        "true"
                    } else {
                        "false"
                    }),
            )?,
            render(
                Field::in_form("material", "properties")
                    .kind(InputKind::Textarea)
                    .label("Property values (JSON)")
                    .hint("Keys and value types are defined by the selected material type.")
                    .value(&self.form.properties)
                    .required(),
            )?,
        ])
    }

    pub(super) async fn render(&self, db: &bilibi_database::Db, ctx: &Ctx<'_>) -> Result<String> {
        let manage = ctx.can(db, crate::contributions::CATALOG_MANAGE).await?;
        let mut actions = link("Material types", "/factory/material-types")?;
        actions.push(&link("Conversions", "/factory/conversions")?);
        if manage {
            actions.push(&primary("new-material", "New material", "new")?);
        }
        let mut body = Html::EMPTY;
        if manage && self.edit != Edit::Closed {
            body.push(&editor(
                "material-editor",
                if self.edit.is_new() {
                    "New material"
                } else {
                    "Material"
                },
                "material-form",
                "save_material",
                self.form_fields()?,
            )?);
        }
        let rows = self
            .materials
            .iter()
            .map(|material| {
                let kind_row = self.types.iter().find(|kind| {
                    kind.company_id == material.company_id
                        && Some(kind.id) == material.material_type_id
                });
                let kind = kind_row.map_or("—", |kind| kind.name.as_str());
                let role = material
                    .inventory_role
                    .or_else(|| kind_row.and_then(|kind| kind.inventory_role))
                    .map_or("—", InventoryRole::label);
                let company = self
                    .companies
                    .iter()
                    .find(|(id, _)| *id == material.company_id)
                    .map(|(_, name)| name.as_str())
                    .unwrap_or("");
                let name = self
                    .titles
                    .get(&(material.company_id, material.item_id))
                    .map(String::as_str)
                    .unwrap_or("—");
                let mut row = FlexRow::new(format!("{}-{}", material.company_id, material.item_id))
                    .cell("company", Cell::text(company))
                    .cell("sku", Cell::text(&material.sku))
                    .cell("name", Cell::text(name))
                    .cell("native_unit", Cell::text(&material.native_unit.code))
                    .cell("type", Cell::text(kind))
                    .cell("inventory_role", Cell::text(role))
                    .cell(
                        "lot_tracked",
                        Cell::text(if material.lot_tracked { "Yes" } else { "No" }),
                    )
                    .cell(
                        "state",
                        Cell::text(if material.retired {
                            "Retired"
                        } else {
                            "Active"
                        }),
                    );
                row.dom_id = Some(format!("material-{}", material.item_id));
                if manage && !material.retired && Some(material.company_id) == ctx.desk {
                    row.actions = row_actions("material", material.item_id)?;
                }
                Ok(row)
            })
            .collect::<Result<Vec<_>>>()?;
        let searching = !self.list.search.trim().is_empty();
        body.push(&render(FilterToolbar {
            class: "mt-4",
            ..FilterToolbar::new(
                "materials-filters",
                vec![
                    ToolbarControl::search(
                        "materials-search",
                        "search",
                        "Search",
                        &self.list.search,
                        "Search SKU or name",
                    ),
                    ToolbarControl::select(
                        "materials-company",
                        "company",
                        "Company",
                        self.company_query.as_deref().unwrap_or(""),
                        {
                            let mut choices = vec![bilibi_ui::Choice::new("All", "")];
                            choices.extend(
                                self.companies
                                    .iter()
                                    .filter(|(id, _)| *id > 0)
                                    .map(|(id, name)| bilibi_ui::Choice::new(name, id.to_string())),
                            );
                            choices
                        },
                    ),
                ],
            )
        })?);
        let empty =
            if searching && !manage && self.requested_sku.as_ref() == Some(&self.list.search) {
                let mut empty =
                    EmptyState::missing("No materials match", "Ask Engineering to add this SKU.");
                empty.action = render(bilibi_ui::CopyButton {
                    id: "copy-requested-sku",
                    text: &self.list.search,
                    label: "Copy SKU",
                })?;
                empty
            } else if searching {
                let mut empty = EmptyState::missing(
                    "No materials match",
                    "Clear the search to see every material.",
                );
                empty.action = action(
                    "materials-clear-filters",
                    "Clear search",
                    "clear_filters",
                    None,
                )?;
                empty
            } else {
                EmptyState::missing(
                    "No materials",
                    if manage {
                        "Create a unit and a material to begin."
                    } else {
                        ""
                    },
                )
            };
        let none = rows.is_empty();
        let mut table = FlexTable::new("materials-table", self.columns.flex_columns(), rows)
            .phone_columns(&["sku", "name", "state", "native_unit"])
            .pagination(Pagination::new(
                "materials-pagination",
                PageCounts::new(self.list.page, self.list.page_size, self.total),
                &PAGE_SIZES,
            ));
        table.event = "grid";
        table.zoom = self.columns.zoom;
        table.suggestions = self.columns.flex_suggestions();
        table.caption = "Materials";
        table.framed = false;
        table.actions = true;
        if none {
            table.empty = Some(TableEmpty::State(empty));
        }
        body.push(&render(Card {
            id: "materials",
            inner_class: "p-0",
            class: "mt-5",
            body: render(table)?,
            ..Card::default()
        })?);
        if self.confirming.is_some() {
            body.push(&confirm(
                "material-retire-confirm",
                "Retire this material?",
                "Retire",
                "Retiring…",
                "retire_material",
            )?);
        }
        layout(
            "materials-index",
            PageVariant::List,
            Header {
                title: text("Materials"),
                subtitle: "",
                actions,
                ..Header::default()
            },
            "material-error",
            &self.notice,
            body,
        )
    }
}
