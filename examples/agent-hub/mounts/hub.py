"""确定性能力查询与隔离交付。"""
import collections
import hashlib
from http.server import BaseHTTPRequestHandler, HTTPServer
import json
import os
from pathlib import Path
import re
import secrets
import shutil
import socketserver
import subprocess
import sys
import tempfile
import time
import urllib.request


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
                  checkpoints=list(rows), refs=list(refs), action_hint=hint)
    if len(rows) > 5 or any(len(row) > 120 for row in rows) or len(encode(result)) > 2048:
        return brief("Response too large. Narrow the query.", 500)
    return result


def encode(doc):
    return json.dumps(doc, ensure_ascii=False, separators=(",", ":"), allow_nan=False).encode()


def atomic(path, doc):
    with tempfile.NamedTemporaryFile(dir=path.parent, delete=False) as out:
        out.write(encode(doc))
    os.replace(out.name, path)


def contract(item):
    lines = []
    rows = []

    def add_port(header, schema):
        line = f"{header} {schema}" if schema else header
        lines.append(line)
        if len(line) <= 120:
            rows.append(line)
        elif schema and len(header) <= 120 and len(schema) <= 120:
            rows.extend((header, schema))
        else:
            rows.extend(line[i:i + 120] for i in range(0, len(line), 120))

    for port in item["inputs"]:
        required = "required" if port["required"] else "optional"
        add_port(f"in: {port['key']} ({port['format']}, {required})", port["schema"])
    for port in item["outputs"]:
        add_port(f"out: {port['key']} ({port['format']})", port["schema"])

    # 逐项放不下时，同一份简报内保留完整原文及端口间换行。
    if len(rows) > 5:
        text = "\n".join(lines)
        rows = [text[i:i + 120] for i in range(0, len(text), 120)]
    refs = [f"{key}={item[key]}" for key in ("sha256_16", "usage", "readme") if item[key]]
    return brief(f"{item['type']} {item['version']} · {item['description']}", rows=rows, refs=refs)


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
        self.gates_file = checked(state / "gates.json")
        self.gates = {}
        if self.gates_file.exists():
            now = time.time()
            raw = json.loads(self.gates_file.read_bytes())
            for k, v in raw.items():
                if isinstance(v, list) and len(v) == 6 and v[0] > now:
                    self.gates[k] = tuple(v)
        self.ledger = checked(state / "ledger.jsonl")
        self.counts = collections.Counter()
        if self.ledger.exists():
            for line in self.ledger.read_text(encoding="utf-8").splitlines():
                self.counts[json.loads(line)["event"]] += 1

    def verify(self, item, source):
        digest, size = fingerprint(source)
        if (digest[:16], size, digest) != (item["sha256_16"], item["bytes"], item["sha256"]):
            raise ValueError("resource digest or byte count mismatch")

    def handle(self, msg, teacher):
        name = ""
        event = "failure"
        try:
            if not isinstance(msg, dict):
                raise ValueError("invalid request")
            # Teacher 使用控制面信封，Sidecar 直接转发 SOP 的查询对象。
            if not teacher and msg.get("kind") == "query" and "payload" not in msg:
                payload = {k: v for k, v in msg.items() if k not in ("kind", "mode")}
            else:
                if set(msg) - {"mode"} != {"msg_id", "from", "kind", "payload", "reply_to"}:
                    raise ValueError("invalid envelope")
                if not isinstance(msg["msg_id"], str) or not 0 < len(msg["msg_id"]) <= 96:
                    raise ValueError("invalid message id")
                if not isinstance(msg["from"], dict) or not isinstance(msg["payload"], dict):
                    raise ValueError("invalid sender or payload")
                payload = msg["payload"]
            if msg.get("mode", "exact") != "exact":
                result = brief("InvalidArgument: use exact mode. Semantic selection belongs to the caller.", 400)
            else:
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

    def _save_gates(self):
        atomic(self.gates_file, {k: list(v) for k, v in self.gates.items()})

    def search(self, query_text, offset):
        if not isinstance(query_text, str) or not 0 < len(query_text.strip()) <= 120:
            raise ValueError("invalid search query")
        terms = query_text.lower().split()[:8]
        scored = []
        for k, item in self.catalog.items():
            fields = [(k, 3), (item["type"], 2), (item["description"], 1)]
            fields.extend((port["key"], 1) for port in item["inputs"] + item["outputs"])
            score = sum(weight for field, weight in fields for term in terms if term in field.lower())
            if score:
                scored.append((-score, k))
        if not scored:
            return brief("gap: no matching capability", 300), "gap"
        scored.sort()
        return self.page([k for _, k in scored], offset, "matches"), "search"

    def page(self, keys, offset, label):
        if type(offset) is not int or not 0 <= offset <= len(keys):
            raise ValueError("bad offset")
        page = keys[offset:offset + 5]
        end = offset + len(page)
        rows = []
        for key in page:
            item = self.catalog[key]
            rows.append(f"{key} {item['type']} {item['version']} {item['description']}"[:120])
        more = f"offset={end}" if end < len(keys) else None
        return brief(f"{label} {end}/{len(keys)}", rows=rows, refs=page, hint=more)

    def _export_copy(self, item, source):
        out = checked(self.state / "exports" / item["sha256"] / item["name"])
        if not out.exists():
            copy(source, out)
            for p in [*out.rglob("*"), out]:
                p.chmod(0o500 if p.is_dir() else 0o400)
        self.verify(item, out)
        if any(p.stat().st_mode & 0o222 for p in [out, *out.rglob("*")]):
            raise ValueError("Writable export")
        return brief("read-only isolated copy", refs=[str(out)]), "export"

    def route(self, kind, name, payload, teacher):
        if kind == "report":
            if payload:
                raise ValueError("unexpected report options")
            return brief(" ".join(f"{k}={v}" for k, v in sorted(self.counts.items())) or "empty"), "report"
        if kind not in ("query", "load", "unload"):
            raise ValueError("unsupported action")
        if kind == "query":
            op = payload.get("op")
            if op is not None:
                if op != "status" or not name or set(payload) != {"op", "name", "cli"}:
                    raise ValueError("unsupported query fields")
            elif "name" in payload:
                if set(payload) != {"name"}:
                    raise ValueError("unsupported query fields")
                item = self.catalog.get(name)
                if not item:
                    return brief(f"gap {name}", 300), "gap"
                return contract(item), "hit"
            elif "q" in payload:
                if set(payload) - {"q", "offset"}:
                    raise ValueError("unsupported query fields")
                return self.search(payload["q"], payload.get("offset", 0))
            elif set(payload) <= {"offset"}:
                return self.page(sorted(self.catalog), payload.get("offset", 0), "catalog"), "catalog"
            else:
                raise ValueError("unsupported query fields")
        if not name:
            raise ValueError("missing name")
        item = self.catalog.get(name)
        if not item:
            return brief(f"gap {name}", 300), "gap"
        source = checked(self.volume / "source" / name)
        self.verify(item, source)
        if not teacher:
            if kind != "load" or set(payload) != {"name"}:
                raise ValueError("SOPs may only request isolated copies")
            return self._export_copy(item, source)
        if item["type"] == "sop":
            if kind == "load" and set(payload) == {"name"}:
                return self._export_copy(item, source)
            raise ValueError("sop packages run via agentgenome, not host cli install")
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
        if kind == "unload" and not home.exists():
            raise ValueError("target not loaded")
        if "approve" not in payload and "gate_id" not in payload:
            now = time.time()
            self.gates = {k: v for k, v in self.gates.items() if v[0] > now}
            if len(self.gates) >= 128:
                raise ValueError("approval queue full")
            gate = secrets.token_hex(16)
            self.gates[gate] = (now + 300, kind, name, cli, item["sha256"], version)
            self._save_gates()
            if kind == "unload":
                action = "unload"
            else:
                action = "back up and replace" if home.exists() else "install"
            return brief("pending_approval", 400, [f"{action} {name} on {cli}", "isolated target only",
                         f"sha256_16={item['sha256_16']} bytes={item['bytes']}"], [gate]), "preview"
        gate = segment(payload.get("gate_id"))
        permit = self.gates.pop(gate, None)
        self._save_gates()
        if (payload.get("approve") is not True or not permit or time.time() >= permit[0]
                or permit[1:] != (kind, name, cli, item["sha256"], version)):
            raise ValueError("approval missing, stale or mismatched")
        backup = checked(self.state / "_backup" / f"{time.time_ns()}-{gate}")
        if kind == "unload":
            self.check(paths, name, cli, item)
            materialize.remove(name, paths, clis=[cli])
            backup.parent.mkdir(exist_ok=True)
            home.rename(backup)
            return brief(f"{name} {cli} unloaded", refs=[backup.name]), "unload"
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
    verifier = Path(__file__).resolve().parents[1] / "spec/verify_hub.py"
    subprocess.run([sys.executable, "-IB", verifier, Path.cwd()], check=True)
    sys.path.insert(0, str(Path(".genome/layers/hub-toolkit").resolve()))
    sidecar = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    endpoint = os.environ["AGENTGENOME_ENDPOINT"]
    token = os.environ["AGENTGENOME_TOKEN"]
    verify_url = endpoint + "/v1/service/verify-teacher"
    hub = Hub(Path("volumes/hub-catalog"), Path("hub-state"))

    def verify_teacher(proof):
        if not proof:
            return False
        request = urllib.request.Request(verify_url, data=b"", headers={
            "Authorization": "Bearer " + token,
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

    class LocalHTTPServer(HTTPServer):
        def server_bind(self):
            socketserver.TCPServer.server_bind(self)
            self.server_name, self.server_port = self.server_address[:2]

    host = os.environ["AG_SERVICE_HOST"]
    if host != "127.0.0.1":
        raise ValueError("agent-hub requires IPv4 loopback")
    LocalHTTPServer((host, int(os.environ["AG_SERVICE_PORT"])), Handler).serve_forever()


if __name__ == "__main__":
    serve()
