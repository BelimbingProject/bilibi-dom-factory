//! The History of Inventory's pages (Platform `base/authz`, "History of a
//! page"): what each page changes in place, shown to whoever the page's own
//! writes would admit. The host mounts the control; no page draws one.
use crate::{
    contributions::{
        CATALOG_MANAGE, CONFIGURATION_MANAGE, CONFIGURATION_VIEW, DELIVERY_LOCATION_KEY, ITEM_LIST,
        RECEIVING_LOCATION_KEY, RETURN_LOCATION_KEY, STOCK_POST, VALUATION_MANAGE, VALUATION_VIEW,
    },
    web::SERVICE,
};
use bilibi_authz::history::{holds_any, HistoryOwner, Reader, Shows, Trail, TrailSet};
use bilibi_company::WriteError;
use bilibi_database::{Db, Error, Result};
use bilibi_tenancy::{ProofFuture, Scope};
use std::collections::BTreeMap;

/// How many records of a kind head their changes. A History lists the latest
/// 50 changes, so these are the 50 records changed last.
const RECENT: i64 = 50;

macro_rules! history {
    ($operation:literal, $owner:expr) => {
        history!($operation, $owner, []);
    };
    ($operation:literal, $owner:expr, [$($query:literal),*]) => {
        bilibi_authz::page_history!(
            "factory/inventory",
            SERVICE,
            [$operation],
            Shows::Owner {
                owner: $owner,
                query: &[$($query),*],
            }
        );
    };
}

history!("units", &Page::Units);
history!("material_types", &Page::MaterialTypes);
history!("materials", &Page::Materials, ["company"]);
history!("conversions", &Page::Conversions);
history!("valuation", &Page::Valuation);
history!("closings", &Page::Closings);
history!("stock", &Page::Stock, ["company"]);
bilibi_authz::page_history!(
    "factory/inventory",
    SERVICE,
    ["movement", "lot"],
    Shows::None("A posted movement or lot never changes: each posting here is a new movement.")
);
bilibi_authz::page_history!(
    "factory/inventory",
    SERVICE,
    ["lots"],
    Shows::None("This list only filters lots; nothing is saved here.")
);

enum Page {
    Units,
    MaterialTypes,
    Materials,
    Conversions,
    Valuation,
    Closings,
    Stock,
}

impl HistoryOwner for Page {
    fn trail<'a>(
        &'a self,
        db: &'a Db,
        scope: &'a Scope,
        address: &'a BTreeMap<String, String>,
        reader: Reader,
    ) -> ProofFuture<'a, Option<Trail>> {
        Box::pin(async move {
            let Some(company) = edited_company(scope, address) else {
                return Ok(None);
            };
            let editor = Editor {
                db,
                scope,
                company,
                reader,
            };
            match self {
                Self::Units => editor.catalog("factory_inventory_units", "Unit").await,
                Self::MaterialTypes => {
                    editor
                        .catalog("factory_inventory_material_types", "Material type")
                        .await
                }
                Self::Materials => editor.materials().await,
                Self::Conversions => editor.conversions().await,
                Self::Valuation => editor.cost_bases().await,
                Self::Closings => editor.closings().await,
                Self::Stock => editor.stock().await,
            }
        })
    }
}

/// The company a page edits: the desk. An address filtered to another company
/// shows a page that edits nothing there.
fn edited_company(scope: &Scope, address: &BTreeMap<String, String>) -> Option<i64> {
    let desk = scope.current_company()?.get();
    match address.get("company").map(String::as_str) {
        None | Some("") => Some(desk),
        Some(picked) => (picked.parse() == Ok(desk)).then_some(desk),
    }
}

struct Editor<'a> {
    db: &'a Db,
    scope: &'a Scope,
    company: i64,
    reader: Reader,
}

