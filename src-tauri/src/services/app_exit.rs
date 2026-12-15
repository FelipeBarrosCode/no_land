use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use std::time::Duration;

use tauri::{AppHandle, Emitter, Manager, WebviewWindow};
use tauri_plugin_dialog::{DialogExt, MessageDialogButtons};

use super::{
    app_context::AppContext, instance_lifecycle::InstanceLifecycleService,
    provider_creation::ProviderCreationService, vast_api::VastApiClient,
};

pub const QUIT_REQUESTED_EVENT: &str = "app:quit-requested";
pub const QUIT_DISMISSED_EVENT: &str = "app:quit-dismissed";

#[derive(Default)]
pub struct AppExitState {
    approved: AtomicBool,
    request: Mutex<QuitRequest>,
}

#[derive(Default)]
struct QuitRequest {
    pending: bool,
    handled: bool,
    presented: bool,
    fallback: bool,
    cleanup_running: bool,
    generation: u64,
}

impl AppExitState {
    pub fn needs_confirmation(&self, code: Option<i32>) -> bool {
        // An updater restart has already been explicitly requested by the user.
        code != Some(tauri::RESTART_EXIT_CODE) && !self.approved.load(Ordering::SeqCst)
    }

    fn approve(&self) {
        self.approved.store(true, Ordering::SeqCst);
    }

    fn approve_without_cleanup(&self) -> Result<(), String> {
        let mut state = self.request.lock().unwrap_or_else(|e| e.into_inner());
        if !state.pending || !state.presented || state.fallback || state.cleanup_running {
            return Err("There is no available quit confirmation.".into());
        }
        state.pending = false;
        state.handled = false;
        state.presented = false;
        self.approve();
        Ok(())
    }

    pub fn request(&self) -> Option<u64> {
        let mut state = self.request.lock().unwrap_or_else(|e| e.into_inner());
        if state.pending {
            return None;
        }
        state.pending = true;
        state.handled = false;
        state.presented = false;
        state.generation += 1;
        Some(state.generation)
    }

    fn take_request(&self) -> bool {
        let mut state = self.request.lock().unwrap_or_else(|e| e.into_inner());
        if !state.pending || state.fallback || state.handled || state.cleanup_running {
            return false;
        }
        state.handled = true;
        true
    }

    fn cancel(&self) -> bool {
        let mut state = self.request.lock().unwrap_or_else(|e| e.into_inner());
        if state.fallback || state.cleanup_running {
            return false;
        }
        state.pending = false;
        state.handled = false;
        state.presented = false;
        true
    }

    fn begin_cleanup(
        &self,
        fallback_generation: Option<u64>,
    ) -> Result<ConfirmedCleanup<'_>, String> {
        let mut state = self.request.lock().unwrap_or_else(|e| e.into_inner());
        let confirmed_dialog = match fallback_generation {
            Some(generation) => state.fallback && state.generation == generation,
            None => state.presented && !state.fallback,
        };
        if !state.pending || !confirmed_dialog || state.cleanup_running {
            return Err(
                "There is no available quit confirmation, or rental cleanup is already running."
                    .into(),
            );
        }
        state.cleanup_running = true;
        state.fallback = false;
        Ok(ConfirmedCleanup(self))
    }

    fn present(&self) -> bool {
        let mut state = self.request.lock().unwrap_or_else(|e| e.into_inner());
        if !state.pending || state.fallback || state.cleanup_running {
            return false;
        }
        state.presented = true;
        true
    }

    fn claim_fallback(&self, generation: u64) -> bool {
        let mut state = self.request.lock().unwrap_or_else(|e| e.into_inner());
        if state.generation != generation
            || !state.pending
            || state.presented
            || state.fallback
            || state.cleanup_running
        {
            return false;
        }
        state.fallback = true;
        true
    }

    fn finish_fallback(&self, generation: u64) -> bool {
        let mut state = self.request.lock().unwrap_or_else(|e| e.into_inner());
        if state.generation != generation {
            return false;
        }
        state.fallback = false;
        true
    }
}

