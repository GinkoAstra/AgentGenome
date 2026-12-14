import {NODE_COPY, NODE_ORDER, RunModel, FINAL_CLEAN} from "./simulation.mjs";

const $ = selector => document.querySelector(selector);
const all = selector => [...document.querySelectorAll(selector)];
const paths = {
  globe:"M22 12a10 10 0 1 1-20 0 10 10 0 1 1 20 0ZM2 12h20M12 2c-6 5-6 15 0 20 6-5 6-15 0-20Z",
  external:"M6 18 18 6M7 6h11v11", right:"M3 12h17m-7-7 7 7-7 7",
  menu:"M3 6h18M3 12h18M3 18h18", play:"M6 4 20 12 6 20Z", pause:"M8 5v14m8-14v14",
  branch:"M6 3v12m0 0c0-7 12-2 12-9M9 18a3 3 0 1 1-6 0 3 3 0 1 1 6 0ZM21 5a3 3 0 1 1-6 0 3 3 0 1 1 6 0Z",
  workflow:"M3 3h7v7H3zM14 14h7v7h-7zM6 10v5a3 3 0 0 0 3 3h5M14 6h7m-3-3 3 3-3 3",
  reset:"M3 4v6h6M3 10a9 9 0 1 1 1 6",history:"M3 4v6h6M3 10a9 9 0 1 1 1 6m8-9v5l3 2",
  step:"M5 5 16 12 5 19ZM19 5v14", info:"M22 12a10 10 0 1 1-20 0 10 10 0 1 1 20 0ZM12 11v5M12 7v.25",
  file:"M5 2h9l5 5v15H5zM14 2v6h5M9 13h6M9 17h4",
  outline:"M3 4h18v16H3ZM3 9h18M9 9v11", hand:"M7 13V5a1.5 1.5 0 0 1 3 0v6-8a1.5 1.5 0 0 1 3 0v8-6a1.5 1.5 0 0 1 3 0v7-4a1.5 1.5 0 0 1 3 0v7a7 7 0 0 1-13 4l-4-7q1-3 5 1Z",
  check:"M12 2 3 6v6q1 7 9 10 8-3 9-10V6ZM8 12l3 3 5-6",
  terminal:"m4 5 7 7-7 7m9 0h8", database:"M3 6c0-5 18-5 18 0s-18 5-18 0v12c0 5 18 5 18 0V6M3 12c0 5 18 5 18 0",
  profile:"M4 19v-5M12 19V5M20 19V9", clean:"M10 3q1 8 8 9-7 1-8 9-1-8-8-9 7-1 8-9ZM19 2v6m-3-3h6",
  box:"m12 2 9 5v10l-9 5-9-5V7L12 2Zm0 20V12L3 7m9 5 9-5M8 5l9 5",
  copy:"M9 9h12v12H9zM15 6V3H3v12h3", tick:"m5 12 5 5L20 7",
  github:"M12 .8a11.6 11.6 0 0 0-3.7 22.6c.6.1.8-.3.8-.6v-2.2c-3.3.7-4-1.4-4-1.4-.5-1.4-1.3-1.7-1.3-1.7-1.1-.7.1-.7.1-.7 1.2.1 1.8 1.2 1.8 1.2 1.1 1.8 2.8 1.3 3.5 1 .1-.8.4-1.3.7-1.6-2.6-.3-5.4-1.3-5.4-5.8 0-1.3.5-2.4 1.3-3.2-.2-.3-.6-1.5.1-3.2 0 0 1-.3 3.3 1.2a12 12 0 0 1 5.9 0c2.3-1.5 3.2-1.2 3.2-1.2.7 1.7.3 2.9.2 3.2.8.8 1.2 1.9 1.2 3.2 0 4.5-2.7 5.5-5.4 5.8.5.4.8 1.1.8 2.2v3.2c0 .3.2.7.8.6A11.6 11.6 0 0 0 12 .8Z"
};
function icon(key) {
  const solid = ["github","play"].includes(key);
  return `<svg width="18" height="18" viewBox="0 0 24 24" aria-hidden="true" fill="${solid?"currentColor":"none"}" stroke="${solid?"none":"currentColor"}" stroke-linecap="round" stroke-linejoin="round" stroke-width="1.8"><path d="${paths[key]}"/></svg>`;
}
all("[data-icon]").forEach(el => {el.innerHTML = icon(el.dataset.icon);});
let zh = new URLSearchParams(location.search).get("lang") === "zh";
const t = (en,cn) => zh ? cn : en;
const labels = all("[data-zh]").map(el=>[el,el.textContent]);

