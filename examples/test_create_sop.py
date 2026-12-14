"""Exercise the built-in SOP and the runnable, model-free example in its recipe."""
import io
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tarfile
import tempfile
import unittest

ROOT = Path(__file__).resolve().parent / "create-sop"
SMOKE = ROOT / "mounts/scripts/smoke_package.py"
CHECK = ROOT / "spec/verify_package.py"
BRIEF = ROOT / "spec/verify_brief.py"
CLI = os.environ.get("AGENTGENOME_BIN") or shutil.which("agentgenome")

MANIFEST = """apiVersion: agentgenome.io/v1
kind: Genome
metadata: {name: count-items, version: 1.0.0}
spec:
  io:
    inputs: [source]
    outputs: {result: {fromNode: count, key: result}}
  nodes:
    - id: count
      inputs: {source: {fromRunInput: source}}
      contract: {requiredOutputs: [result], verifier: "spec/verify_result.py"}
      workers:
        - id: execute
          goal: Count the items in the array
          quota: {maxDepth: 2}
          mounts: [{from: mounts/scripts/count.py, to: .genome/scripts/count.py}]
          agents:
            - name: counter
              index: "1"
              entry: {kind: script, command: [python3, .genome/scripts/count.py]}
              inputs: [{key: source, path: inputs/source, format: json}]
              outputs: [{key: result, path: out/result.json, format: json}]
"""
SCRIPT = '''import json
from pathlib import Path

items = json.loads(Path("inputs/source").read_text())
if not isinstance(items, list):
    raise SystemExit("Expected a JSON array")
Path("out").mkdir(exist_ok=True)
Path("out/result.json").write_text(json.dumps({"count": len(items)}))
'''
VERIFY = '''import json
import sys
from pathlib import Path

ws = Path(sys.argv[1])
try:
    items = json.loads((ws / "inputs/source").read_text())
    result = json.loads((ws / "out/result.json").read_text())
except (OSError, ValueError):
    raise SystemExit("Missing or invalid JSON")
if not isinstance(items, list) or not isinstance(result, dict):
    raise SystemExit("Expected an array and a result object")
if type(result.get("count")) is not int or result["count"] != len(items):
    raise SystemExit("Incorrect item count")
'''
PLAN = """# 清点条目
目标是给出准确的计数
输入为数组
产出为计数回执
## 1 [纯代码] 清点
1.1 [纯代码] 复用 count.py
## 2 [⏸ 门禁] 发布
流转 1 -> 2
默认推荐 先预演，复核后发布
"""


SIMPLE = PLAN.replace("## 2 [⏸ 门禁] 发布\n流转 1 -> 2", "验收 数量和输入条数一致")


def put(path, text):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(text, encoding="utf-8")


def example(pkg):
    put(pkg / "genome.yaml", MANIFEST)
    put(pkg / "mounts/scripts/count.py", SCRIPT)
    put(pkg / "spec/verify_result.py", VERIFY)
    for case, count in (("pass", 3), ("fail", 2)):
        root = pkg / "tests/smoke" / case
        put(root / "inputs/source", "[1, 2, 3]")
        put(root / "out/result.json", json.dumps({"count": count}))


