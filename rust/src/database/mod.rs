//! Subject 4: Database (`SqlitePool`, `SqliteRepository`, `FsArtifactStore`).
//! Depends ONLY on `crate::core::protocol`.

pub mod artifacts;
pub mod pool;
pub mod repositories;

pub use artifacts::FsArtifactStore;
pub use pool::SqlitePool;
pub use repositories::SqliteRepository;
