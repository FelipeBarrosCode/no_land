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
    pub checks: Vec<Check>,
}

pub fn status(store: &Store) -> Result<Status> {
    let activation = store.activation()?;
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
        apps: store.apps()?,
        checks: Vec::new(),
    })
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
        // NVIDIA ships parallel OpenSSL 1.1/3 PKCS#11 adapters. Ubuntu24 uses
        // OpenSSL 3; the legacy optional adapter is not a graphics dependency.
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

fn bind_input_devices(
    spec: &mut crate::launch_spec::LaunchSpec,
    input: &Path,
    udev: &Path,
    sys: &Path,
) {
    // Bind the directory, not individual event/js nodes, so controllers added
    // after launch remain visible. Parent device permissions still apply.
    if input.is_dir() {
        spec.bindings.push(crate::launch_spec::Binding {
            source: input.into(),
            destination: "/dev/input".into(),
            read_only: false,
            device: true,
        });
        // SDL/libudev use the parent's device properties to classify gamepads.
        if udev.is_dir() {
            spec.bind(udev, "/run/udev", true);
        }
        // udev resolves /sys/class/input symlinks into /sys/devices and looks
        // up device numbers under /sys/dev/char. Keep that tree consistent.
        if sys.is_dir() {
            spec.bind(sys, "/sys", true);
        }
    }
}

fn launch_spec(
    store: &Store,
    session: &Session,
    gpu: &Gpu,
    data: &Path,
    app_directory: &Path,
) -> Result<crate::launch_spec::LaunchSpec> {
    let root = store.root()?;
    artifact::validate_root(&root)?;
    gpu.validate_dependencies(&root)?;
    anyhow::ensure!(
        session.x_socket.exists(),
        "Existing No Land X11 socket is missing"
    );
    let d = &session.descriptor;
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
            "{passwd}\n{}:x:{}:{}:No Land:/home/runtime:/bin/sh\n",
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
    let mut spec = crate::launch_spec::LaunchSpec {
        engine: session.engine,
        root,
        uid: d.uid,
        gid: d.gid,
        bindings: Vec::new(),
        environment: BTreeMap::new(),
        working_directory: "/app".into(),
        argv: vec!["/usr/bin/dbus-run-session".into(), "--".into()],
    };
    let tmp = session.dir.join("tmp");
    let guest_run = session.dir.join("guest-run");
    private_dir(&tmp.join(".X11-unix"))?;
    private_dir(&guest_run)?;
    spec.bind(&tmp, "/tmp", false);
    spec.bind(&guest_run, "/run", false);
    spec.bind(&run, "/run/noland", false);
    spec.bind(&session.x_socket, &session.x_socket, true);
    spec.bind(&session.authority, "/run/noland/Xauthority", true);
    spec.bind(session.dir.join("passwd"), "/etc/passwd", true);
    spec.bind(session.dir.join("group"), "/etc/group", true);
    spec.bind("/dev/shm", "/dev/shm", false);
    spec.bind(data, "/home/runtime", false);
    spec.bind(app_directory, "/app", true);
    spec.bind(&gpu.directory, "/opt/noland-driver", true);
    for device in &gpu.devices {
        spec.device(device);
    }
    bind_input_devices(
        &mut spec,
        Path::new("/dev/input"),
        Path::new("/run/udev"),
        Path::new("/sys"),
    );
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
        spec.bind(&cookie, "/run/noland/pulse-cookie", true);
    }
    for (key, value) in [
        ("PATH", "/usr/local/bin:/usr/bin:/bin"),
        ("HOME", "/home/runtime"),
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
    Ok(spec)
}

