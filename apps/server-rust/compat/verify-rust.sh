#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."

# A short path leaves room for fixture names in Unix socket addresses on macOS.
scratch=$(mktemp -d /tmp/ely-rust.XXXXXXXX)
trap 'rm -rf -- "$scratch"' EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
if [ "${ELYSIAN_TEST_NATIVE_FIREWALL_WATCHER:-0}" = 1 ] && [ "$(uname -s)" != Linux ]; then
  printf '%s\n' '防火墙进程身份检查需要原生 Linux。' >&2
  exit 2
fi
if [ "${ELYSIAN_TEST_SKILL_SCRIPT_LIVE:-0}" = 1 ]; then
  if [ "$(uname -s)" != Linux ]; then
    printf '%s\n' '完整 Skill Worker 联调需要 Linux 和独立 Docker Engine。' >&2
    exit 2
  fi
  : "${ELYSIAN_TEST_EXECUTION_SOCKET:?请指定独立 Docker Engine 的 Unix socket}"
  : "${ELYSIAN_TEST_EXECUTION_IMAGE:?请指定本地 Bash 5.2.37 镜像的完整仓库摘要}"
fi
mkdir -m 0700 "$scratch/tmp"
if [ -z "${ELYSIAN_WEB_DIST:-}" ]; then
  mkdir -m 0700 "$scratch/web"
  printf '%s\n' '<!doctype html><title>Elysian</title>' > "$scratch/web/index.html"
  export ELYSIAN_WEB_DIST="$scratch/web"
fi

export TMPDIR="$scratch/tmp"
export CARGO_TARGET_DIR="$scratch/target"
export CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0
# Model runtime fixtures each start a panel, an Agent Worker, and local servers.
export RUST_TEST_THREADS="${RUST_TEST_THREADS:-4}"
startup_smoke=bare_metal_startup_serves_both_ports_and_creates_credentials_only_once
if [ "$(uname -s)" = Linux ] &&
   { [ -d /run/systemd/system ] || [ -d /opt/elysian/docker-firewall ]; }; then
  # This smoke test models an unmanaged host with no Docker Engine and UFW disabled.
  cargo test --locked --workspace --all-targets -- --skip "$startup_smoke"
  startup_test=$(cargo test --locked -p elysian-panel --test startup --no-run --message-format=json \
    | jq -er 'select(.target.name == "startup" and .profile.test and .executable) | .executable')
  root_command=()
  if [ "$(id -u)" -ne 0 ]; then root_command=(sudo -n --); fi
  "${root_command[@]}" unshare --mount --net --propagation private -- bash -euc '
    mount -t tmpfs -o mode=0755 tmpfs /run
    if [ -d /opt/elysian ]; then
      mount -t tmpfs -o mode=0755 tmpfs /opt/elysian
    fi
    if [ -d /etc/ufw ]; then
      mount -t tmpfs -o mode=0755 tmpfs /etc/ufw
      printf "%s\n" "ENABLED=no" > /etc/ufw/ufw.conf
    fi
    ip link set lo up
    export TMPDIR="$1"
    exec "$2" --exact "$3"
  ' startup-smoke "$TMPDIR" "$startup_test" "$startup_smoke"
else
  cargo test --locked --workspace --all-targets
fi
if [ "${ELYSIAN_TEST_NATIVE_FIREWALL_WATCHER:-0}" = 1 ]; then
  watcher_test=$(cargo test --locked -p elysian-panel --lib --no-run --message-format=json \
    | jq -er 'select(.target.name == "elysian_panel" and .profile.test and .executable) | .executable')
  # The fixture uses temporary directories and an actual child process for /proc identity.
  watcher_command=("$watcher_test" --ignored --exact firewall::lifecycle::tests::helper_upgrade_and_recovery_keep_a_verified_watcher)
  if [ "$(id -u)" -eq 0 ]; then
    "${watcher_command[@]}"
  else
    sudo -n -- env TMPDIR=/tmp "${watcher_command[@]}"
  fi
