"""在临时卷验证真实包的契约、服务启动与隔离交付。"""
from http.client import HTTPConnection
import json
import os
from pathlib import Path
import shutil
import socket
import subprocess
import sys
import tempfile
import time
import unittest

import yaml

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "mounts"))
sys.path.insert(0, str(ROOT / "layers/hub-toolkit"))
from hub import Hub, fingerprint

PYTHON = [sys.executable, "-IB"]
VERIFY = ROOT / "spec/verify_hub.py"
REPORT_ROWS = [
    "in: feature_spec (markdown, required)",
    "in: acceptance_slot (json, optional)",
    "in: work_result (json, optional)",
    "out: delivery_report (markdown)",
]


def write_report_kit(package):
    (package / "spec").mkdir(parents=True)
    (package / "genome.yaml").write_text("""\
apiVersion: agentgenome.io/v1
kind: Genome
metadata:
  name: report-kit
  version: 0.1.0
  description: Assemble a delivery report from a feature specification
spec:
  io:
    inputs: [feature_spec, acceptance_slot, work_result]
    outputs: {delivery_report: {fromNode: render, key: delivery_report}}
  nodes:
    - id: render
      inputs:
        feature_spec: {fromRunInput: feature_spec}
        acceptance_slot: {fromRunInput: acceptance_slot}
        work_result: {fromRunInput: work_result}
      contract: {requiredOutputs: [delivery_report], verifier: spec/verify_report.py}
      workers:
        - id: writer
          goal: Add a delivery report heading to the feature specification
          quota: {maxDepth: 2}
          agents:
            - name: render
              entrypoint: [sh, -c, "mkdir -p out && (echo '# Delivery report' && cat inputs/feature_spec) >out/delivery_report.md"]
              inputs:
                - {key: feature_spec, path: inputs/feature_spec, format: markdown, required: true}
                - {key: acceptance_slot, path: inputs/acceptance_slot, format: json, required: false}
                - {key: work_result, path: inputs/work_result, format: json, required: false}
              outputs: [{key: delivery_report, path: out/delivery_report.md, format: markdown}]
""")
    (package / "USAGE.md").write_text("""\
report-kit turns a feature specification into a Markdown delivery report.

## 1. 直接使用
> Create a delivery report for the attached feature specification.

## 2. 输入内容
| Input | Purpose |
|---|---|
| feature_spec | Required Markdown report body |
| acceptance_slot | Optional JSON acceptance criteria, omitted from the report |
| work_result | Optional JSON work details, omitted from the report |

## 3. 执行流程
┌────────┐
│ render │ → delivery_report
└────────┘

## 4. 最终产物
delivery_report contains the original Markdown under a delivery report heading.
""")
    verifier = package / "spec/verify_report.py"
    verifier.write_text("""\
#!/usr/bin/env python3
from pathlib import Path
import sys

root = Path(sys.argv[1])
source = root / "inputs/feature_spec"
report = root / "out/delivery_report.md"
if not source.is_file() or not report.is_file():
    sys.exit(1)
body = source.read_bytes()
if not body.strip() or report.read_bytes() != b"# Delivery report\\n" + body:
    sys.exit(1)
""")
    verifier.chmod(0o755)
    for case, days in (("pass", 7), ("fail", 8)):
        sample = package / "tests/smoke" / case
        (sample / "inputs").mkdir(parents=True)
        (sample / "out").mkdir()
        (sample / "inputs/feature_spec").write_text("Keep logs for 7 days.\n")
        (sample / "out/delivery_report.md").write_text(f"# Delivery report\nKeep logs for {days} days.\n")