fn probe_command(
    store: &Store,
    session: &Session,
    gpu: &Gpu,
    data: &Path,
    app_directory: &Path,
) -> Result<Command> {
    launch_spec(store, session, gpu, data, app_directory)?.command(Some(30))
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

pub fn doctor(store: &Store) -> Result<Status> {
    let mut report = status(store)?;
    let probe = (|| -> Result<Vec<Check>> {
        let session = Session::discover(store)?;
        session.refresh_authority()?;
        let gpu = Gpu::discover(&session)?;
        let home = session.dir.join("probe-home");
        private_dir(&home)?;
        let mut checks = Vec::new();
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
                let output = probe_command(store, &session, &gpu, &home, &home)?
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
                let output = probe_command(store, &session, &gpu, &home, &home)?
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
        serde_json::json!({"pid":child.id(), "startIdentity":identity, "appId":app.id, "log":log_path, "status":"requested"}),
    )
}

pub fn process_start_identity(pid: u32) -> Option<String> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    Some(stat.rsplit_once(") ")?.1.split_whitespace().nth(19)?.into())
}

pub fn supervise(store: &Store, id: &str) -> Result<()> {
    let app = store.app(id)?;
    let session = Session::discover(store)?;
    session.refresh_authority()?;
    let gpu = Gpu::discover(&session)?;
    let data = store.data.join("app-data").join(id);
    private_dir(&data)?;
    let directory = app.file.parent().context("Missing application directory")?;
    let name = app.file.file_name().context("Missing application name")?;
    let mut executable = PathBuf::from("/app").join(name);
    let mut app_directory = directory.to_path_buf();
    let binding = crate::storage::launch_binding(store, &app)?;
    if !app.appimage {
        if let Some(binding) = &binding {
            app_directory = binding.install_root.clone();
            executable = PathBuf::from("/app").join(&binding.portable.entry_relative);
        }
    }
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
            let mut spec = launch_spec(store, &session, &gpu, &staging, directory)?;
            spec.argv.push(executable.into_os_string());
            spec.argv.push("--appimage-extract".into());
            // Extraction happens in the writable HOME, as the real desktop UID.
            spec.working_directory = "/home/runtime".into();
            let status = spec
                .command(Some(30))?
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
    let mut spec = launch_spec(store, &session, &gpu, &data, &app_directory)?;
    if let Some(binding) = &binding {
        if !app.appimage {
            spec.working_directory =
                PathBuf::from("/app").join(&binding.portable.working_dir_relative);
        }
    }
    spec.argv.push(executable.into_os_string());
    if let Some(binding) = &binding {
        spec.argv
            .extend(binding.portable.arguments.iter().map(Into::into));
    }
    let status = spec.command(None)?.status()?;
    anyhow::ensure!(
        status.success(),
        "Application exited unsuccessfully ({status}); consult the launch log"
    );
    Ok(())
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
    fn input_spec() -> crate::launch_spec::LaunchSpec {
        crate::launch_spec::LaunchSpec {
            engine: Default::default(),
            root: "/image".into(),
            uid: 1000,
            gid: 1000,
            bindings: Vec::new(),
            environment: Default::default(),
            working_directory: "/app".into(),
            argv: vec!["/app/game".into()],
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
        let mut spec = input_spec();
        super::bind_input_devices(&mut spec, &input, &udev, &sys);
        let bindings = spec
            .bindings
            .iter()
            .map(|b| {
                (
                    &b.source,
                    b.destination.to_string_lossy().into_owned(),
                    b.device,
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            bindings,
            vec![
                (&input, "/dev/input".into(), true),
                (&udev, "/run/udev".into(), false),
                (&sys, "/sys".into(), false),
            ]
        );
    }

    #[test]
    fn input_devices_work_without_udev_and_missing_input_is_skipped() {
        let temp = tempfile::tempdir().unwrap();
        let input = temp.path().join("input");
        let udev = temp.path().join("missing-udev");
        let sys = temp.path().join("missing-sys");
        let mut spec = input_spec();
        super::bind_input_devices(&mut spec, &input, &udev, &sys);
        assert!(spec.bindings.is_empty());

        std::fs::create_dir(&input).unwrap();
        super::bind_input_devices(&mut spec, &input, &udev, &sys);
        assert_eq!(
            spec.bindings
                .iter()
                .map(|b| (
                    &b.source,
                    b.destination.to_string_lossy().into_owned(),
                    b.device
                ))
                .collect::<Vec<_>>(),
            vec![(&input, "/dev/input".into(), true),]
        );
    }

    #[test]
    fn graphics_dependency_closure_includes_cuda_and_video_driver_sonames() {
        for name in [
            "libnvidia-glcore.so.580.105.08",
            "libnvidia-egl-wayland.so.1",
            "libnvidia-pkcs11-openssl3.so.595.99.02",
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
            "libnvidia-pkcs11.so.595.99.02",
            "libgtk-x11-2.0.so.0",
            "libpcre.so.3",
            "libc.so.6",
            "libGL.so.1",
        ] {
            assert!(!super::is_nvidia_runtime_library(name), "{name}");
        }
    }
}
