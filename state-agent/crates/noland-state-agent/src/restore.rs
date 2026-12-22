use std::{
    path::{Path, PathBuf},
    time::Instant,
};

use noland_crypto::MasterKey;
use noland_rclone_adapter::{
    EphemeralRcloneSession, ProviderKind, TransferTuning, TransferWorkload, WorkerResources,
};
use noland_restore::{
    restore_pipelined, DownloadJournal, PipelineOptions, RestorePlan, RestorePrerequisite,
    RestoreTarget,
};
use noland_state_core::path_reconciliation::{self as paths, Anchors, Evidence, PathKnowledge};
use noland_state_core::*;
use noland_storage::{write_guarded_ephemeral_session, RcloneStorage, SharedStorageProvider};

use crate::StateAgent;

fn elapsed_ms(started: Instant) -> u64 {
    started.elapsed().as_millis().min(u64::MAX as u128) as u64
}

fn persist_restore_progress(
    agent: &StateAgent,
    operation_id: uuid::Uuid,
    progress: &mut OperationProgress,
    phase: &str,
    completed_units: u64,
    message: &str,
) -> Result<()> {
    progress.phase = phase.into();
    progress.completed_units = completed_units;
    progress.message = Some(message.into());
    progress.updated_at = chrono::Utc::now();
    agent
        .db
        .set_operation_progress(operation_id, Some(progress))
}

fn persist_restore_failure(
    agent: &StateAgent,
    operation_id: uuid::Uuid,
    metrics: &OperationMetrics,
    error: &str,
) -> Result<()> {
    let Some(mut op) = agent.db.get_operation(operation_id)? else {
        return Ok(());
    };
    op.state = RestoreState::Failed.as_str().into();
    op.updated_at = chrono::Utc::now();
    op.last_error = Some(error.to_string());
    if !op.detail_json.is_object() {
        op.detail_json = serde_json::json!({});
    }
    op.detail_json
        .as_object_mut()
        .expect("operation detail is an object")
        .insert("metrics".into(), serde_json::to_value(metrics)?);
    crate::operation_diagnostics::retain(agent, &mut op)?;
    agent.db.set_operation_metrics(operation_id, metrics)?;
    agent.db.upsert_operation(&op)
}

fn persist_restore_operation(
    agent: &StateAgent,
    operation_id: uuid::Uuid,
    state: RestoreState,
    metrics: &OperationMetrics,
) -> Result<Option<String>> {
    let Some(mut op) = agent.db.get_operation(operation_id)? else {
        return Ok(None);
    };
    op.state = state.as_str().into();
    op.updated_at = chrono::Utc::now();
    if !op.detail_json.is_object() {
        op.detail_json = serde_json::json!({});
    }
    op.detail_json
        .as_object_mut()
        .expect("operation detail is an object")
        .insert("metrics".into(), serde_json::to_value(metrics)?);
    if matches!(
        state,
        RestoreState::Completed | RestoreState::Failed | RestoreState::RolledBack
    ) {
        crate::operation_diagnostics::retain(agent, &mut op)?;
    }
    agent.db.set_operation_metrics(operation_id, metrics)?;
    agent.db.upsert_operation(&op)?;
    Ok(op.detail_json["steam_library_fingerprint"]
        .as_str()
        .map(str::to_owned))
}

pub async fn run_restore_with_session(
    agent: &StateAgent,
    app_id: &AppId,
    bundle_id: uuid::Uuid,
    mode: RestoreMode,
    session: &EphemeralRcloneSession,
    master: &MasterKey,
    operation_id: uuid::Uuid,
) -> Result<()> {
    let (config, _session_guard) =
        write_guarded_ephemeral_session(&agent.config.paths.run_root, session)?;
    let provider = RcloneStorage::try_from_session(session, &config)?;
    run_restore_with_provider(
        agent,
        app_id,
        bundle_id,
        mode,
        session,
        master,
        operation_id,
        &provider,
        |tuning| {
            Ok(RcloneStorage::try_from_session(session, &config)?
                .with_transfer_tuning(tuning)
                .with_reused_pack_reads(&config))
        },
    )
    .await
}

pub(crate) async fn run_restore_with_provider<P: SharedStorageProvider>(
    agent: &StateAgent,
    app_id: &AppId,
    bundle_id: uuid::Uuid,
    mode: RestoreMode,
    session: &EphemeralRcloneSession,
    master: &MasterKey,
    operation_id: uuid::Uuid,
    provider: &dyn SharedStorageProvider,
    create_storage: impl FnOnce(TransferTuning) -> Result<P>,
) -> Result<()> {
    let admission_started = Instant::now();
    let guard = crate::repository::acquire_restore(agent, provider, master, operation_id).await?;
    let repository_admission_ms = elapsed_ms(admission_started);
    let result = run_restore_inner(
        agent,
        app_id,
        bundle_id,
        mode,
        session,
        master,
        operation_id,
        repository_admission_ms,
        create_storage,
    )
    .await;
    let _finalization = result
        .is_ok()
        .then(|| agent.operations.finalization_scope(operation_id));
    // The caller's single credential guard remains alive through remote
    // finalization, including failed transfers.
    let result = guard.finish(result).await;
    if result.is_ok() {
        crate::operation_diagnostics::complete_after_repository_release(agent, operation_id)?;
    }
    result
}

