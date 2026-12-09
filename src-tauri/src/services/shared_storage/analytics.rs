//! Request-scoped diagnostic preference; never a process-wide storage setting.
tokio::task_local! {
    pub static PERSIST_ANALYTICS: bool;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn simultaneous_transfers_keep_independent_preferences() {
        let (enabled, disabled) = tokio::join!(
            PERSIST_ANALYTICS.scope(true, async {
                tokio::task::yield_now().await;
                bind("StartBackup", serde_json::json!({}))
            }),
            PERSIST_ANALYTICS.scope(false, async {
                tokio::task::yield_now().await;
                bind("StartRestore", serde_json::json!({}))
            }),
        );
        assert_eq!(enabled["persist_analytics"], cfg!(debug_assertions));
        assert_eq!(disabled["persist_analytics"], false);
        assert_eq!(
            bind(
                "StartBackup",
                serde_json::json!({"persist_analytics": true})
            )["persist_analytics"],
            false
        );
    }
}

pub(crate) fn bind(method: &str, mut params: serde_json::Value) -> serde_json::Value {
    if method == "RetryOperation" && !cfg!(debug_assertions) {
        params["persist_analytics"] = serde_json::json!(false);
    }
    if matches!(
        method,
        "StartBackup" | "StartRestore" | "StartSeal" | "StartCheckpoint" | "StartDeletion"
    ) {
        let enabled = cfg!(debug_assertions)
            && PERSIST_ANALYTICS
                .try_with(|enabled| *enabled)
                .unwrap_or(false);
        params["persist_analytics"] = serde_json::json!(enabled);
    }
    params
}
