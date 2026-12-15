// SPDX-License-Identifier: GPL-3.0-only
use super::{
    connection_token::{self, portable_id, Connection},
    provider_profiles::repository_key_from_state,
    rclone_adapter,
    shared_storage_manager::infer_provider_from_label,
};
use crate::{
    models::{
        app_state::{PersistedAppState, SharedStorageProfileSecret},
        application_bundle::{ProfileReference, StorageCredential, StorageProvider},
    },
    services::{app_context::AppContext, clipboard},
};
use std::collections::{HashMap, HashSet};
use tauri::{State, WebviewWindow};
use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogKind};
use zeroize::Zeroizing;

type Result<T> = std::result::Result<T, &'static str>;
type Entry = (ProfileReference, SharedStorageProfileSecret);
const INVALID: &str = "A connection is incomplete or unsupported. Check the source computer.";
const FAILED: &str = "Could not transfer the connections. Check local secret storage.";
static TRANSFER: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn provider(reference: &ProfileReference) -> Result<StorageProvider> {
    reference
        .provider
        .clone()
        .or_else(|| infer_provider_from_label(&reference.provider_label))
        .ok_or(INVALID)
}

fn collect(state: &PersistedAppState) -> Result<Vec<Connection>> {
    let mut profiles = Vec::new();
    for reference in &state.shared_storage_profiles {
        let kind = provider(reference)?;
        if kind == StorageProvider::FastStore {
            continue;
        }
        let secret = state
            .shared_storage_credentials
            .profiles
            .get(&reference.id)
            .ok_or(INVALID)?;
        let key =
            Zeroizing::new(repository_key_from_state(state, &reference.id).map_err(|_| INVALID)?);
        // Static forms also contain redundant password inputs. Only transfer
        // the typed credential and the adapter's routing/OAuth configuration.
        let fields = secret
            .provider_fields
            .iter()
            .filter(|(name, _)| {
                !matches!(
                    name.as_str(),
                    "prefix"
                        | "access_key_id"
                        | "secret_access_key"
                        | "session_token"
                        | "key_id"
                        | "application_key"
                        | "service_account_json"
                        | "account_name"
                        | "account_key"
                        | "username"
                        | "password"
                        | "private_key"
                        | "passphrase"
                )
            })
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect();
        profiles.push(Connection {
            id: portable_id(&reference.id),
            name: reference.display_name.clone(),
            provider: serde_json::to_value(kind)
                .map_err(|_| INVALID)?
                .as_str()
                .ok_or(INVALID)?
                .into(),
            bucket: reference.bucket.clone(),
            prefix: reference.prefix.clone(),
            fields,
            credentials: serde_json::to_value(&secret.credentials).map_err(|_| INVALID)?,
            repository_key_hex: hex::encode(key.as_ref()),
        });
    }
    Ok(profiles)
}

fn prepare(mut p: Connection) -> Result<Entry> {
    let kind: StorageProvider =
        serde_json::from_value(p.provider.clone().into()).map_err(|_| INVALID)?;
    let credentials: StorageCredential =
        serde_json::from_value(p.credentials.take()).map_err(|_| INVALID)?;
    let fields: HashMap<_, _> = std::mem::take(&mut p.fields).into_iter().collect();
    let input = rclone_adapter::to_input(
        &kind,
        &credentials,
        &fields,
        p.bucket.as_deref(),
        p.prefix.as_deref(),
        "transfer",
    )
    .map_err(|_| INVALID)?;
    if kind == StorageProvider::FastStore
        || (input.provider.uses_bucket_root() && p.bucket.is_none())
        || (kind == StorageProvider::Sftp
            && !fields
                .get("host_keys")
                .is_some_and(|v| !v.trim().is_empty()))
    {
        return Err(INVALID);
    }
    // Validate the actual adapter locally. The token cannot grant destination
    // verification, choose the default for an existing setup or start a transfer.
    noland_rclone_adapter::session_from_input(
        &input,
        "transfer",
        noland_rclone_adapter::TokenMode::Operation,
    )
    .map_err(|_| INVALID)?;
    Ok((
        ProfileReference {
            id: std::mem::take(&mut p.id),
            display_name: std::mem::take(&mut p.name),
            provider_label: kind.label().into(),
            provider: Some(kind),
            bucket: p.bucket.take(),
            prefix: p.prefix.take(),
            active: false,
            destination_ready: false,
        },
        SharedStorageProfileSecret {
            credentials,
            provider_fields: fields,
            repository_key_hex: std::mem::take(&mut p.repository_key_hex),
        },
    ))
}

fn append(state: &mut PersistedAppState, entries: Vec<Entry>) -> Result<usize> {
    let mut existing: HashSet<_> = state
        .shared_storage_profiles
        .iter()
        .map(|p| portable_id(&p.id))
        .collect();
    existing.extend(
        state
            .shared_storage_credentials
            .profiles
            .keys()
            .map(|id| portable_id(id)),
    );
    let fresh: Vec<_> = entries
        .into_iter()
        .filter(|(p, _)| existing.insert(p.id.clone()))
        .collect();
    let count = fresh.len();
    if state.shared_storage_profiles.len() + count > 256 {
        return Err("Too many saved connections.");
    }
    for (mut reference, secret) in fresh {
        reference.active = state.shared_storage_profiles.is_empty();
        state
            .shared_storage_credentials
            .profiles
            .insert(reference.id.clone(), secret);
        state.shared_storage_profiles.push(reference);
    }
    Ok(count)
}

