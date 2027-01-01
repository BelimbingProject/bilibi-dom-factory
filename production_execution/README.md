# Production Execution

`ProductionExecution` owns production orders, completed operation executions,
material hold overrides and shop-floor capture. Resolve `SERVICE`
(`factory/production_execution.production_execution`) from the service
registry. Orders, capture and the shop-floor/configuration pages are implemented. It mirrors
Bilimbi `ProductionExecution` at `f39ed3dcf2ce2694d30c2b88e82212780f4f3b98`.

## Facade

The Production job reads orders, executions and configuration, completes started operations and records personal labour, wastage and measurements. Live completion checks `factory.production-execution.floor.view` and `factory.production-execution.operation.complete`, then posts through `factory.inventory.production.post` in the same audited transaction. Product, item, material and definition reads come with the job. Entering explicit costs, including the total cost on a wastage correction, also requires `factory.inventory.valuation.manage`. The system still derives the costs of stock movements.

On upgrade, assign Production to operators. Give order controllers `factory.production-execution.configuration.manage` alongside the floor and related product, item and definition reads to create, release, start and end orders. That grant also maintains capture configuration. Add Production if controllers record executions themselves. Assign `labour.manage`, `wastage.correct` and `measurement.correct` under the same production prefix only to the supervisors responsible. A wastage correction that adjusts stock also needs Inventory configuration management. Assign `material-hold.override` to authorised hold reviewers and `import` only to designated importers. Tenant Owner retains every key. See [Factory upgrade notes](../inventory/README.md#upgrade-notes-for-agents).

- `create_order(NewOrder)`: `code` (company-unique, at most 255 characters),
  `kind` (`Order` or `Batch`), and an optional `demand_ref` and `work_plan`.
  For a product-defined order, supply `product_id` (the Core product ID of a
  Product Definition definition) together with exact `formula_version` and
  `routing_version`; the revisions are validated through
  `ProductDefinition::select_revisions` and kept on the order and on every
  execution. For a custom make-to-order job, omit `formula_version` and
  `routing_version` and supply either a plain `description` (up to 2,000
  characters), a confirmed `commerce/sales` line (`sales_order_id` and
  `sales_order_line_number`), or both, plus optional ad-hoc `work_plan.steps`
  and `work_plan.target_unit_code`; no Core product, Inventory item, Formula or
  Routing setup is needed. Orders start in `Created` (`version = 1`).
- `release_order`, `start_order`, `end_order`: audited lifecycle transitions (`Created -> Released -> Started -> Ended`) routed through `base/workflow` (`factory.production_order` `SubjectAdapter` and `Flow`, seeded by `factory-production-order-flow-v1` via `bilibi_workflow::FLOW_SEEDS`), recording `released_at`, `started_at`, and `ended_at` with optional `expected_version` optimistic concurrency fencing (`Conflict` on mismatch), append-only status history (`Engine::history` / `order_history`), stage turnaround times (`tat`), and transition outbox records. Ending an order closes it against further live operation completions (`Order is ended`) and, for a custom job, relieves 100% of any remaining unabsorbed Work in Progress to `cost_of_goods_sold` (`factory/production_execution.wip_cost_posted` version 1). An imported order is not released here (`Order was imported and cannot be released here.`) and its Created stage shows as Imported, until someone [accepts it as local work](#accepting-an-imported-order).
- `get_order`, `get_order_traveller` (returns `(Order, Traveller)` with frozen issuer, target quantity/unit, due date, and ordered `TravellerStep` routing or custom step instructions), `list_orders`, `list_orders_filtered` (newest first, optional status/kind/search filters across code, description, demand reference and sales order number, plus pagination), `list_staged_sales_order_lines`, `list_orders_for_sales_order`, `order_cost_summary` and `list_order_wip_reliefs` (both require `factory.inventory.valuation.view` in addition to `floor.view`), `order_history`, `list_executions` (most recently completed first; 100 by default, at most 500), `get_execution`.
- `complete_operation(order, Source, Completion)`: one routed or custom operation, live
  or imported. Both validate and post identically; an import needs
  `factory.production-execution.import` instead of `operation.complete` or
  `floor.view` (`Import not authorized` before anything is posted, and again
  on every retry). The `Completion` carries a
  company-unique `request_id` (at most 240 bytes), `operation_code`,
  `resource_id` (one the operation allows on a routed order; optional active
  company resource on a custom order), `operator_type`/`operator_id` (who
  did the work), `started_at`/`completed_at` (completion not in the future),
  `evidence`, the actual `inputs` and `outputs` as Inventory `StockLine`s,
  optional Inventory `Variance` evidence (only with both inputs and outputs)
  and an optional `hold_override`. On a routed order, lines must name an item of the selected
  operation; on a custom order, lines may name any active registered material of
  the company, and a live transform output that returns an offcut remnant of an
  input material with no explicit cost takes its share of the job’s remaining draw value. The net cut stays in Work in Progress. Lines name a location and a positive quantity; lines may mix native units and
  Inventory balances each unit on its own. For optional output costs in the
  order form, facade or agent operation, follow
  [Inventory valuation and monthly closing](../inventory/README.md#inventory-valuation-and-monthly-closing).
  Inventory keeps the costs on the linked posting. A live transform whose
  recorded lines are the published formula's quantities (each item's total,
  converted to native units with the same conversion versions the posting
  uses) derives its variance evidence from the formula instead of demanding a
  hand-written one: each differing native unit records that basis. A run that
  does not match the formula is refused with the recorded and formula totals
  per item and the fields to supply (`variance.shared` or `variance.units`).
  An import keeps the caller's variance, because its formula unit conversion
  has no exact version to read. An identical retry of a
  `request_id` returns the original execution and posts nothing; the same ID
  with different content is `Request id conflict`.
- `list_hold_overrides(execution)`: the immutable override evidence.

## Imports

An importer uses `factory.production-execution.import` to create order headers, post quantities and read import evidence. To submit explicit output costs, the importer also needs `factory.inventory.valuation.manage`, including on retries. Reading unit cost, total cost and currency from Inventory posting evidence or backward traces requires `factory.inventory.valuation.view`. Importers without that view grant can still read quantity and genealogy evidence. `Source::Import` completion rechecks the import grant before validation, inside the transaction and on retries. Material holds still require `material-hold.override` when drawn early.

Use the explicit import facade for order headers and the immutable evidence an importer reads:

```rust
let importer = production_execution.importer(scope, company_id)?;
let order = importer.create_order(db, &new_order).await?;
let execution = importer.complete_operation(db, order.id, &completion).await?;
let transaction = importer.get_transaction(db, execution.inventory_transaction_id).await?;
```

`Importer` also exposes `get_material(item_id)` for line preparation, `get_conversion(item_id, unit_id, version)` for an exact immutable conversion, `get_run_yield(execution_id)` for native-unit totals, and `trace_backward(identity_id)` for source lots and enriched production runs. Conversion version is required: a missing version refuses instead of choosing the latest. Yield and trace use the same calculations and evidence as the ordinary reads. For a preview or revalidation holding a connection, use `get_material_on`, `get_conversion_on` and `trace_backward_on` with that client; they recheck the same import grant and company and use it for all nested reads.

`Importer` also exposes `list_orders(limit)` for header recovery, `get_execution(id)` for retries, and `get_identity(id)` for output identity evidence. Each call rechecks the import grant and company; keeping an `Importer` after grant revocation grants nothing. The ordinary `create_order` and `complete_operation` methods each own their transaction. To join other work, call `create_order_in` and `complete_operation_in` with a caller-owned `MutationTransaction`; the caller commits or rolls back all the work. `complete_operation_in` returns the execution and a boolean that is false for an identical retry. Refusal decisions on this path are part of the caller’s transaction. Validation, exact revisions, ledger arithmetic, identity creation, company locks and completion atomicity are unchanged. Imports cannot use this facade to edit configuration or post ordinary receipts, transfers or corrections.

### History

Pages declare History in `src/history.rs`. An order opens it to whoever may
release, start, end, accept or record operations on it, and shows the time
clocked on it to whoever may record or correct labour. A fault opens it to
whoever may record faults. The shop floor shows the open order's corrections
and clocked-out labour to whoever may record or correct them. The Faults page
shows sensors and line technicians, and the three code lists their codes, to
whoever may configure them. The orders list only adds orders, so it has none.
A line technician change saves the company and the resource code, so History
can find and name it.

## Upgrade notes for agents

Extension owners adopting import-only authorization should replace Factory `create_order` and header-recovery `list_orders` calls with the corresponding `Importer` methods. Replace result reads through Production Execution `get_execution` and Inventory `get_transaction` / `get_identity` with `Importer` methods too. Completion may use `Importer::complete_operation` or the existing `complete_operation(..., Source::Import, ...)`.

Use the importer reads above for the remaining import lookups, passing the exact conversion version from the source record. Create the importer with `production_execution.importer(scope, company_id)?`; its methods take no extra scope or company. The import grant also covers the trace's resource enrichment. Ordinary Inventory and Production Execution reads retain their view gates.

After updating and proving the complete import, read and retry flow, remove the extra Factory grants the principal no longer needs from its declaration and installed grants. Review `factory.production-execution.configuration.manage`, `factory.production-execution.floor.view`, `factory.inventory.configuration.view`, `factory.inventory.configuration.manage`, `factory.inventory.valuation.manage`, and `factory.product-definition.configuration.view`. Keep any grants still needed for the cost permissions above or for other work. For a quantity-only import flow, what remains is `factory.production-execution.import` and the Extension's own keys for its source connection. The Extension must adopt this API in its own change before shrinking its declaration.

The Platform pin includes SP1's named system-principal `Scope`. Run the `production-execution` walkthrough on a fresh database to exercise an import-only principal, all four import reads, exact old conversion versions, revocation, deleted/foreign company refusals and archived-company evidence reads, ordinary-path refusals, output lots and units, transforms, consumption, holds and rollback.

## Accepting an imported order

An order that is still open when a company moves to Bilibi can continue here. A supervisor reviews what is left to make and accepts the order. It keeps its number, plan, imported runs and imported origin, and then follows the ordinary Release, Start, Record and End flow. Accepting moves no stock.

The extension that manages the import owns the screen or command for this. It calls Factory in its own transaction, so its evidence and Factory's acceptance save together or not at all:

```rust
let new = NewAcceptance {
    acceptance_id: "handover:1042".into(), // company-unique retry key, at most 240 bytes
    expected_revision: order.acceptance_revision,
    remaining_quantity: "60".into(),
    unit_id,
    live_from,                             // the handover time
    reason: "60 kg still to make".into(),
    evidence: "Shift list 7, line 1".into(),
};
let (acceptance, created) = production_execution
    .accept_imported_order_in(&mut tx, scope, company_id, order.id, &new)
    .await?;
```

- **Who.** The caller needs both `factory.production-execution.imported-order.accept` and `factory.production-execution.configuration.manage`, plus `factory.inventory.configuration.view` to read the unit, and must be a signed-in person. System accounts and impersonated sessions are refused, whatever they hold; system accounts cannot release or start an imported order either, whether accepted or not. An AI connection is recorded as acting for its user.
- **What is saved.** The person, reason, evidence reference, time, approved remaining quantity and unit, `live_from` and a revision number. `factory_production_order_acceptances` is append-only and audited. `Order::accepted` and `Order::acceptance_revision` show the current state; `get_order_acceptance` (`floor.view`) and the `order.get` agent read return the details.
- **Retries.** The same `acceptance_id` with the same details returns the original decision with `created = false`, even after a withdrawal, which it does not undo. Different details, or another order, are refused.
- **Withdrawal.** `withdraw_order_acceptance_in` takes the `acceptance_id`, the current `expected_revision` and a reason, under the same rights. It works only before release. The order then waits for acceptance again, and a new acceptance needs a new `acceptance_id`.
- **Stale requests.** Accepting and withdrawing each add one to `acceptance_revision` and to the order's `version`. A screen or request that read the order earlier gets `Conflict`.

While an order is accepted, `admit_run` ([`src/order_acceptance.rs`](src/order_acceptance.rs)) checks every new run before posting and again under the order lock. New imported runs are refused, including after the order ends; an identical retry of an earlier import still returns its receipt. A live run must start at or after `live_from`, because earlier work belongs to the other system and may already be in opening stock. The approved remainder is guidance for the floor and for closing the order. It does not limit a run.

An order that was never accepted behaves as before.

Run `order-acceptance` from `fixtures/walkthrough` on a freshly migrated disposable database to check all of this. Set `BILIBI_ACCEPTANCE_SERVE=yes APP_ORIGIN=http://localhost:35599 BIND_ADDR=127.0.0.1:35599` to keep the app running for a browser.

### Upgrade notes for agents

Migration `011-order-acceptance` adds the columns and table; existing orders stay unaccepted. Tenant Owner receives `factory.production-execution.imported-order.accept`. Grant it to the supervisors who may accept, together with the two rights listed above, and never to the account that imports. Code that builds an `Order` value must set `accepted` and `acceptance_revision`.

## Atomic posting

The execution row, Inventory's material effects and any override evidence
commit in **one** `MutationBoundary` transaction, or none does. The module
contributes a private `static PostingAuthority` to
`factory/inventory.posting_authorities` (`completion.rs`) and posts through
Inventory's `_on` production functions, which run on the caller's open
transaction (`record_transform_on` for inputs and outputs, `record_output_on`
for outputs only, `record_production_consumption_on` for inputs only). Inventory
still applies company and idempotency checks and the applicable ordinary or import capability; its
transaction `request_id` is `pe:<request_id>` and carries the run's context
(`operation_execution` = the request ID, `order_or_batch` = the order code,
`work_centre` = the resource code). The company row lock serializes concurrent
retries. Recording wastage reads the resource code inside the authorized
capture write without requiring `factory.product-definition.configuration.view`,
and wastage corrections copy `work_centre` from the root posting they correct.

## Material holds

A Formula input's `material_hold_rule` (`{"hours": n}`), or a Formula or
routing `process_config.material_hold_rules` entry keyed by the input's item ID
(an object or a list of objects), makes each matching actual input name an
Inventory `identity_id`; the longest minimum governs, and a rule without a
positive integer `hours` is `Invalid material hold rule`. The hold runs from
the identity's latest addition (the newest receipt, output or transform that put
stock of it in, at or before the completion; its source transaction if none is
found) to the completion time, so an import addition holds the whole lot again;
a missing identity, a mismatched item or a future source is `Invalid hold
source`.
Consuming early without a `hold_override` is `Material held`.

A `HoldOverrideRequest` is authorized as the Scope's own user in the order's
company with `factory.production-execution.material-hold.override` (otherwise
`Hold override denied`); an impersonated session is refused
(`Override refused under impersonation`). For ordinary completion calls, the
decision runs before the posting transaction, so a refused attempt keeps its
decision log. For `Importer::complete_operation_in`, the decision runs in the
caller's transaction and rolls back with it. Callers cannot name
the recorder. A live override carries only a `reason`; the user is both
approver and recorder, and an agent is recorded as the agent acting for the
user. An import also supplies `evidence`, the historical `occurred_at` (not
after completion) and optionally the historical `approver`; that approver is
source evidence only, and the Scope's user is recorded as `recorded_by_*`. An
already recorded request is not checked again.

## Data

Fourteen tables with tenant and company ownership; product, sales order, resource and Inventory
references are opaque IDs validated through facades or staged domain events (no SQL dependence on
sibling tables, no cross-container reference). PostgreSQL refuses UPDATE, DELETE
and TRUNCATE on executions, overrides, order acceptances and Work in Progress relief entries. Every saved row is audited with
complete old/new data. `factory_production_orders` is declared in `base/grid` and `base/records` (`/factory/orders/{id}`), so shared record panels such as documents and activity attach to any production order without extra tables. `factory.production_order` contributes a `SeedMode::Production`
Workflow flow seed (`factory-production-order-flow-v1`); there is no sample data
seed, domain CSS or JavaScript.
Reviewed agent operations are described below.

## Custom jobs and Work in Progress relief

`factory/production_execution.sales_orders` subscribes to `commerce/sales.order_confirmed`, `commerce/sales.order_status_changed`, `commerce/sales.delivery_delivered` and `commerce/sales.return_received` (versions 1 and 2), staging confirmed customer order lines and delivery/return quantities without adding any Cargo, descriptor or SQL dependency on Commerce. A cancellation that arrives before its order confirmation is kept, so replaying the confirmation later stages the order as cancelled. Delivery and return events hand off to the queue worker `factory/production_execution/wip-relief` under the `factory-production-execution` system principal (`factory.production-execution.configuration.manage`).

Production counts each delivered or received line once per company, document kind, document ID and line number. A new event key for the same final line leaves the first quantity in place and schedules no further relief. Migration 008 preserves earlier duplicate rows and their relief references, excluding those copies from confirmed sales and the next Work in Progress reconciliation. It does not rewrite posted amounts. The next reconciliation of an open, uncancelled line posts any difference.

Physical stock valuation in `factory/inventory` stays 1:1 with on-hand stock. For a custom job (an order without formula/routing revisions; while open, also without a stocked `factory_inventory_finished_yields` link), `ProductionExecution` tracks cumulative relieved Work in Progress in the append-only `factory_production_wip_reliefs` table and records `factory/production_execution.wip_cost_posted` (version 1) inside the same `MutationTransaction`:

- **Idempotency key and subject.** `Event::key` and payload `movement_id` are `wip_relief:<wip_relief_id>`; `Event::subject` is `production_order:<company_id>:<order_id>`.
- **Account roles and sign convention.** `account_role = "work_in_progress"`, `counterpart_role = "cost_of_goods_sold"`. Matching `factory/inventory.cost_posted`, negative `amount` decreases Work in Progress (`debit cost_of_goods_sold`, `credit work_in_progress`) and positive `amount` on a sales return restores Work in Progress (`debit work_in_progress`, `credit cost_of_goods_sold`).
- **Relief date.** A delivery or return takes the date Commerce recorded the event, or the later stock movement date when posted. Only settled lines and the line being settled count. Relief also waits until the job cost date, including later cost adjustments, and the end date for an ended job. Inventory advances a closed date to the first open day in its valuation timezone. The Finance event and relief row share that date and month. Migration `009-sales-event-date` recovers retained publication times and otherwise uses the staging time. Existing relief entries stay unchanged.
- **Proportional relief and exact remainder (Platform ADR 48).** Open custom orders linked to a confirmed sales order line relieve `unabsorbed_wip` proportionally to `delivered_quantity / ordered_quantity` using Core `Places::rest` (and `Places::split` when multiple open orders share one sales line), so the delivery that completes ordered quantity takes the exact currency remainder with zero rounding drift.
- **Complete relief on `end_order`.** Ending a custom order (`order.end`, `end_order`, or `End order` on `/factory/orders/{id}`) relieves 100% of any remaining un-relieved Work in Progress to `cost_of_goods_sold` (`reason = "order_ended"`), covering standalone custom jobs, cancelled customer orders or lines, and jobs closed short of full delivery.
- **Costs that change later.** When a settled or revised cost basis, landed cost, revaluation or month close adds a later entry against a job's Work in Progress, Inventory enqueues the same worker in that transaction, and it relieves the difference (`reason = "cost_adjustment"`) on an ended job, or in proportion on a delivered sales line.
- **Returns recorded in a later run.** An output line with no typed cost, for a material the custom job has already drawn, shares the remaining draw value by native quantity. Earlier returns and other lines in the same run count towards the limit. If the quantity exceeds the remaining draw, correct the quantity or record the missing draw first.
- **Returns follow their draws.** A returned offcut posted without a cost takes its share of what the job had drawn of that material. When the draw's cost is revised (`record_cost_basis`, landed cost, revaluation or month close), Inventory reprices the return with it, so the job carries only what it kept (`inventory/README.md`, "Returns that follow their draws").

Run `job-shop-orders` on a freshly migrated disposable database to exercise the full custom job-shop flow (raw-material receipt, confirmed sales order intake, one-click custom job creation with zero catalogue setup, unrouted offcut-return transform at exact WACD, inline worker time, viewer cost privacy, partial deliveries, sales return reversal, ADR 48 remainder, cancelled-order and short-delivered `end_order` relief, late-cost relief, a later offcut return, returns repriced with a revised draw cost in an open and a closed month, a finished-yield job relieved at end, standalone custom steps and SQL immutability):

```sh
BILIBI_FACTORY_FIXTURE=disposable CARGO_TARGET_DIR="$HOME/.cache/bilibi-platform/target" \
  cargo run --manifest-path fixtures/walkthrough/Cargo.toml --bin job-shop-orders
```

## Shop-floor capture (XP2)

Configuration uses `create_`, `update_`, `get_` and `list_` methods for `wastage_reason`, `labour_role` and `measurement_type` (plural lists). Creates and updates accept JSON attribute objects (`&serde_json::Value`); results are JSON objects, retaining Bilimbi's map-shaped contract. Lists take an optional active filter and sort by code. These reads require `configuration.view`; writes require `configuration.manage` inside the mutation. Codes are trimmed, uppercased and immutable; labels and active status can change. Measurement types carry immutable `value_type` (`string`, `integer`, `decimal`, `boolean`) and optional numeric `unit` label, with mutable minimum, maximum and target. Limits have at most 12 decimal places and absolute values below 10¹². Minimum cannot exceed maximum; target need not be in range.

Capture methods take `(scope, company, target_id, &attrs)` and return JSON objects. Lists take `(scope, company, target_id)` and retain all historical rows with nullable `corrected_by_id`. Quantities and limits are exact decimal strings; timestamps are RFC3339 strings; absent values are JSON null. Tenant/company ownership and retry fingerprints stay private. Recorder and stopper identity come only from Scope. A recorder must belong to the target company; impersonation refuses with `Capture refused under impersonation`. Agents retain their acting-for user. Each capture checks its capability and the company at the start of the owner transaction, and the writable-company lock checks them again inside that write. Grant capture capabilities explicitly: they are not added to `tenant_owner`, matching Bilimbi.

| Method | Target and attrs | Capability suffix |
| --- | --- | --- |
| `record_wastage` | Run; request/reason/item/location/quantity/observation, optional identity/note/occurred_at | `wastage.record` |
| `correct_wastage` | Previous capture, request, correction reason, absolute nonnegative quantity, `extended_cost` when quantity changes, optional reason_id/note | `wastage.correct` |
| `clock_in` | Order; request/role, optional worker/run/note; server time only | `floor.view` and `labour.record` (own), `labour.manage` (others) |
| `clock_out` | Entry; no attrs or retry key; server time and stopper | Same ownership rule |
| `record_labour` | Order; request/role/worker/run/note plus past started_at/stopped_at, stop strictly after start | `labour.record` (own), `labour.manage` (others) |
| `correct_labour` | Previous entry; request/correction_reason, optional role/run/note/start/stop; omitted retains, null stop reopens | `labour.manage` |
| `record_measurement` | Run; request/measurement_type_id/value, optional output identity/note/measured_at | `measurement.record` |
| `correct_measurement` | Previous measurement; request/correction_reason/value, optional note | `measurement.correct` |

`factory.production_execution.wastage.report` totals wastage across a company's runs for a half-open `[from, to)` range, optionally one reason, grouped by reason, item and native unit; only the latest row of each correction chain counts. Wastage records accept an `occurred_at` (a date-time with offset, not before the run's start and not in the future); omit it for now.

