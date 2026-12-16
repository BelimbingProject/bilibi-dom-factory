//! `/factory/conversions` (Bilimbi `Web.ConversionsLive`): pick a material to
//! read its conversion versions and publish the next factor for a unit.
use super::{
    valuation_shared::{contract_call, ModalErrors},
    *,
};
use crate::{Conversion, Material, Unit};
use bilibi_ui::{
    choices, BuiltinColumn, Cell, CreateButton, Field, Form as UiForm, InputKind, Modal,
    ModalWidth, SectionHeading,
};
use serde_json::json;
use std::collections::BTreeMap;

const PUBLISH_FIELDS: &[(&str, &str, &str)] = &[
    ("unit_id", "conversion_unit_id", "Unit"),
    ("factor", "conversion_factor", "Factor"),
];

#[derive(Clone, Default)]
struct PublishDraft {
    unit_id: String,
    factor: String,
    errors: ModalErrors,
}

pub(super) struct Conversions {
    notice: Notice,
    publish: Option<PublishDraft>,
    materials: Vec<Material>,
    units: Vec<Unit>,
    selected: Option<Material>,
    conversions: Vec<Conversion>,
    material_columns: ListColumns,
    version_columns: ListColumns,
}

impl Conversions {
    pub(super) async fn open(db: &bilibi_database::Db, ctx: &Ctx<'_>) -> Result<Self> {
        let mount = |id: &str, columns: Vec<BuiltinColumn>| {
            ListColumns::mount(id, columns).map_err(|_| Error::Internal)
        };
        let mut page = Self {
            notice: Notice::default(),
            publish: None,
            materials: Vec::new(),
            units: Vec::new(),
            selected: None,
            conversions: Vec::new(),
            material_columns: mount(
                "conversion-materials",
                vec![
                    BuiltinColumn::new("material", "Material"),
                    BuiltinColumn::new("native_unit", "Native unit"),
                ],
            )?,
            version_columns: mount(
                "conversion-versions",
                vec![
                    BuiltinColumn::new("unit", "Unit"),
                    BuiltinColumn::new("version", "Version"),
                    BuiltinColumn::new("factor", "Factor"),
                ],
            )?,
        };
        page.load(db, ctx).await?;
        Ok(page)
    }

    async fn load(&mut self, db: &bilibi_database::Db, ctx: &Ctx<'_>) -> Result<()> {
        self.materials.clear();
        self.units.clear();
        if ctx.can_view(db).await? {
            let inventory = ctx.inventory();
            let loaded = async {
                Ok::<_, crate::Error>((
                    inventory
                        .list_materials(db, ctx.scope, ctx.company(), ROWS)
                        .await?,
                    inventory
                        .list_units(db, ctx.scope, ctx.company(), ROWS)
                        .await?,
                ))
            }
            .await;
            if let Some((materials, units)) = self.notice.take(loaded)? {
                self.materials = materials;
                self.units = units;
            }
        } else {
            self.notice
                .say("You do not have permission to view conversions.");
        }
        self.material_columns
            .load(&self.materials, |material| material.item_id.to_string());
        Ok(())
    }

    /// A refresh re-reads the lists and the open material's versions.
    pub(super) async fn refresh(&mut self, db: &bilibi_database::Db, ctx: &Ctx<'_>) -> Result<()> {
        self.load(db, ctx).await?;
        if let Some(item_id) = self.selected.as_ref().map(|material| material.item_id) {
            self.selected = self
                .materials
                .iter()
                .find(|material| material.item_id == item_id)
                .cloned();
            if let Some(material) = self.selected.clone() {
                self.load_versions(db, ctx, material).await?;
            } else {
                self.conversions.clear();
                self.publish = None;
            }
        }
        Ok(())
    }

    async fn load_versions(
        &mut self,
        db: &bilibi_database::Db,
        ctx: &Ctx<'_>,
        material: Material,
    ) -> Result<()> {
        let listed = ctx
            .inventory()
            .list_conversions(db, ctx.scope, ctx.company(), material.item_id)
            .await;
        if let Some(conversions) = self.notice.take(listed)? {
            self.conversions = conversions;
            self.version_columns
                .load(&self.conversions, |conversion| conversion.id.to_string());
            self.selected = Some(material);
            self.notice.error = None;
        }
        Ok(())
    }

    async fn select(
        &mut self,
        db: &bilibi_database::Db,
        ctx: &Ctx<'_>,
        material: Material,
    ) -> Result<()> {
        self.publish = None;
        self.load_versions(db, ctx, material).await
    }

