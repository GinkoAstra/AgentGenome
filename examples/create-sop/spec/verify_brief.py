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
TABLE_HEADERS = (
    ("原材料", "落点(Layer/挂载/裁判/排除)", "包内路径", "挂载对象", "职责与依据"),
    ("数据键", "来源", "去向", "路径与格式", "窄腰边界(只传什么/禁传什么)"),
    ("步骤编号", "形态(Script/Agent/Probe+适配/长跑保活)", "准入与门禁", "独立裁判", "退回与阻塞(300轮次/400)"),
)
# Node rows accept headings, lists and inline Markdown around the index.
NUMBER = r"[1-9]\d*(?:\.[1-9]\d*)*"
NODE = re.compile(
    rf"^\s*(?:#{{1,6}}\s+)?(?:[>*+-]\s+)?(?:\*\*)?`?({NUMBER})`?(?:\*\*)?"
    r"(?:[.)、:：]\s*|\s+|(?=\[))(.+)$"
)
BOUNDARY = re.compile(r"\[(?:纯代码|Agent|⏸️?\s*门禁|留白)(?:\s*\+\s*(?:纯代码|Agent|⏸️?\s*门禁|留白))*\](?!\()")
EDGE = re.compile(rf"(?<![\d.])({NUMBER})\s*(?:->|→)\s*(?=({NUMBER})(?![\d.]))")


def check_graph(lines: list[str]) -> set[str]:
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

    return indices


def fail(msg: str) -> None:
    print(f"decision_brief check failed: {msg}", file=sys.stderr)
    raise SystemExit(1)


def materials(path: Path) -> set[str]:
    data = json.loads(path.read_text()) if path.is_file() else {}
    names = set()
    for group in ("deterministic_scripts", "embedded_script_contents", "submodules"):
        for item in data.get(group) or []:
            if isinstance(item, dict):
                item = item.get("path") or item.get("name") or item.get("script")
            if isinstance(item, str) and item.strip():
                names.add(str(Path(item.strip())))
    return names


def material_key(source, sources):
    # 同名源文件需用项目内相对路径区分。唯一文件仍可用短名。
    base = Path(source).name
    return source if sum(Path(p).name == base for p in sources) > 1 else base


def table_rows(lines, header):
    def cells(line):
        return tuple(c.strip().strip("`") for c in re.split(r"(?<!\\)\|", line.strip().removeprefix("|").removesuffix("|")))

    start = next((i for i, line in enumerate(lines) if cells(line) == header), None)
    if start is None or start + 1 >= len(lines):
        fail(f"missing table header: {' | '.join(header)}")
    separator = cells(lines[start + 1])
    def rule(row):
        return all(re.fullmatch(r":?-+:?", c) for c in row)

    if len(separator) != len(header) or not rule(separator):
        fail(f"missing separator for {header[0]}")
    rows = []
    for line in lines[start + 2:]:
        if not line.strip() or "|" not in line:
            break
        row = cells(line)
        if row in TABLE_HEADERS:
            break
        if len(row) != len(header) or not all(row) or rule(row):
            fail(f"invalid row in {header[0]}: {line}")
        rows.append(row)
    if not rows:
        fail(f"empty table: {header[0]}")
    return rows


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

    indices = check_graph(non_empty_lines)
    assets, _, controls = [table_rows(text.splitlines(), header) for header in TABLE_HEADERS]
    for name, target, _, _, reason in assets:
        if target not in ("Layer", "挂载", "裁判", "排除", "无") or (target == "排除" and reason in ("无", "-", "待确认")):
            fail(f"invalid destination or reason for {name}")
    for step, *_ in controls:
        if step not in indices:
            fail(f"unknown control step {step}")
    expected = materials(ws / "inputs/existing_materials")
    listed = [str(Path(row[0])) for row in assets if row[1] != "无"]
    if len(set(listed)) != len(listed):
        fail("duplicate material in table")
    missing = [name for name in sorted(expected) if material_key(name, expected) not in listed and name not in listed]
    if missing:
        fail(f"missing from material table: {', '.join(sorted(missing))}")

    if "➡️" not in text and "默认推荐" not in text:
        fail("decision_brief.md must provide at least one `➡️ 默认推荐` choice so the user can approve directly")

    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except SystemExit:
        raise
    except Exception as exc:  # noqa: BLE001
        fail(str(exc))
