//! Bilimbi.Factory.ProductionExecution.Contributions vocabulary. Menu,
//! Production Orders, shop-floor and configuration pages.
use bilibi_authz::{
    CapabilityDefinition as C, OrdinaryJobs, RoleDefinition, SystemPrincipalDefinition,
    VocabularyContribution, ORDINARY_JOBS, VOCABULARY,
};
use bilibi_module_registry::{
    contributions::{Access, Embed, EmbedContext, EMBEDS},
    Contribution, Provenance,
};

/// Reads of orders, executions and hold overrides (Bilimbi's shop floor view).
pub(crate) const FLOOR_VIEW: &str = "factory.production-execution.floor.view";
pub(crate) const VIEW: &str = "factory.production-execution.configuration.view";
pub(crate) const COMPLETE: &str = "factory.production-execution.operation.complete";
/// Creating orders and controlling their lifecycle.
pub(crate) const MANAGE: &str = "factory.production-execution.configuration.manage";
/// Inventory's permission to type a cost; production never posts one without it.
pub(crate) const ENTER_COSTS: &str = "factory.inventory.valuation.manage";
/// Completing an operation from a historical source.
pub(crate) const IMPORT: &str = "factory.production-execution.import";
/// Accepting an imported order as local work, or withdrawing that.
pub(crate) const ACCEPT: &str = "factory.production-execution.imported-order.accept";
/// Consuming material before its hold has elapsed.
pub(crate) const HOLD_OVERRIDE: &str = "factory.production-execution.material-hold.override";

pub(crate) const WASTAGE_RECORD: &str = "factory.production-execution.wastage.record";
pub(crate) const WASTAGE_CORRECT: &str = "factory.production-execution.wastage.correct";
pub(crate) const LABOUR_RECORD: &str = "factory.production-execution.labour.record";
pub(crate) const LABOUR_MANAGE: &str = "factory.production-execution.labour.manage";
pub(crate) const MEASUREMENT_RECORD: &str = "factory.production-execution.measurement.record";
pub(crate) const MEASUREMENT_CORRECT: &str = "factory.production-execution.measurement.correct";
/// Reporting, assigning and fixing line faults.
pub(crate) const FAULT_RECORD: &str = "factory.production-execution.fault.record";
/// A sensor's delivery; held by the webhook's principal alone.
pub(crate) const FAULT_SIGNAL: &str = "factory.production-execution.fault.signal";
/// The sensors' webhook identifier and its system principal.
pub(crate) const SIGNAL_PRINCIPAL: &str = "factory-line-fault";
/// System principal settling custom-job delivery WIP relief jobs.
pub(crate) const WIP_PRINCIPAL: &str = "factory-production-execution";

const CAPABILITIES: &[&str] = &[
    COMPLETE,
    IMPORT,
    ACCEPT,
    HOLD_OVERRIDE,
    FLOOR_VIEW,
    VIEW,
    MANAGE,
    WASTAGE_RECORD,
    WASTAGE_CORRECT,
    LABOUR_RECORD,
    LABOUR_MANAGE,
    MEASUREMENT_RECORD,
    MEASUREMENT_CORRECT,
    FAULT_RECORD,
];
inventory::submit! { Contribution::new(VOCABULARY,"factory/production_execution",Provenance {
    module:"factory/production_execution",source:file!(),line:line!(),
}, &VocabularyContribution {
    domains:&["factory"],verbs:&["import","accept","override","record","correct","complete","signal"],
    capabilities:&[C::tenant(COMPLETE),C::tenant(IMPORT),C::tenant(ACCEPT),C::tenant(HOLD_OVERRIDE),C::tenant(FLOOR_VIEW),C::tenant(VIEW),C::tenant(MANAGE),
        C::tenant(WASTAGE_RECORD),C::tenant(WASTAGE_CORRECT),C::tenant(LABOUR_RECORD),C::tenant(LABOUR_MANAGE),C::tenant(MEASUREMENT_RECORD),C::tenant(MEASUREMENT_CORRECT),
        C::tenant(FAULT_RECORD),C::tenant(FAULT_SIGNAL)],
    roles:&[
        RoleDefinition::extension("tenant_owner", CAPABILITIES),
        RoleDefinition {code:"production", name:"Production", description:"Complete operations, record labour, wastage and measurements, and report and fix faults.", grant_all:false,
            capabilities:&[FLOOR_VIEW, VIEW, COMPLETE, LABOUR_RECORD, WASTAGE_RECORD, MEASUREMENT_RECORD, FAULT_RECORD]},
    ],
    system_principals:&[SystemPrincipalDefinition {name:WIP_PRINCIPAL,capabilities:&[MANAGE]},
        SystemPrincipalDefinition {name:SIGNAL_PRINCIPAL,capabilities:&[FAULT_SIGNAL, FLOOR_VIEW]}],
}) }
// Ordinary business jobs: an administrator may maintain these accounts.
inventory::submit! { Contribution::new(ORDINARY_JOBS,"factory/production_execution",Provenance {
    module:"factory/production_execution",source:file!(),line:line!(),
}, &OrdinaryJobs(&["production"])) }

