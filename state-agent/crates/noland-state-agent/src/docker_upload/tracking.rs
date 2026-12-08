//! Docker observations feed the same mutation journal and generation fence as KVM.
//! Watch continuity and ctime are process-local: an agent restart needs a new baseline.
use super::*;
use std::ffi::CString;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::MetadataExt;
use std::sync::{Arc, Weak};

const MAX_AUDIT_BYTES: u64 = 16 * 1024 * 1024;
const MUTATION_LIMIT: usize = 10_000;
const DIR_EVENTS: u32 = libc::IN_CREATE
    | libc::IN_DELETE
    | libc::IN_MOVED_FROM
    | libc::IN_MOVED_TO
    | libc::IN_ATTRIB
    | libc::IN_MODIFY
    | libc::IN_CLOSE_WRITE
    | libc::IN_DELETE_SELF
    | libc::IN_MOVE_SELF;

#[derive(Default)]
pub(crate) struct Tracking(parking_lot::Mutex<BTreeMap<AppId, Watch>>);

#[derive(Clone)]
struct Baseline {
    bundle: Uuid,
    audit: AuditPosition,
    closed_locks: u64,
    ctimes: Arc<BTreeMap<PathBuf, (i64, i64)>>,
}

struct Watch {
    fd: OwnedFd,
    dirs: BTreeMap<i32, PathBuf>,
    lock_watch: i32,
    roots: Vec<UploadRoot>,
    path_exclusions: BTreeSet<String>,
    registration: Uuid,
    audit_path: PathBuf,
    baseline: Option<Baseline>,
    pending: BTreeMap<PathBuf, AppMutationKind>,
    closed_locks: u64,
    changes: u64,
    lost: bool,
    covered: bool,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct AuditPosition {
    file: Option<(u64, u64)>,
    offset: u64,
}

fn app_lock(agent: &StateAgent, registration: Uuid) -> Option<PathBuf> {
    let home = &agent.config.home;
    let state = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .unwrap_or_else(|| home.join(".local/state"));
    let lock = state
        .join("noland-runtime")
        .join(format!("app-{registration}.lock"));
    lock.starts_with(home).then_some(lock)
}

fn open_lock(path: &Path) -> Option<File> {
    let lock = filesystem::open_absolute(path).ok()?;
    let metadata = lock.metadata().ok()?;
    if !metadata.is_file()
        || metadata.nlink() != 1
        || metadata.uid() != unsafe { libc::geteuid() }
        || unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0
    {
        return None;
    }
    Some(lock)
}

impl Watch {
    fn new(
        agent: &StateAgent,
        scope: &Scope,
        registration: Uuid,
        lock: &File,
        audit_path: PathBuf,
    ) -> Result<Self> {
        let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        // Include OPEN to keep successive launch-close events from coalescing.
        let lock_watch = add_watch(
            &fd,
            lock,
            libc::IN_OPEN | libc::IN_CLOSE_WRITE | libc::IN_DELETE_SELF | libc::IN_MOVE_SELF,
        )?;
        let mut watch = Self {
            fd,
            dirs: BTreeMap::new(),
            lock_watch,
            roots: scope.roots.clone(),
            path_exclusions: scope.path_exclusions.clone(),
            registration,
            audit_path,
            baseline: None,
            pending: BTreeMap::new(),
            closed_locks: 0,
            changes: 0,
            lost: false,
            covered: false,
        };
        for root in &scope.roots {
            if !scope.include(agent, &root.path, true) {
                continue;
            }
            if !filesystem::open_absolute(&root.path)?.metadata()?.is_dir() {
                let parent = root
                    .path
                    .parent()
                    .ok_or_else(|| StateError::Invalid("Missing upload root parent".into()))?;
                watch.add_directory(parent, &filesystem::open_absolute(parent)?)?;
            }
        }
        Ok(watch)
    }

    fn add_directory(&mut self, path: &Path, dir: &File) -> Result<()> {
        if self.dirs.len() >= 100_000 {
            return Err(StateError::Invalid(
                "Docker observer watch limit exceeded".into(),
            ));
        }
        let wd = add_watch(&self.fd, dir, DIR_EVENTS | libc::IN_ONLYDIR)?;
        self.dirs.insert(wd, path.to_path_buf());
        Ok(())
    }