class TestHub(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.home = self.root / "private"
        store = self.home / ".agents"
        (store / "agents").mkdir(parents=True)
        for i in range(1, 27):
            (store / f"agents/demo{i}.md").write_text("---\nname: demo\ndescription: 测试\n---\nhello")
        (store / "agents/demo0.md").write_text(
            "---\ndescription: 测试\nversion: 1.0.0\nio:\n"
            "  inputs: [{key: draft, format: markdown, required: false, schema: 初稿}]\n"
            "  outputs: [{key: verdict, format: json, schema: 结论}]\n---\nhello")
        skill = store / "skills/convert"
        skill.mkdir(parents=True)
        (skill / "SKILL.md").write_text(
            "---\nversion: 1.2.3\ndescription: 表格转换\nio:\n"
            "  inputs: [{key: records, format: csv, schema: 数据行}]\n"
            "  outputs: [{key: chart, format: binary, schema: 图像}]\n---\n")
        (skill / "USAGE.md").write_bytes(b"usage\n")
        (skill / "README.md").write_bytes(b"convert\r\n")
        self.packages = self.home / ".agentgenome/packages"
        shutil.copytree(ROOT.parent / "create-sop", self.packages / "create-sop",
                        ignore=shutil.ignore_patterns("__pycache__", "*.pyc"))
        write_report_kit(self.packages / "report-kit")
        self.src = self.root / "volumes/hub-catalog"
        self.src.parent.mkdir()
        prepared = self.prepare(self.home, self.src)
        self.assertEqual(prepared.returncode, 0, prepared.stderr)
        self.catalog = self.src / "catalog.json"
        self.items = json.loads(self.catalog.read_bytes())
        self.state = self.root / "hub-state"
        self.hub = Hub(self.src, self.state)
        self.seq = 0

    def prepare(self, home, dest):
        return subprocess.run([*PYTHON, ROOT / "prepare.py", "--home", home, dest],
                              capture_output=True, text=True, timeout=10)

    def verify(self):
        return subprocess.run([*PYTHON, VERIFY, self.root], capture_output=True, text=True, timeout=5)

    def call(self, kind="query", teacher=True, mode=None, **data):
        self.seq += 1
        msg = {
            "msg_id": str(self.seq),
            "from": {"caller_type": "teacher" if teacher else "sop", "machine_id": "local", "caller_id": "caller"},
            "kind": kind,
            "payload": data,
            "reply_to": None,
        }
        if mode is not None:
            msg["mode"] = mode
        result = self.hub.handle(msg, teacher)
        self.assertLessEqual(len(json.dumps(result, ensure_ascii=False, separators=(",", ":")).encode()), 2048)
        return result

    def test_prepare_verifies_empty_catalog(self):
        empty = self.root / "empty"
        empty.mkdir()
        self.assert_rejected(self.prepare(empty, self.root / "empty-catalog"))

    def rewrite_catalog(self, items):
        self.catalog.chmod(0o600)
        self.catalog.write_text(json.dumps(items, ensure_ascii=False, separators=(",", ":")))
        self.catalog.chmod(0o400)

    def assert_rejected(self, result):
        self.assertGreater(result.returncode, 0, result.stderr)
        self.assertIn("verify_hub failed:", result.stderr)

    def test_invalid_catalog(self):
        valid = self.verify()
        self.assertEqual(valid.returncode, 0, valid.stderr)
        for field, value in (
            ("inputs", {}), ("outputs", "not a list"),
            ("inputs", [dict(key="x", format="json", required="false", schema=None)]),
            ("outputs", [dict(key="x", format="json", schema=[])]),
            ("outputs", [dict(key="x", format="xml", schema=None)]),
            ("bytes", self.items["report-kit"]["bytes"] + 1),
            ("usage", "source/report-kit/missing.md"),
            ("usage", "source/create-sop/USAGE.md"),
            ("readme", "source/report-kit/missing.md"),
        ):
            with self.subTest(field=field, value=value):
                items = dict(self.items)
                items["report-kit"] = {**items["report-kit"], field: value}
                self.rewrite_catalog(items)
                self.assert_rejected(self.verify())
        self.rewrite_catalog(self.items)
        for name, field in (("report-kit", "usage"), ("convert", "readme")):
            with self.subTest(field=field):
                doc = self.src / self.items[name][field]
                mode = doc.stat().st_mode
                doc.chmod(0o600)
                self.assert_rejected(self.verify())
                doc.chmod(mode)

    def test_service_verifies_before_bind(self):
        manifest = yaml.safe_load((ROOT / "genome.yaml").read_text())
        self.assertEqual(manifest["metadata"]["version"], "0.3.0")
        node, = manifest["spec"]["nodes"]
        worker, = node["workers"]
        agent, = worker["agents"]
        self.assertEqual(agent["name"], "directory")
        self.assertEqual(agent["entrypoint"], ["python3", "-IB", ".genome/scripts/hub.py"])
        self.assertFalse((ROOT / "agents/nl.md").exists())
        forbidden = {"mention", "put_memory", "query_memory"}
        self.assertTrue(forbidden.isdisjoint(worker.get("permissions", {}).get("allowedTools", [])))
        self.assertTrue(forbidden.isdisjoint(agent.get("primitives", [])))
        self.assertEqual(worker["routing"]["entryAgents"], ["directory"])
        for mount in worker["mounts"]:
            dest = self.root / mount["to"]
            dest.parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(ROOT / mount["from"], dest)
        with socket.socket() as sock:
            sock.bind(("127.0.0.1", 0))
            host, port = sock.getsockname()
        env = dict(os.environ, AG_SERVICE_HOST=host, AG_SERVICE_PORT=str(port),
                   AGENTGENOME_ENDPOINT="http://127.0.0.1:0", AGENTGENOME_TOKEN="fixture")
        # 同一入口、卷和环境先真实接收请求。审计事件能捕获校验前短暂的绑定。
        audit = """
import runpy, sys
def observe(event, args):
    if event == "socket.bind":
        print(event, flush=True)
sys.addaudithook(observe)
runpy.run_path(sys.argv[1], run_name="__main__")
"""
        command = [*PYTHON, "-c", audit, agent["entrypoint"][-1]]
        with subprocess.Popen(command, cwd=self.root, env=env, stdout=subprocess.PIPE,
                              stderr=subprocess.PIPE, text=True) as process:
            try:
                deadline = time.monotonic() + 5
                while True:
                    conn = HTTPConnection(host, port, timeout=2)
                    try:
                        conn.connect()
                        break
                    except ConnectionRefusedError:
                        if process.poll() is not None:
                            self.fail(process.stderr.read())
                        if time.monotonic() > deadline:
                            self.fail("directory 启动超时")
                        time.sleep(0.02)
                try:
                    conn.request("POST", "/channel", json.dumps({"kind": "query", "name": "report-kit"}))
                    response = conn.getresponse()
                    self.assertEqual(response.status, 200)
                    body = response.read()
                    self.assertLessEqual(len(body), 2048)
                    self.assert_report_kit(json.loads(body))
                finally:
                    conn.close()
            finally:
                process.terminate()
                stdout, stderr = process.communicate(timeout=5)
        self.assertIn("socket.bind", stdout, stderr)

        # 只翻转真实输入的布尔值，保留合法类型、源文件及其摘要。
        with self.subTest(field="feature_spec.required"):
            changed = json.loads(self.catalog.read_bytes())
            feature, = [port for port in changed["report-kit"]["inputs"] if port["key"] == "feature_spec"]
            self.assertIs(feature["required"], True)
            feature["required"] = False
            self.rewrite_catalog(changed)
            result = subprocess.run(command, cwd=self.root, env=env, capture_output=True, text=True, timeout=5)
            self.assert_rejected(result)
            self.assertNotIn("socket.bind", result.stdout)

        for field, value in (("sha256_16", "0123456789abcdef"), ("inputs", {}), ("missing", None)):
            with self.subTest(field=field):
                if field == "missing":
                    self.catalog.rename(self.root / "saved.json")
                else:
                    items = dict(self.items)
                    items["report-kit"] = {**items["report-kit"], field: value}
                    self.rewrite_catalog(items)
                result = subprocess.run(command, cwd=self.root, env=env, capture_output=True, text=True, timeout=5)
                self.assert_rejected(result)
                self.assertNotIn("socket.bind", result.stdout)

    def test_real_package_snapshot(self):
        self.assertEqual(len(self.items), 30)
        self.assertEqual(self.catalog.stat().st_mode & 0o222, 0)
        for name in ("report-kit", "create-sop"):
            item = self.items[name]
            source = self.packages / name
            digest, _ = fingerprint(source)
            size = sum(f.stat().st_size for f in source.rglob("*") if f.is_file())
            self.assertEqual((item["type"], item["sha256"], item["sha256_16"], item["bytes"]),
                             ("sop", digest, digest[:16], size))
            self.assertIs(type(item["bytes"]), int)
            self.assertEqual(item["usage"], f"source/{name}/USAGE.md")
            doc = self.src / item["usage"]
            self.assertEqual(doc.read_bytes(), (source / "USAGE.md").read_bytes())
            self.assertEqual(doc.stat().st_mode & 0o222, 0)
            self.assertIsNone(item["readme"])
        report = self.items["report-kit"]
        self.assertEqual(report["inputs"], [
            dict(key="feature_spec", format="markdown", required=True, schema=None),
            dict(key="acceptance_slot", format="json", required=False, schema=None),
            dict(key="work_result", format="json", required=False, schema=None),
        ])
        self.assertEqual(report["outputs"], [dict(key="delivery_report", format="markdown", schema=None)])
        create = self.items["create-sop"]
        self.assertEqual(create["inputs"], [
            dict(key="raw_requirement", format="binary", required=True, schema=None),
            dict(key="existing_materials", format="binary", required=True, schema=None),
        ])
        self.assertEqual(create["outputs"], [
            dict(key="decision_brief", format="markdown", schema=None),
            dict(key="package_archive", format="binary", schema=None),
        ])

    def create_sop_copy(self, case):
        # 每个反例只改独立副本，原双包快照作为对照。
        home = self.root / case
        package = home / ".agentgenome/packages/create-sop"
        shutil.copytree(self.packages / "create-sop", package)
        return home, package

    def test_clarifier_markdown_entrypoint(self):
        home, package = self.create_sop_copy("entrypoint")
        manifest = package / "genome.yaml"
        text = manifest.read_text()
        binding = "ref: agents/clarifier.md"
        self.assertEqual(text.count(binding), 1)
        manifest.write_text(text.replace(binding, "entrypoint: agents/clarifier.md"))
        self.assert_create_sop_contract(home, package)

    def test_clarifier_leading_blank_line(self):
        home, package = self.create_sop_copy("leading-blank")
        agent = package / "agents/clarifier.md"
        agent.write_bytes(b"\n" + agent.read_bytes())
        self.assert_create_sop_contract(home, package)

    def test_unquoted_on_input(self):
        home, package = self.create_sop_copy("unquoted-on")
        manifest = package / "genome.yaml"
        # 保留未加引号的 on 和原节点本地键，避免 YAML 重写改变待测输入。
        text = manifest.read_text().replace("inputs: [raw_requirement,", "inputs: [on,")
        manifest.write_text(text.replace("fromRunInput: raw_requirement", "fromRunInput: on"))
        self.assert_create_sop_contract(home, package, first_key="on")

    def assert_create_sop_contract(self, home, package, first_key="raw_requirement"):
        volume = self.root / "volumes" / f"{home.name}-catalog"
        prepared = self.prepare(home, volume)
        self.assertEqual(prepared.returncode, 0, prepared.stderr)
        item = json.loads((volume / "catalog.json").read_bytes())["create-sop"]
        first, second = self.items["create-sop"]["inputs"]
        self.assertEqual(item["inputs"], [dict(first, key=first_key), second])
        self.assertEqual(item["outputs"], self.items["create-sop"]["outputs"])
        digest, size = fingerprint(package)
        self.assertEqual((item["sha256"], item["bytes"]), (digest, size))
        self.hub = Hub(volume, self.state)
        reply = self.call(name="create-sop")
        self.assertEqual(reply["status"], 200, reply)
        self.assertEqual(reply["checkpoints"], [
            f"in: {first_key} (binary, required)",
            "in: existing_materials (binary, required)",
            "out: decision_brief (markdown)",
            "out: package_archive (binary)",
        ])
        self.assertEqual(reply["refs"], [f"sha256_16={digest[:16]}", "usage=source/create-sop/USAGE.md"])

    def test_standby_and_default_inputs(self):
        home = self.root / "standby"
        package = home / ".agentgenome/packages/probe"
        (package / "agents").mkdir(parents=True)
        (package / "tests").mkdir()
        (package / "tests/smoke").write_text("sample")
        (package / "columns.md").write_text("编号,数量")
        (package / "agents/adapter.md").write_text(
            "---\nname: adapter\nrole: adapter\nhost_tools: [Read]\n---\n检查附件与请求。")
        original = """\
apiVersion: agentgenome.io/v1
kind: Genome
metadata: {name: probe, version: 1.0.0}
spec:
  io:
    inputs: [attachment, context, request]
    outputs: {result: {fromNode: inspect, key: report}}
  nodes:
    - id: inspect
      inputs:
        file: {fromRunInput: attachment}
        context: {fromRunInput: context}
        request: {fromRunInput: request}
      contract: {requiredOutputs: [report]}
      workers:
        - id: check
          goal: 检查输入，需要时唤醒 adapter
          quota: {maxDepth: 2}
          permissions: {allowedTools: [mention]}
          routing: {entryAgents: [probe], allowedMentions: {probe: [adapter]}}
          agents:
            - name: probe
              entrypoint: [sh, -c, 'mkdir -p out && cat inputs/context >out/result.md && echo {} >out/log.json']
              primitives: [mention]
              inputs: [{key: request, path: inputs/request, format: json, required: false}]
              outputs:
                - {key: report, path: out/result.md, format: markdown}
                - {key: log, path: out/log.json, format: json}
            - name: adapter
              ref: agents/adapter.md
              outputs: [{key: report, path: out/result.md, format: markdown}]
              inputs:
                - {key: file, path: inputs/file, format: csv, required: false, schema: columns.md}
                - {key: request, path: inputs/request, format: binary}
"""
        # 实测 apply 即使待命端口声明选填，省略 attachment 也会被拒。
        # 仅入口可将运行输入设为选填。用异名键确保归一化路径是唯一匹配依据。
        for case in ("probe-first", "adapter-first", "dot-path", "null-script"):
            with self.subTest(case=case):
                text = original
                if case != "probe-first":
                    doc = yaml.safe_load(original)
                    agents = doc["spec"]["nodes"][0]["workers"][0]["agents"]
                    if case == "adapter-first":
                        agents.reverse()
                    elif case == "dot-path":
                        agents[0]["inputs"][0].update(key="payload", path="./inputs/request")
                    else:
                        agents[0]["inputs"] = None
                    text = json.dumps(doc, ensure_ascii=False)
                (package / "genome.yaml").write_text(text)
                volume = self.root / "volumes" / case
                prepared = self.prepare(home, volume)
                self.assertEqual(prepared.returncode, 0, prepared.stderr)
                item = json.loads((volume / "catalog.json").read_bytes())["probe"]
                request = dict(key="request", format="json", required=False, schema=None)
                if case == "null-script":
                    request = dict(key="request", format="binary", required=True, schema=None)
                self.assertEqual(item["inputs"], [
                    dict(key="attachment", format="csv", required=True, schema="columns.md"),
                    dict(key="context", format="binary", required=True, schema=None),
                    request,
                ])
                self.assertEqual(item["outputs"], [dict(key="result", format="markdown", schema=None)])

    def prepare_writer(self, case, paths, bindings, *, null_inputs=False):
        home = self.root / case
        package = home / ".agentgenome/packages/writer"
        (package / "agents").mkdir(parents=True)
        (package / "tests").mkdir()
        (package / "tests/smoke").write_text("sample")
        agent = dict(name="writer", ref="agents/writer.md")
        worker = dict(id="compose", goal="生成报告", quota=dict(maxDepth=2),
                      permissions=dict(allowedTools=["merge"], allowMerge=True), agents=[agent])
        node = dict(id="write", contract=dict(requiredOutputs=list(bindings.values())), workers=[worker])
        io = dict(outputs={name: dict(fromNode="write", key=key) for name, key in bindings.items()})
        frontmatter = dict(outputs=paths)
        if null_inputs:
            # Agent 的 null 表示未显式绑定，沿用文件中的输入声明。
            agent["inputs"] = None
            frontmatter["inputs"] = ["inputs/source.json"]
            io["inputs"] = ["source"]
            node["inputs"] = {"in_0": dict(fromRunInput="source")}
        (package / "agents/writer.md").write_text(
            "---\nname: writer\nrole: writer\nhost_tools: [Write]\nprimitives: [merge]\n"
            'write_paths: ["out/**"]\nio: ' + json.dumps(frontmatter) + "\n---\n生成报告，用 merge 提交结果。")
        manifest = dict(apiVersion="agentgenome.io/v1", kind="Genome", metadata=dict(name="writer", version="1.0.0"),
                        spec=dict(io=io, nodes=[node]))
        (package / "genome.yaml").write_text(json.dumps(manifest, ensure_ascii=False))
        volume = self.root / "volumes" / case
        return self.prepare(home, volume), volume

    def test_frontmatter_output_bindings(self):
        for case, paths, bindings, formats in (
            ("renamed", ["out/draft.md"], {"delivery": "report"}, ["markdown"]),
            ("dotted", ["out/v1.0.md"], {"delivery": "report"}, ["markdown"]),
            ("multiple", ["out/v1.1.json", "out/data.csv", "out/v1.0.md"],
             {"data": "out_1", "draft": "v1.0", "meta": "out_0"}, ["csv", "markdown", "json"]),
        ):
            with self.subTest(case=case):
                prepared, volume = self.prepare_writer(case, paths, bindings)
                self.assertEqual(prepared.returncode, 0, prepared.stderr)
                item = json.loads((volume / "catalog.json").read_bytes())["writer"]
                self.assertEqual(item["outputs"], [
                    dict(key=key, format=fmt, schema=None) for key, fmt in zip(bindings, formats, strict=True)
                ])

    def test_null_agent_inputs_use_frontmatter(self):
        prepared, volume = self.prepare_writer("null-agent", ["out/draft.md"], {"delivery": "report"},
                                               null_inputs=True)
        self.assertEqual(prepared.returncode, 0, prepared.stderr)
        item = json.loads((volume / "catalog.json").read_bytes())["writer"]
        self.assertEqual(item["inputs"], [dict(key="source", format="json", required=True, schema=None)])
        self.assertEqual(item["outputs"], [dict(key="delivery", format="markdown", schema=None)])

    def test_ambiguous_frontmatter_output_rejected(self):
        for case, paths in (("unmatched", ["out/draft.md", "out/data.csv"]),
                            ("same-stem", ["out/report.md", "out/report.csv"])):
            with self.subTest(case=case):
                prepared, volume = self.prepare_writer(case, paths, {"delivery": "report"})
                self.assertGreater(prepared.returncode, 0, prepared.stderr)
                self.assertNotIn("KeyError", prepared.stderr)
                self.assertIn("ValueError", prepared.stderr)
                self.assertIn("report", prepared.stderr)
                self.assertFalse(volume.exists())

    def test_frontmatter_contracts(self):
        skill, agent = self.items["convert"], self.items["demo0"]
        self.assertEqual(skill["type"], "skill")
        self.assertEqual(skill["inputs"], [dict(key="records", format="csv", required=True, schema="数据行")])
        self.assertEqual(skill["outputs"], [dict(key="chart", format="binary", schema="图像")])
        for field, content in (("usage", b"usage\n"), ("readme", b"convert\r\n")):
            self.assertEqual(skill[field], f"source/convert/{field.upper()}.md")
            doc = self.src / skill[field]
            self.assertEqual(doc.read_bytes(), content)
            self.assertEqual(doc.stat().st_mode & 0o222, 0)
        self.assertEqual(agent["type"], "subagent")
        self.assertEqual(agent["inputs"], [dict(key="draft", format="markdown", required=False, schema="初稿")])
        self.assertEqual(agent["outputs"], [dict(key="verdict", format="json", schema="结论")])
        for field in ("inputs", "outputs"):
            self.assertEqual(self.items["demo1"][field], [])
        reply = self.call(name="convert")
        self.assertEqual(reply["status"], 200)
        self.assertEqual(reply["checkpoints"], ["in: records (csv, required) 数据行", "out: chart (binary) 图像"])
        digest, _ = fingerprint(self.home / ".agents/skills/convert")
        self.assertEqual(reply["refs"], [f"sha256_16={digest[:16]}", "usage=" + skill["usage"],
                                        "readme=" + skill["readme"]])

    def assert_report_kit(self, reply):
        self.assertEqual(reply["status"], 200)
        self.assertEqual(reply["summary"], "sop 0.1.0 · Assemble a delivery report from a feature specification")
        self.assertEqual(reply["checkpoints"], REPORT_ROWS)
        digest, _ = fingerprint(self.packages / "report-kit")
        self.assertEqual(reply["refs"], [f"sha256_16={digest[:16]}", "usage=source/report-kit/USAGE.md"])
        self.assertIsNone(reply["action_hint"])

    def test_long_schema_in_one_brief(self):
        schema = "a" * 100
        home = self.root / "long-schema"
        agents = home / ".agents/agents"
        agents.mkdir(parents=True)
        (agents / "long.md").write_text(
            "---\nversion: 1.0.0\ndescription: long\nio:\n"
            "  inputs: [{key: feature_spec, format: markdown, schema: " + schema + "}]\n---\n")
        volume = self.root / "volumes/long-catalog"
        prepared = self.prepare(home, volume)
        self.assertEqual(prepared.returncode, 0, prepared.stderr)
        self.hub = Hub(volume, self.state)
        reply = self.call(name="long")
        self.assertEqual(reply["status"], 200, reply)
        self.assertIsNone(reply["action_hint"])
        self.assertEqual(reply["summary"], "subagent 1.0.0 · long")
        digest, _ = fingerprint(agents / "long.md")
        self.assertEqual(reply["refs"], [f"sha256_16={digest[:16]}"])
        rows = reply["checkpoints"]
        self.assertLessEqual(len(rows), 5)
        self.assertTrue(all(len(row) <= 120 for row in rows))
        # 允许在空格处换行或直接切分，完整保留端口和 schema。
        expected = "in: feature_spec (markdown, required) " + schema
        self.assertIn(expected, ("".join(rows), " ".join(rows)))

    def test_query_contract(self):
        self.assert_report_kit(self.call(name="report-kit"))
        self.assert_report_kit(self.call(mode="exact", teacher=False, name="report-kit"))
        for keyword in ("-kit", "Assemble", "specification", "feature_spec", "acceptance_slot", "work_result", "delivery_report"):
            with self.subTest(keyword=keyword):
                hit = self.call(q=keyword)
                self.assertEqual(hit["status"], 200)
                self.assertEqual(hit["refs"], ["report-kit"])
        self.assertEqual(self.call(q="skill")["refs"], ["convert"])

    def test_pages_and_gap(self):
        first = self.call()
        self.assertEqual(first["refs"], sorted(self.items)[:5])
        self.assertEqual(first["checkpoints"][0], "convert skill 1.2.3 表格转换")
        self.assertEqual(first["action_hint"], "offset=5")
        last = self.call(offset=25)
        self.assertEqual(last["refs"], sorted(self.items)[25:])
        self.assertIsNone(last["action_hint"])
        self.assertEqual(self.call(name="missing")["status"], 300)
        self.assertIn("gap=1", self.call("report")["summary"])

    def test_strict_query_fields_and_keyword_search(self):
        for bad in [dict(text="interview report"), dict(name="demo1", extra=1), dict(q="   "), dict(q="demo", name="demo1")]:
            self.assertEqual(self.call(**bad)["status"], 500)
        hit = self.call(q="demo19")
        self.assertEqual(hit["status"], 200)
        self.assertTrue(hit["checkpoints"][0].startswith("demo19 "))
        paged = self.call(q="测试", offset=25)
        self.assertEqual(paged["status"], 200)
        self.assertEqual(len(paged["checkpoints"]), 2)
        miss = self.call(q="nonexistent_capability_xyz")
        self.assertEqual(miss["status"], 300)
        self.assertEqual(miss["summary"], "gap: no matching capability")

    def test_sop_package_indexing_and_export_boundary(self):
        hit = self.call(q="sop")
        self.assertEqual(hit["status"], 200)
        self.assertTrue(any(row.startswith("report-kit sop ") for row in hit["checkpoints"]))
        for is_teacher in (False, True):
            exp = self.call("load", teacher=is_teacher, name="report-kit")
            self.assertEqual(exp["status"], 200)
            exported = Path(exp["refs"][0])
            self.assertEqual(fingerprint(exported), fingerprint(self.packages / "report-kit"))
            self.assertEqual((exported / "genome.yaml").stat().st_mode & 0o222, 0)
        self.assertEqual(self.call("load", teacher=True, name="report-kit", cli="codex")["status"], 500)

    def test_load_backup_and_unload(self):
        req = dict(name="demo1", cli="codex")
        for _ in range(2):
            pending = self.call("load", **req)
            self.assertEqual(pending["status"], 400)
            gate = pending["refs"][0]
            # Load gate cannot be misused for unload
            self.assertEqual(self.call("unload", approve=True, gate_id=gate, **req)["status"], 500)
            pending = self.call("load", **req)
            gate = pending["refs"][0]
            self.hub = Hub(self.src, self.state)
            self.assertEqual(self.call("load", approve=True, gate_id=gate, **req)["status"], 200)
            self.assertEqual(self.call("load", approve=True, gate_id=gate, **req)["status"], 500)
        self.assertTrue(list((self.hub.state / "_backup").iterdir()))
        self.assertIn("zero drift", self.call(op="status", **req)["summary"])
        self.assertFalse((self.home / ".codex").exists())

        # Unload closed-loop
        self.assertEqual(self.call("unload", teacher=False, **req)["status"], 500)
        un_prev = self.call("unload", **req)
        self.assertEqual(un_prev["status"], 400)
        un_gate = un_prev["refs"][0]
        self.assertEqual(self.call("unload", approve=True, gate_id=un_gate, **req)["status"], 200)
        self.assertEqual(self.call(op="status", **req)["status"], 500)
        self.assertEqual(self.call("unload", **req)["status"], 500)

    def test_nl_rejected(self):
        for teacher in (True, False):
            reply = self.call(mode="nl", teacher=teacher, text="把访谈整理成带引用的报告")
            self.assertEqual(reply["status"], 400)
            self.assertIn("InvalidArgument", reply["summary"])
            self.assertEqual(reply["refs"], [])
        self.assertFalse(list(self.state.glob("nl*")))
        self.assertFalse((self.state / "targets").exists())
        self.assertEqual(self.call(nl_id="obsolete")["status"], 500)

    def test_bad_inputs_and_downgrade(self):
        for req in [dict(name="../demo"), dict(name="demo1", cli="all"), dict(name="demo1", cli=[])]:
            self.assertEqual(self.call("load", **req)["status"], 500)
        self.assertEqual(self.call("load", False, name="demo1", cli="codex")["status"], 500)
        self.assertIn("read-only", self.call("load", False, name="demo1")["summary"])
        f = self.src / "source/demo1"
        f.chmod(0o600)
        f.write_text(f.read_text().replace("hello", "hallo"))
        f.chmod(0o400)
        self.assertEqual(self.call("load", name="demo1", cli="codex")["status"], 500)

    def test_stale_target_and_link(self):
        req = dict(name="demo2", cli="gemini")
        preview = self.call("load", **req)
        home = self.hub.state / "targets/gemini/demo2"
        home.mkdir(parents=True)
        (home / "mine").write_bytes(b"mine")
        self.assertEqual(self.call("load", approve=True, gate_id=preview["refs"][0], **req)["status"], 500)
        self.assertEqual((home / "mine").read_bytes(), b"mine")
        (self.hub.state / "targets/codex").symlink_to(self.home)
        self.assertEqual(self.call("load", cli="codex", name="demo3")["status"], 500)
        self.assertFalse((self.home / "demo3").exists())

    def test_export_generated_drift_and_verifier(self):
        out = self.call("load", False, name="demo3")
        path = Path(out["refs"][0])
        self.assertTrue(path.is_absolute() and path.read_text().endswith("hello"))
        self.assertEqual(path.stat().st_mode & 0o222, 0)

        # Valid workspace passes verify_hub.py
        res = self.verify()
        self.assertEqual(res.returncode, 0, res.stderr)

        # Empty workspace fails verify_hub.py
        empty = self.root / "empty-ws"
        empty.mkdir()
        self.assertNotEqual(subprocess.run([sys.executable, "-B", VERIFY, str(empty)], capture_output=True).returncode, 0)

        # Writable export fails both Hub and verify_hub.py
        path.chmod(0o600)
        self.assertEqual(self.call("load", False, name="demo3")["status"], 500)
        self.assertNotEqual(self.verify().returncode, 0)
        path.chmod(0o400)

        req = dict(name="demo3", cli="gemini")
        preview = self.call("load", **req)
        self.assertEqual(self.call("load", approve=True, gate_id=preview["refs"][0], **req)["status"], 200)
        file = self.hub.state / "targets/gemini/demo3/.gemini/agents/demo3.md"
        file.write_text("changed")
        self.assertEqual(self.call(op="status", **req)["status"], 500)


if __name__ == "__main__":
    unittest.main()
