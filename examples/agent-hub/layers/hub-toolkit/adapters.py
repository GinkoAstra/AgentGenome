"""Filesystem adapters: one function per matrix action.

Every adapter is idempotent and non-destructive:
  * symlinks are only replaced when they already point into the store;
  * generated files are only overwritten when they carry the GENERATED marker;
  * real user files/dirs are never clobbered (reported as skipped).
"""
from __future__ import annotations

from pathlib import Path

from store import (
    GENERATED_MARKER,
    Paths,
    dump_frontmatter,
    normalize_tools,
    parse_frontmatter,
)
from matrix import map_tools


def _is_link_into_store(path: Path, store_root: Path) -> bool:
    if not path.is_symlink():
        return False
    try:
        target = Path(path).resolve()
    except OSError:
        return False
    try:
        target.relative_to(store_root)
        return True
    except ValueError:
        return False


def _file_is_generated(path: Path) -> bool:
    try:
        return GENERATED_MARKER in path.read_text(encoding="utf-8", errors="ignore")
    except OSError:
        return False


def _result(cli, action, path, ok, changed=False, note=""):
    return {"cli": cli, "action": action, "path": str(path), "ok": ok,
            "changed": changed, "note": note}


# --- symlink adapters --------------------------------------------------------

def symlink_agents(paths: Paths, cli: str, name: str, dry_run=False):
    src = paths.agents_dir / f"{name}.md"
    dest_dir = paths.cli_dirs[cli]["agents"]
    dest = dest_dir / f"{name}.md"
    return _make_symlink(paths, cli, "symlink_agents", src, dest, dest_dir, dry_run)


def symlink_skills(paths: Paths, cli: str, name: str, dry_run=False):
    src = paths.skills_dir / name
    dest_dir = paths.cli_dirs[cli]["skills"]
    dest = dest_dir / name
    return _make_symlink(paths, cli, "symlink_skills", src, dest, dest_dir, dry_run)


def _make_symlink(paths, cli, action, src, dest, dest_dir, dry_run):
    if not src.exists():
        return _result(cli, action, dest, ok=False, note=f"missing source {src}")
    if dest.is_symlink():
        try:
            same = Path(dest).resolve() == src.resolve()
        except OSError:
            same = False
        if same:
            return _result(cli, action, dest, ok=True, changed=False, note="already linked")
        if _is_link_into_store(dest, paths.store_root):
            if dry_run:
                return _result(cli, action, dest, ok=True, changed=True, note="dry-run: relink")
            dest.unlink()
            dest.symlink_to(src)
            return _result(cli, action, dest, ok=True, changed=True, note="relinked stale store link")
        return _result(cli, action, dest, ok=True, changed=False,
                       note="skipped: existing symlink outside store (not clobbered)")
    if dest.exists():
        return _result(cli, action, dest, ok=True, changed=False,
                       note="skipped: real file present (not clobbered)")
    if dry_run:
        return _result(cli, action, dest, ok=True, changed=True, note="dry-run: link")
    dest_dir.mkdir(parents=True, exist_ok=True)
    dest.symlink_to(src)
    return _result(cli, action, dest, ok=True, changed=True, note="linked")


def native_skill(paths: Paths, cli: str, name: str, dry_run=False):
    src = paths.skills_dir / name
    ok = src.exists()
    return _result(cli, "native_skill", src, ok=ok, changed=False,
                   note="read natively from ~/.agents/skills" if ok else "missing skill dir")


# --- generate adapters -------------------------------------------------------

def generate_subagent(paths: Paths, cli: str, name: str, dry_run=False):
    """Transpile a Qoder/Claude subagent into a Gemini agent (snake_case tools)."""
    src = paths.agents_dir / f"{name}.md"
    dest_dir = paths.cli_dirs[cli]["agents"]
    dest = dest_dir / f"{name}.md"
    if not src.is_file():
        return _result(cli, "generate_subagent", dest, ok=False, note=f"missing source {src}")

    text = src.read_text(encoding="utf-8")
    fm, body = parse_frontmatter(text)
    out_fm = {"name": fm.get("name", name)}
    if fm.get("description"):
        out_fm["description"] = fm["description"]
    tools = normalize_tools(fm.get("tools"))
    mapped = map_tools(tools)
    if mapped:
        out_fm["tools"] = mapped  # Gemini expects snake_case list
    content = dump_frontmatter(out_fm) + GENERATED_MARKER + "\n" + body

    return _write_generated(paths, cli, "generate_subagent", dest, dest_dir, content, dry_run)


def generate_skill(paths: Paths, cli: str, name: str, dry_run=False):
    """Convert a subagent .md into a SKILL.md derivative for Codex/Cursor.

    Codex/Cursor SKILL.md has no tools/model fields; those are dropped. The body
    is preserved verbatim so the agent's instructions still drive the skill.
    """
    src = paths.agents_dir / f"{name}.md"
    dest_dir = paths.cli_dirs[cli]["skills"] / name
    dest = dest_dir / "SKILL.md"
    if not src.is_file():
        return _result(cli, "generate_skill", dest, ok=False, note=f"missing source {src}")

    text = src.read_text(encoding="utf-8")
    fm, body = parse_frontmatter(text)
    out_fm = {"name": fm.get("name", name)}
    if fm.get("description"):
        out_fm["description"] = fm["description"]
    content = dump_frontmatter(out_fm) + GENERATED_MARKER + "\n" + body

    return _write_generated(paths, cli, "generate_skill", dest, dest_dir, content, dry_run)


def _write_generated(paths, cli, action, dest, dest_dir, content, dry_run):
    if dest.exists() and not dest.is_symlink() and not _file_is_generated(dest):
        return _result(cli, action, dest, ok=True, changed=False,
                       note="skipped: real file present (not clobbered)")
    if dest.exists() and _file_is_generated(dest) and \
            dest.read_text(encoding="utf-8") == content:
        return _result(cli, action, dest, ok=True, changed=False, note="already up to date")
    if dry_run:
        return _result(cli, action, dest, ok=True, changed=True, note="dry-run: write")
    dest_dir.mkdir(parents=True, exist_ok=True)
    dest.write_text(content, encoding="utf-8")
    return _result(cli, action, dest, ok=True, changed=True, note="written")


# --- removal -----------------------------------------------------------------

def safe_remove(paths: Paths, target: Path) -> tuple[bool, str]:
    """Remove a materialized artifact only if the toolkit owns it.

    Owns = symlink into store, or file/dir carrying the GENERATED marker.
    Returns (removed, reason).
    """
    target = Path(target)
    if target.is_symlink():
        if _is_link_into_store(target, paths.store_root):
            target.unlink()
            return True, "removed store symlink"
        return False, "symlink outside store left intact"
    if target.is_file():
        if _file_is_generated(target):
            target.unlink()
            return True, "removed generated file"
        return False, "real file left intact"
    if target.is_dir():
        marker = target / "SKILL.md"
        if marker.is_file() and _file_is_generated(marker):
            import shutil
            shutil.rmtree(target)
            return True, "removed generated skill dir"
        return False, "real dir left intact"
    return False, "absent"
