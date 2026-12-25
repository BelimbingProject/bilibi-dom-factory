# ADR 01: Custom job-shop orders share Production orders and relieve WIP by event

**Document Type:** Architecture Decision Record
**Status:** Accepted; implemented
**Agents:** antigravity
**Scope:** Custom make-to-order jobs on `factory_production_orders`, confirmed sales order staging, material cost visibility, and Work in Progress relief (`factory/production_execution.wip_cost_posted` v1)
**Last Updated:** 2026-12-25

## Context

A custom job shop — such as a five-person gear maker cutting twelve bevel gears to a customer drawing, a bespoke joinery workshop, or a pump repair shop — makes one-off work that will not repeat under the same specification.

In Commerce, Supply Chain and Finance Receivables, a person can already quote, confirm, pick, pack, deliver and invoice a customer order line with no product in the catalogue (`product_id = null`, carrying a plain description, quantity, unit and price). Manufacturing stopped at that point for two reasons:

1. `factory/production_execution` required every production order to name a permanent Core product, a finished-good Inventory material, a published formula revision and a published routing revision, and refused any floor step, machine or raw-material draw outside those revisions.
2. In `factory/inventory`, `factory_inventory_cost_entries` holds a 1:1 invariant with physical on-hand stock value: the sum of cost entries (and of `factory/inventory.cost_posted` / `cost_reversed` events) for a material equals the weighted-average stock value on hand for that material. Drawing raw bar onto a custom job moves value from `raw_material` into `work_in_progress`, yet `factory/inventory.delivery_issues` deducts stock only for products with a `factory_inventory_finished_yields` row. Without a second relief path, custom-job material cost remained stranded in Work in Progress after delivery or cancellation.

## Decision

1. **One door on `factory_production_orders`:** Custom jobs and repetitive defined runs share one table (`factory_production_orders`), one menu item (**Production → Production orders**), one list (`/factory/orders`), one detail page (`/factory/orders/{id}`), and one set of contracts (`factory.production_execution.order.*`). On `factory_production_orders`, `product_id`, `formula_version` and `routing_version` are nullable. An order either names published formula and routing revisions (defined mode, keeping every revision and routing check unchanged) or omits both revisions and carries a plain `description` (custom mode, optionally linked to a confirmed sales order line). On unrouted executions (`factory_operation_executions`), `resource_id` is optional so a workshop can record bench or hand work without setting up resource types first, while any active company resource is validated when chosen, and any active company material may be consumed or returned as an offcut.
2. **Cross-Domain links through Base Events, Record References and Embeds only:** `factory/production_execution` adds no Cargo, module-descriptor or SQL dependency on Commerce or Finance. Confirmed sales order lines, cancellations, deliveries and returns arrive through `base/events` (`commerce/sales.order_confirmed`, `commerce/sales.order_status_changed`, `commerce/sales.delivery_delivered`, `commerce/sales.return_received`, all version 1) into private staging tables in `factory/production_execution`. People can open a job from the Sales Order record page (`EMBEDS` panel on `commerce/sales.order`), from the **Confirmed sales orders** tab or modal on `/factory/orders`, or through `factory.production_execution.order.create`. Registering `factory_production_orders` in `base/grid` and `base/records` and admitting wildcard `kind: "*"` record embeds on `/factory/orders/{id}` lets staff attach customer drawings (`core/document`) and job notes (`core/activity`) straight to the order. Worker time (`clock_in`, `clock_out`, `record_labour`) is recorded in hours and minutes directly on `/factory/orders/{id}` as well as `/factory/floor`.
3. **Material cost read in Inventory; custom-job WIP relief in Production Execution:** `factory/inventory` keeps `factory_inventory_cost_entries` strictly 1:1 with physical stock on hand and exposes a sibling read (`order_cost_summary_on`) returning exact PostgreSQL-summed `material_cost` and `unabsorbed_wip` per currency, rounded through `StockMoney` to currency decimal places. Viewers with `factory.inventory.configuration.view` see the material cost so far on `/factory/orders/{id}` and in `order.get`. `factory/production_execution` owns custom-job WIP relief in an append-only ledger (`factory_production_wip_reliefs`) and publishes `factory/production_execution.wip_cost_posted` version 1 (`account_role = "work_in_progress"`, `counterpart_role = "cost_of_goods_sold"`) for custom jobs whose sales line does not deduct a stocked finished yield:
   - While at least one custom order on the sales line is still open and the sales order is not cancelled, partial deliveries relieve WIP proportionally in currency units (`round_money(W * min(Q_del, Q_ord) / Q_ord)`), and the delivery that completes ordered quantity takes the exact remainder (`W - already_relieved`).
   - When a custom job transitions to `Ended` (`order.end`) — whether standalone, linked to a cancelled sales order or line, or ended short of full delivery — 100% of any remaining un-relieved WIP on that order relieves immediately to `cost_of_goods_sold` in the same transaction, emitting `factory/production_execution.wip_cost_posted` version 1 so no custom job can strand WIP.

## Rejected alternatives

- **Auto-creating a hidden `core/product`, finished-good Inventory material, 1-line formula and 1-step routing per custom job:** Violates Platform ADR 22 (which reserves Core Product for reusable shared catalogue identity and explicitly permits product-less transaction lines), pollutes product pickers, stock tables, valuation views and monthly closings with thousands of dead one-off SKUs, and still breaks the moment a machinist draws a second bar or adds an unplanned rework step on the floor.
- **Adding a separate "Custom jobs" module, menu item and pages alongside Production orders:** Violates `DESIGN.md` ("One thing one door, one door many keys"). A workshop running both repeat spares and one-off jobs would have to check two lists, two floor screens and two sets of AI operations for the same work.
- **Writing custom-job delivery relief into `factory_inventory_cost_entries` against the raw material:** Corrupts the 1:1 physical stock valuation invariant in `factory/inventory`, making the ledger sum disagree with the remaining raw bar still sitting on the rack.
- **Capitalising worker hours into WIP money in this slice:** Needs hourly cost rates on labour roles and a new `labour_applied` counterpart role in `finance/ledger` (`DR Work in Progress / CR Direct Labour Applied`); keeping PR 1 to hours and minutes lets shops log time on jobs today without half-baked accounting rules.

## Consequences

- A custom job shop can open a production order in one click from a confirmed customer order line (or standalone with a description), attach drawings and notes, draw raw materials, return offcut remnants, log worker hours, see material cost so far on the order page, print a traveller sheet with the job description, and close the job with zero catalogue setup.
- Physical stock quantities and weighted-average stock values in `factory/inventory` remain untouched and exact; custom-job WIP relieves to `cost_of_goods_sold` proportionally across deliveries, takes the exact remainder on final delivery, and clears to zero when a cancelled, short-delivered or standalone job ends.
- `bilibi-dom-factory` and `bilibi-dom-finance` continue to deploy and boot in any order (Platform ADR 46): until `finance/ledger` subscribes to `factory/production_execution.wip_cost_posted` version 1 in a companion change, recorded WIP relief events sit durably in `base_events` ready for replay.

## Revisit when

- Labour role hourly cost rates and `labour_applied` general-ledger mappings are added so recorded job hours also capitalise into and relieve from Work in Progress.
- Custom jobs need mixed-unit transform cost splitting (for example automatic weight-based split between finished pieces and bar offcuts) or non-stock subcontracting purchase orders absorbed into job WIP.
