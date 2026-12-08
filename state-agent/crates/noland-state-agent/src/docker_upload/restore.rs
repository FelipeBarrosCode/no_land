use super::*;

/// Resolve portable paths against this machine, allowing only the app-specific
/// suffix to be missing. RestoreTransaction creates that suffix during publication
/// and journals it for rollback; preflight itself never creates directories.
pub(crate) fn restore_roots(
    agent: &StateAgent,
    manifest: &BundleManifest,
) -> Result<LogicalRootMap> {
    let mut scope = Scope::known(agent, &manifest.app.app_id, manifest.mode)?;
    scope.path_exclusions = agent.db.effective_path_exclusions(&manifest.app.app_id)?;
    let session = agent.config.docker_session.as_ref().expect("Docker scope");
    let runtime_import = legacy_runtime_import_root(session, manifest)?;
    if let Some(root) = &runtime_import {
        // Legacy runtime manifests use the user's XDG root for both payload and
        // companion metadata. Import the whole tree inside this application's
        // directory; never publish old registrations into the live runtime.
        scope.logical.xdg_data_home = Some(root.clone());
    }
    let install_token = LogicalRoot::AppInstallRoot {
        app_id: manifest.app.app_id.clone(),
    };
    if manifest
        .files
        .iter()
        .any(|f| f.logical_root_parsed() == Some(install_token.clone()))
        && scope.logical.resolve(&install_token).is_none()
    {
        let installs: Vec<_> = scope.roots.iter().filter(|root| root.install).collect();
        let install = match installs.as_slice() {
            [root] => root.path.clone(),
            [] if valid_app_directory(&manifest.app.display_name) => {
                session.home.join("Games").join(&manifest.app.display_name)
            }
            _ => {
                return Err(StateError::UnsafePath(
                    "Cannot resolve this application's installation directory for download".into(),
                ))
            }
        };
        scope
            .logical
            .app_install_roots
            .insert(manifest.app.app_id.to_string(), install);
    }

    let validate = |token: &str, relative: &str| -> Result<()> {
        if relative.is_empty()
            || Path::new(relative).is_absolute()
            || relative.split('/').any(|p| matches!(p, "" | "." | ".."))
            || relative.contains('\\')
            || relative.chars().any(char::is_control)
        {
            return Err(StateError::UnsafePath("Invalid Docker restore path".into()));
        }
        let logical = LogicalRoot::parse(token)
            .ok_or_else(|| StateError::UnsafePath("Unknown Docker restore root".into()))?;
        if matches!(&logical, LogicalRoot::AppInstallRoot { app_id } if app_id != &manifest.app.app_id)
        {
            return Err(StateError::UnsafePath(
                "Another application's install root".into(),
            ));
        }
        let base = scope
            .logical
            .resolve(&logical)
            .ok_or_else(|| StateError::UnsafePath("Unmapped Docker restore root".into()))?;
        let path = base.join(relative);
        let app_root = runtime_import
            .as_ref()
            .filter(|root| path.starts_with(root))
            .map(|_| session.home.join("Games").join(&manifest.app.display_name))
            .or_else(|| {
                scope
                    .roots
                    .iter()
                    .filter(|root| path.starts_with(&root.path))
                    .min_by_key(|root| root.path.components().count())
                    .map(|root| root.path.clone())
                    .or_else(|| inferred_app_root(session, &manifest.app, &path))
            })
            .ok_or_else(|| {
                StateError::UnsafePath(format!(
                    "Restore path is outside this application's mapped directories: {}",
                    path.display(),
                ))
            })?;
        validate_root(agent, session, &app_root)?;
        if path == app_root || (runtime_import.is_none() && !scope.include(agent, &path, true)) {
            return Err(StateError::UnsafePath(format!(
                "Invalid app-specific download destination: {}",
                path.display(),
            )));
        }

        // Missing paths are permitted only at/below the selected app directory.
        // In particular, never recreate HOME, XDG roots, Games or other shared
        // parents from a source machine's manifest.
        for parent in path.ancestors() {
            match std::fs::symlink_metadata(parent) {
                Ok(meta) if meta.file_type().is_symlink() => {
                    return Err(StateError::UnsafePath(
                        "Docker restore destination contains a symlink".into(),
                    ))
                }
                Ok(meta) if parent != path && !meta.is_dir() => {
                    return Err(StateError::UnsafePath(format!(
                        "Download parent is not a directory: {}",
                        parent.display()
                    )))
                }
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    if !parent.starts_with(&app_root) {
                        return Err(StateError::UnsafePath(format!(
                            "DOWNLOAD_PARENT_REQUIRED: existing user/core directory is missing: {}",
                            parent.display(),
                        )));
                    }
                }
                Err(error) => return Err(error.into()),
            }
        }
        Ok(())
    };
    for file in &manifest.files {
        if file.file_type != "file" || file.symlink_target.is_some() {
            return Err(StateError::UnsafePath(
                "Docker restore supports regular files only".into(),
            ));
        }
        validate(&file.logical_root, &file.relative_path)?;
    }
    for file in &manifest.tombstones {
        validate(&file.logical_root, &file.relative_path)?;
    }
    Ok(scope.logical)
}