bilibi_menu::contribute!(
    "factory/production_execution",
    bilibi_menu::MenuItem::page(
        "production.factory.orders",
        "Production orders",
        "/factory/orders"
    )
    .company_scoped()
    .under("production")
    .requires(bilibi_menu::Requirement::Capability(FLOOR_VIEW))
    .order(5)
);
inventory::submit! { Contribution::new(
    bilibi_module_registry::contributions::ROUTES,"factory/production_execution.orders",
    Provenance {module:"factory/production_execution",source:file!(),line:line!()},
    &bilibi_module_registry::contributions::Route { company_scope: bilibi_module_registry::contributions::CompanyScope::Company,
        method:bilibi_module_registry::contributions::Method::Get,path:"/factory/orders",
        service:crate::PAGES,operation:"orders",
        access:bilibi_module_registry::contributions::Access::Capability(FLOOR_VIEW),framed:true,
    }
) }
inventory::submit! { Contribution::new(
    bilibi_module_registry::contributions::ROUTES,"factory/production_execution.order",
    Provenance {module:"factory/production_execution",source:file!(),line:line!()},
    &bilibi_module_registry::contributions::Route { company_scope: bilibi_module_registry::contributions::CompanyScope::Company,
        method:bilibi_module_registry::contributions::Method::Get,path:"/factory/orders/{id}",
        service:crate::PAGES,operation:"order",
        access:bilibi_module_registry::contributions::Access::Capability(FLOOR_VIEW),framed:true,
    }
) }

bilibi_menu::contribute!(
    "factory/production_execution",
    bilibi_menu::MenuItem::page("production.factory.floor", "Shop floor", "/factory/floor")
        .company_scoped()
        .under("production")
        .requires(bilibi_menu::Requirement::Capability(FLOOR_VIEW))
        .order(10)
);
inventory::submit! { Contribution::new(
    bilibi_module_registry::contributions::ROUTES,"factory/production_execution.floor",
    Provenance {module:"factory/production_execution",source:file!(),line:line!()},
    &bilibi_module_registry::contributions::Route { company_scope: bilibi_module_registry::contributions::CompanyScope::Company,
        method:bilibi_module_registry::contributions::Method::Get,path:"/factory/floor",
        service:crate::PAGES,operation:"floor",
        access:bilibi_module_registry::contributions::Access::Capability(FLOOR_VIEW),framed:true,
    }
) }

bilibi_menu::contribute!(
    "factory/production_execution",
    bilibi_menu::MenuItem::page(
        "production.settings.wastage-reasons",
        "Wastage reasons",
        "/factory/wastage-reasons"
    )
    .company_scoped()
    .under("production.settings")
    .requires(bilibi_menu::Requirement::Capability(VIEW))
    .order(80)
);
inventory::submit! { Contribution::new(
    bilibi_module_registry::contributions::ROUTES,"factory/production_execution.wastage-reasons",
    Provenance {module:"factory/production_execution",source:file!(),line:line!()},
    &bilibi_module_registry::contributions::Route { company_scope: bilibi_module_registry::contributions::CompanyScope::Company,
        method:bilibi_module_registry::contributions::Method::Get,path:"/factory/wastage-reasons",
        service:crate::PAGES,operation:"wastage-reasons",
        access:bilibi_module_registry::contributions::Access::Capability(VIEW),framed:true,
    }
) }

