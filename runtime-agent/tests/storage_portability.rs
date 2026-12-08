use noland_runtime::{
    engine,
    storage::{self, ImportRequest},
    store::{Store, StorePaths},
};
use noland_runtime_contracts::storage::{validate_relative, RuntimeStorageDescription};
use std::{fs, path::Path};

fn store(home: &Path, data: Option<&Path>, state: Option<&Path>) -> Store {
    let paths = StorePaths::resolve(home, data, state).unwrap();
    let store = Store::from_paths(paths);
    store.init().unwrap();
    store
}

fn executable(path: &Path, appimage: bool) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut header = [0; 64];
    header[..4].copy_from_slice(b"\x7fELF");
    header[4] = 2;
    header[5] = 1;
    header[18] = 62;
    if appimage {
        header[8..11].copy_from_slice(b"AI\x02");
    }
    fs::write(path, header).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }
}

#[test]
fn runtime_identity_and_private_roots_survive_registration_on_a_different_home() {
    let source = tempfile::tempdir().unwrap();
    let target = tempfile::tempdir().unwrap();
    let source_store = store(source.path(), None, None);
    let source_install = source.path().join("Games/Fixture");
    let file = source_install.join("bin/fixture");
    executable(&file, false);
    fs::write(source_install.join("asset"), b"level").unwrap();
    let registered = engine::register(&source_store, &file).unwrap();
    let source_data = source_store.data.join("app-data").join(&registered.id);
    fs::create_dir_all(source_data.join(".local/share/fixture")).unwrap();
    fs::write(source_data.join(".local/share/fixture/save"), b"17").unwrap();

    assert!(storage::describe(&source_store, &registered.id)
        .unwrap_err()
        .to_string()
        .contains("INSTALL_ROOT_REQUIRED"));
    let adopted = storage::adopt(&source_store, &registered.id, Some(&source_install)).unwrap();
    assert_eq!(adopted.binding.portable.entry_relative, "bin/fixture");
    assert_eq!(source_store.apps().unwrap().len(), 1); // companion JSON is not an app
    assert_eq!(adopted.binding.data_root, source_data);
    let again = storage::adopt(&source_store, &registered.id, Some(&source_install)).unwrap();
    assert_eq!(adopted.binding, again.binding);
    assert_eq!(
        fs::read(source_data.join(".local/share/fixture/save")).unwrap(),
        b"17"
    );

    let target_store = store(
        target.path(),
        Some(&target.path().join("data")),
        Some(&target.path().join("state")),
    );
    let target_install =
        storage::installation_target(&target_store, &adopted.binding.app_id).unwrap();
    executable(&target_install.join("bin/fixture"), false);
    fs::write(target_install.join("asset"), b"level").unwrap();
    let target_data = target_store.data.join("app-data").join(&registered.id);
    fs::create_dir_all(target_data.join(".local/share/fixture")).unwrap();
    // Simulate files already restored; the import command itself never transfers data.
    fs::copy(
        source_data.join(".local/share/fixture/save"),
        target_data.join(".local/share/fixture/save"),
    )
    .unwrap();
    let portable_json = serde_json::to_vec(&adopted.binding.portable).unwrap();
    assert!(!String::from_utf8_lossy(&portable_json).contains(source.path().to_str().unwrap()));
    for _ in 0..2 {
        let imported = storage::import(
            &target_store,
            ImportRequest {
                portable: serde_json::from_slice(&portable_json).unwrap(),
                install_root: target_install.clone(),
            },
        )
        .unwrap();
        assert_eq!(imported.app_id, adopted.binding.app_id);
        assert_eq!(imported.local_registration_id, registered.id);
    }
    let described = storage::describe(&target_store, &registered.id).unwrap();
    assert_ne!(described.binding.data_root, adopted.binding.data_root);
    assert_eq!(described.roots[2].backing_path, target_data.join(".config"));
    assert_eq!(target_store.apps().unwrap().len(), 1);
    assert_eq!(
        fs::read(target_data.join(".local/share/fixture/save")).unwrap(),
        b"17"
    );
    let app = target_store.app(&registered.id).unwrap();
    assert_eq!(
        storage::launch_binding(&target_store, &app)
            .unwrap()
            .unwrap()
            .install_root,
        target_install.canonicalize().unwrap()
    );
}

#[test]
fn legacy_store_is_retained_and_ambiguity_does_not_merge_stores() {
    let home = tempfile::tempdir().unwrap();
    let legacy = store(home.path(), None, None);
    fs::write(legacy.data.join("sentinel"), b"keep").unwrap();
    let xdg = home.path().join("data");
    let state = home.path().join("state");
    let selected = StorePaths::resolve(home.path(), Some(&xdg), Some(&state)).unwrap();
    assert_eq!(selected.data, legacy.data);
    assert_eq!(selected.state, legacy.state);
    assert!(!xdg.exists());
    fs::create_dir_all(xdg.join("noland-runtime")).unwrap();
    assert!(StorePaths::resolve(home.path(), Some(&xdg), Some(&state))
        .unwrap_err()
        .to_string()
        .contains("STORE_LOCATION_CONFLICT"));
    assert_eq!(fs::read(legacy.data.join("sentinel")).unwrap(), b"keep");
    assert!(StorePaths::resolve(home.path(), Some(Path::new("relative")), None).is_err());
}

