use crate::{
    artifact,
    session::{clean_command, Session},
    store::{atomic_json, private_dir, read_json, App, Progress, Store},
    PROFILE,
};
use anyhow::{bail, Context, Result};
use serde::Serialize;
use std::{
    collections::BTreeMap,
    fs,
    io::Read,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Check {
    pub name: String,
    pub ok: bool,
    pub detail: String,
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Status {
    pub installed: bool,
    pub profile: String,
    pub runtime_id: Option<String>,
    pub previous_id: Option<String>,
    pub compatibility: String,
    pub progress: Option<Progress>,
    pub apps: Vec<App>,
    pub desktop_files: Vec<String>,
    pub checks: Vec<Check>,
}

pub fn status(store: &Store) -> Result<Status> {
    let activation = store.activation()?;
    let apps = store.apps()?;
    let desktop_files = apps
        .iter()
        .filter(|app| desktop_access(store, &app.id))
        .map(|app| app.id.clone())
        .collect();
    Ok(Status {
        installed: activation.current.is_some(),
        profile: PROFILE.into(),
        runtime_id: activation.current,
        previous_id: activation.previous,
        compatibility: "unvalidated".into(),
        progress: if store.state.join("progress.json").exists() {
            Some(read_json(&store.state.join("progress.json"))?)
        } else {
            None
        },
        apps,
        desktop_files,
        checks: Vec::new(),
    })
}

// Local permission, deliberately outside the portable registration/app-data.
fn desktop_access(store: &Store, id: &str) -> bool {
    crate::valid_id(id)
        && read_json::<bool>(&store.state.join(format!("desktop-files-{id}.json"))).unwrap_or(false)
}

pub fn set_desktop_files(store: &Store, id: &str, enabled: bool) -> Result<bool> {
    store.app(id)?;
    atomic_json(
        &store.state.join(format!("desktop-files-{id}.json")),
        &enabled,
    )?;
    Ok(enabled)
}

struct DesktopFiles {
    home: String,
    mounts: Vec<(PathBuf, PathBuf)>,
}

impl DesktopFiles {
    fn new(home: &Path) -> Result<Self> {
        anyhow::ensure!(
            home.is_absolute() && home.is_dir() && home.parent().is_some(),
            "Invalid desktop home"
        );
        let guest =
            if home.parent() == Some(Path::new("/home")) && home != Path::new("/home/runtime") {
                home.to_str().context("Invalid desktop home")?
            } else {
                "/home/desktop"
            };
        anyhow::ensure!(!guest.contains([':', '\n', '\r']), "Invalid desktop home");
        let mut mounts = vec![(home.to_owned(), PathBuf::from(guest))];
        // Keep the guest OS, device and process namespaces. Expose the desktop's
        // disk directories under /run/host, and common library mounts in place.
        for item in fs::read_dir("/")? {
            let item = item?;
            let path = item.path();
            if !item.file_type()?.is_dir()
                || fs::read_dir(&path).is_err()
                || matches!(
                    path.to_str(),
                    Some("/proc" | "/sys" | "/dev" | "/run" | "/tmp")
                )
            {
                continue;
            }
            mounts.push((path.clone(), Path::new("/run/host").join(item.file_name())));
            if matches!(path.to_str(), Some("/mnt" | "/media" | "/srv")) {
                mounts.push((path.clone(), path));
            }
        }
        Ok(Self {
            home: guest.into(),
            mounts,
        })
    }
}

pub fn register(store: &Store, file: &Path) -> Result<App> {
    register_selected(store, file, false)
}

pub fn register_selected(store: &Store, file: &Path, make_executable: bool) -> Result<App> {
    let _lock = store.lock()?;
    let file = file.canonicalize().context("Application file not found")?;
    anyhow::ensure!(
        !file.to_string_lossy().contains(['\n', '\r', '\0']),
        "Application path contains control characters"
    );
    let mut header = [0; 16];
    fs::File::open(&file)?.read_exact(&mut header)?;
    anyhow::ensure!(
        &header[..4] == b"\x7fELF" && header[4] == 2 && header[5] == 1,
        "Select a 64-bit Linux ELF executable or AppImage, not a Windows/Steam game"
    );
    let mut machine = [0; 20];
    fs::File::open(&file)?.read_exact(&mut machine)?;
    anyhow::ensure!(
        machine[18..20] == [62, 0],
        "Only x86-64 applications are supported"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if make_executable {
            // Only after ELF/architecture validation and explicit user approval.
            let permissions = fs::metadata(&file)?.permissions().mode();
            if permissions & 0o100 == 0 {
                fs::set_permissions(&file, fs::Permissions::from_mode(permissions | 0o100))?;
            }
        }
        anyhow::ensure!(
            fs::metadata(&file)?.permissions().mode() & 0o111 != 0,
            "Mark the selected application executable first"
        );
    }
    let appimage = &header[8..11] == b"AI\x02";
    if let Some(app) = store.apps()?.into_iter().find(|a| a.file == file) {
        return Ok(app);
    }
    let app = App {
        id: uuid::Uuid::new_v4().to_string(),
        name: file
            .file_stem()
            .context("Missing application name")?
            .to_string_lossy()
            .into(),
        file,
        profile: PROFILE.into(),
        appimage,
        writable_app: true,
        writable_paths: Vec::new(),
    };
    atomic_json(
        &store.data.join("apps").join(format!("{}.json", app.id)),
        &app,
    )?;
    Ok(app)
}

struct Gpu {
    libraries: BTreeMap<String, PathBuf>,
    devices: Vec<PathBuf>,
    directory: PathBuf,
}

fn is_nvidia_runtime_library(name: &str) -> bool {
    // nvidia-settings' GTK2/GTK3 UI libraries are not graphics drivers. Pulling
    // them in drags the parent's obsolete GTK/PCRE ABI into a modern image.
    (name.starts_with("libnvidia-")
        && !name.starts_with("libnvidia-gtk")
        && !name.starts_with("libnvidia-pkcs11.so"))
        || [
            "libGLX_nvidia.so",
            "libEGL_nvidia.so",
            "libGLESv1_CM_nvidia.so",
            "libGLESv2_nvidia.so",
            "libcuda.so",
            "libnvcuvid.so",
        ]
        .iter()
        .any(|prefix| name.starts_with(prefix))
}

impl Gpu {
    fn discover(session: &Session) -> Result<Self> {
        anyhow::ensure!(
            session.descriptor.driver_identity.is_some(),
            "NVIDIA driver identity unavailable; non-NVIDIA profiles are not yet supported"
        );
        let output = clean_command("ldconfig").arg("-p").output()?;
        anyhow::ensure!(
            output.status.success(),
            "Cannot inspect parent driver libraries"
        );
        let mut libraries = BTreeMap::new();
        for line in String::from_utf8_lossy(&output.stdout).lines() {
            let Some((left, right)) = line.split_once(" => ") else {
                continue;
            };
            if !left.contains("x86-64") {
                continue;
            }
            let Some(name) = left.split_whitespace().next() else {
                continue;
            };
            if is_nvidia_runtime_library(name) {
                let path = PathBuf::from(right.trim()).canonicalize()?;
                anyhow::ensure!(path.is_file(), "Missing driver component");
                libraries.insert(name.to_string(), path);
            }
        }
        anyhow::ensure!(libraries.contains_key("libGLX_nvidia.so.0") && libraries.contains_key("libEGL_nvidia.so.0"), "Graphics driver injection is missing; request graphics/display capabilities when recreating the instance (do not replace its driver)");
        let mut devices = Vec::new();
        for entry in fs::read_dir("/dev")? {
            let path = entry?.path();
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            if name.starts_with("nvidia")
                && (name[6..].chars().all(|c| c.is_ascii_digit())
                    || matches!(
                        &*name,
                        "nvidiactl" | "nvidia-modeset" | "nvidia-uvm" | "nvidia-uvm-tools"
                    ))
            {
                devices.push(path);
            }
        }
        if Path::new("/dev/dri").is_dir() {
            for entry in fs::read_dir("/dev/dri")? {
                let path = entry?.path();
                if path
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .starts_with("renderD")
                {
                    devices.push(path);
                }
            }
        }
        anyhow::ensure!(
            !devices.is_empty(),
            "No NVIDIA graphics devices are available"
        );
        let directory = session.dir.join("driver");
        private_dir(&directory)?;
        for (name, path) in &libraries {
            // Machine-local bindings only; never put the parent's entire library tree in the guest.
            fs::copy(path, directory.join(name))?;
        }
        atomic_json(
            &directory.join("egl.json"),
            &driver_manifest(
                &[
                    "/usr/share/glvnd/egl_vendor.d/10_nvidia.json",
                    "/etc/glvnd/egl_vendor.d/10_nvidia.json",
                ],
                &libraries,
            )?,
        )?;
        atomic_json(
            &directory.join("vulkan.json"),
            &driver_manifest(
                &[
                    "/etc/vulkan/icd.d/nvidia_icd.json",
                    "/usr/share/vulkan/icd.d/nvidia_icd.json",
                ],
                &libraries,
            )?,
        )?;
        Ok(Self {
            libraries,
            devices,
            directory,
        })
    }
    fn validate_dependencies(&self, root: &Path) -> Result<()> {
        for path in self.libraries.values() {
            let output = clean_command("ldd").arg(path).output()?;
            anyhow::ensure!(
                output.status.success(),
                "Could not inspect NVIDIA dependency closure"
            );
            for line in String::from_utf8_lossy(&output.stdout).lines() {
                let Some((left, right)) = line.split_once("=>") else {
                    continue;
                };
                let name = left.trim();
                anyhow::ensure!(
                    !right.contains("not found"),
                    "Parent NVIDIA dependency is missing: {name}"
                );
                if !self.libraries.contains_key(name) {
                    anyhow::ensure!(["usr/lib/x86_64-linux-gnu", "lib/x86_64-linux-gnu"].iter().any(|dir| root.join(dir).join(name).exists()), "Runtime lacks NVIDIA dependency {name}; rebuild the image instead of importing the parent libc");
                }
            }
        }
        Ok(())
    }
}

fn driver_manifest(
    paths: &[&str],
    libraries: &BTreeMap<String, PathBuf>,
) -> Result<serde_json::Value> {
    let path = paths.iter().find(|p| Path::new(p).is_file()).context("NVIDIA vendor manifest is missing; request graphics/display driver injection when recreating the parent instance")?;
    let mut manifest: serde_json::Value = read_json(Path::new(path))?;
    let library = manifest
        .pointer("/ICD/library_path")
        .and_then(|v| v.as_str())
        .context("NVIDIA manifest has no library path")?;
    let basename = Path::new(library)
        .file_name()
        .and_then(|s| s.to_str())
        .context("Invalid NVIDIA manifest library path")?;
    let name = if libraries.contains_key(basename) {
        basename.to_string()
    } else {
        let canonical = Path::new(library)
            .canonicalize()
            .context("NVIDIA manifest references an unavailable absolute library")?;
        libraries
            .iter()
            .find(|(_, value)| **value == canonical)
            .map(|(key, _)| key.clone())
            .context("NVIDIA manifest library is outside the curated driver closure")?
    };
    manifest["ICD"]["library_path"] = format!("/opt/noland-driver/{name}").into();
    // Preserve the provider's file format/API version; never invent driver capabilities.
    Ok(manifest)
}

fn bind_input_devices(command: &mut Command, input: &Path, udev: &Path, sys: &Path) {
    // Bind the directory, not individual event/js nodes, so controllers added
    // after launch remain visible. Parent device permissions still apply.
    if input.is_dir() {
        command.arg("--dev-bind").arg(input).arg("/dev/input");
        // SDL/libudev use the parent's device properties to classify gamepads.
        if udev.is_dir() {
            command.arg("--ro-bind").arg(udev).arg("/run/udev");
        }
        // udev resolves /sys/class/input symlinks into /sys/devices and looks
        // up device numbers under /sys/dev/char. Keep that tree consistent.
        if sys.is_dir() {
            command.arg("--ro-bind").arg(sys).arg("/sys");
        }
    }
}

fn bind_gpu_devices(command: &mut Command, devices: &[PathBuf]) {
    // Direct access to every GPU node the parent grants us. No GPU scheduler,
    // VRAM quota, power/clock adjustment, or software-rendering layer is added.
    for device in devices {
        command.arg("--dev-bind").arg(device).arg(device);
    }
}

fn bwrap(
    store: &Store,
    session: &Session,
    gpu: &Gpu,
    data: &Path,
    app_directory: &Path,
) -> Result<Command> {
    bwrap_with_view(
        store,
        session,
        gpu,
        data,
        app_directory,
        AppView::ReadOnly,
        None,
    )
}

#[derive(Clone, Copy)]
enum AppView<'a> {
    ReadOnly,
    Selected(&'a App, &'a Path),
    Writable,
}

fn bwrap_with_view(
    store: &Store,
    session: &Session,
    gpu: &Gpu,
    data: &Path,
    app_directory: &Path,
    view: AppView<'_>,
    launch_id: Option<&str>,
) -> Result<Command> {
    let root = store.root()?;
    artifact::validate_root(&root)?;
    gpu.validate_dependencies(&root)?;
    anyhow::ensure!(
        session.x_socket.exists(),
        "Existing No Land X11 socket is missing"
    );
    let d = &session.descriptor;
    let desktop = launch_id
        .filter(|id| desktop_access(store, id))
        .map(|_| DesktopFiles::new(&d.home))
        .transpose()?;
    let guest_home = desktop
        .as_ref()
        .map_or("/home/runtime", |files| files.home.as_str());
    let run = session.dir.join("run");
    private_dir(&run)?;
    // getpwuid/getgrgid inside the userspace must describe the real desktop UID,
    // not the image's build-time account (or PRoot's fake root).
    let passwd = fs::read_to_string(root.join("etc/passwd"))?;
    let passwd = passwd
        .lines()
        .filter(|line| {
            let parts = line.split(':').collect::<Vec<_>>();
            parts.first() != Some(&d.user.as_str())
                && parts.get(2).and_then(|s| s.parse::<u32>().ok()) != Some(d.uid)
        })
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(
        session.dir.join("passwd"),
        format!(
            "{passwd}\n{}:x:{}:{}:No Land:{guest_home}:/bin/sh\n",
            d.user, d.uid, d.gid
        ),
    )?;
    let group = fs::read_to_string(root.join("etc/group"))?;
    let group = group
        .lines()
        .filter(|line| {
            line.split(':').nth(2).and_then(|s| s.parse::<u32>().ok()) != Some(d.gid)
                && !line.starts_with(&format!("{}:", d.user))
        })
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(
        session.dir.join("group"),
        format!("{group}\n{}:x:{}:\n", d.user, d.gid),
    )?;
    if session.engine == noland_runtime_contracts::session::ExecutionEngine::Proot {
        return proot_command(
            &root,
            session,
            gpu,
            data,
            app_directory,
            view,
            launch_id.is_some(),
            desktop.as_ref(),
        );
    }
    let mut c = clean_command("timeout");
    // Caller adjusts the timeout for supervised application launches.
    c.args([
        "--signal=TERM",
        "--kill-after=5",
        "30",
        "bwrap",
        "--unshare-user",
        "--unshare-pid",
        "--unshare-uts",
        // A cgroup namespace changes visibility, not membership or capacity.
        // Keep the parent's CPU affinity/quotas; never add a runtime-only cap.
        "--unshare-cgroup-try",
        "--cap-drop",
        "ALL",
        "--uid",
        &d.uid.to_string(),
        "--gid",
        &d.gid.to_string(),
        "--ro-bind",
    ])
    .arg(&root)
    .arg("/")
    .args([
        "--proc", "/proc", "--dev", "/dev", "--tmpfs", "/tmp", "--tmpfs", "/run", "--bind",
    ])
    .arg(&run)
    .arg("/run/noland")
    .args([
        "--dir",
        "/tmp/.X11-unix",
        "--ro-bind",
        session.x_socket.to_str().context("Invalid X socket")?,
        session.x_socket.to_str().context("Invalid X socket")?,
        "--ro-bind",
    ])
    .arg(&session.authority)
    .arg("/run/noland/Xauthority")
    .arg("--ro-bind")
    .arg(session.dir.join("passwd"))
    .arg("/etc/passwd")
    .arg("--ro-bind")
    .arg(session.dir.join("group"))
    .arg("/etc/group")
    .args(["--bind", "/dev/shm", "/dev/shm"]);
    if let Some(files) = &desktop {
        c.args(["--tmpfs", "/home", "--dir", "/run/host"]);
        for (source, destination) in &files.mounts {
            c.arg("--bind").arg(source).arg(destination);
        }
    }
    bind_application_paths(&mut c, data, app_directory, view);
    c.arg("--ro-bind")
        .arg(&gpu.directory)
        .arg("/opt/noland-driver");
    bind_gpu_devices(&mut c, &gpu.devices);
    bind_input_devices(
        &mut c,
        Path::new("/dev/input"),
        Path::new("/run/udev"),
        Path::new("/sys"),
    );
    for path in ["/etc/resolv.conf", "/etc/hosts", "/etc/localtime"] {
        if Path::new(path).is_file() {
            c.args(["--ro-bind", path, path]);
        }
    }
    if let Some(socket) = &d.pulse_socket {
        c.arg("--ro-bind").arg(socket).arg("/run/noland/pulse");
    }
    let cookie = session.config_home.join("pulse/cookie");
    if cookie.is_file() {
        c.arg("--ro-bind")
            .arg(&cookie)
            .arg("/run/noland/pulse-cookie");
    }
    c.args([
        "--clearenv",
        "--setenv",
        "PATH",
        "/usr/local/bin:/usr/bin:/bin",
        "--setenv",
        "HOME",
        guest_home,
        "--setenv",
        "USER",
        &d.user,
        "--setenv",
        "LOGNAME",
        &d.user,
        "--setenv",
        "LANG",
        "C.UTF-8",
        "--setenv",
        "DISPLAY",
        &d.display,
        "--setenv",
        "XAUTHORITY",
        "/run/noland/Xauthority",
        "--setenv",
        "XDG_RUNTIME_DIR",
        "/run/noland",
        "--setenv",
        "XDG_CONFIG_HOME",
        "/home/runtime/.config",
        "--setenv",
        "XDG_DATA_HOME",
        "/home/runtime/.local/share",
        "--setenv",
        "XDG_CACHE_HOME",
        "/home/runtime/.cache",
        "--setenv",
        "LD_LIBRARY_PATH",
        "/opt/noland-driver",
        "--setenv",
        "__EGL_VENDOR_LIBRARY_FILENAMES",
        "/opt/noland-driver/egl.json",
        "--setenv",
        "VK_ICD_FILENAMES",
        "/opt/noland-driver/vulkan.json",
        "--setenv",
        "PULSE_SERVER",
        "unix:/run/noland/pulse",
        "--setenv",
        "PULSE_COOKIE",
        "/run/noland/pulse-cookie",
    ]);
    finish_bwrap_command(&mut c, data, view)?;
    Ok(c)
}

fn proot_command(
    root: &Path,
    session: &Session,
    gpu: &Gpu,
    data: &Path,
    app_directory: &Path,
    view: AppView<'_>,
    gamepad: bool,
    desktop: Option<&DesktopFiles>,
) -> Result<Command> {
    let d = &session.descriptor;
    let mut spec = crate::launch_spec::LaunchSpec {
        engine: session.engine,
        root: root.into(),
        uid: d.uid,
        gid: d.gid,
        bindings: Vec::new(),
        environment: BTreeMap::new(),
        working_directory: "/app".into(),
        argv: vec!["/usr/bin/dbus-run-session".into(), "--".into()],
    };
    let tmp = session.dir.join("tmp");
    let run = session.dir.join("guest-run");
    private_dir(&tmp.join(".X11-unix"))?;
    private_dir(&run)?;
    spec.bind(&tmp, "/tmp", false);
    spec.bind(&run, "/run", false);
    spec.bind(session.dir.join("run"), "/run/noland", false);
    spec.bind(&session.x_socket, &session.x_socket, true);
    spec.bind(&session.authority, "/run/noland/Xauthority", true);
    spec.bind(session.dir.join("passwd"), "/etc/passwd", true);
    spec.bind(session.dir.join("group"), "/etc/group", true);
    spec.bind("/dev/shm", "/dev/shm", false);
    spec.bind(data, "/home/runtime", false);
    if let Some(files) = desktop {
        for (source, destination) in &files.mounts {
            spec.bind(source, destination, false);
        }
    }
    if let AppView::Selected(app, view) = view {
        crate::portable::bind_spec(&mut spec, app, view, data)?;
    } else {
        spec.bind(app_directory, "/app", !matches!(view, AppView::Writable));
    }
    spec.bind(&gpu.directory, "/opt/noland-driver", true);
    for device in &gpu.devices {
        spec.device(device);
    }
    if Path::new("/dev/input").is_dir() {
        spec.device("/dev/input");
        for path in ["/run/udev", "/sys"] {
            if Path::new(path).is_dir() {
                spec.bind(path, path, true);
            }
        }
    }
    for path in ["/etc/resolv.conf", "/etc/hosts", "/etc/localtime"] {
        if Path::new(path).is_file() {
            spec.bind(path, path, true);
        }
    }
    if let Some(socket) = &d.pulse_socket {
        spec.bind(socket, "/run/noland/pulse", true);
    }
    let cookie = session.config_home.join("pulse/cookie");
    if cookie.is_file() {
        spec.bind(cookie, "/run/noland/pulse-cookie", true);
    }
    for (key, value) in [
        ("PATH", "/usr/local/bin:/usr/bin:/bin"),
        (
            "HOME",
            desktop.map_or("/home/runtime", |files| files.home.as_str()),
        ),
        ("USER", &d.user),
        ("LOGNAME", &d.user),
        ("LANG", "C.UTF-8"),
        ("DISPLAY", &d.display),
        ("XAUTHORITY", "/run/noland/Xauthority"),
        ("XDG_RUNTIME_DIR", "/run/noland"),
        ("XDG_CONFIG_HOME", "/home/runtime/.config"),
        ("XDG_DATA_HOME", "/home/runtime/.local/share"),
        ("XDG_CACHE_HOME", "/home/runtime/.cache"),
        ("LD_LIBRARY_PATH", "/opt/noland-driver"),
        (
            "__EGL_VENDOR_LIBRARY_FILENAMES",
            "/opt/noland-driver/egl.json",
        ),
        ("VK_ICD_FILENAMES", "/opt/noland-driver/vulkan.json"),
        ("PULSE_SERVER", "unix:/run/noland/pulse"),
        ("PULSE_COOKIE", "/run/noland/pulse-cookie"),
    ] {
        spec.environment.insert(key.into(), value.into());
    }
    if gamepad && session.generation.is_some() {
        bind_selkies_gamepad(&mut spec);
    }
    spec.command(Some(30))
}

#[cfg(unix)]
fn bind_selkies_gamepad(spec: &mut crate::launch_spec::LaunchSpec) {
    use std::os::unix::fs::MetadataExt;

    let libraries = Path::new("/opt/noland/sunshine-x11/lib/noland-gamepad");
    let sockets = Path::new("/opt/noland/runtime/session/run/gamepads");
    let protected_libraries = fs::symlink_metadata(libraries)
        .is_ok_and(|info| info.is_dir() && info.uid() == 0 && info.mode() & 0o022 == 0)
        && ["selkies_input_interposer.so", "libudev.so.1"]
            .iter()
            .all(|name| {
                fs::symlink_metadata(libraries.join(name))
                    .is_ok_and(|info| info.is_file() && info.uid() == 0 && info.mode() & 0o022 == 0)
            });
    let private_sockets = fs::symlink_metadata(sockets)
        .is_ok_and(|info| info.is_dir() && info.uid() == spec.uid && info.mode() & 0o077 == 0);
    if protected_libraries && private_sockets {
        spec.bind(libraries, "/opt/noland-gamepad", true);
        spec.bind(sockets, "/run/noland/gamepads", false);
        spec.argv.extend([
            "/usr/bin/env".into(),
            "LD_PRELOAD=/opt/noland-gamepad/selkies_input_interposer.so:/opt/noland-gamepad/libudev.so.1".into(),
            "SELKIES_JS_SOCKET_PATH=/run/noland/gamepads".into(),
        ]);
    }
}

#[cfg(not(unix))]
fn bind_selkies_gamepad(_: &mut crate::launch_spec::LaunchSpec) {}

fn bind_application_paths(c: &mut Command, data: &Path, app_directory: &Path, view: AppView<'_>) {
    c.arg("--bind")
        .arg(data)
        .arg("/home/runtime")
        .arg(if matches!(view, AppView::Writable) {
            "--bind"
        } else {
            "--ro-bind"
        })
        .arg(app_directory)
        .arg("/app");
}

// All optional mounts belong before the first command terminator. Keep the
// original Command so clean_command's environment is preserved.
fn finish_bwrap_command(c: &mut Command, data: &Path, view: AppView<'_>) -> Result<()> {
    if let AppView::Selected(app, view) = view {
        crate::portable::bind_view(c, app, view, data)?;
    }
    c.args(["--chdir", "/app", "--", "/usr/bin/dbus-run-session", "--"]);
    Ok(())
}

#[cfg(test)]
mod bwrap_layout_tests {
    use super::*;

    #[test]
    fn proot_preserves_writable_views_managed_display_and_guest_environment() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let data = root.join("home");
        let source = root.join("source");
        let view = root.join("view");
        for path in [&data, &source, &view] {
            private_dir(path).unwrap();
        }
        let app = App {
            id: "proot-layout".into(),
            name: "Layout".into(),
            file: source.join("game"),
            profile: PROFILE.into(),
            appimage: false,
            writable_app: false,
            writable_paths: vec!["saves".into()],
        };
        let session = Session {
            descriptor: noland_runtime_contracts::SessionDescriptor {
                display: ":42".into(),
                authority_source: "/managed/auth".into(),
                user: "gamer".into(),
                uid: 1000,
                gid: 1000,
                home: data.clone(),
                pulse_socket: Some("/managed/pulse".into()),
                driver_identity: None,
            },
            dir: root.join("session"),
            authority: "/managed/auth".into(),
            x_socket: "/tmp/.X11-unix/X42".into(),
            engine: noland_runtime_contracts::session::ExecutionEngine::Proot,
            config_home: data.join("config"),
            generation: Some("generation".into()),
        };
        let gpu = Gpu {
            libraries: BTreeMap::new(),
            devices: vec!["/dev/nvidia0".into()],
            directory: root.join("driver"),
        };
        for policy in [AppView::Writable, AppView::Selected(&app, &view)] {
            let command =
                proot_command(&root, &session, &gpu, &data, &view, policy, false, None).unwrap();
            let args: Vec<_> = command
                .get_args()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect();
            assert!(args.iter().any(|arg| arg == crate::launch_spec::PROOT));
            assert_eq!(args.iter().filter(|arg| arg.ends_with(":/app")).count(), 1);
            assert!(args.contains(&format!("{}:/app", view.display())));
            assert!(args.contains(&"DISPLAY=:42".into()));
            assert!(args.contains(&"HOME=/home/runtime".into()));
            assert!(!args.iter().any(|a| a.contains("/run/host/")));
            assert!(args.contains(&"/tmp/.X11-unix/X42:/tmp/.X11-unix/X42".into()));
            assert!(args.contains(&"/dev/nvidia0:/dev/nvidia0".into()));
            assert!(args.contains(&"LD_LIBRARY_PATH=/opt/noland-driver".into()));
            assert!(!command.get_envs().any(|(key, _)| key == "LD_LIBRARY_PATH"));
            assert!(args.ends_with(&["/usr/bin/dbus-run-session".into(), "--".into()]));
        }
        let desktop = DesktopFiles::new(&session.descriptor.home).unwrap();
        let command = proot_command(
            &root,
            &session,
            &gpu,
            &data,
            &view,
            AppView::Writable,
            false,
            Some(&desktop),
        )
        .unwrap();
        let args: Vec<_> = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert!(args.contains(&"HOME=/home/desktop".into()));
        assert!(args.contains(&format!("{}:/home/desktop", data.display())));
        assert!(args.contains(&"XDG_DATA_HOME=/home/runtime/.local/share".into()));
        assert!(!args.iter().any(|a| a.starts_with("/proc:/run/host")));
    }

    #[test]
    fn full_workspace_mount_and_executable_are_writable_before_the_command_boundary() {
        let mut command = clean_command("timeout");
        command.args(["30", "bwrap", "--ro-bind", "/runtime-image", "/"]);
        bind_application_paths(
            &mut command,
            Path::new("/private-home"),
            Path::new("/private-workspace/view"),
            AppView::Writable,
        );
        finish_bwrap_command(&mut command, Path::new("/private-home"), AppView::Writable).unwrap();
        command.arg("/app/AppRun");
        let args: Vec<_> = command.get_args().map(|a| a.to_str().unwrap()).collect();
        assert_eq!(
            args,
            [
                "30",
                "bwrap",
                "--ro-bind",
                "/runtime-image",
                "/",
                "--bind",
                "/private-home",
                "/home/runtime",
                "--bind",
                "/private-workspace/view",
                "/app",
                "--chdir",
                "/app",
                "--",
                "/usr/bin/dbus-run-session",
                "--",
                "/app/AppRun"
            ]
        );
    }

    #[test]
    fn production_mount_and_command_tail_keep_portable_mounts_before_terminator() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let data = root.join("home");
        let source = root.join("game");
        let view = root.join("view");
        for path in [&data, &source, &view] {
            private_dir(path).unwrap();
        }
        let app = App {
            id: "layout-test".into(),
            name: "Layout".into(),
            file: source.join("main"),
            profile: PROFILE.into(),
            appimage: false,
            writable_app: false,
            writable_paths: vec!["user".into()],
        };
        // Compose the same mount-prefix and actual DBus-tail builders used by
        // bwrap_with_view, then append the executable exactly as supervise does.
        for enabled in [false, true] {
            let mut command = clean_command("timeout");
            command
                .env("NOLAND_LAYOUT_TEST", "preserved")
                .args(["30", "bwrap"]);
            let policy = if enabled {
                AppView::Selected(&app, &view)
            } else {
                AppView::ReadOnly
            };
            bind_application_paths(&mut command, &data, &source, policy);
            finish_bwrap_command(&mut command, &data, policy).unwrap();
            command.arg("/app/main");
            let args: Vec<_> = command
                .get_args()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect();
            let boundary = args.iter().position(|arg| arg == "--").unwrap();
            assert_eq!(
                &args[boundary..],
                ["--", "/usr/bin/dbus-run-session", "--", "/app/main"]
            );
            assert_eq!(&args[boundary - 2..boundary], ["--chdir", "/app"]);
            let mut expected = vec![
                "30",
                "bwrap",
                "--bind",
                data.to_str().unwrap(),
                "/home/runtime",
                "--ro-bind",
                source.to_str().unwrap(),
                "/app",
            ];
            if enabled {
                expected.extend([
                    "--ro-bind",
                    source.to_str().unwrap(),
                    "/home/runtime/.noland-source",
                    "--bind",
                    view.to_str().unwrap(),
                    "/app",
                    "--ro-bind",
                    app.file.to_str().unwrap(),
                    "/app/main",
                ]);
            }
            // Exact prefix also proves asset binding follows HOME, and the
            // private /app view follows the default read-only /app bind.
            assert_eq!(&args[..boundary - 2], expected);
            assert_eq!(command.get_program(), "timeout");
            assert!(command
                .get_envs()
                .any(|(key, value)| key == "NOLAND_LAYOUT_TEST"
                    && value == Some(std::ffi::OsStr::new("preserved"))));
        }
    }
}