struct ConfirmedCleanup<'a>(&'a AppExitState);
impl Drop for ConfirmedCleanup<'_> {
    fn drop(&mut self) {
        self.0
            .request
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .cleanup_running = false;
    }
}

struct RentalCleanupGate(Arc<AtomicBool>);
impl Drop for RentalCleanupGate {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

fn remaining_rentals(instances: Vec<crate::models::vast::VastInstance>) -> Vec<u64> {
    let mut ids = instances
        .into_iter()
        .filter(|instance| {
            !matches!(
                instance.status.trim().to_ascii_lowercase().as_str(),
                "destroyed" | "deleted"
            )
        })
        .map(|instance| instance.id)
        .collect::<Vec<_>>();
    ids.sort_unstable();
    ids
}

async fn list_for_quit(api: &VastApiClient) -> Result<Vec<u64>, String> {
    tokio::time::timeout(Duration::from_secs(25), api.list_instances()).await
        .map_err(|_| "Timed out verifying the Vast.ai rental list. No Land is still open.".to_owned())?
        .map(remaining_rentals)
        .map_err(|_| "Could not verify the Vast.ai rental list. Check the account and connection; No Land is still open.".into())
}

async fn destroy_rentals_and_quit(
    app: &AppHandle,
    fallback_generation: Option<u64>,
) -> Result<(), String> {
    let exit_state = app.state::<AppExitState>();
    let _confirmation = exit_state.begin_cleanup(fallback_generation)?;
    let context = app.try_state::<AppContext>().ok_or_else(|| {
        "No Land is still starting. Wait for it to finish and try quitting again.".to_owned()
    })?;
    let _gate = {
        let provisioning = context.orchestration_guard.lock().await;
        context.quit_rental_cleanup.store(true, Ordering::SeqCst);
        let gate = RentalCleanupGate(context.quit_rental_cleanup.clone());
        if *provisioning {
            context.cancel_requested.store(true, Ordering::SeqCst);
        }
        *context.pending_start.lock().await = None;
        gate
    };
    tokio::time::timeout(Duration::from_secs(180), async {
        loop {
            let running = *context.orchestration_guard.lock().await;
            if !running { break; }
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
    }).await.map_err(|_| "Provisioning has not reached a safe stop. No rentals were destroyed; try again when provisioning stops.".to_owned())?;

    let state = context.load_state().await;
    let api_key = state.credentials.vast_api_key;
    if api_key.trim().is_empty() {
        if state.instance.instance_id.is_some()
            || !state.provisioned_servers.is_empty()
            || state.pending_provider_creation.is_some()
        {
            return Err("No Land still tracks rentals or a pending request. Reconnect the Vast.ai account before quitting.".into());
        }
    } else {
        let api = VastApiClient::new(
            context.http_client.clone(),
            context.config.vast_base_url.clone(),
            api_key.clone(),
        );
        if state.pending_provider_creation.is_some() {
            tokio::time::timeout(Duration::from_secs(25), ProviderCreationService::recover(context.inner(), &api))
                .await.map_err(|_| "An earlier rental request is not resolved. No Land is still open.".to_owned())?
                .map_err(|_| "An earlier rental request may have succeeded. Resolve the pending rental in Vast.ai before quitting.".to_owned())?;
        }
        let rentals = list_for_quit(&api).await?;
        let mut unconfirmed = Vec::new();
        for id in rentals {
            if context.load_state().await.credentials.vast_api_key != api_key {
                return Err(
                    "The Vast.ai account changed during cleanup. No Land is still open.".into(),
                );
            }
            let result = tokio::time::timeout(Duration::from_secs(65), async {
                let reservation =
                    InstanceLifecycleService::reserve_destroy(context.inner(), id).await?;
                InstanceLifecycleService::destroy_instance(
                    context.inner(),
                    reservation,
                    &api_key,
                    crate::commands::teardown_destroyed_instance_session(app, context.inner(), id),
                )
                .await
            })
            .await;
            if !matches!(result, Ok(Ok(()))) {
                unconfirmed.push(id);
            }
        }
        let remaining = list_for_quit(&api).await?;
        let latest = context.load_state().await;
        if latest.credentials.vast_api_key != api_key || latest.pending_provider_creation.is_some()
        {
            return Err(
                "The account or a pending rental changed during cleanup. No Land is still open."
                    .into(),
            );
        }
        if !remaining.is_empty() {
            let affected = remaining
                .iter()
                .take(8)
                .map(u64::to_string)
                .collect::<Vec<_>>()
                .join(", ");
            return Err(format!("{} rental(s) remain on Vast.ai ({}). {} destroy request(s) could not be confirmed. No Land is still open; review the rentals or try again.", remaining.len(), affected, unconfirmed.len()));
        }
    }
    exit_state.approve();
    app.exit(0);
    Ok(())
}

/// Called synchronously from BOTH native main-window CloseRequested and Quit.
/// The caller prevents close/exit before invoking this; React is not the guard.
pub fn request_app_quit(app: &AppHandle) {
    let generation = app.state::<AppExitState>().request();
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.emit(QUIT_REQUESTED_EVENT, ());
        #[cfg(target_os = "macos")]
        let _ = app.show();
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
    }
    let Some(generation) = generation else {
        return;
    };
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
        let state = app.state::<AppExitState>();
        if !state.claim_fallback(generation) {
            return;
        }
        let _ = app.emit_to("main", QUIT_DISMISSED_EVENT, ());
        let jobs = match app.try_state::<crate::mcp::McpManager>() {
            Some(manager) => manager.core.active_jobs().await,
            None => 0,
        };
        let handle = app.clone();
        app.dialog().message(format!("Permanently destroy all rentals on the connected Vast.ai account and quit? This skips backups. Unsaved data will be lost. {jobs} local agent jobs will be interrupted."))
            .title("Destroy all rentals and quit")
            .buttons(MessageDialogButtons::OkCancelCustom("Destroy all rentals and quit".into(), "Keep app open".into()))
            .show(move |quit| {
                if !quit {
                    let state = handle.state::<AppExitState>();
                    if state.finish_fallback(generation) && state.cancel() {
                        let _ = handle.emit_to("main", QUIT_DISMISSED_EVENT, ());
                    }
                    return;
                }
                tauri::async_runtime::spawn(async move {
                    if let Err(error) = destroy_rentals_and_quit(&handle, Some(generation)).await {
                        handle.state::<AppExitState>().cancel();
                        handle.dialog().message(error).title("No Land is still open").show(|_| {});
                    }
                });
            });
    });
}

