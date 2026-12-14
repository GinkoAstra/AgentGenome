#!/usr/bin/env python3
"""agent-manager CLI: list / status / install / remove / rebuild-registry.

Run from anywhere:  python3 ~/.agents/lib/cli.py <command> [args]
Deterministic materialization only - no LLM, no network, no OSS.
"""
from __future__ import annotations

import argparse
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

from store import Paths, list_agents, classify  # noqa: E402
import materialize  # noqa: E402


def _home(args) -> Paths:
    return Paths(home=getattr(args, "home", None))


def cmd_list(args):
    paths = _home(args)
    agents = list_agents(paths)
    if not agents:
        print("(store is empty)")
        return 0
    for a in agents:
        print(f"{a['type']:9} {a['name']}")
    return 0


def cmd_status(args):
    paths = _home(args)
    st = materialize.status(paths)
    if not st:
        print("(store is empty)")
        return 0
    hdr = f"{'agent':22} {'type':9} " + " ".join(f"{c:8}" for c in materialize.CLIS)
    print(hdr)
    for name, info in sorted(st.items()):
        cells = []
        for cli in materialize.CLIS:
            c = info["clis"][cli]
            if c["action"] == "skip":
                cells.append("-       ")
            elif c.get("drift"):
                cells.append("DRIFT   ")
            elif c.get("present"):
                cells.append("ok      ")
            else:
                cells.append("missing ")
        print(f"{name:22} {info['type']:9} " + " ".join(cells))
    return 0


def _print_results(results):
    rc = 0
    for r in results:
        flag = "OK " if r["ok"] else "ERR"
        chg = "*" if r.get("changed") else " "
        print(f"  {flag}{chg} [{r['cli']}] {r['action']}: {r.get('note','')}  -> {r['path']}")
        if not r["ok"]:
            rc = 1
    return rc


def cmd_install(args):
    paths = _home(args)
    paths.ensure_store()
    clis = args.cli or None
    rc = 0
    if args.all:
        for name, results in materialize.install_all(paths, clis, args.dry_run).items():
            print(f"{name}:")
            rc |= _print_results(results)
    else:
        for name in args.name:
            print(f"{name}:")
            rc |= _print_results(materialize.install(name, paths, clis, args.dry_run))
    return rc


def cmd_remove(args):
    paths = _home(args)
    clis = args.cli or None
    rc = 0
    for name in args.name:
        print(f"{name}:")
        rc |= _print_results(materialize.remove(name, paths, clis, args.dry_run))
    return rc


def cmd_rebuild(args):
    paths = _home(args)
    reg = materialize.rebuild_registry(paths)
    print(f"registry rebuilt: {len(reg['agents'])} agents -> {paths.registry_file}")
    return 0


def build_parser() -> argparse.ArgumentParser:
    p = argparse.ArgumentParser(prog="agent-manager",
                                description="Deterministic agent materialization toolkit")
    p.add_argument("--home", help="override HOME (for tests/isolation)")
    sub = p.add_subparsers(dest="command", required=True)

    sp = sub.add_parser("list", help="list stored agents")
    sp.set_defaults(func=cmd_list)

    sp = sub.add_parser("status", help="show per-CLI materialization + drift")
    sp.set_defaults(func=cmd_status)

    sp = sub.add_parser("install", help="materialize agent(s) into CLI dirs")
    sp.add_argument("name", nargs="*")
    sp.add_argument("--all", action="store_true")
    sp.add_argument("--cli", action="append", choices=list(materialize.CLIS.keys()))
    sp.add_argument("--dry-run", action="store_true")
    sp.set_defaults(func=cmd_install)

    sp = sub.add_parser("remove", help="revert toolkit-owned artifacts")
    sp.add_argument("name", nargs="+")
    sp.add_argument("--cli", action="append", choices=list(materialize.CLIS.keys()))
    sp.add_argument("--dry-run", action="store_true")
    sp.set_defaults(func=cmd_remove)

    sp = sub.add_parser("rebuild-registry", help="reconstruct registry from disk")
    sp.set_defaults(func=cmd_rebuild)
    return p


def main(argv=None) -> int:
    args = build_parser().parse_args(argv)
    return args.func(args)


if __name__ == "__main__":
    raise SystemExit(main())
