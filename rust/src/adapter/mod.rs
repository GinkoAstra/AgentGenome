//! Subject 2: Adapter (`AgentRuntime` CRI implementations via Unified `AgentEvent` IR).
//! Depends ONLY on `crate::core::protocol`.

pub mod drivers;
pub mod ir;
pub mod runtime;

pub use drivers::{CliDriver, CliVendor, PiDriver, ProgramDriver};
pub use ir::{AgentEvent, DriverLaunch, ToolMcpMount, VendorDriver};
pub use runtime::{SharedAgentRuntime, fold_events};
