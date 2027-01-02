# bilibi-dom-factory

Factory Domain for [Bilibi](https://github.com/BelimbingProject/bilibi): Inventory,
Product Definition and Production Execution. It is one
optional, independently versioned repository that a manufacturing adopter
mounts into a Bilibi checkout; it does not build on its own. It is the Rust
port of Bilimbi's [`b-dom-factory`](https://github.com/BelimbingProject/b-dom-factory),
with the same module IDs, capability keys, table names and wording.

| Module | Descriptor ID | Crate | State |
| --- | --- | --- | --- |
| [`inventory/`](inventory/README.md) | `factory/inventory` | `bilibi-factory-inventory` | units, stock locations and item settings (X0); item catalog (XI1); audited Material Transaction ledger, weighed receipts, transfers, consumption, corrections and stock reads (XI2); lot and unit genealogy, transforms, balances and the production posting authority (XI3); agent operations for locations, postings, stock, transaction and genealogy reads (H5); the Inventory configuration pages (XI4); Stock and Lots pages for receipts, transfers, issues, counts and lot status (`/factory/stock`, `/factory/lots`); Weighted Average Date (WACD) inventory valuation, cost-basis settlements, append-only monthly period closings, their agent operations, and the Valuation & Period Closings pages (`/factory/valuation`, `/factory/closings`); delivered finished goods deduct stock from the configured issue location; Commerce sales returns restock returned goods into the dedicated Sales return location with delivery-cost or WACD valuation, lot-tracked return identities and exceptions; Supply Chain purchase receipts post stocked receipts, lot identities, reversals and exceptions; Supply Chain warehouse transfer orders move stock through in-transit locations with lot preservation, transit variance adjustments and exceptions; Supply Chain landed costs and reversals revalue on-hand stock into WACD and post already-issued shares to variance with open-period clamping and exceptions; durable versioned accounting events (`factory/inventory.cost_posted` and `factory/inventory.cost_reversed`) |
| [`product_definition/`](product_definition/README.md) | `factory/product_definition` | `bilibi-factory-product-definition` | resource types, resources, the manufacturing definition of a Core product and immutable formula/routing revisions with BOM properties (XD1); Resource types and Resources pages, guided visual Formula & Routing editor on the Core product panel (XD2), and full read/reviewed safe-write operation contracts |
| [`production_execution/`](production_execution/README.md) | `factory/production_execution` | `bilibi-factory-production-execution` | production orders with lifecycle transitions and live/import operation completion posted atomically through Inventory, with material hold rules and overrides (XP1); shop-floor capture, traces, yield and traveller PDFs (XP2); Shop floor and configuration pages (XP3/XP4); reviewed production operations (H6); Production Orders lifecycle UI (`/factory/orders`, `/factory/orders/{id}`) with `EMBEDS` record slots (`factory/production_order`) and public `get_order_traveller` facade read; custom make-to-order jobs, standalone or from a confirmed sales order line, with their Work in Progress relief; line faults from a person or a connected sensor, with the technician alerted (`/factory/faults`) |

Factory declares no dependency on any other Domain container, and no Domain
depends on it; modules inside it depend on each other only through their
facades (see [`AGENTS.md`](AGENTS.md)).

## Mount

Clone this repository into a Bilibi checkout at `apps/domains/factory` (a real
checkout, never a symlink), then work from the Bilibi root:

```sh
git clone https://github.com/BelimbingProject/bilibi-dom-factory.git apps/domains/factory
python3 scripts/discover-modules.py
cargo build -p bilibi-web
```

Discovery reads [`bilibi.container.toml`](bilibi.container.toml); no list names
the container. Removing the folder removes Factory's code from the next build
and keeps its data. The mount, naming, composition and pinning rules are in the
Platform's `apps/domains/AGENTS.md`.

## CI

[`.github/workflows/ci.yml`](.github/workflows/ci.yml) is the Platform's
reference Domain workflow. It checks out Bilibi at the revision in
[`.github/bilibi-revision`](.github/bilibi-revision), mounts this repository
and runs `scripts/domain-ci.sh`: discovery, the committed-CSS check, `cargo
fmt`, `clippy -D warnings`, the locked release build, `migrate`,
`seed-production`, and a boot that loads `/`. Reproduce it locally with the
container mounted and `DATABASE_URL` on an empty PostgreSQL 18 database:

```sh
DATABASE_URL=postgres://… ./scripts/domain-ci.sh
```

Bump `.github/bilibi-revision` to build against a newer Platform.

The workflow also builds and runs the Inventory walkthrough (including the
Material Transaction ledger), genealogy, Stock/Lots pages, job-shop orders and
landed costs after the gates, each on a freshly migrated database of its own,
with `BILIBI_ENV=development` and `BILIBI_FACTORY_FIXTURE=disposable`. It then
runs `replay-proof` on the genealogy, job-shop and landed-cost ledgers: migration
`factory-inventory-022`'s valuation replay must answer what 021's did. The other
binaries in `fixtures/walkthrough` keep their focused manual commands described
below.

## Walkthrough fixture

[`fixtures/walkthrough`](fixtures/walkthrough/src/main.rs) is not a module and
not product data: discovery skips `fixtures/`, and it is a member of the
Platform workspace through an Inventory dev-dependency so the mounted gates
lint it and CI builds its binaries with the app. On a disposable, freshly
migrated database it installs the Platform walkthrough fixture and then drives
the Inventory facade as real signed-in accounts, printing every outcome and
refusal. It asserts nothing; read the output.

```sh
cargo run -q -p bilibi-web -- migrate        # from the Bilibi root, DATABASE_URL set
cd apps/domains/factory/fixtures/walkthrough
BILIBI_FACTORY_FIXTURE=disposable BILIBI_ENV=development cargo run
```

Set `CARGO_TARGET_DIR` to share build output with the Platform. The fixture
creates its own data; production installs seed only the
`factory.production_order` Workflow flow (`factory-production-order-flow-v1`)
and no sample business records.

XI2's walkthrough includes concurrent withdrawals and retries, conversion
version preservation, weighed receipts, signed corrections, stock retirement,
permission and company isolation, and PostgreSQL's append-only and deferred
balance refusals. Receipts, transfers, issues, counts and lot status also have
pages at Production → Stock and Production → Lots; run
`BILIBI_FACTORY_FIXTURE=disposable cargo run --bin stock-pages` on a freshly
migrated disposable database to drive those pages through the same contracts.
`BILIBI_FACTORY_FIXTURE=disposable cargo run --bin delivery-issues` publishes
`commerce/sales.delivery_delivered`, runs the subscriber and its handoff, and
checks the finished-goods issue location setting and the
[delivery shortages report](inventory/README.md#delivery-issues) in Stock and
the agent API, including removal after posting. It exits nonzero when a check fails.
`BILIBI_FACTORY_FIXTURE=disposable cargo run --bin purchase-receipts` publishes
`supply_chain/receiving.goods_received` and `receipt_reversed`, exercises
optional `supply_chain/purchasing.order_line` port lookup, lot-tracked
identities, reversals, receiving exceptions, agent plans, and the Stock
exceptions tab. It exits nonzero when a check fails.
`BILIBI_FACTORY_FIXTURE=disposable cargo run --bin warehouse-transfers` publishes
`supply_chain/warehouse.shipment_shipped`, `receipt_received` and `order_closed`,
verifies in-transit stock, lot preservation, WACD valuation, per-leg and
variance cost events, held exceptions, retries, agent plans, and the Stock
transfer exceptions tab. It exits nonzero when a check fails.
`BILIBI_FACTORY_FIXTURE=disposable cargo run --bin sales-returns` publishes
`commerce/sales.return_received`, verifies the dedicated Sales return location,
delivery-cost and WACD valuation, lot-tracked return identities, damaged/inspection
exceptions, idempotency, AI contracts, and the Stock return exceptions tab. It
exits nonzero when a check fails.
`BILIBI_FACTORY_FIXTURE=disposable cargo run --bin landed-costs` publishes
`supply_chain/receiving.landed_cost_posted` and `landed_cost_reversed`,
verifies WACD / variance splits, reversals, back-dated outflows, closed-period
clamping, currency conversion, exceptions, 1:1 accounting event reconciliation,
and the Stock landed cost exceptions tab. It exits nonzero when a check fails.
`BILIBI_FACTORY_FIXTURE=disposable cargo run --bin stock-rounding` checks that
every stock movement is booked in its currency's units (MYR, JPY and KWD), so
stock value and the amounts sent to the ledger agree, and that a closing adds no
rounding adjustment. It exits nonzero when a figure differs.
`BILIBI_FACTORY_FIXTURE=disposable cargo run --bin sales-line-cost` asks the
[sales line cost port](inventory/README.md#sales-line-cost-port) as a salesperson
with only the margin right: as-of valuations, unit conversions, unmapped
products, unpriced stock, a company the caller has no desk at, and callers
without the right. It exits nonzero when an answer differs.

For XI3, use a separate freshly migrated disposable database and run
`BILIBI_FACTORY_FIXTURE=disposable cargo run --bin genealogy`. It registers a
fixture Factory module, `factory/walkthrough`, as the posting authority (as
Bilimbi's tests declare `TestPostingAuthority`) and checks identities with
dimensions, transforms with per-unit variance, traces, draws, corrections,
per-unit and cross-unit balances, the authority registry's boot refusals,
access and PostgreSQL refusals; it exits nonzero on an unexpected result.

For XD2, the pages: on a separate freshly migrated disposable database run
`BILIBI_FACTORY_FIXTURE=disposable APP_ORIGIN=http://localhost:3020 BIND_ADDR=127.0.0.1:3020 cargo run --bin product-definition-pages`
from the same fixture folder. It installs the fixture accounts, one unit and two
items, and serves the composed app; sign in at `http://localhost:3020` (use
`localhost`, the origin the session cookie is issued for) as
`manager@example.test` (manages) or `viewer@example.test` (reads), password
`bilibi-dev`, and open Production → Resources, or
`/factory/resource-types`. Create a goods product on Administration → Products
and open it to use the Factory panel for its formulas and routings.

For XD1, use a separate freshly migrated disposable database and run
`BILIBI_FACTORY_FIXTURE=disposable cargo run --bin product-definition` from
the same fixture folder. This binary checks its runtime outcomes and exits
nonzero on unexpected results. It covers typed properties, publication and
concurrent version allocation, exact selection, retirement, authorization,
tenant/company isolation, SQL immutability and audit records.

For H5, use a separate freshly migrated disposable database and run
`BILIBI_FACTORY_FIXTURE=disposable cargo run --bin agent-operations` from the
same fixture folder. It signs in as real accounts and drives Inventory's agent
operations through the registry and the reviewed safe-write plan service:
discovery by a manager and a viewer, location creation, receipts (a converted
unit, a lot, a weigh ticket), replays and request-id conflicts, transfers,
consumption refused for insufficient stock, a review outrun by a later
posting, a grant revoked between review and commit, a signed correction, the
transaction, balance and genealogy reads, and another tenant's refusal. It
checks each outcome and exits nonzero on an unexpected one; plan codes are
never printed. With `BILIBI_FACTORY_API=http://127.0.0.1:3012` set and the
composed app running against the same database (`BIND_ADDR=127.0.0.1:3012
APP_ORIGIN=http://localhost:3012 bilibi-web run`), it ends by approving a real
OAuth device grant and driving search, a refused direct write, a plan review,
its commit and a refused replay through `/api/v1`.

`BILIBI_FACTORY_FIXTURE=disposable cargo run --bin order-acceptance` checks
[accepting an imported order as local work](production_execution/README.md#accepting-an-imported-order):
who may accept, retries, withdrawal, stale screens, concurrent decisions, and
the finished job's stock. It exits nonzero when a check fails.

See the [page parity walkthrough](fixtures/walkthrough/README.md#page-parity) for the shared Inventory page and AI Connect writes.

`BILIBI_FACTORY_FIXTURE=disposable cargo run --bin history-pages`, after
`production-execution` and `shop-floor` on their database, checks who sees each
page's History: an editor without the audit permission, a view-only person,
another company and another tenant. It exits nonzero when a check fails.

For XP1, use a separate freshly migrated disposable database and run
`BILIBI_FACTORY_FIXTURE=disposable cargo run --bin production-execution` from
the same fixture folder. It checks its runtime outcomes and exits nonzero on
unexpected ones: orders, live and imported completion posted through the
Inventory authority, idempotent and concurrent retries, atomic rollback, hold
rules and overrides, authorization, SQL immutability and audit. See
[`production_execution/README.md`](production_execution/README.md) for the
subsequent shop-floor, reviewed-operations and lifecycle-UI walkthroughs.

## License

[MIT](LICENSE).

## File length

CI warns about a Rust file over 800 lines that is new or got longer in your pull request. It fails only when the pull request body gives no reason for a listed file.

- Under `## File length` in the pull request body, add one line per listed file: `<path>: keep: <reason>` or `<path>: split: <what was split along which responsibility>`.
- Split by responsibility (one screen, one job), never by line count and never into `part1`/`part2`.
- Run `python3 scripts/file-length-ratchet.py` to see the list locally; it compares your branch with `origin/main`.
- Files under `fixtures/`, `examples/`, `migrations/` and `generated/` are skipped.
- CI runs it as `.github/workflows/file-length.yml`; editing the body re-runs it. The same script is copied unchanged from the Bilibi Platform into every Bilibi repository.

## Rerunning failed PR jobs

The author of an open pull request can comment `/rerun-failed RUN_ID`, replacing
`RUN_ID` with the number in the failed workflow run's URL. The run must be a
pull-request workflow for the PR's current head; GitHub limits reruns to 30 days.
The command reruns the failed jobs and their dependent jobs.
