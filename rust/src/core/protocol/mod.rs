//! Central protocol, domain entities (`Spec`/`Status`), primitives, CRI, and ports.
//! Zero outgoing dependencies to any outer satellite (`database`, `adapter`, `trace`, `teacher`, `cli`).

pub mod compiler;
pub mod cri;
pub mod entities;
pub mod error;
pub mod graph;
pub mod image;
pub mod model;
pub mod ports;
pub mod primitives;
pub(crate) mod yaml_lite;

pub use error::{Error, ErrorCode, Result};
