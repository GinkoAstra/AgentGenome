//! `StateRepository` implementation over `SqlitePool`.

mod entities_sql;

use crate::core::protocol::entities::{
    Agent, AgentSpec, AgentStatus, Node, Run, Worker, WorkerSpec, WorkerStatus,
};
use crate::core::protocol::model::now_rfc3339;
use crate::core::protocol::ports::{ControllerNode, StateRepository};
use crate::core::protocol::primitives::{DomainEvent, IntentRecord, MemoryEntry, MemoryQuery};
use crate::core::protocol::{Error, Result};
use crate::core::scheduler::{RunSnapshot, SpecPatch};
use crate::database::pool::{from_json, sql_err, to_json};
pub use entities_sql::SqliteRepository;
use entities_sql::{cas_update, cas_update_column, decode_pair, load_one};
use rusqlite::{OptionalExtension, params};

// Serialize admission with creation. A second declaration must never shadow a
// running provider in the scheduler's name -> URL map.
fn check_service_name(tx: &rusqlite::Transaction<'_>, run: &Run) -> Result<()> {
    use crate::core::protocol::entities::{DesiredRunState, WorkloadKind};
    if run.spec.workload_kind != WorkloadKind::Daemon
        || run.spec.policy.endpoint.is_none()
        || !matches!(
            run.spec.desired,
            DesiredRunState::Running | DesiredRunState::Paused
        )
        || run.status.phase.is_terminal()
    {
        return Ok(());
    }
    let occupied: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM runs WHERE run_id<>?1
         AND json_extract(spec_json,'$.workload_kind')='daemon'
         AND json_extract(spec_json,'$.graph_name')=?2
         AND json_extract(spec_json,'$.policy.endpoint') IS NOT NULL
         AND json_extract(spec_json,'$.desired')<>'draft'
         AND json_extract(status_json,'$.phase') NOT IN ('succeeded','failed','cancelled'))",
            params![run.meta.id, run.spec.graph_name],
            |row| row.get(0),
        )
        .map_err(sql_err)?;
    if occupied {
        return Err(Error::invalid(
            "service already deployed; stop it before redeploying",
        ));
    }
    Ok(())
}

fn insert_event(
    tx: &rusqlite::Transaction<'_>,
    run_id: &str,
    node_id: Option<&str>,
    worker_id: Option<&str>,
    agent_id: Option<&str>,
    kind: &str,
    summary: &str,
) -> Result<DomainEvent> {
    let created_at = now_rfc3339();

    tx.execute(
        "INSERT INTO events (run_id, node_id, worker_id, agent_id, kind, summary, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            run_id, node_id, worker_id, agent_id, kind, summary, created_at
        ],
    )
    .map_err(sql_err)?;
    let seq = tx.last_insert_rowid().max(0) as u64;
    Ok(DomainEvent {
        seq,
        run_id: run_id.to_string(),
        node_id: node_id.map(str::to_string),
        worker_id: worker_id.map(str::to_string),
        agent_id: agent_id.map(str::to_string),
        kind: kind.to_string(),
        summary: summary.to_string(),
        created_at,
    })
}

impl StateRepository for SqliteRepository {
    fn list_workers_by_controller(&self, id: &str) -> Result<(u64, Vec<Worker>)> {
        self.pool.read(|c|{
            let tx=c.unchecked_transaction().map_err(sql_err)?;
            let seq=tx.query_row("SELECT COALESCE(MAX(seq),0) FROM events",[],|r|r.get::<_,i64>(0)).map_err(sql_err)? as u64;
            let mut q=tx.prepare("SELECT worker_id,revision,created_at,updated_at,spec_json,status_json FROM workers WHERE json_extract(spec_json,'$.controller_id')=?1 ORDER BY worker_id").map_err(sql_err)?;
            let mut rows=q.query([id]).map_err(sql_err)?;
            let mut workers=Vec::new();
            while let Some(r)=rows.next().map_err(sql_err)?{
                let (meta,spec,status)=decode_pair(r.get(0).map_err(sql_err)?, r.get(1).map_err(sql_err)?, r.get(2).map_err(sql_err)?, r.get(3).map_err(sql_err)?, r.get(4).map_err(sql_err)?, r.get(5).map_err(sql_err)?)?;
                workers.push(Worker{meta,spec,status});
            }
            Ok((seq,workers))
        })
    }

    fn count_active_containers(&self) -> Result<usize> {
        self.pool.read(reserved)
    }

