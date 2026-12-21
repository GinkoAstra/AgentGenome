#!/usr/bin/env python3
"""Out-of-tree control-plane verifier for Node 2 (`build_package` -> `out/package_archive.tar.gz`)."""
from __future__ import annotations

import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile
from itertools import chain
from pathlib import Path

def fail(msg: str) -> None:
    print(f"package_archive check failed: {msg}", file=sys.stderr)
    raise SystemExit(1)


def material_key(source, sources):
    # 同名源文件需用项目内相对路径区分。唯一文件仍可用短名。
    base = Path(source).name
    return source if sum(Path(p).name == base for p in sources) > 1 else base


def safe_extract_tar(tar_path: Path, dst: Path) -> None:
    if not tar_path.is_file() or tar_path.is_symlink():
        fail("missing regular out/package_archive.tar.gz")
    seen = set()
    size = 0
    with tarfile.open(tar_path, "r|gz") as tf:
        for member in tf:
            rel = Path(member.name)
            size += member.size
            if len(seen) >= 4096 or size > 64 * 1024 * 1024:
                fail("archive exceeds 4096 entries or 64 MiB of file contents")
            if rel.is_absolute() or ".." in rel.parts or rel in seen or "\\" in member.name:
                fail(f"unsafe or duplicate archive entry {rel}")
            seen.add(rel)
            dest = dst / rel
            if member.isdir():
                dest.mkdir(parents=True, exist_ok=True)
            elif member.isfile():
                dest.parent.mkdir(parents=True, exist_ok=True)
                with tf.extractfile(member) as src, dest.open("xb") as out:
                    shutil.copyfileobj(src, out)
            else:
                fail(f"archive must only contain files and directories: {rel}")


def compile_package(pkg: Path) -> dict:
    binary = os.environ.get("AGENTGENOME_BIN") or shutil.which("agentgenome")
    if not binary or not Path(binary).is_file():
        fail("compiler unavailable, set AGENTGENOME_BIN to the current CLI")
    with tempfile.TemporaryDirectory(prefix="ag-compile-") as home:
        proc = subprocess.run(
            [str(Path(binary).resolve()), "compile", str(pkg), "--json", "--data-dir", home],
            cwd=home, env={"HOME": home, "PATH": os.defpath},
            capture_output=True, text=True, timeout=30,
        )
    if proc.returncode:
        fail(f"compiler rejected package: {proc.stderr.strip()[:1200]}")
    try:
        summary = json.loads(proc.stdout)
    except ValueError:
        fail("compiler must support compile --json")
    if not summary.get("nodes") or not all(n["verifier"] for n in summary["nodes"]):
        fail("bind a verifier to every node")
    return summary


def build_package(pkg: Path) -> None:
    binary = os.environ.get("AGENTGENOME_BIN") or shutil.which("agentgenome")
    if not binary:
        fail("compiler unavailable")
    with tempfile.TemporaryDirectory(prefix="ag-build-") as home:
        proc = subprocess.run(
            [str(Path(binary).resolve()), "build", str(pkg), "--data-dir", home],
            cwd=home, env={"HOME": home, "PATH": os.defpath},
            capture_output=True, text=True, timeout=120,
        )
    if proc.returncode:
        fail(proc.stderr.strip()[:1600] or "package build failed")


def missing_keys(obj):
    if isinstance(obj, dict):
        for key, value in obj.items():
            yield {k: v for k, v in obj.items() if k != key}
            for nested in missing_keys(value):
                yield {**obj, key: nested}
    elif isinstance(obj, list):
        for i, value in enumerate(obj):
            for nested in missing_keys(value):
                yield obj[:i] + [nested] + obj[i + 1:]


def layout_lines(text):
    # 表头和列数固定，连续的数据行归为一个可重复槽位。
    rows = [line.strip() for line in text.splitlines()]
    header = None
    for index, row in enumerate(rows):
        if "|" not in row:
            header = None
        if re.match(r"^#{1,6}\s+", row):
            yield index, ("heading", row)
        elif "|" in row:
            inner = row.removeprefix("|").removesuffix("|")
            cells = tuple(c.strip() for c in re.split(r"(?<!\\)\|", inner))
            if header is not None and index == header + 1:
                yield index, ("separator", len(cells))
            elif header is None and index + 1 < len(rows) and "|" in rows[index + 1] and re.fullmatch(r"[-:| \t]+", rows[index + 1]):
                header = index
                yield index, ("header", cells)
            else:
                yield index, ("data", len(cells))
        elif re.search(r"[┌┐│└┘├┤┬┴┼◇]|[━─]{3}", row):
            yield index, ("box", re.sub(r"[━─]+", "─", re.sub(r"[^┌┐│└┘├┤┬┴┼◇━─]", "", row)))


def skeleton(layout):
    previous = -2
    result = []
    for index, item in layout:
        if not (item[0] == "data" and previous + 1 == index and result[-1] == item):
            result.append(item)
        previous = index
    return result