#[allow(clippy::too_many_arguments)]
async fn run_restore_inner<P: SharedStorageProvider>(
    agent: &StateAgent,
    app_id: &AppId,
    bundle_id: uuid::Uuid,
    mode: RestoreMode,
    session: &EphemeralRcloneSession,
    master: &MasterKey,
    operation_id: uuid::Uuid,
    repository_admission_ms: u64,
    create_storage: impl FnOnce(TransferTuning) -> Result<P>,
) -> Result<()> {
    let total_started = Instant::now();
    let mut metrics = OperationMetrics::default();
    let mut progress = OperationProgress::new(RestoreState::FetchingManifest.as_str(), 0);
    progress.unit = Some("files".into());
    progress.detail_json = serde_json::json!({
        "bundle_id": bundle_id,
        "ready_to_launch_reached": false,
        "milestones": [],
    });
    persist_restore_operation(
        agent,
        operation_id,
        RestoreState::FetchingManifest,
        &metrics,
    )?;
    persist_restore_progress(
        agent,
        operation_id,
        &mut progress,
        RestoreState::FetchingManifest.as_str(),
        0,
        "Fetching and verifying the restore manifest",
    )?;
    let provider = ProviderKind::parse(&session.provider).unwrap_or(ProviderKind::Local);
    let baseline_workload = if agent.has_latency_sensitive_sessions()? {
        TransferWorkload::GameplaySafe
    } else {
        TransferWorkload::Throughput
    };
    let workload = baseline_workload.for_active_transfer();
    let resources = WorkerResources::detect();
    let tuning = TransferTuning::from_worker_resources(provider, workload, resources);
    let pipeline_options = PipelineOptions::for_transfer_tuning(resources, workload, &tuning);
    tracing::info!(
        provider = provider.as_str(),
        ?baseline_workload,
        ?workload,
        uploads = tuning.max_parallel_uploads,
        downloads = tuning.max_parallel_downloads,
        rclone_transfers = tuning.rclone_transfers,
        decoder_workers = pipeline_options.max_parallel_packs,
        verification_workers = pipeline_options.reconstruction_workers,
        buffered_chunks = pipeline_options.buffered_chunks,
        io_pressure = resources.io_pressure,
        "resolved automatic shared-storage restore parallelism"
    );
    let transfer_plan = serde_json::json!({
        "baseline_workload": format!("{baseline_workload:?}"),
        "workload": format!("{workload:?}"),
        "logical_cpus": resources.logical_cpus,
        "available_memory_bytes": resources.available_memory,
        "io_pressure": resources.io_pressure,
        "cpu_worker_budget": resources.cpu_workers(workload, 1),
        "requested_download_slots": tuning.max_parallel_downloads,
        "requested_parallel_packs": pipeline_options.max_parallel_packs,
        "requested_verification_workers": pipeline_options.reconstruction_workers,
        "requested_buffered_chunks": pipeline_options.buffered_chunks,
        "requested_inflight_pack_bytes": pipeline_options.max_inflight_pack_bytes,
        "max_parallel_packs": pipeline_options.max_parallel_packs,
        "verification_workers": pipeline_options.reconstruction_workers,
        "verification_pool_workers": 0,
        "buffered_chunks": pipeline_options.buffered_chunks,
        "max_inflight_pack_bytes": pipeline_options.max_inflight_pack_bytes,
    });
    let storage = create_storage(tuning)?;
    let storage = crate::session_storage::SessionStorage::new(storage, agent, session, master);
    let storage_before = storage.operation_metrics();
    let metadata_before = storage.metadata_read_metrics();

    // Dynamic roots such as Steam libraries may appear after the agent starts.
    // Refresh them before resolving the portable logical roots in the manifest.
    let discovery_started = Instant::now();
    if let Err(error) = agent.discover() {
        return Err(error);
    }
    metrics.discovery_duration_ms = elapsed_ms(discovery_started);

    let manifest_started = Instant::now();
    let plan = prepare_restore_with_metadata(
        agent,
        &storage,
        master,
        app_id,
        bundle_id,
        mode,
        operation_id,
    )
    .await;
    metrics.manifest_duration_ms = elapsed_ms(manifest_started);
    let result = match plan {
        Ok((plan, index, metadata_diagnostics)) => {
            let plan = plan.into_shared();
            if plan.manifest.files.is_empty()
                && (mode == RestoreMode::CompleteApplication || plan.manifest.tombstones.is_empty())
            {
                return Err(StateError::Invalid(format!(
                    "bundle {bundle_id} contains no restorable files"
                )));
            }
            let priority_plan = plan.priority_plan();
            let reports_launch_ready = !crate::hosted::is_hosted(&plan.manifest.app.app_id)
                || (mode != RestoreMode::PersonalState
                    && plan.manifest.mode == BackupMode::CompleteApplication);
            let total_files = u64::try_from(priority_plan.entries.len()).unwrap_or(u64::MAX);
            let ready_to_launch_files = u64::try_from(
                priority_plan
                    .entries_for(RestoreTarget::ReadyToLaunch)
                    .count(),
            )
            .unwrap_or(u64::MAX);
            progress.total_units = Some(total_files);
            progress.detail_json = serde_json::json!({
                "bundle_id": bundle_id,
                "restore_id": plan.restore_id,
                "ready_to_launch_files": ready_to_launch_files,
                "total_files": total_files,
                "ready_to_launch_reached": false,
                "milestones": [],
                "target": "READY_TO_LAUNCH",
                "transfer_plan": transfer_plan,
                "remote_metadata": metadata_diagnostics,
                "restore_startup": {
                    "repository_admission_ms": repository_admission_ms,
                    "discovery_ms": metrics.discovery_duration_ms,
                    "prepare_metadata_ms": metrics.manifest_duration_ms,
                },
            });
            let library_choice = persist_restore_operation(
                agent,
                operation_id,
                RestoreState::CheckingPrerequisites,
                &metrics,
            )?;
            persist_restore_progress(
                agent,
                operation_id,
                &mut progress,
                RestoreState::CheckingPrerequisites.as_str(),
                0,
                "Planning launch-critical and remaining restore work",
            )?;

            let restore_result = async {
                let roots = prepare_with_library(agent, &plan.manifest, library_choice.as_deref())?;
                let local_plan = plan.clone().with_prerequisites(steam_restore_prerequisites(&plan.manifest, &roots, mode));
                let manifest_app = &plan.manifest.app;
                // A retry must not replace an already localized registration
                // with the source machine's path before rollback is possible.
                let preserve_runtime = manifest_app.canonical_executable.as_ref()
                    .is_some_and(|path| !path.starts_with(&agent.config.home))
                    && agent.db.runtime_binding_required(&manifest_app.app_id)?;
                agent.db.upsert_app(&AppIdentity {
                    app_id: manifest_app.app_id.clone(),
                    display_name: manifest_app.display_name.clone(),
                    canonical_executable: if preserve_runtime { None } else { manifest_app.canonical_executable.clone() },
                    desktop_entry_id: manifest_app.desktop_entry_id.clone(),
                    steam_app_id: manifest_app.steam_app_id,
                    launcher: manifest_app.launcher,
                    aliases: manifest_app.aliases.clone(),
                    identity_confidence: 1.0,
                    icon_path: manifest_app.icon_path.clone(),
                })?;

                // The pipeline uses the authenticated index directly. A future
                // backup can seed its repository-wide chunk cache in load_parent.
                // Restore retries reuse verified local pack/chunk caches directly. Their old
                // journal rows are not needed for resume and would pollute this attempt's totals.
                agent.db.delete_sync_journal_entries_for_kind_direction(
                    operation_id,
                    ContentObjectKind::Pack,
                    SyncDirection::Download,
                )?;
                let download_journal = Some(DownloadJournal {
                    db: &agent.db,
                    operation_id,
                });

                persist_restore_operation(agent, operation_id, RestoreState::Applying, &metrics)?;
                let report = restore_pipelined(
                    &storage,
                    master,
                    &local_plan,
                    &index,
                    &roots,
                    Some(&agent.db),
                    download_journal,
                    pipeline_options,
                    |sample| {
                        progress.total_units = Some(sample.total_entries);
                        progress.unit = Some("files".into());
                        progress.detail_json["ready_to_launch_reached"] =
                            serde_json::json!(reports_launch_ready && sample.ready_to_launch);
                        // Admission can tighten explicit options if resources
                        // changed during manifest/index preparation. Keep legacy
                        // plan labels truthful as well as the requested/effective
                        // counts recorded in the pipeline's I/O diagnostics.
                        progress.detail_json["transfer_plan"]["max_parallel_packs"] =
                            serde_json::json!(sample.io.effective_parallel_packs);
                        progress.detail_json["transfer_plan"]["verification_workers"] =
                            serde_json::json!(sample.io.effective_verification_workers);
                        progress.detail_json["transfer_plan"]["verification_pool_workers"] =
                            serde_json::json!(sample.io.verification_pool_workers);
                        progress.detail_json["transfer_plan"]["buffered_chunks"] =
                            serde_json::json!(sample.io.effective_buffered_chunks);
                        progress.detail_json["transfer_plan"]["max_inflight_pack_bytes"] =
                            serde_json::json!(sample.io.max_inflight_pack_bytes);
                        progress.detail_json["pipeline"] = serde_json::json!({
                            "phase": sample.phase,
                            "checked_files": sample.checked_entries,
                            "rollback_files": sample.rollback_entries,
                            "preflight_duration_ms": sample.preflight_duration_ms,
                            "rollback_duration_ms": sample.rollback_duration_ms,
                            "version": 2,
                            "assembled_bytes": sample.assembled_bytes,
                            "verified_bytes": sample.verified_bytes,
                            "readback_bytes": sample.readback_bytes,
                            "published_bytes": sample.published_bytes,
                            "total_bytes": sample.total_bytes,
                            "reused_files": sample.reused_entries,
                            "elapsed_ms": sample.elapsed_ms,
                            "files_per_second": sample.completed_entries as f64 * 1000.0 / sample.elapsed_ms.max(1) as f64,
                            "assembled_bytes_per_second": sample.assembled_bytes as f64 * 1000.0 / sample.elapsed_ms.max(1) as f64,
                            "io": sample.io,
                        });
                        if reports_launch_ready && sample.ready_to_launch {
                            progress.detail_json["milestones"] =
                                serde_json::json!(["READY_TO_LAUNCH"]);
                        }
                        persist_restore_progress(
                            agent,
                            operation_id,
                            &mut progress,
                            RestoreState::Applying.as_str(),
                            sample.completed_entries,
                            &format!("{} · {:.1} MiB assembled · {:.1} MiB verified · {:.1} MiB extra read-back", sample.phase,
                                sample.assembled_bytes as f64 / 1_048_576.0,
                                sample.verified_bytes as f64 / 1_048_576.0,
                                sample.readback_bytes as f64 / 1_048_576.0),
                        )
                    },
                )
                .await?;
                metrics.restore_apply_duration_ms = report.apply_duration_ms;
                metrics.download_duration_ms = report.pipeline_duration_ms;
                progress.detail_json["pipeline"]["io"] = serde_json::to_value(&report.io)?;
                progress.detail_json["pipeline"]["elapsed_ms"] = serde_json::json!(report.pipeline_duration_ms);
                progress.detail_json["total_packs"] = serde_json::json!(report.packs_downloaded);
                progress.detail_json["complete_published_files"] =
                    serde_json::json!(report.restore.published_entries);
                progress.detail_json["complete_reused_files"] =
                    serde_json::json!(report.restore.reused_entries);
                if reports_launch_ready {
                    progress.detail_json["ready_to_launch_reached"] = serde_json::json!(true);
                    progress.detail_json["milestones"] =
                        serde_json::json!(["READY_TO_LAUNCH"]);
                }
                // A personal-state selection from a complete bundle is not a
                // complete local parent. Only a successful, fully selected
                // publication may enable backup's unchanged-parent shortcut.
                let restored_all_files = priority_plan.entries.len() == plan.manifest.files.len()
                    && report.restore.published_entries + report.restore.reused_entries
                        == plan.manifest.files.len();
                let cache_started = Instant::now();
                let cache_result = if restored_all_files {
                    crate::backup::remember_restored_parent(agent, &plan.manifest)
                } else {
                    Ok(())
                };
                progress.detail_json["post_commit_cache_us"] = serde_json::json!(cache_started.elapsed().as_micros().min(u128::from(u64::MAX)) as u64);
                if let Err(error) = cache_result {
                        // The filesystem and index already committed. Cache
                        // failure must not relabel that durable restore failed.
                        tracing::warn!(%error, %bundle_id, "restored backup parent cache unavailable");
                        progress.detail_json["incremental_parent_cache_error"] =
                            serde_json::json!(error.to_string());
                }
                progress.detail_json["restored_all_manifest_files"] = serde_json::json!(restored_all_files);
                if let Some(session) = agent.config.docker_session.as_ref() {
                    // The verified restore roots distinguish a runtime archive from a
                    // normal native install. Use this manifest, even for retained backups.
                    let archive = crate::docker_upload::runtime_archive_path(
                        session, &manifest_app.app_id, &manifest_app.display_name,
                    );
                    progress.detail_json["runtime_import"] = if restored_all_files
                        && mode == RestoreMode::CompleteApplication
                        && roots.xdg_data_home.as_ref() == Some(&archive)
                    {
                        serde_json::json!({
                            "display_name": manifest_app.display_name,
                            "source_executable": manifest_app.canonical_executable,
                        })
                    } else {
                        serde_json::Value::Null
                    };
                }
                Ok(())
            }
            .await;

            let terminal_pack_release = plan.release_staged_pack_links();
            // Streaming owns only this workspace's fallback scratch files. Do not
            // prune other operations' shared pack cache while releasing our links.
            let terminal_pack_cleanup = terminal_pack_release;
            match restore_result {
                Ok(()) => {
                    progress.detail_json["terminal_pack_cache_cleanup"] =
                        match terminal_pack_cleanup {
                            Ok(released) => serde_json::json!({
                                "staged_links_released": released,
                                "cleanup_required": false,
                            }),
                            Err(_) => serde_json::json!({
                                "status": "CLEANUP_REQUIRED",
                                "cleanup_required": true,
                                "reason": "staged_pack_link_release_failed",
                            }),
                        };
                    // Publication is already durable. Scratch/link cleanup is
                    // diagnostic, never evidence that files were rolled back.
                    Ok(())
                }
                Err(error) => {
                    if let Err(cleanup_error) = terminal_pack_cleanup {
                        progress.detail_json["terminal_pack_cache_cleanup"] = serde_json::json!({
                            "status": "CLEANUP_REQUIRED",
                            "cleanup_required": true,
                            "reason": "staged_pack_link_release_failed",
                        });
                        tracing::warn!(
                            restore_id = %plan.restore_id,
                            %cleanup_error,
                            "failed to clear restore pack cache after terminal failure"
                        );
                    }
                    Err(error)
                }
            }
        }
        Err(error) => Err(error),
    };
    let storage_metrics = storage.operation_metrics().saturating_sub(storage_before);
    metrics.bytes_downloaded = storage_metrics.bytes_downloaded;
    metrics.bytes_uploaded = storage_metrics.bytes_uploaded;
    metrics.num_rclone_invocations = storage_metrics.rclone_invocations;
    metrics.num_remote_stat_calls = storage_metrics.remote_stat_calls;
    metrics.num_remote_list_calls = storage_metrics.remote_list_calls;
    metrics.num_remote_mkdir_calls = storage_metrics.remote_mkdir_calls;
    metrics.num_remote_upload_calls = storage_metrics.remote_upload_calls;
    metrics.num_remote_download_calls = storage_metrics.remote_download_calls;
    metrics.total_duration_ms = elapsed_ms(total_started);
    progress.detail_json["remote_metadata"]["provider_io"] = serde_json::to_value(
        storage
            .metadata_read_metrics()
            .saturating_sub(metadata_before),
    )?;
    progress.detail_json["remote_metadata"]["catalog_cache"] = storage.metadata_metrics();
    match &result {
        Ok(()) => {
            let completed_units = progress.total_units.unwrap_or(progress.completed_units);
            persist_restore_progress(
                agent,
                operation_id,
                &mut progress,
                RestoreState::Validating.as_str(),
                completed_units,
                "Data restored; finalizing repository admission",
            )?;
            persist_restore_operation(agent, operation_id, RestoreState::Validating, &metrics)?;
            crate::operation_diagnostics::prepare_completion(
                agent,
                operation_id,
                RestoreState::Validating.as_str(),
                RestoreState::Completed.as_str(),
            )?;
        }
        Err(error) => {
            let completed_units = progress.completed_units;
            progress.detail_json["failed"] = serde_json::json!(true);
            if let Err(persist_error) = persist_restore_progress(
                agent,
                operation_id,
                &mut progress,
                RestoreState::Failed.as_str(),
                completed_units,
                &error.to_string(),
            ) {
                tracing::warn!(
                    %operation_id,
                    %persist_error,
                    "failed to persist restore failure progress"
                );
            }
            if let Err(persist_error) =
                persist_restore_failure(agent, operation_id, &metrics, &error.to_string())
            {
                tracing::warn!(
                    %operation_id,
                    %persist_error,
                    "failed to persist restore failure metrics"
                );
            }
        }
    }
    result
}

