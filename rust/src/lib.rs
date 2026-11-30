//! AgentGenome control & data plane: 6 top-level modules centered on `core::protocol`.

pub mod adapter;
pub mod cli;
pub mod core;
pub mod database;
pub mod teacher;
pub mod trace;

pub use core::protocol::{Error, ErrorCode, Result};