    fn teacher_effect(
        &self,
        run: &Run,
        key: &str,
        receipt: &str,
        effect: crate::core::protocol::ports::TeacherEffect<'_>,
    ) -> Result<Option<DomainEvent>> {
        use crate::core::protocol::ports::TeacherEffect::*;
        self.pool.write(|tx| {
            let id = &run.meta.id;
            if let Reply(reserved) = effect {
                let changed = tx.execute("UPDATE idempotency SET response_json=?1 WHERE idempotency_key=?2 AND response_json=?3",
                    params![receipt,key,reserved]
                ).map_err(sql_err)?;
                if changed != 1 {
                    return Err(Error::invalid("missing channel reservation"));
                }
                return Ok(None)
            }
            if tx.execute("INSERT OR IGNORE INTO idempotency(idempotency_key,response_json,created_at) VALUES(?1,?2,?3)",
                params![key,receipt,now_rfc3339()]
            ).map_err(sql_err)? != 1 {
                return Err(Error::new(crate::ErrorCode::IdempotencyConflict,"duplicate msg_id"))
            }
            let rev = tx.query_row("SELECT revision FROM runs WHERE run_id=?1",[id],|r|r.get::<_,i64>(0)).map_err(sql_err)? as u64;
            if rev!=run.meta.revision{return Err(Error::conflict(id,run.meta.revision,rev))}
            // Recheck ancestor liveness under the same writer lock as the target CAS.
            let mut parent = run.spec.parent_run_id.clone();
            while let Some(pid) = parent {
                let ancestor: Option<Option<String>> = tx.query_row(
                    "SELECT json_extract(spec_json,'$.parent_run_id') FROM runs WHERE run_id=?1 AND json_extract(spec_json,'$.desired')='running' AND json_extract(status_json,'$.phase') IN ('pending','running')",
                    [pid],|r|r.get(0)).optional().map_err(sql_err)?;
                parent = ancestor.ok_or_else(||Error::invalid("inactive ancestor"))?;
            }
            let event = match effect {
                Enqueue(w, a) => {
                    let rev = tx.query_row("SELECT revision FROM workers WHERE worker_id=?1 AND run_id=?2",
                        params![w.meta.id,id], |r|r.get::<_,i64>(0)).map_err(sql_err)? as u64;
                    if rev != w.meta.revision {
                        return Err(Error::conflict(&w.meta.id,w.meta.revision,rev));
                    }
                    let active: bool=tx.query_row(
                        "SELECT EXISTS(SELECT 1 FROM nodes WHERE node_id=?1 AND run_id=?2 AND json_extract(status_json,'$.phase')='running')",
                        params![w.spec.node_id,id],|r|r.get(0)).map_err(sql_err)?;
                    if !active {return Err(Error::invalid("inactive node"))}
                    cas_update_column(tx,"agents","agent_id","spec_json",&a.meta.id,a.meta.revision,&to_json(&a.spec)?)?;
                    insert_event(tx,id,Some(&a.spec.node_id),Some(&w.meta.id),Some(&a.meta.id),"agent_spec_updated","teacher_message")?
                }
                Approve(n) => {
                    cas_update_column(tx,"nodes","node_id","status_json",&n.meta.id,n.meta.revision,&to_json(&n.status)?)?;
                    insert_event(tx,id,Some(&n.meta.id),None,None,"node_gate_approved",&n.spec.name)?
                }
                Reserve=>return Ok(None),
                Reply(_)=>return Err(Error::invalid("unexpected channel reply")),
            };
            Ok(Some(event))
        })
    }
    fn apply_schedule(
        &self,
        snap: &RunSnapshot,
        patches: &[SpecPatch],
        limit: usize,
    ) -> Result<Vec<DomainEvent>> {
        self.pool.write(|tx|{
            let run=&snap.run.meta.id;
            let before=reserved(tx)?;
            // A changed observation invalidates the whole decision, even a read-only dependency.
            for (table,column,meta) in std::iter::once(("runs","run_id",&snap.run.meta))
                .chain(snap.nodes.iter().map(|n|("nodes","node_id",&n.meta)))
                .chain(snap.workers.iter().map(|w|("workers","worker_id",&w.meta)))
                .chain(snap.agents.iter().map(|a|("agents","agent_id",&a.meta))){
                let rev=tx.query_row(&format!("SELECT revision FROM {table} WHERE {column}=?1 AND run_id=?2"),params![meta.id,run],|r|r.get::<_,i64>(0)).map_err(sql_err)? as u64;
                if rev!=meta.revision{return Err(Error::conflict(&meta.id,meta.revision,rev));}
            }
            let mut out=Vec::new();
            for patch in patches{
                use SpecPatch::*;
                let ev=match patch{
                    Run(r,kind)=>{
                        cas_update_column(tx,"runs","run_id","status_json",run,r.meta.revision,&to_json(&r.status)?)?;
                        insert_event(tx,run,None,None,None,kind,&r.spec.graph_name)?
                    }
                    Node(n,kind)=>{
                        cas_update_column(tx,"nodes","node_id","status_json",&n.meta.id,n.meta.revision,&to_json(&n.status)?)?;
                        insert_event(tx,run,Some(&n.meta.id),None,None,kind,&n.spec.name)?
                    }
                    Spawn(w,agents)=>{
                        Self::insert_worker_tx(tx,w,agents)?;
                        insert_event(tx,run,Some(&w.spec.node_id),Some(&w.meta.id),None,"worker_spawned",&w.spec.local_id)?
                    }
                    Worker(w,why)=>{
                        cas_update_column(tx,"workers","worker_id","spec_json",&w.meta.id,w.meta.revision,&to_json(&w.spec)?)?;
                        if let Some(old)=snap.workers.iter().find(|old|old.meta.id==w.meta.id && old.spec.controller_id!=w.spec.controller_id){
                            out.push(insert_event(tx,run,Some(&w.spec.node_id),Some(&w.meta.id),None,"worker_unassigned",&old.spec.controller_id)?);
                        }
                        insert_event(tx,run,Some(&w.spec.node_id),Some(&w.meta.id),None,"worker_spec_updated",why)?
                    }
                    Agent(a,_)|StopContainer(a)=>{
                        let why=if let Agent(_,why)=patch{*why}else{"stop_container"};
                        cas_update_column(tx,"agents","agent_id","spec_json",&a.meta.id,a.meta.revision,&to_json(&a.spec)?)?;
                        insert_event(tx,run,Some(&a.spec.node_id),Some(&a.spec.worker_id),Some(&a.meta.id),"agent_spec_updated",why)?
                    }
                    Resolve(id,reason)=>{
                        if tx.execute("UPDATE intents SET applied=1,rejected_reason=?1 WHERE intent_id=?2 AND run_id=?3 AND applied=0",params![reason,id,run]).map_err(sql_err)?!=1{
                            return Err(Error::conflict(id,0,1));
                        }
                        insert_event(tx,run,None,None,None,"intent_resolved",reason.as_deref().unwrap_or("ok"))?
                    }
                    Memory(m)=>{
                        insert_memory(tx,m)?;
                        continue;
                    }
                };
                out.push(ev);
            }
            let after=reserved(tx)?;
            if after>limit && after>before{return Err(Error::new(crate::ErrorCode::Busy,"global container slots full"));}
            Ok(out)
        })
    }

