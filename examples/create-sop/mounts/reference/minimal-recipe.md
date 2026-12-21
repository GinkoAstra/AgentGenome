# `agentgenome.io/v1` Index 标签映射与三种原生结构极简配方卡

## Index 标签 → AgentGenome 落点速查表
| 蓝图元素 / 标签 | 成包精确落点 | 关键约束 |
| :--- | :--- | :--- |
| **顶层 `1 / 2 / 3` + 流转边** | `genome.yaml` 的 `spec.nodes` 与 `dependencies` / `inputs.fromNode` | 单步闭环不硬拆；互不依赖分支画并行汇聚 DAG |
| **`[纯代码]`** | `mounts/scripts/*.py` → 原生 `entrypoint: [...]` 调用 `.genome/scripts/*` | 固定协议/校验/统计归脚本（0 Token），优先复用现成脚本 |
| **`[Agent]`** | `agents/<role>.md`（正文 ≤ 45 行正面配方） | 只负责语义理解、查重裁决或统筹收敛，不替脚本手算 |
| **`[⏸ 门禁]`** | 对应高危写入/发布节点的 `startGate: "..."` | 前置节点先产出只读预演/方案供人工核对后再放行 |
| **`[留白]`** | 运行期动态拆解开 `allowExpand: true`；下轮独立子包写 `NEXT_LOOPS.md` | 创建期只定目标与输入/输出契约，绝不写死底层微步骤 |

---

## 从批准的静态表装配公用 Layer

单用脚本沿用下方 mounts 示例。多个执行者共享的只读工具放在 layers/<name>/，例如 logs。
- layer.json 写入口摘要和用途，例如 {"description":"日志归档预演","entry":"先读 INDEX.md"}。
- INDEX.md 说明脚本入口、输入、输出及只读限制。scripts/ 保存原脚本，references/ 保存规则与参考资料。
- 在 genome.yaml 的 spec 下声明 `layers: [{name: logs, version: "1"}]`。全包共享时使用该声明，仅个别容器需要时在对应 agent 上声明 layers。
- 入口使用 `entrypoint: [python3, .genome/layers/logs/scripts/scan_stale_logs.py]`。索引和结果仍经 inputs/log_index、out/plan.json 传递。
- 表中裁判落到 spec/verify_* 并由对应节点绑定。仅排除有依据且经用户批准的材料，不擅自改写或丢弃源脚本。

## 结构 A · 可执行的纯脚本单步示例

单一确定性步骤直接使用 Script。以下三个文件、根目录 USAGE.md 与四份样本能独立成包，无需额外提示词或模型。调整任务时同步替换文件名、输入输出与验收逻辑。

**genome.yaml**

```yaml
apiVersion: agentgenome.io/v1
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
```

**mounts/scripts/count.py**

```python
import json
from pathlib import Path

items = json.loads(Path("inputs/source").read_text())
if not isinstance(items, list):
    raise SystemExit("Expected a JSON array")
Path("out").mkdir(exist_ok=True)
Path("out/result.json").write_text(json.dumps({"count": len(items)}))
```

**spec/verify_result.py**

```python
import json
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
```

在 `tests/smoke/pass/` 和 `tests/smoke/fail/` 下分别写入 `inputs/source`，内容均为 `[1, 2, 3]`。各自的 `out/result.json` 分别写入 `{"count":3}` 与 `{"count":2}`。反例与正例格式相同，只改计数。校验器在包外执行，工作区路径由第一个参数提供。每个节点只取得自身声明的输入输出文件。若多步使用同名文件，在 `tests/smoke/pass/<节点名>/` 和 `tests/smoke/fail/<节点名>/` 分别提供完整工作区。

- 运行时从工作区读取 `inputs/<key>`，输出路径与声明一致。格式可选 `json`、`csv`、`markdown`、`binary`。纯脚本入口不配置模型或 `ref`，省去手动合并。
- 若下一步需要修改外部状态，保留只读预演，另建下游节点。用 `dependencies: [count]` 和 `inputs: {preview: {fromNode: count, key: result}}` 传入预演结果，并在下游设置 `startGate` 说明待确认的数据与影响。
- 需按状态分支时再用 `spec.edges`。示意边 `{from: [inspect], to: [repair], when: 300, maxRounds: 2}` 限定修订次数。为正常交付保留成功路径，输入引用与依赖方向保持一致。
- 遇到重复能力先查已安装的层或子 SOP。调用指定子包时同时核对 Worker 与 Agent 的 `invoke_sop:<包名>` 授权。常驻服务和持久卷按需声明。

下列 B、C 为局部片段。按 A 的规则补齐每个节点的输出、校验器和合成样本。

## 结构 B：多要素并行汇聚图（`DAG Fan-out → Fan-in`）

适用：目标由多个互不依赖的要素并行产出，最后由下游节点汇总验收。多个上游节点均设 `dependencies: []`（并行调度），下游汇聚节点声明 `dependencies: [branch_a, branch_b]` 并用 `fromNode` 绑定各分支输出：

```yaml
nodes:
  - id: branch_a
    alias: "并行要素 A"
    dependencies: []
    # ... 独立 worker 与 verifier ...
  - id: branch_b
    alias: "并行要素 B"
    dependencies: []
    # ... 独立 worker 与 verifier ...
  - id: synthesize
    alias: "汇聚与终局交付"
    dependencies: [branch_a, branch_b]
    inputs:
      part_a: { fromNode: branch_a, key: artifact_a }
      part_b: { fromNode: branch_b, key: artifact_b }
    contract: { description: "校验并合并多路产物", requiredOutputs: [final_report], verifier: spec/verify_final.py }
```

