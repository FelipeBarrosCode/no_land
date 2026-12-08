//! Session correlation, installer transactions, and inspectable ownership.

#[cfg(all(test, unix))]
mod collector_identity_tests;
#[cfg(all(test, unix))]
mod runtime_tests;

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use chrono::Utc;
use noland_discovery::{
    classify_observed_path, fallback_exe_identity, is_backup_candidate,
    resolve_identity_for_executable, PathDisposition, SteamDiscovery,
};
use noland_observer::{
    is_runtime_namespace_path, normalize_filesystem_event, runtime_private_home, HostPathResolver,
    ObservedQueuedEvent, ObserverHub, PathContext, ProcessGenerationProof, QueueWatermark,
    QueuedEvent,
};
use noland_state_core::*;
use noland_state_db::StateDb;
use uuid::Uuid;

const UNRESOLVED_TTL: Duration = Duration::from_secs(2);
const UNRESOLVED_LIMIT: usize = 256;

fn merge_evidence(
    existing: &[Evidence],
    incoming: impl IntoIterator<Item = Evidence>,
) -> Vec<Evidence> {
    let mut merged = existing.to_vec();
    for candidate in incoming {
        if let Some(current) = merged.iter_mut().find(|evidence| {
            evidence.kind == candidate.kind
                && evidence.detail == candidate.detail
                && evidence.session_id == candidate.session_id
        }) {
            if candidate.observed_at > current.observed_at {
                *current = candidate;
            }
        } else {
            merged.push(candidate);
        }
    }
    merged
}

#[derive(Clone)]
enum PendingFilesystemFact {
    Legacy(FilesystemEvent),
    Ebpf(EbpfFilesystemFact),
}

impl PendingFilesystemFact {
    fn event(&self) -> FilesystemEvent {
        match self {
            Self::Legacy(event) => event.clone(),
            Self::Ebpf(fact) => fact.as_filesystem_event(),
        }
    }
}

#[derive(Clone)]
struct PendingFilesystemEvent {
    fact: PendingFilesystemFact,
    queued_at: Instant,
    process_token: Option<String>,
    source_proof: Option<ProcessGenerationProof>,
}

struct GenerationBinding {
    proof: ProcessGenerationProof,
    session_id: Uuid,
    since: chrono::DateTime<Utc>,
}

/// Short-lived, opaque observations awaiting process identity. This is not an
/// authority cache: runtime bindings, known roots and host mappings are rebuilt
/// by the next engine, while the original generation proof and deadline survive.
#[derive(Default)]
pub struct PendingAttributionState {
    unresolved: VecDeque<PendingFilesystemEvent>,
    generations: HashMap<i32, GenerationBinding>,
    identity_uncertain: bool,
    loss_epoch: Option<u64>,
}

impl PendingAttributionState {
    pub fn require_generation_proofs(&mut self) {
        self.identity_uncertain = true;
        self.generations.clear();
    }
}

#[derive(Debug, Clone)]
struct RegisteredRoot {
    app_id: AppId,
    kind: String,
    path: PathBuf,
}

impl RegisteredRoot {
    fn supports_process_identity(&self) -> bool {
        matches!(self.kind.as_str(), "install" | "proton")
    }

    fn supports_launcher_attribution(&self) -> bool {
        matches!(self.kind.as_str(), "install" | "proton")
    }
}

#[derive(Debug, Clone, Default)]
struct RootRegistry {
    entries: Vec<RegisteredRoot>,
}

impl RootRegistry {
    fn from_db(db: &StateDb) -> Self {
        let mut registry = Self::default();
        for (app_id, kind, path) in db.known_roots(None).unwrap_or_default() {
            let path = PathBuf::from(path);
            if matches!(
                classify_observed_path(&path).disposition,
                PathDisposition::InstallStagingFile | PathDisposition::TemporaryFile
            ) {
                continue;
            }
            registry.register(app_id, kind, path);
        }
        registry
    }

    fn register(&mut self, app_id: AppId, kind: impl Into<String>, path: PathBuf) {
        let kind = kind.into();
        // Hosted save roots are fixed lexical paths. Resolving a swapped root
        // here could transfer ownership to another title's save directory.
        let path = if kind == "hosted-state" {
            path
        } else {
            PathBuf::from(canonicalize_lossy(&path))
        };
        if self
            .entries
            .iter()
            .any(|root| root.app_id == app_id && root.kind == kind && root.path == path)
        {
            return;
        }
        self.entries.push(RegisteredRoot { app_id, kind, path });
    }

    fn register_steam(&mut self, steam: &SteamDiscovery) {
        for app in &steam.apps {
            let app_id = AppId::steam(app.app_id);
            self.register(app_id.clone(), "install", app.install_dir.clone());
            if let Some(prefix) = &app.prefix {
                self.register(app_id, "proton", prefix.clone());
            }
        }
    }

    fn matching(&self, path: &Path) -> Option<&RegisteredRoot> {
        self.entries
            .iter()
            .filter(|root| path.starts_with(&root.path))
            .max_by_key(|root| root.path.as_os_str().len())
    }

    fn process_owner(&self, executable: &Path) -> Option<&AppId> {
        self.entries
            .iter()
            .filter(|root| root.supports_process_identity() && executable.starts_with(&root.path))
            .max_by_key(|root| root.path.as_os_str().len())
            .map(|root| &root.app_id)
    }
}

#[derive(Debug, Clone, Copy)]
struct CgroupSessionBinding {
    root_pid: i32,
    dedicated: bool,
    ambiguous: bool,
}

pub struct AttributionEngine<'a> {
    pub db: &'a StateDb,
    pub roots: LogicalRootMap,
    pub agent_paths: AgentPaths,
    pub known_apps: Vec<AppIdentity>,
    pub steam: Option<SteamDiscovery>,
    root_registry: RootRegistry,
    cgroup_sessions: HashMap<u64, CgroupSessionBinding>,
    open_installers: HashSet<AppId>,
    unresolved: VecDeque<PendingFilesystemEvent>,
    generations: HashMap<i32, GenerationBinding>,
    identity_uncertain: bool,
    loss_epoch: Option<u64>,
    host_paths: HostPathResolver,
    reconciliation_marked: HashSet<AppId>,
    unidentified_pending_fenced: bool,
    runtime_bindings: HashMap<AppId, Option<noland_discovery::RuntimeBackupBinding>>,
    #[cfg(test)]
    before_process_resolution: Option<Box<dyn FnMut() + Send>>,
    #[cfg(test)]
    after_process_resolution: Option<Box<dyn FnMut() + Send>>,
}

impl<'a> AttributionEngine<'a> {
    pub fn new(db: &'a StateDb, roots: LogicalRootMap, agent_paths: AgentPaths) -> Self {
        let known_apps = db.list_apps().unwrap_or_default();
        let root_registry = RootRegistry::from_db(db);
        let open_installers = db
            .open_installers()
            .unwrap_or_default()
            .into_iter()
            .map(|transaction| transaction.app_id)
            .collect();
        Self {
            db,
            roots,
            agent_paths,
            known_apps,
            steam: None,
            root_registry,
            cgroup_sessions: HashMap::new(),
            open_installers,
            unresolved: VecDeque::new(),
            generations: HashMap::new(),
            identity_uncertain: false,
            loss_epoch: None,
            host_paths: HostPathResolver::default(),
            reconciliation_marked: HashSet::new(),
            unidentified_pending_fenced: false,
            runtime_bindings: HashMap::new(),
            #[cfg(test)]
            before_process_resolution: None,
            #[cfg(test)]
            after_process_resolution: None,
        }
    }

    pub fn with_steam_discovery(mut self, steam: Option<SteamDiscovery>) -> Self {
        if let Some(discovery) = &steam {
            self.root_registry.register_steam(discovery);
            for app in &discovery.apps {
                let identity = app.to_identity();
                if !self
                    .known_apps
                    .iter()
                    .any(|known| known.app_id == identity.app_id)
                {
                    self.known_apps.push(identity);
                }
            }
        }
        self.steam = steam;
        self
    }

    pub fn with_pending_state(mut self, state: PendingAttributionState) -> Self {
        self.unresolved = state.unresolved;
        self.generations = state.generations;
        self.identity_uncertain = state.identity_uncertain;
        self.loss_epoch = state.loss_epoch;
        self
    }

    pub fn take_pending_state(&mut self) -> PendingAttributionState {
        PendingAttributionState {
            unresolved: std::mem::take(&mut self.unresolved),
            generations: std::mem::take(&mut self.generations),
            identity_uncertain: self.identity_uncertain,
            loss_epoch: self.loss_epoch,
        }
    }

    pub fn observe_loss(&mut self, epoch: u64) {
        self.identity_uncertain = true;
        if self.loss_epoch != Some(epoch) {
            self.generations.clear();
            self.cgroup_sessions.clear();
            self.loss_epoch = Some(epoch);
        }
    }

    /// A full capture flush cannot trust clean state merely because a process
    /// fact has not arrived yet. Keep the facts for attribution, but durably
    /// invalidate their possible owners before capture selects reusable files.
    pub fn fence_pending(&mut self) -> Result<()> {
        for index in 0..self.unresolved.len() {
            let fact = self.unresolved[index].fact.clone();
            self.mark_pending_gap(&fact)?;
        }
        Ok(())
    }

    /// A lost process boundary makes later PID/session matches ambiguous. Retire
    /// pending facts only after their possible owners have a durable gap fence.
    pub fn fence_pending_after_loss(&mut self) -> Result<()> {
        self.fence_pending()?;
        self.unresolved.clear();
        Ok(())
    }

    pub fn ingest_process(&mut self, event: &ProcessEvent) -> Result<Option<AppSession>> {
        self.ingest_observed_process(event, None)
    }

    pub fn ingest_observed_process(
        &mut self,
        event: &ProcessEvent,
        proof: Option<&ProcessGenerationProof>,
    ) -> Result<Option<AppSession>> {
        if event.kind == ProcessEventKind::Exit {
            self.fence_exiting_pending(event.pid)?;
        }
        let session = self.ingest_proven_process_inner(event, proof, false)?;
        if event.kind != ProcessEventKind::Exit {
            self.retry_unresolved()?;
        }
        Ok(session)
    }

    pub fn ingest_ebpf_process(&mut self, fact: &EbpfProcessFact) -> Result<Option<AppSession>> {
        self.ingest_observed_ebpf_process(fact, None)
    }

    pub fn ingest_observed_ebpf_process(
        &mut self,
        fact: &EbpfProcessFact,
        proof: Option<&ProcessGenerationProof>,
    ) -> Result<Option<AppSession>> {
        let event = fact.as_process_event();
        if event.kind == ProcessEventKind::Exit {
            self.fence_exiting_pending(event.pid)?;
        }
        let session = self.ingest_proven_process_inner(&event, proof, false)?;
        if fact.cgroup_id != 0 {
            if fact.kind == ProcessEventKind::Exit {
                if let Some(session) = &session {
                    self.remove_cgroup_session(fact.cgroup_id, session.root_pid);
                }
            } else if let Some(session) = &session {
                self.record_cgroup_session(
                    fact.cgroup_id,
                    session.root_pid,
                    fact.cgroup.as_deref().is_some_and(is_dedicated_cgroup),
                );
            }
        }
        if fact.kind != ProcessEventKind::Exit {
            self.retry_unresolved()?;
        }
        Ok(session)
    }

    pub fn ingest_recovered_process(
        &mut self,
        event: &ProcessEvent,
        proof: Option<&ProcessGenerationProof>,
    ) -> Result<Option<AppSession>> {
        // Recovery never grants unstamped PID authority, even without queue loss.
        self.identity_uncertain = true;
        let session = self.ingest_proven_process_inner(event, proof, true)?;
        self.retry_unresolved()?;
        Ok(session)
    }

    fn ingest_proven_process_inner(
        &mut self,
        event: &ProcessEvent,
        proof: Option<&ProcessGenerationProof>,
        recovered: bool,
    ) -> Result<Option<AppSession>> {
        if self.untracked_process_is_excluded(event, proof)? {
            return Ok(None);
        }
        if proof.is_some() {
            self.identity_uncertain = true;
        }
        if self.identity_uncertain {
            let valid = proof.is_some_and(|proof| {
                proof.pid() == event.pid
                    && (proof.matches_current()
                        || (event.kind == ProcessEventKind::Exit
                            && self.generations.get(&event.pid).is_some_and(|binding| {
                                binding.proof.same_process(proof) && event.at >= binding.since
                            })))
            });
            if !valid {
                // Missing procfs evidence is normal for kernel threads, zombies
                // and already-exited processes. Refuse PID authority, but only
                // a conflicting stamp (or a pending FS fact, retried below)
                // demonstrates an origin gap requiring invalidation.
                if proof.is_some() {
                    self.fence_unknown_origin()?;
                }
                return Ok(None);
            }
        }
        let mut observed = event.clone();
        let snapshot = recovered
            || (self.identity_uncertain
                && matches!(event.kind, ProcessEventKind::Fork | ProcessEventKind::Clone));
        if snapshot {
            let Some(proof) = proof else { return Ok(None) };
            // A procfs/fork observation describes NOW, not a FIFO Exec boundary.
            // Never let earlier FS records use this new mapping.
            observed.kind = ProcessEventKind::Exec;
            observed.executable = Some(proof.executable().to_path_buf());
            observed.at = proof.observed_at();
        }
        let session = self.ingest_process_inner(&observed, proof, snapshot)?;
        if event.kind == ProcessEventKind::Exit {
            self.generations.remove(&event.pid);
        } else if let (Some(session), Some(proof)) = (&session, proof) {
            // Bounded proof cache only. Eviction removes authority, never facts.
            if self.generations.len() >= 65_536 && !self.generations.contains_key(&event.pid) {
                self.generations.clear();
            }
            let since = self
                .generations
                .get(&event.pid)
                .filter(|binding| {
                    binding.session_id == session.session_id && binding.proof.same_process(proof)
                })
                .map(|binding| binding.since)
                .unwrap_or(observed.at);
            self.generations.insert(
                event.pid,
                GenerationBinding {
                    proof: proof.clone(),
                    session_id: session.session_id,
                    since,
                },
            );
        }
        Ok(session)
    }

