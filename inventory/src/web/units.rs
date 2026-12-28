//! `/factory/units` (Bilimbi `Web.UnitsLive`): company units of measure.
use super::*;
use crate::Unit;
use bilibi_ui::{BuiltinColumn, Cell, Field};
use serde_json::json;

#[derive(Clone, Default)]
struct Form {
    code: String,
    name: String,
}

pub(super) struct Units {
    notice: Notice,
    edit: Edit,
    form: Form,
    /// The unit whose retirement waits for the dialog.
    confirming: Option<i64>,
    units: Vec<Unit>,
    columns: ListColumns,
}

impl Units {
    pub(super) async fn open(db: &bilibi_database::Db, ctx: &Ctx<'_>) -> Result<Self> {
        let mut page = Self {
            notice: Notice::default(),
            edit: Edit::Closed,
            form: Form::default(),
            confirming: None,
            units: Vec::new(),
            columns: ListColumns::mount(
                "units",
                vec![
                    BuiltinColumn::new("code", "Code"),
                    BuiltinColumn::new("name", "Name"),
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
                .list_units(db, ctx.scope, ctx.company(), ROWS)
                .await;
            self.units = self.notice.take(listed)?.unwrap_or_default();
        } else {
            self.units.clear();
            self.notice.denied("view units");
        }
        self.columns.load(&self.units, |unit| unit.id.to_string());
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
            kind @ ("new" | "edit" | "save_unit" | "retire" | "retire_unit") => {
                if !ctx.can(db, crate::contributions::CATALOG_MANAGE).await? {
                    self.confirming = None;
                    self.notice.denied("manage units");
                    return Ok(());
                }
                match kind {
                    "new" => {
                        self.edit = Edit::New;
                        self.form = Form::default();
                        self.notice.error = None;
                    }
                    "edit" => self.start_edit(db, ctx, value).await?,
                    "save_unit" => self.save(db, ctx, credential, value).await?,
                    "retire" => match record_id(value) {
                        Some(id) => self.confirming = Some(id),
                        None => self.notice.say("Unit not found."),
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
            self.notice.say("Unit not found.");
            return Ok(());
        };
        let found = ctx
            .inventory()
            .get_unit(db, ctx.scope, ctx.company(), id)
            .await;
        if let Some(unit) = self.notice.take(found)? {
            self.form = Form {
                code: unit.code,
                name: unit.name,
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
        let posted = params::form_values_checked(value, "unit", params::FIELD_LIMIT)
            .map_err(bilibi_database::Error::refused)?;
        let form = Form {
            code: posted.get("code").cloned().unwrap_or_default(),
            name: posted.get("name").cloned().unwrap_or_default(),
        };
        let (contract, input) = match self.edit {
            Edit::New => (
                "factory.inventory.unit.create",
                json!({"company_id": ctx.company(), "code": form.code, "name": form.name}),
            ),
            Edit::Record(id) => (
                "factory.inventory.unit.rename",
                json!({"company_id": ctx.company(), "unit_id": id, "name": form.name}),
            ),
            Edit::Closed => {
                self.notice.say("Unit not found.");
                return Ok(());
            }
        };
        match submit(ctx, db, credential, "save_unit", contract, &input).await? {
            Ok(_) => {
                self.edit = Edit::Closed;
                self.load(db, ctx).await?;
                self.notice.saved("Unit saved.");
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
            "retire_unit",
            "factory.inventory.unit.retire",
            &json!({"company_id": ctx.company(), "unit_id": id}),
        )
        .await?
        {
            Ok(_) => {
                self.load(db, ctx).await?;
                self.notice.saved("Unit retired.");
            }
            Err(message) => self.notice.say(&message),
        }
        Ok(())
    }

    pub(super) async fn render(&self, db: &bilibi_database::Db, ctx: &Ctx<'_>) -> Result<String> {
        let manage = ctx.can(db, crate::contributions::CATALOG_MANAGE).await?;
        let actions = if manage {
            primary("new-unit", "New unit", "new")?
        } else {
            Html::EMPTY
        };
        let mut body = Html::EMPTY;
        if manage && self.edit != Edit::Closed {
            let existing = !self.edit.is_new();
            let mut code = Field::in_form("unit", "code")
                .label("Code")
                .value(&self.form.code);
            if existing {
                code = code.readonly();
            } else {
                code = code.hint("Fixed once created.");
            }
            body.push(&editor(
                "unit-editor",
                if existing { "Unit" } else { "New unit" },
                "unit-form",
                "save_unit",
                vec![
                    render(code)?,
                    render(
                        Field::in_form("unit", "name")
                            .label("Name")
                            .value(&self.form.name)
                            .required(),
                    )?,
                ],
            )?);
        }
        let rows = self
            .units
            .iter()
            .map(|unit| {
                let mut row = FlexRow::new(unit.id.to_string())
                    .cell("code", Cell::text(&unit.code))
                    .cell("name", Cell::text(&unit.name))
                    .cell(
                        "state",
                        Cell::text(if unit.retired { "Retired" } else { "Active" }),
                    );
                row.dom_id = Some(format!("unit-{}", unit.id));
                if manage && !unit.retired {
                    row.actions = row_actions("unit", unit.id)?;
                }
                Ok(row)
            })
            .collect::<Result<Vec<_>>>()?;
        body.push(&list(
            "units",
            "units-table",
            "Units",
            &self.columns,
            "grid",
            rows,
            EmptyState::missing(
                "No units",
                if manage {
                    "Create a unit to use it with a material."
                } else {
                    ""
                },
            ),
            true,
        )?);
        if self.confirming.is_some() {
            body.push(&confirm(
                "unit-retire-confirm",
                "Retire this unit?",
                "Retire",
                "Retiring…",
                "retire_unit",
            )?);
        }
        layout(
            "units-index",
            PageVariant::List,
            Header {
                title: text("Units"),
                subtitle: "",
                actions,
                ..Header::default()
            },
            "unit-error",
            &self.notice,
            body,
        )
    }
}