fn check(name: &str, result: Result<String>) -> Check {
    match result {
        Ok(detail) => Check {
            name: name.into(),
            ok: true,
            detail,
        },
        Err(e) => Check {
            name: name.into(),
            ok: false,
            detail: e.to_string(),
        },
    }
}

fn cpu_access(parent_status: &str, runtime_status: &str) -> Result<String> {
    fn allowed(status: &str) -> Result<&str> {
        let list = status
            .lines()
            .find_map(|line| line.strip_prefix("Cpus_allowed_list:"))
            .map(str::trim)
            .filter(|list| !list.is_empty())
            .context("CPU affinity is unavailable")?;
        anyhow::ensure!(
            list.bytes()
                .all(|byte| byte.is_ascii_digit() || matches!(byte, b',' | b'-')),
            "Invalid CPU affinity"
        );
        Ok(list)
    }
    let parent = allowed(parent_status)?;
    let runtime = allowed(runtime_status)?;
    anyhow::ensure!(
        parent == runtime,
        "Runtime CPU affinity ({runtime}) differs from the parent ({parent}); CPU access must not be narrowed by the runtime"
    );
    Ok(format!(
        "Runtime and parent allow the same CPUs: {parent}. Provider/parent quotas and scheduling still apply."
    ))
}

pub fn doctor(store: &Store) -> Result<Status> {
    let mut report = status(store)?;
    let probe = (|| -> Result<Vec<Check>> {
        let session = Session::discover(store)?;
        session.refresh_authority()?;
        let gpu = Gpu::discover(&session)?;
        let home = session.dir.join("probe-home");
        private_dir(&home)?;
        let mut checks = vec![check(
            "cpu-access",
            (|| -> Result<String> {
                let parent = fs::read_to_string("/proc/self/status")?;
                let output = bwrap(store, &session, &gpu, &home, &home)?
                    .args(["/bin/cat", "/proc/self/status"])
                    .output()?;
                anyhow::ensure!(
                    output.status.success(),
                    "Cannot inspect runtime CPU affinity"
                );
                cpu_access(&parent, &String::from_utf8(output.stdout)?)
            })(),
        )];
        for (name, args, expected) in [
            (
                "namespace-glibc",
                vec!["/usr/bin/getconf", "GNU_LIBC_VERSION"],
                "glibc 2.39",
            ),
            (
                "newer-glibc-symbol",
                vec!["/usr/local/bin/noland-glibc-probe"],
                "glibc-2.38-symbol-ok",
            ),
            ("x11", vec!["/usr/bin/xdpyinfo"], "name of display"),
            ("opengl", vec!["/usr/bin/glxinfo", "-B"], "NVIDIA"),
            ("vulkan", vec!["/usr/bin/vulkaninfo", "--summary"], "NVIDIA"),
            ("audio", vec!["/usr/bin/pactl", "info"], "Server Name"),
        ] {
            let result = (|| -> Result<String> {
                let output = bwrap(store, &session, &gpu, &home, &home)?
                    .args(&args)
                    .output()?;
                let text = String::from_utf8_lossy(&output.stdout);
                anyhow::ensure!(
                    output.status.success() && text.contains(expected),
                    "{name} failed (exit {:?}): {} {}",
                    output.status.code(),
                    String::from_utf8_lossy(&output.stderr)
                        .chars()
                        .take(2048)
                        .collect::<String>(),
                    text.chars().take(1024).collect::<String>()
                );
                if name == "opengl" || name == "vulkan" {
                    anyhow::ensure!(
                        !text.to_lowercase().contains("llvmpipe")
                            && !text.to_lowercase().contains("lavapipe"),
                        "Software renderer is not gaming-ready"
                    );
                }
                Ok(text.chars().take(4096).collect())
            })();
            checks.push(check(name, result));
        }
        // glxgears must actually draw a visible surface. A timeout is expected only
        // after it has emitted an FPS sample; a successful shell/NVML is insufficient.
        checks.push(check(
            "rendered-surface",
            (|| -> Result<String> {
                let output = bwrap(store, &session, &gpu, &home, &home)?
                    .args([
                        "/usr/bin/timeout",
                        "8",
                        "/usr/bin/stdbuf",
                        "-oL",
                        "/usr/bin/glxgears",
                        "-geometry",
                        "160x120",
                    ])
                    .output()?;
                let text = String::from_utf8_lossy(&output.stdout);
                anyhow::ensure!(
                    output.status.code() == Some(124)
                        && text.contains("frames in")
                        && text.contains("FPS"),
                    "Visible GPU surface did not render a frame sample (exit {:?}): {} {}",
                    output.status.code(),
                    String::from_utf8_lossy(&output.stderr)
                        .chars()
                        .take(2048)
                        .collect::<String>(),
                    text.chars().take(1024).collect::<String>()
                );
                Ok(text.chars().take(1024).collect())
            })(),
        ));
        Ok(checks)
    })();
    report.checks = match probe {
        Ok(checks) => checks,
        Err(e) => vec![check("session-backend", Err(e))],
    };
    report.compatibility = if report.checks.iter().all(|c| c.ok) {
        "validated-session"
    } else {
        "unsupported-on-this-instance"
    }
    .into();
    atomic_json(&store.state.join("diagnostics.json"), &report)?;
    Ok(report)
}