bilibi_menu::contribute!(
    "factory/production_execution",
    bilibi_menu::MenuItem::page(
        "production.settings.labour-roles",
        "Labour roles",
        "/factory/labour-roles"
    )
    .company_scoped()
    .under("production.settings")
    .requires(bilibi_menu::Requirement::Capability(VIEW))
    .order(85)
);
inventory::submit! { Contribution::new(
    bilibi_module_registry::contributions::ROUTES,"factory/production_execution.labour-roles",
    Provenance {module:"factory/production_execution",source:file!(),line:line!()},
    &bilibi_module_registry::contributions::Route { company_scope: bilibi_module_registry::contributions::CompanyScope::Company,
        method:bilibi_module_registry::contributions::Method::Get,path:"/factory/labour-roles",
        service:crate::PAGES,operation:"labour-roles",
        access:bilibi_module_registry::contributions::Access::Capability(VIEW),framed:true,
    }
) }

bilibi_menu::contribute!(
    "factory/production_execution",
    bilibi_menu::MenuItem::page(
        "production.settings.measurement-types",
        "Measurement types",
        "/factory/measurement-types"
    )
    .company_scoped()
    .under("production.settings")
    .requires(bilibi_menu::Requirement::Capability(VIEW))
    .order(90)
);
inventory::submit! { Contribution::new(
    bilibi_module_registry::contributions::ROUTES,"factory/production_execution.measurement-types",
    Provenance {module:"factory/production_execution",source:file!(),line:line!()},
    &bilibi_module_registry::contributions::Route { company_scope: bilibi_module_registry::contributions::CompanyScope::Company,
        method:bilibi_module_registry::contributions::Method::Get,path:"/factory/measurement-types",
        service:crate::PAGES,operation:"measurement-types",
        access:bilibi_module_registry::contributions::Access::Capability(VIEW),framed:true,
    }
) }

bilibi_menu::contribute!(
    "factory/production_execution",
    bilibi_menu::MenuItem::page("production.factory.faults", "Faults", "/factory/faults")
        .company_scoped()
        .under("production")
        .requires(bilibi_menu::Requirement::Capability(FLOOR_VIEW))
        .order(15)
);
inventory::submit! { Contribution::new(
    bilibi_module_registry::contributions::ROUTES,"factory/production_execution.faults",
    Provenance {module:"factory/production_execution",source:file!(),line:line!()},
    &bilibi_module_registry::contributions::Route { company_scope: bilibi_module_registry::contributions::CompanyScope::Company,
        method:bilibi_module_registry::contributions::Method::Get,path:"/factory/faults",
        service:crate::PAGES,operation:"faults",
        access:bilibi_module_registry::contributions::Access::Capability(FLOOR_VIEW),framed:true,
    }
) }
inventory::submit! { Contribution::new(
    bilibi_module_registry::contributions::ROUTES,"factory/production_execution.fault",
    Provenance {module:"factory/production_execution",source:file!(),line:line!()},
    &bilibi_module_registry::contributions::Route { company_scope: bilibi_module_registry::contributions::CompanyScope::Company,
        method:bilibi_module_registry::contributions::Method::Get,path:"/factory/faults/{id}",
        service:crate::PAGES,operation:"fault",
        access:bilibi_module_registry::contributions::Access::Capability(FLOOR_VIEW),framed:true,
    }
) }

// The technician pickers: on a fault, and on a resource's standing choice.
bilibi_user::declare_staff_assignment!(
    "factory/production_execution",
    bilibi_user::StaffAssignment::new(FAULT_RECORD)
);
bilibi_user::declare_staff_assignment!(
    "factory/production_execution",
    bilibi_user::StaffAssignment::new(MANAGE)
);

