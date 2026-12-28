//! `/factory/conversions` (Bilimbi `Web.ConversionsLive`): pick a material to
//! read its conversion versions and publish the next factor for a unit.
use super::{
    valuation_shared::{contract_call, ModalErrors},
    *,
};
use crate::{Conversion, Material, Unit};
use bilibi_ui::{
    list_state::PageCounts, BuiltinColumn, Cell, CreateButton, Field, FilterToolbar,
    Form as UiForm, ListSpec, ListState, Modal, ModalWidth, Pagination, PickerHit, RecordPicker,
    RecordState, RelatedRecord, SectionHeading, TableEmpty, ToolbarControl,
};
use serde_json::json;
use std::{
    collections::BTreeMap,
    sync::{Arc, LazyLock},
};

const PAGE_SIZES: [u64; 3] = [25, 50, 100];
static SPEC: LazyLock<Arc<ListSpec>> = LazyLock::new(|| {
    ListSpec {
        page_sizes: PAGE_SIZES.to_vec(),
        default_page_size: 25,
        omit_blank: vec!["search".into()],
        omit_defaults: true,
        ..ListSpec::default()
    }
    .shared()
    .expect("conversions list spec")
});

const PUBLISH_FIELDS: &[(&str, &str, &str)] = &[
    ("unit_id", "conversion_unit_id", "Unit"),
    ("factor", "conversion_factor", "Factor"),
];

#[derive(Clone, Default)]
struct PublishDraft {
    unit_id: String,
    unit_query: String,
    factor: String,
    errors: ModalErrors,
}

pub(super) struct Conversions {
    notice: Notice,
    publish: Option<PublishDraft>,
    materials: Vec<Material>,
    units: Vec<Unit>,
    selected_unit: Option<Unit>,
    selected: Option<Material>,
    conversions: Vec<Conversion>,
    list: ListState,
    total: u64,
    material_columns: ListColumns,
    version_columns: ListColumns,
}

