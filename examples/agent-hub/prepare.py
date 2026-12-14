"""Prepare a new private read-only volume snapshot from an explicit store."""
import argparse
import hashlib
import json
from pathlib import Path
import shutil
import sys
import tempfile

sys.path.insert(0, str(Path(__file__).resolve().parent / "mounts"))
from hub import fingerprint, segment


def snapshot(home, dest):
    source = home / ".agents"
    sys.path.insert(0, str(Path(__file__).resolve().parent / "layers/hub-toolkit"))
    from store import Paths, list_agents, parse_frontmatter
    if dest.exists() or dest.resolve().is_relative_to(source.resolve()):
        raise ValueError("choose a fresh snapshot directory outside the source")
    catalog = {}
    with tempfile.TemporaryDirectory(dir=dest.parent) as scratch:
        root = Path(scratch) / "snapshot"
        root.mkdir(mode=0o700)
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
                shutil.copytree(src, target, symlinks=True, ignore=shutil.ignore_patterns(
                    ".git", "__pycache__", "*.pyc", ".env*", "*.key", "*.pem", "node_modules"))
                doc = target / "SKILL.md"
            else:
                shutil.copyfile(src, target)
                doc = target
            digest, size = fingerprint(target)
            meta, _ = parse_frontmatter(doc.read_text())
            catalog[name] = dict(name=name, type=item["type"], description=" ".join(
                str(meta.get("description", "")).split())[:80], version=str(meta.get("version", ""))[:24],
                local_state="snapshot", remote_latest=None, dependencies=meta.get("dependencies", []),
                sha256_16=digest[:16], sha256=digest, bytes=size)
        raw = json.dumps(catalog, ensure_ascii=False, separators=(",", ":")).encode()
        (root / "catalog.json").write_bytes(raw)
        root.rename(dest)
        print(f"catalog entries={len(catalog)} bytes={len(raw)} sha256={hashlib.sha256(raw).hexdigest()}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--home", required=True, type=Path)
    parser.add_argument("dest", type=Path)
    opt = parser.parse_args()
    snapshot(opt.home.resolve(), opt.dest)
