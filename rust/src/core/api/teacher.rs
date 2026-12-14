//! Publisher-only Teacher projection and transactional external mail.
use super::*;
use crate::core::protocol::{ErrorCode, entities::*, ports::TeacherEffect};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Message {
    pub msg_id: String,
    pub action: String,
    pub node_id: Option<String>,
    pub agent_id: Option<String>,
    pub expected_revision: Option<u64>,
    pub payload: Option<Value>,
    pub kind: Option<String>,
    pub mode: Option<String>,
}

pub(crate) enum Delivery {
    Local(Value),
    Service(Box<Service>),
}
pub(crate) struct Service {
    pub url: reqwest::Url,
    pub capability: String,
    pub envelope: Value,
    run: Run,
    key: String,
    reserved: String,
    digest: String,
}

fn compact(s: &str) -> String {
    s.chars().take(120).collect()
}
impl CoreApi {
    pub(crate) fn teacher_brief(&self, id: &str) -> Result<Value> {
        let run = self.get_run(id)?;
        let mut gates = vec![];
        let mut agents = vec![];
        let mut undelivered = vec![];
        let mut missed = 0;
        let mut unconfirmed = vec![];
        let mut chosen = None;
        let mut usage = Usage::default();
        let mut latest = None;
        let mut children: BTreeMap<String, Vec<Run>> = BTreeMap::new();
        for r in self.list_runs(usize::MAX)? {
            if let Some(parent) = r.spec.parent_run_id.clone() {
                children.entry(parent).or_default().push(r)
            }
        }
        let mut tree = vec![run.clone()];
        while let Some(r) = tree.pop() {
            let nodes = self.list_nodes(&r.meta.id)?;
            for n in &nodes {
                if Self::gate_ready(&r, n, &nodes)
                    && let Some(prompt) = n
                        .status
                        .brief
                        .as_ref()
                        .filter(|b| b.status == BriefStatus::Blocked)
                        .map(|b| &b.summary)
                        .or_else(|| n.spec.start_gate.as_ref().map(|g| &g.prompt))
                    && gates.len() < 8
                {
                    gates.push(json!({"run_id":r.meta.id,"node_id":n.meta.id,"revision":n.meta.revision,"prompt":compact(prompt)}));
                }
                if r.meta.id == id
                    && let Some(b) = &n.status.brief
                    && chosen
                        .as_ref()
                        .is_none_or(|(at, _): &(String, ControlBrief)| at < &n.meta.updated_at)
                {
                    chosen = Some((n.meta.updated_at.clone(), b.clone()))
                }
            }
            if let Some(child) = children.remove(&r.meta.id) {
                tree.extend(child)
            }
        }
        for w in self.list_workers_by_run(id)? {
            for a in self.list_agents_by_worker(&w.meta.id)? {
                usage.accumulate(&a.status.usage);
                for (seq, msg_id) in &a.spec.teacher_unconfirmed {
                    if unconfirmed.len() < 8
                        && a.status.delivered_seq != *seq
                        && a.status.sync.as_ref().is_none_or(|v| v.input_seq != *seq)
                    {
                        unconfirmed
                            .push(json!({"agent_id":a.meta.id,"input_seq":seq,"msg_id":msg_id}));
                    }
                }
                missed += a.spec.teacher_undelivered.len();
                undelivered.extend(
                    a.spec
                        .teacher_undelivered
                        .iter()
                        .rev()
                        .take(8 - undelivered.len())
                        .cloned(),
                );
                if let Some(sync) = &a.status.sync {
                    if let Some(exit) = &sync.last_exit
                        && latest
                            .as_ref()
                            .is_none_or(|(at, _): &(i64, _)| *at < sync.state_since_ms)
                    {
                        latest = Some((sync.state_since_ms, exit.clone()));
                    }
                    if agents.len() < 8
                        && a.spec.desired == DesiredState::Running
                        && matches!(sync.state, ContainerState::Running | ContainerState::Idle)
                    {
                        agents.push(json!({"node_id":a.spec.node_id,"agent_id":a.meta.id,"state":sync.state,"input_seq":sync.input_seq,"queued":a.spec.teacher_queue.len()}));
                    }
                }
            }
        }
        let outputs: BTreeMap<_, _> = run
            .status
            .outputs
            .iter()
            .filter(|(k, v)| k.len() <= 128 && v.id.len() <= 160 && v.media_type.len() <= 100)
            .take(8)
            .collect();
        let brief = chosen
            .map(|(_, v)| v)
            .or_else(|| latest.as_ref().map(|(_, x)| x.output.brief.clone()));
        if let Some(b) = &brief {
            b.validate()?;
        }
        if usage == Usage::default() {
            usage = run.status.used_quota;
        }
        Ok(
            json!({"ok":true,"run_id":id,"phase":run.status.phase,"revision":run.meta.revision,"brief":brief,"usage":usage,"last_metrics":latest.map(|(_,x)|x.metrics),"outputs":outputs,"output_count":run.status.outputs.len(),"pending_gates":gates,"agents":agents,"undelivered":undelivered,"undelivered_count":missed,"unconfirmed":unconfirmed}),
        )
    }

