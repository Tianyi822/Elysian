#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
if [ "$#" -eq 0 ]; then
  architectures=(aarch64 x86_64)
elif [ "$#" -eq 1 ] && [ "$1" = arm64 ]; then
  architectures=(aarch64)
elif [ "$#" -eq 1 ] && [ "$1" = amd64 ]; then
  architectures=(x86_64)
else
  printf 'Usage: %s [arm64|amd64]\n' "$0" >&2
  exit 2
fi
host=$(rustc -vV | sed -n 's/^host: //p')
linker="$(rustc --print sysroot)/lib/rustlib/$host/bin/rust-lld"
scratch="$(mktemp -d "${TMPDIR:-/tmp}/elysian-rust-linux.XXXXXXXX")"
trap 'rm -rf -- "$scratch"' EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
embedded_web="${ELYSIAN_WEB_DIST:+1}"
if [ -z "$embedded_web" ]; then
  mkdir -m 0700 "$scratch/web"
  printf '%s\n' '<!doctype html><title>Elysian</title>' > "$scratch/web/index.html"
  export ELYSIAN_WEB_DIST="$scratch/web"
fi
if [ -n "${ELYSIAN_LINUX_ARTIFACT_DIR:-}" ]; then
  mkdir -p -- "$ELYSIAN_LINUX_ARTIFACT_DIR"
  target_dir="$(cd "$ELYSIAN_LINUX_ARTIFACT_DIR" && pwd -P)"
  keep_artifacts=1
else
  target_dir="$scratch/artifacts"
  mkdir -m 0755 "$target_dir"
  keep_artifacts=0
fi
export CARGO_INCREMENTAL="${CARGO_INCREMENTAL:-0}"
export CARGO_PROFILE_DEV_DEBUG="${CARGO_PROFILE_DEV_DEBUG:-0}"
export CARGO_PROFILE_TEST_DEBUG="${CARGO_PROFILE_TEST_DEBUG:-0}"
default_image="${ELYSIAN_GO_TEST_IMAGE:-golang:1.27.4-bookworm}"
if [ "${ELYSIAN_RUST_USE_ZIG:-0}" = 1 ]; then
  if [ "$(zig version)" != 0.15.2 ]; then
    printf '%s\n' 'Linux musl verification requires Zig 0.15.2.' >&2
    exit 2
  fi
  export ZIG_LOCAL_CACHE_DIR="$scratch/zig-local" ZIG_GLOBAL_CACHE_DIR="$scratch/zig-global"
  zig_cc="$(git rev-parse --show-toplevel)/scripts/rust-musl-cc.sh"