    fn record_controller_heartbeat(&self, node: &ControllerNode) -> Result<()> {
        self.pool.write(|tx|{
            tx.execute_batch("CREATE TABLE IF NOT EXISTS controllers(controller_id TEXT PRIMARY KEY,labels_json TEXT NOT NULL,active_sessions_json TEXT NOT NULL,last_heartbeat_ms INTEGER NOT NULL)").map_err(sql_err)?;
            tx.execute("INSERT INTO controllers VALUES(?1,?2,?3,?4) ON CONFLICT(controller_id) DO UPDATE SET labels_json=excluded.labels_json, active_sessions_json=excluded.active_sessions_json, last_heartbeat_ms=excluded.last_heartbeat_ms WHERE last_heartbeat_ms<=excluded.last_heartbeat_ms",
                params![node.controller_id,to_json(&node.labels)?,to_json(&node.active_sessions)?,node.last_heartbeat_ms]).map_err(sql_err)?;
            Ok(())
        })
    }

    fn healthy_controllers(&self, since: i64) -> Result<Vec<ControllerNode>> {
        self.pool.read(|c|{
            let mut out=Vec::new();
            if !c.table_exists(None,"controllers").map_err(sql_err)? {return Ok(out);}
            let mut query=c.prepare("SELECT controller_id,labels_json,active_sessions_json,last_heartbeat_ms FROM controllers WHERE last_heartbeat_ms>=?1 ORDER BY controller_id").map_err(sql_err)?;
            let mut rows=query.query([since]).map_err(sql_err)?;
            while let Some(row)=rows.next().map_err(sql_err)? {
                out.push(ControllerNode{controller_id:row.get(0).map_err(sql_err)?,labels:from_json(&row.get::<_,String>(1).map_err(sql_err)?)?,active_sessions:from_json(&row.get::<_,String>(2).map_err(sql_err)?)?,last_heartbeat_ms:row.get(3).map_err(sql_err)?});
            }
            Ok(out)
        })
    }

