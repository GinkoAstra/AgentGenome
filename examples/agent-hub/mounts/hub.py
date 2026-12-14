"""An exact, offline directory. The only writable store is inside this Pod."""
import collections
import hashlib
import urllib.request
from http.server import BaseHTTPRequestHandler, HTTPServer
import json
import os
from pathlib import Path
import re
import secrets
import shutil
import sys
import tempfile
import time


def segment(value):
    if not isinstance(value, str) or not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9_.-]{0,79}", value):
        raise ValueError("invalid name")
    return value


def fingerprint(path):
    """Hash names, lengths and contents in deterministic order without following links."""
    digest = hashlib.sha256()
    total = 0
    if path.is_symlink() or not path.exists():
        raise ValueError("invalid source")
    for file in sorted(path.rglob("*")) if path.is_dir() else [path]:
        if file.is_symlink():
            raise ValueError("symbolic resource")
        if file.is_dir():
            continue
        if not file.is_file() or file.stat().st_nlink != 1:
            raise ValueError("non-regular resource")
        data = file.read_bytes()
        digest.update(file.relative_to(path).as_posix().encode() + b"\0")
        digest.update(len(data).to_bytes(8, "big"))
        digest.update(data)
        total += len(data)
    return digest.hexdigest(), total


def copy(source, dest):
    dest.parent.mkdir(parents=True, exist_ok=True)
    if source.is_dir():
        shutil.copytree(source, dest, symlinks=True)
    else:
        shutil.copyfile(source, dest)


def brief(summary, status=200, rows=(), refs=(), hint=None):
    result = dict(kind="Report", status=status, summary=summary[:200],
                  checkpoints=[r[:120] for r in rows[:5]], refs=list(refs[:5]), action_hint=hint)
    if len(encode(result)) > 2048:
        return brief("Response too large. Narrow the query.", 500)
    return result


def encode(doc):
    return json.dumps(doc, ensure_ascii=False, separators=(",", ":"), allow_nan=False).encode()


def atomic(path, doc):
    with tempfile.NamedTemporaryFile(dir=path.parent, delete=False) as out:
        out.write(encode(doc))
    os.replace(out.name, path)


def checked(path):
    """Only operate on real directory chains under the Pod, even after restart."""
    if path.resolve() != path.absolute():
        raise ValueError("link in managed path")
    return path


def target_version(home):
    """Bind a preview to the target, including toolkit-owned links and generated files."""
    checked(home)
    if not home.exists():
        return None
    digest = hashlib.sha256()
    for path in sorted(home.rglob("*")):
        digest.update(path.relative_to(home).as_posix().encode() + b"\0")
        if path.is_symlink():
            if not path.resolve().is_relative_to(home / ".agents"):
                raise ValueError("link leaves isolated store")
            digest.update(b"link:" + os.readlink(path).encode())
        elif path.is_file():
            if path.stat().st_nlink != 1:
                raise ValueError("linked target")
            digest.update(hashlib.sha256(path.read_bytes()).digest())
        elif not path.is_dir():
            raise ValueError("invalid target")
    return digest.hexdigest()