#[tauri::command]
pub async fn transfer_storage_connections(
    window: WebviewWindow,
    context: State<'_, AppContext>,
    passphrase: String,
    token: Option<String>,
) -> Result<usize> {
    let passphrase = Zeroizing::new(passphrase);
    if window.label() != "main" {
        return Err(FAILED);
    }
    let _guard = TRANSFER
        .try_lock()
        .map_err(|_| "A connection transfer is already in progress.")?;
    let message = if token.is_some() {
        "Add connections and their encryption keys from this token? Only import tokens you trust. Existing connections and the main key will be kept."
    } else {
        "Copy all saved cloud credentials and their encryption keys to the clipboard in an encrypted token? Anyone with both the token and passphrase can access those accounts and backups. FastStore requires a separate sign-in."
    };
    let confirmed = tokio::task::spawn_blocking(move || {
        window
            .dialog()
            .message(message)
            .title("No Land · Transfer connections")
            .parent(&window)
            .buttons(MessageDialogButtons::OkCancel)
            .kind(MessageDialogKind::Warning)
            .blocking_show()
    })
    .await
    .map_err(|_| FAILED)?;
    if !confirmed {
        return Err("Transfer canceled.");
    }
    if let Some(token) = token {
        let entries = tokio::task::spawn_blocking(move || {
            connection_token::open(&token, &passphrase)?
                .into_iter()
                .map(prepare)
                .collect::<Result<Vec<_>>>()
        })
        .await
        .map_err(|_| FAILED)??;
        let mut result = Err(FAILED);
        context
            .update_state(|state| result = append(state, entries))
            .await
            .map_err(|_| FAILED)?;
        let added = result?;
        if added > 0 {
            super::browse::invalidate_context(context.inner());
        }
        Ok(added)
    } else {
        let profiles = collect(&*context.state.read().await)?;
        let count = profiles.len();
        tokio::task::spawn_blocking(move || {
            let encrypted = connection_token::seal(profiles, &passphrase)?;
            clipboard::copy_connection_token(encrypted)
                .map_err(|_| "Could not copy the token to the clipboard.")?;
            Ok(count)
        })
        .await
        .map_err(|_| FAILED)?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::shared_storage::shared_storage_manager::SharedStorageManager;

    fn fixture(id: &str, key: &str) -> Entry {
        (
            ProfileReference {
                id: id.into(),
                provider: Some(StorageProvider::BackblazeB2),
                provider_label: "Backblaze B2".into(),
                display_name: id.into(),
                bucket: Some("test-bucket".into()),
                prefix: Some("source".into()),
                active: true,
                destination_ready: true,
            },
            SharedStorageProfileSecret {
                credentials: StorageCredential::BackblazeB2 {
                    key_id: "test-id".into(),
                    application_key: "test-private".into(),
                },
                provider_fields: HashMap::new(),
                repository_key_hex: key.repeat(32),
            },
        )
    }

    #[test]
    fn transfers_are_additive_and_reexports_preserve_distinct_keys() {
        let mut source = PersistedAppState::default();
        source.shared_storage_credentials.repository_key_hex = "11".repeat(32);
        let (profile, secret) = fixture("original", "99");
        source
            .shared_storage_credentials
            .profiles
            .insert(profile.id.clone(), secret);
        source.shared_storage_profiles.push(profile);
        let mut target = PersistedAppState::default();
        target.shared_storage_credentials.repository_key_hex = "22".repeat(32);
        let (profile, secret) = fixture("local", "77");
        target
            .shared_storage_credentials
            .profiles
            .insert(profile.id.clone(), secret);
        target.shared_storage_profiles.push(profile);
        let pass = "synthetic passphrase";
        let token = connection_token::seal(collect(&source).unwrap(), pass).unwrap();
        let entries = || {
            connection_token::open(&token, pass)
                .unwrap()
                .into_iter()
                .map(|p| prepare(p).unwrap())
                .collect()
        };
        assert_eq!(append(&mut target, entries()).unwrap(), 1);
        assert_eq!(append(&mut target, entries()).unwrap(), 0);
        assert_eq!(
            SharedStorageManager::profile_from_state(&target, None)
                .unwrap()
                .profile
                .id,
            "local"
        );
        assert_eq!(
            repository_key_from_state(&target, "local").unwrap(),
            [0x22; 32]
        );
        let id = portable_id("original");
        assert!(!target.shared_storage_profiles[1].destination_ready);
        assert_eq!(repository_key_from_state(&target, &id).unwrap(), [0x11; 32]);
        let public = serde_json::to_string(&target).unwrap();
        assert!(!public.contains("test-private") && !public.contains(&"11".repeat(32)));
        let profiles = collect(&target).unwrap();
        assert_eq!(profiles[0].repository_key_hex, "22".repeat(32));
        assert_eq!(profiles[1].repository_key_hex, "11".repeat(32));
        target.shared_storage_credentials.profiles.remove(&id);
        assert!(repository_key_from_state(&target, &id).is_err());
    }
}