    fn drain(&mut self, agent: &StateAgent) -> std::io::Result<()> {
        let mut bytes = [0u8; 32768];
        loop {
            let len =
                unsafe { libc::read(self.fd.as_raw_fd(), bytes.as_mut_ptr().cast(), bytes.len()) };
            if len < 0 {
                let error = std::io::Error::last_os_error();
                return if error.kind() == std::io::ErrorKind::WouldBlock {
                    Ok(())
                } else {
                    Err(error)
                };
            }
            if len == 0 {
                return Ok(());
            }
            let mut offset = 0;
            while offset < len as usize {
                let event = unsafe {
                    bytes
                        .as_ptr()
                        .add(offset)
                        .cast::<libc::inotify_event>()
                        .read_unaligned()
                };
                let start = offset + std::mem::size_of::<libc::inotify_event>();
                offset = start + event.len as usize;
                let name = bytes[start..offset]
                    .split(|byte| *byte == 0)
                    .next()
                    .unwrap_or(&[]);
                self.event(agent, event.wd, event.mask, name);
            }
        }
    }

    fn event(&mut self, agent: &StateAgent, wd: i32, mask: u32, name: &[u8]) {
        if mask
            & (libc::IN_Q_OVERFLOW
                | libc::IN_IGNORED
                | libc::IN_UNMOUNT
                | libc::IN_MOVE_SELF
                | libc::IN_DELETE_SELF)
            != 0
        {
            self.lost = true;
            return;
        }
        if wd == self.lock_watch {
            if mask & libc::IN_CLOSE_WRITE != 0 {
                self.closed_locks += 1;
            }
            return;
        }
        let Some(directory) = self.dirs.get(&wd) else {
            self.lost = true;
            return;
        };
        let path = directory.join(std::ffi::OsStr::from_bytes(name));
        if !self.roots.iter().any(|root| path.starts_with(&root.path))
            || self.path_excluded(agent, &path)
        {
            return;
        }
        self.changes += 1;
        if mask & libc::IN_ISDIR != 0
            && mask & (libc::IN_CREATE | libc::IN_MOVED_TO | libc::IN_MOVED_FROM | libc::IN_DELETE)
                != 0
        {
            // New/moved subtrees have a watch-installation gap. Rebuild before
            // trusting any old state; the next scan installs their watches.
            self.lost = true;
        } else if self.pending.len() < MUTATION_LIMIT || self.pending.contains_key(&path) {
            let kind = if mask & (libc::IN_DELETE | libc::IN_MOVED_FROM) != 0 {
                AppMutationKind::Delete
            } else if mask & (libc::IN_CREATE | libc::IN_MOVED_TO) != 0 {
                AppMutationKind::Create
            } else {
                AppMutationKind::Modify
            };
            self.pending.insert(path, kind);
        } else {
            self.lost = true;
        }
    }

    fn path_excluded(&self, agent: &StateAgent, path: &Path) -> bool {
        let session = agent
            .config
            .docker_session
            .as_ref()
            .expect("Docker tracking");
        excluded(agent, session, path)
            || (!self.path_exclusions.is_empty()
                && path
                    .ancestors()
                    .take_while(|ancestor| ancestor.starts_with(&agent.config.home))
                    .any(|ancestor| {
                        self.path_exclusions
                            .contains(ancestor.to_string_lossy().as_ref())
                    }))
    }

