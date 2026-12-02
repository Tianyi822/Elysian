#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."

# A short path leaves room for fixture names in Unix socket addresses on macOS.
scratch=$(mktemp -d /tmp/ely-rust.XXXXXXXX)
trap 'rm -rf -- "$scratch"' EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
mkdir -m 0700 "$scratch/tmp"
if [ -z "${ELYSIAN_WEB_DIST:-}" ]; then
  mkdir -m 0700 "$scratch/web"
  printf '%s\n' '<!doctype html><title>Elysian</title>' > "$scratch/web/index.html"
  export ELYSIAN_WEB_DIST="$scratch/web"
fi

export TMPDIR="$scratch/tmp"
export CARGO_TARGET_DIR="$scratch/target"
export CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0
cargo test --locked --workspace --all-targets
if [ "${ELYSIAN_TEST_TERMINAL_LIVE:-0}" = 1 ]; then
  cargo test --locked -p elysian-panel --lib docker_pty_reopens_on_shared_endpoint_and_reaps_original_exec -- --ignored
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
cargo clippy --locked --workspace --all-targets -- -D warnings
