//! Portable desired-state profiles for cross-device SkillDo synchronization.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::app_config::{
    load_app_config, resolve_tool_global_dir, save_app_config_impl, AppConfig, OriginRules,
    WebDavConfig,
};
use super::content_hash::{hash_dir, profile_content_digest, valid_profile_digest};
use super::explore_sources::ExploreSourceConfig;
use super::git_fetcher::full_git_revision;
use super::installer::{
    delete_skill_cli, stage_pinned_git_skill, sync_skill_target_cli, unsync_skill_cli,
    StagedGitSkill,
};
use super::project_skills::{known_project_inventories, normalize_repository_url};
use super::skill_store::{SkillOriginRecord, SkillRecord, SkillStore};
use super::webdav::{prepare_remote_dir, profile_remote_path, WebDavClient};

pub const PROFILE_VERSION: u32 = 4;
const PROFILE_VERSION_WITHOUT_GIT: u32 = 3;
const PROFILE_ID_KEY: &str = "profile_sync_profile_id_v1";
const PROFILE_DEVICE_ID_KEY: &str = "profile_sync_device_id_v1";
const PROFILE_BASE_KEY: &str = "profile_sync_base_v1";
const PROFILE_ETAG_KEY: &str = "profile_sync_etag_v1";
const PREVIEW_PROFILE_ID: &str = "preview-only-profile";
const PREVIEW_DEVICE_ID: &str = "preview-only-device";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PortableProfileConfig {
    pub language: Option<String>,
    pub git_cache_cleanup_days: i64,
    pub git_cache_ttl_secs: i64,
    pub origin_rules: OriginRules,
    pub explore_sources: Vec<ExploreSourceConfig>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ProfileOriginOverride {
    pub origin_kind: String,
    pub origin_role: String,
    pub provider: Option<String>,
    pub remote_url: Option<String>,
    pub owner: Option<String>,
    pub repo: Option<String>,
    pub branch: Option<String>,
    pub subpath: Option<String>,
    pub update_strategy: String,
    pub publish_strategy: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ProfileSkill {
    pub key: String,
    pub name: String,
    pub source_type: String,
    pub source_ref: String,
    pub source_subpath: Option<String>,
    #[serde(default = "default_update_policy")]
    pub update_policy: String,
    #[serde(default)]
    pub pinned_revision: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pinned_content_digest: Option<String>,
    #[serde(default)]
    pub targets: Vec<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub origin_override: Option<ProfileOriginOverride>,
    #[serde(default)]
    pub deleted_at: Option<i64>,
    pub updated_at: i64,
    pub updated_by: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ProfileProjectSkill {
    pub name: String,
    pub subpath: String,
    #[serde(default)]
    pub tools: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ProfileProject {
    pub key: String,
    pub repository_url: String,
    pub branch: Option<String>,
    pub revision: Option<String>,
    #[serde(default)]
    pub skills: Vec<ProfileProjectSkill>,
    pub updated_at: i64,
    pub updated_by: String,
}

fn emitted_profile_version(skills: &[ProfileSkill], previous: Option<&ProfileDocument>) -> u32 {
    let required = if skills.iter().any(|skill| skill.source_type == "git") {
        PROFILE_VERSION
    } else {
        PROFILE_VERSION_WITHOUT_GIT
    };
    required.max(previous.map_or(0, |document| document.profile_version))
}

fn default_update_policy() -> String {
    "latest".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ProfileDocument {
    pub profile_version: u32,
    pub profile_id: String,
    pub generation: u64,
    pub updated_at: i64,
    pub updated_by: String,
    pub config: PortableProfileConfig,
    pub config_updated_at: i64,
    pub config_updated_by: String,
    pub skills: Vec<ProfileSkill>,
    #[serde(default)]
    pub projects: Vec<ProfileProject>,
}

impl ProfileDocument {
    fn validate_for_sharing(&self) -> Result<()> {
        self.validate_portable()?;
        self.validate()
    }

    /// Validate on ingress and again before persistence at any sharing boundary.
    /// Diagnostics deliberately never reproduce the rejected values.
    fn validate_portable(&self) -> Result<()> {
        let rules = &self.config.origin_rules;
        anyhow::ensure!(
            rules.my_git_owners.iter().all(|value| portable_atom(value))
                && rules
                    .my_git_repos
                    .iter()
                    .chain(&rules.official_git_repos)
                    .all(|value| {
                        portable_remote(value, true)
                            || ((2..=3).contains(&value.split('/').count())
                                && value.split('/').all(portable_atom))
                    }),
            "Profile contains non-portable origin rules; review the shared repository identifiers"
        );
        anyhow::ensure!(
            self.config.explore_sources.iter().all(|source| {
                (!source.enabled && source.endpoint.is_empty())
                    || portable_remote(&source.endpoint, false)
            }),
            "Profile contains a non-portable catalog endpoint; use a network URL without credentials or queries"
        );
        for skill in &self.skills {
            anyhow::ensure!(
                portable_skill_source(&skill.source_type, &skill.source_ref)
                    && skill.source_subpath.as_deref().map_or(true, |path| portable_path(path, true))
                    && skill.pinned_revision.as_deref().map_or(true, portable_atom)
                    && skill.pinned_content_digest.as_deref().map_or(true, valid_profile_digest),
                "Profile contains a non-portable Skill source or lock; re-export without local paths, credentials or generator commands"
            );
            if let Some(origin) = &skill.origin_override {
                anyhow::ensure!(
                    origin.remote_url.as_deref().map_or(true, |url| portable_remote(url, true))
                        && origin.subpath.as_deref().map_or(true, |path| portable_path(path, true))
                        && origin.branch.as_deref().map_or(true, |value| portable_path(value, false))
                        && [origin.provider.as_deref(), origin.owner.as_deref(), origin.repo.as_deref()]
                            .into_iter()
                            .all(|value| value.map_or(true, portable_atom)),
                    "Profile contains a non-portable origin override; review its URL, branch and subpath"
                );
            }
        }
        for project in &self.projects {
            anyhow::ensure!(
                portable_remote(&project.repository_url, true)
                    && project.branch.as_deref().map_or(true, |value| portable_path(value, false))
                    && project.revision.as_deref().map_or(true, portable_atom)
                    && project.skills.iter().all(|skill| portable_path(&skill.subpath, false)),
                "Profile contains a non-portable project source; use a network repository URL and relative Skill paths"
            );
        }
        Ok(())
    }

    pub fn validate(&self) -> Result<()> {
        if self.profile_version > PROFILE_VERSION {
            anyhow::bail!(
                "Profile 由更新版本 (v{}) 创建，当前仅支持 v{}",
                self.profile_version,
                PROFILE_VERSION
            );
        }
        if self.profile_id.trim().is_empty() {
            anyhow::bail!("Profile 缺少 profileId");
        }
        let mut keys = BTreeSet::new();
        for skill in &self.skills {
            if skill.key.trim().is_empty()
                || skill.name.trim().is_empty()
                || skill.source_ref.trim().is_empty()
            {
                anyhow::bail!("Profile Skill 缺少 key、name 或 sourceRef");
            }
            if !keys.insert(skill.key.clone()) {
                anyhow::bail!("Profile 包含重复 Skill key: {}", skill.key);
            }
            if !matches!(skill.update_policy.as_str(), "latest" | "pinned" | "manual") {
                anyhow::bail!(
                    "Profile Skill {} 使用不支持的更新策略: {}",
                    skill.name,
                    skill.update_policy
                );
            }
        }
        let mut project_keys = BTreeSet::new();
        for project in &self.projects {
            if project.key.trim().is_empty() || project.repository_url.trim().is_empty() {
                anyhow::bail!("Profile 项目缺少 key 或 repositoryUrl");
            }
            if !project_keys.insert(project.key.clone()) {
                anyhow::bail!("Profile 包含重复项目 key: {}", project.key);
            }
            let mut subpaths = BTreeSet::new();
            for skill in &project.skills {
                if skill.name.trim().is_empty()
                    || skill.subpath.trim().is_empty()
                    || PathSafety::is_unsafe(&skill.subpath)
                {
                    anyhow::bail!("Profile 项目 Skill 包含无效名称或子路径");
                }
                if !subpaths.insert(skill.subpath.clone()) {
                    anyhow::bail!("Profile 项目包含重复 Skill 子路径: {}", skill.subpath);
                }
            }
        }
        Ok(())
    }
}

fn portable_atom(value: &str) -> bool {
    !value.is_empty()
        && !matches!(value, "." | "..")
        && value
            .bytes()
            .all(|ch| ch.is_ascii_alphanumeric() || b"-_.+".contains(&ch))
}

fn portable_path(value: &str, allow_root: bool) -> bool {
    (allow_root && value == ".")
        || (!value.is_empty()
            && !value.starts_with('~')
            && value.split('/').all(|part| {
                !matches!(part, "" | "." | "..")
                    && part.trim() == part
                    && !part
                        .chars()
                        .any(|ch| ch.is_control() || "\\:<>|\"?*#%".contains(ch))
            }))
}

fn portable_host(host: &str) -> bool {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    if host.is_empty() || host == "localhost" || host.ends_with(".localhost") {
        return false;
    }
    host.trim_matches(['[', ']'])
        .parse::<std::net::IpAddr>()
        .map_or(host.contains('.'), |ip| {
            !ip.is_loopback() && !ip.is_unspecified()
        })
}

fn portable_remote(value: &str, git: bool) -> bool {
    // Avoid URL parser normalization of paths or authority syntax before checking.
    if value
        .chars()
        .any(|ch| ch.is_control() || ch.is_whitespace() || "\\?#%".contains(ch))
    {
        return false;
    }
    let value = if git {
        value.strip_prefix("git+").unwrap_or(value)
    } else {
        value
    };
    if git {
        if let Some((host, path)) = value
            .strip_prefix("git@")
            .and_then(|raw| raw.split_once(':'))
        {
            return host
                .bytes()
                .all(|ch| ch.is_ascii_alphanumeric() || b".-".contains(&ch))
                && portable_host(&host.to_ascii_lowercase())
                && portable_path(path, false);
        }
    }
    let Some((scheme, remainder)) = value.split_once("://") else {
        return false;
    };
    let (authority, path) = remainder.split_once('/').unwrap_or((remainder, ""));
    let valid_authority = match scheme {
        "https" | "http" => !authority.contains('@'),
        "ssh" if git => authority
            .strip_prefix("git@")
            .unwrap_or(authority)
            .find('@')
            .is_none(),
        _ => return false,
    };
    let path = path.strip_suffix('/').unwrap_or(path);
    valid_authority
        && (!git && path.is_empty() || portable_path(path, false))
        && reqwest::Url::parse(value)
            .is_ok_and(|url| url.host_str().is_some_and(portable_host) && url.password().is_none())
}

fn portable_skill_source(kind: &str, raw: &str) -> bool {
    match kind {
        "git" => portable_remote(raw, true),
        "package" => {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct PackageRef {
                package: String,
                #[serde(default)]
                command: Option<String>,
            }
            serde_json::from_str::<PackageRef>(raw).is_ok_and(|source| {
                source.command.is_none() && portable_npm_package(&source.package)
            })
        }
        _ => false,
    }
}

fn portable_npm_package(value: &str) -> bool {
    let (scope, value) = if let Some(scoped) = value.strip_prefix('@') {
        let Some((scope, package)) = scoped.split_once('/') else {
            return false;
        };
        (Some(scope), package)
    } else {
        (None, value)
    };
    let (name, version) = value
        .split_once('@')
        .map_or((value, None), |(name, version)| (name, Some(version)));
    let package_part = |part: &str| {
        part.as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
            && part
                .bytes()
                .all(|ch| ch.is_ascii_alphanumeric() || b"-_.".contains(&ch))
    };
    scope.map_or(true, package_part)
        && package_part(name)
        && version.map_or(true, |version| {
            // Require an exact numeric triplet; allow prerelease and build identifiers,
            // not range operators, URL paths or shell fragments.
            let (version, build) = version
                .split_once('+')
                .map_or((version, None), |(left, right)| (left, Some(right)));
            let (version, prerelease) = version
                .split_once('-')
                .map_or((version, None), |(left, right)| (left, Some(right)));
            let valid_suffix = |value: &str| {
                value.split('.').all(|part| {
                    !part.is_empty()
                        && part
                            .bytes()
                            .all(|ch| ch.is_ascii_alphanumeric() || ch == b'-')
                })
            };
            version.split('.').count() == 3
                && version.split('.').all(|part| {
                    !part.is_empty()
                        && part.bytes().all(|ch| ch.is_ascii_digit())
                        && (part.len() == 1 || !part.starts_with('0'))
                })
                && prerelease.map_or(true, valid_suffix)
                && build.map_or(true, valid_suffix)
        })
}

struct PathSafety;

impl PathSafety {
    fn is_unsafe(value: &str) -> bool {
        let path = std::path::Path::new(value);
        path.is_absolute()
            || path.components().any(|component| {
                matches!(
                    component,
                    std::path::Component::ParentDir | std::path::Component::RootDir
                )
            })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ProfileConflict {
    pub path: String,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ProfileSyncReport {
    pub profile_id: String,
    pub device_id: String,
    pub remote_found: bool,
    pub uploaded: bool,
    pub changed: bool,
    pub conflicts: Vec<ProfileConflict>,
    pub conflict_strategy: String,
    pub conflicts_resolved: bool,
    pub installed: Vec<String>,
    pub updated: Vec<String>,
    pub deleted: Vec<String>,
    pub pending_deletions: Vec<String>,
    pub synced_targets: Vec<String>,
    pub removed_targets: Vec<String>,
    pub skipped_local: Vec<String>,
    pub project_repositories: Vec<String>,
    pub missing_projects: Vec<String>,
    pub failures: Vec<(String, String)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConflictStrategy {
    Abort,
    Local,
    Remote,
}

impl ConflictStrategy {
    pub fn parse(value: &str) -> Result<Self> {
        match value {
            "abort" => Ok(Self::Abort),
            "local" => Ok(Self::Local),
            "remote" => Ok(Self::Remote),
            _ => anyhow::bail!("冲突策略必须是 abort、local 或 remote"),
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Abort => "abort",
            Self::Local => "local",
            Self::Remote => "remote",
        }
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

fn normalize_source_ref(value: &str) -> String {
    let normalized = value
        .trim()
        .to_lowercase()
        .trim_start_matches("git+")
        .trim_start_matches("ssh://")
        .trim_start_matches("https://")
        .trim_start_matches("http://")
        .trim_start_matches("www.")
        .trim_end_matches(".git")
        .replace('\\', "/");
    normalized.replace("git@github.com:", "github.com/")
}

pub fn stable_skill_key(record: &SkillRecord) -> Option<String> {
    let source_ref = record.source_ref.as_deref()?;
    if !portable_skill_source(&record.source_type, source_ref)
        || !record
            .source_subpath
            .as_deref()
            .map_or(true, |path| portable_path(path, true))
    {
        return None;
    }
    let identity = format!(
        "{}\n{}\n{}\n{}",
        record.source_type.to_lowercase(),
        normalize_source_ref(source_ref),
        record.source_subpath.as_deref().unwrap_or_default(),
        record.name.trim().to_lowercase()
    );
    let digest = Sha256::digest(identity.as_bytes());
    Some(format!("v1:{}:{}", record.source_type, hex::encode(digest)))
}

fn portable_config(config: &AppConfig) -> PortableProfileConfig {
    PortableProfileConfig {
        language: config.language.clone(),
        git_cache_cleanup_days: config.git_cache_cleanup_days,
        git_cache_ttl_secs: config.git_cache_ttl_secs,
        origin_rules: config.origin_rules.clone(),
        explore_sources: config.explore_sources.clone(),
    }
}

fn apply_portable_config(store: &SkillStore, portable: &PortableProfileConfig) -> Result<()> {
    let mut current = load_app_config(store)?;
    current.language = portable.language.clone();
    current.git_cache_cleanup_days = portable.git_cache_cleanup_days;
    current.git_cache_ttl_secs = portable.git_cache_ttl_secs;
    current.origin_rules = portable.origin_rules.clone();
    current.explore_sources = portable.explore_sources.clone();
    save_app_config_impl(store, &current)?;
    if portable.language.is_none() {
        store.delete_setting("language")?;
    }
    Ok(())
}

fn load_document_setting(store: &SkillStore, key: &str) -> Result<Option<ProfileDocument>> {
    let Some(raw) = store.get_setting(key)? else {
        return Ok(None);
    };
    let document: ProfileDocument =
        serde_json::from_str(&raw).context("解析本机 Profile 同步状态失败")?;
    document
        .validate_for_sharing()
        .context("Local Profile baseline is not portable; review or repair it before exporting or synchronizing")?;
    Ok(Some(document))
}

fn profile_device_id(store: &SkillStore, dry_run: bool) -> Result<String> {
    Ok(store
        .get_setting(PROFILE_DEVICE_ID_KEY)?
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| {
            if dry_run {
                PREVIEW_DEVICE_ID.to_string()
            } else {
                Uuid::new_v4().to_string()
            }
        }))
}

fn profile_origin(store: &SkillStore, skill_id: &str) -> Result<Option<ProfileOriginOverride>> {
    let Some(origin) = store.get_skill_origin(skill_id)? else {
        return Ok(None);
    };
    if !origin.manual_override {
        return Ok(None);
    }
    Ok(Some(ProfileOriginOverride {
        origin_kind: origin.origin_kind,
        origin_role: origin.origin_role,
        provider: origin.provider,
        remote_url: origin.remote_url,
        owner: origin.owner,
        repo: origin.repo,
        branch: origin.branch,
        subpath: origin.subpath,
        update_strategy: origin.update_strategy,
        publish_strategy: origin.publish_strategy,
    }))
}

fn semantic_skill_equal(left: &ProfileSkill, right: &ProfileSkill) -> bool {
    left.key == right.key
        && left.name == right.name
        && left.source_type == right.source_type
        && left.source_ref == right.source_ref
        && left.source_subpath == right.source_subpath
        && left.update_policy == right.update_policy
        && left.pinned_revision == right.pinned_revision
        && left.pinned_content_digest == right.pinned_content_digest
        && left.targets == right.targets
        && left.tags == right.tags
        && left.origin_override == right.origin_override
        && left.deleted_at == right.deleted_at
}

fn project_key(repository_url: &str) -> String {
    let digest = Sha256::digest(normalize_repository_url(repository_url).as_bytes());
    format!("v1:project:{}", hex::encode(digest))
}

fn build_local_projects(
    store: &SkillStore,
    base: Option<&ProfileDocument>,
    device_id: &str,
    timestamp: i64,
) -> Result<Vec<ProfileProject>> {
    let mut projects: BTreeMap<String, ProfileProject> = base
        .into_iter()
        .flat_map(|document| document.projects.iter().cloned())
        .map(|project| (project.key.clone(), project))
        .collect();
    for inventory in known_project_inventories(store)? {
        let Some(repository) = inventory.repository else {
            continue;
        };
        let Some(repository_url) = repository.remote_url else {
            continue;
        };
        let mut skills: Vec<ProfileProjectSkill> = inventory
            .skills
            .into_iter()
            .filter(|skill| skill.tracked)
            .filter_map(|skill| {
                skill.repository_subpath.map(|subpath| ProfileProjectSkill {
                    name: skill.name,
                    subpath,
                    tools: skill.tools,
                })
            })
            .collect();
        skills.sort_by(|left, right| left.subpath.cmp(&right.subpath));
        if skills.is_empty() {
            continue;
        }
        let key = project_key(&repository_url);
        let mut project = ProfileProject {
            key: key.clone(),
            repository_url,
            branch: repository.branch,
            revision: repository.revision,
            skills,
            updated_at: timestamp,
            updated_by: device_id.to_string(),
        };
        if let Some(previous) = projects.get(&key) {
            let unchanged = previous.repository_url == project.repository_url
                && previous.branch == project.branch
                && previous.revision == project.revision
                && previous.skills == project.skills;
            if unchanged {
                project.updated_at = previous.updated_at;
                project.updated_by = previous.updated_by.clone();
            }
        }
        projects.insert(key, project);
    }
    Ok(projects.into_values().collect())
}

fn build_local_document(
    store: &SkillStore,
    base: Option<&ProfileDocument>,
    profile_id: &str,
    device_id: &str,
) -> Result<(ProfileDocument, Vec<String>)> {
    let timestamp = now_ms();
    let config = portable_config(&load_app_config(store)?);
    let projects = build_local_projects(store, base, device_id, timestamp)?;
    let base_skills: BTreeMap<&str, &ProfileSkill> = base
        .into_iter()
        .flat_map(|document| document.skills.iter())
        .map(|skill| (skill.key.as_str(), skill))
        .collect();
    let mut skills = Vec::new();
    let mut seen = BTreeSet::new();
    let mut skipped_local = Vec::new();

    for record in store.list_skills()? {
        let Some(key) = stable_skill_key(&record) else {
            anyhow::ensure!(
                !base_skills.values().any(|previous| {
                    previous.deleted_at.is_none()
                        && previous.name.trim().eq_ignore_ascii_case(record.name.trim())
                }),
                "Local Skill no longer has a portable source; resolve its shared Profile entry before synchronizing (no deletion was inferred)"
            );
            skipped_local.push(record.name);
            continue;
        };
        let mut targets: Vec<String> = store
            .list_skill_targets(&record.id)?
            .into_iter()
            .filter(|target| target.scope == "global" && !target.tool.starts_with("custom:"))
            .map(|target| target.tool)
            .collect();
        targets.sort();
        targets.dedup();
        let mut tags: Vec<String> = store
            .get_skill_tags(&record.id)?
            .into_iter()
            .map(|tag| tag.name)
            .collect();
        tags.sort_by_key(|tag| tag.to_lowercase());
        tags.dedup_by(|left, right| left.eq_ignore_ascii_case(right));

        let previous = base_skills.get(key.as_str()).copied();
        let is_git = record.source_type == "git";
        let revision = if is_git {
            record
                .source_revision
                .as_deref()
                .and_then(full_git_revision)
                .map(|oid| oid.to_string())
        } else {
            record
                .source_revision
                .clone()
                .or_else(|| previous.and_then(|item| item.pinned_revision.clone()))
        };
        let digest = if is_git && revision.is_some() {
            let preserved = previous
                .filter(|item| item.pinned_revision == revision)
                .and_then(|item| item.pinned_content_digest.as_deref())
                .filter(|digest| valid_profile_digest(digest))
                .map(str::to_string);
            preserved.or_else(|| {
                let central = std::path::Path::new(&record.central_path);
                // An older install without a known pristine baseline cannot issue a content lock.
                let baseline = record.content_hash.as_deref()?;
                (hash_dir(central).ok().as_deref() == Some(baseline))
                    .then(|| profile_content_digest(central).ok())
                    .flatten()
            })
        } else {
            None
        };
        let mut skill = ProfileSkill {
            key: key.clone(),
            name: record.name,
            source_type: record.source_type,
            source_ref: record.source_ref.unwrap_or_default(),
            source_subpath: record.source_subpath,
            update_policy: if is_git && revision.is_none() {
                "manual".to_string()
            } else if record.source_revision.is_some() {
                "pinned".to_string()
            } else {
                previous
                    .map(|item| item.update_policy.clone())
                    .unwrap_or_else(default_update_policy)
            },
            pinned_revision: revision,
            pinned_content_digest: digest,
            targets,
            tags,
            origin_override: profile_origin(store, &record.id)?,
            deleted_at: None,
            updated_at: timestamp,
            updated_by: device_id.to_string(),
        };
        if let Some(previous) = previous {
            if semantic_skill_equal(&skill, previous) {
                skill.updated_at = previous.updated_at;
                skill.updated_by = previous.updated_by.clone();
            }
        }
        seen.insert(key);
        skills.push(skill);
    }

    if let Some(base) = base {
        for previous in &base.skills {
            if !seen.contains(&previous.key) && previous.deleted_at.is_none() {
                let mut tombstone = previous.clone();
                tombstone.deleted_at = Some(timestamp);
                tombstone.updated_at = timestamp;
                tombstone.updated_by = device_id.to_string();
                skills.push(tombstone);
            } else if previous.deleted_at.is_some() && !seen.contains(&previous.key) {
                skills.push(previous.clone());
            }
        }
    }

    skills.sort_by(|left, right| left.key.cmp(&right.key));
    let (config_updated_at, config_updated_by) = match base {
        Some(base) if base.config == config => {
            (base.config_updated_at, base.config_updated_by.clone())
        }
        _ => (timestamp, device_id.to_string()),
    };
    Ok((
        ProfileDocument {
            profile_version: emitted_profile_version(&skills, base),
            profile_id: profile_id.to_string(),
            generation: base.map(|item| item.generation).unwrap_or(0),
            updated_at: timestamp,
            updated_by: device_id.to_string(),
            config,
            config_updated_at,
            config_updated_by,
            skills,
            projects,
        },
        skipped_local,
    ))
}

fn document_semantic_equal(left: &ProfileDocument, right: &ProfileDocument) -> bool {
    left.profile_id == right.profile_id
        && left.config == right.config
        && left.skills == right.skills
        && left.projects == right.projects
}

fn skill_map(document: Option<&ProfileDocument>) -> BTreeMap<String, ProfileSkill> {
    document
        .into_iter()
        .flat_map(|item| item.skills.iter().cloned())
        .map(|skill| (skill.key.clone(), skill))
        .collect()
}

fn project_map(document: Option<&ProfileDocument>) -> BTreeMap<String, ProfileProject> {
    document
        .into_iter()
        .flat_map(|item| item.projects.iter().cloned())
        .map(|project| (project.key.clone(), project))
        .collect()
}

fn skill_identity_equal(left: &ProfileSkill, right: &ProfileSkill) -> bool {
    left.key == right.key
        && left.name == right.name
        && left.source_type == right.source_type
        && left.source_ref == right.source_ref
        && left.source_subpath == right.source_subpath
        && left.update_policy == right.update_policy
        && left.pinned_revision == right.pinned_revision
        && left.pinned_content_digest == right.pinned_content_digest
        && left.origin_override == right.origin_override
        && left.deleted_at == right.deleted_at
}

fn union_sorted(values: impl IntoIterator<Item = String>, case_insensitive: bool) -> Vec<String> {
    let mut unique = BTreeMap::<String, String>::new();
    for value in values {
        let trimmed = value.trim();
        if trimmed.is_empty() {
            continue;
        }
        let key = if case_insensitive {
            trimmed.to_lowercase()
        } else {
            trimmed.to_string()
        };
        unique.entry(key).or_insert_with(|| trimmed.to_string());
    }
    unique.into_values().collect()
}

/// Merge concurrent edits that only extend a Skill's set-like fields. Source,
/// revision, ownership and deletion state must still agree exactly.
fn merge_compatible_skill(
    local: &ProfileSkill,
    remote: &ProfileSkill,
    device_id: &str,
) -> Option<ProfileSkill> {
    if !skill_identity_equal(local, remote) {
        return None;
    }
    let mut merged = if local.updated_at >= remote.updated_at {
        local.clone()
    } else {
        remote.clone()
    };
    merged.targets = union_sorted(
        local.targets.iter().chain(remote.targets.iter()).cloned(),
        false,
    );
    merged.tags = union_sorted(local.tags.iter().chain(remote.tags.iter()).cloned(), true);
    merged.updated_at = now_ms();
    merged.updated_by = device_id.to_string();
    Some(merged)
}

fn merge_documents(
    base: Option<&ProfileDocument>,
    local: &ProfileDocument,
    remote: Option<&ProfileDocument>,
    device_id: &str,
    strategy: ConflictStrategy,
) -> (ProfileDocument, Vec<ProfileConflict>) {
    if base.is_none() {
        if let Some(remote) = remote {
            let mut merged = remote.clone();
            let mut skills = skill_map(Some(remote));
            let mut conflicts = Vec::new();
            for (key, local_skill) in skill_map(Some(local)) {
                if let Some(remote_skill) = skills.get(&key) {
                    if !semantic_skill_equal(remote_skill, &local_skill) {
                        if let Some(union) =
                            merge_compatible_skill(&local_skill, remote_skill, device_id)
                        {
                            skills.insert(key.clone(), union);
                        } else {
                            conflicts.push(ProfileConflict {
                                path: format!("skills.{key}"),
                                reason: "首次连接时本机和远端的同源 Skill 来源、revision 或删除状态不一致".to_string(),
                            });
                            if strategy == ConflictStrategy::Local {
                                skills.insert(key.clone(), local_skill.clone());
                            }
                        }
                    }
                } else {
                    skills.insert(key, local_skill);
                }
            }
            merged.skills = skills.into_values().collect();
            let mut projects = project_map(Some(remote));
            for (key, local_project) in project_map(Some(local)) {
                if let Some(remote_project) = projects.get(&key) {
                    if remote_project != &local_project {
                        conflicts.push(ProfileConflict {
                            path: format!("projects.{key}"),
                            reason:
                                "首次连接时本机和远端的同一项目仓库 revision 或 Skill 清单不一致"
                                    .to_string(),
                        });
                        if strategy == ConflictStrategy::Local {
                            projects.insert(key, local_project);
                        }
                    }
                } else {
                    projects.insert(key, local_project);
                }
            }
            merged.projects = projects.into_values().collect();
            merged.updated_at = now_ms();
            merged.updated_by = device_id.to_string();
            return (merged, conflicts);
        }
        return (local.clone(), Vec::new());
    }

    let base = base.expect("checked above");
    let remote = remote.unwrap_or(base);
    let mut conflicts = Vec::new();
    let config = if local.config == base.config {
        remote.config.clone()
    } else if remote.config == base.config || local.config == remote.config {
        local.config.clone()
    } else {
        conflicts.push(ProfileConflict {
            path: "config".to_string(),
            reason: "本机和远端同时修改了共享配置".to_string(),
        });
        if strategy == ConflictStrategy::Local {
            local.config.clone()
        } else {
            remote.config.clone()
        }
    };

    let base_map = skill_map(Some(base));
    let local_map = skill_map(Some(local));
    let remote_map = skill_map(Some(remote));
    let keys: BTreeSet<String> = base_map
        .keys()
        .chain(local_map.keys())
        .chain(remote_map.keys())
        .cloned()
        .collect();
    let mut skills = Vec::new();
    for key in keys {
        let base_skill = base_map.get(&key);
        let local_skill = local_map.get(&key);
        let remote_skill = remote_map.get(&key);
        let selected = if local_skill == base_skill {
            remote_skill.cloned()
        } else if remote_skill == base_skill || local_skill == remote_skill {
            local_skill.cloned()
        } else if let (Some(local_skill), Some(remote_skill)) = (local_skill, remote_skill) {
            if let Some(union) = merge_compatible_skill(local_skill, remote_skill, device_id) {
                Some(union)
            } else {
                conflicts.push(ProfileConflict {
                    path: format!("skills.{key}"),
                    reason: "本机和远端同时修改了同一 Skill 的来源、revision 或删除状态"
                        .to_string(),
                });
                if strategy == ConflictStrategy::Local {
                    Some(local_skill.clone())
                } else {
                    Some(remote_skill.clone())
                }
            }
        } else {
            conflicts.push(ProfileConflict {
                path: format!("skills.{key}"),
                reason: "一台设备删除了 Skill，另一台设备仍保留或修改了它".to_string(),
            });
            if strategy == ConflictStrategy::Local {
                local_skill.cloned().or_else(|| remote_skill.cloned())
            } else {
                remote_skill.cloned().or_else(|| local_skill.cloned())
            }
        };
        if let Some(skill) = selected {
            skills.push(skill);
        }
    }
    skills.sort_by(|left, right| left.key.cmp(&right.key));
    let base_projects = project_map(Some(base));
    let local_projects = project_map(Some(local));
    let remote_projects = project_map(Some(remote));
    let project_keys: BTreeSet<String> = base_projects
        .keys()
        .chain(local_projects.keys())
        .chain(remote_projects.keys())
        .cloned()
        .collect();
    let mut projects = Vec::new();
    for key in project_keys {
        let base_project = base_projects.get(&key);
        let local_project = local_projects.get(&key);
        let remote_project = remote_projects.get(&key);
        let selected = if local_project == base_project {
            remote_project.cloned()
        } else if remote_project == base_project || local_project == remote_project {
            local_project.cloned()
        } else {
            conflicts.push(ProfileConflict {
                path: format!("projects.{key}"),
                reason: "本机和远端同时修改了同一项目仓库 revision 或 Skill 清单".to_string(),
            });
            if strategy == ConflictStrategy::Local {
                local_project.cloned().or_else(|| remote_project.cloned())
            } else {
                remote_project.cloned().or_else(|| local_project.cloned())
            }
        };
        if let Some(project) = selected {
            projects.push(project);
        }
    }
    projects.sort_by(|left, right| left.key.cmp(&right.key));
    let timestamp = now_ms();
    (
        ProfileDocument {
            profile_version: emitted_profile_version(&skills, Some(remote))
                .max(local.profile_version),
            profile_id: remote.profile_id.clone(),
            generation: remote.generation.max(local.generation),
            updated_at: timestamp,
            updated_by: device_id.to_string(),
            config_updated_at: if config == local.config {
                local.config_updated_at
            } else {
                remote.config_updated_at
            },
            config_updated_by: if config == local.config {
                local.config_updated_by.clone()
            } else {
                remote.config_updated_by.clone()
            },
            config,
            skills,
            projects,
        },
        conflicts,
    )
}

fn apply_tags(store: &SkillStore, skill_id: &str, names: &[String]) -> Result<()> {
    let mut known: HashMap<String, i64> = store
        .list_tags_with_counts()?
        .into_iter()
        .map(|tag| (tag.name.to_lowercase(), tag.id))
        .collect();
    let mut ids = Vec::new();
    for name in names {
        let normalized = name.trim().to_lowercase();
        if normalized.is_empty() {
            continue;
        }
        let id = if let Some(id) = known.get(&normalized) {
            *id
        } else {
            let tag = store.create_tag(name)?;
            known.insert(normalized, tag.id);
            tag.id
        };
        ids.push(id);
    }
    store.set_skill_tags(skill_id, &ids)
}

fn apply_origin_override(
    store: &SkillStore,
    skill_id: &str,
    override_value: Option<&ProfileOriginOverride>,
) -> Result<()> {
    let Some(origin) = override_value else {
        return Ok(());
    };
    store.upsert_skill_origin(&SkillOriginRecord {
        skill_id: skill_id.to_string(),
        origin_kind: origin.origin_kind.clone(),
        origin_role: origin.origin_role.clone(),
        provider: origin.provider.clone(),
        remote_url: origin.remote_url.clone(),
        owner: origin.owner.clone(),
        repo: origin.repo.clone(),
        branch: origin.branch.clone(),
        subpath: origin.subpath.clone(),
        update_strategy: origin.update_strategy.clone(),
        publish_strategy: origin.publish_strategy.clone(),
        manual_override: true,
        reason: Some("restored from synchronized profile".to_string()),
        updated_at: now_ms(),
    })
}

fn git_profile_lock(desired: &ProfileSkill) -> Result<(git2::Oid, &str)> {
    let revision = desired
        .pinned_revision
        .as_deref()
        .and_then(full_git_revision)
        .context(
            "Missing full Git commit; reinstall or update explicitly and re-export the Profile",
        )?;
    let digest = desired.pinned_content_digest.as_deref().filter(|digest| valid_profile_digest(digest))
        .context("Missing or invalid content digest; reinstall or update explicitly and re-export the Profile")?;
    Ok((revision, digest))
}

fn verify_installed_git_lock(
    record: &SkillRecord,
    desired: &ProfileSkill,
    revision: git2::Oid,
    digest: &str,
) -> Result<()> {
    if record.source_type != "git"
        || !record.source_ref.as_deref().is_some_and(|source| {
            normalize_source_ref(source) == normalize_source_ref(&desired.source_ref)
        })
        || record.source_subpath != desired.source_subpath
        || record
            .source_revision
            .as_deref()
            .and_then(full_git_revision)
            != Some(revision)
    {
        anyhow::bail!("Existing Skill source or revision differs from the Profile; left unchanged");
    }
    let actual = profile_content_digest(std::path::Path::new(&record.central_path))?;
    if !actual.eq_ignore_ascii_case(digest) {
        anyhow::bail!("Existing Skill content digest differs from the Profile; left unchanged");
    }
    Ok(())
}

fn stage_git_lock(
    store: &SkillStore,
    desired: &ProfileSkill,
    existing: Option<&SkillRecord>,
) -> Result<Option<StagedGitSkill>> {
    let (revision, digest) = git_profile_lock(desired)?;
    if let Some(record) = existing {
        verify_installed_git_lock(record, desired, revision, digest)?;
        return Ok(None);
    }
    stage_pinned_git_skill(
        store,
        &desired.source_ref,
        desired.source_subpath.as_deref(),
        &desired.name,
        revision,
        digest,
    )
    .map(Some)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum StepKind {
    Verify,
    Config,
    Install,
    Tags,
    Origin,
    Target,
    Remove,
    Delete,
    Upload,
    Baseline,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum StepStatus {
    Pending,
    Unknown,
    Completed,
    Failed,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct ProfileStep {
    pub kind: StepKind,
    pub name: String,
    pub tool: String,
    pub status: StepStatus,
}

impl ProfileStep {
    fn pending(kind: StepKind, name: &str, tool: &str) -> Self {
        Self {
            kind,
            name: name.into(),
            tool: tool.into(),
            status: StepStatus::Pending,
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct ProfileReceipt {
    pub run_id: String,
    pub attempt: u64,
    pub strategy: String,
    pub apply_deletions: bool,
    pub steps: Vec<ProfileStep>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SavedReceipt {
    receipt: ProfileReceipt,
    database: String,
    endpoint: String,
    remote: String,
    goal: String,
    checkpoint: Option<String>,
    upload_digest: Option<String>,
}

fn fingerprint(value: &impl Serialize) -> Result<String> {
    Ok(hex::encode(Sha256::digest(serde_json::to_vec(value)?)))
}

fn profile_goal(document: &ProfileDocument) -> Result<String> {
    // Generated timestamps and first-use IDs can change even when every intended effect is identical.
    let mut goal = document.clone();
    goal.profile_id.clear();
    goal.updated_at = 0;
    goal.updated_by.clear();
    goal.generation = 0;
    goal.config_updated_at = 0;
    goal.config_updated_by.clear();
    goal.skills.sort_by(|left, right| left.key.cmp(&right.key));
    goal.projects
        .sort_by(|left, right| left.key.cmp(&right.key));
    for skill in &mut goal.skills {
        skill.updated_at = 0;
        skill.updated_by.clear();
        skill.deleted_at = skill.deleted_at.map(|_| 1);
    }
    for project in &mut goal.projects {
        project.updated_at = 0;
        project.updated_by.clear();
    }
    fingerprint(&goal)
}

fn endpoint_id(webdav: &WebDavConfig) -> Result<String> {
    fingerprint(&(&webdav.url, &webdav.user, &webdav.remote_dir))
}

fn read_receipt(store: &SkillStore) -> Result<Option<(SavedReceipt, String)>> {
    let Some(raw) = store.read_profile_receipt()? else {
        return Ok(None);
    };
    let (checksum, saved): (String, SavedReceipt) =
        serde_json::from_str(&raw).context("Invalid Profile receipt")?;
    anyhow::ensure!(
        checksum == fingerprint(&saved)?
            && saved.database == fingerprint(&store.db_path().canonicalize()?)?,
        "Damaged Profile receipt or different local database"
    );
    Ok(Some((saved, raw)))
}

pub(crate) fn optional_profile_receipt(store: &SkillStore) -> Result<Option<ProfileReceipt>> {
    Ok(read_receipt(store)?.map(|(saved, _)| saved.receipt))
}

pub(crate) fn latest_profile_receipt(store: &SkillStore) -> Result<ProfileReceipt> {
    optional_profile_receipt(store)?.context("No local Profile execution receipt")
}

#[derive(Default)]
struct Journal {
    saved: Option<SavedReceipt>,
    previous: Option<String>,
}

impl Journal {
    fn start(
        store: &SkillStore,
        prepared: &PreparedProfile,
        apply_deletions: bool,
    ) -> Result<Self> {
        let mut steps = Vec::new();
        if prepared.report.changed {
            steps.push(ProfileStep::pending(StepKind::Upload, "", ""));
        }
        steps.push(ProfileStep::pending(StepKind::Baseline, "", ""));
        Ok(Self {
            previous: read_receipt(store)?.map(|(_, raw)| raw),
            saved: Some(SavedReceipt {
                receipt: ProfileReceipt {
                    run_id: Uuid::new_v4().to_string(),
                    attempt: 1,
                    strategy: prepared.report.conflict_strategy.clone(),
                    apply_deletions,
                    steps,
                },
                database: fingerprint(&store.db_path().canonicalize()?)?,
                endpoint: endpoint_id(&prepared.webdav)?,
                remote: fingerprint(&(&prepared.remote_digest, &prepared.remote_etag))?,
                goal: profile_goal(&prepared.merged)?,
                checkpoint: None,
                upload_digest: None,
            }),
        })
    }

    fn save(&mut self, store: &SkillStore) -> Result<()> {
        if let Some(saved) = &self.saved {
            let raw = serde_json::to_string(&(fingerprint(saved)?, saved))?;
            store.save_profile_receipt(self.previous.as_deref(), &raw)?;
            self.previous = Some(raw);
        }
        Ok(())
    }

    // The outer error stops execution on journal failure; the inner result preserves normal reporting.
    fn step<T>(
        &mut self,
        store: &SkillStore,
        kind: StepKind,
        name: &str,
        tool: &str,
        action: impl FnOnce() -> Result<T>,
    ) -> Result<Result<T>> {
        let Some(saved) = self.saved.as_mut() else {
            return Ok(action());
        };
        let steps = &mut saved.receipt.steps;
        let index = steps
            .iter()
            .position(|s| s.kind == kind && s.name == name && s.tool == tool)
            .unwrap_or_else(|| {
                let index = steps
                    .iter()
                    .position(|s| matches!(s.kind, StepKind::Upload | StepKind::Baseline))
                    .unwrap_or(steps.len());
                steps.insert(index, ProfileStep::pending(kind, name, tool));
                index
            });
        steps[index].status = StepStatus::Unknown;
        self.save(store)?;
        let result = action();
        let status = match &result {
            Ok(_) => StepStatus::Completed,
            Err(error)
                if kind == StepKind::Upload
                    && !error.to_string().starts_with("PROFILE_REMOTE_CONFLICT|") =>
            {
                StepStatus::Unknown
            }
            Err(_) => StepStatus::Failed,
        };
        if let Some(saved) = self.saved.as_mut() {
            saved.receipt.steps[index].status = status;
        }
        self.save(store)?;
        Ok(result)
    }
}

fn apply_document(
    store: &SkillStore,
    document: &ProfileDocument,
    apply_deletions: bool,
    report: &mut ProfileSyncReport,
    journal: &mut Journal,
    before_write: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let mut existing: HashMap<String, SkillRecord> = store
        .list_skills()?
        .into_iter()
        .filter_map(|record| stable_skill_key(&record).map(|key| (key, record)))
        .collect();

    // No settings, tombstones, installs or targets may change until every live Git pin is verified.
    let mut staged = HashMap::new();
    let mut destinations = BTreeSet::new();
    let mut rejected = BTreeSet::new();
    for desired in &document.skills {
        if let Some(record) = existing.get(&desired.key) {
            if record.source_type != desired.source_type
                || !record.source_ref.as_deref().is_some_and(|source| {
                    normalize_source_ref(source) == normalize_source_ref(&desired.source_ref)
                })
                || record.source_subpath != desired.source_subpath
                || !record.name.trim().eq_ignore_ascii_case(desired.name.trim())
            {
                rejected.insert(desired.key.as_str());
                report.failures.push((
                    desired.name.clone(),
                    "Profile entry does not match the local Skill source; left unchanged".into(),
                ));
            }
        }
    }
    for desired in document
        .skills
        .iter()
        .filter(|skill| skill.deleted_at.is_none() && !rejected.contains(skill.key.as_str()))
    {
        if !existing.contains_key(&desired.key)
            && !destinations.insert(desired.name.trim().to_lowercase())
        {
            report.failures.push((
                desired.name.clone(),
                "Duplicate Profile Skill destination".into(),
            ));
            continue;
        }
        if desired.source_type != "git" {
            if !existing.contains_key(&desired.key) {
                report.failures.push((
                    desired.name.clone(),
                    "Manual installation required; Profile does not run package or unknown installers".into(),
                ));
            }
            continue;
        }
        match stage_git_lock(store, desired, existing.get(&desired.key)) {
            Ok(Some(skill)) => {
                staged.insert(&desired.key, skill);
            }
            Ok(None) => {}
            Err(error) => report.failures.push((
                desired.name.clone(),
                format!("Git Profile lock not restored: {error:#}"),
            )),
        }
    }
    before_write()?;
    if !report.failures.is_empty() {
        if let Some(saved) = journal.saved.as_mut() {
            for (name, _) in &report.failures {
                let mut step = ProfileStep::pending(StepKind::Verify, name, "");
                step.status = StepStatus::Failed;
                saved.receipt.steps.insert(0, step);
            }
            journal.save(store)?;
        }
        return Ok(());
    }
    journal.step(store, StepKind::Config, "", "", || {
        apply_portable_config(store, &document.config)
    })??;
    for desired in &document.skills {
        if desired.deleted_at.is_some() {
            if let Some(record) = existing.remove(&desired.key) {
                if apply_deletions {
                    match journal.step(store, StepKind::Delete, &record.name, "", || {
                        delete_skill_cli(store, &record.id)
                    })? {
                        Ok(()) => report.deleted.push(record.name),
                        Err(error) => report
                            .failures
                            .push((record.name, format!("删除失败: {error:#}"))),
                    }
                } else {
                    report.pending_deletions.push(record.name);
                }
            }
            continue;
        }

        let record = if let Some(skill) = staged.remove(&desired.key) {
            match journal.step(store, StepKind::Install, &desired.name, "", || {
                skill.install(store)
            })? {
                Ok(record) => {
                    report.installed.push(record.name.clone());
                    record
                }
                Err(error) => {
                    report.failures.push((
                        desired.name.clone(),
                        format!("Git Profile lock not restored: {error:#}"),
                    ));
                    return Ok(());
                }
            }
        } else if let Some(record) = existing.get(&desired.key).cloned() {
            record
        } else {
            anyhow::bail!("Profile Skill was not staged; manual installation required");
        };

        if let Err(error) = journal.step(store, StepKind::Tags, &record.name, "", || {
            apply_tags(store, &record.id, &desired.tags)
        })? {
            report
                .failures
                .push((record.name.clone(), format!("恢复标签失败: {error:#}")));
        }
        if let Err(error) = journal.step(store, StepKind::Origin, &record.name, "", || {
            apply_origin_override(store, &record.id, desired.origin_override.as_ref())
        })? {
            report
                .failures
                .push((record.name.clone(), format!("恢复来源覆盖失败: {error:#}")));
        }

        let desired_targets: BTreeSet<&str> = desired.targets.iter().map(String::as_str).collect();
        for target in store.list_skill_targets(&record.id)? {
            if target.scope == "global"
                && !target.tool.starts_with("custom:")
                && !desired_targets.contains(target.tool.as_str())
            {
                match journal.step(store, StepKind::Remove, &record.name, &target.tool, || {
                    unsync_skill_cli(store, &record.id, &target.tool)
                })? {
                    Ok(()) => report
                        .removed_targets
                        .push(format!("{} → {}", record.name, target.tool)),
                    Err(error) => report.failures.push((
                        record.name.clone(),
                        format!("移除目标 {} 失败: {error:#}", target.tool),
                    )),
                }
            }
        }
        for tool in &desired.targets {
            apply_target(store, journal, report, &record, tool)?;
        }
    }
    let local_projects: BTreeSet<String> = known_project_inventories(store)?
        .into_iter()
        .filter_map(|inventory| inventory.repository?.remote_url)
        .map(|url| normalize_repository_url(&url))
        .collect();
    for project in &document.projects {
        report
            .project_repositories
            .push(project.repository_url.clone());
        if !local_projects.contains(&normalize_repository_url(&project.repository_url)) {
            report.missing_projects.push(project.repository_url.clone());
        }
    }
    report.project_repositories.sort();
    report.project_repositories.dedup();
    report.missing_projects.sort();
    report.missing_projects.dedup();
    Ok(())
}

fn apply_target(
    store: &SkillStore,
    journal: &mut Journal,
    report: &mut ProfileSyncReport,
    record: &SkillRecord,
    tool: &str,
) -> Result<()> {
    match journal.step(store, StepKind::Target, &record.name, tool, || {
        sync_skill_target_cli(store, &record.id, tool, "global", None)
    })? {
        Ok(_) => report
            .synced_targets
            .push(format!("{} → {}", record.name, tool)),
        Err(error) => report.failures.push((
            record.name.clone(),
            format!("同步目标 {tool} 失败: {error:#}"),
        )),
    }
    Ok(())
}

fn bound_profile_id(
    store: &SkillStore,
    base: Option<&ProfileDocument>,
    incoming: Option<&ProfileDocument>,
) -> Result<Option<String>> {
    let mut bound = store
        .get_setting(PROFILE_ID_KEY)?
        .filter(|id| !id.trim().is_empty());
    for document in [base, incoming].into_iter().flatten() {
        if bound.as_ref().is_some_and(|id| id != &document.profile_id) {
            anyhow::bail!("Profile ID 与当前设备绑定不一致");
        }
        bound = Some(document.profile_id.clone());
    }
    Ok(bound)
}

struct PreparedProfile {
    webdav: WebDavConfig,
    remote_etag: Option<String>,
    remote_digest: Option<String>,
    remote_document: Option<ProfileDocument>,
    generation: u64,
    local: ProfileDocument,
    merged: ProfileDocument,
    report: ProfileSyncReport,
}

fn prepare_profile(
    store: &SkillStore,
    dry_run: bool,
    strategy: ConflictStrategy,
) -> Result<PreparedProfile> {
    let webdav = load_app_config(store)?.webdav.context("WebDAV 未配置")?;
    let client = WebDavClient::new(&webdav)?;
    let remote = client.get_profile_optional(&profile_remote_path(&webdav.remote_dir))?;
    let remote_document: Option<ProfileDocument> = remote
        .as_ref()
        .map(|response| serde_json::from_str(&response.body))
        .transpose()
        .context("解析远端 Profile 失败")?;
    if let Some(document) = &remote_document {
        document
            .validate_for_sharing()
            .context("Remote Profile is not portable; review it before synchronizing")?;
    }
    let base = load_document_setting(store, PROFILE_BASE_KEY)?;
    let device_id = profile_device_id(store, dry_run)?;
    let profile_id = bound_profile_id(store, base.as_ref(), remote_document.as_ref())?
        .unwrap_or_else(|| {
            if dry_run {
                PREVIEW_PROFILE_ID.to_string()
            } else {
                Uuid::new_v4().to_string()
            }
        });
    let (local, skipped_local) =
        build_local_document(store, base.as_ref(), &profile_id, &device_id)?;
    local.validate_for_sharing()?;
    let (merged, conflicts) = merge_documents(
        base.as_ref(),
        &local,
        remote_document.as_ref(),
        &device_id,
        strategy,
    );
    merged.validate_for_sharing()?;
    let changed = remote_document
        .as_ref()
        .map(|remote| !document_semantic_equal(&merged, remote))
        .unwrap_or(true);
    let report = ProfileSyncReport {
        profile_id,
        device_id,
        remote_found: remote_document.is_some(),
        changed,
        conflicts,
        conflict_strategy: strategy.as_str().to_string(),
        conflicts_resolved: strategy != ConflictStrategy::Abort,
        skipped_local,
        ..ProfileSyncReport::default()
    };
    Ok(PreparedProfile {
        webdav,
        remote_digest: remote
            .as_ref()
            .map(|response| hex::encode(Sha256::digest(response.body.as_bytes()))),
        remote_etag: remote.and_then(|response| response.etag),
        generation: remote_document
            .as_ref()
            .map_or(0, |remote| remote.generation)
            .max(base.as_ref().map_or(0, |base| base.generation)),
        remote_document,
        local,
        merged,
        report,
    })
}

#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ProfilePreview {
    #[serde(skip)]
    local_binding: String,
    pub token: String,
    pub strategy: String,
    pub apply_deletions: bool,
    pub installs: Vec<String>,
    pub target_adds: Vec<String>,
    pub target_removals: Vec<String>,
    pub target_refreshes: Vec<String>,
    pub deletions: Vec<String>,
    pub pending_deletions: Vec<String>,
    pub config_changes: Vec<&'static str>,
    pub metadata_changes: Vec<String>,
    pub blockers: Vec<String>,
    pub will_upload: bool,
}

fn strong_etag(etag: &str) -> bool {
    etag.len() >= 2
        && etag.starts_with('"')
        && etag.ends_with('"')
        && etag[1..etag.len() - 1]
            .bytes()
            .all(|b| b == b'!' || (b'#'..=b'~').contains(&b) || b >= 128)
}

fn path_state(path: &Path) -> Result<String> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok("missing".into()),
        Err(_) => anyhow::bail!("Cannot inspect a Profile path"),
    };
    if super::sync_engine::link_mode_at(path).is_some() {
        let target = std::fs::read_link(path)
            .map_err(|_| anyhow::anyhow!("Cannot inspect a Profile link"))?;
        return Ok(format!("link:{}", target.display()));
    }
    if meta.is_dir() {
        return profile_content_digest(path)
            .map_err(|_| anyhow::anyhow!("Cannot verify a Profile directory"));
    }
    anyhow::bail!("Expected a Profile directory, not a file")
}

fn preview_parent_binding(path: &Path) -> Result<PathBuf> {
    // A missing destination can still be redirected by replacing one of its
    // parent directories with a link. Bind the nearest resolvable directory
    // without scanning unrelated files in the Agent directory.
    for parent in path.ancestors().skip(1) {
        let parent = if parent.as_os_str().is_empty() {
            Path::new(".")
        } else {
            parent
        };
        match std::fs::canonicalize(parent) {
            Ok(resolved) => return Ok(resolved),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => anyhow::bail!("Cannot inspect a Profile destination parent"),
        }
    }
    anyhow::bail!("Cannot resolve a Profile destination parent")
}

fn preview_changes(
    store: &SkillStore,
    prepared: &PreparedProfile,
    apply_deletions: bool,
) -> Result<ProfilePreview> {
    let mut plan = ProfilePreview {
        strategy: prepared.report.conflict_strategy.clone(),
        apply_deletions,
        ..Default::default()
    };
    if !prepared.report.conflicts_resolved && !prepared.report.conflicts.is_empty() {
        plan.blockers.push(format!(
            "{} unresolved Profile conflict(s)",
            prepared.report.conflicts.len()
        ));
    }
    if prepared.report.changed
        && prepared.report.remote_found
        && !prepared.remote_etag.as_deref().is_some_and(strong_etag)
    {
        plan.blockers
            .push("Updating the existing Profile requires a strong WebDAV ETag".into());
    }
    let current = &prepared.local.config;
    let next = &prepared.merged.config;
    for (key, changed) in [
        ("language", current.language != next.language),
        (
            "gitCacheCleanupDays",
            current.git_cache_cleanup_days != next.git_cache_cleanup_days,
        ),
        (
            "gitCacheTtlSecs",
            current.git_cache_ttl_secs != next.git_cache_ttl_secs,
        ),
        ("originRules", current.origin_rules != next.origin_rules),
        (
            "exploreSources",
            current.explore_sources != next.explore_sources,
        ),
    ] {
        if changed {
            plan.config_changes.push(key);
        }
    }
    let central = super::central_repo::resolve_central_repo_path_cli(store)?;
    let installed: HashMap<_, _> = store
        .list_skills()?
        .into_iter()
        .filter_map(|record| stable_skill_key(&record).map(|key| (key, record)))
        .collect();
    let mut paths = BTreeSet::new();
    let mut destinations = BTreeSet::new();
    for desired in &prepared.merged.skills {
        let existing = installed.get(&desired.key);
        let name = existing.map_or(desired.name.as_str(), |record| record.name.as_str());
        if name.is_empty()
            || name.ends_with(['.', ' '])
            || name.contains(['/', '\\', ':'])
            || name.chars().any(char::is_control)
        {
            plan.blockers.push("Unsafe Profile Skill name".into());
            continue;
        }
        let mut current_targets = BTreeMap::new();
        if let Some(record) = existing {
            paths.insert(PathBuf::from(&record.central_path));
            for target in store.list_skill_targets(&record.id)? {
                let tracked = target.scope == "global" && !target.tool.starts_with("custom:");
                if tracked || (desired.deleted_at.is_some() && apply_deletions) {
                    paths.insert(PathBuf::from(&target.target_path));
                    if desired.deleted_at.is_some() && apply_deletions {
                        let tool = if target.tool.starts_with("custom:") {
                            "custom"
                        } else {
                            &target.tool
                        };
                        plan.target_removals.push(format!("{name} → {tool}"));
                    } else if tracked {
                        current_targets.insert(target.tool, PathBuf::from(target.target_path));
                    }
                }
            }
        }
        if desired.deleted_at.is_some() {
            if existing.is_some() {
                if apply_deletions {
                    plan.deletions.push(name.into());
                } else {
                    plan.pending_deletions.push(name.into());
                }
            }
            continue;
        }
        if existing.is_none() {
            plan.installs.push(name.into());
            if desired.source_type != "git" {
                plan.blockers.push(format!(
                    "{name}: guarded apply cannot execute package or unknown installers"
                ));
                continue;
            }
            let path = central.join(name);
            if !destinations.insert(name.to_lowercase()) || std::fs::symlink_metadata(&path).is_ok()
            {
                plan.blockers
                    .push(format!("{name}: destination already in use"));
            } else {
                paths.insert(path);
            }
        } else if let Some(local) = prepared.local.skills.iter().find(|s| s.key == desired.key) {
            if local.tags != desired.tags || local.origin_override != desired.origin_override {
                plan.metadata_changes.push(name.into());
            }
        }
        if desired.source_type == "git" {
            match git_profile_lock(desired) {
                Err(_) => plan
                    .blockers
                    .push(format!("{name}: missing or invalid Git lock")),
                Ok((revision, digest)) => {
                    if let Some(record) = existing {
                        if verify_installed_git_lock(record, desired, revision, digest).is_err() {
                            plan.blockers
                                .push(format!("{name}: installed Skill differs from the Git lock"));
                        }
                    }
                }
            }
        }
        let wanted: BTreeSet<_> = desired.targets.iter().cloned().collect();
        for tool in current_targets
            .keys()
            .filter(|tool| !wanted.contains(*tool))
        {
            plan.target_removals.push(format!("{name} → {tool}"));
        }
        for tool in wanted {
            if super::tool_adapters::adapter_by_key(&tool).is_none() {
                plan.blockers.push(format!("{name}: unsupported target"));
                continue;
            }
            let root = resolve_tool_global_dir(&tool, store)?;
            let path = PathBuf::from(root).join(name);
            if let Some(registered) = current_targets.get(&tool) {
                if registered != &path {
                    plan.blockers.push(format!(
                        "{name} → {tool}: target path differs from the registered destination"
                    ));
                    continue;
                }
                plan.target_refreshes.push(format!("{name} → {tool}"));
            } else {
                if std::fs::symlink_metadata(&path).is_ok() {
                    plan.blockers.push(format!(
                        "{name} → {tool}: unregistered target already exists"
                    ));
                    continue;
                }
                plan.target_adds.push(format!("{name} → {tool}"));
            }
            paths.insert(path);
        }
    }
    plan.will_upload = prepared.report.changed && plan.blockers.is_empty();

    // Bind persisted state, not generated merge timestamps or first-run placeholder IDs.
    let mut digest = Sha256::new();
    digest.update(store.profile_database_digest()?);
    digest.update(serde_json::to_vec(&store.db_path().canonicalize()?)?);
    for project in &prepared.local.projects {
        digest.update(serde_json::to_vec(&(
            &project.key,
            &project.branch,
            &project.revision,
            &project.skills,
        ))?);
    }
    for path in paths {
        let state = path_state(&path)?;
        let parent = preview_parent_binding(&path)?;
        digest.update(serde_json::to_vec(&(path, state, parent))?);
    }
    plan.local_binding = hex::encode(digest.finalize());
    plan.token = fingerprint(&(
        "skilldo/profile-preview/v3",
        &plan.local_binding,
        endpoint_id(&prepared.webdav)?,
        &prepared.remote_digest,
        &prepared.remote_etag,
        &plan,
    ))?;
    Ok(plan)
}

fn verify_preview(
    store: &SkillStore,
    prepared: &PreparedProfile,
    apply_deletions: bool,
    token: &str,
) -> Result<ProfilePreview> {
    let plan = preview_changes(store, prepared, apply_deletions)?;
    if plan.token != token {
        anyhow::bail!(
            "Profile preview is stale or does not match the requested options; preview again"
        );
    }
    Ok(plan)
}

pub(crate) fn preview_profile(
    store: &SkillStore,
    apply_deletions: bool,
    strategy: ConflictStrategy,
) -> Result<ProfilePreview> {
    preview_changes(
        store,
        &prepare_profile(store, true, strategy)?,
        apply_deletions,
    )
}

pub(crate) fn apply_profile_preview(
    store: &SkillStore,
    apply_deletions: bool,
    strategy: ConflictStrategy,
    token: &str,
) -> Result<ProfileSyncReport> {
    let prepared = prepare_profile(store, false, strategy)?;
    apply_prepared_profile(store, prepared, apply_deletions, Some(token))
}

/// Compare and optionally synchronize the local desired state with WebDAV.
pub fn synchronize_profile(
    store: &SkillStore,
    dry_run: bool,
    apply_deletions: bool,
    update_git_skills: bool,
    strategy: ConflictStrategy,
) -> Result<ProfileSyncReport> {
    if update_git_skills {
        anyhow::bail!("Profile restore does not update upstream. Run skilldo update --skill <name> explicitly.");
    }
    let prepared = prepare_profile(store, dry_run, strategy)?;
    if dry_run {
        return Ok(prepared.report);
    }
    apply_prepared_profile(store, prepared, apply_deletions, None)
}

fn apply_prepared_profile(
    store: &SkillStore,
    prepared: PreparedProfile,
    apply_deletions: bool,
    token: Option<&str>,
) -> Result<ProfileSyncReport> {
    let mut report = prepared.report.clone();
    if let Some(token) = token {
        let preview = verify_preview(store, &prepared, apply_deletions, token)?;
        if !preview.blockers.is_empty() {
            if report.conflicts.is_empty() || report.conflicts_resolved {
                report.failures.extend(
                    preview
                        .blockers
                        .into_iter()
                        .map(|reason| ("profile".into(), reason)),
                );
            }
            return Ok(report);
        }
    }
    if !report.conflicts.is_empty() && !report.conflicts_resolved {
        return Ok(report);
    }

    let mut journal = if token.is_some() {
        Journal::start(store, &prepared, apply_deletions)?
    } else {
        Journal::default()
    };
    apply_document(
        store,
        &prepared.merged,
        apply_deletions,
        &mut report,
        &mut journal,
        || {
            // Git staging may be slow. Check local state again without fetching a different remote snapshot.
            if let Some(token) = token {
                verify_preview(store, &prepared, apply_deletions, token)?;
            }
            Ok(())
        },
    )?;
    finish_profile_execution(store, prepared, report, journal, false)
}

fn finish_profile_execution(
    store: &SkillStore,
    prepared: PreparedProfile,
    mut report: ProfileSyncReport,
    mut journal: Journal,
    reconciled_upload: bool,
) -> Result<ProfileSyncReport> {
    if let Some(saved) = &mut journal.saved {
        if report.changed || !report.failures.is_empty() {
            // An unreadable post-state is not resumable. Keep the original failure report.
            saved.checkpoint = preview_changes(store, &prepared, saved.receipt.apply_deletions)
                .ok()
                .map(|plan| plan.local_binding);
            journal.save(store)?;
        }
    }
    if !report.failures.is_empty() {
        return Ok(report);
    }
    let mut merged = prepared.merged;
    merged.validate_for_sharing()?;
    let mut etag = None;
    if report.changed {
        merged.generation = prepared.generation + 1;
        merged.updated_at = now_ms();
        merged.updated_by = report.device_id.clone();
        let body = serde_json::to_string_pretty(&merged)?;
        if let Some(saved) = &mut journal.saved {
            saved.upload_digest = Some(hex::encode(Sha256::digest(body.as_bytes())));
        }
        etag = journal.step(store, StepKind::Upload, "", "", || {
            let client = prepare_remote_dir(&prepared.webdav)?;
            let remote_path = profile_remote_path(&prepared.webdav.remote_dir);
            client.put_conditional(&remote_path, &body, prepared.remote_etag.as_deref())
        })??;
        report.uploaded = true;
    } else if reconciled_upload {
        etag = prepared.remote_etag;
    }
    journal.step(store, StepKind::Baseline, "", "", || {
        if let Some(etag) = etag {
            store.set_setting(PROFILE_ETAG_KEY, &etag)?;
        }
        store.set_setting(PROFILE_DEVICE_ID_KEY, &report.device_id)?;
        store.set_setting(PROFILE_ID_KEY, &report.profile_id)?;
        store.set_setting(PROFILE_BASE_KEY, &serde_json::to_string(&merged)?)
    })??;
    Ok(report)
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ProfileResumePlan {
    pub run_id: String,
    pub strategy: String,
    pub apply_deletions: bool,
    pub reconciled_upload: bool,
    pub steps: Vec<ProfileStep>,
    pub blockers: Vec<String>,
    pub token: Option<String>,
}

fn inspect_resume(store: &SkillStore) -> Result<(ProfileResumePlan, PreparedProfile, Journal)> {
    let (saved, raw) = read_receipt(store)?.context("No local Profile execution receipt")?;
    let receipt = &saved.receipt;
    let mut plan = ProfileResumePlan {
        run_id: receipt.run_id.clone(),
        strategy: receipt.strategy.clone(),
        apply_deletions: receipt.apply_deletions,
        reconciled_upload: false,
        steps: receipt
            .steps
            .iter()
            .filter(|s| s.status != StepStatus::Completed)
            .cloned()
            .collect(),
        blockers: Vec::new(),
        token: None,
    };
    let config = load_app_config(store)?
        .webdav
        .context("WebDAV not configured")?;
    anyhow::ensure!(
        saved.endpoint == endpoint_id(&config)?,
        "WebDAV endpoint changed; use profile preview"
    );
    let mut prepared = prepare_profile(store, false, ConflictStrategy::parse(&receipt.strategy)?)?;
    anyhow::ensure!(
        saved.endpoint == endpoint_id(&prepared.webdav)?,
        "WebDAV endpoint changed; use profile preview"
    );
    let upload = receipt
        .steps
        .iter()
        .find(|s| s.kind == StepKind::Upload)
        .map(|s| s.status);
    let strong = prepared.remote_etag.as_deref().is_some_and(strong_etag);
    if upload == Some(StepStatus::Unknown) {
        if strong && saved.upload_digest.is_some() && saved.upload_digest == prepared.remote_digest
        {
            plan.reconciled_upload = true;
            plan.steps.retain(|s| s.kind != StepKind::Upload);
        } else {
            plan.blockers.push("WebDAV write outcome is unknown; verify the remote Profile and use profile preview".into());
        }
    } else if upload == Some(StepStatus::Failed)
        || saved.remote != fingerprint(&(&prepared.remote_digest, &prepared.remote_etag))?
        || (prepared.remote_digest.is_some() && !strong)
    {
        plan.blockers
            .push("WebDAV conflict, content or ETag changed; use profile preview".into());
    }

    // Partial distribution changes the next three-way merge. Prefer the original remote
    // document when it is the approved effect, rather than publishing a synthetic merge.
    if let Some(remote) = &prepared.remote_document {
        if profile_goal(remote)? == saved.goal {
            prepared.merged = remote.clone();
            prepared.report.conflicts.clear();
            if plan.reconciled_upload {
                prepared.report.device_id = remote.updated_by.clone();
            }
        }
    }
    if profile_goal(&prepared.merged)? != saved.goal {
        plan.blockers.push(
            "The approved Profile changes cannot be reconstructed; use profile preview".into(),
        );
    }
    prepared.report.changed = upload == Some(StepStatus::Pending);
    let preview = preview_changes(store, &prepared, receipt.apply_deletions)?;
    if saved.checkpoint.as_ref() != Some(&preview.local_binding) {
        plan.blockers
            .push("Local state changed or no verified checkpoint; use profile preview".into());
    }
    plan.blockers.extend(preview.blockers);
    let has_failed_target = plan
        .steps
        .iter()
        .any(|step| step.kind == StepKind::Target && step.status == StepStatus::Failed);
    if plan.steps.is_empty() {
        plan.blockers
            .push("This Profile execution already completed".into());
    } else if (!has_failed_target && !plan.reconciled_upload)
        || plan.steps.iter().any(|step| {
            !matches!(
                (step.kind, step.status),
                (StepKind::Target, StepStatus::Failed)
                    | (StepKind::Upload | StepKind::Baseline, StepStatus::Pending)
            )
        })
    {
        plan.blockers
            .push("Unverified operation; review a new profile preview before proceeding".into());
    }
    for step in plan.steps.iter().filter(|s| s.kind == StepKind::Target) {
        let target = format!("{} → {}", step.name, step.tool);
        if !preview.target_adds.contains(&target) && !preview.target_refreshes.contains(&target) {
            plan.blockers
                .push("Target no longer matches the approved changes; use profile preview".into());
        }
    }
    if plan.blockers.is_empty() {
        plan.token = Some(fingerprint(&(
            "skilldo/profile-resume/v1",
            &saved,
            &preview.token,
            &plan,
        ))?);
    } else {
        plan.steps.clear();
    }
    Ok((
        plan,
        prepared,
        Journal {
            saved: Some(saved),
            previous: Some(raw),
        },
    ))
}

pub(crate) fn preview_profile_resume(store: &SkillStore) -> Result<ProfileResumePlan> {
    Ok(inspect_resume(store)?.0)
}

pub(crate) fn resume_profile(store: &SkillStore, token: &str) -> Result<ProfileSyncReport> {
    let (plan, prepared, mut journal) = inspect_resume(store)?;
    anyhow::ensure!(
        plan.token.as_deref() == Some(token),
        "Profile resume is stale or blocked; review profile resume again"
    );
    let saved = journal.saved.as_mut().context("No Profile receipt")?;
    saved.receipt.attempt += 1;
    if plan.reconciled_upload {
        for step in &mut saved.receipt.steps {
            if step.kind == StepKind::Upload {
                step.status = StepStatus::Completed;
            }
        }
    }
    let mut report = prepared.report.clone();
    let installed = store.list_skills()?;
    let mut retry = Vec::new();
    for step in plan.steps.iter().filter(|s| s.kind == StepKind::Target) {
        let mut records = installed.iter().filter(|r| {
            r.name == step.name
                && stable_skill_key(r).is_some_and(|key| {
                    prepared.merged.skills.iter().any(|s| {
                        s.key == key && s.deleted_at.is_none() && s.targets.contains(&step.tool)
                    })
                })
        });
        let record = records.next().context("Profile target not found")?;
        anyhow::ensure!(records.next().is_none(), "Ambiguous Profile target");
        retry.push((record, step.tool.as_str()));
    }
    for (record, tool) in retry {
        apply_target(store, &mut journal, &mut report, record, tool)?;
    }
    finish_profile_execution(store, prepared, report, journal, plan.reconciled_upload)
}

/// Validate saved WebDAV credentials and report whether a remote Profile is
/// readable. This performs a GET only; it does not create directories or write.
pub fn check_profile_connection(store: &SkillStore) -> Result<bool> {
    let app_config = load_app_config(store)?;
    let webdav = app_config
        .webdav
        .ok_or_else(|| anyhow::anyhow!("WebDAV 未配置"))?;
    let client = WebDavClient::new(&webdav)?;
    client.check_profile(&profile_remote_path(&webdav.remote_dir))
}

/// Export the current portable desired state without contacting WebDAV.
pub fn export_profile_json(store: &SkillStore) -> Result<String> {
    export_profile_with_report(store).map(|(json, _, _)| json)
}

/// Returns the unchanged Profile format plus separate CLI-only status counts.
pub(crate) fn export_profile_with_report(store: &SkillStore) -> Result<(String, usize, usize)> {
    let base = load_document_setting(store, PROFILE_BASE_KEY)?;
    let device_id = profile_device_id(store, false)?;
    let profile_id = store
        .get_setting(PROFILE_ID_KEY)?
        .or_else(|| base.as_ref().map(|item| item.profile_id.clone()))
        .unwrap_or_else(|| Uuid::new_v4().to_string());
    let (document, excluded) = build_local_document(store, base.as_ref(), &profile_id, &device_id)?;
    document.validate_for_sharing()?;
    let json =
        serde_json::to_string_pretty(&document).context("Serialize portable Profile failed")?;
    store.set_setting(PROFILE_DEVICE_ID_KEY, &device_id)?;
    Ok((
        json,
        document
            .skills
            .iter()
            .filter(|skill| skill.deleted_at.is_none())
            .count(),
        excluded.len(),
    ))
}

/// Merge and apply an offline Profile document without contacting WebDAV.
pub fn import_profile_json(
    store: &SkillStore,
    raw: &str,
    strategy: ConflictStrategy,
    apply_deletions: bool,
) -> Result<ProfileSyncReport> {
    let imported: ProfileDocument = serde_json::from_str(raw).context("解析 Profile 文件失败")?;
    imported.validate_for_sharing()?;
    let base = load_document_setting(store, PROFILE_BASE_KEY)?;
    bound_profile_id(store, base.as_ref(), Some(&imported))?;
    let device_id = profile_device_id(store, false)?;
    let (local, skipped_local) =
        build_local_document(store, base.as_ref(), &imported.profile_id, &device_id)?;
    local.validate_for_sharing()?;
    let (merged, conflicts) =
        merge_documents(base.as_ref(), &local, Some(&imported), &device_id, strategy);
    merged.validate_for_sharing()?;
    let mut report = ProfileSyncReport {
        profile_id: imported.profile_id.clone(),
        device_id,
        remote_found: false,
        changed: !document_semantic_equal(&local, &merged),
        conflicts,
        conflict_strategy: strategy.as_str().to_string(),
        conflicts_resolved: strategy != ConflictStrategy::Abort,
        skipped_local,
        ..ProfileSyncReport::default()
    };
    let installed: HashMap<_, _> = store
        .list_skills()?
        .into_iter()
        .filter_map(|record| stable_skill_key(&record).map(|key| (key, record)))
        .collect();
    for desired in imported
        .skills
        .iter()
        .filter(|skill| skill.source_type == "git" && skill.deleted_at.is_none())
    {
        if let Some(record) = installed.get(&desired.key) {
            if let Err(error) = git_profile_lock(desired).and_then(|(revision, digest)| {
                verify_installed_git_lock(record, desired, revision, digest)
            }) {
                report.failures.push((
                    desired.name.clone(),
                    format!("Git Profile lock not restored: {error:#}"),
                ));
            }
        }
    }
    if !report.failures.is_empty() {
        return Ok(report);
    }
    if !report.conflicts.is_empty() && strategy == ConflictStrategy::Abort {
        return Ok(report);
    }
    apply_document(
        store,
        &merged,
        apply_deletions,
        &mut report,
        &mut Journal::default(),
        || Ok(()),
    )?;
    if !report.failures.is_empty() {
        return Ok(report);
    }
    store.set_setting(PROFILE_DEVICE_ID_KEY, &report.device_id)?;
    store.set_setting(PROFILE_ID_KEY, &imported.profile_id)?;
    store.set_setting(PROFILE_BASE_KEY, &serde_json::to_string(&merged)?)?;
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::app_config::WEBDAV_CONFIG_KEY;
    use crate::core::device_sync::device_status;
    use crate::core::skill_store::SkillStore;

    fn config() -> PortableProfileConfig {
        PortableProfileConfig {
            language: Some("zh".to_string()),
            git_cache_cleanup_days: 30,
            git_cache_ttl_secs: 60,
            origin_rules: OriginRules::default(),
            explore_sources: Vec::new(),
        }
    }

    #[test]
    fn device_status_does_not_initialize_profile_ids_in_the_database() {
        let temp = tempfile::tempdir().unwrap();
        let store = SkillStore::new(temp.path().join("skills.db"));
        store.ensure_schema().unwrap();

        let mut server = mockito::Server::new();
        let collection = server
            .mock("PROPFIND", "/")
            .match_header("depth", "0")
            .with_status(207)
            .expect(2)
            .create();
        let remote = server
            .mock("GET", "/skilldo-profile.json")
            .with_status(404)
            .expect(2)
            .create();
        let webdav = super::super::app_config::WebDavConfig {
            url: server.url(),
            user: String::new(),
            password: String::new(),
            remote_dir: String::new(),
        };
        store
            .set_setting(WEBDAV_CONFIG_KEY, &serde_json::to_string(&webdav).unwrap())
            .unwrap();

        let first = device_status(&store).unwrap();
        let second = device_status(&store).unwrap();

        collection.assert();
        remote.assert();
        assert_eq!(first.profile.as_ref().unwrap().device_id, PREVIEW_DEVICE_ID);
        assert_eq!(
            second.profile.as_ref().unwrap().device_id,
            PREVIEW_DEVICE_ID
        );
        assert_eq!(
            first.profile.as_ref().unwrap().profile_id,
            PREVIEW_PROFILE_ID
        );
        assert_eq!(
            second.profile.as_ref().unwrap().profile_id,
            PREVIEW_PROFILE_ID
        );
        assert_eq!(store.get_setting(PROFILE_DEVICE_ID_KEY).unwrap(), None);
        assert_eq!(store.get_setting(PROFILE_ID_KEY).unwrap(), None);
        assert_eq!(store.get_setting(PROFILE_BASE_KEY).unwrap(), None);
    }

    fn skill(key: &str, name: &str, by: &str) -> ProfileSkill {
        ProfileSkill {
            key: key.to_string(),
            name: name.to_string(),
            source_type: "git".to_string(),
            source_ref: format!("https://github.com/example/{name}"),
            source_subpath: None,
            update_policy: "manual".to_string(),
            pinned_revision: None,
            pinned_content_digest: None,
            targets: vec!["codex".to_string()],
            tags: Vec::new(),
            origin_override: None,
            deleted_at: None,
            updated_at: 1,
            updated_by: by.to_string(),
        }
    }

    fn document(skills: Vec<ProfileSkill>) -> ProfileDocument {
        ProfileDocument {
            profile_version: PROFILE_VERSION,
            profile_id: "profile".to_string(),
            generation: 1,
            updated_at: 1,
            updated_by: "a".to_string(),
            config: config(),
            config_updated_at: 1,
            config_updated_by: "a".to_string(),
            skills,
            projects: Vec::new(),
        }
    }

    fn lock_fixture_store(root: &std::path::Path) -> SkillStore {
        std::fs::create_dir(root).unwrap();
        let store = SkillStore::new(root.join("skills.sqlite"));
        store.ensure_schema().unwrap();
        store
            .set_setting("central_repo_path", root.join("central").to_str().unwrap())
            .unwrap();
        store
    }

    const REMOTE_GIT_FIXTURE: &str = "https://example.invalid/skilldo/profile-lock-fixture.git";
    const CHILD_FIXTURE_ROOT: &str = "SKILLDO_TEST_PROFILE_FIXTURE_ROOT";

    // Run git-lock tests in child processes with a Git mapping restricted to file transport.
    // Parent test threads and the user's repository/global Git configuration remain untouched.
    fn spawn_portable_git_fixture(test: &str, repo: &str) {
        let root = tempfile::tempdir().unwrap();
        let local_url = reqwest::Url::from_file_path(root.path().join(repo)).unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                &format!("core::profile_sync::tests::{test}"),
                "--nocapture",
            ])
            .env(CHILD_FIXTURE_ROOT, root.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", root.path().join("unused-gitconfig"))
            .env_remove("GIT_CONFIG_PARAMETERS")
            .env("GIT_ALLOW_PROTOCOL", "file")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_CONFIG_COUNT", "2")
            .env("GIT_CONFIG_KEY_0", format!("url.{local_url}.insteadOf"))
            .env("GIT_CONFIG_VALUE_0", REMOTE_GIT_FIXTURE)
            .env("GIT_CONFIG_KEY_1", "core.autocrlf")
            .env("GIT_CONFIG_VALUE_1", "false")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "Isolated {test}: {stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn legacy_profile_does_not_install_generator_commands() {
        let tmp = tempfile::tempdir().unwrap();
        let store = lock_fixture_store(&tmp.path().join("local"));
        let mut package = skill("pack", "generator", "other");
        package.source_type = "package".into();
        package.source_ref = r#"{"package":"@example/gen","command":"not-authorized"}"#.into();
        let raw = serde_json::to_string(&document(vec![package])).unwrap();
        let error = import_profile_json(&store, &raw, ConflictStrategy::Abort, false).unwrap_err();
        assert!(error.to_string().contains("non-portable Skill source"));
        assert!(!format!("{error:#}").contains("not-authorized"));
        assert!(store.list_skills().unwrap().is_empty());
        assert!(store.get_setting(PROFILE_BASE_KEY).unwrap().is_none());
    }

    fn portable_fixture_record(id: &str, source_type: &str, source_ref: &str) -> SkillRecord {
        SkillRecord {
            id: id.to_string(),
            name: id.to_string(),
            description: None,
            source_type: source_type.to_string(),
            source_ref: Some(source_ref.to_string()),
            source_subpath: None,
            source_revision: (source_type == "git").then(|| "a".repeat(40)),
            central_path: format!("unused-{id}"),
            content_hash: None,
            created_at: 1,
            updated_at: 1,
            last_sync_at: None,
            last_seen_at: 1,
            status: "ok".into(),
        }
    }

    #[test]
    fn portable_export_counts_skipped_rows_without_writing_to_them() {
        let tmp = tempfile::tempdir().unwrap();
        let store = lock_fixture_store(&tmp.path().join("local"));
        let package = r#"{"package":"@fixture/gen@2.1.0-beta.2+local","command":null}"#;
        let used = [
            portable_fixture_record("remote", "git", REMOTE_GIT_FIXTURE),
            portable_fixture_record("portable-package", "package", package),
            portable_fixture_record("device-local", "local", "/private/local-marker"),
            portable_fixture_record("local-repo", "git", r"F:\fixture\local-marker"),
            portable_fixture_record(
                "auth-repo",
                "git",
                "https://fake:token-marker@example.invalid/repo",
            ),
            portable_fixture_record(
                "generator",
                "package",
                r#"{"package":"@fixture/gen","command":"command-marker"}"#,
            ),
        ];
        for row in &used {
            store.upsert_skill(row).unwrap();
        }
        let (raw, exported, excluded) = export_profile_with_report(&store).unwrap();
        assert_eq!((exported, excluded), (2, 4));
        let result: ProfileDocument = serde_json::from_str(&raw).unwrap();
        assert_eq!(result.skills.len(), 2);
        assert!(result.skills.iter().any(|row| row.source_ref == package));
        for marker in [
            "local-marker",
            "token-marker",
            "command-marker",
            "device-local",
        ] {
            assert!(!raw.contains(marker));
        }
        for row in &used {
            assert_eq!(
                store.get_skill_by_id(&row.id).unwrap().unwrap().source_ref,
                row.source_ref
            );
        }
    }

    #[test]
    fn refuses_nonportable_metadata_and_protects_known_legacy_baselines() {
        let tmp = tempfile::tempdir().unwrap();
        let store = lock_fixture_store(&tmp.path().join("local"));
        let safe = skill("fixture", "fixture", "device");
        let mut cases = Vec::new();
        for source in [
            r"F:\fixture\nonportable",
            "C:nonportable",
            r"\\machine\share\nonportable",
            "../nonportable",
            "/Users/fixture/nonportable",
            "~/nonportable",
            "user@host.example:owner/nonportable",
            "file:///fixture/nonportable",
            "https://nonportable:@example.invalid/repo",
            "https://example.invalid/repo?auth=nonportable",
            "https://example.invalid/repo#nonportable",
            "ssh://git:nonportable@example.invalid/repo",
            "https://localhost./nonportable",
            "https://example.invalid/repo/%2Enonportable",
        ] {
            let mut row = safe.clone();
            row.source_ref = source.into();
            for deleted_at in [None, Some(2)] {
                row.deleted_at = deleted_at;
                cases.push(document(vec![row.clone()]));
            }
        }
        let mut row = safe.clone();
        row.source_subpath = Some(r"F:\nonportable".into());
        cases.push(document(vec![row]));
        let mut row = safe.clone();
        row.origin_override = Some(ProfileOriginOverride {
            origin_kind: "git".into(),
            origin_role: "external".into(),
            provider: None,
            remote_url: Some("https://nonportable@example.invalid/repo".into()),
            owner: None,
            repo: None,
            branch: None,
            subpath: None,
            update_strategy: "git_pull".into(),
            publish_strategy: "none".into(),
        });
        cases.push(document(vec![row]));
        let mut catalog = document(Vec::new());
        catalog.config.explore_sources.push(ExploreSourceConfig {
            id: "fixture".into(),
            name: "fixture".into(),
            kind: "json_index".into(),
            endpoint: "/private/nonportable".into(),
            enabled: false,
            builtin: false,
        });
        cases.push(catalog);
        let mut rules = document(Vec::new());
        rules
            .config
            .origin_rules
            .my_git_repos
            .push("nonportable@example.invalid/owner/repo".into());
        cases.push(rules);
        let mut projects = document(Vec::new());
        projects
            .projects
            .push(project("fixture", "file:///private/nonportable", "local"));
        cases.push(projects);
        for case in cases {
            let raw = serde_json::to_string(&case).unwrap();
            let before = store.export_database_snapshot().unwrap();
            let error =
                import_profile_json(&store, &raw, ConflictStrategy::Remote, true).unwrap_err();
            let error = format!("{error:#}");
            assert!(error.contains("non-portable"));
            assert!(!error.contains("nonportable"));
            assert_eq!(store.export_database_snapshot().unwrap(), before);
            store.set_setting(PROFILE_BASE_KEY, &raw).unwrap();
            let error = export_profile_with_report(&store).unwrap_err();
            assert!(error.to_string().contains("baseline is not portable"));
            assert_eq!(
                store.get_setting(PROFILE_BASE_KEY).unwrap().as_deref(),
                Some(raw.as_str())
            );
            store.delete_setting(PROFILE_BASE_KEY).unwrap();
        }
    }

    #[test]
    fn local_source_replacement_does_not_produce_tombstone_or_change_baseline() {
        let tmp = tempfile::tempdir().unwrap();
        let store = lock_fixture_store(&tmp.path().join("local"));
        let mut row = portable_fixture_record("fixture", "git", REMOTE_GIT_FIXTURE);
        store.upsert_skill(&row).unwrap();
        let (baseline, _, _) = export_profile_with_report(&store).unwrap();
        store.set_setting(PROFILE_BASE_KEY, &baseline).unwrap();
        row.source_ref = Some("/fixture/nonportable".into());
        store.upsert_skill(&row).unwrap();
        let before = store.export_database_snapshot().unwrap();
        let error = export_profile_with_report(&store).unwrap_err();
        assert!(error.to_string().contains("no deletion was inferred"));
        assert_eq!(store.export_database_snapshot().unwrap(), before);
    }

    #[test]
    fn rejects_nonportable_webdav_without_modifying_remote_or_local() {
        let tmp = tempfile::tempdir().unwrap();
        let store = lock_fixture_store(&tmp.path().join("local"));
        let mut server = preview_server(&store);
        let mut row = skill("fixture", "fixture", "device");
        row.source_ref = "https://fake:nonportable@example.invalid/repo".into();
        row.deleted_at = Some(2);
        let remote = serde_json::to_string(&document(vec![row])).unwrap();
        let collection = server
            .mock("PROPFIND", "/")
            .match_header("depth", "0")
            .with_status(207)
            .expect(1)
            .create();
        let get = server
            .mock("GET", "/skilldo-profile.json")
            .with_body(remote)
            .expect(1)
            .create();
        let no_put = server.mock("PUT", mockito::Matcher::Any).expect(0).create();
        let before = store.export_database_snapshot().unwrap();
        let error =
            synchronize_profile(&store, false, true, false, ConflictStrategy::Remote).unwrap_err();
        assert!(
            error.to_string().contains("Remote Profile is not portable"),
            "{error:#}"
        );
        assert!(!format!("{error:#}").contains("nonportable"));
        collection.assert();
        get.assert();
        no_put.assert();
        assert_eq!(store.export_database_snapshot().unwrap(), before);
    }

    fn fixture_commit(repo: &git2::Repository, parent: Option<git2::Oid>) -> git2::Oid {
        let mut index = repo.index().unwrap();
        index
            .add_all(["*"].iter(), git2::IndexAddOption::DEFAULT, None)
            .unwrap();
        let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
        let signer = git2::Signature::now("Fixture", "fixture@example.invalid").unwrap();
        let parent = parent.map(|oid| repo.find_commit(oid).unwrap());
        let parents = parent.iter().collect::<Vec<_>>();
        repo.commit(Some("HEAD"), &signer, &signer, "fixture", &tree, &parents)
            .unwrap()
    }

    fn preview_server(store: &SkillStore) -> mockito::ServerGuard {
        let server = mockito::Server::new();
        let config = WebDavConfig {
            url: server.url(),
            ..Default::default()
        };
        store
            .set_setting(WEBDAV_CONFIG_KEY, &serde_json::to_string(&config).unwrap())
            .unwrap();
        server
    }

    #[test]
    fn guarded_apply_binds_scope_and_uploads_only_the_checked_snapshot() {
        let temp = tempfile::tempdir().unwrap();
        let store = lock_fixture_store(&temp.path().join("receiver"));
        let mut server = preview_server(&store);
        let mut remote = document(Vec::new());
        remote.config = portable_config(&load_app_config(&store).unwrap());
        let raw = serde_json::to_string(&remote).unwrap();
        store.set_setting(PROFILE_BASE_KEY, &raw).unwrap();
        store.set_setting("language", "zh").unwrap();
        let collection = server
            .mock("PROPFIND", "/")
            .with_status(207)
            .expect(4)
            .create();
        let get = server
            .mock("GET", "/skilldo-profile.json")
            .with_header("etag", "\"a\"")
            .with_body(raw)
            .expect(4)
            .create();
        let put = server
            .mock("PUT", "/skilldo-profile.json")
            .match_header("if-match", "\"a\"")
            .with_status(204)
            .expect(1)
            .create();

        let before = store.export_database_snapshot().unwrap();
        assert!(optional_profile_receipt(&store).unwrap().is_none());
        assert!(latest_profile_receipt(&store).is_err());
        let preview = preview_profile(&store, false, ConflictStrategy::Abort).unwrap();
        assert!(preview.will_upload);
        assert!(preview.blockers.is_empty());
        for (yes, strategy) in [
            (true, ConflictStrategy::Abort),
            (false, ConflictStrategy::Local),
        ] {
            assert!(apply_profile_preview(&store, yes, strategy, &preview.token).is_err());
        }
        assert!(before == store.export_database_snapshot().unwrap());
        assert!(store.read_profile_receipt().unwrap().is_none());
        let report =
            apply_profile_preview(&store, false, ConflictStrategy::Abort, &preview.token).unwrap();
        assert!(report.uploaded);
        assert_ne!(report.device_id, PREVIEW_DEVICE_ID);
        let receipt = latest_profile_receipt(&store).unwrap();
        assert_eq!(receipt.attempt, 1);
        assert!(receipt
            .steps
            .iter()
            .all(|s| s.status == StepStatus::Completed));
        assert!(receipt.steps.iter().any(|s| s.kind == StepKind::Upload));
        assert_eq!(receipt.steps.last().unwrap().kind, StepKind::Baseline);
        let raw = store.read_profile_receipt().unwrap().unwrap();
        assert!(!raw.contains(&preview.token) && !raw.contains(&server.url()));
        collection.assert();
        get.assert();
        put.assert();
    }

    #[test]
    fn failed_or_uncertain_upload_never_retries_the_put() {
        for status in [412, 500] {
            let temp = tempfile::tempdir().unwrap();
            let store = lock_fixture_store(&temp.path().join("receiver"));
            let mut server = preview_server(&store);
            let mut remote = document(Vec::new());
            remote.config = portable_config(&load_app_config(&store).unwrap());
            let raw = serde_json::to_string(&remote).unwrap();
            store.set_setting(PROFILE_BASE_KEY, &raw).unwrap();
            store.set_setting("language", "zh").unwrap();
            let _collection = server.mock("PROPFIND", "/").with_status(207).create();
            let get = server
                .mock("GET", "/skilldo-profile.json")
                .with_header("etag", "\"a\"")
                .with_body(raw)
                .expect(3)
                .create();
            let payload = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let captured = payload.clone();
            let put = server
                .mock("PUT", "/skilldo-profile.json")
                .match_header("if-match", "\"a\"")
                .match_request(move |request| {
                    *captured.lock().unwrap() = request.body().unwrap().to_vec();
                    true
                })
                .with_status(status)
                .expect(1)
                .create();

            let preview = preview_profile(&store, false, ConflictStrategy::Abort).unwrap();
            assert!(
                apply_profile_preview(&store, false, ConflictStrategy::Abort, &preview.token)
                    .is_err()
            );
            let receipt = latest_profile_receipt(&store).unwrap();
            let upload = receipt
                .steps
                .iter()
                .find(|s| s.kind == StepKind::Upload)
                .unwrap();
            assert_eq!(
                upload.status,
                if status == 412 {
                    StepStatus::Failed
                } else {
                    StepStatus::Unknown
                }
            );
            assert_eq!(receipt.steps.last().unwrap().status, StepStatus::Pending);
            let before = store.read_profile_receipt().unwrap();
            let blocked = preview_profile_resume(&store).unwrap();
            assert!(blocked.token.is_none() && !blocked.blockers.is_empty());
            assert_eq!(store.read_profile_receipt().unwrap(), before);
            get.assert();
            if status == 500 {
                // Exact bytes plus a strong validator prove delivery. Only advance the baseline.
                let confirmed = server
                    .mock("GET", "/skilldo-profile.json")
                    .with_header("etag", "\"b\"")
                    .with_body(payload.lock().unwrap().clone())
                    .expect(2)
                    .create();
                let plan = preview_profile_resume(&store).unwrap();
                assert!(
                    plan.reconciled_upload && plan.blockers.is_empty(),
                    "{:?}",
                    plan.blockers
                );
                assert_eq!(plan.steps.len(), 1);
                assert_eq!(plan.steps[0].kind, StepKind::Baseline);
                let report = resume_profile(&store, &plan.token.unwrap()).unwrap();
                assert!(!report.uploaded);
                let done = latest_profile_receipt(&store).unwrap();
                assert_eq!(done.attempt, 2);
                assert!(done.steps.iter().all(|s| s.status == StepStatus::Completed));
                confirmed.assert();
            }
            put.assert();
        }
    }

    #[test]
    fn guarded_apply_rejects_changed_etag_or_remote_body_before_writes() {
        for change_etag in [true, false] {
            let temp = tempfile::tempdir().unwrap();
            let store = lock_fixture_store(&temp.path().join("receiver"));
            let mut server = preview_server(&store);
            let mut remote = document(Vec::new());
            let _collection = server
                .mock("PROPFIND", "/")
                .with_status(207)
                .expect(2)
                .create();
            let first = server
                .mock("GET", "/skilldo-profile.json")
                .with_header("etag", "\"a\"")
                .with_body(serde_json::to_string(&remote).unwrap())
                .expect(1)
                .create();
            if !change_etag {
                remote.generation += 1;
            }
            let second = server
                .mock("GET", "/skilldo-profile.json")
                .with_header("etag", if change_etag { "\"b\"" } else { "\"a\"" })
                .with_body(serde_json::to_string(&remote).unwrap())
                .expect(1)
                .create();
            let no_put = server.mock("PUT", mockito::Matcher::Any).expect(0).create();
            let before = store.export_database_snapshot().unwrap();
            let plan = preview_profile(&store, false, ConflictStrategy::Abort).unwrap();
            assert!(plan.config_changes.contains(&"language"));
            let error = apply_profile_preview(&store, false, ConflictStrategy::Abort, &plan.token)
                .unwrap_err();
            assert!(error.to_string().contains("stale"));
            assert!(before == store.export_database_snapshot().unwrap());
            first.assert();
            second.assert();
            no_put.assert();
        }
    }

    #[test]
    fn wrong_profile_binding_is_rejected_before_legacy_sync_or_import() {
        let temp = tempfile::tempdir().unwrap();
        let store = lock_fixture_store(&temp.path().join("receiver"));
        let mut server = preview_server(&store);
        let remote = document(Vec::new());
        let raw = serde_json::to_string(&remote).unwrap();
        let _collection = server
            .mock("PROPFIND", "/")
            .with_status(207)
            .expect(2)
            .create();
        let get = server
            .mock("GET", "/skilldo-profile.json")
            .with_body(raw.clone())
            .expect(2)
            .create();
        let no_put = server.mock("PUT", mockito::Matcher::Any).expect(0).create();
        assert_eq!(
            bound_profile_id(&store, None, Some(&remote))
                .unwrap()
                .as_deref(),
            Some("profile")
        );
        store.set_setting(PROFILE_ID_KEY, "already-bound").unwrap();
        let before = store.export_database_snapshot().unwrap();
        assert!(preview_profile(&store, false, ConflictStrategy::Abort).is_err());
        assert!(
            synchronize_profile(&store, false, false, false, ConflictStrategy::Remote).is_err()
        );
        assert!(import_profile_json(&store, &raw, ConflictStrategy::Remote, false).is_err());
        assert!(before == store.export_database_snapshot().unwrap());
        get.assert();
        no_put.assert();
    }

    #[test]
    fn preview_binds_installed_files_and_plans_target_deltas() {
        use crate::core::skill_store::SkillTargetRecord;
        let temp = tempfile::tempdir().unwrap();
        let store = lock_fixture_store(&temp.path().join("receiver"));
        let mut server = preview_server(&store);
        let central = temp.path().join("receiver/central/fixture");
        std::fs::create_dir_all(&central).unwrap();
        std::fs::write(central.join("SKILL.md"), "before").unwrap();
        let record = SkillRecord {
            id: "fixture".into(),
            name: "fixture".into(),
            source_type: "git".into(),
            description: None,
            source_ref: Some("https://example.invalid/fixture".into()),
            source_subpath: None,
            source_revision: Some("a".repeat(40)),
            central_path: central.to_string_lossy().into_owned(),
            content_hash: Some(hash_dir(&central).unwrap()),
            created_at: 1,
            updated_at: 1,
            last_sync_at: None,
            last_seen_at: 1,
            status: "ok".into(),
        };
        store.upsert_skill(&record).unwrap();
        for tool in ["codex", "cursor", "claude_code"] {
            let root = temp.path().join(tool);
            store
                .set_setting(
                    &format!("tool_global_dir_override_{tool}"),
                    root.to_str().unwrap(),
                )
                .unwrap();
            if tool != "claude_code" {
                store
                    .upsert_skill_target(&SkillTargetRecord {
                        id: tool.into(),
                        skill_id: record.id.clone(),
                        tool: tool.into(),
                        scope: "global".into(),
                        project_path: None,
                        target_path: root.join("fixture").to_string_lossy().into_owned(),
                        mode: "copy".into(),
                        status: "ok".into(),
                        last_error: None,
                        synced_at: None,
                    })
                    .unwrap();
            }
        }
        let base = export_profile_json(&store).unwrap();
        store.set_setting(PROFILE_BASE_KEY, &base).unwrap();
        let mut remote: ProfileDocument = serde_json::from_str(&base).unwrap();
        remote.skills[0].targets = vec!["codex".into(), "claude_code".into()];
        let _collection = server
            .mock("PROPFIND", "/")
            .with_status(207)
            .expect(5)
            .create();
        let _get = server
            .mock("GET", "/skilldo-profile.json")
            .with_body(serde_json::to_string(&remote).unwrap())
            .expect(5)
            .create();
        let prepared = prepare_profile(&store, true, ConflictStrategy::Abort).unwrap();
        let original = preview_changes(&store, &prepared, false).unwrap();
        let mut origin = SkillOriginRecord {
            skill_id: record.id.clone(),
            origin_kind: "git".into(),
            origin_role: "external".into(),
            provider: None,
            remote_url: record.source_ref.clone(),
            owner: None,
            repo: None,
            branch: None,
            subpath: None,
            update_strategy: "git_pull".into(),
            publish_strategy: "none".into(),
            manual_override: false,
            reason: None,
            updated_at: 1,
        };
        for updated_at in [1, 2] {
            origin.updated_at = updated_at;
            store.upsert_skill_origin(&origin).unwrap();
            verify_preview(&store, &prepared, false, &original.token).unwrap();
        }
        origin.manual_override = true;
        store.upsert_skill_origin(&origin).unwrap();
        assert!(verify_preview(&store, &prepared, false, &original.token).is_err());
        let manual = preview_changes(&store, &prepared, false).unwrap();
        origin.branch = Some("another".into());
        store.upsert_skill_origin(&origin).unwrap();
        assert!(verify_preview(&store, &prepared, false, &manual.token).is_err());
        origin.manual_override = false;
        store.upsert_skill_origin(&origin).unwrap();
        verify_preview(&store, &prepared, false, &original.token).unwrap();
        let before = store.export_database_snapshot().unwrap();
        let plan = preview_profile(&store, false, ConflictStrategy::Abort).unwrap();
        assert!(plan.blockers.is_empty());
        assert_eq!(plan.target_adds, ["fixture → claude_code"]);
        assert_eq!(plan.target_removals, ["fixture → cursor"]);
        assert_eq!(plan.target_refreshes, ["fixture → codex"]);
        std::fs::write(central.join("SKILL.md"), "local edits").unwrap();
        assert!(
            apply_profile_preview(&store, false, ConflictStrategy::Abort, &plan.token).is_err()
        );
        assert!(before == store.export_database_snapshot().unwrap());
        assert!(!temp.path().join("claude_code").exists());

        std::fs::write(central.join("SKILL.md"), "before").unwrap();
        let target = temp.path().join("claude_code/fixture");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join("keep"), "not managed").unwrap();
        let blocked = preview_profile(&store, false, ConflictStrategy::Abort).unwrap();
        assert!(blocked.target_adds.is_empty());
        assert!(blocked
            .blockers
            .iter()
            .any(|reason| reason.contains("unregistered")));
        let report =
            apply_profile_preview(&store, false, ConflictStrategy::Abort, &blocked.token).unwrap();
        assert!(!report.failures.is_empty());
        assert_eq!(
            std::fs::read_to_string(target.join("keep")).unwrap(),
            "not managed"
        );
        assert!(before == store.export_database_snapshot().unwrap());
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn preview_binds_parent_even_when_destination_is_missing() {
        let temp = tempfile::tempdir().unwrap();
        let parent = temp.path().join("planned");
        let redirected = temp.path().join("redirected");
        std::fs::create_dir(&parent).unwrap();
        std::fs::create_dir(&redirected).unwrap();
        let destination = parent.join("nested").join("skill");
        let original = preview_parent_binding(&destination).unwrap();
        assert_eq!(path_state(&destination).unwrap(), "missing");
        std::fs::rename(&parent, temp.path().join("original")).unwrap();
        #[cfg(windows)]
        junction::create(&redirected, &parent).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&redirected, &parent).unwrap();
        assert_eq!(path_state(&destination).unwrap(), "missing");
        assert_eq!(
            preview_parent_binding(&destination).unwrap(),
            redirected.canonicalize().unwrap()
        );
        assert_ne!(preview_parent_binding(&destination).unwrap(), original);
    }

    #[test]
    fn guarded_upload_requires_a_strong_single_validator() {
        assert!(strong_etag("\"a\""));
        for invalid in ["", "*", "a", "W/\"a\"", "\"a\", \"b\""] {
            assert!(!strong_etag(invalid));
        }
    }

    #[test]
    fn publish_stops_at_the_failed_profile_stage_without_uploading_a_backup() {
        use crate::core::app_config::WebDavConfig;
        use crate::core::device_sync::device_publish;

        for failed_stage in ["pull", "profile"] {
            let temp = tempfile::tempdir().unwrap();
            let store = lock_fixture_store(&temp.path().join("receiver"));
            let mut server = mockito::Server::new();
            let webdav = WebDavConfig {
                url: server.url(),
                ..Default::default()
            };
            store
                .set_setting(WEBDAV_CONFIG_KEY, &serde_json::to_string(&webdav).unwrap())
                .unwrap();
            let mut remote = document(Vec::new());
            remote.config = portable_config(&load_app_config(&store).unwrap());
            let collection = server
                .mock("PROPFIND", "/")
                .with_status(207)
                .expect(if failed_stage == "pull" { 1 } else { 2 })
                .create();
            let first = if failed_stage == "profile" {
                Some(
                    server
                        .mock("GET", "/skilldo-profile.json")
                        .with_body(serde_json::to_string(&remote).unwrap())
                        .expect(1)
                        .create(),
                )
            } else {
                None
            };
            let invalid = skill("invalid", "invalid", "source");
            remote.skills.push(invalid);
            let bad = server
                .mock("GET", "/skilldo-profile.json")
                .with_body(serde_json::to_string(&remote).unwrap())
                .expect(1)
                .create();
            let no_put = server.mock("PUT", mockito::Matcher::Any).expect(0).create();
            let before = store.export_database_snapshot().unwrap();
            let report = device_publish(&store, false, false).unwrap();
            collection.assert();
            if let Some(first) = first {
                first.assert();
            }
            bad.assert();
            no_put.assert();
            assert_eq!(report.state, "partial");
            assert_eq!(report.failures.len(), 1);
            assert_eq!(report.profile.unwrap().failures, report.failures);
            assert!(report.backup_remote_path.is_none());
            let last = report.stages.last().unwrap();
            assert_eq!(last.id, failed_stage);
            assert_eq!(last.status, "failed");
            if failed_stage == "pull" {
                assert!(report.stages.iter().all(|stage| stage.id == "pull"));
                assert!(before == store.export_database_snapshot().unwrap());
            }
        }
    }

    #[test]
    fn config_double_change_uses_selected_side_and_abort_writes_nothing() {
        for (strategy, expected) in [
            (ConflictStrategy::Abort, Some("zh")),
            (ConflictStrategy::Local, Some("zh")),
            (ConflictStrategy::Remote, None),
        ] {
            let temp = tempfile::tempdir().unwrap();
            let store = lock_fixture_store(&temp.path().join("receiver"));
            let mut remote = document(Vec::new());
            remote.config = portable_config(&load_app_config(&store).unwrap());
            remote.config.language = Some("en".into());
            store
                .set_setting(PROFILE_BASE_KEY, &serde_json::to_string(&remote).unwrap())
                .unwrap();
            store.set_setting("language", "zh").unwrap();
            remote.config.language = None;
            let before = store.export_database_snapshot().unwrap();
            let report = import_profile_json(
                &store,
                &serde_json::to_string(&remote).unwrap(),
                strategy,
                false,
            )
            .unwrap();
            assert_eq!(report.conflicts.len(), 1);
            assert_eq!(report.conflicts[0].path, "config");
            assert_eq!(store.get_setting("language").unwrap().as_deref(), expected);
            if strategy == ConflictStrategy::Abort {
                assert!(before == store.export_database_snapshot().unwrap());
            } else {
                assert!(report.conflicts_resolved);
                let base = load_document_setting(&store, PROFILE_BASE_KEY)
                    .unwrap()
                    .unwrap();
                assert_eq!(base.config.language.as_deref(), expected);
            }
        }
    }

    #[test]
    fn mixed_git_locks_gate_the_whole_profile_in_either_order() {
        let Some(root) = std::env::var_os(CHILD_FIXTURE_ROOT).map(PathBuf::from) else {
            return spawn_portable_git_fixture(
                "mixed_git_locks_gate_the_whole_profile_in_either_order",
                "source",
            );
        };
        let source = root.join("source");
        let repo = git2::Repository::init(&source).unwrap();
        std::fs::write(
            source.join("SKILL.md"),
            "---
name: fixture
---
A
",
        )
        .unwrap();
        let revision = fixture_commit(&repo, None);
        let digest = profile_content_digest(&source).unwrap();
        for (valid_key, invalid_key) in [("a", "b"), ("b", "a")] {
            let receiver = root.join(valid_key);
            let store = lock_fixture_store(&receiver);
            let mut valid = skill(valid_key, "valid", "source");
            valid.source_ref = REMOTE_GIT_FIXTURE.to_string();
            valid.pinned_revision = Some(revision.to_string());
            valid.pinned_content_digest = Some(digest.clone());
            valid.targets.clear();
            valid.tags.push("do-not-create".into());
            let invalid = ProfileSkill {
                key: invalid_key.into(),
                name: "invalid".into(),
                pinned_content_digest: Some(format!("sha256-v1:{}", "0".repeat(64))),
                ..valid.clone()
            };
            let raw = serde_json::to_string(&document(vec![valid, invalid])).unwrap();
            let before = store.export_database_snapshot().unwrap();
            let report = import_profile_json(&store, &raw, ConflictStrategy::Abort, true).unwrap();
            assert_eq!(report.failures.len(), 1);
            assert_eq!(report.failures[0].0, "invalid");
            assert!(report.installed.is_empty());
            assert!(!receiver.join("central").exists());
            assert!(before == store.export_database_snapshot().unwrap());
        }
    }

    #[test]
    fn restores_locked_git_subpath_after_upstream_advances() {
        use crate::core::installer::update_managed_skill_from_source_cli;
        use crate::core::skill_store::SkillTargetRecord;
        use std::fs;

        let Some(root) = std::env::var_os(CHILD_FIXTURE_ROOT).map(PathBuf::from) else {
            return spawn_portable_git_fixture(
                "restores_locked_git_subpath_after_upstream_advances",
                "source",
            );
        };
        let repo_path = root.join("source");
        let repo = git2::Repository::init(&repo_path).unwrap();
        let source = repo_path.join("skills/fixture");
        fs::create_dir_all(&source).unwrap();
        let skill_md = source.join("SKILL.md");
        fs::write(&skill_md, "---\nname: fixture\n---\nA\n").unwrap();
        fs::write(repo_path.join("outside.txt"), "outside").unwrap();
        let a = fixture_commit(&repo, None);
        let source_ref = REMOTE_GIT_FIXTURE;
        let digest = profile_content_digest(&source).unwrap();

        let publisher = lock_fixture_store(&root.join("publisher"));
        let installed_a = stage_pinned_git_skill(
            &publisher,
            source_ref,
            Some("skills/fixture"),
            "fixture",
            a,
            &digest,
        )
        .unwrap()
        .install(&publisher)
        .unwrap();
        let dirty_md = std::path::Path::new(&installed_a.central_path).join("SKILL.md");
        let original = fs::read(&dirty_md).unwrap();
        fs::write(&dirty_md, "dirty working data").unwrap();
        let dirty_export: ProfileDocument =
            serde_json::from_str(&export_profile_json(&publisher).unwrap()).unwrap();
        assert!(dirty_export.skills[0].pinned_content_digest.is_none());
        fs::write(&dirty_md, &original).unwrap();
        let raw = export_profile_json(&publisher).unwrap();
        let locked: ProfileDocument = serde_json::from_str(&raw).unwrap();
        assert_eq!(
            locked.skills[0].pinned_content_digest.as_deref(),
            Some(digest.as_str())
        );
        assert_eq!(
            locked.skills[0].pinned_revision.as_deref(),
            Some(a.to_string().as_str())
        );

        fs::write(&skill_md, "---\nname: fixture\n---\nB\n").unwrap();
        let b = fixture_commit(&repo, Some(a));
        let receiver = lock_fixture_store(&root.join("receiver"));
        let report = import_profile_json(&receiver, &raw, ConflictStrategy::Abort, false).unwrap();
        assert!(report.failures.is_empty(), "{:?}", report.failures);
        assert_eq!(report.installed, ["fixture"]);
        let received = receiver.list_skills().unwrap().remove(0);
        let central = std::path::Path::new(&received.central_path);
        assert_eq!(fs::read(central.join("SKILL.md")).unwrap(), original);
        assert!(!central.join("outside.txt").exists());
        assert_eq!(
            received.source_revision.as_deref(),
            Some(a.to_string().as_str())
        );

        let mut deletion = locked.clone();
        deletion.skills[0].deleted_at = Some(2);
        let mut bad = skill("invalid", "invalid", "source");
        bad.source_ref = source_ref.to_string();
        bad.targets.clear();
        deletion.skills.push(bad);
        let before = receiver.export_database_snapshot().unwrap();
        let refused = import_profile_json(
            &receiver,
            &serde_json::to_string(&deletion).unwrap(),
            ConflictStrategy::Remote,
            true,
        )
        .unwrap();
        assert_eq!(refused.failures.len(), 1);
        assert!(refused.deleted.is_empty());
        assert!(before == receiver.export_database_snapshot().unwrap());
        assert_eq!(fs::read(central.join("SKILL.md")).unwrap(), original);

        fs::write(central.join("SKILL.md"), "local edits").unwrap();
        let dirty = import_profile_json(&receiver, &raw, ConflictStrategy::Remote, false).unwrap();
        assert!(dirty.failures[0].1.contains("content digest differs"));
        assert_eq!(
            fs::read_to_string(central.join("SKILL.md")).unwrap(),
            "local edits"
        );
        fs::write(central.join("SKILL.md"), &original).unwrap();

        update_managed_skill_from_source_cli(&receiver, &received.id).unwrap();
        assert!(fs::read_to_string(central.join("SKILL.md"))
            .unwrap()
            .ends_with("B\n"));
        assert_eq!(
            receiver
                .get_skill_by_id(&received.id)
                .unwrap()
                .unwrap()
                .source_revision
                .as_deref(),
            Some(b.to_string().as_str())
        );

        let target = root.join("fixture-target");
        fs::create_dir(&target).unwrap();
        fs::write(target.join("keep"), "don't touch").unwrap();
        receiver
            .upsert_skill_target(&SkillTargetRecord {
                id: "fixture-target".into(),
                skill_id: received.id.clone(),
                tool: "codex".into(),
                scope: "global".into(),
                project_path: None,
                target_path: target.to_string_lossy().into_owned(),
                mode: "copy".into(),
                status: "ok".into(),
                last_error: None,
                synced_at: None,
            })
            .unwrap();
        let refused =
            import_profile_json(&receiver, &raw, ConflictStrategy::Remote, false).unwrap();
        assert_eq!(refused.failures.len(), 1);
        assert!(refused.failures[0].1.contains("revision differs"));
        assert_eq!(receiver.list_skill_targets(&received.id).unwrap().len(), 1);
        assert_eq!(
            fs::read_to_string(target.join("keep")).unwrap(),
            "don't touch"
        );
        assert!(fs::read_to_string(central.join("SKILL.md"))
            .unwrap()
            .ends_with("B\n"));
    }

    #[test]
    fn rejects_unverified_git_lock_without_promoting_files() {
        use std::fs;
        let Some(root) = std::env::var_os(CHILD_FIXTURE_ROOT).map(PathBuf::from) else {
            return spawn_portable_git_fixture(
                "rejects_unverified_git_lock_without_promoting_files",
                "source",
            );
        };
        let repo_path = root.join("source");
        let repo = git2::Repository::init(&repo_path).unwrap();
        fs::write(repo_path.join("SKILL.md"), "---\nname: fixture\n---\nA\n").unwrap();
        let revision = fixture_commit(&repo, None);
        let digest = profile_content_digest(&repo_path).unwrap();
        let mut desired = skill("fixture-key", "fixture", "source");
        desired.source_ref = REMOTE_GIT_FIXTURE.to_string();
        desired.targets.clear();

        let store = lock_fixture_store(&root.join("receiver"));
        for (pin, checksum, expected) in [
            (Some(revision.to_string()), None, "content digest"),
            (
                Some("api-download-main".into()),
                Some(digest.clone()),
                "full Git commit",
            ),
            (Some("f".repeat(40)), Some(digest.clone()), "unavailable"),
            (
                Some(revision.to_string()),
                Some(format!("sha256-v1:{}", "0".repeat(64))),
                "does not match",
            ),
        ] {
            desired.pinned_revision = pin;
            desired.pinned_content_digest = checksum;
            let raw = serde_json::to_string(&document(vec![desired.clone()])).unwrap();
            let report = import_profile_json(&store, &raw, ConflictStrategy::Abort, false).unwrap();
            assert!(report.installed.is_empty());
            assert_eq!(report.failures.len(), 1);
            assert!(
                report.failures[0].1.contains(expected),
                "{:?}",
                report.failures
            );
            assert!(store.list_skills().unwrap().is_empty());
            assert!(store.get_setting(PROFILE_BASE_KEY).unwrap().is_none());
            assert!(fs::read_dir(root.join("receiver/central"))
                .map_or(true, |mut children| children.next().is_none()));
        }
        let staged = stage_pinned_git_skill(
            &store,
            &desired.source_ref,
            Some("."),
            "fixture",
            revision,
            &digest,
        )
        .unwrap();
        drop(repo);
        fs::rename(&repo_path, root.join("offline")).unwrap();
        let installed = staged.install(&store).unwrap();
        let record = store.get_skill_by_id(&installed.id).unwrap().unwrap();
        assert_eq!(record.source_subpath.as_deref(), Some("."));
    }

    fn project(key: &str, repository: &str, by: &str) -> ProfileProject {
        ProfileProject {
            key: key.to_string(),
            repository_url: repository.to_string(),
            branch: Some("main".to_string()),
            revision: Some("abc".to_string()),
            skills: vec![ProfileProjectSkill {
                name: "project-ops".to_string(),
                subpath: ".agents/skills/project-ops".to_string(),
                tools: vec!["codex".to_string()],
            }],
            updated_at: 1,
            updated_by: by.to_string(),
        }
    }

    #[test]
    fn merges_independent_project_repositories() {
        let base = document(Vec::new());
        let mut local = document(Vec::new());
        local.projects = vec![project("project-a", "https://github.com/example/a", "a")];
        let mut remote = document(Vec::new());
        remote.projects = vec![project("project-b", "https://github.com/example/b", "b")];

        let (merged, conflicts) = merge_documents(
            Some(&base),
            &local,
            Some(&remote),
            "device",
            ConflictStrategy::Abort,
        );

        assert!(conflicts.is_empty());
        assert_eq!(merged.projects.len(), 2);
    }

    #[test]
    fn merges_independent_device_additions() {
        let base = document(Vec::new());
        let local = document(vec![skill("a", "a", "device-a")]);
        let remote = document(vec![skill("b", "b", "device-b")]);
        let (merged, conflicts) = merge_documents(
            Some(&base),
            &local,
            Some(&remote),
            "a",
            ConflictStrategy::Abort,
        );
        assert!(conflicts.is_empty());
        assert_eq!(merged.skills.len(), 2);
    }

    #[test]
    fn merges_concurrent_targets_and_tags_as_union() {
        let original = skill("a", "demo", "base");
        let base = document(vec![original.clone()]);
        let mut local_skill = original.clone();
        local_skill.targets.push("cursor".to_string());
        let mut remote_skill = original;
        remote_skill.tags.push("shared".to_string());
        let local = document(vec![local_skill]);
        let remote = document(vec![remote_skill]);
        let (merged, conflicts) = merge_documents(
            Some(&base),
            &local,
            Some(&remote),
            "a",
            ConflictStrategy::Abort,
        );
        assert!(conflicts.is_empty());
        assert_eq!(merged.skills[0].targets, vec!["codex", "cursor"]);
        assert_eq!(merged.skills[0].tags, vec!["shared"]);
    }

    #[test]
    fn first_connection_merges_compatible_same_skill() {
        let mut local_skill = skill("a", "demo", "local");
        local_skill.targets.push("cursor".to_string());
        let mut remote_skill = skill("a", "demo", "remote");
        remote_skill.tags.push("Shared".to_string());
        let local = document(vec![local_skill]);
        let remote = document(vec![remote_skill]);
        let (merged, conflicts) = merge_documents(
            None,
            &local,
            Some(&remote),
            "local",
            ConflictStrategy::Abort,
        );
        assert!(conflicts.is_empty());
        assert_eq!(merged.skills[0].targets, vec!["codex", "cursor"]);
        assert_eq!(merged.skills[0].tags, vec!["Shared"]);
    }

    #[test]
    fn conflicting_revisions_are_not_merged() {
        let mut original = skill("a", "demo", "base");
        original.update_policy = "pinned".to_string();
        original.pinned_revision = Some("base".to_string());
        let base = document(vec![original.clone()]);
        let mut local_skill = original.clone();
        local_skill.pinned_revision = Some("local".to_string());
        let mut remote_skill = original;
        remote_skill.pinned_revision = Some("remote".to_string());
        let (merged, conflicts) = merge_documents(
            Some(&base),
            &document(vec![local_skill]),
            Some(&document(vec![remote_skill])),
            "local",
            ConflictStrategy::Abort,
        );
        assert_eq!(conflicts.len(), 1);
        assert_eq!(merged.skills[0].pinned_revision.as_deref(), Some("remote"));
    }

    #[test]
    fn three_devices_accumulate_independent_skills() {
        let empty = document(Vec::new());
        let device_a = document(vec![skill("a", "a", "a")]);
        let device_b = document(vec![skill("b", "b", "b")]);
        let (ab, conflicts) = merge_documents(
            Some(&empty),
            &device_a,
            Some(&device_b),
            "a",
            ConflictStrategy::Abort,
        );
        assert!(conflicts.is_empty());
        let device_c = document(vec![skill("c", "c", "c")]);
        let (abc, conflicts) = merge_documents(
            Some(&empty),
            &device_c,
            Some(&ab),
            "c",
            ConflictStrategy::Abort,
        );
        assert!(conflicts.is_empty());
        assert_eq!(abc.skills.len(), 3);
    }

    #[test]
    fn stable_key_ignores_git_url_transport() {
        let record = |source_ref: &str| SkillRecord {
            id: "id".to_string(),
            name: "Demo".to_string(),
            description: None,
            source_type: "git".to_string(),
            source_ref: Some(source_ref.to_string()),
            source_subpath: None,
            source_revision: None,
            central_path: "/tmp/demo".to_string(),
            content_hash: None,
            created_at: 0,
            updated_at: 0,
            last_sync_at: None,
            last_seen_at: 0,
            status: "ok".to_string(),
        };
        assert_eq!(
            stable_skill_key(&record("https://github.com/example/demo.git")),
            stable_skill_key(&record("git@github.com:example/demo.git"))
        );
    }

    #[test]
    fn portable_config_excludes_device_paths_and_credentials() {
        let app = AppConfig {
            language: Some("zh".to_string()),
            storage_path: Some("/Users/device-a/private-skills".to_string()),
            webdav: Some(super::super::app_config::WebDavConfig {
                url: "https://dav.example.test".to_string(),
                user: "alice".to_string(),
                password: "secret".to_string(),
                remote_dir: "private".to_string(),
            }),
            ..AppConfig::default()
        };

        let json = serde_json::to_string(&portable_config(&app)).unwrap();
        assert!(!json.contains("private-skills"));
        assert!(!json.contains("dav.example.test"));
        assert!(!json.contains("alice"));
        assert!(!json.contains("secret"));
    }

    #[test]
    fn tombstone_propagates_when_other_device_is_unchanged() {
        let original = skill("a", "demo", "base");
        let base = document(vec![original.clone()]);
        let local = document(vec![ProfileSkill {
            deleted_at: Some(2),
            updated_at: 2,
            updated_by: "device-a".to_string(),
            ..original.clone()
        }]);
        let remote = document(vec![original]);

        let (merged, conflicts) = merge_documents(
            Some(&base),
            &local,
            Some(&remote),
            "device-a",
            ConflictStrategy::Abort,
        );

        assert!(conflicts.is_empty());
        assert_eq!(merged.skills[0].deleted_at, Some(2));
    }

    #[test]
    fn conflict_strategy_selects_requested_side() {
        let mut original = skill("a", "demo", "base");
        original.update_policy = "pinned".to_string();
        original.pinned_revision = Some("base".to_string());
        let base = document(vec![original.clone()]);
        let mut local_skill = original.clone();
        local_skill.pinned_revision = Some("local".to_string());
        let mut remote_skill = original;
        remote_skill.pinned_revision = Some("remote".to_string());
        let local = document(vec![local_skill]);
        let remote = document(vec![remote_skill]);

        let (local_result, local_conflicts) = merge_documents(
            Some(&base),
            &local,
            Some(&remote),
            "a",
            ConflictStrategy::Local,
        );
        let (remote_result, remote_conflicts) = merge_documents(
            Some(&base),
            &local,
            Some(&remote),
            "a",
            ConflictStrategy::Remote,
        );

        assert_eq!(local_conflicts.len(), 1);
        assert_eq!(remote_conflicts.len(), 1);
        assert_eq!(
            local_result.skills[0].pinned_revision.as_deref(),
            Some("local")
        );
        assert_eq!(
            remote_result.skills[0].pinned_revision.as_deref(),
            Some("remote")
        );
    }
}
