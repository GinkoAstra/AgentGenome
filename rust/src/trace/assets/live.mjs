// Live Web Trace UI — 3-Zone Workbench Layout:
// Zone 1: Collision-free SVG Artifact Dependency Graph (`Inputs -> Stage Milestones -> Deliverables`, LR / BT toggle)
// Zone 2: Structured 3-Layer Execution Hierarchy (`Stage Node -> Worker Pod -> Agent Container`)
// Zone 3: Contract, Sub-DAG (`workerDagSVG` / `podCollabSVG`), Quota & Source Inspector
// Strict CSP (`style-src 'self'`): ZERO inline `style=` attributes; R1 `null != 0` preserved.

export const SPIN = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
export const GLYPH = { not_applied: "◌", pending: "○", waiting: "◷", running: "●", done: "✔", failed: "✖", skipped: "◌" };

export function esc(s) {
  return String(s ?? "").replace(/[&<>"]/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;" }[c]));
}

// Visual-column-aware string measurement & clipping (CJK / full-width = 2 cols, ASCII = 1 col)
function charCols(ch) {
  const code = ch.codePointAt(0) || 0;
  return code >= 0x1100 ? 2 : 1;
}

function visCols(s) {
  let w = 0;
  for (const ch of String(s ?? "")) w += charCols(ch);
  return w;
}

function visClip(s, maxCols) {
  const str = String(s ?? "");
  if (visCols(str) <= maxCols) return str;
  let w = 0, out = "";
  for (const ch of str) {
    const cw = charCols(ch);
    if (w + cw > maxCols - 1) return out + "…";
    out += ch;
    w += cw;
  }
  return out;
}

export function disp(alias, code) {
  return alias && String(alias).trim() ? String(alias).trim() : String(code ?? "");
}

function dispWithCode(alias, code) {
  const main = disp(alias, code);
  return main !== String(code ?? "") ? esc(main) + ' <span class="code-id">(' + esc(code) + ")</span>" : esc(main);
}

export function fmtNum(v) {
  return v == null ? '<span class="dim" title="未知（R1：null≠0）">—</span>' : String(v);
}

export function fmtDur(x) {
  if (x == null) return "—";
  const s = Math.max(0, Math.round(x));
  if (s < 60) return s + "s";
  if (s < 3600) return Math.floor(s / 60) + "m" + String(s % 60).padStart(2, "0") + "s";
  return Math.floor(s / 3600) + "h" + String(Math.floor((s % 3600) / 60)).padStart(2, "0") + "m";
}

function cls(st) {
  return { not_applied: "info", pending: "dim", waiting: "info", running: "run b", done: "ok", failed: "err b", skipped: "dim" }[st] || "dim";
}

function cardTone(st) {
  return { not_applied: "draft", running: "run", waiting: "run", done: "done", failed: "err" }[st] || "";
}

function mapAgentPhase(phase) {
  if (phase === "not_applied") return "not_applied";
  if (phase === "active" || phase === "starting") return "running";
  if (phase === "failed" || phase === "unknown") return "failed";
  if (phase === "idle" || phase === "stopped") return "done";
  return "pending";
}

function podDotTone(w) {
  if (w.status === "not_applied") return "draft";
  if (w.status === "running") return "run";
  if (w.status === "waiting") return "wait";
  if (w.status === "failed") return "err";
  if (w.status === "done") return (w.agents || []).length > 1 ? "l2" : "l3";
  return "pend";
}

function glyph(st, tick) {
  if (st === "running") return SPIN[tick % SPIN.length];
  return GLYPH[st] || "○";
}

function widthBucket(pct) {
  if (pct <= 0) return "hs-w0";
  if (pct <= 25) return "hs-w20";
  if (pct <= 50) return "hs-w40";
  if (pct <= 70) return "hs-w60";
  if (pct < 100) return "hs-w80";
  return "hs-w100";
}

function findWorker(M, id) {
  if (!id || String(id).startsWith("phase:")) return null;
  return (M.workers || []).find((w) => w.worker_id === id) || null;
}

function findPhase(M, phaseId) {
  return (M.phases || []).find((p) => p.phase_id === phaseId) || null;
}

function childWorkers(M, phaseId, parentWorkerId) {
  return (M.workers || []).filter(
    (w) => w.phase_id === phaseId && (parentWorkerId ? w.parent_worker_id === parentWorkerId : !w.parent_worker_id)
  );
}

function enrichGraph(M) {
  const phases = (M.phases || []).map((p) => ({ ...p }));
  const byTitle = new Map(phases.map((p) => [p.title, p]));
  const byId = new Map(phases.map((p) => [p.phase_id, p]));
  const hasServerLayers = phases.some((p) => (p.topo_layer || 0) > 0 || (p.out_degree || 0) > 0);
  if (!hasServerLayers && phases.length > 1) {
    phases.forEach((p) => { p.topo_layer = 0; p.out_degree = 0; });
    phases.forEach((p) => {
      (p.dependencies || []).forEach((d) => {
        const up = byTitle.get(d) || byId.get(d);
        if (up) up.out_degree = (up.out_degree || 0) + 1;
      });
    });
    for (let i = 0; i < phases.length; i++) {
      phases.forEach((p) => {
        let best = 0;
        (p.dependencies || []).forEach((d) => {
          const up = byTitle.get(d) || byId.get(d);
          if (up && (up.topo_layer || 0) + 1 > best) best = (up.topo_layer || 0) + 1;
        });
        p.topo_layer = best;
      });
    }
    const maxOut = Math.max(0, ...phases.map((p) => p.out_degree || 0));
    phases.forEach((p) => {
      p.is_bottleneck = (p.out_degree >= 2) || (phases.length > 1 && p.out_degree > 0 && p.out_degree === maxOut && p.topo_layer === 0);
      p.on_tracer_path = true;
    });
  } else if (phases.length === 1 && !phases[0].on_tracer_path) {
    phases[0].on_tracer_path = true;
  }

  let materials = (M.run && M.run.run_inputs && M.run.run_inputs.length) ? [...M.run.run_inputs] : [];
  if (!materials.length) {
    const s = new Set();
    phases.filter((p) => (p.topo_layer || 0) === 0).forEach((p) => {
      (M.workers || []).filter((w) => w.phase_id === p.phase_id).forEach((w) => (w.inputs || []).forEach((k) => s.add(k)));
    });
    materials = [...s];
  }

  let targets = (M.run && M.run.run_outputs && M.run.run_outputs.length) ? [...M.run.run_outputs] : [];
  if (!targets.length) {
    const s = new Set();
    phases.filter((p) => (p.out_degree || 0) === 0).forEach((p) => (p.required_outputs || []).forEach((k) => s.add(k)));
    targets = [...s];
  }
  return { phases, materials, targets, byTitle, byId };
}

function svgDefs() {
  return "<defs>" +
    '<marker id="dagArr" viewBox="0 0 10 10" refX="9" refY="5" markerWidth="6" markerHeight="6" orient="auto-start-reverse"><path d="M0,1.5 L9.5,5 L0,8.5 z" class="dag-arr"/></marker>' +
    '<marker id="dagArrTr" viewBox="0 0 10 10" refX="9" refY="5" markerWidth="6" markerHeight="6" orient="auto-start-reverse"><path d="M0,1.5 L9.5,5 L0,8.5 z" class="dag-arr-tr"/></marker>' +
    '<marker id="dagArrMat" viewBox="0 0 10 10" refX="9" refY="5" markerWidth="6" markerHeight="6" orient="auto-start-reverse"><path d="M0,1.5 L9.5,5 L0,8.5 z" class="dag-arr-mat"/></marker>' +
    '<marker id="dagArrGate" viewBox="0 0 10 10" refX="9" refY="5" markerWidth="6" markerHeight="6" orient="auto-start-reverse"><path d="M0,1.5 L9.5,5 L0,8.5 z" class="dag-arr-gate"/></marker>' +
    '<marker id="dagArrOut" viewBox="0 0 10 10" refX="9" refY="5" markerWidth="6" markerHeight="6" orient="auto-start-reverse"><path d="M0,1.5 L9.5,5 L0,8.5 z" class="dag-arr-out"/></marker>' +
    "</defs>";
}

function edgePath(x1, y1, x2, y2, dir) {
  if (dir === "BT") {
    const dy = Math.max(26, Math.abs(y1 - y2) * 0.45);
    return "M " + x1 + " " + y1 + " C " + x1 + " " + Math.round(y1 - dy) + ", " + x2 + " " + Math.round(y2 + dy) + ", " + x2 + " " + y2;
  }
  const dx = Math.max(34, Math.abs(x2 - x1) * 0.42);
  return "M " + x1 + " " + y1 + " C " + Math.round(x1 + dx) + " " + y1 + ", " + Math.round(x2 - dx) + " " + y2 + ", " + x2 + " " + y2;
}