    fn untracked_process_is_excluded(
        &self,
        event: &ProcessEvent,
        proof: Option<&ProcessGenerationProof>,
    ) -> Result<bool> {
        let Some(executable) = event
            .executable
            .as_deref()
            .or_else(|| proof.map(ProcessGenerationProof::executable))
        else {
            return Ok(false);
        };
        let excluded = self.agent_paths.is_internal(executable)
            || (!is_backup_candidate(&fallback_exe_identity(executable))
                && self.root_registry.process_owner(executable).is_none()
                && !self
                    .known_apps
                    .iter()
                    .any(|app| app.canonical_executable.as_deref() == Some(executable)));
        if !excluded
            || self
                .unresolved
                .iter()
                .any(|pending| pending.fact.event().pid == event.pid)
        {
            return Ok(false);
        }
        Ok(self.db.session_for_pid(event.pid)?.is_none()
            && self.db.session_for_pid(event.ppid)?.is_none())
    }

    fn process_session(
        &self,
        pid: i32,
        event: &ProcessEvent,
        proof: Option<&ProcessGenerationProof>,
        snapshot: bool,
    ) -> Result<Option<AppSession>> {
        let session = self.db.session_for_pid(pid)?;
        if !self.identity_uncertain {
            return Ok(session);
        }
        if snapshot && pid != event.pid {
            return Ok(None);
        }
        let Some(binding) = self.generations.get(&pid) else {
            return Ok(None);
        };
        let Some(source) = proof else { return Ok(None) };
        let current = if pid == event.pid {
            Some(source.clone())
        } else {
            source.related_at(pid, event.at)
        };
        Ok(session.filter(|session| {
            session.session_id == binding.session_id
                && event.at >= binding.since
                && current.is_some_and(|current| {
                    if pid == event.pid && !snapshot {
                        binding.proof.same_generation(&current)
                    } else {
                        binding.proof.same_process(&current)
                    }
                })
        }))
    }

    fn ingest_process_inner(
        &mut self,
        event: &ProcessEvent,
        proof: Option<&ProcessGenerationProof>,
        snapshot: bool,
    ) -> Result<Option<AppSession>> {
        self.host_paths.invalidate_pid(event.pid);
        match event.kind {
            ProcessEventKind::Fork | ProcessEventKind::Clone => {
                if let Some(parent) = self.process_session(event.ppid, event, proof, snapshot)? {
                    self.db.attach_pid(
                        parent.session_id,
                        event.pid,
                        Some(event.ppid),
                        event
                            .executable
                            .as_ref()
                            .map(|p| p.to_string_lossy())
                            .as_deref(),
                    )?;
                    return Ok(Some(parent));
                }
                Ok(None)
            }
            ProcessEventKind::Exec => {
                let existing = self.process_session(event.pid, event, proof, snapshot)?;
                let parent = if existing.is_none() {
                    self.process_session(event.ppid, event, proof, snapshot)?
                } else {
                    None
                };
                let inherited = existing.or(parent);
                let Some(exe) = event.executable.as_ref() else {
                    return Ok(inherited);
                };
                #[cfg(test)]
                if let Some(mut hook) = self.before_process_resolution.take() {
                    hook();
                }

                let host_executable =
                    if is_runtime_namespace_path(exe) || self.runtime_view_home(exe).is_some() {
                        match self.host_paths.resolve(
                            event.pid,
                            exe,
                            PathContext {
                                observed_at: Some(event.at),
                                ..proof
                                    .map(ProcessGenerationProof::path_context)
                                    .unwrap_or_default()
                            },
                        ) {
                            Ok(host) => Some(host),
                            Err(_) => {
                                if proof.is_some() {
                                    self.fence_unknown_origin()?;
                                } else {
                                    self.mark_filesystem_gap(event.pid)?;
                                }
                                return Ok(None);
                            }
                        }
                    } else {
                        None
                    };
                let identity = if let Some(host) = host_executable.as_deref() {
                    let Some(identity) =
                        self.resolve_runtime_identity(event.pid, exe, host, proof)?
                    else {
                        if proof.is_some() {
                            self.fence_unknown_origin()?;
                        } else {
                            self.mark_filesystem_gap(event.pid)?;
                        }
                        return Ok(None);
                    };
                    identity
                } else {
                    self.resolve_identity(exe, event)
                };
                #[cfg(test)]
                if let Some(mut hook) = self.after_process_resolution.take() {
                    hook();
                }
                // Resolution above is read-only with respect to ownership. The
                // resolver checks the original root/home/view cookies internally;
                // recheck before publishing any session, executable association,
                // or legacy canonical-executable repair.
                if proof.is_some_and(|proof| !proof.matches_current()) {
                    self.fence_unknown_origin()?;
                    return Ok(None);
                }
                if host_executable.is_some() {
                    if let Some(existing) = self
                        .known_apps
                        .iter_mut()
                        .find(|known| known.app_id == identity.app_id)
                    {
                        if existing.canonical_executable != identity.canonical_executable {
                            self.db.upsert_app(&identity)?;
                            *existing = identity.clone();
                        }
                    }
                }
                let exe = host_executable.as_deref().unwrap_or(exe);
                let identity_was_known = self
                    .known_apps
                    .iter()
                    .any(|known| known.app_id == identity.app_id);

                if let Some(inherited) = inherited {
                    let different_runtime_home = runtime_private_home(exe).is_some_and(|home| {
                        self.known_apps
                            .iter()
                            .find(|app| app.app_id == inherited.app_id)
                            .and_then(|app| app.canonical_executable.as_deref())
                            .and_then(runtime_private_home)
                            .is_some_and(|expected| expected != home)
                    });
                    if !different_runtime_home
                        && (inherited.app_id == identity.app_id
                            || !identity_was_known
                            || !is_backup_candidate(&identity))
                    {
                        self.db.attach_pid(
                            inherited.session_id,
                            event.pid,
                            Some(event.ppid),
                            Some(&exe.to_string_lossy()),
                        )?;
                        self.associate_executable(event.pid, exe, &inherited)?;
                        return Ok(Some(inherited));
                    }
                    self.db.detach_pid(event.pid)?;
                }

                if !is_backup_candidate(&identity) {
                    return Ok(None);
                }
                self.db.upsert_app(&identity)?;
                if !identity_was_known {
                    self.known_apps.push(identity.clone());
                }
                if let Some(session) = self.db.open_session_for_app(&identity.app_id)? {
                    self.db.attach_pid(
                        session.session_id,
                        event.pid,
                        Some(event.ppid),
                        Some(&exe.to_string_lossy()),
                    )?;
                    self.associate_executable(event.pid, exe, &session)?;
                    return Ok(Some(session));
                }
                let source = infer_session_source(&identity, exe);
                let mut session = AppSession::new(identity.app_id.clone(), event.pid, source);
                session.identity_confidence = identity.identity_confidence;
                if let Some(cgroup) = &event.cgroup {
                    if !cgroup.is_empty() {
                        session.cgroup_path = cgroup.clone();
                    }
                }
                self.db.insert_session(&session)?;
                self.associate_executable(event.pid, exe, &session)?;
                Ok(Some(session))
            }
            ProcessEventKind::Exit => {
                if let Some(session) = self.process_session(event.pid, event, proof, snapshot)? {
                    if session.root_pid == event.pid {
                        self.db.end_session(session.session_id)?;
                    } else {
                        self.db.detach_pid(event.pid)?;
                    }
                    return Ok(Some(session));
                }
                if !self.identity_uncertain {
                    self.db.detach_pid(event.pid)?;
                }
                Ok(None)
            }
        }
    }

    fn associate_executable(
        &mut self,
        pid: i32,
        executable: &Path,
        session: &AppSession,
    ) -> Result<()> {
        if !executable.is_absolute() || !executable.is_file() {
            return Ok(());
        }
        let event = FilesystemEvent {
            kind: FsEventKind::Execve,
            pid,
            path: executable.to_path_buf(),
            dest_path: None,
            at: Utc::now(),
            sampled: false,
        };
        self.ingest_normalized_fs(&event, session, None, None)?;
        Ok(())
    }

    pub fn ingest_fs(&mut self, event: &FilesystemEvent) -> Result<Option<PathAssociation>> {
        self.ingest_observed_fs(event, None)
    }

    pub fn ingest_observed_fs(
        &mut self,
        event: &FilesystemEvent,
        proof: Option<&ProcessGenerationProof>,
    ) -> Result<Option<PathAssociation>> {
        if proof.is_some() {
            self.identity_uncertain = true;
        }
        let mut event = event.clone();
        if normalize_filesystem_event(&mut self.host_paths, &mut event, PathContext::default())
            .is_err()
        {
            if self.identity_uncertain {
                self.fence_unknown_origin()?;
            } else {
                self.mark_filesystem_gap(event.pid)?;
            }
            return Ok(None);
        }
        let event = &event;
        if self.event_is_purely_excluded(event) {
            return Ok(None);
        }
        if self.identity_uncertain {
            let Some(session) = self.proven_fs_session(event.pid, event.at, proof)? else {
                let fact = PendingFilesystemFact::Legacy(event.clone());
                if proof.is_some() {
                    self.queue_unresolved(fact, proof.cloned())?;
                } else {
                    self.mark_pending_gap(&fact)?;
                }
                return Ok(None);
            };
            if self.defer_unfinished_event(event)? || self.event_is_excluded(event) {
                return Ok(None);
            }
            return self.ingest_normalized_fs(event, &session, None, None);
        }
        if self.defer_unfinished_event(event)? || self.event_is_excluded(event) {
            return Ok(None);
        }
        let Some(session) = self.db.session_for_pid(event.pid)? else {
            self.queue_unresolved(PendingFilesystemFact::Legacy(event.clone()), proof.cloned())?;
            return Ok(None);
        };
        self.ingest_normalized_fs(event, &session, None, None)
    }

    pub fn ingest_ebpf_fs(&mut self, fact: &EbpfFilesystemFact) -> Result<Option<PathAssociation>> {
        self.ingest_observed_ebpf_fs(fact, None)
    }

    pub fn ingest_observed_ebpf_fs(
        &mut self,
        fact: &EbpfFilesystemFact,
        proof: Option<&ProcessGenerationProof>,
    ) -> Result<Option<PathAssociation>> {
        if proof.is_some() {
            self.identity_uncertain = true;
        }
        if fact.io_result.is_some_and(|result| result < 0) {
            return Ok(None);
        }
        let mut event = fact.as_filesystem_event();
        if fact.tid != 0 {
            event.pid = fact.tid;
        }
        let context = PathContext {
            // Older eBPF facts have no flag distinguishing leaf and parent
            // identities. Only use their inode evidence for file-I/O events.
            inode: matches!(
                fact.kind,
                FsEventKind::Open | FsEventKind::Read | FsEventKind::Write | FsEventKind::Mmap
            )
            .then_some(fact.inode)
            .flatten(),
            device: matches!(
                fact.kind,
                FsEventKind::Open | FsEventKind::Read | FsEventKind::Write | FsEventKind::Mmap
            )
            .then_some(fact.device)
            .flatten(),
            ..PathContext::default()
        };
        if normalize_filesystem_event(&mut self.host_paths, &mut event, context).is_err() {
            if self.identity_uncertain {
                self.fence_unknown_origin()?;
            } else {
                self.mark_filesystem_gap(fact.process_id())?;
            }
            return Ok(None);
        }
        event.pid = fact.process_id();
        if self.event_is_purely_excluded(&event) {
            return Ok(None);
        }
        if self.identity_uncertain {
            // PID/TID, PPID and cgroup fallback mappings all predate the gap
            // unless this exact originating process/session has been proved.
            let Some(session) = self.proven_fs_session(event.pid, event.at, proof)? else {
                let mut fact = fact.clone();
                fact.path = event.path;
                fact.second_path = event.dest_path;
                if proof.is_some() {
                    self.queue_unresolved(PendingFilesystemFact::Ebpf(fact), proof.cloned())?;
                } else {
                    self.mark_pending_gap(&PendingFilesystemFact::Ebpf(fact))?;
                }
                return Ok(None);
            };
            if self.defer_unfinished_event(&event)? || self.event_is_excluded(&event) {
                return Ok(None);
            }
            return self.ingest_normalized_fs(&event, &session, fact.inode, fact.device);
        }
        if self.defer_unfinished_event(&event)? || self.event_is_excluded(&event) {
            return Ok(None);
        }
        let Some(session) = self.session_for_ebpf_fs(fact)? else {
            let mut fact = fact.clone();
            fact.path = event.path;
            fact.second_path = event.dest_path;
            self.queue_unresolved(PendingFilesystemFact::Ebpf(fact), proof.cloned())?;
            return Ok(None);
        };
        self.ingest_normalized_fs(&event, &session, fact.inode, fact.device)
    }

    fn proven_fs_session(
        &self,
        pid: i32,
        at: chrono::DateTime<Utc>,
        proof: Option<&ProcessGenerationProof>,
    ) -> Result<Option<AppSession>> {
        let Some(proof) = proof else { return Ok(None) };
        let Some(binding) = self.generations.get(&pid) else {
            return Ok(None);
        };
        Ok(self.db.session_for_pid(pid)?.filter(|session| {
            session.session_id == binding.session_id
                && proof.pid() == pid
                && binding.proof.same_process(proof)
                && at >= binding.since
        }))
    }

