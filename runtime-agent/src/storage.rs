//! Runtime metadata bridge. Descriptions are candidates, never storage grants.
use crate::store::{atomic_json, read_json, App, Store};
use anyhow::{Context, Result};
use noland_runtime_contracts::storage::{
    runtime_local_id, ArtifactKind, LocalRuntimeBindingV1, PortableRuntimeAppV1,
    RuntimeRequirementV1, RuntimeStorageDescription, STORAGE_CONTRACT_VERSION,
};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
};

fn validate<T>(result: std::result::Result<T, &'static str>) -> Result<T> {
    result.map_err(anyhow::Error::msg)
}

fn binding_path(store: &Store, id: &str) -> Result<PathBuf> {
    anyhow::ensure!(crate::valid_id(id), "Invalid local registration ID");
    Ok(store.data.join("bindings").join(format!("{id}.json")))
}

pub fn binding(store: &Store, id: &str) -> Result<Option<LocalRuntimeBindingV1>> {
    let path = binding_path(store, id)?;
    match fs::symlink_metadata(&path) {
        Ok(meta) => anyhow::ensure!(
            meta.is_file() && !meta.file_type().is_symlink(),
            "Invalid runtime binding file"
        ),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let value: LocalRuntimeBindingV1 = read_json(&path)?;
    validate(value.validate())?;
    anyhow::ensure!(
        value.local_registration_id == id,
        "Runtime binding ID mismatch"
    );
    Ok(Some(value))
}

fn checked_binding(
    store: &Store,
    app: &App,
    value: LocalRuntimeBindingV1,
) -> Result<LocalRuntimeBindingV1> {
    validate(value.validate())?;
    anyhow::ensure!(
        value.local_registration_id == app.id
            && value.install_root.join(&value.portable.entry_relative) == app.file
            && value.data_root == store.data.join("app-data").join(&app.id)
            && (value.portable.artifact_kind == ArtifactKind::Appimage) == app.appimage
            && value.portable.runtime.profile == app.profile,
        "RUNTIME_BINDING_CHANGED: registration and binding disagree"
    );
    Ok(value)
}

/// Check the selected file, not an arbitrary command from portable metadata.
pub fn validate_executable(file: &Path) -> Result<ArtifactKind> {
    let metadata = fs::symlink_metadata(file)?;
    anyhow::ensure!(
        metadata.is_file() && !metadata.file_type().is_symlink(),
        "Entry must be a regular executable"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        anyhow::ensure!(
            metadata.permissions().mode() & 0o111 != 0,
            "Entry must be executable"
        );
    }
    let mut header = [0; 20];
    fs::File::open(file)?.read_exact(&mut header)?;
    anyhow::ensure!(
        &header[..4] == b"\x7fELF" && header[4] == 2 && header[5] == 1 && header[18..20] == [62, 0],
        "UNSUPPORTED_ARCH: expected x86-64 Linux ELF"
    );
    Ok(if &header[8..11] == b"AI\x02" {
        ArtifactKind::Appimage
    } else {
        ArtifactKind::NativeTree
    })
}

fn candidate(
    store: &Store,
    app: &App,
    selected_install_root: Option<&Path>,
) -> Result<LocalRuntimeBindingV1> {
    // Existing companion registrations use UUIDs. Do not silently mint a new
    // history for an unknown registration format.
    let app_id = format!("noland:runtime:{}", app.id);
    validate(runtime_local_id(&app_id))?;
    let file = app
        .file
        .canonicalize()
        .context("Application executable is missing")?;
    let kind = validate_executable(&file)?;
    anyhow::ensure!(
        (kind == ArtifactKind::Appimage) == app.appimage,
        "Application artifact type changed"
    );
    let root = match selected_install_root {
        Some(path) => path
            .canonicalize()
            .context("Installation root is missing")?,
        None if app.appimage => file
            .parent()
            .context("Missing AppImage parent")?
            .to_path_buf(),
        None => anyhow::bail!(
            "INSTALL_ROOT_REQUIRED: select the native application's installation directory"
        ),
    };
    anyhow::ensure!(
        root.is_dir() && root.parent().is_some(),
        "Invalid installation root"
    );
    let entry = file
        .strip_prefix(&root)
        .context("Executable is outside the selected installation")?
        .to_str()
        .context("Non-UTF8 executable path")?
        .to_string();
    let value = LocalRuntimeBindingV1 {
        version: STORAGE_CONTRACT_VERSION,
        app_id: app_id.clone(),
        local_registration_id: app.id.clone(),
        install_root: root,
        data_root: store.data.join("app-data").join(&app.id),
        portable: PortableRuntimeAppV1 {
            version: STORAGE_CONTRACT_VERSION,
            app_id,
            display_name: app.name.clone(),
            artifact_kind: kind,
            entry_relative: entry,
            working_dir_relative: ".".into(),
            arguments: Vec::new(),
            runtime: RuntimeRequirementV1 {
                os: "linux".into(),
                architecture: "x86_64".into(),
                profile: app.profile.clone(),
                image_recipe_digest: None,
                image_content_digest: None,
                launch_recipe_version: 1,
            },
            data_policy_id: "runtime-private-v1".into(),
            data_policy_revision: 1,
        },
    };
    validate(value.validate())?;
    Ok(value)
}

/// Pure inspection; migration is a separate explicit operation.
pub fn describe(store: &Store, id: &str) -> Result<RuntimeStorageDescription> {
    let app = store.app(id)?;
    let value = match binding(store, id)? {
        Some(value) => checked_binding(store, &app, value)?,
        None => candidate(store, &app, None)?,
    };
    validate(RuntimeStorageDescription::from_binding(value))
}

/// Adopt an existing registration without moving its files or changing identity.
pub fn adopt(
    store: &Store,
    id: &str,
    install_root: Option<&Path>,
) -> Result<RuntimeStorageDescription> {
    let _lock = store.lock()?;
    let app = store.app(id)?;
    if let Some(existing) = binding(store, id)? {
        let existing = checked_binding(store, &app, existing)?;
        if let Some(selected) = install_root {
            anyhow::ensure!(
                selected.canonicalize()? == existing.install_root,
                "INSTALL_ROOT_CONFLICT"
            );
        }
        return validate(RuntimeStorageDescription::from_binding(existing));
    }
    let value = candidate(store, &app, install_root)?;
    // canonicalized registrations are the existing engine's normal format.
    anyhow::ensure!(
        value.install_root.join(&value.portable.entry_relative) == app.file,
        "RUNTIME_BINDING_CHANGED: re-register the canonical executable first"
    );
    atomic_json(&binding_path(store, id)?, &value)?;
    validate(RuntimeStorageDescription::from_binding(value))
}

pub fn installation_target(store: &Store, app_id: &str) -> Result<PathBuf> {
    validate(runtime_local_id(app_id))?;
    Ok(store
        .data
        .join("installations")
        .join(hex::encode(Sha256::digest(app_id.as_bytes()))))
}

#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ImportRequest {
    pub portable: PortableRuntimeAppV1,
    /// An already restored local directory. This command does not restore files.
    pub install_root: PathBuf,
}

