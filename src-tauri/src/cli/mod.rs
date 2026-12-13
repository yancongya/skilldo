//! SkillDo command-line interface.
//!
//! This module is an alternative front-end to the same `core` business logic
//! that powers the Tauri desktop client. It exists so that AI coding agents
//! (and humans) can read and manage skills from a plain terminal without
//! launching the GUI. The CLI and the GUI share the exact same SQLite
//! database, so state stays in sync across both.
//!
//! Output convention (agent-native, inspired by CLI-Anything):
//! - Default output is human-readable.
//! - `--json` emits structured JSON suitable for programmatic consumption.
//! - Errors print to stderr and exit with a non-zero code.

use std::io::Read;
use std::path::PathBuf;
use std::process::{Command, ExitCode};

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use serde::{Deserialize, Serialize};

use crate::core::app_config::{
    export_config_json, load_app_config, parse_config_json, save_app_config_impl, AppConfig,
    CurrentAuthorConfig, WebDavConfig,
};
use crate::core::backup::{export_full_backup, restore_full_backup, RestoreReport};
use crate::core::credential_migration::migrate_legacy_credentials;
use crate::core::credentials::{BwVaultCredentialProvider, CredentialProvider, GITHUB_TOKEN_ALIAS};
use crate::core::device_sync::{
    device_publish, device_pull, device_status, device_status_uninitialized, DevicePipelineReport,
};
use crate::core::explore_sources::{self, ExploreSourceConfig};
use crate::core::github_auth::compute_github_token_status;
use crate::core::github_publish::RepoNameStrategy;
use crate::core::installer;
use crate::core::profile_sync::{
    apply_profile_preview, check_profile_connection, export_profile_with_report,
    import_profile_json, latest_profile_receipt, preview_profile, preview_profile_resume,
    resume_profile, synchronize_profile, ConflictStrategy, ProfileStep, ProfileSyncReport,
};
use crate::core::project_skills::{inspect_project, remember_project_path};
use crate::core::registry;
use crate::core::skill_store::{default_db_path_cli, SkillOriginRecord, SkillStore};
use crate::core::source_repair::{
    migrate_git_origin_override, repair_skill_source, repair_skill_sources,
};
use crate::core::tool_adapters;
use crate::core::webdav::{download_backup, upload_backup};

#[derive(Parser)]
#[command(
    version,
    about = "SkillDo CLI - manage AI agent skills from the terminal (agent-native)",
    long_about = None
)]
pub struct Cli {
    #[command(subcommand)]
    command: Commands,

    /// Output results as JSON for programmatic/agent consumption.
    #[arg(long, global = true)]
    json: bool,

    /// Override the SQLite database path (defaults to the shared app data dir).
    #[arg(long, global = true)]
    db: Option<PathBuf>,
}

#[derive(Subcommand)]
enum Commands {
    /// Inspect local and managed Skills without installing or updating them.
    Registry {
        #[command(subcommand)]
        action: RegistryAction,
    },
    /// List skills currently managed by SkillDo.
    List {
        /// Filter by syncability: all | syncable | local.
        #[arg(long, default_value = "all", value_parser = ["all", "syncable", "local"])]
        filter: String,
    },
    /// Show installation status of supported AI tools.
    Status,
    /// Browse the skill market across configured sources.
    Explore {
        /// Filter query for online/json sources.
        #[arg(short, long)]
        query: Option<String>,
    },
    /// Manage explore sources (read-only `list` in this release).
    Sources {
        #[command(subcommand)]
        action: SourcesAction,
    },
    /// Install a skill from a Git repository or local path.
    Install {
        /// Git repository URL (HTTPS, SSH) or local filesystem path.
        #[arg(long)]
        url: String,
        /// Optional display name for the skill.
        #[arg(long)]
        name: Option<String>,
        /// Skip confirmation prompts (agent mode).
        #[arg(long, default_value_t = false)]
        yes: bool,
    },
    /// Sync a skill to a specific AI tool.
    Sync {
        /// Skill ID or name to sync.
        #[arg(long)]
        skill: String,
        /// Target tool key (e.g. claude_code, codex, cursor).
        #[arg(long)]
        tool: String,
        /// Target scope: global or project.
        #[arg(long, default_value = "global", value_parser = ["global", "project"])]
        scope: String,
        /// Project root, required when --scope project.
        #[arg(long)]
        project_path: Option<String>,
    },
    /// Remove a skill from a specific AI tool (unsync).
    Unsync {
        /// Skill ID or name.
        #[arg(long)]
        skill: String,
        /// Target tool key.
        #[arg(long)]
        tool: String,
        /// Target scope: global or project.
        #[arg(long, default_value = "global", value_parser = ["global", "project"])]
        scope: String,
        /// Project root, required when --scope project.
        #[arg(long)]
        project_path: Option<String>,
    },
    /// Check or apply a signed update to the SkillDo CLI itself.
    SelfUpdate {
        /// Read release metadata without downloading or installing a binary.
        #[arg(long, required_unless_present_any = ["apply", "resume", "cancel", "status", "claim"], conflicts_with_all = ["apply", "resume", "cancel", "status", "claim"])]
        check: bool,
        /// Explicitly submit an update for an owned Windows CLI; do not change Skills.
        #[arg(long, conflicts_with_all = ["resume", "cancel", "status", "claim"])]
        apply: bool,
        /// Finish an already-switched Windows update using its submitted transaction ID.
        #[arg(long, value_name = "TRANSACTION", conflicts_with_all = ["cancel", "status", "claim"])]
        resume: Option<String>,
        /// Cancel a verified, not-yet-switched Windows transaction without replacing the CLI.
        #[arg(long, value_name = "TRANSACTION", conflicts_with_all = ["status", "claim"])]
        cancel: Option<String>,
        /// Read the authenticated pending transaction, if any, without changing files.
        #[arg(long, conflicts_with = "claim")]
        status: bool,
        /// Verify a standard Windows standalone CLI before enabling its owned upgrade path.
        #[arg(long)]
        claim: bool,
    },
    /// Update a skill from its source.
    Update {
        /// Skill ID or name to update.
        #[arg(long)]
        skill: Option<String>,
        /// Update managed Git copies only; never run package generators or overwrite developer checkouts.
        #[arg(long, default_value_t = false)]
        all: bool,
        /// Skip confirmation prompts (agent mode).
        #[arg(long, default_value_t = false)]
        yes: bool,
    },
    /// Track an existing skill from a local source directory (no Git fetch/pull).
    TrackLocal {
        /// Skill ID or name.
        #[arg(long)]
        skill: String,
        /// Directory containing the authoritative SKILL.md.
        #[arg(long)]
        path: PathBuf,
        /// Confirm changing this Skill's source metadata to the local directory.
        #[arg(long, default_value_t = false)]
        yes: bool,
    },
    /// Link a skill to a live external development directory (no copying).
    LinkLocal {
        /// Target skill name or ID. Defaults to the source directory name.
        /// Existing skills are converted in place; unknown names create a skill.
        #[arg(long)]
        skill: Option<String>,
        /// Directory containing the authoritative SKILL.md.
        #[arg(long)]
        path: PathBuf,
        /// Confirm replacing the central copy with a live link.
        #[arg(long, default_value_t = false)]
        yes: bool,
    },
    /// Delete a skill and remove all its sync targets.
    Delete {
        /// Skill ID or name to delete.
        #[arg(long)]
        skill: String,
        /// Skip confirmation prompts (agent mode).
        #[arg(long, default_value_t = false)]
        yes: bool,
    },
    /// Commit and push changes for a git-managed skill.
    Push {
        /// Skill ID or name to push.
        #[arg(long)]
        skill: String,
        /// Commit message.
        #[arg(short, long)]
        message: Option<String>,
        /// Skip confirmation prompts (agent mode).
        #[arg(long, default_value_t = false)]
        yes: bool,
    },
    /// Repo-ify a local (not-yet-Git) skill: create a GitHub repo, push, and
    /// track it so future updates go through the standard publish path.
    Publish {
        /// Skill ID or name to repo-ify.
        #[arg(long)]
        skill: String,
        /// GitHub repository name (defaults to a slug of the skill name).
        #[arg(long)]
        repo_name: Option<String>,
        /// Owner/org for the new repository (defaults to the authenticated user).
        #[arg(long)]
        owner: Option<String>,
        /// Create a public repository. Repositories are private by default.
        #[arg(long, default_value_t = false)]
        public: bool,
        /// Commit message.
        #[arg(short, long)]
        message: Option<String>,
        /// Skip confirmation prompts (agent mode). External push still requires this.
        #[arg(long, default_value_t = false)]
        yes: bool,
    },
    /// View or modify the unified application config (settings).
    Config {
        #[command(subcommand)]
        action: ConfigAction,
    },
    /// Manage the GitHub token used for private/rate-limited fetches.
    Github {
        #[command(subcommand)]
        action: GithubAction,
    },
    /// Migrate historical credentials to BWVault.
    Credentials {
        #[command(subcommand)]
        action: CredentialsAction,
    },
    /// Detect and configure the current environment author.
    Author {
        #[command(subcommand)]
        action: Option<AuthorAction>,
    },
    /// Inspect project-local Skill directories supported by installed tools.
    Project {
        #[command(subcommand)]
        action: ProjectAction,
    },
    /// Back up the full state (settings + skills list) to a file or WebDAV.
    Backup {
        #[command(subcommand)]
        target: BackupTarget,
    },
    /// Restore the full state from a file or WebDAV backup.
    Restore {
        #[command(subcommand)]
        target: RestoreTarget,
    },
    /// Synchronize the portable desired-state profile across computers.
    Profile {
        #[command(subcommand)]
        action: ProfileAction,
    },
    /// Run the complete cross-device status, pull, or publish workflow.
    Device {
        #[command(subcommand)]
        action: DeviceAction,
    },
    /// Audit or repair managed Skill source metadata.
    Repair {
        #[command(subcommand)]
        action: RepairAction,
    },
}

#[derive(Subcommand)]
enum RegistryAction {
    /// List registered directories and existing managed Skills.
    List,
    /// Find Skills under an explicit root; never registers them. Depth 6, 10,000 entries, 512 Skills.
    Scan {
        #[arg(long)]
        root: PathBuf,
    },
    /// Remember one directory locally without moving, deploying or updating it.
    Register {
        #[arg(long)]
        path: PathBuf,
    },
}

#[derive(Subcommand)]
enum SourcesAction {
    /// List configured explore sources.
    List,
    /// Add a new explore source.
    Add {
        /// Display name for the source.
        #[arg(long)]
        name: String,
        /// Source kind: featured_json | skills_sh | json_index | git_index.
        #[arg(long)]
        kind: String,
        /// Endpoint URL or path for the source.
        #[arg(long)]
        endpoint: String,
        /// Enable the source immediately (default: enabled).
        #[arg(long, default_value_t = true)]
        enabled: bool,
    },
    /// Edit an existing explore source.
    Edit {
        /// Source id to edit.
        #[arg(long)]
        id: String,
        /// New display name.
        #[arg(long)]
        name: Option<String>,
        /// New source kind.
        #[arg(long)]
        kind: Option<String>,
        /// New endpoint URL or path.
        #[arg(long)]
        endpoint: Option<String>,
        /// New enabled flag.
        #[arg(long)]
        enabled: Option<bool>,
    },
    /// Remove an explore source.
    Remove {
        /// Source id to remove.
        #[arg(long)]
        id: String,
    },
    /// Enable an explore source.
    Enable {
        /// Source id to enable.
        #[arg(long)]
        id: String,
    },
    /// Disable an explore source.
    Disable {
        /// Source id to disable.
        #[arg(long)]
        id: String,
    },
}

#[derive(Subcommand)]
enum ConfigAction {
    /// Print the full config (or a single key) as JSON / text.
    Get {
        /// Optional config key (language, storage_path, github_token,
        /// git_cache_cleanup_days, git_cache_ttl_secs, webdav.url, ...).
        /// Omit to print the whole config.
        key: Option<String>,
    },
    /// Set a config value by key (dotted keys like `webdav.url` supported).
    Set {
        /// Config key to set.
        key: String,
        /// New value.
        value: Option<String>,
        /// Read the value from stdin (recommended for secrets).
        #[arg(long, default_value_t = false)]
        stdin: bool,
    },
    /// Export the config (settings only) to a JSON file or stdout.
    Export {
        /// Output path. Prints to stdout when omitted.
        path: Option<String>,
    },
    /// Import the config (settings only) from a JSON file.
    Import {
        /// Input path.
        path: String,
    },
}

#[derive(Subcommand)]
enum AuthorAction {
    /// Show configured author plus locally detected gh/git identity.
    Status,
    /// Detect the author from authenticated gh, falling back to git config.
    Detect {
        /// Persist the detected identity and add its GitHub login to myGitOwners.
        #[arg(long, default_value_t = false)]
        apply: bool,
    },
    /// Explicitly set the current environment author.
    Set {
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        email: Option<String>,
        #[arg(long)]
        github_login: Option<String>,
    },
}

#[derive(Subcommand)]
enum ProjectAction {
    /// List Skill folders found in all supported project-local directories.
    Skills {
        /// Project root (defaults to current directory).
        #[arg(long)]
        path: Option<String>,
    },
}

#[derive(Subcommand)]
#[allow(clippy::enum_variant_names)]
enum GithubAction {
    /// Store the GitHub token.
    TokenSet {
        /// Read the token from stdin instead of exposing it in argv.
        #[arg(long)]
        stdin: bool,
    },
    /// Report whether a GitHub token is configured without revealing it.
    TokenGet,
    /// Validate the stored token against GitHub.
    TokenValidate,
}

#[derive(Subcommand)]
enum CredentialsAction {
    /// Store historical SQLite credentials in BWVault and compact the database.
    Migrate {
        #[arg(long, default_value_t = false)]
        yes: bool,
    },
}

#[derive(Subcommand)]
enum BackupTarget {
    /// Back up to a local JSON file (or stdout when no path given).
    File {
        /// Output path. Prints to stdout when omitted.
        path: Option<String>,
    },
    /// Back up to the configured WebDAV server.
    Webdav,
}

#[derive(Subcommand)]
enum RestoreTarget {
    /// Restore from a local JSON file.
    File {
        /// Input path.
        path: String,
    },
    /// Restore from the configured WebDAV server.
    Webdav,
}