#[test]
fn appimage_description_is_read_only_and_selects_only_the_image() {
    let home = tempfile::tempdir().unwrap();
    let store = store(home.path(), None, None);
    let file = home.path().join("Downloads/Fixture.AppImage");
    executable(&file, true);
    fs::write(file.parent().unwrap().join("unrelated"), b"exclude").unwrap();
    let app = engine::register(&store, &file).unwrap();
    let description = storage::describe(&store, &app.id).unwrap();
    assert_eq!(
        description.roots[0].selected_relative.as_deref(),
        Some("Fixture.AppImage")
    );
    assert_eq!(
        fs::read_dir(store.data.join("bindings")).unwrap().count(),
        0
    );
    assert!(!store.data.join("app-data").join(&app.id).exists());
    assert!(description
        .blockers
        .contains(&"RUNTIME_IDENTITY_UNVERIFIED".into()));
    let json = serde_json::to_vec(&description).unwrap();
    let roundtrip: RuntimeStorageDescription = serde_json::from_slice(&json).unwrap();
    assert_eq!(roundtrip.binding, description.binding);
}

#[test]
fn rejects_malicious_paths_versions_and_registration_collisions() {
    for path in [
        "",
        "/",
        "../save",
        "./save",
        "a/../save",
        "a//b",
        "a\\b",
        "x\0y",
    ] {
        assert!(validate_relative(path).is_err(), "{path:?}");
    }
    let home = tempfile::tempdir().unwrap();
    let store = store(home.path(), None, None);
    let file = home.path().join("Downloads/Game.AppImage");
    executable(&file, true);
    let app = engine::register(&store, &file).unwrap();
    let description = storage::adopt(&store, &app.id, None).unwrap();
    let before = fs::read(store.data.join("apps").join(format!("{}.json", app.id))).unwrap();
    let mut unsupported = description.binding.portable.clone();
    unsupported.version = 900;
    assert!(storage::import(
        &store,
        ImportRequest {
            portable: unsupported,
            install_root: file.parent().unwrap().into()
        }
    )
    .is_err());
    let other = home.path().join("Other");
    executable(&other.join("Game.AppImage"), true);
    assert!(storage::import(
        &store,
        ImportRequest {
            portable: description.binding.portable,
            install_root: other
        }
    )
    .is_err());
    assert_eq!(
        before,
        fs::read(store.data.join("apps").join(format!("{}.json", app.id))).unwrap()
    );
}

#[cfg(unix)]
#[test]
fn imported_executable_cannot_escape_via_parent_symlink() {
    let home = tempfile::tempdir().unwrap();
    let store = store(home.path(), None, None);
    let file = home.path().join("Source/bin/game");
    executable(&file, false);
    let app = engine::register(&store, &file).unwrap();
    let description = storage::adopt(&store, &app.id, Some(&home.path().join("Source"))).unwrap();
    let dest = home.path().join("Target");
    fs::create_dir(&dest).unwrap();
    std::os::unix::fs::symlink(file.parent().unwrap(), dest.join("bin")).unwrap();
    assert!(storage::import(
        &store,
        ImportRequest {
            portable: description.binding.portable,
            install_root: dest
        }
    )
    .is_err());
}

#[test]
fn cli_adoption_and_description_use_the_same_xdg_store() {
    use std::process::Command;
    let home = tempfile::tempdir().unwrap();
    let data = home.path().join("data");
    let state = home.path().join("state");
    let file = home.path().join("Games/Fixture/bin/fixture");
    executable(&file, false);
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_noland-runtime"))
            .env("HOME", home.path())
            .env("XDG_DATA_HOME", &data)
            .env("XDG_STATE_HOME", &state)
            .env_remove("XDG_CONFIG_HOME")
            .args(args)
            .output()
            .unwrap()
    };
    let registration = run(&["register", "--file", file.to_str().unwrap()]);
    assert!(
        registration.status.success(),
        "{}",
        String::from_utf8_lossy(&registration.stderr)
    );
    let app: serde_json::Value = serde_json::from_slice(&registration.stdout).unwrap();
    let id = app["id"].as_str().unwrap();
    let installation = home.path().join("Games/Fixture");
    let adopted = run(&[
        "storage",
        "adopt",
        "--app-id",
        id,
        "--install-root",
        installation.to_str().unwrap(),
    ]);
    assert!(
        adopted.status.success(),
        "{}",
        String::from_utf8_lossy(&adopted.stderr)
    );
    let described = run(&["storage", "describe", "--app-id", id, "--json"]);
    assert!(
        described.status.success(),
        "{}",
        String::from_utf8_lossy(&described.stderr)
    );
    let value: RuntimeStorageDescription = serde_json::from_slice(&described.stdout).unwrap();
    assert_eq!(
        value.binding.data_root,
        data.join("noland-runtime/app-data").join(id)
    );
    assert!(!home.path().join(".local").exists());
}

#[test]
fn launch_does_not_silently_substitute_an_unverified_runtime() {
    let home = tempfile::tempdir().unwrap();
    let store = store(home.path(), None, None);
    let file = home.path().join("Downloads/Game.AppImage");
    executable(&file, true);
    let app = engine::register(&store, &file).unwrap();
    let mut value = storage::adopt(&store, &app.id, None).unwrap().binding;
    value.portable.runtime.image_content_digest = Some("ab".repeat(32));
    noland_runtime::store::atomic_json(
        &store.data.join("bindings").join(format!("{}.json", app.id)),
        &value,
    )
    .unwrap();
    assert!(storage::launch_binding(&store, &app)
        .unwrap_err()
        .to_string()
        .contains("RUNTIME_IDENTITY_UNVERIFIED"));
}
