//! Linux descriptor-relative capture. Workers consume only files anchored by
//! the scope walk; publication uses immutable captures and committed chunks.
use std::collections::BTreeSet;
use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use super::*;

fn open_child(parent: &File, name: &std::ffi::OsStr, directory: bool) -> Result<File> {
    open_child_with(
        parent,
        name,
        libc::O_RDONLY | libc::O_NONBLOCK | if directory { libc::O_DIRECTORY } else { 0 },
    )
}

fn open_child_with(parent: &File, name: &std::ffi::OsStr, flags: i32) -> Result<File> {
    let name =
        CString::new(name.as_bytes()).map_err(|_| StateError::UnsafePath("NUL path".into()))?;
    let fd = unsafe {
        libc::openat(
            parent.as_raw_fd(),
            name.as_ptr(),
            flags | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(StateError::msg(format!(
            "PRE_UPLOAD_SYNC_FAILED: cannot open {} without following links: {}",
            name.to_string_lossy(),
            std::io::Error::last_os_error()
        )));
    }
    Ok(unsafe { File::from_raw_fd(fd) })
}

pub(crate) fn open_absolute(path: &Path) -> Result<File> {
    let mut handle = File::open("/")?;
    let parts = path.components().collect::<Vec<_>>();
    for (i, component) in parts.iter().enumerate() {
        match component {
            Component::RootDir => {}
            Component::Normal(name) => handle = open_child(&handle, name, i + 1 < parts.len())?,
            _ => return Err(StateError::UnsafePath("Non-normal upload root".into())),
        }
    }
    Ok(handle)
}

pub(crate) fn directory_names(path: &Path, limit: usize) -> Result<Vec<std::ffi::OsString>> {
    let dir = open_absolute(path)?;
    if !dir.metadata()?.is_dir() {
        return Err(StateError::UnsafePath(
            "Hosted inventory is not a directory".into(),
        ));
    }
    let mut names = Vec::new();
    for entry in fs::read_dir(format!("/proc/self/fd/{}", dir.as_raw_fd()))?.take(limit + 1) {
        names.push(entry?.file_name());
    }
    if names.len() > limit {
        return Err(StateError::Invalid(
            "Hosted inventory exceeds enumeration limits".into(),
        ));
    }
    names.sort();
    Ok(names)
}

pub(super) fn directory_has_entries(dir: &File) -> Result<bool> {
    Ok(fs::read_dir(format!("/proc/self/fd/{}", dir.as_raw_fd()))?
        .next()
        .transpose()?
        .is_some())
}

pub(super) fn unchanged(a: &fs::Metadata, b: &fs::Metadata) -> bool {
    a.dev() == b.dev()
        && a.ino() == b.ino()
        && a.len() == b.len()
        && a.mtime() == b.mtime()
        && a.mtime_nsec() == b.mtime_nsec()
        && a.ctime() == b.ctime()
        && a.ctime_nsec() == b.ctime_nsec()
        && a.mode() == b.mode()
}

pub(super) fn capture(
    agent: &StateAgent,
    scope: &Scope,
    id: Uuid,
    tracked: Option<&tracking::Capture>,
    options: CaptureOptions<'_>,
) -> Result<Snapshot> {
    let started = Instant::now();
    let root = agent
        .config
        .paths
        .snapshots
        .join(format!("docker-upload-{}", Uuid::new_v4()));
    fs::DirBuilder::new().mode(0o700).create(&root)?;
    let mut snapshot = Snapshot {
        root,
        files: Vec::new(),
        chunks: BTreeMap::new(),
        lease: None,
        retained_bytes: 0,
        enumeration_ms: 0,
        capture_ms: 0,
    };
    let hosted = scope.hosted.is_some();
    if !hosted {
        snapshot.lease = Some(LocalCas::new(snapshot.root.join("capture"))?.lease()?);
    }
    let runtime_owner = if scope.legacy_runtime.is_some() {
        let home = open_absolute(&agent.config.home)?.metadata()?;
        Some((home.uid(), home.dev()))
    } else {
        None
    };
    let stop = AtomicBool::new(false);
    let failure = parking_lot::Mutex::new(None);
    let progress = CaptureProgress::new(agent, id);
    let (sender, receiver) = mpsc::sync_channel(options.workers * 8);
    let receiver = parking_lot::Mutex::new(receiver);
    let lease = snapshot.lease.as_ref();
    let root = snapshot.root.as_path();
    std::thread::scope(|threads| {
        let workers = (0..options.workers)
            .map(|_| {
                threads.spawn(|| {
                    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        capture_files(&receiver, &stop, &progress, root, lease, options)
                    }))
                    .unwrap_or_else(|_| Err(StateError::msg("Docker capture worker panicked")))
                    {
                        Ok(captured) => Some(captured),
                        Err(error) => {
                            if !stop.swap(true, Ordering::Relaxed) {
                                *failure.lock() = Some(error);
                            }
                            while receiver.lock().recv().is_ok() {}
                            None
                        }
                    }
                })
            })
            .collect::<Vec<_>>();
        let mut walker = Walk {
            scope,
            tracked,
            runtime_owner,
            sender,
            stop: &stop,
            progress: &progress,
            seen: BTreeSet::new(),
            directories: Vec::new(),
            logical_paths: BTreeSet::new(),
            reused: Vec::new(),
        };
        let walk_result = walker.enumerate();
        snapshot.enumeration_ms = started.elapsed().as_millis() as u64;
        if walk_result.is_err() {
            stop.store(true, Ordering::Relaxed);
        }
        // Close the queue before joining. On failure workers drain only queued
        // descriptors, without reading them, to unblock a producer at capacity.
        drop(walker.sender);
        for worker in workers {
            if let Some((files, chunks)) = worker.join().expect("capture worker reports panics") {
                snapshot.files.extend(files);
                snapshot.chunks.extend(chunks);
            }
        }
        if let Some(error) = failure.lock().take() {
            return Err(error);
        }
        walk_result?;
        cancelled(agent, id)?;
        for (directory, before) in &walker.directories {
            cancelled(agent, id)?;
            if !unchanged(before, &open_absolute(directory)?.metadata()?) {
                return Err(StateError::Conflict(
                    "App directory changed during pre-upload sync; retry the upload".into(),
                ));
            }
        }
        snapshot.files.extend(walker.reused);
        Ok(())
    })?;
    if let Some(lease) = &snapshot.lease {
        lease.sync_all()?;
    }
    if let Some(tracked) = tracked {
        tracked.finish_watch_installation(agent);
    }
    progress.publish(true);
    snapshot.retained_bytes = progress.retained.load(Ordering::Relaxed);
    snapshot.capture_ms = started.elapsed().as_millis() as u64;
    Ok(snapshot)
}

