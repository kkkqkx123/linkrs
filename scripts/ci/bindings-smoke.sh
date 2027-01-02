#!/usr/bin/env bash
set -euo pipefail

# Run binding smoke tests with whichever language toolchains are installed.
# Native callbacks and C API tests require a built liblinkrs with the c_api
# feature; the library location may be overridden with LINKRS_LIB.

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
cd "$ROOT"

if command -v cargo >/dev/null 2>&1; then
  if command -v protoc >/dev/null 2>&1; then
    cargo build --features c_api,fulltext,migration,vector-qdrant
  else
    echo "protoc not found; building c_api only (fulltext/migration/vector-qdrant skipped)"
    cargo build --features c_api
  fi
  cargo test -p linkrs-api --features c_api --lib function::tests
  cargo test --test c_api_header_consistency
fi

if command -v python3 >/dev/null 2>&1; then
  (cd bindings/python && python3 -m unittest discover -s tests)
fi

if command -v go >/dev/null 2>&1; then
  (cd bindings/go && go test ./...)
fi

if command -v javac >/dev/null 2>&1 && command -v mvn >/dev/null 2>&1; then
  (cd bindings/java && sh scripts/build-native.sh && mvn -o test)
fi

if command -v node >/dev/null 2>&1; then
  node --check bindings/js/src/native.js
  node --check bindings/js/src/database.js
  node --check bindings/js/src/errors.js
  node --check bindings/js/src/index.js
  node --check bindings/js/tests/smoke.test.mjs
  if node --experimental-ffi -e 'import("node:ffi").then(() => process.exit(0)).catch(() => process.exit(1))' >/dev/null 2>&1; then
    (cd bindings/js && npm test)
  else
    echo "node:ffi unavailable on this Node.js build; skipping JavaScript runtime tests"
  fi
fi

if command -v Rscript >/dev/null 2>&1; then
  (cd bindings/r && Rscript tests/smoke.R)
fi
