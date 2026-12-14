#!/usr/bin/env python3
"""Compile, smoke-test verifiers on real pass/fail workspaces, and pack an SOP archive."""
from __future__ import annotations

import argparse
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
    print(f"[smoke_package] FAIL: {msg}", file=sys.stderr)
    raise SystemExit(1)


def split_body_lines(md_text: str) -> int:
    body = md_text
    if md_text.startswith("---\n"):
        end = md_text.find("\n---\n", 4)
        if end != -1:
            body = md_text[end + 5 :]
    return sum(1 for ln in body.splitlines() if ln.strip())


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


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("pkg_dir", type=Path)
    ap.add_argument("out_tar", type=Path)
    ap.add_argument("--pass-dir", type=Path, help="Additional valid workspace, kept outside the archive")
    ap.add_argument("--fail-dir", type=Path, help="Additional invalid workspace, kept outside the archive")
    args = ap.parse_args()
    pkg = args.pkg_dir.resolve()
    if not (pkg / "genome.yaml").is_file():
        fail("missing genome.yaml")
    if pkg in args.out_tar.resolve().parents or args.out_tar.is_symlink():
        fail("write the archive outside the package to a regular file")
    if bool(args.pass_dir) != bool(args.fail_dir):
        fail("provide both --pass-dir and --fail-dir")
    files = []
    size = 0
    for path in sorted(pkg.rglob("*")):
        rel = path.relative_to(pkg)
        if path.is_symlink() or not (path.is_file() or path.is_dir()):
            fail(f"unsupported file type: {rel}")
        if path.is_dir() or any(part in {".git", "__pycache__", ".DS_Store"} for part in rel.parts):
            continue
        if rel.parts[0] == "smoke" or path.suffix == ".pyc":
            continue
        size += path.stat().st_size
        if len(files) >= 4096 or size > 64 * 1024 * 1024:
            fail("package exceeds 4096 files or 64 MiB")
        files.append(rel)
        try:
            text = path.read_text(encoding="utf-8")
        except UnicodeDecodeError:
            continue
        if HOST_PATH_RE.search(text):
            fail(f"non-portable host path in {rel}")
        if rel.parts[0] == "agents" and path.suffix == ".md" and split_body_lines(text) > 45:
            fail(f"{rel} must have at most 45 non-empty body lines")

    # Validate exactly the bytes that will ship, excluding local caches and test runs.
    with tempfile.TemporaryDirectory(prefix="ag-stage-") as stage:
        root = Path(stage)
        for rel in files:
            (root / rel).parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(pkg / rel, root / rel)
        summary = compile_package(root)
        samples = root / "tests/smoke"
        check_bindings(root, summary, samples / "pass", samples / "fail")
        if args.pass_dir:
            check_bindings(root, summary, args.pass_dir, args.fail_dir)
        args.out_tar.parent.mkdir(parents=True, exist_ok=True)
        with tempfile.TemporaryDirectory(dir=args.out_tar.parent) as tmp:
            dest = Path(tmp) / "archive.tar.gz"
            with tarfile.open(dest, "w:gz") as tf:
                for rel in files:
                    info = tf.gettarinfo(str(root / rel), arcname=rel.as_posix())
                    info.uid = info.gid = 0
                    info.uname = info.gname = ""
                    info.mode = 0o644
                    with (root / rel).open("rb") as f:
                        tf.addfile(info, f)
            dest.replace(args.out_tar)
    print(f"[smoke_package] OK: {summary['name']} {summary['version']}, "
          f"{len(summary['nodes'])} nodes checked -> {args.out_tar}")
    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except (OSError, ValueError, tarfile.TarError, subprocess.SubprocessError) as exc:
        fail(str(exc))
