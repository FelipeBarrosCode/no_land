use anyhow::{bail, Context, Result};
use fs2::FileExt;
use serde::{de::DeserializeOwned, Deserialize, Serialize};
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::{
    fs::{self, File, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
};

#[derive(Clone)]
pub struct Store {
    pub data: PathBuf,
    pub state: PathBuf,
    system_images: bool,
}

pub struct StoreLock(File);

impl Drop for StoreLock {
    fn drop(&mut self) {
        // On Unix a child can briefly retain the open file description between
        // fork and exec. Unlock now rather than waiting for its copy to close.
        let _ = FileExt::unlock(&self.0);
    }
}

/// Resolves both directories together so a legacy application's private home is
/// not silently replaced by an empty XDG store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorePaths {
    pub data: PathBuf,
    pub state: PathBuf,
}

impl StorePaths {
    pub fn resolve(home: &Path, data: Option<&Path>, state: Option<&Path>) -> Result<Self> {
        for path in [Some(home), data, state].into_iter().flatten() {
            anyhow::ensure!(
                path.is_absolute()
                    && !path
                        .components()
                        .any(|c| matches!(c, std::path::Component::ParentDir)),
                "Runtime store paths must be absolute without parent traversal"
            );
        }
        let legacy = Self {
            data: home.join(".local/share/noland-runtime"),
            state: home.join(".local/state/noland-runtime"),
        };
        let xdg = Self {
            data: data
                .map(|p| p.join("noland-runtime"))
                .unwrap_or_else(|| legacy.data.clone()),
            state: state
                .map(|p| p.join("noland-runtime"))
                .unwrap_or_else(|| legacy.state.clone()),
        };
        let mut legacy_present = false;
        let mut xdg_present = false;
        for (old, new) in [(&legacy.data, &xdg.data), (&legacy.state, &xdg.state)] {
            if old != new {
                legacy_present |= path_present(old)?;
                xdg_present |= path_present(new)?;
            }
        }
        anyhow::ensure!(
            !(legacy_present && xdg_present),
            "STORE_LOCATION_CONFLICT: both legacy and XDG runtime stores exist"
        );
        Ok(if legacy_present { legacy } else { xdg })
    }

    pub fn from_env() -> Result<Self> {
        let home = PathBuf::from(std::env::var_os("HOME").context("HOME is required")?);
        let data = xdg_path("XDG_DATA_HOME");
        let state = xdg_path("XDG_STATE_HOME");
        Self::resolve(&home, data.as_deref(), state.as_deref())
    }
}

pub fn xdg_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
}

fn path_present(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            anyhow::ensure!(
                metadata.is_dir() && !metadata.file_type().is_symlink(),
                "Runtime store must be a directory, not a symlink"
            );
            Ok(true)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct App {
    pub id: String,
    pub name: String,
    pub file: PathBuf,
    pub profile: String,
    pub appimage: bool,
    /// Missing fields keep legacy records unchanged.
    #[serde(default)]
    pub writable_app: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub writable_paths: Vec<String>,
}

#[derive(Default, Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Activation {
    pub current: Option<String>,
    pub previous: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Progress {
    pub phase: String,
    pub message: String,
    pub error: Option<String>,
}

impl Store {
    /// An explicitly selected store does not borrow the machine's active image.
    /// Useful when inspecting/importing another store during portability work.
    pub fn from_paths(paths: StorePaths) -> Self {
        Self {
            data: paths.data,
            state: paths.state,
            system_images: false,
        }
    }
    pub fn open() -> Result<Self> {
        let store = Self::inspect()?;
        store.init()?;
        Ok(store)
    }
    /// Status/describe must not create directories or change permissions.
    pub fn inspect() -> Result<Self> {
        let paths = StorePaths::from_env()?;
        for path in [&paths.data, &paths.state] {
            path_present(path)?;
        }
        Ok(Self {
            data: paths.data,
            state: paths.state,
            system_images: true,
        })
    }
    pub fn init(&self) -> Result<()> {
        for dir in [
            self.data.clone(),
            self.state.clone(),
            self.data.join("images"),
            self.data.join("apps"),
            self.data.join("cache"),
            self.data.join("app-data"),
            self.data.join("bindings"),
            self.data.join("installations"),
        ] {
            private_dir(&dir)?;
        }
        Ok(())
    }
    pub fn lock(&self) -> Result<StoreLock> {
        let f = private_file(&self.state.join("install.lock"))?;
        f.try_lock_exclusive()
            .context("Another runtime operation is active")?;
        Ok(StoreLock(f))
    }
    pub fn activation(&self) -> Result<Activation> {
        let mut activation: Activation = read_or_default(&self.data.join("activation.json"))?;
        if activation.current.is_none() && self.system_images {
            if let Some(system) = system_image()? {
                activation.current = Some(system.id);
                activation.previous = system.previous;
            }
        }
        Ok(activation)
    }
    pub fn progress(&self, phase: &str, message: &str, error: Option<String>) -> Result<()> {
        atomic_json(
            &self.state.join("progress.json"),
            &Progress {
                phase: phase.into(),
                message: message.into(),
                error,
            },
        )
    }
    pub fn cancelled(&self) -> Result<()> {
        if self.state.join("cancel").exists() {
            bail!("Installation cancelled; retry will reuse the partial download");
        }
        Ok(())
    }
    pub fn apps(&self) -> Result<Vec<App>> {
        let mut apps = Vec::new();
        let entries = match fs::read_dir(self.data.join("apps")) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(apps),
            Err(error) => return Err(error.into()),
        };
        for entry in entries {
            let path = entry?.path();
            if path.extension().and_then(|v| v.to_str()) == Some("json") {
                apps.push(read_json(&path)?);
            }
        }
        apps.sort_by(|a: &App, b| a.name.cmp(&b.name));
        Ok(apps)
    }
    pub fn app(&self, id: &str) -> Result<App> {
        anyhow::ensure!(crate::valid_id(id), "Invalid app ID");
        let app: App = read_json(&self.data.join("apps").join(format!("{id}.json")))?;
        anyhow::ensure!(
            app.id == id && app.profile == crate::PROFILE,
            "Invalid app record"
        );
        Ok(app)
    }
    pub fn root(&self) -> Result<PathBuf> {
        let id = self
            .activation()?
            .current
            .context("Runtime is not installed")?;
        self.root_for_id(&id)
    }

    pub fn root_for_id(&self, id: &str) -> Result<PathBuf> {
        anyhow::ensure!(crate::valid_id(id), "Invalid runtime ID");
        let user_image = self.data.join("images").join(id);
        if user_image.is_dir() {
            return Ok(user_image);
        }
        // Updated system images remain immutable and available for user-level
        // rollback after the global default receipt has advanced.
        let root = Path::new("/opt/noland/runtime/images").join(id);
        if self.system_images && id.starts_with("ubuntu24-") && protected_system_root(&root) {
            crate::artifact::validate_root(&root)?;
            return Ok(root);
        }
        anyhow::bail!("Runtime image is unavailable; resume Provisioning to repair it")
    }
}