pub(super) fn hosted_anchors_unchanged(snapshot: &Snapshot, title: &Title) -> Result<bool> {
    let anchors = [title.registration_path(), title.runner(), title.disc()];
    for file in snapshot
        .files
        .iter()
        .filter(|file| anchors.contains(&file.source))
    {
        if !unchanged(&file.metadata, &open_absolute(&file.source)?.metadata()?) {
            return Ok(false);
        }
    }
    Ok(true)
}

struct Walk<'a, 'b> {
    scope: &'a Scope,
    tracked: Option<&'a tracking::Capture>,
    runtime_owner: Option<(u32, u64)>,
    sender: mpsc::SyncSender<FileWork>,
    stop: &'a AtomicBool,
    progress: &'a CaptureProgress<'b>,
    seen: BTreeSet<PathBuf>,
    logical_paths: BTreeSet<(String, String)>,
    directories: Vec<(PathBuf, fs::Metadata)>,
    reused: Vec<CapturedFile>,
}

impl Walk<'_, '_> {
    fn enumerate(&mut self) -> Result<()> {
        for root in &self.scope.roots {
            cancelled(self.progress.agent, self.progress.id)?;
            // Open selected roots even if later excluded, as before.
            let source = open_absolute(&root.path)?;
            let device = source.metadata()?.dev();
            if self.scope.include(self.progress.agent, &root.path, true) {
                self.visit(&root.path, source, device, root.install, 0, false)?;
            }
        }
        Ok(())
    }

    fn check_running(&self) -> Result<()> {
        if self.stop.load(Ordering::Relaxed) {
            return Err(StateError::msg("Docker capture workers stopped"));
        }
        cancelled(self.progress.agent, self.progress.id)
    }