fi
if [ "${ELYSIAN_TEST_DOCKER_RECREATE_GO:-0}" = 1 ]; then
  mkdir -p "$scratch/recreate/go" "$scratch/recreate/records/rust"
  chmod 0700 "$scratch/recreate/records/rust"
  repo=$(git rev-parse --show-toplevel)
  git -C "$repo" archive "$(cat compat/go-revision)" apps/server-go | tar -x -C "$scratch/recreate/go"
  cp compat/docker_recreate_baseline_test.go "$scratch/recreate/go/apps/server-go/internal/docker/rust_recreate_records_test.go"
  verify_go_recreate_records() (
    cd "$scratch/recreate/go/apps/server-go"
    ELYSIAN_GO_RECREATE_PHASE="$1" ELYSIAN_GO_RECREATE_RECORDS="$scratch/recreate/records" \
      GOCACHE="$scratch/go-cache" GOTOOLCHAIN=local GOPROXY=off go test -count=1 \
      -run '^TestRustAgentRecreateRecords$' ./internal/docker
  )
  verify_go_recreate_records write
  ELYSIAN_GO_RECREATE_RECORDS="$scratch/recreate/records" cargo test --locked -p elysian-panel --lib \
    docker::recreate::tests::frozen_go_agent_rebuild_records -- --ignored --exact
  verify_go_recreate_records read
fi
if [ "${ELYSIAN_TEST_DOCKER_UPDATE_GO:-0}" = 1 ]; then
  mkdir -p "$scratch/update/go" "$scratch/update/records/rust"
  chmod 0700 "$scratch/update/records/rust"
  repo=$(git rev-parse --show-toplevel)
  git -C "$repo" archive "$(cat compat/go-revision)" apps/server-go | tar -x -C "$scratch/update/go"
  cp compat/docker_update_baseline_test.go "$scratch/update/go/apps/server-go/internal/docker/rust_update_records_test.go"
  verify_go_update_records() (
    cd "$scratch/update/go/apps/server-go"
    ELYSIAN_GO_UPDATE_PHASE="$1" ELYSIAN_GO_UPDATE_RECORDS="$scratch/update/records" \
      GOCACHE="$scratch/go-cache" GOTOOLCHAIN=local GOPROXY=off go test -count=1 \
      -run '^TestRustAgentUpdateRecords$' ./internal/docker
  )
  verify_go_update_records write
  ELYSIAN_GO_UPDATE_RECORDS="$scratch/update/records" cargo test --locked -p elysian-panel --lib \
    docker::container_mutations::tests::agent_lifecycle_uses_frozen_approval_target_and_docker_readback -- --exact
  verify_go_update_records read
fi
if [ "${ELYSIAN_TEST_DOCKER_EXEC_GO:-0}" = 1 ]; then
  mkdir -p "$scratch/exec/go" "$scratch/exec/records"
  repo=$(git rev-parse --show-toplevel)
  git -C "$repo" archive "$(cat compat/go-revision)" apps/server-go | tar -x -C "$scratch/exec/go"
  cp compat/docker_exec_baseline_test.go "$scratch/exec/go/apps/server-go/internal/docker/rust_exec_records_test.go"
  verify_go_exec_records() (
    cd "$scratch/exec/go/apps/server-go"
    ELYSIAN_GO_EXEC_PHASE="$1" ELYSIAN_GO_EXEC_RECORDS="$scratch/exec/records" \
      GOCACHE="$scratch/go-cache" GOTOOLCHAIN=local GOPROXY=off go test -count=1 \
      -run '^TestRustAgentExecRecords$' ./internal/docker
  )
  verify_go_exec_records write
  ELYSIAN_GO_EXEC_RECORDS="$scratch/exec/records" cargo test --locked -p elysian-panel --lib \
    docker::container_mutations::tests::exec_checks_frozen_scope_redacts_output_and_recovers_an_uncertain_stream -- --exact
  verify_go_exec_records read