The shop-floor and configuration pages submit the same reviewed operations as AI Connect. The operations call the owner on the plan transaction. See the registered `factory.production_execution.capture` guide and schemas for inputs and worker-specific rules ([`src/capture_agent.rs`](src/capture_agent.rs)). The AI Connect capture lists show current entries. Full capture and configuration write results require `floor.view` and `configuration.view`, respectively.

The capability prefix is `factory.production-execution.`. Facade attributes use Bilimbi's names (`request_id`, `reason_id`, `item_id`, `location_id`, `quantity`, `observation`, `identity_id`, `role_id`, `worker_user_id`, `execution_id`, `note`, `correction_reason`, `started_at`, `stopped_at`, `occurred_at`, `measured_at`). The facade defaults labour to the signed-in user. The shared operations use separate contracts for yourself (omitting `worker_user_id`) and other workers, and a finished interval for yourself also requires `labour.manage`. Worker assignments use Core User's company-accounts read on the mutation connection. Current intervals can touch but cannot overlap across any orders. The writable-company lock serializes capture writers, preventing concurrent open clocks and branched corrections. `list_labour` and `labour_summary` target the order. `labour_summary_of` computes the same summary from rows already read by `list_labour`, so a page does not list the order twice. The summary excludes superseded rows and totals closed seconds by worker and nullable run, with open entries separate.