fi
mkdir -m 0755 "$scratch/ufw"
printf '%s\n' 'ENABLED=no' > "$scratch/ufw/ufw.conf"
build_artifacts() {
  local receipt=$1
  shift
  if ! cargo "$@" > "$receipt"; then
    jq -r 'select(.reason == "compiler-message") | .message.rendered // empty' "$receipt" >&2
    return 1
  fi
}
watcher_failures=()
for arch in "${architectures[@]}"; do
  case "$arch" in
    aarch64) docker_arch=arm64; image="${ELYSIAN_GO_TEST_IMAGE_ARM64:-$default_image}" ;;
    x86_64) docker_arch=amd64; image="${ELYSIAN_GO_TEST_IMAGE_AMD64:-$default_image}" ;;
  esac
  # Apply the same platform to the test runner, Go interop, and Supervisor fixtures.
  export DOCKER_DEFAULT_PLATFORM="linux/$docker_arch"
  export ELYSIAN_GO_TEST_IMAGE="$image"
  image_arch=$(docker run --rm --network none --read-only --cap-drop ALL \
    --security-opt no-new-privileges "$image" dpkg --print-architecture)
  if [ "$image_arch" != "$docker_arch" ]; then
    printf 'Linux fixture architecture mismatch: expected %s, got %s\n' "$docker_arch" "$image_arch" >&2
    exit 1
  fi
  target="$arch-unknown-linux-musl"
  if [ "${ELYSIAN_RUST_USE_ZIG:-0}" = 1 ]; then
    export ELYSIAN_RUST_ZIG_TARGET="$arch-linux-musl"
    export "CC_${target//-/_}=$zig_cc" "AR_${target//-/_}=zig ar" "RANLIB_${target//-/_}=zig ranlib"
  fi
  options=(
    --locked --target "$target" --target-dir "$target_dir"
    --config "target.$target.linker='$linker'"
    --config "target.$target.rustflags=['-C','linker-flavor=ld.lld']"
    --message-format=json
  )
  build_artifacts "$target_dir/$arch-tests.json" test "${options[@]}" --workspace --tests --no-run
  build_artifacts "$target_dir/$arch-example.json" build "${options[@]}" -p elysian-panel --example sample-host --bin elysian-candidate --bin elysian
  build_artifacts "$target_dir/$arch-helper.json" build "${options[@]}" -p elysian-platform-helper --bin platform-helper
  tests=()
  while IFS= read -r binary; do
    tests+=("/artifacts/${binary#"$target_dir/"}")
  done < <(jq -r 'select(.profile.test and .executable) | .executable' "$target_dir/$arch-tests.json")
  if [ "${#tests[@]}" -eq 0 ]; then
    printf 'No test executables for %s\n' "$target" >&2
    exit 1
  fi
  example=$(jq -er 'select(.target.name == "sample-host" and .executable) | .executable' "$target_dir/$arch-example.json")
  candidate=$(jq -er 'select(.target.name == "elysian-candidate" and .executable) | .executable' "$target_dir/$arch-example.json")
  panel=$(jq -er 'select(.target.name == "elysian" and .executable) | .executable' "$target_dir/$arch-example.json")
  helper=$(jq -er 'select(.target.name == "platform-helper" and .executable) | .executable' "$target_dir/$arch-helper.json")
  helper_tests=$(jq -er 'select(.profile.test and .target.name == "compat" and (.package_id | contains("elysian-platform-helper")) and .executable) | .executable' "$target_dir/$arch-tests.json")
  sqlite_tests=$(jq -er 'select(.profile.test and .target.name == "sqlite_worker" and .executable) | .executable' "$target_dir/$arch-tests.json")
  agent_worker_tests=$(jq -er 'select(.profile.test and .target.name == "agent_worker_process" and .executable) | .executable' "$target_dir/$arch-tests.json")
  inspector_tests=$(jq -er 'select(.profile.test and .target.name == "harness_inspector" and .executable) | .executable' "$target_dir/$arch-tests.json")
  harness_store_tests=$(jq -er 'select(.profile.test and .target.name == "harness_store" and .executable) | .executable' "$target_dir/$arch-tests.json")
  http_tests=$(jq -er 'select(.profile.test and .target.name == "http" and .executable) | .executable' "$target_dir/$arch-tests.json")
  model_runtime_tests=$(jq -er 'select(.profile.test and .target.name == "model_runtime" and .executable) | .executable' "$target_dir/$arch-tests.json")
  panel_lib_tests=$(jq -er 'select(.profile.test and .target.name == "elysian_panel" and .executable) | .executable' "$target_dir/$arch-tests.json")
  startup_tests=$(jq -er 'select(.profile.test and .target.name == "startup" and .executable) | .executable' "$target_dir/$arch-tests.json")
  startup_smoke=bare_metal_startup_serves_both_ports_and_creates_credentials_only_once
  echo "$target"
  bash compat/verify-go.sh --docker-operations-interop "$panel_lib_tests"
  receipt=$(docker run --rm --network none --read-only --cap-drop ALL --security-opt no-new-privileges \
    --user 65534:65534 --tmpfs /tmp:exec,mode=1777 --tmpfs /nonexistent:mode=1777 -e HOME=/tmp \
    -e "ELYSIAN_TEST_CANDIDATE=/artifacts/${candidate#"$target_dir/"}" \
    -e "ELYSIAN_TEST_PANEL=/artifacts/${panel#"$target_dir/"}" \
    -e "ELYSIAN_TEST_PLATFORM_HELPER=/artifacts/${helper#"$target_dir/"}" \
    -e "ELYSIAN_TEST_EMBEDDED_WEB=$embedded_web" \
    -v "$target_dir:/artifacts:ro" \
    "$image" sh -ec '
      sample=$1 startup=$2 model_runtime=$3 startup_smoke=$4
      shift 4
      for test_binary do
        if [ "$test_binary" = "$startup" ]; then
          "$test_binary" --skip "$startup_smoke" >&2
        elif [ "$test_binary" = "$model_runtime" ]; then
          # Each fixture can start a panel, Agent Worker, and local servers.
          "$test_binary" --test-threads=4 >&2
        else
          "$test_binary" >&2
        fi
      done
      if [ "$ELYSIAN_TEST_EMBEDDED_WEB" = 1 ]; then
        mkdir -p /tmp/panel-fixture/state /tmp/panel-fixture/config
        umask 077
        epoch=2026-10-02T06:00:00.000Z
        now=$(date +%s)000
        printf "{\"version\":1,\"username\":\"fixture\",\"passwordHash\":\"unused\",\"passwordChangedAt\":\"%s\"}" "$epoch" > /tmp/panel-fixture/config/panel-credentials.json
        printf "{\"version\":1,\"sessions\":[{\"id\":\"fixture-session\",\"createdAt\":%s,\"lastUsedAt\":%s,\"pwdEpoch\":\"%s\"}]}" "$now" "$now" "$epoch" > /tmp/panel-fixture/state/panel-sessions.json
        ELYSIAN_DOCKER=1 ELYSIAN_DOCKER_SOCKET=/tmp/absent-docker.sock ELYSIAN_CADDY_SOCKET=/tmp/absent-caddy.sock \
          "$ELYSIAN_TEST_CANDIDATE" /tmp/panel-fixture 58100 58101 >&2 &
        panel_pid=$!
        trap "kill $panel_pid 2>/dev/null || true; wait $panel_pid" EXIT
        curl -fsS --retry 3 --retry-connrefused http://127.0.0.1:58100/api/health >/tmp/public-health
        curl -fsS http://127.0.0.1:58101/api/health >/tmp/private-health
        cmp /tmp/public-health /tmp/private-health
        curl -fsS http://127.0.0.1:58100/settings >/tmp/embedded.html
        grep -q "<title>Elysian</title>" /tmp/embedded.html
        test "$(curl -sS -o /dev/null -w "%{http_code}" http://127.0.0.1:58100/api/platform/memory)" = 401
        curl -fsSN --max-time 2 --cookie elysian_session=fixture-session http://127.0.0.1:58100/api/events > /tmp/events || test "$?" = 28
        grep -q "^retry: 5000$" /tmp/events
        grep -q "^event: resource/sample$" /tmp/events
        curl -fsS --cookie elysian_session=fixture-session "http://127.0.0.1:58100/api/resources/history?range=5m" > /tmp/history
        grep -q "\"networkIo\":" /tmp/history
        curl -fsS --cookie elysian_session=fixture-session http://127.0.0.1:58100/api/platform/dependencies > /tmp/dependencies
        grep -q "\"state\":\"missing\"" /tmp/dependencies
        curl -fsS --cookie elysian_session=fixture-session "http://127.0.0.1:58100/api/logs/runtime?limit=1" > /tmp/logs
        grep -q "\"source\":\"server.lifecycle\"" /tmp/logs
        test "$(curl -fsS --cookie elysian_session=fixture-session http://127.0.0.1:58100/api/agent/model-services)" = "[]"
        mkdir -p /tmp/panel-fixture/state/panel-maintenance
        task=0123456789abcdef0123456789abcdef
        printf "{\"id\":\"%s\",\"kind\":\"update\",\"state\":\"recovery-failed\",\"oldPorts\":{\"frontendPort\":58100,\"backendPort\":58101},\"newPorts\":{\"frontendPort\":58100,\"backendPort\":58101}}" "$task" > "/tmp/panel-fixture/state/panel-maintenance/$task.json"
        test "$(curl -sS -o /dev/null -w "%{http_code}" -X POST --cookie elysian_session=fixture-session -H "Origin: http://127.0.0.1:58100" -H "Content-Type: application/json" --data "{}" http://127.0.0.1:58100/api/logs/runtime/clear)" = 409
        curl -fsS --cookie elysian_session=fixture-session "http://127.0.0.1:58100/api/logs/runtime?limit=10" > /tmp/logs
        grep -q "\"source\":\"server.lifecycle\"" /tmp/logs
        kill "$panel_pid"
        wait "$panel_pid"
        trap - EXIT
      fi
      exec "$sample"
    ' check "/artifacts/${example#"$target_dir/"}" "/artifacts/${startup_tests#"$target_dir/"}" \
      "/artifacts/${model_runtime_tests#"$target_dir/"}" "$startup_smoke" "${tests[@]}")
  jq -e '.memory.totalMb > 0 and .cpu.cores > 0 and
    (.disks | any(.mount == "/" and .totalMb > 0))' <<< "$receipt"
  # The installed entry requires a root-owned firewall lock, even with UFW disabled.
  docker run --rm --network none --read-only --cap-drop ALL --security-opt no-new-privileges \
    --user 0:0 --tmpfs /tmp:exec,mode=1777 --tmpfs /run:mode=0755 \
    -e "ELYSIAN_TEST_PANEL=/artifacts/${panel#"$target_dir/"}" \
    -v "$scratch/ufw:/etc/ufw:ro" -v "$target_dir:/artifacts:ro" "$image" \
    "/artifacts/${startup_tests#"$target_dir/"}" --exact "$startup_smoke"
  # Account commands need writable passwd, shadow, and home files in this disposable container.
  docker run --rm --network none --cap-drop ALL --cap-add CHOWN --cap-add DAC_OVERRIDE \
    --cap-add FOWNER --cap-add SETUID --cap-add SETGID --security-opt no-new-privileges \
    -v "$candidate:/elysian-candidate:ro" -v "$PWD/compat/verify-users-linux.sh:/verify-users-linux.sh:ro" \
    --entrypoint sh "$image" /verify-users-linux.sh
  # Only temporary container-owned sockets are exposed to this root ownership test.
  docker run --rm --network none --read-only --cap-drop ALL --security-opt no-new-privileges \
    --user 0:0 --tmpfs /tmp:exec,mode=1777 -e HOME=/tmp \
    -e "ELYSIAN_TEST_PLATFORM_HELPER=/artifacts/${helper#"$target_dir/"}" \
    -v "$target_dir:/artifacts:ro" "$image" \
    "/artifacts/${helper_tests#"$target_dir/"}" --exact socket_cleanup_rechecks_owner_and_listener
  docker run --rm --network none --read-only --cap-drop ALL --cap-add SETUID --cap-add SETGID \
    --security-opt no-new-privileges --user 0:0 --tmpfs /tmp:exec,mode=1777 \
    -v "$target_dir:/artifacts:ro" "$image" \
    "/artifacts/${sqlite_tests#"$target_dir/"}" --exact sqlite_parent_applies_configured_identity
  docker run --rm --network none --read-only --cap-drop ALL --cap-add CHOWN --cap-add DAC_OVERRIDE \
    --cap-add FOWNER --cap-add SYS_CHROOT --cap-add SETUID --cap-add SETGID --security-opt no-new-privileges \
    --user 0:0 --tmpfs /tmp:exec,mode=1777 -e HOME=/tmp \
    -e "ELYSIAN_TEST_CANDIDATE=/artifacts/${candidate#"$target_dir/"}" \
    -v "$target_dir:/artifacts:ro" "$image" \
    "/artifacts/${http_tests#"$target_dir/"}" --ignored --exact \
    databases::sqlite_http_confined_worker_uses_private_panel_root
  bash compat/verify-go.sh --worker-interop "$candidate"
  bash compat/verify-go.sh --worker-parent-interop "$agent_worker_tests"
  bash compat/verify-go.sh --auth-interop "$panel"
  bash compat/verify-go.sh --model-config-interop "$http_tests"
  bash compat/verify-go.sh --model-runtime-interop "$model_runtime_tests"
  bash compat/verify-go.sh --files-interop "$panel_lib_tests"
  bash compat/verify-go.sh --sqlite-interop "$http_tests" "$candidate"
  bash compat/verify-go.sh --harness-inspector-interop "$inspector_tests"
  bash compat/verify-go.sh --harness-store-interop "$harness_store_tests" "$candidate"
  python3 compat/verify-supervisor.py "$candidate"
  # This check also requires a native /proc executable identity.
  if ! docker run --rm --network none --read-only --cap-drop ALL --security-opt no-new-privileges \
    --user 0:0 --tmpfs /tmp:exec,mode=1777 -v "$target_dir:/artifacts:ro" "$image" \
    "/artifacts/${panel_lib_tests#"$target_dir/"}" --ignored --exact \
    firewall::lifecycle::tests::helper_upgrade_and_recovery_keep_a_verified_watcher; then
    watcher_failures+=("$docker_arch")
  fi
  if [ "$keep_artifacts" -eq 0 ]; then
    rm -rf -- "$target_dir/$target"
    rm -f -- "$target_dir/$arch-tests.json" "$target_dir/$arch-example.json" "$target_dir/$arch-helper.json"
  fi
done
if [ "${#watcher_failures[@]}" -gt 0 ]; then
  printf 'Firewall watcher executable identity check failed for %s.\n' "${watcher_failures[*]}" >&2
  exit 1
fi