    /// A missing mapping must not be interpreted as a missing host file. This
    /// also serves observer loss and procfs recovery without changing DB schemas.
    pub fn mark_filesystem_gap(&mut self, pid: i32) -> Result<()> {
        let apps = if let Some(session) = self.db.session_for_pid(pid)? {
            vec![session.app_id]
        } else {
            // The origin exited before attribution. Conservatively cover active
            // apps and discovered runtime owners, including ended sessions.
            let mut apps = self.db.open_session_app_ids()?;
            apps.extend(
                self.known_apps
                    .iter()
                    .filter(|app| {
                        app.canonical_executable.as_deref().is_some_and(|path| {
                            is_runtime_namespace_path(path) || runtime_private_home(path).is_some()
                        })
                    })
                    .map(|app| app.app_id.clone()),
            );
            apps
        };
        for app_id in apps {
            self.mark_app_reconciliation(&app_id)?;
        }
        Ok(())
    }

    fn mark_app_reconciliation(&mut self, app_id: &AppId) -> Result<()> {
        if self.reconciliation_marked.contains(app_id) {
            return Ok(());
        }
        self.db.mark_dirty(app_id, None, true)?;
        let runtime = self.runtime_binding(app_id)?;
        let mut roots = self
            .db
            .known_roots(Some(app_id))?
            .into_iter()
            .map(|(_, _, path)| PathBuf::from(path))
            .filter(|path| !is_runtime_namespace_path(path) && !path.starts_with("/proc"))
            .collect::<Vec<_>>();
        if let Some(home) = self
            .known_apps
            .iter()
            .find(|app| app.app_id == *app_id)
            .and_then(|app| app.canonical_executable.as_deref())
            .and_then(runtime_private_home)
        {
            roots.push(home);
        }
        if let Some(binding) = runtime {
            roots.extend(binding.roots().cloned());
        }
        roots.sort();
        roots.dedup();
        for root in roots {
            self.db
                .mark_dirty_root(app_id, &root.to_string_lossy(), None, true)?;
        }
        // mark_dirty/mark_dirty_root already invalidate all app states and
        // advance capture generation transactionally; do not repeat per file.
        self.reconciliation_marked.insert(app_id.clone());
        Ok(())
    }

    fn ingest_normalized_fs(
        &mut self,
        event: &FilesystemEvent,
        session: &AppSession,
        inode: Option<u64>,
        device: Option<u64>,
    ) -> Result<Option<PathAssociation>> {
        let runtime = self.runtime_binding(&session.app_id)?;
        for path in [Some(&event.path), event.dest_path.as_ref()]
            .into_iter()
            .flatten()
        {
            let runtime_view = path
                .components()
                .collect::<Vec<_>>()
                .windows(2)
                .any(|parts| {
                    parts[0].as_os_str() == "noland-runtime"
                        && matches!(
                            parts[1].as_os_str().to_str(),
                            Some("portable" | "workspaces")
                        )
                });
            let registered_private = runtime
                .as_ref()
                .is_some_and(|binding| binding.contains(path));
            if (runtime_view || registered_private)
                && !runtime
                    .as_ref()
                    .is_some_and(|binding| binding.permits(path))
            {
                self.mark_app_reconciliation(&session.app_id)?;
                return Ok(None);
            }
        }
        let homes = [&event.path, event.dest_path.as_ref().unwrap_or(&event.path)]
            .into_iter()
            .filter_map(|path| runtime_private_home(path))
            .collect::<HashSet<_>>();
        if !homes.is_empty() {
            let expected = self
                .root_registry
                .entries
                .iter()
                .filter(|root| root.app_id == session.app_id)
                .filter_map(|root| runtime_private_home(&root.path))
                .chain(
                    self.known_apps
                        .iter()
                        .filter(|app| app.app_id == session.app_id)
                        .filter_map(|app| {
                            app.canonical_executable
                                .as_deref()
                                .and_then(runtime_private_home)
                        }),
                )
                .collect::<HashSet<_>>();
            let other_owners = self
                .root_registry
                .entries
                .iter()
                .filter(|root| {
                    root.app_id != session.app_id
                        && runtime_private_home(&root.path).is_some()
                        && [Some(&event.path), event.dest_path.as_ref()]
                            .into_iter()
                            .flatten()
                            .any(|path| path.starts_with(&root.path))
                })
                .map(|root| root.app_id.clone())
                .collect::<HashSet<_>>();
            if expected.is_empty()
                || homes.len() != 1
                || (!expected.is_empty() && homes.is_disjoint(&expected))
                || !other_owners.is_empty()
            {
                self.mark_app_reconciliation(&session.app_id)?;
                let possible_owners = self
                    .root_registry
                    .entries
                    .iter()
                    .filter(|root| {
                        runtime_private_home(&root.path).is_some_and(|home| homes.contains(&home))
                    })
                    .map(|root| root.app_id.clone())
                    .chain(
                        self.known_apps
                            .iter()
                            .filter(|app| {
                                app.canonical_executable
                                    .as_deref()
                                    .and_then(runtime_private_home)
                                    .is_some_and(|home| homes.contains(&home))
                            })
                            .map(|app| app.app_id.clone()),
                    )
                    .collect::<HashSet<_>>();
                for owner in possible_owners {
                    self.mark_app_reconciliation(&owner)?;
                }
                return Ok(None);
            }
        }
        self.ingest_fs_for_session(event, session, inode, device)
    }

    fn defer_unfinished_event(&mut self, event: &FilesystemEvent) -> Result<bool> {
        let observed_path = if event.kind == FsEventKind::Rename {
            event.second_path().unwrap_or(&event.path)
        } else {
            &event.path
        };
        let decision = classify_observed_path(observed_path);
        match decision.disposition {
            PathDisposition::TemporaryFile => Ok(true),
            PathDisposition::InstallStagingFile => {
                let Some(app_id) = decision.app_id else {
                    return Ok(true);
                };
                if !self.open_installers.contains(&app_id) {
                    let candidate_roots = decision.transaction_root.into_iter().collect();
                    start_installer(
                        self.db,
                        app_id.clone(),
                        None,
                        candidate_roots,
                        InstallTransactionType::LauncherInstall,
                    )?;
                    self.open_installers.insert(app_id.clone());
                    self.db.mark_dirty(&app_id, None, true)?;
                    if self.db.get_app(&app_id)?.is_some() {
                        for (_, kind, root) in self.db.known_roots(Some(&app_id))? {
                            let root = PathBuf::from(root);
                            if kind == "install"
                                && !matches!(
                                    classify_observed_path(&root).disposition,
                                    PathDisposition::InstallStagingFile
                                        | PathDisposition::TemporaryFile
                                )
                            {
                                self.db.mark_dirty_root(
                                    &app_id,
                                    &root.to_string_lossy(),
                                    None,
                                    true,
                                )?;
                            }
                        }
                    }
                }
                Ok(true)
            }
            PathDisposition::RuntimeDependency => Ok(true),
            PathDisposition::FinalApplicationFile
            | PathDisposition::UserStateFile
            | PathDisposition::Unknown => Ok(false),
        }
    }

    fn ingest_fs_for_session(
        &self,
        event: &FilesystemEvent,
        session: &AppSession,
        inode: Option<u64>,
        device: Option<u64>,
    ) -> Result<Option<PathAssociation>> {
        let observed_path = if event.kind == FsEventKind::Rename {
            event.second_path().unwrap_or(&event.path)
        } else {
            &event.path
        };
        let canonical = durable_observed_path(observed_path);
        if self.path_is_excluded(Path::new(&canonical)) {
            return Ok(None);
        }
        let path_id = self.db.upsert_path(&canonical)?;
        let logical = self.roots.classify(Path::new(&canonical));
        let mut record = PathRecord {
            path_id,
            canonical_path: canonical.clone(),
            logical_root: logical.as_ref().map(|l| l.logical_root.as_token()),
            relative_path: logical.as_ref().map(|l| l.relative_path.clone()),
            file_type: Some("file".into()),
            inode: inode.and_then(|value| i64::try_from(value).ok()),
            mount_id: device.and_then(|value| i64::try_from(value).ok()),
            size: None,
            mtime_ns: None,
            mode: None,
            uid: None,
            gid: None,
            content_hash: None,
            last_scanned_at: None,
        };
        if let Ok(meta) = std::fs::metadata(&canonical) {
            record.size = Some(meta.len() as i64);
            record.file_type = Some(if meta.is_dir() {
                "directory".into()
            } else if meta.file_type().is_symlink() {
                "symlink".into()
            } else {
                "file".into()
            });
        }
        self.db.update_path_meta(path_id, &record)?;

        let mut evidence = Vec::new();
        let registered_root = self.known_root_for_path(Path::new(&canonical));
        let attributed_app_id = registered_root
            .as_ref()
            .filter(|root| {
                event.kind.is_mutation()
                    && root.app_id != session.app_id
                    && self.launcher_can_attribute_root(session, root)
            })
            .map(|root| root.app_id.clone())
            .unwrap_or_else(|| session.app_id.clone());
        let in_known_root = registered_root
            .as_ref()
            .is_some_and(|root| root.app_id == attributed_app_id);
        let in_reconstructable_root = registered_root
            .as_ref()
            .is_some_and(|root| root.app_id == attributed_app_id && root.kind == "install");
        match event.kind {
            FsEventKind::Create | FsEventKind::Mkdir => {
                evidence.push(
                    Evidence::new(EvidenceKind::DirectCgroupCreate).with_detail(canonical.clone()),
                );
            }
            FsEventKind::Write | FsEventKind::Truncate => {
                evidence.push(
                    Evidence::new(EvidenceKind::DirectCgroupWrite).with_detail(canonical.clone()),
                );
            }
            FsEventKind::Rename => {
                let detail = event
                    .second_path()
                    .map(|target| format!("{} -> {}", event.path.display(), target.display()));
                let mut rename = Evidence::new(EvidenceKind::DirectCgroupRename);
                if let Some(detail) = detail {
                    rename = rename.with_detail(detail);
                }
                evidence.push(rename);
            }
            FsEventKind::Unlink | FsEventKind::Rmdir => {
                evidence.push(Evidence::new(EvidenceKind::DirectCgroupDelete));
            }
            FsEventKind::Read | FsEventKind::Open | FsEventKind::Mmap | FsEventKind::Execve => {
                evidence.push(Evidence::new(EvidenceKind::ReadOnlyDependency));
            }
            _ => {}
        }
        if in_known_root {
            evidence.push(Evidence::new(EvidenceKind::KnownAppRoot));
        }
        if looks_like_user_state(Path::new(&canonical)) {
            evidence.push(Evidence::new(EvidenceKind::KnownUserStateRoot));
        }
        if registered_root
            .as_ref()
            .is_some_and(|root| self.app_launcher(&root.app_id) == Some(LauncherKind::Steam))
            || self.is_steam_path(Path::new(&canonical))
        {
            evidence.push(Evidence::new(EvidenceKind::SteamMetadata));
        }
        if registered_root
            .as_ref()
            .is_some_and(|root| root.kind == "proton")
            || self.is_proton_path(Path::new(&canonical))
        {
            evidence.push(Evidence::new(EvidenceKind::ProtonPrefix));
        }
        if self.is_wine_path(Path::new(&canonical)) {
            evidence.push(Evidence::new(EvidenceKind::WinePrefix));
        }
        for item in &mut evidence {
            if item.kind.is_mutation() {
                item.session_id = Some(session.session_id);
            }
        }

        if let Some(existing) = self
            .db
            .associations_for_path(path_id)?
            .into_iter()
            .find(|a| a.app_id == attributed_app_id)
        {
            evidence = merge_evidence(&existing.evidence, evidence);
            let mutation_count = evidence
                .iter()
                .filter(|evidence| evidence.kind.is_mutation())
                .count();
            if mutation_count >= 2
                && !evidence
                    .iter()
                    .any(|evidence| evidence.kind == EvidenceKind::RepeatedSessionUse)
            {
                evidence.push(Evidence::new(EvidenceKind::RepeatedSessionUse));
            }
        }

        let (confidence, _breakdown) = score_evidence(&evidence);
        let persistence_class =
            infer_initial_class(Path::new(&canonical), event.kind, in_reconstructable_root);
        let semantic_role = crate::infer_role(Path::new(&canonical), persistence_class);
        let now = Utc::now();
        let assoc = PathAssociation {
            app_id: attributed_app_id.clone(),
            path_id,
            confidence,
            evidence,
            persistence_class,
            semantic_role,
            first_seen_at: now,
            last_seen_at: now,
        };
        self.db.upsert_association(&assoc)?;
        if event.kind.is_mutation() && persistence_class != PersistenceClass::Ephemeral {
            let requires_reconciliation = matches!(
                event.kind,
                FsEventKind::Rename | FsEventKind::Unlink | FsEventKind::Rmdir | FsEventKind::Mkdir
            ) || record.file_type.as_deref() == Some("directory");
            let mutation_kind = match event.kind {
                FsEventKind::Create | FsEventKind::Mkdir | FsEventKind::Symlink => {
                    AppMutationKind::Create
                }
                FsEventKind::Rename => AppMutationKind::Rename,
                FsEventKind::Unlink | FsEventKind::Rmdir => AppMutationKind::Delete,
                FsEventKind::Chmod | FsEventKind::Chown => AppMutationKind::Metadata,
                _ => AppMutationKind::Modify,
            };
            let mut provenance = assoc
                .evidence
                .iter()
                .find(|evidence| evidence.kind.is_mutation())
                .cloned();
            if let Some(evidence) = provenance.as_mut() {
                evidence.session_id = Some(session.session_id);
            }
            let mut mutation =
                AppMutationRecord::new(attributed_app_id.clone(), canonical.clone(), mutation_kind);
            mutation.observed_at = event.at;
            mutation.session_id = Some(session.session_id);
            mutation.provenance = provenance;
            if event.kind == FsEventKind::Rename {
                mutation.previous_path = Some(durable_observed_path(&event.path));
            }
            let inserted = self.db.append_app_mutation(&mutation)?;
            if !inserted {
                return Ok(Some(assoc));
            }
            self.db
                .mark_dirty(&attributed_app_id, Some(path_id), requires_reconciliation)?;

            let dirty_root = Path::new(&canonical)
                .parent()
                .unwrap_or_else(|| Path::new(&canonical));
            self.db.mark_dirty_root(
                &attributed_app_id,
                &dirty_root.to_string_lossy(),
                logical
                    .as_ref()
                    .map(|logical| logical.logical_root.as_token())
                    .as_deref(),
                requires_reconciliation,
            )?;
            if event.kind == FsEventKind::Rename {
                // The source can be gone already, or be a whole directory. Both
                // parents need reconciliation to find removals and moved children.
                let previous = &event.path;
                if !self.path_is_excluded(previous)
                    && !matches!(
                        classify_observed_path(previous).disposition,
                        PathDisposition::InstallStagingFile | PathDisposition::TemporaryFile
                    )
                {
                    self.db.mark_dirty_root(
                        &attributed_app_id,
                        &previous.parent().unwrap_or(previous).to_string_lossy(),
                        None,
                        true,
                    )?;
                    if let Some(previous) = self.roots.classify(previous) {
                        self.db.set_file_state_trust(
                            &attributed_app_id,
                            &previous.logical_root.as_token(),
                            &previous.relative_path,
                            FileStateTrust::Missing,
                        )?;
                    }
                }
            }
            if let Some(logical) = logical.as_ref() {
                let _ = self.db.set_file_state_trust(
                    &attributed_app_id,
                    &logical.logical_root.as_token(),
                    &logical.relative_path,
                    if mutation_kind == AppMutationKind::Delete {
                        FileStateTrust::Missing
                    } else {
                        FileStateTrust::Dirty
                    },
                )?;
            }
        }
        Ok(Some(assoc))
    }

