#!/usr/bin/env bash
# Parity quick gate: LSQB-sf0.1 COUNT alignment plus one LDBC filter query.
# Full sf100/Click/algorithm comparisons stay manual on exclusive hardware.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
cd "${REPO_ROOT}"

CSV_LSQB="${CSV_DIR:-graphdb-ben/data}/social-network-sf0.1-projected-fk"
DB_ROOT="${SERIALIZED_DIR:-/tmp/linkrs-bench}"
OUT_ROOT="${OUT_DIR:-/tmp/linkrs-bench/results}"

echo "==> LSQB-sf0.1 smoke (warmup 1, run 3)"
cargo run --release --features embedded --bin linkrs-bench -- copy \
  --dataset lsqb-sf0.1 \
  --csv-dir "${CSV_LSQB}" \
  --script benches/datasets/lsqb/schema/lsqb.cypher \
  --db "${DB_ROOT}/lsqb-sf0.1/db" --force
cargo run --release --features embedded --bin linkrs-bench -- run \
  --db "${DB_ROOT}/lsqb-sf0.1/db" \
  --space lsqb \
  --benchmark-dir benches/datasets/lsqb/queries \
  --warmup 1 --run 3 \
  --skip-file benches/datasets/lsqb/skip.txt \
  --out "${OUT_ROOT}/lsqb-sf0.1"

if [ "${PARITY_QUICK_LDBC:-0}" = "1" ]; then
  echo "==> LDBC filter smoke (requires LDBC CSVs under CSV_DIR)"
  cargo run --release --features embedded --bin linkrs-bench -- run \
    --db "${DB_ROOT}/lsqb-sf0.1/db" \
    --space lsqb \
    --benchmark-dir benches/datasets/ldbc-sf100/queries/filter \
    --warmup 1 --run 1 \
    --skip-file benches/datasets/ldbc-sf100/skip.txt \
    --out "${OUT_ROOT}/ldbc-filter-smoke"
fi

echo "parity quick gate done"
