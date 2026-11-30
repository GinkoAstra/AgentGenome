//! Subject 1: AgentGenome Core (`protocol` + `api` + `tools` + `scheduler` + `controller` + `server` + `client`).
//! Out-degree strictly = 0: never imports `database`, `adapter`, `trace`, `teacher`, or `cli`.

pub mod api;
pub mod client;
pub mod controller;
pub mod protocol;
pub mod scheduler;
pub mod server;
pub mod tools;