// Route multi-column edges cleanly around an outer bypass corridor instead of cutting across intermediate cards.
function bypassEdgePath(x1, y1, x2, y2, laneY) {
  const padX = Math.min(72, Math.max(36, Math.round((x2 - x1) * 0.14)));
  return "M " + x1 + " " + y1 +
    " C " + (x1 + padX) + " " + laneY + ", " + (x2 - padX) + " " + laneY + ", " + x2 + " " + y2;
}

export function overviewHTML(M, selTarget = null, dagDir = "LR") {
  const { phases, materials, targets, byTitle, byId } = enrichGraph(M);
  if (!phases.length) return "";
  const dir = dagDir === "BT" ? "BT" : "LR";
  const maxLayer = Math.max(0, ...phases.map((p) => p.topo_layer || 0));
  const rankMap = new Map();
  for (let l = 0; l <= maxLayer; l++) rankMap.set(l, []);
  phases.forEach((p) => rankMap.get(p.topo_layer || 0).push(p));

  const matItems = (materials.length ? materials : ["无外部输入"]).map((m) => ({ id: "mat:" + m, label: m }));
  const outItems = (targets.length ? targets : ["终局交付"]).map((o) => ({ id: "out:" + o, label: o }));

  const nodeW = 300, pillW = 172, pillH = 36;
  const podRowStep = 28, cardHeaderH = 62, nodeGapY = 20;
  const nodeBoxes = new Map();
  const matBoxes = new Map();
  const outBoxes = new Map();
  let svgW = 900, svgH = 220;
  let laneHeadersSvg = "";
  let bypassBottomY = 0;

  // Detect whether any input->node or node->output edge skips across intermediate columns
  const hasSkipInput = phases.some((ph) =>
    (ph.topo_layer || 0) > 0 && (ph.input_bindings || []).some((b) => b.source_kind === "run_input")
  );
  const declOutEdges = (M.run && M.run.output_edges) || [];
  const hasSkipOutput = declOutEdges.some((oe) => {
    const up = byId.get(oe.from_phase_id) || byTitle.get(oe.from_label);
    return up && (up.topo_layer || 0) < maxLayer;
  });

  if (dir === "LR") {
    const matGap = 88, colGap = 186, outGap = 88;
    const topBand = 32;
    const colXs = [18];
    let curX = 18 + pillW + matGap;
    for (let l = 0; l <= maxLayer; l++) {
      colXs.push(curX);
      curX += nodeW + (l < maxLayer ? colGap : outGap);
    }
    colXs.push(curX);
    svgW = curX + pillW + 20;

    const colHeights = [matItems.length * pillH + Math.max(0, matItems.length - 1) * 14];
    for (let l = 0; l <= maxLayer; l++) {
      const list = rankMap.get(l);
      let hSum = 0;
      list.forEach((ph) => {
        const ws = childWorkers(M, ph.phase_id, null);
        ph._h = cardHeaderH + Math.max(1, Math.min(4, ws.length)) * podRowStep + 6;
        hSum += ph._h;
      });
      hSum += Math.max(0, list.length - 1) * nodeGapY;
      colHeights.push(hSum);
    }
    colHeights.push(outItems.length * pillH + Math.max(0, outItems.length - 1) * 14);
    const bodyH = Math.max(132, ...colHeights);
    const bypassExtra = (hasSkipInput || hasSkipOutput) ? 30 : 12;
    svgH = topBand + bodyH + bypassExtra + 10;
    bypassBottomY = svgH - 8;

    // Column lane headers for instant structural clarity
    laneHeadersSvg += '<text x="' + (colXs[0] + pillW / 2) + '" y="18" text-anchor="middle" class="dag-lane-lbl">INPUTS · 基础原料</text>';
    for (let l = 0; l <= maxLayer; l++) {
      laneHeadersSvg += '<text x="' + (colXs[l + 1] + nodeW / 2) + '" y="18" text-anchor="middle" class="dag-lane-lbl">STAGE ' + (l + 1) + " · 阶段节点</text>";
    }
    laneHeadersSvg += '<text x="' + (colXs[colXs.length - 1] + pillW / 2) + '" y="18" text-anchor="middle" class="dag-lane-lbl">OUTPUTS · 终局交付</text>';

    const matTotal = matItems.length * pillH + Math.max(0, matItems.length - 1) * 14;
    let my = topBand + Math.round((bodyH - matTotal) / 2);
    matItems.forEach((m) => { matBoxes.set(m.label, { x: colXs[0], y: my, w: pillW, h: pillH }); my += pillH + 14; });

    for (let l = 0; l <= maxLayer; l++) {
      const list = rankMap.get(l);
      const totalH = list.reduce((a, p) => a + p._h, 0) + Math.max(0, list.length - 1) * nodeGapY;
      let ny = topBand + Math.round((bodyH - totalH) / 2);
      list.forEach((ph) => {
        nodeBoxes.set(ph.phase_id, { x: colXs[l + 1], y: ny, w: nodeW, h: ph._h, ph });
        ny += ph._h + nodeGapY;
      });
    }

    const ox = colXs[colXs.length - 1];
    const outTotal = outItems.length * pillH + Math.max(0, outItems.length - 1) * 14;
    let oy = topBand + Math.round((bodyH - outTotal) / 2);
    outItems.forEach((o) => { outBoxes.set(o.label, { x: ox, y: oy, w: pillW, h: pillH }); oy += pillH + 14; });
  } else {
    // Bottom-to-Top (`flowchart BT`): top = Target Outputs, middle = Node ranks, bottom = Starting Materials
    const rowWidths = [matItems.length * (pillW + 20), outItems.length * (pillW + 20)];
    const rankHeights = [];
    for (let l = 0; l <= maxLayer; l++) {
      const list = rankMap.get(l);
      let maxH = 92;
      list.forEach((ph) => {
        const ws = childWorkers(M, ph.phase_id, null);
        ph._h = cardHeaderH + Math.max(1, Math.min(4, ws.length)) * podRowStep + 6;
        if (ph._h > maxH) maxH = ph._h;
      });
      rankHeights.push(maxH);
      rowWidths.push(list.length * (nodeW + 32));
    }
    svgW = Math.max(720, ...rowWidths) + 40;
    let curY = 16;
    let ox = Math.round((svgW - (outItems.length * pillW + Math.max(0, outItems.length - 1) * 20)) / 2);
    outItems.forEach((o) => { outBoxes.set(o.label, { x: ox, y: curY, w: pillW, h: pillH }); ox += pillW + 20; });
    curY += pillH + 62;

    for (let l = maxLayer; l >= 0; l--) {
      const list = rankMap.get(l);
      const rH = rankHeights[l];
      let nx = Math.round((svgW - (list.length * nodeW + Math.max(0, list.length - 1) * 32)) / 2);
      list.forEach((ph) => {
        nodeBoxes.set(ph.phase_id, { x: nx, y: curY, w: nodeW, h: ph._h, ph });
        nx += nodeW + 32;
      });
      curY += rH + 68;
    }

    let mx = Math.round((svgW - (matItems.length * pillW + Math.max(0, matItems.length - 1) * 20)) / 2);
    matItems.forEach((m) => { matBoxes.set(m.label, { x: mx, y: curY, w: pillW, h: pillH }); mx += pillW + 20; });
    svgH = curY + pillH + 18;
  }

  let edgesSvg = "", labelsSvg = "", nodesSvg = "";
  const connPt = (box, side, yOffset = 0) => {
    if (side === "src") return dir === "BT" ? [box.x + box.w / 2, box.y] : [box.x + box.w, box.y + box.h / 2 + yOffset];
    return dir === "BT" ? [box.x + box.w / 2, box.y + box.h] : [box.x, box.y + box.h / 2 + yOffset];
  };

  // 1) Starting Material -> Node edges (uses clean bottom bypass corridor if skipping intermediate stages)
  phases.forEach((ph) => {
    const dst = nodeBoxes.get(ph.phase_id);
    if (!dst) return;
    const matKeys = new Set();
    (ph.input_bindings || []).filter((b) => b.source_kind === "run_input").forEach((b) => matKeys.add(b.key));
    if (!matKeys.size && (ph.topo_layer || 0) === 0) {
      matItems.forEach((m) => { if (materials.includes(m.label)) matKeys.add(m.label); });
    }
    const isSkip = dir === "LR" && (ph.topo_layer || 0) > 0;
    matKeys.forEach((mk) => {
      const src = matBoxes.get(mk);
      if (!src) return;
      const [x1, y1] = connPt(src, "src", isSkip ? 8 : 0);
      const [x2, y2] = connPt(dst, "dst", isSkip ? Math.min(24, dst.h / 2 - 14) : 0);
      const dPath = isSkip ? bypassEdgePath(x1, y1, x2, y2, bypassBottomY) : edgePath(x1, y1, x2, y2, dir);
      edgesSvg += '<path d="' + dPath + '" class="dag-edge mat" marker-end="url(#dagArrMat)"/>';
    });
  });

  // 2) Upstream Node -> Downstream Node Artifact edges (generous 186px channel prevents pill collision)
  phases.forEach((ph) => {
    const dst = nodeBoxes.get(ph.phase_id);
    if (!dst) return;
    (ph.dependencies || []).forEach((depRef) => {
      const up = byTitle.get(depRef) || byId.get(depRef);
      const src = up ? nodeBoxes.get(up.phase_id) : null;
      if (!src) return;
      const [x1, y1] = connPt(src, "src");
      const [x2, y2] = connPt(dst, "dst");
      const hasGate = Boolean(ph.gate_waiting || ph.gate_prompt);
      const isTr = Boolean(up.on_tracer_path && ph.on_tracer_path);
      const eCls = hasGate ? "dag-edge gated" : (isTr ? "dag-edge tracer" : "dag-edge");
      const mk = hasGate ? "url(#dagArrGate)" : (isTr ? "url(#dagArrTr)" : "url(#dagArr)");
      edgesSvg += '<path d="' + edgePath(x1, y1, x2, y2, dir) + '" class="' + eCls + '" marker-end="' + mk + '"/>';

      const passed = (ph.input_bindings || [])
        .filter((b) => b.source_kind === "node_output" && (b.from_phase_id === up.phase_id || b.from_label === up.title))
        .map((b) => b.key);
      const keys = passed.length ? passed : (up.required_outputs || []);
      const keyTxt = keys.length ? visClip(keys[0], 15) + (keys.length > 1 ? " +" + (keys.length - 1) : "") : "依赖";
      const badge = (hasGate ? "⏸ " : "") + keyTxt;
      const mx = Math.round((x1 + x2) / 2), my = Math.round((y1 + y2) / 2);
      const bw = Math.min(156, Math.max(62, visCols(badge) * 6.5 + 18));
      labelsSvg += '<g><rect x="' + Math.round(mx - bw / 2) + '" y="' + (my - 11) + '" width="' + Math.round(bw) + '" height="22" rx="11" class="dag-elabel-bg' + (hasGate ? " gated" : "") + '"/>' +
        '<text x="' + mx + '" y="' + (my + 4) + '" text-anchor="middle" class="' + (hasGate ? "dag-t-warn" : "dag-t-sub") + '">' + esc(badge) + "</text></g>";
    });
  });

  // 3) Declared `output_edges` (or fallback Leaf Node) -> Target Output edges
  if (declOutEdges.length) {
    declOutEdges.forEach((oe) => {
      const up = byId.get(oe.from_phase_id) || byTitle.get(oe.from_label);
      const src = up ? nodeBoxes.get(up.phase_id) : null;
      const dst = outBoxes.get(oe.out_name);
      if (!src || !dst) return;
      const isSkip = dir === "LR" && (up.topo_layer || 0) < maxLayer;
      const [x1, y1] = connPt(src, "src", isSkip ? -Math.min(22, src.h / 2 - 14) : 0);
      const [x2, y2] = connPt(dst, "dst", isSkip ? -6 : 0);
      const dPath = isSkip ? bypassEdgePath(x1, y1, x2, y2, 26) : edgePath(x1, y1, x2, y2, dir);
      edgesSvg += '<path d="' + dPath + '" class="dag-edge out" marker-end="url(#dagArrOut)"/>';
    });
  } else {
    phases.filter((p) => (p.out_degree || 0) === 0).forEach((ph) => {
      const src = nodeBoxes.get(ph.phase_id);
      if (!src) return;
      outItems.forEach((o) => {
        if (!targets.length || (ph.required_outputs || []).includes(o.label)) {
          const dst = outBoxes.get(o.label);
          if (!dst) return;
          const [x1, y1] = connPt(src, "src");
          const [x2, y2] = connPt(dst, "dst");
          edgesSvg += '<path d="' + edgePath(x1, y1, x2, y2, dir) + '" class="dag-edge out" marker-end="url(#dagArrOut)"/>';
        }
      });
    });
  }

  // Return routes get their own lanes outside the forward graph.
  const floor = svgH, right = svgW;
  let lane = 0;
  (M.edges || []).forEach((edge, index) => {
    if (edge.when !== 300 && edge.when !== 301) return;
    for (const source of edge.from) for (const target of edge.to) {
      const p = byTitle.get(source);
      const src = nodeBoxes.get(p?.phase_id), dst = nodeBoxes.get(byTitle.get(target)?.phase_id);
      if (!src || !dst) continue;
      const title = briefLabel(edge.when) + " · " + (p.rounds?.[index] ?? 0) + "/" + (edge.max_rounds ?? 1);
      const y = floor + 14 + lane * 26, x = right + 22 + lane * 28;
      let path, label;
      if (dir === "LR") {
        const start = src.x + src.w + 24, end = dst.x - 24;
        path = "M" + (src.x + src.w) + "," + (src.y + src.h - 14) + " H" + start +
          " V" + y + " H" + end + " V" + (dst.y + dst.h - 14) + " H" + dst.x;
        label = 'x="' + (start + end) / 2 + '" y="' + (y - 5) + '"';
        svgH = y + 10;
      } else {
        const start = src.y - 18, end = dst.y + Math.max(...[...nodeBoxes.values()].filter(b => b.y === dst.y).map(b => b.h)) + 18;
        path = "M" + (src.x + src.w - 20) + "," + src.y + " V" + start + " H" + x +
          " V" + end + " H" + (dst.x + dst.w - 20) + " V" + (dst.y + dst.h);
        label = 'transform="translate(' + (x - 6) + ' ' + (start + end) / 2 + ') rotate(-90)"';
        svgW = x + 12;
      }
      edgesSvg += '<path d="' + path + '" class="dag-edge return" marker-end="url(#dagArrGate)"/>';
      labelsSvg += '<text ' + label + ' text-anchor="middle" class="return-label">' + esc(title) + '</text>';
      lane++;
    }
  });

  // Render Starting Material & Target Output pills
  matItems.forEach((m) => {
    const b = matBoxes.get(m.label);
    nodesSvg += '<g><title>' + esc(m.label) + '</title><rect x="' + b.x + '" y="' + b.y + '" width="' + b.w + '" height="' + b.h + '" rx="18" class="dag-pill-mat"/>' +
      '<text x="' + (b.x + b.w / 2) + '" y="' + (b.y + 22) + '" text-anchor="middle" class="dag-t-sub">原料 · ' + esc(visClip(m.label, 17)) + "</text></g>";
  });
  outItems.forEach((o) => {
    const b = outBoxes.get(o.label);
    nodesSvg += '<g><title>' + esc(o.label) + '</title><rect x="' + b.x + '" y="' + b.y + '" width="' + b.w + '" height="' + b.h + '" rx="18" class="dag-pill-out"/>' +
      '<text x="' + (b.x + b.w / 2) + '" y="' + (b.y + 22) + '" text-anchor="middle" class="dag-t-ok">终局 · ' + esc(visClip(o.label, 17)) + "</text></g>";
  });

  // Render Stage `Node` cards + embedded clickable `Worker Pod` capsules with strict column budgets
  nodeBoxes.forEach(({ x, y, w, h, ph }) => {
    const ws = childWorkers(M, ph.phase_id, null);
    const allWs = (M.workers || []).filter((it) => it.phase_id === ph.phase_id);
    const hasDag = allWs.some((it) => (it.depends_on && it.depends_on.length) || it.parent_worker_id || (it.agents || []).length > 1);
    const hasGate = Boolean(ph.gate_waiting || ph.gate_prompt);
    const isPhaseSel = selTarget === "phase:" + ph.phase_id;
    const cCls = "dag-card " + cardTone(ph.status) + (ph.on_tracer_path ? " tracer" : "") + (isPhaseSel ? " sel" : "");
    const flags = (ph.is_bottleneck ? "★瓶颈 " : "") + (ph.on_tracer_path ? "⚡" : "") + (hasGate ? "⏸" : "") + (hasDag ? "⇄" : "");
    const titleBudget = flags ? 22 : 34;

    const pLabel = disp(ph.alias, ph.title);
    const wAlias = new Map(allWs.map((it) => [it.title, disp(it.alias, it.title)]));
    nodesSvg += '<g class="dag-g-node"><rect x="' + x + '" y="' + y + '" width="' + w + '" height="' + h + '" rx="11" class="' + cCls + '" data-select-phase="' + esc(ph.phase_id) + '"/>' +
      '<title>' + esc(pLabel + " (" + ph.title + ")") + "</title>" +
      '<line x1="' + (x + 1) + '" y1="' + (y + 33) + '" x2="' + (x + w - 1) + '" y2="' + (y + 33) + '" class="dag-card-sep"/>' +
      '<text x="' + (x + 12) + '" y="' + (y + 22) + '" class="dag-t-title">' + glyph(ph.status, 0) + " " + esc(visClip(pLabel, titleBudget)) + "</text>" +
      '<text x="' + (x + w - 12) + '" y="' + (y + 21) + '" text-anchor="end" class="' + (hasGate || ph.is_bottleneck ? "dag-t-warn" : "dag-t-info") + '">' + esc(flags.trim()) + "</text>" +
      '<text x="' + (x + 12) + '" y="' + (y + 50) + '" class="dag-t-dim">产出: ' + esc(visClip((ph.required_outputs || []).join(", ") || "—", 36)) + "</text>";

    const shown = ws.slice(0, 4);
    shown.forEach((wk, i) => {
      const py = y + 60 + i * podRowStep;
      const isWSel = selTarget === wk.worker_id;
      const wLabel = disp(wk.alias, wk.title);
      const depNames = (wk.depends_on || []).map((d) => wAlias.get(d) || d);
      const rightTag = depNames.length
        ? "⇦ " + visClip(depNames.join(","), 10)
        : ((wk.agents || []).length > 1 ? wk.agents.length + " ctr" : "1 ctr");
      nodesSvg += '<g class="dag-pod-g" data-cell="' + esc(wk.worker_id) + '">' +
        '<title>' + esc(wLabel + " (" + wk.title + ")") + "</title>" +
        '<rect x="' + (x + 10) + '" y="' + py + '" width="' + (w - 20) + '" height="23" rx="6" class="dag-pod-bg' + (isWSel ? " sel" : "") + '"/>' +
        '<rect x="' + (x + 18) + '" y="' + (py + 7) + '" width="9" height="9" rx="2.5" class="dag-pod-dot ' + podDotTone(wk) + '"/>' +
        '<text x="' + (x + 33) + '" y="' + (py + 15.5) + '" class="dag-t-sub">' + esc(visClip(wLabel, 24)) + "</text>" +
        '<text x="' + (x + w - 18) + '" y="' + (py + 15.5) + '" text-anchor="end" class="dag-t-mono">' + esc(rightTag) + "</text></g>";
    });
    nodesSvg += "</g>";
  });

  let h = '<div class="hs-ov"><div class="hs-ov-bar">' +
    '<span class="hs-ov-title"><span class="hs-zone-num">① WORKFLOW DAG</span>目标导向工件依赖图 <span class="hs-ov-hint">点节点框查验收契约，点内部条目查 Pod 容器与脚本</span></span>' +
    '<span class="hs-seg">' +
    '<button type="button" class="hs-tbtn' + (dir === "LR" ? " active" : "") + '" data-dag-dir="LR">正向合成 (左→右)</button>' +
    '<button type="button" class="hs-tbtn' + (dir === "BT" ? " active" : "") + '" data-dag-dir="BT">逆向溯源 (下→上 BT)</button>' +
    "</span></div>";
  h += '<div class="hs-dag-wrap"><svg viewBox="0 0 ' + svgW + " " + svgH + '" width="' + svgW + '" height="' + svgH + '" class="hs-dag-svg">' +
    svgDefs() + laneHeadersSvg + edgesSvg + nodesSvg + labelsSvg + "</svg></div>";
  h += '<div class="hs-legend">' +
    '<span><span class="hs-cell draft"></span>草案(not_applied)</span>' +
    '<span><span class="hs-cell run"></span>运行中</span>' +
    '<span><span class="hs-cell l3"></span>已完成</span>' +
    '<span><span class="hs-cell l2"></span>多容器协同</span>' +
    '<span class="dim">|</span>' +
    '<span><b class="run">★</b> 瓶颈工件</span>' +
    '<span><b class="info">⚡</b> 最短闭环路径</span>' +
    '<span><b class="info">⇄</b> 阶段内并发/多容器</span>' +
    '<span><b class="run">⏸</b> 人工门禁</span></div></div>';
  return h;
}