The shop floor groups repeated draws by material, identity, location and side. Selecting a source supplies its location unless the operator chooses another. Optional `source_entry_id` on `wastage.record` identifies the original stock entry for yield, even if the same material was both input and output. Earlier captures use their location to distinguish sides when possible. Wastage must name a stock item/identity in the run and uses its native unit. Its row and Inventory production consumption commit together. Capture corrections point to their immediate predecessor; Inventory corrections post `previous − replacement` against the root consumption at the original occurrence time. If that time falls in a closed Inventory period, the quantity correction is refused. Enter the nonnegative total cost for the quantity change in `extended_cost`, including when setting the replacement quantity to zero to void the wastage. An unchanged quantity appends evidence without a posting. Inventory retry keys use `pe-wastage:`, distinct from XP1's unrestricted `pe:` namespace. Event times are no earlier than run start and no later than now, not bounded by completion.

Measurements use Inventory's property-value validator and snapshot unit/limits/target. Values below minimum or above maximum flag out of range; endpoints are valid. Nonnumeric types or no bounds give null (target alone never flags). Corrections preserve original snapshots, including after deactivation. Non-null identity must name a positive stock output of the run.

Every request ID is company-local within its capture table, nonblank and at most 240 bytes. SHA-256 fingerprints cover action, target and the normalized command, including resolved correction defaults, excluding generated times and recorder identity. An identical retry returns the original capture even if the reason, role, or measurement type has since been deactivated. The owner still checks live authorization and worker eligibility where applicable, and rejects conflicting content. A direct facade retry rolls back the no-write transaction. A shared plan leaves the transaction to the Platform, which may log another action without creating another capture. Corrections have one successor and may themselves be corrected, always with a reason. PostgreSQL refuses UPDATE/DELETE/TRUNCATE of wastage and measurements; labour permits only a one-time close. Every saved row returns a complete audit `Change`.