class Hub:
    def __init__(self, volume, state):
        self.volume = checked(volume.absolute())
        self.state = state = checked(state.absolute())
        if state.is_symlink() or not state.resolve().is_relative_to(volume.parent.parent.resolve()):
            raise ValueError("invalid state root")
        state.mkdir(mode=0o700, exist_ok=True)
        self.catalog = json.loads((volume / "catalog.json").read_bytes())
        self.gates = {}
        self.ledger = checked(state / "ledger.jsonl")
        self.counts = collections.Counter()
        if self.ledger.exists():
            for line in self.ledger.read_text().splitlines():
                self.counts[json.loads(line)["event"]] += 1

    def verify(self, item, source):
        digest, size = fingerprint(source)
        if (digest[:16], size, digest) != (item["sha256_16"], item["bytes"], item["sha256"]):
            raise ValueError("resource digest or byte count mismatch")

    def handle(self, msg, teacher):
        name = ""
        event = "failure"
        try:
            if set(msg) != {"msg_id", "from", "kind", "mode", "payload", "reply_to"}:
                raise ValueError("invalid envelope")
            if msg["mode"] != "exact" or not isinstance(msg["payload"], dict):
                raise ValueError("only exact object requests supported")
            if not isinstance(msg["msg_id"], str) or not 0 < len(msg["msg_id"]) <= 96:
                raise ValueError("invalid message id")
            if not isinstance(msg["from"], dict):
                raise ValueError("invalid sender")
            payload = msg["payload"]
            if "name" in payload:
                name = segment(payload["name"])
            result, event = self.route(msg["kind"], name, payload, teacher)
        except (ValueError, KeyError, TypeError, OSError, RuntimeError) as error:
            result = brief(str(error) if isinstance(error, ValueError) else "Invalid request or resource", 500)
        self.counts[event] += 1
        with checked(self.ledger).open("ab") as log:
            log.write(encode(dict(at=int(time.time()), name=name, event=event,
                                  caller="teacher" if teacher else "sop")) + b"\n")
        return result

    def route(self, kind, name, payload, teacher):
        if kind == "report":
            return brief(" ".join(f"{k}={v}" for k, v in sorted(self.counts.items())) or "empty"), "report"
        if kind not in ("query", "load"):
            raise ValueError("unsupported action")
        if not name and kind == "query":
            offset = payload.get("offset", 0)
            if type(offset) is not int or not 0 <= offset <= len(self.catalog):
                raise ValueError("bad offset")
            keys = sorted(self.catalog)[offset:offset + 5]
            end = offset + len(keys)
            rows = [f"{k} {self.catalog[k]['type']} {self.catalog[k]['description'][:22]}" for k in keys]
            more = f"offset={end}" if end < len(self.catalog) else None
            return brief(f"catalog {end}/{len(self.catalog)}", rows=rows, hint=more), "catalog"
        if not name:
            raise ValueError("missing name")
        item = self.catalog.get(name)
        if not item:
            return brief(f"gap {name}", 300), "gap"
        if kind == "query" and payload.get("op", "query") == "query":
            return brief(f"{name} {item['description']}", rows=[
                f"{item['type']} {item['version']} {item['local_state']}",
                f"sha256_16={item['sha256_16']} bytes={item['bytes']}"]), "hit"
        source = checked(self.volume / "source" / name)
        self.verify(item, source)
        if not teacher:
            if kind != "load" or set(payload) != {"name"}:
                raise ValueError("SOPs may only request isolated copies")
            out = checked(self.state / "exports" / item["sha256"] / name)
            if not out.exists():
                copy(source, out)
                for p in [*out.rglob("*"), out]:
                    p.chmod(0o500 if p.is_dir() else 0o400)
            self.verify(item, out)
            if any(p.stat().st_mode & 0o222 for p in [out, *out.rglob("*")]):
                raise ValueError("Writable export")
            return brief("read-only isolated copy", refs=[str(out)]), "export"
        from matrix import CLIS
        from store import Paths
        import materialize
        cli = segment(payload.get("cli"))
        if cli not in CLIS:
            raise ValueError("one supported cli required")
        home = checked(self.state / "targets" / cli / name)
        version = target_version(home)
        paths = Paths(home)
        if kind == "query":
            if payload.get("op") != "status":
                raise ValueError("unknown operation")
            self.check(paths, name, cli, item)
            return brief(f"{name} {cli} zero drift"), "status"
        if set(payload) - {"name", "cli", "approve", "gate_id"}:
            raise ValueError("unexpected load options")
        if "approve" not in payload and "gate_id" not in payload:
            now = time.monotonic()
            self.gates = {k:v for k,v in self.gates.items() if v[0] > now}
            if len(self.gates) >= 128:
                raise ValueError("approval queue full")
            gate = secrets.token_hex(16)
            self.gates[gate] = now + 300, name, cli, item["sha256"], version
            action = "back up and replace" if home.exists() else "install"
            return brief("pending_approval", 400, [f"{action} {name} on {cli}", "isolated target only",
                         f"sha256_16={item['sha256_16']} bytes={item['bytes']}"], [gate]), "preview"
        gate = segment(payload.get("gate_id"))
        permit = self.gates.pop(gate, None)
        if payload.get("approve") is not True or not permit or time.monotonic() >= permit[0] or permit[1:] != (name, cli, item["sha256"], version):
            raise ValueError("approval missing, stale or mismatched")
        backup = checked(self.state / "_backup" / f"{time.time_ns()}-{gate}")
        if home.exists():
            backup.parent.mkdir(exist_ok=True)
            home.rename(backup)
        try:
            paths.ensure_store()
            dest = paths.skills_dir / name if item["type"] == "skill" else paths.agents_dir / f"{name}.md"
            copy(source, dest)
            self.verify(item, dest)
            for dry in (True, False):
                results = materialize.install(name, paths, clis=[cli], dry_run=dry)
                if len(results) != 1 or not results[0]["ok"] or results[0]["note"].startswith("skipped"):
                    raise ValueError("client rejected installation")
            self.check(paths, name, cli, item, record=True)
        except Exception:
            if home.exists():
                shutil.rmtree(home)
            if backup.exists():
                backup.rename(home)
            raise
        return brief(f"{name} {cli} loaded, zero drift", refs=[backup.name] if backup.exists() else []), "load"

    def check(self, paths, name, cli, item, record=False):
        import materialize
        self.verify(item, paths.agent_source(name))
        row = materialize.status(paths)[name]["clis"][cli]
        if row["drift"] or not row["present"] or not row["registered"]:
            raise ValueError("DRIFT")
        expected = Path(row["expected"])
        actual = expected.resolve(strict=True)
        if not actual.is_relative_to(paths.home) or (expected.is_symlink() and actual != paths.agent_source(name)):
            raise ValueError("DRIFT")
        sig = list(fingerprint(actual))
        proof = paths.home / "installed.json"
        if record:
            atomic(proof, sig)
        elif json.loads(proof.read_bytes()) != sig:
            raise ValueError("DRIFT")


