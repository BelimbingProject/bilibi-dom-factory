# Factory browser sweep

`factory-pages` hosts all Factory routes with the same disposable manager and viewer accounts. It adds no domain records and is never a production dependency or seed.

From a real Platform mount, migrate a fresh disposable PostgreSQL 18 database, then run:

```sh
cp ../../../../../Cargo.lock .
BILIBI_FACTORY_FIXTURE=disposable \
  BILIBI_ENV=development \
  CARGO_TARGET_DIR=/path/to/platform/target \
  DATABASE_URL=postgres://…/disposable_factory \
  APP_ORIGIN=http://localhost:35605 BIND_ADDR=127.0.0.1:35605 \
  cargo run --bin factory-pages
```

Sign in at the exact `APP_ORIGIN` as `manager@example.test` or `viewer@example.test`, using the Platform walkthrough password. The manager has Factory configuration, catalogue, posting, valuation, capture and supervisor permissions; the viewer can read the non-valuation Factory routes (not `/factory/valuation` or `/factory/closings`) and has no Factory writes. Both belong to Company 001. Existing direct grants still take precedence, including denies installed by other walkthroughs.

Set `BILIBI_ENV=development` for the disposable walkthrough commands too. Their permission-change proofs use authenticated administrative grants; the current Platform otherwise requires an enrolled second factor for those writes.

Capture the empty routes before adding records: `materials`, `material-types`, `units`, `conversions`, `valuation`, `closings`, `stock`, `lots`, `resource-types`, `resources`, `orders`, `floor`, `wastage-reasons`, `labour-roles`, and `measurement-types`, all under `/factory/` (product definitions live on Core's `/products/{id}` Factory panel, order details at `/factory/orders/{id}`, and movement and lot details at `/factory/stock/{id}` and `/factory/lots/{id}`). Use both themes at 1440 × 1000 for the R1 reference, then a 768 × 1024 touch viewport for floor interactions. Keep screenshots, snapshots and comparisons outside the repository.

For populated floor flows, use a separate freshly migrated database. Run `production-execution`, `shop-floor`, `floor-pages`, then `labour-pages` once each with `BILIBI_FACTORY_FIXTURE=disposable` and the same `DATABASE_URL` and target directory. Finally run `factory-pages` against that database. Those walkthroughs exercise the facades and registered page adapters; the browser proves the controls and live transport. Use the order/run IDs printed by the walkthrough, rather than assuming sequence values. The root README and each module README describe their detailed contracts.

Check order/run selection, Back and reload, wastage recording and correction, all measurement value types and range flags, own and supervisor clocks, finished intervals and corrections, and FlexTable column settings/compact mode. With the viewer, check withheld controls and permission messages. Run the Platform `scripts/domain-ci.sh` separately against an empty database. No unit-test runner is involved.

## Page parity

Use the same fixture setup with a separate, freshly migrated disposable database. From this directory, run `BILIBI_FACTORY_FIXTURE=disposable cargo run --bin page-parity`. The fixture starts its own local HTTP server.

The fixture drives the registered Units page adapter with a signed-in session and calls the AI Connect HTTP API with an approved device grant. It asserts the saved unit codes and names, company and manager attribution in audit history, and the connection on the AI action. It also checks viewer refusal, item settings reads and validation, and refusal after revoking a grant between review and commit. The fixture checks that unit creation declares no 2FA step-up and disables enforcement locally for administrative grant changes.
