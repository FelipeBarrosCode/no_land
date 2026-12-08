//! Portable metadata and local candidate bindings. These are not filesystem grants.
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

pub const STORAGE_CONTRACT_VERSION: u32 = 1;
pub const RUNTIME_APP_PREFIX: &str = "noland:runtime:";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArtifactKind {
    NativeTree,
    Appimage,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RuntimeRequirementV1 {
    pub os: String,
    pub architecture: String,
    pub profile: String,
    // Legacy installations have no verified inventory. Never invent a digest.
    pub image_recipe_digest: Option<String>,
    pub image_content_digest: Option<String>,
    pub launch_recipe_version: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PortableRuntimeAppV1 {
    pub version: u32,
    pub app_id: String,
    pub display_name: String,
    pub artifact_kind: ArtifactKind,
    pub entry_relative: String,
    pub working_dir_relative: String,
    pub arguments: Vec<String>,
    pub runtime: RuntimeRequirementV1,
    pub data_policy_id: String,
    pub data_policy_revision: u32,
}

impl PortableRuntimeAppV1 {
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.version != STORAGE_CONTRACT_VERSION {
            return Err("UNSUPPORTED_STORAGE_VERSION");
        }
        runtime_local_id(&self.app_id)?;
        if self.display_name.is_empty()
            || self.display_name.len() > 512
            || self.display_name.chars().any(char::is_control)
        {
            return Err("INVALID_APP_NAME");
        }
        validate_relative(&self.entry_relative)?;
        if self.working_dir_relative != "." {
            validate_relative(&self.working_dir_relative)?;
        }
        if self.arguments.len() > 128
            || self
                .arguments
                .iter()
                .any(|arg| arg.len() > 8192 || arg.contains('\0'))
        {
            return Err("INVALID_ARGUMENTS");
        }
        if self.runtime.os != "linux"
            || self.runtime.architecture != "x86_64"
            || self.runtime.profile != crate::PROFILE
            || self.runtime.launch_recipe_version != 1
        {
            return Err("UNSUPPORTED_RUNTIME_REQUIREMENT");
        }
        for digest in [
            &self.runtime.image_recipe_digest,
            &self.runtime.image_content_digest,
        ]
        .into_iter()
        .flatten()
        {
            if digest.len() != 64
                || !digest
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
            {
                return Err("INVALID_RUNTIME_DIGEST");
            }
        }
        if self.data_policy_id != "runtime-private-v1" || self.data_policy_revision != 1 {
            return Err("UNSUPPORTED_DATA_POLICY");
        }
        Ok(())
    }
}

pub fn runtime_local_id(app_id: &str) -> Result<&str, &'static str> {
    let id = app_id
        .strip_prefix(RUNTIME_APP_PREFIX)
        .ok_or("INVALID_RUNTIME_APP_ID")?;
    if id.len() != 36
        || !id.bytes().enumerate().all(|(i, b)| {
            if [8, 13, 18, 23].contains(&i) {
                b == b'-'
            } else {
                b.is_ascii_digit() || (b'a'..=b'f').contains(&b)
            }
        })
        || id == "00000000-0000-0000-0000-000000000000"
    {
        return Err("INVALID_RUNTIME_APP_ID");
    }
    Ok(id)
}

/// Validate raw wire paths before normalization can erase traversal syntax.
pub fn validate_relative(path: &str) -> Result<(), &'static str> {
    if path.is_empty()
        || path.len() > 4096
        || path.contains('\\')
        || path.chars().any(char::is_control)
        || path
            .split('/')
            .any(|p| p.is_empty() || p == "." || p == "..")
    {
        return Err("INVALID_RELATIVE_PATH");
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LocalRuntimeBindingV1 {
    pub version: u32,
    pub app_id: String,
    pub local_registration_id: String,
    pub install_root: PathBuf,
    pub data_root: PathBuf,
    pub portable: PortableRuntimeAppV1,
}

impl LocalRuntimeBindingV1 {
    pub fn validate(&self) -> Result<(), &'static str> {
        self.portable.validate()?;
        if self.version != STORAGE_CONTRACT_VERSION
            || self.app_id != self.portable.app_id
            || runtime_local_id(&self.app_id)? != self.local_registration_id
        {
            return Err("INVALID_RUNTIME_BINDING");
        }
        for path in [&self.install_root, &self.data_root] {
            if !path.is_absolute()
                || path.to_str().is_none()
                || path
                    .components()
                    .any(|p| matches!(p, std::path::Component::ParentDir))
            {
                return Err("INVALID_BINDING_PATH");
            }
        }
        if self.install_root.starts_with(&self.data_root)
            || self.data_root.starts_with(&self.install_root)
        {
            return Err("OVERLAPPING_RUNTIME_ROOTS");
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RuntimeRootCandidate {
    pub logical_root: String,
    pub guest_path: String,
    pub backing_path: PathBuf,
    /// AppImages select one file; directories are never implicitly granted by this list.
    pub selected_relative: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RuntimeStorageDescription {
    pub version: u32,
    pub root_namespace: String,
    pub binding: LocalRuntimeBindingV1,
    pub roots: Vec<RuntimeRootCandidate>,
    pub blockers: Vec<String>,
}

impl RuntimeStorageDescription {
    pub fn from_binding(binding: LocalRuntimeBindingV1) -> Result<Self, &'static str> {
        binding.validate()?;
        let mut blockers = vec!["FILESYSTEM_SCOPE_NOT_VERIFIED".into()];
        if binding.portable.runtime.image_content_digest.is_none() {
            blockers.push("RUNTIME_IDENTITY_UNVERIFIED".into());
        }
        let roots = vec![
            RuntimeRootCandidate {
                logical_root: format!("$APP_INSTALL_ROOT:{}", binding.app_id),
                guest_path: "/app".into(),
                backing_path: binding.install_root.clone(),
                selected_relative: (binding.portable.artifact_kind == ArtifactKind::Appimage)
                    .then(|| binding.portable.entry_relative.clone()),
            },
            RuntimeRootCandidate {
                logical_root: "$HOME".into(),
                guest_path: "/home/runtime".into(),
                backing_path: binding.data_root.clone(),
                selected_relative: None,
            },
            RuntimeRootCandidate {
                logical_root: "$XDG_CONFIG_HOME".into(),
                guest_path: "/home/runtime/.config".into(),
                backing_path: binding.data_root.join(".config"),
                selected_relative: None,
            },
            RuntimeRootCandidate {
                logical_root: "$XDG_DATA_HOME".into(),
                guest_path: "/home/runtime/.local/share".into(),
                backing_path: binding.data_root.join(".local/share"),
                selected_relative: None,
            },
        ];
        Ok(Self {
            version: STORAGE_CONTRACT_VERSION,
            root_namespace: "runtime_private_home".into(),
            binding,
            roots,
            blockers,
        })
    }
}