## Traces and yield

`trace_backward` and `trace_forward` enrich Inventory genealogy with runs, order revisions, resource, times and source. `ProductionExecution::trace_backward_on` uses the caller's connection for the full trace and retains the ordinary view gates. Forward traces include draws of every visited identity, retaining consumption-only runs. `get_run_yield` returns exact native-unit input/product/trim/waste/wastage/variance totals and correction posting IDs. Wastage adjusts the original material side and increases recorded waste; waste includes wastage. Arithmetic stays in PostgreSQL over Inventory facade results, never sibling SQL or Decimal native totals. `get_unit_yield` returns whole-run balances plus identity-specific input/output, without counting the recorded waste a second time as output. Cross-unit agreement passes through Inventory's recorded-conversion balance. No yield percentage is invented.

## Runtime proof

Run the mounted Platform `scripts/domain-ci.sh` on an empty PostgreSQL 18
database, then on a separate freshly migrated disposable database the
container walkthrough's `production-execution` binary (root README). It drives
the registered facades as real sessions: orders and refusals, live and import
completion in all three posting shapes, idempotent and concurrent retries,
atomic rollback when Inventory or the execution record fails, hold rules and
overrides (denied, impersonated, live and imported), capability and tenant
isolation, SQL immutability and audit records.

Then run `shop-floor` on that same disposable database:

```sh
BILIBI_FACTORY_FIXTURE=disposable CARGO_TARGET_DIR="$HOME/bilibi/target" \
  cargo run --manifest-path fixtures/walkthrough/Cargo.toml --bin shop-floor
```

The XP2 executable checks code normalization/immutability/deactivation, wastage delta chains and stock/yield, atomic rollback after posting, range snapshots and output identity validation, own/supervisor clocks and corrections, cross-order overlap/adjacency/reopening, inactive worker refusal, concurrent retries, impersonation/company/tenant refusals, SQL immutability and audit counts. It installs no product data or routes.


## Shop floor

`/factory/floor` (Production → Shop floor) requires `factory.production-execution.floor.view`. The order picker searches code, description, demand ref and sales order number, and pages every match at 25, 50 or 100. Pick an order, then a run; the `order` and `run` query parameters restore the selection, and the search stays in the query. XP3 renders native-unit run yield, wastage and output measurements with their correction chains and range flags. Draft request IDs survive validation refusals and duplicate submissions. Labour is available on the selected order before or after selecting a run: clock in/out, closed-time totals per run, supervisor worker selection, finished entries and correction chains. See [capture and its grants](#shop-floor-capture-xp2) for write access.

Record execution shows the traveller target, output already recorded across all runs in that unit (net of signed corrections and output wastage) and the outstanding quantity, or the recorded run count when no target is set. A run can exceed the balance. Choose the work location once when several locations are available, then change individual lines as needed. Enter the actual start and completion times and the quantities observed. A stock refusal points to the input and shows the requested, available and missing quantities for that stock pool.

For each operation material and side, the completion form leaves the quantity blank and shows the native-unit total of repeated formula lines for one batch as a hint (omitting the hint when a group contains a non-native unit). Different output roles stay on separate rows. The order target does not scale a single run.

Timestamps use Base Datetime's display policy and shared timestamp component. `src/web/time.rs` is the private company-time entry contract: company/local display reads entered wall time in the company zone; UTC display reads UTC. A daylight-saving gap is refused and a fold picks the earlier instant. An unchanged minute input keeps the original seconds and subsecond precision.

The selected order's **Print traveller** action opens a private PDF. The sheet shows the order reference, the item (product code and name, or a custom job's description), the formula and routing versions when the order has them, its operation or custom step codes in sequence, and any demand reference. The reviewed order creation operation also accepts an optional `work_plan` with an exact `target_quantity` and active `target_unit_id` together, `due_on` as a calendar date, and `instructions` keyed by operation code. A custom job instead takes `steps` (up to 200, each a unique `code` with optional `instructions`) and may name its unit as `target_unit_code` in place of `target_unit_id`. It freezes the unit code and each instruction when it saves the order. Editing a product routing does not change existing orders or their travellers. An order saved before travellers existed gets one during the upgrade, from its own routing version and the company name at that time, with no quantity, unit, due date or instructions. When the server has no PDF engine, or the engine takes too long, the action answers with the Platform's plain reason and what an administrator changes (`bilibi_artifacts::Error::into_print_error`), not an internal error.

