#!/usr/bin/env python3
"""Verifier for `sop_blueprint`: validates `scope_manifest.json` and/or `artifact_dag.json` + `dag_mermaid.md` without early return."""
import json
import pathlib
import re
import subprocess
import sys

RULE_ID_RE = re.compile(r"^[A-Za-z0-9_-]+$")


def check_scope_manifest(scope_path: pathlib.Path, existing_materials_path: pathlib.Path) -> list[str]:
    errs: list[str] = []
    try:
        sdata = json.loads(scope_path.read_text(encoding="utf-8"))
    except (OSError, ValueError) as exc:
        return [f"invalid scope_manifest.json: {exc}"]

    for req in ("package_name", "package_alias", "target_artifact", "starting_materials"):
        if not sdata.get(req):
            errs.append(f"scope_manifest.json missing required non-empty field: {req}")
    if not isinstance(sdata.get("reusable_scripts"), list) or not isinstance(sdata.get("deferred_split_packages"), list):
        errs.append("reusable_scripts and deferred_split_packages must be lists")
    if not isinstance(sdata.get("has_external_side_effect"), bool):
        errs.append("has_external_side_effect must be a boolean")

    rules = sdata.get("hard_rules")
    if not isinstance(rules, list) or not rules:
        errs.append("hard_rules must be a non-empty list of {id, rule} objects")
    else:
        seen_ids: set[str] = set()
        for item in rules:
            rid = str(item.get("id", "")).strip() if isinstance(item, dict) else ""
            rtxt = str(item.get("rule", "")).strip() if isinstance(item, dict) else ""
            if not rid or not RULE_ID_RE.match(rid) or not rtxt or rid in seen_ids:
                errs.append(f"invalid or duplicate hard_rules entry: {item!r}")
            else:
                seen_ids.add(rid)

    if existing_materials_path.is_file():
        try:
            em = json.loads(existing_materials_path.read_text(encoding="utf-8"))
        except (OSError, ValueError):
            em = {}
        given = [str(s) for s in em.get("deterministic_scripts", []) if s] if isinstance(em, dict) else []
        reused = {str(s) for s in sdata.get("reusable_scripts", [])}
        unused_reasons = sdata.get("unused_scripts_reason", {})
        accounted = reused | (set(unused_reasons.keys()) if isinstance(unused_reasons, dict) else set())
        missing = [s for s in given if s not in accounted]
        if missing:
            errs.append(f"existing deterministic_scripts unaccounted for in reusable_scripts or unused_scripts_reason: {missing}")
    return errs


def main() -> int:
    root = pathlib.Path(sys.argv[1]) if len(sys.argv) > 1 else pathlib.Path(".")
    out_scope = root / "out" / "scope_manifest.json"
    in_scope = root / "inputs" / "scope_manifest"
    in_materials = root / "inputs" / "existing_materials"
    dag_json = root / "out" / "artifact_dag.json"
    dag_md = root / "out" / "dag_mermaid.md"

    has_scope = out_scope.is_file()
    has_dag = dag_json.is_file() or dag_md.is_file()
    if not has_scope and not has_dag:
        sys.stderr.write("no sop_blueprint outputs found in out/\n")
        return 1

    errs: list[str] = []
    active_scope = out_scope if has_scope else (in_scope if in_scope.is_file() else None)
    if active_scope is not None:
        errs.extend(check_scope_manifest(active_scope, in_materials))
    elif has_dag:
        errs.append("missing scope_manifest (neither out/scope_manifest.json nor inputs/scope_manifest found)")

    if has_dag:
        checker = root / ".genome" / "scripts" / "validate_dag_spec.py"
        if not checker.is_file():
            errs.append("missing mounted .genome/scripts/validate_dag_spec.py")
        else:
            cmd = [sys.executable, str(checker), str(dag_json), str(dag_md)]
            if active_scope is not None:
                cmd.append(str(active_scope))
            res = subprocess.run(cmd, capture_output=True, text=True)
            if res.returncode != 0:
                errs.append((res.stderr or res.stdout).strip())

    if errs:
        sys.stderr.write("\n".join(errs) + "\n")
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
