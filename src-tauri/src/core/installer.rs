use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::process::Command;
use tauri::Manager;
use uuid::Uuid;

use super::app_config::resolve_tool_global_dir;
use super::cache_cleanup::get_git_cache_ttl_secs;
use super::cancel_token::CancelToken;
use super::central_repo::{ensure_central_repo, resolve_central_repo_path};
use super::content_hash::hash_dir;
use super::credentials::{BwVaultCredentialProvider, CredentialProvider, GITHUB_TOKEN_ALIAS};
use super::git_fetcher::{
    clone_local_repo, clone_or_pull, clone_or_pull_sparse, commit_all_and_push,
};
use super::github_download::{download_github_directory, parse_github_api_params};
use super::skill_store::{SkillOriginRecord, SkillRecord, SkillStore};
use super::sync_engine::copy_dir_recursive;
use super::sync_engine::is_same_link;
use super::sync_engine::link_central_to_source;
use super::sync_engine::remove_path_any;
use super::sync_engine::sync_dir_copy_with_overwrite;
use super::sync_engine::sync_dir_hybrid_with_overwrite;
use super::tool_adapters::{adapter_by_key, resolve_project_path, supports_project_scope};

pub struct InstallResult {
    pub skill_id: String,
    pub name: String,
    pub central_path: PathBuf,
    pub content_hash: Option<String>,
}

pub struct LinkLocalResult {
    pub skill_id: String,
    pub name: String,
    pub central_path: PathBuf,
    pub source_path: PathBuf,
    pub backup_path: Option<PathBuf>,
    pub created: bool,
    pub linked: bool,
}

/// GitHub credentials are optional for public installs. Resolve the token only
/// when the unauthenticated sparse Git path has failed and the API fallback is
/// about to run.
fn optional_github_api_token(provider: &dyn CredentialProvider) -> Result<Option<String>> {
    let alias_is_configured = provider.alias_exists(GITHUB_TOKEN_ALIAS).map_err(|_| {
        anyhow::anyhow!(
            "Could not check the GitHub credential in bwvault. Verify that the vault is available."
        )
    })?;
    if !alias_is_configured {
        return Ok(None);
    }

    provider
        .get_secret(GITHUB_TOKEN_ALIAS)
        .map(Some)
        .map_err(|_| {
            anyhow::anyhow!(
                "The configured GitHub credential alias `{}` could not be read from bwvault. Verify the vault and alias.",
                GITHUB_TOKEN_ALIAS
            )
        })
}

fn detect_local_install_git_source(
    source_path: &Path,
    name: &str,
    central_path: &Path,
) -> Result<(Option<super::source_repair::DetectedGitSource>, bool)> {
    use super::source_repair::LocalGitSourceAssessment;

    match super::source_repair::assess_local_git_source(source_path)? {
        LocalGitSourceAssessment::Dirty(_) => Ok((None, true)),
        LocalGitSourceAssessment::Clean(detected) => Ok((
            detected.or_else(|| super::source_repair::detect_recorded_source(name, central_path)),
            false,
        )),
        LocalGitSourceAssessment::NotGitWorktree => Ok((
            super::source_repair::detect_recorded_source(name, central_path),
            false,
        )),
    }
}

fn bind_existing_skill_to_local_source(
    store: &SkillStore,
    skill: &SkillRecord,
    source_path: &Path,
    git_provenance: Option<&super::source_repair::DetectedGitSource>,
) -> Result<()> {
    let mut local = skill.clone();
    local.source_type = "local".to_string();
    local.source_ref = Some(source_path.to_string_lossy().to_string());
    local.source_subpath = None;
    local.source_revision = None;
    local.updated_at = now_ms();
    store.upsert_skill(&local)?;

    let mut origin = store
        .get_skill_origin(&skill.id)?
        .unwrap_or_else(|| SkillOriginRecord {
            skill_id: skill.id.clone(),
            origin_kind: "local".to_string(),
            origin_role: "mine".to_string(),
            provider: Some("local".to_string()),
            remote_url: git_provenance.map(|source| source.remote_url.clone()),
            owner: None,
            repo: None,
            branch: git_provenance.and_then(|source| source.branch.clone()),
            subpath: git_provenance.and_then(|source| source.subpath.clone()),
            update_strategy: "local_copy".to_string(),
            publish_strategy: "none".to_string(),
            manual_override: true,
            reason: None,
            updated_at: 0,
        });
    origin.origin_kind = "local".to_string();
    origin.origin_role = "mine".to_string();
    origin.provider = Some("local".to_string());
    if let Some(source) = git_provenance {
        origin.remote_url = Some(source.remote_url.clone());
        origin.branch = source.branch.clone();
        origin.subpath = source.subpath.clone();
    }
    origin.update_strategy = "local_copy".to_string();
    origin.publish_strategy = "none".to_string();
    origin.manual_override = true;
    origin.reason = Some(
        "Local source contains uncommitted project work and remains authoritative until committed and verified."
            .to_string(),
    );
    origin.updated_at = now_ms();
    store.upsert_skill_origin(&origin)?;
    Ok(())
}

pub fn install_local_skill<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    store: &SkillStore,
    source_path: &Path,
    name: Option<String>,
) -> Result<InstallResult> {
    if !source_path.exists() {
        anyhow::bail!("source path not found: {:?}", source_path);
    }

    let name = name.unwrap_or_else(|| {
        source_path
            .file_name()
            .map(|v| v.to_string_lossy().to_string())
            .unwrap_or_else(|| "unnamed-skill".to_string())
    });

    let central_dir = resolve_central_repo_path(app, store)?;
    ensure_central_repo(&central_dir)?;
    let central_path = central_dir.join(&name);

    if central_path.exists() {
        anyhow::bail!("skill already exists in central repo: {:?}", central_path);
    }

    // Detect the Git source BEFORE copying so we can preserve history. If the
    // source is a Git worktree with a remote (not merely a subdir of a larger
    // repo), clone it — keeping a real `.git` in the central copy so that
    // `skilldo push` works directly. Otherwise fall back to a plain file copy.
    let (detected_git, _) = detect_local_install_git_source(source_path, &name, &central_path)?;
    let preserve_git = detected_git
        .as_ref()
        .map(|git| git.subpath.is_none())
        .unwrap_or(false);

    if preserve_git {
        match clone_local_repo(source_path, &central_path) {
            Ok(()) => {
                // `git clone <local source>` sets origin to the local source path.
                // Redirect it to the real remote so `skilldo push` targets GitHub
                // (or whatever the source's origin was), not the local directory.
                if let Some(git) = detected_git.as_ref() {
                    let _ = run_git(
                        &central_path,
                        &["remote", "set-url", "origin", git.remote_url.as_str()],
                        "git remote set-url",
                    );
                }
            }
            Err(err) => {
                log::warn!(
                    "[installer] git clone failed, falling back to file copy: {:#}",
                    err
                );
                copy_dir_recursive(source_path, &central_path)
                    .with_context(|| format!("copy {:?} -> {:?}", source_path, central_path))?;
            }
        }
    } else {
        copy_dir_recursive(source_path, &central_path)
            .with_context(|| format!("copy {:?} -> {:?}", source_path, central_path))?;
    }

    let now = now_ms();
    let content_hash = compute_content_hash(&central_path);
    let description = parse_skill_md(&central_path.join("SKILL.md")).and_then(|(_, desc)| desc);

    let record = SkillRecord {
        id: Uuid::new_v4().to_string(),
        name,
        description,
        source_type: if detected_git.is_some() {
            "git"
        } else {
            "local"
        }
        .to_string(),
        source_ref: detected_git
            .as_ref()
            .map(|git| git.remote_url.clone())
            .or_else(|| Some(source_path.to_string_lossy().to_string())),
        source_subpath: detected_git.as_ref().and_then(|git| git.subpath.clone()),
        source_revision: detected_git.as_ref().and_then(|git| git.revision.clone()),
        central_path: central_path.to_string_lossy().to_string(),
        content_hash: content_hash.clone(),
        created_at: now,
        updated_at: now,
        last_sync_at: None,
        last_seen_at: now,
        status: "ok".to_string(),
    };

    store.upsert_skill(&record)?;

    Ok(InstallResult {
        skill_id: record.id,
        name: record.name,
        central_path,
        content_hash,
    })
}

pub fn install_git_skill<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    store: &SkillStore,
    repo_url: &str,
    name: Option<String>,
    cancel: Option<&CancelToken>,
) -> Result<InstallResult> {
    let parsed = parse_github_url(repo_url);
    let user_provided_name = name.is_some();
    let mut name = name.unwrap_or_else(|| {
        if let Some(subpath) = &parsed.subpath {
            if subpath == "." {
                derive_name_from_repo_url(&parsed.clone_url)
            } else {
                subpath
                    .rsplit('/')
                    .next()
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| derive_name_from_repo_url(&parsed.clone_url))
            }
        } else {
            derive_name_from_repo_url(&parsed.clone_url)
        }
    });

    let central_dir = resolve_central_repo_path(app, store)?;
    ensure_central_repo(&central_dir)?;
    let mut central_path = central_dir.join(&name);

    if central_path.exists() {
        anyhow::bail!("skill already exists in central repo: {:?}", central_path);
    }

    // Fast path: for subpath installs, prefer sparse git checkout.
    // The old GitHub Contents API path is much slower on large repos because it performs
    // one directory/file request at a time and can time out before we even attempt git.
    let revision;
    if let Some((owner, repo, branch, subpath)) = parse_github_api_params(
        &parsed.clone_url,
        parsed.branch.as_deref(),
        parsed.subpath.as_deref(),
    ) {
        log::info!(
            "[installer] using sparse git checkout for subpath install: {}/{} path={}",
            owner,
            repo,
            subpath
        );
        match clone_to_cache_subpath(
            app,
            store,
            &parsed.clone_url,
            Some(branch.as_str()),
            &subpath,
            cancel,
        ) {
            Ok((repo_dir, rev)) => {
                let sub_src = repo_dir.join(&subpath);
                if !sub_src.exists() {
                    anyhow::bail!("subpath not found in repo: {:?}", sub_src);
                }
                ensure_installable_skill_dir(&sub_src)?;
                copy_dir_recursive(&sub_src, &central_path)
                    .with_context(|| format!("copy {:?} -> {:?}", sub_src, central_path))?;
                revision = rev;
            }
            Err(err) => {
                // Clean up partial content before fallback.
                let _ = std::fs::remove_dir_all(&central_path);
                let err_msg = format!("{:#}", err);
                if err_msg.contains("CANCELLED|") {
                    return Err(err);
                }
                log::warn!(
                    "[installer] sparse git checkout failed, falling back to GitHub API download: {:#}",
                    err
                );
                let github_token =
                    optional_github_api_token(&BwVaultCredentialProvider::default())?;
                match download_github_directory(
                    &owner,
                    &repo,
                    &branch,
                    &subpath,
                    &central_path,
                    cancel,
                    github_token.as_deref(),
                ) {
                    Ok(()) => {
                        revision = format!("api-download-{}", branch);
                    }
                    Err(err) => {
                        let _ = std::fs::remove_dir_all(&central_path);
                        let err_msg = format!("{:#}", err);
                        if err_msg.contains("CANCELLED|") {
                            return Err(err);
                        }
                        if err_msg.contains("404") || err_msg.contains("Not Found") {
                            anyhow::bail!(
                                "该 Skill 在 GitHub 上未找到（可能已被删除或路径已变更）。\n请检查链接是否正确：{}/tree/{}/{}",
                                parsed.clone_url.trim_end_matches(".git"),
                                branch,
                                subpath
                            );
                        }
                        if let Some(rest) = err_msg.strip_prefix("RATE_LIMITED|") {
                            let mins: i64 = rest.trim().parse().unwrap_or(0);
                            if mins > 0 {
                                anyhow::bail!(
                                    "GitHub API 频率限制已触发，约 {} 分钟后重置。可在设置中配置 GitHub Token 以提升限额。",
                                    mins
                                );
                            }
                            anyhow::bail!(
                                "GitHub API 频率限制已触发。可在设置中配置 GitHub Token 以提升限额。"
                            );
                        }
                        if err_msg.contains("403") || err_msg.contains("Forbidden") {
                            anyhow::bail!(
                                "GitHub API 访问被拒绝（可能触发了频率限制）。请稍后再试。"
                            );
                        }
                        return Err(err);
                    }
                }
            }
        }
    } else {
        // Standard git clone path (no subpath or non-GitHub URL)
        let (repo_dir, rev) = clone_to_cache(
            app,
            store,
            &parsed.clone_url,
            parsed.branch.as_deref(),
            cancel,
        )?;

        let copy_src = if let Some(subpath) = &parsed.subpath {
            let sub_src = repo_dir.join(subpath);
            if !sub_src.exists() {
                anyhow::bail!("subpath not found in repo: {:?}", sub_src);
            }
            ensure_installable_skill_dir(&sub_src)?;
            sub_src
        } else {
            // Repo root URL: detect multi-skill repos and ask user to pick one.
            let skill_count = count_skills_in_repo(&repo_dir);
            if skill_count >= 2 {
                anyhow::bail!(
                    "MULTI_SKILLS|该仓库包含多个 Skills，请复制具体 Skill 文件夹链接（例如 GitHub 的 /tree/<branch>/<skill-folder>），再导入。"
                );
            }
            ensure_installable_skill_dir(&repo_dir)?;
            repo_dir.clone()
        };

        copy_dir_recursive(&copy_src, &central_path)
            .with_context(|| format!("copy {:?} -> {:?}", copy_src, central_path))?;
        revision = rev;
    }
    // After download, prefer the name from SKILL.md over the derived name (fixes #28:
    // when subpath is "skills", the derived name collides with tool directory names).
    let (mut description, md_name) = match parse_skill_md(&central_path.join("SKILL.md")) {
        Some((n, d)) => (d, Some(n)),
        None => (None, None),
    };
    if !user_provided_name {
        if let Some(ref better_name) = md_name {
            if *better_name != name {
                let new_central = central_dir.join(better_name);
                if !new_central.exists() {
                    std::fs::rename(&central_path, &new_central).with_context(|| {
                        format!("rename {:?} -> {:?}", central_path, new_central)
                    })?;
                    name = better_name.clone();
                    central_path = new_central;
                }
                // Re-read description after rename (path changed)
                description = parse_skill_md(&central_path.join("SKILL.md")).and_then(|(_, d)| d);
            }
        }
    }

    let now = now_ms();
    let content_hash = hash_dir(&central_path).ok();

    let record = SkillRecord {
        id: Uuid::new_v4().to_string(),
        name,
        description,
        source_type: "git".to_string(),
        source_ref: Some(repo_url.to_string()),
        source_subpath: parsed.subpath.clone(),
        source_revision: Some(revision),
        central_path: central_path.to_string_lossy().to_string(),
        content_hash: content_hash.clone(),
        created_at: now,
        updated_at: now,
        last_sync_at: None,
        last_seen_at: now,
        status: "ok".to_string(),
    };

    store.upsert_skill(&record)?;

    Ok(InstallResult {
        skill_id: record.id,
        name: record.name,
        central_path,
        content_hash,
    })
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct PackageSourceRef {
    package: String,
    command: Option<String>,
}