def damaged_samples(text: str, fmt: str, template: str):
    if fmt == "json":
        obj = json.loads(text)
        if not isinstance(obj, (dict, list)) or not obj:
            fail("golden JSON needs a non-empty object or array")
        def shape(v):
            if isinstance(v, dict):
                return {k: shape(x) for k, x in v.items()}
            if isinstance(v, list):
                items = [shape(x) for x in v]
                return items[:1] if items and all(x == items[0] for x in items) else items
            return None
        if shape(json.loads(template)) != shape(obj):
            fail("golden JSON template keys differ")
        for broken in missing_keys(obj):
            yield json.dumps(broken, ensure_ascii=False)
    else:
        layout = list(layout_lines(text))
        if not layout or skeleton(layout) != skeleton(layout_lines(template)):
            fail("golden Markdown template layout differs")
        lines = text.splitlines(keepends=True)
        for i, item in layout:
            if item[0] == "data":
                # 行数可以变化，破坏数据行不能用作拒绝合法变长表的依据。
                continue
            yield "".join(lines[:i] + ["missing structure\n"] + lines[i + 1:])


def output_binding(summary, node, key):
    pairs = [(a, out) for a in summary["agents"] if a["node"] == node for out in a["outputs"]]
    matches = [(a, o) for a, o in pairs if o["key"] == key]
    if not matches:
        # frontmatter 路径在编译后使用 out_0 等本地键。
        matches = [(a, o) for a, o in pairs if a["kind"] == "llm"
                   and (o["path"] in (f"out/{key}.md", f"out/{key}.json") or len(pairs) == 1)]
    if len({(o["path"], o["format"]) for _, o in matches}) != 1:
        fail(f"declare an unambiguous output path for {key}")
    return matches


def check_samples(pkg, summary, node, path, text, variants):
    # 与 G2 一样只物化目标节点声明的输入和输出，按原文、单项篡改分别运行裁判。
    samples = pkg / "tests/smoke"
    separate = any((samples / case / node / "out").is_dir() for case in ("pass", "fail"))
    positive = samples / "pass" / (node if separate else "")
    if (positive / path).read_bytes() != text.encode("utf-8"):
        fail(f"pass sample must match golden output {path}")
    declared = {f"out/{o['key']}" if o["path"] == "$stdout" else o["path"]
                for a in summary["agents"] if a["node"] == node for o in a["inputs"] + a["outputs"]}
    source = pkg / next(n["verifier"] for n in summary["nodes"] if n["id"] == node)
    with tempfile.TemporaryDirectory(prefix="ag-golden-") as td:
        verifier = Path(td) / source.name
        shutil.copyfile(source, verifier)
        verifier.chmod(0o500)
        command = [str(verifier)]
        if not verifier.read_bytes().startswith((b"#!", b"\x7fELF")):
            if verifier.suffix == ".py":
                command.insert(0, sys.executable)
            elif verifier.suffix == ".sh":
                command.insert(0, "sh")
        for index, value in enumerate(chain([text], variants)):
            with tempfile.TemporaryDirectory(dir=td) as tmp:
                for rel in declared:
                    if (positive / rel).is_file():
                        dest = Path(tmp) / rel
                        dest.parent.mkdir(parents=True, exist_ok=True)
                        shutil.copyfile(positive / rel, dest)
                (Path(tmp) / path).write_text(value)
                result = subprocess.run([*command, tmp], cwd=tmp, env={"PATH": os.defpath, "HOME": tmp},
                                        capture_output=True, timeout=15)
                if not 0 <= result.returncode <= 125 or b"Traceback (most recent call last)" in result.stderr:
                    fail(f"{source.name} crashed on golden sample {index}")
                if (result.returncode == 0) != (index == 0):
                    case = "pass" if index == 0 else "fail"
                    fail(f"{source.name} failed {case} golden test for {path}")


def check_golden(ws: Path, pkg: Path, summary: dict) -> None:
    source = ws / "inputs/existing_materials"
    golden = json.loads(source.read_text(encoding="utf-8")).get("golden_outputs", {}) if source.is_file() else {}
    if not isinstance(golden, dict):
        fail("golden_outputs must map output keys to original text")
    for key, text in golden.items():
        binding = summary["output_bindings"].get(key)
        if not binding or not isinstance(text, str) or not text.strip():
            fail(f"missing or invalid golden output: {key}")
        node = binding["from_node"]
        matches = output_binding(summary, node, binding["key"])
        output = matches[0][1]
        rel, fmt = output["path"], output["format"]
        if rel == "$stdout":
            rel = f"out/{binding['key']}"
        if fmt not in ("markdown", "json"):
            fail(f"unsupported golden format for {key}")
        suffix = "json" if fmt == "json" else "md"
        template = pkg / "mounts/templates" / f"{key}.{suffix}"
        if template.parent != pkg / "mounts/templates" or not template.is_file():
            fail(f"missing golden template for {key}")
        digest = hashlib.sha256(template.read_bytes()).hexdigest()
        if not any(digest in a["templates"] for a, _ in matches):
            fail(f"unmounted golden template for {key}")
        check_samples(pkg, summary, node, rel, text, damaged_samples(text, fmt, template.read_text()))