const nodes = [
  ["database","Input","输入","固定本次使用的工作流和六条原始记录。"],
  ["clean","Clean","清洗","统一邮箱格式，剔除无效地址和重复项。"],
  ["check","Verify","校验","独立重算清洗结果，检查每一条记录的去向。"],
  ["profile","Profile","统计","读取已通过检查的清洗结果，按域名统计联系人。"],
  ["check","Verify","校验","重新计算总数和域名分布，核对提交的统计结果。"],
  ["box","Deliver","交付","导出两份已通过检查的文件和对应的验收记录。"]
];
const states = {
  idle:["Queued","待执行"],active:["Running","运行中"],accepted:["Passed","已通过"],
  review:["In review","待校验"],revise:["Revise","需修订"]
};
const kinds = {definition:"定义",input:"输入",execution:"执行",candidate:"候选",accepted:"验收",revise:"修订",delivery:"交付"};
const translations = {
  "00:00":["工作流已编译","编译器检查清洗与统计之间的依赖关系。"],
  "00:01":["锁定 6 条原始记录","本次运行使用固定的联系人快照，后续文件修改不会影响结果。"],
  "00:02":["开始清洗联系人","统一邮箱格式，查找重复项和无效地址。"],
  "00:08":["提交第一轮清洗结果","清洗结果已提交，统计步骤等待独立校验通过。"],
  "00:11":["清洗结果通过","共 3 条有效记录、2 条无效记录、1 条重复记录。下游可以读取 clean.json。"],
  "00:12":["开始第二轮清洗","输入保持不变，按反馈修正重复计数。"],
  "00:14":["提交第二轮清洗结果","新的计数已提交，首轮候选及退回记录仍可查看。"],
  "00:15":["第二轮验收通过","校验程序从原始输入重算数据后，确认修订后的计数正确。"],
  "00:16":["开始统计域名","读取已经通过验收的 clean.json。"],
  "00:21":["提交统计结果","共 3 位联系人，来自 1 个域名。"],
  "00:23":["统计结果通过","校验程序独立计算总数和各域名计数，两项均已通过。"],
  "00:24":["两份文件已就绪","清洗后的联系人和域名统计都可以导出。"]
};
function copyFor(event) {
  if (!zh) return [event.title,event.description];
  return event.kind==="revise" ? ["重复项计数有误","第一轮漏掉一条重复记录。计数应为 1，修改通过前暂停后续统计。"] : translations[event.at];
}
function filename(event) {
  if (!event?.artifact) return t("Run notes","运行说明");
  if (event.kind==="input") return "contacts.json";
  if (event.kind==="revise") return "review.json";
  if (event.kind==="delivery") return "clean.json + profile.json";
  return event.node.startsWith("profile") ? "profile.json" : "clean.json";
}

const model = new RunModel();
let timer, selectedNode;
const graph = $("#graph");
const historyList = $("#timeline");
NODE_ORDER.forEach((id,i)=>{
  const b=document.createElement("button");
  b.type="button";
  b.className="graph-node";
  b.dataset.node=id;
  b.innerHTML=icon(nodes[i][0])+"<strong></strong><small></small>";
  b.onclick=()=>{stop();selectedNode=id;render();};
  graph.append(b);
});