def serve():
    sys.path.insert(0, str(Path(".genome/layers/hub-toolkit").resolve()))
    hub = Hub(Path("volumes/hub-catalog"), Path("hub-state"))
    sidecar = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    verify_url = os.environ["AGENTGENOME_ENDPOINT"] + "/v1/service/verify-teacher"

    def verify_teacher(proof):
        if not proof:
            return False
        request = urllib.request.Request(verify_url, data=b"", headers={
            "Authorization": "Bearer " + os.environ["AGENTGENOME_TOKEN"],
            "X-Agentgenome-Teacher": proof,
        })
        with sidecar.open(request, timeout=1) as response:
            return response.status == 204

    class Handler(BaseHTTPRequestHandler):
        def setup(self):
            super().setup()
            self.connection.settimeout(3)

        def do_POST(self):
            try:
                size = int(self.headers["Content-Length"])
                if self.path != "/channel" or not 0 < size <= 16384:
                    raise ValueError("invalid request")
                msg = json.loads(self.rfile.read(size))
                teacher = verify_teacher(self.headers.get("x-agentgenome-teacher"))
                body = encode(hub.handle(msg, teacher))
            except (ValueError, TypeError, RecursionError, OSError):
                body = encode(brief("Malformed request", 500))
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, *args):
            pass

    host = os.environ["AG_SERVICE_HOST"]
    if host != "127.0.0.1":
        raise ValueError("agent-hub requires IPv4 loopback")
    HTTPServer((host, int(os.environ["AG_SERVICE_PORT"])), Handler).serve_forever()


if __name__ == "__main__":
    serve()
