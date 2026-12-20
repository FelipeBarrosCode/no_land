// SPDX-License-Identifier: GPL-3.0-only
//! Operation-scoped restore knowledge. Inputs are authenticated metadata and
//! already collected local bindings. This module never inspects the filesystem.
use crate::{BundleManifest, LogicalRoot, LogicalRootMap, Result, StateError};
use serde::{Deserialize, Serialize};
use std::{
    borrow::Cow,
    collections::{btree_map::Entry, BTreeMap},
    path::{Component, Path, PathBuf},
};

pub const FRAME: &str = "path_knowledge_v1";
pub fn native_key(app: &str, root: &str) -> String {
    format!("quicksave-v1-{}-{}", hex::encode(app), hex::encode(root))
}
const LIMIT: usize = 128;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Anchor {
    Documents,
    SavedGames,
    Local,
    Roaming,
    LocalLow,
    Config,
    Data,
    ApplicationSupport,
    SteamUserdata,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PortablePath {
    pub anchor: Anchor,
    pub suffix: String,
}

fn valid(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= 4096
        && !text.contains(['\\', ':'])
        && !text.chars().any(char::is_control)
        && text.split('/').all(|s| !matches!(s, "" | "." | ".."))
}

fn suffix(path: &Path, parent: &Path) -> Option<String> {
    let rest = path.strip_prefix(parent).ok()?;
    let text = rest
        .components()
        .map(|c| match c {
            Component::Normal(name) => name.to_str(),
            _ => None,
        })
        .collect::<Option<Vec<_>>>()?
        .join("/");
    valid(&text).then_some(text)
}

/// Never infer an account from a display name or from a host path hint.
pub fn steam_id(bundle: &BundleManifest) -> Option<u32> {
    let id = bundle
        .app
        .app_id
        .as_str()
        .strip_prefix("steam:")?
        .split('@')
        .next()?
        .parse::<u32>()
        .ok()?;
    (id != 0 && bundle.app.steam_app_id.is_none_or(|n| n == id)).then_some(id)
}

#[derive(Clone, Debug, Default)]
pub struct Anchors(BTreeMap<Anchor, PathBuf>);

impl Anchors {
    pub fn session(roots: &LogicalRootMap) -> Self {
        let mut anchors = Self::default();
        for (key, path) in [
            (Anchor::Documents, &roots.documents),
            (Anchor::Config, &roots.xdg_config_home),
            (Anchor::Data, &roots.xdg_data_home),
            (Anchor::SteamUserdata, &roots.steam_userdata),
        ] {
            if let Some(path) = path {
                anchors.bind(key, path.clone());
            }
        }
        anchors
    }

    pub fn bind(&mut self, key: Anchor, path: PathBuf) {
        if path.is_absolute()
            && path.parent().is_some()
            && !path.components().any(|p| p == Component::ParentDir)
        {
            self.0.insert(key, path);
        }
    }

    pub fn proton(&mut self, prefix: &Path) {
        let user = prefix.join("drive_c/users/steamuser");
        for (key, relative) in [
            (Anchor::Local, "AppData/Local"),
            (Anchor::LocalLow, "AppData/LocalLow"),
            (Anchor::Roaming, "AppData/Roaming"),
            (Anchor::SavedGames, "Saved Games"),
            (Anchor::Documents, "Documents"),
        ] {
            self.bind(key, user.join(relative));
        }
    }

    pub fn describe(&self, path: &Path) -> Option<PortablePath> {
        let (&anchor, base) = self
            .0
            .iter()
            .filter(|(_, base)| path.starts_with(base))
            .max_by_key(|(_, base)| base.components().count())?;
        if self.0.values().filter(|other| *other == base).count() != 1 {
            return None;
        }
        Some(PortablePath {
            anchor,
            suffix: suffix(path, base)?,
        })
    }

    /// Only write portable, app-scoped facts to the encrypted manifest. No
    /// machine-specific parent, user name, or executable rule crosses devices.
    pub fn record<'a>(
        &self,
        manifest: &mut BundleManifest,
        bindings: impl IntoIterator<Item = (&'a str, &'a Path, &'a str)>,
    ) -> Result<()> {
        let mut rows = BTreeMap::new();
        for (token, path, role) in bindings {
            if !matches!(role, "save" | "config" | "data") {
                continue;
            }
            if let Some(location) = self.describe(path) {
                if token.len() > 4096
                    || rows.len() >= LIMIT
                    || rows.insert(token, location).is_some()
                {
                    return Err(StateError::Invalid(
                        "invalid portable root inventory".into(),
                    ));
                }
            }
        }
        if !rows.is_empty() {
            manifest.environment[FRAME] = serde_json::to_value(rows)?;
        }
        Ok(())
    }

    /// Compatibility is a property of an application and runtime, not a
    /// blanket AppData -> XDG substitution. Preserve every component after
    /// the exact matched application prefix, including profile identifiers.
    pub fn translate(&self, id: Option<u32>, source: &PortablePath) -> Option<PathBuf> {
        use Anchor::*;
        if !valid(&source.suffix) {
            return None;
        }
        let variants: &[(Anchor, &str)] = match id {
            Some(413150) => &[
                (Roaming, "StardewValley/Saves"),
                (Config, "StardewValley/Saves"),
            ],
            Some(105600) => &[
                (Documents, "My Games/Terraria"),
                (Data, "Terraria"),
                (ApplicationSupport, "Terraria"),
            ],
            _ => &[],
        };
        for &(anchor, prefix) in variants {
            if anchor != source.anchor {
                continue;
            }
            if let Ok(rest) = Path::new(&source.suffix).strip_prefix(prefix) {
                // Documents exists on macOS and Linux too, but the Windows
                // Terraria layout is only applicable to a Windows profile.
                let mut targets = variants
                    .iter()
                    .filter(|(key, _)| *key != Documents || self.0.contains_key(&Roaming))
                    .filter_map(|(key, dest)| {
                        let path = self.0.get(key)?.join(dest);
                        Some(if rest.as_os_str().is_empty() {
                            path
                        } else {
                            path.join(rest)
                        })
                    });
                let first = targets.next()?;
                return targets.next().is_none().then_some(first);
            }
        }
        self.0
            .get(&source.anchor)
            .map(|base| base.join(&source.suffix))
    }
}

pub fn portable_paths(bundle: &BundleManifest) -> Result<BTreeMap<String, PortablePath>> {
    let Some(frame) = bundle.environment.get(FRAME) else {
        return Ok(BTreeMap::new());
    };
    let rows = frame
        .as_object()
        .filter(|obj| obj.len() <= LIMIT)
        .ok_or_else(|| StateError::Invalid("invalid portable path frame".into()))?;
    rows.iter()
        .map(|(token, value)| {
            if token.len() > 4096
                || LogicalRoot::parse(token).is_none_or(|root| root.as_token() != *token)
                || value.as_object().is_none_or(|obj| obj.len() != 2)
                || value["suffix"].as_str().is_none_or(|s| !valid(s))
                || value["anchor"].as_str().is_none_or(|s| s.len() > 32)
            {
                return Err(StateError::Invalid("invalid portable path".into()));
            }
            Ok((token.clone(), serde_json::from_value(value.clone())?))
        })
        .collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Evidence {
    Portable,
    Observed,
    Confirmed,
}

/// One app/profile/operation per registry. Equal-priority disagreement is
/// sticky until a stronger local binding disambiguates it.
#[derive(Default)]
pub struct PathKnowledge {
    bindings: BTreeMap<String, (Evidence, Option<PathBuf>)>,
}

impl PathKnowledge {
    pub fn observe(&mut self, token: &str, path: PathBuf, evidence: Evidence) -> Result<()> {
        if token.len() > 4096
            || token.is_empty()
            || !path.is_absolute()
            || path.parent().is_none()
            || path.as_os_str().len() > 32768
            || path.components().any(|c| c == Component::ParentDir)
        {
            return Err(StateError::UnsafePath(
                "invalid local restore binding".into(),
            ));
        }
        let full = self.bindings.len() >= LIMIT;
        match self.bindings.entry(token.to_owned()) {
            Entry::Vacant(slot) => {
                if full {
                    return Err(StateError::Invalid("too many restore bindings".into()));
                }
                slot.insert((evidence, Some(path)));
            }
            Entry::Occupied(mut slot) => {
                let (rank, old) = slot.get_mut();
                if evidence > *rank {
                    *rank = evidence;
                    *old = Some(path);
                } else if evidence == *rank && old.as_ref() != Some(&path) {
                    *old = None;
                }
            }
        }
        Ok(())
    }

    pub fn resolve(&self, token: &str) -> Result<Option<&Path>> {
        match self.bindings.get(token) {
            None => Ok(None),
            Some((_, Some(path))) => Ok(Some(path)),
            Some((_, None)) => Err(StateError::Conflict(
                "ambiguous application path; select a destination".into(),
            )),
        }
    }
}

/// Local rules only. No script parsing, globbing, sequential rewrites or
/// substitution inside arbitrary filenames. A rule can move a directory tree
/// or one exact file; unmatched entries borrow the original manifest string.
#[derive(Clone, Debug, Default)]
pub struct RelativeRules(BTreeMap<String, BTreeMap<String, (String, bool)>>);

impl RelativeRules {
    pub fn insert(&mut self, token: &str, from: &str, to: &str, tree: bool) -> Result<()> {
        if !valid(from)
            || !valid(to)
            || token.is_empty()
            || token.len() > 4096
            || self.0.values().map(BTreeMap::len).sum::<usize>() >= LIMIT
        {
            return Err(StateError::Invalid("invalid restore path rule".into()));
        }
        let group = self.0.entry(token.to_owned()).or_default();
        match group.entry(from.to_owned()) {
            Entry::Vacant(e) => {
                e.insert((to.to_owned(), tree));
            }
            Entry::Occupied(e) if e.get().0 == to && e.get().1 == tree => (),
            Entry::Occupied(_) => {
                return Err(StateError::Conflict("ambiguous restore path rule".into()))
            }
        }
        Ok(())
    }

    pub fn apply<'a>(&self, token: &str, path: &'a str) -> Result<Cow<'a, str>> {
        let Some(group) = self.0.get(token) else {
            return Ok(Cow::Borrowed(path));
        };
        let mut prefix = path;
        loop {
            if let Some((replacement, tree)) = group.get(prefix) {
                if *tree || prefix == path {
                    if !valid(path) {
                        return Err(StateError::UnsafePath("unsafe remapped path".into()));
                    }
                    return Ok(Cow::Owned(format!(
                        "{replacement}{}",
                        &path[prefix.len()..]
                    )));
                }
            }
            let Some((parent, _)) = prefix.rsplit_once('/') else {
                break;
            };
            prefix = parent;
        }
        Ok(Cow::Borrowed(path))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn home() -> PathBuf {
        std::env::temp_dir().join("uncreated-reconciliation-fixture")
    }

    #[test]
    fn predicted_paths_preserve_profile_and_do_not_touch_disk() {
        let new = home();
        let mut from = Anchors::default();
        from.bind(Anchor::Roaming, new.join("old"));
        let path = from
            .describe(&new.join("old/StardewValley/Saves/Farm_123"))
            .unwrap();
        let mut to = Anchors::default();
        to.bind(Anchor::Config, new.join("redirected"));
        assert_eq!(
            to.translate(Some(413150), &path).unwrap(),
            new.join("redirected/StardewValley/Saves/Farm_123")
        );
        assert!(to.translate(Some(413151), &path).is_none());
        let mut proton = Anchors::default();
        proton.proton(&new);
        assert_eq!(
            proton.translate(None, &path).unwrap(),
            new.join("drive_c/users/steamuser/AppData/Roaming/StardewValley/Saves/Farm_123")
        );
        assert!(!new.exists());
    }

    #[test]
    fn terraria_uses_runtime_specific_documents() {
        let mut linux = Anchors::default();
        linux.bind(Anchor::Documents, home().join("Documents"));
        linux.bind(Anchor::Data, home().join("data"));
        let source = PortablePath {
            anchor: Anchor::Documents,
            suffix: "My Games/Terraria/Worlds".into(),
        };
        assert_eq!(
            linux.translate(Some(105600), &source),
            Some(home().join("data/Terraria/Worlds"))
        );
    }

    #[test]
    fn identical_priority_disagreement_requires_local_confirmation() {
        let mut index = PathKnowledge::default();
        for name in ["one", "two", "one"] {
            index
                .observe("app", home().join(name), Evidence::Observed)
                .unwrap();
        }
        assert!(index.resolve("app").is_err());
        index
            .observe("app", home().join("chosen"), Evidence::Confirmed)
            .unwrap();
        assert_eq!(
            index.resolve("app").unwrap().unwrap(),
            home().join("chosen")
        );
    }

    #[test]
    #[ignore = "manual in-memory scaling measurement"]
    fn measure_reconciliation() {
        use std::{hint::black_box, time::Instant};
        for count in [1, 16, 128] {
            let tokens: Vec<_> = (0..count).map(|n| format!("root:{n}")).collect();
            let mut paths = PathKnowledge::default();
            let mut rules = RelativeRules::default();
            for token in &tokens {
                paths
                    .observe(token, home().join("game"), Evidence::Observed)
                    .unwrap();
                rules.insert(token, "previous", "current", true).unwrap();
            }
            let start = Instant::now();
            for i in 0..100_000 {
                black_box(paths.resolve(black_box(&tokens[i % count])).unwrap());
            }
            let elapsed = start.elapsed();
            let start = Instant::now();
            for i in 0..100_000 {
                black_box(
                    rules
                        .apply(&tokens[i % count], black_box("previous/slot.dat"))
                        .unwrap(),
                );
            }
            eprintln!(
                "{count} roots: lookup {} ns, prefix rewrite {} ns",
                elapsed.as_nanos() / 100_000,
                start.elapsed().as_nanos() / 100_000
            );
        }
    }

    #[test]
    fn component_rules_handle_renames_once_without_widening_scope() {
        let mut rules = RelativeRules::default();
        rules.insert("data", "old", "new", true).unwrap();
        rules
            .insert("data", "old/A.dat", "new/B.dat", false)
            .unwrap();
        rules.insert("data", "new", "other", true).unwrap();
        assert_eq!(rules.apply("data", "old/A.dat").unwrap(), "new/B.dat");
        assert_eq!(
            rules.apply("data", "old/profile/save").unwrap(),
            "new/profile/save"
        );
        assert!(matches!(
            rules.apply("data", "older/a").unwrap(),
            Cow::Borrowed(_)
        ));
        assert!(matches!(
            rules.apply("other", "old/a").unwrap(),
            Cow::Borrowed(_)
        ));
        assert!(rules.insert("data", "old", "other", true).is_err());
        for bad in ["../escape", "/root", "C:/other", "a\\b", "a//b", "x/./y"] {
            assert!(rules.insert("data", "x", bad, false).is_err());
        }
    }
}
