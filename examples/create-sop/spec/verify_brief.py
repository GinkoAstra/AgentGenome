#!/usr/bin/env python3
"""Out-of-tree control-plane verifier for Node 1 (`clarify` -> `out/decision_brief.md`)."""
from __future__ import annotations

import json
import re
import sys
from pathlib import Path

_P_USERS = "/" + "Users/[A-Za-z0-9._-]+"
_P_HOME = "/" + "home/[A-Za-z0-9._-]+"
_P_ROOT = "/" + "root/"
_P_QODER = "/" + "Qoder/"
HOST_PATH_RE = re.compile(rf"({_P_USERS}|{_P_HOME}|{_P_ROOT}|{_P_QODER}|C:\\Users\\)")
RAW_SCHEMA_JARGON = (
    "apiVersion: agentgenome.io/v1",
    "requireExactModel",
    "mountBranch",
    "verifier_ref",
    "allowedMentions",
)
# Node rows accept headings, lists and inline Markdown around the index.
NUMBER = r"[1-9]\d*(?:\.[1-9]\d*)*"
NODE = re.compile(
    rf"^\s*(?:#{{1,6}}\s+)?(?:[>*+-]\s+)?(?:\*\*)?`?({NUMBER})`?(?:\*\*)?"
    r"(?:[.)、:：]\s*|\s+|(?=\[))(.+)$"
)
BOUNDARY = re.compile(r"\[(?:纯代码|Agent|⏸️?\s*门禁|留白)(?:\s*\+\s*(?:纯代码|Agent|⏸️?\s*门禁|留白))*\](?!\()")
EDGE = re.compile(rf"(?<![\d.])({NUMBER})\s*(?:->|→)\s*(?=({NUMBER})(?![\d.]))")


def check_graph(lines: list[str]) -> None:
    indices = set()
    links = []
    for line in lines:
        links.extend(EDGE.findall(line.replace("`", "")))
        match = NODE.match(line)
        if not match or match[2].startswith(("->", "→")):
            continue
        index, label = match.groups()
        if not BOUNDARY.search(label):
            # A plain quantity in a fact list (e.g. "- 14 天") is not a step.
            if re.match(r"^\s*(?:[-+*]\s+)?[1-9]\d*\s+", line):
                continue
            fail(f"add [纯代码], [Agent], [⏸ 门禁] or [留白] to index {index}")
        if index in indices:
            fail(f"duplicate index {index}")
        indices.add(index)
    if not indices:
        fail("add numbered items such as 1. [纯代码] 清点")
    top = {i for i in indices if "." not in i}
    for index in indices - top:
        if index.rsplit(".", 1)[0] not in indices:
            fail(f"missing parent index for {index}")
    adjacent = {i: set() for i in top}
    for src, dst in links:
        if src not in indices or dst not in indices:
            fail(f"unknown endpoint in {src} -> {dst}")
        if src in top and dst in top:
            adjacent[src].add(dst)
            adjacent[dst].add(src)
    reached = set()
    pending = [min(top)]
    while pending:
        item = pending.pop()
        if item not in reached:
            reached.add(item)
            pending.extend(adjacent[item] - reached)
    if top - reached:
        fail(f"connect top-level items {sorted(top - reached)} with explicit edges such as 1 -> 2")


def fail(msg: str) -> None:
    print(f"decision_brief check failed: {msg}", file=sys.stderr)
    raise SystemExit(1)


def extract_script_basenames(mat_path: Path) -> list[str]:
    if not mat_path.is_file():
        return []
    raw = mat_path.read_text(encoding="utf-8", errors="replace").strip()
    if not raw:
        return []
    try:
        data = json.loads(raw)
    except json.JSONDecodeError:
        return []
    names: list[str] = []
    if isinstance(data, dict):
        items = data.get("deterministic_scripts") or []
        if isinstance(items, list):
            for item in items:
                if isinstance(item, str) and item.strip():
                    names.append(Path(item.strip()).name)
                elif isinstance(item, dict):
                    val = item.get("path") or item.get("name") or item.get("script")
                    if isinstance(val, str) and val.strip():
                        names.append(Path(val.strip()).name)
    return sorted(set(n for n in names if n))


def main() -> int:
    if len(sys.argv) < 2:
        fail("workspace root argument required")
    ws = Path(sys.argv[1])
    brief_path = ws / "out" / "decision_brief.md"
    if not brief_path.is_file():
        fail("missing out/decision_brief.md")

    text = brief_path.read_text(encoding="utf-8", errors="strict")
    non_empty_lines = [ln for ln in text.splitlines() if ln.strip()]
    if len(non_empty_lines) < 8:
        fail(f"out/decision_brief.md is too sparse ({len(non_empty_lines)} lines; expected 8..120)")
    if len(non_empty_lines) > 120:
        fail(f"out/decision_brief.md is too long ({len(non_empty_lines)} lines; keep <= 120 concise lines)")

    m = HOST_PATH_RE.search(text)
    if m:
        fail(f"hardcoded host home path `{m.group(0)}` is forbidden in decision_brief.md")

    for tok in RAW_SCHEMA_JARGON:
        if tok in text:
            fail(f"keep decision_brief.md in plain human language (remove raw schema token `{tok}`)")

    check_graph(non_empty_lines)

    if "➡️" not in text and "默认推荐" not in text:
        fail("decision_brief.md must provide at least one `➡️ 默认推荐` choice so the user can approve directly")

    expected_scripts = extract_script_basenames(ws / "inputs" / "existing_materials")
    missing = [s for s in expected_scripts if s not in text]
    if missing:
        fail(f"decision_brief.md omitted existing scripts from inputs/existing_materials: {', '.join(missing)}")

    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except SystemExit:
        raise
    except Exception as exc:  # noqa: BLE001
        fail(str(exc))
