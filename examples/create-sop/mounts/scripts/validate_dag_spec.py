#!/usr/bin/env python3
"""Deterministic protocol + graph topology validator for `artifact_dag.json` + `dag_mermaid.md` (+ optional `scope_manifest.json`)."""
import json
import pathlib
import sys

VALID_SPLIT_REASONS = {"key_bottleneck", "side_effect_boundary", "human_gate", "target_artifact"}
VALID_SIDE_EFFECTS = {"read_only", "local_write", "external_mutation"}
BANNED_VERB_PREFIXES = ("调研", "优化", "处理", "分析", "执行", "research ", "optimize ", "process ", "handle ")


def kahn_acyclic(adj: dict[str, list[str]], indeg: dict[str, int]) -> bool:
    work = dict(indeg)
    queue = [k for k, d in work.items() if d == 0]
    visited = 0
    while queue:
        cur = queue.pop(0)
        visited += 1
        for nxt in adj[cur]:
            work[nxt] -= 1
            if work[nxt] == 0:
                queue.append(nxt)
    return visited == len(indeg)


def reverse_ancestors(start: str, rev_adj: dict[str, list[str]]) -> set[str]:
    seen: set[str] = set()
    queue = list(rev_adj.get(start, []))
    while queue:
        cur = queue.pop(0)
        if cur not in seen:
            seen.add(cur)
            queue.extend(rev_adj.get(cur, []))
    return seen


def validate_workers(nid: str, workers: object, multi_reason: object) -> tuple[list[str], set[str]]:
    errs: list[str] = []
    mounted: set[str] = set()
    if not isinstance(workers, list) or not workers:
        return [f"node `{nid}` must define at least 1 worker in `workers`"], mounted
    if len(workers) > 1 and not str(multi_reason or "").strip():
        errs.append(f"node `{nid}` has >1 workers without multi_worker_reason")

    w_ids = {w.get("id") for w in workers if isinstance(w, dict) and w.get("id")}
    if len(w_ids) != len(workers):
        return errs + [f"node `{nid}` has duplicate or empty worker id"], mounted

    w_adj: dict[str, list[str]] = {wid: [] for wid in w_ids}
    w_indeg: dict[str, int] = {wid: 0 for wid in w_ids}
    for w in workers:
        wid = w["id"]
        for m in w.get("mounts", []):
            m_src = m.get("from", "") if isinstance(m, dict) else str(m)
            if m_src:
                mounted.add(m_src)
                mounted.add(pathlib.PurePosixPath(m_src).name)
        for dep in w.get("dependsOn", w.get("depends_on", [])):
            if dep not in w_ids:
                errs.append(f"node `{nid}` worker `{wid}` depends on unknown sibling `{dep}`")
            else:
                w_adj[dep].append(wid)
                w_indeg[wid] += 1
    if not kahn_acyclic(w_adj, w_indeg):
        errs.append(f"node `{nid}` worker graph contains a cycle")
    return errs, mounted


def node_has_gate(node: dict) -> bool:
    return bool(node.get("has_start_gate") or node.get("startGate") or node.get("start_gate"))