#[derive(Subcommand)]
enum ProfileAction {
    /// Check WebDAV Profile access with a read-only GET request.
    Check,
    /// Compare local and remote profiles without changing either side.
    Status,
    /// Preview WebDAV synchronization without changing either side.
    Preview {
        #[arg(long, default_value = "abort", value_parser = ["abort", "local", "remote"])]
        strategy: String,
        /// Include deletions in the proposed changes.
        #[arg(long)]
        yes: bool,
    },
    /// Apply the matching preview only if the local and remote state still match.
    Apply {
        /// Token printed by profile preview, using the same --strategy and --yes options.
        #[arg(long)]
        token: String,
        #[arg(long, default_value = "abort", value_parser = ["abort", "local", "remote"])]
        strategy: String,
        /// Apply deletions included in the preview.
        #[arg(long)]
        yes: bool,
    },
    /// Read the latest local guarded execution receipt. No network request.
    Receipt,
    /// Check the latest receipt against local files and WebDAV; only --token confirms a retry.
    Resume {
        /// A fresh token from profile resume. The original conflict and deletion scope is fixed.
        #[arg(long)]
        token: Option<String>,
    },
    /// Merge and upload the Profile without updating upstream Skills.
    Sync {
        /// Also apply deletions propagated from another computer.
        #[arg(long, default_value_t = false)]
        yes: bool,
        /// Unsupported; run skilldo update --skill <name> separately.
        #[arg(long, default_value_t = false)]
        update_skills: bool,
    },
    /// Export the portable Profile to a local JSON file.
    Export {
        /// Output file path.
        path: String,
    },
    /// Import and apply a local Profile JSON file.
    Import {
        /// Input file path.
        path: String,
        /// Conflict strategy: abort | local | remote.
        #[arg(long, default_value = "abort", value_parser = ["abort", "local", "remote"])]
        strategy: String,
        /// Also apply deletions from the imported Profile.
        #[arg(long, default_value_t = false)]
        yes: bool,
    },
    /// Resolve current WebDAV conflicts and synchronize.
    Resolve {
        /// Select local or remote values for every reported conflict.
        #[arg(long, value_parser = ["local", "remote"])]
        strategy: String,
        /// Also apply deletions selected by the resolved Profile.
        #[arg(long, default_value_t = false)]
        yes: bool,
    },
}

#[derive(Subcommand)]
enum DeviceAction {
    /// Inspect local, repository, and WebDAV state without changing it.
    /// An absent database is reported as partial; unsupported schemas are not migrated.
    Status,
    /// Pull the WebDAV Profile and apply repository/package/config changes.
    Pull {
        /// Also apply deletions propagated by another device.
        #[arg(long, default_value_t = false)]
        yes: bool,
    },
    /// Push owned changes, then upload Profile and full backup.
    Publish {
        /// Allow Git commits and pushes for owned repositories.
        #[arg(long, default_value_t = false)]
        yes: bool,
        /// Unsupported; run skilldo update --skill <name> separately.
        #[arg(long, default_value_t = false)]
        update_skills: bool,
    },
}

#[derive(Subcommand)]
enum RepairAction {
    /// Detect local records whose source path belongs to a Git repository.
    Sources {
        /// Apply high-confidence repairs. Omit for a read-only dry run.
        #[arg(long, default_value_t = false)]
        apply: bool,
    },
    /// Reconnect one Skill to a verified Git remote and subpath.
    Source {
        /// Skill ID or name.
        #[arg(long)]
        skill: String,
        /// Git repository URL. The repository is cloned before any write.
        #[arg(long)]
        url: String,
        /// Directory containing SKILL.md inside the repository.
        #[arg(long)]
        subpath: Option<String>,
        /// Apply after remote identity validation. Omit for a dry run.
        #[arg(long, default_value_t = false)]
        apply: bool,
    },
    /// Migrate a verified Git Skill from local-copy override to Git updates.
    /// Make a private full-state backup with `skilldo backup file <path>` before applying.
    Origin {
        /// Skill ID or name.
        #[arg(long)]
        skill: String,
        /// Git repository URL already recorded for this Skill.
        #[arg(long)]
        url: String,
        /// Skill directory inside the repository.
        #[arg(long)]
        subpath: Option<String>,
        /// Preview the verified migration without changing the database.
        #[arg(long, default_value_t = false, conflicts_with = "apply")]
        dry_run: bool,
        /// Apply after remote verification. Create a private full-state backup first.
        #[arg(long, default_value_t = false, conflicts_with = "dry_run")]
        apply: bool,
    },
}

/// Minimal stderr logger for the standalone CLI binary.
///
/// The GUI installs tauri-plugin-log; without a logger every `log::warn!`
/// emitted by `core` (e.g. "junction failed, falling back to a copy") is
/// silently dropped in CLI mode. Warnings go to stderr so `--json` stdout
/// stays machine-readable.
struct CliLogger;

impl log::Log for CliLogger {
    fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
        metadata.level() <= log::Level::Warn
    }

    fn log(&self, record: &log::Record<'_>) {
        if self.enabled(record.metadata()) {
            eprintln!("[skilldo] {}: {}", record.level(), record.args());
        }
    }

    fn flush(&self) {}
}

static CLI_LOGGER: CliLogger = CliLogger;

/// Entry point invoked from the `skilldo` binary.
pub fn run() -> ExitCode {
    #[cfg(windows)]
    if std::env::args_os().nth(1).as_deref()
        == Some(std::ffi::OsStr::new(
            crate::core::cli_self_update::HELPER_MODE,
        ))
    {
        return match crate::core::cli_self_update::run_windows_update_helper() {
            Ok(()) => ExitCode::SUCCESS,
            Err(_) => ExitCode::FAILURE,
        };
    }
    let _ = log::set_logger(&CLI_LOGGER);
    log::set_max_level(log::LevelFilter::Warn);
    let wants_json = std::env::args().any(|arg| arg == "--json");
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(error) => {
            use clap::error::ErrorKind;
            if matches!(
                error.kind(),
                ErrorKind::DisplayHelp | ErrorKind::DisplayVersion
            ) {
                print!("{error}");
                return ExitCode::SUCCESS;
            }
            if wants_json {
                let output = serde_json::json!({
                    "ok": false,
                    "error": error.to_string()
                });
                eprintln!("{}", serde_json::to_string(&output).unwrap_or_default());
            } else {
                let _ = error.print();
            }
            return ExitCode::from(2);
        }
    };
    execute(cli).unwrap_or_else(|err| {
        if wants_json {
            let output = serde_json::json!({
                "ok": false,
                "error": format!("{err:#}")
            });
            eprintln!("{}", serde_json::to_string(&output).unwrap_or_default());
        } else {
            eprintln!("error: {:#}", err);
        }
        ExitCode::FAILURE
    })
}

fn open_store(db: Option<&PathBuf>) -> Result<SkillStore> {
    let db_path = match db {
        Some(p) => p.clone(),
        None => default_db_path_cli().context("failed to resolve default database path")?,
    };
    let store = SkillStore::new(db_path.clone());
    store
        .ensure_schema()
        .with_context(|| format!("failed to open db at \"{}\"", db_path.display()))?;
    // Keep legacy-database migration in sync with the desktop client. A failed
    // migration is non-fatal for read commands, so only surface it as a warning.
    if let Err(err) = crate::core::skill_store::migrate_legacy_db_if_needed(store.db_path()) {
        eprintln!("warning: failed to migrate legacy database: {:#}", err);
    }
    Ok(store)
}

fn read_only_db_path(db: Option<&PathBuf>) -> Result<PathBuf> {
    // default_db_path_cli and open_store can create directories or migrate a legacy database.
    Ok(match db {
        Some(path) => path.clone(),
        None => dirs::data_dir()
            .context("failed to resolve user data dir")?
            .join(crate::core::skill_store::APP_IDENTIFIER)
            .join("skills_hub.db"),
    })
}

fn open_existing_profile_store(db: Option<&PathBuf>) -> Result<SkillStore> {
    use crate::core::skill_store::SCHEMA_VERSION;
    use rusqlite::{Connection, OpenFlags};

    let path = read_only_db_path(db)?;
    let conn = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .context("Profile preview/apply requires an initialized SkillDo database")?;
    let version: i32 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if version != SCHEMA_VERSION {
        anyhow::bail!("Profile preview/apply requires the current SkillDo database schema");
    }
    Ok(SkillStore::new(path))
}

fn execute(cli: Cli) -> Result<ExitCode> {
    if let Commands::SelfUpdate {
        check,
        apply,
        resume,
        cancel,
        status,
        claim,
    } = &cli.command
    {
        return if *check {
            cmd_self_update_check(cli.json)
        } else if *apply {
            cmd_self_update_apply(cli.json)
        } else if let Some(transaction) = resume {
            cmd_self_update_resume(transaction, cli.json)
        } else if let Some(transaction) = cancel {
            cmd_self_update_cancel(transaction, cli.json)
        } else if *status {
            cmd_self_update_status(cli.json)
        } else if *claim {
            cmd_self_update_claim(cli.json)
        } else {
            anyhow::bail!("Expected a self-update action")
        };
    }
    if matches!(
        &cli.command,
        Commands::Device {
            action: DeviceAction::Status
        }
    ) {
        let report = match SkillStore::open_device_diagnostics(read_only_db_path(cli.db.as_ref())?)?
        {
            Some(snapshot) => device_status(&snapshot)?,
            None => device_status_uninitialized(),
        };
        print_device_report(&report, cli.json)?;
        return Ok(device_exit_code(&report));
    }

    let store = if matches!(&cli.command, Commands::Registry { .. }) {
        SkillStore::new(read_only_db_path(cli.db.as_ref())?)
    } else if matches!(
        &cli.command,
        Commands::Profile {
            action: ProfileAction::Preview { .. }
                | ProfileAction::Apply { .. }
                | ProfileAction::Receipt
                | ProfileAction::Resume { .. }
        }
    ) {
        open_existing_profile_store(cli.db.as_ref())?
    } else {
        open_store(cli.db.as_ref())?
    };

    match cli.command {
        Commands::SelfUpdate { .. } => unreachable!("self-update skips the Skill database"),
        Commands::Registry { action } => cmd_registry(&store, action, cli.json),
        Commands::List { filter } => cmd_list(&store, &filter, cli.json),
        Commands::Status => cmd_status(cli.json),
        Commands::Explore { query } => cmd_explore(&store, query, cli.json),
        Commands::Sources { action } => match action {
            SourcesAction::List => cmd_sources_list(&store, cli.json),
            SourcesAction::Add {
                name,
                kind,
                endpoint,
                enabled,
            } => cmd_sources_add(&store, &name, &kind, &endpoint, enabled, cli.json),
            SourcesAction::Edit {
                id,
                name,
                kind,
                endpoint,
                enabled,
            } => cmd_sources_edit(&store, &id, name, kind, endpoint, enabled, cli.json),
            SourcesAction::Remove { id } => cmd_sources_remove(&store, &id, cli.json),
            SourcesAction::Enable { id } => cmd_sources_toggle(&store, &id, true, cli.json),
            SourcesAction::Disable { id } => cmd_sources_toggle(&store, &id, false, cli.json),
        },
        Commands::Config { action } => match action {
            ConfigAction::Get { key } => cmd_config_get(&store, key.as_deref(), cli.json),
            ConfigAction::Set { key, value, stdin } => {
                cmd_config_set(&store, &key, value.as_deref(), stdin, cli.json)
            }
            ConfigAction::Export { path } => cmd_config_export(&store, path.as_deref(), cli.json),
            ConfigAction::Import { path } => cmd_config_import(&store, &path, cli.json),
        },
        Commands::Github { action } => match action {
            GithubAction::TokenSet { stdin } => {
                if !stdin {
                    anyhow::bail!(
                        "请使用 `skilldo github token-set --stdin`，避免令牌出现在命令参数中"
                    );
                }
                let mut token = String::new();
                std::io::stdin().read_to_string(&mut token)?;
                cmd_github_token_set(&store, token.trim_end_matches(['\r', '\n']), cli.json)
            }
            GithubAction::TokenGet => cmd_github_token_get(&store, cli.json),
            GithubAction::TokenValidate => cmd_github_token_validate(&store, None, cli.json),
        },
        Commands::Credentials { action } => match action {
            CredentialsAction::Migrate { yes } => {
                if !yes {
                    anyhow::bail!("请显式使用 --yes 确认迁移旧凭据到 BWVault");
                }
                let report =
                    migrate_legacy_credentials(&store, &BwVaultCredentialProvider::default())?;
                if cli.json {
                    print_json(&report)
                } else {
                    println!(
                        "GitHub: {:?}; WebDAV: {:?}; database compacted: {}",
                        report.github_token, report.webdav_password, report.database_compacted
                    );
                    Ok(())
                }
            }
        },
        Commands::Author { action } => match action.unwrap_or(AuthorAction::Status) {
            AuthorAction::Status => cmd_author_status(&store, cli.json),
            AuthorAction::Detect { apply } => cmd_author_detect(&store, apply, cli.json),
            AuthorAction::Set {
                name,
                email,
                github_login,
            } => cmd_author_set(&store, name, email, github_login, cli.json),
        },
        Commands::Project { action } => match action {
            ProjectAction::Skills { path } => cmd_project_skills(&store, path.as_deref(), cli.json),
        },
        Commands::Backup { target } => match target {
            BackupTarget::File { path } => cmd_backup_file(&store, path.as_deref(), cli.json),
            BackupTarget::Webdav => cmd_backup_webdav(&store, cli.json),
        },
        Commands::Restore { target } => match target {
            RestoreTarget::File { path } => return cmd_restore_file(&store, &path, cli.json),
            RestoreTarget::Webdav => return cmd_restore_webdav(&store, cli.json),
        },
        Commands::Profile { action } => match action {
            ProfileAction::Check => cmd_profile_check(&store, cli.json),
            ProfileAction::Status => cmd_profile_status(&store, cli.json),
            ProfileAction::Preview { strategy, yes } => {
                cmd_profile_preview(&store, ConflictStrategy::parse(&strategy)?, yes, cli.json)
            }
            ProfileAction::Apply {
                token,
                strategy,
                yes,
            } => {
                let report = apply_profile_preview(
                    &store,
                    yes,
                    ConflictStrategy::parse(&strategy)?,
                    &token,
                )?;
                return finish_profile_change(&report, cli.json);
            }
            ProfileAction::Receipt => {
                let receipt = latest_profile_receipt(&store)?;
                if cli.json {
                    print_json(&receipt)
                } else {
                    println!(
                        "Latest Profile execution: {} (attempt {}) strategy={} deletions={}",
                        receipt.run_id, receipt.attempt, receipt.strategy, receipt.apply_deletions
                    );
                    print_profile_steps(&receipt.steps);
                    Ok(())
                }
            }
            ProfileAction::Resume { token: Some(token) } => {
                return finish_profile_change(&resume_profile(&store, &token)?, cli.json);
            }
            ProfileAction::Resume { token: None } => {
                let plan = preview_profile_resume(&store)?;
                if cli.json {
                    print_json(&plan)
                } else {
                    println!(
                        "Remaining steps: {} strategy={} deletions={}",
                        plan.run_id, plan.strategy, plan.apply_deletions
                    );
                    if plan.reconciled_upload {
                        println!("  WebDAV already contains the exact upload; no resend.");
                    }
                    print_profile_steps(&plan.steps);
                    for reason in plan.blockers {
                        println!("  blocked: {reason}");
                    }
                    if let Some(token) = plan.token {
                        println!("Token: {token}");
                    }
                    Ok(())
                }
            }
            ProfileAction::Sync { yes, update_skills } => {
                return cmd_profile_sync(&store, yes, update_skills, cli.json);
            }
            ProfileAction::Export { path } => cmd_profile_export(&store, &path, cli.json),
            ProfileAction::Import {
                path,
                strategy,
                yes,
            } => return cmd_profile_import(&store, &path, &strategy, yes, cli.json),
            ProfileAction::Resolve { strategy, yes } => {
                return cmd_profile_resolve(&store, &strategy, yes, cli.json);
            }
        },
        Commands::Device { action } => {
            let report = match action {
                DeviceAction::Status => {
                    unreachable!("status diagnostics skip database initialization")
                }
                DeviceAction::Pull { yes } => device_pull(&store, yes),
                DeviceAction::Publish { yes, update_skills } => {
                    device_publish(&store, yes, update_skills)
                }
            }?;
            print_device_report(&report, cli.json)?;
            return Ok(device_exit_code(&report));
        }
        Commands::Repair { action } => match action {
            RepairAction::Sources { apply } => cmd_repair_sources(&store, apply, cli.json),
            RepairAction::Source {
                skill,
                url,
                subpath,
                apply,
            } => cmd_repair_source(&store, &skill, &url, subpath.as_deref(), apply, cli.json),
            RepairAction::Origin {
                skill,
                url,
                subpath,
                dry_run,
                apply,
            } => {
                if dry_run == apply {
                    anyhow::bail!("请明确指定 --dry-run 或 --apply");
                }
                cmd_repair_origin(&store, &skill, &url, subpath.as_deref(), apply, cli.json)
            }
        },
        Commands::Install { url, name, yes } => cmd_install(&store, &url, name, yes, cli.json),
        Commands::TrackLocal { skill, path, yes } => {
            cmd_track_local(&store, &skill, &path, yes, cli.json)
        }
        Commands::LinkLocal { skill, path, yes } => {
            cmd_link_local(&store, skill.as_deref(), &path, yes, cli.json)
        }
        Commands::Sync {
            skill,
            tool,
            scope,
            project_path,
        } => cmd_sync(
            &store,
            &skill,
            &tool,
            &scope,
            project_path.as_deref(),
            cli.json,
        ),
        Commands::Unsync {
            skill,
            tool,
            scope,
            project_path,
        } => cmd_unsync(
            &store,
            &skill,
            &tool,
            &scope,
            project_path.as_deref(),
            cli.json,
        ),
        Commands::Update { skill, all, yes } => {
            return cmd_update(&store, skill.as_deref(), all, yes, cli.json);
        }
        Commands::Delete { skill, yes } => cmd_delete(&store, &skill, yes, cli.json),
        Commands::Push {
            skill,
            message,
            yes,
        } => cmd_push(&store, &skill, message.as_deref(), yes, cli.json),
        Commands::Publish {
            skill,
            repo_name,
            owner,
            public,
            message,
            yes,
        } => cmd_publish_repoify(
            &store,
            &skill,
            repo_name.as_deref(),
            owner.as_deref(),
            !public,
            message.as_deref(),
            yes,
            cli.json,
        ),
    }?;
    Ok(ExitCode::SUCCESS)
}