---

## 结构 C：从零新建 / 运行时子 Agent 树留白（`Tree expand/join`）

适用：没有现成细则的开放/复杂问题——**不在创建期写死微步骤**，而是把动态拆解交给运行时子 Agent 树。父 Worker 开启 `allowExpand: true` 并授予 `expand` 原语，运行期按真实输入派生多个并行子 Pod，内核自动将子产物物化到 `inputs/joined/<key>` 并唤醒父容器收敛：

```yaml
spec:
  quota: { maxProviderCalls: 18, maxToolCalls: 90, maxTokens: 180000, maxWallSecs: 480, maxDepth: 3 }
  maxParallelPods: 3
  io:
    inputs: [task_brief]
    outputs: { solution: { fromNode: adaptive_solve, key: solution } }
  nodes:
    - id: adaptive_solve
      alias: "动态树状拆解与收敛"
      dependencies: []
      inputs: { task_brief: { fromRunInput: task_brief } }
      contract: { description: "按真实输入动态并行展开子任务，汇总并通过终局切面验收", requiredOutputs: [solution], verifier: spec/verify_solution.py }
      joinRule: all
      workers:
        - id: root_pod
          alias: "统筹协调与收敛"
          goal: "把未知子条件拆成并行子任务交由子 Agent 解决，汇总 inputs/joined/ 后产出 out/solution.md"
          dependsOn: []
          quota: { maxProviderCalls: 14, maxToolCalls: 70, maxTokens: 150000, maxWallSecs: 420, maxDepth: 2 }
          permissions: { allowedTools: [expand, merge, put_memory, query_memory], allowShell: true, allowExpand: true, allowMerge: true }
          mounts: []
          routing: { entryAgents: [coordinator], mergers: [coordinator] }
          agents: [{ name: coordinator, alias: "树状统筹员", ref: agents/coordinator.md, mountBranch: main }]
```

- **配额守恒**：所有顶层 Worker 的 `quota` 之和 ≤ `spec.quota`，且每个 Worker `maxDepth < spec.quota.maxDepth`。

---

## `agents/*.md` 极简正面配方 + `spec/verify_*.py` 外部切面模板

```markdown
---
name: coordinator
alias: "树状统筹员"
role: coordinator
sessionMode: stateless
host_tools: [Read, Write, Bash]
primitives: [expand, merge, put_memory, query_memory]
write_paths: ["out/**"]
io:
  inputs: [inputs/task_brief]
  outputs: [out/solution.md]
---
读取 `inputs/task_brief`：能直接解决的直接交付；遇到多个独立子问题时调用 `expand` 派生并行子任务分头求解，等内核把子结果落盘至 `inputs/joined/` 唤醒后，整合写入 `out/solution.md` 并调用 `merge`（`seal_pod: true`, `output_files: {"solution": "out/solution.md"}`）封板。
```

- 只读且 `allowShell: false` 的容器，`host_tools` 只写 `[Read, Write]`（不含 `Bash`）。
- 同 Pod 双容器协作（`author` 挂 `mountBranch: feat-work`、`reviewer` 挂 `mountBranch: main`）时，`merge` 需传 `source_branch: "feat-work"`。

```python
#!/usr/bin/env python3
import json, pathlib, sys
target = pathlib.Path(sys.argv[1]) / "out" / "audit_plan.json"
if not target.is_file():
    sys.exit("missing out/audit_plan.json")
data = json.loads(target.read_text(encoding="utf-8"))
if data.get("dry_run") is not True or not isinstance(data.get("items"), list):
    sys.exit("audit_plan.json must contain dry_run=true and list items")
```

## 环境差异与按需适配

仅在依赖可变环境时使用。原脚本通过 layers 或 mounts 只读提供。同一 Worker 设置
`routing: {entryAgents: [runner], allowedMentions: {runner: [adapter]}}`，为 Worker 和 runner 授予 mention。
runner 用脚本做只读探测，记录客观差异到 probe.json，adapter 绑定 agents/adapter.md，默认不启动。

- 环境一致，runner 直接执行原脚本并交付结果，返回 200，全程不调用模型。
- 差异可适配，runner 通过 Sidecar mention("adapter") 传递差异依据。adapter 对照原脚本在工作区写适配实现，不修改只读层。两路共用同一份结果校验器。
- 越权或缺少硬前置，runner 返回 400 Blocked，交 Scheduler 挂起，禁止绕过审批。

## 使用说明与构建

每个 Run 包在根目录生成 UTF-8 USAGE.md。开头用一句话说明包名、输入和结果。固定四节依次为
「## 1. 直接使用」（> 可复制请求）、「## 2. 输入内容」（双列表覆盖每个输入及空值规则）、
「## 3. 执行流程」（终端 Unicode 框线和箭头，画出回环与 ◇ 审批，有门禁须列“审批前，你可以看到：”）、
「## 4. 最终产物」（全部输出键和另行授权事项）。与 genome.yaml 逐键核对，不用 Mermaid。

有 golden_outputs 时，把固定章节、表格或 JSON 层级保留在 mounts/templates/<输出键>.md 或 .json，
仅将具体值换成槽位并声明只读挂载。确定性部分用脚本填充，语义部分由对应 Agent 参考模板填写。
用原样本作为 pass 真值，以缺标题或缺键的同输入样本作 fail，节点校验器同时检查结构和业务结果。
标准输出的测试文件用 out/<输出键>。运行 agentgenome build <包目录> --out <包外归档路径>。