fn package_source_ref(package: &str, command: Option<&str>) -> Result<String> {
    Ok(serde_json::to_string(&PackageSourceRef {
        package: package.trim().to_string(),
        command: command
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string),
    })?)
}

fn render_package_command(package: &str, command: Option<&str>, dest: &Path) -> String {
    let dest_str = dest.to_string_lossy();
    let package = package.trim();
    let template = command
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("npx --yes {package} {{dest}}"));
    template
        .replace("{package}", package)
        .replace("{dest}", dest_str.as_ref())
}

fn run_package_command(package: &str, command: Option<&str>, dest: &Path) -> Result<()> {
    std::fs::create_dir_all(dest).with_context(|| format!("create package output {:?}", dest))?;
    let rendered = render_package_command(package, command, dest);
    let mut cmd = if cfg!(target_os = "windows") {
        let mut command = Command::new("cmd");
        command.args(["/C", &rendered]);
        command
    } else {
        let mut command = Command::new("sh");
        command.args(["-c", &rendered]);
        command
    };
    let output = cmd
        .env("SKILLS_HUB_PACKAGE_DIR", dest)
        .env("SKILLS_HUB_PACKAGE_NAME", package)
        .output()
        .with_context(|| format!("run package command: {rendered}"))?;
    if !output.status.success() {
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!(
            "package command failed: {}\nstdout:\n{}\nstderr:\n{}",
            rendered,
            stdout.trim(),
            stderr.trim()
        );
    }
    Ok(())
}

fn resolve_single_generated_skill(
    output_dir: &Path,
    requested_subpath: Option<&str>,
) -> Result<(PathBuf, Option<String>)> {
    if let Some(subpath) = requested_subpath.filter(|value| !value.trim().is_empty()) {
        let source = output_dir.join(subpath);
        ensure_installable_skill_dir(&source)?;
        return Ok((source, Some(portable_skill_subpath(Path::new(subpath)))));
    }
    if is_skill_dir(output_dir) {
        return Ok((output_dir.to_path_buf(), Some(".".to_string())));
    }
    let candidates = collect_skill_dirs(output_dir);
    if candidates.is_empty() {
        anyhow::bail!(
            "No skills found from package command output: {:?}",
            output_dir
        );
    }
    if candidates.len() > 1 {
        anyhow::bail!(
            "MULTI_SKILLS|Package command generated multiple skills. Use a command that writes one skill, or add a specific output path."
        );
    }
    let source = candidates[0].clone();
    let rel = relative_skill_subpath(output_dir, &source)
        .context("package Skill directory is not under the package output")?;
    Ok((source, Some(rel)))
}

pub fn install_package_skill<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    store: &SkillStore,
    package: &str,
    command: Option<&str>,
    name: Option<String>,
) -> Result<InstallResult> {
    let package = package.trim();
    if package.is_empty() {
        anyhow::bail!("package name is required");
    }

    let output_dir = std::env::temp_dir().join(format!("skilldo-package-{}", Uuid::new_v4()));
    run_package_command(package, command, &output_dir)?;
    let (source_dir, source_subpath) = resolve_single_generated_skill(&output_dir, None)?;

    let (metadata_name, description) = extract_skill_info(&source_dir, &output_dir);
    let name = name
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or(metadata_name);

    let central_dir = resolve_central_repo_path(app, store)?;
    ensure_central_repo(&central_dir)?;
    let central_path = central_dir.join(&name);
    if central_path.exists() {
        let _ = std::fs::remove_dir_all(&output_dir);
        anyhow::bail!("skill already exists in central repo: {:?}", central_path);
    }
    copy_dir_recursive(&source_dir, &central_path)
        .with_context(|| format!("copy {:?} -> {:?}", source_dir, central_path))?;
    let _ = std::fs::remove_dir_all(&output_dir);

    let now = now_ms();
    let content_hash = compute_content_hash(&central_path);
    let record = SkillRecord {
        id: Uuid::new_v4().to_string(),
        name,
        description,
        source_type: "package".to_string(),
        source_ref: Some(package_source_ref(package, command)?),
        source_subpath,
        source_revision: None,
        central_path: central_path.to_string_lossy().to_string(),
        content_hash: content_hash.clone(),
        created_at: now,
        updated_at: now,
        last_sync_at: None,
        last_seen_at: now,
        status: "ok".to_string(),
    };
    store.upsert_skill(&record)?;

    Ok(InstallResult {
        skill_id: record.id,
        name: record.name,
        central_path,
        content_hash,
    })
}

/// CLI-friendly variant of [`install_package_skill`] that resolves the central
/// repo path without a Tauri runtime handle. Only for explicit installation.
pub fn install_package_skill_cli(
    store: &SkillStore,
    package: &str,
    command: Option<&str>,
    name: Option<String>,
) -> Result<InstallResult> {
    let package = package.trim();
    if package.is_empty() {
        anyhow::bail!("package name is required");
    }

    let output_dir = std::env::temp_dir().join(format!("skilldo-package-{}", Uuid::new_v4()));
    run_package_command(package, command, &output_dir)?;
    let (source_dir, source_subpath) = resolve_single_generated_skill(&output_dir, None)?;

    let (metadata_name, description) = extract_skill_info(&source_dir, &output_dir);
    let name = name
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or(metadata_name);

    let central_dir = resolve_central_repo_path_cli(store)?;
    ensure_central_repo(&central_dir)?;
    let central_path = central_dir.join(&name);
    if central_path.exists() {
        let _ = std::fs::remove_dir_all(&output_dir);
        anyhow::bail!("skill already exists in central repo: {:?}", central_path);
    }
    copy_dir_recursive(&source_dir, &central_path)
        .with_context(|| format!("copy {:?} -> {:?}", source_dir, central_path))?;
    let _ = std::fs::remove_dir_all(&output_dir);

    let now = now_ms();
    let content_hash = compute_content_hash(&central_path);
    let record = SkillRecord {
        id: Uuid::new_v4().to_string(),
        name,
        description,
        source_type: "package".to_string(),
        source_ref: Some(package_source_ref(package, command)?),
        source_subpath,
        source_revision: None,
        central_path: central_path.to_string_lossy().to_string(),
        content_hash: content_hash.clone(),
        created_at: now,
        updated_at: now,
        last_sync_at: None,
        last_seen_at: now,
        status: "ok".to_string(),
    };
    store.upsert_skill(&record)?;

    Ok(InstallResult {
        skill_id: record.id,
        name: record.name,
        central_path,
        content_hash,
    })
}

#[derive(Clone, Debug)]
struct ParsedGitSource {
    clone_url: String,
    branch: Option<String>,
    subpath: Option<String>,
}

fn parse_github_url(input: &str) -> ParsedGitSource {
    // Supports:
    // - https://github.com/owner/repo
    // - https://github.com/owner/repo.git
    // - https://github.com/owner/repo/tree/<branch>/<path>
    // - https://github.com/owner/repo/blob/<branch>/<path>
    let trimmed = input.trim().trim_end_matches('/');

    // Convenience: allow GitHub shorthand inputs like `owner/repo` (and `owner/repo/tree/<branch>/...`).
    // This keeps the UI friendly while still allowing local paths or other git remotes.
    let normalized = if trimmed.starts_with("https://github.com/") {
        trimmed.to_string()
    } else if trimmed.starts_with("http://github.com/") {
        trimmed.replacen("http://github.com/", "https://github.com/", 1)
    } else if trimmed.starts_with("github.com/") {
        format!("https://{}", trimmed)
    } else if looks_like_github_shorthand(trimmed) {
        format!("https://github.com/{}", trimmed)
    } else {
        trimmed.to_string()
    };

    let trimmed = normalized.trim_end_matches('/');
    let gh_prefix = "https://github.com/";
    if !trimmed.starts_with(gh_prefix) {
        return ParsedGitSource {
            clone_url: trimmed.to_string(),
            branch: None,
            subpath: None,
        };
    }

    let rest = &trimmed[gh_prefix.len()..];
    let parts: Vec<&str> = rest.split('/').collect();
    if parts.len() < 2 {
        return ParsedGitSource {
            clone_url: trimmed.to_string(),
            branch: None,
            subpath: None,
        };
    }

    let owner = parts[0];
    let mut repo = parts[1].to_string();
    if let Some(stripped) = repo.strip_suffix(".git") {
        repo = stripped.to_string();
    }
    let clone_url = format!("https://github.com/{}/{}.git", owner, repo);

    if parts.len() >= 4 && (parts[2] == "tree" || parts[2] == "blob") {
        let branch = Some(parts[3].to_string());
        let subpath = if parts.len() > 4 {
            Some(normalize_github_skill_subpath(&parts[4..].join("/")))
        } else {
            None
        };
        return ParsedGitSource {
            clone_url,
            branch,
            subpath,
        };
    }

    ParsedGitSource {
        clone_url,
        branch: None,
        subpath: None,
    }
}

fn normalize_github_skill_subpath(subpath: &str) -> String {
    let trimmed = subpath.trim_matches('/');
    if trimmed.eq_ignore_ascii_case("SKILL.md") {
        return ".".to_string();
    }
    trimmed
        .strip_suffix("/SKILL.md")
        .or_else(|| trimmed.strip_suffix("/skill.md"))
        .unwrap_or(trimmed)
        .to_string()
}

fn looks_like_github_shorthand(input: &str) -> bool {
    if input.is_empty() {
        return false;
    }
    if input.starts_with('/') || input.starts_with('~') || input.starts_with('.') {
        return false;
    }
    // Avoid scp-like ssh URLs (git@github.com:owner/repo) and any explicit schemes.
    if input.contains("://") || input.contains('@') || input.contains(':') {
        return false;
    }

    let parts: Vec<&str> = input.split('/').collect();
    if parts.len() < 2 {
        return false;
    }

    let owner = parts[0];
    let repo = parts[1];
    if owner.is_empty()
        || repo.is_empty()
        || owner == "."
        || owner == ".."
        || repo == "."
        || repo == ".."
    {
        return false;
    }

    let is_safe_segment = |s: &str| {
        s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
    };
    if !is_safe_segment(owner) || !is_safe_segment(repo.trim_end_matches(".git")) {
        return false;
    }

    // If there are more path parts, only accept the GitHub UI patterns we can parse.
    if parts.len() > 2 {
        matches!(parts[2], "tree" | "blob")
    } else {
        true
    }
}

fn now_ms() -> i64 {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::SystemTime::UNIX_EPOCH)
        .unwrap_or_default();
    now.as_millis() as i64
}

fn derive_name_from_repo_url(repo_url: &str) -> String {
    let path = Path::new(repo_url);
    let leaf = if !repo_url.contains("://")
        && (path.has_root() || (cfg!(windows) && repo_url.contains('\\')))
    {
        path.file_name().and_then(|name| name.to_str())
    } else {
        // A bare SCP-style location has no slash between the host and repo.
        let location = if !repo_url.contains("://") {
            repo_url
                .split_once(':')
                .filter(|(host, _)| !host.contains('/'))
                .map_or(repo_url, |(_, location)| location)
        } else {
            repo_url
        };
        location.trim_end_matches('/').rsplit('/').next()
    };
    let leaf = leaf.unwrap_or_default();
    let name = leaf.strip_suffix(".git").unwrap_or(leaf);
    if name.is_empty() || matches!(name, "." | "..") {
        "skill".to_string()
    } else {
        name.to_string()
    }
}

/// Scan base directories used for skill discovery.
const SKILL_SCAN_BASES: [&str; 5] = [
    "skills",
    "skills/.curated",
    "skills/.experimental",
    "skills/.system",
    ".claude/skills",
];

/// Check if a directory is a valid skill (has SKILL.md or is under .claude/skills/).
fn is_skill_dir(p: &Path) -> bool {
    p.is_dir() && (p.join("SKILL.md").exists() || is_claude_skill_dir(p))
}