async fn prepare_restore_with_metadata(
    agent: &StateAgent,
    provider: &dyn SharedStorageProvider,
    master: &MasterKey,
    app_id: &AppId,
    bundle_id: uuid::Uuid,
    mode: RestoreMode,
    operation_id: uuid::Uuid,
) -> Result<(
    RestorePlan,
    Vec<noland_pack::PackIndexEntry>,
    serde_json::Value,
)> {
    let (manifest, index, diagnostics) = crate::backup::read_restore_metadata(
        agent,
        provider,
        master,
        app_id,
        bundle_id,
        operation_id,
    )
    .await?;
    let restore_id = uuid::Uuid::new_v4();
    let staging = agent.config.paths.restore_dir(&restore_id.to_string());
    for child in ["packs", "materialized/.chunks", "pre_restore", "logs"] {
        if let Err(error) = std::fs::create_dir_all(staging.join(child)) {
            // Only this newly allocated workspace, never the shared pack cache.
            let _ = std::fs::remove_dir_all(&staging);
            return Err(error.into());
        }
    }
    Ok((
        RestorePlan {
            restore_id,
            staging,
            pack_cache: agent.config.paths.cache.join("restore-packs"),
            manifest,
            mode,
        },
        index,
        diagnostics,
    ))
}

fn steam_restore_prerequisites(
    bundle: &BundleManifest,
    roots: &LogicalRootMap,
    mode: RestoreMode,
) -> Vec<RestorePrerequisite> {
    if mode != RestoreMode::CompleteApplication {
        return Vec::new();
    }
    let Some(steam_app_id) = paths::steam_id(bundle) else {
        return Vec::new();
    };
    let Some((target_dir, install_dir)) = steam_install_location_from_manifest(bundle, roots)
    else {
        return Vec::new();
    };
    let manifest = format!(
        "\"AppState\"\n{{\n\t\"appid\"\t\t\"{steam_app_id}\"\n\t\"name\"\t\t\"{}\"\n\t\"StateFlags\"\t\t\"4\"\n\t\"installdir\"\t\t\"{}\"\n}}\n",
        escape_acf_value(&bundle.app.display_name),
        escape_acf_value(&install_dir),
    );
    vec![RestorePrerequisite {
        root: target_dir,
        relative_path: format!("appmanifest_{steam_app_id}.acf"),
        contents: manifest.into_bytes(),
    }]
}

pub(crate) fn prepare_restore_roots(
    agent: &StateAgent,
    bundle: &BundleManifest,
) -> Result<LogicalRootMap> {
    prepare_with_library(agent, bundle, None)
}

fn library_fingerprint(path: &Path) -> String {
    blake3::hash(path.as_os_str().as_encoded_bytes())
        .to_hex()
        .to_string()
}

fn library_conflict(roots: &LogicalRootMap) -> StateError {
    let choices = roots
        .steam_libraries
        .iter()
        .take(16)
        .map(|(id, path)| format!("{id}={}", library_fingerprint(path)))
        .collect::<Vec<_>>();
    StateError::Conflict(format!(
        "Choose a Steam library using steam_library_fingerprint: {}",
        choices.join(", ")
    ))
}

