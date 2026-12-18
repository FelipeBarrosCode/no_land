//! Pure, fail-closed preflight for the current dedicated Docker desktop.
//!
//! A `PlannedScope` is lexical metadata, NOT native verified roots or approval to
//! read, restore, upload, install an agent, or transfer credentials. Nothing here
//! touches a filesystem, migrates HOME, or relaxes state-core's `/opt/noland`
//! exclusion. Do not pass this plan to the KVM agent/bootstrap unchanged.
//!
//! Integration: observe the session through the pinned native boundary, assign a
//! non-secret generation, select exact mappings from a trusted reviewed policy,
//! and expose `pending_requirements()` alongside the plan. Before operations,
//! native code must independently bind approval and filesystem evidence to this
//! exact identity AND mapping set, under the lifecycle reservation. Revalidate at
//! use time; lexical equality cannot prove ownership, symlink or mount identity.

use std::fmt;

const HOME: &str = "/opt/noland/runtime/session";

/// Native-owned freshness identifier, not the manifest's secret health token (or
/// a hash of it). Rotate generation on session replacement/restart, lost session
/// identity, account switch, or reconnect without continuity evidence. The caller
/// authenticates allocation ownership; nonzero numbers alone prove nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScopeIdentity {
    pub instance_id: u64,
    pub session_generation: u128,
}

/// Paths observed from startup-sunshine-x11.py's session_env/account, not inferred
/// from conventional /home or .config locations. Endpoints are metadata only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionPaths<'a> {
    pub home: &'a str,
    pub config: &'a str,
    pub data: &'a str,
    pub cache: &'a str,
    pub runtime: &'a str,
    pub xauthority: &'a str,
    pub pulse_server: &'a str,
    pub system_bus_address: &'a str,
}

pub const CURRENT_SESSION_PATHS: SessionPaths<'static> = SessionPaths {
    home: HOME,
    config: "/opt/noland/runtime/session/config",
    data: "/opt/noland/runtime/session/data",
    cache: "/opt/noland/runtime/session/cache",
    runtime: "/opt/noland/runtime/session/run",
    xauthority: "/opt/noland/runtime/Xauthority",
    pulse_server: "unix:/opt/noland/runtime/session/run/pulse/native",
    system_bus_address: "unix:path=/opt/noland/runtime/session/no-system-bus",
};

/// Deliberately not a runtime-manifest parser: no token/credentials field, no
/// serialization, and no environment capture. dbus-run-session's session bus is
/// dynamic and NOT discovered here; never fabricate it from the system bus path.
pub struct SessionDescriptor<'a> {
    pub identity: ScopeIdentity,
    pub user: &'a str,
    pub uid: u32,
    pub gid: u32,
    pub display: &'a str,
    pub paths: SessionPaths<'a>,
}

/// Deliberate subset of state-core LogicalRoot. Cache, Steam, browser profiles,
/// prefixes and arbitrary custom roots need separate reviewed support policies.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum LogicalRoot {
    Home,
    XdgConfigHome,
    XdgDataHome,
    AppInstallRoot { app_id: String },
}

impl LogicalRoot {
    /// Matches state-core LogicalRoot::as_token; not a new manifest format.
    pub fn as_token(&self) -> String {
        match self {
            Self::Home => "$HOME".into(),
            Self::XdgConfigHome => "$XDG_CONFIG_HOME".into(),
            Self::XdgDataHome => "$XDG_DATA_HOME".into(),
            Self::AppInstallRoot { app_id } => format!("$APP_INSTALL_ROOT:{app_id}"),
        }
    }
}

/// Exact source -> logical prefix entry, owned by a trusted app policy. Policy
/// review is NOT user operation approval. Never build the allowlist from an
/// untrusted manifest, remote discovery, UI request, or path-name heuristics.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct RootMapping {
    pub app_id: String,
    pub source: String,
    pub logical_root: LogicalRoot,
    pub logical_relative: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PendingRequirement {
    ExplicitOperationApproval,
    CurrentAccountAllocationAndSessionIdentity,
    NativeOwnershipMountAndNoFollowVerification,
    PerEntrySecretAndVolatileExclusion,
    ExternalSymlinkSeparateRootApprovalOrIncompleteCoverage,
    RestoreConflictAndIntegrityChecks,
}

