//! Linux descriptor-relative copy. No traversal through symlinks and no use of
//! live source paths after the synchronized snapshot has been captured.
use std::collections::BTreeSet;
use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};

use super::*;

fn open_child(parent: &File, name: &std::ffi::OsStr, directory: bool) -> Result<File> {
    let name =
        CString::new(name.as_bytes()).map_err(|_| StateError::UnsafePath("NUL path".into()))?;
    let flags = libc::O_RDONLY
        | libc::O_NOFOLLOW
        | libc::O_CLOEXEC
        | libc::O_NONBLOCK
        | if directory { libc::O_DIRECTORY } else { 0 };
    let fd = unsafe { libc::openat(parent.as_raw_fd(), name.as_ptr(), flags) };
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

fn unchanged(a: &fs::Metadata, b: &fs::Metadata) -> bool {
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
    app_id: &AppId,
    scope: &Scope,
    id: Uuid,
) -> Result<Snapshot> {
    let root = agent
        .config
        .paths
        .snapshots
        .join(format!("docker-upload-{}", Uuid::new_v4()));
    fs::DirBuilder::new().mode(0o700).create(&root)?;
    let mut snapshot = Snapshot {
        root,
        files: Vec::new(),
    };
    let mut seen = BTreeSet::new();
    let mut directories = Vec::new();
    let mut logical_paths = BTreeSet::new();
    let runtime_owner = if scope.legacy_runtime.is_some() {
        let home = open_absolute(&agent.config.home)?.metadata()?;
        Some((home.uid(), home.dev()))
    } else {
        None
    };
    for selection in &scope.roots {
        cancelled(agent, id)?;
        // Missing roots or unreadable entries fail the entire upload, rather
        // than silently publishing a partial manifest or accidental deletions.
        let source = open_absolute(&selection.path)?;
        let device = source.metadata()?.dev();
        walk(
            agent,
            app_id,
            scope,
            id,
            selection,
            &selection.path,
            source,
            device,
            runtime_owner,
            0,
            &mut seen,
            &mut logical_paths,
            &mut directories,
            &mut snapshot,
        )?;
    }
    for (directory, before) in &directories {
        cancelled(agent, id)?;
        if !unchanged(before, &open_absolute(directory)?.metadata()?) {
            return Err(StateError::Conflict(
                "App directory changed during pre-upload sync; retry the upload".into(),
            ));
        }
    }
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

#[allow(clippy::too_many_arguments)]
fn walk(
    agent: &StateAgent,
    app_id: &AppId,
    scope: &Scope,
    id: Uuid,
    selection: &UploadRoot,
    path: &Path,
    mut source: File,
    device: u64,
    runtime_owner: Option<(u32, u64)>,
    depth: usize,
    seen: &mut BTreeSet<PathBuf>,
    logical_paths: &mut BTreeSet<(String, String)>,
    directories: &mut Vec<(PathBuf, fs::Metadata)>,
    snapshot: &mut Snapshot,
) -> Result<()> {
    cancelled(agent, id)?;
    if !scope.include(agent, app_id, path)? {
        return Ok(());
    }
    if path.to_str().is_none()
        || path.to_string_lossy().contains('\\')
        || path.to_string_lossy().chars().any(char::is_control)
    {
        return Err(StateError::UnsafePath(
            "Unrepresentable upload filename".into(),
        ));
    }
    if depth > 128 || seen.len() >= 1_000_000 {
        return Err(StateError::Invalid(
            "App upload exceeds enumeration limits".into(),
        ));
    }
    if !seen.insert(path.to_path_buf()) {
        return Ok(());
    }
    let metadata = source.metadata()?;
    if metadata.dev() != device {
        return Err(StateError::UnsafePath(
            "Upload directory crosses a filesystem boundary".into(),
        ));
    }
    if runtime_owner.is_some_and(|(owner, dev)| metadata.uid() != owner || metadata.dev() != dev) {
        return Err(StateError::UnsafePath(
            "Restored runtime upload contains files outside the managed user's filesystem".into(),
        ));
    }
    if metadata.is_dir() {
        // /proc/self/fd refers to the opened directory, even if its old pathname
        // is swapped while copying. Children are also opened relative to its fd.
        for entry in fs::read_dir(format!("/proc/self/fd/{}", source.as_raw_fd()))? {
            cancelled(agent, id)?;
            let name = entry?.file_name();
            let child_path = path.join(&name);
            if !scope.include(agent, app_id, &child_path)? {
                continue;
            }
            let child = open_child(&source, &name, false)?;
            walk(
                agent,
                app_id,
                scope,
                id,
                selection,
                &child_path,
                child,
                device,
                runtime_owner,
                depth + 1,
                seen,
                logical_paths,
                directories,
                snapshot,
            )?;
        }
        if !unchanged(&metadata, &source.metadata()?) {
            return Err(StateError::Conflict(
                "App directory changed during pre-upload sync".into(),
            ));
        }
        directories.push((path.to_path_buf(), metadata));
        return Ok(());
    }
    if !metadata.is_file() {
        return Err(StateError::UnsafePath(format!(
            "Upload contains a special file: {}",
            path.display()
        )));
    }
    if (scope.hosted.is_some() || runtime_owner.is_some()) && metadata.nlink() != 1 {
        return Err(StateError::UnsafePath(
            "Upload contains a hard-linked file".into(),
        ));
    }
    if runtime_owner.is_some() && metadata.mode() & 0o6000 != 0 {
        return Err(StateError::UnsafePath(
            "Restored runtime upload contains a setuid/setgid file".into(),
        ));
    }
    let logical = scope
        .legacy_runtime
        .as_ref()
        .and_then(|runtime| runtime.logical_path(path))
        .or_else(|| scope.logical.classify(path))
        .ok_or_else(|| StateError::UnsafePath("No logical binding for selected file".into()))?;
    if logical.relative_path.is_empty() || path.to_str().is_none() {
        return Err(StateError::UnsafePath("Unrepresentable upload path".into()));
    }
    if runtime_owner.is_some()
        && !logical_paths.insert((
            logical.logical_root.as_token(),
            logical.relative_path.clone(),
        ))
    {
        return Err(StateError::UnsafePath(
            "Restored runtime upload has overlapping logical paths".into(),
        ));
    }
    let staged = snapshot.root.join(format!("{:016x}", snapshot.files.len()));
    let mut output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&staged)?;
    let mut bytes = 0;
    let mut buffer = vec![0; 1024 * 1024];
    loop {
        cancelled(agent, id)?;
        let count = source.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        output.write_all(&buffer[..count])?;
        bytes += count as u64;
        if bytes > metadata.len() {
            return Err(StateError::Conflict(
                "App file grew during pre-upload sync".into(),
            ));
        }
    }
    output.sync_all()?;
    if bytes != metadata.len() || !unchanged(&metadata, &source.metadata()?) {
        return Err(StateError::Conflict(format!(
            "App file changed during pre-upload sync: {}; retry the upload",
            path.display()
        )));
    }
    snapshot.files.push(CapturedFile {
        source: path.to_path_buf(),
        staged,
        logical,
        metadata,
        install: selection.install,
    });
    Ok(())
}