fn cmd_registry(store: &SkillStore, action: RegistryAction, json: bool) -> Result<()> {
    let inventory = match action {
        RegistryAction::List => registry::list(store)?,
        RegistryAction::Scan { root } => registry::scan(&root)?,
        RegistryAction::Register { path } => {
            let registration = registry::register(store, &path)?;
            if json {
                return print_json(&registration);
            }
            let status = if registration.added {
                "Registered"
            } else {
                "Already registered"
            };
            println!("{status} locally: {}", registration.instance.path.display());
            return Ok(());
        }
    };
    if json {
        return print_json(&inventory);
    }
    println!(
        "{} Skill instances ({} skipped, truncated: {})",
        inventory.instances.len(),
        inventory.skipped,
        inventory.truncated
    );
    for item in inventory.instances {
        println!(
            "{} [{}; {}] {}",
            item.name,
            item.state,
            item.evidence,
            item.path.display()
        );
        if let Some(source) = item.group_key.or(item.package) {
            println!("  {source}");
        }
        for target in item.targets {
            println!(
                "  {} ({}) {}: {}",
                target.tool, target.scope, target.state, target.path
            );
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Output models
// ---------------------------------------------------------------------------

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CliManagedSkill {
    id: String,
    name: String,
    description: Option<String>,
    source_type: String,
    source_ref: Option<String>,
    source_subpath: Option<String>,
    source_revision: Option<String>,
    content_hash: Option<String>,
    syncable: bool,
    central_path: String,
    status: String,
    created_at: i64,
    updated_at: i64,
    last_sync_at: Option<i64>,
    author: CliSkillAuthor,
    origin: Option<CliSkillOrigin>,
    tags: Vec<String>,
    targets: Vec<CliSkillTarget>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CliSkillAuthor {
    kind: String,
    name: Option<String>,
    provider: Option<String>,
    repository: Option<String>,
    read_only: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CliSkillOrigin {
    kind: String,
    role: String,
    provider: Option<String>,
    remote_url: Option<String>,
    owner: Option<String>,
    repo: Option<String>,
    branch: Option<String>,
    subpath: Option<String>,
    update_strategy: String,
    publish_strategy: String,
    manual_override: bool,
    reason: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CliSkillTarget {
    tool: String,
    scope: String,
    project_path: Option<String>,
    target_path: String,
    mode: String,
    status: String,
    last_error: Option<String>,
    synced_at: Option<i64>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CliToolStatus {
    id: String,
    display_name: String,
    installed: bool,
    skills_dir: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CliInstallResult {
    success: bool,
    skill_id: String,
    name: String,
    central_path: String,
    source_type: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CliUpdateResult {
    success: bool,
    skill_id: String,
    name: String,
    previous_revision: Option<String>,
    new_revision: Option<String>,
    updated_targets: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    message: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CliLinkLocalResult {
    success: bool,
    skill_id: String,
    name: String,
    central_path: String,
    source_path: String,
    backup_path: Option<String>,
    created: bool,
    linked: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CliDeleteResult {
    success: bool,
    skill_id: String,
    name: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CliSyncResult {
    success: bool,
    skill_id: String,
    tool: String,
    scope: String,
    project_path: Option<String>,
    target_path: String,
    mode: String,
}

// ---------------------------------------------------------------------------
// Commands
// ---------------------------------------------------------------------------

fn cmd_list(store: &SkillStore, filter: &str, json: bool) -> Result<()> {
    let config = load_app_config(store)?;
    let records = store
        .list_skills()
        .context("failed to list managed skills")?;
    let mut skills = Vec::with_capacity(records.len());
    for mut rec in records {
        if rec.source_type == "package" {
            rec.source_ref = rec.source_ref.as_deref().and_then(registry::safe_package);
        }
        let syncable = rec.source_type == "git" || rec.source_type == "package";
        // Apply the `--filter` argument.
        match filter {
            "syncable" if !syncable => continue,
            "local" if syncable => continue,
            _ => {}
        }
        let origin_record = store.get_skill_origin(&rec.id)?;
        let fallback_origin = origin_record.is_none().then(|| {
            let (owner, repo) = rec
                .source_ref
                .as_deref()
                .map(parse_github_repository)
                .unwrap_or_default();
            let is_current = source_matches_my_git_rules(
                owner.as_deref(),
                repo.as_deref(),
                &config.origin_rules,
            );
            CliSkillOrigin {
                kind: rec.source_type.clone(),
                role: if rec.source_type == "local" {
                    "unknown"
                } else if is_current {
                    "mine"
                } else {
                    "repository"
                }
                .to_string(),
                provider: Some(
                    if rec.source_type == "package" {
                        "npm"
                    } else {
                        &rec.source_type
                    }
                    .to_string(),
                ),
                remote_url: rec.source_ref.clone(),
                owner,
                repo,
                branch: None,
                subpath: rec.source_subpath.clone(),
                update_strategy: if rec.source_type == "git" {
                    "git_pull"
                } else if rec.source_type == "package" {
                    "package_manual"
                } else {
                    "local_copy"
                }
                .to_string(),
                publish_strategy: if is_current && rec.source_type == "git" {
                    "git_push"
                } else {
                    "none"
                }
                .to_string(),
                manual_override: false,
                reason: Some("derived from Skill source metadata for CLI output".to_string()),
            }
        });
        let mut origin = origin_record
            .as_ref()
            .map(|item| CliSkillOrigin {
                kind: item.origin_kind.clone(),
                role: item.origin_role.clone(),
                provider: item.provider.clone(),
                remote_url: item.remote_url.clone(),
                owner: item.owner.clone(),
                repo: item.repo.clone(),
                branch: item.branch.clone(),
                subpath: item.subpath.clone(),
                update_strategy: item.update_strategy.clone(),
                publish_strategy: item.publish_strategy.clone(),
                manual_override: item.manual_override,
                reason: item.reason.clone(),
            })
            .or(fallback_origin);
        if let Some(origin) = &mut origin {
            if rec.source_type == "package" {
                origin.kind = "package".into();
                origin.remote_url = None;
                origin.update_strategy = "package_manual".into();
                origin.publish_strategy = "none".into();
            } else if rec.source_type == "local"
                && !origin.manual_override
                && origin.remote_url.is_none()
            {
                origin.role = "unknown".into();
                origin.update_strategy = "local_copy".into();
                origin.publish_strategy = "none".into();
            }
        }
        let package_author = if rec.source_type == "package" {
            rec.source_ref.as_deref().and_then(|source| {
                source
                    .trim_start_matches("npm:")
                    .strip_prefix('@')
                    .and_then(|value| value.split('/').next())
                    .filter(|value| !value.is_empty())
                    .map(str::to_string)
            })
        } else {
            None
        };
        let author = CliSkillAuthor {
            kind: if origin.as_ref().is_some_and(|item| item.role == "mine") {
                "current".to_string()
            } else {
                "thirdParty".to_string()
            },
            name: origin
                .as_ref()
                .and_then(|item| item.owner.clone())
                .or(package_author),
            provider: origin.as_ref().and_then(|item| item.provider.clone()),
            repository: origin
                .as_ref()
                .and_then(|item| match (&item.owner, &item.repo) {
                    (Some(owner), Some(repo)) => Some(format!("{owner}/{repo}")),
                    _ => None,
                }),
            read_only: true,
        };
        let tags = store
            .get_skill_tags(&rec.id)?
            .into_iter()
            .map(|tag| tag.name)
            .collect();
        let targets = store
            .list_skill_targets(&rec.id)
            .unwrap_or_default()
            .into_iter()
            .map(|t| CliSkillTarget {
                tool: t.tool,
                scope: t.scope,
                project_path: t.project_path,
                target_path: t.target_path,
                mode: t.mode,
                status: t.status,
                last_error: t.last_error,
                synced_at: t.synced_at,
            })
            .collect();
        skills.push(CliManagedSkill {
            id: rec.id,
            name: rec.name,
            description: rec.description,
            source_type: rec.source_type,
            source_ref: rec.source_ref,
            source_subpath: rec.source_subpath,
            source_revision: rec.source_revision,
            content_hash: rec.content_hash,
            syncable,
            central_path: rec.central_path,
            status: rec.status,
            created_at: rec.created_at,
            updated_at: rec.updated_at,
            last_sync_at: rec.last_sync_at,
            author,
            origin,
            tags,
            targets,
        });
    }

    if json {
        print_json(&skills)?;
    } else if skills.is_empty() {
        println!("No managed skills yet.");
    } else {
        for s in &skills {
            let kind = if s.syncable { "syncable" } else { "local" };
            println!(
                "{}  [{}]  ({})  {}  -> {} target(s)",
                s.name,
                s.source_type,
                kind,
                s.central_path,
                s.targets.len()
            );
            for t in &s.targets {
                println!("    - {} ({})", t.tool, t.status);
            }
        }
        println!("\n{} skill(s) total.", skills.len());
    }
    Ok(())
}

fn parse_github_repository(source: &str) -> (Option<String>, Option<String>) {
    let normalized = source
        .trim()
        .trim_end_matches('/')
        .trim_end_matches(".git")
        .replace("git@github.com:", "https://github.com/");
    let Some((_, tail)) = normalized.split_once("github.com/") else {
        return (None, None);
    };
    let mut parts = tail.split('/');
    (
        parts
            .next()
            .filter(|value| !value.is_empty())
            .map(str::to_string),
        parts
            .next()
            .filter(|value| !value.is_empty())
            .map(str::to_string),
    )
}

fn source_matches_my_git_rules(
    owner: Option<&str>,
    repo: Option<&str>,
    rules: &crate::core::app_config::OriginRules,
) -> bool {
    if owner.is_some_and(|owner| {
        rules
            .my_git_owners
            .iter()
            .any(|mine| mine.eq_ignore_ascii_case(owner))
    }) {
        return true;
    }
    let (Some(owner), Some(repo)) = (owner, repo) else {
        return false;
    };
    let source = format!("{owner}/{repo}");
    rules
        .my_git_repos
        .iter()
        .any(|mine| mine.eq_ignore_ascii_case(&source))
}

fn cmd_status(json: bool) -> Result<()> {
    let adapters = tool_adapters::default_tool_adapters();
    let mut statuses = Vec::with_capacity(adapters.len());
    let mut installed_count = 0usize;
    for adapter in &adapters {
        let installed = tool_adapters::is_tool_installed(adapter).unwrap_or(false);
        let skills_dir = tool_adapters::resolve_default_path(adapter)
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default();
        if installed {
            installed_count += 1;
        }
        statuses.push(CliToolStatus {
            id: adapter.id.as_key().to_string(),
            display_name: adapter.display_name.to_string(),
            installed,
            skills_dir,
        });
    }

    if json {
        print_json(&statuses)?;
    } else {
        println!("Supported tools: {}", statuses.len());
        for s in &statuses {
            let mark = if s.installed { "yes" } else { "no" };
            println!("  [{}] {} ({})", mark, s.display_name, s.id);
        }
        println!("\n{} tool(s) installed.", installed_count);
    }
    Ok(())
}

fn cmd_explore(store: &SkillStore, query: Option<String>, json: bool) -> Result<()> {
    let limit = 100usize;
    let result = explore_sources::get_explore_skills(store, query.as_deref(), limit)
        .context("failed to fetch explore skills")?;

    if json {
        print_json(&result)?;
    } else {
        for e in &result.errors {
            eprintln!("warning: {}", e);
        }
        if result.skills.is_empty() {
            println!("No skills found from enabled sources.");
        } else {
            for s in &result.skills {
                println!(
                    "{}  [{}]  {}  stars={} downloads={}",
                    s.name, s.source_kind, s.source_url, s.stars, s.downloads
                );
            }
            println!(
                "\n{} skill(s) from enabled sources ({} source error(s)).",
                result.skills.len(),
                result.errors.len()
            );
        }
    }
    Ok(())
}

fn cmd_sources_list(store: &SkillStore, json: bool) -> Result<()> {
    let sources: Vec<ExploreSourceConfig> =
        explore_sources::get_explore_sources(store).context("failed to list explore sources")?;

    if json {
        print_json(&sources)?;
    } else if sources.is_empty() {
        println!("No explore sources configured.");
    } else {
        for s in &sources {
            let mark = if s.enabled { "on" } else { "off" };
            println!("  [{}] {}  ({})  {}", mark, s.name, s.kind, s.endpoint);
        }
        println!("\n{} source(s) configured.", sources.len());
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Write commands
// ---------------------------------------------------------------------------

// ===========================================================================
// Config (settings) subcommands
// ===========================================================================

fn load_webdav_cfg(store: &SkillStore) -> Result<WebDavConfig> {
    let cfg = load_app_config(store)?;
    cfg.webdav.ok_or_else(|| {
        anyhow::anyhow!("WebDAV 未配置，请先用 `skilldo config set webdav.url ...` 设置")
    })
}

fn config_key_path(key: &str) -> Vec<&str> {
    key.split('.').collect()
}

fn canonical_config_key(key: &str) -> String {
    key.split('.')
        .map(|part| match part {
            "storage_path" => "storagePath",
            "github_token" => "githubToken",
            "git_cache_cleanup_days" => "gitCacheCleanupDays",
            "git_cache_ttl_secs" => "gitCacheTtlSecs",
            "origin_rules" => "originRules",
            "current_author" => "currentAuthor",
            "tool_dir_overrides" => "toolDirOverrides",
            "custom_scan_dirs" => "customScanDirs",
            "explore_sources" => "exploreSources",
            "my_git_owners" => "myGitOwners",
            "my_git_repos" => "myGitRepos",
            "official_git_repos" => "officialGitRepos",
            "github_login" => "githubLogin",
            "github_url" => "githubUrl",
            "remote_dir" => "remoteDir",
            other => other,
        })
        .collect::<Vec<_>>()
        .join(".")
}

fn config_set_value(cfg: &mut AppConfig, key: &str, value: &str) -> Result<()> {
    let canonical = canonical_config_key(key);
    if matches!(canonical.as_str(), "githubToken" | "webdav.password") {
        anyhow::bail!(
            "凭据不能通过通用配置写入；GitHub 使用 `skilldo github token-set --stdin`，WebDAV 请在应用设置中保存"
        );
    }
    if key.starts_with("webdav.") && cfg.webdav.is_none() {
        cfg.webdav = Some(WebDavConfig::default());
    }
    let mut root = serde_json::to_value(&*cfg)?;
    let canonical_key = canonical_config_key(key);
    let path = config_key_path(&canonical_key);
    let parsed = serde_json::from_str::<serde_json::Value>(value)
        .unwrap_or_else(|_| serde_json::Value::String(value.to_string()));
    let mut cursor = &mut root;
    for part in &path[..path.len().saturating_sub(1)] {
        cursor = cursor
            .as_object_mut()
            .and_then(|map| map.get_mut(*part))
            .ok_or_else(|| anyhow::anyhow!("未知配置键: {key}"))?;
    }
    let leaf = path
        .last()
        .ok_or_else(|| anyhow::anyhow!("配置键不能为空"))?;
    let map = cursor
        .as_object_mut()
        .ok_or_else(|| anyhow::anyhow!("配置键不是对象路径: {key}"))?;
    if !map.contains_key(*leaf) {
        anyhow::bail!("未知配置键: {key}");
    }
    map.insert((*leaf).to_string(), parsed);
    *cfg = serde_json::from_value(root).with_context(|| format!("配置值类型不匹配: {key}"))?;
    cfg.validate()?;
    Ok(())
}

fn cmd_config_get(store: &SkillStore, key: Option<&str>, json: bool) -> Result<()> {
    let cfg = load_app_config(store)?;
    match key {
        None if json => print_json(&cfg.sanitized_for_export())?,
        None => println!("{}", export_config_json(&cfg)),
        Some(k) => {
            let mut value = serde_json::to_value(cfg.sanitized_for_export())?;
            let canonical_key = canonical_config_key(k);
            for part in config_key_path(&canonical_key) {
                value = value
                    .get(part)
                    .cloned()
                    .ok_or_else(|| anyhow::anyhow!("未知配置键: {k}"))?;
            }
            if json {
                print_json(&serde_json::json!({"key": k, "value": value}))?;
            } else {
                match value {
                    serde_json::Value::String(text) => println!("{text}"),
                    other => println!("{}", serde_json::to_string_pretty(&other)?),
                }
            }
        }
    }
    Ok(())
}

fn cmd_config_set(
    store: &SkillStore,
    key: &str,
    value: Option<&str>,
    stdin: bool,
    json: bool,
) -> Result<()> {
    if stdin && value.is_some() {
        anyhow::bail!("不能同时提供 value 和 --stdin");
    }
    let mut stdin_value = String::new();
    let value = if stdin {
        std::io::stdin().read_to_string(&mut stdin_value)?;
        stdin_value.trim_end_matches(['\r', '\n'])
    } else {
        value.ok_or_else(|| anyhow::anyhow!("缺少配置值；也可以使用 --stdin"))?
    };
    let mut cfg = load_app_config(store)?;
    config_set_value(&mut cfg, key, value)?;
    save_app_config_impl(store, &cfg)?;
    let canonical_key = canonical_config_key(key);
    let sensitive = matches!(canonical_key.as_str(), "githubToken" | "webdav.password");
    if json {
        print_json(&serde_json::json!({"ok": true, "key": key, "sensitive": sensitive}))?;
    } else if sensitive {
        println!("已更新配置: {key} = [已隐藏]");
    } else {
        println!("已更新配置: {key} = {value}");
    }
    Ok(())
}

fn cmd_config_export(store: &SkillStore, path: Option<&str>, json_output: bool) -> Result<()> {
    let cfg = load_app_config(store)?;
    let json = export_config_json(&cfg);
    match path {
        Some(p) => {
            std::fs::write(p, &json).with_context(|| format!("写入文件失败: {p}"))?;
            if json_output {
                print_json(&serde_json::json!({"ok": true, "path": p}))?;
            } else {
                println!("配置已导出到 {p}");
            }
        }
        None => println!("{json}"),
    }
    Ok(())
}

fn cmd_config_import(store: &SkillStore, path: &str, json: bool) -> Result<()> {
    let raw = std::fs::read_to_string(path).with_context(|| format!("读取文件失败: {path}"))?;
    let mut cfg = parse_config_json(&raw)?;
    let current = load_app_config(store)?;
    cfg.retain_device_local_credentials(&current);
    save_app_config_impl(store, &cfg)?;
    if json {
        print_json(&serde_json::json!({"ok": true, "path": path}))?;
    } else {
        println!("配置已从 {path} 导入");
    }
    Ok(())
}

#[derive(Debug, Deserialize, Serialize, Default)]
struct DetectedAuthor {
    name: String,
    email: String,
    github_login: String,
    github_url: String,
    source: String,
    gh_authenticated: bool,
}

fn command_text(program: &str, args: &[&str]) -> Option<String> {
    let output = Command::new(program).args(args).output().ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

fn detect_local_author() -> DetectedAuthor {
    if let Some(raw) = command_text("gh", &["api", "user"]) {
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(&raw) {
            let login = value
                .get("login")
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            if !login.is_empty() {
                return DetectedAuthor {
                    name: value
                        .get("name")
                        .and_then(|v| v.as_str())
                        .unwrap_or(login)
                        .to_string(),
                    email: value
                        .get("email")
                        .and_then(|v| v.as_str())
                        .unwrap_or_default()
                        .to_string(),
                    github_login: login.to_string(),
                    github_url: value
                        .get("html_url")
                        .and_then(|v| v.as_str())
                        .unwrap_or_default()
                        .to_string(),
                    source: "gh".to_string(),
                    gh_authenticated: true,
                };
            }
        }
    }
    DetectedAuthor {
        name: command_text("git", &["config", "--global", "user.name"]).unwrap_or_default(),
        email: command_text("git", &["config", "--global", "user.email"]).unwrap_or_default(),
        source: "git".to_string(),
        ..DetectedAuthor::default()
    }
}

fn cmd_author_status(store: &SkillStore, json: bool) -> Result<()> {
    let configured = load_app_config(store)?.current_author;
    let detected = detect_local_author();
    let output = serde_json::json!({"configured": configured, "detected": detected});
    if json {
        print_json(&output)?;
    } else {
        println!(
            "当前作者: {}",
            if configured.name.is_empty() {
                "(未设置)"
            } else {
                &configured.name
            }
        );
        println!(
            "GitHub: {}",
            if detected.github_login.is_empty() {
                "(未检测到登录)"
            } else {
                &detected.github_login
            }
        );
    }
    Ok(())
}

fn cmd_author_detect(store: &SkillStore, apply: bool, json: bool) -> Result<()> {
    let detected = detect_local_author();
    if detected.name.is_empty() && detected.github_login.is_empty() && detected.email.is_empty() {
        anyhow::bail!("未检测到 gh 登录或全局 git 作者信息");
    }
    if apply {
        let mut cfg = load_app_config(store)?;
        cfg.current_author = CurrentAuthorConfig {
            name: detected.name.clone(),
            email: detected.email.clone(),
            github_login: detected.github_login.clone(),
            github_url: detected.github_url.clone(),
            source: detected.source.clone(),
        };
        if !detected.github_login.is_empty() {
            cfg.origin_rules
                .my_git_owners
                .push(detected.github_login.clone());
        }
        save_app_config_impl(store, &cfg)?;
        if !detected.github_login.is_empty() {
            for skill in store.list_skills()? {
                let Some(mut origin) = store.get_skill_origin(&skill.id)? else {
                    continue;
                };
                if origin.manual_override
                    || origin.origin_kind == "official"
                    || origin.origin_role == "official"
                {
                    continue;
                }
                if origin.origin_kind == "git" {
                    let is_current = origin
                        .owner
                        .as_deref()
                        .is_some_and(|owner| owner.eq_ignore_ascii_case(&detected.github_login));
                    origin.origin_role = if is_current { "mine" } else { "repository" }.to_string();
                    origin.publish_strategy =
                        if is_current { "git_push" } else { "none" }.to_string();
                    origin.reason = Some(
                        if is_current {
                            "repository owner matches detected current GitHub author"
                        } else {
                            "repository owner differs from detected current GitHub author"
                        }
                        .to_string(),
                    );
                    store.upsert_skill_origin(&origin)?;
                }
            }
        }
    }
    let output = serde_json::json!({"ok": true, "applied": apply, "author": detected});
    if json {
        print_json(&output)?;
    } else {
        println!("{}", serde_json::to_string_pretty(&output)?);
    }
    Ok(())
}

fn cmd_author_set(
    store: &SkillStore,
    name: Option<String>,
    email: Option<String>,
    github_login: Option<String>,
    json: bool,
) -> Result<()> {
    let mut cfg = load_app_config(store)?;
    if let Some(value) = name {
        cfg.current_author.name = value;
    }
    if let Some(value) = email {
        cfg.current_author.email = value;
    }
    if let Some(value) = github_login {
        cfg.current_author.github_login = value.clone();
        cfg.current_author.github_url = if value.is_empty() {
            String::new()
        } else {
            format!("https://github.com/{value}")
        };
        cfg.origin_rules.my_git_owners.push(value);
    }
    cfg.current_author.source = "manual".to_string();
    save_app_config_impl(store, &cfg)?;
    if json {
        print_json(&serde_json::json!({"ok": true, "author": cfg.current_author}))?;
    } else {
        println!("当前环境作者已更新");
    }
    Ok(())
}

fn cmd_project_skills(store: &SkillStore, project_path: Option<&str>, json: bool) -> Result<()> {
    let root = match project_path {
        Some(value) => PathBuf::from(value),
        None => std::env::current_dir()?,
    };
    let inventory = inspect_project(&root)?;
    remember_project_path(store, PathBuf::from(&inventory.project_path).as_path())?;
    if json {
        print_json(&inventory)?;
    } else {
        if let Some(repository) = &inventory.repository {
            println!(
                "Repository: {}  branch={}  revision={}{}",
                repository.remote_url.as_deref().unwrap_or("(no origin)"),
                repository.branch.as_deref().unwrap_or("(detached)"),
                repository.revision.as_deref().unwrap_or("(unborn)"),
                if repository.dirty { "  dirty" } else { "" }
            );
        } else {
            println!("Repository: (not a Git worktree)");
        }
        for entry in &inventory.skills {
            println!(
                "{}  {}  repo={}{}  [{}]",
                entry.name,
                entry.path,
                entry
                    .repository_subpath
                    .as_deref()
                    .unwrap_or("(unversioned)"),
                if entry.tracked { "" } else { "  untracked" },
                entry.tools.join(",")
            );
        }
        println!("\n{} project Skill(s).", inventory.skills.len());
    }
    Ok(())
}

// ===========================================================================
// Github token subcommands
// ===========================================================================

fn cmd_github_token_set(store: &SkillStore, token: &str, json: bool) -> Result<()> {
    let token = token.trim();
    if token.is_empty() {
        anyhow::bail!("GitHub token 不能为空");
    }
    let provider = BwVaultCredentialProvider::default();
    provider
        .set_secret(GITHUB_TOKEN_ALIAS, token, None)
        .map_err(|_| anyhow::anyhow!("BWVault 凭据写入失败"))?;
    if provider
        .get_secret(GITHUB_TOKEN_ALIAS)
        .map_err(|_| anyhow::anyhow!("BWVault 凭据写入后无法核验"))?
        != token
    {
        anyhow::bail!("BWVault 凭据写入核验不匹配");
    }
    store.scrub_legacy_auth_settings(None)?;
    if json {
        print_json(&serde_json::json!({"ok": true, "configured": true}))?;
    } else {
        println!("GitHub token 已保存");
    }
    Ok(())
}

fn cmd_github_token_get(_store: &SkillStore, json: bool) -> Result<()> {
    let configured = BwVaultCredentialProvider::default()
        .alias_exists(GITHUB_TOKEN_ALIAS)
        .map_err(|_| anyhow::anyhow!("无法检查 BWVault 中的 GitHub 凭据"))?;
    if json {
        print_json(&serde_json::json!({"configured": configured}))?;
    } else if !configured {
        println!("(未配置 GitHub token)");
    } else {
        println!("GitHub token 已配置");
    }
    Ok(())
}

fn cmd_github_token_validate(_store: &SkillStore, token: Option<&str>, json: bool) -> Result<()> {
    let token = match token {
        Some(t) => t.to_string(),
        None => {
            let provider = BwVaultCredentialProvider::default();
            if !provider
                .alias_exists(GITHUB_TOKEN_ALIAS)
                .map_err(|_| anyhow::anyhow!("无法检查 BWVault 中的 GitHub 凭据"))?
            {
                anyhow::bail!("GitHub token 未配置");
            }
            provider
                .get_secret(GITHUB_TOKEN_ALIAS)
                .map_err(|_| anyhow::anyhow!("BWVault 中已配置的 GitHub 凭据无法读取"))?
        }
    };
    let status = compute_github_token_status(token);
    if json {
        print_json(&status)?;
    } else if status.valid {
        println!("token 有效");
        if let Some(login) = &status.login {
            println!("  登录用户: {login}");
        }
        if !status.scopes.is_empty() {
            println!("  权限范围: {}", status.scopes.join(", "));
        }
    } else {
        println!("token 无效: {}", status.error.unwrap_or_default());
    }
    Ok(())
}

// ===========================================================================
// Explore sources management subcommands
// ===========================================================================

fn cmd_sources_add(
    store: &SkillStore,
    name: &str,
    kind: &str,
    endpoint: &str,
    enabled: bool,
    json: bool,
) -> Result<()> {
    let mut sources = explore_sources::get_explore_sources(store)?;
    let id = format!(
        "cli-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
    );
    sources.push(ExploreSourceConfig {
        id,
        name: name.to_string(),
        kind: kind.to_string(),
        endpoint: endpoint.to_string(),
        enabled,
        builtin: false,
    });
    explore_sources::save_explore_sources(store, &sources)?;
    if json {
        print_json(&sources)?;
    } else {
        println!("已添加源: {name} ({kind})");
    }
    Ok(())
}

fn cmd_sources_edit(
    store: &SkillStore,
    id: &str,
    name: Option<String>,
    kind: Option<String>,
    endpoint: Option<String>,
    enabled: Option<bool>,
    json: bool,
) -> Result<()> {
    let mut sources = explore_sources::get_explore_sources(store)?;
    let src = sources
        .iter_mut()
        .find(|s| s.id == id)
        .ok_or_else(|| anyhow::anyhow!("未找到源: {id}"))?;
    if let Some(v) = name {
        src.name = v;
    }
    if let Some(v) = kind {
        src.kind = v;
    }
    if let Some(v) = endpoint {
        src.endpoint = v;
    }
    if let Some(v) = enabled {
        src.enabled = v;
    }
    explore_sources::save_explore_sources(store, &sources)?;
    if json {
        print_json(&sources)?;
    } else {
        println!("已更新源: {id}");
    }
    Ok(())
}

fn cmd_sources_remove(store: &SkillStore, id: &str, json: bool) -> Result<()> {
    let mut sources = explore_sources::get_explore_sources(store)?;
    let before = sources.len();
    sources.retain(|s| s.id != id);
    if sources.len() == before {
        anyhow::bail!("未找到源: {id}");
    }
    explore_sources::save_explore_sources(store, &sources)?;
    if json {
        print_json(&sources)?;
    } else {
        println!("已删除源: {id}");
    }
    Ok(())
}

fn cmd_sources_toggle(store: &SkillStore, id: &str, enabled: bool, json: bool) -> Result<()> {
    let mut sources = explore_sources::get_explore_sources(store)?;
    let src = sources
        .iter_mut()
        .find(|s| s.id == id)
        .ok_or_else(|| anyhow::anyhow!("未找到源: {id}"))?;
    src.enabled = enabled;
    explore_sources::save_explore_sources(store, &sources)?;
    if json {
        print_json(&sources)?;
    } else {
        println!("源 {} 已{}", id, if enabled { "启用" } else { "禁用" });
    }
    Ok(())
}

// ===========================================================================
// Backup / restore subcommands
// ===========================================================================

fn cmd_backup_file(store: &SkillStore, path: Option<&str>, json_output: bool) -> Result<()> {
    let backup = export_full_backup(store)?;
    match path {
        Some(p) => {
            std::fs::write(p, &backup).with_context(|| format!("写入文件失败: {p}"))?;
            if json_output {
                print_json(&serde_json::json!({"ok": true, "target": "file", "path": p}))?;
            } else {
                println!("已备份到 {p}");
            }
        }
        None => println!("{backup}"),
    }
    Ok(())
}

fn cmd_backup_webdav(store: &SkillStore, json: bool) -> Result<()> {
    let wd = load_webdav_cfg(store)?;
    let body = export_full_backup(store)?;
    let remote = upload_backup(&wd, &body)?;
    if json {
        print_json(&serde_json::json!({"ok": true, "target": "webdav", "remotePath": remote}))?;
    } else {
        println!("已备份到 WebDAV: {remote}");
    }
    Ok(())
}

fn cmd_restore_file(store: &SkillStore, path: &str, json: bool) -> Result<ExitCode> {
    let raw = std::fs::read_to_string(path).with_context(|| format!("读取文件失败: {path}"))?;
    finish_restore(&restore_full_backup(store, &raw)?, json)
}

fn cmd_restore_webdav(store: &SkillStore, json: bool) -> Result<ExitCode> {
    let wd = load_webdav_cfg(store)?;
    let raw = download_backup(&wd)?;
    finish_restore(&restore_full_backup(store, &raw)?, json)
}

fn finish_restore(report: &RestoreReport, json: bool) -> Result<ExitCode> {
    if json {
        print_json(report)?;
    } else {
        print_restore_report(report);
    }
    Ok(if report.failed.is_empty() {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(2)
    })
}

fn print_restore_report(report: &RestoreReport) {
    println!("恢复完成: {}", report.summary());
    for name in &report.installed {
        println!("  + 已安装: {name}");
    }
    for (name, reason) in &report.skipped {
        println!("  - 跳过: {name} ({reason})");
    }
    for (name, err) in &report.failed {
        println!("  ! 失败: {name} ({err})");
    }
}

fn print_profile_report(report: &ProfileSyncReport) {
    println!("Profile: {}", report.profile_id);
    println!("Device: {}", report.device_id);
    println!(
        "remote={} changed={} uploaded={} conflicts={} failures={}",
        report.remote_found,
        report.changed,
        report.uploaded,
        report.conflicts.len(),
        report.failures.len()
    );
    for conflict in &report.conflicts {
        println!("  ! conflict {}: {}", conflict.path, conflict.reason);
    }
    for name in &report.installed {
        println!("  + installed: {name}");
    }
    for name in &report.updated {
        println!("  ↑ updated: {name}");
    }
    for name in &report.deleted {
        println!("  - deleted: {name}");
    }
    for name in &report.pending_deletions {
        println!("  ? pending deletion: {name} (rerun with --yes)");
    }
    for name in &report.skipped_local {
        println!("  · local-only: {name}");
    }
    for (name, error) in &report.failures {
        println!("  ! {name}: {error}");
    }
}

fn device_exit_code(report: &DevicePipelineReport) -> ExitCode {
    if report.mode == "status" {
        return ExitCode::SUCCESS;
    }
    if report.state == "conflict" {
        ExitCode::from(3)
    } else if report.state == "partial" || !report.failures.is_empty() {
        ExitCode::from(2)
    } else {
        ExitCode::SUCCESS
    }
}

fn print_device_report(report: &DevicePipelineReport, json: bool) -> Result<()> {
    if json {
        return print_json(report);
    }
    println!("Device {}: {}", report.mode, report.state);
    for item in &report.stages {
        println!("  [{}] {}: {}", item.status, item.id, item.message);
    }
    println!(
        "pushable={} dirty={} {}={} local-only={} pushed={} failures={}",
        report.pushable_repositories,
        report.dirty_repositories,
        if report.mode == "status" {
            "non-local"
        } else {
            "pullable"
        },
        report.pullable_skills,
        report.local_only_skills.len(),
        report.pushed.len(),
        report.failures.len()
    );
    if let Some(diagnostics) = &report.diagnostics {
        println!(
            "  WebDAV Profile: {}",
            match diagnostics.webdav {
                "checked" => "checked",
                "not_configured" => "not configured",
                "not_checked" => "not checked",
                _ => "could not check",
            }
        );
        if diagnostics.remote_versions_unverified > 0 {
            println!(
                "  Remote versions not verified: {} skill(s)",
                diagnostics.remote_versions_unverified
            );
        }
        for issue in &diagnostics.issues {
            let label = match issue.code {
                "source_missing" => "Source directory missing",
                "source_unknown" => "Source directory not recorded",
                "central_missing" => "Central content missing",
                "agent_link_broken" => "Agent link broken",
                "agent_copy_missing" => "Agent copy missing",
                _ => "Path could not be inspected",
            };
            match &issue.tool {
                Some(tool) => println!("  ! {} ({tool}): {label}", issue.skill_name),
                None => println!("  ! {}: {label}", issue.skill_name),
            }
        }
    }
    for (name, error) in &report.failures {
        println!("  ! {name}: {error}");
    }
    Ok(())
}

fn print_profile_steps(steps: &[ProfileStep]) {
    for step in steps {
        println!(
            "  {:?} {} {}: {:?}",
            step.kind, step.name, step.tool, step.status
        );
    }
}

fn cmd_profile_preview(
    store: &SkillStore,
    strategy: ConflictStrategy,
    yes: bool,
    json: bool,
) -> Result<()> {
    let plan = preview_profile(store, yes, strategy)?;
    if json {
        return print_json(&plan);
    }
    println!(
        "Profile preview: strategy={} deletions={} upload={}",
        plan.strategy, plan.apply_deletions, plan.will_upload
    );
    for field in &plan.config_changes {
        println!("  config: {field}");
    }
    for (label, items) in [
        ("install (verify Git lock at apply)", &plan.installs),
        ("metadata", &plan.metadata_changes),
        ("add target", &plan.target_adds),
        ("refresh target", &plan.target_refreshes),
        ("remove target", &plan.target_removals),
        ("delete", &plan.deletions),
        ("pending deletion", &plan.pending_deletions),
        ("blocked", &plan.blockers),
    ] {
        for item in items {
            println!("  {label}: {item}");
        }
    }
    println!("Token: {}", plan.token);
    Ok(())
}

fn cmd_profile_status(store: &SkillStore, json: bool) -> Result<()> {
    let report = synchronize_profile(store, true, false, false, ConflictStrategy::Abort)?;
    if json {
        print_json(&report)
    } else {
        print_profile_report(&report);
        Ok(())
    }
}

fn cmd_profile_check(store: &SkillStore, json: bool) -> Result<()> {
    let found = check_profile_connection(store)?;
    if json {
        print_json(
            &serde_json::json!({"ok": true, "target": "webdav-profile", "remoteFound": found, "readOnly": true}),
        )?;
    } else if found {
        println!("WebDAV Profile 可读取；远端 Profile 已存在（只读检查）。");
    } else {
        println!("WebDAV 可访问；远端 Profile 尚不存在（只读检查）。");
    }
    Ok(())
}

fn finish_profile_change(report: &ProfileSyncReport, json: bool) -> Result<ExitCode> {
    if json {
        print_json(report)?;
    } else {
        print_profile_report(report);
    }
    if !report.conflicts_resolved && !report.conflicts.is_empty() {
        return Ok(ExitCode::from(3));
    }
    if !report.failures.is_empty() {
        return Ok(ExitCode::from(2));
    }
    Ok(ExitCode::SUCCESS)
}

fn cmd_profile_sync(
    store: &SkillStore,
    apply_deletions: bool,
    update_skills: bool,
    json: bool,
) -> Result<ExitCode> {
    let report = synchronize_profile(
        store,
        false,
        apply_deletions,
        update_skills,
        ConflictStrategy::Abort,
    )?;
    finish_profile_change(&report, json)
}

fn cmd_profile_export(store: &SkillStore, path: &str, json: bool) -> Result<()> {
    let (profile, exported, excluded) = export_profile_with_report(store)?;
    std::fs::write(path, profile).with_context(|| format!("写入 Profile 失败: {path}"))?;
    if json {
        print_json(&serde_json::json!({
            "ok": true,
            "path": path,
            "exportedSkills": exported,
            "excludedLocalSkills": excluded,
        }))
    } else {
        println!("Profile 已导出到 {path}");
        if excluded > 0 {
            println!("已导出 {exported} 个 Skill；{excluded} 个仅保留在本机（包括本机来源、含凭证或自定义命令的来源）。");
        }
        Ok(())
    }
}

fn cmd_profile_import(
    store: &SkillStore,
    path: &str,
    strategy: &str,
    apply_deletions: bool,
    json: bool,
) -> Result<ExitCode> {
    let raw =
        std::fs::read_to_string(path).with_context(|| format!("读取 Profile 失败: {path}"))?;
    let report = import_profile_json(
        store,
        &raw,
        ConflictStrategy::parse(strategy)?,
        apply_deletions,
    )?;
    finish_profile_change(&report, json)
}

fn cmd_profile_resolve(
    store: &SkillStore,
    strategy: &str,
    apply_deletions: bool,
    json: bool,
) -> Result<ExitCode> {
    let report = synchronize_profile(
        store,
        false,
        apply_deletions,
        false,
        ConflictStrategy::parse(strategy)?,
    )?;
    finish_profile_change(&report, json)
}

fn cmd_repair_sources(store: &SkillStore, apply: bool, json: bool) -> Result<()> {
    let report = repair_skill_sources(store, apply)?;
    if json {
        print_json(&report)
    } else {
        println!(
            "scanned={} repairable={} applied={} unresolved={} already-portable={}",
            report.scanned,
            report.repairable,
            report.applied,
            report.unresolved,
            report.already_portable
        );
        for item in &report.items {
            println!("  {} {}: {}", item.status, item.name, item.reason);
        }
        Ok(())
    }
}

fn cmd_repair_source(
    store: &SkillStore,
    skill: &str,
    url: &str,
    subpath: Option<&str>,
    apply: bool,
    json: bool,
) -> Result<()> {
    let report = repair_skill_source(store, skill, url, subpath, apply)?;
    if json {
        print_json(&report)
    } else {
        println!(
            "scanned={} repairable={} applied={} already-portable={}",
            report.scanned, report.repairable, report.applied, report.already_portable
        );
        Ok(())
    }
}

fn cmd_repair_origin(
    store: &SkillStore,
    skill: &str,
    url: &str,
    subpath: Option<&str>,
    apply: bool,
    json: bool,
) -> Result<()> {
    let report = migrate_git_origin_override(store, skill, url, subpath, apply)?;
    if json {
        print_json(&report)
    } else {
        println!(
            "{} Git 来源迁移：{} ({})，验证 revision {}，保留 {} 个目标。",
            if report.applied {
                "已完成"
            } else {
                "预览"
            },
            report.name,
            report.skill_id,
            report.verified_revision,
            report.target_count
        );
        println!(
            "{} / {} / manualOverride={} → {} / {} / manualOverride={}",
            report.previous_origin_kind,
            report.previous_update_strategy,
            report.previous_manual_override,
            report.next_origin_kind,
            report.next_update_strategy,
            report.next_manual_override
        );
        if !report.applied {
            println!("复核预览后添加 --apply 执行迁移。迁移前请先创建 SkillDo 完整备份。");
        }
        Ok(())
    }
}

/// Resolve a skill name or ID to a skill ID. If the input looks like a UUID,
/// try it directly; otherwise search by name.
fn resolve_skill_id(store: &SkillStore, name_or_id: &str) -> Result<String> {
    // Try exact ID match first.
    if let Some(record) = store.get_skill_by_id(name_or_id)? {
        return Ok(record.id);
    }
    // Try name match (case-insensitive).
    let all = store.list_skills()?;
    let lower = name_or_id.to_lowercase();
    let matches: Vec<_> = all
        .iter()
        .filter(|s| s.name.to_lowercase() == lower)
        .collect();
    match matches.len() {
        0 => anyhow::bail!("skill not found: {}", name_or_id),
        1 => Ok(matches[0].id.clone()),
        _ => {
            let ids: Vec<_> = matches
                .iter()
                .map(|s| format!("  {} ({})", s.id, s.name))
                .collect();
            anyhow::bail!(
                "ambiguous name '{}' matches {} skills:\n{}",
                name_or_id,
                matches.len(),
                ids.join("\n")
            );
        }
    }
}

fn cmd_install(
    store: &SkillStore,
    url: &str,
    name: Option<String>,
    yes: bool,
    json: bool,
) -> Result<()> {
    // Determine if this is a local path or a git URL.
    let is_local = !url.starts_with("http://")
        && !url.starts_with("https://")
        && !url.starts_with("git@")
        && !url.ends_with(".git");

    if is_local {
        let path = std::path::PathBuf::from(url);
        if !path.exists() {
            anyhow::bail!("local path not found: {:?}", path);
        }
        if !yes {
            eprintln!("About to install skill from local path: {}", path.display());
            eprint!("Continue? [y/N] ");
            let mut input = String::new();
            std::io::stdin().read_line(&mut input)?;
            if !input.trim().eq_ignore_ascii_case("y") {
                anyhow::bail!("cancelled by user");
            }
        }
        let result = installer::install_local_skill_cli(store, &path, name)?;
        let source_type = store
            .get_skill_by_id(&result.skill_id)?
            .map(|skill| skill.source_type)
            .unwrap_or_else(|| "local".to_string());
        let out = CliInstallResult {
            success: true,
            skill_id: result.skill_id,
            name: result.name,
            central_path: result.central_path.to_string_lossy().to_string(),
            source_type,
        };
        if json {
            print_json(&out)?;
        } else {
            println!("Installed skill '{}' from local path.", out.name);
            println!("  ID: {}", out.skill_id);
            println!("  Path: {}", out.central_path);
        }
    } else {
        if !yes {
            eprintln!("About to install skill from: {}", url);
            eprint!("Continue? [y/N] ");
            let mut input = String::new();
            std::io::stdin().read_line(&mut input)?;
            if !input.trim().eq_ignore_ascii_case("y") {
                anyhow::bail!("cancelled by user");
            }
        }
        let result = installer::install_git_skill_cli(store, url, name)?;
        let out = CliInstallResult {
            success: true,
            skill_id: result.skill_id,
            name: result.name,
            central_path: result.central_path.to_string_lossy().to_string(),
            source_type: "git".to_string(),
        };
        if json {
            print_json(&out)?;
        } else {
            println!("Installed skill '{}' from git.", out.name);
            println!("  ID: {}", out.skill_id);
            println!("  Path: {}", out.central_path);
        }
    }
    Ok(())
}

fn cmd_link_local(
    store: &SkillStore,
    skill: Option<&str>,
    source_path: &std::path::Path,
    yes: bool,
    json: bool,
) -> Result<()> {
    if !source_path.is_dir() {
        anyhow::bail!("development directory not found: {:?}", source_path);
    }
    if !yes {
        eprintln!(
            "About to link {} to the live development directory {}.",
            skill.unwrap_or("a new skill"),
            source_path.display()
        );
        eprintln!(
            "The central entry becomes a link; edits there will reach every synced agent immediately."
        );
        eprint!("Continue? [y/N] ");
        let mut input = String::new();
        std::io::stdin().read_line(&mut input)?;
        if !input.trim().eq_ignore_ascii_case("y") {
            anyhow::bail!("cancelled by user");
        }
    }

    let result = installer::link_local_skill_cli(store, source_path, skill.map(str::to_string))?;
    let out = CliLinkLocalResult {
        success: true,
        skill_id: result.skill_id,
        name: result.name.clone(),
        central_path: result.central_path.to_string_lossy().to_string(),
        source_path: result.source_path.to_string_lossy().to_string(),
        backup_path: result
            .backup_path
            .as_ref()
            .map(|path| path.to_string_lossy().to_string()),
        created: result.created,
        linked: result.linked,
    };

    if json {
        print_json(&out)?;
    } else {
        let action = if out.created {
            "Registered"
        } else if out.linked {
            "Linked"
        } else {
            "Already linked"
        };
        println!(
            "{} skill '{}' to live source {}.",
            action, out.name, out.source_path
        );
        println!("  Central: {}", out.central_path);
        if let Some(backup) = &out.backup_path {
            println!("  Previous central copy preserved at: {}", backup);
        }
        println!("  Edits in the source directory are visible in every synced agent immediately.");
        if out.created {
            println!("  Next: skilldo sync --skill {} --tool <tool>", out.name);
        }
    }
    Ok(())
}

fn cmd_track_local(
    store: &SkillStore,
    skill_name: &str,
    source_path: &std::path::Path,
    yes: bool,
    json: bool,
) -> Result<()> {
    let skill_id = resolve_skill_id(store, skill_name)?;
    let record = store
        .get_skill_by_id(&skill_id)?
        .ok_or_else(|| anyhow::anyhow!("skill not found"))?;
    let source_path = source_path
        .canonicalize()
        .with_context(|| format!("local source not found: {:?}", source_path))?;
    if !source_path.is_dir() {
        anyhow::bail!("local source must be a directory: {:?}", source_path);
    }
    let skill_md = source_path.join("SKILL.md");
    if skill_md.is_symlink() || !skill_md.is_file() {
        anyhow::bail!("local source must contain a regular SKILL.md");
    }
    let central_path = std::path::PathBuf::from(&record.central_path)
        .canonicalize()
        .context("central skill path not found")?;
    if source_path == central_path
        || source_path.starts_with(&central_path)
        || central_path.starts_with(&source_path)
    {
        anyhow::bail!("local source cannot overlap the SkillDo central copy");
    }
    let allowed_entries = [
        "SKILL.md",
        "README.md",
        "LICENSE",
        "LICENSE.txt",
        "scripts",
        "references",
        "reference",
        "entries",
        "assets",
        "examples",
        "bin",
        "manifest.json",
        "agents",
        "dashboard_template.html",
    ];
    for entry in std::fs::read_dir(&source_path)? {
        let entry = entry?;
        let name = entry.file_name();
        if !allowed_entries.iter().any(|allowed| name == *allowed) {
            anyhow::bail!(
                "local source contains non-Skill project content at {:?}; track a Skill-only directory",
                name
            );
        }
    }
    // A directory can look like a Skill at its top level while hiding links
    // under scripts/, references/, etc. Later copies must not be able to read
    // or materialize content outside the validated source tree.
    for entry in walkdir::WalkDir::new(&source_path).follow_links(false) {
        let entry = entry.context("inspect local Skill source")?;
        if entry.file_type().is_symlink() {
            anyhow::bail!(
                "local source contains a symbolic link at {:?}; track a Skill-only directory without symlinks",
                entry
                    .path()
                    .strip_prefix(&source_path)
                    .unwrap_or(entry.path())
            );
        }
    }
    let metadata = std::fs::read_to_string(&skill_md)?;
    let has_frontmatter = metadata
        .lines()
        .next()
        .is_some_and(|line| line.trim() == "---");
    let declared_name = metadata
        .lines()
        .skip(usize::from(has_frontmatter))
        .take_while(|line| !has_frontmatter || line.trim() != "---")
        .find_map(|line| {
            let (key, value) = line.split_once(':')?;
            (key.trim() == "name").then(|| {
                value
                    .trim()
                    .trim_matches('"')
                    .trim_matches('\'')
                    .to_string()
            })
        });
    let folder_name = source_path.file_name().and_then(|name| name.to_str());
    let name_matches = declared_name
        .map(|name| name.eq_ignore_ascii_case(&record.name))
        .unwrap_or_else(|| folder_name.is_some_and(|name| name.eq_ignore_ascii_case(&record.name)));
    if !name_matches {
        anyhow::bail!(
            "local source name does not match managed skill '{}'",
            record.name
        );
    }
    if !yes {
        eprintln!(
            "About to track '{}' from local source {}. No Git operation will run.",
            record.name,
            source_path.display()
        );
        eprint!("Continue? [y/N] ");
        let mut input = String::new();
        std::io::stdin().read_line(&mut input)?;
        if !input.trim().eq_ignore_ascii_case("y") {
            anyhow::bail!("cancelled by user");
        }
    }

    let detected_git = crate::core::source_repair::detect_git_source(&source_path)
        .ok()
        .flatten();
    let previous_remote = detected_git
        .as_ref()
        .map(|source| source.remote_url.clone())
        .or_else(|| record.source_ref.clone());
    store.update_skill_source(&skill_id, "local", &source_path.to_string_lossy())?;
    let mut origin = store.get_skill_origin(&skill_id)?.unwrap_or_else(|| {
        let (owner, repo) = previous_remote
            .as_deref()
            .map(parse_github_repository)
            .unwrap_or_default();
        SkillOriginRecord {
            skill_id: skill_id.clone(),
            origin_kind: "local".to_string(),
            origin_role: "mine".to_string(),
            provider: Some("local".to_string()),
            remote_url: previous_remote.clone(),
            owner,
            repo,
            branch: None,
            subpath: record.source_subpath.clone(),
            update_strategy: "local_copy".to_string(),
            publish_strategy: "none".to_string(),
            manual_override: true,
            reason: None,
            updated_at: 0,
        }
    });
    origin.origin_kind = "local".to_string();
    origin.origin_role = "mine".to_string();
    origin.provider = Some("local".to_string());
    if let Some(source) = detected_git {
        origin.branch = source.branch;
        origin.subpath = source.subpath;
    } else {
        origin.branch = None;
        origin.subpath = None;
    }
    origin.update_strategy = "local_copy".to_string();
    origin.publish_strategy = "none".to_string();
    origin.manual_override = true;
    origin.reason = Some("Local repository directory is authoritative; SkillDo copies its current files without Git fetch or reset.".to_string());
    origin.updated_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64;
    store.upsert_skill_origin(&origin)?;

    let output = serde_json::json!({
        "success": true, "skillId": skill_id, "name": record.name,
        "sourceType": "local", "sourcePath": source_path,
        "previousSource": previous_remote,
        "nextStep": format!("skilldo update --skill {} --yes", record.name),
        "gitOperation": "none",
    });
    if json {
        print_json(&output)
    } else {
        println!(
            "Now tracking '{}' from local repository source {}.",
            record.name,
            source_path.display()
        );
        println!(
            "Update the central copy with: {}",
            output["nextStep"].as_str().unwrap_or_default()
        );
        Ok(())
    }
}

fn cmd_sync(
    store: &SkillStore,
    skill_name: &str,
    tool_key: &str,
    scope: &str,
    project_path: Option<&str>,
    json: bool,
) -> Result<()> {
    let skill_id = resolve_skill_id(store, skill_name)?;
    let outcome =
        installer::sync_skill_target_cli(store, &skill_id, tool_key, scope, project_path)?;
    let out = CliSyncResult {
        success: true,
        skill_id,
        tool: tool_key.to_string(),
        scope: scope.to_string(),
        project_path: project_path.map(str::to_string),
        target_path: outcome.target_path.to_string_lossy().to_string(),
        mode: format!("{:?}", outcome.mode_used),
    };
    if json {
        print_json(&out)?;
    } else {
        println!(
            "Synced '{}' to {} via {}.",
            out.skill_id, out.tool, out.mode
        );
        println!("  Target: {}", out.target_path);
    }
    Ok(())
}

fn cmd_unsync(
    store: &SkillStore,
    skill_name: &str,
    tool_key: &str,
    scope: &str,
    project_path: Option<&str>,
    json: bool,
) -> Result<()> {
    let skill_id = resolve_skill_id(store, skill_name)?;
    installer::unsync_skill_target_cli(store, &skill_id, tool_key, scope, project_path)?;
    if json {
        let out = serde_json::json!({
            "success": true,
            "skillId": skill_id,
            "tool": tool_key,
            "scope": scope,
            "projectPath": project_path,
        });
        print_json(&out)?;
    } else {
        println!("Unsynced '{}' from {}.", skill_id, tool_key);
    }
    Ok(())
}

fn cmd_self_update_check(json: bool) -> Result<ExitCode> {
    use crate::core::cli_update_manifest::ReleaseState;

    let release = crate::core::cli_release_check::check_stable_release()?;
    let available = release.state == ReleaseState::Available;
    if json {
        print_json(&serde_json::json!({
            "ok": true,
            "available": available,
            "currentVersion": env!("CARGO_PKG_VERSION"),
            "verifiedVersion": release.version,
            "target": release.asset.target,
        }))?;
    } else if available {
        println!(
            "A signed SkillDo CLI update is available: {}",
            release.version
        );
    } else {
        println!("SkillDo CLI is current ({})", release.version);
    }
    Ok(ExitCode::SUCCESS)
}

fn cmd_self_update_apply(json: bool) -> Result<ExitCode> {
    #[cfg(windows)]
    {
        use crate::core::cli_self_update::{start_windows_update, WindowsUpdate};

        let outcome = start_windows_update(&std::env::current_exe()?)?;
        match outcome {
            WindowsUpdate::Current => {
                if json {
                    print_json(&serde_json::json!({ "ok": true, "state": "current" }))?;
                } else {
                    println!("SkillDo CLI is current");
                }
            }
            WindowsUpdate::Submitted {
                version,
                transaction,
            } => {
                if json {
                    print_json(&serde_json::json!({
                        "ok": true,
                        "state": "submitted",
                        "targetVersion": version,
                        "transaction": transaction,
                    }))?;
                } else {
                    println!("Update to {version} submitted; replacement starts only after this CLI exits.");
                    println!("After it exits, run: skilldo self-update --resume {transaction}");
                }
            }
        }
        Ok(ExitCode::SUCCESS)
    }
    #[cfg(not(windows))]
    {
        let _ = json;
        anyhow::bail!(
            "This install does not support in-place CLI self-update; use its package installer"
        )
    }
}

fn cmd_self_update_resume(transaction: &str, json: bool) -> Result<ExitCode> {
    #[cfg(windows)]
    {
        use crate::core::cli_self_update_recovery::{resume_windows, WindowsResume};
        match resume_windows(&std::env::current_exe()?, transaction)? {
            WindowsResume::Completed { version } => {
                if json {
                    print_json(&serde_json::json!({
                        "ok": true, "state": "completed", "version": version,
                    }))?;
                } else {
                    println!("SkillDo CLI {version} verified; update completed");
                }
            }
            WindowsResume::NoPending => {
                if json {
                    print_json(&serde_json::json!({ "ok": true, "state": "noPending" }))?;
                } else {
                    println!("There is no pending SkillDo CLI update");
                }
            }
        }
        Ok(ExitCode::SUCCESS)
    }
    #[cfg(not(windows))]
    {
        let _ = (transaction, json);
        anyhow::bail!(
            "This install does not support in-place CLI self-update; use its package installer"
        )
    }
}

fn cmd_self_update_cancel(transaction: &str, json: bool) -> Result<ExitCode> {
    #[cfg(windows)]
    {
        use crate::core::cli_self_update_recovery::{cancel_windows, WindowsCancel};
        match cancel_windows(&std::env::current_exe()?, transaction)? {
            WindowsCancel::Cancelled { version } => {
                if json {
                    print_json(
                        &serde_json::json!({ "ok": true, "state": "cancelled", "version": version }),
                    )?;
                } else {
                    println!("Unapplied update cancelled. SkillDo CLI {version} is unchanged.");
                }
            }
            WindowsCancel::NoPending => {
                if json {
                    print_json(&serde_json::json!({ "ok": true, "state": "noPending" }))?;
                } else {
                    println!("There is no pending SkillDo CLI update");
                }
            }
        }
        Ok(ExitCode::SUCCESS)
    }
    #[cfg(not(windows))]
    {
        let _ = (transaction, json);
        anyhow::bail!(
            "This install does not support in-place CLI self-update; use its package installer"
        )
    }
}

fn cmd_self_update_status(json: bool) -> Result<ExitCode> {
    #[cfg(windows)]
    {
        let nonce = crate::core::cli_self_update_recovery::pending_windows_nonce(
            &std::env::current_exe()?,
        )?;
        if json {
            print_json(&serde_json::json!({
                "ok": true,
                "state": if nonce.is_some() { "pending" } else { "noPending" },
                "transaction": nonce,
            }))?;
        } else if let Some(nonce) = nonce {
            println!("Pending SkillDo CLI update: {nonce}");
        } else {
            println!("There is no pending SkillDo CLI update");
        }
        Ok(ExitCode::SUCCESS)
    }
    #[cfg(not(windows))]
    {
        let _ = json;
        anyhow::bail!(
            "This install does not support in-place CLI self-update; use its package installer"
        )
    }
}

fn cmd_self_update_claim(json: bool) -> Result<ExitCode> {
    #[cfg(windows)]
    {
        crate::core::companion_cli::claim_standalone()?;
        if json {
            print_json(
                &serde_json::json!({ "ok": true, "state": "claimed", "owner": "standalone" }),
            )?;
        } else {
            println!(
                "Official SkillDo CLI verified and registered as standalone; binary unchanged."
            );
        }
        Ok(ExitCode::SUCCESS)
    }
    #[cfg(not(windows))]
    {
        let _ = json;
        anyhow::bail!(
            "This install does not support in-place CLI self-update; use its package installer"
        )
    }
}

fn cmd_update(
    store: &SkillStore,
    skill_name: Option<&str>,
    all: bool,
    yes: bool,
    json: bool,
) -> Result<ExitCode> {
    let skills = if all {
        store
            .list_skills()?
            .into_iter()
            .filter(|s| s.source_type == "git")
            .collect()
    } else {
        let name = skill_name.context("--skill is required unless --all is provided")?;
        let skill = store
            .get_skill_by_id(&resolve_skill_id(store, name)?)?
            .context("skill not found")?;
        if skill.source_type == "package" {
            anyhow::bail!(
                "PACKAGE_MANUAL|Review and reinstall this generator manually; saved commands are never run"
            );
        }
        vec![skill]
    };
    if !skills.is_empty() && !yes {
        if all {
            eprintln!(
                "About to check and update {} managed Git Skill(s).",
                skills.len()
            );
        } else {
            eprintln!(
                "About to update '{}' from its recorded {} source.",
                skills[0].name, skills[0].source_type
            );
        }
        eprint!("Continue? [y/N] ");
        let mut input = String::new();
        std::io::stdin().read_line(&mut input)?;
        if !input.trim().eq_ignore_ascii_case("y") {
            anyhow::bail!("cancelled by user");
        }
    }
    let mut results = Vec::new();
    for skill in skills {
        let mut row = CliUpdateResult {
            success: false,
            skill_id: skill.id,
            name: skill.name,
            previous_revision: skill.source_revision,
            new_revision: None,
            updated_targets: vec![],
            message: None,
        };
        match installer::update_with_scope(store, &row.skill_id, all) {
            Ok(result) => {
                row.success = true;
                row.new_revision = result.source_revision;
                row.updated_targets = result.updated_targets;
                if !result.changed {
                    row.message = Some("ALREADY_CURRENT".into());
                }
            }
            Err(err) if !all => return Err(err),
            Err(err) => row.message = Some(err.to_string()),
        }
        if !json {
            match row.message.as_deref() {
                Some("ALREADY_CURRENT") => println!("Already current: {}", row.name),
                Some(message) => eprintln!("Failed to update '{}': {message}", row.name),
                None => println!("Updated skill '{}'.", row.name),
            }
            if !row.updated_targets.is_empty() {
                println!("  Re-synced targets: {}", row.updated_targets.join(", "));
            }
        }
        results.push(row);
    }
    let failed = results.iter().filter(|r| !r.success).count();
    if json {
        if all {
            print_json(&results)?;
        } else {
            print_json(&results[0])?;
        }
    } else if all {
        let updated = results
            .iter()
            .filter(|r| r.success && r.message.is_none())
            .count();
        println!(
            "{} Git Skill(s): {updated} updated, {} unchanged, {failed} failed.",
            results.len(),
            results.len() - updated - failed
        );
    }
    Ok(if failed == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(2)
    })
}

fn cmd_delete(store: &SkillStore, skill_name: &str, yes: bool, json: bool) -> Result<()> {
    let skill_id = resolve_skill_id(store, skill_name)?;
    let record = store
        .get_skill_by_id(&skill_id)?
        .ok_or_else(|| anyhow::anyhow!("skill not found"))?;

    if !yes {
        let targets = store.list_skill_targets(&skill_id)?;
        eprintln!(
            "About to delete skill '{}' ({} target(s), central path: {}).",
            record.name,
            targets.len(),
            record.central_path
        );
        eprintln!("This will remove the central repo copy and all symlinks.");
        eprint!("Continue? [y/N] ");
        let mut input = String::new();
        std::io::stdin().read_line(&mut input)?;
        if !input.trim().eq_ignore_ascii_case("y") {
            anyhow::bail!("cancelled by user");
        }
    }

    let name = record.name.clone();
    installer::delete_skill_cli(store, &skill_id)?;

    if json {
        let out = CliDeleteResult {
            success: true,
            skill_id,
            name,
        };
        print_json(&out)?;
    } else {
        println!("Deleted skill '{}'.", name);
    }
    Ok(())
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CliPushResult {
    success: bool,
    skill_id: String,
    name: String,
    committed: bool,
    pushed: bool,
    message: String,
}

fn cmd_push(
    store: &SkillStore,
    skill_name: &str,
    message: Option<&str>,
    yes: bool,
    json: bool,
) -> Result<()> {
    let skill_id = resolve_skill_id(store, skill_name)?;
    let record = store
        .get_skill_by_id(&skill_id)?
        .ok_or_else(|| anyhow::anyhow!("skill not found"))?;

    if !yes {
        eprintln!(
            "About to commit and push changes for skill '{}' ({})",
            record.name, record.central_path
        );
        eprint!("Continue? [y/N] ");
        let mut input = String::new();
        std::io::stdin().read_line(&mut input)?;
        if !input.trim().eq_ignore_ascii_case("y") {
            anyhow::bail!("cancelled by user");
        }
    }

    let result = installer::push_skill_cli(store, &skill_id, message)?;
    let out = CliPushResult {
        success: true,
        skill_id,
        name: record.name,
        committed: result.committed,
        pushed: result.pushed,
        message: result.message,
    };

    if json {
        print_json(&out)?;
    } else {
        if out.committed {
            println!("Committed and pushed '{}'.", out.name);
        } else {
            println!("No changes to commit for '{}'.", out.name);
        }
        if !out.message.is_empty() {
            println!("  {}", out.message);
        }
    }
    Ok(())
}

/// Repo-ify a local skill: create a GitHub repo, push, and record the origin.
/// External push is gated behind `--yes` (or an interactive confirmation) because
/// it creates a remote repository and publishes content.
#[allow(clippy::too_many_arguments)]
fn cmd_publish_repoify(
    store: &SkillStore,
    skill_name: &str,
    repo_name: Option<&str>,
    owner: Option<&str>,
    private: bool,
    message: Option<&str>,
    yes: bool,
    json: bool,
) -> Result<()> {
    let skill_id = resolve_skill_id(store, skill_name)?;
    let record = store
        .get_skill_by_id(&skill_id)?
        .ok_or_else(|| anyhow::anyhow!("skill not found"))?;

    let effective_owner = match owner {
        Some(o) if !o.is_empty() => o.to_string(),
        _ => "<your account>".to_string(),
    };
    let name = crate::core::github_publish::SlugifyStrategy.repo_name(&record.name, repo_name);
    let visibility = if private { "private" } else { "public" };

    if !yes {
        eprintln!(
            "About to repo-ify skill '{}' ({})\n  -> create GitHub repo {}/{} [{}] and push",
            record.name, record.central_path, effective_owner, name, visibility
        );
        eprint!("Continue? [y/N] ");
        let mut input = String::new();
        std::io::stdin().read_line(&mut input)?;
        if !input.trim().eq_ignore_ascii_case("y") {
            anyhow::bail!("cancelled by user");
        }
    }

    let result = crate::core::github_publish::repoify_skill(
        store, &skill_id, repo_name, owner, private, message,
    )?;

    if json {
        print_json(&result)?;
    } else {
        println!(
            "Repo-ified '{}' -> {} (commit {}, pushed: {})",
            result.name,
            result.repo_url,
            result.commit.unwrap_or_default(),
            result.pushed
        );
    }
    Ok(())
}

fn print_json<T: Serialize>(value: &T) -> Result<()> {
    let s = serde_json::to_string_pretty(value).context("failed to serialize JSON")?;
    println!("{}", s);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::skill_store::SkillRecord;

    #[test]
    fn separates_self_update_check_from_skill_updates() {
        let check = Cli::try_parse_from(["skilldo", "self-update", "--check", "--json"])
            .expect("parse read-only self-update");
        assert!(matches!(
            check.command,
            Commands::SelfUpdate {
                check: true,
                apply: false,
                resume: None,
                cancel: None,
                status: false,
                claim: false,
            }
        ));
        assert!(check.json);
        assert!(Cli::try_parse_from(["skilldo", "self-update"]).is_err());
        assert!(Cli::try_parse_from(["skilldo", "self-update", "--all"]).is_err());
        assert!(Cli::try_parse_from(["skilldo", "self-update", "--apply", "--check"]).is_err());
        assert!(
            Cli::try_parse_from(["skilldo", "self-update", "--resume", "fixed-test-token"]).is_ok()
        );
    }

    #[test]
    fn guarded_profile_commands_do_not_create_or_migrate_a_database() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("missing.db");
        let run = |command: &[&str]| {
            let cli = Cli::try_parse_from(
                ["skilldo", "--db", path.to_str().unwrap(), "profile"]
                    .into_iter()
                    .chain(command.iter().copied()),
            )
            .unwrap();
            execute(cli)
        };
        assert!(run(&["preview"]).is_err());
        assert!(run(&["receipt"]).is_err());
        assert!(run(&["resume"]).is_err());
        assert!(run(&["resume", "--token", "stale"]).is_err());
        assert!(run(&["apply", "--token", "stale"]).is_err());
        assert!(!path.exists());
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.pragma_update(None, "user_version", 1).unwrap();
        drop(conn);
        let before = std::fs::read(&path).unwrap();
        assert!(run(&["preview"]).is_err());
        assert!(run(&["receipt"]).is_err());
        assert!(run(&["resume"]).is_err());
        assert!(run(&["resume", "--token", "stale"]).is_err());
        assert!(run(&["apply", "--token", "stale"]).is_err());
        assert!(std::fs::read(&path).unwrap() == before);
    }

    #[test]
    fn restore_reports_failures_after_emitting_the_receipt() {
        let mut report = RestoreReport::default();
        assert_eq!(finish_restore(&report, true).unwrap(), ExitCode::SUCCESS);
        report.installed.push("example".into());
        assert_eq!(finish_restore(&report, false).unwrap(), ExitCode::SUCCESS);
        report
            .failed
            .push(("manual".into(), "manual installation required".into()));
        for json in [false, true] {
            assert_eq!(finish_restore(&report, json).unwrap(), ExitCode::from(2));
        }
    }

    #[test]
    fn profile_change_exit_distinguishes_resolved_conflicts_and_failures() {
        use crate::core::profile_sync::ProfileConflict;

        let exit = |report: &ProfileSyncReport, json| finish_profile_change(report, json).unwrap();
        let mut report = ProfileSyncReport::default();
        assert_eq!(exit(&report, true), ExitCode::SUCCESS);
        report.conflicts.push(ProfileConflict {
            path: "skill".into(),
            reason: "changed on both devices".into(),
        });
        assert_eq!(exit(&report, false), ExitCode::from(3));
        report.failures.push(("skill".into(), "failed".into()));
        assert_eq!(exit(&report, true), ExitCode::from(3));
        report.conflicts_resolved = true;
        assert_eq!(exit(&report, true), ExitCode::from(2));
        report.failures.clear();
        assert_eq!(exit(&report, false), ExitCode::SUCCESS);
    }

    #[test]
    fn device_exit_reports_write_failures_but_not_status_diagnostics() {
        for (mode, state, failed, expected) in [
            ("pull", "completed", false, 0),
            ("publish", "completed", true, 2),
            ("pull", "partial", false, 2),
            ("publish", "conflict", true, 3),
            ("pull", "conflict", false, 3),
            ("status", "partial", false, 0),
            ("status", "conflict", false, 0),
        ] {
            let mut report = DevicePipelineReport {
                mode: mode.into(),
                state: state.into(),
                ..Default::default()
            };
            if failed {
                report.failures.push(("skill".into(), "failed".into()));
            }
            assert_eq!(
                device_exit_code(&report),
                ExitCode::from(expected),
                "{mode} {state}"
            );
        }
    }

    #[test]
    fn source_owner_inference_matches_registered_repository_rules() {
        let rules = crate::core::app_config::OriginRules {
            my_git_owners: vec![],
            my_git_repos: vec!["Yancongya/MyWorkforce".to_string()],
            official_git_repos: vec![],
        };

        let (owner, repo) = parse_github_repository("https://github.com/yancongya/myworkforce.git");
        assert!(source_matches_my_git_rules(
            owner.as_deref(),
            repo.as_deref(),
            &rules
        ));
        assert!(!source_matches_my_git_rules(
            Some("yancongya"),
            Some("other"),
            &rules
        ));
    }

    #[test]
    fn cli_db_path_matches_app_identifier() {
        // Ensures the CLI resolves the same directory the GUI uses.
        let path = default_db_path_cli().expect("resolve default db path");
        assert!(path
            .to_string_lossy()
            .contains(crate::core::skill_store::APP_IDENTIFIER));
        assert!(path.to_string_lossy().ends_with("skills_hub.db"));
    }

    #[test]
    fn track_local_binds_skill_to_validated_checkout_and_preserves_remote_provenance() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("myworkforce-pipeline");
        let central = temp.path().join("central/myworkforce-pipeline");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::create_dir_all(&central).unwrap();
        std::fs::write(
            source.join("SKILL.md"),
            "---\nname: myworkforce-pipeline\n---\nnew source\n",
        )
        .unwrap();
        std::fs::write(
            central.join("SKILL.md"),
            "---\nname: myworkforce-pipeline\n---\nold central\n",
        )
        .unwrap();
        let store = SkillStore::new(temp.path().join("skills.db"));
        store.ensure_schema().unwrap();
        store
            .upsert_skill(&SkillRecord {
                id: "workforce-skill".to_string(),
                name: "myworkforce-pipeline".to_string(),
                description: None,
                source_type: "git".to_string(),
                source_ref: Some("https://github.com/example/myworkforce.git".to_string()),
                source_subpath: None,
                source_revision: Some("old-revision".to_string()),
                central_path: central.to_string_lossy().to_string(),
                content_hash: None,
                created_at: 1,
                updated_at: 1,
                last_sync_at: None,
                last_seen_at: 1,
                status: "ok".to_string(),
            })
            .unwrap();

        cmd_track_local(&store, "myworkforce-pipeline", &source, true, true).unwrap();

        let updated = store.get_skill_by_id("workforce-skill").unwrap().unwrap();
        assert_eq!(updated.source_type, "local");
        assert_eq!(
            updated.source_ref.as_deref(),
            Some(source.canonicalize().unwrap().to_string_lossy().as_ref())
        );
        assert_eq!(updated.source_revision, None);
        let origin = store.get_skill_origin("workforce-skill").unwrap().unwrap();
        assert_eq!(
            origin.remote_url.as_deref(),
            Some("https://github.com/example/myworkforce.git")
        );
        assert_eq!(origin.subpath, None);
        assert_eq!(origin.update_strategy, "local_copy");
        assert!(origin.manual_override);
        assert_eq!(
            std::fs::read_to_string(central.join("SKILL.md")).unwrap(),
            "---\nname: myworkforce-pipeline\n---\nold central\n"
        );
    }

    #[test]
    fn track_local_rejects_project_root_with_non_skill_files_without_changing_source() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("myworkforce-pipeline");
        let central = temp.path().join("central/myworkforce-pipeline");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::create_dir_all(&central).unwrap();
        std::fs::write(
            source.join("SKILL.md"),
            "---\nname: myworkforce-pipeline\n---\n",
        )
        .unwrap();
        std::fs::write(source.join("pyproject.toml"), "[project]\n").unwrap();
        std::fs::write(
            central.join("SKILL.md"),
            "---\nname: myworkforce-pipeline\n---\n",
        )
        .unwrap();
        let store = SkillStore::new(temp.path().join("skills.db"));
        store.ensure_schema().unwrap();
        store
            .upsert_skill(&SkillRecord {
                id: "workforce-skill".to_string(),
                name: "myworkforce-pipeline".to_string(),
                description: None,
                source_type: "git".to_string(),
                source_ref: Some("https://github.com/example/myworkforce.git".to_string()),
                source_subpath: None,
                source_revision: Some("baseline".to_string()),
                central_path: central.to_string_lossy().to_string(),
                content_hash: None,
                created_at: 1,
                updated_at: 1,
                last_sync_at: None,
                last_seen_at: 1,
                status: "ok".to_string(),
            })
            .unwrap();

        assert!(cmd_track_local(&store, "myworkforce-pipeline", &source, true, true).is_err());
        let unchanged = store.get_skill_by_id("workforce-skill").unwrap().unwrap();
        assert_eq!(unchanged.source_type, "git");
        assert_eq!(unchanged.source_revision.as_deref(), Some("baseline"));
    }

    #[test]
    fn track_local_accepts_skill_package_resource_directories() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("trim-cli");
        let central = temp.path().join("central/trim-cli");
        for relative in ["entries", "reference", "bin", "agents"] {
            std::fs::create_dir_all(source.join(relative)).unwrap();
        }
        std::fs::create_dir_all(&central).unwrap();
        std::fs::write(source.join("SKILL.md"), "---\nname: trim-cli\n---\n").unwrap();
        std::fs::write(source.join("entries/trim-docker.md"), "Docker reference\n").unwrap();
        std::fs::write(
            source.join("reference/dockermgr.md"),
            "Protocol reference\n",
        )
        .unwrap();
        std::fs::write(source.join("bin/trim-cli"), "#!/bin/sh\n").unwrap();
        std::fs::write(source.join("manifest.json"), "{}\n").unwrap();
        std::fs::write(
            source.join("agents/openai.yaml"),
            "interface:\n  display_name: Test Skill\n",
        )
        .unwrap();
        std::fs::write(source.join("dashboard_template.html"), "<html></html>\n").unwrap();
        std::fs::write(central.join("SKILL.md"), "central copy\n").unwrap();
        let store = SkillStore::new(temp.path().join("skills.db"));
        store.ensure_schema().unwrap();
        store
            .upsert_skill(&SkillRecord {
                id: "trim-skill".to_string(),
                name: "trim-cli".to_string(),
                description: None,
                source_type: "git".to_string(),
                source_ref: Some("https://github.com/example/fnos-skills.git".to_string()),
                source_subpath: Some("skills/trim-cli".to_string()),
                source_revision: Some("baseline".to_string()),
                central_path: central.to_string_lossy().to_string(),
                content_hash: None,
                created_at: 1,
                updated_at: 1,
                last_sync_at: None,
                last_seen_at: 1,
                status: "ok".to_string(),
            })
            .unwrap();

        cmd_track_local(&store, "trim-cli", &source, true, true).unwrap();

        let updated = store.get_skill_by_id("trim-skill").unwrap().unwrap();
        assert_eq!(updated.source_type, "local");
        assert_eq!(updated.source_subpath, None);
        assert_eq!(
            updated.source_ref.as_deref(),
            Some(source.canonicalize().unwrap().to_string_lossy().as_ref())
        );
    }

    #[cfg(unix)]
    #[test]
    fn track_local_rejects_nested_symlink_without_changing_database() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("myworkforce-pipeline");
        let central = temp.path().join("central/myworkforce-pipeline");
        let outside = temp.path().join("outside.txt");
        std::fs::create_dir_all(source.join("scripts")).unwrap();
        std::fs::create_dir_all(&central).unwrap();
        std::fs::write(
            source.join("SKILL.md"),
            "---\nname: myworkforce-pipeline\n---\n",
        )
        .unwrap();
        std::fs::write(central.join("SKILL.md"), "central copy\n").unwrap();
        std::fs::write(&outside, "outside the Skill source\n").unwrap();
        symlink(&outside, source.join("scripts/external.txt")).unwrap();

        let store = SkillStore::new(temp.path().join("skills.db"));
        store.ensure_schema().unwrap();
        store
            .upsert_skill(&SkillRecord {
                id: "workforce-skill".to_string(),
                name: "myworkforce-pipeline".to_string(),
                description: None,
                source_type: "git".to_string(),
                source_ref: Some("https://github.com/example/myworkforce.git".to_string()),
                source_subpath: None,
                source_revision: Some("baseline".to_string()),
                central_path: central.to_string_lossy().to_string(),
                content_hash: None,
                created_at: 1,
                updated_at: 1,
                last_sync_at: None,
                last_seen_at: 1,
                status: "ok".to_string(),
            })
            .unwrap();
        let before = store.export_database_snapshot().unwrap();

        let error =
            cmd_track_local(&store, "myworkforce-pipeline", &source, true, true).unwrap_err();

        assert!(error.to_string().contains("symbolic link"));
        assert_eq!(store.export_database_snapshot().unwrap(), before);
        assert_eq!(
            std::fs::read_to_string(central.join("SKILL.md")).unwrap(),
            "central copy\n"
        );
    }

    #[test]
    fn track_local_detects_repository_remote_and_subpath_as_provenance() {
        let temp = tempfile::tempdir().unwrap();
        let repository = git2::Repository::init(temp.path()).unwrap();
        repository
            .remote("origin", "https://github.com/example/skilldo.git")
            .unwrap();
        let source = temp.path().join("skills/skilldo-cli");
        let central = temp.path().join("central/skilldo-cli");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::create_dir_all(&central).unwrap();
        std::fs::write(source.join("SKILL.md"), "---\nname: skilldo-cli\n---\n").unwrap();
        std::fs::write(central.join("SKILL.md"), "---\nname: skilldo-cli\n---\n").unwrap();
        let store = SkillStore::new(temp.path().join("skills.db"));
        store.ensure_schema().unwrap();
        store
            .upsert_skill(&SkillRecord {
                id: "skilldo-skill".to_string(),
                name: "skilldo-cli".to_string(),
                description: None,
                source_type: "local".to_string(),
                source_ref: Some(central.to_string_lossy().to_string()),
                source_subpath: None,
                source_revision: None,
                central_path: central.to_string_lossy().to_string(),
                content_hash: None,
                created_at: 1,
                updated_at: 1,
                last_sync_at: None,
                last_seen_at: 1,
                status: "ok".to_string(),
            })
            .unwrap();

        cmd_track_local(&store, "skilldo-cli", &source, true, true).unwrap();

        let origin = store.get_skill_origin("skilldo-skill").unwrap().unwrap();
        assert_eq!(
            origin.remote_url.as_deref(),
            Some("https://github.com/example/skilldo.git")
        );
        assert_eq!(origin.subpath.as_deref(), Some("skills/skilldo-cli"));
    }

    #[test]
    fn parses_offline_profile_and_conflict_commands() {
        let check = Cli::try_parse_from(["skilldo", "profile", "check", "--json"])
            .expect("parse read-only profile check");
        assert!(matches!(
            check.command,
            Commands::Profile {
                action: ProfileAction::Check
            }
        ));

        let sync = Cli::try_parse_from(["skilldo", "profile", "sync", "--json"])
            .expect("parse profile sync without upstream refresh");
        assert!(matches!(
            sync.command,
            Commands::Profile {
                action: ProfileAction::Sync {
                    yes: false,
                    update_skills: false
                }
            }
        ));

        let sync_updates =
            Cli::try_parse_from(["skilldo", "profile", "sync", "--update-skills", "--json"])
                .expect("parse profile sync with explicit upstream refresh");
        assert!(matches!(
            sync_updates.command,
            Commands::Profile {
                action: ProfileAction::Sync {
                    update_skills: true,
                    ..
                }
            }
        ));

        let export = Cli::try_parse_from(["skilldo", "profile", "export", "profile.json"])
            .expect("parse profile export");
        assert!(matches!(
            export.command,
            Commands::Profile {
                action: ProfileAction::Export { .. }
            }
        ));

        let resolve = Cli::try_parse_from([
            "skilldo",
            "profile",
            "resolve",
            "--strategy",
            "remote",
            "--json",
        ])
        .expect("parse profile resolve");
        assert!(resolve.json);
        assert!(matches!(
            resolve.command,
            Commands::Profile {
                action: ProfileAction::Resolve { strategy, .. }
            } if strategy == "remote"
        ));
    }

    #[test]
    fn parses_device_pipelines() {
        let pull = Cli::try_parse_from(["skilldo", "device", "pull", "--json"])
            .expect("parse device pull");
        assert!(matches!(
            pull.command,
            Commands::Device {
                action: DeviceAction::Pull { yes: false }
            }
        ));
        let publish = Cli::try_parse_from(["skilldo", "device", "publish", "--yes"])
            .expect("parse device publish");
        assert!(matches!(
            publish.command,
            Commands::Device {
                action: DeviceAction::Publish {
                    yes: true,
                    update_skills: false
                }
            }
        ));
        let publish_updates =
            Cli::try_parse_from(["skilldo", "device", "publish", "--yes", "--update-skills"])
                .expect("parse device publish with explicit source refresh");
        assert!(matches!(
            publish_updates.command,
            Commands::Device {
                action: DeviceAction::Publish {
                    update_skills: true,
                    ..
                }
            }
        ));
    }

    #[test]
    fn parses_source_repair_dry_run_and_apply() {
        let dry_run = Cli::try_parse_from(["skilldo", "repair", "sources", "--json"])
            .expect("parse source repair dry run");
        assert!(dry_run.json);
        assert!(matches!(
            dry_run.command,
            Commands::Repair {
                action: RepairAction::Sources { apply: false }
            }
        ));

        let apply = Cli::try_parse_from(["skilldo", "repair", "sources", "--apply", "--json"])
            .expect("parse source repair apply");
        assert!(matches!(
            apply.command,
            Commands::Repair {
                action: RepairAction::Sources { apply: true }
            }
        ));

        let one = Cli::try_parse_from([
            "skilldo",
            "repair",
            "source",
            "--skill",
            "demo",
            "--url",
            "https://github.com/example/repo.git",
            "--subpath",
            "skills/demo",
            "--apply",
            "--json",
        ])
        .expect("parse explicit source repair");
        assert!(matches!(
            one.command,
            Commands::Repair {
                action: RepairAction::Source { apply: true, .. }
            }
        ));

        let origin = Cli::try_parse_from([
            "skilldo",
            "repair",
            "origin",
            "--skill",
            "demo",
            "--url",
            "https://github.com/example/repo.git",
            "--subpath",
            "skills/demo",
            "--dry-run",
            "--json",
        ])
        .expect("parse Git origin migration preview");
        assert!(origin.json);
        assert!(matches!(
            origin.command,
            Commands::Repair {
                action: RepairAction::Origin {
                    dry_run: true,
                    apply: false,
                    ..
                }
            }
        ));

        let origin_apply = Cli::try_parse_from([
            "skilldo",
            "repair",
            "origin",
            "--skill",
            "demo",
            "--url",
            "https://github.com/example/repo.git",
            "--subpath",
            "skills/demo",
            "--apply",
            "--json",
        ])
        .expect("parse Git origin migration apply");
        assert!(origin_apply.json);
        assert!(matches!(
            origin_apply.command,
            Commands::Repair {
                action: RepairAction::Origin {
                    dry_run: false,
                    apply: true,
                    ..
                }
            }
        ));
    }

    #[test]
    fn parses_project_scope_author_and_stdin_config_commands() {
        let sync = Cli::try_parse_from([
            "skilldo",
            "sync",
            "--skill",
            "demo",
            "--tool",
            "codex",
            "--scope",
            "project",
            "--project-path",
            "/tmp/project",
            "--json",
        ])
        .expect("parse project sync");
        assert!(matches!(
            sync.command,
            Commands::Sync { scope, project_path: Some(path), .. }
                if scope == "project" && path == "/tmp/project"
        ));

        let author = Cli::try_parse_from(["skilldo", "author", "detect", "--apply", "--json"])
            .expect("parse author detect");
        assert!(matches!(
            author.command,
            Commands::Author {
                action: Some(AuthorAction::Detect { apply: true })
            }
        ));

        let secret = Cli::try_parse_from([
            "skilldo",
            "config",
            "set",
            "webdav.password",
            "--stdin",
            "--json",
        ])
        .expect("parse stdin config");
        assert!(matches!(
            secret.command,
            Commands::Config {
                action: ConfigAction::Set {
                    value: None,
                    stdin: true,
                    ..
                }
            }
        ));

        let token_set = Cli::try_parse_from(["skilldo", "github", "token-set", "--stdin"])
            .expect("parse stdin GitHub token setter");
        assert!(matches!(
            token_set.command,
            Commands::Github {
                action: GithubAction::TokenSet { stdin: true }
            }
        ));
        assert!(Cli::try_parse_from([
            "skilldo",
            "github",
            "token-set",
            "do-not-put-secrets-in-argv",
        ])
        .is_err());
    }

    #[test]
    fn generic_config_set_rejects_credential_fields() {
        let mut config = AppConfig::default();
        assert!(config_set_value(&mut config, "github_token", "sensitive").is_err());
        assert!(config_set_value(&mut config, "webdav.password", "sensitive").is_err());
    }

    #[test]
    fn structured_config_keys_remain_typed() {
        let mut cfg = AppConfig::default();
        config_set_value(&mut cfg, "origin_rules.my_git_owners", "[\"Example\"]").unwrap();
        config_set_value(&mut cfg, "current_author.github_login", "example").unwrap();
        assert_eq!(cfg.origin_rules.my_git_owners, vec!["Example"]);
        assert_eq!(cfg.current_author.github_login, "example");
    }
}