function render() {
  const snap=model.snapshot(), event=snap.currentEvent;
  const current=selectedNode || event?.node || NODE_ORDER[0];
  const status = snap.complete ? t("Delivered","已交付") : event?.kind==="revise" ?
    t("Revision requested","退回修订") : timer ? t("Playing","播放中") :
    event ? t("Paused","已暂停") : t("Ready","就绪");
  $("#run-status").textContent=status;
  $("#run-status").dataset.state=snap.complete?"accepted":event?.kind==="revise"?"revise":"active";
  $("#step-count").textContent=`${snap.cursor} / ${snap.total}`;
  $("#event-time").textContent=event?.at || "00:00";
  $("#event-range").max=snap.total;
  $("#event-range").value=snap.cursor;
  $("#play-button").innerHTML=icon(timer?"pause":snap.complete?"reset":"play")+
    (timer?t("Pause","暂停"):snap.complete?t("Replay","重播"):t("Play","播放"));
  $("#step-button").disabled=snap.complete;
  all(".scenario-button").forEach(b=>b.setAttribute("aria-pressed",b.dataset.scenario===model.scenario));
  all(".graph-node").forEach((b,i)=>{
    const id=NODE_ORDER[i], state=snap.nodes[id];
    b.dataset.state=state;
    b.setAttribute("aria-pressed",current===id);
    b.querySelector("strong").textContent=t(nodes[i][1],nodes[i][2]);
    b.querySelector("small").textContent=t(...states[state]);
  });
  $("#node-info p").textContent=t(NODE_COPY[current].text,nodes[NODE_ORDER.indexOf(current)][3]);
  model.events.forEach((e,i)=>{
    let li=historyList.children[i];
    if (!li) {
      li=document.createElement("li");
      li.innerHTML='<button type="button"><time></time><span></span></button>';
      li.firstChild.onclick=()=>seek(i+1);
      historyList.append(li);
    }
    const button=li.firstChild;
    button.querySelector("time").textContent=e.at;
    button.querySelector("span").textContent=copyFor(e)[0];
    button.setAttribute("aria-current",i+1===snap.cursor?"step":"false");
    button.className=i>=snap.cursor?"future":"";
    if (i+1===snap.cursor) {
      const top=li.offsetTop;
      if (top<historyList.scrollTop || top+li.offsetHeight>historyList.scrollTop+historyList.clientHeight)
        historyList.scrollTop=top-55;
    }
  });
  while (historyList.children.length>snap.total) historyList.lastChild.remove();
  if(!event) historyList.scrollTop=0;
  const [title,description]=event?copyFor(event):[t("Six contacts, two checks","六条数据，两次验收"),t("Play the simulation or choose an event to see the input, check and output for each step.","播放演示或选择右侧事件，查看每一步的输入、验收与交付结果。")];
  $("#event-kind").textContent=event?t(event.kind,kinds[event.kind]):t("Overview","概览");
  $("#event-kind").dataset.state=event?.kind;
  $("#event-title").textContent=title;
  $("#event-description").textContent=description;
  $("#artifact-name").textContent=filename(event);
  const payload=event?.artifact || t("No file was produced at this step.","这一步没有生成文件。");
  if($("#artifact-content").textContent!==payload) {
    $("#artifact-content").textContent=payload;
    $("#artifact-content").scrollTop=0;
  }
}

function stop(){clearInterval(timer);timer=null;}
function seek(n){stop();selectedNode=null;model.seek(n);render();}
function next(){selectedNode=null;model.step();if(model.complete)stop();render();}
function play(){timer=setInterval(next,Number($("#speed-select").value));}
$("#play-button").onclick=()=>{
  if(timer){stop();render();return;}
  if(model.complete)model.reset();
  play();next();
};
$("#reset-button").onclick=()=>seek(0);
$("#step-button").onclick=()=>seek(Math.min(model.cursor+1,model.events.length));
$("#event-range").oninput=e=>seek(Number(e.target.value));
$("#speed-select").onchange=()=>{if(timer){stop();play();}};
all("[data-scenario]").forEach(b=>b.onclick=()=>{
  model.reset(b.dataset.scenario);
  seek(model.scenario==="revision"?5:4);
});
$("#demo-link").onclick=()=>{stop();model.reset();play();next();};
document.addEventListener("visibilitychange",()=>{if(document.hidden){stop();render();}});
const examples = {
  graph:["genome.yaml","A dependency you can inspect.","看得见的依赖关系。","The profile step consumes clean.json only after the first check passes. This excerpt omits the worker definitions.","统计步骤只使用已通过校验的 clean.json。这段示例省略了工作单元的定义。",`apiVersion: agentgenome.io/v1
kind: Genome
metadata: { name: clean-and-profile }
spec:
  nodes:
    - id: clean
      contract:
        requiredOutputs: [contacts]
        verifier: spec/verify_clean.py
      # … workers
    - id: profile
      dependencies: [clean]
      inputs:
        contacts: { fromNode: clean, key: contacts }
      # … contract and workers`],
  contract:["spec/verify_clean.py","One wrong count stops the run.","一个漏计就会暂停流程。","Recompute the expected result from the source. This part of the verifier compares the audit and the actual rows before accepting a candidate.","先从原始输入重算期望结果。校验脚本的这一段同时核对计数和清洗后的记录。",`def verify(candidate, expected):
    audit = candidate["audit"]
    if audit != expected["audit"]:
        raise SystemExit("Check the audit counters")

    if candidate["rows"] != expected["rows"]:
        raise SystemExit("Check the cleaned rows")`],
  output:["clean.json","Six rows, all accounted for.","六条输入，逐条有据。","Three contacts remain. Two addresses were invalid and one was a duplicate. The next step can now count domains.","三条有效，两条无效，一条重复。下游现在可以根据有效记录统计域名。",FINAL_CLEAN]
};
let activeTab="graph";
function tab(key){
  activeTab=key;
  const [file,en,cn,desc,zhDesc,source]=examples[key];
  $("#code-file").textContent=file;
  $("#code-title").textContent=t(en,cn);
  $("#code-notes").textContent=t(desc,zhDesc);
  $("#code-content").textContent=source;
  $("#code-panel").setAttribute("aria-labelledby","tab-"+key);
  for(const b of all("[data-code]")){
    const selected=b.dataset.code===key;
    b.setAttribute("aria-selected",selected);
    b.tabIndex=selected?0:-1;
  }
}
all("[data-code]").forEach((b,i,tabs)=>{
  b.onclick=()=>tab(b.dataset.code);
  b.onkeydown=e=>{
    const k={ArrowRight:(i+1)%tabs.length,ArrowLeft:(i+tabs.length-1)%tabs.length,Home:0,End:tabs.length-1}[e.key];
    if(k===undefined)return;
    e.preventDefault();tabs[k].focus();tabs[k].click();
  };
});