fn ensure_installable_skill_dir(p: &Path) -> Result<()> {
    if is_skill_dir(p) {
        Ok(())
    } else {
        anyhow::bail!(
            "SKILL_INVALID|missing_skill_md|该路径不是有效 Skill 目录：未找到 SKILL.md。请粘贴具体 Skill 文件夹链接。"
        );
    }
}

fn validate_remote_update_source(path: &Path) -> Result<()> {
    if is_skill_dir(path) {
        Ok(())
    } else {
        anyhow::bail!(
            "source skill path is missing or invalid in the remote revision: {:?}",
            path
        );
    }
}

/// Check if a directory is a Claude plugin skill (under .claude/skills/ without SKILL.md).
fn is_claude_skill_dir(p: &Path) -> bool {
    // A directory under .claude/skills/ is treated as a valid skill even without SKILL.md
    if let Some(parent) = p.parent() {
        let parent_str = parent.to_string_lossy();
        if parent_str.ends_with(".claude/skills") || parent_str.ends_with(".claude\\skills") {
            return p.is_dir();
        }
    }
    false
}

/// Try to read the description for a skill from .claude-plugin/plugin.json.
fn read_plugin_description(repo_dir: &Path) -> Option<String> {
    let plugin_json = repo_dir.join(".claude-plugin/plugin.json");
    if !plugin_json.exists() {
        return None;
    }
    let content = std::fs::read_to_string(&plugin_json).ok()?;
    let json: serde_json::Value = serde_json::from_str(&content).ok()?;
    json.get("description")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
}

/// Extract name and description for a skill directory.
/// Prefers SKILL.md frontmatter; falls back to folder name + plugin.json description.
fn extract_skill_info(skill_dir: &Path, repo_dir: &Path) -> (String, Option<String>) {
    let skill_md = skill_dir.join("SKILL.md");
    if skill_md.exists() {
        if let Some((name, desc)) = parse_skill_md(&skill_md) {
            return (name, desc);
        }
    }
    // Fallback: folder name + optional plugin.json description
    let name = skill_dir
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .to_string();
    let desc = read_plugin_description(repo_dir);
    (name, desc)
}

fn is_hidden_dir_name(name: &str) -> bool {
    name.starts_with('.')
}

fn is_known_root_scan_dir(name: &str) -> bool {
    SKILL_SCAN_BASES
        .iter()
        .filter_map(|base| base.split('/').next())
        .any(|base| base == name)
}

fn is_skill_container_dir_name(name: &str) -> bool {
    let normalized = name.to_ascii_lowercase();
    normalized.contains("skill")
}

fn push_skill_dirs_from_base(out: &mut Vec<PathBuf>, base_dir: &Path) {
    if let Ok(rd) = std::fs::read_dir(base_dir) {
        for entry in rd.flatten() {
            let p = entry.path();
            if is_skill_dir(&p) {
                out.push(p);
            }
        }
    }
}

fn collect_skill_dirs(repo_dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();

    // 1) Fast path: known skill locations such as skills/* and .claude/skills/*.
    for base in SKILL_SCAN_BASES {
        push_skill_dirs_from_base(&mut out, &repo_dir.join(base));
    }

    // 2) Root-level skills: repo/my-skill/SKILL.md.
    // 3) Root-level skill containers: repo/*skill*/my-skill/SKILL.md.
    if let Ok(rd) = std::fs::read_dir(repo_dir) {
        for entry in rd.flatten() {
            let p = entry.path();
            if !p.is_dir() {
                continue;
            }
            let dir_name = entry.file_name();
            let dir_name = dir_name.to_string_lossy();
            if is_hidden_dir_name(&dir_name) || is_known_root_scan_dir(&dir_name) {
                continue;
            }
            if p.join("SKILL.md").exists() {
                out.push(p);
            } else if is_skill_container_dir_name(&dir_name) {
                push_skill_dirs_from_base(&mut out, &p);
            }
        }
    }

    out.sort();
    out.dedup();
    out
}

fn portable_skill_subpath(path: &Path) -> String {
    #[cfg(windows)]
    {
        path.to_string_lossy().replace('\\', "/")
    }
    #[cfg(not(windows))]
    {
        path.to_string_lossy().into_owned()
    }
}

fn relative_skill_subpath(base: &Path, path: &Path) -> Option<String> {
    path.strip_prefix(base).ok().map(portable_skill_subpath)
}

/// Scan all skill candidates in a repo directory, returning (name, relative_subpath) pairs.
#[cfg(test)]
fn scan_skill_candidates_in_dir(repo_dir: &Path) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for p in collect_skill_dirs(repo_dir) {
        let (name, _) = extract_skill_info(&p, repo_dir);
        let Some(rel) = relative_skill_subpath(repo_dir, &p) else {
            continue;
        };
        out.push((name, rel));
    }
    out
}

/// Count skill directories in a repo: checks both `skills/*` and root-level subdirectories.
fn count_skills_in_repo(repo_dir: &Path) -> usize {
    collect_skill_dirs(repo_dir).len()
}

fn compute_content_hash(path: &Path) -> Option<String> {
    if should_compute_content_hash() {
        hash_dir(path).ok()
    } else {
        None
    }
}

fn should_compute_content_hash() -> bool {
    if cfg!(debug_assertions) {
        return true;
    }
    std::env::var("SKILLS_HUB_COMPUTE_HASH")
        .ok()
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false)
}

pub struct UpdateResult {
    pub changed: bool,
    pub skill_id: String,
    pub name: String,
    #[allow(dead_code)]
    pub central_path: PathBuf,
    pub content_hash: Option<String>,
    pub source_revision: Option<String>,
    pub updated_targets: Vec<String>,
}

pub struct PublishResult {
    pub skill_id: String,
    pub name: String,
    pub commit: Option<String>,
    pub pushed: bool,
}

pub struct UpdateCheckResult {
    pub skill_id: String,
    pub name: String,
    pub checkable: bool,
    pub has_update: bool,
    pub has_local_changes: bool,
    pub current_revision: Option<String>,
    pub latest_revision: Option<String>,
    pub current_hash: Option<String>,
    pub latest_hash: Option<String>,
    pub message: Option<String>,
}

pub fn check_managed_skill_update<R: tauri::Runtime>(
    _app: &tauri::AppHandle<R>,
    store: &SkillStore,
    skill_id: &str,
) -> Result<UpdateCheckResult> {
    check_managed_skill_update_cli(store, skill_id)
}

pub fn check_all_managed_skill_updates<R: tauri::Runtime>(
    _app: &tauri::AppHandle<R>,
    store: &SkillStore,
) -> Result<Vec<UpdateCheckResult>> {
    Ok(store
        .list_skills()?
        .iter()
        .map(|record| check_record(store, record))
        .collect())
}

pub fn check_managed_skill_update_cli(
    store: &SkillStore,
    skill_id: &str,
) -> Result<UpdateCheckResult> {
    let record = store
        .get_skill_by_id(skill_id)?
        .context("skill not found")?;
    Ok(check_record(store, &record))
}

fn check_record(store: &SkillStore, record: &SkillRecord) -> UpdateCheckResult {
    match prepare_update(store, record, false) {
        Ok(prepared) => prepared.check,
        Err(error) => {
            let message = error.to_string();
            UpdateCheckResult {
                skill_id: record.id.clone(),
                name: record.name.clone(),
                checkable: false,
                has_update: false,
                has_local_changes: message.starts_with("UPDATE_DIRTY|"),
                current_revision: record.source_revision.clone(),
                latest_revision: None,
                current_hash: None,
                latest_hash: None,
                message: Some(message),
            }
        }
    }
}

// Publishing is the only operation which may inspect an upstream for a dirty central copy.
pub(super) fn check_publish_revision(
    store: &SkillStore,
    record: &SkillRecord,
) -> Result<UpdateCheckResult> {
    Ok(prepare_update(store, record, true)?.check)
}

pub fn update_managed_skill_from_source<R: tauri::Runtime>(
    _app: &tauri::AppHandle<R>,
    store: &SkillStore,
    skill_id: &str,
) -> Result<UpdateResult> {
    update_managed_skill_from_source_cli(store, skill_id)
}

struct PreparedUpdate {
    check: UpdateCheckResult,
    source: PathBuf,
    _staging: Option<GitRestoreStaging>,
}

fn verify_ordinary_tree(path: &Path, central: bool) -> Result<()> {
    if !path.is_absolute() || super::registry::directory_state(path) != "ready" {
        anyhow::bail!(
            "UPDATE_PATH|Directory is linked, missing, or inaccessible; update it manually"
        );
    }
    if central
        && path
            .ancestors()
            .any(|p| std::fs::symlink_metadata(p.join(".git")).is_ok())
    {
        anyhow::bail!(
            "UPDATE_WORKTREE|Developer checkouts must be updated in their own repository"
        );
    }
    for entry in walkdir::WalkDir::new(path).follow_links(false) {
        let entry = entry.context("UPDATE_PATH|Cannot inspect the Skill directory")?;
        if entry.file_name().eq_ignore_ascii_case(".git") {
            anyhow::bail!("UPDATE_WORKTREE|Update would replace a Git working tree");
        }
        let meta = std::fs::symlink_metadata(entry.path())
            .context("UPDATE_PATH|Unreadable Skill entry")?;
        if super::registry::linked(&meta) || !(meta.is_dir() || meta.is_file()) {
            anyhow::bail!("UPDATE_PATH|Cannot safely replace links or special files");
        }
    }
    Ok(())
}

fn update_git_source(store: &SkillStore, record: &SkillRecord) -> Result<ParsedGitSource> {
    let raw = record
        .source_ref
        .as_deref()
        .context("UPDATE_SOURCE|Missing Git source")?;
    let mut parsed = parse_github_url(raw);
    let remote = &parsed.clone_url;
    if remote.trim().is_empty()
        || raw.chars().any(char::is_control)
        || (!Path::new(remote).is_absolute()
            && !remote.starts_with("file://")
            && super::registry::repository_id(remote).is_none())
    {
        anyhow::bail!("UPDATE_SOURCE|Unverified Git source");
    }
    if let Some(origin) = store.get_skill_origin(&record.id)? {
        if origin.manual_override && origin.update_strategy != "git_pull" {
            anyhow::bail!("UPDATE_MANUAL|Manual source override; verify the Git source first");
        }
        if let Some(branch) = origin.branch {
            if parsed
                .branch
                .as_ref()
                .is_some_and(|selected| *selected != branch)
            {
                anyhow::bail!("UPDATE_SOURCE|Conflicting Git branches");
            }
            parsed.branch = Some(branch);
        }
    }
    if let Some(stored) = record.source_subpath.as_deref() {
        if parsed
            .subpath
            .as_deref()
            .is_some_and(|embedded| embedded != stored)
        {
            anyhow::bail!("UPDATE_SOURCE|Git source and saved subpath disagree");
        }
        parsed.subpath = Some(stored.to_string());
    }
    parsed.subpath = parsed.subpath.filter(|path| path != ".");
    if parsed
        .subpath
        .as_deref()
        .is_some_and(|p| !p.split('/').all(portable_git_component))
    {
        anyhow::bail!("UPDATE_SOURCE|Invalid Git subpath");
    }
    Ok(parsed)
}

fn materialize_update_tree(
    repo: &git2::Repository,
    revision: git2::Oid,
    subpath: Option<&str>,
    directory: &Path,
) -> Result<git2::Oid> {
    let root = repo.find_commit(revision)?.tree()?;
    let tree = match subpath {
        Some(path) => repo.find_tree(root.get_path(Path::new(path))?.id())?,
        None => root,
    };
    write_pinned_git_tree(repo, &tree, directory)?;
    validate_remote_update_source(directory)?;
    Ok(tree.id())
}