    fn visit(
        &mut self,
        path: &Path,
        source: File,
        device: u64,
        install: bool,
        depth: usize,
        metadata_only: bool,
    ) -> Result<()> {
        self.check_running()?;
        if !path
            .to_str()
            .is_some_and(|path| !path.contains('\\') && !path.chars().any(char::is_control))
        {
            return Err(StateError::UnsafePath(
                "Unrepresentable upload filename".into(),
            ));
        }
        if depth > 128 || self.seen.len() >= 1_000_000 {
            return Err(StateError::Invalid(
                "App upload exceeds enumeration limits".into(),
            ));
        }
        if !self.seen.insert(path.to_path_buf()) {
            return Ok(());
        }
        let metadata = source.metadata()?;
        if metadata.dev() != device {
            return Err(StateError::UnsafePath(
                "Upload directory crosses a filesystem boundary".into(),
            ));
        }
        if self
            .runtime_owner
            .is_some_and(|(owner, dev)| metadata.uid() != owner || metadata.dev() != dev)
        {
            return Err(StateError::UnsafePath(
                "Restored runtime upload contains files outside the managed user's filesystem"
                    .into(),
            ));
        }
        if metadata.is_dir() {
            if let Some(tracked) = self.tracked {
                tracked.watch_directory(self.progress.agent, path, &source);
            }
            // The magic link identifies the open directory, even if its name is
            // replaced. Opening children is always relative to that descriptor.
            let use_path_fd = self.tracked.is_some_and(tracking::Capture::reused);
            for entry in fs::read_dir(format!("/proc/self/fd/{}", source.as_raw_fd()))? {
                self.check_running()?;
                let name = entry?.file_name();
                let child_path = path.join(&name);
                if !self.scope.include(self.progress.agent, &child_path, false) {
                    continue;
                }
                let child = if use_path_fd {
                    open_child_with(&source, &name, libc::O_PATH)?
                } else {
                    open_child(&source, &name, false)?
                };
                self.visit(&child_path, child, device, install, depth + 1, use_path_fd)?;
            }
            if !unchanged(&metadata, &source.metadata()?) {
                return Err(StateError::Conflict(
                    "App directory changed during pre-upload sync".into(),
                ));
            }
            self.directories.push((path.to_path_buf(), metadata));
            return Ok(());
        }
        if !metadata.is_file() {
            return Err(StateError::UnsafePath(format!(
                "Upload contains a special file: {}",
                path.display()
            )));
        }
        if (self.scope.hosted.is_some() || self.runtime_owner.is_some()) && metadata.nlink() != 1 {
            return Err(StateError::UnsafePath(
                "Upload contains a hard-linked file".into(),
            ));
        }
        if self.runtime_owner.is_some() && metadata.mode() & 0o6000 != 0 {
            return Err(StateError::UnsafePath(
                "Restored runtime upload contains a setuid/setgid file".into(),
            ));
        }
        let logical = self
            .scope
            .legacy_runtime
            .as_ref()
            .and_then(|runtime| runtime.logical_path(path))
            .or_else(|| self.scope.logical.classify(path))
            .ok_or_else(|| StateError::UnsafePath("No logical binding for selected file".into()))?;
        if logical.relative_path.is_empty() {
            return Err(StateError::UnsafePath("Unrepresentable upload path".into()));
        }
        if self.runtime_owner.is_some()
            && !self.logical_paths.insert((
                logical.logical_root.as_token(),
                logical.relative_path.clone(),
            ))
        {
            return Err(StateError::UnsafePath(
                "Restored runtime upload has overlapping logical paths".into(),
            ));
        }
        if let Some(hash) = self
            .tracked
            .and_then(|capture| capture.reusable_hash(path, &logical, &metadata))
        {
            self.reused.push(CapturedFile {
                source: path.to_path_buf(),
                content: CapturedContent::Reused(hash.to_owned()),
                logical,
                metadata,
                install,
            });
            self.progress.complete_file();
            return Ok(());
        }
        let file = if metadata_only {
            // Reopen the already validated O_PATH inode, not its live pathname.
            let opened = File::open(format!("/proc/self/fd/{}", source.as_raw_fd()))?;
            if !unchanged(&metadata, &opened.metadata()?) {
                return Err(file_changed(path));
            }
            opened
        } else {
            source
        };
        self.sender
            .send(FileWork {
                path: path.to_path_buf(),
                logical,
                metadata,
                file,
                install,
            })
            .map_err(|_| StateError::msg("Docker capture workers stopped"))
    }
}

struct FileWork {
    path: PathBuf,
    logical: LogicalPath,
    metadata: fs::Metadata,
    file: File,
    install: bool,
}

struct CaptureProgress<'a> {
    agent: &'a StateAgent,
    id: Uuid,
    files: AtomicU64,
    read: AtomicU64,
    retained: AtomicU64,
    last: parking_lot::Mutex<Instant>,
}

impl<'a> CaptureProgress<'a> {
    fn new(agent: &'a StateAgent, id: Uuid) -> Self {
        Self {
            agent,
            id,
            files: AtomicU64::new(0),
            read: AtomicU64::new(0),
            retained: AtomicU64::new(0),
            last: parking_lot::Mutex::new(Instant::now()),
        }
    }