export function treeHTML(M, selTarget, tick) {
  const { phases, byTitle } = enrichGraph(M);
  let out = '<div class="hs-pane-hdr"><span><span class="hs-zone-num">② HIERARCHY</span> 执行树 (阶段 &rarr; Pod &rarr; 容器)</span></div>';
  if (!phases.length) return out + '<div class="dim">（暂无节点）</div>';

  phases.forEach((ph, idx) => {
    const isPSel = selTarget === "phase:" + ph.phase_id;
    const gateBadge = (ph.gate_waiting || ph.gate_prompt) ? '<span class="hs-chip warn">⏸门禁</span>' : "";
    const bnBadge = ph.is_bottleneck ? '<span class="hs-chip draft">★瓶颈</span>' : "";
    const depLabels = (ph.dependencies || []).map((d) => {
      const up = byTitle.get(d);
      return up ? disp(up.alias, up.title) : d;
    });
    const depBadge = depLabels.length ? '<span class="dim">← ' + esc(visClip(depLabels.join(","), 18)) + "</span>" : "";
    const phWs = (M.workers || []).filter((it) => it.phase_id === ph.phase_id);
    const wDisp = new Map(phWs.map((it) => [it.title, disp(it.alias, it.title)]));

    out += '<div class="tree-stage">' +
      '<div class="tree-stage-hdr' + (isPSel ? " sel" : "") + '" data-select-phase="' + esc(ph.phase_id) + '">' +
      '<span class="tree-idx">Stage ' + (idx + 1) + "</span>" +
      '<span class="' + cls(ph.status) + '">' + glyph(ph.status, tick) + "</span>" +
      '<span class="hs-nt">' + dispWithCode(ph.alias, ph.title) + "</span>" +
      bnBadge + gateBadge + depBadge +
      '<span class="tree-meta-right">Pod ' + ph.worker_settled + "/" + ph.worker_total + "</span></div>" +
      '<div class="tree-pods">';

    function walkWorker(w, isSub) {
      const isSel = w.worker_id === selTarget;
      const wDeps = (w.depends_on || []).map((d) => wDisp.get(d) || d);
      const deps = wDeps.length ? '<span class="tree-tag">⇦ ' + esc(wDeps.join(", ")) + "</span>" : "";
      const conflict = w.conflicts && w.conflicts.length ? '<span class="hs-chip err">冲突</span>' : "";
      const quotaHit = w.budget_exceeded ? '<span class="hs-chip err">超额</span>' : "";

      out += '<div class="tree-pod-group' + (isSub ? " tree-pod-sub" : "") + '">' +
        '<div class="hs-row' + (isSel ? " sel" : "") + '" data-worker="' + esc(w.worker_id) + '">' +
        '<span class="' + cls(w.status) + '">' + glyph(w.status, tick) + "</span>" +
        '<span class="hs-nt">' + dispWithCode(w.alias, w.title) + "</span>" +
        (w.duration_s != null ? '<span class="tree-tag">' + fmtDur(w.duration_s) + "</span>" : "") +
        deps + conflict + quotaHit + "</div>";

      if ((w.agents || []).length) {
        out += '<div class="tree-agents">';
        (w.agents || []).forEach((ag) => {
          const agSt = mapAgentPhase(ag.phase);
          const mdl = ag.model ? ":" + ag.model : "";
          out += '<div class="tree-agent-row" data-worker="' + esc(w.worker_id) + '">' +
            '<span class="' + cls(agSt) + '">' + glyph(agSt, tick) + "</span>" +
            '<span>' + dispWithCode(ag.alias, ag.name) + "</span>" +
            '<span class="tree-tag">' + esc(ag.role) + "</span>" +
            '<span class="tree-tag">' + esc(ag.backend + mdl) + "</span>" +
            '<span class="tree-tag branch">@' + esc(ag.mount_branch) + "</span></div>";
        });
        out += "</div>";
      }

      childWorkers(M, ph.phase_id, w.worker_id).forEach((ch) => walkWorker(ch, true));
      out += "</div>";
    }

    childWorkers(M, ph.phase_id, null).forEach((rw) => walkWorker(rw, false));
    out += "</div></div>";
  });
  return out;
}