fi
if [ "${ELYSIAN_TEST_DOCKER_SERVICE_GO:-0}" = 1 ]; then
  mkdir -p "$scratch/service/go" "$scratch/service/records"
  repo=$(git rev-parse --show-toplevel)
  git -C "$repo" archive "$(cat compat/go-revision)" apps/server-go | tar -x -C "$scratch/service/go"
  cp compat/docker_service_baseline_test.go "$scratch/service/go/apps/server-go/internal/docker/rust_service_records_test.go"
  (
    cd "$scratch/service/go/apps/server-go"
    GOCACHE="$scratch/go-cache" GOTOOLCHAIN=local GOPROXY=off go test -c \
      -o "$scratch/go-docker-service" ./internal/docker
  )
  export ELYSIAN_GO_SERVICE_RECORDS="$scratch/service/records"
  ELYSIAN_GO_SERVICE_PHASE=write "$scratch/go-docker-service" -test.run '^TestRustAgentServiceRecords$'
  cargo test --locked -p elysian-panel --lib \
    docker::container_mutations::tests::service_creation::frozen_agent_service_create_preserves_receipts_preflight_and_unknown_barriers -- --exact
  ELYSIAN_GO_SERVICE_PHASE=read "$scratch/go-docker-service" -test.run '^TestRustAgentServiceRecords$'
  unset ELYSIAN_GO_SERVICE_RECORDS
fi
if [ "${ELYSIAN_TEST_DOCKER_PULL_GO:-0}" = 1 ]; then
  mkdir -p "$scratch/pull/go" "$scratch/pull/records/rust-records"
  chmod 0700 "$scratch/pull/records/rust-records"
  repo=$(git rev-parse --show-toplevel)
  git -C "$repo" archive "$(cat compat/go-revision)" apps/server-go | tar -x -C "$scratch/pull/go"
  cp compat/docker_pull_baseline_test.go "$scratch/pull/go/apps/server-go/internal/docker/rust_pull_records_test.go"
  verify_go_pull_records() (
    cd "$scratch/pull/go/apps/server-go"
    ELYSIAN_GO_PULL_PHASE="$1" ELYSIAN_GO_PULL_RECORDS="$scratch/pull/records" \
      GOCACHE="$scratch/go-cache" GOTOOLCHAIN=local GOPROXY=off go test -count=1 \
      -run '^TestRustAgentPullRecords$' ./internal/docker
  )
  verify_go_pull_records write
  ELYSIAN_GO_PULL_RECORDS="$scratch/pull/records" cargo test --locked -p elysian-panel --lib \
    docker::image_tasks::tests::image_tools_bind_authority_and_keep_durable_pull_outcomes -- --exact
  verify_go_pull_records read
fi
if [ "${ELYSIAN_TEST_EXECUTION_CONFIG_GO:-0}" = 1 ]; then
  mkdir "$scratch/go"
  repo=$(git rev-parse --show-toplevel)
  git -C "$repo" archive "$(cat compat/go-revision)" apps/server-go/go.mod apps/server-go/go.sum \
    apps/server-go/internal/agent/execution/config | tar -x -C "$scratch/go"
  cp compat/execution_config_baseline_test.go \
    "$scratch/go/apps/server-go/internal/agent/execution/config/rust_interop_test.go"
  (
    cd "$scratch/go/apps/server-go"
    GOCACHE="$scratch/go-cache" GOTOOLCHAIN=local go test -c \
      -o "$scratch/go-execution-config" ./internal/agent/execution/config
  )
  ELYSIAN_GO_EXECUTION_CONFIG="$scratch/go-execution-config" \
    cargo test --locked -p elysian-panel --lib \
    http::agent::execution::tests::frozen_go_execution_config_interop -- --ignored --exact
fi
if [ "${ELYSIAN_TEST_TERMINAL_LIVE:-0}" = 1 ]; then
  cargo test --locked -p elysian-panel --lib docker_pty_reopens_on_shared_endpoint_and_reaps_original_exec -- --ignored