fn prepare_update(
    store: &SkillStore,
    record: &SkillRecord,
    for_publish: bool,
) -> Result<PreparedUpdate> {
    use super::content_hash::profile_content_digest;
    use super::git_fetcher::{fetch_update_commits, full_git_revision};

    match record.source_type.as_str() {
        "git" | "local" => {}
        "package" => anyhow::bail!("PACKAGE_MANUAL|Review and reinstall this generator manually; saved commands are never run"),
        _ => anyhow::bail!("UPDATE_SOURCE|Unverified source; automatic update disabled"),
    }
    let central = Path::new(&record.central_path);
    verify_ordinary_tree(central, true)?;
    ensure_installable_skill_dir(central)?;
    let current = hash_dir(central).context("UPDATE_PATH|Cannot read current content")?;
    let baseline = record.content_hash.as_deref();
    let dirty = baseline.is_some_and(|hash| !hash.eq_ignore_ascii_case(&current));
    if dirty && !for_publish {
        anyhow::bail!("UPDATE_DIRTY|Local changes detected; central copy was not replaced");
    }
    let (source, latest_revision, changed, staging) = if record.source_type == "git" {
        let parsed = update_git_source(store, record)?;
        let revision = record
            .source_revision
            .as_deref()
            .and_then(full_git_revision)
            .context("UPDATE_BASELINE|Missing verified Git revision")?;
        if !baseline
            .is_some_and(|hash| hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            anyhow::bail!("UPDATE_BASELINE|Missing verified Git content hash");
        }
        let root = resolve_central_repo_path_cli(store)?;
        if central.parent().and_then(|p| p.canonicalize().ok())
            != Some(
                root.canonicalize()
                    .context("UPDATE_PATH|Central root unavailable")?,
            )
        {
            anyhow::bail!("UPDATE_PATH|Skill is outside the configured central directory");
        }
        let staging = GitRestoreStaging::create(&std::env::temp_dir())?;
        let (repo, latest) = fetch_update_commits(
            &parsed.clone_url,
            &staging.0.join("git"),
            revision,
            parsed.branch.as_deref(),
        )
        .map_err(|_| {
            anyhow::anyhow!("UPDATE_FETCH|Could not verify the installed revision and upstream tip")
        })?;
        let previous = staging.0.join("previous");
        let source = staging.0.join("latest");
        let old_tree =
            materialize_update_tree(&repo, revision, parsed.subpath.as_deref(), &previous)
                .map_err(|_| {
                    anyhow::anyhow!(
                        "UPDATE_BASELINE|No valid Skill at this exact Git revision and subpath"
                    )
                })?;
        // Older root installs copied the cache marker alongside the checkout.
        let marker = central.join(".skilldo-cache.json");
        if marker.is_file() && !previous.join(".skilldo-cache.json").exists() {
            let meta = serde_json::from_slice::<RepoCacheMeta>(&std::fs::read(&marker)?)?;
            if meta.head.as_deref().and_then(full_git_revision) != Some(revision) {
                anyhow::bail!(
                    "UPDATE_BASELINE|Git cache metadata does not match the recorded revision"
                );
            }
            std::fs::copy(marker, previous.join(".skilldo-cache.json"))?;
        }
        if !dirty && profile_content_digest(&previous)? != profile_content_digest(central)? {
            anyhow::bail!("UPDATE_BASELINE|Installed content does not match the exact Git source");
        }
        let new_tree = materialize_update_tree(&repo, latest, parsed.subpath.as_deref(), &source)
            .map_err(|_| {
            anyhow::anyhow!("UPDATE_SOURCE|No valid Skill at the exact upstream subpath")
        })?;
        (
            source,
            Some(latest.to_string()),
            old_tree != new_tree,
            Some(staging),
        )
    } else {
        let source = PathBuf::from(
            record
                .source_ref
                .as_deref()
                .context("UPDATE_SOURCE|Missing local path")?,
        );
        if !source.is_absolute() || super::registry::directory_state(&source) != "ready" {
            anyhow::bail!("UPDATE_PATH|Local source is missing or redirected");
        }
        let source = source.canonicalize()?;
        let dest = central.canonicalize()?;
        if source.starts_with(&dest) || dest.starts_with(&source) {
            anyhow::bail!("UPDATE_PATH|Local source overlaps the central copy");
        }
        ensure_installable_skill_dir(&source)?;
        let changed = profile_content_digest(&source)? != profile_content_digest(central)?;
        (source, None, changed, None)
    };
    let latest = hash_dir(&source).context("UPDATE_PATH|Cannot read upstream content")?;
    Ok(PreparedUpdate {
        check: UpdateCheckResult {
            skill_id: record.id.clone(),
            name: record.name.clone(),
            checkable: true,
            has_update: changed,
            has_local_changes: dirty,
            current_revision: record.source_revision.clone(),
            latest_revision,
            current_hash: Some(current),
            latest_hash: Some(latest),
            message: None,
        },
        source,
        _staging: staging,
    })
}

pub fn publish_managed_skill_to_remote<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    store: &SkillStore,
    skill_id: &str,
    message: Option<&str>,
) -> Result<PublishResult> {
    let record = store
        .get_skill_by_id(skill_id)?
        .ok_or_else(|| anyhow::anyhow!("skill not found"))?;

    if record.source_type != "git" {
        anyhow::bail!("only Git skills can be pushed");
    }

    let repo_url = record
        .source_ref
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("missing source_ref for git skill"))?;
    let parsed = parse_github_url(repo_url);
    let central_path = PathBuf::from(&record.central_path);
    if !central_path.exists() {
        anyhow::bail!("central path not found: {:?}", central_path);
    }

    let (repo_dir, _) = if let Some(subpath) = record.source_subpath.as_deref() {
        clone_to_cache_subpath(
            app,
            store,
            &parsed.clone_url,
            parsed.branch.as_deref(),
            subpath,
            None,
        )?
    } else {
        clone_to_cache(
            app,
            store,
            &parsed.clone_url,
            parsed.branch.as_deref(),
            None,
        )?
    };

    let target_path = record
        .source_subpath
        .as_deref()
        .or(parsed.subpath.as_deref())
        .map(|subpath| repo_dir.join(subpath))
        .unwrap_or_else(|| repo_dir.clone());
    replace_dir_contents_preserving_git(&central_path, &target_path)
        .with_context(|| format!("copy {:?} -> {:?}", central_path, target_path))?;

    let commit_message = message
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("Update skill {}", record.name));
    let publish = commit_all_and_push(&repo_dir, parsed.branch.as_deref(), &commit_message)?;

    Ok(PublishResult {
        skill_id: record.id,
        name: record.name,
        commit: publish.commit,
        pushed: publish.pushed,
    })
}

fn replace_dir_contents_preserving_git(source: &Path, target: &Path) -> Result<()> {
    std::fs::create_dir_all(target).with_context(|| format!("create target dir {:?}", target))?;
    for entry in
        std::fs::read_dir(target).with_context(|| format!("read target dir {:?}", target))?
    {
        let entry = entry?;
        let path = entry.path();
        if path.file_name().is_some_and(|name| name == ".git") {
            continue;
        }
        if path.is_dir() {
            std::fs::remove_dir_all(&path).with_context(|| format!("remove dir {:?}", path))?;
        } else {
            std::fs::remove_file(&path).with_context(|| format!("remove file {:?}", path))?;
        }
    }
    copy_dir_recursive(source, target)
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct GitSkillCandidate {
    pub name: String,
    pub description: Option<String>,
    pub subpath: String,
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct LocalSkillCandidate {
    pub name: String,
    pub description: Option<String>,
    pub subpath: String,
    pub valid: bool,
    pub reason: Option<String>,
}

pub fn list_git_skills<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    store: &SkillStore,
    repo_url: &str,
) -> Result<Vec<GitSkillCandidate>> {
    let parsed = parse_github_url(repo_url);
    let (repo_dir, _rev) = clone_to_cache(
        app,
        store,
        &parsed.clone_url,
        parsed.branch.as_deref(),
        None,
    )?;

    let mut out: Vec<GitSkillCandidate> = Vec::new();

    // If user provided a folder URL, treat it as a single candidate.
    if let Some(subpath) = &parsed.subpath {
        let dir = repo_dir.join(subpath);
        if dir.is_dir() && (dir.join("SKILL.md").exists() || is_claude_skill_dir(&dir)) {
            let (name, desc) = extract_skill_info(&dir, &repo_dir);
            out.push(GitSkillCandidate {
                name,
                description: desc,
                subpath: subpath.to_string(),
            });
        } else if dir.is_dir() {
            for p in collect_skill_dirs(&dir) {
                let (name, desc) = extract_skill_info(&p, &repo_dir);
                let Some(rel) = relative_skill_subpath(&repo_dir, &p) else {
                    continue;
                };
                out.push(GitSkillCandidate {
                    name,
                    description: desc,
                    subpath: rel,
                });
            }
        }
        out.sort_by(|a, b| a.name.cmp(&b.name));
        out.dedup_by(|a, b| a.subpath == b.subpath);
        return Ok(out);
    }

    // Root-level skill
    let root_skill = repo_dir.join("SKILL.md");
    if root_skill.exists() {
        let (name, desc) = parse_skill_md(&root_skill).unwrap_or(("root-skill".to_string(), None));
        out.push(GitSkillCandidate {
            name,
            description: desc,
            subpath: ".".to_string(),
        });
    }

    for p in collect_skill_dirs(&repo_dir) {
        let (name, desc) = extract_skill_info(&p, &repo_dir);
        let Some(rel) = relative_skill_subpath(&repo_dir, &p) else {
            continue;
        };
        out.push(GitSkillCandidate {
            name,
            description: desc,
            subpath: rel,
        });
    }

    out.sort_by(|a, b| a.name.cmp(&b.name));
    out.dedup_by(|a, b| a.subpath == b.subpath);

    Ok(out)
}

pub fn list_local_skills(base_path: &Path) -> Result<Vec<LocalSkillCandidate>> {
    if !base_path.exists() {
        anyhow::bail!("source path not found: {:?}", base_path);
    }

    let mut out: Vec<LocalSkillCandidate> = Vec::new();

    let root_skill = base_path.join("SKILL.md");
    if root_skill.exists() {
        match parse_skill_md_with_reason(&root_skill) {
            Ok((name, desc)) => {
                out.push(LocalSkillCandidate {
                    name,
                    description: desc,
                    subpath: ".".to_string(),
                    valid: true,
                    reason: None,
                });
            }
            Err(reason) => {
                let fallback_name = base_path
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .to_string();
                out.push(LocalSkillCandidate {
                    name: if fallback_name.is_empty() {
                        "root-skill".to_string()
                    } else {
                        fallback_name
                    },
                    description: None,
                    subpath: ".".to_string(),
                    valid: false,
                    reason: Some(reason.to_string()),
                });
            }
        }
    }

    for base in SKILL_SCAN_BASES {
        let base_dir = base_path.join(base);
        if !base_dir.exists() {
            continue;
        }
        if let Ok(rd) = std::fs::read_dir(&base_dir) {
            for entry in rd.flatten() {
                let p = entry.path();
                if !p.is_dir() {
                    continue;
                }
                let skill_md = p.join("SKILL.md");
                let Some(rel) = relative_skill_subpath(base_path, &p) else {
                    continue;
                };
                if skill_md.exists() {
                    match parse_skill_md_with_reason(&skill_md) {
                        Ok((name, desc)) => {
                            out.push(LocalSkillCandidate {
                                name,
                                description: desc,
                                subpath: rel,
                                valid: true,
                                reason: None,
                            });
                        }
                        Err(reason) => {
                            out.push(LocalSkillCandidate {
                                name: p
                                    .file_name()
                                    .unwrap_or_default()
                                    .to_string_lossy()
                                    .to_string(),
                                description: None,
                                subpath: rel,
                                valid: false,
                                reason: Some(reason.to_string()),
                            });
                        }
                    }
                } else if is_claude_skill_dir(&p) {
                    // .claude/skills/* directories are valid without SKILL.md
                    let name = p
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .to_string();
                    let desc = read_plugin_description(base_path);
                    out.push(LocalSkillCandidate {
                        name,
                        description: desc,
                        subpath: rel,
                        valid: true,
                        reason: None,
                    });
                } else {
                    out.push(LocalSkillCandidate {
                        name: p
                            .file_name()
                            .unwrap_or_default()
                            .to_string_lossy()
                            .to_string(),
                        description: None,
                        subpath: rel,
                        valid: false,
                        reason: Some("missing_skill_md".to_string()),
                    });
                }
            }
        }
    }

    out.sort_by(|a, b| a.name.cmp(&b.name));
    out.dedup_by(|a, b| a.subpath == b.subpath);

    Ok(out)
}

pub fn install_git_skill_from_selection<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    store: &SkillStore,
    repo_url: &str,
    subpath: &str,
    name: Option<String>,
) -> Result<InstallResult> {
    let parsed = parse_github_url(repo_url);
    let user_provided_name = name.is_some();
    let mut display_name = name.unwrap_or_else(|| {
        if subpath == "." {
            derive_name_from_repo_url(&parsed.clone_url)
        } else {
            Path::new(subpath)
                .file_name()
                .map(|part| part.to_string_lossy().into_owned())
                .unwrap_or_else(|| derive_name_from_repo_url(&parsed.clone_url))
        }
    });

    let central_dir = resolve_central_repo_path(app, store)?;
    ensure_central_repo(&central_dir)?;
    let mut central_path = central_dir.join(&display_name);
    if central_path.exists() {
        anyhow::bail!("skill already exists in central repo: {:?}", central_path);
    }

    let (repo_dir, revision) = clone_to_cache(
        app,
        store,
        &parsed.clone_url,
        parsed.branch.as_deref(),
        None,
    )?;

    let copy_src = if subpath == "." {
        repo_dir.clone()
    } else {
        repo_dir.join(subpath)
    };
    if !copy_src.exists() {
        anyhow::bail!("path not found in repo: {:?}", copy_src);
    }
    ensure_installable_skill_dir(&copy_src)?;

    copy_dir_recursive(&copy_src, &central_path)
        .with_context(|| format!("copy {:?} -> {:?}", copy_src, central_path))?;

    // Prefer name from SKILL.md over derived name (fixes #28).
    let (mut description, md_name) = match parse_skill_md(&central_path.join("SKILL.md")) {
        Some((n, d)) => (d, Some(n)),
        None => (None, None),
    };
    if !user_provided_name {
        if let Some(ref better_name) = md_name {
            if *better_name != display_name {
                let new_central = central_dir.join(better_name);
                if !new_central.exists() {
                    std::fs::rename(&central_path, &new_central).with_context(|| {
                        format!("rename {:?} -> {:?}", central_path, new_central)
                    })?;
                    display_name = better_name.clone();
                    central_path = new_central;
                    description =
                        parse_skill_md(&central_path.join("SKILL.md")).and_then(|(_, d)| d);
                }
            }
        }
    }

    let now = now_ms();
    let content_hash = hash_dir(&central_path).ok();
    let source_subpath = if subpath == "." {
        None
    } else {
        Some(portable_skill_subpath(Path::new(subpath)))
    };
    let record = SkillRecord {
        id: Uuid::new_v4().to_string(),
        name: display_name,
        description,
        source_type: "git".to_string(),
        source_ref: Some(repo_url.to_string()),
        source_subpath,
        source_revision: Some(revision),
        central_path: central_path.to_string_lossy().to_string(),
        content_hash: content_hash.clone(),
        created_at: now,
        updated_at: now,
        last_sync_at: None,
        last_seen_at: now,
        status: "ok".to_string(),
    };
    store.upsert_skill(&record)?;

    Ok(InstallResult {
        skill_id: record.id,
        name: record.name,
        central_path,
        content_hash,
    })
}