// Intra-Node HTN Worker Sub-DAG SVG (`w1 || w2 -> w3` + recursive children)
function workerDagSVG(M, ph) {
  const ws = (M.workers || []).filter((w) => w.phase_id === ph.phase_id);
  if (!ws.length) return '<span class="dim">（暂无 Worker Pod）</span>';
  const byTitle = new Map(ws.map((w) => [w.title, w]));
  const byId = new Map(ws.map((w) => [w.worker_id, w]));
  const ranks = new Map(ws.map((w) => [w.worker_id, 0]));
  for (let i = 0; i < ws.length; i++) {
    ws.forEach((w) => {
      let r = 0;
      (w.depends_on || []).forEach((d) => {
        const up = byTitle.get(d) || byId.get(d);
        if (up && (ranks.get(up.worker_id) || 0) + 1 > r) r = (ranks.get(up.worker_id) || 0) + 1;
      });
      if (w.parent_worker_id && byId.has(w.parent_worker_id)) {
        const pr = (ranks.get(w.parent_worker_id) || 0) + 1;
        if (pr > r) r = pr;
      }
      ranks.set(w.worker_id, r);
    });
  }
  const maxR = Math.max(0, ...ranks.values());
  const cols = [];
  for (let r = 0; r <= maxR; r++) cols.push(ws.filter((w) => ranks.get(w.worker_id) === r));
  const cw = 264, ch = 68, gx = 68, gy = 16;
  const svgW = (maxR + 1) * cw + maxR * gx + 28;
  const maxRows = Math.max(1, ...cols.map((c) => c.length));
  const svgH = maxRows * ch + (maxRows - 1) * gy + 24;
  const boxes = new Map();
  cols.forEach((list, cIdx) => {
    const x = 14 + cIdx * (cw + gx);
    const tot = list.length * ch + (list.length - 1) * gy;
    let y = Math.round((svgH - tot) / 2);
    list.forEach((w) => { boxes.set(w.worker_id, { x, y, w: cw, h: ch, wk: w }); y += ch + gy; });
  });

  let edges = "", cards = "";
  ws.forEach((w) => {
    const dst = boxes.get(w.worker_id);
    (w.depends_on || []).forEach((d) => {
      const up = byTitle.get(d) || byId.get(d);
      const src = up ? boxes.get(up.worker_id) : null;
      if (src && dst) {
        edges += '<path d="' + edgePath(src.x + src.w, src.y + src.h / 2, dst.x, dst.y + dst.h / 2, "LR") + '" class="dag-edge tracer" marker-end="url(#dagArrTr)"/>';
      }
    });
    if (w.parent_worker_id && boxes.has(w.parent_worker_id)) {
      const src = boxes.get(w.parent_worker_id);
      edges += '<path d="' + edgePath(src.x + src.w, src.y + src.h / 2, dst.x, dst.y + dst.h / 2, "LR") + '" class="dag-edge mat" marker-end="url(#dagArrMat)"/>';
    }
  });
  boxes.forEach(({ x, y, w, h, wk }) => {
    const agSummary = (wk.agents || []).map((a) => disp(a.alias, a.name) + "@" + a.mount_branch).join(", ") || "—";
    cards += '<g class="dag-g-pod" data-worker="' + esc(wk.worker_id) + '">' +
      '<title>' + esc(disp(wk.alias, wk.title) + " (" + wk.title + ")") + "</title>" +
      '<rect x="' + x + '" y="' + y + '" width="' + w + '" height="' + h + '" rx="9" class="dag-card ' + cardTone(wk.status) + '"/>' +
      '<text x="' + (x + 12) + '" y="' + (y + 21) + '" class="dag-t-title">' + glyph(wk.status, 0) + " " + esc(visClip(disp(wk.alias, wk.title), 30)) + "</text>" +
      '<text x="' + (x + 12) + '" y="' + (y + 40) + '" class="dag-t-sub">' + esc(visClip(wk.goal || "—", 36)) + "</text>" +
      '<text x="' + (x + 12) + '" y="' + (y + 56) + '" class="dag-t-dim">容器: ' + esc(visClip(agSummary, 34)) + "</text></g>";
  });
  return '<div class="hs-subdag-wrap"><svg viewBox="0 0 ' + svgW + " " + svgH + '" width="' + svgW + '" height="' + svgH + '" class="hs-dag-svg">' +
    svgDefs() + edges + cards + "</svg></div>";
}

