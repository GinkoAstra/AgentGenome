//! Entity persistence (`runs`, `nodes`, `workers`, `agents`) with strict CAS revision checks.

use crate::core::protocol::entities::{Agent, Node, Run, Worker};
use crate::core::protocol::model::{ObjectMeta, now_rfc3339};
use crate::core::protocol::{Error, Result};
use crate::database::pool::{SqlitePool, from_json, sql_err, to_json};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use std::sync::Arc;

pub struct SqliteRepository {
    pub(crate) pool: Arc<SqlitePool>,
}

impl SqliteRepository {
    pub fn new(pool: Arc<SqlitePool>) -> Self {
        Self { pool }
    }

    pub(crate) fn insert_run_tx(tx: &Transaction<'_>, run: &Run, nodes: &[Node]) -> Result<()> {
        tx.execute(
            "INSERT INTO runs (run_id, revision, created_at, updated_at, spec_json, status_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                run.meta.id,
                run.meta.revision as i64,
                run.meta.created_at,
                run.meta.updated_at,
                to_json(&run.spec)?,
                to_json(&run.status)?,
            ],
        )
        .map_err(sql_err)?;
        for node in nodes {
            tx.execute(
                "INSERT INTO nodes (node_id, run_id, revision, created_at, updated_at, spec_json, status_json)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    node.meta.id,
                    node.spec.run_id,
                    node.meta.revision as i64,
                    node.meta.created_at,
                    node.meta.updated_at,
                    to_json(&node.spec)?,
                    to_json(&node.status)?,
                ],
            )
            .map_err(sql_err)?;
        }
        Ok(())
    }

    pub(crate) fn insert_worker_tx(
        tx: &Transaction<'_>,
        worker: &Worker,
        agents: &[Agent],
    ) -> Result<()> {
        tx.execute(
            "INSERT INTO workers (worker_id, run_id, node_id, parent_worker_id, revision, created_at, updated_at, spec_json, status_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                worker.meta.id,
                worker.spec.run_id,
                worker.spec.node_id,
                worker.spec.parent_worker_id,
                worker.meta.revision as i64,
                worker.meta.created_at,
                worker.meta.updated_at,
                to_json(&worker.spec)?,
                to_json(&worker.status)?,
            ],
        )
        .map_err(sql_err)?;
        for agent in agents {
            tx.execute(
                "INSERT INTO agents (agent_id, run_id, worker_id, revision, created_at, updated_at, spec_json, status_json)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    agent.meta.id,
                    agent.spec.run_id,
                    agent.spec.worker_id,
                    agent.meta.revision as i64,
                    agent.meta.created_at,
                    agent.meta.updated_at,
                    to_json(&agent.spec)?,
                    to_json(&agent.status)?,
                ],
            )
            .map_err(sql_err)?;
        }
        Ok(())
    }
}

pub(crate) fn decode_pair<S, T>(
    id: String,
    rev: i64,
    created_at: String,
    updated_at: String,
    spec_raw: String,
    status_raw: String,
) -> Result<(ObjectMeta, S, T)>
where
    S: serde::de::DeserializeOwned,
    T: serde::de::DeserializeOwned,
{
    let meta = ObjectMeta {
        id,
        revision: rev.max(1) as u64,
        created_at,
        updated_at,
    };
    Ok((meta, from_json(&spec_raw)?, from_json(&status_raw)?))
}

pub(crate) fn load_one<S, T, O>(
    conn: &Connection,
    sql: &str,
    id: &str,
    build: impl FnOnce(ObjectMeta, S, T) -> O,
) -> Result<O>
where
    S: serde::de::DeserializeOwned,
    T: serde::de::DeserializeOwned,
{
    let row: Option<(String, i64, String, String, String, String)> = conn
        .query_row(sql, params![id], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
            ))
        })
        .optional()
        .map_err(sql_err)?;
    let Some((oid, rev, c, u, sp, st)) = row else {
        return Err(Error::not_found(id));
    };
    let (meta, spec, status) = decode_pair(oid, rev, c, u, sp, st)?;
    Ok(build(meta, spec, status))
}

pub(crate) fn cas_update(
    tx: &Transaction<'_>,
    table: &str,
    pk: &str,
    id: &str,
    expected_rev: u64,
    spec_json: &str,
    status_json: &str,
) -> Result<(u64, String)> {
    let next_rev = expected_rev.saturating_add(1);
    let now = now_rfc3339();
    let sql = format!(
        "UPDATE {table} SET revision = ?1, updated_at = ?2, spec_json = ?3, status_json = ?4
         WHERE {pk} = ?5 AND revision = ?6"
    );
    let changed = tx
        .execute(
            &sql,
            params![
                next_rev as i64,
                now,
                spec_json,
                status_json,
                id,
                expected_rev as i64
            ],
        )
        .map_err(sql_err)?;
    if changed == 0 {
        return conflict_or_missing(tx, table, pk, id, expected_rev);
    }
    Ok((next_rev, now))
}

pub(crate) fn cas_update_column(
    tx: &Transaction<'_>,
    table: &str,
    pk: &str,
    column: &str,
    id: &str,
    expected_rev: u64,
    col_json: &str,
) -> Result<()> {
    let next_rev = expected_rev.saturating_add(1);
    let now = now_rfc3339();
    let sql = format!(
        "UPDATE {table} SET revision = ?1, updated_at = ?2, {column} = ?3
         WHERE {pk} = ?4 AND revision = ?5"
    );
    let changed = tx
        .execute(
            &sql,
            params![next_rev as i64, now, col_json, id, expected_rev as i64],
        )
        .map_err(sql_err)?;
    if changed == 0 {
        let _ = conflict_or_missing(tx, table, pk, id, expected_rev)?;
    }
    Ok(())
}

fn conflict_or_missing(
    tx: &Transaction<'_>,
    table: &str,
    pk: &str,
    id: &str,
    expected_rev: u64,
) -> Result<(u64, String)> {
    let check_sql = format!("SELECT revision FROM {table} WHERE {pk} = ?1");
    let actual: Option<i64> = tx
        .query_row(&check_sql, params![id], |r| r.get(0))
        .optional()
        .map_err(sql_err)?;
    match actual {
        Some(actual) => Err(Error::conflict(id, expected_rev, actual.max(0) as u64)),
        None => Err(Error::not_found(id)),
    }
}
