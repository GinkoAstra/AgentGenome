import test from "node:test";
import assert from "node:assert/strict";
import { overviewHTML, treeHTML, detailHTML, logsPaneHTML, fmtNum } from "../src/trace/assets/live.mjs";

const sampleMetrics = {
  seq: 18,
  follow_target: "run-1:prep:cut_veg",
  run: {
    run_id: "run-1",
    title: "breakfast-sop",
    status: "running",
    node_settled: 0,
    node_total: 2,
    elapsed_s: 42.3,
    max_parallel_pods: 4,
    description: "并行烧水备菜并出锅早餐",
    run_inputs: ["tea", "greens"],
    run_outputs: ["prep_snapshot", "meal"],
    output_edges: [
      { out_name: "prep_snapshot", from_phase_id: "run-1:prep", from_label: "prep", key: "prep_bundle" },
      { out_name: "meal", from_phase_id: "run-1:cook", from_label: "cook", key: "meal" },
    ],
  },
  phases: [
    {
      phase_id: "run-1:prep",
      title: "prep",
      status: "running",
      is_active: true,
      worker_settled: 1,
      worker_total: 3,
      dependencies: [],
      upstream_failed: false,
      gate_waiting: false,
      join_rule: "all",
      required_outputs: ["prep_bundle"],
      contract_desc: "食材清洗切配与烧水就绪包",
      out_degree: 1,
      is_bottleneck: true,
      on_tracer_path: true,
      topo_layer: 0,
      input_bindings: [{ slot: "tea", source_kind: "run_input", from_label: "tea", from_phase_id: null, key: "tea" }],
    },
    {
      phase_id: "run-1:cook",
      title: "cook",
      status: "pending",
      is_active: false,
      worker_settled: 0,
      worker_total: 1,
      dependencies: ["prep"],
      upstream_failed: false,
      gate_waiting: true,
      gate_prompt: "确认备菜完成后点火烹饪",
      join_rule: "all",
      required_outputs: ["meal"],
      contract_desc: "出锅早餐成品",
      out_degree: 0,
      is_bottleneck: false,
      on_tracer_path: true,
      topo_layer: 1,
      input_bindings: [{ slot: "prep_bundle", source_kind: "node_output", from_label: "prep", from_phase_id: "run-1:prep", key: "prep_bundle" }],
    },
  ],
  workers: [
    {
      worker_id: "run-1:prep:boil_water",
      phase_id: "run-1:prep",
      parent_worker_id: null,
      parent_title: null,
      title: "boil_water",
      goal: "boil kettle",
      status: "running",
      duration_s: 15,
      depends_on: [],
      child_join: "all",
      quota: { max_provider_calls: 20, max_tool_calls: 40, max_tokens: 50000, max_depth: 3, rem_provider_calls: 20, rem_depth: 3 },
      usage: { provider_calls: null, tool_calls: 2, tokens: null },
      budget_exceeded: false,
      branches: ["main"],
      conflicts: [],
      inputs: ["tea"],
      outputs: [],
      failure_reason: null,
      memories: [],
      agents: [
        { agent_id: "a1", name: "kettle", role: "worker", backend: "codex", mount_branch: "main", phase: "active", inbox_pending: 0, delivered_seq: 1, usage: {}, last_summary: "heating", last_error: null },
      ],
    },
    {
      worker_id: "run-1:prep:wash_veg",
      phase_id: "run-1:prep",
      parent_worker_id: null,
      parent_title: null,
      title: "wash_veg",
      goal: "wash greens",
      status: "done",
      duration_s: 8,
      depends_on: [],
      child_join: "all",
      quota: { max_provider_calls: 20, max_tool_calls: 40, max_tokens: 50000, max_depth: 3, rem_provider_calls: 20, rem_depth: 3 },
      usage: { provider_calls: 1, tool_calls: 1, tokens: 320 },
      budget_exceeded: false,
      branches: ["main"],
      conflicts: [],
      inputs: [],
      outputs: ["washed"],
      failure_reason: null,
      memories: [],
      agents: [],
    },
    {
      worker_id: "run-1:prep:cut_veg",
      phase_id: "run-1:prep",
      parent_worker_id: null,
      parent_title: null,
      title: "cut_veg",
      goal: "slice greens with peer review",
      status: "running",
      duration_s: 6,
      depends_on: ["wash_veg"],
      child_join: "all",
      quota: { max_provider_calls: 20, max_tool_calls: 40, max_tokens: 50000, max_depth: 3, rem_provider_calls: 15, rem_depth: 3 },
      usage: { provider_calls: 2, tool_calls: 4, tokens: 900 },
      budget_exceeded: false,
      branches: ["main", "feat-coder"],
      entry_agents: ["coder"],
      mergers: ["checker"],
      allowed_mentions: { coder: ["checker"] },
      conflicts: ["feat-coder->main: knife.rs"],
      inputs: ["washed"],
      outputs: [],
      failure_reason: null,
      memories: [{ tag: "mention", summary: "ready for review on feat-coder", branch: "feat-coder" }],
      agents: [
        { agent_id: "a2", name: "coder", role: "author", backend: "pi", mount_branch: "feat-coder", phase: "idle", instructions: "Slice vegetables cleanly on feat-coder", inbox_pending: 0, delivered_seq: 1, usage: {}, turns: [{ seq: 1, phase: "idle", input_size: 96, input_preview: "# Pod Goal\nslice greens\n", events_size: 64, events_preview: "{\"type\":\"turn_completed\"}\n", usage: { tokens: 120, tool_calls: 1 } }], last_summary: "sliced", last_error: null },
        { agent_id: "a3", name: "checker", role: "reviewer", backend: "qoder", mount_branch: "main", phase: "active", instructions: "Audit diff and merge into main", inbox_pending: 1, delivered_seq: 1, usage: {}, last_summary: null, last_error: null },
      ],
    },
    {
      worker_id: "run-1:prep:cut_veg:sub:fine_julienne",
      phase_id: "run-1:prep",
      parent_worker_id: "run-1:prep:cut_veg",
      parent_title: "cut_veg",
      title: "cut_veg:sub:fine_julienne",
      goal: "recursive sub-worker",
      status: "running",
      duration_s: 2,
      depends_on: [],
      child_join: "all",
      quota: { max_provider_calls: 5, max_tool_calls: 10, max_tokens: 10000, max_depth: 2, rem_provider_calls: 5, rem_depth: 2 },
      usage: { provider_calls: 1, tool_calls: 1, tokens: 120 },
      budget_exceeded: false,
      branches: ["main"],
      conflicts: [],
      inputs: [],
      outputs: [],
      failure_reason: null,
      memories: [],
      agents: [],
    },
  ],
  logs: {
    "run-1:prep:cut_veg": [
      { seq: 12, level: "info", text: "worker_allocated: cut_veg" },
      { seq: 18, level: "ok", text: "pod_merged: sliced" },
    ],
  },
};