    fn event_is_excluded(&self, event: &FilesystemEvent) -> bool {
        let path = if event.kind == FsEventKind::Rename {
            event.second_path().unwrap_or(&event.path)
        } else {
            &event.path
        };
        let canonical = canonicalize_lossy(path);
        self.path_is_excluded(Path::new(&canonical))
    }

    fn event_is_purely_excluded(&self, event: &FilesystemEvent) -> bool {
        let path = if event.kind == FsEventKind::Rename {
            event.second_path().unwrap_or(&event.path)
        } else {
            &event.path
        };
        // Pure rejection is safe before identity proof. Installer transactions
        // remain behind proof checks; they are not read-only exclusions.
        self.event_is_excluded(event)
            || matches!(
                classify_observed_path(path).disposition,
                PathDisposition::TemporaryFile | PathDisposition::RuntimeDependency
            )
    }

    fn path_is_excluded(&self, path: &Path) -> bool {
        let in_known_app_root = self.known_root_for_path(path).is_some();
        self.agent_paths.is_internal(path)
            || is_tracking_excluded(path, in_known_app_root, self.roots.home.as_deref())
    }

    fn session_for_ebpf_fs(&self, fact: &EbpfFilesystemFact) -> Result<Option<AppSession>> {
        let mut direct_session = None;
        for pid in [fact.tgid, fact.tid] {
            if pid != 0 {
                if let Some(session) = self.db.session_for_pid(pid)? {
                    direct_session = Some(session);
                    break;
                }
            }
        }

        if fact.cgroup_id != 0 {
            if let Some(binding) = self.cgroup_sessions.get(&fact.cgroup_id) {
                if binding.dedicated && !binding.ambiguous {
                    if let Some(session) = self.db.session_for_pid(binding.root_pid)? {
                        return Ok(Some(session));
                    }
                }
            }
        }
        if direct_session.is_some() {
            return Ok(direct_session);
        }
        if fact.ppid != 0 {
            return self.db.session_for_pid(fact.ppid);
        }
        Ok(None)
    }

    fn record_cgroup_session(&mut self, cgroup_id: u64, root_pid: i32, dedicated: bool) {
        self.cgroup_sessions
            .entry(cgroup_id)
            .and_modify(|binding| {
                if binding.root_pid != root_pid {
                    binding.ambiguous = true;
                    binding.dedicated = false;
                } else {
                    binding.dedicated |= dedicated;
                }
            })
            .or_insert(CgroupSessionBinding {
                root_pid,
                dedicated,
                ambiguous: false,
            });
    }

    fn remove_cgroup_session(&mut self, cgroup_id: u64, root_pid: i32) {
        if self
            .cgroup_sessions
            .get(&cgroup_id)
            .is_some_and(|binding| binding.root_pid == root_pid && !binding.ambiguous)
        {
            self.cgroup_sessions.remove(&cgroup_id);
        }
    }

    fn queue_unresolved(
        &mut self,
        fact: PendingFilesystemFact,
        source_proof: Option<ProcessGenerationProof>,
    ) -> Result<()> {
        self.drop_expired_unresolved()?;
        if self.unresolved.len() == UNRESOLVED_LIMIT {
            let expired = self.unresolved.front().expect("pending queue is full");
            let fact = expired.fact.clone();
            self.mark_pending_gap(&fact)?;
            self.unresolved.pop_front();
        }
        let pid = match &fact {
            PendingFilesystemFact::Legacy(event) => event.pid,
            PendingFilesystemFact::Ebpf(event) => event.process_id(),
        };
        self.unresolved.push_back(PendingFilesystemEvent {
            fact,
            queued_at: Instant::now(),
            process_token: self.host_paths.process_token(pid),
            source_proof,
        });
        Ok(())
    }

    fn drop_expired_unresolved(&mut self) -> Result<()> {
        while self
            .unresolved
            .front()
            .is_some_and(|pending| pending.queued_at.elapsed() > UNRESOLVED_TTL)
        {
            let fact = self
                .unresolved
                .front()
                .expect("pending queue is nonempty")
                .fact
                .clone();
            self.mark_pending_gap(&fact)?;
            self.unresolved.pop_front();
        }
        Ok(())
    }

    fn mark_pending_gap(&mut self, fact: &PendingFilesystemFact) -> Result<()> {
        let event = fact.event();
        for path in [&event.path, event.dest_path.as_ref().unwrap_or(&event.path)] {
            if let Some(root) = self.known_root_for_path(path) {
                self.mark_app_reconciliation(&root.app_id)?;
            }
        }
        self.mark_filesystem_gap(event.pid)?;
        self.fence_unknown_origin()
    }

    fn fence_unknown_origin(&mut self) -> Result<()> {
        if !self.unidentified_pending_fenced {
            // A registered runtime's source may live outside its private HOME,
            // and the process may have exited before the registration was
            // attributed. The origin was unresolved when this fact was saved:
            // a CURRENT session for the same PID may be a replacement, never
            // proof of its original owner. Dirty flags grant no root authority.
            for app in self.db.list_apps()? {
                if !self.reconciliation_marked.contains(&app.app_id) {
                    self.db.mark_dirty(&app.app_id, None, true)?;
                }
            }
            self.unidentified_pending_fenced = true;
        }
        Ok(())
    }

    fn fence_exiting_pending(&mut self, pid: i32) -> Result<()> {
        let mut index = 0;
        while let Some(pending) = self.unresolved.get(index) {
            if pending.fact.event().pid != pid {
                index += 1;
                continue;
            }
            // A PID without readable procfs proof can still be tested/injected.
            // Its observed Exit is a hard generation boundary across batches.
            let fact = pending.fact.clone();
            self.mark_pending_gap(&fact)?;
            self.unresolved.remove(index);
        }
        Ok(())
    }

    fn retry_unresolved(&mut self) -> Result<()> {
        self.drop_expired_unresolved()?;
        let mut index = 0;
        while let Some(pending) = self.unresolved.get(index).cloned() {
            let pid = match &pending.fact {
                PendingFilesystemFact::Legacy(event) => event.pid,
                PendingFilesystemFact::Ebpf(event) => event.process_id(),
            };
            if pending.process_token != self.host_paths.process_token(pid) {
                self.mark_pending_gap(&pending.fact)?;
                self.unresolved.remove(index);
                continue;
            }
            if self.identity_uncertain {
                let event = pending.fact.event();
                let Some(proof) = pending
                    .source_proof
                    .as_ref()
                    .filter(|proof| proof.matches_current())
                else {
                    self.mark_pending_gap(&pending.fact)?;
                    self.unresolved.remove(index);
                    continue;
                };
                if let Some(session) = self.proven_fs_session(pid, event.at, Some(proof))? {
                    let (inode, device) = match &pending.fact {
                        PendingFilesystemFact::Legacy(_) => (None, None),
                        PendingFilesystemFact::Ebpf(fact) => (fact.inode, fact.device),
                    };
                    self.ingest_normalized_fs(&event, &session, inode, device)?;
                    self.unresolved.remove(index);
                } else {
                    index += 1;
                }
                continue;
            }
            let result = match &pending.fact {
                PendingFilesystemFact::Legacy(event) => self
                    .db
                    .session_for_pid(event.pid)?
                    .map(|session| self.ingest_normalized_fs(event, &session, None, None))
                    .transpose()?,
                PendingFilesystemFact::Ebpf(fact) => self
                    .session_for_ebpf_fs(fact)?
                    .map(|session| {
                        let event = fact.as_filesystem_event();
                        self.ingest_normalized_fs(&event, &session, fact.inode, fact.device)
                    })
                    .transpose()?,
            };
            if result.is_some() {
                self.unresolved.remove(index);
            } else {
                index += 1;
            }
        }
        Ok(())
    }

    pub fn unresolved_len(&self) -> usize {
        self.unresolved.len()
    }

    pub fn bind_manual(&self, app_id: &AppId, path: &Path) -> Result<PathAssociation> {
        let canonical = canonicalize_lossy(path);
        let path_id = self.db.upsert_path(&canonical)?;
        self.db.add_known_root(app_id, "manual", &canonical)?;
        let now = Utc::now();
        let assoc = PathAssociation {
            app_id: app_id.clone(),
            path_id,
            confidence: CONF_EXPLICIT,
            evidence: vec![Evidence::new(EvidenceKind::ExplicitUserBinding)],
            persistence_class: PersistenceClass::PersistentState,
            semantic_role: SemanticRole::UserState,
            first_seen_at: now,
            last_seen_at: now,
        };
        self.db.upsert_association(&assoc)?;
        self.db.mark_dirty(app_id, Some(path_id), true)?;
        Ok(assoc)
    }

    pub fn exclude_path(&self, path: &Path, app_id: Option<&AppId>) -> Result<()> {
        self.db
            .set_path_policy(&canonicalize_lossy(path), app_id, "exclude")
    }

    fn resolve_identity(&self, exe: &Path, event: &ProcessEvent) -> AppIdentity {
        let canonical_exe = PathBuf::from(canonicalize_lossy(exe));
        if let Some(owner) = self.root_registry.process_owner(&canonical_exe) {
            if let Some(found) = self.known_apps.iter().find(|app| app.app_id == *owner) {
                return found.clone();
            }
        }
        if !self.identity_uncertain {
            if let Some(steam) = self.identify_steam(exe, event) {
                return steam;
            }
        }
        if let Some(found) = self
            .known_apps
            .iter()
            .find(|app| app.canonical_executable.as_deref() == Some(canonical_exe.as_path()))
        {
            return found.clone();
        }
        if self.identity_uncertain {
            // A generation proof proves this executable, not another app with
            // the same basename/comm. Exact registered roots/executables above
            // are sufficient; name heuristics cannot restore lost authority.
            return fallback_exe_identity(exe);
        }
        // A private home is already a per-app boundary. Name/comm matching may
        // not borrow an identity from a different application's identical tree.
        if runtime_private_home(&canonical_exe).is_some() || is_runtime_namespace_path(exe) {
            return fallback_exe_identity(exe);
        }
        if let Some(found) = resolve_identity_for_executable(&self.known_apps, exe) {
            return found;
        }
        if let Some(comm) = &event.comm {
            if let Some(found) = self
                .known_apps
                .iter()
                .find(|app| names_match(&app.display_name, comm))
            {
                return found.clone();
            }
        }
        fallback_exe_identity(exe)
    }