pub fn install_local_skill_from_selection<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    store: &SkillStore,
    base_path: &Path,
    subpath: &str,
    name: Option<String>,
) -> Result<InstallResult> {
    if !base_path.exists() {
        anyhow::bail!("source path not found: {:?}", base_path);
    }

    let selected_dir = if subpath == "." {
        base_path.to_path_buf()
    } else {
        base_path.join(subpath)
    };
    if !selected_dir.exists() {
        anyhow::bail!("source path not found: {:?}", selected_dir);
    }

    let skill_md = selected_dir.join("SKILL.md");
    if !skill_md.exists() {
        anyhow::bail!("SKILL_INVALID|missing_skill_md");
    }
    let (parsed_name, _desc) = parse_skill_md_with_reason(&skill_md)
        .map_err(|reason| anyhow::anyhow!("SKILL_INVALID|{}", reason))?;

    let display_name = name.unwrap_or(parsed_name);

    install_local_skill(app, store, &selected_dir, Some(display_name))
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct RepoCacheMeta {
    last_fetched_ms: i64,
    head: Option<String>,
}

static GIT_CACHE_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

fn clone_to_cache<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    store: &SkillStore,
    clone_url: &str,
    branch: Option<&str>,
    cancel: Option<&CancelToken>,
) -> Result<(PathBuf, String)> {
    let started = std::time::Instant::now();
    let cache_dir = app
        .path()
        .app_cache_dir()
        .context("failed to resolve app cache dir")?;
    let cache_root = cache_dir.join(super::config::GIT_CACHE_DIR_NAME);
    std::fs::create_dir_all(&cache_root)
        .with_context(|| format!("failed to create cache dir {:?}", cache_root))?;

    let repo_dir = cache_root.join(repo_cache_key(clone_url, branch, None));
    let meta_path = repo_dir.join(".skilldo-cache.json");

    let lock = GIT_CACHE_LOCK.get_or_init(|| Mutex::new(()));
    let _guard = lock.lock().unwrap_or_else(|err| err.into_inner());

    if repo_dir.join(".git").exists() {
        if let Ok(meta) = std::fs::read_to_string(&meta_path) {
            if let Ok(meta) = serde_json::from_str::<RepoCacheMeta>(&meta) {
                if let Some(head) = meta.head {
                    let ttl_ms = get_git_cache_ttl_secs(store).saturating_mul(1000);
                    if ttl_ms > 0 && now_ms().saturating_sub(meta.last_fetched_ms) < ttl_ms {
                        log::info!(
                            "[installer] git cache hit (fresh) {}s url={} branch={:?} repo_dir={:?}",
                            started.elapsed().as_secs_f32(),
                            clone_url,
                            branch,
                            repo_dir
                        );
                        return Ok((repo_dir, head));
                    }
                }
            }
        }
    }

    log::info!(
        "[installer] git cache miss/stale; fetching {} url={} branch={:?} repo_dir={:?}",
        started.elapsed().as_secs_f32(),
        clone_url,
        branch,
        repo_dir
    );

    let rev = match clone_or_pull(clone_url, &repo_dir, branch, cancel) {
        Ok(rev) => rev,
        Err(err) => {
            // If cache got corrupted, retry once from a clean state.
            if repo_dir.exists() {
                let _ = std::fs::remove_dir_all(&repo_dir);
            }
            match clone_or_pull(clone_url, &repo_dir, branch, cancel) {
                Ok(head) => head,
                Err(retry_err) => {
                    // Clean up empty directory on retry failure too
                    if repo_dir.exists() {
                        let _ = std::fs::remove_dir_all(&repo_dir);
                    }
                    return Err(retry_err).context(format!("{:#}", err));
                }
            }
        }
    };

    let _ = std::fs::write(
        &meta_path,
        serde_json::to_string(&RepoCacheMeta {
            last_fetched_ms: now_ms(),
            head: Some(rev.clone()),
        })
        .unwrap_or_else(|_| "{}".to_string()),
    );

    log::info!(
        "[installer] git cache ready {}s url={} branch={:?} head={}",
        started.elapsed().as_secs_f32(),
        clone_url,
        branch,
        rev
    );
    Ok((repo_dir, rev))
}

fn clone_to_cache_subpath<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    store: &SkillStore,
    clone_url: &str,
    branch: Option<&str>,
    subpath: &str,
    cancel: Option<&CancelToken>,
) -> Result<(PathBuf, String)> {
    let started = std::time::Instant::now();
    let cache_dir = app
        .path()
        .app_cache_dir()
        .context("failed to resolve app cache dir")?;
    let cache_root = cache_dir.join(super::config::GIT_CACHE_DIR_NAME);
    std::fs::create_dir_all(&cache_root)
        .with_context(|| format!("failed to create cache dir {:?}", cache_root))?;

    let repo_dir = cache_root.join(repo_cache_key(clone_url, branch, Some(subpath)));
    let meta_path = repo_dir.join(".skilldo-cache.json");

    let lock = GIT_CACHE_LOCK.get_or_init(|| Mutex::new(()));
    let _guard = lock.lock().unwrap_or_else(|err| err.into_inner());

    if repo_dir.join(".git").exists() {
        if let Ok(meta) = std::fs::read_to_string(&meta_path) {
            if let Ok(meta) = serde_json::from_str::<RepoCacheMeta>(&meta) {
                if let Some(head) = meta.head {
                    let ttl_ms = get_git_cache_ttl_secs(store).saturating_mul(1000);
                    if ttl_ms > 0 && now_ms().saturating_sub(meta.last_fetched_ms) < ttl_ms {
                        log::info!(
                            "[installer] sparse git cache hit (fresh) {}s url={} branch={:?} subpath={} repo_dir={:?}",
                            started.elapsed().as_secs_f32(),
                            clone_url,
                            branch,
                            subpath,
                            repo_dir
                        );
                        return Ok((repo_dir, head));
                    }
                }
            }
        }
    }

    log::info!(
        "[installer] sparse git cache miss/stale; fetching {} url={} branch={:?} subpath={} repo_dir={:?}",
        started.elapsed().as_secs_f32(),
        clone_url,
        branch,
        subpath,
        repo_dir
    );

    let rev = match clone_or_pull_sparse(clone_url, &repo_dir, branch, subpath, cancel) {
        Ok(rev) => rev,
        Err(err) => {
            if repo_dir.exists() {
                let _ = std::fs::remove_dir_all(&repo_dir);
            }
            clone_or_pull_sparse(clone_url, &repo_dir, branch, subpath, cancel)
                .with_context(|| format!("{:#}", err))?
        }
    };

    let _ = std::fs::write(
        &meta_path,
        serde_json::to_string(&RepoCacheMeta {
            last_fetched_ms: now_ms(),
            head: Some(rev.clone()),
        })
        .unwrap_or_else(|_| "{}".to_string()),
    );

    log::info!(
        "[installer] sparse git cache ready {}s url={} branch={:?} subpath={} head={}",
        started.elapsed().as_secs_f32(),
        clone_url,
        branch,
        subpath,
        rev
    );
    Ok((repo_dir, rev))
}

fn repo_cache_key(clone_url: &str, branch: Option<&str>, subpath: Option<&str>) -> String {
    use sha2::Digest;
    let mut hasher = sha2::Sha256::new();
    hasher.update(clone_url.as_bytes());
    hasher.update(b"\n");
    if let Some(b) = branch {
        hasher.update(b.as_bytes());
    }
    hasher.update(b"\n");
    if let Some(s) = subpath {
        hasher.update(s.as_bytes());
    }
    hex::encode(hasher.finalize())
}

/// Backfill description for skills from SKILL.md.
pub fn backfill_skill_descriptions(store: &SkillStore) {
    let skills = match store.list_skills() {
        Ok(s) => s,
        Err(_) => return,
    };
    for skill in skills {
        let central = std::path::Path::new(&skill.central_path);
        let skill_md = central.join("SKILL.md");
        if let Some((_, Some(desc))) = parse_skill_md(&skill_md) {
            if skill.description.as_deref() != Some(desc.as_str()) {
                let _ = store.update_skill_description(&skill.id, Some(&desc));
            }
        }
    }
}

fn parse_skill_md(path: &Path) -> Option<(String, Option<String>)> {
    parse_skill_md_with_reason(path).ok()
}

fn parse_skill_md_with_reason(path: &Path) -> Result<(String, Option<String>), &'static str> {
    let text = std::fs::read_to_string(path).map_err(|_| "read_failed")?;
    let lines: Vec<&str> = text.lines().collect();
    if lines.first().map(|v| v.trim()) != Some("---") {
        return Err("invalid_frontmatter");
    }
    let mut name: Option<String> = None;
    let mut desc: Option<String> = None;
    let mut found_end = false;
    let mut i = 1usize;
    while i < lines.len() {
        let raw = lines[i];
        let l = raw.trim();
        if l == "---" {
            found_end = true;
            break;
        }
        if let Some(v) = l.strip_prefix("name:") {
            name = Some(clean_frontmatter_value(v));
        } else if let Some(v) = l.strip_prefix("description:") {
            let v = v.trim();
            if let Some(block_style) = frontmatter_block_style(v) {
                let folded = block_style == '>';
                let mut block_lines: Vec<String> = Vec::new();
                while i + 1 < lines.len() {
                    let next = lines[i + 1];
                    if next.trim() == "---" {
                        break;
                    }
                    if !next.trim().is_empty() && !next.starts_with(char::is_whitespace) {
                        break;
                    }
                    block_lines.push(next.strip_prefix("  ").unwrap_or(next).to_string());
                    i += 1;
                }
                let value = if folded {
                    block_lines
                        .iter()
                        .map(|line| line.trim())
                        .filter(|line| !line.is_empty())
                        .collect::<Vec<_>>()
                        .join(" ")
                } else {
                    block_lines.join("\n").trim().to_string()
                };
                desc = Some(value);
            } else {
                desc = Some(clean_frontmatter_value(v));
            }
        }
        i += 1;
    }
    if !found_end {
        return Err("invalid_frontmatter");
    }
    let name = name.ok_or("missing_name")?;
    Ok((name, desc))
}

fn clean_frontmatter_value(value: &str) -> String {
    let value = value.trim();
    if value.len() >= 2
        && ((value.starts_with('"') && value.ends_with('"'))
            || (value.starts_with('\'') && value.ends_with('\'')))
    {
        value[1..value.len() - 1].to_string()
    } else {
        value.to_string()
    }
}