def check_dag(
    dag_path: pathlib.Path,
    mermaid_path: pathlib.Path,
    scope_path: pathlib.Path | None = None,
) -> list[str]:
    errors: list[str] = []
    if not dag_path.is_file():
        return [f"missing {dag_path}"]
    if not mermaid_path.is_file():
        return [f"missing {mermaid_path}"]

    if "flowchart BT" not in mermaid_path.read_text(encoding="utf-8"):
        errors.append("dag_mermaid.md must use `flowchart BT` (bottom-up from starting materials to target artifact)")

    data = json.loads(dag_path.read_text(encoding="utf-8"))
    if not data.get("target_artifact") or not data.get("starting_materials"):
        errors.append("artifact_dag.json must declare non-empty target_artifact and starting_materials")
    nodes = data.get("nodes", [])
    if not isinstance(nodes, list) or not nodes:
        return errors + ["artifact_dag.json nodes list must be non-empty"]

    node_map: dict[str, dict] = {}
    for n in nodes:
        if isinstance(n, dict) and n.get("id") and n["id"] not in node_map:
            node_map[n["id"]] = n
    if len(node_map) != len(nodes):
        return errors + ["duplicate or empty node id in nodes"]

    adj: dict[str, list[str]] = {nid: [] for nid in node_map}
    rev_adj: dict[str, list[str]] = {nid: [] for nid in node_map}
    indeg: dict[str, int] = {nid: 0 for nid in node_map}
    covered_rules: set[str] = set()
    mounted_scripts: set[str] = set()

    for nid, node in node_map.items():
        if not str(node.get("alias", "")).strip():
            errors.append(f"node `{nid}` must declare a human-readable `alias`")
        noun = str(node.get("artifact_noun", "")).strip()
        if not noun or noun.lower().startswith(BANNED_VERB_PREFIXES):
            errors.append(f"node `{nid}` artifact_noun `{noun}` must be a concrete noun, not a fuzzy verb")
        if node.get("split_reason") not in VALID_SPLIT_REASONS:
            errors.append(f"node `{nid}` invalid split_reason `{node.get('split_reason')}`")
        side = node.get("side_effect_level")
        if side not in VALID_SIDE_EFFECTS:
            errors.append(f"node `{nid}` side_effect_level `{side}` must be one of {sorted(VALID_SIDE_EFFECTS)}")
        rules = node.get("enforced_rules", [])
        if not isinstance(rules, list):
            errors.append(f"node `{nid}` enforced_rules must be a list")
        else:
            covered_rules.update(str(r) for r in rules if r)

        w_errs, w_mounts = validate_workers(
            nid,
            node.get("workers") if "workers" in node else node.get("htn_workers", []),
            node.get("multi_worker_reason"),
        )
        errors.extend(w_errs)
        mounted_scripts.update(w_mounts)

        for dep in node.get("dependencies", []):
            if dep not in node_map:
                errors.append(f"node `{nid}` depends on unknown node `{dep}`")
            else:
                adj[dep].append(nid)
                rev_adj[nid].append(dep)
                indeg[nid] += 1

    if not kahn_acyclic(adj, indeg):
        return errors + ["node dependencies contain a cycle"]

    exposed = set(data.get("exposed_outputs", []))
    exposed.add(str(data.get("target_artifact", "")))

    # Graph Rule 1: Zero redundant 1-to-1 linear splits with identical side_effect_level and no gate/join
    for u_id, outs in adj.items():
        if len(outs) != 1:
            continue
        v_id = outs[0]
        u, v = node_map[u_id], node_map[v_id]
        u_workers = u.get("workers") if "workers" in u else u.get("htn_workers", [])
        v_workers = v.get("workers") if "workers" in v else v.get("htn_workers", [])
        if (
            indeg[v_id] == 1
            and isinstance(u_workers, list)
            and isinstance(v_workers, list)
            and len(u_workers) == 1
            and len(v_workers) == 1
            and not node_has_gate(v)
            and u.get("side_effect_level") == v.get("side_effect_level")
            and u_id not in exposed
        ):
            errors.append(
                f"redundant linear split `{u_id} -> {v_id}`: single-worker 1-to-1 chain with same side_effect_level and no startGate"
            )

    # Graph Rule 2: External mutation nodes require upstream read_only preview or startGate (Reverse BFS)
    for nid, node in node_map.items():
        if node.get("side_effect_level") == "external_mutation":
            anc = reverse_ancestors(nid, rev_adj)
            has_guard = node_has_gate(node) or any(
                node_map[a].get("side_effect_level") == "read_only" or node_has_gate(node_map[a])
                for a in anc
            )
            if not has_guard:
                errors.append(
                    f"external_mutation node `{nid}` lacks startGate and has no upstream read_only preview or gated ancestor"
                )

    bottlenecks = data.get("key_bottlenecks", [])
    if not isinstance(bottlenecks, list) or any(b not in node_map for b in bottlenecks):
        errors.append("key_bottlenecks must be a list of valid node ids")
    tracer = data.get("tracer_bullet_path", [])
    if not isinstance(tracer, list) or not tracer or any(t not in node_map for t in tracer):
        errors.append("tracer_bullet_path must be a non-empty list of valid node ids")

    # Graph Rule 3: Cross-check against scope_manifest.json (100% hard_rules coverage + 100% script mount plan)
    if scope_path is not None and scope_path.is_file():
        sdata = json.loads(scope_path.read_text(encoding="utf-8"))
        req_rules = {str(r["id"]) for r in sdata.get("hard_rules", []) if isinstance(r, dict) and r.get("id")}
        missing_rules = sorted(req_rules - covered_rules)
        if missing_rules:
            errors.append(f"artifact_dag.json misses enforced_rules from scope_manifest: {missing_rules}")
        for sc in sdata.get("reusable_scripts", []):
            base = pathlib.PurePosixPath(str(sc)).name
            if str(sc) not in mounted_scripts and base not in mounted_scripts:
                errors.append(f"reusable script `{sc}` from scope_manifest is not mounted in any worker of artifact_dag.json")
        if sdata.get("has_external_side_effect") is True and not any(
            n.get("side_effect_level") == "external_mutation" for n in node_map.values()
        ):
            errors.append("scope_manifest declares has_external_side_effect=true, but no node has side_effect_level=external_mutation")

    return errors


def main() -> int:
    if len(sys.argv) < 3:
        sys.stderr.write("usage: validate_dag_spec.py <artifact_dag.json> <dag_mermaid.md> [scope_manifest.json]\n")
        return 2
    scope_arg = pathlib.Path(sys.argv[3]) if len(sys.argv) >= 4 else None
    errs = check_dag(pathlib.Path(sys.argv[1]), pathlib.Path(sys.argv[2]), scope_arg)
    if errs:
        sys.stderr.write("\n".join(errs) + "\n")
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