    fn sync_status_event(
        &self,
        controller_id: &str,
        agent: &Agent,
        summary: &str,
    ) -> Result<(Agent, DomainEvent)> {
        self.pool.write(|tx|{
            let assigned:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM workers WHERE worker_id=?1 AND json_extract(spec_json,'$.controller_id')=?2)",params![agent.spec.worker_id,controller_id],|r|r.get(0)).map_err(sql_err)?;
            if !assigned {return Err(crate::core::protocol::Error::unauthorized("unassigned controller"));}
            cas_update_column(tx,"agents","agent_id","status_json",&agent.meta.id,agent.meta.revision,&to_json(&agent.status)?)?;
            let saved=load_one(tx,"SELECT agent_id,revision,created_at,updated_at,spec_json,status_json FROM agents WHERE agent_id=?1",&agent.meta.id, |meta,spec,status| Agent{meta,spec,status})?;
            let event=insert_event(tx,&agent.spec.run_id,Some(&agent.spec.node_id),Some(&agent.spec.worker_id),Some(&agent.meta.id),"agent_state_synced",summary)?;
            Ok((saved,event))
        })
    }

    fn create_run_once(
        &self,
        key: &str,
        run: &Run,
        nodes: &[Node],
    ) -> Result<(Run, Option<DomainEvent>)> {
        self.pool.write(|tx|{
            let cached:Option<String>=tx.query_row("SELECT response_json FROM idempotency WHERE idempotency_key=?1",[key],|row|row.get(0)).optional().map_err(sql_err)?;
            if let Some(raw)=cached{return Ok((from_json(&raw)?,None));}
            if let Some(inv)=&run.spec.invocation{
                let current:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM agents a JOIN runs p ON a.run_id=p.run_id
                   WHERE a.agent_id=?1 AND a.worker_id=?2 AND a.run_id=?3 AND json_extract(a.spec_json,'$.pending_input.seq')=?4
                   AND json_extract(a.spec_json,'$.desired')='running' AND json_extract(p.spec_json,'$.desired')='running'
                   AND json_extract(p.status_json,'$.phase')='running')",
                   params![inv.agent_id,inv.worker_id,run.spec.parent_run_id,inv.turn_seq as i64],|r|r.get(0)).map_err(sql_err)?;
                if !current{return Err(Error::unauthorized("stale invoking turn"));}
                if let Some(agent)=&run.spec.waiting_agent_id{
                    let waiting:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM runs WHERE json_extract(spec_json,'$.waiting_agent_id')=?1
                        AND json_extract(status_json,'$.phase') NOT IN ('succeeded','failed','cancelled'))",[agent],|r|r.get(0)).map_err(sql_err)?;
                    if waiting{return Err(Error::new(crate::ErrorCode::Busy,"already waiting for a child"));}
                }
            }
            check_service_name(tx,run)?;
            Self::insert_run_tx(tx,run,nodes)?;
            tx.execute("INSERT INTO idempotency (idempotency_key,response_json,created_at) VALUES(?1,?2,?3)",params![key,to_json(run)?,run.meta.created_at]).map_err(sql_err)?;
            let event=insert_event(tx,&run.meta.id,None,None,None,"run_created",&run.spec.graph_name)?;
            Ok((run.clone(),Some(event)))
        })
    }

    fn create_run(&self, run: &Run, nodes: &[Node]) -> Result<()> {
        self.pool.write(|tx| {
            check_service_name(tx, run)?;
            Self::insert_run_tx(tx, run, nodes)
        })
    }

    fn get_run(&self, run_id: &str) -> Result<Run> {
        self.pool.read(|conn| {
            load_one(
                conn,
                "SELECT run_id, revision, created_at, updated_at, spec_json, status_json FROM runs WHERE run_id = ?1",
                run_id,
                |meta, spec, status| Run { meta, spec, status },
            )
        })
    }

    fn list_runs(&self, limit: usize) -> Result<Vec<Run>> {
        self.pool.read(|conn| {
            let mut stmt = conn
                .prepare("SELECT run_id, revision, created_at, updated_at, spec_json, status_json FROM runs ORDER BY created_at DESC LIMIT ?1")
                .map_err(sql_err)?;
            let mut rows = stmt.query(params![limit as i64]).map_err(sql_err)?;
            let mut out = Vec::new();
            while let Some(r) = rows.next().map_err(sql_err)? {
                let (meta, spec, status) = decode_pair(r.get(0).map_err(sql_err)?, r.get(1).map_err(sql_err)?, r.get(2).map_err(sql_err)?, r.get(3).map_err(sql_err)?, r.get(4).map_err(sql_err)?, r.get(5).map_err(sql_err)?)?;
                out.push(Run { meta, spec, status });
            }
            Ok(out)
        })
    }

    fn update_run(&self, run: &Run, expected_revision: u64) -> Result<Run> {
        let sp = to_json(&run.spec)?;
        let st = to_json(&run.status)?;
        self.pool.write(|tx| {
            let stored:crate::core::protocol::entities::RunSpec=from_json(&tx.query_row("SELECT spec_json FROM runs WHERE run_id=?1",[&run.meta.id],|row|row.get::<_,String>(0)).map_err(sql_err)?)?;
            if stored.policy.endpoint != run.spec.policy.endpoint || stored.policy.uses != run.spec.policy.uses
                || stored.graph_name != run.spec.graph_name || stored.workload_kind != run.spec.workload_kind {
                return Err(Error::invalid("service declaration is immutable; redeploy to change it"));
            }
            if stored.desired != run.spec.desired {
                use crate::core::protocol::entities::{DesiredRunState,WorkloadKind};
                if stored.workload_kind == WorkloadKind::Daemon && stored.policy.endpoint.is_some()
                    && run.spec.desired == DesiredRunState::Draft {
                    return Err(Error::invalid("a deployed service cannot return to draft"));
                }
                check_service_name(tx,run)?;
            }
            if stored.invocation!=run.spec.invocation || stored.parent_run_id!=run.spec.parent_run_id{
                return Err(Error::unauthorized("immutable invocation binding"));
            }
            if let Some(inv)=&run.spec.invocation{
                use crate::core::protocol::entities::DesiredRunState::*;
                if stored.desired!=Draft || !matches!(run.spec.desired,Running|Cancelled) ||
                    (run.spec.desired==Running && stored.waiting_agent_id!=run.spec.waiting_agent_id) ||
                    (run.spec.desired==Cancelled && run.spec.waiting_agent_id.is_some()){
                    return Err(Error::unauthorized("invalid invocation promotion"));
                }
                let parent=load_one(tx,"SELECT run_id,revision,created_at,updated_at,spec_json,status_json FROM runs WHERE run_id=?1",
                   run.spec.parent_run_id.as_deref().ok_or_else(||Error::invalid("missing parent"))?,|meta,spec,status|Run{meta,spec,status})?;
                let worker=load_one(tx,"SELECT worker_id,revision,created_at,updated_at,spec_json,status_json FROM workers WHERE worker_id=?1",
                   &inv.worker_id,|meta,spec,status|Worker{meta,spec,status})?;
                let agent=load_one(tx,"SELECT agent_id,revision,created_at,updated_at,spec_json,status_json FROM agents WHERE agent_id=?1",
                   &inv.agent_id,|meta,spec,status|Agent{meta,spec,status})?;
                if inv.decision(&parent,&worker,&agent)!=run.spec.desired{
                    return Err(Error::new(crate::ErrorCode::RevisionConflict,"invocation sender changed"));
                }
            }
            let (rev, updated_at) = cas_update(
                tx,
                "runs",
                "run_id",
                &run.meta.id,
                expected_revision,
                &sp,
                &st,
            )?;
            let mut next = run.clone();
            next.meta.revision = rev;
            next.meta.updated_at = updated_at;
            Ok(next)
        })
    }

    fn get_node(&self, node_id: &str) -> Result<Node> {
        self.pool.read(|conn| {
            load_one(
                conn,
                "SELECT node_id, revision, created_at, updated_at, spec_json, status_json FROM nodes WHERE node_id = ?1",
                node_id,
                |meta, spec, status| Node { meta, spec, status },
            )
        })
    }

    fn list_nodes(&self, run_id: &str) -> Result<Vec<Node>> {
        self.pool.read(|conn| {
            let mut stmt = conn
                .prepare("SELECT node_id, revision, created_at, updated_at, spec_json, status_json FROM nodes WHERE run_id = ?1 ORDER BY created_at ASC, node_id ASC")
                .map_err(sql_err)?;
            let mut rows = stmt.query(params![run_id]).map_err(sql_err)?;
            let mut out = Vec::new();
            while let Some(r) = rows.next().map_err(sql_err)? {
                let (meta, spec, status) = decode_pair(r.get(0).map_err(sql_err)?, r.get(1).map_err(sql_err)?, r.get(2).map_err(sql_err)?, r.get(3).map_err(sql_err)?, r.get(4).map_err(sql_err)?, r.get(5).map_err(sql_err)?)?;
                out.push(Node { meta, spec, status });
            }
            Ok(out)
        })
    }

    fn update_node(&self, node: &Node, expected_revision: u64) -> Result<Node> {
        let sp = to_json(&node.spec)?;
        let st = to_json(&node.status)?;
        self.pool.write(|tx| {
            let (rev, updated_at) = cas_update(
                tx,
                "nodes",
                "node_id",
                &node.meta.id,
                expected_revision,
                &sp,
                &st,
            )?;
            let mut next = node.clone();
            next.meta.revision = rev;
            next.meta.updated_at = updated_at;
            Ok(next)
        })
    }

    fn create_worker(&self, worker: &Worker, agents: &[Agent]) -> Result<()> {
        self.pool
            .write(|tx| Self::insert_worker_tx(tx, worker, agents))
    }

    fn get_worker(&self, worker_id: &str) -> Result<Worker> {
        self.pool.read(|conn| {
            load_one(
                conn,
                "SELECT worker_id, revision, created_at, updated_at, spec_json, status_json FROM workers WHERE worker_id = ?1",
                worker_id,
                |meta, spec, status| Worker { meta, spec, status },
            )
        })
    }

    fn list_workers_by_run(&self, run_id: &str) -> Result<Vec<Worker>> {
        self.pool.read(|conn| {
            let mut stmt = conn
                .prepare("SELECT worker_id, revision, created_at, updated_at, spec_json, status_json FROM workers WHERE run_id = ?1 ORDER BY created_at ASC, worker_id ASC")
                .map_err(sql_err)?;
            let mut rows = stmt.query(params![run_id]).map_err(sql_err)?;
            let mut out = Vec::new();
            while let Some(r) = rows.next().map_err(sql_err)? {
                let (meta, spec, status) = decode_pair(r.get(0).map_err(sql_err)?, r.get(1).map_err(sql_err)?, r.get(2).map_err(sql_err)?, r.get(3).map_err(sql_err)?, r.get(4).map_err(sql_err)?, r.get(5).map_err(sql_err)?)?;
                out.push(Worker { meta, spec, status });
            }
            Ok(out)
        })
    }

    fn list_workers_by_node(&self, node_id: &str) -> Result<Vec<Worker>> {
        self.pool.read(|conn| {
            let mut stmt = conn
                .prepare("SELECT worker_id, revision, created_at, updated_at, spec_json, status_json FROM workers WHERE node_id = ?1 ORDER BY created_at ASC, worker_id ASC")
                .map_err(sql_err)?;
            let mut rows = stmt.query(params![node_id]).map_err(sql_err)?;
            let mut out = Vec::new();
            while let Some(r) = rows.next().map_err(sql_err)? {
                let (meta, spec, status) = decode_pair(r.get(0).map_err(sql_err)?, r.get(1).map_err(sql_err)?, r.get(2).map_err(sql_err)?, r.get(3).map_err(sql_err)?, r.get(4).map_err(sql_err)?, r.get(5).map_err(sql_err)?)?;
                out.push(Worker { meta, spec, status });
            }
            Ok(out)
        })
    }

    fn update_worker_spec(
        &self,
        worker_id: &str,
        spec: &WorkerSpec,
        expected_revision: u64,
    ) -> Result<Worker> {
        let sp = to_json(spec)?;
        self.pool.write(|tx| {
            cas_update_column(
                tx,
                "workers",
                "worker_id",
                "spec_json",
                worker_id,
                expected_revision,
                &sp,
            )?;
            load_one(
                tx,
                "SELECT worker_id, revision, created_at, updated_at, spec_json, status_json FROM workers WHERE worker_id = ?1",
                worker_id,
                |meta, spec, status| Worker { meta, spec, status },
            )
        })
    }

    fn update_worker_status(
        &self,
        worker_id: &str,
        status: &WorkerStatus,
        clear_pending_merge: bool,
        expected_revision: u64,
    ) -> Result<Worker> {
        let st = to_json(status)?;
        self.pool.write(|tx| {
            if clear_pending_merge {
                let mut current: Worker = load_one(
                    tx,
                    "SELECT worker_id, revision, created_at, updated_at, spec_json, status_json FROM workers WHERE worker_id = ?1",
                    worker_id,
                    |meta, spec, status| Worker { meta, spec, status },
                )?;
                current.spec.pending_merge = None;
                current.spec.decision=None;
                current.spec.check=None;
                let sp = to_json(&current.spec)?;
                let _ = cas_update(
                    tx,
                    "workers",
                    "worker_id",
                    worker_id,
                    expected_revision,
                    &sp,
                    &st,
                )?;
            } else {
                cas_update_column(
                    tx,
                    "workers",
                    "worker_id",
                    "status_json",
                    worker_id,
                    expected_revision,
                    &st,
                )?;
            }
            load_one(
                tx,
                "SELECT worker_id, revision, created_at, updated_at, spec_json, status_json FROM workers WHERE worker_id = ?1",
                worker_id,
                |meta, spec, status| Worker { meta, spec, status },
            )
        })
    }

    fn get_agent(&self, agent_id: &str) -> Result<Agent> {
        self.pool.read(|conn| {
            load_one(
                conn,
                "SELECT agent_id, revision, created_at, updated_at, spec_json, status_json FROM agents WHERE agent_id = ?1",
                agent_id,
                |meta, spec, status| Agent { meta, spec, status },
            )
        })
    }

    fn list_agents_by_worker(&self, worker_id: &str) -> Result<Vec<Agent>> {
        self.pool.read(|conn| {
            let mut stmt = conn
                .prepare("SELECT agent_id, revision, created_at, updated_at, spec_json, status_json FROM agents WHERE worker_id = ?1 ORDER BY created_at ASC, agent_id ASC")
                .map_err(sql_err)?;
            let mut rows = stmt.query(params![worker_id]).map_err(sql_err)?;
            let mut out = Vec::new();
            while let Some(r) = rows.next().map_err(sql_err)? {
                let (meta, spec, status) = decode_pair(r.get(0).map_err(sql_err)?, r.get(1).map_err(sql_err)?, r.get(2).map_err(sql_err)?, r.get(3).map_err(sql_err)?, r.get(4).map_err(sql_err)?, r.get(5).map_err(sql_err)?)?;
                out.push(Agent { meta, spec, status });
            }
            Ok(out)
        })
    }

    fn update_agent_spec(
        &self,
        agent_id: &str,
        spec: &AgentSpec,
        expected_revision: u64,
    ) -> Result<Agent> {
        let sp = to_json(spec)?;
        self.pool.write(|tx| {
            cas_update_column(
                tx,
                "agents",
                "agent_id",
                "spec_json",
                agent_id,
                expected_revision,
                &sp,
            )?;
            load_one(
                tx,
                "SELECT agent_id, revision, created_at, updated_at, spec_json, status_json FROM agents WHERE agent_id = ?1",
                agent_id,
                |meta, spec, status| Agent { meta, spec, status },
            )
        })
    }

    fn update_agent_status(
        &self,
        agent_id: &str,
        status: &AgentStatus,
        expected_revision: u64,
    ) -> Result<Agent> {
        let st = to_json(status)?;
        self.pool.write(|tx| {
            cas_update_column(
                tx,
                "agents",
                "agent_id",
                "status_json",
                agent_id,
                expected_revision,
                &st,
            )?;
            load_one(
                tx,
                "SELECT agent_id, revision, created_at, updated_at, spec_json, status_json FROM agents WHERE agent_id = ?1",
                agent_id,
                |meta, spec, status| Agent { meta, spec, status },
            )
        })
    }

    fn append_intent(&self, record: &IntentRecord) -> Result<()> {
        let raw = to_json(&record.intent)?;
        self.pool.write(|tx| {
            tx.execute(
                "INSERT INTO intents (intent_id, run_id, node_id, worker_id, applied, rejected_reason, created_at, intent_json)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    record.intent_id,
                    record.run_id,
                    record.node_id,
                    record.worker_id,
                    i64::from(record.applied),
                    record.rejected_reason,
                    record.created_at,
                    raw,
                ],
            )
            .map_err(sql_err)?;
            Ok(())
        })
    }

    fn list_pending_intents(&self, run_id: &str) -> Result<Vec<IntentRecord>> {
        self.pool.read(|conn| {
            let mut stmt = conn
                .prepare("SELECT intent_id, run_id, node_id, worker_id, applied, rejected_reason, created_at, intent_json FROM intents WHERE run_id = ?1 AND applied = 0 ORDER BY created_at ASC")
                .map_err(sql_err)?;
            let mut rows = stmt.query(params![run_id]).map_err(sql_err)?;
            let mut out = Vec::new();
            while let Some(r) = rows.next().map_err(sql_err)? {
                let raw: String = r.get(7).map_err(sql_err)?;
                out.push(IntentRecord {
                    intent_id: r.get(0).map_err(sql_err)?,
                    run_id: r.get(1).map_err(sql_err)?,
                    node_id: r.get(2).map_err(sql_err)?,
                    worker_id: r.get(3).map_err(sql_err)?,
                    applied: r.get::<_, i64>(4).map_err(sql_err)? != 0,
                    rejected_reason: r.get(5).map_err(sql_err)?,
                    created_at: r.get(6).map_err(sql_err)?,
                    intent: from_json(&raw)?,
                });
            }
            Ok(out)
        })
    }

    fn mark_intent_resolved(&self, intent_id: &str, rejected_reason: Option<&str>) -> Result<()> {
        self.pool.write(|tx| {
            tx.execute(
                "UPDATE intents SET applied = 1, rejected_reason = ?1 WHERE intent_id = ?2",
                params![rejected_reason, intent_id],
            )
            .map_err(sql_err)?;
            Ok(())
        })
    }

    fn put_memory(&self, entry: &MemoryEntry) -> Result<()> {
        self.pool.write(|tx| insert_memory(tx, entry))
    }

    fn query_memory(&self, query: &MemoryQuery) -> Result<Vec<MemoryEntry>> {
        let limit = query.limit.clamp(1, 200) as i64;
        self.pool.read(|conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT memory_id, run_id, node_id, worker_id, agent_id, branch, tag, summary, content_ref_json, created_at
                     FROM memory_index
                     WHERE run_id = ?1
                       AND (?2 IS NULL OR node_id = ?2)
                       AND (?3 IS NULL OR worker_id = ?3)
                       AND (?4 IS NULL OR tag = ?4)
                     ORDER BY created_at DESC LIMIT ?5",
                )
                .map_err(sql_err)?;
            let mut rows = stmt
                .query(params![query.run_id, query.node_id, query.worker_id, query.tag, limit])
                .map_err(sql_err)?;
            let mut out = Vec::new();
            while let Some(r) = rows.next().map_err(sql_err)? {
                let summary: String = r.get(7).map_err(sql_err)?;
                if let Some(kw) = &query.keyword
                    && !summary.contains(kw.as_str())
                {
                    continue;
                }
                let cref_raw: Option<String> = r.get(8).map_err(sql_err)?;
                out.push(MemoryEntry {
                    memory_id: r.get(0).map_err(sql_err)?,
                    run_id: r.get(1).map_err(sql_err)?,
                    node_id: r.get(2).map_err(sql_err)?,
                    worker_id: r.get(3).map_err(sql_err)?,
                    agent_id: r.get(4).map_err(sql_err)?,
                    branch: r.get(5).map_err(sql_err)?,
                    tag: r.get(6).map_err(sql_err)?,
                    summary,
                    content_ref: cref_raw.as_deref().map(from_json).transpose()?,
                    created_at: r.get(9).map_err(sql_err)?,
                });
            }
            Ok(out)
        })
    }

    fn append_event(
        &self,
        run_id: &str,
        node_id: Option<&str>,
        worker_id: Option<&str>,
        agent_id: Option<&str>,
        kind: &str,
        summary: &str,
    ) -> Result<DomainEvent> {
        self.pool
            .write(|tx| insert_event(tx, run_id, node_id, worker_id, agent_id, kind, summary))
    }

    fn watch_events(
        &self,
        run_id: Option<&str>,
        after_seq: u64,
        limit: usize,
    ) -> Result<Vec<DomainEvent>> {
        let limit = limit.clamp(1, 500) as i64;
        self.pool.read(|conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT seq, run_id, node_id, worker_id, agent_id, kind, summary, created_at
                     FROM events
                     WHERE seq > ?1 AND (?2 IS NULL OR run_id = ?2)
                     ORDER BY seq ASC LIMIT ?3",
                )
                .map_err(sql_err)?;
            let mut rows = stmt
                .query(params![after_seq as i64, run_id, limit])
                .map_err(sql_err)?;
            let mut out = Vec::new();
            while let Some(r) = rows.next().map_err(sql_err)? {
                out.push(DomainEvent {
                    seq: r.get::<_, i64>(0).map_err(sql_err)?.max(0) as u64,
                    run_id: r.get(1).map_err(sql_err)?,
                    node_id: r.get(2).map_err(sql_err)?,
                    worker_id: r.get(3).map_err(sql_err)?,
                    agent_id: r.get(4).map_err(sql_err)?,
                    kind: r.get(5).map_err(sql_err)?,
                    summary: r.get(6).map_err(sql_err)?,
                    created_at: r.get(7).map_err(sql_err)?,
                });
            }
            Ok(out)
        })
    }

    fn recent_run_events(&self, run_id: &str, limit: usize) -> Result<Vec<DomainEvent>> {
        let limit = limit.clamp(1, 500) as i64;
        self.pool.read(|conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT seq, run_id, node_id, worker_id, agent_id, kind, summary, created_at
                     FROM (
                         SELECT seq, run_id, node_id, worker_id, agent_id, kind, summary, created_at
                         FROM events
                         WHERE run_id = ?1
                         ORDER BY seq DESC LIMIT ?2
                     )
                     ORDER BY seq ASC",
                )
                .map_err(sql_err)?;
            let mut rows = stmt.query(params![run_id, limit]).map_err(sql_err)?;
            let mut out = Vec::new();
            while let Some(r) = rows.next().map_err(sql_err)? {
                out.push(DomainEvent {
                    seq: r.get::<_, i64>(0).map_err(sql_err)?.max(0) as u64,
                    run_id: r.get(1).map_err(sql_err)?,
                    node_id: r.get(2).map_err(sql_err)?,
                    worker_id: r.get(3).map_err(sql_err)?,
                    agent_id: r.get(4).map_err(sql_err)?,
                    kind: r.get(5).map_err(sql_err)?,
                    summary: r.get(6).map_err(sql_err)?,
                    created_at: r.get(7).map_err(sql_err)?,
                });
            }
            Ok(out)
        })
    }

    fn get_idempotency(&self, key: &str) -> Result<Option<String>> {
        self.pool.read(|conn| {
            conn.query_row(
                "SELECT response_json FROM idempotency WHERE idempotency_key = ?1",
                params![key],
                |r| r.get(0),
            )
            .optional()
            .map_err(sql_err)
        })
    }

    fn put_idempotency(&self, key: &str, response_json: &str) -> Result<()> {
        let ts = now_rfc3339();
        self.pool.write(|tx| {
            tx.execute(
                "INSERT OR IGNORE INTO idempotency (idempotency_key, response_json, created_at)
                 VALUES (?1, ?2, ?3)",
                params![key, response_json, ts],
            )
            .map_err(sql_err)?;
            Ok(())
        })
    }
}