// Intra-Pod Multi-Agent Branch & Merge Routing SVG
function podCollabSVG(w) {
  const agents = w.agents || [];
  if (!agents.length) return "";
  const entries = new Set(w.entry_agents && w.entry_agents.length ? w.entry_agents : [agents[0].name]);
  const mergers = new Set(w.mergers && w.mergers.length ? w.mergers : agents.filter((a) => (a.primitives || []).includes("merge")).map((a) => a.name));
  const aw = 252, ah = 58, gy = 16;
  const svgW = 636;
  const svgH = Math.max(96, agents.length * ah + Math.max(0, agents.length - 1) * gy + 28);
  const mainY = Math.round(svgH / 2 - 22);
  let edges = "", nodes = "";

  nodes += '<g><rect x="14" y="' + mainY + '" width="96" height="44" rx="22" class="dag-pill-mat"/>' +
    '<text x="62" y="' + (mainY + 26) + '" text-anchor="middle" class="dag-t-sub">▶ Pod 入口</text></g>';
  nodes += '<g><rect x="502" y="' + mainY + '" width="120" height="44" rx="10" class="dag-pill-out"/>' +
    '<text x="562" y="' + (mainY + 20) + '" text-anchor="middle" class="dag-t-ok">main (shared)</text>' +
    '<text x="562" y="' + (mainY + 35) + '" text-anchor="middle" class="dag-t-dim">verifier 封板</text></g>';

  const totH = agents.length * ah + Math.max(0, agents.length - 1) * gy;
  let ay = Math.round((svgH - totH) / 2);
  const aBoxes = new Map();
  agents.forEach((ag) => {
    const ax = 178;
    aBoxes.set(ag.name, { x: ax, y: ay, w: aw, h: ah, ag });
    const rw = ag.write_paths && ag.write_paths.length === 0 ? "只读[]" : visClip((ag.write_paths || ["*"]).join(","), 18);
    const agTone = cardTone(mapAgentPhase(ag.phase));
    nodes += '<g><title>' + esc(disp(ag.alias, ag.name) + " (" + ag.name + ")") + '</title><rect x="' + ax + '" y="' + ay + '" width="' + aw + '" height="' + ah + '" rx="9" class="dag-card' + (agTone ? " " + agTone : "") + '"/>' +
      '<text x="' + (ax + 12) + '" y="' + (ay + 20) + '" class="dag-t-title">' + esc(visClip(disp(ag.alias, ag.name), 18)) + " · @" + esc(visClip(ag.mount_branch, 12)) + "</text>" +
      '<text x="' + (ax + 12) + '" y="' + (ay + 37) + '" class="dag-t-sub">' + esc(ag.role + " · " + ag.backend + (ag.model ? "/" + ag.model : "")) + "</text>" +
      '<text x="' + (ax + 12) + '" y="' + (ay + 51) + '" class="dag-t-dim">写范围: ' + esc(rw) + "</text></g>";
    if (entries.has(ag.name)) {
      edges += '<path d="' + edgePath(110, mainY + 22, ax, ay + ah / 2, "LR") + '" class="dag-edge mat" marker-end="url(#dagArrMat)"/>';
    }
    if (mergers.has(ag.name) || mergers.has(ag.role)) {
      edges += '<path d="' + edgePath(ax + aw, ay + ah / 2, 502, mainY + 22, "LR") + '" class="dag-edge tracer" marker-end="url(#dagArrTr)"/>';
    } else if (ag.mount_branch !== "main") {
      edges += '<path d="' + edgePath(ax + aw, ay + ah / 2, 502, mainY + 22, "LR") + '" class="dag-edge" marker-end="url(#dagArr)"/>';
    }
    ay += ah + gy;
  });

  Object.entries(w.allowed_mentions || {}).forEach(([fromName, toList]) => {
    const s = aBoxes.get(fromName);
    (toList || []).forEach((toName) => {
      const t = aBoxes.get(toName);
      if (s && t && s !== t) {
        const sy = s.y + s.h / 2, ty = t.y + t.h / 2;
        const arcX = s.x - 22;
        edges += '<path d="M ' + s.x + " " + sy + " C " + arcX + " " + sy + ", " + arcX + " " + ty + ", " + t.x + " " + ty + '" class="dag-edge gated" marker-end="url(#dagArrGate)"/>';
      }
    });
  });

  return '<div class="hs-subdag-wrap"><svg viewBox="0 0 ' + svgW + " " + svgH + '" width="' + svgW + '" height="' + svgH + '" class="hs-dag-svg">' +
    svgDefs() + edges + nodes + "</svg></div>";
}

function budgetBar(label, used, max) {
  if (max == null || max <= 0) return "";
  const pct = used == null ? 0 : Math.min(100, Math.round((used / max) * 100));
  const tone = pct >= 100 ? "max" : pct >= 80 ? "hot" : "";
  return '<div class="hs-brow"><span>' + esc(label) + '</span><span class="hs-track"><bar class="' +
    tone + " " + widthBucket(pct) + '"></bar></span><span>' + fmtNum(used) + " / " + max + "</span></div>";
}

function briefLabel(code) {
  const names = {100:"Ready", 200:"Ok", 300:"Revise", 301:"Rollback", 400:"Blocked", 500:"Failed"};
  return names[code] ? code + " " + names[code] : "未知状态";
}

function runTree(M) {
  const link = (id, name) => '<a href="/trace/live?run=' + encodeURIComponent(id) + '">' + esc(name) + '</a>';
  const children = M.children || [], gates = M.pending_gates || [];
  let html = M.parent_run_id ? '<p class="run-parent">' + link(M.parent_run_id, "← 返回父任务") + '</p>' : "";
  if (!children.length && !gates.length) return html;
  const visited = new Set();
  function branch(id) {
    if (visited.has(id)) return "";
    visited.add(id);
    let body = gates.filter(g => g.run_id === id).map(g => '<div class="gate-note">⏸ ' + esc(g.prompt) + '</div>').join("");
    for (const c of children.filter(c => c.parent_run_id === id)) {
      body += '<div class="run-branch">' + link(c.run_id, disp(c.alias,c.title)) +
        ' <span class="dim">' + esc(c.status) + '</span>' + branch(c.run_id) + '</div>';
    }
    return body;
  }
  return html + '<details open class="hs-code-fold runs-fold"><summary>子任务 ' + children.length +
    ' · 待放行 ' + gates.length + '</summary>' + branch(M.run.run_id) + '</details>';
}

