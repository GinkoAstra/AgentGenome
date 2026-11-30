#!/usr/bin/env python3
"""Deterministic checker enforcing protocol rules, genome.yaml graph sanity (inline & block YAML), and 100% script reuse."""
import json
import pathlib
import re
import sys

BANNED_MACHINE = tuple(f"/{seg}/" for seg in ("home", "Users", "root", "Qoder"))


def split_frontmatter(md_text: str) -> tuple[str, str]:
    trimmed = md_text.lstrip()
    if not trimmed.startswith("---"):
        return "", md_text
    parts = trimmed.split("---", 2)
    if len(parts) < 3:
        return "", md_text
    return parts[1], parts[2]


def clean_scalar(raw: str) -> str:
    s = raw.split("#", 1)[0].strip()
    if (s.startswith('"') and s.endswith('"')) or (s.startswith("'") and s.endswith("'")):
        return s[1:-1]
    return s


def parse_list_field(text: str, key: str, indent: int) -> list[str]:
    pad = " " * indent
    m_inline = re.search(rf"^{pad}{key}:\s*\[([^\]]*)\]", text, re.MULTILINE)
    if m_inline:
        return [clean_scalar(x) for x in m_inline.group(1).split(",") if clean_scalar(x)]
    m_block = re.search(rf"^{pad}{key}:\s*$", text, re.MULTILINE)
    if not m_block:
        return []
    items: list[str] = []
    for line in text[m_block.end() :].splitlines():
        if not line.strip() or line.lstrip().startswith("#"):
            continue
        lead = len(line) - len(line.lstrip(" "))
        if lead <= indent:
            break
        s = line.strip()
        if s.startswith("- "):
            items.append(clean_scalar(s[2:]))
    return items


def parse_mounts_from_yaml(yaml_text: str) -> list[tuple[str, str]]:
    mounts: list[tuple[str, str]] = []
    for m in re.finditer(r"\{\s*from:\s*([^,}]+?)\s*,\s*to:\s*([^}]+?)\s*\}", yaml_text):
        mounts.append((clean_scalar(m.group(1)), clean_scalar(m.group(2))))
    lines = yaml_text.splitlines()
    for i, line in enumerate(lines):
        m_from = re.match(r"^(\s*)-\s*from:\s*(.+)$", line)
        if m_from:
            base_indent = len(m_from.group(1))
            f_val = clean_scalar(m_from.group(2))
            for j in range(i + 1, min(i + 5, len(lines))):
                nxt = lines[j]
                if not nxt.strip():
                    continue
                if len(nxt) - len(nxt.lstrip(" ")) <= base_indent and not nxt.lstrip().startswith("to:"):
                    break
                m_to = re.match(r"^\s+to:\s*(.+)$", nxt)
                if m_to:
                    mounts.append((f_val, clean_scalar(m_to.group(1))))
                    break
    return mounts


def parse_genome_topology(yaml_text: str) -> tuple[set[str], list[dict], list[tuple[str, str]]]:
    nodes_pos = re.search(r"^  nodes:\s*$", yaml_text, re.MULTILINE)
    header = yaml_text[: nodes_pos.start()] if nodes_pos else yaml_text
    exposed_nodes = {clean_scalar(m.group(1)) for m in re.finditer(r"\bfromNode:\s*([A-Za-z0-9_\"'-]+)", header)}
    mounts = parse_mounts_from_yaml(yaml_text)
    if not nodes_pos:
        return exposed_nodes, [], mounts

    tail = yaml_text[nodes_pos.end() :]
    blocks = re.split(r"(?=^    - id:\s*)", tail, flags=re.MULTILINE)
    nodes: list[dict] = []
    for blk in blocks:
        m_id = re.match(r"^    - id:\s*([^\n#]+)", blk)
        if not m_id:
            continue
        nid = clean_scalar(m_id.group(1))
        deps = parse_list_field(blk, "dependencies", 6)
        has_gate = bool(re.search(r"^      startGate:\s*\S+", blk, re.MULTILINE))
        w_blocks = [wb for wb in re.split(r"(?=^        - id:\s*)", blk, flags=re.MULTILINE) if wb.startswith("        - id:")]
        w_count = len(w_blocks)
        a_count = len(re.findall(r"^            - name:\s*\S+", blk, re.MULTILINE))
        shells = tuple(sorted(set(re.findall(r"^            allowShell:\s*(true|false)", blk, re.MULTILINE))))
        tools: set[str] = set()
        for wb in w_blocks:
            tools.update(parse_list_field(wb, "allowedTools", 12))
        nodes.append({
            "id": nid,
            "dependencies": deps,
            "has_start_gate": has_gate,
            "worker_count": w_count,
            "perm_sig": (shells, tuple(sorted(tools)), a_count),
        })
    return exposed_nodes, nodes, mounts