#[tauri::command]
pub fn cancel_app_quit(app: AppHandle, window: WebviewWindow) -> Result<(), String> {
    if window.label() != "main" {
        return Err("Only the main window can cancel exit".into());
    }
    if !app.state::<AppExitState>().cancel() {
        return Err("Wait for rental cleanup to finish.".into());
    }
    let _ = app.emit_to("main", QUIT_DISMISSED_EVENT, ());
    Ok(())
}

#[tauri::command]
pub fn app_quit_dialog_ready(app: AppHandle, window: WebviewWindow) -> Result<bool, String> {
    if window.label() != "main" {
        return Err("Only the main window can present exit confirmation".into());
    }
    Ok(app.state::<AppExitState>().present())
}

#[tauri::command]
pub fn take_app_quit_request(app: AppHandle, window: WebviewWindow) -> Result<bool, String> {
    if window.label() != "main" {
        return Err("Only the main window can read application quit requests".to_string());
    }
    Ok(app.state::<AppExitState>().take_request())
}

#[tauri::command]
pub async fn confirm_app_exit(app: AppHandle, window: WebviewWindow) -> Result<(), String> {
    if window.label() != "main" {
        return Err("Only the main window can confirm application exit".to_string());
    }
    destroy_rentals_and_quit(&app, None).await
}