fn insert_memory(tx: &rusqlite::Transaction<'_>, entry: &MemoryEntry) -> Result<()> {
    let cref = entry.content_ref.as_ref().map(to_json).transpose()?;

    tx.execute(
                "INSERT OR REPLACE INTO memory_index
                 (memory_id, run_id, node_id, worker_id, agent_id, branch, tag, summary, content_ref_json, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                params![
                    entry.memory_id,
                    entry.run_id,
                    entry.node_id,
                    entry.worker_id,
                    entry.agent_id,
                    entry.branch,
                    entry.tag,
                    entry.summary,
                    cref,
                    entry.created_at,
                ],
            )
            .map_err(sql_err)?;
    Ok(())
}

// Reserve before dispatch. Idle sessions consume no inference slot until their next Send.
fn reserved(db: &rusqlite::Connection) -> Result<usize> {
    db.query_row("SELECT COUNT(*) FROM agents WHERE
    NOT (json_extract(spec_json,'$.desired')='stopped' AND worker_id IN
        (SELECT worker_id FROM workers WHERE json_extract(spec_json,'$.controller_lost')=1))
    AND (COALESCE(json_extract(status_json,'$.sync.state'),json_extract(status_json,'$.phase')) IN ('created','running','starting','active')
    OR (json_extract(spec_json,'$.desired')='running' AND
        json_extract(spec_json,'$.pending_input.seq') > COALESCE(json_extract(status_json,'$.delivered_seq'),0)))",[],|r|r.get::<_,i64>(0)).map(|n|n as usize).map_err(sql_err)
}
