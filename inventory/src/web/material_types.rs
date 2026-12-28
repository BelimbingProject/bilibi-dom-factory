//! `/factory/material-types` (Bilimbi `Web.MaterialTypesLive`): the company's
//! material types and their property definitions, edited as JSON.
use super::*;
use crate::{InventoryRole, MaterialType};
use bilibi_ui::{choices, BuiltinColumn, Cell, Field, InputKind};
use serde_json::json;

#[derive(Clone)]
struct Form {
    code: String,
    name: String,
    inventory_role: String,
    property_definitions: String,
}

impl Default for Form {
    fn default() -> Self {
        Self {
            code: String::new(),
            name: String::new(),
            inventory_role: String::new(),
            property_definitions: "[]".into(),
        }
    }
}

pub(super) struct MaterialTypes {
    notice: Notice,
    edit: Edit,
    form: Form,
    confirming: Option<i64>,
    types: Vec<MaterialType>,
    columns: ListColumns,
}

impl MaterialTypes {
    pub(super) async fn open(db: &bilibi_database::Db, ctx: &Ctx<'_>) -> Result<Self> {
        let mut page = Self {
            notice: Notice::default(),
            edit: Edit::Closed,
            form: Form::default(),
            confirming: None,
            types: Vec::new(),
            columns: ListColumns::mount(
                "material-types",
                vec![
                    BuiltinColumn::new("code", "Code"),
                    BuiltinColumn::new("name", "Name"),
                    BuiltinColumn::new("inventory_role", "Inventory role"),
                    BuiltinColumn::new("properties", "Properties"),
                    BuiltinColumn::new("state", "State"),
                ],
            )
            .map_err(|_| Error::Internal)?,
        };
        page.load(db, ctx).await?;
        Ok(page)
    }