impl Editor<'_> {
    /// Whether the reader holds every one of `keys` with a desk at the company
    /// and may still write there, as the page's writes require.
    async fn holds(&self, keys: &[&str]) -> Result<bool> {
        let client = self.db.get().await?;
        for key in keys {
            let held = bilibi_company::work_companies(&**client, self.scope, &[key]).await?;
            if !held.iter().any(|held| held.id.get() == self.company) {
                return Ok(false);
            }
        }
        match bilibi_company::require_writable(&**client, self.scope, self.company, false).await {
            Ok(_) => Ok(true),
            Err(WriteError::Access(error))
                if !matches!(error, Error::Forbidden | Error::NotFound) =>
            {
                Err(error)
            }
            Err(_) => Ok(false),
        }
    }

    /// The audit permission stands in for the edit permission only.
    async fn may_edit(&self, keys: &[&str]) -> Result<bool> {
        Ok(self.reader == Reader::Auditor || self.holds(keys).await?)
    }

    /// Cost fields, hidden without the valuation permission.
    async fn costs_hidden(
        &self,
        fields: &'static [&'static str],
    ) -> Result<&'static [&'static str]> {
        Ok(
            if holds_any(self.db, self.scope, &[VALUATION_VIEW]).await? {
                &[]
            } else {
                fields
            },
        )
    }

    /// The records of one of the company's tables, each headed by `title`
    /// (SQL over the row `t`), the last changed first.
    async fn records(&self, sql: &str, kind: &str) -> Result<Vec<TrailSet>> {
        let client = self.db.get().await?;
        Ok(client
            .query(sql, &[&self.scope.tenant(), &self.company, &RECENT])
            .await?
            .iter()
            .map(|row| TrailSet::new(kind, row.get::<_, String>(1), &[]).of(row.get::<_, i64>(0)))
            .collect())
    }

    /// One set of the company's rows of `kind`, headed by their code.
    fn coded(&self, kind: &str, title: &str) -> TrailSet {
        TrailSet::new(kind, title, &["code"]).holding("company_id", self.company)
    }

    async fn catalog(&self, kind: &str, title: &str) -> Result<Option<Trail>> {
        if !self.may_edit(&[CONFIGURATION_VIEW, CATALOG_MANAGE]).await? {
            return Ok(None);
        }
        Ok(Trail::sets(vec![self.coded(kind, title)]))
    }

    async fn materials(&self) -> Result<Option<Trail>> {
        if !self.may_edit(&[CONFIGURATION_VIEW, CATALOG_MANAGE]).await? {
            return Ok(None);
        }
        let mut sets = self
            .records(
                "SELECT m.id,'Material · ' || i.sku FROM factory_inventory_materials m
                 JOIN commerce_inventory_items i ON i.company_id=m.company_id AND i.id=m.item_id
                 WHERE m.tenant_id=$1 AND m.company_id=$2 AND m.updated_at>m.created_at
                 ORDER BY m.updated_at DESC LIMIT $3",
                "factory_inventory_materials",
            )
            .await?;
        // Item rows need the permission that lists them.
        if self.may_edit(&[ITEM_LIST]).await? {
            sets.extend(
                self.records(
                    "SELECT i.id,'Item · ' || i.sku FROM commerce_inventory_items i
                     WHERE i.tenant_id=$1 AND i.company_id=$2 AND i.updated_at>i.created_at
                       AND EXISTS(SELECT 1 FROM factory_inventory_materials m
                                  WHERE m.company_id=i.company_id AND m.item_id=i.id)
                     ORDER BY i.updated_at DESC LIMIT $3",
                    "commerce_inventory_items",
                )
                .await?,
            );
        }
        let hidden = self
            .costs_hidden(&["unit_cost_amount", "target_price_amount"])
            .await?;
        Ok(Trail::sets(sets).map(|trail| trail.hiding(hidden)))
    }

    /// A conversion or cost basis is replaced by a new row, so each row is a
    /// change and not only a record made.
    async fn conversions(&self) -> Result<Option<Trail>> {
        if !self.may_edit(&[CONFIGURATION_VIEW, CATALOG_MANAGE]).await? {
            return Ok(None);
        }
        let sets = self
            .records(
                "SELECT c.id,'Conversion · ' || i.sku || ' · ' || u.code
                 FROM factory_inventory_unit_conversions c
                 JOIN factory_inventory_materials m ON m.company_id=c.company_id AND m.id=c.material_id
                 JOIN commerce_inventory_items i ON i.company_id=m.company_id AND i.id=m.item_id
                 JOIN factory_inventory_units u ON u.company_id=c.company_id AND u.id=c.unit_id
                 WHERE c.tenant_id=$1 AND c.company_id=$2 ORDER BY c.id DESC LIMIT $3",
                "factory_inventory_unit_conversions",
            )
            .await?;
        Ok(
            Trail::sets(sets.into_iter().map(TrailSet::overriding).collect())
                .map(|trail| trail.hiding(&["company_id", "material_id", "item_id", "unit_id"])),
        )
    }

    /// Costs stay closed to a reader without the valuation permission, the
    /// audit permission alone included.
    async fn may_edit_costs(&self) -> Result<bool> {
        Ok(holds_any(self.db, self.scope, &[VALUATION_VIEW]).await?
            && self
                .may_edit(&[VALUATION_VIEW, VALUATION_MANAGE])
                .await?)
    }

    async fn cost_bases(&self) -> Result<Option<Trail>> {
        if !self.may_edit_costs().await? {
            return Ok(None);
        }
        let sets = self
            .records(
                "SELECT e.id,'Cost basis · ' || i.sku FROM factory_inventory_cost_entries e
                 JOIN factory_inventory_materials m ON m.company_id=e.company_id AND m.id=e.material_id
                 JOIN commerce_inventory_items i ON i.company_id=m.company_id AND i.id=m.item_id
                 WHERE e.tenant_id=$1 AND e.company_id=$2 AND e.entry_kind='cost_basis'
                 ORDER BY e.id DESC LIMIT $3",
                "factory_inventory_cost_entries",
            )
            .await?;
        Ok(
            Trail::sets(sets.into_iter().map(TrailSet::overriding).collect()).map(|trail| {
                trail.hiding(&[
                    "company_id",
                    "material_id",
                    "location_id",
                    "native_unit_id",
                    "transaction_id",
                    "transaction_entry_id",
                    "closing_id",
                    "landed_cost_event_id",
                    "entry_kind",
                    "follows_draws",
                    "request_id",
                    "request_fingerprint",
                    "actor_type",
                    "actor_id",
                    "recorded_at",
                ])
            }),
        )
    }

    async fn closings(&self) -> Result<Option<Trail>> {
        if !self.may_edit_costs().await? {
            return Ok(None);
        }
        let set = TrailSet::new(
            "factory_inventory_closings",
            "Closing",
            &["period_year", "period_month"],
        )
        .holding("company_id", self.company)
        .overriding();
        Ok(Trail::sets(vec![set]).map(|trail| {
            trail.hiding(&[
                "supersedes_closing_id",
                "request_id",
                "request_fingerprint",
                "actor_type",
                "actor_id",
                "recorded_at",
            ])
        }))
    }

    /// What the Stock page changes in place: locations, the default location
    /// settings, and the exceptions the tabs settle. A posted movement never
    /// changes and has a separate page.
    async fn stock(&self) -> Result<Option<Trail>> {
        let manage = self
            .may_edit(&[CONFIGURATION_VIEW, CONFIGURATION_MANAGE])
            .await?;
        let post = self.may_edit(&[CONFIGURATION_VIEW, STOCK_POST]).await?;
        let see_costs = holds_any(self.db, self.scope, &[VALUATION_VIEW]).await?;
        // Landed costs are settled by who enters costs; a priced receipt or
        // return also changes stock records.
        let settle_costs = see_costs
            && self
                .may_edit(&[CONFIGURATION_VIEW, VALUATION_VIEW, VALUATION_MANAGE])
                .await?;
        let settle_priced = settle_costs && self.may_edit(&[CONFIGURATION_MANAGE]).await?;

        let mut sets = Vec::new();
        if manage {
            sets.push(self.coded("factory_inventory_locations", "Location"));
            for (key, title) in [
                (DELIVERY_LOCATION_KEY, "Finished goods issue location"),
                (RECEIVING_LOCATION_KEY, "Purchase receiving location"),
                (RETURN_LOCATION_KEY, "Sales return location"),
            ] {
                sets.push(
                    TrailSet::new("base/settings", title, &[])
                        .holding("scope", "company")
                        .holding("key", key)
                        .holding("scope_id", self.company),
                );
            }
            sets.extend(
                self.records(
                    "SELECT id,'Transfer ' || transfer_number || ' · line ' || line_number
                     FROM factory_inventory_warehouse_transfers
                     WHERE tenant_id=$1 AND company_id=$2 AND status<>'pending'
                     ORDER BY updated_at DESC LIMIT $3",
                    "factory_inventory_warehouse_transfers",
                )
                .await?,
            );
        }
        if post {
            sets.extend(
                self.records(
                    "SELECT id,'Delivery ' || coalesce(delivery_number,delivery_id::text) || ' · line ' || line_number
                     FROM factory_inventory_delivery_deductions
                     WHERE tenant_id=$1 AND company_id=$2
                       AND (transaction_id IS NOT NULL OR last_error IS NOT NULL)
                     ORDER BY updated_at DESC LIMIT $3",
                    "factory_inventory_delivery_deductions",
                )
                .await?,
            );
        }
        if post || settle_priced {
            sets.extend(
                self.records(
                    "SELECT id,'Purchase receipt ' || receipt_number || ' · line ' || line_number
                     FROM factory_inventory_purchase_receipts
                     WHERE tenant_id=$1 AND company_id=$2 AND status<>'pending'
                     ORDER BY updated_at DESC LIMIT $3",
                    "factory_inventory_purchase_receipts",
                )
                .await?,
            );
        }
        if settle_priced {
            sets.extend(
                self.records(
                    "SELECT id,'Sales return ' || return_number || ' · line ' || line_number
                     FROM factory_inventory_sales_returns
                     WHERE tenant_id=$1 AND company_id=$2 AND status<>'pending'
                     ORDER BY updated_at DESC LIMIT $3",
                    "factory_inventory_sales_returns",
                )
                .await?,
            );
        }
        if settle_costs {
            sets.extend(
                self.records(
                    "SELECT id,'Landed cost ' || landed_cost_number
                     FROM factory_inventory_landed_costs
                     WHERE tenant_id=$1 AND company_id=$2 AND status<>'pending'
                     ORDER BY updated_at DESC LIMIT $3",
                    "factory_inventory_landed_costs",
                )
                .await?,
            );
        }

        let mut hidden = vec!["event_key", "issue_allocations"];
        if !see_costs {
            hidden.extend([
                "event_unit_cost",
                "resolved_unit_cost",
                "unit_cost",
                "unit_cost_delta",
                "extended_cost",
                "allocated_amount",
                "settled_amount",
                "on_hand_amount",
                "issued_amount",
                "charges",
            ]);
        }
        Ok(Trail::sets(sets).map(|trail| trail.hiding(&hidden)))
    }
}
