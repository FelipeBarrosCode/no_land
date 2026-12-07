//! A restored legacy archive can be uploaded again under its original app ID.
//! Its archived registry remains inert. A matching live adoption is required
//! before its writable view or private home can be selected for capture.
use super::*;
use serde::Deserialize;
use std::fs;
use std::io::Read;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct LegacyRuntime {
    pub(super) registration_id: Uuid,
    private_home: Option<(PathBuf, String)>,
    archived_controls: Vec<(PathBuf, blake3::Hash)>,
    live_controls: Vec<(PathBuf, blake3::Hash)>,
    executables: [PathBuf; 2],
}

impl LegacyRuntime {
    #[cfg(target_os = "linux")]
    pub(super) fn required_for_validation(&self) -> impl Iterator<Item = &PathBuf> {
        self.executables
            .iter()
            .chain(self.archived_controls.iter().map(|(control, _)| control))
    }

    #[cfg(target_os = "linux")]
    pub(super) fn logical_path(&self, path: &Path) -> Option<LogicalPath> {
        let (home, prefix) = self.private_home.as_ref()?;
        let relative = path.strip_prefix(home).ok()?.to_str()?;
        Some(LogicalPath::new(
            LogicalRoot::XdgDataHome,
            &format!("{prefix}/{relative}"),
        ))
    }

    pub(super) fn private_path(&self, root: &LogicalRoot, relative: &str) -> Option<PathBuf> {
        if *root != LogicalRoot::XdgDataHome {
            return None;
        }
        let (home, prefix) = self.private_home.as_ref()?;
        let tail = relative.strip_prefix(prefix)?.strip_prefix('/')?;
        safe_relative(tail).then(|| home.join(tail))
    }