const layers=[
  ["protocol","outline","Package","工作流包","Define the work.","定义要交付的结果。","A package combines a workflow, agent instructions, scripts and example inputs. The compiler resolves references and validates the graph.","工作流包包含流程定义、智能体指令、脚本和样例。编译器解析引用并检查依赖图。","genome.yaml → Graph","genome.yaml → 运行图"],
  ["api","database","API server","状态服务","Keep a shared record.","共享同一份记录。","The API stores requested work and reported status separately. Each update checks permissions and the current revision.","API 分别存储工作请求和执行状态。每次写入都校验权限和版本。","Spec / Status","期望状态 / 执行状态"],
  ["scheduler","branch","Scheduler","调度器","Decide what runs next.","决定下一步。","The scheduler checks dependencies, available capacity and review results. A failed check can send a task back for a bounded revision.","调度器检查依赖、可用容量和验收结果。需要修订时，按声明的次数上限回到指定步骤。","Inputs → Decisions","输入 → 决策"],
  ["controller","workflow","Controller","控制器","Prepare the workspace.","准备执行环境。","The controller stages inputs and mounts, starts assigned work and reports changes back to the API.","控制器准备输入与挂载，启动已分配的任务，并将执行状态同步回 API。","Assignment → Workspace","分配 → 工作区"],
  ["backend","terminal","Runtime","运行时","Run scripts and agents.","运行脚本与智能体。","The local runtime starts and resumes agents. Deterministic scripts run directly, without a model call.","本地运行时启动和恢复智能体。确定性脚本直接执行，无需调用模型。","Start / Send / Stop / Exit","启动 / 发送 / 停止 / 退出"],
  ["trace","history","Trace","运行追踪","Inspect the evidence.","查看执行依据。","A read-only view brings together the plan, decisions, events and artifacts. Opening it leaves a running workflow untouched.","只读视图汇集计划、判决、事件和产物。查看页面不会改变运行状态。","Run → Events → Artifacts","运行 → 事件 → 产物"]
];
let activeLayer=0;
function layer(index){
  activeLayer=index;
  const [,key,,,title,cn,desc,zhDesc,flow,zhFlow]=layers[index];
  $("#layer-icon").innerHTML=icon(key);
  $("#layer-title").textContent=t(title,cn);
  $("#layer-text").textContent=t(desc,zhDesc);
  $("#layer-boundary").textContent=t(flow,zhFlow);
  all("[data-layer]").forEach((b,i)=>{
    b.setAttribute("aria-pressed",index===i);
    b.querySelector("span").textContent=t(layers[i][2],layers[i][3]);
  });
}
layers.forEach(([id],i)=>{
  const b=document.createElement("button");
  b.dataset.layer=id;
  b.innerHTML=`<small>0${i+1}</small><span></span>${icon("right")}`;
  b.onclick=()=>layer(i);
  $("#layers").append(b);
});
const copyTimers=new Map();
function labelCopy(button){
  button.innerHTML=icon("copy")+t("Copy","复制");
}
all(".copy").forEach(button=>button.onclick=async()=>{
  const target=$(button.id==="copy-code"?"#code-content":"#install-commands");
  try {
    await navigator.clipboard.writeText(target.textContent);
    button.textContent=t("Copied","已复制");
  } catch {
    const range=document.createRange();
    range.selectNodeContents(target);
    const sel=getSelection();sel.removeAllRanges();sel.addRange(range);
    button.textContent=t("Text selected","已选中文本");
  }
  clearTimeout(copyTimers.get(button));
  copyTimers.set(button,setTimeout(()=>labelCopy(button),1800));
});
function menu(open){
  $("#mobile").setAttribute("aria-expanded",open);
  $("#menu").classList.toggle("open",open);
}
$("#mobile").onclick=()=>menu(!$("#menu").classList.contains("open"));
document.addEventListener("click",e=>{if(!e.target.closest("#mobile"))menu(false);});
document.addEventListener("keydown",e=>{if(e.key==="Escape" && $("#menu").classList.contains("open")){menu(false);$("#mobile").focus();}});
function translate(){
  document.documentElement.lang=zh?"zh-CN":"en";
  document.title=t("AgentGenome — Verifiable AI workflows","AgentGenome · 可验证的智能体工作流");
  for(const [el,en] of labels)el.textContent=t(en,el.dataset.zh);
  all("[data-tip]").forEach(el=>{el.title=t(...el.dataset.tip.split("|"));el.setAttribute("aria-label",el.title);});
  all(".copy").forEach(labelCopy);
  tab(activeTab);layer(activeLayer);render();
}
$("#language").onclick=()=>{
  zh=!zh;
  translate();
  if(location.protocol!=="file:"){
    const url=new URL(location.href);
    url.searchParams.set("lang",zh?"zh":"en");
    history.replaceState(null,"",url);
  }
};
model.seek(4);
translate();