class CreateSop(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.ws = Path(temp.name)
        self.pkg = self.ws / "work/count-items"
        self.archive = self.ws / "out/package_archive.tar.gz"
        self.materials = self.ws / "inputs/existing_materials"
        self.env = dict(PATH=os.defpath, HOME=str(self.ws), AGENTGENOME_BIN=str(CLI))
        example(self.pkg)
        put(self.ws / "inputs/decision_brief", SIMPLE)
        put(self.materials, '{"deterministic_scripts":["count.py"]}')

    def invoke(self, *args, reject=None, **env):
        r = subprocess.run(args, text=True, capture_output=True, cwd=self.ws,
                           env={**self.env, **env}, timeout=45)
        if reject is None:
            self.assertEqual(r.returncode, 0, r.stderr)
        else:
            self.assertNotEqual(r.returncode, 0, r.stdout)
            self.assertIn(reject, r.stderr)
        return r.stdout

    def build(self, *extra, **kwargs):
        return self.invoke(sys.executable, SMOKE, self.pkg, self.archive, *extra, **kwargs)

    def pack_unchecked(self):
        self.archive.parent.mkdir(exist_ok=True)
        with tarfile.open(self.archive, "w:gz") as tf:
            for p in sorted(self.pkg.rglob("*")):
                if p.is_file():
                    tf.add(p, arcname=str(p.relative_to(self.pkg)))

    def test_builtin_summary(self):
        out = self.invoke(CLI, "compile", "--json", ROOT, "--data-dir", self.ws)
        doc = json.loads(out)
        self.assertEqual(doc["version"], "0.8.0")
        self.assertEqual([(n["id"], n["gate"]) for n in doc["nodes"]],
                         [("clarify", False), ("build_package", True)])
        self.assertEqual([a["kind"] for a in doc["agents"]], ["llm", "llm"])
        self.assertNotIn("instructions", out)
        self.assertIn("compiled `create-sop`", self.invoke(CLI, "compile", ROOT, "--data-dir", self.ws))

    def test_native_script_package(self):
        self.build()
        self.invoke(sys.executable, CHECK, self.ws)
        with tarfile.open(self.archive) as tf:
            self.assertIn("tests/smoke/pass/out/result.json", tf.getnames())
            self.assertIn("genome.yaml", tf.getnames())
        self.assertIn("backend=script", self.invoke(CLI, "compile", self.pkg, "--data-dir", self.ws))

    def test_missing_compiler(self):
        self.build(reject="compiler", AGENTGENOME_BIN="")
        self.pack_unchecked()
        self.invoke(sys.executable, CHECK, self.ws, reject="compiler", AGENTGENOME_BIN="")

    def test_every_verifier_rejects_negative(self):
        extra = MANIFEST[MANIFEST.index("    - id: count"):].replace("id: count", "id: check")
        extra = extra.replace("verify_result", "verify_other").replace("counter", "other")
        put(self.pkg / "genome.yaml", MANIFEST + extra)
        put(self.pkg / "spec/verify_other.py", VERIFY.replace('!= len(items)', '> len(items)'))
        self.build(reject="verify_other.py")
        self.pack_unchecked()
        self.invoke(sys.executable, CHECK, self.ws, reject="verify_other.py")

    def test_embedded_samples_rechecked(self):
        put(self.pkg / "tests/smoke/pass/out/result.json", '{"count": false}')
        self.pack_unchecked()
        self.invoke(sys.executable, CHECK, self.ws, reject="pass")
        put(self.pkg / "spec/verify_result.py", "raise SystemExit(1)")
        self.pack_unchecked()
        self.invoke(sys.executable, CHECK, self.ws, reject="pass")

    def test_stub_must_fail_even_with_inputs(self):
        put(self.pkg / "spec/verify_result.py", VERIFY.replace("try:", """if (ws / "out" / "result.json").is_file() and not (ws / "out" / "result.json").stat().st_size:
    raise SystemExit(0)
try:"""))
        self.pack_unchecked()
        self.invoke(sys.executable, CHECK, self.ws, reject="zero")

    def test_all_reused_scripts_bound(self):
        put(self.materials, '{"deterministic_scripts":["count.py", "orphan.py"]}')
        put(self.pkg / "mounts/scripts/orphan.py", "print(1)")
        self.pack_unchecked()
        self.invoke(sys.executable, CHECK, self.ws, reject="orphan.py")

    def test_invalid_archive(self):
        self.archive.parent.mkdir()
        for name in ["../escape", "/outside", "genome.yaml"]:
            with tarfile.open(self.archive, "w:gz") as tf:
                for member in ["genome.yaml", name]:
                    tf.addfile(tarfile.TarInfo(member), io.BytesIO())
            self.invoke(sys.executable, CHECK, self.ws, reject="archive")

    def test_external_samples_remain_private(self):
        passing = self.ws / "external"
        shutil.copytree(self.pkg / "tests/smoke/pass", passing)
        put(passing / "private", "personal data")
        self.build("--pass-dir", passing, "--fail-dir", self.pkg / "tests/smoke/fail")
        with tarfile.open(self.archive) as tf:
            self.assertFalse(any("private" in n for n in tf.getnames()))

    def test_example_matches_recipe(self):
        recipe = (ROOT / "mounts/reference/minimal-recipe.md").read_text()
        for source in [MANIFEST, SCRIPT, VERIFY]:
            self.assertIn(source, recipe)

    def test_supplied_source_is_preserved(self):
        put(self.materials, json.dumps({"deterministic_scripts": ["count.py"],
                                       "embedded_script_contents": {"count.py": SCRIPT}}))
        self.build()
        self.invoke(sys.executable, CHECK, self.ws)
        put(self.pkg / "mounts/scripts/count.py", SCRIPT + "# changed\n")
        self.pack_unchecked()
        self.invoke(sys.executable, CHECK, self.ws, reject="differs")

    def test_supplied_log_example(self):
        data = json.loads((ROOT / "tests/sample-requirement/existing_materials.json").read_text())
        script = self.ws / "scan_stale_logs.py"
        put(script, data["embedded_script_contents"][data["deterministic_scripts"][0]])
        put(self.ws / "inputs/log_index", json.dumps(data["sample_inputs"]["log_index"]))
        self.invoke(sys.executable, "-I", "-B", script)
        self.assertEqual(json.loads((self.ws / "out/plan.json").read_text()),
                         {"candidates": ["build-01.gz"], "bytes": 1024})

    def test_symlink_and_hidden_mount(self):
        (self.pkg / "link").symlink_to(self.pkg / "genome.yaml")
        self.build(reject="unsupported")
        self.assertFalse(self.archive.exists())

    def test_summary_matches_bound_command(self):
        doc = json.loads(self.invoke(CLI, "compile", self.pkg, "--json", "--data-dir", self.ws))
        agent, = doc["agents"]
        self.assertEqual((agent["kind"], agent["index"]), ("script", "1"))
        self.assertEqual(agent["scripts"][0]["path"], ".genome/scripts/count.py")
        self.assertEqual(agent["outputs"][0]["path"], "out/result.json")
        self.assertEqual(doc["nodes"][0]["verifier"], "spec/verify_result.py")

    def test_broken_verifiers_do_not_count_as_rejections(self):
        put(self.pkg / "spec/verify_result.py", VERIFY.replace('raise SystemExit("Incorrect item count")',
                                                             'raise ValueError("broken")'))
        self.build(reject="Traceback")
        self.pack_unchecked()
        self.invoke(sys.executable, CHECK, self.ws, reject="Traceback")

    def test_gate_matches_approved_index(self):
        plan = self.ws / "inputs/decision_brief"
        put(plan, PLAN)
        self.pack_unchecked()
        self.invoke(sys.executable, CHECK, self.ws, reject="gate")
        put(self.pkg / "genome.yaml", MANIFEST.replace("    - id: count", "    - id: count\n      startGate: Review"))
        self.pack_unchecked()
        self.invoke(sys.executable, CHECK, self.ws, reject="gate")
        put(plan, SIMPLE.replace("[纯代码] 清点", "[纯代码 + ⏸ 门禁] 清点"))
        self.invoke(sys.executable, CHECK, self.ws)
        put(plan, SIMPLE.replace("[纯代码] 清点", "[纯代码 + ⏸ 门禁] 清点").replace("## 1 ", "- **`1`** "))
        self.invoke(sys.executable, CHECK, self.ws)

    def test_declared_outputs_must_be_present(self):
        put(self.pkg / "genome.yaml", MANIFEST.replace("out/result.json", "out/count.json"))
        self.build(reject="out/count.json")
        self.pack_unchecked()
        self.invoke(sys.executable, CHECK, self.ws, reject="out/count.json")

    def test_bad_sample_preserves_inputs(self):
        put(self.pkg / "spec/verify_result.py", VERIFY.replace("!= len(items)", "> len(items)"))
        source = self.pkg / "tests/smoke/fail/inputs/source"
        source.rename(self.ws / "outside")
        for contents in (None, "[]"):
            if contents:
                put(source, contents)
            self.build(reject="inputs/source")
            self.pack_unchecked()
            self.invoke(sys.executable, CHECK, self.ws, reject="inputs/source")

    def test_reject_empty_negative_and_malformed_positive(self):
        put(self.pkg / "tests/smoke/fail/out/result.json", "")
        self.build(reject="out/result.json")
        put(self.pkg / "tests/smoke/pass/out/result.json", "not JSON")
        self.pack_unchecked()
        self.invoke(sys.executable, CHECK, self.ws, reject="out/result.json")

    def test_quantities_are_not_indices(self):
        dest = self.ws / "out/decision_brief.md"
        put(dest, PLAN + "- 14 天以内的日志全部保留\n- 3 个样本\n")
        self.invoke(sys.executable, BRIEF, self.ws)

    def test_negative_sample_is_well_formed(self):
        put(self.pkg / "spec/verify_result.py", VERIFY.replace("!= len(items)", "> len(items)"))
        put(self.pkg / "tests/smoke/fail/out/result.json", "not JSON")
        self.build(reject="invalid JSON")
        self.pack_unchecked()
        self.invoke(sys.executable, CHECK, self.ws, reject="invalid JSON")

    def test_verifier_cannot_read_another_nodes_output(self):
        extra = MANIFEST[MANIFEST.index("    - id: count"):].replace("id: count", "id: audit")
        extra = extra.replace("verify_result", "verify_other").replace("counter", "audit")
        extra = extra.replace("result", "receipt").replace('index: "1"', 'index: "2"')
        put(self.pkg / "genome.yaml", MANIFEST + extra)
        other = self.pkg / "spec/verify_other.py"
        put(other, VERIFY)
        for case in ("pass", "fail"):
            out = self.pkg / "tests/smoke" / case / "out"
            shutil.copyfile(out / "result.json", out / "receipt.json")
        self.build(reject="verify_other.py")
        self.pack_unchecked()
        self.invoke(sys.executable, CHECK, self.ws, reject="verify_other.py")
        put(other, VERIFY.replace("result.json", "receipt.json"))
        self.build()
        self.invoke(sys.executable, CHECK, self.ws)

    def test_node_specific_samples(self):
        for case in ("pass", "fail"):
            root = self.pkg / "tests/smoke" / case
            (root / "count").mkdir()
            for name in ["inputs", "out"]:
                (root / name).rename(root / "count" / name)
        self.build()
        self.invoke(sys.executable, CHECK, self.ws)

    def test_index(self):
        dest = self.ws / "out/decision_brief.md"
        for plan in [PLAN, PLAN.replace("->", "→"), PLAN.replace("## 2", "- **`2`**")]:
            put(dest, plan)
            self.invoke(sys.executable, BRIEF, self.ws)
        for old, new in [("[⏸ 门禁]", ""), ("1.1 ", "4.1 "), ("## 2", "## 1"),
                         ("1 -> 2", "1 -> 4"), ("1 -> 2", "未定"), ("count.py", "abc")]:
            put(dest, PLAN.replace(old, new))
            self.invoke(sys.executable, BRIEF, self.ws, reject="decision_brief")


if __name__ == "__main__":
    unittest.main()