const PENDING: &[PendingRequirement] = &[
    PendingRequirement::ExplicitOperationApproval,
    PendingRequirement::CurrentAccountAllocationAndSessionIdentity,
    PendingRequirement::NativeOwnershipMountAndNoFollowVerification,
    PendingRequirement::PerEntrySecretAndVolatileExclusion,
    PendingRequirement::ExternalSymlinkSeparateRootApprovalOrIncompleteCoverage,
    PendingRequirement::RestoreConflictAndIntegrityChecks,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScopeError {
    InvalidSession,
    InvalidPath,
    ForbiddenRoot,
    MappingMismatch,
    NotAllowlisted,
    OverlappingRoots,
    StaleScope,
    OutsideScope,
}

impl fmt::Display for ScopeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Do not reflect untrusted paths or manifest contents into diagnostics.
        f.write_str(match self {
            Self::InvalidSession => "unsupported or invalid dedicated Docker session",
            Self::InvalidPath => "path must use strict Linux components without traversal",
            Self::ForbiddenRoot => "root or entry is outside the narrow app storage policy",
            Self::MappingMismatch => "source does not match the exact logical mapping",
            Self::NotAllowlisted => "mapping is not in the reviewed allowlist",
            Self::OverlappingRoots => "duplicate or overlapping source/logical roots",
            Self::StaleScope => "instance or session generation changed",
            Self::OutsideScope => "path is outside the selected app mappings",
        })
    }
}

impl std::error::Error for ScopeError {}

/// Immutable validated plan. There is intentionally no approved/verified flag,
/// deserialization shortcut, or conversion into a native operation capability.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedScope {
    identity: ScopeIdentity,
    uid: u32,
    gid: u32,
    display: String,
    roots: Vec<RootMapping>,
}

impl PlannedScope {
    pub fn new(
        session: SessionDescriptor<'_>,
        reviewed_allowlist: &[RootMapping],
        requested: &[RootMapping],
    ) -> Result<Self, ScopeError> {
        let display_number = session
            .display
            .strip_prefix(':')
            .and_then(|number| number.parse::<u16>().ok());
        if session.identity.instance_id == 0
            || session.identity.session_generation == 0
            || !valid_desktop_user(session.user)
            || session.uid == 0
            || session.gid == 0
            || session.paths != CURRENT_SESSION_PATHS
            || !display_number.is_some_and(|number| {
                (190..290).contains(&number) && session.display == format!(":{number}")
            })
        {
            return Err(ScopeError::InvalidSession);
        }
        for root in reviewed_allowlist {
            validate_mapping(root)?;
        }
        let mut roots = requested.to_vec();
        roots.sort();
        for (index, root) in roots.iter().enumerate() {
            validate_mapping(root)?;
            if !reviewed_allowlist.contains(root) {
                return Err(ScopeError::NotAllowlisted);
            }
            for previous in &roots[..index] {
                if overlaps(&root.source, &previous.source)
                    || (root.logical_root == previous.logical_root
                        && overlaps(&root.logical_relative, &previous.logical_relative))
                {
                    return Err(ScopeError::OverlappingRoots);
                }
            }
        }
        Ok(Self {
            identity: session.identity,
            uid: session.uid,
            gid: session.gid,
            display: session.display.into(),
            roots,
        })
    }