    fn flush(&mut self, agent: &StateAgent, app_id: &AppId) -> Result<()> {
        let mut invalid_path = false;
        let mutations = self
            .pending
            .iter()
            .filter_map(|(path, kind)| match path.to_str() {
                Some(path) => Some(AppMutationRecord::new(app_id.clone(), path, *kind)),
                None => {
                    invalid_path = true;
                    None
                }
            })
            .collect::<Vec<_>>();
        self.lost |= invalid_path;
        agent.db.record_docker_mutations(app_id, &mutations)?;
        self.pending.clear();
        Ok(())
    }
}

fn add_watch(fd: &OwnedFd, object: &File, events: u32) -> Result<i32> {
    let path = CString::new(format!("/proc/self/fd/{}", object.as_raw_fd())).expect("fd path");
    let wd = unsafe { libc::inotify_add_watch(fd.as_raw_fd(), path.as_ptr(), events) };
    if wd < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(wd)
}

fn audit_file(path: &Path) -> Result<Option<(File, AuditPosition)>> {
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
        Ok(_) => {}
    }
    let file = filesystem::open_absolute(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.nlink() != 1 || metadata.uid() != unsafe { libc::geteuid() }
    {
        return Err(StateError::UnsafePath("Invalid PRoot write journal".into()));
    }
    Ok(Some((
        file,
        AuditPosition {
            file: Some((metadata.dev(), metadata.ino())),
            offset: metadata.len(),
        },
    )))
}

fn audit_delta(
    path: &Path,
    previous: AuditPosition,
) -> Result<(AuditPosition, u64, BTreeSet<PathBuf>)> {
    let Some((mut file, current)) = audit_file(path)? else {
        if previous.file.is_none() {
            return Ok((previous, 0, BTreeSet::new()));
        }
        return Err(StateError::Invalid(
            "PRoot write journal disappeared".into(),
        ));
    };
    let invalid = || StateError::Invalid("PRoot write journal has incomplete coverage".into());
    if previous.file.is_some() && previous.file != current.file {
        return Err(invalid());
    }
    let length = current
        .offset
        .checked_sub(previous.offset)
        .filter(|length| *length <= MAX_AUDIT_BYTES)
        .ok_or_else(invalid)?;
    file.seek(SeekFrom::Start(previous.offset))?;
    let mut bytes = vec![0; length as usize];
    file.read_exact(&mut bytes)?;
    if bytes.is_empty() {
        return Ok((current, 0, BTreeSet::new()));
    }
    let records = bytes.strip_suffix(&[0]).ok_or_else(invalid)?;
    let mut paths = BTreeSet::new();
    let mut sessions = 0;
    let mut started = false;
    for record in records.split(|byte| *byte == 0) {
        match record {
            b"S" if !started => started = true,
            b"E" if started => {
                started = false;
                sessions += 1;
            }
            [b'W', path @ ..] if started => {
                let path = PathBuf::from(std::ffi::OsString::from_vec(path.to_vec()));
                if !path.is_absolute()
                    || path
                        .components()
                        .any(|part| matches!(part, Component::ParentDir))
                {
                    return Err(invalid());
                }
                paths.insert(path);
                if paths.len() >= MUTATION_LIMIT {
                    return Err(invalid());
                }
            }
            _ => return Err(invalid()),
        }
    }
    if started {
        return Err(invalid());
    }
    Ok((current, sessions, paths))
}

pub(super) struct Capture {
    app_id: AppId,
    registration: Uuid,
    launch_lock: Option<File>,
    before: Option<Baseline>,
    now: AuditPosition,
    closed_locks: u64,
    changes: u64,
    generation: i64,
    mutations: Vec<AppMutationRecord>,
    dirty: BTreeSet<PathBuf>,
    states: BTreeMap<(String, String), FileStateRecord>,
    required: BTreeSet<PathBuf>,
    install_watches: bool,
}

impl Capture {
    pub(super) fn watch_directory(&self, agent: &StateAgent, path: &Path, dir: &File) {
        if !self.install_watches {
            return;
        }
        if let Some(watch) = agent.docker_tracking.0.lock().get_mut(&self.app_id) {
            if !watch.lost && watch.add_directory(path, dir).is_err() {
                watch.lost = true;
            }
        }
    }

    pub(super) fn finish_watch_installation(&self, agent: &StateAgent) {
        if self.install_watches {
            if let Some(watch) = agent.docker_tracking.0.lock().get_mut(&self.app_id) {
                if watch.drain(agent).is_err() {
                    watch.lost = true;
                }
                watch.covered = !watch.lost;
            }
        }
    }

