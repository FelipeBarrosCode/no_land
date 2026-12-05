//! One guest layout rendered into bubblewrap or PRoot. PRoot is not isolation.
use anyhow::{Context, Result};
use noland_runtime_contracts::session::ExecutionEngine;
use std::{
    collections::BTreeMap,
    ffi::OsString,
    path::{Path, PathBuf},
    process::Command,
};

pub const PROOT: &str = "/opt/noland/tools/proot-next/proot";

#[derive(Debug, Clone)]
pub struct Binding {
    pub source: PathBuf,
    pub destination: PathBuf,
    pub read_only: bool,
    pub device: bool,
}

#[derive(Debug)]
pub struct LaunchSpec {
    pub engine: ExecutionEngine,
    pub root: PathBuf,
    pub uid: u32,
    pub gid: u32,
    pub bindings: Vec<Binding>,
    pub environment: BTreeMap<String, String>,
    pub working_directory: PathBuf,
    pub argv: Vec<OsString>,
}

impl LaunchSpec {
    pub fn bind(
        &mut self,
        source: impl Into<PathBuf>,
        destination: impl Into<PathBuf>,
        read_only: bool,
    ) {
        self.bindings.push(Binding {
            source: source.into(),
            destination: destination.into(),
            read_only,
            device: false,
        });
    }

    pub fn device(&mut self, path: impl Into<PathBuf>) {
        let path = path.into();
        self.bindings.push(Binding {
            source: path.clone(),
            destination: path,
            read_only: false,
            device: true,
        });
    }

    pub fn command(&self, timeout_seconds: Option<u32>) -> Result<Command> {
        anyhow::ensure!(
            self.root.is_absolute()
                && self.working_directory.is_absolute()
                && !self.argv.is_empty(),
            "Invalid runtime launch specification"
        );
        let program = match self.engine {
            ExecutionEngine::Bwrap => "bwrap",
            ExecutionEngine::Proot => PROOT,
        };
        let mut command = if let Some(seconds) = timeout_seconds {
            let mut command = crate::session::clean_command("timeout");
            command
                .args(["--signal=TERM", "--kill-after=5"])
                .arg(seconds.to_string())
                .arg(program);
            command
        } else {
            crate::session::clean_command(program)
        };
        if self.engine == ExecutionEngine::Bwrap {
            command
                .args([
                    "--unshare-user",
                    "--unshare-pid",
                    "--unshare-uts",
                    "--unshare-cgroup-try",
                    "--cap-drop",
                    "ALL",
                    "--uid",
                ])
                .arg(self.uid.to_string())
                .arg("--gid")
                .arg(self.gid.to_string())
                .arg("--ro-bind")
                .arg(&self.root)
                .arg("/")
                .args(["--proc", "/proc", "--dev", "/dev"]);
        } else {
            command.arg("-r").arg(&self.root);
            command.args(["-b", "/proc:/proc", "-b", "/dev:/dev"]);
        }
        let mut destinations = std::collections::BTreeSet::new();
        for binding in &self.bindings {
            anyhow::ensure!(
                binding.source.is_absolute()
                    && binding.destination.is_absolute()
                    && binding.destination != Path::new("/")
                    && destinations.insert(&binding.destination),
                "Invalid or duplicate runtime binding"
            );
            if self.engine == ExecutionEngine::Bwrap {
                command
                    .arg(if binding.device {
                        "--dev-bind"
                    } else if binding.read_only {
                        "--ro-bind"
                    } else {
                        "--bind"
                    })
                    .arg(&binding.source)
                    .arg(&binding.destination);
            } else {
                let source = binding.source.to_str().context("Non-UTF8 PRoot binding")?;
                let destination = binding
                    .destination
                    .to_str()
                    .context("Non-UTF8 PRoot binding")?;
                anyhow::ensure!(
                    !source.contains(':') && !destination.contains(':'),
                    "UNREPRESENTABLE_BIND_PATH: PRoot binding contains ':'"
                );
                command.arg("-b").arg(format!("{source}:{destination}"));
            }
        }
        if self.engine == ExecutionEngine::Bwrap {
            command.arg("--clearenv");
            for (key, value) in &self.environment {
                validate_environment(key, value)?;
                command.arg("--setenv").arg(key).arg(value);
            }
            command
                .arg("--chdir")
                .arg(&self.working_directory)
                .arg("--");
        } else {
            // Loader overrides belong to the guest, not the host PRoot process.
            command
                .arg("-w")
                .arg(&self.working_directory)
                .args(["/usr/bin/env", "-i"]);
            for (key, value) in &self.environment {
                validate_environment(key, value)?;
                command.arg(format!("{key}={value}"));
            }
        }
        command.args(&self.argv);
        Ok(command)
    }
}

fn validate_environment(key: &str, value: &str) -> Result<()> {
    anyhow::ensure!(
        !key.is_empty()
            && key
                .bytes()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == b'_')
            && !value.contains('\0'),
        "Invalid guest environment"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn spec(engine: ExecutionEngine) -> LaunchSpec {
        let mut spec = LaunchSpec {
            engine,
            root: "/images/ubuntu24".into(),
            uid: 1200,
            gid: 1200,
            bindings: Vec::new(),
            environment: BTreeMap::from([
                ("HOME".into(), "/home/runtime".into()),
                ("DISPLAY".into(), ":190".into()),
                ("LD_LIBRARY_PATH".into(), "/opt/noland-driver".into()),
            ]),
            working_directory: "/app".into(),
            argv: vec![
                "/usr/bin/dbus-run-session".into(),
                "--".into(),
                "/app/bin/game".into(),
                "literal;argument".into(),
            ],
        };
        spec.bind("/data/one", "/home/runtime", false);
        spec.bind("/installs/one", "/app", true);
        spec.bind("/tmp/.X11-unix/X190", "/tmp/.X11-unix/X190", true);
        spec
    }
    #[test]
    fn renderers_use_same_guest_roots_and_literal_argv() {
        for engine in [ExecutionEngine::Bwrap, ExecutionEngine::Proot] {
            let command = spec(engine).command(None).unwrap();
            let args = command
                .get_args()
                .map(|a| a.to_string_lossy().to_string())
                .collect::<Vec<_>>();
            assert!(args.contains(&"/images/ubuntu24".into()));
            assert_eq!(
                &args[args.len() - 4..],
                &[
                    "/usr/bin/dbus-run-session",
                    "--",
                    "/app/bin/game",
                    "literal;argument"
                ]
            );
            if engine == ExecutionEngine::Proot {
                assert!(args.contains(&"/data/one:/home/runtime".into()));
                assert!(args.contains(&"/installs/one:/app".into()));
                assert!(args.contains(&"DISPLAY=:190".into()));
                assert!(command.get_envs().all(|(key, _)| key != "LD_LIBRARY_PATH"));
            } else {
                assert!(args.contains(&"/home/runtime".into()));
                assert!(args.contains(&":190".into()));
            }
        }
    }
    #[test]
    fn rejects_ambiguous_proot_binding_and_duplicate_targets() {
        let mut value = spec(ExecutionEngine::Proot);
        value.bind("/path:ambiguous", "/extra", false);
        assert!(value.command(None).is_err());
        let mut value = spec(ExecutionEngine::Bwrap);
        value.bind("/other", "/app", false);
        assert!(value.command(None).is_err());
    }
}
