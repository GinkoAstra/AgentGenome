"""Prepare a new private read-only volume snapshot from local stores."""
import argparse
import hashlib
import json
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile

ROOT = Path(__file__).resolve().parent
sys.path.insert(0, str(ROOT / "mounts"))
sys.path.insert(0, str(ROOT / "layers/hub-toolkit"))
from hub import fingerprint, segment
from store import Paths, list_agents, parse_frontmatter, yaml


def ports(entries, direction):
    if not isinstance(entries, list):
        raise ValueError(f"{direction} must be an array")
    result = []
    for entry in entries:
        port = dict(key=entry["key"], format=entry["format"], schema=entry.get("schema"))
        if direction == "inputs":
            port["required"] = entry.get("required", True)
        result.append(port)
    return result


def agent_ports(package, agent):
    # 字符串入口和 ref 指向同一类 Agent 文件，命令数组只使用显式 IoEntry。
    filename = agent.get("ref")
    entrypoint = agent.get("entrypoint")
    if isinstance(entrypoint, str):
        entrypoint = entrypoint.strip()
        if not entrypoint.endswith(".md") or (filename and filename != entrypoint):
            raise ValueError("invalid or conflicting agent entrypoint")
        filename = entrypoint
    elif entrypoint is not None and filename:
        raise ValueError("script entrypoint and agent ref are mutually exclusive")

    io = {}
    if filename and (agent.get("inputs") is None or agent.get("outputs") is None):
        ref = (package / filename).resolve()
        if not ref.is_relative_to(package.resolve()):
            raise ValueError("agent ref outside package")
        meta, _ = parse_frontmatter(ref.read_text(encoding="utf-8").lstrip())
        io = meta.get("io", {})
    for direction in ("inputs", "outputs"):
        if agent.get(direction) is not None:
            yield agent[direction]
            continue
        entries = []
        prefix, other = ("in", "outputs") if direction == "inputs" else ("out", "inputs")
        reserved = {port["key"] for port in (agent.get(other) or [])}
        for index, path in enumerate(io.get(direction, [])):
            file = Path(path)
            fmt = {".md": "markdown", ".json": "json", ".csv": "csv"}.get(file.suffix, "binary")
            key = f"{prefix}_{index}"
            while key in reserved:
                key += "_"
            entries.append(dict(key=key, path=path, format=fmt))
        yield entries


def output_port(outputs, ref):
    node, key = ref["fromNode"], ref["key"]
    candidates = outputs.get(node, [])
    matches = [port for port, _ in candidates if port["key"] == key]
    if not matches:
        matches = [port for port, implicit in candidates
                   if implicit and Path(port["path"]).stem == key]
    selected = matches or [port for port, _ in candidates]
    shapes = {(Path(p["path"]), p["format"], p.get("schema")) for p in selected}
    if len(shapes) != 1:
        reason = "ambiguous" if matches else "unresolved"
        raise ValueError(f"{reason} output binding: {node}.{key}")
    return selected[0]


def sop_ports(package, spec):
    io = spec.get("io", {})
    if not io:
        return [], []
    primary, standby, required, outputs = {}, {}, {}, {}
    for node in spec.get("nodes", []):
        incoming = []
        outputs[node["id"]] = []
        for worker in node["workers"]:
            agents = worker["agents"]
            entry = worker.get("routing", {}).get("entryAgents") or [min(a["name"] for a in agents)]
            for agent in agents:
                ins, outs = agent_ports(package, agent)
                incoming.extend((port, agent["name"] in entry) for port in ins)
                outputs[node["id"]].extend((port, agent.get("outputs") is None) for port in outs)

        for local, binding in node.get("inputs", {}).items():
            if "fromRunInput" not in binding:
                continue
            key = binding["fromRunInput"]
            path = Path("inputs") / re.sub(r"[^A-Za-z0-9_-]", "_", local)
            # 每个本地绑定只由入口决定必填性。待命端口仅提供格式和 schema。
            needed = None
            for port, is_entry in incoming:
                if port["key"] != local and Path(port.get("path", "")) != path:
                    continue
                flag = port.get("required", True)
                if not isinstance(flag, bool):
                    raise ValueError(f"invalid required flag for {key}")
                if is_entry:
                    primary.setdefault(key, port)
                    needed = needed or flag
                else:
                    standby.setdefault(key, port)
            required[key] = required.get(key, False) or needed is not False

    inputs = []
    for key in io.get("inputs", []):
        port = primary.get(key) or standby.get(key) or {"format": "binary"}
        inputs.append(dict(port, key=key, required=required.get(key, True)))
    return inputs, [dict(output_port(outputs, ref), key=key)
                    for key, ref in io.get("outputs", {}).items()]