    fn resolve_runtime_identity(
        &mut self,
        pid: i32,
        original: &Path,
        host: &Path,
        proof: Option<&ProcessGenerationProof>,
    ) -> Result<Option<AppIdentity>> {
        if original.starts_with("/app") || self.runtime_view_home(original).is_some() {
            let Some(home) = self.roots.home.clone() else {
                return Ok(None);
            };
            let private_home = if let Some(home) = self.runtime_view_home(original) {
                home
            } else {
                let Ok(home) = self.host_paths.resolve(
                    pid,
                    Path::new("/home/runtime"),
                    PathContext {
                        inode: None,
                        device: None,
                        ..proof
                            .map(ProcessGenerationProof::path_context)
                            .unwrap_or_default()
                    },
                ) else {
                    return Ok(None);
                };
                home
            };
            let Some(source) = noland_discovery::runtime_registration_source(&home, &private_home)?
            else {
                return Ok(None);
            };
            let owners = self
                .known_apps
                .iter()
                .filter(|app| app.canonical_executable.as_deref() == Some(source.as_path()))
                .cloned()
                .collect::<Vec<_>>();
            let [identity] = owners.as_slice() else {
                return Ok(None);
            };
            let binding = self.runtime_binding(&identity.app_id)?;
            return Ok(binding
                .filter(|binding| {
                    binding.private_home == private_home && binding.matches_executable(host)
                })
                .map(|_| identity.clone()));
        }
        let owners = self
            .root_registry
            .entries
            .iter()
            .filter(|root| root.supports_process_identity() && host.starts_with(&root.path))
            .map(|root| root.app_id.clone())
            .chain(
                self.known_apps
                    .iter()
                    .filter(|app| app.canonical_executable.as_deref() == Some(host))
                    .map(|app| app.app_id.clone()),
            )
            .collect::<HashSet<_>>();
        if owners.len() > 1 {
            for owner in owners {
                self.mark_app_reconciliation(&owner)?;
            }
            return Ok(None);
        }
        if let Some(owner) = owners.iter().next() {
            return Ok(self
                .known_apps
                .iter()
                .find(|app| app.app_id == *owner)
                .cloned());
        }

        // Preserve pre-normalization IDs/history only when the existing discovery
        // mapping proves a unique executable. Never migrate by basename alone.
        let unique = self
            .roots
            .home
            .as_deref()
            .and_then(|home| noland_discovery::resolve_runtime_executable(home, original))
            .as_deref()
            == Some(host);
        let legacy = self
            .known_apps
            .iter()
            .filter(|app| app.canonical_executable.as_deref() == Some(original))
            .cloned()
            .collect::<Vec<_>>();
        let mut identity = match legacy.as_slice() {
            [identity] if unique => identity.clone(),
            [] if unique => fallback_exe_identity(original),
            _ => {
                for app in legacy {
                    self.mark_app_reconciliation(&app.app_id)?;
                }
                return Ok(None);
            }
        };
        if self.known_apps.iter().any(|app| {
            app.app_id == identity.app_id
                && app.canonical_executable.as_deref() != Some(original)
                && app.canonical_executable.as_deref() != Some(host)
        }) {
            self.mark_app_reconciliation(&identity.app_id)?;
            return Ok(None);
        }
        identity.canonical_executable = Some(host.to_path_buf());
        Ok(Some(identity))
    }

    fn runtime_view_home(&self, path: &Path) -> Option<PathBuf> {
        let base = self
            .roots
            .home
            .as_ref()?
            .join(".local/share/noland-runtime");
        let relative = path.strip_prefix(&base).ok()?;
        let mut parts = relative.components();
        if !matches!(
            parts.next()?.as_os_str().to_str(),
            Some("portable" | "workspaces")
        ) {
            return None;
        }
        let id = parts.next()?.as_os_str();
        if parts.next()?.as_os_str() != "view" {
            return None;
        }
        Some(base.join("app-data").join(id))
    }

    fn runtime_binding(
        &mut self,
        app_id: &AppId,
    ) -> Result<Option<noland_discovery::RuntimeBackupBinding>> {
        if let Some(binding) = self.runtime_bindings.get(app_id) {
            return Ok(binding.clone());
        }
        let binding = match (
            self.roots.home.as_deref(),
            self.known_apps.iter().find(|app| app.app_id == *app_id),
        ) {
            (Some(home), Some(app)) => noland_discovery::runtime_backup_binding(home, app)?,
            _ => None,
        };
        if let Some(binding) = &binding {
            for root in binding.roots() {
                let kind = if !binding.selected_view && binding.view.as_ref() == Some(root) {
                    "install"
                } else {
                    "state"
                };
                self.root_registry
                    .register(app_id.clone(), kind, root.clone());
            }
        }
        self.runtime_bindings
            .insert(app_id.clone(), binding.clone());
        Ok(binding)
    }

    fn identify_steam(&self, exe: &Path, event: &ProcessEvent) -> Option<AppIdentity> {
        let text = format!(
            "{} {}",
            exe.display(),
            event.comm.as_deref().unwrap_or_default()
        );
        if let Some(steam) = &self.steam {
            for app in &steam.apps {
                if text.contains(&app.app_id.to_string())
                    || exe.starts_with(&app.install_dir)
                    || app
                        .prefix
                        .as_ref()
                        .is_some_and(|prefix| exe.starts_with(prefix))
                {
                    return Some(app.to_identity());
                }
            }
        }
        None
    }

    fn known_root_for_path(&self, path: &Path) -> Option<RegisteredRoot> {
        if let Some(root) = self.root_registry.matching(path) {
            return Some(root.clone());
        }

        // Keep direct `steam` field assignment compatible for external callers while
        // StateAgent uses `with_steam_discovery` to populate the registry eagerly.
        self.steam.as_ref().and_then(|steam| {
            steam
                .apps
                .iter()
                .flat_map(|app| {
                    let app_id = AppId::steam(app.app_id);
                    [
                        Some(RegisteredRoot {
                            app_id: app_id.clone(),
                            kind: "install".into(),
                            path: PathBuf::from(canonicalize_lossy(&app.install_dir)),
                        }),
                        app.prefix.as_ref().map(|prefix| RegisteredRoot {
                            app_id,
                            kind: "proton".into(),
                            path: PathBuf::from(canonicalize_lossy(prefix)),
                        }),
                    ]
                    .into_iter()
                    .flatten()
                })
                .filter(|root| path.starts_with(&root.path))
                .max_by_key(|root| root.path.as_os_str().len())
        })
    }

    fn launcher_can_attribute_root(&self, session: &AppSession, root: &RegisteredRoot) -> bool {
        if root.kind == "hosted-state" {
            return true;
        }
        if !root.supports_launcher_attribution() {
            return false;
        }

        let writer_is_game = session.app_id.as_str().starts_with("steam:")
            || self
                .known_apps
                .iter()
                .find(|app| app.app_id == session.app_id)
                .is_some_and(|app| app.steam_app_id.is_some());
        let writer_launcher = match session.source {
            SessionSource::Steam => Some(LauncherKind::Steam),
            SessionSource::Proton => Some(LauncherKind::Proton),
            SessionSource::Wine => Some(LauncherKind::Wine),
            SessionSource::Bottles => Some(LauncherKind::Bottles),
            _ => self.app_launcher(&session.app_id),
        };
        match writer_launcher {
            Some(LauncherKind::Steam) => {
                !writer_is_game && self.app_launcher(&root.app_id) == Some(LauncherKind::Steam)
            }
            Some(LauncherKind::Proton) => {
                !writer_is_game
                    && matches!(
                        self.app_launcher(&root.app_id),
                        Some(LauncherKind::Steam | LauncherKind::Proton)
                    )
            }
            Some(LauncherKind::Wine) => self.app_launcher(&root.app_id) == Some(LauncherKind::Wine),
            Some(LauncherKind::Bottles) => {
                self.app_launcher(&root.app_id) == Some(LauncherKind::Bottles)
            }
            _ => false,
        }
    }

    fn app_launcher(&self, app_id: &AppId) -> Option<LauncherKind> {
        self.known_apps
            .iter()
            .find(|app| app.app_id == *app_id)
            .and_then(|app| app.launcher)
            .or_else(|| {
                app_id
                    .as_str()
                    .starts_with("steam:")
                    .then_some(LauncherKind::Steam)
            })
    }

    fn is_steam_path(&self, path: &Path) -> bool {
        let text = path.to_string_lossy();
        text.contains("/steamapps/") || text.contains("/.steam/")
    }

    fn is_proton_path(&self, path: &Path) -> bool {
        path.to_string_lossy().contains("/compatdata/")
    }

    fn is_wine_path(&self, path: &Path) -> bool {
        let text = path.to_string_lossy();
        text.contains("/.wine") || text.contains("/drive_c/") || text.contains("/bottles/")
    }
}

pub fn infer_initial_class(
    path: &Path,
    kind: FsEventKind,
    in_known_root: bool,
) -> PersistenceClass {
    if is_noland_internal(path)
        || looks_like_cache(path)
        || looks_like_lock_or_socket(path)
        || is_hard_volatile_root(path)
    {
        return PersistenceClass::Ephemeral;
    }
    if looks_like_os_or_lib(path) && !kind.is_mutation() {
        return PersistenceClass::BaseImage;
    }
    if in_known_root && kind.is_mutation() {
        return PersistenceClass::ReconstructableApp;
    }
    if looks_like_user_state(path) || kind.is_mutation() {
        return PersistenceClass::PersistentState;
    }
    PersistenceClass::Unknown
}

fn infer_role(path: &Path, class: PersistenceClass) -> SemanticRole {
    crate::policy_role(path, class)
}

fn policy_role(path: &Path, class: PersistenceClass) -> SemanticRole {
    noland_state_core::infer_semantic_role(path, class)
}

fn names_match(a: &str, b: &str) -> bool {
    noland_discovery::names_equivalent(a, b)
}

fn is_dedicated_cgroup(path: &str) -> bool {
    path.split('/').any(|component| component == "noland") && path.contains("/apps/")
}

fn infer_session_source(identity: &AppIdentity, exe: &Path) -> SessionSource {
    if identity.steam_app_id.is_some() || identity.launcher == Some(LauncherKind::Steam) {
        return SessionSource::Steam;
    }
    if identity.desktop_entry_id.is_some() {
        return SessionSource::DesktopEntry;
    }
    match identity.launcher {
        Some(LauncherKind::Proton) => SessionSource::Proton,
        Some(LauncherKind::Wine) => SessionSource::Wine,
        Some(LauncherKind::Bottles) => SessionSource::Bottles,
        _ => {
            let name = exe
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default()
                .to_ascii_lowercase();
            if name.contains("steam") {
                SessionSource::Steam
            } else if name.contains("wine") {
                SessionSource::Wine
            } else if name.contains("proton") {
                SessionSource::Proton
            } else {
                SessionSource::ExecutableDiscovery
            }
        }
    }
}

pub fn canonicalize_lossy(path: &Path) -> String {
    std::fs::canonicalize(path)
        .unwrap_or_else(|_| path.to_path_buf())
        .to_string_lossy()
        .into_owned()
}

fn durable_observed_path(path: &Path) -> String {
    if runtime_private_home(path).is_some() {
        // Already normalized and checked. Re-canonicalizing after queueing could
        // follow a replacement symlink into a different private home.
        path.to_string_lossy().into_owned()
    } else {
        canonicalize_lossy(path)
    }
}

pub fn process_hub_events(engine: &mut AttributionEngine<'_>, hub: &ObserverHub) -> Result<usize> {
    process_hub_events_prefix(engine, hub, usize::MAX)
}

pub fn process_hub_events_prefix(
    engine: &mut AttributionEngine<'_>,
    hub: &ObserverHub,
    limit: usize,
) -> Result<usize> {
    process_hub_events_watermark(engine, hub, limit).map(|(processed, _)| processed)
}

pub fn process_hub_events_watermark(
    engine: &mut AttributionEngine<'_>,
    hub: &ObserverHub,
    limit: usize,
) -> Result<(usize, QueueWatermark)> {
    let processed = process_observed_prefix_with(hub, limit, |entry| {
        if let Some(loss) = hub.queue.loss_snapshot() {
            engine.observe_loss(loss.dropped);
            engine.fence_pending_after_loss()?;
        }
        let proof = entry.process_proof.as_ref();
        match &entry.event {
            QueuedEvent::Process(event) => {
                engine.ingest_observed_process(event, proof)?;
            }
            QueuedEvent::Filesystem(event) => {
                engine.ingest_observed_fs(event, proof)?;
            }
            QueuedEvent::EbpfProcess(fact) => {
                if fact.source == ObservationSource::Ebpf {
                    engine.identity_uncertain = true;
                }
                engine.ingest_observed_ebpf_process(fact, proof)?;
            }
            QueuedEvent::EbpfFilesystem(fact) => {
                if fact.source == ObservationSource::Ebpf {
                    engine.identity_uncertain = true;
                }
                engine.ingest_observed_ebpf_fs(fact, proof)?;
            }
            QueuedEvent::FilesystemGap { pid } => {
                if engine.identity_uncertain {
                    engine.fence_unknown_origin()?;
                } else {
                    engine.mark_filesystem_gap(*pid)?;
                }
            }
        }
        Ok(())
    })?;
    if let Some(loss) = hub.queue.loss_snapshot() {
        engine.observe_loss(loss.dropped);
        engine.fence_pending_after_loss()?;
    }
    // Expiration is also serviced when no new process fact arrived. Do not
    // discard an expired fact until its durable reconciliation fence succeeds.
    if let Err(error) = engine.drop_expired_unresolved() {
        hub.report_loss(1);
        return Err(error);
    }
    Ok(processed)
}

struct HubBatch<'a> {
    hub: &'a ObserverHub,
    events: VecDeque<ObservedQueuedEvent>,
}

impl Drop for HubBatch<'_> {
    fn drop(&mut self) {
        if !self.events.is_empty() {
            // The failed fact can have partial DB side effects. Retain it for
            // retry in order AND keep a loss barrier until reconciliation works.
            self.hub.report_loss(1);
            self.hub
                .queue
                .restore_observed_front(std::mem::take(&mut self.events));
        }
    }
}

#[cfg(test)]
fn process_hub_prefix_with(
    hub: &ObserverHub,
    limit: usize,
    mut ingest: impl FnMut(&QueuedEvent) -> Result<()>,
) -> Result<usize> {
    process_observed_prefix_with(hub, limit, |entry| ingest(&entry.event))
        .map(|(processed, _)| processed)
}

fn process_observed_prefix_with(
    hub: &ObserverHub,
    limit: usize,
    mut ingest: impl FnMut(&ObservedQueuedEvent) -> Result<()>,
) -> Result<(usize, QueueWatermark)> {
    let (events, watermark) = hub.queue.drain_observed_prefix(limit);
    let mut batch = HubBatch {
        hub,
        events: events.into(),
    };
    let mut n = 0;
    while let Some(event) = batch.events.front() {
        ingest(event)?;
        batch.events.pop_front();
        n += 1;
    }
    Ok((n, watermark))
}