function briefPanel(M, ph, agents) {
  let html = runTree(M);
  const brief = ph?.brief;
  if (brief) {
    html += '<section class="brief"><strong class="brief-badge b' + esc(brief.status) + '">' +
      esc(briefLabel(brief.status)) + '</strong> ' + esc(brief.summary);
    if (brief.checkpoints?.length) html += '<ul>' + brief.checkpoints.map(c => '<li>' + esc(c) + '</li>').join("") + '</ul>';
    if (brief.action_hint) html += '<p>下一步 · ' + esc(brief.action_hint) + '</p>';
    for (const ref of brief.refs || []) {
      html += '<details class="hs-code-fold" data-version="' + esc(ph.ref_versions?.[ref]) + '" data-node="' + esc(ph.phase_id) + '" data-ref="' + esc(ref) +
        '"><summary>正文 · ' + esc(ref) + '</summary><pre class="hs-code"></pre></details>';
    }
    html += '</section>';
  }
  for (const ag of agents) {
    if (ag.phase === "not_applied" || !ag.agent_id || !ag.delivered_seq) continue;
    html += '<details class="hs-code-fold" data-events="' + esc(ag.agent_id) + '"><summary>事件流 · ' +
      esc(disp(ag.alias,ag.name)) + '</summary><pre class="hs-code"></pre></details>';
  }
  return html;
}

function phaseDetailHTML(M, ph, tick) {
  const stTone = ph.status === "failed" ? " err" : ph.status === "running" ? " warn" : ph.status === "done" ? " ok" : ph.status === "not_applied" ? " draft" : "";
  let h = '<div class="hs-pane-hdr"><span><span class="hs-zone-num">③ INSPECTOR</span> 阶段契约与内部工序</span></div>';
  h += '<div class="hs-dhead"><div class="hs-dtitle"><span class="' + cls(ph.status) + '">' + glyph(ph.status, tick) + "</span> " + dispWithCode(ph.alias, ph.title) + "</div></div>";
  h += '<div><span class="hs-chip' + stTone + '">' + esc(ph.status === "not_applied" ? "not_applied · 草案未执行" : ph.status) + "</span>" +
    '<span class="hs-chip">join:' + esc(ph.join_rule) + "</span>" +
    '<span class="hs-chip">下游出度:' + (ph.out_degree || 0) + "</span>";
  if (ph.is_bottleneck) h += '<span class="hs-chip warn">★关键瓶颈工件</span>';
  if (ph.on_tracer_path) h += '<span class="hs-chip draft">⚡最短闭环路径</span>';
  if (ph.gate_waiting || ph.gate_prompt) h += '<span class="hs-chip warn">⏸含人工门禁</span>';
  h += "</div>";

  h += briefPanel(M, ph, (M.workers || []).filter(w => w.phase_id === ph.phase_id).flatMap(w => w.agents || []));
  if (ph.gate_prompt) {
    h += '<div class="hs-gate-box">⏸ 人工放行条件 (startGate)：' + esc(ph.gate_prompt) + "</div>";
  }

  h += '<div class="hs-sec2">ARTIFACT CONTRACT · 节点工件定义与验收契约</div><div class="hs-kv">' +
    "<span>工件说明</span><span>" + esc(ph.contract_desc || "—") + "</span>" +
    "<span>必交产物</span><span>" + (ph.required_outputs && ph.required_outputs.length ? esc(ph.required_outputs.join(" · ")) : "—") + "</span>" +
    "<span>校验脚本</span><span>" + esc(ph.verifier || "—（无外部脚本）") + "</span></div>";

  const binds = ph.input_bindings || [];
  h += '<div class="hs-sec2">INPUT WIRING · 前置原料与上游工件配线</div><div class="hs-kv">';
  if (!binds.length) {
    h += "<span>输入绑定</span><span>—（无外部输入绑定）</span>";
  } else {
    binds.forEach((b) => {
      const srcDesc = b.source_kind === "run_input"
        ? "[基础原料] " + esc(b.key)
        : (b.from_phase_id
          ? '<span class="hs-link" data-select-phase="' + esc(b.from_phase_id) + '">← ' + esc(b.from_label + "." + b.key) + "</span>"
          : esc(b.from_label + "." + b.key));
      h += "<span>" + esc(b.slot) + "</span><span>" + srcDesc + "</span>";
    });
  }
  h += "</div>";

  h += '<div class="hs-sec2">INTRA-NODE HTN WORKER DAG · 阶段内 Pod 并行与汇合工序图（点卡片进入 Pod）</div>' + workerDagSVG(M, ph);

  const seen = new Map();
  (M.workers || []).filter((w) => w.phase_id === ph.phase_id).forEach((w) => {
    (w.mount_files || []).forEach((mf) => { if (!seen.has(mf.path)) seen.set(mf.path, mf); });
  });
  if (seen.size) {
    h += '<div class="hs-sec2">VERIFIER &amp; MOUNTED FILES · 验收脚本与只读挂载内容</div>';
    [...seen.values()].forEach((mf) => {
      const isVer = mf.path.includes("/spec/");
      h += '<details class="hs-code-fold"' + (isVer ? " open" : "") + "><summary>" +
        esc((isVer ? "确定性验收脚本 · " : "挂载文件 · ") + mf.path + " (" + mf.size + " B)") + "</summary>" +
        '<pre class="hs-code">' + esc(mf.preview || "（二进制或超大文件，未内联展开）") + "</pre></details>";
    });
  }
  return h;
}

