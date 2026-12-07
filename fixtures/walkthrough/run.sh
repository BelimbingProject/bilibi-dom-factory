#!/usr/bin/env bash
# Builds and runs every Factory walkthrough against disposable PostgreSQL 18
# databases from a mounted Platform checkout (see README.md, "Walkthrough fixture").
# Run from anywhere inside the mounted checkout:
#   DATABASE_URL=postgres://... ./apps/domains/factory/fixtures/walkthrough/run.sh
#   ./apps/domains/factory/fixtures/walkthrough/run.sh --check
set -euo pipefail

wf=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)
root=${WALKTHROUGH_ROOT:-$(cd -- "$wf/../../../../.." && pwd -P)}

STANDALONE=(
  bilibi-factory-walkthrough
  genealogy
  agent-operations
  product-definition
  delivery-issues
  purchase-receipts
  warehouse-transfers
  page-parity
  stock-pages
  lifecycle-and-editor
  production-operations
)

# Run in order on a single freshly migrated disposable database (README.md).
FLOOR_CHAIN=(
  production-execution
  shop-floor
  floor-pages
  labour-pages
)

# Browser host binaries: compiled by `cargo build --bins` and left running only
# when a person drives them in a browser.
NOT_RUN=(
  product-definition-pages
  factory-pages
)

check_manifest() {
  python3 - "$wf/Cargo.toml" \
    "${STANDALONE[*]}" "${FLOOR_CHAIN[*]}" "${NOT_RUN[*]}" <<'PY'
import sys
import tomllib

with open(sys.argv[1], "rb") as f:
    manifest = tomllib.load(f)

bins = set()
default_run = manifest.get("package", {}).get("default-run")
if default_run:
    bins.add(default_run)
for entry in manifest.get("bin", []):
    bins.add(entry["name"])

listed = set()
for group in sys.argv[2:]:
    listed.update(group.split())

missing = sorted(bins - listed)
extra = sorted(listed - bins)
if missing or extra:
    if missing:
        print(f"Walkthrough binaries missing from run.sh: {', '.join(missing)}", file=sys.stderr)
    if extra:
        print(f"Walkthrough binaries in run.sh missing from Cargo.toml: {', '.join(extra)}", file=sys.stderr)
    sys.exit(1)
PY
}

check_manifest
if [[ ${1:-} == --check ]]; then
  echo "Every walkthrough binary is accounted for (${#STANDALONE[@]} standalone, ${#FLOOR_CHAIN[@]} floor-chain, ${#NOT_RUN[@]} browser-only)"
  exit 0
fi

: "${DATABASE_URL:?DATABASE_URL must name a PostgreSQL 18 role that may create databases}"

if [[ ! -f $root/Cargo.lock ]]; then
  echo "Expected Platform Cargo.lock at $root/Cargo.lock (run from a mounted Platform checkout)" >&2
  exit 1
fi

target=${CARGO_TARGET_DIR:-$root/target}
work=$(mktemp -d)
active_dbs=()

cleanup() {
  for db in ${active_dbs[@]+"${active_dbs[@]}"}; do
    psql "$DATABASE_URL" -X -v ON_ERROR_STOP=0 -c "DROP DATABASE IF EXISTS \"$db\" WITH (FORCE);" >/dev/null 2>&1 || true
  done
  rm -rf -- "$work"
}
trap cleanup EXIT

db_url_for() {
  python3 - "$DATABASE_URL" "$1" <<'PY'
import sys
from urllib.parse import urlsplit, urlunsplit

parts = urlsplit(sys.argv[1])
print(urlunsplit((parts.scheme, parts.netloc, f"/{sys.argv[2]}", parts.query, parts.fragment)))
PY
}

create_db() {
  local db=$1
  active_dbs+=("$db")
  psql "$DATABASE_URL" -X -v ON_ERROR_STOP=1 \
    -c "DROP DATABASE IF EXISTS \"$db\" WITH (FORCE);" \
    -c "CREATE DATABASE \"$db\";" >/dev/null
}

drop_db() {
  local db=$1
  psql "$DATABASE_URL" -X -v ON_ERROR_STOP=1 \
    -c "DROP DATABASE IF EXISTS \"$db\" WITH (FORCE);" >/dev/null
  local next=()
  for existing in ${active_dbs[@]+"${active_dbs[@]}"}; do
    [[ $existing == "$db" ]] || next+=("$existing")
  done
  active_dbs=(${next[@]+"${next[@]}"})
}

run_bin() {
  local bin=$1
  local url=$2
  local exe="$target/debug/$bin"
  if [[ ! -x $exe ]]; then
    echo "Missing built walkthrough binary: $exe" >&2
    exit 1
  fi
  echo "== running $bin"
  local out="$work/$bin.out"
  (
    cd "$wf"
    DATABASE_URL="$url" \
    BILIBI_FACTORY_FIXTURE=disposable \
    BILIBI_ENV=development \
    BILIBI_MAIL_DIR="$work/mailbox" \
    "$exe"
  ) | tee "$out"
  if [[ $bin == bilibi-factory-walkthrough ]] && grep -q ': ACCEPTED ' "$out"; then
    echo "bilibi-factory-walkthrough unexpectedly accepted a refused operation" >&2
    exit 1
  fi
}

echo "== building bilibi-web and all walkthrough binaries"
(cd "$root" && CARGO_TARGET_DIR="$target" cargo build -p bilibi-web)
cp "$root/Cargo.lock" "$wf/Cargo.lock"
(cd "$wf" && CARGO_TARGET_DIR="$target" cargo build --bins)

selected=("$@")
should_run() {
  local name=$1
  [[ ${#selected[@]} -eq 0 ]] && return 0
  for s in ${selected[@]+"${selected[@]}"}; do
    [[ $s == "$name" ]] && return 0
  done
  return 1
}

for bin in "${STANDALONE[@]}"; do
  should_run "$bin" || continue
  db="fac_wf_${bin//-/_}_$$"
  create_db "$db"
  url=$(db_url_for "$db")
  DATABASE_URL="$url" "$target/debug/bilibi-web" migrate >/dev/null
  run_bin "$bin" "$url"
  drop_db "$db"
done

run_chain=0
for bin in "${FLOOR_CHAIN[@]}"; do
  if should_run "$bin"; then
    run_chain=1
    break
  fi
done
if [[ $run_chain -eq 1 ]]; then
  db="fac_wf_floor_chain_$$"
  create_db "$db"
  url=$(db_url_for "$db")
  DATABASE_URL="$url" "$target/debug/bilibi-web" migrate >/dev/null
  for bin in "${FLOOR_CHAIN[@]}"; do
    run_bin "$bin" "$url"
  done
  drop_db "$db"
fi

echo "== all selected Factory walkthroughs passed"