/// A legacy complete runtime backup is an archive, not a grant to its source
/// machine's runtime registry/workspaces. Keep its authenticated logical keys
/// intact, but resolve them to an app-specific import tree on this machine.
pub(super) fn legacy_runtime_import_root(
    session: &LogicalSessionPaths,
    manifest: &BundleManifest,
) -> Result<Option<PathBuf>> {
    let paths: Vec<_> = manifest
        .files
        .iter()
        .map(|file| (&file.logical_root, &file.relative_path))
        .chain(
            manifest
                .tombstones
                .iter()
                .map(|file| (&file.logical_root, &file.relative_path)),
        )
        .collect();
    if !paths.iter().any(|(root, path)| {
        root.as_str() == "$XDG_DATA_HOME" && path.starts_with("noland-runtime/workspaces/")
    }) {
        return Ok(None);
    }
    let invalid = || {
        StateError::UnsafePath(
            "Legacy runtime download requires one complete, app-scoped workspace archive".into(),
        )
    };
    if manifest.mode != BackupMode::CompleteApplication
        || !valid_app_directory(&manifest.app.display_name)
    {
        return Err(invalid());
    }
    let mut workspaces = BTreeSet::new();
    let mut registrations = BTreeSet::new();
    let mut data_ids = BTreeSet::new();
    for (token, relative) in &paths {
        if token.as_str() != "$XDG_DATA_HOME" {
            return Err(invalid());
        }
        let parts: Vec<_> = relative.split('/').collect();
        if parts.len() < 3
            || parts[0] != "noland-runtime"
            || parts
                .iter()
                .any(|part| part.is_empty() || matches!(*part, "." | ".."))
            || relative.contains('\\')
            || relative.chars().any(char::is_control)
        {
            return Err(invalid());
        }
        let id = if parts[1] == "apps" && parts.len() == 3 {
            let id = parts[2].strip_suffix(".json").ok_or_else(invalid)?;
            registrations.insert(id.to_owned());
            id
        } else if parts[1] == "workspaces" && parts.len() >= 4 {
            if !(parts[3] == "view" && parts.len() > 4
                || parts.len() == 4 && matches!(parts[3], "manifest.json" | "legacy-import.json"))
            {
                return Err(invalid());
            }
            workspaces.insert(parts[2].to_owned());
            parts[2]
        } else if parts[1] == "app-data" && parts.len() > 3 {
            data_ids.insert(parts[2].to_owned());
            parts[2]
        } else {
            return Err(invalid());
        };
        if Uuid::parse_str(id).is_err() {
            return Err(invalid());
        }
    }
    if workspaces.len() != 1 || registrations != workspaces {
        return Err(invalid());
    }
    let workspace = workspaces.first().expect("one workspace");
    let registration = format!("noland-runtime/apps/{workspace}.json");
    let receipt = format!("noland-runtime/workspaces/{workspace}/manifest.json");
    let source = manifest
        .files
        .iter()
        .find(|f| {
            f.relative_path.starts_with("noland-runtime/app-data/")
                && manifest
                    .app
                    .canonical_executable
                    .as_ref()
                    .is_some_and(|exe| exe.is_absolute() && exe.ends_with(&f.relative_path))
        })
        .ok_or_else(invalid)?;
    let source_id = source.relative_path.split('/').nth(2).ok_or_else(invalid)?;
    if !manifest
        .files
        .iter()
        .any(|f| f.relative_path == registration)
        || !manifest.files.iter().any(|f| f.relative_path == receipt)
        || data_ids.iter().any(|id| id != workspace && id != source_id)
    {
        return Err(invalid());
    }
    Ok(Some(runtime_archive_path(
        session,
        &manifest.app.app_id,
        &manifest.app.display_name,
    )))
}

