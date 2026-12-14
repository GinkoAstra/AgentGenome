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
from pathlib import Path

_P_USERS = "/" + "Users/[A-Za-z0-9._-]+"
_P_HOME = "/" + "home/[A-Za-z0-9._-]+"
_P_ROOT = "/" + "root/"
_P_QODER = "/" + "Qoder/"
HOST_PATH_RE = re.compile(
    rf"({_P_USERS}|{_P_HOME}|{_P_ROOT}|{_P_QODER}|C:\\Users\\|Path\.home\s*\(|expanduser\s*\()"
)


def fail(msg: str) -> None:
    print(f"package_archive check failed: {msg}", file=sys.stderr)
    raise SystemExit(1)


def extract_script_basenames(mat_path: Path) -> list[str]:
    if not mat_path.is_file():
        return []
    try:
        data = json.loads(mat_path.read_text(encoding="utf-8", errors="replace"))
    except json.JSONDecodeError:
        return []
    names: list[str] = []
    if isinstance(data, dict) and isinstance(data.get("deterministic_scripts"), list):
        for item in data["deterministic_scripts"]:
            if isinstance(item, str) and item.strip():
                names.append(Path(item.strip()).name)
            elif isinstance(item, dict):
                val = item.get("path") or item.get("name") or item.get("script")
                if isinstance(val, str) and val.strip():
                    names.append(Path(val.strip()).name)
    return sorted(set(n for n in names if n))


def split_body_lines(md_text: str) -> int:
    body = md_text
    if md_text.startswith("---\n"):
        end = md_text.find("\n---\n", 4)
        if end != -1:
            body = md_text[end + 5 :]
    return sum(1 for ln in body.splitlines() if ln.strip())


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


def check_case(script: Path, sample: Path, case: str) -> None:
    # Recreate the external verifier layout. This is workspace isolation, not an OS sandbox.
    with tempfile.TemporaryDirectory(prefix="ag-case-") as tmp:
        check = Path(tmp) / "check.py"
        shutil.copyfile(script, check)
        work = Path(tmp) / "work"
        if case == "empty":
            work.mkdir()
        else:
            shutil.copytree(sample, work)
        proc = subprocess.run(
            [sys.executable, "-I", "-B", str(check), str(work)], cwd=work,
            env={"HOME": tmp, "PATH": os.defpath}, stdin=subprocess.DEVNULL,
            capture_output=True, text=True, timeout=15,
        )
    if (proc.returncode == 0) != (case == "pass") or proc.returncode < 0 or "Traceback (most recent call last)" in proc.stderr:
        detail = (proc.stderr or proc.stdout).strip()[:500]
        fail(f"{script.name} failed {case} test (exit {proc.returncode}): {detail}")


def validate_format(path: Path, item: dict, case: str) -> None:
    fmt = item["format"]
    if fmt == "binary":
        return
    try:
        data = path.read_text(encoding="utf-8")
        if fmt == "json":
            json.loads(data, parse_constant=lambda value: fail(f"invalid JSON constant {value}"))
        elif fmt == "csv":
            lines = data.splitlines()
            if not lines or not lines[0].strip() or any(row.count(",") != lines[0].count(",") for row in lines):
                raise ValueError("invalid row width")
    except ValueError:
        fail(f"{case} sample has invalid {fmt.upper()} in {item['path']}")