For an accepted order, the traveller shows the quantity and unit approved at acceptance (with grouped digits) and when new work can start (formatted through Base Datetime's display policy in the company date and time zone, or UTC when the viewer chose UTC) in place of the original target, matching the order page. Orders without an acceptance print unchanged, and reprints keep the approved figure shown on the order.

English and Bahasa Melayu layouts ship with the module. Layout revisions use Base Templates and render offline through Base Artifacts. The PDF uses the selected company's language and the floor's existing viewing permission. If an override exceeds the HTML render limit for an order, the PDF uses the packaged layout for that language.

For the focused PDF proof, set `FACTORY_TRAVELLER_PROOF_DIR` to a private output directory and `FACTORY_TRAVELLER_CHROMIUM` to the Chromium executable when running `production-execution` on a disposable database. With Poppler's `pdftotext` and `pdfinfo` on PATH, it checks the ordered steps and long instructions, compares the English A4 original and reprint after publishing a renamed routing, and checks the Bahasa Melayu Letter copy. A different tenant is refused.

### Page proof

On a disposable migrated database, run the existing `production-execution` and `shop-floor` walkthrough binaries, then `floor-pages` from `fixtures/walkthrough` with the same `BILIBI_FACTORY_FIXTURE=disposable`, `DATABASE_URL`, and Platform `CARGO_TARGET_DIR`. It drives the registered PageService and real facade mutations (selection, range flags, both corrections, retry, stale permission and archived company refusals), plus the same company-time source. `BILIBI_FLOOR_SERVE=yes APP_ORIGIN=http://localhost:35593 BIND_ADDR=127.0.0.1:35593` keeps the composed app running for browser proof after the checks. No fixture data is a product seed.


### Configuration pages

`/factory/wastage-reasons`, `/factory/labour-roles` and `/factory/measurement-types` sit under Factory administration and require `configuration.view`. The pages use a shared list and editor with create, edit, activate and deactivate actions. See [capture and its grants](#shop-floor-capture-xp2) for the shared write operations. New limits affect new measurements only. Form submits are named `save_entry` because the Platform reserves `save` for Company edits.

Measurement type limits use normalized decimal text in the list and editor, matching Bilimbi's `limit/1`. Formatting uses the exact stored text through `src/web/shared.rs`.

Run `labour-pages` after `floor-pages` on the same disposable database for XP4. It exercises the registered page adapter with real sessions: all three configuration create/edit/activation flows, immutable-field forgery, restricted/stale grants, own and supervisor clocks, retry, finished intervals in company time, corrections and recomputed totals, malformed time and archived company refusals. Set `BILIBI_FLOOR_SERVE=yes APP_ORIGIN=http://localhost:35594 BIND_ADDR=127.0.0.1:35594` to keep that app running for browser proof.

## Line faults

A line fault is one record of a resource that stopped. A person reports it at
`/factory/faults` (or **Report fault** on the Shop floor); a connected sensor
reports it over a webhook. Both make the same record, and the resource's
technician is alerted in Bilibi: a notification and a to-do until it is marked
fixed. With no technician set, or one who has left or lost the role, the people
who hold `factory.production-execution.configuration.manage` across the tenant
and work in that company are alerted instead.

Reading needs `floor.view`. Reporting, fixing, reopening and assigning need
`factory.production-execution.fault.record`, which the Production job has.
Connecting or switching a sensor and setting a resource's technician need
`configuration.manage`. A technician must be an active staff account that can
open the shop floor and record faults in that company. Assigning a fault for a resource that has
no technician also keeps that person for the resource's next fault, when the
person assigning holds `configuration.manage`.

The Home panel **Open faults** lists what is stopped now.

### Sensors

**Faults → Sensors → Connect sensor** gives an address and a key, shown once.
Sensors send to the tenant's public site (**Administration → Public site**), which
has to be on.

```sh
curl -X POST https://<public site>/webhooks/factory-line-fault \
  -H 'Authorization: Bearer <key>' \
  -H 'Content-Type: application/json' \
  -d '{"resource":"L6","state":"fault","message":"Jammed","id":"e-1"}'
```

Only `resource` (a resource code) is required. `state` is `fault` (default) or
`clear`; `message` is what is wrong; `id` makes a repeat of the same event do
nothing. A signal for a resource that already has an open fault adds nothing and
alerts nobody again. `clear` closes only faults a sensor opened, never one a
person reported. A code no resource has still opens a fault, so nothing is lost.

Every delivery with a live key is kept and listed under **Signals received**,
including one that could not be read. `202` means recorded; `403` means the key
is off or unknown, or the body was not understood; `503` means send it again.
Signals are not pruned.

### Operations

`factory.production_execution.fault.list|get|report|fix|reopen|assign`,
`fault_technician.list|set`, `fault_sensor.list|create|update` and
`fault_signal.list` run the same facade methods as the pages. The guide is
`factory.production_execution.faults`.

## Reviewed production operations (H6)

H6 adds headless order creation, lifecycle transitions, live completion and hold-override reads through the Platform agent registry and reviewed safe-write plans (shared with the Production Orders UI via `PageContracts`). It retains the facade's existing capability checks and private Inventory posting authority. Prerequisites that need generated IDs (a new order or output identity) must be committed in a separate plan before referring to them. Plans commit atomically but preview each operation against committed data, not earlier speculative operations.

| Operation under `factory.production_execution.` | Access |
| --- | --- |
| `order.list` (optional `status`, `kind`, `search`, `limit`, `offset`), `order.get`, `sales_order.list` (optional `sales_order_id`, `search`, `open_only`, `limit`) | `floor.view` (`order.get` adds `material_costs` and `wip_reliefs` when the caller also holds `factory.inventory.valuation.view`) |
| `execution.list`, `execution.list_in_range`, `execution.get`, `hold_override.list` | `floor.view` |
| `order.create`, `order.release`, `order.start`, `order.end` | Reviewed safe write with `configuration.manage` and the facade's sibling grants |
| `operation.complete` | Reviewed safe write with `operation.complete` and the live completion grants above |

The searchable guide `factory.production_execution` documents inputs and workflow. Both HTTP (`/api/v1/operations`, `/api/v1/plans`, `/api/v1/plans/commit`) and MCP expose the same registry; every operation serves every door (`channels: every`) and lists no step-up, as Bilimbi has none. Direct writes are refused. Every input includes `company_id`; reads take `order_id` or `execution_id` as applicable and lists accept an optional `limit` bounded by the facade. Quantities are exact decimal strings, timestamps are RFC3339 with offsets. Pre-1970 completion/override timestamps are refused because the existing retry fingerprint cannot serialize them.

`order.get` returns the same `work_plan` as `order.create`. It contains the issuer, quantity, unit, due date (`due_on`) and ordered `operations` with each step’s sequence, code and instructions. These come from the saved order even after a new routing is published.

`order.create` takes the `NewOrder` fields above. Commit it before using the returned ID in a transition or completion plan. `order.release`, `order.start` and `order.end` take `company_id`, `order_id` and an optional `version` optimistic-concurrency fence; their previews mask the newly assigned stage timestamp to `"assigned when recorded"`. `operation.complete` takes the order, operation, resource, start and finish times, material lines, evidence, optional variance and request ID. For an early draw, give only `hold_override.reason`. Bilibi records a live completion under the signed-in user and sets the hold approval from the authenticated caller and recording time. Loaders use the [Importer facade](#imports) for historical completions. Line quantities are in each item's native unit. Input lines may cite an `identity_id`; output lines may create an identity (`kind`, `code`); previews use symbolic identities, never predicted IDs, and commits return resolved IDs in signed posting entries. Record the order/identity in an earlier plan before citing its generated ID.

Review executes the same owner validation/posting path in a rolled-back `MutationBoundary`; it leaves no business rows or mutation audits, although PostgreSQL sequences may have gaps. Import and override preflight authorization decisions remain durable on refusal. Commit repeats all validations under the writable-company lock, retains request-id replay semantics, and derives recorder/authority only from Scope/the private contributed static. Import and override grants are rechecked, not inferred from operator or historical approver fields. An identical recorded retry does not reauthorize historical holds; import still requires its grant. Platform authorization has no transaction-wide grant-revocation fence: this does not promise revocation cannot race the final check.

Run the H6 proof on a **freshly migrated separate disposable database**:

```sh
DATABASE_URL=postgres://bilibi:bilibi@127.0.0.1:5438/<disposable-db> \
  BILIBI_FACTORY_FIXTURE=disposable CARGO_TARGET_DIR="$HOME/bilibi/target" \
  cargo run --manifest-path fixtures/walkthrough/Cargo.toml --bin production-operations
```

To exercise HTTP/MCP too, start `bilibi-web run` against that same database and set `BILIBI_FACTORY_API` to its local address when running the proof. The executable installs only disposable fixture accounts, creates actual units/materials/definitions/stock, reviews and commits production operations, and checks generated-identity evidence, hold override denial logs and revocation, replay/conflict, tenant isolation, malformed inputs, single-use plans, and whole-plan rollback after a later overdraw. The optional edge checks obtain a real device-grant token, create/complete through HTTP and consume through MCP with an authenticated agent recorder; tokens and plan codes are never printed. It adds no production routes, accounts or data.

## Production Orders UI

`/factory/orders` (Production → Production orders) and `/factory/orders/{id}` deliver the full Production Order lifecycle UI (`Create`, `Release`, `Start`, `Record execution`, `End/Close`), a `Confirmed sales orders` tab (`?tab=sales_orders`) with one-click order creation, a `Production orders` embed on `commerce/sales.order`, live `Material cost` and custom-job Work in Progress relief figures (visible with `factory.inventory.valuation.view`), inline worker `Time` capture (`Clock in`, `Clock out`, `Record time`), and `Status history` (`History` timeline via `order_history`) using Platform `base/ui` components only (`PageVariant::List`/`Detail`, `Tabs`, `FilterToolbar`, `FlexTable`, `History`, `Pagination`, `RecordPicker`, `RecordLink`, `Combobox`, `Modal`, `ConfirmDialog`, `Facts`, `StatStrip`, `Fold`, `ErrorSummary`, `BackLink`). Create order supports both `Custom job` and `From product definition` modes, searches defined products and units, and keeps the selected value when it is outside the current page. The `Confirmed sales orders` tab and recorded executions page in SQL and show the full count. When more than one company is reachable and none is current, the sales tab asks you to switch to one company. In Create order, the sales-order-line picker and the selected product's formula and routing revisions stay on the latest 500. An imported order still at Created shows Imported and does not offer Release. Once accepted it shows Created, offers Release, and the summary lists the approved remaining quantity, the time new work counts from, and who accepted it and why. Every lifecycle, execution and time write calls the shared operation contract through `PageContracts`, declared in `PAGE_WRITES`.

`/factory/orders/{id}` also mounts any registered `EMBEDS` contribution with `EmbedContext::Record { kind: "factory/production_order" | "factory_production_orders" }` (or wildcard `kind: "*"` on generic record slots `record.documents` and `record.activities`) admitted for the viewer (`Access`: capabilities, operator, or owner), including Platform record panels such as documents and activity. Contributions with `slot: "record.production_order.actions"` mount inside the page header actions via `LivePanelAnchor`, and all other slots mount in `LivePanelStack` at the bottom of the page. Each embed receives `id`, `order_id`, `company_id`, `panel` (the root DOM element ID), `kind` and `kinds` (`"factory_production_orders"`) in `request.path`.

Run `lifecycle-and-editor` from `fixtures/walkthrough` on a freshly migrated disposable database to verify the guided Formula & Routing editor, BOM properties, full Production Order lifecycle transitions, live operation execution posting, closed-order refusal, and full AI parity; set `BILIBI_LIFECYCLE_SERVE=yes` to keep the composed app running for interactive browser verification.


## Upgrade notes for agents

Line faults add migration `factory-production-execution-012-faults` (new tables
only) and the capability `factory.production-execution.fault.record`, which the
Production job and Tenant Owner now hold. Production Execution now depends on
`base/dashboard`, `base/integration`, `base/notifications` and `base/public`;
a composition that selects modules must include them. To let a sensor report,
turn on the public site, then connect the sensor under Faults → Sensors.

`factory.production_execution.operation.complete` takes what the Record operation execution screen takes, and refuses any other key by name. Remove these from requests: `source`, `operator_type`, `operator_id`; `hold_override.evidence`, `occurred_at` and `approver`; line `unit_id`, `conversion_version` and `evidence`; output `identity_id` and `identity.dimensions`; and `variance.units`. Give quantities in each item's native unit and use `variance.shared`. Loaders and the Rust facade are unchanged.

Only import corrections can add stock to an existing output lot or unit through `complete_operation(..., Source::Import, ...)`. Both transform completions (inputs and outputs) and output-only completions accept an output `StockLine` with `identity_id: Some(existing_id)` and `identity: None`. A live completion citing an existing output identity is refused with `Invalid identity`. New identities still use `identity: Some(NewIdentity { ... })` without `identity_id`. The selected operation must allow the item's output, and the identity must belong to that item and company. All lines of an identified transform must identify their stock.

For example, if a lot already holds 10 and a correction adds 2, submit an output quantity of `2` citing that lot's ID. The lot then holds 12. This is an **addition**, not an absolute replacement quantity. The original execution and the identity's original source, dimensions and code remain unchanged. A material hold on a later draw ages from the lot's latest addition at or before that draw's completion, not from its first posting, so an addition inside the hold window holds the whole lot (`Material held`, or a `material-hold.override`) again. Each addition has its own execution, posting, evidence and audit records; transform genealogy includes its inputs. Import and sibling write permissions, stock availability and the atomic execution/posting boundary still apply.

Extension owners can replace an existing-lot refusal such as an `output_lot_exists` check with this flow in their own repository:

1. Upgrade the mounted Factory checkout to a release containing this change. No migration or Platform pin change is required.
2. Resolve the previously posted output identity through your recorded Factory posting or the Inventory facade. Send its `identity_id` instead of requesting another identity with the same code.
3. Submit only the additional production facts, including their actual inputs and any required variance evidence. Use a new company-unique completion `request_id` for each approved correction and preserve that exact request for retries.
4. Reconcile the returned posting and stock through Inventory and keep the correction's execution link. Replaying the same request returns that execution without posting twice; changing the facts under that ID refuses.

Do not resubmit an absolute replacement's full quantities as an addition. Reductions and reversals remain Factory-owner work through Inventory's existing signed `record_production_correction`/`record_production_correction_on` seam, with a private registered posting authority, the original transaction ID, a reason and the [cost of each correction line](../inventory/README.md#inventory-valuation-and-monthly-closing). An Extension cannot obtain that authority; registrations outside Factory are refused. `complete_operation` continues to require positive line quantities; this change does not introduce a replacement-completion API. Such an Extension is unchanged here and must retain its refusal until its own correction workflow implements the appropriate adjustments.

The `production-execution` walkthrough now exercises additions through both completion shapes, concurrent retries, trace links, immutable identities, duplicate-code and mismatched-identity refusals, live reuse refusal, hold age measured from a lot's latest addition, stock limits, import authorization, audit capture and rollback when the execution insert fails after posting.

### Pre-upgrade production events held in Finance

Earlier versions sent the numeric resource ID as `work_centre` (`cost_center` in accounting events). Because Inventory transactions and staged Finance accounting event payloads are immutable, there is no translation layer; new completions and wastage records send the resource code, and wastage corrections copy the root posting's `work_centre`. To release already-held events from before the upgrade, create an active `cost_center` analytical dimension value in Finance whose code matches the held numeric resource ID (for example `"1"`), run inventory posting (`Post inventory journals` or the scheduled sweep) so those events post. Keep that value active: wastage corrections and later cost events (period adjustment, cost basis, revaluation, landed cost) on pre-upgrade transactions still send the number, and are held again if it is deactivated.

### Execution range read

`list_executions_in_range` and `factory.production_execution.execution.list_in_range` return company-scoped completed executions in the half-open `[from, to)` range of `completed_at` instants. Supply UTC bounds for the desired local dates. Pages are ordered by completion time and execution ID, default to 100 records and accept at most 500; pass `next_cursor` unchanged with the same company and bounds until it is null. Executions are completed records and have no status filter. Reads require `floor.view`.