pub(crate) fn runtime_archive_path(
    session: &LogicalSessionPaths,
    app_id: &AppId,
    name: &str,
) -> PathBuf {
    let app_key = blake3::hash(app_id.as_str().as_bytes())
        .to_hex()
        .to_string();
    session
        .home
        .join("Games")
        .join(name)
        .join("runtime-import")
        .join(app_key)
}

pub(super) fn valid_app_directory(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.contains(['/', '\\'])
        && !name.chars().any(char::is_control)
}

fn inferred_app_root(
    session: &LogicalSessionPaths,
    app: &ManifestApp,
    path: &Path,
) -> Option<PathBuf> {
    // Do not infer scope from arbitrary manifest ancestors or absolute source
    // hints. Only a named app directory directly under a recognized user root
    // is eligible; nonstandard locations still need an explicit local mapping.
    let bases = [
        session.home.clone(),
        session.config.clone(),
        session.data.clone(),
        session.home.join("Games"),
        session.home.join("Documents"),
        session.home.join("Downloads"),
        session.home.join(".config"),
        session.home.join(".local/share"),
        session.home.join(".local/state"),
    ];
    let base = bases
        .iter()
        .filter(|base| path.starts_with(base))
        .max_by_key(|base| base.components().count())?;
    let relative = path.strip_prefix(base).ok()?;
    let mut parts = relative.components();
    let name = parts.next()?.as_os_str().to_str()?;
    if parts.next().is_none() || !valid_app_directory(&app.display_name) {
        return None;
    }
    let normalize = |value: &str| {
        value
            .chars()
            .filter(|c| c.is_alphanumeric())
            .flat_map(char::to_lowercase)
            .collect::<String>()
    };
    let expected = normalize(&app.display_name);
    if expected.is_empty() || normalize(name) != expected {
        return None;
    }
    Some(base.join(name))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::AgentConfig;
    use noland_restore::{RestorePlan, RestoreTarget, RestoreTransaction};
    use std::fs;

    struct Fixture {
        root: PathBuf,
        agent: StateAgent,
        manifest: BundleManifest,
    }

    impl Fixture {
        fn legacy_runtime() -> Self {
            let mut f = Self::new();
            let id = "3796b5f2-e05f-4509-b12b-3424c4d9c324";
            let source = "noland-runtime/app-data/92a039e1-ec55-4d1d-b214-cc70418b11d5/Games/Hookshot/hookshot";
            f.manifest.app.canonical_executable =
                Some(Path::new("/home/old-user/.local/share").join(source));
            f.manifest.files = [
                format!("noland-runtime/app-data/{id}/.config/pulse/cookie"),
                source.into(),
                format!("noland-runtime/apps/{id}.json"),
                format!("noland-runtime/workspaces/{id}/manifest.json"),
                format!("noland-runtime/workspaces/{id}/legacy-import.json"),
                format!("noland-runtime/workspaces/{id}/view/hookshot"),
                format!("noland-runtime/workspaces/{id}/view/user/save/slot.dat"),
            ]
            .iter()
            .map(|path| file("$XDG_DATA_HOME", path))
            .collect();
            f.manifest.tombstones.push(ManifestTombstone {
                logical_root: "$XDG_DATA_HOME".into(),
                relative_path: format!("noland-runtime/workspaces/{id}/view/pipelines.bin.tmp"),
                reason: "deleted".into(),
            });
            f
        }

        fn new() -> Self {
            let root = std::env::current_dir()
                .unwrap()
                .join("target/docker-restore-tests")
                .join(Uuid::new_v4().to_string());
            let mut config = AgentConfig::isolated(root.clone());
            config.docker_session = Some(LogicalSessionPaths {
                home: config.home.clone(),
                config: config.home.join("config"),
                data: config.home.join("data"),
                cache: config.home.join("cache"),
            });
            for parent in ["config", "data", "Games"] {
                fs::create_dir_all(config.home.join(parent)).unwrap();
            }
            let agent = StateAgent::boot(config).unwrap();
            let mut manifest = BundleManifest::new(
                ManifestApp::from(&AppIdentity::new(AppId::desktop("hookshot"), "Hookshot")),
                ManifestSource {
                    instance_id: Uuid::new_v4(),
                    image_id: "different-machine".into(),
                    captured_at: Utc::now(),
                },
                BackupMode::CompleteApplication,
            );
            manifest.files = vec![
                file("$GAMES", "Hookshot/bin/hookshot"),
                file("$XDG_DATA_HOME", "Hookshot/user/save/slot_00/progress.sav"),
            ];
            Self {
                root,
                agent,
                manifest,
            }
        }

        fn plan(&self) -> RestorePlan {
            let restore_id = Uuid::new_v4();
            let staging = self.agent.config.paths.restore_dir(&restore_id.to_string());
            for directory in ["materialized/.chunks", "pre_restore", "logs", "manifest"] {
                fs::create_dir_all(staging.join(directory)).unwrap();
            }
            for file in &self.manifest.files {
                fs::write(
                    staging
                        .join("materialized/.chunks")
                        .join(file.chunks[0].hash.trim_start_matches("blake3:")),
                    b"hookshot",
                )
                .unwrap();
            }
            RestorePlan {
                restore_id,
                staging,
                pack_cache: self.agent.config.paths.cache.join("restore-packs"),
                manifest: self.manifest.clone(),
                mode: RestoreMode::CompleteApplication,
            }
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn file(root: &str, relative: &str) -> ManifestFile {
        let hash = noland_cas::blake3_hex(b"hookshot");
        ManifestFile {
            logical_root: root.into(),
            relative_path: relative.into(),
            source_path_hint: Some("/home/old-user/Games/Hookshot/bin/hookshot".into()),
            file_type: "file".into(),
            size: 8,
            file_hash: hash.clone(),
            chunks: vec![ChunkRef { hash, size: 8 }],
            mode: None,
            mtime_ns: None,
            uid: None,
            gid: None,
            symlink_target: None,
            persistence_class: PersistenceClass::PersistentState,
            semantic_role: SemanticRole::UserState,
            association_confidence: CONF_EXPLICIT,
            shared_app_ids: vec![],
        }
    }

    #[test]
    fn legacy_runtime_download_is_isolated_from_live_runtime_and_preserves_payload() {
        let f = Fixture::legacy_runtime();
        let live = f.agent.config.home.join("data");
        for file in &f.manifest.files {
            let path = live.join(&file.relative_path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, b"live-runtime-must-stay").unwrap();
        }
        let roots = restore_roots(&f.agent, &f.manifest).unwrap();
        let imported = roots.xdg_data_home.as_ref().unwrap();
        assert!(imported.starts_with(f.agent.config.home.join("Games/Hookshot/runtime-import")));
        assert!(!imported.exists(), "preflight is read-only");
        assert_eq!(f.agent.roots.lock().xdg_data_home.as_ref(), Some(&live));
        let plan = f.plan();
        let mut restore = RestoreTransaction::new(&plan, &roots, None);
        restore.publish_to(RestoreTarget::Complete).unwrap();
        restore.commit().unwrap();
        for file in &f.manifest.files {
            assert_eq!(
                fs::read(imported.join(&file.relative_path)).unwrap(),
                b"hookshot"
            );
            assert_eq!(
                fs::read(live.join(&file.relative_path)).unwrap(),
                b"live-runtime-must-stay"
            );
        }
        // Same display name, different identity must never share an import tree.
        let mut other = f.manifest.clone();
        other.app.app_id = AppId::desktop("other");
        assert_ne!(
            restore_roots(&f.agent, &other).unwrap().xdg_data_home,
            roots.xdg_data_home
        );
    }

    #[test]
    fn legacy_runtime_download_rejects_unbound_or_mixed_archives() {
        let f = Fixture::legacy_runtime();
        for index in [1, 2, 3] {
            let mut manifest = f.manifest.clone();
            manifest.files.remove(index);
            assert!(restore_roots(&f.agent, &manifest).is_err());
        }
        for (token, path) in [
            ("$HOME", ".ssh/authorized_keys"),
            ("$XDG_DATA_HOME", "OtherApp/save"),
            (
                "$XDG_DATA_HOME",
                "noland-runtime/app-data/11111111-1111-4111-8111-111111111111/save",
            ),
            (
                "$XDG_DATA_HOME",
                "noland-runtime/workspaces/11111111-1111-4111-8111-111111111111/view/game",
            ),
            (
                "$XDG_DATA_HOME",
                "noland-runtime/workspaces/3796b5f2-e05f-4509-b12b-3424c4d9c324/view/../../escape",
            ),
            (
                "$XDG_DATA_HOME",
                "noland-runtime/workspaces/3796b5f2-e05f-4509-b12b-3424c4d9c324/unrecognized",
            ),
        ] {
            let mut manifest = f.manifest.clone();
            manifest.files.push(file(token, path));
            assert!(restore_roots(&f.agent, &manifest).is_err(), "{path}");
            manifest.files.pop();
            manifest.tombstones.push(ManifestTombstone {
                logical_root: token.into(),
                relative_path: path.into(),
                reason: "deleted".into(),
            });
            assert!(restore_roots(&f.agent, &manifest).is_err(), "{path}");
        }
        let mut personal = f.manifest.clone();
        personal.mode = BackupMode::PersonalState;
        assert!(restore_roots(&f.agent, &personal).is_err());
    }

    #[test]
    fn legacy_runtime_download_requires_core_parent_and_rejects_symlinks() {
        let f = Fixture::legacy_runtime();
        let games = f.agent.config.home.join("Games");
        fs::remove_dir(&games).unwrap();
        assert!(restore_roots(&f.agent, &f.manifest)
            .unwrap_err()
            .to_string()
            .contains("DOWNLOAD_PARENT_REQUIRED"));
        assert!(!games.exists());
        fs::create_dir(&games).unwrap();
        let external = f.root.join("external");
        fs::create_dir(&external).unwrap();
        std::os::unix::fs::symlink(&external, games.join("Hookshot")).unwrap();
        assert!(restore_roots(&f.agent, &f.manifest).is_err());
        assert_eq!(fs::read_dir(external).unwrap().count(), 0);
    }

    #[test]
    fn fresh_download_creates_only_app_suffixes_and_preserves_existing_files() {
        let f = Fixture::new();
        let home = &f.agent.config.home;
        fs::write(home.join("data/unrelated.txt"), b"keep").unwrap();
        assert!(f
            .agent
            .db
            .known_roots(Some(&f.manifest.app.app_id))
            .unwrap()
            .is_empty());
        let roots = restore_roots(&f.agent, &f.manifest).unwrap();
        assert!(
            !home.join("Games/Hookshot").exists(),
            "preflight must not write"
        );
        let plan = f.plan();
        let mut restore = RestoreTransaction::new(&plan, &roots, None);
        restore.publish_to(RestoreTarget::Complete).unwrap();
        restore.commit().unwrap();
        for path in [
            "Games/Hookshot/bin/hookshot",
            "data/Hookshot/user/save/slot_00/progress.sav",
        ] {
            assert_eq!(fs::read(home.join(path)).unwrap(), b"hookshot");
        }
        assert_eq!(fs::read(home.join("data/unrelated.txt")).unwrap(), b"keep");
        assert!(!home.join("old-user").exists());
        // Download inference must not grant upload scope.
        assert!(Scope::load(&f.agent, &f.manifest.app.app_id, f.manifest.mode).is_err());
    }

    #[test]
    fn download_maps_portable_install_root_to_current_user() {
        let mut f = Fixture::new();
        f.manifest.files[0].logical_root = LogicalRoot::AppInstallRoot {
            app_id: f.manifest.app.app_id.clone(),
        }
        .as_token();
        f.manifest.files[0].relative_path = "bin/hookshot".into();
        let roots = restore_roots(&f.agent, &f.manifest).unwrap();
        let plan = f.plan();
        let mut restore = RestoreTransaction::new(&plan, &roots, None);
        restore.publish_to(RestoreTarget::Complete).unwrap();
        restore.commit().unwrap();
        assert_eq!(
            fs::read(f.agent.config.home.join("Games/Hookshot/bin/hookshot")).unwrap(),
            b"hookshot",
        );
    }

    #[test]
    fn missing_core_parent_is_not_recreated() {
        for parent in ["data", "Games", ""] {
            let f = Fixture::new();
            let missing = f.agent.config.home.join(parent);
            fs::remove_dir_all(&missing).unwrap();
            let error = restore_roots(&f.agent, &f.manifest)
                .unwrap_err()
                .to_string();
            assert!(error.contains("DOWNLOAD_PARENT_REQUIRED"), "{error}");
            assert!(!missing.exists());
            assert!(!f.agent.config.home.join("Games/Hookshot").exists());
        }
    }

    #[test]
    fn download_rejects_other_apps_core_files_traversal_and_symlinks() {
        let f = Fixture::new();
        for (root, relative) in [
            ("$XDG_DATA_HOME", "OtherApp/save.dat"),
            ("$HOME", ".ssh/authorized_keys"),
            ("$HOME", ".bashrc"),
            ("$XDG_CONFIG_HOME", "sunshine/sunshine.conf"),
            ("$GAMES", "Hookshot/../OtherApp/file"),
            ("$GAMES", "/home/old-user/Hookshot/file"),
            ("$GAMES", "Hookshot/./file"),
            ("$APP_INSTALL_ROOT:desktop:other-app", "bin/game"),
        ] {
            let mut manifest = f.manifest.clone();
            manifest.files.push(file(root, relative));
            assert!(
                restore_roots(&f.agent, &manifest).is_err(),
                "{root}/{relative}"
            );
            manifest.files.pop();
            manifest.tombstones.push(ManifestTombstone {
                logical_root: root.into(),
                relative_path: relative.into(),
                reason: "deleted".into(),
            });
            assert!(restore_roots(&f.agent, &manifest).is_err());
        }
        let external = f.root.join("external");
        fs::create_dir(&external).unwrap();
        std::os::unix::fs::symlink(&external, f.agent.config.home.join("Games/Hookshot")).unwrap();
        assert!(restore_roots(&f.agent, &f.manifest).is_err());
        assert_eq!(fs::read_dir(&external).unwrap().count(), 0);
        assert!(!f.agent.config.home.join("data/Hookshot").exists());
    }

    #[test]
    fn explicit_mapping_supports_nonstandard_app_directory() {
        let mut f = Fixture::new();
        let identity = AppIdentity::new(f.manifest.app.app_id.clone(), "Hookshot");
        f.agent.db.upsert_app(&identity).unwrap();
        f.agent
            .db
            .add_known_root(
                &identity.app_id,
                "install",
                f.agent
                    .config
                    .home
                    .join("Games/custom-install")
                    .to_str()
                    .unwrap(),
            )
            .unwrap();
        f.manifest.files[0].relative_path = "custom-install/bin/hookshot".into();
        assert!(restore_roots(&f.agent, &f.manifest).is_ok());
    }
}
