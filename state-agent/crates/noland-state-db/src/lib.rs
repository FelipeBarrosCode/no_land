//! Ephemeral SQLite runtime database. Not the durable source of truth.

mod checkpoint;
mod metadata_cache;
mod monitoring;
mod persistence;
mod projections;
mod restore;
mod schema;
mod store;
mod telemetry;

pub use checkpoint::LearnedCheckpointGeneration;
pub use metadata_cache::CachedMetadata;
pub use monitoring::OperationMonitoringSnapshot;
pub use store::{DbContentionSnapshot, RestoredPathAssociationInput, StateDb};

pub const SCHEMA_VERSION: i64 = 8;

#[cfg(test)]
mod verification_index_tests;