export function detailHTML(M, selTarget, tick) {
  const { phases } = enrichGraph(M);
  if (selTarget && String(selTarget).startsWith("phase:")) {
    const pid = String(selTarget).slice(6);
    const ph = phases.find((p) => p.phase_id === pid) || findPhase(M, pid);
    if (ph) return phaseDetailHTML(M, ph, tick);
  }
  const w = findWorker(M, selTarget) || findWorker(M, M.follow_target);
  if (!w) return runTree(M) + '<div class="hs-pane-hdr"><span><span class="hs-zone-num">③ INSPECTOR</span> 详情检视</span></div><span class="dim">（选中上方工件节点或左侧 Worker Pod 查看详情）</span>';
  const ph = phases.find((p) => p.phase_id === w.phase_id) || findPhase(M, w.phase_id);
  const subs = (M.workers || []).filter((c) => c.parent_worker_id === w.worker_id);

  let h = '<div class="hs-pane-hdr"><span><span class="hs-zone-num">③ INSPECTOR</span> Pod 沙箱与容器详情</span>' +
    (ph ? '<span class="hs-link" data-select-phase="' + esc(ph.phase_id) + '">查看所属阶段契约 &rarr;</span>' : "") + "</div>";
  h += '<div class="hs-dhead"><div class="hs-dtitle"><span class="' + cls(w.status) + '">' + glyph(w.status, tick) + "</span> " +
    (ph ? dispWithCode(ph.alias, ph.title) + " / " : "") + dispWithCode(w.alias, w.title) + "</div></div>";

  h += briefPanel(M, ph, w.agents || []);
  const stTone = w.status === "failed" ? " err" : w.status === "running" ? " warn" : w.status === "done" ? " ok" : w.status === "not_applied" ? " draft" : "";
  h += '<div><span class="hs-chip' + stTone + '">' +
    esc(w.status === "not_applied" ? "not_applied · 草案未执行" : w.status) + "</span>" +
    '<span class="hs-chip">depth≤' + w.quota.rem_depth + "/" + w.quota.max_depth + "</span>" +
    '<span class="hs-chip">join:' + esc(w.child_join) + "</span>";
  if (w.budget_exceeded) h += '<span class="hs-chip err">配额触顶</span>';
  if (w.conflicts && w.conflicts.length) h += '<span class="hs-chip err">Git 冲突 ×' + w.conflicts.length + "</span>";
  h += "</div>";

  if ((w.agents || []).length) {
    h += '<div class="hs-sec2">POD COLLABORATION GRAPH · 容器分支隔离与合并路由图</div>' + podCollabSVG(w);
  }

  h += '<div class="hs-sec2">CONTAINERS · POD 内 AGENT 容器规格与状态</div><div class="hs-kv">';
  (w.agents || []).forEach((ag) => {
    const mdl = ag.model ? "/" + ag.model : "";
    const htools = (ag.host_tools && ag.host_tools.length) ? " · host=[" + ag.host_tools.join(",") + "]" : "";
    const prims = (ag.primitives && ag.primitives.length) ? " · prim=[" + ag.primitives.join(",") + "]" : "";
    const wpaths = ag.write_paths ? (" · write=" + (ag.write_paths.length ? ag.write_paths.join(",") : "[]只读")) : "";
    const ioDesc = ((ag.io_inputs && ag.io_inputs.length) || (ag.io_outputs && ag.io_outputs.length))
      ? " · io(" + (ag.io_inputs || []).join(",") + " → " + (ag.io_outputs || []).join(",") + ")" : "";
    const mail = ag.inbox_pending > 0 ? " · 待收信 " + ag.inbox_pending : "";
    const tail = ag.last_error ? " · ✖ " + ag.last_error : (ag.last_summary ? " · " + ag.last_summary : "");
    h += "<span>" + dispWithCode(ag.alias, ag.name) + "</span><span>[" + esc(ag.phase) + "] " + esc(ag.backend + mdl) +
      " · branch <b>" + esc(ag.mount_branch) + "</b>" + esc(htools + prims + wpaths + ioDesc + mail + tail) + "</span>";
  });
  h += "</div>";

  (w.agents || []).filter((ag) => ag.instructions && ag.instructions.trim()).forEach((ag) => {
    h += '<details class="hs-code-fold"><summary>展开 Agent 指令正文 · ' + esc(disp(ag.alias, ag.name) + " (" + ag.name + " @" + ag.mount_branch + ")") +
      '</summary><pre class="hs-code">' + esc(ag.instructions.trim()) + "</pre></details>";
  });

  const allTurns = [];
  (w.agents || []).forEach((ag) => {
    (ag.turns || []).forEach((tr) => allTurns.push({ ag, tr }));
  });
  if (allTurns.length) {
    h += '<div class="hs-sec2">TURN RECORDS · 逐轮输入提示词与工具事件流（中央存储）</div>';
    allTurns.forEach(({ ag, tr }) => {
      const agTitle = disp(ag.alias, ag.name);
      const tokTxt = tr.usage && tr.usage.tokens != null ? " · tokens=" + tr.usage.tokens : "";
      const tcTxt = tr.usage && tr.usage.tool_calls != null ? " · tools=" + tr.usage.tool_calls : "";
      const note = tr.error ? " · ✖ " + tr.error : (tr.summary ? " · " + tr.summary : "");
      if (tr.input_preview) {
        h += '<details class="hs-code-fold"><summary>' +
          esc(agTitle + " · 第 " + tr.seq + " 轮输入提示词 [" + tr.phase + "] (" + tr.input_size + " B)" + tokTxt + tcTxt + note) +
          '</summary><pre class="hs-code">' + esc(tr.input_preview) + "</pre></details>";
      }
      if (tr.events_preview) {
        h += '<details class="hs-code-fold"><summary>' +
          esc(agTitle + " · 第 " + tr.seq + " 轮工具与回复事件流 (" + (tr.events_size || 0) + " B)") +
          '</summary><pre class="hs-code">' + esc(tr.events_preview) + "</pre></details>";
      }
    });
  }

  h += '<div class="hs-sec2">QUOTA &amp; COST · 守恒预算与真实消耗</div><div class="hs-kv">' +
    "<span>耗时</span><span>" + fmtDur(w.duration_s) + "</span>" +
    "<span>Tokens</span><span>" + fmtNum(w.usage.tokens) + " / " + w.quota.max_tokens + "</span>" +
    "<span>Provider</span><span>" + fmtNum(w.usage.provider_calls) + " (剩余可分配 " + w.quota.rem_provider_calls + ")</span>" +
    "<span>ToolCall</span><span>" + fmtNum(w.usage.tool_calls) + "</span></div>";
  h += budgetBar("Provider 预算", w.usage.provider_calls, w.quota.max_provider_calls);
  h += budgetBar("ToolCall 预算", w.usage.tool_calls, w.quota.max_tool_calls);

  h += '<div class="hs-sec2">WANTED · 任务契约与输入</div><div class="hs-kv">' +
    "<span>Pod 目标</span><span>" + esc(w.goal || "—") + "</span>" +
    "<span>输入产物</span><span>" + (w.inputs.length ? esc(w.inputs.join(" · ")) : "—") + "</span>";
  if (ph && ph.required_outputs.length) {
    h += "<span>阶段契约</span><span>" + esc(ph.required_outputs.join(" · ")) +
      (ph.verifier ? " (verifier: " + esc(ph.verifier) + ")" : "") + "</span>";
  }
  if (w.mounts && w.mounts.length) {
    h += "<span>Pod 挂载卷</span><span>" + esc(w.mounts.join(" · ")) + "</span>";
  }
  h += "</div>";

  (w.mount_files || []).filter((mf) => mf.preview).forEach((mf) => {
    h += '<details class="hs-code-fold"><summary>展开挂载脚本/配置源码 · ' + esc(mf.path + " (" + mf.size + " B)") +
      '</summary><pre class="hs-code">' + esc(mf.preview) + "</pre></details>";
  });

  const phPeers = (M.workers || []).filter((it) => it.phase_id === w.phase_id);
  const wAliasMap = new Map(phPeers.map((it) => [it.title, disp(it.alias, it.title)]));
  const depDisp = (w.depends_on || []).map((d) => wAliasMap.get(d) || d);
  const parDisp = w.parent_title ? (wAliasMap.get(w.parent_title) || w.parent_title) : null;
  h += '<div class="hs-sec2">RELATIONS · 树拆解与同层依赖</div><div class="hs-kv">' +
    "<span>所属阶段</span><span>" + (ph ? dispWithCode(ph.alias, ph.title) : "—") + "</span>" +
    "<span>父 Worker</span><span>" + esc(parDisp || "—（根任务）") + "</span>" +
    "<span>同层前置</span><span>" + (depDisp.length ? esc(depDisp.join(" · ")) : "—（无前置，可并行）") + "</span>" +
    "<span>子任务树</span><span>" + (subs.length ? esc(subs.map((s) => disp(s.alias, s.title)).join(" · ")) : "—") + "</span>" +
    "<span>Git 分支</span><span>" + esc((w.branches || ["main"]).join(" · ")) + "</span></div>";

  h += '<div class="hs-sec2">RESULTS &amp; MEMORY INDEX · 产物与记忆索引</div><div class="hs-kv">' +
    "<span>已封板输出</span><span>" + (w.outputs.length ? esc(w.outputs.join(" · ")) : "—") + "</span>";
  if (w.failure_reason) h += '<span>失败原因</span><span class="err">' + esc(w.failure_reason) + "</span>";
  if (w.conflicts && w.conflicts.length) h += '<span>合并冲突</span><span class="err">' + esc(w.conflicts.join(" ; ")) + "</span>";
  const mems = w.memories || [];
  h += "<span>Memory 索引</span><span>" + (mems.length
    ? mems.map((m) => "[" + esc(m.tag) + "] " + esc(m.summary)).join(" | ")
    : "—（暂无记忆条目）") + "</span></div>";
  return h;
}

export function logsPaneHTML(M, selTarget) {
  const w = findWorker(M, selTarget) || findWorker(M, M.follow_target);
  if (!w) return "";
  const ls = (M.logs && M.logs[w.worker_id]) || [];
  return '<div class="hs-pane-hdr"><span><span class="hs-zone-num">④ EVENTS</span> 实时事件流</span></div>' +
    '<div class="dim">' + dispWithCode(w.alias, w.title) + '</div><div class="hs-logs">' +
    (ls.length
      ? ls.map((l) => '<div class="' + (l.level === "err" ? "err" : l.level === "ok" ? "ok" : "dim") + '">' +
          '<span class="dim">#' + l.seq + "</span> " + esc(l.text) + "</div>").join("")
      : '<span class="dim">（暂无事件）</span>') + "</div>";
}