    pub(super) async fn load(&mut self, db: &bilibi_database::Db, ctx: &Ctx<'_>) -> Result<()> {
        if ctx.can_view(db).await? {
            let listed = ctx
                .inventory()
                .list_material_types(db, ctx.scope, ctx.company(), ROWS)
                .await;
            self.types = self.notice.take(listed)?.unwrap_or_default();
        } else {
            self.types.clear();
            self.notice.denied("view material types");
        }
        self.columns.load(&self.types, |kind| kind.id.to_string());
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
            "clear-flash" => self.notice.flash = None,
            "cancel" => {
                self.edit = Edit::Closed;
                self.notice.error = None;
            }
            "cancel_retire" => self.confirming = None,
            kind @ ("new" | "edit" | "save_type" | "retire" | "retire_type") => {
                if !ctx.can(db, crate::contributions::CATALOG_MANAGE).await? {
                    self.confirming = None;
                    self.notice.denied("manage material types");
                    return Ok(());
                }
                match kind {
                    "new" => {
                        self.edit = Edit::New;
                        self.form = Form::default();
                        self.notice.error = None;
                    }
                    "edit" => self.start_edit(db, ctx, value).await?,
                    "save_type" => self.save(db, ctx, credential, value).await?,
                    "retire" => match record_id(value) {
                        Some(id) => self.confirming = Some(id),
                        None => self.notice.say("Material type not found."),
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
            self.notice.say("Material type not found.");
            return Ok(());
        };
        let found = ctx
            .inventory()
            .get_material_type(db, ctx.scope, ctx.company(), id)
            .await;
        if let Some(kind) = self.notice.take(found)? {
            self.form = Form {
                code: kind.code,
                name: kind.name,
                inventory_role: kind
                    .inventory_role
                    .map(|role| role.name().to_owned())
                    .unwrap_or_default(),
                property_definitions: serde_json::to_string_pretty(&kind.property_definitions)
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
        let posted = params::form_values_checked(value, "type", params::FIELD_LIMIT)
            .map_err(bilibi_database::Error::refused)?;
        let form = Form {
            code: posted.get("code").cloned().unwrap_or_default(),
            name: posted.get("name").cloned().unwrap_or_default(),
            inventory_role: posted.get("inventory_role").cloned().unwrap_or_default(),
            property_definitions: posted
                .get("property_definitions")
                .cloned()
                .unwrap_or_default(),
        };
        let Ok(definitions @ Value::Array(_)) =
            serde_json::from_str::<Value>(&form.property_definitions)
        else {
            self.form = form;
            self.notice.say("Invalid property definitions");
            return Ok(());
        };
        let inventory_role = bilibi_ui::params::blank_to_none(Some(&form.inventory_role))
            .map_or(Value::Null, Value::String);
        let (contract, input) = match self.edit {
            Edit::New => (
                "factory.inventory.material_type.create",
                json!({"company_id": ctx.company(), "code": form.code, "name": form.name, "inventory_role": inventory_role, "property_definitions": definitions}),
            ),
            Edit::Record(id) => (
                "factory.inventory.material_type.update",
                json!({"company_id": ctx.company(), "material_type_id": id, "code": form.code, "name": form.name, "inventory_role": inventory_role, "property_definitions": definitions}),
            ),
            Edit::Closed => {
                self.notice.say("Material type not found.");
                return Ok(());
            }
        };
        match submit(ctx, db, credential, "save_type", contract, &input).await? {
            Ok(_) => {
                self.edit = Edit::Closed;
                self.load(db, ctx).await?;
                self.notice.saved("Material type saved.");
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
            "retire_type",
            "factory.inventory.material_type.retire",
            &json!({"company_id": ctx.company(), "material_type_id": id}),
        )
        .await?
        {
            Ok(_) => {
                self.load(db, ctx).await?;
                self.notice.saved("Material type retired.");
            }
            Err(message) => self.notice.say(&message),
        }
        Ok(())
    }

    pub(super) async fn render(&self, db: &bilibi_database::Db, ctx: &Ctx<'_>) -> Result<String> {
        let manage = ctx.can(db, crate::contributions::CATALOG_MANAGE).await?;
        let mut actions = Html::EMPTY;
        if manage {
            actions.push(&primary("new-material-type", "New type", "new")?);
        }
        let mut body = Html::EMPTY;
        let role_options: Vec<(String, String)> = InventoryRole::ALL
            .iter()
            .map(|role| (role.label().to_owned(), role.name().to_owned()))
            .collect();
        if manage && self.edit != Edit::Closed {
            body.push(&editor(
                "material-type-editor",
                if self.edit.is_new() {
                    "New material type"
                } else {
                    "Material type"
                },
                "material-type-form",
                "save_type",
                vec![
                    render(
                        Field::in_form("type", "code")
                            .label("Code")
                            .value(&self.form.code)
                            .required(),
                    )?,
                    render(
                        Field::in_form("type", "name")
                            .label("Name")
                            .value(&self.form.name)
                            .required(),
                    )?,
                    render(
                        Field::in_form("type", "inventory_role")
                            .kind(InputKind::Select)
                            .label("Inventory role")
                            .prompt("Default (derived)")
                            .hint("Default inventory asset account role for materials of this type.")
                            .options(choices(&role_options))
                            .value(&self.form.inventory_role),
                    )?,
                    render(
                        Field::in_form("type", "property_definitions")
                            .kind(InputKind::Textarea)
                            .label("Property definitions (JSON)")
                            .hint("Each definition has key, label, value_type, required, and optional unit.")
                            .value(&self.form.property_definitions)
                            .required(),
                    )?,
                ],
            )?);
        }
        let rows = self
            .types
            .iter()
            .map(|kind| {
                let mut row = FlexRow::new(kind.id.to_string())
                    .cell("code", Cell::text(&kind.code))
                    .cell("name", Cell::text(&kind.name))
                    .cell(
                        "inventory_role",
                        Cell::text(kind.inventory_role.map_or("—", InventoryRole::label)),
                    )
                    .cell(
                        "properties",
                        Cell::text(kind.property_definitions.len().to_string()),
                    )
                    .cell(
                        "state",
                        Cell::text(if kind.retired { "Retired" } else { "Active" }),
                    );
                row.dom_id = Some(format!("material-type-{}", kind.id));
                if manage && !kind.retired {
                    row.actions = row_actions("material-type", kind.id)?;
                }
                Ok(row)
            })
            .collect::<Result<Vec<_>>>()?;
        body.push(&list(
            "material-types",
            "material-types-table",
            "Material types",
            &self.columns,
            "grid",
            rows,
            EmptyState::missing(
                "No material types",
                if manage {
                    "Create a type to define properties."
                } else {
                    ""
                },
            ),
            true,
        )?);
        if self.confirming.is_some() {
            body.push(&confirm(
                "material-type-retire-confirm",
                "Retire this material type?",
                "Retire",
                "Retiring…",
                "retire_type",
            )?);
        }
        layout(
            "material-types-index",
            PageVariant::List,
            Header {
                title: text("Material types"),
                subtitle: "",
                actions,
                ..Header::default()
            },
            "material-type-error",
            &self.notice,
            body,
        )
    }
}