#[tauri::command]
pub fn quit_without_stopping_rentals(app: AppHandle, window: WebviewWindow) -> Result<(), String> {
    if window.label() != "main" {
        return Err("Only the main window can quit the application".into());
    }
    app.state::<AppExitState>().approve_without_cleanup()?;
    app.exit(0);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::AppExitState;

    #[test]
    fn user_and_programmatic_quit_require_confirmation() {
        let state = AppExitState::default();
        assert!(state.needs_confirmation(None));
        assert!(state.needs_confirmation(Some(0)));
    }

    #[test]
    fn confirmed_exit_does_not_reopen_confirmation() {
        let state = AppExitState::default();
        state.approve();
        assert!(!state.needs_confirmation(Some(0)));
        assert!(!state.needs_confirmation(None));
    }

    #[test]
    fn quitting_without_stopping_rentals_requires_the_rendered_dialog() {
        let state = AppExitState::default();
        assert!(state.approve_without_cleanup().is_err());

        state.request();
        assert!(state.take_request());
        assert!(state.approve_without_cleanup().is_err());
        assert!(state.present());
        assert!(state.approve_without_cleanup().is_ok());

        assert!(!state.needs_confirmation(None));
        assert!(state.begin_cleanup(None).is_err());
        assert!(state.request().is_some());
    }

    #[test]
    fn only_the_confirmed_dialog_can_start_one_cleanup_and_failures_are_retryable() {
        let state = AppExitState::default();
        assert!(state.begin_cleanup(None).is_err());
        let request = state.request().unwrap();
        assert!(state.take_request());
        assert!(state.begin_cleanup(None).is_err());
        assert!(state.present());
        assert!(state.begin_cleanup(Some(request)).is_err());
        let cleanup = state.begin_cleanup(None).unwrap();
        assert!(!state.cancel());
        assert!(state.begin_cleanup(None).is_err());
        assert!(state.needs_confirmation(None));
        drop(cleanup);
        assert!(state.begin_cleanup(None).is_ok());
    }

    #[test]
    fn only_the_current_native_fallback_confirmation_can_start_cleanup() {
        let state = AppExitState::default();
        let request = state.request().unwrap();
        assert!(state.claim_fallback(request));
        assert!(state.begin_cleanup(None).is_err());
        assert!(state.begin_cleanup(Some(request + 1)).is_err());
        assert!(state.begin_cleanup(Some(request)).is_ok());
    }

    #[test]
    fn updater_restart_is_not_intercepted() {
        let state = AppExitState::default();
        assert!(!state.needs_confirmation(Some(tauri::RESTART_EXIT_CODE)));
        assert!(state.needs_confirmation(None));
    }

    #[test]
    fn quit_before_frontend_subscription_is_replayed_once() {
        let state = AppExitState::default();
        assert!(!state.take_request());
        state.request();
        state.request();
        assert!(state.take_request());
        assert!(!state.take_request());
        state.request();
        assert!(
            !state.take_request(),
            "repeated native requests reuse the same dialog"
        );
        state.cancel();
        state.request();
        assert!(
            state.take_request(),
            "a new close after cancel opens a new dialog"
        );
    }

    #[test]
    fn fallback_takes_over_only_if_the_dialog_did_not_render() {
        let state = AppExitState::default();
        let first = state.request().unwrap();
        assert!(state.take_request());
        assert!(
            state.claim_fallback(first),
            "delivery is not proof of rendering"
        );
        assert!(!state.take_request());
        assert!(
            !state.present(),
            "React cannot present a second dialog over native fallback"
        );
        state.finish_fallback(first);
        state.cancel();
        let second = state.request().unwrap();
        assert!(
            !state.claim_fallback(first),
            "old timeout cannot take over a new close"
        );
        assert!(state.present());
        assert!(!state.claim_fallback(second));
    }

    #[test]
    fn web_and_native_presenters_cannot_both_claim_the_dialog() {
        for _ in 0..50 {
            let state = std::sync::Arc::new(AppExitState::default());
            let generation = state.request().unwrap();
            let web = state.clone();
            let native = state.clone();
            let a = std::thread::spawn(move || web.present());
            let b = std::thread::spawn(move || native.claim_fallback(generation));
            assert_ne!(a.join().unwrap(), b.join().unwrap());
        }
    }
}