    pub(super) async fn event(
        &mut self,
        db: &mut bilibi_database::Db,
        ctx: &Ctx<'_>,
        credential: &str,
        value: &Value,
    ) -> Result<()> {
        match event(value)? {
            "grid_materials" => grid(&mut self.material_columns, value)?,
            "grid_versions" => grid(&mut self.version_columns, value)?,
            "clear-flash" => self.notice.flash = None,
            "close_publish" => self.publish = None,
            "select" => {
                if !ctx.can_view(db).await? {
                    self.notice
                        .say("You do not have permission to view conversions.");
                    return Ok(());
                }
                let found = record_id(value).and_then(|id| {
                    self.materials
                        .iter()
                        .find(|material| material.item_id == id)
                        .cloned()
                });
                match found {
                    Some(material) => self.select(db, ctx, material).await?,
                    None => self.notice.say("Material not found."),
                }
            }
            "open_publish" => {
                if !ctx.can_manage(db).await? {
                    self.publish = None;
                    self.notice.denied("manage conversions");
                    return Ok(());
                }
                if self.selected.is_some() {
                    self.publish = Some(PublishDraft::default());
                    self.notice.error = None;
                } else {
                    self.notice.say("Select a material first.");
                }
            }
            "save_conversion" => {
                if !ctx.can_manage(db).await? {
                    self.publish = None;
                    self.notice.denied("manage conversions");
                    return Ok(());
                }
                self.save(db, ctx, credential, value).await?;
            }
            _ => return Err(Error::Invalid),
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
        let posted = params::form_values_checked(value, "conversion", params::FIELD_LIMIT)
            .map_err(bilibi_database::Error::refused)?;
        let unit_id_raw = posted.get("unit_id").cloned().unwrap_or_default();
        let factor = posted.get("factor").cloned().unwrap_or_default();
        let Some(material) = self.selected.clone() else {
            self.publish = None;
            self.notice.say("Select a material first.");
            return Ok(());
        };
        let parsed_unit = params::positive_id(Some(&unit_id_raw));
        let factor_blank = factor.trim().is_empty();
        if parsed_unit.is_none() || factor_blank {
            let mut fields = BTreeMap::new();
            if parsed_unit.is_none() {
                fields.insert("unit_id".into(), vec!["must be selected".into()]);
            }
            if factor_blank {
                fields.insert("factor".into(), vec!["is required".into()]);
            }
            self.publish = Some(PublishDraft {
                unit_id: unit_id_raw,
                factor,
                errors: ModalErrors {
                    banner: None,
                    fields,
                },
            });
            return Ok(());
        }
        let unit_id = parsed_unit.expect("checked above");
        let input = json!({
            "company_id": ctx.company(),
            "item_id": material.item_id,
            "unit_id": unit_id,
            "factor": factor,
        });
        let call = contract_call(
            ctx.scope,
            credential,
            "save_conversion",
            "factory.inventory.conversion.define",
        );
        match ctx.pages.contracts.submit(db, &call, input).await {
            Ok(_) => {
                self.select(db, ctx, material).await?;
                self.publish = None;
                self.notice.saved("Conversion version saved.");
            }
            Err(err) => {
                let errors = conversion_modal_errors(err)?;
                self.publish = Some(PublishDraft {
                    unit_id: unit_id_raw,
                    factor,
                    errors,
                });
            }
        }
        Ok(())
    }

    pub(super) async fn render(&self, db: &bilibi_database::Db, ctx: &Ctx<'_>) -> Result<String> {
        let manage = ctx.can_manage(db).await?;
        let rows = self
            .materials
            .iter()
            .map(|material| {
                let mut row = FlexRow::new(material.item_id.to_string())
                    .cell("material", Cell::text(&material.sku))
                    .cell("native_unit", Cell::text(&material.native_unit.code));
                row.dom_id = Some(format!("conversion-material-{}", material.item_id));
                row.actions = action(
                    &format!("conversion-select-{}", material.item_id),
                    "Versions",
                    "select",
                    Some(material.item_id),
                )?;
                Ok(row)
            })
            .collect::<Result<Vec<_>>>()?;
        let mut body = list(
            "conversion-materials",
            "conversion-materials-table",
            "Materials",
            &self.material_columns,
            "grid_materials",
            rows,
            EmptyState::missing(
                "No materials",
                "Register a material before defining conversions.",
            ),
            true,
        )?;
        if let Some(selected) = &self.selected {
            body.push(&self.versions(selected, manage)?);
            if manage {
                if let Some(draft) = &self.publish {
                    body.push(&self.publish_modal(selected, draft)?);
                }
            }
        }
        layout(
            "conversions-index",
            PageVariant::List,
            Header {
                title: text("Conversions"),
                subtitle: "Each change publishes a new factor version. Earlier versions remain available for posted transactions.",
                ..Header::default()
            },
            "conversion-error",
            &self.notice,
            body,
        )
    }

    fn versions(&self, selected: &Material, manage: bool) -> Result<Html> {
        let rows = self
            .conversions
            .iter()
            .map(|conversion| {
                let mut row = FlexRow::new(conversion.id.to_string())
                    .cell("unit", Cell::text(&conversion.unit.code))
                    .cell("version", Cell::text(conversion.version.to_string()))
                    .cell("factor", Cell::text(conversion.factor.to_string()));
                row.dom_id = Some(format!("conversion-version-{}", conversion.id));
                row
            })
            .collect::<Vec<_>>();
        let none = rows.is_empty();
        let mut table = FlexTable::new(
            "conversion-versions-table",
            self.version_columns.flex_columns(),
            rows,
        );
        table.event = "grid_versions";
        table.zoom = self.version_columns.zoom;
        table.suggestions = self.version_columns.flex_suggestions();
        table.caption = "Conversion versions";
        table.framed = false;
        if none {
            table.empty = Some(TableEmpty::State(EmptyState::missing(
                "No conversions",
                "Publish the first factor for this material.",
            )));
        }
        let heading_actions = if manage {
            render(CreateButton {
                noun: "Publish conversion",
                id: "conversion-publish-open",
                event: "open_publish",
                button_type: "button",
                ..CreateButton::default()
            })?
        } else {
            Html::EMPTY
        };
        let mut out = render(SectionHeading {
            id: "conversion-versions-heading",
            title: &format!("{} conversions", selected.sku),
            count: Some(self.conversions.len()),
            actions: heading_actions,
            ..SectionHeading::default()
        })?;
        out.push(&render(Card {
            id: "conversion-versions",
            inner_class: "p-0",
            role: "region",
            labelledby: "conversion-versions-heading",
            body: render(table)?,
            ..Card::default()
        })?);
        Ok(out)
    }

    fn publish_modal(&self, selected: &Material, draft: &PublishDraft) -> Result<Html> {
        let units: Vec<(String, String)> = self
            .units
            .iter()
            .filter(|unit| !unit.retired && unit.id != selected.native_unit.id)
            .map(|unit| {
                (
                    format!("{} ({})", unit.name, unit.code),
                    unit.id.to_string(),
                )
            })
            .collect();
        let mut fields = draft.errors.render_feedback(
            "conversion-error-summary",
            "conversion-error-alert",
            PUBLISH_FIELDS,
        )?;
        let mut unit_field = Field::in_form("conversion", "unit_id")
            .kind(InputKind::Select)
            .label("Unit")
            .prompt("Choose a unit")
            .options(choices(&units))
            .value(&draft.unit_id)
            .errors(draft.errors.field_errors("unit_id", "Unit"))
            .required();
        unit_field.attrs.autofocus = true;
        fields.push(&render(unit_field)?);
        fields.push(&render(
            Field::in_form("conversion", "factor")
                .label("Factor")
                .hint(format!(
                    "Number of {} per one selected unit.",
                    selected.native_unit.code
                ))
                .value(&draft.factor)
                .errors(draft.errors.field_errors("factor", "Factor"))
                .required(),
        )?);
        let mut actions = render(Button {
            variant: ButtonVariant::Primary,
            id: "conversion-publish-submit",
            button_type: "submit",
            working: "Publishing…",
            body: text("Publish conversion"),
            ..Button::default()
        })?;
        actions.push(&action(
            "conversion-publish-cancel",
            "Cancel",
            "close_publish",
            None,
        )?);
        let form = UiForm {
            id: "conversion-form",
            event: "save_conversion",
            body: fields,
            actions,
            ..UiForm::default()
        };
        let body = form
            .submit_event_unvalidated("save_conversion")
            .map_err(|_| Error::Internal)?;
        render(Modal {
            id: "conversion-publish-modal",
            title: &format!("Publish conversion · {}", selected.sku),
            description: &format!(
                "Publish a new factor version relative to {}. Earlier versions stay available for posted transactions.",
                selected.native_unit.code
            ),
            cancel_event: "close_publish",
            width: ModalWidth::Narrow,
            close_icon: true,
            body,
            ..Modal::default()
        })
    }
}

fn conversion_modal_errors(error: bilibi_agent_api::Error) -> Result<ModalErrors> {
    let normalized = match error {
        bilibi_agent_api::Error::InvalidInput(map) => {
            let mut remapped: BTreeMap<String, Vec<String>> = BTreeMap::new();
            for (key, messages) in map {
                if key == "request" {
                    for message in messages {
                        if let Some(rest) = message.strip_prefix("Factor ") {
                            remapped
                                .entry("factor".into())
                                .or_default()
                                .push(rest.to_owned());
                        } else if message.eq_ignore_ascii_case("Unit retired") {
                            remapped
                                .entry("unit_id".into())
                                .or_default()
                                .push("is retired".into());
                        } else if message.eq_ignore_ascii_case("Unit not found") {
                            remapped
                                .entry("unit_id".into())
                                .or_default()
                                .push("was not found".into());
                        } else if message.eq_ignore_ascii_case("Native unit") {
                            remapped
                                .entry("unit_id".into())
                                .or_default()
                                .push("cannot be the material's native unit".into());
                        } else {
                            remapped.entry("request".into()).or_default().push(message);
                        }
                    }
                } else {
                    remapped.entry(key).or_default().extend(messages);
                }
            }
            bilibi_agent_api::Error::InvalidInput(remapped)
        }
        other => other,
    };
    ModalErrors::from_contract_error(
        normalized,
        PUBLISH_FIELDS,
        "You do not have permission to manage conversions.",
    )
}