fn prepare_with_library(
    agent: &StateAgent,
    bundle: &BundleManifest,
    choice: Option<&str>,
) -> Result<LogicalRootMap> {
    if choice.is_some()
        && (agent.config.docker_session.is_some()
            || paths::steam_id(bundle).is_none()
            || crate::hosted::is_hosted(&bundle.app.app_id))
    {
        return Err(StateError::Invalid(
            "Steam library selection not applicable".into(),
        ));
    }
    if crate::hosted::is_hosted(&bundle.app.app_id) {
        return crate::hosted::restore_roots(agent, bundle);
    }
    if agent.config.docker_session.is_some() {
        return crate::docker_upload::restore_roots(agent, bundle);
    }
    if let Some(id) = bundle.app.app_id.as_str().strip_prefix("quicksave.manual.") {
        return manual_restore_roots(bundle, &agent.config.home, id);
    }
    let mut roots = agent.roots.lock().clone();
    let mut knowledge = PathKnowledge::default();
    let selected = choice
        .map(|digest| {
            roots
                .steam_libraries
                .values()
                .find(|path| library_fingerprint(path) == digest)
                .cloned()
                .ok_or_else(|| {
                    StateError::Conflict("selected Steam library no longer registered".into())
                })
        })
        .transpose()?;
    if let Some(path) = &selected {
        knowledge.observe("library", path.clone(), Evidence::Confirmed)?;
    }
    let app = paths::steam_id(bundle);
    if bundle.app.app_id.as_str().starts_with("steam:") && app.is_none() {
        return Err(StateError::Integrity(
            "inconsistent Steam application identity".into(),
        ));
    }
    let profile = bundle.environment["wine_profile_v1"].as_str();
    let mut wine_users = std::collections::BTreeSet::new();
    // A source library number isn't a machine-independent ID. Prefer the
    // current installation, even if another disk reused the original number.
    if let (Some(id), Some(scan)) = (app, agent.steam.lock().as_ref()) {
        for game in scan.apps.iter().filter(|game| game.app_id == id) {
            let library = roots
                .steam_libraries
                .get(&game.library_id)
                .ok_or_else(|| StateError::Conflict("Steam discovery changed".into()))?;
            if selected.as_ref().is_some_and(|path| path != library) {
                continue;
            }
            let leaf = game
                .install_dir
                .strip_prefix(library.join("common"))
                .map_err(|_| StateError::UnsafePath("Steam installation outside common".into()))?;
            if leaf.components().count() != 1 || leaf.file_name().is_none() {
                return Err(StateError::UnsafePath("invalid Steam installation".into()));
            }
            knowledge.observe("install", game.install_dir.clone(), Evidence::Observed)?;
            knowledge.observe("library", library.clone(), Evidence::Observed)?;
            if let Some(prefix) = &game.prefix {
                knowledge.observe("prefix", prefix.clone(), Evidence::Observed)?;
            }
        }
    }
    let observed = knowledge
        .resolve("library")
        .map_err(|_| library_conflict(&roots))?;
    let installed = knowledge.resolve("install")?;
    let preferred = observed
        .map(Path::to_owned)
        .or_else(|| preferred_steamapps_dir(&roots));
    let mut libraries = std::collections::BTreeSet::new();
    let mut install_name = None;
    let mut renamed = std::collections::BTreeSet::new();
    let ambiguous = observed.is_none()
        && roots
            .steam_libraries
            .values()
            .any(|p| Some(p) != preferred.as_ref());
    // Fold into the original library pass. Only parse each distinct token
    // once, including deletion-only roots. Never publish aliases globally.
    for (token, relative) in bundle
        .files
        .iter()
        .map(|f| (&f.logical_root, &f.relative_path))
        .chain(
            bundle
                .tombstones
                .iter()
                .map(|f| (&f.logical_root, &f.relative_path)),
        )
    {
        if ambiguous && token.starts_with("$PROTON_PREFIX:") {
            return Err(library_conflict(&roots));
        }
        if let Some(source) = profile
            .filter(|_| token.starts_with("$WINE_PREFIX:") || token.starts_with("$BOTTLES_PREFIX:"))
        {
            let Some(user) = relative
                .strip_prefix("drive_c/users/")
                .and_then(|p| p.split('/').next())
            else {
                continue;
            };
            if wine_users.insert((token, user)) {
                if wine_users.len() > 128 {
                    return Err(StateError::Invalid("too many Wine profiles".into()));
                }
                if user != agent.config.user && noland_cas::blake3_hex(user.as_bytes()) == source {
                    let binding = match LogicalRoot::parse(token) {
                        Some(LogicalRoot::WinePrefix { id }) => AppId::launcher("wine", &id),
                        Some(LogicalRoot::BottlesPrefix { id }) => AppId::launcher("bottles", &id),
                        _ => unreachable!(),
                    };
                    if binding != bundle.app.app_id || agent.config.user.contains('/') {
                        return Err(StateError::Conflict("unverified Wine profile".into()));
                    }
                    roots.restore_rules.insert(
                        token,
                        &format!("drive_c/users/{user}"),
                        &format!("drive_c/users/{}", agent.config.user),
                        true,
                    )?;
                }
            }
            continue;
        }
        let Some(id) = token.strip_prefix("$STEAM_LIBRARY:") else {
            continue;
        };
        if libraries.insert(id) {
            if libraries.len() > 128 || id.is_empty() || id.len() > 512 {
                return Err(StateError::Invalid("invalid Steam library scope".into()));
            }
            if let Some(path) = observed {
                roots.steam_libraries.insert(id.into(), path.to_owned());
            } else {
                if ambiguous {
                    return Err(library_conflict(&roots));
                }
                if let Some(path) = &preferred {
                    roots.steam_libraries.insert(id.into(), path.clone());
                }
            }
        }
        if let (Some(path), Some(tail)) = (installed, relative.strip_prefix("common/")) {
            let name = tail.split('/').next().unwrap_or_default();
            if install_name.is_some_and(|old| old != name) {
                return Err(StateError::Conflict(
                    "multiple installation directories".into(),
                ));
            }
            if renamed.insert(token) {
                install_name = Some(name);
                let current = path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .ok_or_else(|| StateError::UnsafePath("invalid install name".into()))?;
                if current != name {
                    roots.restore_rules.insert(
                        token,
                        &format!("common/{name}"),
                        &format!("common/{current}"),
                        true,
                    )?;
                }
            }
        }
    }
    if let Some(id) = app {
        if let Some(path) = installed {
            roots
                .app_install_roots
                .insert(bundle.app.app_id.to_string(), path.to_owned());
        }
        if let Some(prefix) = knowledge.resolve("prefix")? {
            roots.proton_prefixes.insert(id, prefix.to_owned());
        } else if let Some(library) = preferred {
            let predicted = library.join("compatdata").join(id.to_string()).join("pfx");
            if observed.is_some() {
                roots.proton_prefixes.insert(id, predicted);
            } else {
                roots.proton_prefixes.entry(id).or_insert(predicted);
            }
        }
    }
    reconcile_portable_roots(bundle, &mut roots, ambiguous)?;

    Ok(roots)
}

// Manual selections have no Steam identity or portable runtime anchor. Never
// interpret a source drive, display name or path hint as a local destination.
fn manual_restore_roots(bundle: &BundleManifest, home: &Path, id: &str) -> Result<LogicalRootMap> {
    let invalid = || StateError::Integrity("Invalid QuickSave manual root layout".into());
    let frame = &bundle.environment["quicksave_native_root_layouts"];
    let native = &bundle.environment["quicksave_native"];
    let uuid = |s: &str| uuid::Uuid::parse_str(s).is_ok_and(|v| v.to_string() == s);
    let digest = |s: &str| {
        s.len() == 64
            && s.bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    };
    if !(uuid(id) || digest(id)) {
        return Err(invalid());
    }
    // No Land re-captures imported selections relative to Downloads. Only
    // accept the namespace produced below, never an arbitrary Downloads path
    // or a fallback for a damaged native frame.
    if bundle
        .environment
        .get("quicksave_native_root_layouts")
        .is_none()
        && bundle.environment.get("quicksave_native").is_none()
    {
        let prefix = format!("QuickSave/{id}/");
        let paths = bundle
            .files
            .iter()
            .map(|f| (&f.logical_root, &f.relative_path))
            .chain(
                bundle
                    .tombstones
                    .iter()
                    .map(|t| (&t.logical_root, &t.relative_path)),
            );
        if bundle.files.is_empty() && bundle.tombstones.is_empty() {
            return Err(invalid());
        }
        for (token, relative) in paths {
            let (root, tail) = relative
                .strip_prefix(&prefix)
                .and_then(|s| s.split_once('/'))
                .ok_or_else(invalid)?;
            if token != "$DOWNLOADS"
                || !(uuid(root) || digest(root))
                || tail.contains(['\\', '\0'])
                || tail.split('/').any(|part| matches!(part, "" | "." | ".."))
            {
                return Err(invalid());
            }
        }
        return Ok(LogicalRootMap {
            downloads: Some(home.join("Downloads")),
            ..Default::default()
        });
    }
    if frame["version"] != 1
        || frame["app_id"] != bundle.app.app_id.as_str()
        || !matches!(
            frame["platform"].as_str(),
            Some("windows" | "linux" | "macos")
        )
        || frame["platform"] != native["platform"]
        || frame["software_instance_id"] != native["software_instance_id"]
        || frame["software_instance_id"]
            .as_str()
            .is_none_or(|s| s.is_empty() || s.len() > 256)
    {
        return Err(invalid());
    }
    let layouts = frame["roots"]
        .as_array()
        .filter(|v| (1..=64).contains(&v.len()))
        .ok_or_else(invalid)?;
    let base = home.join("Downloads/QuickSave").join(id);
    let mut roots = LogicalRootMap::default();
    let mut files = std::collections::BTreeMap::new();
    for layout in layouts {
        let root_id = layout["root_id"]
            .as_str()
            .filter(|s| {
                !s.is_empty()
                    && s.len() <= 256
                    && !s.contains(['/', '\\'])
                    && !s.chars().any(char::is_control)
            })
            .ok_or_else(invalid)?;
        let key = paths::native_key(bundle.app.app_id.as_str(), root_id);
        let token = layout["logical_root"].as_str().ok_or_else(invalid)?;
        if token.strip_prefix("$NOLAND_CUSTOM_ROOT:") != Some(key.as_str()) {
            return Err(invalid());
        }
        let leaf = layout["leaf_name"].as_str().ok_or_else(invalid)?;
        if matches!(leaf, "" | "." | "..")
            || leaf.len() > 255
            || leaf.contains(['/', '\\', ':'])
            || leaf.chars().any(char::is_control)
        {
            return Err(StateError::UnsafePath("Unsafe QuickSave basename".into()));
        }
        // Separate equal basenames from different drives and keep the binding
        // stable across retries, partial selections and deletion-only manifests.
        let parent = base.join(if uuid(root_id) {
            root_id.to_owned()
        } else {
            blake3::hash(root_id.as_bytes()).to_hex().to_string()
        });
        let target = match layout["source_kind"].as_str() {
            Some("directory") => parent.join(leaf),
            Some("file") => {
                // The file's relative path already contains the basename.
                files.insert(token, leaf);
                parent
            }
            _ => return Err(invalid()),
        };
        if roots.custom_roots.insert(key, target).is_some() {
            return Err(invalid());
        }
    }
    let validate = |token: &str, relative: &str, regular: bool| -> Result<()> {
        if token
            .strip_prefix("$NOLAND_CUSTOM_ROOT:")
            .is_none_or(|key| !roots.custom_roots.contains_key(key))
            || files
                .get(token)
                .is_some_and(|leaf| !regular || *leaf != relative)
            || relative.contains('\\')
            || relative
                .split('/')
                .any(|part| matches!(part, "" | "." | ".."))
        {
            return Err(invalid());
        }
        Ok(())
    };
    for file in &bundle.files {
        validate(
            &file.logical_root,
            &file.relative_path,
            file.file_type == "file" && file.symlink_target.is_none(),
        )?;
    }
    for deletion in &bundle.tombstones {
        validate(&deletion.logical_root, &deletion.relative_path, true)?;
    }
    Ok(roots)
}

