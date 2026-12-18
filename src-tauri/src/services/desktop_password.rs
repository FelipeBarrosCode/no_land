use std::time::Duration;

use crate::errors::{AppError, AppResult};

use super::{
    app_context::AppContext,
    platform_credentials::{validate_desktop_username, validate_platform_password},
    remote_exec::RemoteExec,
};

const SCRIPT: &str = include_str!("../../scripts/set_desktop_password.sh");
const RENAME_SCRIPT: &str = include_str!("../../scripts/rename_desktop_user.sh");

/// Prepare the frozen profile-named account on new machines, then apply the
/// password only during initial/incomplete setup. Legacy machines have no
/// frozen identity and retain their existing desktop account.
pub async fn provision(
    context: &AppContext,
    remote: &RemoteExec,
    instance_id: u64,
) -> AppResult<()> {
    let desktop_username = {
        let state = context.state.read().await;
        let server = state
            .provisioned_servers
            .iter()
            .find(|s| s.instance_id == instance_id)
            .ok_or_else(|| {
                AppError::InvalidInput("Remote machine is not tracked locally".into())
            })?;
        if server.steps.desktop_password_configured
            || server.steps.sunshine_configured
            || server.steps.post_provision_completed
        {
            return Ok(());
        }
        server.desktop_username.clone()
    };
    if let Some(target) = desktop_username.as_deref() {
        let source = &context.config.audio_target_user;
        validate_desktop_username(target).map_err(AppError::InvalidInput)?;
        if source != target {
            rename_desktop_user(remote, source, target).await?;
        }
    }
    apply(context, remote, instance_id).await
}

/// Applies the saved platform password to just one configured desktop account.
/// No SSH configuration, username, home directory, or root password is changed.
pub async fn apply(context: &AppContext, remote: &RemoteExec, instance_id: u64) -> AppResult<()> {
    let password = {
        let state = context.state.read().await;
        if !state
            .provisioned_servers
            .iter()
            .any(|s| s.instance_id == instance_id)
        {
            return Err(AppError::InvalidInput(
                "Remote machine is not tracked locally".into(),
            ));
        }
        state.credentials.app_password.clone()
    };
    let target = {
        let state = context.state.read().await;
        state
            .provisioned_servers
            .iter()
            .find(|server| server.instance_id == instance_id)
            .and_then(|server| server.desktop_username.clone())
            .unwrap_or_else(|| context.config.audio_target_user.clone())
    };
    validate_platform_password(&password).map_err(AppError::InvalidInput)?;
    let command = password_command(&target, remote.is_root())?;
    // Move the secret into SSH stdin; never interpolate it into the command.
    let mut input = password.into_bytes();
    input.splice(..0, format!("{target}:").bytes());
    input.push(b'\n');
    let remote = remote.clone();
    let result = tokio::task::spawn_blocking(move || {
        remote.ssh_with_stdin(&command, input, Duration::from_secs(45))
    })
    .await
    .map_err(|_| AppError::Command("Remote desktop password task failed".into()))??;
    if result.status_code != 0 || result.stdout.trim() != "NOLAND_DESKTOP_PASSWORD_SET" {
        let message = match result.status_code {
            41 => "Desktop account is missing or privileged; root passwords cannot be changed",
            42 => "Remote password-management tools are missing",
            43 => "Linux rejected the desktop password; check the remote password policy",
            44 => "Could not verify that the desktop account has an unlocked password",
            _ => "Could not apply the desktop password; check SSH access and root or passwordless sudo privileges",
        };
        return Err(AppError::Provisioning(message.into()));
    }
    context
        .update_state(|state| {
            if let Some(server) = state
                .provisioned_servers
                .iter_mut()
                .find(|s| s.instance_id == instance_id)
            {
                server.steps.desktop_password_configured = true;
            }
        })
        .await?;
    Ok(())
}