fn protected_system_root(root: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        for path in [
            Path::new("/opt"),
            Path::new("/opt/noland"),
            Path::new("/opt/noland/runtime"),
            Path::new("/opt/noland/runtime/images"),
            root,
        ] {
            let Ok(meta) = fs::symlink_metadata(path) else {
                return false;
            };
            if !meta.is_dir() || meta.uid() != 0 || meta.mode() & 0o022 != 0 {
                return false;
            }
        }
        let marker = root.join("etc/noland-runtime-complete");
        let Ok(meta) = fs::symlink_metadata(&marker) else {
            return false;
        };
        meta.is_file() && meta.uid() == 0 && meta.mode() & 0o022 == 0
    }
    #[cfg(not(unix))]
    {
        let _ = root;
        false
    }
}

// The image is built on the cloud PC during provisioning, not downloaded from
// a separately signed No Land release. Apps still run with the desktop UID.
struct SystemImage {
    id: String,
    previous: Option<String>,
}

fn system_image() -> Result<Option<SystemImage>> {
    let path = Path::new("/etc/noland-runtime/image.json");
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        anyhow::ensure!(
            meta.uid() == 0 && meta.mode() & 0o022 == 0 && meta.is_file(),
            "Provisioned runtime configuration must be root-owned and not writable by applications"
        );
    }
    let value: serde_json::Value = read_json(path)?;
    anyhow::ensure!(
        value.get("profile").and_then(|v| v.as_str()) == Some(crate::PROFILE),
        "Unsupported provisioned runtime profile"
    );
    let id = value
        .get("id")
        .and_then(|v| v.as_str())
        .context("Missing runtime image ID")?;
    anyhow::ensure!(crate::valid_id(id), "Invalid provisioned runtime ID");
    let root = Path::new("/opt/noland/runtime/images").join(id);
    crate::artifact::validate_root(&root)?;
    let previous = value
        .get("previousId")
        .and_then(|value| value.as_str())
        .filter(|previous| crate::valid_id(previous) && *previous != id)
        .map(str::to_owned);
    Ok(Some(SystemImage {
        id: id.into(),
        previous,
    }))
}

pub fn private_dir(path: &Path) -> Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    builder.mode(0o700);
    builder.create(path)?;
    anyhow::ensure!(
        !fs::symlink_metadata(path)?.file_type().is_symlink(),
        "Private directory must not be a symlink"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        anyhow::ensure!(
            fs::metadata(path)?.uid() == unsafe { libc::geteuid() },
            "Private directory has a different owner"
        );
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}
pub fn private_file(path: &Path) -> Result<File> {
    let mut options = OpenOptions::new();
    options.create(true).read(true).write(true);
    #[cfg(unix)]
    options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    Ok(options.open(path)?)
}
pub fn atomic_json(path: &Path, value: &impl Serialize) -> Result<()> {
    let temp = path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
    let mut f = private_file(&temp)?;
    f.write_all(&serde_json::to_vec_pretty(value)?)?;
    f.sync_all()?;
    fs::rename(temp, path)?;
    File::open(path.parent().context("Missing parent")?)?.sync_all()?;
    Ok(())
}
pub fn read_json<T: DeserializeOwned>(path: &Path) -> Result<T> {
    Ok(serde_json::from_slice(&fs::read(path)?)?)
}
pub fn read_or_default<T: DeserializeOwned + Default>(path: &Path) -> Result<T> {
    match fs::read(path) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(T::default()),
        Err(e) => Err(e.into()),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn store_lock_releases_while_an_inherited_descriptor_is_open() {
        let home = tempfile::tempdir().unwrap();
        let store = Store::from_paths(StorePaths::resolve(home.path(), None, None).unwrap());
        store.init().unwrap();
        let lock = store.lock().unwrap();
        let inherited_descriptor = lock.0.try_clone().unwrap();
        assert!(store.lock().is_err());
        drop(lock);
        let next_lock = store.lock().unwrap();
        drop(inherited_descriptor);
        assert!(store.lock().is_err());
        drop(next_lock);
    }
}