pub fn launch(store: &Store, id: &str) -> Result<serde_json::Value> {
    let app = store.app(id)?;
    crate::storage::launch_binding(store, &app)?;
    let unresolved = crate::maintenance::prepare_launch(store, id)?;
    let report = doctor(store)?;
    let failures = report
        .checks
        .iter()
        .filter(|check| !check.ok)
        .map(|check| format!("{}: {}", check.name, check.detail))
        .collect::<Vec<_>>()
        .join("\n");
    anyhow::ensure!(failures.is_empty(), "Runtime checks failed:\n{failures}");
    // A dedicated worker owns session credentials and the child until it exits;
    // setsid in the CLI detaches this worker from SSH. No PID signaling API.
    let log_path = store
        .state
        .join(format!("launch-{}.log", uuid::Uuid::new_v4()));
    let log = crate::store::private_file(&log_path)?;
    let mut worker = Command::new(std::env::current_exe()?);
    worker
        .args(["supervise", "--app-id", &app.id])
        .env_clear()
        .env("HOME", std::env::var("HOME")?)
        .env("PATH", "/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin")
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log);
    crate::session::inherit_store_environment(&mut worker);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        unsafe {
            worker.pre_exec(|| {
                if libc::setsid() < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    let child = worker.spawn()?;
    let identity = process_start_identity(child.id());
    Ok(
        serde_json::json!({"pid":child.id(), "startIdentity":identity, "appId":app.id, "log":log_path, "status":"requested", "missingLibraries":unresolved}),
    )
}

pub fn process_start_identity(pid: u32) -> Option<String> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    Some(stat.rsplit_once(") ")?.1.split_whitespace().nth(19)?.into())
}

pub fn supervise(store: &Store, id: &str) -> Result<()> {
    let _app_lock = crate::portable::lock(store, id)?;
    let app = store.app(id)?;
    let session = Session::discover(store)?;
    session.refresh_authority()?;
    let gpu = Gpu::discover(&session)?;
    let data = store.data.join("app-data").join(id);
    private_dir(&data)?;
    let binding = crate::storage::launch_binding(store, &app)?;
    let (app_directory, executable, writable) = if let Some(binding) = &binding {
        if !app.appimage {
            (
                binding.install_root.clone(),
                PathBuf::from("/app").join(&binding.portable.entry_relative),
                app.writable_app,
            )
        } else {
            let (source, executable) = materialize_application(store, &app, &session, &gpu)?;
            (source, executable, false)
        }
    } else if app.writable_app {
        let workspace = if let Some(workspace) = crate::workspace::existing(store, &app)? {
            workspace
        } else {
            let (source, executable) = materialize_application(store, &app, &session, &gpu)?;
            crate::workspace::prepare(store, &app, &source, executable.strip_prefix("/app")?)?
        };
        (workspace.directory, workspace.executable, true)
    } else {
        let (source, executable) = materialize_application(store, &app, &session, &gpu)?;
        (source, executable, false)
    };
    let selected = if !writable && !app.writable_paths.is_empty() {
        Some(crate::portable::prepare(store, &app)?)
    } else {
        None
    };
    let view = if writable {
        AppView::Writable
    } else if let Some(selected) = &selected {
        AppView::Selected(&app, selected)
    } else {
        AppView::ReadOnly
    };
    let c = bwrap_with_view(store, &session, &gpu, &data, &app_directory, view, Some(id))?;
    let mut args = c.get_args().map(|s| s.to_os_string()).collect::<Vec<_>>();
    let backend = if session.engine == noland_runtime_contracts::session::ExecutionEngine::Proot {
        crate::launch_spec::PROOT
    } else {
        "bwrap"
    };
    let index = args
        .iter()
        .position(|a| a == backend)
        .context("Missing backend")?;
    args.drain(..=index);
    if let Some(binding) = &binding {
        if !app.appimage {
            for i in 0..args.len().saturating_sub(1) {
                if args[i] == "--chdir" || args[i] == "-w" {
                    args[i + 1] = PathBuf::from("/app")
                        .join(&binding.portable.working_dir_relative)
                        .into_os_string();
                }
            }
        }
    }
    let audited_proot = "/opt/noland/tools/proot-next/proot-audit";
    let audit = backend == crate::launch_spec::PROOT
        && binding.is_some()
        && writable
        && fs::symlink_metadata(audited_proot).is_ok_and(|meta| {
            use std::os::unix::fs::MetadataExt;
            meta.is_file() && meta.uid() == 0 && meta.mode() & 0o7022 == 0
        });
    let mut command = if audit {
        let mut command = clean_command(audited_proot);
        command
            .env(
                "PROOT_NOLAND_STORAGE_LOG",
                store.state.join(format!("app-{id}.writes")),
            )
            .env("PROOT_NOLAND_STORAGE_INSTALL", &app_directory)
            .env("PROOT_NOLAND_STORAGE_HOME", &data);
        command
    } else {
        clean_command(backend)
    };
    command.envs(
        c.get_envs()
            .filter_map(|(key, value)| value.map(|value| (key, value))),
    );
    command.args(args);
    // Direct ELF AppImages lack an AppRun script to set up bundled dependencies.
    // Scope the search path to the payload, not the host, probes or D-Bus.
    if app.appimage
        && crate::workspace::resolve_entry(&app_directory, Path::new("AppRun"))
            .ok()
            .and_then(|path| fs::File::open(path).ok())
            .is_some_and(|mut file| {
                let mut magic = [0; 4];
                file.read_exact(&mut magic).is_ok() && magic == *b"\x7fELF"
            })
    {
        command.args(["/usr/bin/env","LD_LIBRARY_PATH=/opt/noland-driver:/app/usr/lib/x86_64-linux-gnu:/app/usr/lib:/app/lib:/app/lib64","WEBKIT_DISABLE_DMABUF_RENDERER=1"]);
    }
    command.arg(executable);
    if let Some(binding) = &binding {
        command.args(&binding.portable.arguments);
    }
    let status = command.status()?;
    anyhow::ensure!(
        status.success(),
        "Application exited unsuccessfully ({status}); consult the launch log"
    );
    Ok(())
}

/// AppImage extraction still runs only as the approved desktop user, never in
/// the elevated package helper. Native ELF inspection does not execute the app.
pub(crate) fn dependency_files(store: &Store, app: &App) -> Result<(PathBuf, PathBuf)> {
    if let Some(workspace) = crate::workspace::existing(store, app)? {
        let relative = workspace.executable.strip_prefix("/app")?;
        let entry = crate::workspace::resolve_entry(&workspace.directory, relative)?;
        return Ok((workspace.directory, entry));
    }
    source_files(store, app)
}

pub(crate) fn source_files(store: &Store, app: &App) -> Result<(PathBuf, PathBuf)> {
    if !app.appimage {
        let directory = app
            .file
            .parent()
            .context("Missing application directory")?
            .to_owned();
        return Ok((directory, app.file.clone()));
    }
    let session = Session::discover(store)?;
    session.refresh_authority()?;
    let gpu = Gpu::discover(&session)?;
    let (directory, executable) = materialize_application(store, app, &session, &gpu)?;
    let relative = executable.strip_prefix("/app")?;
    Ok((directory.clone(), directory.join(relative)))
}

fn materialize_application(
    store: &Store,
    app: &App,
    session: &Session,
    gpu: &Gpu,
) -> Result<(PathBuf, PathBuf)> {
    let directory = app.file.parent().context("Missing application directory")?;
    let name = app.file.file_name().context("Missing application name")?;
    let mut executable = PathBuf::from("/app").join(name);
    let mut app_directory = directory.to_path_buf();
    if app.appimage {
        let digest = artifact::sha256(&app.file)?;
        let cache = store.data.join("cache").join(format!("appimage-{digest}"));
        let _lock = store.lock()?;
        if !cache.join("squashfs-root/AppRun").exists() {
            let staging = store
                .data
                .join("cache")
                .join(format!("extract-{}", uuid::Uuid::new_v4()));
            private_dir(&staging)?;
            let mut c = bwrap(store, session, gpu, &staging, directory)?;
            c.arg(executable).arg("--appimage-extract");
            // Extraction happens in the writable HOME, as the real desktop UID.
            let args = c.get_args().map(|s| s.to_os_string()).collect::<Vec<_>>();
            let mut replacement = clean_command("timeout");
            replacement.envs(
                c.get_envs()
                    .filter_map(|(key, value)| value.map(|value| (key, value))),
            );
            let mut args = args;
            for i in 0..args.len().saturating_sub(1) {
                if args[i] == "--chdir" || args[i] == "-w" {
                    args[i + 1] = "/home/runtime".into();
                }
            }
            let status = replacement
                .args(args)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()?;
            if !status.success() {
                let _ = fs::remove_dir_all(&staging);
                bail!("AppImage extraction failed (no FUSE or privileged extraction used)");
            }
            anyhow::ensure!(
                staging.join("squashfs-root/AppRun").is_file(),
                "AppImage did not extract AppRun"
            );
            if cache.exists() {
                fs::remove_dir_all(&cache)?;
            }
            fs::rename(staging, &cache)?;
        }
        app_directory = cache.join("squashfs-root");
        executable = "/app/AppRun".into();
    }
    Ok((app_directory, executable))
}

pub fn create_shortcut(store: &Store, id: Option<&str>) -> Result<PathBuf> {
    let home = PathBuf::from(std::env::var("HOME")?);
    let xdg_data =
        crate::store::xdg_path("XDG_DATA_HOME").unwrap_or_else(|| home.join(".local/share"));
    anyhow::ensure!(xdg_data.is_absolute(), "XDG_DATA_HOME must be absolute");
    let apps = xdg_data.join("applications");
    private_dir(&apps)?;
    let (name, filename, exec) = if let Some(id) = id {
        let app = store.app(id)?;
        (
            app.name.replace(['\n', '\r', '\\'], " "),
            format!("noland-runtime-{}.desktop", app.id),
            format!("/usr/local/bin/noland-runtime launch --app-id {}", app.id),
        )
    } else {
        (
            "No Land Runtime".into(),
            "noland-runtime.desktop".into(),
            "/usr/local/bin/noland-runtime gui".into(),
        )
    };
    let content = format!("[Desktop Entry]\nType=Application\nName={name}\nComment=Drop a trusted Linux app to run it in its own runtime\nExec={exec}\nIcon=applications-games\nTerminal=false\nCategories=Game;Utility;\nStartupNotify=true\n");
    let path = apps.join(&filename);
    fs::write(&path, &content)?;
    let output = clean_command("xdg-user-dir")
        .env("HOME", &home)
        .arg("DESKTOP")
        .output()
        .ok();
    let desktop = output
        .filter(|o| o.status.success())
        .map(|output| PathBuf::from(String::from_utf8_lossy(&output.stdout).trim()))
        .filter(|path| path.is_absolute() && path != &home)
        .unwrap_or_else(|| home.join("Desktop"));
    if desktop.is_absolute() && desktop != home {
        fs::create_dir_all(&desktop)?;
        let copy = desktop.join(filename);
        fs::write(&copy, content)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&copy, fs::Permissions::from_mode(0o700))?;
        }
        let _ = clean_command("gio")
            .env("HOME", &home)
            .args(["set"])
            .arg(&copy)
            .args(["metadata::trusted", "true"])
            .status();
    }
    Ok(path)
}

