//! Subject 2: Adapter (`AgentRuntime` CRI implementations via Unified `AgentEvent` IR).
//! Depends ONLY on `crate::core::protocol`.

pub mod agentd;
pub mod drivers;
pub mod ir;
pub mod runtime;

pub use drivers::{
    CliDriver, CliVendor, PiDriver, ProgramDriver, codex_disables_shell,
    codex_needs_readonly_fs_mcp,
};
pub use ir::{AgentEvent, DriverLaunch, ToolMcpMount, VendorDriver};
pub use runtime::{
    SharedAgentRuntime, fold_events, materialize_sanitized_codex_home, sanitize_codex_config_toml,
};
