//! Docker inventory discovery. Metadata visibility is independent of whether a
//! complete, portable upload scope has already been established for the app.
use noland_state_core::*;
use serde::Deserialize;
use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
};
use uuid::Uuid;

use crate::{desktop::parse_container_desktop_entry, DiscoveryScan};

pub fn discover_container(home: &Path, data: &Path) -> DiscoveryScan {
    discover_in(
        home,
        &[
            data.join("applications"),
            home.join(".local/share/applications"),
            PathBuf::from("/usr/local/share/applications"),
            PathBuf::from("/usr/share/applications"),
        ],
        &[
            data.join("noland-runtime/apps"),
            home.join(".local/share/noland-runtime/apps"),
        ],
    )
}

fn discover_in(home: &Path, directories: &[PathBuf], registrations: &[PathBuf]) -> DiscoveryScan {
    let mut seen = BTreeSet::new();
    let mut desktop = Vec::new();
    for directory in directories {
        let Ok(entries) = fs::read_dir(directory) else {
            continue;
        };
        let mut paths = entries
            .filter_map(|entry| entry.ok().map(|entry| entry.path()))
            .collect::<Vec<_>>();
        paths.sort();
        for path in paths {
            if path.extension().and_then(|extension| extension.to_str()) != Some("desktop") {
                continue;
            }
            // User overrides (including Hidden=true) take precedence over the
            // base image. Duplicate launcher IDs must not conceal the real app.
            if !seen.insert(path.file_name().unwrap().to_owned()) {
                continue;
            }
            let Some(mut entry) = parse_container_desktop_entry(&path) else {
                continue;
            };
            if let Some(name) = entry.name.strip_suffix(" (PRoot compatibility)") {
                entry.name = name.to_owned();
            }
            let identity = entry.to_identity();
            if crate::is_backup_candidate(&identity) {
                desktop.push(identity);
            }
        }
    }
    let mut scan = crate::discover_with_desktops(home, desktop);
    // Runtime UUIDs are portable identity, not No Land infrastructure markers.
    // Registration paths are inventory only: no roots are authorized here.
    let mut seen_runtime = BTreeSet::new();
    for directory in registrations {
        let Ok(entries) = fs::read_dir(directory) else {
            continue;
        };
        for entry in entries.flatten().take(10_000) {
            let path = entry.path();
            let Some(id) = path
                .file_stem()
                .and_then(|name| name.to_str())
                .and_then(|name| Uuid::parse_str(name).ok())
            else {
                continue;
            };
            if path.extension().and_then(|name| name.to_str()) != Some("json")
                || !fs::symlink_metadata(&path).is_ok_and(|m| m.is_file() && m.len() <= 64 * 1024)
            {
                continue;
            }
            let registration = fs::read(&path)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<Registration>(&bytes).ok());
            let Some(registration) = registration else {
                continue;
            };
            if registration.id != id
                || registration.name.trim().is_empty()
                || !registration.file.is_absolute()
                || !seen_runtime.insert(id)
            {
                continue;
            }
            let mut identity =
                AppIdentity::new(AppId(format!("noland:runtime:{id}")), registration.name);
            identity.canonical_executable = Some(registration.file);
            identity.launcher = Some(if registration.appimage {
                LauncherKind::AppImage
            } else {
                LauncherKind::Native
            });
            identity.identity_confidence = CONF_EXPLICIT;
            scan.apps.push(identity);
        }
    }
    scan
}

#[derive(Deserialize)]
struct Registration {
    id: Uuid,
    name: String,
    file: PathBuf,
    #[serde(default)]
    appimage: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn container_inventory_handles_wrappers_xdg_overrides_and_runtime_ids() {
        let root = std::env::temp_dir().join(format!("docker-inventory-{}", Uuid::new_v4()));
        let data = root.join("data/applications");
        let system = root.join("system-applications");
        let registrations = root.join("data/noland-runtime/apps");
        for path in [&data, &system, &registrations] {
            fs::create_dir_all(path).unwrap();
        }
        fs::write(
            system.join("game.desktop"),
            "[Desktop Entry]\nName=Game\nExec=vglrun /opt/Game/bin/game %U\n",
        )
        .unwrap();
        fs::write(data.join("game.desktop"), "[Desktop Entry]\nName=Game (PRoot compatibility)\nExec=/usr/bin/python3 -I -B /opt/noland/runtime/managed-app-runtime.py exec -- /opt/Game/bin/game %U\n").unwrap();
        fs::write(
            system.join("hidden.desktop"),
            "[Desktop Entry]\nName=Hidden\nExec=/opt/hidden\n",
        )
        .unwrap();
        fs::write(
            data.join("hidden.desktop"),
            "[Desktop Entry]\nHidden=true\n",
        )
        .unwrap();
        fs::write(
            system.join("blender.desktop"),
            "[Desktop Entry]\nName=Blender\nExec=vglrun /usr/bin/blender %f\n",
        )
        .unwrap();
        fs::write(
            system.join("shell.desktop"),
            "[Desktop Entry]\nName=Shell app\nExec=sh -c 'touch /tmp/not-executed'\n",
        )
        .unwrap();
        let id = Uuid::new_v4();
        fs::write(
            registrations.join(format!("{id}.json")),
            serde_json::to_vec(&serde_json::json!({
                "id":id,"name":"Registered Game","file":"/opt/Game/bin/game","appimage":false,
            }))
            .unwrap(),
        )
        .unwrap();
        let scan = discover_in(&root, &[data, system], &[registrations]);
        let game = scan
            .apps
            .iter()
            .find(|app| app.app_id == AppId::desktop("game"))
            .unwrap();
        assert_eq!(game.display_name, "Game");
        assert_eq!(
            game.canonical_executable.as_deref(),
            Some(Path::new("/opt/Game/bin/game"))
        );
        assert_eq!(
            scan.apps
                .iter()
                .filter(|app| app.app_id == game.app_id)
                .count(),
            1
        );
        assert!(scan
            .apps
            .iter()
            .any(|app| app.app_id == AppId::desktop("blender")
                && app.canonical_executable.as_deref() == Some(Path::new("/usr/bin/blender"))));
        assert!(!scan
            .apps
            .iter()
            .any(|app| app.app_id == AppId::desktop("hidden")));
        assert!(scan
            .apps
            .iter()
            .any(|app| app.app_id.as_str() == format!("noland:runtime:{id}")));
        fs::remove_dir_all(root).unwrap();
    }
}