fn reconcile_portable_roots(
    bundle: &BundleManifest,
    roots: &mut LogicalRootMap,
    ambiguous: bool,
) -> Result<()> {
    let mut rows = paths::portable_paths(bundle)?;
    let learned = bundle.environment.get("confirmed_paths_v1");
    if rows.is_empty() && learned.is_none() {
        return Ok(());
    }
    let Some(id) = paths::steam_id(bundle) else {
        return Ok(());
    };
    let native = Anchors::session(roots);
    let frame = &bundle.environment["quicksave_native_root_layouts"];
    if frame["version"] != 1
        || frame["app_id"] != bundle.app.app_id.as_str()
        || frame["software_instance_id"].as_str().is_none()
        || frame["software_instance_id"]
            != bundle.environment["quicksave_native"]["software_instance_id"]
    {
        return Err(StateError::Integrity("unbound portable root frame".into()));
    }
    let layouts = frame["roots"]
        .as_array()
        .filter(|v| v.len() <= 64)
        .ok_or_else(|| StateError::Integrity("invalid portable layout".into()))?;
    for layout in layouts {
        if layout["source_kind"] != "directory"
            || !matches!(layout["role"].as_str(), Some("save" | "config" | "data"))
        {
            continue;
        }
        let Some(token) = layout["logical_root"].as_str() else {
            continue;
        };
        let Some(root_id) = layout["root_id"]
            .as_str()
            .filter(|s| !s.is_empty() && s.len() <= 256)
        else {
            continue;
        };
        let source: paths::PortablePath = if let Some(fact) = learned.and_then(|v| v.get(token)) {
            serde_json::from_value(fact.clone())?
        } else if let Some(path) = rows.remove(token) {
            path
        } else {
            continue;
        };
        let Some(LogicalRoot::NolandCustomRoot { id: key }) = LogicalRoot::parse(token) else {
            continue;
        };
        // A foreign path hint must never authorize a write to arbitrary HOME
        // or an unrelated program. Accept only app-scoped native save rules
        // or a Windows personal-data location inside this game's prefix.
        if key != paths::native_key(bundle.app.app_id.as_str(), root_id)
            || roots.custom_roots.contains_key(&key)
        {
            continue;
        }
        let native_target = native.translate(Some(id), &source).filter(|path| match id {
            413150 => roots
                .xdg_config_home
                .as_ref()
                .is_some_and(|base| path.starts_with(base.join("StardewValley/Saves"))),
            105600 => roots
                .xdg_data_home
                .as_ref()
                .is_some_and(|base| path.starts_with(base.join("Terraria"))),
            _ => false,
        });
        if native_target.is_none() && ambiguous {
            return Err(library_conflict(roots));
        }
        let target = native_target
            .or_else(|| {
                let mut windows = Anchors::default();
                windows.proton(roots.proton_prefixes.get(&id)?);
                windows.translate(None, &source)
            })
            .ok_or_else(|| {
                StateError::Conflict("no compatible save mapping for target runtime".into())
            })?;
        roots.custom_roots.insert(key, target);
    }
    Ok(())
}

fn preferred_steamapps_dir(roots: &LogicalRootMap) -> Option<PathBuf> {
    roots
        .steam_libraries
        .values()
        .next()
        .cloned()
        .or_else(|| roots.steam_root.as_ref().map(|root| root.join("steamapps")))
}

fn steam_install_location_from_manifest(
    bundle: &BundleManifest,
    roots: &LogicalRootMap,
) -> Option<(PathBuf, String)> {
    let logical_location = bundle.files.iter().find_map(|file| {
        let Some(LogicalRoot::SteamLibrary { id }) = file.logical_root_parsed() else {
            return None;
        };
        let relative = roots
            .restore_rules
            .apply(&file.logical_root, &file.relative_path)
            .ok()?;
        let install_dir = steam_install_dir_from_path(Path::new(relative.as_ref()))?;
        Some((roots.steam_libraries.get(&id)?.clone(), install_dir))
    });
    if logical_location.is_some() {
        return logical_location;
    }

    let install_dir = bundle
        .app
        .canonical_executable
        .as_deref()
        .and_then(steam_install_dir_from_path)?;
    Some((preferred_steamapps_dir(roots)?, install_dir))
}

fn steam_install_dir_from_path(path: &Path) -> Option<String> {
    let components = path
        .components()
        .filter_map(|component| component.as_os_str().to_str())
        .collect::<Vec<_>>();
    components
        .windows(3)
        .find(|parts| {
            parts[0].eq_ignore_ascii_case("steamapps") && parts[1].eq_ignore_ascii_case("common")
        })
        .map(|parts| parts[2].to_string())
        .or_else(|| {
            components
                .first()
                .is_some_and(|component| component.eq_ignore_ascii_case("common"))
                .then(|| components.get(1).map(|component| (*component).to_string()))
                .flatten()
        })
        .filter(|install_dir| !install_dir.is_empty())
}

fn escape_acf_value(value: &str) -> String {
    value.replace('"', "'")
}

#[cfg(test)]
#[path = "restore_claim_tests.rs"]
mod claim_tests;

#[cfg(test)]
mod tests {
    use super::{
        preferred_steamapps_dir, prepare_restore_roots, steam_install_dir_from_path,
        steam_restore_prerequisites,
    };
    use crate::{AgentConfig, StateAgent};
    use chrono::Utc;
    use noland_state_core::{
        AppId, AppIdentity, BackupMode, BundleManifest, LogicalRootMap, ManifestApp,
        ManifestSource, RestoreMode,
    };
    use std::path::{Path, PathBuf};
    use uuid::Uuid;