// A pair of twisted ribbons. Project each strip in depth order, including the rungs.
function drawHelix() {
  const canvas = $("#helix");
  const ctx = canvas.getContext("2d");
  if (!ctx) return;
  const dpr = Math.min(devicePixelRatio || 1, 2);
  const width = canvas.clientWidth, height = canvas.clientHeight;
  if (!width || !height) return;
  canvas.width = width * dpr;
  canvas.height = height * dpr;
  ctx.scale(dpr, dpr);
  ctx.translate(width * .49, height * .49);
  const scale = Math.min(width / 720, height / 565);
  ctx.scale(scale,scale);
  ctx.rotate(-.45);
  const strips = [];
  const point = (t, side, s = 0) => {
    const a = t * Math.PI * 2.44 - .75 + side * Math.PI + s * .39;
    const radius = 109 + s * 10 + 20 * Math.sin(Math.PI * t);
    const z = radius * Math.sin(a);
    const d = 900 / (930 - z);
    return [(t - .5) * 636 * d, Math.cos(a) * radius * d, z];
  };
  const path = (a,b,c,d) => {
    ctx.beginPath();
    ctx.moveTo(a[0],a[1]);
    ctx.lineTo(b[0],b[1]);
    if (c) { ctx.lineTo(c[0],c[1]); ctx.lineTo(d[0],d[1]); ctx.closePath(); }
  };
  for (let i = 1; i < 40; i++) {
    const t = i / 40, a = point(t,0), b = point(t,1);
    strips.push({z: -38, paint() {
      path(a,b);
      ctx.strokeStyle = "rgba(64,131,255,.27)";
      ctx.lineWidth = 1.25;
      ctx.stroke();
    }});
  }
  for (let side = 0; side < 2; side++) {
    for (let i = 0; i < 210; i++) {
      const t = i / 210, u = (i+1)/210, z = point(t,side)[2];
      strips.push({z,paint(){
        const depth = (z + 136) / 272;
        const hue = 211 + 22 * side + 9 * Math.sin(8*t) + depth * 2;
        const fade = Math.min(1, t*10, (1-t)*10);
        path(point(t,side,-1),point(t,side,1),point(u,side,1),point(u,side,-1));
        ctx.fillStyle = `hsla(${hue},98%,${88-depth*23}%,${fade*.8})`;
        ctx.fill();
        for(let j=-18; j<=18; j++){
          const s = j/18;
          const a = point(t,side,s), b = point(u,side,s);
          const shine = Math.exp(-Math.pow((s-.55*Math.sin(t*9)) * 3.2,2));
          path(a,b);
          ctx.lineWidth = .7 + depth*.45;
          ctx.strokeStyle = `hsla(${hue+5*s},96%,${69-depth*34+shine*26}%,${fade*(.4+depth*.52)})`;
          ctx.stroke();
          if(i%4===0 && j%3===0) {
            ctx.fillStyle=`rgba(255,255,255,${.5+depth*.45})`;
            ctx.beginPath();
            ctx.arc(a[0],a[1],.65+.65*depth,0,2*Math.PI);
            ctx.fill();
          }
        }
      }});
    }
  }
  ctx.lineCap="round";
  strips.sort((a,b)=>a.z-b.z).forEach(strip=>strip.paint());
}
let drawFrame;
new ResizeObserver(() => {
  cancelAnimationFrame(drawFrame);
  drawFrame = requestAnimationFrame(drawHelix);
}).observe($("#helix"));
