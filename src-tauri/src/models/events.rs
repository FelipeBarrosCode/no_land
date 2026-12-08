use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::app_state::OrchestrationState;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProvisioningEvent {
    pub state: OrchestrationState,
    pub message: String,
    pub details: Option<String>,
    pub timestamp: DateTime<Utc>,
    pub is_error: bool,
    #[serde(default)]
    pub instance_id: Option<u64>,
}

impl ProvisioningEvent {
    pub fn info(
        state: OrchestrationState,
        message: impl Into<String>,
        details: Option<String>,
    ) -> Self {
        Self {
            state,
            message: message.into(),
            details,
            timestamp: Utc::now(),
            is_error: false,
            instance_id: None,
        }
    }

    pub fn error(
        state: OrchestrationState,
        message: impl Into<String>,
        details: Option<String>,
    ) -> Self {
        Self {
            state,
            message: message.into(),
            details,
            timestamp: Utc::now(),
            is_error: true,
            instance_id: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SharedStorageRestoreCompletedEvent {
    pub operation_id: String,
    pub instance_id: u64,
    pub kind: String,
    pub app_id: String,
    pub display_name: String,
    pub bundle_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SharedStorageProgressEvent {
    pub operation_id: String,
    pub instance_id: u64,
    pub kind: String,
    pub state: String,
    pub phase: Option<String>,
    pub message: Option<String>,
    pub completed_units: Option<u64>,
    pub total_units: Option<u64>,
    pub unit: Option<String>,
    pub fraction: Option<f64>,
    pub completed_objects: Option<u64>,
    pub total_objects: Option<u64>,
    pub object_unit: Option<String>,
    pub completed_bytes: Option<u64>,
    pub total_bytes: Option<u64>,
    pub transferred_bytes: Option<u64>,
    #[serde(default)]
    pub backup_pipeline: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backup_finalization: Option<serde_json::Value>,
    #[serde(default)]
    pub deletion: Option<serde_json::Value>,
    pub ready_to_launch: bool,
    pub cancel_requested: bool,
    pub cancellable: bool,
}