    fn complete_file(&self) {
        self.files.fetch_add(1, Ordering::Relaxed);
        self.publish(false);
    }

    fn publish(&self, force: bool) {
        let Some(mut last) = self.last.try_lock() else {
            return;
        };
        if !force && last.elapsed() < Duration::from_secs(1) {
            return;
        }
        *last = Instant::now();
        let mut progress = OperationProgress::new("syncing", self.files.load(Ordering::Relaxed));
        progress.message = Some("Checking and capturing selected app files".into());
        progress.unit = Some("files".into());
        progress.detail_json = serde_json::json!({
            "bytes_read": self.read.load(Ordering::Relaxed),
            "bytes_retained": self.retained.load(Ordering::Relaxed),
        });
        if let Err(error) = self
            .agent
            .db
            .set_operation_progress(self.id, Some(&progress))
        {
            tracing::debug!(%error, "Could not update Docker capture progress");
        }
    }
}

type WorkerCapture = (Vec<CapturedFile>, BTreeMap<String, ChunkSource>);

fn capture_files(
    queue: &parking_lot::Mutex<mpsc::Receiver<FileWork>>,
    stop: &AtomicBool,
    progress: &CaptureProgress<'_>,
    root: &Path,
    lease: Option<&CasLease>,
    options: CaptureOptions<'_>,
) -> Result<WorkerCapture> {
    let mut files = Vec::new();
    let mut retained = BTreeMap::new();
    let mut chunker = ChunkFileReader::default();
    let mut buffer = Vec::new();
    loop {
        let work = queue.lock().recv();
        let Ok(FileWork {
            path,
            logical,
            metadata,
            mut file,
            install,
        }) = work
        else {
            break;
        };
        if stop.load(Ordering::Relaxed) {
            continue;
        }
        let check = || {
            if stop.load(Ordering::Relaxed) {
                return Err(StateError::msg("Docker capture workers stopped"));
            }
            cancelled(progress.agent, progress.id)
        };
        check()?;
        if !unchanged(&metadata, &file.metadata()?) {
            return Err(file_changed(&path));
        }
        let content = if let Some(lease) = lease {
            let mut bytes = 0;
            let mut header = None;
            let summary = chunker.chunk_open_file(&mut file, |chunk, payload| {
                check()?;
                if bytes == 0 {
                    header = payload.get(..20).and_then(|bytes| bytes.try_into().ok());
                }
                bytes += chunk.size;
                if bytes > metadata.len() {
                    return Err(file_changed(&path));
                }
                progress.read.fetch_add(chunk.size, Ordering::Relaxed);
                if !options.remote_chunks.contains_key(&chunk.hash)
                    && !retained.contains_key(&chunk.hash)
                {
                    let stored = lease.capture_streaming_prehashed(&chunk.hash, payload)?;
                    if !stored.reused {
                        progress.retained.fetch_add(chunk.size, Ordering::Relaxed);
                    }
                    retained.insert(chunk.hash.clone(), stored.source);
                }
                progress.publish(false);
                Ok(())
            })?;
            if summary.size != metadata.len() {
                return Err(file_changed(&path));
            }
            CapturedContent::Chunked { summary, header }
        } else {
            // Hosted validation still consumes its private staged files. The
            // disposable snapshot isn't referenced by any durable retry record.
            let staged = root.join(Uuid::new_v4().to_string());
            let mut output = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&staged)?;
            buffer.resize(1024 * 1024, 0);
            let mut bytes = 0;
            loop {
                check()?;
                let count = file.read(&mut buffer)?;
                if count == 0 {
                    break;
                }
                bytes += count as u64;
                if bytes > metadata.len() {
                    return Err(file_changed(&path));
                }
                output.write_all(&buffer[..count])?;
                progress.read.fetch_add(count as u64, Ordering::Relaxed);
                progress.retained.fetch_add(count as u64, Ordering::Relaxed);
                progress.publish(false);
            }
            if bytes != metadata.len() {
                return Err(file_changed(&path));
            }
            CapturedContent::Staged(staged)
        };
        if !unchanged(&metadata, &file.metadata()?) {
            return Err(file_changed(&path));
        }
        files.push(CapturedFile {
            source: path,
            content,
            logical,
            metadata,
            install,
        });
        progress.complete_file();
    }
    Ok((files, retained))
}

fn file_changed(path: &Path) -> StateError {
    StateError::Conflict(format!(
        "App file changed during pre-upload sync: {}; retry the upload",
        path.display()
    ))
}