test("R1 null != 0 renders placeholder dash instead of 0", () => {
  assert.match(fmtNum(null), /—/);
  assert.equal(fmtNum(0), "0");
});

test("3-layer SVG Artifact DAG -> Worker Tree/DAG -> Multi-Agent Containers renders CSP-clean HTML", () => {
  const ovLR = overviewHTML(sampleMetrics, "run-1:prep:cut_veg", "LR");
  const ovBT = overviewHTML(sampleMetrics, "phase:run-1:cook", "BT");
  const tree = treeHTML(sampleMetrics, "run-1:prep:cut_veg", 0);
  const detailWorker = detailHTML(sampleMetrics, "run-1:prep:cut_veg", 0);
  const detailPhase = detailHTML(sampleMetrics, "phase:run-1:cook", 0);
  const logs = logsPaneHTML(sampleMetrics, "run-1:prep:cut_veg");

  for (const fragment of [ovLR, ovBT, tree, detailWorker, detailPhase, logs]) {
    assert.ok(!fragment.includes("style="), "must obey strict CSP style-src 'self' (no inline style=)");
  }

  // SVG Artifact DAG renders Starting Materials, Node cards, directed Bezier paths, bottleneck ★, tracer ⚡, and gate ⏸
  assert.match(ovLR, /<svg viewBox=/);
  assert.match(ovLR, /<path d="M /);
  assert.match(ovLR, /原料 · tea/);
  assert.match(ovLR, /终局 · prep_snapshot/);
  assert.match(ovLR, /终局 · meal/);
  assert.match(ovLR, /★瓶颈/);
  assert.match(ovLR, /⇄/);
  assert.match(ovLR, /⏸/);
  assert.match(ovBT, /data-dag-dir="BT"/);

  // Tree shows Node -> Worker + sibling depends_on (`⇦ wash_veg`) + recursive child Worker + Pod Agent containers
  assert.match(tree, /⇦ wash_veg/);
  assert.match(tree, /coder/);
  assert.match(tree, /@feat-coder/);
  assert.match(tree, /cut_veg:sub:fine_julienne/);

  // Worker inspector shows Pod collaboration SVG (with honest active=run & idle=done card classes), inline Agent prompt fold, conflicts, and Memory Index
  assert.match(detailWorker, /POD COLLABORATION GRAPH/);
  assert.match(detailWorker, /class="dag-card run"/);
  assert.match(detailWorker, /class="dag-card done"/);
  assert.match(detailWorker, /Slice vegetables cleanly on feat-coder/);
  assert.match(detailWorker, /TURN RECORDS/);
  assert.match(detailWorker, /第 1 轮输入提示词/);
  assert.match(detailWorker, /第 1 轮工具与回复事件流/);
  assert.match(detailWorker, /feat-coder/);
  assert.match(detailWorker, /Git 冲突/);
  assert.match(detailWorker, /ready for review on feat-coder/);
  assert.match(logs, /#18/);

  // Node (`phase:...`) inspector shows contract_desc, startGate prompt, input wiring, and intra-node Worker DAG SVG!
  assert.match(detailPhase, /确认备菜完成后点火烹饪/);
  assert.match(detailPhase, /出锅早餐成品/);
  assert.match(detailPhase, /prep\.prep_bundle/);
  assert.match(detailPhase, /INTRA-NODE HTN WORKER DAG/);
});

test("not_applied Draft Run renders dashed draft SVG cards, verifier source fold, and dfmodel container specs", () => {
  const draft = {
    seq: 1,
    follow_target: "r:n1:pod",
    run: { run_id: "r", title: "review-gate", status: "not_applied", node_settled: 0, node_total: 1, elapsed_s: null, max_parallel_pods: 2, run_inputs: ["task_spec"], run_outputs: ["verified_result"] },
    phases: [{
      phase_id: "r:n1", title: "implement_and_review", alias: "经过只读审查的变更补丁", status: "not_applied", is_active: false, worker_settled: 0, worker_total: 1,
      dependencies: [], upstream_failed: false, gate_waiting: false, join_rule: "all",
      required_outputs: ["verified_result"], verifier: "spec/verify_review.py", contract_desc: "经独立只读审查的变更补丁",
    }],
    workers: [{
      worker_id: "r:n1:pod", phase_id: "r:n1", parent_worker_id: null, parent_title: null, title: "review_pod", alias: "分支修改与审查合并", goal: "implement and review", status: "not_applied", duration_s: null, depends_on: [], child_join: "all",
      quota: { max_provider_calls: 20, max_tool_calls: 50, max_tokens: 160000, max_depth: 2, rem_provider_calls: 20, rem_depth: 2 },
      usage: { provider_calls: null, tool_calls: null, tokens: null }, budget_exceeded: false, branches: ["main", "feat-work"],
      mounts: [".genome/spec/verify_review.py"],
      mount_files: [{ path: ".genome/spec/verify_review.py", size: 128, preview: "def main():\n    return 0\n" }],
      conflicts: [], inputs: ["task_spec"], outputs: [], failure_reason: null, memories: [],
      agents: [
        { agent_id: "a1", name: "coder", alias: "代码实现器", role: "author", backend: "qoder", model: "dfmodel", mount_branch: "feat-work", phase: "not_applied", host_tools: ["Read", "Write"], primitives: ["diff", "mention"], write_paths: ["src/**"], io_inputs: ["inputs/task_spec"], io_outputs: ["out/change_summary.json"], instructions: "Write code cleanly", inbox_pending: 0, delivered_seq: 0, usage: {}, last_summary: null, last_error: null },
        { agent_id: "a2", name: "reviewer", alias: "只读审查员", role: "checker", backend: "qoder", model: "dfmodel", mount_branch: "main", phase: "not_applied", host_tools: ["Read"], primitives: ["diff", "merge"], write_paths: [], io_inputs: [], io_outputs: [], instructions: "Read-only review", inbox_pending: 0, delivered_seq: 0, usage: {}, last_summary: null, last_error: null },
      ],
    }],
    logs: {},
  };
  const ov = overviewHTML(draft);
  const tr = treeHTML(draft, "r:n1:pod", 0);
  const dtWorker = detailHTML(draft, "r:n1:pod", 0);
  const dtPhase = detailHTML(draft, "phase:r:n1", 0);
  assert.match(ov, /hs-cell draft/);
  assert.match(ov, /dag-card draft/);
  assert.match(ov, /经过只读审查的变更补丁/);
  assert.match(ov, /分支修改与审查合并/);
  assert.match(tr, /代码实现器/);
  assert.match(tr, /qoder:dfmodel/);
  assert.match(dtWorker, /not_applied · 草案未执行/);
  assert.match(dtWorker, /只读审查员/);
  assert.match(dtWorker, /write=\[\]只读/);
  assert.match(dtWorker, /spec\/verify_review\.py/);
  assert.match(dtPhase, /def main\(\):/);
});

test("ControlBrief preserves codes, hints, refs and unknown counters without inline styles", () => {
  const m = structuredClone(sampleMetrics);
  for (const [code, label] of [[100,"Ready"],[200,"Ok"],[300,"Revise"],[301,"Rollback"],[400,"Blocked"],[500,"Failed"]]) {
    m.phases[0].brief = { status: code, summary: "<done>", checkpoints: ["<check>"], action_hint: "review again", refs: ["body"] };
    const html = detailHTML(m, "phase:run-1:prep", 0);
    assert.ok(html.includes(code + " " + label));
    assert.match(html,/&lt;done&gt;[\s\S]*&lt;check&gt;[\s\S]*review again/);
    assert.match(html,/data-ref="body"/);
    assert.doesNotMatch(html,/<done>|<check>|\sstyle\s*=/i);
  }
  assert.notEqual(fmtNum(null),fmtNum(0));
});
test("return edges use independent round counts and dashed routes in both directions",()=>{
  const m = structuredClone(sampleMetrics);
  m.edges = [300,301].map(when=>({from:["cook"],to:["prep"],when,max_rounds:4}));
  m.phases[1].rounds = {0:1,1:2};
  for (const dir of ["LR","BT"]){
    const svg=overviewHTML(m,null,dir);
    assert.match(svg,/300 Revise · 1\/4/);
    assert.match(svg,/301 Rollback · 2\/4/);
    assert.equal(svg.match(/class="dag-edge return"/g).length,2);
    assert.doesNotMatch(svg,/NaN|\sstyle\s*=/i);
  }
});
test("nested runs expose descendant gates and data-plane events through escaped controls",()=>{
  const m=structuredClone(sampleMetrics);
  m.children=[{run_id:"r2",parent_run_id:"run-1",title:"child",status:"running"},{run_id:"r3",parent_run_id:"r2",title:"grandchild",status:"pending"}];
  m.pending_gates=[{run_id:"r3",prompt:"<please approve>"}];
  const h=detailHTML(m,m.follow_target,0);
  assert.match(h,/child[\s\S]*grandchild[\s\S]*&lt;please approve&gt;/);
  assert.match(h,/data-events=/);
  assert.doesNotMatch(h,/<please approve>|\sstyle\s*=/i);
});

test("same logical reference invalidates across revisions and parallel return lanes clear adjacent cards",()=>{
  const m=structuredClone(sampleMetrics);
  m.phases[0].brief={status:300,refs:["report"],summary:"revise"};
  for(const version of ["first","second"]){
    m.phases[0].ref_versions={report:version};
    assert.ok(detailHTML(m,"phase:run-1:prep",0).includes('data-version="'+version+'"'));
  }
  m.phases.push({...m.phases[0],phase_id:"run-1:parallel",title:"parallel"});
  m.edges=[{when:300,from:["cook"],to:["prep"],max_rounds:3}];
  const svg=overviewHTML(m);
  const box=svg.match(/<rect x="([\d.]+)" y="[\d.]+" width="([\d.]+)" [^>]*data-select-phase="run-1:parallel"/);
  const lane=svg.match(/d="M[^"]+ H([\d.]+) V[\d.]+ H[\d.]+" class="dag-edge return"/);
  assert.ok(box && lane);
  assert.ok(+lane[1] < +box[1] || +lane[1] > +box[1]+ +box[2]);
});
