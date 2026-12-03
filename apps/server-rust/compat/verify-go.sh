#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")"
fixtures=$(pwd)
root=$(git rev-parse --show-toplevel)
scratch=$(mktemp -d "${TMPDIR:-/tmp}/elysian-go-baseline.XXXXXXXX")
trap 'rm -rf -- "$scratch"' EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
interop_mount=()
if [ "${1:-}" = "--files-interop" ]; then
  if [ "$#" -ne 2 ] || [[ "$2" != /* ]] || [ ! -f "$2" ]; then
    printf 'Pass the absolute path to the Linux Rust elysian_panel library test executable.\n' >&2
    exit 2
  fi
  interop_mount=(-v "$2:/rust-files-test:ro")
fi
if [ "${1:-}" = "--docker-update-interop" ] || [ "${1:-}" = "--docker-operations-interop" ]; then
  if [ "$#" -ne 2 ] || [[ "$2" != /* ]] || [ ! -f "$2" ]; then
    printf 'Pass the absolute path to the Linux Rust elysian_panel library test executable.\n' >&2
    exit 2
  fi
  interop_mount=(-v "$2:/rust-docker-update-test:ro")
fi
if [ "${1:-}" = "--log-storage-interop" ]; then
  if [ "$#" -ne 2 ] || [[ "$2" != /* ]] || [ ! -f "$2" ]; then
    printf 'Pass the absolute path to the Linux Rust HTTP test executable.\n' >&2
    exit 2
  fi
  interop_mount=(-v "$2:/rust-log-test:ro")
fi
if [ "${1:-}" = "--sqlite-interop" ]; then
  if [ "$#" -ne 3 ] || [[ "$2" != /* ]] || [ ! -f "$2" ] || [[ "$3" != /* ]] || [ ! -f "$3" ]; then
    printf 'Pass the absolute paths to the Linux Rust HTTP test executable and elysian-candidate.\n' >&2
    exit 2
  fi
  interop_mount=(-v "$2:/rust-sqlite-http:ro" -v "$3:/rust-sqlite-candidate:ro")
fi
if [ "${1:-}" = "--auth-interop" ]; then
  if [ "$#" -ne 2 ] || [[ "$2" != /* ]] || [ ! -f "$2" ]; then
    printf 'Pass the absolute path to the Linux Rust elysian executable.\n' >&2
    exit 2
  fi
  interop_mount=(-v "$2:/rust-panel:ro")
fi
if [ "${1:-}" = "--model-config-interop" ]; then
  if [ "$#" -ne 2 ] || [[ "$2" != /* ]] || [ ! -f "$2" ]; then
    printf 'Pass the absolute path to the Linux Rust HTTP test executable.\n' >&2
    exit 2
  fi
  interop_mount=(-v "$2:/rust-model-config:ro")
fi
if [ "${1:-}" = "--model-runtime-interop" ]; then
  if [ "$#" -ne 2 ] || [[ "$2" != /* ]] || [ ! -f "$2" ]; then
    printf 'Pass the absolute path to the Linux Rust model_runtime test executable.\n' >&2
    exit 2
  fi
  interop_mount=(-v "$2:/rust-model-runtime:ro")
fi
if [ "${1:-}" = "--harness-inspector-interop" ]; then
  if [ "$#" -ne 2 ] || [[ "$2" != /* ]] || [ ! -f "$2" ]; then
    printf 'Pass the absolute path to the Linux Rust harness_inspector test executable.\n' >&2
    exit 2
  fi
  interop_mount=(-v "$2:/rust-harness-inspector:ro")
fi
if [ "${1:-}" = "--harness-store-interop" ]; then
  if [ "$#" -lt 2 ] || [ "$#" -gt 3 ] || [[ "$2" != /* ]] || [ ! -f "$2" ]; then
    printf 'Pass the absolute paths to the Linux Rust harness_store test executable and optionally elysian-candidate.\n' >&2
    exit 2
  fi
  interop_mount=(-v "$2:/rust-harness-store:ro")
  if [ "$#" -eq 3 ]; then
    if [[ "$3" != /* ]] || [ ! -f "$3" ]; then
      printf 'The Linux Rust candidate must be an existing absolute path.\n' >&2
      exit 2
    fi
    interop_mount+=(-v "$3:/rust-harness-candidate:ro")
  fi
fi
if [ "${1:-}" = "--worker-parent-interop" ]; then
  if [ "$#" -ne 2 ] || [[ "$2" != /* ]] || [ ! -f "$2" ]; then
    printf 'Pass the absolute path to the Linux Rust agent_worker_process test executable.\n' >&2
    exit 2
  fi
  interop_mount=(-v "$2:/rust-agent-worker-process:ro")
fi
if [ "${1:-}" = "--rollback-catalog" ]; then
  [ "$#" -eq 1 ] || { printf 'Use --rollback-catalog without arguments.\n' >&2; exit 2; }
  bash prepare-go-rollback.sh "$scratch"
else
  git -C "$root" archive "$(cat go-revision)" apps/server-go | tar -x -C "$scratch"
fi
source_mount="$scratch/apps/server-go:/src:ro"
source_workdir=/src
test_home=/fixture
gate_options=()
tmp_storage=(--tmpfs /tmp:exec,mode=1777)
if [ "${1:-}" = "--terminal-gate" ]; then
  gate_options=(--tmpfs /nonexistent:exec,mode=1777)
  test_home=/tmp
fi
if [ "${1:-}" = "--files-interop" ]; then
  # The Docker VM's tmpfs may not implement POSIX ACLs. Use a disposable volume here.
  tmp_storage=(--mount type=volume,destination=/tmp)
  gate_options=(--tmpfs /elysian-other:mode=1777)
fi
if [ "${1:-}" = "--agent-gate" ] || [ "${1:-}" = "--http-inventory" ] || [ "${1:-}" = "--website-catalog" ]; then
  git -C "$root" archive "$(cat go-revision)" packages/foundation/contracts/fixtures | tar -x -C "$scratch"
  source_mount="$scratch:/repo:ro"
  source_workdir=/repo/apps/server-go
  test_home=/tmp
  # UID 65534 的 passwd 主目录用于真实 PTY 的工作目录。
  if [ "$1" = "--agent-gate" ]; then
    gate_options=(--tmpfs /nonexistent:exec,mode=1777)
  fi
fi
cp host_baseline_test.go "$scratch/apps/server-go/internal/platform/rust_baseline_test.go"
cp log_baseline_test.go "$scratch/apps/server-go/internal/logs/rust_baseline_test.go"
cp helper_baseline_test.go "$scratch/apps/server-go/internal/platformhelper/rust_baseline_test.go"
cp worker_baseline_test.go "$scratch/apps/server-go/internal/agent/harness/worker/rust_baseline_test.go"
cp auth_interop_test.go "$scratch/apps/server-go/internal/auth/rust_interop_test.go"
cp jscompat_baseline_test.go "$scratch/apps/server-go/internal/jscompat/rust_baseline_test.go"
if [ "${1:-}" = "--skills-store-fixture" ]; then
  cp skills_baseline_test.go "$scratch/apps/server-go/internal/agent/harness/skills/rust_baseline_test.go"
fi
if [ "${1:-}" = "--mcp-store-fixture" ]; then
  cp mcp_baseline_test.go "$scratch/apps/server-go/internal/agent/mcp/rust_baseline_test.go"
fi
if [ "${1:-}" = "--resource-rules-fixture" ]; then
  cp resource_rules_baseline_test.go "$scratch/apps/server-go/internal/agent/harness/state/rust_resource_rules_test.go"
fi
if [ "${1:-}" = "--sqlite-interop" ]; then
  cp sqlite_interop_test.go "$scratch/apps/server-go/internal/database/rust_sqlite_interop_test.go"
fi
if [ "${1:-}" = "--files-interop" ]; then
  cp files_test.go "$scratch/apps/server-go/internal/files/rust_files_test.go"
fi
if [ "${1:-}" = "--docker-view-receipts" ]; then
  cp docker_views_test.go "$scratch/apps/server-go/internal/docker/rust_views_test.go"
fi
if [ "${1:-}" = "--docker-update-interop" ] || [ "${1:-}" = "--docker-operations-interop" ]; then
  cp docker_update_baseline_test.go "$scratch/apps/server-go/internal/docker/rust_update_records_test.go"
  cp docker_recreate_baseline_test.go "$scratch/apps/server-go/internal/docker/rust_recreate_records_test.go"
  cp docker_exec_baseline_test.go "$scratch/apps/server-go/internal/docker/rust_exec_records_test.go"
  cp docker_service_baseline_test.go "$scratch/apps/server-go/internal/docker/rust_service_records_test.go"
fi
if [ "${1:-}" = "--docker-observation-catalog" ]; then
  cp docker_observation_catalog_test.go "$scratch/apps/server-go/internal/agent/harness/rust_observation_catalog_test.go"
fi
if [ "${1:-}" = "--model-config-interop" ]; then
  cp model_config_test.go "$scratch/apps/server-go/internal/agent/harness/model/rust_config_test.go"
fi
if [ "${1:-}" = "--model-wire-receipts" ]; then
  cp model_wire_test.go "$scratch/apps/server-go/internal/agent/harness/model/rust_wire_test.go"
fi
if [ "${1:-}" = "--model-runtime-interop" ]; then
  cp model_runtime_test.go "$scratch/apps/server-go/internal/agent/harness/sessionstore/sqlite/rust_model_runtime_test.go"
fi
if [ "${1:-}" = "--harness-inspector-interop" ]; then
  cp harness_inspector_test.go "$scratch/apps/server-go/internal/agent/harness/sessionstore/sqlite/rust_inspector_test.go"
fi
if [ "${1:-}" = "--harness-store-interop" ]; then
  cp harness_legacy_test.go "$scratch/apps/server-go/internal/agent/harness/sessionstore/sqlite/rust_legacy_test.go"
  cp harness_store_test.go "$scratch/apps/server-go/internal/agent/harness/sessionstore/sqlite/rust_store_test.go"
fi
if [ "${1:-}" = "--http-inventory" ] || [ "${1:-}" = "--website-catalog" ]; then
  if [ "$#" -gt 2 ] || { [ "$#" -eq 2 ] && [ "$2" != "--write" ]; }; then
    printf 'Use --http-inventory [--write].\n' >&2
    exit 2
  fi
  mkdir -p "$scratch/ufw-fixture"
  printf 'ENABLED=no\n' > "$scratch/ufw-fixture/ufw.conf"
  gate_options=(-v "$scratch/ufw-fixture:/etc/ufw:ro")
  cp http_inventory_test.go "$scratch/apps/server-go/internal/app/rust_inventory_test.go"
  python3 - "$scratch/apps/server-go/internal/app" <<'PY'
import pathlib, sys
root = pathlib.Path(sys.argv[1])
for name, before, after in (
    ("app.go", "runtime.handler = parentErrorHandler(r, appLogs)", "runtime.handler = r"),
    ("runtime.go", "register(bridge.Close)", "register(bridge.Close)\n\tinventoryCaptureTools(bridge.Runtime().Schemas(), bridge.Schemas())"),
):
    path = root / name
    source = path.read_text()
    assert source.count(before) == 1
    path.write_text(source.replace(before, after))
PY
fi
if [ "${1:-}" = "--worker-interop" ]; then
  if [ "$#" -ne 2 ] || [[ "$2" != /* ]] || [ ! -f "$2" ]; then
    printf 'Pass the absolute path to the Linux Rust candidate executable.\n' >&2
    exit 2
  fi
  interop_mount=(-v "$2:/rust-worker:ro")
  python3 - "$scratch/apps/server-go/internal/agent/harness/worker/process_test.go" <<'PY'
import pathlib, sys
path = pathlib.Path(sys.argv[1])
source = path.read_text()
needle = 'func testOptions(mode string) Options {\n'
assert source.count(needle) == 1
source = source.replace(needle, needle + '''
    if mode == "normal" {
        return Options{Path: "/rust-worker", Args: []string{"__agent-worker"}, HandshakeTimeout: 3 * time.Second}
    }
''')
path.write_text(source)
PY
fi
if [ "${1:-}" = "--worker-parent-interop" ]; then
  mkdir -p "$scratch/apps/server-go/cmd/rust-agent-worker"
  cat > "$scratch/apps/server-go/cmd/rust-agent-worker/main.go" <<'GO'
package main

import (
    "os"

    "elysian/server/internal/agent/harness/worker"
)

func main() {
    if worker.Serve(os.Stdin, os.Stdout, os.Stderr) != nil {
        os.Exit(1)
    }
}
GO
fi
if [ "${1:-}" = "--supervisor-binary" ]; then
  if [ "$#" -ne 2 ] || [[ "$2" != /* ]] || [ ! -d "$(dirname "$2")" ]; then
    printf 'Pass an absolute output binary path in an existing directory.\n' >&2
    exit 2
  fi
  mkdir -p "$scratch/apps/server-go/cmd/rust-supervisor" "$scratch/output"
  chmod 777 "$scratch/output"
  cat > "$scratch/apps/server-go/cmd/rust-supervisor/main.go" <<'GO'
package main

import (
    "context"
    "os"
    "elysian/server/internal/agent/execution"
)

func main() {
    if execution.ServeSupervisor(context.Background(), os.Stdin, os.Stdout) != nil {
        os.Exit(1)
    }
}
GO
  interop_mount=(-v "$scratch/output:/output")
fi
run_baseline() {
docker run --rm --network none --read-only --cap-drop ALL --security-opt no-new-privileges \
  --user 65534:65534 "${tmp_storage[@]}" \
  -v "$source_mount" -v "$fixtures:/fixtures:ro" \
  -v "${ELYSIAN_GO_MOD_VOLUME:-elysian-go-dev_elysian_go_mod}:/go/pkg/mod:ro" \
  ${interop_mount[@]+"${interop_mount[@]}"} \
  ${gate_options[@]+"${gate_options[@]}"} \
  -e HOME="$test_home" -e GOCACHE=/tmp/build -e GOPROXY=off -e GOSUMDB=off \
  -w "$source_workdir" "${ELYSIAN_GO_TEST_IMAGE:-golang:1.27.4-bookworm}" sh -ec '
    if [ "$1" = "--context-compaction" ]; then
      exec go test -count=1 -v -run "^(TestAgent(ProactiveCompaction|SkipsProactiveCompaction|DoesNotRepeatCompaction).*|Test(EffectiveContextCapacity|CanProactivelyCompact|ProactiveCompaction).*)$" ./internal/agent/harness
    fi
    if [ "$1" = "--continuous-recovery" ]; then
      exec go test -count=1 -v \
        -run "^Test(Continuous(ReplicaFaultKeepsHistoryAndInflightReceiptThenResumes|ModelWaitPreservesRunAndLogicalRequestAcrossRestart|CancellationNeverRevivesWaitingRun|MethodFailureDiagnosesWithoutRedispatch|RepeatedWorkerFailureStopsWithoutToolReplay)|ModelTransientRetryKeepsBudgetAndRestoresResponse|ModelRetryCancellationPreservesFactsAndStopsRecoveryLabel|ReadRetriesAreAuthorizedCountedAndPersisted|RealClientContinuationCorrectsUnloadedToolWithoutPartialExecution|ToolCorrectionIsBoundedByPersistentFailuresAndRequestBudget|MalformedModelResponseDoesNotTriggerCorrection|SchemaCorrectionsRejectWholeBatchAndReturnSpecificFields|IdenticalSchemaFailureIgnoresNewRequestIDsAndStops|FailureAnalysisIsToolFreeAndOnlyRequestedOnce|ContextReadInterruptCleansUpBeforeMappingFailure|StoreReadInterruptReplacesConnectionAndInitializesPragmas)$" \
        ./internal/agent/harness ./internal/agent/harness/sessionstore/sqlite
    fi
    if [ "$1" = "--rollback-catalog" ]; then
      exec go test -count=1 -v -ldflags="-X elysian/server/internal/agent/harness.continuousPolicies=freeze" \
        -run "^(TestRustRollbackPlatformCatalog|TestContinuousFrozenUnknownKeepsProtectionUntilTrustedReceipt)$" \
        ./internal/agent/harness
    fi
    if [ "$1" = "--host-receipts" ]; then
      exec go test -count=1 -v -run "^TestRustHostFixtures$" ./internal/platform
    fi
    if [ "$1" = "--logs-receipts" ]; then
      exec go test -count=1 -v -run "^TestRustLogCases$" ./internal/logs
    fi
    if [ "$1" = "--jscompat-receipts" ]; then
      exec go test -count=1 -v ./internal/jscompat
    fi
    if [ "$1" = "--mcp-store-fixture" ]; then
      exec go test -count=1 -v -run "^TestRustMCPFixture$" ./internal/agent/mcp
    fi
    if [ "$1" = "--resource-rules-fixture" ]; then
      exec go test -count=1 -v -run "^TestRustResourceRuleDocuments$" ./internal/agent/harness/state
    fi
    if [ "$1" = "--skills-store-fixture" ]; then
      exec go test -count=1 -v -run "^TestRustSkillStoreFixture$" ./internal/agent/harness/skills
    fi
    if [ "$1" = "--helper-receipts" ]; then
      exec go test -count=1 -v ./internal/platformhelper
    fi
    if [ "$1" = "--docker-view-receipts" ]; then
      test -z "$(gofmt -l internal/docker/rust_views_test.go)"
      exec go test -count=1 -v -run "^TestRustDockerViews$" ./internal/docker
    fi
    if [ "$1" = "--docker-update-interop" ] || [ "$1" = "--docker-operations-interop" ]; then
      test -z "$(gofmt -l internal/docker/rust_update_records_test.go internal/docker/rust_recreate_records_test.go internal/docker/rust_exec_records_test.go internal/docker/rust_service_records_test.go)"
      export ELYSIAN_GO_UPDATE_RECORDS=/tmp/update-records
      mkdir -m 0700 -p "$ELYSIAN_GO_UPDATE_RECORDS/rust"
      go test -c -o /tmp/go-docker-update-test ./internal/docker
      ELYSIAN_GO_UPDATE_PHASE=write /tmp/go-docker-update-test -test.v -test.run "^TestRustAgentUpdateRecords$"
      /rust-docker-update-test --exact docker::container_mutations::tests::agent_lifecycle_uses_frozen_approval_target_and_docker_readback
      ELYSIAN_GO_UPDATE_PHASE=read /tmp/go-docker-update-test -test.v -test.run "^TestRustAgentUpdateRecords$"
      if [ "$1" = "--docker-update-interop" ]; then
        exit 0
      fi
      export ELYSIAN_GO_RECREATE_RECORDS=/tmp/recreate-records
      mkdir -m 0700 -p "$ELYSIAN_GO_RECREATE_RECORDS/rust"
      ELYSIAN_GO_RECREATE_PHASE=write /tmp/go-docker-update-test -test.v -test.run "^TestRustAgentRecreateRecords$"
      /rust-docker-update-test --ignored --exact docker::recreate::tests::frozen_go_agent_rebuild_records
      ELYSIAN_GO_RECREATE_PHASE=read /tmp/go-docker-update-test -test.v -test.run "^TestRustAgentRecreateRecords$"
      export ELYSIAN_GO_EXEC_RECORDS=/tmp/exec-records
      mkdir -m 0700 -p "$ELYSIAN_GO_EXEC_RECORDS/rust"
      ELYSIAN_GO_EXEC_PHASE=write /tmp/go-docker-update-test -test.v -test.run "^TestRustAgentExecRecords$"
      /rust-docker-update-test --exact docker::container_mutations::tests::exec_checks_frozen_scope_redacts_output_and_recovers_an_uncertain_stream
      ELYSIAN_GO_EXEC_PHASE=read /tmp/go-docker-update-test -test.v -test.run "^TestRustAgentExecRecords$"
      export ELYSIAN_GO_SERVICE_RECORDS=/tmp/service-records
      mkdir -m 0700 -p "$ELYSIAN_GO_SERVICE_RECORDS"
      ELYSIAN_GO_SERVICE_PHASE=write /tmp/go-docker-update-test -test.v -test.run "^TestRustAgentServiceRecords$"
      /rust-docker-update-test --exact docker::container_mutations::tests::service_creation::frozen_agent_service_create_preserves_receipts_preflight_and_unknown_barriers
      exec env ELYSIAN_GO_SERVICE_PHASE=read /tmp/go-docker-update-test -test.v -test.run "^TestRustAgentServiceRecords$"
    fi
    if [ "$1" = "--docker-observation-catalog" ]; then
      test -z "$(gofmt -l internal/agent/harness/rust_observation_catalog_test.go)"
      exec go test -count=1 -v -run "^TestRustDockerObservationCatalog$" ./internal/agent/harness
    fi
    if [ "$1" = "--files-interop" ]; then
      test -z "$(gofmt -l internal/files/rust_files_test.go)"
      exec go test -count=1 -v -run "^TestRust(AgentFiles|Files|Downloads|Uploads)Interop$" ./internal/files
    fi
    if [ "$1" = "--sqlite-interop" ]; then
      test -z "$(gofmt -l internal/database/rust_sqlite_interop_test.go)"
      exec env ELYSIAN_RUST_HTTP_TEST=/rust-sqlite-http ELYSIAN_TEST_CANDIDATE=/rust-sqlite-candidate \
        go test -count=1 -v ./internal/database
    fi
    if [ "$1" = "--worker-receipts" ] || [ "$1" = "--worker-interop" ]; then
      exec go test -count=1 -v ./internal/agent/harness/worker
    fi
    if [ "$1" = "--worker-parent-interop" ]; then
      CGO_ENABLED=0 go build -o /tmp/go-agent-worker ./cmd/rust-agent-worker
      exec env ELYSIAN_TEST_GO_AGENT_WORKER=/tmp/go-agent-worker /rust-agent-worker-process
    fi
    if [ "$1" = "--agent-gate" ]; then
      exec go test -count=1 ./internal/agent/... ./internal/app ./cmd/elysian
    fi
    if [ "$1" = "--security-gate" ]; then
      exec go test -count=1 ./internal/security
    fi
    if [ "$1" = "--terminal-gate" ]; then
      go test -count=1 ./internal/terminals ./internal/docker
      exec go test -count=1 -run "^(TestAssembly.*Terminal|Test终端)" ./internal/app
    fi
    if [ "$1" = "--auth-interop" ]; then
      exec env ELYSIAN_RUST_AUTH_BIN=/rust-panel go test -count=1 -v -run "^TestRustPasswordResetInterop$" ./internal/auth
    fi
    if [ "$1" = "--model-config-interop" ]; then
      test -z "$(gofmt -l internal/agent/harness/model/rust_config_test.go)"
      exec go test -count=1 -v -run "^TestRustModelConfigInterop$" ./internal/agent/harness/model
    fi
    if [ "$1" = "--model-wire-receipts" ]; then
      test -z "$(gofmt -l internal/agent/harness/model/rust_wire_test.go)"
      exec go test -count=1 -v -run "^TestRustModelWireFixtures$" ./internal/agent/harness/model
    fi
    if [ "$1" = "--model-runtime-interop" ]; then
      test -z "$(gofmt -l internal/agent/harness/sessionstore/sqlite/rust_model_runtime_test.go)"
      exec go test -count=1 -v -run "^TestRust(ModelRuntime|ChatAdmission|FileDispatch|PlatformToolReceipt)Interop$" ./internal/agent/harness/sessionstore/sqlite
    fi
    if [ "$1" = "--harness-inspector-interop" ]; then
      exec go test -count=1 -v -run "^TestRustHarnessInspectorInterop$" ./internal/agent/harness/sessionstore/sqlite
    fi
    if [ "$1" = "--harness-store-interop" ]; then
      go_file=internal/agent/harness/sessionstore/sqlite/rust_store_test.go
      test -z "$(gofmt -l "$go_file" internal/agent/harness/sessionstore/sqlite/rust_legacy_test.go)"
      exec go test -count=1 -v -run "^TestRust(HarnessStore|HarnessBatch|HarnessBatchWorker|LegacySchema|LegacyRetirement|LegacyWorkflow|LegacyReplicaAck)Interop$" ./internal/agent/harness/sessionstore/sqlite
    fi
    if [ "$1" = "--http-inventory" ]; then
      export HOME="$(mktemp -d /tmp/elysian-inventory.XXXXXX)"
      exec go test -count=1 -v -run "^TestRustHTTPInventory$" ./internal/app
    fi
    if [ "$1" = "--website-catalog" ]; then
      export HOME="$(mktemp -d /tmp/elysian-website-catalog.XXXXXX)"
      export ELYSIAN_EXPORT_WEBSITE_CATALOG=1
      exec go test -count=1 -v -run "^TestRustHTTPInventory/docker-with-engine$" ./internal/app
    fi
    if [ "$1" = "--supervisor-binary" ]; then
      exec env CGO_ENABLED=0 go build -o /output/supervisor ./cmd/rust-supervisor
    fi
    if [ "$1" = "--log-storage-interop" ]; then
      mkdir -p /tmp/elysian-log-interop/data
      go test -c -o /tmp/go-log-test ./internal/logs
      ELYSIAN_LOG_INTEROP_PHASE=write-go /tmp/go-log-test -test.v -test.run "^TestRustLogStorageInterop$"
      /rust-log-test --ignored --exact log_storage_interop
      ELYSIAN_LOG_INTEROP_PHASE=read-rust /tmp/go-log-test -test.v -test.run "^TestRustLogStorageInterop$"
      exit 0
    fi
    go test -count=1 ./internal/jscompat ./internal/gateway ./internal/agent/kardia ./internal/agent/tools ./internal/agent/tools/platform ./internal/platform ./internal/logs ./internal/platformhelper
    go test -count=1 -run "^(TestLoginSuccessCookieAttributes|TestLoginWrongPassword401|TestSessionStreamConnectionAndReconnectDoNotSlideIdleExpiry|TestStaticGzipNegotiation|TestStaticETag304|TestAttachedFrameShape|TestFirstFrameParsing|TestRunVersion|TestRunHelp|TestRunUnknownArgsExitTwo|TestAgentRecordsRecoverCommitAndAppendCrashPoints|TestSessionStoreConcurrentDedupAndBusyAreAtomic|TestMaintenanceBacksUpHarnessDatabaseAfterServiceStops)$" \
      ./internal/auth ./internal/app ./internal/terminals ./internal/cli ./internal/agent/harness/sessionstore/sqlite ./internal/panel
  ' gate "${1:-}"
}
if [ "${1:-}" = "--http-inventory" ] || [ "${1:-}" = "--website-catalog" ]; then
  if ! run_baseline "$@" > "$scratch/inventory.out" 2>&1; then
    sed -E '/^(http|tool|schema)-inventory |^website-catalog /d' "$scratch/inventory.out" >&2
    exit 1
  fi
  python3 go-inventory.py "$scratch/inventory.out" "${2:-}" "$1"
else
  run_baseline "$@"
fi
if [ "${1:-}" = "--supervisor-binary" ]; then
  cp "$scratch/output/supervisor" "$2"
fi
