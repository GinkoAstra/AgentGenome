#!/usr/bin/env python3
"""Verifier for `verified_package`: unpacks archive safely and runs static/graph/reuse rules + per-rule mutation self-tests."""
import json
import pathlib
import subprocess
import sys
import tarfile
import tempfile


def main() -> int:
    root = pathlib.Path(sys.argv[1]) if len(sys.argv) > 1 else pathlib.Path(".")
    pkg_tar = root / "out" / "package_archive.tar.gz"
    report_path = root / "out" / "verify_selftest_report.json"
    selftest_dir = root / "work" / "selftest"
    in_scope = root / "inputs" / "scope_manifest"
    out_scope = root / "out" / "scope_manifest.json"
    scope_path = in_scope if in_scope.is_file() else (out_scope if out_scope.is_file() else None)
    static_checker = root / ".genome" / "scripts" / "check_static_rules.py"
    selftest_runner = root / ".genome" / "scripts" / "run_verifier_selftest.py"

    if not (pkg_tar.is_file() and report_path.is_file()):
        sys.stderr.write("missing out/package_archive.tar.gz or out/verify_selftest_report.json\n")
        return 1
    if scope_path is None:
        sys.stderr.write("missing inputs/scope_manifest (required to verify script reuse and hard_rules mutation score)\n")
        return 1
    if not selftest_dir.is_dir():
        sys.stderr.write("missing work/selftest fixtures directory\n")
        return 1
    if not (static_checker.is_file() and selftest_runner.is_file()):
        sys.stderr.write("missing mounted check_static_rules.py or run_verifier_selftest.py\n")
        return 1

    with tempfile.TemporaryDirectory(prefix="ag-verify-pkg-") as tmp:
        tmp_root = pathlib.Path(tmp)
        tmp_pkg = tmp_root / "pkg"
        tmp_pkg.mkdir(parents=True)
        try:
            with tarfile.open(pkg_tar, "r:gz") as tf:
                members = tf.getmembers()
                names = [m.name for m in members]
                if not names:
                    sys.stderr.write("empty package_archive.tar.gz\n")
                    return 1
                for m in members:
                    parts = pathlib.PurePosixPath(m.name).parts
                    if (
                        m.name.startswith("./")
                        or m.name.startswith("/")
                        or ".." in parts
                        or m.issym()
                        or m.islnk()
                    ):
                        sys.stderr.write(f"unsafe or invalid archive entry: {m.name}\n")
                        return 1
                verifiers_in_tar = {
                    pathlib.PurePosixPath(n).name
                    for n in names
                    if n.startswith("spec/verify_") and n.endswith(".py") and len(pathlib.PurePosixPath(n).parts) == 2
                }
                if "genome.yaml" not in names or not verifiers_in_tar:
                    sys.stderr.write("archive top-level must directly contain genome.yaml and spec/verify_*.py\n")
                    return 1
                tf.extractall(tmp_pkg)
        except (tarfile.TarError, OSError) as exc:
            sys.stderr.write(f"failed to unpack package_archive.tar.gz: {exc}\n")
            return 1

        st_res = subprocess.run(
            [sys.executable, str(static_checker), str(tmp_pkg), "--scope", str(scope_path)],
            capture_output=True,
            text=True,
        )
        if st_res.returncode != 0:
            sys.stderr.write(st_res.stderr or st_res.stdout or "check_static_rules.py failed\n")
            return 1

        recheck_json = tmp_root / "recheck_report.json"
        sf_res = subprocess.run(
            [
                sys.executable,
                str(selftest_runner),
                str(tmp_pkg),
                str(selftest_dir),
                str(recheck_json),
                "--scope",
                str(scope_path),
            ],
            capture_output=True,
            text=True,
        )
        if sf_res.returncode != 0:
            sys.stderr.write(sf_res.stderr or sf_res.stdout or "run_verifier_selftest.py failed on archive\n")
            return 1

    try:
        rep = json.loads(report_path.read_text(encoding="utf-8"))
    except (OSError, ValueError) as exc:
        sys.stderr.write(f"invalid verify_selftest_report.json: {exc}\n")
        return 1
    if rep.get("all_selftests_passed") is not True or rep.get("mutation_score") != 1.0:
        sys.stderr.write("verify_selftest_report.json must pass all selftests with mutation_score == 1.0\n")
        return 1
    tested = {
        item.get("verifier")
        for item in rep.get("results", [])
        if item.get("pass_exit") == 0 and item.get("fail_exit", 0) != 0 and item.get("selftest_ok") is True
    }
    if not verifiers_in_tar.issubset(tested):
        sys.stderr.write(f"untested verifiers in report: {sorted(verifiers_in_tar - tested)}\n")
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
