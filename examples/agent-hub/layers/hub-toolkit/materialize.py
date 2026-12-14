"""Orchestration: materialize stored agents into each CLI and track the result.

install() applies the matrix action per (agent, cli) and records targets in the
registry. remove() reverts only toolkit-owned artifacts. status() reports drift
between the registry and what is actually on disk.
"""
from __future__ import annotations

from datetime import datetime, timezone

from store import Paths, classify, list_agents, load_registry, save_registry
from matrix import CLIS, action_for, SKIP
import adapters


def _now() -> str:
    return datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


def _dispatch(action: str, paths: Paths, cli: str, name: str, dry_run: bool):
    if action == "symlink_agents":
        return adapters.symlink_agents(paths, cli, name, dry_run)
    if action == "symlink_skills":
        return adapters.symlink_skills(paths, cli, name, dry_run)
    if action == "native_skill":
        return adapters.native_skill(paths, cli, name, dry_run)
    if action == "generate_subagent":
        return adapters.generate_subagent(paths, cli, name, dry_run)
    if action == "generate_skill":
        return adapters.generate_skill(paths, cli, name, dry_run)
    return {"cli": cli, "action": SKIP, "path": "", "ok": True,
            "changed": False, "note": "no action for this cli/type"}


def install(name: str, paths: Paths, clis: list[str] | None = None,
            dry_run: bool = False) -> list[dict]:
    """Materialize one agent into the given CLIs (default: all supported)."""
    atype = classify(name, paths)
    if atype is None:
        return [{"cli": "*", "action": "error", "path": "", "ok": False,
                 "changed": False, "note": f"agent '{name}' not found in store"}]
    targets = clis or list(CLIS.keys())
    results: list[dict] = []
    registry = load_registry(paths)
    entry = registry["agents"].setdefault(name, {})
    entry.setdefault("type", atype)
    entry.setdefault("store_path", str(paths.agent_source(name)))
    tmap = entry.setdefault("targets", {})

    for cli in targets:
        action = action_for(atype, cli)
        res = _dispatch(action, paths, cli, name, dry_run)
        results.append(res)
        if action == SKIP:
            continue
        if not dry_run:
            tmap[cli] = {"mode": action, "path": res["path"], "ok": res["ok"],
                         "note": res.get("note", "")}
    if not dry_run:
        entry["updated"] = _now()
        save_registry(paths, registry)
    return results


def install_all(paths: Paths, clis: list[str] | None = None,
                dry_run: bool = False) -> dict[str, list[dict]]:
    out: dict[str, list[dict]] = {}
    for a in list_agents(paths):
        out[a["name"]] = install(a["name"], paths, clis, dry_run)
    return out


def remove(name: str, paths: Paths, clis: list[str] | None = None,
           dry_run: bool = False) -> list[dict]:
    """Revert toolkit-owned artifacts for one agent across the given CLIs."""
    atype = classify(name, paths)
    registry = load_registry(paths)
    entry = registry["agents"].get(name, {})
    tmap = entry.get("targets", {})
    targets = clis or list(CLIS.keys())
    results: list[dict] = []
    for cli in targets:
        recorded = tmap.get(cli)
        # Prefer the recorded path; fall back to recomputing the canonical dest.
        if recorded and recorded.get("path"):
            from pathlib import Path
            cand = Path(recorded["path"])
            # generate_skill records the SKILL.md path; remove the wrapping dir
            # so no empty shell is left behind.
            if recorded.get("mode") == "generate_skill":
                cand = cand.parent
        else:
            cand = _canonical_dest(paths, cli, name, atype)
        if cand is None:
            results.append({"cli": cli, "action": "remove", "path": "", "ok": True,
                            "changed": False, "note": "no known artifact"})
            continue
        if dry_run:
            results.append({"cli": cli, "action": "remove", "path": str(cand),
                            "ok": True, "changed": cand.exists(), "note": "dry-run"})
            continue
        removed, reason = adapters.safe_remove(paths, cand)
        results.append({"cli": cli, "action": "remove", "path": str(cand),
                        "ok": True, "changed": removed, "note": reason})
        if removed and cli in tmap:
            del tmap[cli]
    if not dry_run:
        entry["targets"] = tmap
        entry["updated"] = _now()
        save_registry(paths, registry)
    return results


def _canonical_dest(paths: Paths, cli: str, name: str, atype: str | None):
    from pathlib import Path
    spec = paths.cli_dirs.get(cli, {})
    if atype == "skill":
        base = spec.get("skills")
        return Path(base) / name if base else None
    if atype == "subagent":
        if spec.get("agents"):
            return Path(spec["agents"]) / f"{name}.md"
        if spec.get("skills"):
            # generate_skill wraps SKILL.md in a per-skill dir; remove the dir
            return Path(spec["skills"]) / name
    return None


def status(paths: Paths) -> dict[str, dict]:
    """Report per-agent, per-CLI materialization state and drift vs the registry."""
    registry = load_registry(paths)
    out: dict[str, dict] = {}
    for a in list_agents(paths):
        name = a["name"]
        entry = registry["agents"].get(name, {})
        tmap = entry.get("targets", {})
        per_cli: dict[str, dict] = {}
        for cli in CLIS:
            action = action_for(a["type"], cli)
            if action == SKIP:
                per_cli[cli] = {"action": SKIP, "present": None}
                continue
            dest = _expected_dest(paths, cli, name, a["type"])
            present = dest.exists() if dest is not None else False
            recorded = tmap.get(cli)
            drift = bool(recorded) and recorded.get("path") and \
                not _exists(recorded["path"])
            per_cli[cli] = {"action": action, "present": present,
                            "expected": str(dest) if dest else None,
                            "registered": bool(recorded), "drift": drift}
        out[name] = {"type": a["type"], "clis": per_cli}
    return out


def _exists(p) -> bool:
    from pathlib import Path
    return Path(p).exists()


def _expected_dest(paths: Paths, cli: str, name: str, atype: str):
    from pathlib import Path
    action = action_for(atype, cli)
    spec = paths.cli_dirs.get(cli, {})
    if action == "symlink_agents" or action == "generate_subagent":
        base = spec.get("agents")
        return Path(base) / f"{name}.md" if base else None
    if action == "symlink_skills":
        base = spec.get("skills")
        return Path(base) / name if base else None
    if action == "generate_skill":
        base = spec.get("skills")
        return Path(base) / name / "SKILL.md" if base else None
    if action == "native_skill":
        return paths.skills_dir / name
    return None


def rebuild_registry(paths: Paths) -> dict:
    """Reconstruct registry entries from what is currently on disk (self-heal)."""
    registry = load_registry(paths)
    for a in list_agents(paths):
        name = a["name"]
        entry = registry["agents"].setdefault(name, {})
        entry["type"] = a["type"]
        entry["store_path"] = a["source_path"]
        tmap = entry.setdefault("targets", {})
        for cli in CLIS:
            action = action_for(a["type"], cli)
            if action == SKIP:
                tmap.pop(cli, None)
                continue
            dest = _expected_dest(paths, cli, name, a["type"])
            if dest is not None and dest.exists():
                tmap[cli] = {"mode": action, "path": str(dest), "ok": True,
                             "note": "reconstructed"}
            else:
                tmap.pop(cli, None)
        entry["updated"] = _now()
    save_registry(paths, registry)
    return registry