fn frontmatter_block_style(value: &str) -> Option<char> {
    let mut chars = value.chars();
    let style = chars.next()?;
    if style != '|' && style != '>' {
        return None;
    }
    match chars.next() {
        None => Some(style),
        Some('-' | '+') if chars.next().is_none() => Some(style),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// CLI-compatible variants (no AppHandle dependency)
// ---------------------------------------------------------------------------
//
// These mirror the Tauri-flavored functions above but accept `PathBuf` for
// paths that the GUI resolves via `AppHandle`. This lets the `skilldo` CLI
// binary (which has no Tauri runtime) reuse the same core logic.

use super::central_repo::resolve_central_repo_path_cli;

/// Resolve the git cache root directory without an AppHandle.
/// Uses `~/.cache/skilldo-git-cache/` as the CLI equivalent of
/// `app.path().app_cache_dir().join("skilldo-git-cache")`.
fn git_cache_root_cli() -> Result<PathBuf> {
    let base = dirs::cache_dir().context("failed to resolve cache directory")?;
    let root = base.join(super::config::GIT_CACHE_DIR_NAME);
    std::fs::create_dir_all(&root)
        .with_context(|| format!("failed to create cache dir {:?}", root))?;
    Ok(root)
}

fn clone_to_cache_cli(
    store: &SkillStore,
    clone_url: &str,
    branch: Option<&str>,
    cancel: Option<&CancelToken>,
) -> Result<(PathBuf, String)> {
    let started = std::time::Instant::now();
    let cache_root = git_cache_root_cli()?;

    let repo_dir = cache_root.join(repo_cache_key(clone_url, branch, None));
    let meta_path = repo_dir.join(".skilldo-cache.json");

    let lock = GIT_CACHE_LOCK.get_or_init(|| Mutex::new(()));
    let _guard = lock.lock().unwrap_or_else(|err| err.into_inner());

    if repo_dir.join(".git").exists() {
        if let Ok(meta) = std::fs::read_to_string(&meta_path) {
            if let Ok(meta) = serde_json::from_str::<RepoCacheMeta>(&meta) {
                if let Some(head) = meta.head {
                    let ttl_ms = get_git_cache_ttl_secs(store).saturating_mul(1000);
                    if ttl_ms > 0 && now_ms().saturating_sub(meta.last_fetched_ms) < ttl_ms {
                        log::info!(
                            "[installer:cli] git cache hit {}s url={} branch={:?}",
                            started.elapsed().as_secs_f32(),
                            clone_url,
                            branch,
                        );
                        return Ok((repo_dir, head));
                    }
                }
            }
        }
    }

    log::info!(
        "[installer:cli] git cache miss/stale; fetching {}s url={} branch={:?}",
        started.elapsed().as_secs_f32(),
        clone_url,
        branch,
    );

    let rev = match clone_or_pull(clone_url, &repo_dir, branch, cancel) {
        Ok(rev) => rev,
        Err(err) => {
            if repo_dir.exists() {
                let _ = std::fs::remove_dir_all(&repo_dir);
            }
            match clone_or_pull(clone_url, &repo_dir, branch, cancel) {
                Ok(head) => head,
                Err(retry_err) => {
                    // Clean up empty directory on retry failure too
                    if repo_dir.exists() {
                        let _ = std::fs::remove_dir_all(&repo_dir);
                    }
                    return Err(retry_err).context(format!("{:#}", err));
                }
            }
        }
    };

    let _ = std::fs::write(
        &meta_path,
        serde_json::to_string(&RepoCacheMeta {
            last_fetched_ms: now_ms(),
            head: Some(rev.clone()),
        })
        .unwrap_or_else(|_| "{}".to_string()),
    );

    log::info!(
        "[installer:cli] git cache ready {}s url={} branch={:?} head={}",
        started.elapsed().as_secs_f32(),
        clone_url,
        branch,
        rev
    );
    Ok((repo_dir, rev))
}

fn clone_to_cache_subpath_cli(
    store: &SkillStore,
    clone_url: &str,
    branch: Option<&str>,
    subpath: &str,
    cancel: Option<&CancelToken>,
) -> Result<(PathBuf, String)> {
    let started = std::time::Instant::now();
    let cache_root = git_cache_root_cli()?;

    let repo_dir = cache_root.join(repo_cache_key(clone_url, branch, Some(subpath)));
    let meta_path = repo_dir.join(".skilldo-cache.json");

    let lock = GIT_CACHE_LOCK.get_or_init(|| Mutex::new(()));
    let _guard = lock.lock().unwrap_or_else(|err| err.into_inner());

    if repo_dir.join(".git").exists() {
        if let Ok(meta) = std::fs::read_to_string(&meta_path) {
            if let Ok(meta) = serde_json::from_str::<RepoCacheMeta>(&meta) {
                if let Some(head) = meta.head {
                    let ttl_ms = get_git_cache_ttl_secs(store).saturating_mul(1000);
                    if ttl_ms > 0 && now_ms().saturating_sub(meta.last_fetched_ms) < ttl_ms {
                        log::info!(
                            "[installer:cli] git cache hit (subpath) {}s url={} subpath={}",
                            started.elapsed().as_secs_f32(),
                            clone_url,
                            subpath,
                        );
                        return Ok((repo_dir, head));
                    }
                }
            }
        }
    }

    log::info!(
        "[installer:cli] git cache miss/stale (subpath); fetching {}s url={} subpath={}",
        started.elapsed().as_secs_f32(),
        clone_url,
        subpath,
    );

    let rev = match clone_or_pull_sparse(clone_url, &repo_dir, branch, subpath, cancel) {
        Ok(rev) => rev,
        Err(err) => {
            if repo_dir.exists() {
                let _ = std::fs::remove_dir_all(&repo_dir);
            }
            clone_or_pull_sparse(clone_url, &repo_dir, branch, subpath, cancel)
                .with_context(|| format!("{:#}", err))?
        }
    };

    let _ = std::fs::write(
        &meta_path,
        serde_json::to_string(&RepoCacheMeta {
            last_fetched_ms: now_ms(),
            head: Some(rev.clone()),
        })
        .unwrap_or_else(|_| "{}".to_string()),
    );

    log::info!(
        "[installer:cli] git cache ready (subpath) {}s url={} subpath={} head={}",
        started.elapsed().as_secs_f32(),
        clone_url,
        subpath,
        rev
    );
    Ok((repo_dir, rev))
}

fn portable_git_component(name: &str) -> bool {
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .to_ascii_uppercase();
    !name.is_empty()
        && !name.ends_with(['.', ' '])
        && !name.eq_ignore_ascii_case(".git")
        && !matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        && !stem
            .strip_prefix("COM")
            .or_else(|| stem.strip_prefix("LPT"))
            .is_some_and(|suffix| {
                matches!(
                    suffix,
                    "1" | "2"
                        | "3"
                        | "4"
                        | "5"
                        | "6"
                        | "7"
                        | "8"
                        | "9"
                        | "\u{00b9}"
                        | "\u{00b2}"
                        | "\u{00b3}"
                )
            })
        && !name
            .chars()
            .any(|ch| ch.is_control() || "<>:\"/\\|?*".contains(ch))
}

fn write_pinned_git_tree(
    repo: &git2::Repository,
    tree: &git2::Tree<'_>,
    dest: &Path,
) -> Result<()> {
    use std::io::Write;
    std::fs::create_dir(dest)?;
    let mut names = std::collections::BTreeSet::new();
    for entry in tree.iter() {
        let name = entry
            .name()
            .filter(|name| portable_git_component(name))
            .context("Pinned Git tree contains a non-portable path component")?;
        if !names.insert(name.to_lowercase()) {
            anyhow::bail!("Pinned Git tree contains case-colliding paths");
        }
        let path = dest.join(name);
        match entry.filemode() {
            0o040000 => write_pinned_git_tree(repo, &repo.find_tree(entry.id())?, &path)?,
            0o100644 | 0o100755 => {
                let blob = repo.find_blob(entry.id())?;
                let mut file = std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&path)?;
                file.write_all(blob.content())?;
                #[cfg(unix)]
                if entry.filemode() == 0o100755 {
                    use std::os::unix::fs::PermissionsExt;
                    file.set_permissions(std::fs::Permissions::from_mode(0o755))?;
                }
            }
            _ => anyhow::bail!("Pinned Git tree contains a link, submodule, or unsupported entry"),
        }
    }
    Ok(())
}

struct GitRestoreStaging(PathBuf);

impl GitRestoreStaging {
    fn create(parent: &Path) -> Result<Self> {
        let staging = parent.join(format!(".skilldo-stage-{}", Uuid::new_v4()));
        let builder = &mut std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(&staging)?;
        Ok(Self(staging))
    }
}

impl Drop for GitRestoreStaging {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub(crate) struct StagedGitSkill {
    _staging: GitRestoreStaging,
    files: PathBuf,
    record: SkillRecord,
    digest: String,
}

pub(crate) fn stage_pinned_git_skill(
    store: &SkillStore,
    repo_ref: &str,
    subpath: Option<&str>,
    name: &str,
    revision: git2::Oid,
    expected_digest: &str,
) -> Result<StagedGitSkill> {
    use super::content_hash::{profile_content_digest, valid_profile_digest};
    use super::git_fetcher::fetch_exact_commit;

    if !portable_git_component(name) || !valid_profile_digest(expected_digest) {
        anyhow::bail!("Invalid pinned Skill name or Profile digest");
    }
    let parsed = parse_github_url(repo_ref);
    let source_subpath = subpath.map(str::to_string);
    let embedded = parsed.subpath.as_deref();
    if subpath
        .zip(embedded)
        .is_some_and(|(left, right)| left != right)
    {
        anyhow::bail!("Profile Skill subpath and repository URL disagree");
    }
    let subpath = subpath.or(embedded).filter(|path| *path != ".");
    if subpath.is_some_and(|path| !path.split('/').all(portable_git_component)) {
        anyhow::bail!("Invalid pinned Git Skill subpath");
    }

    let central_path = resolve_central_repo_path_cli(store)?.join(name);
    match std::fs::symlink_metadata(&central_path) {
        Ok(_) => anyhow::bail!("Pinned Skill destination already exists"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).context("inspect pinned Skill destination"),
    }
    let staging = GitRestoreStaging::create(&std::env::temp_dir())?;
    let repo = fetch_exact_commit(&parsed.clone_url, &staging.0.join("git"), revision)?;
    let root = repo.find_commit(revision)?.tree()?;
    let tree = match subpath {
        Some(path) => repo.find_tree(root.get_path(Path::new(path))?.id())?,
        None => root,
    };
    let staged = match subpath {
        Some(path) => staging.0.join("files").join(path),
        None => staging.0.join("files"),
    };
    if let Some(parent) = staged.parent() {
        std::fs::create_dir_all(parent)?;
    }
    write_pinned_git_tree(&repo, &tree, &staged)?;
    ensure_installable_skill_dir(&staged)?;
    if !profile_content_digest(&staged)?.eq_ignore_ascii_case(expected_digest) {
        anyhow::bail!("Pinned Git Skill content digest does not match the Profile");
    }

    let now = now_ms();
    let record = SkillRecord {
        id: Uuid::new_v4().to_string(),
        name: name.to_string(),
        description: parse_skill_md(&staged.join("SKILL.md")).and_then(|(_, desc)| desc),
        source_type: "git".to_string(),
        source_ref: Some(repo_ref.to_string()),
        source_subpath,
        source_revision: Some(revision.to_string()),
        central_path: central_path.to_string_lossy().into_owned(),
        content_hash: None,
        created_at: now,
        updated_at: now,
        last_sync_at: None,
        last_seen_at: now,
        status: "ok".to_string(),
    };
    Ok(StagedGitSkill {
        _staging: staging,
        files: staged,
        record,
        digest: expected_digest.to_string(),
    })
}

impl StagedGitSkill {
    pub(crate) fn install(mut self, store: &SkillStore) -> Result<SkillRecord> {
        use super::content_hash::profile_content_digest;

        let central_path = PathBuf::from(&self.record.central_path);
        let central_path = central_path.as_path();
        ensure_central_repo(central_path.parent().context("missing central directory")?)?;
        // Reserve the destination without replacing an existing directory on any OS.
        std::fs::create_dir(central_path).context("reserve pinned Skill destination")?;
        let install = (|| -> Result<()> {
            copy_dir_recursive(&self.files, central_path)?;
            if !profile_content_digest(central_path)?.eq_ignore_ascii_case(&self.digest) {
                anyhow::bail!("Installed Skill content digest does not match the Profile");
            }
            self.record.content_hash = Some(hash_dir(central_path)?);
            store.upsert_skill(&self.record)
        })();
        if let Err(error) = install {
            let _ = std::fs::remove_dir_all(central_path);
            return Err(error);
        }
        Ok(self.record)
    }
}

/// CLI variant of `install_git_skill`: no AppHandle, no cancel token.
pub fn install_git_skill_cli(
    store: &SkillStore,
    repo_url: &str,
    name: Option<String>,
) -> Result<InstallResult> {
    let parsed = parse_github_url(repo_url);
    let name = name.unwrap_or_else(|| {
        if let Some(subpath) = &parsed.subpath {
            if subpath == "." {
                derive_name_from_repo_url(&parsed.clone_url)
            } else {
                subpath
                    .rsplit('/')
                    .next()
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| derive_name_from_repo_url(&parsed.clone_url))
            }
        } else {
            derive_name_from_repo_url(&parsed.clone_url)
        }
    });

    let central_dir = resolve_central_repo_path_cli(store)?;
    ensure_central_repo(&central_dir)?;
    let central_path = central_dir.join(&name);

    if central_path.exists() {
        anyhow::bail!("skill already exists in central repo: {:?}", central_path);
    }

    let revision;
    if let Some((owner, repo, branch, subpath)) = parse_github_api_params(
        &parsed.clone_url,
        parsed.branch.as_deref(),
        parsed.subpath.as_deref(),
    ) {
        match clone_to_cache_subpath_cli(
            store,
            &parsed.clone_url,
            Some(branch.as_str()),
            &subpath,
            None,
        ) {
            Ok((repo_dir, rev)) => {
                let sub_src = repo_dir.join(&subpath);
                if !sub_src.exists() {
                    anyhow::bail!("subpath not found in repo: {:?}", sub_src);
                }
                ensure_installable_skill_dir(&sub_src)?;
                copy_dir_recursive(&sub_src, &central_path)
                    .with_context(|| format!("copy {:?} -> {:?}", sub_src, central_path))?;
                revision = rev;
            }
            Err(err) => {
                let _ = std::fs::remove_dir_all(&central_path);
                log::warn!(
                    "[installer:cli] sparse git checkout failed, falling back to GitHub API: {:#}",
                    err
                );
                let github_token =
                    optional_github_api_token(&BwVaultCredentialProvider::default())?;
                match download_github_directory(
                    &owner,
                    &repo,
                    &branch,
                    &subpath,
                    &central_path,
                    None,
                    github_token.as_deref(),
                ) {
                    Ok(()) => {
                        revision = format!("api-download-{}", branch);
                    }
                    Err(err) => {
                        let _ = std::fs::remove_dir_all(&central_path);
                        return Err(err);
                    }
                }
            }
        }
    } else {
        let (repo_dir, rev) =
            clone_to_cache_cli(store, &parsed.clone_url, parsed.branch.as_deref(), None)?;
        let copy_src = if let Some(subpath) = &parsed.subpath {
            repo_dir.join(subpath)
        } else {
            repo_dir.clone()
        };
        if !copy_src.exists() {
            anyhow::bail!("path not found in repo: {:?}", copy_src);
        }
        ensure_installable_skill_dir(&copy_src)?;
        copy_dir_recursive(&copy_src, &central_path)
            .with_context(|| format!("copy {:?} -> {:?}", copy_src, central_path))?;
        revision = rev;
    }

    let now = now_ms();
    let content_hash = hash_dir(&central_path).ok();
    let description = parse_skill_md(&central_path.join("SKILL.md")).and_then(|(_, desc)| desc);

    let record = SkillRecord {
        id: Uuid::new_v4().to_string(),
        name: name.clone(),
        description,
        source_type: "git".to_string(),
        source_ref: Some(if parsed.branch.is_some() {
            repo_url.to_string()
        } else {
            parsed.clone_url
        }),
        source_subpath: parsed.subpath,
        source_revision: Some(revision),
        central_path: central_path.to_string_lossy().to_string(),
        content_hash: content_hash.clone(),
        created_at: now,
        updated_at: now,
        last_sync_at: None,
        last_seen_at: now,
        status: "ok".to_string(),
    };

    store.upsert_skill(&record)?;

    Ok(InstallResult {
        skill_id: record.id,
        name,
        central_path,
        content_hash,
    })
}

/// CLI variant of `install_local_skill`: no AppHandle.
pub fn install_local_skill_cli(
    store: &SkillStore,
    source_path: &Path,
    name: Option<String>,
) -> Result<InstallResult> {
    if !source_path.exists() {
        anyhow::bail!("source path not found: {:?}", source_path);
    }

    let name = name.unwrap_or_else(|| {
        source_path
            .file_name()
            .map(|v| v.to_string_lossy().to_string())
            .unwrap_or_else(|| "unnamed-skill".to_string())
    });

    let central_dir = resolve_central_repo_path_cli(store)?;
    ensure_central_repo(&central_dir)?;
    let central_path = central_dir.join(&name);

    // If the source is already inside the central repo (or is the central path
    // itself), skip copying and register directly.
    let already_in_central = central_path.exists()
        || source_path
            .canonicalize()
            .ok()
            .and_then(|s| central_path.canonicalize().ok().map(|c| s == c))
            .unwrap_or(false);
    if !already_in_central {
        // Preserve Git history when the source is a Git worktree with a remote,
        // so the consolidated copy keeps a real `.git` and `skilldo push` works.
        let (detected_git, _) = detect_local_install_git_source(source_path, &name, &central_path)?;
        let preserve_git = detected_git
            .as_ref()
            .map(|git| git.subpath.is_none())
            .unwrap_or(false);
        if preserve_git {
            match clone_local_repo(source_path, &central_path) {
                Ok(()) => {
                    // Redirect origin to the real remote (see install_local_skill).
                    if let Some(git) = detected_git.as_ref() {
                        let _ = run_git(
                            &central_path,
                            &["remote", "set-url", "origin", git.remote_url.as_str()],
                            "git remote set-url",
                        );
                    }
                }
                Err(err) => {
                    log::warn!(
                        "[installer:cli] git clone failed, falling back to file copy: {:#}",
                        err
                    );
                    copy_dir_recursive(source_path, &central_path)
                        .with_context(|| format!("copy {:?} -> {:?}", source_path, central_path))?;
                }
            }
        } else {
            copy_dir_recursive(source_path, &central_path)
                .with_context(|| format!("copy {:?} -> {:?}", source_path, central_path))?;
        }
    }

    // Check if this central_path is already registered in the DB (e.g. from a
    // previous partial install or GUI registration). If so, reuse the existing
    // record to avoid UNIQUE constraint failures.
    let cp_str = central_path.to_string_lossy().to_string();
    let all_skills = store.list_skills()?;
    if let Some(existing) = all_skills.iter().find(|s| s.central_path == cp_str) {
        // Touch the existing record and reconnect verified Git metadata when a
        // previously imported central copy is installed from its worktree.
        let mut patched = existing.clone();
        patched.last_seen_at = now_ms();
        patched.status = "ok".to_string();
        store.upsert_skill(&patched)?;
        let (detected, has_uncommitted_git_source) =
            detect_local_install_git_source(source_path, &patched.name, &central_path)?;
        if let Some(detected) = detected {
            super::source_repair::apply_detected_source(store, &patched, &detected)?;
        } else if has_uncommitted_git_source {
            let provenance = super::source_repair::detect_git_source(source_path)?;
            bind_existing_skill_to_local_source(store, &patched, source_path, provenance.as_ref())?;
        }
        let content_hash = compute_content_hash(&central_path);
        return Ok(InstallResult {
            skill_id: patched.id,
            name: patched.name,
            central_path,
            content_hash,
        });
    }

    let now = now_ms();
    let content_hash = compute_content_hash(&central_path);
    let description = parse_skill_md(&central_path.join("SKILL.md")).and_then(|(_, desc)| desc);

    let (detected_git, _) = detect_local_install_git_source(source_path, &name, &central_path)?;
    let record = SkillRecord {
        id: Uuid::new_v4().to_string(),
        name,
        description,
        source_type: if detected_git.is_some() {
            "git"
        } else {
            "local"
        }
        .to_string(),
        source_ref: detected_git
            .as_ref()
            .map(|git| git.remote_url.clone())
            .or_else(|| Some(source_path.to_string_lossy().to_string())),
        source_subpath: detected_git.as_ref().and_then(|git| git.subpath.clone()),
        source_revision: detected_git.as_ref().and_then(|git| git.revision.clone()),
        central_path: central_path.to_string_lossy().to_string(),
        content_hash: content_hash.clone(),
        created_at: now,
        updated_at: now,
        last_sync_at: None,
        last_seen_at: now,
        status: "ok".to_string(),
    };

    store.upsert_skill(&record)?;

    Ok(InstallResult {
        skill_id: record.id,
        name: record.name,
        central_path,
        content_hash,
    })
}

/// `canonicalize()` returns a Win32 verbatim path (`\\?\C:\...`). It is valid
/// for filesystem calls but noisy in the database and JSON output, so strip it
/// before persisting the developer directory.
fn strip_verbatim_prefix(path: &Path) -> PathBuf {
    let raw = path.to_string_lossy();
    if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{rest}"))
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        path.to_path_buf()
    }
}