NUMBER = r"[1-9]\d*(?:\.[1-9]\d*)*"
NODE = re.compile(
    rf"^\s*(?:#{{1,6}}\s+)?(?:[>*+-]\s+)?(?:\*\*)?`?({NUMBER})`?(?:\*\*)?"
    r"(?:[.)、:：]\s*|\s+|(?=\[))(.+)$"
)


def check_approvals(ws: Path, summary: dict) -> None:
    brief = ws / "inputs/decision_brief"
    if not brief.is_file():
        fail("missing approved inputs/decision_brief")
    gates = {n["id"] for n in summary["nodes"] if n["gate"]}
    for line in brief.read_text(encoding="utf-8").splitlines():
        match = NODE.match(line)
        if not match or not re.search(r"\[[^\]]*⏸️?\s*门禁[^\]]*\](?!\()", match[2]):
            continue
        index = match[1]
        nodes = {a["node"] for a in summary["agents"]
                 if a["index"] == index or (a["index"] or "").startswith(index + ".")}
        if not nodes or not nodes.issubset(gates):
            fail(f"approved gate at index {index} requires startGate on its bound node(s)")


def check_reuse(ws: Path, pkg: Path, summary: dict) -> None:
    materials = ws / "inputs/existing_materials"
    data = json.loads(materials.read_text()) if materials.is_file() else {}
    embedded = {str(Path(k)): v for k, v in data.get("embedded_script_contents", {}).items()}
    expected = set(embedded)
    for item in data.get("deterministic_scripts") or []:
        if isinstance(item, dict):
            item = item.get("path") or item.get("name") or item.get("script")
        if isinstance(item, str) and item.strip():
            expected.add(str(Path(item.strip())))
    if not expected:
        return
    lines = (ws / "inputs/decision_brief").read_text().splitlines()
    approved = {}
    for i, line in enumerate(lines):
        if line.replace(" ", "").lstrip("|").startswith("原材料|落点("):
            for row in lines[i + 2:]:
                inner = row.strip().removeprefix("|").removesuffix("|")
                cells = [c.strip().strip("`") for c in re.split(r"(?<!\\)\|", inner)]
                if len(cells) != 5 or cells[0] in ("数据键", "步骤编号"):
                    break
                name = str(Path(cells[0]))
                if name in approved:
                    fail(f"duplicate material: {name}")
                approved[name] = cells
            break
    mounted = {(m["path"], m["sha256"], m.get("layer")) for a in summary["agents"] for m in a["scripts"]}
    verifiers = {n["verifier"] for n in summary["nodes"]}
    for source in sorted(expected):
        row = approved.get(source) or approved.get(material_key(source, expected))
        if not row:
            fail(f"missing material decision for {source}")
        name = Path(source).name
        _, kind, rel, _, reason = row
        if kind == "排除" and reason not in ("", "无", "-", "待确认"):
            continue
        file = pkg / rel
        is_layer = kind == "Layer" and re.fullmatch(r"layers/[^/]+/(scripts|references)/.+", rel)
        is_mount = kind == "挂载" and re.fullmatch(r"mounts/(scripts|references)/.+", rel)
        is_check = kind == "裁判" and rel.startswith("spec/verify_") and rel in verifiers
        if ".." in Path(rel).parts or not (is_check or ((is_layer or is_mount) and file.name == name)) or not file.is_file():
            fail(f"{name} missing approved destination {rel}")
        data = file.read_bytes()
        if not is_check:
            runtime = ".genome/" + rel.removeprefix("mounts/")
            layer = Path(rel).parts[1] if is_layer else None
            if (runtime, hashlib.sha256(data).hexdigest(), layer) not in mounted:
                fail(f"{name} must be mounted at {runtime} with its approved origin and content")
        text = embedded.get(source)
        if isinstance(text, str) and data != text.encode():
            fail(f"{source} differs from the supplied script")


def main() -> int:
    if len(sys.argv) != 2:
        fail("workspace root argument required")
    ws = Path(sys.argv[1]).resolve()
    with tempfile.TemporaryDirectory(prefix="ag-verify-pkg-") as td:
        root = Path(td)
        safe_extract_tar(ws / "out/package_archive.tar.gz", root)
        if not (root / "genome.yaml").is_file():
            children = list(root.iterdir())
            if len(children) != 1 or not (children[0] / "genome.yaml").is_file():
                fail("expected genome.yaml at archive root")
            root = children[0]
        summary = compile_package(root)
        check_approvals(ws, summary)
        check_reuse(ws, root, summary)
        build_package(root)
        check_golden(ws, root, summary)
    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except (OSError, ValueError, tarfile.TarError, subprocess.SubprocessError) as exc:
        fail(str(exc))
