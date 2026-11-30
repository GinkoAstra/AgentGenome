#!/usr/bin/env python3
"""Verifier for `draft_preview_receipt`: ensures draft remains `not_applied` with valid preview URL."""
import json
import pathlib
import sys


def main() -> int:
    root = pathlib.Path(sys.argv[1]) if len(sys.argv) > 1 else pathlib.Path(".")
    receipt_path = root / "out" / "draft_preview_receipt.json"
    if not receipt_path.is_file():
        sys.stderr.write("missing out/draft_preview_receipt.json\n")
        return 1
    rec = json.loads(receipt_path.read_text(encoding="utf-8"))
    if rec.get("status") != "not_applied":
        sys.stderr.write("draft_preview_receipt must remain in not_applied state\n")
        return 1
    if not str(rec.get("run_id", "")).startswith("run-") or "/trace/live?run=" not in str(rec.get("preview_url", "")):
        sys.stderr.write("invalid run_id or preview_url in draft_preview_receipt.json\n")
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
