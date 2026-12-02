#!/usr/bin/env bash
set -euo pipefail
if [ "$#" -lt 3 ] || [ "$#" -gt 4 ]; then
  printf 'Usage: %s /absolute/path/rust-anything go-test-output rust-test-output [host|logs|helper|worker|jscompat|docker-views|model-wire]\n' "$0" >&2
  exit 2
fi
suite=${4:-host}
case "$suite" in
  host|logs|helper|worker|jscompat|docker-views|model-wire) ;;
  *) printf 'Unknown receipt suite: %s\n' "$suite" >&2; exit 2 ;;
esac
tool=$1
if [ "$("$tool" --version)" != "rust-anything 5.0.2" ]; then
  printf 'Expected rust-anything 5.0.2\n' >&2
  exit 2
fi
fixtures=$(cd "$(dirname "$0")" && pwd)
scratch=$(mktemp -d "${TMPDIR:-/tmp}/elysian-rust-replay.XXXXXXXX")
trap 'rm -rf -- "$scratch"' EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
extract_receipts() {
  sed -nE "s/^.*$suite-receipt ([a-z0-9-]+) (\\{.*\\})$/\\1 \\2/p" "$1"
}
extract_receipts "$2" > "$scratch/go.out"
extract_receipts "$3" > "$scratch/rust.out"
if [ "$suite" = docker-views ]; then
  # Engine fixtures include an isolated Unicode surrogate to exercise Go's JSON repair.
  python3 - "$fixtures/$suite.json" > "$scratch/inputs.jsonl" <<'PYTHON'
import json
import sys
with open(sys.argv[1], encoding="utf-8") as fixtures:
    for fixture in json.load(fixtures):
        name = fixture["name"]
        print(json.dumps({"name": name, "args": [name]}))
PYTHON
else
  jq -c '.[] | {name, args: [.name]}' "$fixtures/$suite.json" > "$scratch/inputs.jsonl"
fi
cat > "$scratch/receipt.sh" <<'SH'
set -euo pipefail
awk -v key="$2" '
  $1 == key {sub(/^[^ ]+ /, ""); line = $0; count++}
  END { if (count != 1) exit 1; print line }
' "$1" | jq -ceS 'walk(if type == "number" then . + 0 else . end)'
SH
cd "$scratch"
while IFS= read -r name; do
  for receipts in go.out rust.out; do
    if ! /bin/bash receipt.sh "$receipts" "$name" >/dev/null; then
      printf 'Expected one valid %s receipt in %s\n' "$name" "$receipts" >&2
      exit 1
    fi
  done
done < <(jq -r '.name' inputs.jsonl)
"$tool" app record . --no-traps --inputs inputs.jsonl -- /bin/bash receipt.sh go.out
"$tool" app replay . --build "/bin/bash receipt.sh rust.out"
