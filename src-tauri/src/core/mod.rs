pub mod app_config;
pub mod backup;
pub mod cache_cleanup;
pub mod cancel_token;
pub mod central_repo;
#[cfg(windows)]
mod cli_binary_switch;
pub mod cli_release_check;
#[cfg(windows)]
pub(crate) mod cli_self_update;
#[cfg(windows)]
pub(crate) mod cli_self_update_recovery;
mod cli_update_archive;
#[cfg(windows)]
mod cli_update_handoff;
#[cfg(windows)]
mod cli_update_journal;
pub mod cli_update_manifest;
#[cfg(windows)]
mod cli_update_ticket;
pub mod companion_cli;
pub mod config;
pub mod content_hash;
pub mod credential_migration;
pub mod credentials;
pub(crate) mod desktop_cli_setup;
#[cfg(windows)]
mod desktop_cli_windows;
pub mod device_sync;
pub mod explore_sources;
pub mod featured_skills;
pub mod git_fetcher;
pub mod github_auth;
pub mod github_download;
pub mod github_publish;
pub mod github_search;
pub mod installer;
pub mod onboarding;
pub mod profile_sync;
pub mod project_skills;
pub mod registry;
pub mod skill_files;
pub mod skill_store;
pub mod skills_search;
pub mod source_repair;
pub mod sync_engine;
pub mod temp_cleanup;
pub mod tool_adapters;
pub mod webdav;

use std::path::PathBuf;

use anyhow::{Context, Result};

/// Expand a path that may start with `~` or `~/` into an absolute path.
///
/// Shared by command handlers and the explore module so `~` expansion behaves
/// identically everywhere. Returns an error for empty input.
pub fn expand_home_path(input: &str) -> Result<PathBuf> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        anyhow::bail!("storage path is empty");
    }
    if trimmed == "~" {
        let home = dirs::home_dir().context("failed to resolve home directory")?;
        return Ok(home);
    }
    if let Some(stripped) = trimmed.strip_prefix("~/") {
        let home = dirs::home_dir().context("failed to resolve home directory")?;
        return Ok(home.join(stripped));
    }
    Ok(PathBuf::from(trimmed))
}
