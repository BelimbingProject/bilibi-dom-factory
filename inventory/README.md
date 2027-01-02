# factory/inventory

Factory Inventory (`bilibi-factory-inventory`), ported from Bilimbi's
`Bilimbi.Factory.Inventory`. It holds the module's descriptor, vocabulary,
menu and settings (slice X0), and behind one facade the units, stock
locations and item settings (X0) and the item catalog: the item master,
material types with property definitions, materials with a fixed native unit
and immutable conversion versions (XI1), the Material Transaction ledger
(XI2), lot and unit genealogy with transforms, balances and the
production posting authority (XI3), Weighted Average Date (WACD)
inventory valuation with append-only monthly period closings, and durable
versioned accounting events (`factory/inventory.cost_posted`,
`factory/inventory.cost_reversed`). The pages are XI4, Stock and Lots, and
Valuation and Period Closings (below).

## Owner contract

The facade is `Inventory`, resolved as the service `factory/inventory.inventory`
(`bilibi_factory_inventory::SERVICE`). Every operation takes the sealed `Scope`
and a company ID; the company must be live and inside the scope's tenant.

| Operation | Needs | Notes |
| --- | --- | --- |
| `item_settings`, `item_setting_overrides`, `item_settings_and_overrides` | `factory.inventory.configuration.view` | effective settings (company, then tenant), the company's own overrides, and both derived together from one resolved value per setting |
| `configure_item_settings` | `…configuration.manage` | statuses and default currency as one write; `None` removes an override |
| `list_units`, `list_units_by_ids`, `search_unit_choices`, `get_unit` | `…configuration.view` | ordered by code; limit 100 by default, 500 at most. `search_unit_choices` matches active units by code or name and keeps every selected id |
| `create_unit`, `rename_unit`, `retire_unit` | `…catalog.manage` | a code is unique per company and stable; a retired unit takes no rename or second retirement |
| `list_locations`, `get_location` | `…configuration.view` | ordered by code |
| `create_location` | `…configuration.manage` | the code is trimmed and upper-cased; optional default `cost_center` (trimmed, 1–64 characters) |
| `list_items`, `list_items_by_ids`, `search_item_choices` | `commerce.inventory.item.list` | ordered by SKU, optionally of one status, or by item IDs. `search_item_choices` matches SKU or title and keeps every selected id |
| `get_item`, `get_item_by_sku`, `view_items_by_ids` | `commerce.inventory.item.view` | a SKU is looked up trimmed and upper-cased; `view_items_by_ids` reads a batch under the same gate |
| `create_item` | `commerce.inventory.item.create` | Belimbing's create rules and the company's item settings (below) |
| `list_material_types`, `get_material_type` | `…configuration.view` | ordered by code |
| `create_material_type`, `update_material_type`, `retire_material_type` | `…catalog.manage` | code upper-cased and unique per company; optional default `inventory_role`; definitions fixed once a material uses the type |
| `list_materials`, `list_materials_page_in`, `list_materials_by_ids`, `get_material` | `…configuration.view` | by item; listed by SKU, or by item IDs. The page method searches SKU or name and returns the count of every match. `list_materials` stays capped at 500 |
| `register_material` | `…catalog.manage` | an existing item, once, in an active native unit, with an optional active type and its values |
| `create_material` | `…catalog.manage` and `commerce.inventory.item.create` | the item and its material in one write |
| `update_material` | `…catalog.manage` and `commerce.inventory.item.update` | the item's title, description, status, notes and currency (locked once transactions exist), and the values for its type, replaced whole |
| `set_material_lot_tracked` | `…catalog.manage` | toggles whether incoming purchase receipts require a lot identity for the material |
| `set_material_inventory_role` | `…catalog.manage` | sets or clears a material's per-material inventory asset account role override (`raw_material`, `work_in_progress`, `finished_goods`) |
| `retire_material` | `…catalog.manage` | keeps its history readable |
| `define_conversion` | `…catalog.manage` | the next version of one unit's factor to the native unit |
| `list_conversions`, `get_conversion` | `…configuration.view` | every version by unit code then version; the current one, or a named version |
| `record_receipt`, `record_transfer`, `record_consumption`, `record_correction` | `…stock.post for movements, …configuration.manage for corrections, …valuation.manage for typed costs` | append-only, audited, idempotent postings; actors come from `Scope` |
| `record_output`, `record_transform`, `record_production_consumption`, `record_production_correction` | `…production.post for movements, …configuration.manage for corrections, …valuation.manage for typed costs` and a registered `PostingAuthority` | the four production postings (see "Posting authority") |
| `get_transaction`, `list_transactions`, `list_transactions_page_in`, `get_stock_position` | `…configuration.view` | transaction entries and current stock; lists newest ID first, optionally by item and movement kind (`count` is a counted correction), default 100 / maximum 500. The page method searches id, evidence, SKU or name and returns the count of every match |
| `list_stock_movements` | `…configuration.view` | stock entries effective before an instant, oldest first, paged after an entry id (default 100 / maximum 500); for a caller that replays the whole ledger, which `list_transactions` cannot serve |
| `list_corrections`, `get_transaction_balance` | `…configuration.view` | corrections of a transaction (and of those), and its balance net of them |
| `get_identity`, `get_identity_positions`, `trace_backward`, `trace_forward`, `list_identity_draws`, `list_identities`, `list_identities_by_ids`, `list_identities_page_in` | `…configuration.view` | lot and unit genealogy; the list carries on-hand quantity and `available` or `depleted` from stock positions. The page method searches code, SKU, name or location and returns the count of every match. `list_identities` stays capped |
| `list_material_valuations`, `get_material_valuation`, `list_cost_entries` | `…valuation.view` | company-wide Weighted Average Date (WACD) stock valuation, per-location breakdown and append-only cost ledger entries (also `_on` connection variants) |
| `order_cost_summary` | `…valuation.view` | per-currency material cost drawn onto an order or batch and net Work in Progress not absorbed into a finished-goods stock item (also `_on` and authority-sealed variants) |
| `record_cost_basis` | `…valuation.manage` and `…valuation.view` | append-only inflow cost-basis settlement or revision on a receipt, production output or transform output stock entry (requires `reason` when the month is closed; also `_on` transaction variant) |
| `preview_period_closing`, `list_period_closings`, `get_period_closing` | `…valuation.view` | deterministic dry-run monthly WACD closing preview and immutable closing runs with material summary lines and posted period adjustments (also `_on` connection variants) |
| `close_period` | `…valuation.manage` and `…valuation.view` | closes an open completed calendar month or posts a superseding recalculation run (`preview_digest` required; `note` required on recalculation), recording append-only `period_adjustment` cost entries (also `_on` transaction variant) |
| `receiving_location`, `configure_receiving_location` | `…configuration.view` / `.manage` | default purchase receiving location code for receipts that do not name one |
| `list_purchase_receipts`, `list_purchase_receipts_page`, `get_purchase_receipt` | `…valuation.view` | Supply Chain receipts, reversals, purchase returns and exceptions, newest first. The page method searches and returns the count of every match. `list_purchase_receipts` stays capped |
| `retry_purchase_receipt`, `acknowledge_purchase_receipt` | `…configuration.manage`, `…valuation.view` and `…valuation.manage` (plus `…stock.post` to retry a receipt that moves stock) | retries or resolves a receiving exception (optionally overriding item, location, unit, lot code or unit cost) or dismisses it with a reason |
| `list_warehouse_transfers`, `list_warehouse_transfers_page`, `get_warehouse_transfer` | `…configuration.view` | incoming Supply Chain warehouse transfer order events and exceptions, newest first. The page method searches and returns the count of every match. `list_warehouse_transfers` stays capped |
| `retry_warehouse_transfer`, `acknowledge_warehouse_transfer` | `…configuration.manage` (plus `…stock.post` for `retry_warehouse_transfer`) | retries or resolves a warehouse transfer exception (optionally overriding item, locations, unit or lot code) or dismisses it with a reason |
| `list_delivery_deductions` | `…configuration.view` | recorded delivery deductions, newest first (optionally `pending_only` for unposted rows) |
| `retry_delivery_deduction` | `…configuration.manage` and `…stock.post` | retries an unposted deduction under the [delivery posting rules](#delivery-issues) |
| `return_location`, `configure_return_location` | `…configuration.view` / `.manage` | company's Sales return location code for Commerce sales returns |
| `list_sales_returns`, `list_sales_returns_page`, `get_sales_return` | `…valuation.view` | incoming Commerce sales return lines and exceptions, newest first. The page method searches and returns the count of every match. `list_sales_returns` stays capped |
| `retry_sales_return`, `acknowledge_sales_return` | `…configuration.manage`, `…valuation.view` and `…valuation.manage` (plus `…stock.post` for `retry_sales_return`) | retries or resolves a sales return exception (optionally overriding item, location, unit, lot code or unit cost) or dismisses it with a reason |
| `list_landed_costs`, `list_landed_costs_page`, `get_landed_cost` | `…valuation.view` | incoming Supply Chain landed cost allocation and reversal events and exceptions, newest first. The page method searches and returns the count of every match. `list_landed_costs` stays capped |
| `retry_landed_cost`, `acknowledge_landed_cost` | `…valuation.manage` and `…valuation.view` | retries a landed cost exception or dismisses it with a reason |
| `posting_authority_registered` | none | whether a reference is a contributed authority |

The target must be an operating company where the caller has a desk (or All
desks) and the capability. Without a desk there the call is refused, whatever
the role allows. Each write checks the capability again inside
one `MutationBoundary` transaction and audits every affected row. A record of another company is reported as not found. Failures are
`Error`: its texts are Bilimbi's ("Unit not found", "Code has already been
taken", "Invalid item statuses", "Material type in use").

## Agent operations

Stock (`/factory/stock`) and Lots (`/factory/lots`) are the
browser doors for receipts, transfers, issues, counts and lot status. Each
button calls the same agent contract an agent calls. Production output and
transforms stay on the shop floor and appear in the stock list. A fresh
install also reaches the contracts through Bilibi's agent API
(`/api/v1`, `/mcp`), contributed from `src/agent_operations.rs`,
`src/agent_identity.rs`, `src/agent_valuation.rs`, `src/agent_receiving.rs`, `src/agent_transfer.rs`, `src/agent_sales_return.rs` and `src/agent_landed_cost.rs` as `factory.inventory.*`
operations. Every input names a `company_id`; quantities
and conversion factors are decimal strings and results carry exact decimal
strings, never floats. Each operation uses the grants in the facade table and calls the facade’s own
code, so company authorization, the writable-company lock and refusal texts
are the facade's. Every operation serves every door (`channels: every`) and
lists no step-up: Factory declares no Base Step-up operation, as Bilimbi has
none.

| Key | Kind | Does |
| --- | --- | --- |
| `location.list`, `location.get` | read | the facade's `list_locations`, `get_location` |
| `stock.position` | read | `get_stock_position`: exact stock of an item at a location |
| `delivery_shortage.list` | read | [Delivery shortages](#delivery-issues) |
| `delivery_deduction.retry` | safe write | Retry a pending line by `deduction_id`. Supply `delivery_date` only for a missing date. |
| `transaction.list`, `.get`, `.corrections`, `.balance` | read | `list_transactions` (newest first, `item_id`, optional `kind` including `count`, `limit`), plus `search` and `offset` to reach every match, `get_transaction`, `list_corrections`, `get_transaction_balance` |
| `identity.get`, `.positions`, `.draws`, `.trace`, `.list` | read | `get_identity`, `get_identity_positions`, `list_identity_draws`, `trace_backward`/`trace_forward` by `direction`, and `list_identities` (kind, available or depleted status, `search`, `offset`; each row includes the item title) |
| `location.create` | safe write | `create_location` |
| `receipt.record`, `transfer.record`, `consumption.record`, `correction.record` | safe write | the facade's four ordinary postings, with weighed receipts, lot or unit identities (receipt lines), identity citations, [receipt and correction pricing](#inventory-valuation-and-monthly-closing) |
| `valuation.list`, `valuation.get`, `valuation.entries` | read | `list_material_valuations`, `get_material_valuation` and `list_cost_entries` |
| `closing.preview`, `closing.list`, `closing.get` | read | `preview_period_closing`, `list_period_closings` and `get_period_closing` |
| `cost_basis.record` | safe write | `record_cost_basis`: settles or revises the inflow cost basis of a receipt, production output or transform output stock entry |
| `closing.record` | safe write | `close_period`: verifies `preview_digest` under material locks, records a monthly WACD closing or recalculation run and posts append-only `period_adjustment` cost entries |
| `issue_location.configure` | reviewed safe write | Set or clear the issue location and retry outstanding deductions. |
| `stock.retry` | reviewed safe write | Queue another automatic attempt for one delivery deduction or receipt line. Requires `stock.post` in the target company. Takes the Inventory row ID and `kind` (`delivery` or `receipt`). |
| `receiving_location.read`, `.configure` | read / safe write | `receiving_location`, `configure_receiving_location`: reads or sets the company's default receiving location code |
| `purchase_receipt.list`, `.get` | read | `list_purchase_receipts`, `get_purchase_receipt`: lists or reads incoming purchase receipt lines and exceptions |
| `purchase_receipt.retry`, `.acknowledge` | reviewed safe write | `retry_purchase_receipt`, `acknowledge_purchase_receipt`: resolves and posts a receiving exception or dismisses it with an audit reason |
| `warehouse_transfer.list`, `.get` | read | `list_warehouse_transfers`, `get_warehouse_transfer`: lists or reads incoming Supply Chain warehouse transfer order events and exceptions |
| `warehouse_transfer.retry`, `.acknowledge` | reviewed safe write | `retry_warehouse_transfer`, `acknowledge_warehouse_transfer`: resolves and posts a warehouse transfer exception or dismisses it with an audit reason |
| `return_location.read`, `.configure` | read / safe write | `return_location`, `configure_return_location`: reads or sets the company's Sales return location code |
| `sales_return.list`, `.get` | read | `list_sales_returns`, `get_sales_return`: lists or reads incoming Commerce sales return lines and exceptions |
| `sales_return.retry`, `.acknowledge` | reviewed safe write | `retry_sales_return`, `acknowledge_sales_return`: resolves and posts a sales return exception or dismisses it with an audit reason |
| `landed_cost.list`, `.get` | read | `list_landed_costs`, `get_landed_cost`: lists or reads incoming Supply Chain landed cost events and exceptions |
| `landed_cost.retry`, `.acknowledge` | reviewed safe write | `retry_landed_cost`, `acknowledge_landed_cost`: retries a landed cost exception or dismisses it with an audit reason |

A write is a reviewed safe write: `preview` and `commit` through
`base/agent_api.plans`, never a direct call. The preview runs the real code
path in a transaction that rolls back, so invalid requests fail during review.
Posting reviews show exact quantities, stock before and after, and booked
costs for valuation readers, with newly assigned IDs and timestamps omitted. Settlement reviews
show the change in cost basis and the resulting valuation. Closing reviews
show the period figures and planned cost changes. A change to the reviewed
state makes the plan stale. A request that repeats a recorded one reviews as
`replay: true` and commits as the original. The commit posts inside the plan's
audited transaction; the
capability and company are checked again in the facade. A plan's reviews see
committed data only, so create a location in its own plan before a posting
names it.

Production postings (`record_output`, `record_transform`, the production
consumption and correction) are deliberately not operations: they need a
registered `PostingAuthority`, which an agent cannot hold. Production context
keys are not in the schema, and correcting a production transaction is refused
as `Unregistered posting authority`.

The Inventory pages and AI Connect share the catalog writes for units, material types, materials and conversions; AI Connect also exposes item settings (managed in System Settings). Find the inputs and record lookups (including `material_type.get` for property definitions and `material.get` for recorded property values) in the registered `factory.inventory.catalog` guide and operation schemas ([`src/catalog_agent.rs`](src/catalog_agent.rs)). Catalog writes use `factory.inventory.catalog.manage`. Item settings use `factory.inventory.configuration.manage`. Material creation and updates also require the corresponding item grant. Full write results require Inventory view access.

See the [page parity walkthrough](../fixtures/walkthrough/README.md#page-parity) for the shared writes.

## Catalog rules

- **Item master.** `commerce_inventory_items` keeps Belimbing's columns and
  table name. On create the SKU and currency are trimmed and upper-cased, a
  blank storage location is none, and the quantity on hand defaults to one
  (0 to 999999). An omitted status is the configured vocabulary's first entry
  and any other must be in it; unconfigured, a non-blank status is required.
  An omitted currency is the configured default; unconfigured, it is
  required. The SKU never changes. `category_id` and `product_template_id`
  are opaque references to a Commerce Catalog Inventory does not own, read
  but never written. `quantity_on_hand` and `storage_location` are the item
  master's own values, never stock positions.
- **Material types.** A definition is `PropertyDefinition { key, label,
  value_type, unit, required }`: a key `[a-z][a-z0-9_]{0,63}` unique in the
  type, a label of at most 255 characters, a value type from `VALUE_TYPES`
  (`string`, `integer`, `decimal`, `boolean`), and a unit label (at most 32)
  only on a numeric type; anything else is "Invalid property definitions".
  Definitions may change until a material uses the type ("Material type in
  use"); the code, name and default `inventory_role` may change later too. Which types exist is the
  company's configuration.
- **Material identity.** An item becomes a material once ("Item has already
  been taken"), in a native unit that never changes. A material may take an
  active type and values for its definitions: no undefined key, every
  required key present, each value of its type (a string trimmed, at most
  1000 characters; a decimal from a JSON integer or decimal string, kept at
  the precision given), else "Invalid properties". A material without a type
  holds none.
- **Conversions.** One conversion unit equals `factor` native units, a
  positive decimal with at most 12 decimal places and 12 integer digits. A
  version never changes; defining a factor again is the next version, and the
  native unit or a retired unit takes none ("Native unit", "Unit retired").
- **Retirement.** Retiring keeps every reference readable. A retired unit
  takes no new material or conversion, and a unit that is an active
  material's native unit cannot retire ("Unit in use"). A retired type takes
  no edit and no new material. A retired material takes no update and will
  refuse new postings. Retirement refuses any non-zero stock position;
  corrections may still adjust a retired material, as in Bilimbi.

## Material Transaction ledger

`PostingRequest` carries a company-unique `request_id`, source `evidence`,
optional `effective_at`, optional opaque `context`, and non-empty `lines`.
Use `StockLine` with an item, location, quantity and `Observation` (`Measured`,
`Declared`, `Counted`, `Derived`). A transfer uses `from_location_id` and
`to_location_id` instead. Corrections need `corrects_transaction_id` and
`reason`; their quantities are signed adjustments, while other postings
require positive quantities. The original transaction never changes. Stock
entries show their currently booked cost and currency when you read them. Use
the [valuation ledger](#inventory-valuation-and-monthly-closing) to inspect
individual postings, settlements and adjustments.

- **Recorded and native quantities.** A quantity accepts at most 12 decimal
  places and 12 integer digits. An optional `unit_id` uses the latest
  conversion, or `conversion_version` pins an earlier one. Each stock entry
  retains the observed quantity, unit and conversion ID/version. Native
  quantities are computed and rounded to 12 places in PostgreSQL. They and
  stock-position totals are **exact decimal strings** in read models:
  `numeric(36,12)` exceeds `rust_decimal`'s 96-bit mantissa. Do not parse them
  as floats. Recorded quantities and conversion factors remain `Decimal`.
- **Weighed receipts.** `ReceiptMeasurement` records supplier-declared net,
  measured gross, tare, net, unit and weighing-point reference. Gross minus
  tare must equal net; exactly one measured line must explicitly name the
  same unit and quantity. `supplier_variance()` is declared minus measured
  net. The ticket and source evidence remain attached to the transaction.
- **Retries.** Canonical decimal values, the kind, actor and request make a
  SHA-256 fingerprint. An omitted effective time stays omitted in this
  fingerprint. A matching retry returns the original, including its original
  conversion and timestamps, without adding entries or mutation audit rows.
  A different request under the same ID returns `Request id conflict`.
  Replays still require current write permission and a writable company.
- **Stock and locking.** The Core writable-company lock serializes writes,
  including conflicting request IDs that name disjoint materials; material
  locks also serialize retirement and conversion changes. Before inserting,
  every position must cover all withdrawals in the request. Its own additions
  cannot fund them. Stock is the sum of signed stock entries, never the item
  master's `quantity_on_hand`.
- **Time and context.** Effective time cannot be in the future; recorded
  time comes from the database after locks. Context references are stored
  opaque, and no cross-domain lookup occurs. `shipment` and `destination`
  are open to any posting; production context (`operation_execution`,
  `order_or_batch`, `work_centre`) needs a production posting (below).
- **Database backstops.** Migration `factory-inventory-003-ledger` creates
  transactions and signed entries with company-local composite references,
  append-only UPDATE/DELETE/TRUNCATE triggers and deferred checks on both
  tables. At commit every transaction must have entries and sum to zero
  separately in each native unit. Receipts/consumption/corrections pair stock
  with an opposite boundary entry; transfers pair two stock locations.

- **Transforms.** `record_transform` takes `inputs` drawn from stock and
  `outputs` put into it (no `lines`), and commits them with a genealogy link
  from every input entry to every output entry. An output may carry an opaque
  `output_role`; other lines drop it. Observed quantities are never adjusted
  and nothing is converted between units: each native unit balances on its
  own, and one whose inputs and outputs differ records the difference (input
  less output) as a `variance` entry in that unit. That needs `Variance`
  evidence, `Shared { evidence, reconciliation_basis }` for every differing
  unit or `Units` naming each differing unit's own; a differing unit without
  it is `Variance required`, and evidence no difference uses (shared with
  nothing differing, or naming a unit that does not differ) is `No variance`.
- **Balances.** `get_transaction_balance` reads a transaction net of its
  corrections (each correction entry nets into the side of the transaction's
  first entry for the same material and identity). `per_unit` gives each
  native unit, in first-seen order, its observed input, output, difference
  and recorded variance. `cross_unit` exists only when the stock entries span
  several native units, and only in a unit every line was posted in, natively
  or as its recorded unit; a recorded line counts at its recorded quantity
  and names the conversion (item, ID, version, factor) it was posted through,
  so a later conversion version never restates it. Every sum is computed in
  PostgreSQL and returned as exact decimal text.

Bilimbi has no pages for these postings. Stock and Lots are the Bilibi doors
(see [Pages](#pages)). A count is a correction whose observation is counted;
lot status is available while any position is positive and depleted otherwise,
and the identity row stores no status. The disposable walkthrough drives the
facade, concurrent posts, retries, permissions, retirement and PostgreSQL
refusals, and its `genealogy` and `stock-pages` binaries the identity and page
behaviour.

## Delivery issues

Commerce records `commerce/sales.delivery_delivered` (versions 1 and 2) when a delivery becomes delivered, one event per line. Inventory subscribes as `factory/inventory.delivery_issues`. It does not read Commerce tables and does not name the Commerce crate.

For goods bought for resale, use the Core product code as the material SKU in the selling company. Inventory matches the delivered line automatically, including a counter sale. No manufacturing definition or extra step at checkout is needed.

- A Product Definition for the company and product always selects its own item, even when the SKU differs. A missing or retired material on that definition never redirects a delivery to another item.
- Without a definition, Inventory looks up the line's `product_code` as a SKU (trimmed and uppercased) in that company. The item must be a material and must not belong to another product's definition. Core Products must confirm that the `product_id` identifies goods in this tenant with that exact code before SKU normalization. A service, a free-text line, a mismatched ID and code, or an unmatched SKU leaves stock unchanged.
- A delivery draws from the **Finished goods issue location** for both kinds of goods. If that setting is blank and the company has just one stock location, Inventory uses it. An invalid code never falls back to another location. The material must be active, the quantity positive and the line unit an active native or conversion unit for the material.

When the event line carries `lots` (`[{lot_code, quantity}]`) or `lot_code`, Inventory deducts the cited lot or unit identity(ies) first; any remaining or unspecified quantity draws oldest available `lot` identities (`kind = 'lot'`) first at the issue location (ordered by lot source transaction effective time, transaction id and identity id) before drawing unidentified stock (`identity_id IS NULL`). Serialized `unit` identities (`kind = 'unit'`) are never drawn unless explicitly named on the event line. `lots` quantities are decimal strings in the line unit, and repeated codes are summed. A line is refused as invalid, recording no deduction, when `lots` totals more than the line quantity, or when the line also carries a `lot_code` and `lots` is not that one code for the whole quantity.

The first delivery event sets the delivery time. Later events keep that time. Inventory checks the period in the valuation time zone.

- In an open period, post at delivery if stock covers the line through every later movement. Otherwise post at the earliest later movement that covers the whole line, including any named lots or serial numbers. The movement says “Dated when stock arrived.” The original delivery time stays on the deduction.
- If the delivery period has closed, post at the current time subject to the ledger's open-period check.

Migration [017](migrations/017-posting-dates.sql) recovers pending dates from the earliest matching retained event. A missing source leaves the deduction pending with `delivery_date_missing`. In **Stock → Delivery shortages**, enter the original delivery date and select **Retry**. Inventory uses the start of that day in the valuation time zone and saves the date with the posting. A retry cannot replace a known date or set a future date.

A missing location, an unknown unit, an unknown or short named lot (`identity_not_found`, `insufficient_identity_stock`), short location stock (`insufficient_stock`), or stock held only in unnamed `unit` identities (`insufficient_unidentified_stock`) leaves the deduction recorded without a `transaction_id` and records `last_error` / `error_message` while the worker retries. Correct the issue location, unit conversion or stock records as needed. After the initial backoff, Queue defers a held deduction hourly without spending the remaining attempts. Use **Retry delivery** to request another attempt now. The owner facade also supports `retry_delivery_deduction`. Once `transaction_id` is set, the same company, delivery and line never deducts again: a repeated event, a later event for that line, or a manual retry does not post a second deduction. The ledger request id is the event key. The posting is an ordinary consumption, so weighted-average cost and `factory/inventory.cost_posted` COGS events (carrying each consumed `lot_id` / `lot_code`) stay on the ledger path. Evidence names the delivery and the order. The shipment reference is the delivery number when that number fits a context reference, otherwise `delivery:<id>`.

In Stock, **Delivery shortages** appears when there are matching lines for the selected company, or for the current desk company when the filter is set to all companies. The tab counts and pages every unposted deduction, including lines without an error code. Each row shows the delivery line, SKU, requested lots or serial numbers, current issue location and next step. The quantity is the full delivery line in its original unit. Use **Issue location** to choose where deliveries draw stock. Saving the location in Stock queues a fresh attempt for every outstanding deduction in the company. Posted lines leave the list.

The Stock panels on sales orders and delivery orders show the locations of posted issues and the number of outstanding lines. Sales staff see the status through `factory.inventory.delivery.view`. Inventory readers can open Delivery shortages from the panel. The purchase return panel shows the same summary for returns, and the goods receipt panel adds failed-line details and recovery actions (see [Purchase receiving](#purchase-receiving)), to people with Factory's inventory view. Panels use only the recorded Inventory lines and stay empty when none exist. A panel renders under the `panel` ID its host page passes, because later updates are sent to that element.

Agents can read the same report with `factory.inventory.delivery_shortage.list` and `factory.inventory.configuration.view`. Pass `company_id` and optionally `limit` and `offset`. The result contains `total` and `rows` in deduction record order, oldest first. Agent rows include `deduction_id` and the recorded failure code (`last_error`). To retry, pass `company_id` and `deduction_id` to `factory.inventory.delivery_deduction.retry`. For `delivery_date_missing`, include `delivery_date` as YYYY-MM-DD.

The `factory-inventory` principal has `products.view` to verify SKU matches and `factory.inventory.stock.post` and `factory.inventory.configuration.manage` for movements and adjustments, and `factory.inventory.valuation.manage` for the costs that receipts bring. These work on installation. If a tenant denies the product read, the event stays pending for retry. If it denies posting, the recorded deduction remains unposted.

The `delivery-issues` walkthrough covers bought-in lots, duplicate deliveries, service codes and mismatched products. The `sales-returns` walkthrough follows a bought-in item from receipt through delivery and return.

## Sales line cost port

`factory/inventory.sales_line_cost` answers what one unit of a sales line costs, so a selling module can show margin while someone quotes. It is a read port (`apps/base/ports/README.md`): one line per call, on the caller's client and scope, with no stock or cost writes. Inventory names no selling module's crate.

The caller needs `commerce.sales.margin.view` for the company, checked with Core Company's `authorize_work_target`: the tenant must operate the company and the caller must have a desk there (or All desks), and neither replaces the right. The selling module declares that right and decides who holds it. No Inventory or product right is needed, and Inventory's own rights do not replace it. A caller without the right is refused; a malformed request is `Invalid`.

```json
{"company_id":1,"product_id":42,"unit":"ea","quantity":"2","price_on":"2026-12-28","currency_code":"USD"}
```

`product_id` is the Core product, `unit` the line's unit code, `quantity` a positive decimal string in that unit, `price_on` the pricing date and `currency_code` the document currency. Quantity and document currency are validated but do not change the answer: the caller multiplies and converts.

```json
{"unit_cost":"80","currency_code":"MYR","unit":"ea","effective_on":"2026-12-28","basis":"Inventory weighted average"}
```

- `unit_cost` is per one of the requested unit, in the material's currency, positive, with up to 12 decimals and no rounding to money. A converted unit is worked out from the stock value, not from the rounded native rate.
- `effective_on` is the date of the last cost entry on or before `price_on`, in the valuation timezone.
- The product finds its stock item as a delivery does (see "Delivery issues"), and the unit must be one a delivery could post: the native unit or an active unit with a conversion, by exact code.
- The cost is the company-wide weighted average as of `price_on`. A sold-out material keeps its last booked rate, as on the Valuation page.

A cost that cannot be established is never zero:

```json
{"missing":"Some stock of this product has no cost yet."}
```

The reasons include no stock item for the product, a retired stock item, no conversion for the unit, and no valuation on the pricing date. The message above covers both unpriced stock and a valuation with no positive booked rate. A receipt or output since the company last ran out generally counts as unpriced while it is booked at zero, even when other stock has a cost. Settling it with `record_cost_basis` or taking the posting back in full clears that inflow. Automatic purchase receipts with a recorded positive price and counted corrections are exempt from the zero-cost inflow check. Free goods count as unpriced.

### Sales line costs batch port

`factory/inventory.sales_line_costs` answers the cost of up to 100 sales lines in one call. It is additive: `factory/inventory.sales_line_cost` keeps the same single-line request, answer and miss rules. The caller needs `commerce.sales.margin.view` for the request's company, checked once with Core Company's `authorize_work_target` for the whole batch. The request names the company once and lists each line's `product_id`, `unit`, `quantity`, `price_on` and `currency_code`:

```json
{"company_id":1,"lines":[{"product_id":42,"unit":"ea","quantity":"2","price_on":"2026-12-28","currency_code":"USD"},{"product_id":43,"unit":"box","quantity":"1","price_on":"2026-12-28","currency_code":"USD"}]}
```

The answer is an array with one entry per requested line, in the same order, using the single-line cost or missing shapes. One unknown product or unit is answered as `missing` in its own entry without changing the others. An empty list, more than 100 lines or any invalid line is `Invalid`. A malformed request or a caller without the margin right is refused like the single-line port.

The `sales-line-cost` walkthrough covers lookup failures, unpriced stock, cost settlement, and the batch port answering each line as the single port does.

## Sales returns

Commerce records `commerce/sales.return_received` (versions 1 and 2) when a sales return is marked received, one event per line. Inventory subscribes as `factory/inventory.sales_returns` and enqueues `factory/inventory/sales-return` as the `factory-inventory` principal. It does not depend on Commerce crates or read Commerce tables, and consumes each event idempotently by `event_key` and `(company_id, return_id, line_number)`.

A return, including a counter-sale undo, follows one rule: it restocks at most what was posted as deducted for the same tenant, company, `order_id`, `product_id` and deducted item, less what earlier posted returns and ledger corrections put back, compared in the material's native unit. The item comes from those deductions, never from the product's current definition or code; when they name more than one item the reviewer chooses among them, and no other item is accepted. A return line above that remainder is held whole in `exception` with code `not_deducted` and moves no stock or cost: for example a sale delivered before stock was deducted for it, or the part of an order whose delivery deduction is still unposted. An unposted deduction does not block a return the posted quantity covers. Retry after the delivery deduction posts, or dismiss the return and record a count if the goods are back. A return line with no deduction record that does not match a stocked material under the [delivery item rules](#delivery-issues) (a service or untracked product) is acknowledged without a record. A retired material goes to review. Inventory never returns goods automatically into the sellable `factory.inventory.delivery_location_code`: unless the event names a location or carries a damaged/inspection condition, stock is placed into the dedicated `factory.inventory.return_location_code` ("Sales return location") setting. Because `commerce/sales.return_received` carries no structured damaged/inspection flag (only free-text `reason`), unconfigured `return_location_code` or explicit damaged/inspection flags hold the line in `exception` status on `/factory/stock?tab=return_exceptions` and `factory.inventory.sales_return.list` for review, resolution, or dismissal.

Inventory allocates a return against remaining issue entries in posting order, within the named lot when the code already exists. Unidentified stock covers ambiguous returns first. The return uses the original conversion when counted in the issued unit and takes a share of each entry’s remaining booked value, including any rounding balance on the last part. A reviewer can override the unit cost. Inventory rounds that price once for the whole return and shares it by native quantity. The override does not change the price of later returns.

A correction of a delivery deduction, or of such a correction, counts against that delivery: the net stock it put back comes off what the delivery can return, from the corrected lot first. This includes a count that names the delivery. A net correction that takes more out does not raise the limit.

Inventory stores these allocations with the posted return (migration `factory-inventory-020-sales-return-allocations`). For older returns it counts the posted movements by lot first and deducts any unmatched balance from the remaining issues. It does not rewrite historical movements.

Inventory restores the original lots on a full undo when the return has no lot code, every posted issue came from a known lot, and no quantity has already been returned for that order item. Each correction uses the original recorded quantity and conversion and takes the entry’s net booked value when posted unless the reviewer set a price.

All returns use the later of the return time and the latest matched issue time, subject to the ledger's open-period check. Posting evidence records when the time moves to the issue time. Inventory posts one correction per matched delivery in the same commit. Each correction carries the return's shipment reference. The first uses the event key as its request ID, and later corrections use `<event_key>:<delivery transaction id>`.

Non-lot-tracked materials receive unidentified stock via a receipt and ignore event lot codes. A manual lot code requires a lot-tracked material. A named existing lot must cover the whole return. Without a code, a single remaining lot can take the goods back if it covers the quantity. Otherwise Inventory creates a lot via a receipt using the supplied new code or a generated code based on `RET-<return_number>-<line_number>`. Return corrections emit `factory/inventory.cost_reversed`, and return receipts emit `factory/inventory.cost_posted`. Both use `movement_kind = "sales_return"` and `counterpart_role = "cost_of_goods_sold"`.

The Stock return list links every posted movement. The `transaction_ids` array returned by `sales_return.list` and `sales_return.get` lists all movement IDs, including split corrections posted before the movement link was introduced. `transaction_id` holds the first movement. `delivery_transaction_id` is set for corrections with one source delivery, and the return names a lot when all returned entries share a lot. Review previews omit the movement, delivery and identity IDs.

## Purchase receiving

Supply Chain Receiving records `supply_chain/receiving.goods_received` and `supply_chain/receiving.receipt_reversed` (version 1), one event per receipt line. Inventory subscribes as `factory/inventory.purchase_receipts` and enqueues `factory/inventory/purchase-receipt` as the `factory-inventory` principal. It does not depend on Supply Chain crates or read Supply Chain tables.

Accepted quantities (`received_quantity > 0`) post an ordinary `receipt` into the ledger, idempotent by `event_key`. Rejected-only lines (`received_quantity = 0`) are acknowledged without moving stock. The subscriber uses facts carried on the event first and resolves the posting unit from the event's `line.unit`. When item reference or unit price is missing, it calls the optional `supply_chain/purchasing.order_line` port (`base/ports`, using `OPTIONAL_CAPABILITIES` for `supply-chain.purchasing.view` when Supply Chain Purchasing is mounted), applying the PO line price only when the PO line unit matches the receipt line unit. An explicit location on the receipt takes precedence over `factory.inventory.receiving_location_code`. When both are blank, Inventory uses the company's only stock location. Materials flagged `lot_tracked` always create a `lot` identity (using the receipt's lot/batch code when present, otherwise numbered `LOT-<receipt_number>-<line_number>`); non-lot-tracked materials receive unidentified stock.

For an automatically priced receipt, Inventory groups prior unreversed receipts by order line, price, pricing unit (ignoring case and surrounding spaces), posted unit, item and currency. It removes returned quantities and their rounded share of the original posting before pricing the next receipt. It rounds the cumulative quantity times the rate to currency precision, subtracts the original posted value of those receipts, and rounds the nonnegative remainder to currency precision. Two receipts of 1.5 at 0.33 in a two-decimal currency post 0.50 and 0.49. When prior receipts already cover the cumulative amount, the new receipt posts at zero. Manual unit costs, landed costs and revaluations stay separate.

A reversal event (`receipt_reversed`) posts a signed `correction` against the original stocked receipt and lot identity (once per stocked receipt). It uses the cost on the original stock entry as the basis for the correction, subject to the [ledger's correction rules](#inventory-valuation-and-monthly-closing). Once the reversal posts, the original receipt is excluded from future allocations. Reversing an unposted `exception` receipt cancels that exception and acknowledges the reversal. Any line that cannot be resolved (unknown item/SKU, unconfigured/unknown location, missing conversion, PO unit or currency mismatch, unavailable purchasing lookup, duplicate reversal, or reversal with insufficient stock) lands in `exception` status rather than being dropped or posting negative stock, and appears on `/factory/stock?tab=exceptions` and via `factory.inventory.purchase_receipt.list` for resolution and retry.

When a line fails, a warning in the goods receipt header names the line or counts the affected lines and links to the Stock panel. Warehouse staff can copy a request for Engineering with the SKU, unit and receipt line. The panel separates successful and pending lines from exceptions and shows the line number, quantity, unit and reason without exposing prices or private notes. For an unmatched, unregistered or retired SKU, **Materials** opens the company and code in a new tab from both the receipt and **Receiving exceptions**. At that desk, an unmatched SKU opens the new material form with the SKU filled in for someone who can create materials if the material is still missing, or offers **Copy SKU** for someone who cannot. **Retry stock posting** on the receipt submits the same `factory.inventory.stock.retry` operation as the Warehouse action in **Receiving exceptions**. The worker wakes the receipt panels and Stock after committing the outcome.

Warehouse staff can see receiving exceptions and retry the original receipt without entering or viewing costs. The priced list, overrides and dismissals retain their existing permissions. Saving **Receiving location** on Stock retries the company's location exceptions. Adding a stock location retries outstanding deductions and receipts held for a location. Each retry runs through the original worker and rechecks the outstanding line under lock.

### Purchase returns

Purchasing publishes one `supply_chain/purchasing.goods_returned` v1 event per posted return line. The receiving worker matches posted receipts by tenant, company, order, order line and unit. It excludes reversed receipts and subtracts earlier returns. When the remaining receipts identify the same material, location, lot and unit, the worker uses the oldest receipt that covers the whole line.

A negative correction cites the original receipt, lot and conversion version. Inventory rounds the cumulative returned share of the current receipt value and subtracts what earlier returns actually removed. The correction cannot remove less than zero or more than the available pool value. Nonzero corrections credit inventory and debit goods received not invoiced. The event key identifies the movement on replay.

**Stock → Receiving exceptions** shows a return if no single receipt covers it, the receipts point to different stock, or the stock is no longer available. Inventory holds the entire line. Posting a matching receipt retries unmatched returns automatically. Finance can retry a correction after checking the stock or dismiss it with a reason after reconciliation. Returns posted before Purchasing published this event need separate review.

For `kind = "return"`, the receipt fields `receipt_id`, `receipt_number`, `receipt_line_id` and `received_quantity` carry the return ID, number, line ID and positive quantity sent back. The posting ID, line number, order number, order line number, supplier ID, receipt date and ordered quantity are absent. The correction links to its original Inventory receipt through `reverses_purchase_receipt_id`.

## Warehouse transfer orders

Supply Chain Warehouse publishes `supply_chain/warehouse.shipment_shipped`, `supply_chain/warehouse.receipt_received` and `supply_chain/warehouse.order_closed` (version 1). Inventory subscribes as `factory/inventory.warehouse_transfers` and enqueues `factory/inventory/warehouse-transfer` as the `factory-inventory` principal. It does not depend on Supply Chain crates or read Supply Chain tables, and consumes each event idempotently by `event_id` and `event_key`.

On `shipment_shipped`, Inventory resolves `item_ref` (SKU), `source_location_code`, `in_transit_location_code`, `unit`, and `lot_code` (when present, matching `factory_inventory_identities`) and posts an ordinary `transfer` (`request_id = event.key`) from source to in transit. On `receipt_received`, it posts an ordinary `transfer` from in transit to `destination_location_code` preserving the same lot identity and WACD cost. A receipt or close variance in a converted unit uses the conversion version its shipment was posted through, so redefining the conversion while the goods are in transit does not change the quantity that arrives or is written off. Both transfer legs emit the standard per-leg `factory/inventory.cost_posted` accounting events (`inventory_transfer`). On `order_closed`, events with `variance_line = null` are acknowledged without moving stock; events with a `variance_line` look up the original `shipment_shipped` record by `shipment_line_id` (holding as `original_shipment_missing` when absent or `shipment_not_posted` when unposted), write the remaining `variance_quantity` out of `in_transit_location_code` as a counted variance adjustment (`correction` with `Observation::Counted`, citing the shipment transfer and `reason`) at WACD cost emitting `factory/inventory.cost_reversed` with `counterpart_role = "variance"` and `reversal_reason`—or, when the original shipment was manually `acknowledged`, as an ordinary `consumption` emitting `factory/inventory.cost_posted` with `counterpart_role = "variance"`. Any event that cannot be applied (unknown SKU/material, unknown or conflicting location, unknown lot, missing conversion, insufficient stock, closed period, or missing/unposted original shipment) lands in `exception` status rather than dropping or posting negative stock, appears on `/factory/stock?tab=transfer_exceptions` and `factory.inventory.warehouse_transfer.list`, and can be retried, resolved, or dismissed.

## Landed costs

Supply Chain Receiving publishes `supply_chain/receiving.landed_cost_posted` and `supply_chain/receiving.landed_cost_reversed` (version 1), one event per allocated receipt line. Inventory subscribes as `factory/inventory.landed_costs` and enqueues `factory/inventory/landed-cost` as the `factory-inventory` principal. It does not depend on Supply Chain crates or read Supply Chain tables, and consumes each event idempotently by `event_id` and `event_key` (and `(company_id, landed_cost_id, receipt_line_id)`).

Each landed cost resolves the target `factory_inventory_purchase_receipts` row by `receipt_line_id` (retrying while the receipt is still missing or `pending`, parking as `purchase_receipt_exception` if the receipt itself is in `exception`, and acknowledging if the receipt was acknowledged or cancelled). When the landed cost currency differs from the item currency, Inventory converts the allocated amount on `effective_on` through Core `Currencies::convert` (parking as `no_exchange_rate` if no rate is present). Reversals use the original allocation's settled amount and currency so FX drift never leaves a residual balance.

To respect closed periods, the landed cost effective date is clamped to the open period (`max(effective_on, receipt_date, max(period_end) + 1)` — and at least the original landed cost date on reversal — and at most today in the valuation timezone), so a landed cost targeting a closed period posts on the first day of the open period without modifying or invalidating prior period closings. Settling or retrying also enforces `ensure_materials_current` so a landed cost cannot post while the material has a closed period awaiting recalculation. For the quantity from that receipt still on hand at that effective time (tracked by lot identity for lot-tracked materials, or capped by the material's open-pool on-hand quantity for non-lot-tracked materials; on reversal, also capped by available pool value so stock value never goes negative), the share revalues into WACD; for quantity already issued, the share posts to `variance`. This writes append-only `landed_cost` rows in `factory_inventory_cost_entries` (positive/negative full amount against `goods_received_not_invoiced` and the offsetting issued-share adjustment against `variance`), propagates open-period WACD if later open-period movements or landed costs exist (emitting `revaluation` / `period_adjustment` entries with `counterpart_role = "cost_of_goods_sold"` when a back-dated outflow reduces available stock below the landed cost's on-hand share), and emits the standard `factory/inventory.cost_posted` v1 accounting events (`cost_basis_adjustment` with `cost_source = "landed_cost"`). Events that cannot be applied (such as a receipt exception, missing exchange rate, closed period, pending recalculation, or duplicate reversal) land on `/factory/stock?tab=landed_cost_exceptions` and `factory.inventory.landed_cost.list`.

## Lot and unit identities

A receipt, production output or transform output line may create an identity with `identity: NewIdentity { kind: Lot | Unit, code, dimensions }`. The code is unique for that material in the company ("Code has already been taken") and never changes. A later transfer, consumption, correction, production output or transform line cites it by `identity_id`. **A production output or transform output citing an existing identity adds its quantity to that identity's stock**; it does not replace a previous posting or change the identity's code, kind, dimensions or original source transaction. Output and transform postings still require a registered production authority. Production Execution cites an existing output identity for an import completion only; a live completion doing so is `Invalid identity`, as before.

When a transform uses any identity every input and output must be identified (`Identity required`). Creating one on a draw, citing one on a receipt, or specifying both `identity` and `identity_id` on one line is `Invalid identity`. An identity of another material, company or tenant is `Identity not found`. Before a draw Inventory checks the location's whole stock (`Insufficient stock`), then the cited identity's stock there (`Insufficient identity stock`), or else the unidentified pool (`Insufficient unidentified stock`). For production consumption and transform postings, a shortage returns `ProductionShortage` naming the first failing input line, that reason, and the pool's requested, available and short native quantities. Additions in the same posting cannot cover its withdrawals. Transform links include outputs citing existing identities, so traces retain the additional inputs. A hold on a later draw ages from the identity's latest receipt, output or transform addition (`get_identity_last_added_on`), not its first posting, so added quantity is never treated as aged.

This intentionally extends Bilimbi `Inventory.Ledger.validate_identities`, which refuses an existing identity on a positive output. It uses the same locked planning, ownership checks, append-only entries, genealogy and audit path; no schema change or identity merge is needed.

A unit (not a lot) may carry one to three `dimensions`, `width`, `length` and
`thickness`, each a positive `value` of at most 12 decimal places, a `unit`
(`um`, `mm`, `cm`, `m`) and a `provenance` (`measured`, `nominal`), kept on the
immutable identity. `get_identity` returns its kind, code, item, source
transaction and dimensions; `get_identity_positions` its positive balances by
location, empty once fully drawn. `trace_backward` and `trace_forward` walk
transform links across any number of transforms and return the root, every
visited identity, the `(input identity, output identity, transaction)` links
and the receipts among the identities' source transactions.
`list_identity_draws` lists the consumptions and transforms that drew the
identity, including consumption that created no link. Unidentified material
remains supported.

## Import posting access

A production module can opt its private registered `PostingAuthority` into its own `<module>.import` capability with `with_import_capability`. Boot refuses a capability outside that module's namespace. `production_import(scope, company, authority)` seals access for one scope, company and registered authority; it caches no grant. Every use rechecks authorization on the caller's connection.

`record_import_on` accepts only completion inputs and outputs, choosing production consumption, output or transform and creating their lot/unit identities through the same ledger path. Configuration, ordinary postings and production corrections retain their existing gates. `get_import_identity_on` and `get_import_transaction_on` read the evidence an import validates or returns. Product Definition accepts the sealed access only for exact revision and routed resource reads. See [Production Execution imports](../production_execution/README.md#imports) for the calling facade and cost permissions.

The sealed import path also provides `get_import_material_on(client, import, item_id)` and `get_import_conversion_on(client, import, item_id, unit_id, version)`. The conversion version is required and a missing version returns `ConversionNotFound`. Both reuse the ordinary material and conversion readers after checking the import grant and live company.

Production Execution uses `trace_import_backward_on`, `list_import_corrections_on`, `get_import_transaction_balance_on` and `get_import_unit_on` to assemble backward traces and run yield through Inventory's own records. Each takes the caller's connection, sealed import access and record ID, and repeats authorization. They grant no configuration or correction writes. Ordinary read capabilities are unchanged.

## Posting authority

Receipts, transfers, ordinary consumption and corrections are open to any
caller with the capability and refuse production context, and a correction
of a transaction posted by an authority, as `Unregistered posting authority`.
Production goes through `record_output`, `record_transform`,
`record_production_consumption` and `record_production_correction`, each
taking `&'static PostingAuthority`. Bilimbi declares the authority in OTP
metadata; here the declaring module contributes it at link time:

```rust
static AUTHORITY: PostingAuthority = PostingAuthority::declare("factory/production_execution");
inventory::submit! { Contribution::new(POSTING_AUTHORITIES, "factory/production_execution", provenance!(), &AUTHORITY) }
```

Boot refuses a declaration from a module outside the `factory` container, or
one whose contribution ID or declared module is not the contributing module.
Inventory names no authority and does not depend on Production Execution. It
reads the registry once when its service starts and accepts only a reference
to a contributed static (pointer identity), so an equal value built elsewhere
is refused; keep the static private. Each transaction records the module in
`posting_authority` (Bilimbi records the Elixir module name). Production
Execution contributes the production authority (XP1); without it mounted
nothing is registered and every production posting is refused.

A module can also name a WIP cost worker on its authority with
`with_wip_cost_worker(worker, system_principal)`. When a later (non-posting)
cost entry changes the Work in Progress of one of its orders, Inventory
enqueues that worker with `{"company_id", "order_code"}` in the same
transaction.

Bilimbi's callers post inside their own `Repo.transaction`, so a module whose
record must commit with a posting uses the `_on` variants
(`record_output_on`, `record_transform_on`, `record_production_consumption_on`,
`record_production_correction_on`). They take the caller's open
`MutationTransaction` and run the same checks, locks and idempotency as the
ones that begin their own; the caller chose the audit action and commits or
rolls back. Production Execution completes an operation this way.

## Capabilities

Stock work splits four ways. A custom role takes only the parts its holder does.

| Permission | Key | Built-in roles besides Tenant Owner |
| --- | --- | --- |
| See materials and stock quantities | `factory.inventory.configuration.view` | Warehouse, Production, Engineering, Finance |
| See stock costs and value | `factory.inventory.valuation.view` | Finance |
| Record stock and output | `factory.inventory.stock.post` (movements), `factory.inventory.production.post` (production) | Warehouse (movements), Production (production) |
| Enter stock costs and close costing periods | `factory.inventory.valuation.manage` | Finance |

The [facade table](#owner-contract) lists permissions by operation. Tenant Owner holds all Factory keys. The reserved `commerce.inventory.manage` key has no operation and belongs to no job. Staff carries no Factory grants. **Engineering**, **Production** and **Warehouse** are marked as ordinary jobs (`ORDINARY_JOBS`), so a Tenant Admin can maintain accounts holding them; **Finance** stays unmarked and keeps Tenant Owner checks.

### Upgrade notes for agents

Before upgrading, list staff who currently post, maintain definitions, control orders or close periods. Include delegated agents, direct grants, team assignments and copies of Staff. Check open orders and exception queues. Run the normal migration and `seed-production`, then review any role collisions and assign jobs in Roles before resuming work. Reconciliation changes built-in permissions in place. It keeps existing assignments and creates no assignments. Check existing Warehouse and Finance assignments because they now include both applications when mounted together.

| Assign to | Built-in job and work |
| --- | --- |
| Stock handlers | **Warehouse** (`warehouse`) reads items, quantities and lots and posts receipts, transfers and issues. Limit the job to an operating company where needed. Supply Chain and Factory contribute the same code and name. Factory alone offers the same job with only Factory rights. |
| Controllers and accountants | **Finance** (`finance`) reads items, inventory, stock valuation, cost entries, priced exceptions and monthly previews, enters and settles costs, adjusts stock counts, retries landed cost and receipt reversal exceptions, dismisses inbound exceptions, sets default exception locations and closes periods. Does not manage the catalogue or post stock or production movements, so retrying or resolving receipt, return or transfer exceptions that move stock needs both Finance and a stock-posting job such as Warehouse. Finance and Factory contribute the same code and name. Factory alone offers the same job with only Factory rights. |
| Operators | **Production** (`production`) reads definitions and materials, completes started operations, records personal time, wastage and measurements. Includes `factory.inventory.production.post` for the stock effects of production. |
| Material and process maintainers | **Engineering** (`engineering`) maintains items, materials, units, conversions, resource types, resources, formulas and routings. Includes Core product read access. |

Assign Staff separately. Finance, Production and Engineering include tenant-wide permissions. Review their reach across the tenant before assignment. A desk opens a workplace and grants no job. Check direct denies and custom roles after reconciliation.

- For custom grants, keep `factory.inventory.configuration.view` for quantity and catalogue reads. Add `factory.inventory.catalog.manage` for catalogue changes, `commerce.inventory.item.create` and `.update` for the item side, and `factory.inventory.stock.post` for ordinary movements. Add the item list and view keys for choosers.
- **Finance** already grants `factory.inventory.valuation.view`, `factory.inventory.valuation.manage` and `factory.inventory.configuration.manage` alongside the inventory reads. For narrower custom grants, give `factory.inventory.valuation.view` alongside the inventory reads for read-only cost entries, order costs, priced exceptions and monthly previews (other readers get quantities without unit costs, extended costs or item prices, including on retries and traces). Add `factory.inventory.valuation.manage` for typed costs, cost bases, landed costs and closing a period. Add `factory.inventory.configuration.manage` for counts and other corrections, settings, locations and exception resolution. Include `factory.inventory.stock.post` for receipts and for retrying or resolving purchase receipt, sales return, warehouse transfer or delivery deduction exceptions that move stock.
- **Exception queues.** Finance alone retries landed cost and receipt reversal exceptions, dismisses inbound exceptions and sets default receiving or return locations. Warehouse alone can retry unchanged deliveries and incoming receipts. Assign both **Finance** and **Warehouse** for priced overrides, missing delivery dates and stock-moving returns or transfer exceptions.
- **Roles made before `factory.inventory.valuation.manage`.** Entering costs and closing a period no longer come with `factory.inventory.configuration.manage`. Built-in roles update themselves. Add the key to every custom role, direct grant, delegated agent and extension principal that types a cost on a receipt, count, correction, production run or import, settles a cost basis, retries or dismisses a landed cost or priced exception, or closes a period. Quantities and stock posting are unchanged.
- Use [Production Execution](../production_execution/README.md#facade) for separate order control, correction, hold and import grants. A person with several duties may hold several roles.
- Commerce quotes call [the sales cost port](#sales-line-cost-port) as the salesperson with `commerce.sales.margin.view`. The production panel on a Commerce sales order uses the person's Factory floor read and order control grants. Core Products uses the person's Product Definition grants for the manufacturing panel. Check any Planning or integration actions that call Factory as a person against the same operation table. Commerce deliveries and returns and Supply Chain receipts, reversals, transfers and landed costs run asynchronously under the Inventory worker. Posting those events does not require giving inventory control to the sender.

Run `BILIBI_FACTORY_FIXTURE=disposable cargo run --bin job-roles` from the mounted walkthrough on a freshly migrated disposable database. It assigns the installed roles explicitly, moves a priced lot across locations, settles its cost basis, previews and closes a period, completes an operation, records floor work, checks the limits of each job, and checks that a Tenant Admin can maintain Engineering, Warehouse and Production accounts while Finance stays with Tenant Owner. Run `sales-line-cost` on another fresh database to check margin access.

## Inventory valuation and monthly closing

Inventory tracks stock value through a generic Weighted Average Date (WACD) cost ledger (`factory_inventory_cost_entries`) alongside the quantity ledger, without adding accounting-chart coupling or mutating earlier observations. Once any stock entry exists for a material, `update_material` refuses changing the currency code of that material so every cost entry for the item stays in one currency.

- **Money and rounding (Platform ADR 48).** A movement's value (`extended_cost`) is money: it is rounded once, half away from zero, to the decimals Core's currency list gives the material's currency, so stock value is a sum of amounts the ledger can post as they are. Unit costs are rates and keep up to 12 decimals. A typed `extended_cost` with more decimals than the currency is refused, never rounded, except a correction taking back exactly what one entry of the corrected transaction is booked at. A code the currency list does not hold keeps the column's 12 decimals. Each location's share of a material's value is split by quantity so the shares add up to the value.
- **Figures booked before this rule.** Booked entries are never rewritten. A recalculation or cost-basis settlement leaves such an entry as booked unless it moves by more than half a currency unit, and then changes it by whole units, dated in an open period (or, for a closed month, recorded as that month's recalculation run) like any other adjustment. A withdrawal that empties the pool takes what is left, including any finer remainder. The Closings page adds each total from the line values it shows, so where a balance is held from before this rule, a total on the page can differ by a minor unit or so from the saved total.
- **Operational costing at post time.** Receipts, production outputs and transform outputs accept an optional non-negative `unit_cost` or `extended_cost` on `StockLine` (one field per line). Receipts and standalone outputs with neither field are initially booked at zero cost. When an inflow gives `unit_cost` per native unit, PostgreSQL computes `extended_cost = round(abs(native_quantity) * unit_cost, places)` (signed to match `native_quantity`); when it gives `extended_cost`, PostgreSQL computes `unit_cost = round(extended_cost / abs(native_quantity), 12)`. A purchase receipt priced by its order line is valued the same way from the received quantity and order price, so it equals the bill line. A transform output with no explicit cost absorbs a quantity-proportional share of the valued input cost (`derived_transform`). Enter explicit costs for all outputs when they use different native units or the transform uses more than one currency. This rule applies to new postings. Closing still replays previously booked transforms under their original allocation rules. Transfers move stock between locations at the effective-date company-wide running average unit cost without changing company-wide total value (`transfer`). Consumptions and transform inputs issue stock from the effective-date company-wide WACD pool (`wacd_issue`), never from all-time remaining stock. A counted correction with both costs omitted takes the company-wide WACD rate per native unit at the count date under the posting lock. The rate is fixed for this count, including on replay. If no positive average is available, enter a cost. An explicit zero is accepted. Other correction lines require either a non-negative `unit_cost` per native unit or a non-negative `extended_cost` for the full line. The cost takes the sign of the quantity. The ledger saves the requested amount so recalculation starts with that amount even when the booked cost was capped at posting time. Posting and replay apply additions before withdrawals for a material within the correction, and withdrawals cannot take stock value below zero. Any withdrawal bringing company-wide on-hand stock at its effective date to zero clears that pool's remaining booked value to exact zero. When a posting can change the valuation of stock moved on the same day or later, or an open-period `record_cost_basis` settlement changes an inflow, Inventory locks company materials in deterministic ID order, recomputes WACD across the open window, and appends `revaluation` (`period_recalculation`) cost entries for affected materials (and downstream transform outputs) in the same audited transaction so subsequent open-period valuations and draws stay current immediately.
- **Landed and late invoice cost settlements.** When a supplier invoice, freight bill or batch cost sheet arrives after a receipt, production output or transform output was posted, `record_cost_basis` appends a `cost_basis` entry (`explicit`) carrying the delta between the settled inflow cost and the currently booked cost on that stock entry. Earlier rows never change, and repeating the same `request_id` with identical fields returns the original `CostEntry`.
- **Returns that follow their draws.** A custom job's return posted without a cost is priced from that job's draws of the same material (`src/posting_cost/offcuts.rs`) and marked `follows_draws` on its posting cost row. Both replays (open-period revaluation and monthly closing) price a marked return again from the draws' recalculated values, after the draws and in time order, rather than pooling it with the day's inflows. `factory_inventory_return_amounts` (migration 021) is the SQL copy of the posting rule, so change both together. A custom job's unpriced return of a material the job never drew is refused instead of booking stock at zero. A settled cost (`record_cost_basis`) or a correction of the return fixes its value. A typed cost is never marked, and returns booked before migration 021 keep their booked rate.
- **Sequential monthly closing and WACD recalculation.** Inventory uses `localization.timezone` in Base Settings until the first closing, then keeps the timezone saved on that closing. The saved timezone governs valuation dates and period locks. The company timezone can still change for other modules and display preferences. Only completed calendar months (`period_end < today` in the valuation timezone) can be previewed or closed; in-progress and future months are refused (`FuturePeriod`). Every `ClosingPreview` carries a canonical SHA-256 `preview_digest` covering its period, timezone, run lineage, currency totals, material lines, planned period adjustments and planned open-period revaluations. Submit the digest with `ClosePeriodRequest` or `factory.inventory.closing.record`. Inventory recomputes the preview under material locks and refuses with `ClosingPreviewChanged` if any reviewed figure changed. Use the authorized preview operation to review updated figures. Operational postings dated on or before any closed month are refused (`PeriodClosed`), whereas `record_cost_basis` into a closed month is accepted when `reason` explains the revision, marking the current closing run of that month (and any closed later months) as needing recalculation. On each calendar day inside the month, `factory_inventory_calculate_period_wacd` pools receipts, standalone outputs, and explicit or settled transform outputs at their booked inflow costs. It also pools positive corrections of receipts, standalone outputs or earlier-day transactions when the correction has no withdrawal of the same material. It then walks the remaining same-day transactions (`transform`, `transfer`, `consumption`, and `correction`, including two-sided corrections) and posted `landed_cost` adjustments in chronological `(effective_at, sort_order, settle_order, id)` order (transactions before same-timestamp landed costs, with landed costs ordered by settlement), recomputing weighted-average unit costs in PostgreSQL `numeric(36,12)` / `numeric(48,12)` and emitting append-only `period_adjustment` entries only where booked costs differ from recalculated WACD costs (including `cost_of_goods_sold` variance adjustments when available stock or reversal pool value falls below a landed cost's absorbed share). Before closing a month, close any earlier month with stock activity and recalculate any earlier closing that needs it (`PriorPeriodOpen`, `PriorPeriodNeedsRecalculation`). You can close a skipped empty month after a later month, which marks the later runs for recalculation. Recalculating a closed month requires a `note` and records a new immutable run (`run_number + 1`) that supersedes the prior run while preserving earlier runs and lines. A closing whose figures are already current refuses another run (`PeriodAlreadyClosed`). The first closing reviews open-period costs under the timezone it will save. Later closings review open-period costs affected by the closing basis. Each closing saves the reviewed material titles and unit names and statuses. Closings are strictly append-only with no reopen path.

- **Posting after a late settlement.** If you settle or revise a cost in a closed month, recalculate the affected closings before posting movements for the affected materials. The posting guard includes outputs linked through transforms, including explicitly priced outputs. Inventory returns `PostingNeedsRecalculation` with the earliest closing to recalculate. Valuation reads and closing previews remain available. A valuation read can reflect the settlement before all related movements have been recalculated.

Run `BILIBI_FACTORY_FIXTURE=disposable DATABASE_URL=postgres://… cargo run -p bilibi-factory-inventory --example valuation-walkthrough` against an empty disposable PostgreSQL 18 database to verify multi-material, multi-month WACD valuation, back-dated receipts, multi-stage transform cost absorption, cost-basis settlements, cascading recalculation runs, agent operation parity and database append-only triggers. To inspect `/factory/valuation` and `/factory/closings` in a browser, run `BILIBI_FACTORY_FIXTURE=disposable DATABASE_URL=postgres://… APP_ORIGIN=http://localhost:3020 BIND_ADDR=127.0.0.1:3020 cargo run -p bilibi-factory-inventory --example valuation-pages` (set `SEED_VALUATION_DEMO=empty` for empty states).

## Accounting events (Finance subscriber contract)

Factory Inventory publishes durable, versioned Base domain events (`base/events`) inside the same `MutationTransaction` as every non-zero `factory_inventory_cost_entries` write (`posting`, `cost_basis`, `revaluation`, `period_adjustment`, `landed_cost`). It does not depend on Finance crates or read Finance tables, and Finance never needs to call back into Factory to post or summarise valued movements.

### Event types, ordering and idempotency

| Event name | Version | When recorded |
| --- | --- | --- |
| `factory/inventory.cost_posted` | `1` | Non-zero `posting` entries for `receipt`, `transfer`, `consumption`, `output` and `transform`, plus non-zero `cost_basis`, `landed_cost`, `revaluation` and `period_adjustment` entries |
| `factory/inventory.cost_reversed` | `1` | Non-zero `posting` entries for `correction` transactions (`corrects_transaction_id IS NOT NULL`), including purchase receipt reversals, count adjustments and production corrections |

- **Idempotency key (`Event::key` and payload `movement_id`).** `cost_entry:<cost_entry_id>`, unique 1:1 with `factory_inventory_cost_entries.id`. Subscribers can deduplicate directly on `Event::key` or `movement_id`.
- **Ordering subject (`Event::subject`).** `material:<company_id>:<item_id>`. Because Factory writes under the material row lock, all cost postings, reversals, cost-basis settlements, revaluations and closing adjustments for one material are delivered in recording order while unrelated materials deliver concurrently.
- **Zero-valued postings.** A `posting` row with `extended_cost = 0` (such as an unpriced receipt) emits no event; the subsequent `record_cost_basis` settlement emits `factory/inventory.cost_posted` carrying the valued delta.
- **Internal transfers.** Each leg of a `transfer` emits its own `factory/inventory.cost_posted` event (`-amount` at the source location and `+amount` at the destination location) so Finance can post inter-cost-center reclassifications or net legs whose dimensions match.
- **1:1 cost-ledger reconciliation.** Because every non-zero row in `factory_inventory_cost_entries` (including open-period `revaluation` and month-end `period_adjustment` incremental deltas) emits exactly one event, the sum of `amount` across all emitted events for a material and currency equals the material's WACD cost ledger total at every point in time. An amount valued under the Money and rounding rule is already in its currency's units, so a ledger that posts such amounts keeps the same total. Some amounts can carry up to 12 decimals, so do not assume an exact match for them: a withdrawal that empties a pool holding a finer remainder from before the rule, a correction taking back exactly what an entry booked before the rule holds, and any amount in a code the currency list does not hold.

### Payload shape (version 1)

Every `factory/inventory.cost_posted` v1 and `factory/inventory.cost_reversed` v1 payload is a JSON object with exact decimal strings (never floats) for quantities, unit costs and amounts:

| Field | Type | Meaning |
| --- | --- | --- |
| `movement_id` | string | Stable idempotency id, `cost_entry:<cost_entry_id>` |
| `cost_entry_id` | integer | `factory_inventory_cost_entries.id` |
| `company_id` | integer | Company owning the movement |
| `transaction_id` | integer | `factory_inventory_transactions.id` |
| `transaction_entry_id` | integer | `factory_inventory_transaction_entries.id` |
| `movement_kind` | string | One of `receipt`, `sales_return`, `transfer`, `delivery_issue`, `production_consumption`, `consumption`, `production_output`, `transform_input`, `transform_output`, `count_adjustment`, `correction`, `cost_basis_adjustment`, `revaluation`, `period_adjustment` |
| `transaction_kind` | string | Underlying ledger transaction kind (`receipt`, `transfer`, `consumption`, `output`, `transform`, `correction`) |
| `entry_kind` | string | Cost ledger row kind (`posting`, `cost_basis`, `revaluation`, `period_adjustment`, `landed_cost`) |
| `cost_source` | string | Cost basis (`explicit`, `derived_transform`, `wacd_issue`, `transfer`, `period_recalculation`, `landed_cost`) |
| `item_id` | integer | Item master ID |
| `sku` | string | Material SKU |
| `lot_id` | integer or null | `factory_inventory_identities.id` when the line carries a lot or unit identity |
| `lot_code` | string or null | Identity code when present |
| `lot_kind` | string or null | `lot` or `unit` when present |
| `quantity` | decimal string | Signed native quantity (`0` for `cost_basis`, `landed_cost`, `revaluation` and `period_adjustment` rows) |
| `native_unit_code` | string | Material native unit code |
| `unit_cost` | decimal string | Unit cost per native unit in `currency_code` |
| `amount` | decimal string | Signed valued amount (`extended_cost`) in `currency_code` |
| `currency_code` | string | Three-letter ISO 4217 currency code |
| `effective_date` | string | `YYYY-MM-DD` in the company's valuation timezone (`c.effective_at` when set, otherwise the transaction's `effective_at`) |
| `period` | string | `YYYY-MM` (closing period for `period_adjustment`, otherwise derived from `effective_date`) |
| `closing_id` | integer or null | `factory_inventory_closings.id` for `period_adjustment` rows |
| `closing_run_number` | integer or null | Closing run number (`1` for initial close, `2+` for recalculation) |
| `account_role` | string | Inventory asset role: `raw_material`, `work_in_progress`, or `finished_goods` |
| `counterpart_role` | string | Offsetting account role: `goods_received_not_invoiced`, `work_in_progress`, `cost_of_goods_sold`, `variance`, or `inventory_transfer` |
| `cost_center` | string or null | For production movements and non-counted corrections of production movements: `work_centre_ref`, then the root transaction's `work_centre_ref`, then the location's `cost_center`; for counted corrections: `work_centre_ref` when present, then the location's `cost_center`; otherwise the location's `cost_center` |
| `source_reference` | object | `{ request_id, evidence, reason, posting_authority, shipment_ref, order_or_batch_ref, operation_execution_ref }` |
| `analytical_dimensions` | object | `{ location_id, location_code, location_cost_center, work_centre_ref, order_or_batch_ref, operation_execution_ref, shipment_ref, destination_ref, output_role }` |

`factory/inventory.cost_reversed` v1 adds three fields:

| Field | Type | Meaning |
| --- | --- | --- |
| `reverses_transaction_id` | integer | `corrects_transaction_id` of the reversed/corrected transaction |
| `reverses_movement_id` | string or null | `cost_entry:<id>` of the original non-zero `posting` cost entry when a unique matching `(material_id, location_id, identity_id)` entry exists on `reverses_transaction_id` |
| `reversal_reason` | string | Recorded correction/reversal reason |

### Account role resolution and sign convention

- **Sign convention.** Positive `amount` increases the inventory asset (`debit account_role`, `credit counterpart_role`); negative `amount` decreases the inventory asset (`credit account_role`, `debit counterpart_role`).
- **Inventory asset role (`account_role`).** Resolved in order: (1) `material.inventory_role` per-material override, (2) `material_type.inventory_role` group default, (3) fallback `finished_goods` when the item is linked in `factory_inventory_finished_yields`, otherwise `raw_material`.
- **Counterpart role (`counterpart_role`).** When `factory_inventory_cost_entries.counterpart_role` is set explicitly on the cost entry, that role takes precedence; otherwise it is derived from the underlying movement:

| Underlying movement | `counterpart_role` |
| --- | --- |
| `receipt` (and `cost_basis` / `revaluation` / `period_adjustment` on a receipt) | `goods_received_not_invoiced` (`cost_of_goods_sold` for `sales_return` receipts) |
| `landed_cost` entries | `goods_received_not_invoiced` (full settled amount) and `variance` (issued-share offset) |
| `revaluation` / `period_adjustment` adjusting a landed cost's absorbable share | `cost_of_goods_sold` |
| `consumption` from a delivery deduction or shipment (`delivery_issue`) | `cost_of_goods_sold` |
| `consumption` with production authority/context (`production_consumption`) | `work_in_progress` |
| `output`, `transform` input and `transform` output | `work_in_progress` |
| `transfer` (each leg) | `inventory_transfer` |
| Counted `correction` (`count_adjustment`) or ordinary manual `consumption` | `variance` |
| Non-counted `correction` (e.g. purchase receipt reversal, production correction) | Matches the root corrected transaction's `counterpart_role` |

Run `BILIBI_FACTORY_FIXTURE=disposable DATABASE_URL=postgres://… cargo run -p bilibi-factory-inventory --example accounting-events-walkthrough` against an empty disposable PostgreSQL 18 database to verify every costed movement kind, reversals, transfers, zero-cost skips, cost-basis settlements, open-period revaluations, monthly closing and recalculation adjustments, and 1:1 cost-ledger reconciliation.

## Sibling callers

`get_item_on`, `get_material_on`, `get_unit_on`, `get_conversion_on` and
`trace_backward_on` read through a caller's PostgreSQL client or transaction
with the same capability and scope checks as the pooled reads. Use them while
holding a mutation's company lock, since acquiring a second connection could
exhaust the pool with concurrent writers.
`normalize_property_definitions` and `validate_property_values` expose the
shared property contract through Inventory, without exposing private helpers.
`get_identity_last_added_on` reads when an identity last received stock, on a
caller's client, for hold ages; `get_import_identity_last_added_on` is its
import-sealed form, checking only the import grant like the other `get_import_*`
reads.
`get_production_transaction_on` reads a transaction inside a sibling's already
authorized write without `configuration.view`: it takes the module's registered
`PostingAuthority`, checks the live company and returns only a transaction that
authority posted. `order_cost_summary_on`, `wip_relief_basis_on`,
and `has_finished_yield_for_authority_on`
give a sibling production module holding a connection or registered
`PostingAuthority` exact PostgreSQL order cost totals, the open date for WIP relief and finished-yield checks without opening a second pool connection. `order_output` takes a registered `PostingAuthority` (checking `factory.inventory.configuration.view`), the order reference and optional product ID, the traveller target quantity and unit code, and linked `OrderOutputWastage` rows to return exact PostgreSQL recorded and outstanding quantities across runs, preferring the product's finished yield when present and netting signed correction chains and output-side wastage.

For a live custom job, pass `custom_job = true` to `record_output_on` or `record_transform_on`. Inventory prices unpriced returns against that order’s remaining draws of the same material, including the current run, under the posting lock. Explicit outputs consume their quantity and value first. Automatic returns cannot exceed what is left. An undrawn material in a transform follows ordinary output costing; on an output-only run, a material the job never drew (including the finished item) is refused unless the output has an explicit cost, saying to record the draw first or enter the output's cost.

## Settings

| Key | Scopes | Default |
| --- | --- | --- |
| `factory.inventory.item_statuses` | tenant, company | none: any non-blank status is accepted; a new item without one is `ACTIVE` |
| `factory.inventory.default_currency_code` | tenant, company | none: each item names its own currency |
| `factory.inventory.delivery_location_code` | tenant, company | none: deliveries of stocked goods wait until you set a location code |
| `factory.inventory.receiving_location_code` | tenant, company | none: purchase receipts without a named location land in receiving exceptions until set |
| `factory.inventory.return_location_code` | tenant, company | none: tracked sales returns wait in return exceptions until set |

The vocabulary and the currency are a company's configuration, never
Inventory's. Statuses are an ordered list of distinct, unpadded, non-blank
strings (the first is the default); a currency is three upper-case letters.
The finished-goods issue, purchase receiving and sales return locations are location codes of
1 to 64 characters, unpadded and upper case, or none.

## Menu

Stock (`/factory/stock`), Lots (`/factory/lots`), Materials (`/factory/materials`) and Valuation (`/factory/valuation`) sit under Production, and the `production.settings`
group ("Settings", under Production) holds Units (`/factory/units`); the inventory lists need `factory.inventory.configuration.view`. Valuation and Period closings need `factory.inventory.valuation.view`. Open Period closings from Valuation.
Sibling Factory modules contribute their
own menu items under `production` and `production.settings` (see
[`product_definition/README.md`](../product_definition/README.md) and
[`production_execution/README.md`](../production_execution/README.md)).

## Pages

Every route under `factory/inventory.pages` supports framing. Stock shows receiving exceptions to valuation readers and stock posters. Return and landed cost exceptions still require valuation access. Each action checks its own permissions. Each write event submits its [shared operation](#agent-operations) through `PageContracts`. The operation and its owner check write access when the event runs.

| Route | Operation | What it does |
| --- | --- | --- |
| `/factory/units` | `units` | list; New unit, Edit (name only; the code is fixed), Retire |
| `/factory/material-types` | `material_types` | list; New type, Edit, Retire; optional default `Inventory role` and JSON property definitions |
| `/factory/materials` | `materials` | list with a Company column and filter, search on SKU or name, and pages of 25, 50 or 100 over every match. New material (item, native unit, type, optional `Inventory role` override, lot-tracked toggle, JSON values), Edit, Retire |
| `/factory/conversions` | `conversions` | materials table with search and pages of 25, 50 or 100 over every match, then the picked material's versions table. The publish modal searches units |
| `/factory/valuation` | `valuation` | WACD stock valuation balances (with cut-off date and location breakdown), append-only cost ledger tab, and Settle cost basis modal calling `factory.inventory.cost_basis.record` via `PageContracts` |
| `/factory/closings` | `closings` | live monthly WACD closing and recalculation preview, Close period / Post recalculation modal calling `factory.inventory.closing.record` via `PageContracts`, and immutable closing-run inspection |
| `/factory/stock` | `stock` | movement list (`Movements` tab) with search, kind filter and pages of 25, 50 or 100 over every match (the total counts every match), the `Receiving exceptions` tab for Supply Chain purchase receipts, the `Transfer exceptions` tab for Supply Chain warehouse transfer order events, the `Sales return exceptions` tab for Commerce sales returns (retry, manual resolution, `Sales return location` configuration and dismissal), and the `Landed cost exceptions` tab for Supply Chain landed cost events (retry and dismissal). Each exception tab searches and pages every match, and its resolve and location modals search materials, locations, units and lots. Receive stock, Transfer stock, Issue stock and Record a count call `receipt.record`, `transfer.record`, `consumption.record` and `correction.record`; the material, lot and movement choosers search every record. A new location calls `location.create` (with optional default `cost_center`). Production output and transforms are listed and posted on the shop floor. A receipt sends quantity, location, source reference, an optional lot or unit code and an optional unit cost, and does not send a weigh ticket. A count that leaves the lot or unit blank uses the unidentified quantity at that material and location as the book |
| `/factory/stock/{id}` | `movement` | one movement, its corrections and its balance; Count, transfer and issue use the same contracts. The form presets location and identity from the first positive stock entry, or from the first stock entry when every stock leg is a draw |
| `/factory/lots` | `lots` | lot and unit list with a Company column and filter, search, kind and status filters and pages of 25, 50 or 100 over every match (the total counts every match). Status is available or depleted from stock positions. A receipt on Stock can create an identity; production output and transforms create theirs on the shop floor |
| `/factory/lots/{id}` | `lot` | one identity, its positions, draws and traces; transfer, issue and count use the same contracts as Stock |

Lists are `FlexTable` over built-in `ListColumns` (column settings, drag
reorder, row height, compact rows). Units and material types have no sort,
filter or pager. Conversions search and page the
material list. Materials, Stock Movements, the Stock exception tabs,
`/factory/lots` and `/factory/valuation` support search and pagination.
[Delivery shortages](#delivery-issues) and `/factory/closings` support pagination.
Bilimbi's `data-confirm` on Retire is a
`ConfirmDialog` ("Retire this unit?", "…material type?", "…material?"). Flash
and alert texts, element IDs and labels on the configuration pages are Bilimbi's. Every page
needs a desk: without one the host says "No desk assigned yet" and who can
assign one. The Stock, Lots and Materials lists can show every company where
the person has a desk and the permission. When Movements is
filtered to another company, switch your desk to that company before posting
stock or adding a location.

### History

Every page declares a History in `src/history.rs`
(`bilibi_authz::page_history!`); the host puts the control on the title row.
It opens to whoever may make that page's changes at the desk company, without
the audit permission. A view-only person, another company and another tenant
are refused. Units, material types, materials, conversions, valuation,
closings and Stock have it. Valuation, closings and cost fields also need the
valuation permission. A movement or lot never changes and the Lots list only
filters, so those three pages have none.

## Schema

Migration `factory-inventory-001-units-locations`: `factory_inventory_units`
(with retirement) and `factory_inventory_locations`, each keyed to a company of
the row's tenant, with a unique code per company. A row keeps its company and
code for good, and a retired unit stays retired, enforced by trigger.

Migration `factory-inventory-004-genealogy`: `factory_inventory_identities`
(kind, code unique per material, dimensions checked to `width`/`length`/
`thickness` on a unit only) and `factory_inventory_genealogy_links`, both
append-only, and `identity_id` on transaction entries. An entry's identity
must be of its own material and only a stock entry names one; a link's input
and output entries must belong to its own transaction. All by composite keys.

Migration `factory-inventory-002-catalog`: `commerce_inventory_items`,
`factory_inventory_material_types`, `factory_inventory_materials` and
`factory_inventory_unit_conversions`. Every reference is composite with
`company_id`, so a row only names records of its own company. Triggers keep an
item's company and SKU, a material's item, native unit and type, and keep
anything retired retired; a check keeps a material without a type free of
values. Conversion rows are append-only (UPDATE, DELETE and TRUNCATE are
refused) and never name the material's native unit. The adopted Belimbing
defaults for status (`draft`) and currency are not carried: both come from
the company's settings or the request.

Migration `factory-inventory-006-delivery-deductions`: `factory_inventory_finished_yields` (one row per company and product, one row per company and item, append-only) and `factory_inventory_delivery_deductions` (one row per company, delivery and line, and one row per company and event key). A deduction may set `transaction_id` once, from empty to the consumption that posted it, and then changes nothing. The product id is opaque: it is not a foreign key to Core.

Migration `factory-inventory-005-valuation`: `factory_inventory_closings`, `factory_inventory_closing_lines` and `factory_inventory_cost_entries`, plus the in-memory `factory_inventory_calculate_period_wacd` PL/pgSQL function. All three tables carry `tenant_id` and `company_id` with composite foreign keys to `companies(tenant_id, id)` and company-local records, a `BEFORE INSERT` stock-entry ownership trigger on `factory_inventory_cost_entries`, and strictly append-only UPDATE/DELETE/TRUNCATE triggers (`factory_inventory_ledger_refuse_change`); `factory_inventory_closings` links superseding runs through `supersedes_closing_id` and derives `superseded_by_closing_id` on read. A partial unique index enforces at most one `posting` cost entry per stock transaction entry while permitting later `cost_basis`, `revaluation` and `period_adjustment` entries against that same stock entry.

Migration `factory-inventory-007-receiving-receipts`: adds `lot_tracked` to `factory_inventory_materials`, adds `UNIQUE(company_id, id)` on `factory_inventory_identities`, and creates `factory_inventory_purchase_receipts` (keyed by company and `event_key`, and company, `receipt_id`, and `line_number`). Snapshot columns are immutable once inserted and settled rows (`posted`, `acknowledged`, `cancelled`) are frozen by trigger (`factory_inventory_purchase_receipt_freeze`); deletion and truncation are refused.

Migration `factory-inventory-008-accounting-events`: adds nullable `inventory_role` (`raw_material`, `work_in_progress`, `finished_goods`) to `factory_inventory_material_types` and `factory_inventory_materials`, and nullable `cost_center` (trimmed, 1–64 characters) to `factory_inventory_locations` for durable accounting event classification and analytical attribution.

Migration `factory-inventory-009-warehouse-transfers`: creates `factory_inventory_warehouse_transfers` (keyed by company and `event_id`, and company and `event_key`) for Supply Chain warehouse transfer order event state and exception tracking. Snapshot columns are immutable once inserted and settled rows (`posted`, `acknowledged`) are frozen by trigger (`factory_inventory_warehouse_transfer_freeze`); deletion and truncation are refused.

Migration `factory-inventory-010-delivery-deduction-retry`: makes `location_id` nullable on `factory_inventory_delivery_deductions`, adds `unit_code`, `last_error`, `error_message`, `updated_at`, and a partial pending index (`WHERE transaction_id IS NULL`), and updates `factory_inventory_delivery_deduction_freeze` so unposted rows stay retryable (by later retry events or worker retries) while rows with `transaction_id` set remain completely frozen. On a database that already holds deductions, the `-before` and `-after` versions declared around it keep them: each gets its `unit_code` from its conversion unit, or the material's native unit, and `updated_at` from `created_at`.

Migration `factory-inventory-011-sales-returns`: creates `factory_inventory_sales_returns` (keyed by company and `event_key`, and company, `return_id` and `line_number`) for Commerce `commerce/sales.return_received` intake, lot/cost traceability back to `delivery_transaction_id`, and return exception resolution. Snapshot columns are immutable once inserted and settled rows (`posted`, `acknowledged`) are frozen by trigger (`factory_inventory_sales_return_freeze`); deletion and truncation are refused.

Migration `factory-inventory-012-landed-costs`: extends `factory_inventory_cost_entries` with `effective_at`, `counterpart_role` and `landed_cost_event_id`, adds `landed_cost` to `entry_kind` and `cost_source`, updates `factory_inventory_calculate_period_wacd` to apply landed cost adjustments in chronological settlement order (excluding same-day future inflow value from reversal caps and emitting `cost_of_goods_sold` variance adjustments when available stock falls below the absorbed share), and creates `factory_inventory_landed_costs` (keyed by company and `event_id`, `event_key`, and `(landed_cost_id, receipt_line_id)`) with snapshot immutability and settlement-freeze triggers (`factory_inventory_landed_costs_freeze`).

Migration `factory-inventory-014-stock-money-rounding`: replaces functions only and changes no booked entry. It adds `factory_inventory_stock_value` and replaces `factory_inventory_calculate_period_wacd` with one that takes each currency's decimals, so recalculation rounds as posting does (see "Money and rounding" under [valuation](#inventory-valuation-and-monthly-closing)).

Migration `factory-inventory-015-delivery-deduction-lots`: adds nullable `lots` (`jsonb` array of `{lot_code, quantity}`) to `factory_inventory_delivery_deductions` so `commerce/sales.delivery_delivered` lines can name explicit lot allocations while rows with `lots IS NULL` resolve oldest available lots first.

Migration [`factory-inventory-016-sales-return-movements`](migrations/016-sales-return-movements.sql) links full-undo corrections to their [sales return](#sales-returns) within the same tenant and company. Existing movements retain their original transaction and request IDs.

Migration [`factory-inventory-018-order-stock`](migrations/018-order-stock.sql) indexes the company and sales order on delivery deductions for the Stock panel.

Migration [019](migrations/019-purchase-returns.sql) admits purchase returns to the receipt queue and indexes waiting returns. It preserves existing receipt snapshots.

Migration [`factory-inventory-022-replay-day-maps`](migrations/022-replay-day-maps.sql) replaces `factory_inventory_calculate_period_wacd` and changes no booked entry or figure. The replay fills each day's recalculated entry costs in a map of its own and joins it to the period's once, because `jsonb_set` copies the whole map it writes to and one map for the period made a closing preview grow with the square of its stock entries. `replay-proof` (`fixtures/walkthrough`) compares it with migration 021's function.
