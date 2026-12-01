#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
host=$(rustc -vV | sed -n 's/^host: //p')
linker="$(rustc --print sysroot)/lib/rustlib/$host/bin/rust-lld"
if [ -n "${ELYSIAN_LINUX_ARTIFACT_DIR:-}" ]; then
  mkdir -p -- "$ELYSIAN_LINUX_ARTIFACT_DIR"
  target_dir="$(cd "$ELYSIAN_LINUX_ARTIFACT_DIR" && pwd -P)"
else
  scratch="$(mktemp -d "${TMPDIR:-/tmp}/elysian-rust-linux.XXXXXXXX")"
  trap 'rm -rf -- "$scratch"' EXIT
  trap 'exit 130' INT
  trap 'exit 143' TERM
  target_dir="$scratch/artifacts"
  mkdir -m 0755 "$target_dir"
fi
export CARGO_INCREMENTAL="${CARGO_INCREMENTAL:-0}"
export CARGO_PROFILE_DEV_DEBUG="${CARGO_PROFILE_DEV_DEBUG:-0}"
export CARGO_PROFILE_TEST_DEBUG="${CARGO_PROFILE_TEST_DEBUG:-0}"
for arch in aarch64 x86_64; do
  target="$arch-unknown-linux-musl"
  options=(
    --locked --target "$target" --target-dir "$target_dir"
    --config "target.$target.linker='$linker'"
    --config "target.$target.rustflags=['-C','linker-flavor=ld.lld']"
    --message-format=json
  )
  cargo test "${options[@]}" --workspace --tests --no-run > "$target_dir/$arch-tests.json"
  cargo build "${options[@]}" -p elysian-panel --example sample-host --bin elysian-candidate --bin elysian > "$target_dir/$arch-example.json"
  cargo build "${options[@]}" -p elysian-platform-helper --bin platform-helper > "$target_dir/$arch-helper.json"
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
  echo "$target"
  receipt=$(docker run --rm --network none --read-only --cap-drop ALL --security-opt no-new-privileges \
    --user 65534:65534 --tmpfs /tmp:exec,mode=1777 -e HOME=/tmp \
    -e "ELYSIAN_TEST_CANDIDATE=/artifacts/${candidate#"$target_dir/"}" \
    -e "ELYSIAN_TEST_PANEL=/artifacts/${panel#"$target_dir/"}" \
    -e "ELYSIAN_TEST_PLATFORM_HELPER=/artifacts/${helper#"$target_dir/"}" \
    -e "ELYSIAN_TEST_EMBEDDED_WEB=${ELYSIAN_WEB_DIST:+1}" \
    -v "$target_dir:/artifacts:ro" \
    golang:1.27.4-bookworm sh -ec '
      sample=$1
      shift
      for test_binary do
        "$test_binary" >&2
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
    ' check "/artifacts/${example#"$target_dir/"}" "${tests[@]}")
  jq -e '.memory.totalMb > 0 and .cpu.cores > 0 and
    (.disks | any(.mount == "/" and .totalMb > 0))' <<< "$receipt"
  # Only temporary container-owned sockets are exposed to this root ownership test.
  docker run --rm --network none --read-only --cap-drop ALL --security-opt no-new-privileges \
    --user 0:0 --tmpfs /tmp:exec,mode=1777 -e HOME=/tmp \
    -e "ELYSIAN_TEST_PLATFORM_HELPER=/artifacts/${helper#"$target_dir/"}" \
    -v "$target_dir:/artifacts:ro" golang:1.27.4-bookworm \
    "/artifacts/${helper_tests#"$target_dir/"}" --exact socket_cleanup_rechecks_owner_and_listener
  docker run --rm --network none --read-only --cap-drop ALL --cap-add SETUID --cap-add SETGID \
    --security-opt no-new-privileges --user 0:0 --tmpfs /tmp:exec,mode=1777 \
    -v "$target_dir:/artifacts:ro" golang:1.27.4-bookworm \
    "/artifacts/${sqlite_tests#"$target_dir/"}" --exact sqlite_parent_applies_configured_identity
  bash compat/verify-go.sh --worker-interop "$candidate"
  bash compat/verify-go.sh --worker-parent-interop "$agent_worker_tests"
  bash compat/verify-go.sh --auth-interop "$panel"
  bash compat/verify-go.sh --model-config-interop "$http_tests"
  bash compat/verify-go.sh --model-runtime-interop "$model_runtime_tests"
  bash compat/verify-go.sh --files-interop "$panel_lib_tests"
  bash compat/verify-go.sh --harness-inspector-interop "$inspector_tests"
  bash compat/verify-go.sh --harness-store-interop "$harness_store_tests" "$candidate"
  python3 compat/verify-supervisor.py "$candidate"
done
