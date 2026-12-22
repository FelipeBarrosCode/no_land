pub(crate) const RCLONE_INSTALLER: &str =
    include_str!("../../../scripts/ensure_shared_storage_rclone.py");

pub mod agent_handoff;
pub mod agent_runtime;
pub(crate) mod analytics;
pub mod browse;
mod browse_cache;
pub(crate) mod bucket_access;
pub(crate) mod connection_token;
pub(crate) mod connection_transfer;
mod deletion;
pub(crate) mod docker_upload;
pub(crate) mod drive_destination;
pub(crate) mod faststore;
mod faststore_envelope;
pub(crate) mod local_catalog;
pub mod lock_recovery;
mod operation_monitor;
mod operation_submission;

pub mod oauth_flow;
pub mod object_storage;
pub mod provider_profiles;
pub mod rclone_adapter;
pub mod shared_storage_manager;