    pub fn identity(&self) -> ScopeIdentity {
        self.identity
    }
    pub fn owner(&self) -> (u32, u32) {
        (self.uid, self.gid)
    }
    pub fn display(&self) -> &str {
        &self.display
    }
    pub fn session_paths(&self) -> SessionPaths<'static> {
        CURRENT_SESSION_PATHS
    }
    pub fn roots(&self) -> &[RootMapping] {
        &self.roots
    }
    pub fn pending_requirements(&self) -> &'static [PendingRequirement] {
        PENDING
    }

    pub fn check_identity(&self, current: ScopeIdentity) -> Result<(), ScopeError> {
        if self.identity == current {
            Ok(())
        } else {
            Err(ScopeError::StaleScope)
        }
    }

    /// Strict lexical restore candidate only. Validate raw manifest paths BEFORE
    /// state-core LogicalPath::new/normalize_relative, which strips leading text.
    /// Source hints are never used. Empty paths/root replacement are not entries.
    /// Native restore must use race-resistant beneath/no-follow operations and
    /// reject symlink/hardlink/device entries until separately supported. It must
    /// not follow an existing parent symlink or cross an unverified mount.
    pub fn plan_restore_path(
        &self,
        current: ScopeIdentity,
        app_id: &str,
        logical_root: &LogicalRoot,
        relative: &str,
    ) -> Result<String, ScopeError> {
        self.check_identity(current)?;
        validate_relative(relative)?;
        reject_sensitive(relative)?;
        for root in &self.roots {
            if root.app_id == app_id && &root.logical_root == logical_root {
                if let Some(suffix) = below(relative, &root.logical_relative) {
                    if !suffix.is_empty() {
                        return Ok(format!("{}/{suffix}", root.source));
                    }
                }
            }
        }
        Err(ScopeError::OutsideScope)
    }

    /// Inverse mapping for a lexical candidate, not permission to enumerate it.
    /// External symlinks require a separate native verified/approved target root
    /// or incomplete coverage; this function never resolves/follows links.
    pub fn plan_snapshot_path(
        &self,
        current: ScopeIdentity,
        app_id: &str,
        source: &str,
    ) -> Result<(LogicalRoot, String), ScopeError> {
        self.check_identity(current)?;
        validate_absolute(source)?;
        reject_sensitive(source)?;
        for root in &self.roots {
            if root.app_id == app_id {
                if let Some(suffix) = below(source, &root.source) {
                    if !suffix.is_empty() {
                        let relative = if root.logical_relative.is_empty() {
                            suffix.into()
                        } else {
                            format!("{}/{suffix}", root.logical_relative)
                        };
                        return Ok((root.logical_root.clone(), relative));
                    }
                }
            }
        }
        Err(ScopeError::OutsideScope)
    }
}

fn valid_desktop_user(user: &str) -> bool {
    let bytes = user.as_bytes();
    (3..=32).contains(&bytes.len())
        && bytes
            .first()
            .is_some_and(|byte| byte.is_ascii_lowercase() || *byte == b'_')
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || b"_-".contains(byte))
}

fn validate_mapping(root: &RootMapping) -> Result<(), ScopeError> {
    // App identity is metadata, not a path component. Existing discovery IDs
    // include namespace colons and user-supplied Unicode application names.
    if root.app_id.trim().is_empty()
        || root.app_id.len() > 256
        || root.app_id.chars().any(char::is_control)
    {
        return Err(ScopeError::MappingMismatch);
    }
    validate_absolute(&root.source)?;
    reject_sensitive(&root.source)?;
    let relative = below(&root.source, HOME).ok_or(ScopeError::ForbiddenRoot)?;
    let (namespace, app_path) = relative.split_once('/').ok_or(ScopeError::ForbiddenRoot)?;
    // Deliberately no arbitrary HOME children, hidden credential trees, shared
    // XDG containers, or complete Documents/Games roots. Add policies explicitly.
    if !matches!(namespace, "config" | "data" | "Documents" | "Games") {
        return Err(ScopeError::ForbiddenRoot);
    }
    let app_component = app_path
        .split('/')
        .next()
        .ok_or(ScopeError::ForbiddenRoot)?;
    if app_component.starts_with('.') {
        return Err(ScopeError::ForbiddenRoot);
    }
    match &root.logical_root {
        LogicalRoot::Home if matches!(namespace, "Documents" | "Games") => {
            if root.logical_relative != relative {
                return Err(ScopeError::MappingMismatch);
            }
        }
        LogicalRoot::XdgConfigHome if namespace == "config" => {
            if root.logical_relative != app_path {
                return Err(ScopeError::MappingMismatch);
            }
        }
        LogicalRoot::XdgDataHome if namespace == "data" => {
            if root.logical_relative != app_path {
                return Err(ScopeError::MappingMismatch);
            }
        }
        LogicalRoot::AppInstallRoot { app_id }
            if namespace == "Games" && app_id == &root.app_id =>
        {
            if !root.logical_relative.is_empty() {
                return Err(ScopeError::MappingMismatch);
            }
        }
        _ => return Err(ScopeError::MappingMismatch),
    }
    Ok(())
}