def stage_node(agents: list, passing: Path, broken: Path, root: Path) -> None:
    """Only declared files are visible to this node, with immutable inputs across cases."""
    changed = False
    for agent in agents:
        for field in ("inputs", "outputs"):
            for item in agent[field]:
                path = item["path"]
                if path == "$stdout" or "*" in path:
                    continue
                rel = Path(path)
                if rel.is_absolute() or ".." in rel.parts:
                    fail(f"invalid {field} path: {path}")
                a, b = passing / rel, broken / rel
                if not item["required"] and not a.exists() and not b.exists():
                    continue
                if not a.is_file() or not b.is_file():
                    fail(f"pass and fail samples both need {path}")
                if field == "inputs":
                    if a.read_bytes() != b.read_bytes():
                        fail(f"pass and fail samples need identical inputs: {path}")
                else:
                    if not b.stat().st_size:
                        fail(f"fail sample needs a nonempty incorrect output: {path}")
                    changed |= a.read_bytes() != b.read_bytes()
                for case, src in (("pass", a), ("fail", b)):
                    validate_format(src, item, case)
                    dest = root / case / rel
                    dest.parent.mkdir(parents=True, exist_ok=True)
                    shutil.copyfile(src, dest)
                zero = root / "zero" / rel
                zero.parent.mkdir(parents=True, exist_ok=True)
                if field == "outputs":
                    zero.write_bytes(b"")
                else:
                    shutil.copyfile(a, zero)
    if not changed:
        fail("provide a different, well-formed nonempty output for each failing node")


def check_bindings(pkg: Path, summary: dict, passing: Path, broken: Path) -> None:
    for sample in (passing, broken):
        if not sample.is_dir() or sample.is_symlink() or any(p.is_symlink() for p in sample.rglob("*")):
            fail(f"expected a sample workspace without links: {sample.name}")
    bound = {node["verifier"] for node in summary["nodes"]}
    actual = {p.relative_to(pkg).as_posix() for p in (pkg / "spec").rglob("*.py")}
    if bound != actual:
        fail(f"resolve missing or unused spec files: {sorted(bound ^ actual)}")
    for node in summary["nodes"]:
        name, rel = node["id"], node["verifier"]
        if Path(name).name != name or name in {"", ".", ".."}:
            fail(f"invalid sample node name {name}")
        script = pkg / rel
        code = script.read_text(encoding="utf-8")
        if ".genome/" in code or ".genome\\" in code:
            fail(f"{rel} must be self-contained")
        agents = [a for a in summary["agents"] if a["node"] == name]
        separate = (passing / name / "out").is_dir() or (broken / name / "out").is_dir()
        with tempfile.TemporaryDirectory(prefix="ag-node-") as td:
            root = Path(td)
            stage_node(agents, passing / name if separate else passing,
                       broken / name if separate else broken, root)
            for case in ("pass", "fail", "empty", "zero"):
                check_case(script, root / case, case)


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
    expected = extract_script_basenames(materials)
    if not expected:
        return
    embedded = json.loads(materials.read_text()).get("embedded_script_contents", {})
    mounted = {(Path(m["path"]).name, m["sha256"])
               for agent in summary["agents"] for m in agent["scripts"]}
    for name in expected:
        file = pkg / "mounts/scripts" / name
        if not file.is_file() or (name, hashlib.sha256(file.read_bytes()).hexdigest()) not in mounted:
            fail(f"{name} must be packaged and referenced by a mounted script command")
        if isinstance(embedded, dict):
            for path, text in embedded.items():
                if Path(path).name == name and isinstance(text, str) and file.read_bytes() != text.encode():
                    fail(f"{name} differs from the supplied script")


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
        for file in root.rglob("*"):
            if not file.is_file():
                continue
            try:
                data = file.read_text(encoding="utf-8")
            except UnicodeDecodeError:
                continue
            rel = file.relative_to(root)
            if HOST_PATH_RE.search(data):
                fail(f"non-portable host path in {rel}")
            if rel.parts[0] == "agents" and file.suffix == ".md" and split_body_lines(data) > 45:
                fail(f"{rel} must have at most 45 non-empty body lines")
        summary = compile_package(root)
        check_approvals(ws, summary)
        check_reuse(ws, root, summary)
        samples = root / "tests/smoke"
        check_bindings(root, summary, samples / "pass", samples / "fail")
    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except (OSError, ValueError, tarfile.TarError, subprocess.SubprocessError) as exc:
        fail(str(exc))