def record(root, name, kind, meta, digest, size, inputs, outputs):
    def document(filename):
        path = root / "source" / name / filename
        return path.relative_to(root).as_posix() if path.is_file() else None

    version = meta.get("version", "0.1.0" if kind == "sop" else "")
    return dict(name=name, type=kind, version=str(version)[:24],
                description=" ".join(str(meta.get("description", "")).split())[:80],
                sha256_16=digest[:16], sha256=digest, bytes=size,
                usage=document("USAGE.md"), readme=document("README.md"),
                inputs=ports(inputs, "inputs"), outputs=ports(outputs, "outputs"))


def snapshot(home, dest, data_dir=None):
    if yaml is None:
        raise RuntimeError("PyYAML is required to read IO contracts")

    class GenomeLoader(yaml.SafeLoader):
        # 对齐 yaml_lite 的布尔值规则，保留 on、off 等未加引号的名称。
        def resolve(self, kind, value, implicit):
            tag = super().resolve(kind, value, implicit)
            if tag == "tag:yaml.org,2002:bool" and value not in ("true", "false"):
                return self.DEFAULT_SCALAR_TAG
            return tag

    source = home / ".agents"
    packages = (data_dir or home / ".agentgenome") / "packages"
    if dest.exists() or dest.resolve().is_relative_to(source.resolve()):
        raise ValueError("choose a fresh snapshot directory outside the source")
    if packages.exists() and dest.resolve().is_relative_to(packages.resolve()):
        raise ValueError("choose a fresh snapshot directory outside packages")
    ignore = shutil.ignore_patterns(
        ".git", "__pycache__", "*.pyc", ".env*", "*.key", "*.pem", "node_modules")
    catalog = {}
    with tempfile.TemporaryDirectory(dir=dest.parent) as scratch:
        root = Path(scratch) / "volumes/hub-catalog"
        root.mkdir(mode=0o700, parents=True)
        for item in list_agents(Paths(home)):
            name = segment(item["name"])
            if name in catalog:
                raise ValueError("duplicate name")
            src = Path(item["source_path"])
            if src.is_symlink() or src.resolve() != src.absolute():
                raise ValueError("symbolic source")
            target = root / "source" / name
            target.parent.mkdir(exist_ok=True)
            if src.is_dir():
                shutil.copytree(src, target, symlinks=True, ignore=ignore)
                doc = target / "SKILL.md"
            else:
                shutil.copyfile(src, target)
                doc = target
            digest, size = fingerprint(target)
            meta, _ = parse_frontmatter(doc.read_text(encoding="utf-8"))
            io = meta.get("io", {})
            catalog[name] = record(root, name, item["type"], meta, digest, size,
                                   io.get("inputs", []), io.get("outputs", []))
        if packages.exists():
            if packages.is_symlink() or packages.resolve() != packages.absolute():
                raise ValueError("symbolic packages root")
            for pkg_dir in sorted(packages.iterdir()):
                if pkg_dir.name.startswith("."):
                    continue
                if pkg_dir.is_symlink() or pkg_dir.resolve() != pkg_dir.absolute():
                    raise ValueError("symbolic package source")
                manifest = pkg_dir / "genome.yaml"
                if not pkg_dir.is_dir() or not manifest.is_file():
                    continue
                if manifest.is_symlink():
                    raise ValueError("symbolic manifest")
                doc = yaml.load(manifest.read_text(encoding="utf-8"), Loader=GenomeLoader)
                meta = doc["metadata"]
                name = segment(str(meta.get("name") or pkg_dir.name))
                if name in catalog:
                    raise ValueError(f"duplicate name: {name}")
                target = root / "source" / name
                target.parent.mkdir(exist_ok=True)
                shutil.copytree(pkg_dir, target, symlinks=True, ignore=ignore)
                digest, size = fingerprint(target)
                inputs, outputs = sop_ports(target, doc["spec"])
                catalog[name] = record(root, name, "sop", meta, digest, size, inputs, outputs)
        raw = json.dumps(catalog, ensure_ascii=False, separators=(",", ":")).encode()
        checksum = hashlib.sha256(raw).hexdigest()
        (root / "catalog.json").write_bytes(raw)
        (root / "catalog.sha256").write_text(checksum + "\n", encoding="ascii")
        for path in root.rglob("*"):
            if path.is_file():
                path.chmod(path.stat().st_mode & ~0o222)
        subprocess.run([sys.executable, "-IB", ROOT / "spec/verify_hub.py", scratch], check=True)
        root.rename(dest)
        print(f"catalog entries={len(catalog)} bytes={len(raw)} sha256={checksum}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--home", required=True, type=Path)
    parser.add_argument("--data-dir", type=Path)
    parser.add_argument("dest", type=Path)
    opt = parser.parse_args()
    snapshot(opt.home.resolve(), opt.dest, opt.data_dir)