pub fn start_installer(
    db: &StateDb,
    app_id: AppId,
    session_id: Option<Uuid>,
    roots: Vec<PathBuf>,
    ty: InstallTransactionType,
) -> Result<InstallerTransaction> {
    let tx = InstallerTransaction {
        transaction_id: Uuid::new_v4(),
        app_id: app_id.clone(),
        session_id,
        started_at: Utc::now(),
        ended_at: None,
        candidate_roots: roots.clone(),
        transaction_type: ty,
        confidence: 0.9,
    };
    db.insert_installer(&tx)?;
    Ok(tx)
}

pub fn finish_installer(db: &StateDb, tx: &InstallerTransaction) -> Result<()> {
    db.finish_installer(tx.transaction_id)?;
    db.mark_dirty(&tx.app_id, None, false)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use noland_state_core::metrics::Metrics;
    use std::sync::Arc;

    fn test_home(prefix: &str) -> PathBuf {
        std::env::current_dir()
            .expect("test working directory should be available")
            .join("target/noland-attribution-tests")
            .join(format!("{prefix}-{}", Uuid::new_v4()))
    }

    #[test]
    fn failed_ingestion_retains_the_failed_fact_and_fifo_tail() {
        let hub = ObserverHub::new(Arc::new(Metrics::default()));
        for pid in 1..=4 {
            hub.report_filesystem_gap(pid);
        }
        let result = process_hub_prefix_with(&hub, 3, |event| {
            let QueuedEvent::FilesystemGap { pid } = event else {
                unreachable!();
            };
            if *pid == 2 {
                hub.report_filesystem_gap(5);
                return Err(StateError::Database("injected source DB failure".into()));
            }
            Ok(())
        });
        assert!(result.is_err());
        let mut retried = Vec::new();
        assert_eq!(
            process_hub_prefix_with(&hub, usize::MAX, |event| {
                let QueuedEvent::FilesystemGap { pid } = event else {
                    unreachable!();
                };
                retried.push(*pid);
                Ok(())
            })
            .unwrap(),
            4
        );
        assert_eq!(retried, [2, 3, 4, 5]);
        assert!(hub.queue.loss_snapshot().is_some());
    }

    #[test]
    fn full_flush_uses_one_atomic_watermark_instead_of_chasing_new_arrivals() {
        let hub = ObserverHub::new(Arc::new(Metrics::default()));
        hub.report_filesystem_gap(1);
        let mut seen = Vec::new();
        assert_eq!(
            process_hub_prefix_with(&hub, usize::MAX, |event| {
                let QueuedEvent::FilesystemGap { pid } = event else {
                    unreachable!();
                };
                seen.push(*pid);
                hub.report_filesystem_gap(2);
                Ok(())
            })
            .unwrap(),
            1
        );
        assert_eq!(seen, [1]);
        assert!(matches!(
            hub.drain().as_slice(),
            [QueuedEvent::FilesystemGap { pid: 2 }]
        ));
        assert!(hub.queue.loss_snapshot().is_none());
    }

    #[test]
    fn panicking_ingestion_also_restores_the_detached_prefix() {
        let hub = ObserverHub::new(Arc::new(Metrics::default()));
        for pid in 1..=3 {
            hub.report_filesystem_gap(pid);
        }
        assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = process_hub_prefix_with(&hub, 2, |_| panic!("injected ingestion panic"));
        }))
        .is_err());
        assert_eq!(hub.queue.drain().len(), 3);
        assert!(hub.queue.loss_snapshot().is_some());
    }

    #[test]
    fn pending_fact_survives_a_filesystem_before_process_batch_split() {
        let db = StateDb::open_in_memory().unwrap();
        let home = test_home("pending-batches");
        let roots = LogicalRootMap::from_home(&home);
        let paths = AgentPaths::from_roots(home.join("agent-state"), home.join("agent-run"));
        let hub = ObserverHub::new(Arc::new(Metrics::default()));
        let save = home.join("state/queued-save.dat");
        let pid = i32::MAX - 5;
        hub.inject_fs(noland_observer::fs_event(FsEventKind::Write, pid, &save));
        hub.inject_process(noland_observer::process_exec(pid, 1, "/opt/queued-app"));
        let mut first = AttributionEngine::new(&db, roots.clone(), paths.clone());
        assert_eq!(process_hub_events_prefix(&mut first, &hub, 1).unwrap(), 1);
        assert_eq!(first.unresolved_len(), 1);
        let pending = first.take_pending_state();
        drop(first);
        let mut next = AttributionEngine::new(&db, roots, paths).with_pending_state(pending);
        assert_eq!(process_hub_events_prefix(&mut next, &hub, 1).unwrap(), 1);
        assert_eq!(next.unresolved_len(), 0);
        let session = db.session_for_pid(pid).unwrap().unwrap();
        let path = db
            .get_path_by_canonical(&save.to_string_lossy())
            .unwrap()
            .unwrap();
        assert!(db
            .associations_for_path(path.path_id)
            .unwrap()
            .iter()
            .any(|association| association.app_id == session.app_id));
        assert_eq!(hub.queue.dropped(), 0);
        assert!(hub.queue.loss_snapshot().is_none());
    }

    #[test]
    fn pending_retry_and_expiration_keep_facts_until_their_durable_fences_succeed() {
        let db = StateDb::open_in_memory().unwrap();
        let home = test_home("pending-fence-failure");
        let registry = home.join(".local/share/noland-runtime/apps");
        std::fs::create_dir_all(&registry).unwrap();
        let home = std::fs::canonicalize(home).unwrap();
        let registry = home.join(".local/share/noland-runtime/apps");
        std::fs::write(registry.join("malformed.json"), b"{invalid").unwrap();
        let mut app = AppIdentity::new(AppId::desktop("pending-owner"), "Pending Owner");
        app.canonical_executable = Some(home.join("Games/App/game"));
        db.upsert_app(&app).unwrap();
        let state = home.join("Games/App");
        db.add_known_root(&app.app_id, "install", state.to_str().unwrap())
            .unwrap();
        let mut engine = AttributionEngine::new(
            &db,
            LogicalRootMap::from_home(&home),
            AgentPaths::from_roots(home.join("agent-state"), home.join("agent-run")),
        );
        for pid in 41..=43 {
            engine
                .ingest_fs(&noland_observer::fs_event(
                    FsEventKind::Write,
                    pid,
                    state.join(format!("save-{pid}.dat")),
                ))
                .unwrap();
        }
        db.insert_session(&AppSession::new(
            app.app_id,
            41,
            SessionSource::ExecutableDiscovery,
        ))
        .unwrap();
        assert!(engine.retry_unresolved().is_err());
        assert_eq!(engine.unresolved_len(), 3);
        engine.unresolved.front_mut().unwrap().queued_at =
            Instant::now() - UNRESOLVED_TTL - Duration::from_secs(1);
        assert!(engine.drop_expired_unresolved().is_err());
        assert_eq!(engine.unresolved_len(), 3);
        std::fs::remove_file(registry.join("malformed.json")).unwrap();
        engine.drop_expired_unresolved().unwrap();
        assert_eq!(engine.unresolved_len(), 2);
        std::fs::remove_dir_all(home).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn transferred_pending_fact_keeps_its_original_pid_generation_proof() {
        use std::os::unix::fs::symlink;

        let db = StateDb::open_in_memory().unwrap();
        let home = test_home("pending-reuse");
        std::fs::create_dir_all(&home).unwrap();
        let home = std::fs::canonicalize(home).unwrap();
        let proc = home.join("proc");
        let process = proc.join("41");
        std::fs::create_dir_all(process.join("ns")).unwrap();
        std::fs::create_dir_all(process.join("root")).unwrap();
        symlink("mnt:[1041]", process.join("ns/mnt")).unwrap();
        let set_generation = |generation: u64| {
            let mut fields = vec!["0".to_string(); 20];
            fields[0] = "S".into();
            fields[19] = generation.to_string();
            std::fs::write(
                process.join("stat"),
                format!("41 (game) {}", fields.join(" ")),
            )
            .unwrap();
        };
        set_generation(1);
        let save = home.join("Games/Original/save.dat");
        let original = AppIdentity::new(AppId::desktop("original"), "Original");
        let foreign = AppIdentity::new(AppId::desktop("foreign"), "Foreign");
        for app in [&original, &foreign] {
            db.upsert_app(app).unwrap();
        }
        db.add_known_root(
            &original.app_id,
            "install",
            save.parent().unwrap().to_str().unwrap(),
        )
        .unwrap();
        let roots = LogicalRootMap::from_home(&home);
        let paths = AgentPaths::from_roots(home.join("agent-state"), home.join("agent-run"));
        let mut first = AttributionEngine::new(&db, roots.clone(), paths.clone());
        first.host_paths = HostPathResolver::with_proc_root(proc.clone());
        assert!(first.host_paths.process_token(41).is_some());
        first
            .ingest_fs(&noland_observer::fs_event(FsEventKind::Write, 41, &save))
            .unwrap();
        assert_eq!(first.unresolved_len(), 1);
        let pending = first.take_pending_state();
        drop(first);
        set_generation(2);
        db.insert_session(&AppSession::new(
            foreign.app_id.clone(),
            41,
            SessionSource::ExecutableDiscovery,
        ))
        .unwrap();
        let mut next = AttributionEngine::new(&db, roots, paths).with_pending_state(pending);
        next.host_paths = HostPathResolver::with_proc_root(proc);
        next.retry_unresolved().unwrap();
        assert_eq!(next.unresolved_len(), 0);
        assert!(db.associations_for_app(&foreign.app_id).unwrap().is_empty());
        assert!(db
            .list_dirty_apps()
            .unwrap()
            .iter()
            .any(|dirty| { dirty.app_id == original.app_id && dirty.requires_reconciliation }));
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn gap_invalidation_across_batches_has_file_count_independent_generation_barriers() {
        for files in [0, 1, 128] {
            let db = StateDb::open_in_memory().unwrap();
            let home = std::fs::canonicalize(std::env::temp_dir())
                .unwrap()
                .join(format!("noland-gap-batches-{}", Uuid::new_v4()))
                .join("home");
            let roots = [
                home.join("Games/GapFixture"),
                home.join(".config/GapFixture"),
            ];
            let app = AppIdentity::new(AppId::desktop("gap-fixture"), "Gap Fixture");
            db.upsert_app(&app).unwrap();
            for (kind, root) in ["install", "state"].into_iter().zip(&roots) {
                db.add_known_root(&app.app_id, kind, root.to_str().unwrap())
                    .unwrap();
            }
            let pid = i32::MAX - 1;
            db.insert_session(&AppSession::new(
                app.app_id.clone(),
                pid,
                SessionSource::ExecutableDiscovery,
            ))
            .unwrap();
            let states = (0..files)
                .map(|index| {
                    let relative = format!("Games/GapFixture/state-{index:04}.sav");
                    FileStateRecord {
                        app_id: app.app_id.clone(),
                        logical_root: "$HOME".into(),
                        canonical_path: Some(home.join(&relative).to_str().unwrap().into()),
                        relative_path: relative,
                        file_type: FileType::File,
                        size: 1,
                        mtime_ns: 1,
                        inode: None,
                        mount_id: None,
                        mode: Some(0o600),
                        content_hash: Some("fixture-hash".into()),
                        trust: FileStateTrust::Trusted,
                        last_seen_at: Utc::now(),
                        last_hashed_at: Some(Utc::now()),
                    }
                })
                .collect::<Vec<_>>();
            db.upsert_file_states(&states).unwrap();
            let hub = ObserverHub::new(Arc::new(Metrics::default()));
            for batch in 0..3 {
                if batch == 2 {
                    // A later capture may have re-established trust. A new
                    // batch's gap must invalidate it again.
                    db.upsert_file_states(&states).unwrap();
                }
                let before = db.capture_generation(&app.app_id).unwrap();
                for _ in 0..3 {
                    hub.report_filesystem_gap(pid);
                }
                let mut engine = AttributionEngine::new(
                    &db,
                    LogicalRootMap::from_home(&home),
                    AgentPaths::from_roots(home.join("agent-state"), home.join("agent-run")),
                );
                assert_eq!(process_hub_events(&mut engine, &hub).unwrap(), 3);
                // One app barrier and one per root, not one transaction/bump
                // per indexed file. Batch 1 has no remaining trusted states.
                assert_eq!(
                    db.capture_generation(&app.app_id).unwrap() - before,
                    1 + roots.len() as i64,
                    "files={files}, batch={batch}"
                );
                let indexed = db.list_file_states(&app.app_id, None).unwrap();
                assert_eq!(indexed.len(), files);
                assert!(indexed.iter().all(|state| {
                    state.trust == FileStateTrust::VerifyRequired
                        && state.content_hash.as_deref() == Some("fixture-hash")
                }));
                assert!(db
                    .list_dirty_apps()
                    .unwrap()
                    .iter()
                    .any(|dirty| { dirty.app_id == app.app_id && dirty.requires_reconciliation }));
                let dirty_roots = db.list_dirty_roots(Some(&app.app_id)).unwrap();
                assert_eq!(dirty_roots.len(), roots.len());
                for root in &roots {
                    assert!(dirty_roots.iter().any(|dirty| {
                        dirty.canonical_root == root.to_str().unwrap()
                            && dirty.requires_reconciliation
                            && dirty.mutation_count == batch + 1
                    }));
                }
            }
        }
    }

    #[test]
    fn steam_staging_events_open_one_transaction_without_indexing_staging_paths() {
        let db = StateDb::open_in_memory().unwrap();
        let home = test_home("staging");
        let final_root = home.join(".local/share/Steam/steamapps/common/Helldivers 2");
        let staging_root = home.join(".local/share/Steam/steamapps/downloading/553850");
        let staging_file = staging_root.join("data/incomplete.stream");
        let app_id = AppId::steam(553850);
        db.add_known_root(&app_id, "install", &final_root.to_string_lossy())
            .unwrap();
        let mut engine = AttributionEngine::new(
            &db,
            LogicalRootMap::from_home(&home),
            AgentPaths::from_roots(home.join("agent-state"), home.join("agent-run")),
        );

        for _ in 0..3 {
            assert!(engine
                .ingest_fs(&FilesystemEvent {
                    kind: FsEventKind::Write,
                    pid: 42,
                    path: staging_file.clone(),
                    dest_path: None,
                    at: Utc::now(),
                    sampled: false,
                })
                .unwrap()
                .is_none());
        }

        let installers = db.open_installers().unwrap();
        assert_eq!(installers.len(), 1);
        assert_eq!(installers[0].app_id, app_id);
        assert_eq!(installers[0].candidate_roots, vec![staging_root]);
        assert!(db
            .get_path_by_canonical(&staging_file.to_string_lossy())
            .unwrap()
            .is_none());
        assert_eq!(db.known_roots(Some(&app_id)).unwrap().len(), 1);
        assert!(db.get_app(&app_id).unwrap().is_none());
        assert!(db.list_dirty_roots(Some(&app_id)).unwrap().is_empty());
        assert!(db
            .list_dirty_apps()
            .unwrap()
            .iter()
            .any(|dirty| dirty.app_id == app_id && dirty.requires_reconciliation));
        assert_eq!(engine.unresolved_len(), 0);
    }

    #[test]
    fn rename_from_staging_to_final_content_indexes_the_destination() {
        let db = StateDb::open_in_memory().unwrap();
        let home = test_home("final-rename");
        let final_root = home.join(".local/share/Steam/steamapps/common/Example Game");
        let final_file = final_root.join("content.pak");
        let staging_file = home.join(".local/share/Steam/steamapps/downloading/4242/content.pak");
        std::fs::create_dir_all(&final_root).unwrap();
        std::fs::write(&final_file, b"complete").unwrap();

        let app = AppIdentity::new(AppId::steam(4242), "Example Game");
        db.upsert_app(&app).unwrap();
        db.add_known_root(&app.app_id, "install", &final_root.to_string_lossy())
            .unwrap();
        db.insert_session(&AppSession::new(
            app.app_id.clone(),
            42,
            SessionSource::Steam,
        ))
        .unwrap();
        let mut engine = AttributionEngine::new(
            &db,
            LogicalRootMap::from_home(&home),
            AgentPaths::from_roots(home.join("agent-state"), home.join("agent-run")),
        );

        let association = engine
            .ingest_fs(&FilesystemEvent {
                kind: FsEventKind::Rename,
                pid: 42,
                path: staging_file,
                dest_path: Some(final_file.clone()),
                at: Utc::now(),
                sampled: false,
            })
            .unwrap()
            .expect("final rename destination should be indexed");

        assert_eq!(association.app_id, app.app_id);
        assert_eq!(
            association.persistence_class,
            PersistenceClass::ReconstructableApp
        );
        assert!(db
            .get_path_by_canonical(&canonicalize_lossy(&final_file))
            .unwrap()
            .is_some());
        std::fs::remove_dir_all(home).ok();
    }

    #[test]
    fn generic_temporary_mutations_are_not_indexed_or_queued() {
        let db = StateDb::open_in_memory().unwrap();
        let home = test_home("temporary");
        let temporary = home.join(".config/game/settings.json.tmp");
        let mut engine = AttributionEngine::new(
            &db,
            LogicalRootMap::from_home(&home),
            AgentPaths::from_roots(home.join("agent-state"), home.join("agent-run")),
        );

        assert!(engine
            .ingest_fs(&FilesystemEvent {
                kind: FsEventKind::Write,
                pid: 404,
                path: temporary.clone(),
                dest_path: None,
                at: Utc::now(),
                sampled: false,
            })
            .unwrap()
            .is_none());
        assert_eq!(engine.unresolved_len(), 0);
        assert!(db
            .get_path_by_canonical(&temporary.to_string_lossy())
            .unwrap()
            .is_none());
    }

    #[test]
    fn uncertain_identity_does_not_turn_internal_or_purely_excluded_io_into_gaps() {
        for ebpf in [false, true] {
            let db = StateDb::open_in_memory().unwrap();
            let home = test_home("proof-exclusions");
            let paths = AgentPaths::from_roots(home.join("agent-state"), home.join("agent-run"));
            let app = AppIdentity::new(AppId::desktop("exclusion-owner"), "Exclusion Owner");
            db.upsert_app(&app).unwrap();
            let before = db.capture_generation(&app.app_id).unwrap();
            let excluded = [
                paths.state_root.join("state-probe"),
                paths.cache.join("cas/chunks/cache-probe"),
                paths.run_root.join("run-probe"),
                home.join(".config/game/settings.json.tmp"),
            ];
            let mut engine = AttributionEngine::new(&db, LogicalRootMap::from_home(&home), paths);
            engine.observe_loss(1);
            let mut ingest = |path: &Path| {
                if ebpf {
                    engine.ingest_ebpf_fs(&EbpfFilesystemFact {
                        kind: FsEventKind::Write,
                        tgid: i32::MAX - 10,
                        tid: i32::MAX - 10,
                        path: path.to_path_buf(),
                        at: Utc::now(),
                        ..EbpfFilesystemFact::default()
                    })
                } else {
                    engine.ingest_fs(&noland_observer::fs_event(
                        FsEventKind::Write,
                        i32::MAX - 10,
                        path,
                    ))
                }
            };
            for path in &excluded {
                assert!(ingest(path).unwrap().is_none());
            }
            assert!(db.list_dirty_apps().unwrap().is_empty());
            assert_eq!(db.capture_generation(&app.app_id).unwrap(), before);
            let save = home.join(".config/game/save.dat");
            assert!(ingest(&save).unwrap().is_none());
            assert_eq!(engine.unresolved_len(), 0);
            assert!(db.capture_generation(&app.app_id).unwrap() > before);
            assert!(db
                .list_dirty_apps()
                .unwrap()
                .iter()
                .any(|dirty| { dirty.app_id == app.app_id && dirty.requires_reconciliation }));
            assert!(db.associations_for_app(&app.app_id).unwrap().is_empty());
            assert!(db.known_roots(None).unwrap().is_empty());
        }
    }

    #[test]
    fn proof_required_idle_process_observations_do_not_dirty_healthy_apps() {
        let db = StateDb::open_in_memory().unwrap();
        let home = test_home("idle-process-proof");
        let paths = AgentPaths::from_roots(home.join("agent-state"), home.join("agent-run"));
        let apps = ["alpha", "beta"].map(|name| AppIdentity::new(AppId::desktop(name), name));
        for app in &apps {
            db.upsert_app(app).unwrap();
            db.upsert_file_state(&FileStateRecord {
                app_id: app.app_id.clone(),
                logical_root: "$HOME".into(),
                relative_path: format!(".config/{}/save.dat", app.display_name),
                canonical_path: None,
                file_type: FileType::File,
                size: 4,
                mtime_ns: 1,
                inode: None,
                mount_id: None,
                mode: None,
                content_hash: Some("retained-hash".into()),
                trust: FileStateTrust::Trusted,
                last_seen_at: Utc::now(),
                last_hashed_at: Some(Utc::now()),
            })
            .unwrap();
        }
        let before = apps
            .iter()
            .map(|app| db.capture_generation(&app.app_id).unwrap())
            .collect::<Vec<_>>();
        let internal = paths.state_root.join("bin/helper");
        let mut pending = PendingAttributionState::default();
        pending.require_generation_proofs();
        let mut engine = AttributionEngine::new(&db, LogicalRootMap::from_home(&home), paths)
            .with_pending_state(pending);
        let mut kernel = noland_observer::process_exec(i32::MAX - 1, 0, "/unused");
        kernel.executable = None;
        kernel.comm = Some("kernel-thread".into());
        assert!(engine
            .ingest_recovered_process(&kernel, None)
            .unwrap()
            .is_none());
        for executable in [Path::new("/usr/bin/true"), internal.as_path()] {
            let ignored = noland_observer::process_exec(i32::MAX - 2, 0, executable);
            assert!(engine
                .ingest_recovered_process(&ignored, None)
                .unwrap()
                .is_none());
        }
        let mut exit = kernel.clone();
        exit.pid = i32::MAX - 3;
        exit.kind = ProcessEventKind::Exit;
        assert!(engine.ingest_process(&exit).unwrap().is_none());
        assert!(engine
            .ingest_ebpf_process(&EbpfProcessFact {
                kind: ProcessEventKind::Exit,
                tgid: i32::MAX - 4,
                at: Utc::now(),
                ..EbpfProcessFact::default()
            })
            .unwrap()
            .is_none());
        assert_eq!(engine.unresolved_len(), 0);
        assert!(db.list_dirty_apps().unwrap().is_empty());
        for (app, before) in apps.iter().zip(before) {
            assert_eq!(db.capture_generation(&app.app_id).unwrap(), before);
            assert_eq!(
                db.list_file_states(&app.app_id, None).unwrap()[0].trust,
                FileStateTrust::Trusted
            );
            assert!(db.associations_for_app(&app.app_id).unwrap().is_empty());
        }
        // Refusing an unproved tracked Exit must not end a replacement session.
        let session = AppSession::new(
            apps[0].app_id.clone(),
            exit.pid,
            SessionSource::ExecutableDiscovery,
        );
        db.insert_session(&session).unwrap();
        assert!(engine.ingest_process(&exit).unwrap().is_none());
        assert_eq!(
            db.session_for_pid(exit.pid).unwrap().unwrap().session_id,
            session.session_id
        );
        assert!(db.list_dirty_apps().unwrap().is_empty());
    }

    #[test]
    fn write_is_owned_read_is_not() {
        let db = StateDb::open_in_memory().unwrap();
        let home = test_home("attribution");
        std::fs::create_dir_all(home.join(".local/share/example-game")).unwrap();
        let save = home.join(".local/share/example-game/save.db");
        std::fs::write(&save, b"hello").unwrap();
        let lib = PathBuf::from("/usr/lib/libc.so.6");
        let roots = LogicalRootMap::from_home(&home);
        let paths = AgentPaths::from_roots(home.join("state"), home.join("run"));
        let app = AppIdentity::new(AppId::desktop("example-game"), "Example Game");
        db.upsert_app(&app).unwrap();
        let session = AppSession::new(app.app_id.clone(), 42, SessionSource::DesktopEntry);
        db.insert_session(&session).unwrap();
        let mut engine = AttributionEngine::new(&db, roots, paths);
        let write = FilesystemEvent {
            kind: FsEventKind::Write,
            pid: 42,
            path: save.clone(),
            dest_path: None,
            at: Utc::now(),
            sampled: false,
        };
        let assoc = engine.ingest_fs(&write).unwrap().unwrap();
        assert!(assoc.confidence >= CONF_DIRECT_OUTSIDE_ROOT);
        assert_ne!(assoc.persistence_class, PersistenceClass::Ephemeral);
        let read = FilesystemEvent {
            kind: FsEventKind::Read,
            pid: 42,
            path: lib,
            dest_path: None,
            at: Utc::now(),
            sampled: false,
        };
        assert!(engine.ingest_fs(&read).unwrap().is_none());
        std::fs::remove_dir_all(home).ok();
        let _ = Metrics::default();
        let _ = Arc::new(());
    }

    #[test]
    fn base_system_tracking_requires_a_known_root_but_noland_never_allows_one() {
        let db = StateDb::open_in_memory().unwrap();
        let app = AppIdentity::new(AppId::desktop("example-game"), "Example Game");
        db.upsert_app(&app).unwrap();
        db.add_known_root(&app.app_id, "install", "/usr/local/share/example-game")
            .unwrap();
        db.add_known_root(&app.app_id, "install", "/opt/noland/example-game")
            .unwrap();
        db.insert_session(&AppSession::new(
            app.app_id.clone(),
            42,
            SessionSource::DesktopEntry,
        ))
        .unwrap();
        let home = PathBuf::from("/home/gamer");
        let mut engine = AttributionEngine::new(
            &db,
            LogicalRootMap::from_home(&home),
            AgentPaths::from_roots(
                PathBuf::from("/var/lib/noland/state"),
                PathBuf::from("/run/noland"),
            ),
        );

        for path in ["/usr/lib/libc.so.6", "/etc/example-game/settings.toml"] {
            assert!(engine
                .ingest_fs(&FilesystemEvent {
                    kind: FsEventKind::Write,
                    pid: 42,
                    path: PathBuf::from(path),
                    dest_path: None,
                    at: Utc::now(),
                    sampled: false,
                })
                .unwrap()
                .is_none());
        }

        let known = engine
            .ingest_fs(&FilesystemEvent {
                kind: FsEventKind::Write,
                pid: 42,
                path: PathBuf::from("/usr/local/share/example-game/content.pak"),
                dest_path: None,
                at: Utc::now(),
                sampled: false,
            })
            .unwrap()
            .expect("an explicit app root may override the base-system filter");
        assert!(known
            .evidence
            .iter()
            .any(|evidence| evidence.kind == EvidenceKind::KnownAppRoot));

        assert!(engine
            .ingest_fs(&FilesystemEvent {
                kind: FsEventKind::Write,
                pid: 42,
                path: PathBuf::from("/opt/noland/example-game/content.pak"),
                dest_path: None,
                at: Utc::now(),
                sampled: false,
            })
            .unwrap()
            .is_none());
    }

    #[test]
    fn registered_install_root_identifies_the_game_process() {
        let db = StateDb::open_in_memory().unwrap();
        let home = test_home("root-process");
        let install_root = home.join("steamapps/common/Root Game");
        let executable = install_root.join("root-game");
        std::fs::create_dir_all(&install_root).unwrap();
        std::fs::write(&executable, b"game").unwrap();

        let game = AppIdentity {
            steam_app_id: Some(4242),
            launcher: Some(LauncherKind::Steam),
            identity_confidence: 1.0,
            ..AppIdentity::new(AppId::steam(4242), "Root Game")
        };
        db.upsert_app(&game).unwrap();
        db.add_known_root(&game.app_id, "install", &install_root.to_string_lossy())
            .unwrap();

        let roots = LogicalRootMap::from_home(&home);
        let paths = AgentPaths::from_roots(home.join("agent-state"), home.join("agent-run"));
        let mut engine = AttributionEngine::new(&db, roots, paths);
        let session = engine
            .ingest_process(&ProcessEvent {
                kind: ProcessEventKind::Exec,
                pid: 77,
                ppid: 1,
                uid: 1000,
                gid: 1000,
                cgroup: None,
                executable: Some(executable),
                argv_hash: None,
                comm: Some("root-game".into()),
                at: Utc::now(),
            })
            .unwrap()
            .unwrap();

        assert_eq!(session.app_id, game.app_id);
        assert_eq!(session.source, SessionSource::Steam);
        std::fs::remove_dir_all(home).ok();
    }

    #[test]
    fn steam_writer_mutations_use_the_registered_game_root_owner() {
        let db = StateDb::open_in_memory().unwrap();
        let home = test_home("steam-writer");
        let install_root = home.join("steamapps/common/Owned Game");
        let game_file = install_root.join("content.pak");
        std::fs::create_dir_all(&install_root).unwrap();
        std::fs::write(&game_file, b"content").unwrap();

        let game = AppIdentity {
            steam_app_id: Some(5150),
            launcher: Some(LauncherKind::Steam),
            identity_confidence: 1.0,
            ..AppIdentity::new(AppId::steam(5150), "Owned Game")
        };
        let steam_client = AppIdentity {
            launcher: Some(LauncherKind::Steam),
            ..AppIdentity::new(AppId::desktop("steam-client"), "Steam")
        };
        db.upsert_app(&game).unwrap();
        db.upsert_app(&steam_client).unwrap();
        db.add_known_root(&game.app_id, "install", &install_root.to_string_lossy())
            .unwrap();
        db.insert_session(&AppSession::new(
            steam_client.app_id.clone(),
            88,
            SessionSource::Steam,
        ))
        .unwrap();

        let roots = LogicalRootMap::from_home(&home);
        let paths = AgentPaths::from_roots(home.join("agent-state"), home.join("agent-run"));
        let mut engine = AttributionEngine::new(&db, roots, paths);
        let write = engine
            .ingest_fs(&FilesystemEvent {
                kind: FsEventKind::Write,
                pid: 88,
                path: game_file.clone(),
                dest_path: None,
                at: Utc::now(),
                sampled: false,
            })
            .unwrap()
            .unwrap();

        assert_eq!(write.app_id, game.app_id);
        assert!(write
            .evidence
            .iter()
            .any(|evidence| evidence.kind == EvidenceKind::KnownAppRoot));
        assert_eq!(
            write.persistence_class,
            PersistenceClass::ReconstructableApp
        );

        let read = engine
            .ingest_fs(&FilesystemEvent {
                kind: FsEventKind::Read,
                pid: 88,
                path: game_file,
                dest_path: None,
                at: Utc::now(),
                sampled: false,
            })
            .unwrap()
            .unwrap();
        assert_eq!(read.app_id, steam_client.app_id);
        std::fs::remove_dir_all(home).ok();
    }

    #[test]
    fn ebpf_attribution_prefers_cgroup_then_falls_back_to_session_pid() {
        let db = StateDb::open_in_memory().unwrap();
        let home = test_home("cgroup");
        std::fs::create_dir_all(home.join("state")).unwrap();
        let cgroup_path = home.join("state/cgroup.dat");
        let fallback_path = home.join("state/fallback.dat");
        std::fs::write(&cgroup_path, b"cgroup").unwrap();
        std::fs::write(&fallback_path, b"fallback").unwrap();

        let app_a = AppIdentity::new(AppId::desktop("app-a"), "App A");
        let app_b = AppIdentity::new(AppId::desktop("app-b"), "App B");
        db.upsert_app(&app_a).unwrap();
        db.upsert_app(&app_b).unwrap();
        let session_a = AppSession::new(app_a.app_id.clone(), 101, SessionSource::DesktopEntry);
        let session_b = AppSession::new(app_b.app_id.clone(), 202, SessionSource::DesktopEntry);
        db.insert_session(&session_a).unwrap();
        db.insert_session(&session_b).unwrap();

        let roots = LogicalRootMap::from_home(&home);
        let paths = AgentPaths::from_roots(home.join("agent-state"), home.join("agent-run"));
        let mut engine = AttributionEngine::new(&db, roots, paths);
        engine
            .ingest_ebpf_process(&EbpfProcessFact {
                kind: ProcessEventKind::Exec,
                tgid: 202,
                tid: 202,
                cgroup_id: 77,
                cgroup: Some("/noland/apps/app-b/session".into()),
                source: ObservationSource::Ebpf,
                ..EbpfProcessFact::default()
            })
            .unwrap();

        let cgroup_assoc = engine
            .ingest_ebpf_fs(&EbpfFilesystemFact {
                kind: FsEventKind::Write,
                tgid: 101,
                tid: 101,
                cgroup_id: 77,
                path: cgroup_path,
                inode: Some(123),
                device: Some(45),
                source: ObservationSource::Ebpf,
                ..EbpfFilesystemFact::default()
            })
            .unwrap()
            .unwrap();
        assert_eq!(cgroup_assoc.app_id, app_b.app_id);

        let fallback_assoc = engine
            .ingest_ebpf_fs(&EbpfFilesystemFact {
                kind: FsEventKind::Write,
                tgid: 101,
                tid: 101,
                cgroup_id: 999,
                path: fallback_path,
                source: ObservationSource::Ebpf,
                ..EbpfFilesystemFact::default()
            })
            .unwrap()
            .unwrap();
        assert_eq!(fallback_assoc.app_id, app_a.app_id);
        std::fs::remove_dir_all(home).ok();
    }

    #[test]
    fn known_app_exec_splits_from_shared_desktop_session() {
        let db = StateDb::open_in_memory().unwrap();
        let home = test_home("shared-cgroup");
        std::fs::create_dir_all(home.join("state")).unwrap();
        let iso = home.join("state/vice-city.iso");
        let desktop_file = home.join("state/desktop-state");
        let unknown_file = home.join("state/unknown-desktop-state");
        std::fs::write(&iso, b"game").unwrap();
        std::fs::write(&desktop_file, b"desktop").unwrap();
        std::fs::write(&unknown_file, b"unknown").unwrap();

        let desktop = AppIdentity::new(AppId::desktop("desktop-shell"), "Desktop Shell");
        let mut pcsx2 = AppIdentity::new(AppId::desktop("pcsx2"), "PCSX2");
        let pcsx2_exe = home.join("PCSX2.AppImage");
        std::fs::write(&pcsx2_exe, b"appimage").unwrap();
        pcsx2.canonical_executable = Some(pcsx2_exe.clone());
        db.upsert_app(&desktop).unwrap();
        db.upsert_app(&pcsx2).unwrap();
        let desktop_session = AppSession::new(
            desktop.app_id.clone(),
            10,
            SessionSource::ExecutableDiscovery,
        );
        db.insert_session(&desktop_session).unwrap();

        let roots = LogicalRootMap::from_home(&home);
        let paths = AgentPaths::from_roots(home.join("agent-state"), home.join("agent-run"));
        let mut engine = AttributionEngine::new(&db, roots, paths);
        let shared_cgroup = "/system.slice/noland-desktop.service";

        engine
            .ingest_ebpf_process(&EbpfProcessFact {
                kind: ProcessEventKind::Fork,
                tgid: 20,
                tid: 20,
                ppid: 10,
                cgroup_id: 77,
                cgroup: Some(shared_cgroup.into()),
                source: ObservationSource::Ebpf,
                ..EbpfProcessFact::default()
            })
            .unwrap();
        let pcsx2_session = engine
            .ingest_ebpf_process(&EbpfProcessFact {
                kind: ProcessEventKind::Exec,
                tgid: 20,
                tid: 20,
                ppid: 10,
                cgroup_id: 77,
                cgroup: Some(shared_cgroup.into()),
                executable: Some(pcsx2_exe),
                comm: Some("PCSX2".into()),
                source: ObservationSource::Ebpf,
                ..EbpfProcessFact::default()
            })
            .unwrap()
            .unwrap();
        assert_eq!(pcsx2_session.app_id, pcsx2.app_id);
        assert_eq!(
            db.session_for_pid(20).unwrap().unwrap().app_id,
            pcsx2.app_id
        );
        let executable_record = db
            .get_path_by_canonical(&home.join("PCSX2.AppImage").to_string_lossy())
            .unwrap()
            .expect("executed AppImage should be a member of its application group");
        assert!(db
            .associations_for_path(executable_record.path_id)
            .unwrap()
            .iter()
            .any(|association| association.app_id == pcsx2.app_id
                && association
                    .evidence
                    .iter()
                    .any(|evidence| evidence.kind == EvidenceKind::ReadOnlyDependency)));

        let game_assoc = engine
            .ingest_ebpf_fs(&EbpfFilesystemFact {
                kind: FsEventKind::Read,
                tgid: 20,
                tid: 20,
                ppid: 10,
                cgroup_id: 77,
                path: iso,
                source: ObservationSource::Ebpf,
                ..EbpfFilesystemFact::default()
            })
            .unwrap()
            .unwrap();
        assert_eq!(game_assoc.app_id, pcsx2.app_id);

        let desktop_assoc = engine
            .ingest_ebpf_fs(&EbpfFilesystemFact {
                kind: FsEventKind::Write,
                tgid: 10,
                tid: 10,
                cgroup_id: 77,
                path: desktop_file,
                source: ObservationSource::Ebpf,
                ..EbpfFilesystemFact::default()
            })
            .unwrap()
            .unwrap();
        assert_eq!(desktop_assoc.app_id, desktop.app_id);

        let unknown_assoc = engine
            .ingest_ebpf_fs(&EbpfFilesystemFact {
                kind: FsEventKind::Write,
                tgid: 30,
                tid: 30,
                cgroup_id: 77,
                path: unknown_file,
                source: ObservationSource::Ebpf,
                ..EbpfFilesystemFact::default()
            })
            .unwrap();
        assert!(
            unknown_assoc.is_none(),
            "a shared desktop cgroup must not supply application identity"
        );
        assert!(db.session_for_pid(30).unwrap().is_none());
        std::fs::remove_dir_all(home).ok();
    }

    #[test]
    fn unresolved_fs_fact_retries_after_its_process_fact() {
        let db = StateDb::open_in_memory().unwrap();
        let home = test_home("queued");
        std::fs::create_dir_all(home.join("state")).unwrap();
        let save = home.join("state/queued-save.dat");
        std::fs::write(&save, b"queued").unwrap();
        let roots = LogicalRootMap::from_home(&home);
        let paths = AgentPaths::from_roots(home.join("agent-state"), home.join("agent-run"));
        let mut engine = AttributionEngine::new(&db, roots, paths);

        assert!(engine
            .ingest_ebpf_fs(&EbpfFilesystemFact {
                kind: FsEventKind::Write,
                tgid: 404,
                tid: 405,
                cgroup_id: 88,
                path: save.clone(),
                source: ObservationSource::Ebpf,
                ..EbpfFilesystemFact::default()
            })
            .unwrap()
            .is_none());
        assert_eq!(engine.unresolved_len(), 1);

        let session = engine
            .ingest_ebpf_process(&EbpfProcessFact {
                kind: ProcessEventKind::Exec,
                tgid: 404,
                tid: 404,
                ppid: 1,
                cgroup_id: 88,
                executable: Some(PathBuf::from("/opt/queued-app")),
                comm: Some("queued-app".into()),
                source: ObservationSource::Ebpf,
                ..EbpfProcessFact::default()
            })
            .unwrap()
            .unwrap();
        assert_eq!(engine.unresolved_len(), 0);
        let path_id = db.upsert_path(&canonicalize_lossy(&save)).unwrap();
        assert!(db
            .associations_for_path(path_id)
            .unwrap()
            .iter()
            .any(|association| association.app_id == session.app_id));
        std::fs::remove_dir_all(home).ok();
    }

    #[test]
    fn rename_attributes_the_second_path() {
        let db = StateDb::open_in_memory().unwrap();
        let home = test_home("rename");
        std::fs::create_dir_all(home.join("state")).unwrap();
        let old_path = home.join("state/old-name");
        let second_path = home.join("state/new-name");

        let app = AppIdentity::new(AppId::desktop("rename-app"), "Rename App");
        db.upsert_app(&app).unwrap();
        let session = AppSession::new(app.app_id.clone(), 303, SessionSource::DesktopEntry);
        db.insert_session(&session).unwrap();
        let roots = LogicalRootMap::from_home(&home);
        let paths = AgentPaths::from_roots(home.join("agent-state"), home.join("agent-run"));
        let mut engine = AttributionEngine::new(&db, roots, paths);

        let assoc = engine
            .ingest_ebpf_fs(&EbpfFilesystemFact {
                kind: FsEventKind::Rename,
                tgid: 303,
                tid: 303,
                path: old_path,
                second_path: Some(second_path.clone()),
                source: ObservationSource::Ebpf,
                ..EbpfFilesystemFact::default()
            })
            .unwrap()
            .unwrap();
        let expected_path_id = db.upsert_path(&canonicalize_lossy(&second_path)).unwrap();
        assert_eq!(assoc.path_id, expected_path_id);
        std::fs::remove_dir_all(home).ok();
    }
}
