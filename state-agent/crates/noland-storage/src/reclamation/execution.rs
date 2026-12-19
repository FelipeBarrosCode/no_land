use super::*;
use crate::{RollingUploadWindow, StorageOperationMetrics};
use std::{future::Future, time::Instant};

/// Unforgeable outside this crate: a preflighted plan or an authenticated
/// activity claim whose owner independently verifies removal.
pub struct PrevalidatedDeletion {
    key: RemoteKey,
}

impl PrevalidatedDeletion {
    pub(crate) fn activity(claim: Uuid) -> Self {
        Self {
            key: crate::maintenance::key(claim),
        }
    }

    pub fn key(&self) -> &RemoteKey {
        &self.key
    }
    #[cfg(test)]
    pub(crate) fn fixture(key: RemoteKey) -> Self {
        Self { key }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeletionProgress {
    pub phase: String,
    pub validated_packs: u64,
    pub completed_objects: u64,
    pub total_objects: u64,
    #[serde(default)]
    pub verified_objects: u64,
    pub completed_packs: u64,
    pub total_packs: u64,
    pub verified_absent_bytes: u64,
    pub total_bytes: u64,
    pub last_success_at: Option<chrono::DateTime<chrono::Utc>>,
    pub elapsed_ms: u64,
    pub concurrency: usize,
    pub storage_metrics: StorageOperationMetrics,
    #[serde(default)]
    pub phases: Vec<DeletionPhaseMetrics>,
}

#[derive(Debug, Default, Clone, Copy, Serialize, Deserialize)]
pub struct DeletionCommandMetrics {
    pub attempts: u64,
    pub command_ms: u64,
    pub retry_wait_ms: u64,
    pub retries: u64,
    pub deletes: u64,
}

impl DeletionCommandMetrics {
    fn since(self, baseline: Self) -> Self {
        Self {
            attempts: self.attempts.saturating_sub(baseline.attempts),
            command_ms: self.command_ms.saturating_sub(baseline.command_ms),
            retry_wait_ms: self.retry_wait_ms.saturating_sub(baseline.retry_wait_ms),
            retries: self.retries.saturating_sub(baseline.retries),
            deletes: self.deletes.saturating_sub(baseline.deletes),
        }
    }
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct DeletionPhaseMetrics {
    pub phase: String,
    pub elapsed_ms: u64,
    pub storage: StorageOperationMetrics,
    pub commands: DeletionCommandMetrics,
}

pub trait DeletionObserver: Send + Sync {
    fn planning(&self, _phase: &'static str, _bundles: usize) {}
    fn progress(&self, progress: &DeletionProgress) -> Result<()>;
}

struct Reporter<'a> {
    progress: DeletionProgress,
    observer: Option<&'a dyn DeletionObserver>,
    provider: &'a dyn SharedStorageProvider,
    baseline: StorageOperationMetrics,
    started: Instant,
    phase_started: Instant,
    phase_storage: StorageOperationMetrics,
    phase_commands: DeletionCommandMetrics,
}

impl Reporter<'_> {
    fn emit(&mut self, successful_request: bool) -> Result<()> {
        if successful_request {
            self.progress.last_success_at = Some(chrono::Utc::now());
        }
        self.progress.elapsed_ms =
            self.started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
        let storage = self.provider.operation_metrics();
        self.progress.storage_metrics = storage.saturating_sub(self.baseline);
        if let Some(phase) = self.progress.phases.last_mut() {
            phase.elapsed_ms = self.phase_started.elapsed().as_millis() as u64;
            phase.storage = storage.saturating_sub(self.phase_storage);
            phase.commands = self
                .provider
                .deletion_command_metrics()
                .since(self.phase_commands);
        }
        self.observer
            .map_or(Ok(()), |observer| observer.progress(&self.progress))
    }
    fn phase(&mut self, phase: &str) -> Result<()> {
        if !self.progress.phases.is_empty() {
            self.emit(false)?;
        }
        self.phase_started = Instant::now();
        self.phase_storage = self.provider.operation_metrics();
        self.phase_commands = self.provider.deletion_command_metrics();
        self.progress.phase = phase.into();
        self.progress.phases.push(DeletionPhaseMetrics {
            phase: phase.into(),
            ..Default::default()
        });
        self.emit(false)
    }
}

/// A borrowed rolling window, not detached tasks or fixed waves. On failure stop
/// admission and drain every admitted request before releasing repository access.
/// Cancellation drops/reaps its child futures while the durable pending plan stays.
pub(crate) async fn bounded<I, T, F, Fut, Done>(
    items: I,
    concurrency: usize,
    work: F,
    mut done: Done,
) -> Result<()>
where
    I: IntoIterator,
    I::IntoIter: Send,
    I::Item: Send,
    F: Fn(I::Item) -> Fut + Sync,
    Fut: Future<Output = Result<T>> + Send,
    Done: FnMut(T) -> Result<()> + Send,
{
    let mut items = items.into_iter();
    // Read-only inventory can use eight slots. Destructive callers retain
    // their independent four-worker admission limit below.
    let mut window = RollingUploadWindow::new(concurrency.clamp(1, 8), 1);
    let mut exhausted = false;
    let mut error = None;
    loop {
        while error.is_none() && !exhausted && window.can_push(0) {
            match items.next() {
                Some(item) => window.push(0, work(item))?,
                None => exhausted = true,
            }
        }
        let Some(result) = window.next().await else {
            break;
        };
        match result.and_then(&mut done) {
            Ok(()) => {}
            Err(failure) if error.is_none() => error = Some(failure),
            Err(_) => {}
        }
    }
    error.map_or(Ok(()), Err)
}

async fn absent(provider: &dyn SharedStorageProvider, key: &RemoteKey) -> Result<()> {
    if provider.stat_for_deletion(key).await?.is_some() {
        return Err(StateError::Storage(
            "full deletion is incomplete; retry the same confirmed plan".into(),
        ));
    }
    Ok(())
}

async fn delete_phase(
    provider: &dyn SharedStorageProvider,
    objects: impl Iterator<Item = (RemoteKey, u64, bool)> + Send,
    reporter: &mut Reporter<'_>,
) -> Result<()> {
    let slots = provider.deletion_control_slots().clamp(1, 8);
    let mut objects = objects.fuse();
    let mut deletes = RollingUploadWindow::new(reporter.progress.concurrency, 1);
    let mut checks = RollingUploadWindow::new(slots, 1);
    let mut error = None;
    loop {
        // Transfer a reservation from DELETE to its exact-key probe. A slow
        // probe need not pin a destructive slot, but it still consumes budget.
        while error.is_none() && deletes.can_push(0) && deletes.len() + checks.len() < slots {
            let Some((key, size, pack)) = objects.next() else {
                break;
            };
            deletes.push(0, async move {
                crate::deletion::validate_deletable_key(&key)?;
                let object = PrevalidatedDeletion { key };
                provider.delete_prevalidated(&object).await?;
                Ok((object, size, pack))
            })?;
        }
        if deletes.is_empty() && checks.is_empty() {
            break;
        }
        // On failure admit nothing else. Even then, drain successful peers'
        // probes before relinquishing the exclusive repository lease.
        tokio::select! {
            biased;
            Some(result)=checks.next(), if !checks.is_empty() => {
                if let Err(e)=result.and_then(|(size,pack):(u64,bool)|{
                    reporter.progress.completed_objects+=1;
                    reporter.progress.completed_packs+=u64::from(pack);
                    reporter.progress.verified_absent_bytes=reporter.progress.verified_absent_bytes.saturating_add(size);
                    reporter.emit(true)
                }) {error.get_or_insert(e);}
            }
            Some(result)=deletes.next(), if !deletes.is_empty() => match result {
                Ok((object,size,pack))=>checks.push(0,async move {
                    absent(provider,object.key()).await?;
                    Ok((size,pack))
                })?,
                Err(e)=>{error.get_or_insert(e);}
            },
        }
    }
    error.map_or(Ok(()), Err)
}

pub async fn execute_full_deletion_observed(
    provider: &dyn SharedStorageProvider,
    master: &MasterKey,
    plan: &FullDeletionPlan,
    observer: Option<&dyn DeletionObserver>,
) -> Result<()> {
    plan.validate()?;
    let probes = provider.deletion_control_slots().clamp(1, 8);
    let concurrency = provider.deletion_concurrency().clamp(1, 4).min(probes);
    let mut reporter = Reporter {
        progress: DeletionProgress {
            phase: "inventory".into(),
            validated_packs: 0,
            completed_objects: 0,
            total_objects: (plan.metadata.len() + plan.packs.len()) as u64,
            verified_objects: 0,
            completed_packs: 0,
            total_packs: plan.packs.len() as u64,
            verified_absent_bytes: 0,
            total_bytes: plan.physical_bytes(),
            last_success_at: None,
            elapsed_ms: 0,
            concurrency,
            storage_metrics: StorageOperationMetrics::default(),
            phases: Vec::new(),
        },
        observer,
        provider,
        baseline: provider.operation_metrics(),
        started: Instant::now(),
        phase_started: Instant::now(),
        phase_storage: StorageOperationMetrics::default(),
        phase_commands: DeletionCommandMetrics::default(),
    };
    reporter.phase("inventory")?;
    let activities = crate::repository_activities(provider, master).await?;
    if activities.len() != 1
        || activities[0].access != crate::RepositoryAccess::Exclusive
        || activities[0].operation_id != plan.operation_id
    {
        return Err(StateError::Conflict(
            "full deletion requires exclusive repository admission".into(),
        ));
    }
    let existing = load_full_deletion(provider, master, plan.plan_id).await?;
    if let Some(existing) = &existing {
        if existing != plan {
            return Err(StateError::Conflict(
                "confirmed deletion plan changed".into(),
            ));
        }
        if completed(provider, master, plan.plan_id).await? {
            provider.delete_object(&pending_key(plan.plan_id)).await?;
            return Ok(());
        }
    }
    let (current, support) = tokio::join!(
        inventory(provider, master),
        provider.check_full_deletion_support(),
    );
    let current = current?;
    support?;
    if existing.is_none() && crate::compact_json_hash(&current)? != plan.inventory_hash {
        return Err(StateError::Conflict(
            "cloud backups changed since confirmation; preview again".into(),
        ));
    }
    let selected: BTreeSet<_> = plan.targets.iter().map(|t| t.deletion.bundle_id).collect();
    let packs: BTreeSet<_> = plan.packs.keys().cloned().collect();
    for bundle in current
        .iter()
        .filter(|b| selected.contains(&b.target.deletion.bundle_id))
    {
        if plan.target_hashes.get(&bundle.target.deletion.bundle_id)
            != Some(&(bundle.manifest_hash.clone(), bundle.index_hash.clone()))
        {
            return Err(StateError::Conflict(
                "a confirmed bundle was replaced; deletion stopped".into(),
            ));
        }
    }
    reporter.phase("validating")?;
    // Use a fresh listing only as evidence of presence and size. Missing
    // entries still need exact checks, including when resuming a deletion.
    let mut preflight = Vec::new();
    if !packs.is_empty() && provider.provider_kind() == Some(crate::ProviderKind::GoogleDrive) {
        let listing = listed_pack_sizes(provider, &packs, probes).await?;
        for (id, size) in &plan.packs {
            if listing.get(id) != Some(size) {
                preflight.push((RemoteKey::new(pack_key(id)), *size));
            }
        }
        reporter.progress.validated_packs = (packs.len() - preflight.len()) as u64;
        reporter.emit(true)?;
    } else {
        preflight.extend(
            plan.packs
                .iter()
                .map(|(id, size)| (RemoteKey::new(pack_key(id)), *size)),
        );
    }
    bounded(
        preflight,
        probes,
        |(key, expected)| {
            let resumed = existing.is_some();
            async move {
                match provider.stat_for_deletion(&key).await? {
                    Some(meta) if meta.key == key && meta.size == expected => Ok(()),
                    None if resumed => Ok(()),
                    _ => Err(StateError::Conflict(
                        "a confirmed pack changed or disappeared; preview again".into(),
                    )),
                }
            }
        },
        |()| {
            reporter.progress.validated_packs += 1;
            reporter.emit(true)
        },
    )
    .await?;
    if current
        .iter()
        .any(|b| !selected.contains(&b.target.deletion.bundle_id) && !b.packs.is_disjoint(&packs))
    {
        return Err(StateError::Conflict("an unconfirmed backup now references these packs; deletion stopped without widening consent".into()));
    }
    // Every preflight request is drained before any durable destructive state.
    reporter.phase("preparing")?;
    if existing.is_none() {
        provider
            .put_small_versioned(
                Bytes::from(
                    seal_metadata(&derive_keys(master).catalog, b"full-deletion-plan-v1", plan)?
                        .envelope,
                ),
                &plan_key(plan.plan_id),
            )
            .await?;
        if load_full_deletion(provider, master, plan.plan_id)
            .await?
            .as_ref()
            != Some(plan)
        {
            return Err(StateError::Integrity("deletion plan not durable".into()));
        }
    }
    provider
        .put_small_versioned(
            Bytes::from(
                seal_metadata(
                    &derive_keys(master).catalog,
                    b"pending-deletion-v1",
                    &plan.plan_id,
                )?
                .envelope,
            ),
            &pending_key(plan.plan_id),
        )
        .await?;
    reporter.phase("publishing_deletions")?;
    let mut retired_ids = retired_pack_ids(provider, master).await?;
    let previous_count = retired_ids.len();
    retired_ids.extend(plan.packs.keys().cloned());
    if retired_ids.len() > LIMIT_PACKS {
        return Err(StateError::Storage(
            "pack retirement index exceeds bounds".into(),
        ));
    }
    if retired_ids.len() != previous_count {
        let retired = RetiredPacks {
            plan_id: plan.plan_id,
            packs: retired_ids.clone(),
        };
        provider
            .put_small_versioned(
                Bytes::from(
                    seal_metadata(&derive_keys(master).catalog, b"retired-packs-v1", &retired)?
                        .envelope,
                ),
                &retired_key("INDEX"),
            )
            .await?;
        if retired_pack_ids(provider, master).await? != retired_ids {
            return Err(StateError::Integrity(
                "pack retirement index was not durably published".into(),
            ));
        }
    }
    // Targets have distinct receipt keys. Drain every admitted publication
    // before unpublishing any marker; retries reconcile the same frozen plan.
    // Keep speculative manifest ciphertext within 32 MiB. Enforce the
    // download limit even if a remote object grows after preflight.
    const SMALL: u64 = 8 * 1024 * 1024;
    let (small, large): (Vec<_>, Vec<_>) = plan.targets.iter().partition(|t| {
        let prefix = bundle_dir(&t.deletion.app_id, t.deletion.bundle_id);
        plan.metadata
            .get(&format!("{prefix}/manifest.enc"))
            .is_some_and(|&size| size <= SMALL)
    });
    for (targets, width, limit) in [
        (small, concurrency, SMALL),
        (large, 1, crate::metadata::MAX_METADATA_ENVELOPE_BYTES),
    ] {
        bounded(
            targets,
            width,
            |target| {
                crate::deletion::persist_bundle_deletion_receipt(
                    provider,
                    master,
                    &target.deletion,
                    plan.plan_id,
                    &plan.target_hashes[&target.deletion.bundle_id].0,
                    limit,
                )
            },
            |()| reporter.emit(true),
        )
        .await?;
    }
    // Publish all tombstones, then remove only the frozen commit markers before
    // any other metadata/packs. Each metadata object is deleted exactly once.
    reporter.phase("unpublishing")?;
    let is_marker = |key: &str| key.rsplit('/').next() == Some(COMMITTED_MARKER);
    delete_phase(
        provider,
        plan.metadata
            .iter()
            .filter(|(key, _)| is_marker(key))
            .map(|(key, size)| (RemoteKey::new(key), *size, false)),
        &mut reporter,
    )
    .await?;
    reporter.phase("deleting_metadata")?;
    delete_phase(
        provider,
        plan.metadata
            .iter()
            .filter(|(key, _)| !is_marker(key))
            .map(|(key, size)| (RemoteKey::new(key), *size, false)),
        &mut reporter,
    )
    .await?;
    reporter.phase("deleting_packs")?;
    delete_phase(
        provider,
        plan.packs
            .iter()
            .map(|(id, size)| (RemoteKey::new(pack_key(id)), *size, true)),
        &mut reporter,
    )
    .await?;
    reporter.phase("verifying")?;
    let verification: Box<dyn Iterator<Item = String> + Send + '_> = Box::new(
        plan.metadata
            .keys()
            .cloned()
            .chain(plan.packs.keys().map(|id| pack_key(id))),
    );
    bounded(
        verification,
        probes,
        |key| async move { absent(provider, &RemoteKey::new(key)).await },
        |()| {
            reporter.progress.verified_objects += 1;
            reporter.emit(true)
        },
    )
    .await?;
    reporter.phase("finalizing")?;
    bounded(
        plan.targets.clone(),
        concurrency,
        |target| async move {
            provider
                .remove_empty_bundle(&target.deletion.app_id, target.deletion.bundle_id)
                .await
        },
        |()| Ok(()),
    )
    .await?;
    provider
        .put_small_versioned(
            Bytes::from(
                seal_metadata(
                    &derive_keys(master).catalog,
                    b"full-deletion-done-v1",
                    &plan.plan_id,
                )?
                .envelope,
            ),
            &done_key(plan.plan_id),
        )
        .await?;
    if !completed(provider, master, plan.plan_id).await? {
        return Err(StateError::Integrity(
            "deletion completion receipt not durable".into(),
        ));
    }
    provider.delete_object(&pending_key(plan.plan_id)).await?;
    reporter.emit(true)?;
    reporter.phase("releasing_repository")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    #[tokio::test]
    async fn four_worker_window_refills_before_a_straggler_completes() {
        let active = AtomicUsize::new(0);
        let peak = AtomicUsize::new(0);
        let refill = tokio::sync::Notify::new();
        let mut completed = Vec::new();
        tokio::time::timeout(
            Duration::from_secs(5),
            bounded(
                0..12,
                4,
                |id| {
                    let active = &active;
                    let peak = &peak;
                    let refill = &refill;
                    async move {
                        let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                        peak.fetch_max(now, Ordering::SeqCst);
                        if id == 0 {
                            refill.notified().await;
                        } else {
                            tokio::task::yield_now().await;
                        }
                        if id == 4 {
                            refill.notify_one();
                        }
                        active.fetch_sub(1, Ordering::SeqCst);
                        Ok(id)
                    }
                },
                |id| {
                    completed.push(id);
                    Ok(())
                },
            ),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(peak.load(Ordering::SeqCst), 4);
        assert_eq!(active.load(Ordering::SeqCst), 0);
        assert_eq!(completed.len(), 12);
        assert!(
            completed.iter().position(|id| *id == 4) < completed.iter().position(|id| *id == 0)
        );
    }

    #[tokio::test]
    async fn a_failed_request_stops_admission_and_drains_the_admitted_window() {
        let active = AtomicUsize::new(0);
        let started = AtomicUsize::new(0);
        let drained = AtomicUsize::new(0);
        let result = bounded(
            0..100,
            4,
            |id| {
                let active = &active;
                let started = &started;
                let drained = &drained;
                async move {
                    started.fetch_add(1, Ordering::SeqCst);
                    active.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(if id == 0 { 1 } else { 20 })).await;
                    active.fetch_sub(1, Ordering::SeqCst);
                    drained.fetch_add(1, Ordering::SeqCst);
                    if id == 0 {
                        Err(StateError::Storage("fixture failure".into()))
                    } else {
                        Ok(())
                    }
                }
            },
            |()| Ok(()),
        )
        .await;
        assert!(result.is_err());
        assert_eq!(started.load(Ordering::SeqCst), 4);
        assert_eq!(drained.load(Ordering::SeqCst), 4);
        assert_eq!(active.load(Ordering::SeqCst), 0);
    }
}