async fn rename_desktop_user(remote: &RemoteExec, source: &str, target: &str) -> AppResult<()> {
    validate_desktop_username(source).map_err(AppError::InvalidInput)?;
    let escaped_script = RENAME_SCRIPT.replace('\'', "'\\''");
    let escaped_source = source.replace('\'', "'\\''");
    let escaped_target = target.replace('\'', "'\\''");
    let prefix = if remote.is_root() {
        ""
    } else {
        "sudo -n -k -- "
    };
    let command =
        format!("{prefix}sh -c '{escaped_script}' sh '{escaped_source}' '{escaped_target}'");
    let remote = remote.clone();
    let result = tokio::task::spawn_blocking(move || remote.ssh(&command, Duration::from_secs(90)))
        .await
        .map_err(|_| AppError::Command("Remote desktop account task failed".into()))??;
    if result.status_code != 0 || result.stdout.trim() != "NOLAND_DESKTOP_USER_READY" {
        return Err(AppError::Provisioning(
            rename_desktop_user_error(result.status_code, &result.stdout).into(),
        ));
    }
    Ok(())
}

fn rename_desktop_user_error(status_code: i32, stdout: &str) -> &'static str {
    let reason = stdout
        .lines()
        .find_map(|line| line.strip_prefix("NOLAND_DESKTOP_USER_ERROR "));
    match (status_code, reason) {
        (41, _) | (_, Some("privileged_account")) => {
            "The template desktop account is missing or privileged; root accounts cannot be renamed"
        }
        (42, _) | (_, Some("source_account_missing")) => {
            "The template desktop account was not found on the new machine"
        }
        (43, _) | (_, Some("target_account_conflict")) => {
            "The profile username already belongs to a different account on the new machine"
        }
        (44, _) | (_, Some("invalid_home" | "target_home_conflict")) => {
            "The profile-named desktop home conflicts with an existing path"
        }
        (45, _) | (_, Some("account_rename_failed")) => {
            "Linux could not rename the template desktop account after its session stopped"
        }
        (46, _) | (_, Some("primary_group_lookup_failed")) => {
            "Could not resolve the desktop account's primary group during rename"
        }
        (47, _) | (_, Some("primary_group_rename_failed")) => {
            "Linux could not rename the desktop account's primary group"
        }
        (48, _) | (_, Some("desktop_session_still_active")) => {
            "The template desktop session did not stop, so the account was left unchanged; retry after the session exits"
        }
        _ => "Could not prepare the profile-named desktop account on the new machine; the account was left unchanged",
    }
}

fn password_command(target: &str, root_ssh: bool) -> AppResult<String> {
    let bytes = target.as_bytes();
    if target == "root"
        || bytes.is_empty()
        || bytes.len() > 32
        || !(bytes[0].is_ascii_lowercase() || bytes[0] == b'_')
        || !bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"_-".contains(b))
    {
        return Err(AppError::InvalidInput(
            "Desktop account must be a non-root Linux username".into(),
        ));
    }
    let script = SCRIPT.replace('\'', "'\\''");
    // -k prevents cached sudo authentication from silently consuming no password.
    // Never use sudo -S: its input must not be mixed with the chpasswd record.
    let prefix = if root_ssh { "" } else { "sudo -n -k -- " };
    Ok(format!("{prefix}sh -c '{script}' sh '{target}'"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_account_failures_report_safe_actionable_reasons() {
        assert!(rename_desktop_user_error(
            48,
            "NOLAND_DESKTOP_USER_ERROR desktop_session_still_active"
        )
        .contains("session did not stop"));
        assert!(
            rename_desktop_user_error(45, "NOLAND_DESKTOP_USER_ERROR account_rename_failed")
                .contains("after its session stopped")
        );
        assert!(
            rename_desktop_user_error(43, "NOLAND_DESKTOP_USER_ERROR target_account_conflict")
                .contains("different account")
        );
        assert!(rename_desktop_user_error(1, "untrusted remote output")
            .contains("account was left unchanged"));
    }

    #[test]
    fn rejects_root_and_command_injection_targets() {
        for target in [
            "",
            "root",
            "-user",
            "user:name",
            "user\nroot",
            "us'er",
            "user;id",
            "usér",
        ] {
            assert!(password_command(target, true).is_err());
        }
        assert!(password_command(&"a".repeat(33), true).is_err());
    }

    #[test]
    fn preserves_key_auth_and_keeps_sudo_off_password_stdin() {
        assert!(password_command("user", true)
            .unwrap()
            .starts_with("sh -c "));
        let command = password_command("user", false).unwrap();
        assert!(command.starts_with("sudo -n -k -- sh -c "));
        assert!(!command.contains("sshd_config"));
        assert!(!command.contains("usermod"));
    }
}
