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
              entrypoint: [python3, .genome/scripts/count.py]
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
TABLES = """| 原材料 | 落点(Layer/挂载/裁判/排除) | 包内路径 | 挂载对象 | 职责与依据 |
|---|---|---|---|---|
| count.py | 挂载 | mounts/scripts/count.py | 清点 | 统计条目 |

| 数据键 | 来源 | 去向 | 路径与格式 | 窄腰边界(只传什么/禁传什么) |
|---|---|---|---|---|
| source | 用户 | 清点 | inputs/source · JSON | 只传数组，不传凭据 |
| result | 清点 | 用户 | out/result.json · JSON | 只传计数，不传原文 |

| 步骤编号 | 形态(Script/Agent/Probe+适配/长跑保活) | 准入与门禁 | 独立裁判 | 退回与阻塞(300轮次/400) |
|---|---|---|---|---|
| 1 | Script | 输入为数组，无门禁 | 计数等于条目数 | 无回环，缺权限时 400 |
"""

PLAN = """# 清点条目
目标是给出准确的计数
输入为数组
产出为计数回执
## 1 [纯代码] 清点
1.1 [纯代码] 复用 count.py
## 2 [⏸ 门禁] 发布
流转 1 -> 2
默认推荐 先预演，复核后发布

""" + TABLES


SIMPLE = PLAN.replace("## 2 [⏸ 门禁] 发布\n流转 1 -> 2", "验收 数量和输入条数一致")


def put(path, text):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(text, encoding="utf-8")


USAGE = """count-items 用于将输入数组转化为可核验的条目数。

## 1. 直接使用
> 请清点数组中的条目。
## 2. 输入内容
| 输入 | 用途 |
|---|---|
| source | 必填 JSON 数组，可以为空数组 |
## 3. 执行流程
┌─────┐
│count│ → 计数
└─────┘
## 4. 最终产物
result 包含条目总数。
"""