// Browser bootstrap (skipped automatically when imported under `node --test`)
if (typeof document !== "undefined") {
  let currentRunId = "", followOn = true, selTarget = null, dagDir = "LR", metrics = null, lastMetricsJson = "", tick = 0, pollTimer = 0, inflight = false;
  const $ = (s) => document.querySelector(s);
  const setStatus = (msg, kind) => {
    const el = $("#live-status");
    if (el) { el.textContent = msg; el.className = "live-status" + (kind ? " " + kind : ""); }
  };

  const pages = new Map();
  const foldKey = d => JSON.stringify([currentRunId, d.dataset.node, d.dataset.ref, d.dataset.version, d.dataset.events, d.querySelector("summary")?.textContent]);
  async function readFold(d) {
    if (!d.open || (!d.dataset.events && !d.dataset.ref)) return;
    const key = foldKey(d);
    if (!pages.has(key)) pages.set(key,{ text:"", next:0 });
    const page = pages.get(key);
    const pre = d.querySelector("pre");
    pre.textContent = page.text || "加载中…";
    if (page.busy || page.done) return;
    page.busy = true;
    try {
      const url = d.dataset.events
        ? "/trace/view/agents/" + encodeURIComponent(d.dataset.events) + "/events?cursor=" + page.next
        : "/trace/view/nodes/" + encodeURIComponent(d.dataset.node) + "/body?key=" + encodeURIComponent(d.dataset.ref) + (d.dataset.version ? "&version=" + encodeURIComponent(d.dataset.version) : "");
      const data = await getJson(url);
      page.text = d.dataset.events ? (page.text + data.text).slice(-262144) : data.text;
      page.done = !d.dataset.events || (data.source === "archive" && data.next === page.next);
      page.next = data.next;
      pre.textContent = page.text || "暂无内容";
    } catch (err) {
      pre.textContent = err.message;
    } finally {
      page.busy = false;
    }
  }
  document.addEventListener("toggle", e => {
    if (e.target.matches("details[data-events],details[data-ref]")) readFold(e.target);
  }, true);

  function captureViewState() {
    const folds = new Map();
    document.querySelectorAll("#hsBody details.hs-code-fold").forEach((d) => {
      const k = foldKey(d);
      if (k) folds.set(k, d.open);
    });
    return {
      folds,
      ovL: $(".hs-dag-wrap")?.scrollLeft || 0,
      ovT: $(".hs-dag-wrap")?.scrollTop || 0,
      lT: $(".hs-pane.l")?.scrollTop || 0,
      rT: $(".hs-pane.r")?.scrollTop || 0,
      r2T: $(".hs-pane.r2")?.scrollTop || 0,
    };
  }

  function restoreViewState(st) {
    if (!st) return;
    document.querySelectorAll("#hsBody details.hs-code-fold").forEach((d) => {
      const k = foldKey(d);
      if (k && st.folds.has(k)) d.open = st.folds.get(k);
    });
    if ($(".hs-dag-wrap")) { $(".hs-dag-wrap").scrollLeft = st.ovL; $(".hs-dag-wrap").scrollTop = st.ovT; }
    if ($(".hs-pane.l")) $(".hs-pane.l").scrollTop = st.lT;
    if ($(".hs-pane.r")) $(".hs-pane.r").scrollTop = st.rT;
    if ($(".hs-pane.r2")) $(".hs-pane.r2").scrollTop = st.r2T;
  }

  function render() {
    if (!metrics) return;
    const prev = captureViewState();
    tick = (tick + 1) % 1000;
    if (followOn) {
      if (metrics.run.status === "not_applied" && (metrics.phases || []).length) {
        selTarget = "phase:" + metrics.phases[0].phase_id;
      } else if (metrics.follow_target) {
        selTarget = metrics.follow_target;
      }
    }
    if (!selTarget) selTarget = metrics.follow_target;
    const descTxt = metrics.run.description ? (" · " + visClip(metrics.run.description, 68)) : "";
    $("#hsCombo").textContent = disp(metrics.run.alias, metrics.run.title || "未命名运行");
    $("#hsComboSub").textContent = (metrics.run.alias ? " (" + metrics.run.title + ")" : "") + " · 并发上限 " + metrics.run.max_parallel_pods + " Pods" + descTxt;
    $("#hsDone").textContent = metrics.run.node_settled + "/" + metrics.run.node_total;
    $("#hsClock").textContent = fmtDur(metrics.run.elapsed_s);
    $("#hsRun").textContent = metrics.run.status;
    const ap = (metrics.phases || []).find((p) => p.is_active);
    const fw = findWorker(metrics, selTarget);
    const fp = selTarget && String(selTarget).startsWith("phase:") ? findPhase(metrics, String(selTarget).slice(6)) : null;
    $("#hsPhaseInfo").textContent = "活动阶段：" + (ap ? disp(ap.alias, ap.title) : "—") + " · 当前检视：" + (fp ? ("阶段 " + disp(fp.alias, fp.title)) : (fw ? ("Pod " + disp(fw.alias, fw.title)) : "—"));
    const logW = fw || findWorker(metrics, metrics.follow_target);
    const hasLogs = Boolean(logW && ((metrics.logs && metrics.logs[logW.worker_id]) || []).length);
    $("#hsBody").innerHTML = overviewHTML(metrics, selTarget, dagDir) +
      '<div class="hs-cols three' + (hasLogs ? "" : " nologs") + '">' +
      '<div class="hs-pane l">' + treeHTML(metrics, selTarget, tick) + "</div>" +
      '<div class="hs-pane r">' + detailHTML(metrics, selTarget, tick) + "</div>" +
      '<div class="hs-pane r2">' + logsPaneHTML(metrics, selTarget) + "</div></div>";
    restoreViewState(prev);
  }

  async function getJson(url) {
    const r = await fetch(url, { headers: { Accept: "application/json" } });
    const j = await r.json().catch(() => null);
    if (!r.ok || !j || !j.ok) {
      const msg = (j && (j.message || (j.error && j.error.message))) || ("HTTP " + r.status);
      throw new Error(msg);
    }
    return j.result;
  }

  async function pull() {
    if (!currentRunId || inflight) return;
    inflight = true;
    try {
      const requested = currentRunId;
      const res = await getJson("/trace/view/runs/" + encodeURIComponent(requested) + "/trace");
      if (requested !== currentRunId) return;
      const snap = JSON.stringify(res.metrics);
      const unchanged = snap === lastMetricsJson && res.metrics.run.status !== "running";
      metrics = res.metrics;
      lastMetricsJson = snap;
      setStatus("实时 · seq " + (metrics.seq || 0), "ok");
      if (!unchanged) render();
      else document.querySelectorAll("details[data-events][open]").forEach(readFold);
    } catch (e) {
      setStatus("重试中：" + e.message, "err");
    } finally {
      inflight = false;
    }
  }

  function selectRun(id) {
    if (!id || id === "__none__") return;
    currentRunId = id;
    pages.clear();
    selTarget = null;
    lastMetricsJson = "";
    followOn = true;
    if ($("#hsFollow")) $("#hsFollow").textContent = "跟随:开";
    metrics = null;
    $("#hsBody").innerHTML = '<div class="live-hint">加载中…</div>';
    pull();
    if (pollTimer) clearInterval(pollTimer);
    pollTimer = setInterval(pull, 1500);
  }

  async function loadRuns() {
    try {
      const res = await getJson("/trace/view/runs?limit=50");
      const runs = res.runs || [];
      const sel = $("#live-runs");
      sel.innerHTML = "";
      if (!runs.length) {
        const opt = document.createElement("option");
        opt.value = "__none__";
        opt.textContent = "（暂无运行记录）";
        opt.disabled = true;
        sel.appendChild(opt);
        $("#hsBody").innerHTML = '<div class="live-hint">当前尚无已提交的 Run。</div>';
        setStatus("空闲", "ok");
        return;
      }
      runs.forEach((r) => {
        const o = document.createElement("option");
        o.value = r.run_id;
        const when = (r.created_at || "").replace("T", " ").slice(5, 19);
        const rName = r.alias ? (r.alias + " (" + r.title + ")") : (r.title || "运行");
        o.textContent = rName + " [" + r.status + "] · 阶段 " + r.node_settled + "/" + r.node_total + (when ? " · " + when : "");
        sel.appendChild(o);
      });
      const qs = new URLSearchParams(location.search).get("run");
      const pick = currentRunId || qs || runs[0].run_id;
      if (!runs.some(r => r.run_id === pick)) sel.add(new Option(pick, pick));
      sel.value = pick;
      selectRun(pick);
    } catch (e) {
      setStatus("运行列表加载失败：" + e.message, "err");
    }
  }

  $("#live-refresh")?.addEventListener("click", loadRuns);
  $("#live-runs")?.addEventListener("change", (e) => selectRun(e.target.value));
  $("#hsFollow")?.addEventListener("click", (e) => {
    followOn = !followOn;
    e.target.textContent = "跟随:" + (followOn ? "开" : "关");
    render();
  });
  document.addEventListener("click", (e) => {
    if (!metrics) return;
    if (e.target.closest("summary")) return;
    const dirBtn = e.target.closest("[data-dag-dir]");
    if (dirBtn && dirBtn.dataset.dagDir) {
      dagDir = dirBtn.dataset.dagDir;
      render();
      return;
    }
    const cell = e.target.closest("[data-cell]");
    if (cell && cell.dataset.cell) {
      selTarget = cell.dataset.cell;
      followOn = false;
      $("#hsFollow").textContent = "跟随:关";
      render();
      return;
    }
    const wr = e.target.closest("[data-worker]");
    if (wr && wr.dataset.worker) {
      selTarget = wr.dataset.worker;
      followOn = false;
      $("#hsFollow").textContent = "跟随:关";
      render();
      return;
    }
    const ph = e.target.closest("[data-select-phase]");
    if (ph && ph.dataset.selectPhase) {
      selTarget = "phase:" + ph.dataset.selectPhase;
      followOn = false;
      $("#hsFollow").textContent = "跟随:关";
      render();
      return;
    }
  });

  loadRuns();
}