#[cfg(test)]
mod driver_tests {
    #[test]
    fn gpu_nodes_are_bound_directly_without_reducing_the_parent_device_set() {
        let devices = [
            "/dev/nvidia0",
            "/dev/nvidia1",
            "/dev/nvidiactl",
            "/dev/nvidia-modeset",
            "/dev/nvidia-uvm",
            "/dev/nvidia-uvm-tools",
            "/dev/dri/renderD128",
        ]
        .map(std::path::PathBuf::from);
        let mut command = std::process::Command::new("bwrap");
        super::bind_gpu_devices(&mut command, &devices);
        let expected = devices
            .iter()
            .flat_map(|device| {
                [
                    std::ffi::OsStr::new("--dev-bind"),
                    device.as_os_str(),
                    device.as_os_str(),
                ]
            })
            .collect::<Vec<_>>();
        assert_eq!(command.get_args().collect::<Vec<_>>(), expected);
    }

    #[test]
    fn cpu_access_keeps_sparse_and_large_parent_allocations_intact() {
        for list in ["0", "0-14", "0-3,8,10-12", "0-255"] {
            let parent = format!("Name:\tlauncher\nCpus_allowed_list:\t{list}\n");
            let runtime = format!("Name:\tcat\nCpus_allowed_list:\t{list}\n");
            assert!(super::cpu_access(&parent, &runtime).unwrap().contains(list));
        }
    }

