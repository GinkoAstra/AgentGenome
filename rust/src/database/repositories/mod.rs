//! `StateRepository` implementation over `SqlitePool`.

mod entities_sql;

use crate::core::protocol::Result;
use crate::core::protocol::entities::{
    Agent, AgentSpec, AgentStatus, Node, Run, Worker, WorkerSpec, WorkerStatus,
};
use crate::core::protocol::model::now_rfc3339;
use crate::core::protocol::ports::StateRepository;
use crate::core::protocol::primitives::{DomainEvent, IntentRecord, MemoryEntry, MemoryQuery};
use crate::database::pool::{from_json, sql_err, to_json};
pub use entities_sql::SqliteRepository;
use entities_sql::{cas_update, cas_update_column, decode_pair, load_one};
use rusqlite::{OptionalExtension, params};

impl StateRepository for SqliteRepository {
    fn create_run(&self, run: &Run, nodes: &[Node]) -> Result<()> {
        self.pool.write(|tx| Self::insert_run_tx(tx, run, nodes))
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
        let cref = entry.content_ref.as_ref().map(to_json).transpose()?;
        self.pool.write(|tx| {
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
        })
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
        let created_at = now_rfc3339();
        self.pool.write(|tx| {
            tx.execute(
                "INSERT INTO events (run_id, node_id, worker_id, agent_id, kind, summary, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![run_id, node_id, worker_id, agent_id, kind, summary, created_at],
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
        })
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
