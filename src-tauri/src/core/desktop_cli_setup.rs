//! First-use companion registration. A failed check leaves the desktop usable.
//! No PATH or database edits. Windows may promote its verified owned companion.
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use anyhow::Result;
use serde::Serialize;
use tauri::utils::config::BundleType;

use super::cli_release_check::check_bundled_release;
use super::cli_update_manifest::{ReleaseState, VerifiedManifest};
use super::companion_cli::{self, CliIdentity, Registration, State, MAX_BINARY};
use super::config::{APP_IDENTIFIER, PRODUCT_NAME};

pub(crate) type DesktopCliSetup = Arc<OnceLock<DesktopCliStatus>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
enum Outcome {
    Checking,
    Disabled,
    NotInstalled,
    InvalidBundle,
    Unverified,
    Blocked,
    Installed,
    Current,
    NeedsUpdate,
    Newer,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DesktopCliStatus {
    state: Outcome,
    #[serde(skip_serializing_if = "Option::is_none")]
    command: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    on_path: Option<bool>,
}

fn status(state: Outcome) -> DesktopCliStatus {
    DesktopCliStatus {
        state,
        command: None,
        on_path: None,
    }
}

pub(crate) fn snapshot(setup: &DesktopCliSetup) -> DesktopCliStatus {
    setup
        .get()
        .cloned()
        .unwrap_or_else(|| status(Outcome::Checking))
}

pub(crate) fn on_startup() -> DesktopCliStatus {
    if !cfg!(all(
        not(debug_assertions),
        not(test),
        any(windows, target_os = "macos")
    )) || companion_cli::version(env!("CARGO_PKG_VERSION")).is_err()
    {
        return status(Outcome::Disabled);
    }
    let base = if cfg!(windows) {
        dirs::data_local_dir()
    } else {
        dirs::home_dir()
    };
    let (Ok(exe), Some(base)) = (std::env::current_exe(), base) else {
        return status(Outcome::NotInstalled);
    };
    setup_at(
        &exe,
        &base,
        tauri::utils::platform::bundle_type(),
        check_bundled_release,
        #[cfg(windows)]
        super::desktop_cli_windows::register_and_follow,
        #[cfg(not(windows))]
        companion_cli::register_bundled_cli,
    )
}

fn installation_marker(exe: &Path, base: &Path, windows: bool) -> Option<PathBuf> {
    if !base.is_absolute() || !exe.is_absolute() {
        return None;
    }
    if windows {
        let dir = base.join(PRODUCT_NAME);
        let expected = dir.join(concat!(env!("CARGO_PKG_NAME"), ".exe"));
        return exe
            .as_os_str()
            .eq_ignore_ascii_case(expected.as_os_str())
            .then(|| dir.join("uninstall.exe"));
    }
    if exe.starts_with("/Volumes")
        || exe
            .components()
            .any(|p| p.as_os_str() == "AppTranslocation")
    {
        return None;
    }
    for applications in [PathBuf::from("/Applications"), base.join("Applications")] {
        let contents = applications
            .join(format!("{PRODUCT_NAME}.app"))
            .join("Contents");
        if exe == contents.join("MacOS").join(env!("CARGO_PKG_NAME")) {
            return Some(contents.join("Info.plist"));
        }
    }
    None
}

fn regular_file_size(path: &Path) -> Option<u64> {
    companion_cli::metadata(path)
        .ok()
        .flatten()
        .filter(|meta| meta.is_file() && meta.len() > 0)
        .map(|meta| meta.len())
}

fn setup_at(
    exe: &Path,
    base: &Path,
    bundle_type: Option<BundleType>,
    check: impl FnOnce() -> Result<VerifiedManifest>,
    register: impl FnOnce(CliIdentity) -> Result<Registration>,
) -> DesktopCliStatus {
    if cfg!(windows) && !matches!(bundle_type, Some(BundleType::Nsis)) {
        return status(Outcome::NotInstalled);
    }
    let Some(marker) = installation_marker(exe, base, cfg!(windows)) else {
        return status(Outcome::NotInstalled);
    };
    let Some(parent) = exe.parent() else {
        return status(Outcome::NotInstalled);
    };
    if companion_cli::check_directory(parent).is_err()
        || regular_file_size(exe).is_none()
        || regular_file_size(&marker).is_none()
    {
        return status(Outcome::NotInstalled);
    }
    let bundled = parent.join(companion_cli::command_name());
    let Some(size) = regular_file_size(&bundled).filter(|n| *n <= MAX_BINARY) else {
        return status(Outcome::InvalidBundle);
    };
    let Ok(release) = check() else {
        return status(Outcome::Unverified);
    };
    if release.state != ReleaseState::Current
        || release.version != env!("CARGO_PKG_VERSION")
        || tauri::utils::platform::target_triple().ok().as_deref()
            != Some(release.asset.target.as_str())
    {
        return status(Outcome::Unverified);
    }
    if size != release.asset.binary_size {
        return status(Outcome::InvalidBundle);
    }
    // Registration reopens the source, verifies its SHA-256 before any publication,
    // checks ownership and refuses conflicting entries on PATH.
    let Ok(registration) = register(CliIdentity {
        product: format!("{APP_IDENTIFIER}.cli"),
        target: release.asset.target,
        version: release.version,
        binary_sha256: release.asset.binary_sha256,
    }) else {
        return status(Outcome::Blocked);
    };
    DesktopCliStatus {
        state: match registration.state {
            State::Installed => Outcome::Installed,
            State::Current => Outcome::Current,
            State::NeedsUpdate => Outcome::NeedsUpdate,
            State::Newer => Outcome::Newer,
        },
        command: Some(registration.command),
        on_path: Some(registration.on_path),
    }
}

#[cfg(test)]
#[path = "tests/desktop_cli_setup.rs"]
mod tests;