// Open faults (on default Home; hidden while the company has no faults and no production set up).
bilibi_dashboard::contribute!(
    "factory/production_execution",
    bilibi_dashboard::Widget::new(
        "open-faults",
        "Open faults",
        "factory/production_execution.open_faults"
    )
    .on_default_home()
    .order(20)
    .requires(FLOOR_VIEW)
    .refresh(60_000)
);
inventory::submit! { Contribution::new(
    EMBEDS, "factory/production_execution.open_faults",
    Provenance {module:"factory/production_execution",source:file!(),line:line!()},
    &Embed {
        slot:"dashboard.open-faults",
        context:EmbedContext::Dashboard,
        service:crate::FAULT_WIDGET,
        operation:"open",
        access:Access::Capability(FLOOR_VIEW),
    }
) }

// Factory's panel on a Commerce Sales Order page: shows linked production
// orders per line and opens a custom job in one click.
inventory::submit! { Contribution::new(
    EMBEDS, "factory/production_execution.sales_order_jobs",
    Provenance {module:"factory/production_execution",source:file!(),line:line!()},
    &Embed {
        slot:"record.sales_order.production",
        context:EmbedContext::Record {kind:"commerce/sales.order"},
        service:crate::PAGES,
        operation:"sales-order-panel",
        access:Access::Capability(FLOOR_VIEW),
    }
) }

// Every Production Execution write event calls its shared operation. A page
// event that names several contracts picks the one that matches the record.
inventory::submit! { Contribution::new(
    bilibi_module_registry::contributions::PAGE_WRITES,crate::PAGES,
    Provenance {module:"factory/production_execution",source:file!(),line:line!()},
    &bilibi_module_registry::contributions::PageWrites {
        service:crate::PAGES,
        contracts:&[
            ("create_order", "factory.production_execution.order.create"),
            ("open_sales_line_order", "factory.production_execution.order.create"),
            ("confirm_release", "factory.production_execution.order.release"),
            ("confirm_start", "factory.production_execution.order.start"),
            ("confirm_end", "factory.production_execution.order.end"),
            ("save_execution", "factory.production_execution.operation.complete"),
            ("save_wastage", "factory.production_execution.wastage.record"),
            ("save_wastage_correction", "factory.production_execution.wastage.correct"),
            ("save_measurement", "factory.production_execution.measurement.record"),
            ("save_measurement_correction", "factory.production_execution.measurement.correct"),
            ("clock_in", "factory.production_execution.labour.clock_in"),
            ("clock_in", "factory.production_execution.labour.clock_in_for"),
            ("clock_out", "factory.production_execution.labour.clock_out"),
            ("clock_out", "factory.production_execution.labour.clock_out_for"),
            ("save_labour_entry", "factory.production_execution.labour.record"),
            ("save_labour_entry", "factory.production_execution.labour.record_for"),
            ("save_labour_correction", "factory.production_execution.labour.correct"),
            ("save_entry", "factory.production_execution.wastage_reason.create"),
            ("save_entry", "factory.production_execution.wastage_reason.update"),
            ("save_entry", "factory.production_execution.labour_role.create"),
            ("save_entry", "factory.production_execution.labour_role.update"),
            ("save_entry", "factory.production_execution.measurement_type.create"),
            ("save_entry", "factory.production_execution.measurement_type.update"),
            ("toggle_active", "factory.production_execution.wastage_reason.update"),
            ("toggle_active", "factory.production_execution.labour_role.update"),
            ("toggle_active", "factory.production_execution.measurement_type.update"),
            ("report_fault", "factory.production_execution.fault.report"),
            ("fix_fault", "factory.production_execution.fault.fix"),
            ("reopen_fault", "factory.production_execution.fault.reopen"),
            ("assign_technician", "factory.production_execution.fault.assign"),
            ("set_technician", "factory.production_execution.fault_technician.set"),
            ("create_sensor", "factory.production_execution.fault_sensor.create"),
            ("switch_sensor", "factory.production_execution.fault_sensor.update"),
        ],
        pending:bilibi_module_registry::contributions::Pending::None,
    }
) }