impl Conversions {
    pub(super) async fn open(
        db: &bilibi_database::Db,
        ctx: &Ctx<'_>,
        query: &std::collections::HashMap<String, String>,
    ) -> Result<Self> {
        let mount = |id: &str, columns: Vec<BuiltinColumn>| {
            ListColumns::mount(id, columns).map_err(|_| Error::Internal)
        };
        let mut page = Self {
            notice: Notice::default(),
            publish: None,
            materials: Vec::new(),
            units: Vec::new(),
            selected_unit: None,
            selected: None,
            conversions: Vec::new(),
            list: ListState::parse(query, SPEC.clone()).map_err(|_| Error::Internal)?,
            total: 0,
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

    pub(super) fn query(&self) -> std::collections::HashMap<String, String> {
        self.list.to_params()
    }

    pub(super) async fn apply_params(
        &mut self,
        db: &bilibi_database::Db,
        ctx: &Ctx<'_>,
        query: &std::collections::HashMap<String, String>,
    ) -> Result<()> {
        self.list = ListState::parse(query, SPEC.clone()).map_err(|_| Error::Internal)?;
        self.notice.error = None;
        self.refresh(db, ctx).await
    }

    async fn load(&mut self, db: &bilibi_database::Db, ctx: &Ctx<'_>) -> Result<()> {
        self.materials.clear();
        self.total = 0;
        if ctx.can_view(db).await? {
            let inventory = ctx.inventory();
            let limit = self.list.page_size as i64;
            let offset = self.list.offset() as i64;
            let loaded = inventory
                .list_materials_page(
                    db,
                    ctx.scope,
                    ctx.company(),
                    &self.list.search,
                    limit,
                    offset,
                )
                .await;
            if let Some((mut rows, total)) = self.notice.take(loaded)? {
                self.total = total.max(0) as u64;
                let pages = self.total.div_ceil(self.list.page_size.max(1));
                if self.list.clamp_to_last_page(pages, true)
                    && self.total > 0
                    && self.list.offset() as i64 != offset
                {
                    if let Some((clamped, _)) = self.notice.take(
                        inventory
                            .list_materials_page(
                                db,
                                ctx.scope,
                                ctx.company(),
                                &self.list.search,
                                limit,
                                self.list.offset() as i64,
                            )
                            .await,
                    )? {
                        rows = clamped;
                    } else {
                        rows.clear();
                    }
                }
                self.materials = rows.into_iter().map(|row| row.material).collect();
            }
        } else {
            self.notice.denied("view conversions");
        }
        self.material_columns
            .load(&self.materials, |material| material.item_id.to_string());
        self.load_units(db, ctx).await?;
        Ok(())
    }

    async fn load_units(&mut self, db: &bilibi_database::Db, ctx: &Ctx<'_>) -> Result<()> {
        self.units.clear();
        self.selected_unit = None;
        let Some(draft) = &self.publish else {
            return Ok(());
        };
        let selected_id = draft.unit_id.parse::<i64>().ok().filter(|id| *id > 0);
        let query = draft.unit_query.clone();
        if let Some(units) = self.notice.take(
            ctx.inventory()
                .search_unit_choices(db, ctx.scope, ctx.company(), &query, &[], 50)
                .await,
        )? {
            self.units = units;
        }
        if let Some(id) = selected_id.filter(|id| !self.units.iter().any(|unit| unit.id == *id)) {
            match ctx
                .inventory()
                .get_unit(db, ctx.scope, ctx.company(), id)
                .await
            {
                Ok(unit) => self.selected_unit = Some(unit),
                Err(crate::Error::UnitNotFound) => {}
                Err(error) => {
                    let _ = self.notice.take(Err::<(), _>(error))?;
                }
            }
        }
        Ok(())
    }

    /// A refresh re-reads the lists and the open material's versions.
    pub(super) async fn refresh(&mut self, db: &bilibi_database::Db, ctx: &Ctx<'_>) -> Result<()> {
        self.load(db, ctx).await?;
        if let Some(item_id) = self.selected.as_ref().map(|material| material.item_id) {
            match ctx
                .inventory()
                .get_material(db, ctx.scope, ctx.company(), item_id)
                .await
            {
                Ok(material) => self.load_versions(db, ctx, material).await?,
                Err(error) => {
                    self.selected = None;
                    self.conversions.clear();
                    self.publish = None;
                    let _ = self.notice.take(Err::<(), _>(error))?;
                }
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
        self.units.clear();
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
            "filters" => {
                let posted = params::form_values_checked(
                    value,
                    bilibi_ui::list_state::FILTERS_FORM,
                    params::FIELD_LIMIT,
                )
                .map_err(Error::refused)?;
                self.list.apply_filters(&posted);
                self.notice.error = None;
                self.refresh(db, ctx).await?;
            }
            "page" => {
                self.list
                    .put_page(value.get("page").and_then(Value::as_str));
                self.refresh(db, ctx).await?;
            }
            "clear_filters" => {
                self.list.apply_filters(&std::collections::HashMap::from([(
                    "search".into(),
                    String::new(),
                )]));
                self.notice.error = None;
                self.refresh(db, ctx).await?;
            }
            "clear-flash" => self.notice.flash = None,
            "close_publish" => {
                self.publish = None;
                self.units.clear();
            }
            "refresh_publish" => {
                if let Some(draft) = self.publish.as_mut() {
                    let posted =
                        params::form_values_checked(value, "conversion", params::FIELD_LIMIT)
                            .map_err(Error::refused)?;
                    if let Some(unit_id) = posted.get("unit_id") {
                        draft.unit_id = unit_id.clone();
                    }
                    if let Some(factor) = posted.get("factor") {
                        draft.factor = factor.clone();
                    }
                    if let Some(query) = posted.get("unit_query") {
                        draft.unit_query = query.clone();
                    }
                }
                self.load_units(db, ctx).await?;
            }
            "select" => {
                if !ctx.can_view(db).await? {
                    self.notice.denied("view conversions");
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
                if !ctx.can(db, crate::contributions::CATALOG_MANAGE).await? {
                    self.publish = None;
                    self.units.clear();
                    self.notice.denied("manage conversions");
                    return Ok(());
                }
                if self.selected.is_some() {
                    self.publish = Some(PublishDraft::default());
                    self.notice.error = None;
                    self.load_units(db, ctx).await?;
                } else {
                    self.notice.say("Select a material first.");
                }
            }
            "save_conversion" => {
                if !ctx.can(db, crate::contributions::CATALOG_MANAGE).await? {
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
        let unit_query = posted
            .get("unit_query")
            .cloned()
            .or_else(|| self.publish.as_ref().map(|draft| draft.unit_query.clone()))
            .unwrap_or_default();
        let Some(material) = self.selected.clone() else {
            self.publish = None;
            self.units.clear();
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
                unit_query,
                factor,
                errors: ModalErrors {
                    banner: None,
                    fields,
                },
            });
            self.load_units(db, ctx).await?;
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
                self.units.clear();
                self.notice.saved("Conversion version saved.");
            }
            Err(err) => {
                let errors = conversion_modal_errors(err)?;
                self.publish = Some(PublishDraft {
                    unit_id: unit_id_raw,
                    unit_query,
                    factor,
                    errors,
                });
                self.load_units(db, ctx).await?;
            }
        }
        Ok(())
    }

    pub(super) async fn render(&self, db: &bilibi_database::Db, ctx: &Ctx<'_>) -> Result<String> {
        let manage = ctx.can(db, crate::contributions::CATALOG_MANAGE).await?;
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
        let searching = !self.list.search.trim().is_empty();
        let mut body = render(FilterToolbar {
            class: "mt-4",
            ..FilterToolbar::new(
                "conversion-filters",
                vec![ToolbarControl::search(
                    "conversion-search",
                    "search",
                    "Search",
                    &self.list.search,
                    "Search SKU or name",
                )],
            )
        })?;
        let empty = if searching {
            let mut empty = EmptyState::missing(
                "No materials match",
                "Clear the search to see every material.",
            );
            empty.action = action(
                "conversion-clear-filters",
                "Clear search",
                "clear_filters",
                None,
            )?;
            empty
        } else {
            EmptyState::missing(
                "No materials",
                if manage {
                    "Register a material before defining conversions."
                } else {
                    ""
                },
            )
        };
        let none = rows.is_empty();
        let mut table = FlexTable::new(
            "conversion-materials-table",
            self.material_columns.flex_columns(),
            rows,
        )
        .pagination(Pagination::new(
            "conversion-pagination",
            PageCounts::new(self.list.page, self.list.page_size, self.total),
            &PAGE_SIZES,
        ));
        table.event = "grid_materials";
        table.zoom = self.material_columns.zoom;
        table.suggestions = self.material_columns.flex_suggestions();
        table.caption = "Materials";
        table.framed = false;
        table.actions = true;
        if none {
            table.empty = Some(TableEmpty::State(empty));
        }
        body.push(&render(Card {
            id: "conversion-materials",
            inner_class: "p-0",
            class: "mt-5",
            body: render(table)?,
            ..Card::default()
        })?);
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
                subtitle: "New factors apply only to future movements.",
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
                if manage {
                    "Publish the first factor for this material."
                } else {
                    ""
                },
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
        let units: Vec<bilibi_ui::Choice> = self
            .units
            .iter()
            .filter(|unit| !unit.retired && unit.id != selected.native_unit.id)
            .map(|unit| {
                bilibi_ui::Choice::new(
                    format!("{} ({})", unit.name, unit.code),
                    unit.id.to_string(),
                )
            })
            .collect();
        let selected_label = self
            .units
            .iter()
            .chain(self.selected_unit.iter())
            .find(|unit| unit.id.to_string() == draft.unit_id)
            .map(|unit| format!("{} ({})", unit.name, unit.code));
        let mut fields = draft.errors.render_feedback(
            "conversion-error-summary",
            "conversion-error-alert",
            PUBLISH_FIELDS,
        )?;
        fields.push(&unit_picker(
            &draft.unit_id,
            &draft.unit_query,
            units,
            selected_label,
            &draft.errors.field_errors("unit_id", "Unit"),
        )?);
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
            event: "refresh_publish",
            change: true,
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
                "Publishes a new factor version relative to {}.",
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

fn unit_picker(
    value: &str,
    query: &str,
    options: Vec<bilibi_ui::Choice>,
    selected_label: Option<String>,
    errors: &[String],
) -> Result<Html> {
    let selected = (!value.is_empty()).then(|| {
        let text = selected_label.unwrap_or_else(|| format!("Unit {value}"));
        (
            value,
            RelatedRecord::new(
                "conversion-unit-pill",
                "",
                value,
                RecordState::Named {
                    label: text,
                    href: None,
                },
            ),
        )
    });
    let hits: Vec<PickerHit> = options
        .into_iter()
        .map(|choice| PickerHit {
            value: choice.value,
            label: choice.label,
            kind_label: choice.detail,
            instant: None,
        })
        .collect();
    render(
        RecordPicker::new(
            "conversion_unit_id",
            "conversion",
            "unit_id",
            "Unit",
            query,
            &hits,
            selected,
            ("", ""),
            errors.to_vec(),
        )
        .search_name("conversion[unit_query]")
        .open_on_focus()
        .required()
        .form_choice(
            Field::in_form("conversion", "unit_id")
                .id("conversion_unit_id-value")
                .value(value),
        ),
    )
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
                                .push("cannot be the native unit of the material".into());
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
    ModalErrors::from_contract_error(normalized, PUBLISH_FIELDS, "manage conversions")
}