    #[test]
    fn cpu_access_reports_narrowed_missing_or_invalid_affinity() {
        let parent = "Cpus_allowed_list:\t0-14\n";
        let narrowed = "Cpus_allowed_list:\t0-3\n";
        assert!(super::cpu_access(parent, narrowed)
            .unwrap_err()
            .to_string()
            .contains("differs from the parent"));
        for invalid in ["", "Cpus_allowed_list:\n", "Cpus_allowed_list:\tunknown\n"] {
            assert!(super::cpu_access(parent, invalid).is_err());
            assert!(super::cpu_access(invalid, parent).is_err());
        }
    }

    #[test]
    fn input_devices_and_optional_udev_metadata_are_shared() {
        let temp = tempfile::tempdir().unwrap();
        let input = temp.path().join("input");
        let udev = temp.path().join("udev");
        let sys = temp.path().join("sys");
        std::fs::create_dir(&input).unwrap();
        std::fs::create_dir(&udev).unwrap();
        std::fs::create_dir(&sys).unwrap();
        let mut command = std::process::Command::new("bwrap");
        super::bind_input_devices(&mut command, &input, &udev, &sys);
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            vec![
                std::ffi::OsStr::new("--dev-bind"),
                input.as_os_str(),
                std::ffi::OsStr::new("/dev/input"),
                std::ffi::OsStr::new("--ro-bind"),
                udev.as_os_str(),
                std::ffi::OsStr::new("/run/udev"),
                std::ffi::OsStr::new("--ro-bind"),
                sys.as_os_str(),
                std::ffi::OsStr::new("/sys"),
            ]
        );
    }

    #[test]
    fn input_devices_work_without_udev_and_missing_input_is_skipped() {
        let temp = tempfile::tempdir().unwrap();
        let input = temp.path().join("input");
        let udev = temp.path().join("missing-udev");
        let sys = temp.path().join("missing-sys");
        let mut command = std::process::Command::new("bwrap");
        super::bind_input_devices(&mut command, &input, &udev, &sys);
        assert_eq!(command.get_args().count(), 0);

        std::fs::create_dir(&input).unwrap();
        super::bind_input_devices(&mut command, &input, &udev, &sys);
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            vec![
                std::ffi::OsStr::new("--dev-bind"),
                input.as_os_str(),
                std::ffi::OsStr::new("/dev/input"),
            ]
        );
    }

    #[test]
    fn graphics_dependency_closure_includes_cuda_and_video_driver_sonames() {
        for name in [
            "libnvidia-glcore.so.580.105.08",
            "libnvidia-egl-wayland.so.1",
            "libGLX_nvidia.so.0",
            "libEGL_nvidia.so.0",
            "libcuda.so.1",
            "libnvcuvid.so.1",
        ] {
            assert!(super::is_nvidia_runtime_library(name), "{name}");
        }
    }

    #[test]
    fn driver_bindings_exclude_nvidia_settings_gtk_and_parent_platform_libraries() {
        for name in [
            "libnvidia-gtk2.so.580.105.08",
            "libnvidia-gtk3.so.580.105.08",
            "libgtk-x11-2.0.so.0",
            "libpcre.so.3",
            "libc.so.6",
            "libGL.so.1",
        ] {
            assert!(!super::is_nvidia_runtime_library(name), "{name}");
        }
    }
}