    pub(super) fn reusable_hash(
        &self,
        path: &Path,
        logical: &LogicalPath,
        meta: &fs::Metadata,
    ) -> Option<&str> {
        let baseline = self.before.as_ref()?;
        if self.dirty.contains(path)
            || self.required.iter().any(|root| path.starts_with(root))
            || logical.relative_path.split('/').any(|part| {
                matches!(
                    part.to_ascii_lowercase().as_str(),
                    "save" | "saves" | "saved" | "savegames" | "config" | ".config"
                ) || part.ends_with(".sav")
            })
            || baseline.ctimes.get(path) != Some(&(meta.ctime(), meta.ctime_nsec()))
        {
            return None;
        }
        let indexed = self.states.get(&(
            logical.logical_root.as_token(),
            logical.relative_path.clone(),
        ))?;
        indexed
            .fast_identity_matches(
                meta.len(),
                metadata_mtime_ns(meta)?,
                Some(meta.ino()),
                Some(meta.dev()),
            )
            .then_some(indexed.content_hash.as_deref())
            .flatten()
    }

    pub(super) fn reused(&self) -> bool {
        self.before.is_some()
    }
    pub(super) fn disable_reuse(&mut self) {
        self.before = None;
    }
    pub(super) fn baseline_bundle(&self) -> Option<Uuid> {
        self.before.as_ref().map(|before| before.bundle)
    }
    pub(super) fn release_launch_lock(&mut self) {
        self.launch_lock.take();
    }
    pub(super) fn identity(&self, meta: &fs::Metadata) -> Option<(u64, u64)> {
        Some((meta.ino(), meta.dev()))
    }
    pub(super) fn mutations(&self) -> (i64, &[AppMutationRecord]) {
        (self.generation, &self.mutations)
    }
}

pub(super) fn prepare(agent: &StateAgent, id: &AppId, scope: &Scope) -> Result<Option<Capture>> {
    let Some(runtime) = &scope.legacy_runtime else {
        return Ok(None);
    };
    let registration = runtime.registration_id;
    let mut watches = agent.docker_tracking.0.lock();
    let Some(lock_path) = app_lock(agent, registration) else {
        watches.remove(id);
        return Ok(None);
    };
    let Some(lock) = open_lock(&lock_path) else {
        // A backup taken while the game is open must not seed a trusted baseline.
        watches.remove(id);
        return Ok(None);
    };
    if watches.get(id).is_some_and(|watch| {
        !watch.covered
            || watch.roots != scope.roots
            || watch.path_exclusions != scope.path_exclusions
            || watch.registration != registration
            || watch.lost
    }) {
        watches.remove(id);
    }
    if !watches.contains_key(id) {
        let audit = lock_path.with_extension("writes");
        match Watch::new(agent, scope, registration, &lock, audit) {
            Ok(watch) => {
                watches.insert(id.clone(), watch);
            }
            Err(error) => {
                tracing::debug!(app_id=%id, %error, "Docker tracking unavailable; using a full scan");
                return Ok(None);
            }
        }
    }
    let watch = watches.get_mut(id).expect("registered watch");
    if watch.drain(agent).is_err() || watch.lost {
        watches.remove(id);
        agent.db.mark_dirty(id, None, true)?;
        return Ok(None);
    }
    let mut before = watch.baseline.clone();
    if let Some(baseline) = &before {
        match audit_delta(&watch.audit_path, baseline.audit) {
            Ok((_, sessions, paths))
                if watch.closed_locks.checked_sub(baseline.closed_locks) == Some(sessions) =>
            {
                for path in paths {
                    if watch.roots.iter().any(|root| path.starts_with(&root.path))
                        && !watch.path_excluded(agent, &path)
                    {
                        watch.pending.insert(path, AppMutationKind::Modify);
                    }
                }
            }
            _ => {
                before = None;
                agent.db.mark_dirty(id, None, true)?;
            }
        }
    }
    let now = match audit_file(&watch.audit_path) {
        Ok(file) => file.map(|(_, position)| position).unwrap_or_default(),
        Err(_) => {
            watches.remove(id);
            return Ok(None);
        }
    };
    watch.flush(agent, id)?;
    if watch.lost {
        before = None;
        agent.db.mark_dirty(id, None, true)?;
    }
    let (mutations, overflow) = agent.db.pending_app_mutation_batch(id, MUTATION_LIMIT)?;
    if overflow {
        before = None;
    }
    let dirty = mutations
        .iter()
        .flat_map(|mutation| {
            std::iter::once(PathBuf::from(&mutation.path))
                .chain(mutation.previous_path.as_ref().map(PathBuf::from))
        })
        .collect();
    let states = if before.is_some() {
        agent
            .db
            .list_file_states(id, None)?
            .into_iter()
            .map(|state| {
                (
                    (state.logical_root.clone(), state.relative_path.clone()),
                    state,
                )
            })
            .collect()
    } else {
        BTreeMap::new()
    };
    let required = scope
        .roots
        .iter()
        .filter(|root| !root.install)
        .map(|root| root.path.clone())
        .chain(runtime.required_for_validation().cloned())
        .collect();
    Ok(Some(Capture {
        app_id: id.clone(),
        registration,
        launch_lock: Some(lock),
        before,
        now,
        closed_locks: watch.closed_locks,
        changes: watch.changes,
        generation: agent.db.capture_generation(id)?,
        mutations,
        dirty,
        states,
        required,
        install_watches: !watch.covered,
    }))
}

pub(super) fn verify_capture(
    agent: &StateAgent,
    capture: &Capture,
    snapshot: &Snapshot,
) -> Result<bool> {
    if !snapshot
        .files
        .iter()
        .any(|file| matches!(file.content, CapturedContent::Reused(_)))
    {
        return Ok(true);
    }
    let mut watches = agent.docker_tracking.0.lock();
    let watch = watches
        .get_mut(&capture.app_id)
        .ok_or_else(|| StateError::Conflict("Docker tracking stopped during capture".into()))?;
    if watch.drain(agent).is_err() || watch.lost || watch.changes != capture.changes {
        watch.baseline = None;
        return Ok(false);
    }
    // Independent listing vs the previous index with the recorded changes applied.
    let mut expected = 0u64;
    let mut actual = 0u64;
    let mut actual_keys = BTreeSet::new();
    let mut missed = false;
    let baseline = capture
        .before
        .as_ref()
        .expect("reused paths have a baseline");
    for file in &snapshot.files {
        actual += file.metadata.len();
        let key = (
            file.logical.logical_root.as_token(),
            file.logical.relative_path.clone(),
        );
        if capture.dirty.contains(&file.source) {
            expected += file.metadata.len();
        } else if let Some(state) = capture.states.get(&key) {
            expected += state.size;
            missed |= state.size != file.metadata.len()
                || baseline.ctimes.get(&file.source)
                    != Some(&(file.metadata.ctime(), file.metadata.ctime_nsec()));
        } else {
            missed = true;
        }
        actual_keys.insert(key);
    }
    for (key, old) in &capture.states {
        if !actual_keys.contains(key)
            && old
                .canonical_path
                .as_deref()
                .is_some_and(|path| !capture.dirty.contains(Path::new(path)))
        {
            expected += old.size;
            missed = true;
        }
    }
    if missed || expected != actual {
        watch.baseline = None;
        tracing::info!(app_id=%capture.app_id, expected, actual, "Docker tracking did not reconcile; using a full scan");
        return Ok(false);
    }
    Ok(true)
}

pub(super) fn remember(agent: &StateAgent, capture: &Capture, snapshot: &Snapshot, bundle: Uuid) {
    if let Some(watch) = agent.docker_tracking.0.lock().get_mut(&capture.app_id) {
        if watch.covered && !watch.lost && watch.registration == capture.registration {
            let ctimes = snapshot
                .files
                .iter()
                .map(|file| {
                    (
                        file.source.clone(),
                        (file.metadata.ctime(), file.metadata.ctime_nsec()),
                    )
                })
                .collect();
            watch.baseline = Some(Baseline {
                bundle,
                audit: capture.now,
                closed_locks: capture.closed_locks,
                ctimes: Arc::new(ctimes),
            });
        }
    }
}

pub(crate) fn spawn(agent: Weak<StateAgent>) {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(1));
        loop {
            interval.tick().await;
            let Some(agent) = agent.upgrade() else {
                return;
            };
            let mut watches = agent.docker_tracking.0.lock();
            for (id, watch) in watches.iter_mut() {
                if watch.lost {
                    continue;
                }
                if watch.drain(&agent).is_err() || watch.flush(&agent, id).is_err() {
                    watch.lost = true;
                }
                if watch.lost {
                    let _ = agent.db.mark_dirty(id, None, true);
                }
            }
        }
    });
}
