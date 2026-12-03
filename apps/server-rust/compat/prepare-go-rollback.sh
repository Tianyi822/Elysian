#!/usr/bin/env bash
# Populate a caller-owned temporary directory with the archived rollback sources.
set -euo pipefail
compat="$(cd "$(dirname "$0")" && pwd -P)"
repo="$(git -C "$compat" rev-parse --show-toplevel)"
scratch="${1:?pass an existing empty directory}"
[[ -d "$scratch" && -z "$(ls -A -- "$scratch")" ]]
git -C "$repo" archive "$(cat "$compat/go-revision")" apps/server-go | tar -x -C "$scratch"
harness="$scratch/apps/server-go/internal/agent/harness"
cp "$compat/rollback_platform_catalog.go" "$harness/rust_rollback_platform_catalog.go"
cp "$compat/rollback_platform_catalog_test.go" "$harness/rust_rollback_platform_catalog_test.go"
cp "$compat/../panel/src/tools/platform-sample-v2.json" "$harness/rust_platform_sample_v2.json"
python3 - "$harness/registry_execution.go" <<'PY'
from pathlib import Path
import sys

path = Path(sys.argv[1])
source = path.read_text()
existing = 'hstate.DigestJSON(schema) == o.Capability.CatalogDigest || legacyFileCatalogCompatible'
if source.count(existing) != 1:
    raise SystemExit('冻结 Go 基线的目录校验入口发生变化')
path.write_text(source.replace(existing,
    'hstate.DigestJSON(schema) == o.Capability.CatalogDigest || '
    'rustPlatformCatalogCompatible(o, schema) || legacyFileCatalogCompatible'))
PY