    #[test]
    fn completed_restore_retains_final_pipeline_report_and_runtime_metrics() {
        use noland_state_core::{
            OperationMetrics, OperationProgress, OperationRecord, RestoreState,
        };
        let root = crate::index_test_support::root("restore-final-metrics");
        let agent = StateAgent::boot(AgentConfig::isolated(root.join("agent"))).unwrap();
        let id = Uuid::new_v4();
        agent
            .db
            .upsert_operation(&OperationRecord {
                operation_id: id,
                kind: "restore".into(),
                app_id: None,
                state: "APPLYING".into(),
                created_at: Utc::now(),
                updated_at: Utc::now(),
                last_error: None,
                detail_json: serde_json::json!({}),
            })
            .unwrap();
        let mut progress = OperationProgress::new("COMPLETED", 2);
        let io = noland_restore::PipelineIoMetrics {
            write_us: 42,
            ..Default::default()
        };
        progress.detail_json = serde_json::json!({
            "pipeline": {"readback_bytes":10, "verified_bytes":20, "io": io},
            "remote_metadata": {"fetch_duration_ms":30},
        });
        agent
            .db
            .set_operation_progress(id, Some(&progress))
            .unwrap();
        let metrics = OperationMetrics {
            total_duration_ms: 50,
            ..Default::default()
        };
        super::persist_restore_operation(&agent, id, RestoreState::Completed, &metrics).unwrap();
        let operation = agent.db.get_operation(id).unwrap().unwrap();
        assert_eq!(operation.detail_json["pipeline"]["readback_bytes"], 10);
        assert_eq!(
            operation.detail_json["pipeline"]["io"],
            serde_json::to_value(io).unwrap()
        );
        assert_eq!(
            operation.detail_json["remote_metadata"]["fetch_duration_ms"],
            30
        );
        assert_eq!(
            agent
                .db
                .get_operation_metrics(id)
                .unwrap()
                .unwrap()
                .total_duration_ms,
            50
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    fn steam_bundle(display_name: &str) -> BundleManifest {
        BundleManifest::new(
            ManifestApp::from(&AppIdentity::new(AppId::steam(3_241_660), display_name)),
            ManifestSource {
                instance_id: Uuid::new_v4(),
                image_id: "test".into(),
                captured_at: Utc::now(),
            },
            BackupMode::CompleteApplication,
        )
    }

    #[test]
    fn installation_identity_beats_reused_drive_id_and_duplicate_installs_block() {
        use noland_discovery::{SteamApp, SteamDiscovery};
        let home = crate::index_test_support::root("reconcile-steam");
        let agent = StateAgent::boot(AgentConfig::isolated(home.clone())).unwrap();
        let mut bundle = steam_bundle("Display");
        let token = "$STEAM_LIBRARY:0";
        bundle
            .tombstones
            .push(noland_state_core::ManifestTombstone {
                logical_root: token.into(),
                relative_path: "common/Old/slot".into(),
                reason: "deleted".into(),
            });
        let mut libraries = vec![];
        let mut apps = vec![];
        for id in ["0", "1"] {
            let path = home.join(id).join("steamapps");
            agent
                .roots
                .lock()
                .steam_libraries
                .insert(id.into(), path.clone());
            libraries.push((id.to_owned(), path.clone()));
            apps.push(SteamApp {
                app_id: 3241660,
                name: "Display".into(),
                install_dir: path.join("common/New"),
                library_id: id.into(),
                prefix: None,
            });
        }
        assert!(prepare_restore_roots(&agent, &bundle).is_err());
        let duplicate = apps.remove(0);
        *agent.steam.lock() = Some(SteamDiscovery {
            root: home.clone(),
            libraries,
            apps,
        });
        let mapped = prepare_restore_roots(&agent, &bundle).unwrap();
        assert_eq!(mapped.steam_libraries["0"], home.join("1/steamapps"));
        assert_eq!(
            mapped
                .restore_rules
                .apply(token, "common/Old/slot")
                .unwrap(),
            "common/New/slot"
        );
        assert_eq!(
            agent.roots.lock().steam_libraries["0"],
            home.join("0/steamapps")
        );
        agent.steam.lock().as_mut().unwrap().apps.push(duplicate);
        assert!(prepare_restore_roots(&agent, &bundle).is_err());
        let choice = super::library_fingerprint(&home.join("1/steamapps"));
        let chosen = super::prepare_with_library(&agent, &bundle, Some(&choice)).unwrap();
        assert_eq!(chosen.steam_libraries["0"], home.join("1/steamapps"));
        agent.roots.lock().steam_libraries.remove("1");
        assert!(super::prepare_with_library(&agent, &bundle, Some(&choice)).is_err());
        std::fs::remove_dir_all(home).unwrap();
    }

    #[tokio::test]
    async fn quicksave_manual_folders_and_files_restore_to_distinct_local_roots() {
        use noland_restore::{restore_pipelined, PipelineOptions, RestorePlan};
        use noland_state_core::{
            ChunkRef, ManifestFile, ManifestTombstone, PersistenceClass, SemanticRole,
        };
        use noland_storage::{commit_bundle_with_index, LocalStorage};
        use std::fs;
        let root = crate::index_test_support::root("manual-import");
        let agent = StateAgent::boot(AgentConfig::isolated(root.clone())).unwrap();
        let id = Uuid::new_v4();
        let app = format!("quicksave.manual.{id}");
        let mut manifest = steam_bundle("Ignored");
        let identity = AppIdentity::new(AppId::from(app.clone()), "Manual");
        manifest.app = ManifestApp::from(&identity);
        agent.db.upsert_app(&identity).unwrap();
        let staging = root.join("restore");
        for child in ["packs", "materialized/.chunks", "pre_restore"] {
            fs::create_dir_all(staging.join(child)).unwrap();
        }
        let base = agent
            .config
            .home
            .join("Downloads/QuickSave")
            .join(id.to_string());
        let mut expected = Vec::new();
        let mut layouts = Vec::new();
        for (kind, leaf, relative, payload) in [
            ("directory", "Saves", "profile/slot.dat", "first"),
            ("directory", "Saves", "profile/slot.dat", "second"),
            // Windows file selections also arrive as parent-directory roots.
            ("directory", "Documents", "notes.txt", "selected"),
            ("file", "notes.txt", "notes.txt", "single"),
        ] {
            let rid = Uuid::new_v4().to_string();
            let token = format!(
                "$NOLAND_CUSTOM_ROOT:{}",
                super::paths::native_key(&app, &rid)
            );
            layouts.push(serde_json::json!({"root_id":rid,"logical_root":token,
                "role":"manual","source_kind":kind,"leaf_name":leaf}));
            let hash = noland_cas::blake3_hex(payload.as_bytes());
            let size = payload.len() as u64;
            manifest.files.push(ManifestFile {
                logical_root: token,
                relative_path: relative.into(),
                source_path_hint: Some("C:\\Users\\someone\\elsewhere".into()),
                file_type: "file".into(),
                size,
                file_hash: hash.clone(),
                chunks: vec![ChunkRef { hash, size }],
                mode: None,
                mtime_ns: None,
                uid: None,
                gid: None,
                symlink_target: None,
                persistence_class: PersistenceClass::PersistentState,
                semantic_role: SemanticRole::UserState,
                association_confidence: 1.0,
                shared_app_ids: vec![],
            });
            let parent = base.join(rid);
            expected.push((
                if kind == "directory" {
                    parent.join(leaf)
                } else {
                    parent
                }
                .join(relative),
                payload,
            ));
        }
        manifest.environment = serde_json::json!({
            "quicksave_native":{"platform":"windows","software_instance_id":"selected"},
            "quicksave_native_root_layouts":{"version":1,"platform":"windows","app_id":app,
                "software_instance_id":"selected","roots":layouts}
        });
        let roots = prepare_restore_roots(&agent, &manifest).unwrap();
        assert!(!base.exists());
        assert!(agent.roots.lock().custom_roots.is_empty());
        let reject = |bad: &BundleManifest| assert!(prepare_restore_roots(&agent, bad).is_err());
        // Re-capturing the restored files loses the native layout frame but
        // preserves each destination, even when two folders have equal names.
        let mut recaptured = manifest.clone();
        recaptured.environment = serde_json::json!({"capture_scope_version":1});
        let downloads = agent.config.home.join("Downloads");
        for (file, (path, _)) in recaptured.files.iter_mut().zip(&expected) {
            file.logical_root = "$DOWNLOADS".into();
            file.relative_path = path
                .strip_prefix(&downloads)
                .unwrap()
                .to_str()
                .unwrap()
                .into();
        }
        let local = prepare_restore_roots(&agent, &recaptured).unwrap();
        for (file, (path, _)) in recaptured.files.iter().zip(&expected) {
            let root = local.resolve(&file.logical_root_parsed().unwrap()).unwrap();
            assert_eq!(root.join(&file.relative_path), *path);
        }
        for relative in [
            format!("QuickSave/{}/other/file", Uuid::new_v4()),
            format!("QuickSave/{id}/other/file"),
            format!("QuickSave/{id}/{id}/../../escape"),
            format!("QuickSave/{id}/{id}/folder\\..\\escape"),
        ] {
            let mut bad = recaptured.clone();
            bad.tombstones.push(ManifestTombstone {
                logical_root: "$DOWNLOADS".into(),
                relative_path: relative,
                reason: "deleted".into(),
            });
            reject(&bad);
        }
        let mut bad = recaptured.clone();
        bad.files[0].logical_root = "$HOME".into();
        reject(&bad);
        recaptured.environment["quicksave_native_root_layouts"] = serde_json::Value::Null;
        reject(&recaptured);
        let mut bad = manifest.clone();
        bad.files[3].relative_path = "another.txt".into();
        reject(&bad);
        let mut bad = manifest.clone();
        bad.tombstones.push(ManifestTombstone {
            logical_root: bad.files[3].logical_root.clone(),
            relative_path: "another.txt".into(),
            reason: "deleted".into(),
        });
        reject(&bad);
        for (field, value) in [
            ("leaf_name", "../escape"),
            ("leaf_name", "C:\\outside"),
            ("logical_root", "$HOME"),
            ("root_id", "foreign"),
        ] {
            let mut bad = manifest.clone();
            bad.environment["quicksave_native_root_layouts"]["roots"][0][field] = value.into();
            reject(&bad);
        }
        let storage = LocalStorage::new(root.join("cloud"));
        let master = noland_crypto::MasterKey::generate();
        let packs = noland_pack::pack_chunks(
            &root.join("packs"),
            &master,
            expected
                .iter()
                .map(|(_, s)| (noland_cas::blake3_hex(s.as_bytes()), s.as_bytes().to_vec())),
            |_| false,
        )
        .unwrap();
        let index = packs
            .iter()
            .flat_map(|p| p.entries.clone())
            .collect::<Vec<_>>();
        let paths = packs
            .iter()
            .map(|p| (p.pack_id.clone(), p.path.clone()))
            .collect::<Vec<_>>();
        commit_bundle_with_index(
            &storage,
            &master,
            &manifest,
            &paths,
            Some(&serde_json::to_vec(&index).unwrap()),
            None,
        )
        .await
        .unwrap();
        let plan = RestorePlan {
            restore_id: Uuid::new_v4(),
            staging,
            pack_cache: root.join("cache"),
            manifest,
            mode: RestoreMode::CompleteApplication,
        };
        restore_pipelined(
            &storage,
            &master,
            &plan.into_shared(),
            &index,
            &roots,
            Some(&agent.db),
            None,
            PipelineOptions::default(),
            |_| Ok(()),
        )
        .await
        .unwrap();
        for (path, payload) in expected {
            assert_eq!(fs::read_to_string(path).unwrap(), payload);
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn authenticated_desktop_save_uses_native_anchor_and_rejects_foreign_scope() {
        let home = std::env::temp_dir().join(Uuid::new_v4().to_string());
        let mut roots = LogicalRootMap::from_home(&home);
        let mut bundle = steam_bundle("Game");
        bundle.app.app_id = AppId::steam(413150);
        let key = super::paths::native_key(bundle.app.app_id.as_str(), "saves");
        let token = format!("$NOLAND_CUSTOM_ROOT:{key}");
        bundle.environment = serde_json::json!({
            "quicksave_native":{"software_instance_id":"profile"},
            "quicksave_native_root_layouts":{"app_id":"steam:413150","software_instance_id":"profile","version":1,
                "roots":[{"source_kind":"directory","root_id":"saves","role":"save","logical_root":token}]},
            "path_knowledge_v1":{&token:{"anchor":"roaming","suffix":"StardewValley/Saves"}},
            "confirmed_paths_v1":{&token:{"anchor":"roaming","suffix":"StardewValley/Saves/Farm_123"}}
        });
        super::reconcile_portable_roots(&bundle, &mut roots, true).unwrap();
        assert_eq!(
            roots.custom_roots[&key],
            home.join(".config/StardewValley/Saves/Farm_123")
        );
        assert!(!home.exists());
        roots.custom_roots.clear();
        bundle.environment["confirmed_paths_v1"][&token]["suffix"] = serde_json::json!("../escape");
        assert!(super::reconcile_portable_roots(&bundle, &mut roots, false).is_err());
        bundle.environment["quicksave_native"]["software_instance_id"] =
            serde_json::json!("different");
        assert!(super::reconcile_portable_roots(&bundle, &mut roots, false).is_err());
    }

    #[test]
    fn wine_only_remaps_the_authenticated_current_profile() {
        let home = crate::index_test_support::root("reconcile-wine");
        let agent = StateAgent::boot(AgentConfig::isolated(home.clone())).unwrap();
        let mut bundle = steam_bundle("Display");
        bundle.app.app_id = AppId::launcher("wine", "default");
        let token = "$WINE_PREFIX:default";
        bundle.environment["wine_profile_v1"] = serde_json::json!(noland_cas::blake3_hex(b"old"));
        agent
            .roots
            .lock()
            .wine_prefixes
            .insert("default".into(), home.join(".wine"));
        for user in ["old", "another"] {
            bundle
                .tombstones
                .push(noland_state_core::ManifestTombstone {
                    logical_root: token.into(),
                    relative_path: format!("drive_c/users/{user}/save"),
                    reason: "deleted".into(),
                });
        }
        let mapped = prepare_restore_roots(&agent, &bundle).unwrap();
        assert_eq!(
            mapped
                .restore_rules
                .apply(token, "drive_c/users/old/save")
                .unwrap(),
            "drive_c/users/gamer/save"
        );
        assert_eq!(
            mapped
                .restore_rules
                .apply(token, "drive_c/users/another/save")
                .unwrap(),
            "drive_c/users/another/save"
        );
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn steam_install_dir_comes_from_install_path_not_display_name() {
        assert_eq!(
            steam_install_dir_from_path(Path::new(
                "/mnt/library/steamapps/common/RepoInstall_3241660/bin/game.exe"
            )),
            Some("RepoInstall_3241660".into())
        );
        assert_eq!(
            steam_install_dir_from_path(Path::new("common/RepoInstall_3241660/game.bin")),
            Some("RepoInstall_3241660".into())
        );
    }

    #[tokio::test]
    async fn restored_external_steam_save_survives_complete_backup_and_library_remapping() {
        use noland_crypto::MasterKey;
        use noland_restore::{prepare_restore, restore_pipelined, PipelineOptions};
        use noland_state_core::*;
        use noland_storage::{
            commit_bundle_with_index, read_committed_manifest, read_pack_index, LocalStorage,
        };
        let root = std::fs::canonicalize(std::env::current_dir().unwrap())
            .unwrap()
            .join(format!("target/noland-restore-parent-{}", Uuid::new_v4()));
        let agent = StateAgent::boot(AgentConfig::isolated(root.join("target"))).unwrap();
        let storage = LocalStorage::new(root.join("cloud"));
        let master = MasterKey::generate();
        let mut source = steam_bundle("TestGame");
        source.environment["capture_scope_version"] = serde_json::json!(1);
        let app = source.app.app_id.clone();
        agent
            .db
            .upsert_app(&AppIdentity::new(app.clone(), "TestGame"))
            .unwrap();
        let library = agent.config.home.join("SteamLibrary/steamapps");
        agent.roots.lock().steam_libraries.clear();
        agent
            .roots
            .lock()
            .steam_libraries
            .insert("0".into(), library.clone());
        let chunks = [
            (
                "$STEAM_LIBRARY:1",
                "common/TestGame/game.bin",
                b"game".as_slice(),
            ),
            (
                "$XDG_CONFIG_HOME",
                "external-save/save.dat",
                b"save".as_slice(),
            ),
        ];
        for (logical_root, relative_path, bytes) in chunks {
            let hash = noland_cas::blake3_hex(bytes);
            source.files.push(ManifestFile {
                logical_root: logical_root.into(),
                relative_path: relative_path.into(),
                source_path_hint: Some(format!("/source-pc/{relative_path}")),
                file_type: "file".into(),
                size: bytes.len() as u64,
                file_hash: hash.clone(),
                chunks: vec![ChunkRef {
                    hash,
                    size: bytes.len() as u64,
                }],
                mode: Some(0o600),
                mtime_ns: Some(1),
                uid: None,
                gid: None,
                symlink_target: None,
                persistence_class: if logical_root.starts_with("$STEAM") {
                    PersistenceClass::ReconstructableApp
                } else {
                    PersistenceClass::PersistentState
                },
                semantic_role: if logical_root.starts_with("$STEAM") {
                    SemanticRole::AppContent
                } else {
                    SemanticRole::UserState
                },
                association_confidence: 1.0,
                shared_app_ids: Vec::new(),
            });
        }
        let packs = noland_pack::pack_chunks(
            &root.join("packs"),
            &master,
            chunks
                .into_iter()
                .map(|(_, _, bytes)| (noland_cas::blake3_hex(bytes), bytes.to_vec())),
            |_| false,
        )
        .unwrap();
        let index = packs
            .iter()
            .flat_map(|pack| pack.entries.clone())
            .collect::<Vec<_>>();
        let pack_files = packs
            .iter()
            .map(|pack| (pack.pack_id.clone(), pack.path.clone()))
            .collect::<Vec<_>>();
        commit_bundle_with_index(
            &storage,
            &master,
            &source,
            &pack_files,
            Some(&serde_json::to_vec(&index).unwrap()),
            None,
        )
        .await
        .unwrap();
        let destination = agent.config.home.join(".config/external-save/save.dat");
        let path_id = agent.db.upsert_path(destination.to_str().unwrap()).unwrap();
        agent
            .db
            .upsert_association(&PathAssociation {
                app_id: app.clone(),
                path_id,
                confidence: 0.5,
                evidence: vec![Evidence::new(EvidenceKind::NameHeuristic)
                    .with_detail("preserve existing evidence")],
                persistence_class: PersistenceClass::PersistentState,
                semantic_role: SemanticRole::UserState,
                first_seen_at: Utc::now(),
                last_seen_at: Utc::now(),
            })
            .unwrap();
        let roots = prepare_restore_roots(&agent, &source).unwrap();
        let plan = prepare_restore(
            &storage,
            &master,
            &agent.config.paths,
            &app,
            source.bundle_id,
            RestoreMode::CompleteApplication,
        )
        .await
        .unwrap()
        .into_shared();
        restore_pipelined(
            &storage,
            &master,
            &plan,
            &index,
            &roots,
            Some(&agent.db),
            None,
            PipelineOptions::default(),
            |_| Ok(()),
        )
        .await
        .unwrap();
        crate::backup::remember_restored_parent(&agent, &source).unwrap();
        let associations = agent.db.associations_for_app(&app).unwrap();
        let evidence = &associations
            .iter()
            .find(|(path, _)| Path::new(&path.canonical_path) == destination)
            .unwrap()
            .1
            .evidence;
        assert!(evidence
            .iter()
            .any(|item| item.kind == EvidenceKind::ExplicitUserBinding));
        assert!(evidence
            .iter()
            .any(|item| item.detail.as_deref() == Some("preserve existing evidence")));
        assert!(agent
            .db
            .get_file_state(&app, "$STEAM_LIBRARY:0", "common/TestGame/game.bin")
            .unwrap()
            .is_some());
        assert!(agent
            .db
            .get_file_state(&app, "$STEAM_LIBRARY:1", "common/TestGame/game.bin")
            .unwrap()
            .is_none());
        let unchanged_operation = Uuid::new_v4();
        let unchanged = crate::backup::run_backup(
            &agent,
            &app,
            BackupMode::CompleteApplication,
            BackupPerformanceMode::Balanced,
            &storage,
            &master,
            Some(unchanged_operation),
        )
        .await
        .unwrap();
        assert_eq!(unchanged.files.len(), 2);
        assert!(unchanged.tombstones.is_empty());
        let metrics = agent
            .db
            .get_operation_metrics(unchanged_operation)
            .unwrap()
            .unwrap();
        assert_eq!(metrics.num_files_rehashed, 0);
        assert_eq!(metrics.num_files_skipped_fast_identity, 2);
        assert_eq!(metrics.bytes_uploaded, 0);
        std::fs::write(&destination, b"changed save").unwrap();
        agent
            .db
            .append_app_mutation(&AppMutationRecord::new(
                app.clone(),
                destination.to_str().unwrap(),
                AppMutationKind::Modify,
            ))
            .unwrap();
        agent.db.mark_dirty(&app, Some(path_id), false).unwrap();
        let changed_operation = Uuid::new_v4();
        let next = crate::backup::run_backup(
            &agent,
            &app,
            BackupMode::CompleteApplication,
            BackupPerformanceMode::Balanced,
            &storage,
            &master,
            Some(changed_operation),
        )
        .await
        .unwrap();
        let metrics = agent
            .db
            .get_operation_metrics(changed_operation)
            .unwrap()
            .unwrap();
        assert_eq!(metrics.num_files_rehashed, 1);
        assert_eq!(metrics.num_files_skipped_fast_identity, 1);
        assert_eq!(next.files.len(), 2);
        assert!(
            next.tombstones.is_empty(),
            "scope selection must not synthesize deletions"
        );
        assert!(next
            .files
            .iter()
            .any(|file| file.logical_root == "$STEAM_LIBRARY:0"));
        assert!(!next
            .files
            .iter()
            .any(|file| file.logical_root == "$STEAM_LIBRARY:1"));
        assert!(
            read_committed_manifest(&storage, &master, &app, source.bundle_id)
                .await
                .is_err(),
            "replacement retires the old cloud generation, not live saves"
        );
        assert!(
            read_committed_manifest(&storage, &master, &app, next.bundle_id)
                .await
                .is_ok()
        );
        let second = StateAgent::boot(AgentConfig::isolated(root.join("second"))).unwrap();
        second.roots.lock().steam_libraries.clear();
        second.roots.lock().steam_libraries.insert(
            "0".into(),
            second.config.home.join("SteamLibrary/steamapps"),
        );
        let second_roots = prepare_restore_roots(&second, &next).unwrap();
        let next_index = read_pack_index(&storage, &master, &app, next.bundle_id)
            .await
            .unwrap();
        let plan = prepare_restore(
            &storage,
            &master,
            &second.config.paths,
            &app,
            next.bundle_id,
            RestoreMode::CompleteApplication,
        )
        .await
        .unwrap();
        restore_pipelined(
            &storage,
            &master,
            &plan,
            &next_index,
            &second_roots,
            None,
            None,
            PipelineOptions::default(),
            |_| Ok(()),
        )
        .await
        .unwrap();
        assert_eq!(
            std::fs::read(second.config.home.join(".config/external-save/save.dat")).unwrap(),
            b"changed save"
        );
        assert_eq!(
            std::fs::read(
                second
                    .config
                    .home
                    .join("SteamLibrary/steamapps/common/TestGame/game.bin")
            )
            .unwrap(),
            b"game"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn preferred_steamapps_dir_uses_registered_library_first() {
        let mut roots = LogicalRootMap::default();
        roots.steam_root = Some(PathBuf::from("/steam/root"));
        roots
            .steam_libraries
            .insert("0".into(), PathBuf::from("/steam/library/steamapps"));

        assert_eq!(
            preferred_steamapps_dir(&roots),
            Some(PathBuf::from("/steam/library/steamapps"))
        );
    }

    #[test]
    fn clean_machine_restore_derives_proton_prefix_without_registering_scan_root() {
        let home = std::env::temp_dir().join(format!(
            "noland-restore-proton-root-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let agent = StateAgent::boot(AgentConfig::isolated(home.clone())).unwrap();
        let bundle = steam_bundle("Test Game");

        let roots = prepare_restore_roots(&agent, &bundle).unwrap();
        let expected = agent
            .config
            .home
            .join(".steam/steam/steamapps/compatdata/3241660/pfx");

        assert_eq!(roots.proton_prefixes.get(&3_241_660), Some(&expected));
        assert!(!agent
            .db
            .known_roots(Some(&AppId::steam(3_241_660)))
            .unwrap()
            .iter()
            .any(|(_, kind, _)| kind == "proton"));
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn fallback_does_not_synthesize_manifest_from_display_name() {
        let home = std::env::temp_dir().join(format!(
            "noland-restore-steam-manifest-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let steamapps = home.join("steamapps");
        std::fs::create_dir_all(&steamapps).unwrap();

        let agent = StateAgent::boot(AgentConfig::isolated(home.clone())).unwrap();
        agent
            .roots
            .lock()
            .steam_libraries
            .insert("0".into(), steamapps.clone());
        let bundle = steam_bundle("Display Name Is Not The Install Directory");

        assert!(steam_restore_prerequisites(
            &bundle,
            &agent.roots.lock(),
            RestoreMode::CompleteApplication
        )
        .is_empty());

        assert!(!steamapps.join("appmanifest_3241660.acf").exists());
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn prerequisite_planning_preserves_original_steam_manifest_and_personal_state() {
        let home = std::env::temp_dir().join(format!(
            "noland-restore-steam-pre-manifest-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let steamapps = home.join("steamapps");
        std::fs::create_dir_all(&steamapps).unwrap();
        let agent = StateAgent::boot(AgentConfig::isolated(home.clone())).unwrap();
        agent
            .roots
            .lock()
            .steam_libraries
            .insert("0".into(), steamapps.clone());
        let mut bundle = steam_bundle("Test Game");
        bundle.app.canonical_executable = Some(PathBuf::from(
            "/source/steamapps/common/TestGame/bin/game.exe",
        ));
        let manifest_path = steamapps.join("appmanifest_3241660.acf");
        std::fs::write(&manifest_path, "old manifest").unwrap();

        let roots = prepare_restore_roots(&agent, &bundle).unwrap();
        let prerequisites =
            steam_restore_prerequisites(&bundle, &roots, RestoreMode::CompleteApplication);
        assert_eq!(prerequisites.len(), 1);
        assert!(
            steam_restore_prerequisites(&bundle, &roots, RestoreMode::PersonalState).is_empty()
        );

        assert_eq!(std::fs::read(&manifest_path).unwrap(), b"old manifest");
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn transaction_prerequisite_uses_source_install_directory() {
        let home = std::env::temp_dir().join(format!(
            "noland-restore-steam-source-manifest-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let steamapps = home.join("steamapps");
        std::fs::create_dir_all(&steamapps).unwrap();

        let agent = StateAgent::boot(AgentConfig::isolated(home.clone())).unwrap();
        agent
            .roots
            .lock()
            .steam_libraries
            .insert("0".into(), steamapps.clone());
        let mut bundle = steam_bundle("Unrelated Display Name");
        bundle.app.canonical_executable = Some(PathBuf::from(
            "/source/steamapps/common/ActualInstallDirectory/bin/game.exe",
        ));

        let prerequisites = steam_restore_prerequisites(
            &bundle,
            &agent.roots.lock(),
            RestoreMode::CompleteApplication,
        );

        let manifest = std::str::from_utf8(&prerequisites[0].contents).unwrap();
        assert!(manifest.contains("\"installdir\"\t\t\"ActualInstallDirectory\""));
        assert!(!manifest.contains("\"installdir\"\t\t\"Unrelated Display Name\""));
        std::fs::remove_dir_all(home).unwrap();
    }
}