def example(pkg):
    put(pkg / "USAGE.md", USAGE)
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
        return self.invoke(CLI, "build", self.pkg, "--out", self.archive, *extra, **kwargs)

    def pack_unchecked(self):
        self.archive.parent.mkdir(exist_ok=True)
        with tarfile.open(self.archive, "w:gz") as tf:
            for p in sorted(self.pkg.rglob("*")):
                if p.is_file():
                    tf.add(p, arcname=str(p.relative_to(self.pkg)))

    def mount_template(self, suffix):
        path = self.pkg / "genome.yaml"
        name = f"templates/result.{suffix}"
        put(path, path.read_text().replace("mounts: [", "mounts: [{from: mounts/" + name + ", to: .genome/" + name + "}, "))

    def test_golden_json(self):
        original = (self.pkg / "tests/smoke/pass/out/result.json").read_text()
        put(self.materials, json.dumps({"golden_outputs": {"result": original}}))
        put(self.pkg / "mounts/templates/result.json", '{"count":"<count>"}')
        self.pack_unchecked()
        self.invoke(sys.executable, CHECK, self.ws, reject="unmounted golden template")
        self.mount_template("json")
        put(self.pkg / "mounts/scripts/count.py", SCRIPT.replace('{"count": len(items)}',
            '{next(iter(json.loads(Path(".genome/templates/result.json").read_text()))): len(items)}'))
        self.build()
        self.invoke(sys.executable, CHECK, self.ws)
        # 仍能拦截普通错误计数，却放过缺键结果，必须在对拍时被拦住。
        put(self.pkg / "spec/verify_result.py", VERIFY.replace(
            "if type(result", "if result == {}: raise SystemExit(0)\nif type(result"))
        self.pack_unchecked()
        self.invoke(sys.executable, CHECK, self.ws, reject="failed fail")
        put(self.pkg / "spec/verify_result.py", "raise SystemExit(1)")
        self.pack_unchecked()
        self.invoke(sys.executable, CHECK, self.ws, reject="failed pass")

    def test_golden_markdown(self):
        original = "# Count\n## Total\n3\n"
        put(self.materials, json.dumps({"golden_outputs": {"result": original}}))
        put(self.pkg / "mounts/templates/result.md", "# Count\n## Total\n<count>\n")
        put(self.pkg / "genome.yaml", MANIFEST.replace("out/result.json, format: json", "out/result.md, format: markdown"))
        self.mount_template("md")
        put(self.pkg / "mounts/scripts/count.py",
            "from pathlib import Path\nPath('out/result.md').write_text(Path('.genome/templates/result.md').read_text().replace('<count>', '3'))\n")
        for case, text in [("pass", original), ("fail", "# Count\n## Total\n4\n")]:
            put(self.pkg / f"tests/smoke/{case}/out/result.md", text)
        checker = """#!/bin/sh
test -s "$1/out/result.md" && grep -qx '## Total' "$1/out/result.md" && grep -qx '# Count' "$1/out/result.md" && grep -qx 3 "$1/out/result.md"
"""
        put(self.pkg / "spec/verify_result.py", checker)
        self.build()
        self.invoke(sys.executable, CHECK, self.ws)
        put(self.pkg / "spec/verify_result.py", checker.replace("grep -qx '## Total' \"$1/out/result.md\" && ", ""))
        self.pack_unchecked()
        self.invoke(sys.executable, CHECK, self.ws, reject="failed fail")

    def test_golden_template_structure(self):
        import runpy
        cases = runpy.run_path(str(CHECK))["damaged_samples"]
        md = "# Count\n| Item | Qty |\n|---|---|\n| A | 3 |\n┌───┐\n│ 3 │\n└───┘\n"
        self.assertEqual(len(list(cases(md, "markdown", md.replace("3", "<count>")))), 6)
        with self.assertRaises(SystemExit):
            list(cases("# Count\nItem | Qty\n--- | ---\nA | 3\n", "markdown", "# Count\n"))
        for missing in ["| A | 3 |", "┌───┐"]:
            with self.assertRaises(SystemExit):
                list(cases(md, "markdown", md.replace(missing, "")))
        with self.assertRaises(SystemExit):
            list(cases('{"a":[{"x":1},{"y":2}]}', "json", '{"a":[{"x":0},{"z":0}]}'))

    def test_repeated_slots_and_markdown_escaping(self):
        import runpy
        cases = runpy.run_path(str(CHECK))["damaged_samples"]
        self.assertTrue(list(cases('[{"x":1},{"x":2}]', "json", '[{"x":"<x>"}]')))
        with self.assertRaises(SystemExit):
            list(cases('[{"x":1},{"y":2}]', "json", '[{"x":"<x>"}]'))
        header = "# 标题\n| 标签 | 值 |\n|---|---|\n"
        body = "| A\\|B | 3 |\n| - | - |\n| C ||\n"
        self.assertTrue(list(cases(header + body, "markdown", header + "| <标签> | <值> |\n")))
        with self.assertRaises(SystemExit):
            list(cases(header + body, "markdown", header.replace("标签", "列") + body))

    def test_distinct_sources_with_same_filename(self):
        put(self.materials, json.dumps({"deterministic_scripts": ["a/count.py", "b/count.py"],
            "embedded_script_contents": {"a/count.py": SCRIPT, "b/count.py": "old"}}))
        incomplete = SIMPLE.replace("| count.py |", "| a/count.py |")
        self.pack_unchecked()
        for dest, check in [("out/decision_brief.md", BRIEF), ("inputs/decision_brief", CHECK)]:
            put(self.ws / dest, incomplete)
            self.invoke(sys.executable, check, self.ws, reject="b/count.py")
            put(self.ws / dest, incomplete.replace("统计条目 |", "统计条目 |\n| b/count.py | 排除 | 无 | 无 | 旧版本 |"))
            self.invoke(sys.executable, check, self.ws)

    def test_only_separators(self):
        table = TABLES.strip().split("\n\n")[1]
        fake = "\n".join(table.splitlines()[:2] + ["|:---|:---|:---|:---|:---|"])
        put(self.ws / "out/decision_brief.md", PLAN.replace(table, fake))
        self.invoke(sys.executable, BRIEF, self.ws, reject="decision_brief")

    def test_agent_golden_templates(self):
        # 真正从 Agent frontmatter 生成 out_0、out_1，两个输出都需绑定到同一生产者。
        manifest = MANIFEST.split("              entrypoint:")[0].replace(
            "name: counter", "name: counter\n              ref: agents/counter.md").replace(
            '  io:', '  runtime: {backend: qoder, model: dfmodel}\n  io:').replace(
            'outputs: {result:', 'outputs: {report: {fromNode: count, key: report}, result:').replace(
            'requiredOutputs: [result]', 'requiredOutputs: [result, report]')
        put(self.pkg / "genome.yaml", manifest)
        put(self.pkg / "USAGE.md", USAGE + "\nreport 是清点表格。\n")
        put(self.pkg / "agents/counter.md", """---
name: counter
role: researcher
io:
  inputs: [inputs/source]
  outputs: [out/report.md, out/result.json]
---
按 .genome/templates/ 中的 report.md 和 result.json 填写清单。
""")
        self.mount_template("json")
        manifest = (self.pkg / "genome.yaml").read_text()
        put(self.pkg / "genome.yaml", manifest.replace("mounts: [", "mounts: [{from: mounts/templates/report.md, to: .genome/templates/report.md}, "))
        header = "# 清点\n| 项目 | 数量 |\n|---|---|\n"
        report = header + "| A | 2 |\n| B | 1 |\n"
        result = '{"items":[{"name":"A"},{"name":"B"}]}'
        put(self.materials, json.dumps({"golden_outputs": {"report": report, "result": result}}))
        put(self.pkg / "mounts/templates/report.md", header + "| <项目> | <数量> |\n")
        put(self.pkg / "mounts/templates/result.json", '{"items":[{"name":"<名称>"}]}')
        for case in ("pass", "fail"):
            out = self.pkg / "tests/smoke" / case / "out"
            put(out / "report.md", report if case=="pass" else "错误")
            put(out / "result.json", result if case=="pass" else '{"items":[]}')
        checker = """import json, sys
from pathlib import Path
out = Path(sys.argv[1]) / 'out'
try:
    rows = (out / 'report.md').read_text().splitlines()
    items = json.loads((out / 'result.json').read_text()).get('items', [])
except (OSError, ValueError):
    sys.exit(1)
valid = rows[:3] == ['# 清点', '| 项目 | 数量 |', '|---|---|'] and len(rows)>3 and all(r.startswith('|') for r in rows[3:])
sys.exit(0 if valid and items and all('name' in item for item in items) else 1)
"""
        put(self.pkg / "spec/verify_result.py", checker)
        summary = json.loads(self.invoke(CLI, "compile", self.pkg, "--json", "--data-dir", self.ws))
        self.assertEqual(summary["agents"][0]["kind"], "llm")
        self.assertEqual(summary["agents"][0]["outputs"][0]["key"], "out_0")
        self.build()
        # 记录实际子命令，防止每个反例都重新跑一次完整构建。
        calls = self.ws / "calls"
        wrapper = self.ws / "cli"
        put(wrapper, f'#!/bin/sh\necho "$1" >> "{calls}"\nexec "{CLI}" "$@"\n')
        wrapper.chmod(0o700)
        self.invoke(sys.executable, CHECK, self.ws, AGENTGENOME_BIN=str(wrapper))
        self.assertEqual(calls.read_text().splitlines(), ["compile", "build"])
        for weak in [checker.replace("and all('name' in item for item in items)", ""),
                     checker.replace("rows[:3] ==", "rows[:3] != [] or rows[:3] ==")]:
            put(self.pkg / "spec/verify_result.py", weak)
            self.pack_unchecked()
            self.invoke(sys.executable, CHECK, self.ws, reject="failed fail")
        put(self.pkg / "genome.yaml", manifest)
        self.pack_unchecked()
        self.invoke(sys.executable, CHECK, self.ws, reject="unmounted golden template")

    def test_shared_log_layer_and_probe_golden_outputs(self):
        self.pkg = self.ws / "work/log-review"
        put(self.pkg / "genome.yaml", """apiVersion: agentgenome.io/v1
kind: Genome
metadata: {name: log-review, version: 1.0.0}
spec:
  runtime: {backend: qoder, model: dfmodel, requireExactModel: true}
  layers: [{name: logs, version: "1"}]
  io:
    inputs: [log_index]
    outputs:
      report: {fromNode: review, key: report}
      plan: {fromNode: preview, key: plan}
  nodes:
    - id: review
      inputs: {log_index: {fromRunInput: log_index}}
      contract: {requiredOutputs: [report], verifier: spec/verify_report.sh}
      workers:
        - id: review
          goal: 解释日志保留策略
          quota: {maxDepth: 2}
          mounts:
            - {from: mounts/templates/report.md, to: .genome/templates/report.md}
            - {from: mounts/references/team/scope.md, to: .genome/references/team/scope.md}
          agents:
            - name: analyst
              index: "1"
              ref: agents/analyst.md
    - id: preview
      dependencies: [review]
      inputs:
        log_index: {fromRunInput: log_index}
        report: {fromNode: review, key: report}
      contract: {requiredOutputs: [plan], verifier: spec/verify_plan.py}
      workers:
        - id: scan
          goal: 按审阅后的规则生成预演清单
          quota: {maxDepth: 2}
          permissions: {allowedTools: [mention]}
          routing: {entryAgents: [runner], allowedMentions: {runner: [adapter]}}
          mounts:
            - {from: mounts/templates/plan.json, to: .genome/templates/plan.json}
            - {from: mounts/scripts/probe/runner.sh, to: .genome/scripts/probe/runner.sh}
          agents:
            - name: runner
              index: "2.1"
              primitives: [mention]
              entrypoint: [sh, .genome/scripts/probe/runner.sh]
              inputs:
                - {key: log_index, path: inputs/log_index, format: json}
                - {key: report, path: inputs/report, format: markdown}
              outputs: [{key: plan, path: out/plan.json, format: json}]
            - name: adapter
              index: "2.2"
              ref: agents/adapter.md
              outputs: [{key: plan, path: out/plan.json, format: json}]
""")
        put(self.pkg / "USAGE.md", """log-review 用于将日志索引转化为保留策略和预演清单。
## 1. 直接使用
> 审阅日志并预演归档。
## 2. 输入内容
| 输入 | 用途 |
|---|---|
| log_index | 必填日志索引，可为空数组 |
## 3. 执行流程
┌──────┐   ┌───────┐
│review│ → │preview│
└──────┘   └───────┘
## 4. 最终产物
report 为策略说明，plan 为候选文件和字节数。删除需另行授权。
""")
        put(self.pkg / "agents/analyst.md", """---
name: analyst
role: researcher
host_tools: [Read, Write]
write_paths: [out/report.md]
io:
  inputs: [inputs/log_index]
  outputs: [out/report.md]
---
读 .genome/references/team/scope.md 和 .genome/layers/logs/scripts/scan.py 的筛选规则，
按 .genome/templates/report.md 解释须保留的失败构建。
""")
        put(self.pkg / "agents/adapter.md", """---
name: adapter
role: researcher
host_tools: [Read, Write]
write_paths: [out/plan.json]
io:
  inputs: [inputs/log_index, inputs/report]
  outputs: [out/plan.json]
---
环境不匹配时，按 .genome/layers/logs/scripts/scan.py 的规则填 .genome/templates/plan.json。
""")
        assets = {
            "layers/logs/scripts/scan.py": """import json
from pathlib import Path
from rules.archive import eligible
logs = json.loads(Path('inputs/log_index').read_text())
selected = [item for item in logs if eligible(item)]
plan = dict(candidates=sorted(item['name'] for item in selected), bytes=sum(item['bytes'] for item in selected))
Path('out/plan.json').write_text(json.dumps(plan))
""",
            "layers/logs/scripts/rules/archive.py": """from pathlib import Path
days = int(Path('.genome/layers/logs/references/policy/days').read_text())
def eligible(item):
    return item['age_days'] > days and item['name'].endswith('.gz') and not item['last_failed_build']
""",
            "layers/logs/references/policy/days": "14",
            "mounts/references/team/scope.md": "保留最近失败构建，仅预演。",
            "mounts/scripts/probe/runner.sh": """set -eu
command -v python3 >/dev/null
grep -qx '保留 build-03.gz' inputs/report
exec python3 -B .genome/layers/logs/scripts/scan.py
""",
        }
        for path, content in assets.items():
            put(self.pkg / path, content)
        report = "# 归档策略\n保留 build-03.gz\n"
        plan = '{"candidates":["build-01.gz"],"bytes":1024}'
        put(self.pkg / "mounts/templates/report.md", "# 归档策略\n保留 <失败构建>\n")
        put(self.pkg / "mounts/templates/plan.json", '{"candidates":["<日志>"],"bytes":"<大小>"}')
        put(self.materials, json.dumps({
            "deterministic_scripts": ["scan.py", "archive.py", "runner.sh"],
            "embedded_script_contents": {Path(k).name: v for k, v in assets.items()},
            "golden_outputs": {"report": report, "plan": plan},
        }))
        brief = """# 日志归档预演
## 1 [Agent] 审阅索引，按黄金 Markdown 标题说明需保留的失败构建
## 2 [纯代码 + Agent] 探测环境并按黄金 JSON 结构列出候选和字节数
2.1 [纯代码] 环境匹配时执行原脚本
2.2 [Agent] 需要适配时按相同规则出清单
流转 1 -> 2
默认推荐 仅预演，禁止删除。

| 原材料 | 落点(Layer/挂载/裁判/排除) | 包内路径 | 挂载对象 | 职责与依据 |
|---|---|---|---|---|
| scan.py | Layer | layers/logs/scripts/scan.py | 审阅和预演 | 汇总清单 |
| archive.py | Layer | layers/logs/scripts/rules/archive.py | 审阅和预演 | 判断资格 |
| days | Layer | layers/logs/references/policy/days | 审阅和预演 | 保留天数 |
| scope.md | 挂载 | mounts/references/team/scope.md | 审阅 | 只读边界 |
| runner.sh | 挂载 | mounts/scripts/probe/runner.sh | 预演 | 环境探测 |

| 数据键 | 来源 | 去向 | 路径与格式 | 窄腰边界(只传什么/禁传什么) |
|---|---|---|---|---|
| log_index | 用户 | 审阅和预演 | inputs/log_index JSON | 仅元数据 |
| report | 审阅 | 预演和用户 | out/report.md Markdown | 仅策略说明 |
| plan | 预演 | 用户 | out/plan.json JSON | 仅文件名和字节数 |

| 步骤编号 | 形态(Script/Agent/Probe+适配/长跑保活) | 准入与门禁 | 独立裁判 | 退回与阻塞(300轮次/400) |
|---|---|---|---|---|
| 1 | Agent | 索引可读 | 核对标题和保留项 | 缺索引时阻塞 |
| 2 | Probe+适配 | 审阅完成 | 核对清单与总量 | 无权限时阻塞 |
"""
        put(self.ws / "out/decision_brief.md", brief)
        self.invoke(sys.executable, BRIEF, self.ws)
        put(self.ws / "inputs/decision_brief", brief)
        data = json.loads((ROOT / "tests/sample-requirement/existing_materials.json").read_text())
        for case in ("pass", "fail"):
            root = self.pkg / "tests/smoke" / case
            put(root / "inputs/log_index", json.dumps(data["sample_inputs"]["log_index"]))
            put(root / "inputs/report", report)
            put(root / "out/report.md", report if case == "pass" else "# 归档策略\n保留 build-01.gz\n")
            put(root / "out/plan.json", plan if case == "pass" else '{"candidates":["build-01.gz"],"bytes":0}')
        put(self.pkg / "spec/verify_report.sh", """#!/bin/sh
grep -qx '# 归档策略' "$1/out/report.md" && grep -qx '保留 build-03.gz' "$1/out/report.md"
""")
        put(self.pkg / "spec/verify_plan.py", """import json, sys
from pathlib import Path
root = Path(sys.argv[1])
try:
    logs = json.loads((root / 'inputs/log_index').read_text())
    plan = json.loads((root / 'out/plan.json').read_text())
except (OSError, ValueError):
    sys.exit(1)
sizes = {x['name']: x['bytes'] for x in logs
         if not x['last_failed_build'] and x['age_days'] > 14 and x['name'].endswith('.gz')}
sys.exit(0 if plan == {'candidates': sorted(sizes), 'bytes': sum(sizes.values())} else 1)
""")
        self.build()
        self.invoke(sys.executable, CHECK, self.ws)
        summary = json.loads(self.invoke(CLI, "compile", self.pkg, "--json", "--data-dir", self.ws))
        agents = {a["name"]: a for a in summary["agents"]}
        self.assertEqual({k: a["kind"] for k, a in agents.items()},
                         {"analyst": "llm", "runner": "script", "adapter": "llm"})
        self.assertEqual(agents["analyst"]["outputs"][0]["key"], "out_0")
        self.assertEqual(agents["runner"]["outputs"], agents["adapter"]["outputs"])
        for name, agent in agents.items():
            mounted = {m["path"]: m["layer"] for m in agent["scripts"]}
            self.assertEqual(mounted, {
                ".genome/" + path.removeprefix("mounts/"): "logs" if path.startswith("layers/") else None
                for path in assets if path.startswith("layers/") or
                path.startswith("mounts/references/" if name == "analyst" else "mounts/scripts/")
            })
        put(self.pkg / "layers/logs/references/policy/days", "13")
        self.build(reject="G3")

    def test_log_layer(self):
        data = json.loads((ROOT / "tests/sample-requirement/existing_materials.json").read_text())
        script = data["embedded_script_contents"]["scripts/scan_stale_logs.py"]
        data["deterministic_scripts"] = ["./scripts/scan_stale_logs.py"]
        data["embedded_script_contents"] = {"./scripts/scan_stale_logs.py": script}
        put(self.materials, json.dumps(data))
        self.pkg = self.ws / "work/log-preview"
        layer = self.pkg / "layers/logs"
        put(layer / "layer.json", '{"description":"只读预演","entry":"INDEX.md"}')
        put(layer / "INDEX.md", "扫描日志索引，仅读取输入数据。")
        put(layer / "scripts/scan_stale_logs.py", script)
        put(layer / "references/rules.md", "仅归档超过 14 天的压缩日志，排除最近一次失败构建。")
        put(self.pkg / "genome.yaml", """apiVersion: agentgenome.io/v1
kind: Genome
metadata: {name: log-preview, version: 1.0.0}
spec:
  layers: [{name: logs, version: "1"}]
  io:
    inputs: [log_index]
    outputs: {plan: {fromNode: preview, key: plan}}
  nodes:
    - id: preview
      inputs: {log_index: {fromRunInput: log_index}}
      contract: {requiredOutputs: [plan], verifier: spec/verify_plan.py}
      workers:
        - id: scan
          goal: 仅从索引生成归档预演清单
          quota: {maxDepth: 2}
          agents:
            - name: scanner
              index: "1"
              entrypoint: [python3, .genome/layers/logs/scripts/scan_stale_logs.py]
              inputs: [{key: log_index, path: inputs/log_index, format: json}]
              outputs: [{key: plan, path: out/plan.json, format: json}]
""")
        put(self.pkg / "USAGE.md", """log-preview 用于将日志索引转化为归档预演清单。
## 1. 直接使用
> 请列出可归档的日志及预计释放的字节数。
## 2. 输入内容
| 输入 | 用途 |
|---|---|
| log_index | 必填日志索引数组，可为空数组 |
## 3. 执行流程
┌───────┐
│preview│ → 只读预演
└───────┘
## 4. 最终产物
plan 包含候选文件名和字节数。删除须另行授权。
""")
        brief = (ROOT / "agents/clarifier.md").read_text().split("```markdown\n")[1].split("```")[0]
        put(self.ws / "inputs/decision_brief", brief)
        put(self.ws / "out/decision_brief.md", brief)
        self.invoke(sys.executable, BRIEF, self.ws)
        for case in ("pass", "fail"):
            root = self.pkg / "tests/smoke" / case
            put(root / "inputs/log_index", json.dumps(data["sample_inputs"]["log_index"]))
            put(root / "out/plan.json", json.dumps({"candidates":["build-01.gz"],"bytes":1024 if case=="pass" else 0}))
        put(self.pkg / "spec/verify_plan.py", """import json, sys
from pathlib import Path
root = Path(sys.argv[1])
try:
    logs = json.loads((root / 'inputs/log_index').read_text())
    plan = json.loads((root / 'out/plan.json').read_text())
except (ValueError, OSError):
    sys.exit(1)
names = []
total = 0
for record in logs:
    if record['last_failed_build'] or record['age_days'] <= 14 or not record['name'].endswith('.gz'):
        continue
    names.append(record['name'])
    total += record['bytes']
sys.exit(0 if plan == {'candidates': sorted(names), 'bytes': total} else 1)
""")
        self.build()
        self.invoke(sys.executable, CHECK, self.ws)
        manifest = (self.pkg / "genome.yaml").read_text()
        fake = manifest.replace('  layers: [{name: logs, version: "1"}]\n', '').replace(
            '          agents:', '          mounts: [{from: layers/logs/scripts/scan_stale_logs.py, to: .genome/layers/logs/scripts/scan_stale_logs.py}]\n          agents:')
        put(self.pkg / "genome.yaml", fake)
        self.pack_unchecked()
        self.invoke(sys.executable, CHECK, self.ws, reject="scan_stale_logs.py")
        put(self.pkg / "genome.yaml", manifest)
        put(layer / "scripts/scan_stale_logs.py", script.replace("> 14", ">= 14"))
        self.build(reject="G3")
        put(layer / "scripts/scan_stale_logs.py", script + "# altered\n")
        self.pack_unchecked()
        self.invoke(sys.executable, CHECK, self.ws, reject="differs")

    def test_empty_tables_and_unaccounted_material(self):
        dest = self.ws / "out/decision_brief.md"
        for table in TABLES.strip().split("\n\n"):
            put(dest, PLAN.replace(table, "\n".join(table.splitlines()[:2])))
            self.invoke(sys.executable, BRIEF, self.ws, reject="decision_brief")
        put(dest, PLAN.replace("| count.py | 挂载 | mounts/scripts/count.py | 清点 | 统计条目 |", "| | | | | |"))
        self.invoke(sys.executable, BRIEF, self.ws, reject="decision_brief")
        put(dest, PLAN.replace("| 1 | Script", "| 99 | Script"))
        self.invoke(sys.executable, BRIEF, self.ws, reject="decision_brief")
        put(dest, PLAN.replace("| count.py |", "| unrelated.py |"))
        self.invoke(sys.executable, BRIEF, self.ws, reject="count.py")

    def test_approved_exclusion_and_verifier(self):
        put(self.materials, json.dumps({"deterministic_scripts":["count.py","verify_result.py","omit.py"],
                                        "embedded_script_contents":{"verify_result.py":VERIFY}}))
        brief = SIMPLE.replace("统计条目 |","统计条目 |\n| verify_result.py | 裁判 | spec/verify_result.py | 清点 | 复核计数 |\n| omit.py | 排除 | 无 | 无 | 仅适用旧系统 |")
        put(self.ws / "out/decision_brief.md", brief)
        put(self.ws / "inputs/decision_brief", brief)
        self.invoke(sys.executable, BRIEF, self.ws)
        self.build()
        self.invoke(sys.executable, CHECK, self.ws)
        put(self.ws / "inputs/decision_brief", brief.replace("仅适用旧系统",""))
        self.invoke(sys.executable, CHECK, self.ws, reject="omit.py")

    def test_builtin_summary(self):
        out = self.invoke(CLI, "compile", "--json", ROOT, "--data-dir", self.ws)
        doc = json.loads(out)
        self.assertEqual(doc["version"], "0.9.0")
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
        brief = SIMPLE.replace("统计条目 |", "统计条目 |\n| orphan.py | 挂载 | mounts/scripts/orphan.py | 清点 | 辅助核验 |")
        put(self.ws / "inputs/decision_brief", brief)
        put(self.pkg / "mounts/scripts/orphan.py", "print(1)")
        self.pack_unchecked()
        self.invoke(sys.executable, CHECK, self.ws, reject="orphan.py must be")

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
        self.build()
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
        put(self.pkg / "USAGE.md", USAGE.replace("│count│ → 计数","│count│ → ◇ 审批 → 计数\n审批前，你可以看到：\n- 数组大小"))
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
        put(self.pkg / "mounts/scripts/receipt.py", SCRIPT.replace("result.json", "receipt.json"))
        put(self.pkg / "genome.yaml", MANIFEST + extra.replace("count.py","receipt.py"))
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

    def test_brief_requires_all_three_tables(self):
        dest = self.ws / "out/decision_brief.md"
        put(dest, PLAN.replace("|\n", "|  \n"))
        self.invoke(sys.executable, BRIEF, self.ws)
        for table in TABLES.strip().split("\n\n"):
            header = table.splitlines()[0]
            with self.subTest(header=header):
                put(dest, PLAN.replace(header, ""))
                self.invoke(sys.executable, BRIEF, self.ws, reject="decision_brief")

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