    fn scoped_node(&self, root: &str, node_id: &str) -> Result<Run> {
        let node = self.get_node(node_id)?;
        let run = self.get_run(&node.spec.run_id)?;
        let mut current = run.clone();
        while current.meta.id != root {
            let parent = current
                .spec
                .parent_run_id
                .ok_or_else(|| Error::unauthorized("target outside run tree"))?;
            current = self.get_run(&parent)?;
            if current.status.phase.is_terminal()
                || current.spec.desired != DesiredRunState::Running
            {
                return Err(Error::invalid("inactive ancestor"));
            }
        }
        Ok(run)
    }

    pub(crate) fn teacher_message(
        &self,
        actor: &Actor,
        id: &str,
        msg: Message,
        owns: impl FnOnce(&str, &str) -> Result<Option<String>>,
    ) -> Result<Delivery> {
        if actor.role != Role::Publisher {
            return Err(Error::unauthorized("publisher required"));
        }
        if msg.msg_id.trim().is_empty()
            || msg.msg_id.len() > 96
            || msg.msg_id.chars().any(char::is_control)
        {
            return Err(Error::invalid("invalid msg_id"));
        }
        let raw = serde_json::to_vec(&msg).map_err(|e| Error::invalid(e.to_string()))?;
        if raw.len() > 8192 {
            return Err(Error::invalid("message too large"));
        }
        let digest = format!("{:x}", Sha256::digest(raw));
        let key = format!("teacher/{id}/{}", msg.msg_id);
        if let Some(raw) = self.repo.get_idempotency(&key)? {
            let cached: Value =
                serde_json::from_str(&raw).map_err(|_| Error::internal("bad channel receipt"))?;
            if cached["digest"] != digest {
                return Err(Error::new(
                    ErrorCode::IdempotencyConflict,
                    "msg_id reused with different arguments",
                ));
            }
            if cached["result"].is_null() {
                return Err(Error::new(
                    ErrorCode::ToolEffectUnknown,
                    "service request in flight or outcome unknown",
                ));
            }
            return Ok(Delivery::Local(cached["result"].clone()));
        }
        let run = match msg.node_id.as_deref() {
            Some(node) => self.scoped_node(id, node)?,
            None => self.get_run(id)?,
        };
        if run.status.phase.is_terminal() || run.spec.desired != DesiredRunState::Running {
            return Err(Error::invalid("inactive run"));
        }
        let finish = |effect: TeacherEffect<'_>, result: Value| -> Result<Delivery> {
            let receipt = json!({"digest":digest,"result":result}).to_string();
            if let Some(ev) = self.repo.teacher_effect(&run, &key, &receipt, effect)? {
                let _ = self.watch_tx.send(ev);
            }
            Ok(Delivery::Local(result))
        };
        if msg.action == "approve" {
            if msg.agent_id.is_some()
                || msg.payload.is_some()
                || msg.kind.is_some()
                || msg.mode.is_some()
            {
                return Err(Error::invalid(
                    "approve only accepts node_id and expected_revision",
                ));
            }
            let node = self.prepare_gate(
                actor,
                msg.node_id
                    .as_deref()
                    .ok_or_else(|| Error::invalid("missing node_id"))?,
                msg.expected_revision
                    .ok_or_else(|| Error::invalid("missing expected_revision"))?,
            )?;
            return finish(
                TeacherEffect::Approve(&node),
                json!({"ok":true,"msg_id":msg.msg_id,"node_id":node.meta.id,"run_id":run.meta.id,"gate_approved":true,"revision":node.meta.revision+1}),
            );
        }
        if msg.action != "send" || msg.expected_revision.is_some() {
            return Err(Error::invalid("expected send or explicit approve"));
        }
        let payload = msg
            .payload
            .ok_or_else(|| Error::invalid("missing payload"))?;
        let daemon = run.spec.workload_kind == WorkloadKind::Daemon;
        if !daemon && msg.node_id.is_none() && msg.agent_id.is_none() {
            return Err(Error::invalid("target node_id or agent_id required"));
        }
        let mut targets = vec![];
        for w in self.list_workers_by_run(&run.meta.id)? {
            if !w.spec.allocated
                || w.spec.desired != DesiredState::Running
                || w.status.phase.is_terminal()
                || w.spec.pending_merge.as_ref().is_some_and(|pm| pm.seal_pod)
                || self.get_node(&w.spec.node_id)?.status.phase != NodePhase::Running
                || msg.node_id.as_ref().is_some_and(|n| n != &w.spec.node_id)
            {
                continue;
            }
            for a in self.list_agents_by_worker(&w.meta.id)? {
                if a.spec.desired == DesiredState::Running
                    && msg.agent_id.as_ref().is_none_or(|i| i == &a.meta.id)
                    && (!daemon
                        || a.spec.service_endpoint.is_some()
                            && a.spec.service_endpoint == run.spec.policy.endpoint)
                    && a.status.sync.as_ref().is_some_and(|s| {
                        s.state == ContainerState::Running
                            || !daemon
                                && s.state == ContainerState::Idle
                                && s.last_exit.as_ref().is_some_and(|e| {
                                    e.code == 0
                                        && matches!(
                                            e.output.brief.status,
                                            BriefStatus::Ready | BriefStatus::Ok
                                        )
                                })
                    })
                {
                    targets.push((w.clone(), a))
                }
            }
        }
        let [(w, a)] = targets.as_mut_slice() else {
            return Err(Error::invalid("expected a unique active target"));
        };
        if daemon {
            let endpoint = run
                .spec
                .policy
                .endpoint
                .as_deref()
                .ok_or_else(|| Error::invalid("unregistered service"))?;
            let addr = WorkloadPolicy::service_address(endpoint)?;
            if !addr.ip().is_loopback() {
                return Err(Error::invalid("Teacher services must use loopback"));
            }
            let capability = owns(&a.meta.id, endpoint)?
                .ok_or_else(|| Error::invalid("service does not own its listener"))?;
            let mut url =
                reqwest::Url::parse(endpoint).map_err(|_| Error::invalid("invalid endpoint"))?;
            url.set_ip_host(addr.ip())
                .map_err(|_| Error::invalid("invalid service IP"))?;
            let envelope = json!({"msg_id":msg.msg_id,"from":{"machine_id":"local","caller_type":"teacher","caller_id":actor.actor_id},"kind":msg.kind.as_deref().unwrap_or("query"),"mode":msg.mode.as_deref().unwrap_or("exact"),"payload":payload,"reply_to":null});
            let reserved = json!({"digest":digest}).to_string();
            self.repo
                .teacher_effect(&run, &key, &reserved, TeacherEffect::Reserve)?;
            return Ok(Delivery::Service(Box::new(Service {
                url,
                envelope,
                capability,
                run,
                key,
                reserved,
                digest,
            })));
        }
        if !a.spec.keep_alive
            || a.spec.teacher_queue.len() >= 32
            || msg.kind.is_some()
            || msg.mode.is_some()
        {
            return Err(Error::invalid(
                "resumable agent and available queue required",
            ));
        }
        let summary = payload
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| payload.to_string());
        if summary.trim().is_empty() {
            return Err(Error::invalid("empty payload"));
        }
        let brief = ControlBrief {
            kind: BriefKind::Dispatch,
            status: BriefStatus::Ready,
            summary,
            checkpoints: vec![],
            action_hint: Some("teacher".into()),
            refs: vec![msg.msg_id.clone()],
        };
        brief.validate()?;
        a.spec.teacher_queue.push_back(brief);
        finish(
            TeacherEffect::Enqueue(w, a),
            json!({"ok":true,"msg_id":msg.msg_id,"run_id":run.meta.id,"agent_id":a.meta.id,"queued":true}),
        )
    }

    pub(crate) fn teacher_reply(&self, s: &Service, result: Value) -> Result<Value> {
        let receipt = json!({"digest":s.digest,"result":result}).to_string();
        self.repo
            .teacher_effect(&s.run, &s.key, &receipt, TeacherEffect::Reply(&s.reserved))?;
        Ok(result)
    }
}
