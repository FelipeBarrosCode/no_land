use super::*;

/// Resolve portable paths against this machine, allowing only the app-specific
/// suffix to be missing. RestoreTransaction creates that suffix during publication
/// and journals it for rollback; preflight itself never creates directories.
pub(crate) fn restore_roots(
    agent: &StateAgent,
    manifest: &BundleManifest,
) -> Result<LogicalRootMap> {
    let mut scope = Scope::known(agent, &manifest.app.app_id, manifest.mode)?;
    let session = agent.config.docker_session.as_ref().expect("Docker scope");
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
        let app_root = scope
            .roots
            .iter()
            .filter(|root| path.starts_with(&root.path))
            .min_by_key(|root| root.path.components().count())
            .map(|root| root.path.clone())
            .or_else(|| inferred_app_root(session, &manifest.app, &path))
            .ok_or_else(|| {
                StateError::UnsafePath(format!(
                    "Restore path is outside this application's mapped directories: {}",
                    path.display(),
                ))
            })?;
        validate_root(agent, session, &app_root)?;
        if path == app_root || !scope.include(agent, &manifest.app.app_id, &path)? {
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

fn valid_app_directory(name: &str) -> bool {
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
