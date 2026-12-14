//! Foundational value types: identity, content-addressed artifacts, and conserved quotas.

use super::error::{Error, ErrorCode, Result};
use chrono::{SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

pub fn now_rfc3339() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Micros, true)
}

pub fn now_unix_ms() -> u64 {
    Utc::now().timestamp_millis().max(0) as u64
}

pub fn new_id(prefix: &str) -> String {
    format!("{prefix}-{}", uuid::Uuid::new_v4().simple())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObjectMeta {
    pub id: String,
    pub revision: u64,
    pub created_at: String,
    pub updated_at: String,
}

impl ObjectMeta {
    pub fn new(id: impl Into<String>) -> Self {
        let ts = now_rfc3339();
        Self {
            id: id.into(),
            revision: 1,
            created_at: ts.as_str().to_owned(),
            updated_at: ts,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Publisher,
    Scheduler,
    Controller,
    Agent,
    Observer,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Actor {
    pub actor_id: String,
    pub role: Role,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worker_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
}

impl Actor {
    pub fn publisher(id: impl Into<String>) -> Self {
        Self {
            actor_id: id.into(),
            role: Role::Publisher,
            run_id: None,
            worker_id: None,
            agent_id: None,
        }
    }

    pub fn scheduler(id: impl Into<String>) -> Self {
        Self {
            actor_id: id.into(),
            role: Role::Scheduler,
            run_id: None,
            worker_id: None,
            agent_id: None,
        }
    }

    pub fn controller(id: impl Into<String>) -> Self {
        Self {
            actor_id: id.into(),
            role: Role::Controller,
            run_id: None,
            worker_id: None,
            agent_id: None,
        }
    }

    pub fn agent(
        run_id: impl Into<String>,
        worker_id: impl Into<String>,
        agent_id: impl Into<String>,
    ) -> Self {
        let a = agent_id.into();
        Self {
            actor_id: a.clone(),
            role: Role::Agent,
            run_id: Some(run_id.into()),
            worker_id: Some(worker_id.into()),
            agent_id: Some(a),
        }
    }

    pub fn require_spec_writer(&self) -> Result<()> {
        match self.role {
            Role::Publisher | Role::Scheduler => Ok(()),
            _ => Err(Error::unauthorized(
                "only publisher or scheduler may mutate spec",
            )),
        }
    }

    pub fn require_status_writer(&self) -> Result<()> {
        match self.role {
            Role::Controller => Ok(()),
            _ => Err(Error::unauthorized(
                "only controller may report physical status",
            )),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactRef {
    pub id: String,
    pub sha256: String,
    pub size: u64,
    pub media_type: String,
}

impl ArtifactRef {
    pub fn validate(&self) -> Result<()> {
        let valid_hex = self.sha256.len() == 64
            && self
                .sha256
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
        if !valid_hex {
            return Err(Error::invalid(
                "artifact sha256 must be 64 lowercase hex chars",
            ));
        }
        if self.id != format!("sha256:{}", self.sha256) {
            return Err(Error::invalid("artifact id must equal sha256:<hex>"));
        }
        if self.media_type.is_empty() {
            return Err(Error::invalid("artifact media_type must be nonempty"));
        }
        Ok(())
    }
}

/// Conserved resource budget. Child allocations strictly deduct from parent remaining quota.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Quota {
    pub max_provider_calls: u64,
    pub max_tool_calls: u64,
    pub max_tokens: u64,
    pub max_wall_secs: u64,
    pub max_depth: u32,
}

impl Default for Quota {
    fn default() -> Self {
        Self {
            max_provider_calls: 200,
            max_tool_calls: 500,
            max_tokens: 2_000_000,
            max_wall_secs: 1_800,
            max_depth: 4,
        }
    }
}

impl Quota {
    /// Deduct a child Pod's resource allocation from a parent pool.
    /// Additive budgets (`provider_calls`, `tool_calls`, `tokens`) subtract from remaining pool;
    /// tree depth enforces `child.max_depth < self.max_depth` without penalizing sibling count.
    pub fn deduct(&self, child: &Self) -> Result<Self> {
        if self.max_depth == 0 || child.max_depth >= self.max_depth {
            return Err(Error::new(
                ErrorCode::DepthExceeded,
                format!(
                    "child max_depth ({}) must be strictly less than parent max_depth ({})",
                    child.max_depth, self.max_depth
                ),
            ));
        }
        if child.max_provider_calls > self.max_provider_calls
            || child.max_tool_calls > self.max_tool_calls
            || child.max_tokens > self.max_tokens
            || child.max_wall_secs > self.max_wall_secs
        {
            return Err(Error::new(
                ErrorCode::QuotaExhausted,
                "child quota exceeds remaining parent quota",
            ));
        }
        Ok(Self {
            max_provider_calls: self.max_provider_calls - child.max_provider_calls,
            max_tool_calls: self.max_tool_calls - child.max_tool_calls,
            max_tokens: self.max_tokens - child.max_tokens,
            max_wall_secs: self.max_wall_secs,
            max_depth: self.max_depth,
        })
    }

    pub fn is_exhausted_by(&self, usage: &Usage) -> bool {
        usage.provider_calls.unwrap_or(0) > self.max_provider_calls
            || usage.tool_calls.unwrap_or(0) > self.max_tool_calls
            || usage.tokens.unwrap_or(0) > self.max_tokens
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    /// None when the underlying CLI cannot report exact model invocation count.
    pub provider_calls: Option<u64>,
    pub tool_calls: Option<u64>,
    pub tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_tokens: Option<u64>,
}

impl Usage {
    pub fn uncached_input_tokens(&self) -> Option<u64> {
        self.input_tokens
            .map(|inp| inp.saturating_sub(self.cached_input_tokens.unwrap_or(0)))
    }

    pub fn accumulate(&mut self, other: &Self) {
        fn add_opt(dst: &mut Option<u64>, src: Option<u64>) {
            if let Some(v) = src {
                *dst = Some(dst.unwrap_or(0).saturating_add(v));
            }
        }
        add_opt(&mut self.provider_calls, other.provider_calls);
        add_opt(&mut self.tool_calls, other.tool_calls);
        add_opt(&mut self.tokens, other.tokens);
        add_opt(&mut self.input_tokens, other.input_tokens);
        add_opt(&mut self.cached_input_tokens, other.cached_input_tokens);
        add_opt(&mut self.output_tokens, other.output_tokens);
        add_opt(&mut self.reasoning_tokens, other.reasoning_tokens);
    }
}

/// Permission set strictly narrows down the delegation hierarchy (`child ⊆ parent`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionSet {
    pub allowed_tools: BTreeSet<String>,
    pub allow_shell: bool,
    pub allow_expand: bool,
    pub allow_merge: bool,
}

impl PermissionSet {
    pub fn is_subset_of(&self, parent: &Self) -> bool {
        let tools_ok = parent.allowed_tools.contains("*")
            || self.allowed_tools.is_subset(&parent.allowed_tools);
        tools_ok
            && (!self.allow_shell || parent.allow_shell)
            && (!self.allow_expand || parent.allow_expand)
            && (!self.allow_merge || parent.allow_merge)
    }
}
