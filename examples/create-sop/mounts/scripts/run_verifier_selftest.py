#!/usr/bin/env python3
"""Runs every `spec/verify_*.py` against `pass/` and distinct target-overlapping `fail*` cases (`mutation_score == 1.0`)."""
import hashlib
import json
import pathlib
import subprocess
import sys


def parse_cli(argv: list[str]) -> tuple[pathlib.Path, pathlib.Path, pathlib.Path, pathlib.Path | None] | None:
    args = list(argv)
    scope_path: pathlib.Path | None = None
    if "--scope" in args:
        idx = args.index("--scope")
        if idx + 1 >= len(args):
            return None
        scope_path = pathlib.Path(args[idx + 1])
        del args[idx : idx + 2]
    if len(args) < 3:
        return None
    return pathlib.Path(args[0]), pathlib.Path(args[1]), pathlib.Path(args[2]), scope_path


def dir_info(folder: pathlib.Path) -> tuple[str | None, set[str]]:
    files = sorted(p for p in folder.rglob("*") if p.is_file())
    if not files:
        return None, set()
    h = hashlib.sha256()
    rels: set[str] = set()
    for f in files:
        rel = str(f.relative_to(folder))
        rels.add(rel)
        h.update(rel.encode("utf-8") + b"\0")
        h.update(hashlib.sha256(f.read_bytes()).digest())
    return h.hexdigest(), rels


def main() -> int:
    parsed = parse_cli(sys.argv[1:])
    if parsed is None:
        sys.stderr.write(
            "usage: run_verifier_selftest.py <pkg_dir> <fixtures_dir> <report_out.json> [--scope <scope_manifest.json>]\n"
        )
        return 2
    pkg_dir, fix_dir, out_json, scope_path = parsed

    verifiers = sorted((pkg_dir / "spec").glob("verify_*.py"))
    if not verifiers:
        sys.stderr.write("no spec/verify_*.py found in package\n")
        return 1

    hard_rule_ids: list[str] = []
    if scope_path is not None and scope_path.is_file():
        sdata = json.loads(scope_path.read_text(encoding="utf-8"))
        hard_rule_ids = [str(r["id"]) for r in sdata.get("hard_rules", []) if isinstance(r, dict) and r.get("id")]

    results = []
    killed_rules: set[str] = set()
    all_verifiers_ok = True

    for vf in verifiers:
        stem_dir = fix_dir / vf.stem
        pass_dir = stem_dir / "pass"
        fail_dirs = (
            sorted(d for d in stem_dir.iterdir() if d.is_dir() and (d.name == "fail" or d.name.startswith("fail_")))
            if stem_dir.is_dir()
            else []
        )
        if not pass_dir.is_dir() or not fail_dirs:
            sys.stderr.write(f"missing pass/ or fail*/ selftest directories for {vf.name}\n")
            return 1
        pass_digest, pass_rels = dir_info(pass_dir)
        if pass_digest is None:
            sys.stderr.write(f"empty pass/ selftest directory for {vf.name}\n")
            return 1

        p_res = subprocess.run([sys.executable, str(vf), str(pass_dir)], capture_output=True, text=True)
        fail_cases = []
        seen_digests: dict[str, str] = {}
        all_fails_rejected = True
        for fd in fail_dirs:
            digest, fail_rels = dir_info(fd)
            if digest is None:
                sys.stderr.write(f"empty {fd.name}/ selftest directory for {vf.name}\n")
                return 1
            if fd.name.startswith("fail_") and not (pass_rels & fail_rels):
                sys.stderr.write(
                    f"{fd.name}/ for {vf.name} must contain at least one target artifact path from pass/ (cannot use unrelated dummy files)\n"
                )
                return 1
            if digest in seen_digests:
                sys.stderr.write(
                    f"duplicate negative fixture contents between {seen_digests[digest]} and {fd.name} for {vf.name}\n"
                )
                return 1
            seen_digests[digest] = fd.name

            f_res = subprocess.run([sys.executable, str(vf), str(fd)], capture_output=True, text=True)
            killed = f_res.returncode != 0
            rule_id = fd.name[len("fail_") :] if fd.name.startswith("fail_") else None
            if killed and rule_id:
                killed_rules.add(rule_id)
            if not killed:
                all_fails_rejected = False
            fail_cases.append({
                "case": fd.name,
                "rule_id": rule_id,
                "exit_code": f_res.returncode,
                "killed": killed,
            })

        ok = (p_res.returncode == 0) and all_fails_rejected
        if not ok:
            all_verifiers_ok = False
        results.append({
            "verifier": vf.name,
            "pass_exit": p_res.returncode,
            "fail_exit": 1 if all_fails_rejected else 0,
            "fail_cases": fail_cases,
            "selftest_ok": ok,
        })

    killed_hard_rules = [rid for rid in hard_rule_ids if rid in killed_rules]
    missing_hard_rules = [rid for rid in hard_rule_ids if rid not in killed_rules]
    mutation_score = (len(killed_hard_rules) / len(hard_rule_ids)) if hard_rule_ids else (1.0 if all_verifiers_ok else 0.0)
    overall_ok = all_verifiers_ok and not missing_hard_rules

    if missing_hard_rules:
        sys.stderr.write(f"hard_rules not covered by killed fail_<rule_id> selftests: {missing_hard_rules}\n")

    report = {
        "verifier_count": len(results),
        "hard_rule_ids": hard_rule_ids,
        "killed_rule_ids": killed_hard_rules,
        "mutation_score": round(mutation_score, 4),
        "all_selftests_passed": overall_ok,
        "results": results,
    }
    out_json.parent.mkdir(parents=True, exist_ok=True)
    out_json.write_text(json.dumps(report, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    return 0 if overall_ok else 1


if __name__ == "__main__":
    raise SystemExit(main())