/// Registers an external development directory as the live source of a skill.
///
/// Instead of copying the directory into the central repository, the central
/// path becomes a link to it. Every existing agent junction keeps working (it
/// now resolves through two hops), and edits in the developer directory are
/// visible everywhere immediately with no `update` or `sync` step.
pub fn link_local_skill_cli(
    store: &SkillStore,
    source_path: &Path,
    name: Option<String>,
) -> Result<LinkLocalResult> {
    let source = strip_verbatim_prefix(
        &source_path
            .canonicalize()
            .with_context(|| format!("development directory not found: {:?}", source_path))?,
    );
    if !is_skill_dir(&source) {
        anyhow::bail!(
            "the development directory must contain SKILL.md: {:?}",
            source
        );
    }
    let name = name.unwrap_or_else(|| {
        source
            .file_name()
            .map(|value| value.to_string_lossy().to_string())
            .unwrap_or_else(|| "unnamed-skill".to_string())
    });

    let central_dir = resolve_central_repo_path_cli(store)?;
    ensure_central_repo(&central_dir)?;
    let existing = store
        .list_skills()?
        .into_iter()
        .find(|skill| skill.name.eq_ignore_ascii_case(&name));
    // Reuse the recorded path for existing skills: their agent junctions were
    // created against exactly that string, so moving it would break `sync`.
    let central_path = existing
        .as_ref()
        .map(|skill| PathBuf::from(&skill.central_path))
        .unwrap_or_else(|| central_dir.join(&name));

    let outcome = link_central_to_source(&source, &central_path)?;

    let now = now_ms();
    let content_hash = compute_content_hash(&central_path);
    let description = parse_skill_md(&central_path.join("SKILL.md")).and_then(|(_, desc)| desc);
    let source_ref = source.to_string_lossy().to_string();

    let (record, created) = match existing {
        Some(mut skill) => {
            skill.source_type = "local".to_string();
            skill.source_ref = Some(source_ref.clone());
            skill.source_subpath = None;
            skill.source_revision = None;
            skill.content_hash = content_hash.clone();
            skill.description = description.or(skill.description);
            skill.status = "ok".to_string();
            skill.updated_at = now;
            skill.last_seen_at = now;
            (skill, false)
        }
        None => (
            SkillRecord {
                id: Uuid::new_v4().to_string(),
                name: name.clone(),
                description,
                source_type: "local".to_string(),
                source_ref: Some(source_ref.clone()),
                source_subpath: None,
                source_revision: None,
                central_path: central_path.to_string_lossy().to_string(),
                content_hash: content_hash.clone(),
                created_at: now,
                updated_at: now,
                last_sync_at: None,
                last_seen_at: now,
                status: "ok".to_string(),
            },
            true,
        ),
    };
    store.upsert_skill(&record)?;

    let previous_remote = store
        .get_skill_origin(&record.id)?
        .and_then(|origin| origin.remote_url);
    store.upsert_skill_origin(&SkillOriginRecord {
        skill_id: record.id.clone(),
        origin_kind: "local".to_string(),
        origin_role: "mine".to_string(),
        provider: Some("local".to_string()),
        remote_url: previous_remote,
        owner: None,
        repo: None,
        branch: None,
        subpath: None,
        update_strategy: "local_link".to_string(),
        publish_strategy: "none".to_string(),
        manual_override: true,
        reason: Some(
            "The central directory is a live link to this developer directory; edits propagate without an update."
                .to_string(),
        ),
        updated_at: now,
    })?;

    Ok(LinkLocalResult {
        skill_id: record.id,
        name: record.name,
        central_path,
        source_path: source,
        backup_path: outcome.backup_path,
        created,
        linked: outcome.linked,
    })
}

fn validate_update_target(central: &Path, destination: &Path, git: bool) -> Result<()> {
    let parent = destination
        .parent()
        .context("UPDATE_TARGET|Invalid target path")?;
    if !destination.is_absolute()
        || destination
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
        || !matches!(
            super::registry::directory_state(parent),
            "ready" | "missing"
        )
        || destination.starts_with(central)
        || central.starts_with(destination)
    {
        anyhow::bail!("UPDATE_TARGET|Unverified Agent destination");
    }
    match std::fs::symlink_metadata(destination) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err).context("UPDATE_TARGET|Cannot inspect Agent destination"),
        Ok(_) => {}
    }
    if is_same_link(destination, central) {
        return Ok(());
    }
    verify_ordinary_tree(destination, false)?;
    if git
        && super::content_hash::profile_content_digest(destination)?
            != super::content_hash::profile_content_digest(central)?
    {
        anyhow::bail!("UPDATE_TARGET|Agent copy has local changes; review before updating");
    }
    Ok(())
}

pub fn update_managed_skill_from_source_cli(
    store: &SkillStore,
    skill_id: &str,
) -> Result<UpdateResult> {
    update_with_scope(store, skill_id, false)
}

pub(crate) fn update_with_scope(
    store: &SkillStore,
    skill_id: &str,
    git_only: bool,
) -> Result<UpdateResult> {
    let mut record = store
        .get_skill_by_id(skill_id)?
        .context("skill not found")?;
    if git_only && record.source_type != "git" {
        anyhow::bail!("UPDATE_SOURCE|Batch updates accept only Git copies");
    }
    let central = PathBuf::from(&record.central_path);
    let prepared = prepare_update(store, &record, false)?;
    let git = record.source_type == "git";
    if git && !prepared.check.has_update {
        return Ok(UpdateResult {
            changed: false,
            skill_id: record.id,
            name: record.name,
            central_path: central,
            content_hash: record.content_hash,
            source_revision: record.source_revision,
            updated_targets: vec![],
        });
    }

    let parent = central
        .parent()
        .context("UPDATE_PATH|Invalid central directory")?;
    let staging = GitRestoreStaging::create(parent)?;
    let files = staging.0.join("files");
    copy_dir_recursive(&prepared.source, &files)?;
    ensure_installable_skill_dir(&files)?;
    if super::content_hash::profile_content_digest(&prepared.source)?
        != super::content_hash::profile_content_digest(&files)?
    {
        anyhow::bail!("UPDATE_SOURCE|Staged content did not match the selected Skill");
    }

    let targets = store.list_skill_targets(skill_id)?;
    for target in &targets {
        validate_update_target(&central, Path::new(&target.target_path), git)?;
    }
    verify_ordinary_tree(&central, true)?;
    if store.get_skill_by_id(skill_id)?.as_ref() != Some(&record)
        || Some(hash_dir(&central)?) != prepared.check.current_hash
    {
        anyhow::bail!("UPDATE_DIRTY|Skill changed while checking its source");
    }
    let old = parent.join(format!(".skilldo-old-{}", Uuid::new_v4()));
    std::fs::rename(&central, &old).context("Could not keep the previous central copy")?;
    if let Err(err) = std::fs::rename(&files, &central) {
        std::fs::rename(&old, &central).context("Could not restore the previous central copy")?;
        return Err(err).context("Could not install update; previous copy restored");
    }
    let now = now_ms();
    record.description = parse_skill_md(&central.join("SKILL.md"))
        .and_then(|(_, d)| d)
        .or(record.description);
    record.content_hash = Some(hash_dir(&central)?);
    if git {
        record.source_revision = prepared.check.latest_revision;
    }
    record.updated_at = now;
    record.last_seen_at = now;
    record.status = "ok".into();
    store.upsert_skill(&record)?;

    let mut updated_targets = Vec::new();
    for mut target in targets {
        let destination = Path::new(&target.target_path);
        if is_same_link(destination, &central) {
            continue;
        }
        let outcome = if target.mode == "copy" || target.tool == "cursor" {
            sync_dir_copy_with_overwrite(&central, destination, true)
        } else {
            sync_dir_hybrid_with_overwrite(&central, destination, true)
        }
        .context("UPDATE_TARGET_FAILED|Central copy updated but Agent distribution failed")?;
        target.mode = match outcome.mode_used {
            super::sync_engine::SyncMode::Symlink => "symlink",
            super::sync_engine::SyncMode::Junction => "junction",
            super::sync_engine::SyncMode::Copy => "copy",
            super::sync_engine::SyncMode::Auto => "auto",
        }
        .into();
        target.status = "ok".into();
        target.last_error = None;
        target.synced_at = Some(now);
        store.upsert_skill_target(&target)?;
        updated_targets.push(target.tool);
    }

    Ok(UpdateResult {
        changed: true,
        skill_id: record.id,
        name: record.name,
        central_path: central,
        content_hash: record.content_hash,
        source_revision: record.source_revision,
        updated_targets,
    })
}

