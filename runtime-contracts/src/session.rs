use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionEngine {
    #[default]
    Bwrap,
    Proot,
}

/// Non-secret session description emitted by provisioning, never by an app bundle.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RuntimeSessionV1 {
    pub version: u32,
    pub generation: String,
    pub engine: ExecutionEngine,
    pub user: String,
    pub uid: u32,
    pub gid: u32,
    pub home: PathBuf,
    pub xdg_config_home: PathBuf,
    pub xdg_data_home: PathBuf,
    pub xdg_state_home: PathBuf,
    pub display: String,
    pub x_socket: PathBuf,
    pub authority_source: PathBuf,
    pub pulse_socket: Option<PathBuf>,
}

impl RuntimeSessionV1 {
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.version != 1
            || self.uid == 0
            || self.gid == 0
            || self.generation.is_empty()
            || self.generation.len() > 96
            || !self
                .generation
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'-')
            || self.user.is_empty()
            || !self
                .user
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
        {
            return Err("INVALID_SESSION_IDENTITY");
        }
        let display = self
            .display
            .strip_prefix(':')
            .and_then(|s| s.parse::<u16>().ok())
            .ok_or("INVALID_SESSION_DISPLAY")?;
        if self.display != format!(":{display}")
            || self.x_socket != PathBuf::from(format!("/tmp/.X11-unix/X{display}"))
        {
            return Err("INVALID_SESSION_DISPLAY");
        }
        for path in [
            &self.home,
            &self.xdg_config_home,
            &self.xdg_data_home,
            &self.xdg_state_home,
            &self.authority_source,
        ]
        .into_iter()
        .chain(self.pulse_socket.iter())
        {
            let raw = path.to_str().ok_or("INVALID_SESSION_PATH")?;
            if !path.is_absolute()
                || path.parent().is_none()
                || raw.chars().any(char::is_control)
                || raw.split('/').any(|c| c == "." || c == "..")
            {
                return Err("INVALID_SESSION_PATH");
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_managed_display_and_rejects_cross_session_socket_or_root_identity() {
        let mut descriptor = RuntimeSessionV1 {
            version: 1,
            generation: "abc123".into(),
            engine: ExecutionEngine::Proot,
            user: "noland-stream".into(),
            uid: 996,
            gid: 989,
            home: "/opt/noland/runtime/session".into(),
            xdg_config_home: "/opt/noland/runtime/session/config".into(),
            xdg_data_home: "/opt/noland/runtime/session/data".into(),
            xdg_state_home: "/opt/noland/runtime/session/.local/state".into(),
            display: ":190".into(),
            x_socket: "/tmp/.X11-unix/X190".into(),
            authority_source: "/opt/noland/runtime/Xauthority".into(),
            pulse_socket: Some("/opt/noland/runtime/session/run/pulse/native".into()),
        };
        assert!(descriptor.validate().is_ok());
        descriptor.user = "felipe_player".into();
        assert!(descriptor.validate().is_ok());
        descriptor.user = "noland-stream".into();
        descriptor.x_socket = "/tmp/.X11-unix/X0".into();
        assert!(descriptor.validate().is_err());
        descriptor.x_socket = "/tmp/.X11-unix/X190".into();
        descriptor.uid = 0;
        assert!(descriptor.validate().is_err());
    }
}