    pub(super) fn validate_capture(&self, snapshot: &Snapshot) -> Result<()> {
        let captured = |path: &Path| {
            snapshot
                .files
                .iter()
                .find(|file| file.source == path)
                .ok_or_else(|| {
                    StateError::Invalid("Required runtime file was excluded from capture".into())
                })
        };
        for (path, hash) in &self.archived_controls {
            let file = captured(path)?;
            let CapturedContent::Chunked { summary, .. } = &file.content else {
                return Err(invalid());
            };
            if summary.file_hash != format!("blake3:{}", hash.to_hex()) {
                return Err(invalid());
            }
        }
        for entry in &self.executables {
            let file = captured(entry)?;
            verify_native_mode(&file.metadata)?;
            let CapturedContent::Chunked {
                header: Some(header),
                ..
            } = &file.content
            else {
                return Err(invalid());
            };
            validate_native_header(header)?;
        }
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Registration {
    id: Uuid,
    file: PathBuf,
    profile: String,
    appimage: bool,
    writable_app: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WorkspaceReceipt {
    schema: u32,
    app_id: Uuid,
    original_file: PathBuf,
    appimage: bool,
    executable: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Binding {
    version: u32,
    app_id: String,
    local_registration_id: Uuid,
    install_root: PathBuf,
    data_root: PathBuf,
    portable: Portable,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Portable {
    version: u32,
    app_id: String,
    artifact_kind: String,
    entry_relative: String,
    runtime: Runtime,
}

#[derive(Deserialize)]
struct Runtime {
    os: String,
    architecture: String,
    profile: String,
}

fn invalid() -> StateError {
    StateError::Invalid(
        "Restored runtime upload requires a matching, verified local adoption".into(),
    )
}

fn safe_relative(path: &str) -> bool {
    !path.contains('\\')
        && !path.chars().any(char::is_control)
        && path.split('/').all(|part| !matches!(part, "" | "." | ".."))
}

fn uuid(text: &str) -> Option<Uuid> {
    let id = Uuid::parse_str(text).ok()?;
    (!id.is_nil() && id.to_string() == text).then_some(id)
}

fn open_owned(path: &Path, home: &Path, directory: bool) -> Result<fs::File> {
    if !path.starts_with(home) {
        return Err(invalid());
    }
    let file = filesystem::open_absolute(path)?;
    let metadata = file.metadata()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let home_metadata = filesystem::open_absolute(home)?.metadata()?;
        if metadata.uid() != home_metadata.uid()
            || metadata.dev() != home_metadata.dev()
            || (!directory && metadata.nlink() != 1)
        {
            return Err(invalid());
        }
    }
    if (directory && !metadata.is_dir()) || (!directory && !metadata.is_file()) {
        return Err(invalid());
    }
    Ok(file)
}

fn read_records<T: serde::de::DeserializeOwned>(
    path: &Path,
    home: &Path,
    controls: &mut Vec<(PathBuf, blake3::Hash)>,
) -> Result<T> {
    let mut bytes = Vec::new();
    open_owned(path, home, false)?
        .take(64 * 1024 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > 64 * 1024 {
        return Err(invalid());
    }
    let value = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
    controls.push((path.to_owned(), blake3::hash(&bytes)));
    Ok(value)
}

fn native_entry(path: &Path, home: &Path) -> Result<()> {
    let file = open_owned(path, home, false)?;
    verify_native_mode(&file.metadata()?)?;
    verify_native_header(file)
}

fn verify_native_mode(metadata: &fs::Metadata) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = metadata.permissions().mode();
        if mode & 0o100 == 0 || mode & 0o6000 != 0 {
            return Err(invalid());
        }
    }
    Ok(())
}

fn verify_native_header(mut file: fs::File) -> Result<()> {
    let mut header = [0; 20];
    file.read_exact(&mut header)?;
    validate_native_header(&header)
}

fn validate_native_header(header: &[u8; 20]) -> Result<()> {
    if &header[..6] != b"\x7fELF\x02\x01"
        || header[18..20] != [62, 0]
        || &header[8..11] == b"AI\x02"
    {
        return Err(invalid());
    }
    Ok(())
}

fn matching_registration(
    store: &Path,
    home: &Path,
    entry: &Path,
) -> Result<(Uuid, Vec<(PathBuf, blake3::Hash)>)> {
    let registry = store.join("apps");
    let mut matches = Vec::new();
    for name in filesystem::directory_names(&registry, 10_000)? {
        let Some(id) = name
            .to_str()
            .and_then(|name| name.strip_suffix(".json"))
            .and_then(uuid)
        else {
            continue;
        };
        let mut controls = Vec::new();
        let Ok(registration) =
            read_records::<Registration>(&registry.join(name), home, &mut controls)
        else {
            continue;
        };
        if registration.file != entry {
            continue;
        }
        if registration.id != id
            || registration.appimage
            || !registration.writable_app
            || registration.profile != "ubuntu24-x86_64"
        {
            return Err(invalid());
        }
        matches.push((id, controls));
    }
    if matches.len() != 1 {
        return Err(invalid());
    }
    Ok(matches.pop().expect("one matching registration"))
}

pub(super) fn scope(
    session: &LogicalSessionPaths,
    identity: &AppIdentity,
    mode: BackupMode,
) -> Result<Option<Scope>> {
    let Some(original) = identity.canonical_executable.as_deref() else {
        return Ok(None);
    };
    let Some((_, source)) = original
        .to_str()
        .and_then(|path| path.rsplit_once("/noland-runtime/app-data/"))
    else {
        return Ok(None);
    };
    let Some((source_id, _)) = source.split_once('/') else {
        return Ok(None);
    };
    if !original.is_absolute()
        || uuid(source_id).is_none()
        || !safe_relative(source)
        || !super::restore::valid_app_directory(&identity.display_name)
    {
        return Ok(None);
    }
    let archive =
        super::restore::runtime_archive_path(session, &identity.app_id, &identity.display_name);
    match fs::symlink_metadata(&archive) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        _ => open_owned(&archive, &session.home, true)?,
    };
    if mode != BackupMode::CompleteApplication {
        return Err(StateError::Invalid(
            "Restored runtime archives require a complete application upload".into(),
        ));
    }
    let home = &session.home;
    let runtime = archive.join("noland-runtime");
    let workspaces = runtime.join("workspaces");
    let names = filesystem::directory_names(&workspaces, 1)?;
    let [workspace] = names.as_slice() else {
        return Err(invalid());
    };
    let workspace_id = workspace.to_str().and_then(uuid).ok_or_else(invalid)?;
    let workspace = workspaces.join(workspace);
    let archived_registration = runtime.join("apps").join(format!("{workspace_id}.json"));
    let receipt_path = workspace.join("manifest.json");
    let mut archived_controls = Vec::new();
    let registration: Registration =
        read_records(&archived_registration, home, &mut archived_controls)?;
    let receipt: WorkspaceReceipt = read_records(&receipt_path, home, &mut archived_controls)?;
    if registration.id != workspace_id
        || registration.file != original
        || registration.appimage
        || !registration.writable_app
        || registration.profile != "ubuntu24-x86_64"
        || receipt.schema != 1
        || receipt.app_id != workspace_id
        || receipt.original_file != original
        || receipt.appimage
        || !safe_relative(&receipt.executable)
    {
        return Err(invalid());
    }
    let source_entry = runtime.join("app-data").join(source);
    let view = workspace.join("view");
    let entry = view.join(&receipt.executable);
    open_owned(&view, home, true)?;
    native_entry(&source_entry, home)?;
    native_entry(&entry, home)?;

    let store = session.data.join("noland-runtime");
    let (registration_id, mut live_controls) = matching_registration(&store, home, &entry)?;
    let binding: Binding = read_records(
        &store
            .join("bindings")
            .join(format!("{registration_id}.json")),
        home,
        &mut live_controls,
    )?;
    let expected_id = format!("noland:runtime:{registration_id}");
    if binding.version != 1
        || binding.portable.version != 1
        || binding.app_id != expected_id
        || binding.portable.app_id != expected_id
        || binding.local_registration_id != registration_id
        || binding.install_root != view
        || binding.data_root != store.join("app-data").join(registration_id.to_string())
        || binding.portable.entry_relative != receipt.executable
        || binding.portable.artifact_kind != "native_tree"
        || binding.portable.runtime.os != "linux"
        || binding.portable.runtime.architecture != "x86_64"
        || binding.portable.runtime.profile != "ubuntu24-x86_64"
    {
        return Err(invalid());
    }

    let mut roots = vec![UploadRoot {
        path: view,
        install: true,
    }];
    for path in [archived_registration, receipt_path, source_entry.clone()] {
        roots.push(UploadRoot {
            path,
            install: false,
        });
    }
    let legacy_proof = workspace.join("legacy-import.json");
    match fs::symlink_metadata(&legacy_proof) {
        Ok(_) => {
            open_owned(&legacy_proof, home, false)?;
            roots.push(UploadRoot {
                path: legacy_proof,
                install: false,
            });
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    // An empty private home is created at first launch. Do not let it hide the
    // archived home. Once a local home has content it is the live source.
    let archived_home = runtime.join("app-data").join(workspace_id.to_string());
    let mut private_home = None;
    match fs::symlink_metadata(&binding.data_root) {
        Ok(_) => {
            if filesystem::directory_has_entries(&open_owned(&binding.data_root, home, true)?)? {
                private_home = Some((
                    binding.data_root,
                    format!("noland-runtime/app-data/{workspace_id}"),
                ));
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    if let Some((path, _)) = &private_home {
        roots.push(UploadRoot {
            path: path.clone(),
            install: false,
        });
    } else {
        match fs::symlink_metadata(&archived_home) {
            Ok(_) => {
                open_owned(&archived_home, home, true)?;
                roots.push(UploadRoot {
                    path: archived_home,
                    install: false,
                });
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(Some(Scope {
        roots,
        logical: LogicalRootMap {
            xdg_data_home: Some(archive),
            ..LogicalRootMap::default()
        },
        hosted: None,
        path_exclusions: BTreeSet::new(),
        legacy_runtime: Some(LegacyRuntime {
            registration_id,
            private_home,
            archived_controls,
            live_controls,
            executables: [source_entry, entry],
        }),
    }))
}
