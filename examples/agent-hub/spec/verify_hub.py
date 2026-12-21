#!/usr/bin/env python3
"""校验只读目录快照和隔离交付状态。"""
import hashlib
import json
from pathlib import Path
import re
import sys


def fail(msg):
    sys.stderr.write(f"verify_hub failed: {msg}\n")
    raise SystemExit(1)


def fingerprint(path):
    digest = hashlib.sha256()
    total = 0
    if path.is_symlink() or not path.exists():
        fail(f"invalid source {path}")
    for file in sorted(path.rglob("*")) if path.is_dir() else [path]:
        if file.is_symlink():
            fail(f"symbolic source {file}")
        if file.is_dir():
            continue
        if not file.is_file() or file.stat().st_nlink != 1:
            fail(f"non-regular source {file}")
        data = file.read_bytes()
        digest.update(file.relative_to(path).as_posix().encode() + b"\0")
        digest.update(len(data).to_bytes(8, "big"))
        digest.update(data)
        total += len(data)
    return digest.hexdigest(), total


def verify_ports(item, direction):
    entries = item.get(direction)
    if not isinstance(entries, list):
        fail(f"{item['name']}: invalid {direction}")
    seen = set()
    for port in entries:
        if not isinstance(port, dict):
            fail(f"invalid {direction} entry")
        key = port.get("key")
        if not isinstance(key, str) or not key.strip() or key in seen:
            fail(f"invalid or duplicate {direction} key")
        seen.add(key)
        if port.get("format") not in ("markdown", "json", "csv", "binary"):
            fail(f"invalid format for {key}")
        if "schema" not in port or not isinstance(port["schema"], (str, type(None))):
            fail(f"invalid schema for {key}")
        if direction == "inputs" and not isinstance(port.get("required"), bool):
            fail(f"invalid required flag for {key}")


def main():
    if len(sys.argv) < 2:
        fail("usage: verify_hub.py <workspace>")
    ws = Path(sys.argv[1]).resolve()
    vol = ws / "volumes" / "hub-catalog"
    cat_file = vol / "catalog.json"
    if cat_file.resolve() != cat_file or not cat_file.is_file() or cat_file.stat().st_size == 0:
        fail("missing or empty volumes/hub-catalog/catalog.json")
    try:
        raw = cat_file.read_bytes()
        catalog = json.loads(raw)
    except Exception as exc:
        fail(f"invalid catalog.json: {exc}")
    if not isinstance(catalog, dict) or not catalog:
        fail("catalog.json must be a non-empty object")
    for k, item in catalog.items():
        if not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9_.-]{0,79}", k):
            fail("invalid capability name")
        if not isinstance(item, dict) or item.get("name") != k:
            fail(f"catalog key mismatch: {k}")
        if item.get("type") not in ("skill", "subagent", "sop"):
            fail(f"invalid capability type for {k}: {item.get('type')}")
        src = vol / "source" / k
        if src.resolve() != src:
            fail("symbolic source")
        if not all(isinstance(item.get(field), str) for field in ("description", "version")):
            fail(f"invalid metadata for {k}")
        if type(item.get("bytes")) is not int:
            fail(f"invalid byte count for {k}")
        verify_ports(item, "inputs")
        verify_ports(item, "outputs")
        digest, size = fingerprint(src)
        if (digest[:16], size, digest) != (item.get("sha256_16"), item.get("bytes"), item.get("sha256")):
            fail(f"source digest mismatch for {k}")

        for field, filename in (("usage", "USAGE.md"), ("readme", "README.md")):
            path = src / filename
            expected = path.relative_to(vol).as_posix() if path.is_file() else None
            if field not in item or item[field] != expected:
                fail(f"invalid {field} path for {k}")
            if expected and path.stat().st_mode & 0o222:
                fail(f"writable {field} for {k}")

    checksum = vol / "catalog.sha256"
    if not checksum.is_file() or checksum.is_symlink() or checksum.stat().st_mode & 0o222:
        fail("missing or unsafe catalog.sha256")
    if checksum.read_bytes().strip() != hashlib.sha256(raw).hexdigest().encode("ascii"):
        fail("catalog.json digest mismatch")

    state = ws / "hub-state"
    if state.exists():
        if state.is_symlink() or state.resolve() != state.absolute():
            fail("hub-state cannot be a symlink")
        exports = state / "exports"
        if exports.exists():
            for p in [exports, *exports.rglob("*")]:
                if p.is_symlink():
                    fail(f"symlink in exports: {p}")
            for digest_dir in exports.iterdir():
                if not digest_dir.is_dir():
                    fail(f"unexpected file under exports: {digest_dir}")
                for item_path in digest_dir.iterdir():
                    for p in [item_path, *item_path.rglob("*")]:
                        if p.stat().st_mode & 0o222:
                            fail(f"writable export detected: {p}")
        targets = state / "targets"
        if targets.exists():
            for cli_dir in targets.iterdir():
                for home_dir in cli_dir.iterdir() if cli_dir.is_dir() else []:
                    store_root = (home_dir / ".agents").resolve()
                    for p in home_dir.rglob("*"):
                        if p.is_symlink() and not p.resolve().is_relative_to(store_root):
                            fail(f"symlink escapes isolated store: {p}")
        ledger = state / "ledger.jsonl"
        if ledger.is_file():
            for line in ledger.read_text(encoding="utf-8").splitlines():
                rec = json.loads(line)
                if not isinstance(rec, dict) or set(rec) != {"at", "name", "event", "caller"}:
                    fail("invalid ledger entry")


if __name__ == "__main__":
    main()