/// CLI variant: sync a single skill to a specific tool (by name).
pub fn sync_skill_to_tool_cli(
    store: &SkillStore,
    skill_id: &str,
    tool_key: &str,
) -> Result<super::sync_engine::SyncOutcome> {
    sync_skill_target_cli(store, skill_id, tool_key, "global", None)
}

/// CLI/runtime-independent sync used by backup restore for global and project targets.
pub fn sync_skill_target_cli(
    store: &SkillStore,
    skill_id: &str,
    tool_key: &str,
    scope: &str,
    project_path: Option<&str>,
) -> Result<super::sync_engine::SyncOutcome> {
    let record = store
        .get_skill_by_id(skill_id)?
        .ok_or_else(|| anyhow::anyhow!("skill not found: {}", skill_id))?;

    let central_path = std::path::PathBuf::from(&record.central_path);
    if !central_path.exists() {
        anyhow::bail!("central path not found: {:?}", central_path);
    }

    let scope = scope.trim();
    if scope != "global" && scope != "project" {
        anyhow::bail!("unsupported target scope: {}", scope);
    }
    let project_path = project_path.map(str::trim).filter(|path| !path.is_empty());
    let target_root = if let Some(custom_dir) = tool_key.strip_prefix("custom:") {
        if scope != "global" {
            anyhow::bail!("custom targets only support global scope");
        }
        if custom_dir.trim().is_empty() {
            anyhow::bail!("custom target path is empty");
        }
        PathBuf::from(custom_dir)
    } else {
        let adapter = adapter_by_key(tool_key)
            .ok_or_else(|| anyhow::anyhow!("unknown tool: {}", tool_key))?;
        if scope == "project" {
            if !supports_project_scope(&adapter) {
                anyhow::bail!("tool does not support project scope: {}", tool_key);
            }
            let root = project_path
                .map(PathBuf::from)
                .ok_or_else(|| anyhow::anyhow!("project path is required for project target"))?;
            if !root.is_dir() {
                anyhow::bail!("project path does not exist: {:?}", root);
            }
            resolve_project_path(&adapter, &root)?
        } else {
            PathBuf::from(resolve_tool_global_dir(tool_key, store)?)
        }
    };
    let target_path = target_root.join(&record.name);

    if let Some(parent) = target_path.parent() {
        std::fs::create_dir_all(parent).with_context(|| format!("create {:?}", parent))?;
    }

    let outcome =
        super::sync_engine::sync_dir_hybrid_with_overwrite(&central_path, &target_path, true)?;

    // Record or update target in DB.
    let existing = store.find_skill_target(skill_id, tool_key, scope, project_path)?;
    let target_record = super::skill_store::SkillTargetRecord {
        id: existing
            .map(|item| item.id)
            .unwrap_or_else(|| Uuid::new_v4().to_string()),
        skill_id: skill_id.to_string(),
        tool: tool_key.to_string(),
        scope: scope.to_string(),
        project_path: project_path.map(str::to_string),
        target_path: target_path.to_string_lossy().to_string(),
        mode: match outcome.mode_used {
            super::sync_engine::SyncMode::Auto => "auto",
            super::sync_engine::SyncMode::Symlink => "symlink",
            super::sync_engine::SyncMode::Junction => "junction",
            super::sync_engine::SyncMode::Copy => "copy",
        }
        .to_string(),
        status: "ok".to_string(),
        last_error: None,
        synced_at: Some(now_ms()),
    };
    store.upsert_skill_target(&target_record)?;
    store.mark_skill_synced(skill_id)?;

    Ok(outcome)
}

/// CLI variant: remove a skill and its central files.
pub fn delete_skill_cli(store: &SkillStore, skill_id: &str) -> Result<()> {
    let record = store
        .get_skill_by_id(skill_id)?
        .ok_or_else(|| anyhow::anyhow!("skill not found: {}", skill_id))?;

    // Remove all targets (symlinks).
    let targets = store.list_skill_targets(skill_id)?;
    for target in &targets {
        let target_path = PathBuf::from(&target.target_path);
        let _ = remove_sync_target_path(&target_path);
    }

    // Remove the central entry. When the source was linked with
    // `link-local`, this path is a junction/symlink to a developer directory
    // that must survive: `remove_path_any` removes only the link itself,
    // while `remove_dir_all` would traverse it and delete the user's work.
    let central_path = PathBuf::from(&record.central_path);
    let _ = remove_path_any(&central_path);

    // Remove from DB.
    store.delete_skill(skill_id)?;

    Ok(())
}

/// CLI variant: remove a single target (unsync) and clean up the symlink.
pub fn unsync_skill_cli(store: &SkillStore, skill_id: &str, tool_key: &str) -> Result<()> {
    unsync_skill_target_cli(store, skill_id, tool_key, "global", None)
}

/// Runtime-independent unsync for both global and project-scoped targets.
pub fn unsync_skill_target_cli(
    store: &SkillStore,
    skill_id: &str,
    tool_key: &str,
    scope: &str,
    project_path: Option<&str>,
) -> Result<()> {
    let project_path = project_path
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let target = store
        .find_skill_target(skill_id, tool_key, scope, project_path)?
        .ok_or_else(|| {
            anyhow::anyhow!(
                "target not found: skill={} tool={} scope={} project={:?}",
                skill_id,
                tool_key,
                scope,
                project_path
            )
        })?;

    let target_path = PathBuf::from(&target.target_path);
    remove_sync_target_path(&target_path)?;

    store.delete_skill_target(skill_id, tool_key, scope, project_path)?;

    Ok(())
}

fn remove_sync_target_path(path: &Path) -> Result<()> {
    // Delegate to the sync engine: a junction is a directory reparse point and
    // must be removed as a link, never traversed with remove_dir_all (which
    // could otherwise delete the central repo through the link).
    remove_path_any(path)
}

// ---------------------------------------------------------------------------
// Git push support
// ---------------------------------------------------------------------------

/// Result of a push operation.
pub struct PushResult {
    pub committed: bool,
    pub pushed: bool,
    pub message: String,
}

/// CLI variant: commit and push changes from a skill's central copy.
pub fn push_skill_cli(
    store: &SkillStore,
    skill_id: &str,
    message: Option<&str>,
) -> Result<PushResult> {
    let record = store
        .get_skill_by_id(skill_id)?
        .ok_or_else(|| anyhow::anyhow!("skill not found: {}", skill_id))?;

    let central_path = PathBuf::from(&record.central_path);
    if !central_path.exists() {
        anyhow::bail!("central path not found: {:?}", central_path);
    }
    let default_msg = format!("skilldo: update {}", record.name);
    let msg = message.unwrap_or(&default_msg);

    if !central_path.join(".git").exists() {
        if record.source_type != "git" {
            anyhow::bail!("skill '{}' is not managed from Git", record.name);
        }
        let repo_url = record
            .source_ref
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("missing source_ref for git skill"))?;
        let parsed = parse_github_url(repo_url);
        let resolved_subpath = record
            .source_subpath
            .as_deref()
            .or(parsed.subpath.as_deref());
        let (repo_dir, _) = if let Some(subpath) = resolved_subpath {
            clone_to_cache_subpath_cli(
                store,
                &parsed.clone_url,
                parsed.branch.as_deref(),
                subpath,
                None,
            )?
        } else {
            clone_to_cache_cli(store, &parsed.clone_url, parsed.branch.as_deref(), None)?
        };
        let target_path = resolved_subpath
            .map(|subpath| repo_dir.join(subpath))
            .unwrap_or_else(|| repo_dir.clone());
        replace_dir_contents_preserving_git(&central_path, &target_path)
            .with_context(|| format!("copy {:?} -> {:?}", central_path, target_path))?;
        let cache_meta = repo_dir.join(".skilldo-cache.json");
        if cache_meta.exists() {
            std::fs::remove_file(&cache_meta)
                .with_context(|| format!("remove cache metadata {:?}", cache_meta))?;
        }

        let publish = commit_all_and_push(&repo_dir, parsed.branch.as_deref(), msg)?;
        if let Some(commit) = publish.commit.as_ref() {
            let mut patched = record.clone();
            patched.source_revision = Some(commit.clone());
            patched.content_hash = compute_content_hash(&central_path);
            patched.updated_at = now_ms();
            store.upsert_skill(&patched)?;
        }
        return Ok(PushResult {
            committed: publish.commit.is_some(),
            pushed: publish.pushed,
            message: publish
                .commit
                .map(|commit| format!("Pushed commit {commit}"))
                .unwrap_or_else(|| "No changes to commit".to_string()),
        });
    }

    // Stage all changes (hardened: no interactive prompt, bounded by timeout).
    let status = run_git(&central_path, &["add", "-A"], "git add")?;
    if !status.status.success() {
        anyhow::bail!(
            "git add failed: {}",
            String::from_utf8_lossy(&status.stderr)
        );
    }

    // Check if there's anything to commit (hardened).
    let diff = run_git(
        &central_path,
        &["diff", "--cached", "--quiet"],
        "git diff --cached",
    )?;

    if diff.status.code() == Some(0) {
        // No changes to commit — still try push in case remote is ahead.
        log::info!("[installer:cli] no changes to commit for {}", record.name);
        let push_result = git_push(&central_path);
        return Ok(PushResult {
            committed: false,
            pushed: push_result.is_ok(),
            message: match push_result {
                Ok(()) => "Pushed (no new commits)".to_string(),
                Err(e) => format!("Push failed: {:#}", e),
            },
        });
    }

    // Commit (hardened).
    let commit_out = run_git(&central_path, &["commit", "-m", msg], "git commit")?;
    if !commit_out.status.success() {
        anyhow::bail!(
            "git commit failed: {}",
            String::from_utf8_lossy(&commit_out.stderr)
        );
    }

    let commit_msg = String::from_utf8_lossy(&commit_out.stdout)
        .trim()
        .to_string();

    // Push.
    let push_result = git_push(&central_path);

    Ok(PushResult {
        committed: true,
        pushed: push_result.is_ok(),
        message: match push_result {
            Ok(()) => commit_msg,
            Err(e) => format!("Committed but push failed: {:#}", e),
        },
    })
}

/// Run a git subcommand inside `repo_dir` with the same hardening as
/// `git_fetcher`: never block on an interactive credential prompt, and abort if
/// it stalls longer than the configured git timeout. This prevents `skilldo push`
/// from hanging indefinitely when the remote needs auth that isn't available.
fn run_git(repo_dir: &Path, args: &[&str], context: &str) -> Result<std::process::Output> {
    let mut cmd = super::git_fetcher::git_cmd();
    cmd.arg("-C").arg(repo_dir).args(args);
    super::git_fetcher::run_cmd_with_timeout(
        cmd,
        super::git_fetcher::git_timeout(),
        context.to_string(),
        None,
    )
}

fn git_push(repo_dir: &Path) -> Result<()> {
    let out = run_git(repo_dir, &["push"], "git push")?;
    if !out.status.success() {
        anyhow::bail!("git push failed: {}", String::from_utf8_lossy(&out.stderr));
    }
    Ok(())
}

#[cfg(test)]
#[path = "tests/installer.rs"]
mod tests;

#[cfg(test)]
mod credential_consumer_tests {
    use super::optional_github_api_token;
    use crate::core::credentials::{
        CredentialError, CredentialProvider, MockCredentialProvider, GITHUB_TOKEN_ALIAS,
    };

    struct UnreadableConfiguredProvider;

    impl CredentialProvider for UnreadableConfiguredProvider {
        fn get_secret(&self, _alias: &str) -> Result<String, CredentialError> {
            Err(CredentialError)
        }

        fn alias_exists(&self, _alias: &str) -> Result<bool, CredentialError> {
            Ok(true)
        }

        fn set_secret(
            &self,
            _alias: &str,
            _secret: &str,
            _username: Option<&str>,
        ) -> Result<(), CredentialError> {
            Err(CredentialError)
        }
    }

    #[test]
    fn public_install_api_fallback_uses_vault_token_when_available() {
        let provider = MockCredentialProvider::new([(
            GITHUB_TOKEN_ALIAS.to_owned(),
            "vault-token".to_owned(),
        )]);

        assert_eq!(
            optional_github_api_token(&provider).unwrap().as_deref(),
            Some("vault-token")
        );
    }

    #[test]
    fn public_install_api_fallback_remains_unauthenticated_without_vault_token() {
        let provider = MockCredentialProvider::default();

        assert_eq!(optional_github_api_token(&provider).unwrap(), None);
    }

    #[test]
    fn public_install_api_fallback_fails_closed_for_unreadable_configured_token() {
        let error = optional_github_api_token(&UnreadableConfiguredProvider).unwrap_err();
        let message = format!("{error:#}");

        assert!(message.contains(GITHUB_TOKEN_ALIAS));
        assert!(!message.contains("secret"));
    }
}