/// Register already-restored content as the invoking user, without launching it.
/// Both files are idempotent: an interrupted write is completed by repeating import.
pub fn import(store: &Store, request: ImportRequest) -> Result<LocalRuntimeBindingV1> {
    validate(request.portable.validate())?;
    let id = validate(runtime_local_id(&request.portable.app_id))?.to_string();
    let install_root = request.install_root.canonicalize()?;
    anyhow::ensure!(
        install_root.is_dir(),
        "Installation root is not a directory"
    );
    let file = install_root.join(&request.portable.entry_relative);
    // Do not register an escaping parent symlink, even though this is not the
    // privileged storage filesystem boundary.
    anyhow::ensure!(
        file.canonicalize()? == file,
        "Executable path contains a symlink"
    );
    anyhow::ensure!(
        validate_executable(&file)? == request.portable.artifact_kind,
        "Artifact type mismatch"
    );
    let cwd = install_root
        .join(&request.portable.working_dir_relative)
        .canonicalize()?;
    anyhow::ensure!(
        cwd.is_dir() && cwd.starts_with(&install_root),
        "Working directory escapes installation"
    );
    let value = LocalRuntimeBindingV1 {
        version: STORAGE_CONTRACT_VERSION,
        app_id: request.portable.app_id.clone(),
        local_registration_id: id.clone(),
        install_root,
        data_root: store.data.join("app-data").join(&id),
        portable: request.portable,
    };
    validate(value.validate())?;
    let mut app = App {
        id: id.clone(),
        name: value.portable.display_name.clone(),
        file,
        profile: value.portable.runtime.profile.clone(),
        appimage: value.portable.artifact_kind == ArtifactKind::Appimage,
        writable_app: false,
        writable_paths: Vec::new(),
    };
    let _lock = store.lock()?;
    let app_path = store.data.join("apps").join(format!("{id}.json"));
    if fs::symlink_metadata(&app_path).is_ok() {
        let existing = store.app(&id)?;
        anyhow::ensure!(
            existing.file == app.file && existing.appimage == app.appimage,
            "REGISTRATION_CONFLICT: existing application has a different executable"
        );
        app.writable_app = existing.writable_app;
        app.writable_paths = existing.writable_paths;
    }
    if let Some(existing) = binding(store, &id)? {
        anyhow::ensure!(
            existing == value,
            "REGISTRATION_CONFLICT: binding already exists"
        );
    }
    // Binding first: app enumeration cannot expose an incomplete new registration.
    atomic_json(&binding_path(store, &id)?, &value)?;
    atomic_json(&app_path, &app)?;
    Ok(value)
}

/// Used by launch so an adopted nested executable still sees the whole install.
pub fn launch_binding(store: &Store, app: &App) -> Result<Option<LocalRuntimeBindingV1>> {
    let binding = binding(store, &app.id)?
        .map(|value| checked_binding(store, app, value))
        .transpose()?;
    if let Some(binding) = &binding {
        let requirement = &binding.portable.runtime;
        if let Some(expected) = &requirement.image_recipe_digest {
            let root = store.root()?;
            let actual = fs::read_to_string(root.join("etc/noland-runtime-complete"))
                .context("RUNTIME_IDENTITY_UNVERIFIED: runtime recipe receipt is unavailable")?;
            anyhow::ensure!(
                actual.trim() == expected,
                "RUNTIME_INCOMPATIBLE: image recipe differs"
            );
        }
        // A recipe/apt inventory is not a verified content digest. Until the
        // catalog installs verified images, do not silently substitute one.
        anyhow::ensure!(
            requirement.image_content_digest.is_none(),
            "RUNTIME_IDENTITY_UNVERIFIED: content-pinned runtime installation is not available"
        );
    }
    Ok(binding)
}
