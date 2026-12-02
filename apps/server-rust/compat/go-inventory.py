"""Compare or refresh the compatibility inventory from the frozen Go fixture."""

import json
import sys
from pathlib import Path


def load_receipts(path):
    receipts = {}
    for line in Path(path).read_text().splitlines():
        kind, _, tail = line.partition(" ")
        if kind not in ("http-inventory", "tool-inventory", "schema-inventory"):
            continue
        label, _, payload = tail.partition(" ")
        key = (kind, label)
        if key in receipts:
            raise ValueError(f"Duplicate receipt: {key}")
        receipts[key] = json.loads(payload)
    return receipts


def combine(receipts):
    modes = [
        "local-demo",
        "docker-without-engine",
        "docker-with-engine",
        "bare-metal-without-engine",
        "bare-metal-with-engine",
    ]
    routes = {}
    tools = {}
    for mode in modes:
        for route in receipts["http-inventory", mode]:
            routes.setdefault(route, []).append(mode)
        for schema in receipts["tool-inventory", mode]:
            key = (schema["name"], schema["registryDigest"], schema.get("agentDigest", ""))
            entry = tools.setdefault(key, {**schema, "modes": []})
            entry["modes"].append(mode)
    return {
        "commit": Path("go-revision").read_text().strip(),
        "modes": modes,
        "http": [
            {"registration": route, "modes": routes[route]}
            for route in sorted(routes)
        ],
        "tools": [tools[key] for key in sorted(tools)],
        "harnessSqlite": receipts["schema-inventory", "harness"],
    }


def main():
    if sys.argv[3:] == ["--website-catalog"]:
        prefix = b"website-catalog "
        rows = [
            line[len(prefix):]
            for line in Path(sys.argv[1]).read_bytes().splitlines()
            if line.startswith(prefix)
        ]
        catalog = b"[\n" + b",\n".join(b"  " + row for row in rows) + b"\n]\n"
        target = Path("../panel/src/tools/website-catalog.json")
        if sys.argv[2] == "--write" and rows:
            target.write_bytes(catalog)
        elif target.read_bytes() != catalog:
            raise SystemExit("Frozen Go website descriptors differ from the Rust catalog")
        print(f"Go website catalog: {len(rows)} descriptors")
        return
    inventory = combine(load_receipts(sys.argv[1]))
    target = Path("go-inventory.json")
    serialized = json.dumps(inventory, ensure_ascii=False, indent=2) + "\n"
    if sys.argv[2] == "--write":
        target.write_text(serialized)
    elif target.read_text() != serialized:
        raise SystemExit("Go inventory differs from the checked-in fixture")
    print(
        f"Go inventory {inventory['commit'][:8]}: "
        f"{len(inventory['modes'])} modes, {len(inventory['http'])} HTTP registrations, "
        f"{len(inventory['tools'])} tool entries, "
        f"{len(inventory['harnessSqlite']['objects'])} Harness SQLite objects"
    )


if __name__ == "__main__":
    main()