// Linux wire paths, independent of the desktop client's host OS. Reject ambiguous
// syntax instead of normalizing it into a different reviewed mapping. No URL
// decoding or shell expansion is performed; callers must not transform the result.
fn validate_relative(path: &str) -> Result<(), ScopeError> {
    if path.is_empty()
        || path.contains('\\')
        || path.contains(':')
        || path.chars().any(char::is_control)
        || path
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..")
    {
        return Err(ScopeError::InvalidPath);
    }
    Ok(())
}

fn validate_absolute(path: &str) -> Result<(), ScopeError> {
    validate_relative(path.strip_prefix('/').ok_or(ScopeError::InvalidPath)?)
}

/// Component-boundary prefix, including an empty logical install-root prefix.
fn below<'a>(path: &'a str, root: &str) -> Option<&'a str> {
    if root.is_empty() {
        Some(path)
    } else if path == root {
        Some("")
    } else {
        path.strip_prefix(root)?.strip_prefix('/')
    }
}

fn overlaps(a: &str, b: &str) -> bool {
    below(a, b).is_some() || below(b, a).is_some()
}

// Defense in depth, NOT proof that arbitrary app files contain no secrets. Trusted
// policy review and native per-entry exclusion remain mandatory. Deny descendants
// too, so a broad approved app root cannot opt known private/volatile names back in.
fn reject_sensitive(path: &str) -> Result<(), ScopeError> {
    for component in path.split('/') {
        let name = component.to_ascii_lowercase();
        if matches!(
            name.as_str(),
            "cache"
                | ".cache"
                | "shadercache"
                | "gpu-cache"
                | "code cache"
                | "run"
                | "pulse"
                | ".pulse"
                | "sunshine"
                | "credentials"
                | "keys"
                | ".ssh"
                | ".gnupg"
                | ".pki"
                | ".aws"
                | ".azure"
                | "gcloud"
                | "keyrings"
                | "kwalletd"
                | "kwalletd5"
                | "kwalletd6"
                | "google-chrome"
                | "google-chrome-beta"
                | "google-chrome-unstable"
                | "chromium"
                | "chromium-browser"
                | "brave-browser"
                | "microsoft-edge"
                | "mozilla"
                | ".mozilla"
                | "firefox"
                | "vivaldi"
                | "opera"
                | "steam"
                | ".steam"
                | ".local"
                | ".config"
                | ".noland"
                | "xauthority"
                | ".xauthority"
                | ".iceauthority"
                | "no-system-bus"
                | "health.json"
                | "health.tmp"
                | "logs"
                | "tmp"
                | "login data"
                | "web data"
                | "local state"
                | "cert9.db"
                | "key4.db"
        ) || ["secret", "credential", "cookie", "token", "keychain"]
            .iter()
            .any(|part| name.contains(part))
            || [
                ".pem", ".key", ".log", ".sock", ".socket", ".pid", ".lock", ".tmp",
            ]
            .iter()
            .any(|suffix| name.ends_with(suffix))
            || name.contains(".log.")
        {
            return Err(ScopeError::ForbiddenRoot);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity() -> ScopeIdentity {
        ScopeIdentity {
            instance_id: 42,
            session_generation: 7,
        }
    }

    fn session() -> SessionDescriptor<'static> {
        SessionDescriptor {
            identity: identity(),
            user: "noland-stream",
            uid: 999,
            gid: 999,
            display: ":190",
            paths: CURRENT_SESSION_PATHS,
        }
    }

    fn data_root() -> RootMapping {
        RootMapping {
            app_id: "example-game".into(),
            source: format!("{HOME}/data/example-game/saves"),
            logical_root: LogicalRoot::XdgDataHome,
            logical_relative: "example-game/saves".into(),
        }
    }

    #[test]
    fn exact_mapping_round_trip_is_only_a_plan() {
        let root = data_root();
        let plan = PlannedScope::new(session(), &[root.clone()], &[root.clone()]).unwrap();
        let source = format!("{}/slot 1.sav", root.source);
        let (logical, relative) = plan
            .plan_snapshot_path(identity(), &root.app_id, &source)
            .unwrap();
        assert_eq!(logical.as_token(), "$XDG_DATA_HOME");
        assert_eq!(relative, "example-game/saves/slot 1.sav");
        assert_eq!(
            plan.plan_restore_path(identity(), &root.app_id, &logical, &relative)
                .unwrap(),
            source
        );
        assert!(plan
            .pending_requirements()
            .contains(&PendingRequirement::ExplicitOperationApproval));
        assert_eq!(
            plan.session_paths().cache,
            "/opt/noland/runtime/session/cache"
        );
    }

    #[test]
    fn profile_named_accounts_are_valid_session_identities() {
        let mut descriptor = session();
        descriptor.user = "felipe_player";
        assert!(PlannedScope::new(descriptor, &[], &[]).is_ok());
        let mut descriptor = session();
        descriptor.user = "Root";
        assert_eq!(
            PlannedScope::new(descriptor, &[], &[]).unwrap_err(),
            ScopeError::InvalidSession
        );
    }

    #[test]
    fn preserves_canonical_app_identity_separately_from_paths() {
        for app_id in ["desktop:example-game", "bottles:My Game", "bottles:遊戲"] {
            let mut root = data_root();
            root.app_id = app_id.into();
            let plan = PlannedScope::new(session(), &[root.clone()], &[root.clone()]).unwrap();
            let source = format!("{}/slot.sav", root.source);
            let (logical, relative) = plan
                .plan_snapshot_path(identity(), app_id, &source)
                .unwrap();
            assert_eq!(
                plan.plan_restore_path(identity(), app_id, &logical, &relative)
                    .unwrap(),
                source
            );
        }
    }

    #[test]
    fn rejects_stale_identity_and_wrong_session_layout() {
        let root = data_root();
        let plan = PlannedScope::new(session(), &[root.clone()], &[root]).unwrap();
        for current in [
            ScopeIdentity {
                instance_id: 43,
                ..identity()
            },
            ScopeIdentity {
                session_generation: 8,
                ..identity()
            },
        ] {
            assert_eq!(plan.check_identity(current), Err(ScopeError::StaleScope));
        }
        let mut changed = session();
        changed.paths.config = "/opt/noland/runtime/session/.config";
        assert_eq!(
            PlannedScope::new(changed, &[], &[]),
            Err(ScopeError::InvalidSession)
        );
        let mut changed = session();
        changed.uid = 0;
        assert_eq!(
            PlannedScope::new(changed, &[], &[]),
            Err(ScopeError::InvalidSession)
        );
    }

    #[test]
    fn no_automatic_allowlist_or_source_to_logical_substitution() {
        let root = data_root();
        assert_eq!(
            PlannedScope::new(session(), &[], &[root.clone()]),
            Err(ScopeError::NotAllowlisted)
        );
        let mut renamed = root.clone();
        renamed.logical_relative = "other-game/saves".into();
        assert_eq!(
            PlannedScope::new(session(), &[renamed.clone()], &[renamed]),
            Err(ScopeError::MappingMismatch)
        );
        let mut narrower = root.clone();
        narrower.source.push_str("/worlds");
        narrower.logical_relative.push_str("/worlds");
        assert_eq!(
            PlannedScope::new(session(), &[root], &[narrower]),
            Err(ScopeError::NotAllowlisted)
        );
    }

    #[test]
    fn rejects_broad_private_and_external_roots_even_if_allowlisted() {
        for relative in [
            "",
            "config",
            "data",
            "cache/game",
            "run/game",
            "credentials/game",
            "Documents",
            "Games",
            ".ssh/game",
            "config/sunshine",
            "config/google-chrome/Default",
            "config/pulse",
            "data/keyrings",
            "data/game/keys",
            "data/game/cache",
        ] {
            let mut root = data_root();
            root.source = format!("{HOME}/{relative}");
            assert!(
                PlannedScope::new(session(), &[root.clone()], &[root]).is_err(),
                "{relative}"
            );
        }
        for source in [
            "/opt/noland",
            "/workspace/game",
            "/home/gamer/game",
            "/opt/noland/runtime/session-other/data/game",
        ] {
            let mut root = data_root();
            root.source = source.into();
            assert!(PlannedScope::new(session(), &[root.clone()], &[root]).is_err());
        }
    }

    #[test]
    fn restore_rejects_traversal_aliases_secrets_and_prefix_siblings() {
        let root = data_root();
        let plan = PlannedScope::new(session(), &[root.clone()], &[root.clone()]).unwrap();
        for relative in [
            "",
            "/etc/passwd",
            "../escape",
            "example-game/saves/../escape",
            "example-game/saves/./file",
            "example-game//saves/file",
            "example-game/saves/",
            "example-game/saves\\file",
            "C:/file",
            "example-game/saves/\0file",
            "example-game/saves/credentials.json",
            "example-game/saves/cache/file",
            "example-game/saves-other/file",
            "example-game/saves",
        ] {
            assert!(
                plan.plan_restore_path(identity(), &root.app_id, &root.logical_root, relative)
                    .is_err(),
                "{relative:?}"
            );
        }
        assert!(plan
            .plan_restore_path(
                identity(),
                "other-app",
                &root.logical_root,
                "example-game/saves/file"
            )
            .is_err());
    }

    #[test]
    fn deterministic_order_and_no_overlapping_roots() {
        let first = data_root();
        let mut second = first.clone();
        second.source = format!("{HOME}/config/example-game");
        second.logical_root = LogicalRoot::XdgConfigHome;
        second.logical_relative = "example-game".into();
        let policy = [first.clone(), second.clone()];
        let forward = PlannedScope::new(session(), &policy, &policy).unwrap();
        let reverse = PlannedScope::new(session(), &policy, &[second, first.clone()]).unwrap();
        assert_eq!(forward, reverse);
        assert_eq!(
            PlannedScope::new(session(), &policy, &[first.clone(), first.clone()]),
            Err(ScopeError::OverlappingRoots)
        );
        let mut child = first.clone();
        child.source.push_str("/worlds");
        child.logical_relative.push_str("/worlds");
        let overlapping = [first, child];
        assert_eq!(
            PlannedScope::new(session(), &overlapping, &overlapping),
            Err(ScopeError::OverlappingRoots)
        );
    }

    #[test]
    fn home_and_install_roots_are_narrow_and_cannot_alias_each_other() {
        let home = RootMapping {
            app_id: "example-game".into(),
            source: format!("{HOME}/Games/example-game"),
            logical_root: LogicalRoot::Home,
            logical_relative: "Games/example-game".into(),
        };
        let install = RootMapping {
            logical_root: LogicalRoot::AppInstallRoot {
                app_id: home.app_id.clone(),
            },
            logical_relative: String::new(),
            ..home.clone()
        };
        let plan = PlannedScope::new(session(), &[install.clone()], &[install.clone()]).unwrap();
        assert_eq!(
            plan.plan_restore_path(
                identity(),
                &install.app_id,
                &install.logical_root,
                "bin/game"
            )
            .unwrap(),
            format!("{}/bin/game", install.source)
        );
        assert!(PlannedScope::new(session(), &[home.clone()], &[home.clone()]).is_ok());
        let aliases = [home, install];
        assert_eq!(
            PlannedScope::new(session(), &aliases, &aliases),
            Err(ScopeError::OverlappingRoots)
        );
    }
}