fi
if [ "${ELYSIAN_TEST_WORKSPACE_GO:-0}" = 1 ]; then
  mkdir "$scratch/go-workspace"
  repo=$(git rev-parse --show-toplevel)
  git -C "$repo" archive "$(cat compat/go-revision)" apps/server-go/go.mod apps/server-go/go.sum \
    apps/server-go/internal/agent/harness/workspace | tar -x -C "$scratch/go-workspace"
  cp compat/workspace_baseline_test.go \
    "$scratch/go-workspace/apps/server-go/internal/agent/harness/workspace/rust_interop_test.go"
  (
    cd "$scratch/go-workspace/apps/server-go"
    GOCACHE="$scratch/go-cache" GOTOOLCHAIN=local go test -c \
      -o "$scratch/go-workspace-test" ./internal/agent/harness/workspace
  )
  ELYSIAN_GO_WORKSPACE="$scratch/go-workspace-test" \
    cargo test --locked -p elysian-panel --test model_runtime \
    chat_worker::workspace::frozen_go_workspace_interop -- --ignored --exact
fi
if [ "${ELYSIAN_TEST_FILE_DISPATCH_GO:-0}" = 1 ]; then
  if [ "$(uname -s)" != Darwin ]; then
    printf '%s\n' 'Use verify-go.sh --model-runtime-interop for the Linux file dispatch fixture.' >&2
    exit 2
  fi
  repo=$(git rev-parse --show-toplevel)
  mkdir "$scratch/go-file-dispatch"
  git -C "$repo" archive "$(cat compat/go-revision)" apps/server-go | tar -x -C "$scratch/go-file-dispatch"
  cp compat/model_runtime_test.go \
    "$scratch/go-file-dispatch/apps/server-go/internal/agent/harness/sessionstore/sqlite/rust_model_runtime_test.go"
  rust_binary=$(cargo test --locked -p elysian-panel --test model_runtime --no-run --message-format=json \
    | jq -er 'select(.target.name == "model_runtime" and .profile.test and .executable) | .executable')
  revision_fixture="$PWD/compat/go-revision"
  (
    cd "$scratch/go-file-dispatch/apps/server-go"
    ELYSIAN_TEST_MODEL_RUNTIME_RUST_BIN="$rust_binary" ELYSIAN_TEST_MODEL_RUNTIME_REVISION="$revision_fixture" \
      GOCACHE="$scratch/go-cache" GOTOOLCHAIN=local go test -count=1 -v \
      -run '^TestRustFileDispatchInterop$' ./internal/agent/harness/sessionstore/sqlite
  )
fi
if [ "${ELYSIAN_TEST_EXECUTION_LIVE:-0}" = 1 ]; then
  cargo test --locked -p elysian-execution --lib \
    engine::tests::live_docker_stdio_and_script_reap_their_resources -- --ignored --exact
  cargo test --locked -p elysian-panel --lib \
    harness::workspace::script::tests::live_nonzero_script_stages_confirmed_workspace_changes -- --ignored --exact
fi
if [ "${ELYSIAN_TEST_SKILL_SCRIPT_LIVE:-0}" = 1 ]; then
  cargo test --locked -p elysian-panel --test model_runtime \
    chat_worker::skill_scripts::live_approved_skill_script_publishes_receipt_and_workspace -- --ignored --exact
fi
if [ "${ELYSIAN_TEST_DATABASE_LIVE:-0}" = 1 ]; then
  cargo test --locked -p elysian-panel --lib \
    tools::database::tests::provision::live::creates_and_reuses_official_database_engines -- --ignored --exact --nocapture
  cargo test --locked -p elysian-panel --test http \
    container_databases::live::official_images_work_through_panel_creation_and_removal -- --ignored --exact --nocapture
fi
if [ "${ELYSIAN_TEST_WEBSITES_LIVE:-0}" = 1 ]; then
  cargo test --locked -p elysian-panel --test startup website_live::deploys_sources_and_rolls_back -- --ignored --exact --nocapture
fi
clippy=(cargo clippy)
if ! cargo clippy --version >/dev/null 2>&1 && [ "$(rustc -vV)" = "$(rustc +stable -vV)" ]; then
  clippy=(cargo +stable clippy)
fi
"${clippy[@]}" --locked --workspace --all-targets -- -D warnings