def check_genome_graph(yaml_text: str) -> tuple[list[str], list[tuple[str, str]]]:
    errs: list[str] = []
    exposed, nodes, mounts = parse_genome_topology(yaml_text)
    if not nodes:
        return ["genome.yaml defines no parseable nodes"], mounts

    nmap = {n["id"]: n for n in nodes}
    adj: dict[str, list[str]] = {n["id"]: [] for n in nodes}
    indeg: dict[str, int] = {n["id"]: 0 for n in nodes}
    for n in nodes:
        nid = n["id"]
        for d in n["dependencies"]:
            if d not in nmap:
                errs.append(f"genome.yaml node `{nid}` depends on unknown node `{d}`")
            else:
                adj[d].append(nid)
                indeg[nid] += 1

    work = dict(indeg)
    q = [k for k, v in work.items() if v == 0]
    visited = 0
    while q:
        cur = q.pop(0)
        visited += 1
        for nxt in adj[cur]:
            work[nxt] -= 1
            if work[nxt] == 0:
                q.append(nxt)
    if visited != len(nodes):
        return errs + ["genome.yaml node graph contains a dependency cycle"], mounts

    for u_id, outs in adj.items():
        if len(outs) != 1:
            continue
        v_id = outs[0]
        u, v = nmap[u_id], nmap[v_id]
        if (
            indeg[v_id] == 1
            and u["worker_count"] == 1
            and v["worker_count"] == 1
            and not v["has_start_gate"]
            and u["perm_sig"] == v["perm_sig"]
            and u_id not in exposed
        ):
            errs.append(
                f"genome.yaml redundant linear split `{u_id} -> {v_id}` (1-to-1 single-worker nodes with identical permissions and no startGate)"
            )
    return errs, mounts


def check_pkg(pkg_root: pathlib.Path, scope_path: pathlib.Path | None = None) -> list[str]:
    errs: list[str] = []
    manifest = pkg_root / "genome.yaml"
    agents_dir = pkg_root / "agents"
    spec_dir = pkg_root / "spec"
    tests_dir = pkg_root / "tests"
    mounts: list[tuple[str, str]] = []

    if not manifest.is_file():
        errs.append("missing genome.yaml")
    else:
        txt = manifest.read_text(encoding="utf-8")
        if "apiVersion: agentgenome.io/v1" not in txt or "kind: Genome" not in txt:
            errs.append("genome.yaml missing apiVersion: agentgenome.io/v1 or kind: Genome")
        if "alias:" not in txt:
            errs.append("genome.yaml should declare human-readable `alias` fields on metadata/nodes/workers/agents")
        g_errs, mounts = check_genome_graph(txt)
        errs.extend(g_errs)

    if not agents_dir.is_dir() or not list(agents_dir.glob("*.md")):
        errs.append("agents/ must contain at least one *.md file")
    if not spec_dir.is_dir() or not list(spec_dir.glob("*.py")):
        errs.append("spec/ must contain at least one deterministic *.py verifier")
    if not tests_dir.is_dir() or not any(tests_dir.rglob("*")):
        errs.append("tests/ must be non-empty")

    callable_texts: list[str] = []
    for p in pkg_root.rglob("*"):
        if not p.is_file():
            continue
        try:
            content = p.read_text(encoding="utf-8")
        except UnicodeDecodeError:
            continue
        for banned in BANNED_MACHINE:
            if banned in content:
                errs.append(f"{p.relative_to(pkg_root)} contains forbidden machine path {banned}")
        if p.parent == spec_dir and p.suffix == ".py":
            callable_texts.append(content)
        if p.parent == agents_dir and p.suffix == ".md":
            fm, body = split_frontmatter(content)
            callable_texts.append(body)
            if "~/" in body:
                errs.append(f"{p.name} body contains forbidden ~/ path")
            is_ro = bool(re.search(r"^\s*write_paths:\s*\[\s*\]\s*$", fm, re.MULTILINE))
            tools = set(parse_list_field(fm, "host_tools", 0))
            if is_ro and (tools & {"Write", "Edit", "write_file"}):
                errs.append(f"read-only {p.name} cannot request Write or Edit in frontmatter host_tools")

    if scope_path is not None and scope_path.is_file():
        sdata = json.loads(scope_path.read_text(encoding="utf-8"))
        combined_calls = "\n".join(callable_texts)
        for sc in sdata.get("reusable_scripts", []):
            sc_name = pathlib.PurePosixPath(str(sc)).name
            matched = [
                (m_from, m_to)
                for (m_from, m_to) in mounts
                if m_from.endswith(str(sc)) or pathlib.PurePosixPath(m_from).name == sc_name
            ]
            if not matched:
                errs.append(f"reusable script `{sc}` is not mounted in genome.yaml (reuse_rate < 1.0)")
                continue
            from_rel, to_rel = matched[0]
            if not (pkg_root / from_rel).is_file():
                errs.append(f"mounted reusable script `{from_rel}` file missing in package")
            if to_rel not in combined_calls and sc_name not in combined_calls:
                errs.append(f"mounted reusable script `{to_rel}` is never invoked in agents/*.md or spec/*.py")

    return errs


def main() -> int:
    args = sys.argv[1:]
    scope_path: pathlib.Path | None = None
    if "--scope" in args:
        idx = args.index("--scope")
        if idx + 1 >= len(args):
            sys.stderr.write("usage: check_static_rules.py <package_dir> [--scope <scope_manifest.json>]\n")
            return 2
        scope_path = pathlib.Path(args[idx + 1])
        del args[idx : idx + 2]
    if not args:
        sys.stderr.write("usage: check_static_rules.py <package_dir> [--scope <scope_manifest.json>]\n")
        return 2
    errs = check_pkg(pathlib.Path(args[0]), scope_path)
    if errs:
        sys.stderr.write("\n".join(errs) + "\n")
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
