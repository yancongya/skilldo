//! High-level cross-device publish and pull pipelines.

use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result};
use serde::Serialize;

use super::app_config::load_app_config;
use super::backup::export_full_backup;
use super::content_hash::hash_dir;
use super::installer::{check_publish_revision, push_skill_cli};
use super::profile_sync::{synchronize_profile, ConflictStrategy, ProfileSyncReport};
use super::skill_store::{SkillRecord, SkillStore, SkillTargetRecord};
use super::sync_engine::{is_same_link, link_mode_at};
use super::webdav::upload_backup;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DevicePipelineStage {
    pub id: String,
    pub status: String,
    pub message: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceDiagnostics {
    pub database: &'static str,
    pub webdav: &'static str,
    pub remote_versions_unverified: usize,
    pub issues: Vec<DeviceDiagnosticIssue>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceDiagnosticIssue {
    pub code: &'static str,
    pub skill_id: String,
    pub skill_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
}

#[derive(Debug, Clone, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct DevicePipelineReport {
    pub mode: String,
    pub state: String,
    pub stages: Vec<DevicePipelineStage>,
    pub profile: Option<ProfileSyncReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diagnostics: Option<DeviceDiagnostics>,
    pub local_ahead: usize,
    pub remote_ahead: usize,
    pub dirty_repositories: usize,
    pub pushable_repositories: usize,
    pub pullable_skills: usize,
    pub local_only_skills: Vec<String>,
    pub pushed: Vec<String>,
    pub no_changes: Vec<String>,
    pub backup_remote_path: Option<String>,
    pub failures: Vec<(String, String)>,
}

fn stage(id: &str, status: &str, message: impl Into<String>) -> DevicePipelineStage {
    DevicePipelineStage {
        id: id.to_string(),
        status: status.to_string(),
        message: message.into(),
    }
}

fn local_changed(skill: &SkillRecord) -> bool {
    let current = hash_dir(Path::new(&skill.central_path)).ok();
    skill.content_hash.is_some() && current.is_some() && skill.content_hash != current
}

fn source_key(skill: &SkillRecord) -> String {
    skill
        .source_ref
        .as_deref()
        .unwrap_or(&skill.id)
        .trim()
        .trim_end_matches('/')
        .trim_end_matches(".git")
        .to_ascii_lowercase()
}

fn publishable(store: &SkillStore, skill: &SkillRecord) -> Result<bool> {
    Ok(store
        .get_skill_origin(&skill.id)?
        .as_ref()
        .is_some_and(|origin| origin.publish_strategy == "git_push"))
}

fn refresh_git_snapshot(store: &SkillStore, skill: &SkillRecord) -> Result<()> {
    let output = Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(&skill.central_path)
        .output()
        .context("failed to read pushed Git revision")?;
    if !output.status.success() {
        anyhow::bail!(
            "git rev-parse failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let mut updated = skill.clone();
    updated.source_revision = Some(String::from_utf8_lossy(&output.stdout).trim().to_string());
    updated.content_hash = hash_dir(Path::new(&skill.central_path)).ok();
    store.upsert_skill(&updated)
}

fn path_issue(path: &Path, directory: bool, missing: &'static str) -> Option<&'static str> {
    match fs::metadata(path) {
        Ok(meta)
            if if directory {
                meta.is_dir()
            } else {
                meta.is_file()
            } =>
        {
            None
        }
        Ok(_) => Some(missing),
        Err(error) if error.kind() == ErrorKind::NotFound => Some(missing),
        Err(_) => Some("path_unreadable"),
    }
}

fn inspect_skill(
    store: &SkillStore,
    skill: &SkillRecord,
    issues: &mut Vec<DeviceDiagnosticIssue>,
) -> Result<()> {
    let issue = |code, target: Option<&SkillTargetRecord>| DeviceDiagnosticIssue {
        code,
        skill_id: skill.id.clone(),
        skill_name: skill.name.clone(),
        target_id: target.map(|row| row.id.clone()),
        tool: target.map(|row| row.tool.clone()),
    };
    if skill.source_type == "local" {
        let source = skill
            .source_ref
            .as_deref()
            .map(Path::new)
            .filter(|path| path.is_absolute());
        let code = match source {
            Some(path) => path_issue(path, true, "source_missing"),
            None => Some("source_unknown"),
        };
        if let Some(code) = code {
            issues.push(issue(code, None));
        }
    }

    let central = Path::new(&skill.central_path);
    if let Some(code) = path_issue(central, true, "central_missing")
        .or_else(|| path_issue(&central.join("SKILL.md"), false, "central_missing"))
    {
        issues.push(issue(code, None));
    }
    for target in store.list_skill_targets(&skill.id)? {
        let path = Path::new(&target.target_path);
        let link =
            matches!(target.mode.as_str(), "symlink" | "junction") || link_mode_at(path).is_some();
        let code = if link {
            "agent_link_broken"
        } else {
            "agent_copy_missing"
        };
        if let Some(problem) = path_issue(path, true, code)
            .or_else(|| path_issue(&path.join("SKILL.md"), false, code))
            .or_else(|| (link && !is_same_link(path, central)).then_some(code))
        {
            issues.push(issue(problem, Some(&target)));
        }
    }
    Ok(())
}

pub(crate) fn device_status_uninitialized() -> DevicePipelineReport {
    DevicePipelineReport {
        mode: "status".into(),
        state: "partial".into(),
        stages: vec![stage(
            "inspect",
            "unavailable",
            "No initialized SkillDo database; local and remote state not checked",
        )],
        diagnostics: Some(DeviceDiagnostics {
            database: "missing",
            webdav: "not_checked",
            remote_versions_unverified: 0,
            issues: Vec::new(),
        }),
        ..DevicePipelineReport::default()
    }
}

pub fn device_status(store: &SkillStore) -> Result<DevicePipelineReport> {
    let mut diagnostics = DeviceDiagnostics {
        database: "checked",
        webdav: "not_configured",
        remote_versions_unverified: 0,
        issues: Vec::new(),
    };
    let mut report = DevicePipelineReport {
        mode: "status".to_string(),
        ..DevicePipelineReport::default()
    };
    let mut repos = BTreeMap::<String, (bool, bool)>::new();
    for skill in store.list_skills()? {
        inspect_skill(store, &skill, &mut diagnostics.issues)?;
        if matches!(skill.source_type.as_str(), "git" | "package") {
            diagnostics.remote_versions_unverified += 1;
        }
        if skill.source_type == "local" {
            report.local_only_skills.push(skill.name);
            continue;
        }
        if skill.source_type != "git" {
            report.pullable_skills += 1;
            continue;
        }
        let can_push = publishable(store, &skill)?;
        let dirty = local_changed(&skill);
        let entry = repos.entry(source_key(&skill)).or_default();
        entry.0 |= can_push;
        entry.1 |= dirty;
        if dirty {
            report.local_ahead += 1;
        }
        report.pullable_skills += 1;
    }
    report.pushable_repositories = repos.values().filter(|(push, _)| *push).count();
    report.dirty_repositories = repos.values().filter(|(_, dirty)| *dirty).count();
    report
        .stages
        .push(stage("inspect", "completed", "Local skill paths inspected"));

    if load_app_config(store)?
        .webdav
        .is_some_and(|config| !config.url.trim().is_empty())
    {
        match synchronize_profile(store, true, false, false, ConflictStrategy::Abort) {
            Ok(profile) => {
                diagnostics.webdav = "checked";
                report.profile = Some(profile);
            }
            Err(_) => {
                // Connection errors can embed URLs or credentials. Report a safe category only.
                diagnostics.webdav = "unavailable";
            }
        }
    }
    report.state = if report
        .profile
        .as_ref()
        .is_some_and(|profile| !profile.conflicts.is_empty())
    {
        "conflict"
    } else if diagnostics.webdav != "checked"
        || diagnostics.remote_versions_unverified > 0
        || !diagnostics.issues.is_empty()
    {
        "partial"
    } else {
        "ready"
    }
    .to_string();
    report.diagnostics = Some(diagnostics);
    Ok(report)
}

fn profile_blocked(
    report: &mut DevicePipelineReport,
    stage_id: &str,
    profile: &ProfileSyncReport,
) -> bool {
    report.failures.extend(profile.failures.iter().cloned());
    if !profile.conflicts_resolved && !profile.conflicts.is_empty() {
        report.state = "conflict".into();
        report.stages.push(stage(
            stage_id,
            "blocked",
            "Profile conflicts must be resolved",
        ));
    } else if !profile.failures.is_empty() {
        report.state = "partial".into();
        report
            .stages
            .push(stage(stage_id, "failed", "Profile synchronization failed"));
    } else {
        return false;
    }
    true
}

pub fn device_pull(store: &SkillStore, apply_deletions: bool) -> Result<DevicePipelineReport> {
    let mut report = DevicePipelineReport {
        mode: "pull".to_string(),
        state: "running".to_string(),
        ..DevicePipelineReport::default()
    };
    report.stages.push(stage(
        "profile",
        "running",
        "Downloading and merging WebDAV Profile",
    ));
    let profile = synchronize_profile(
        store,
        false,
        apply_deletions,
        false,
        ConflictStrategy::Abort,
    )?;
    report.local_only_skills = profile.skipped_local.clone();
    if !profile_blocked(&mut report, "profile", &profile) {
        report.state = "completed".into();
        report.stages.push(stage(
            "profile",
            "completed",
            format!(
                "Installed {}, updated {}, conflicts {}",
                profile.installed.len(),
                profile.updated.len(),
                profile.conflicts.len()
            ),
        ));
    }
    report.profile = Some(profile);
    Ok(report)
}

pub fn device_publish(
    store: &SkillStore,
    confirm_push: bool,
    update_git_skills: bool,
) -> Result<DevicePipelineReport> {
    let mut report = DevicePipelineReport {
        mode: "publish".to_string(),
        state: "running".to_string(),
        ..DevicePipelineReport::default()
    };
    report.stages.push(stage(
        "pull",
        "running",
        "Merging Profile and applying repository publication settings",
    ));
    let initial = synchronize_profile(
        store,
        false,
        false,
        update_git_skills,
        ConflictStrategy::Abort,
    )?;
    if profile_blocked(&mut report, "pull", &initial) {
        report.profile = Some(initial);
        return Ok(report);
    }
    report.stages.push(stage(
        "pull",
        "completed",
        format!("Updated {} source Skill(s)", initial.updated.len()),
    ));

    let mut dirty_by_repo = BTreeMap::<String, Vec<SkillRecord>>::new();
    for skill in store.list_skills()? {
        if skill.source_type == "local" {
            report.local_only_skills.push(skill.name);
        } else if skill.source_type == "git" && publishable(store, &skill)? {
            report.pushable_repositories += 1;
            if local_changed(&skill) {
                dirty_by_repo
                    .entry(source_key(&skill))
                    .or_default()
                    .push(skill);
            } else {
                report.no_changes.push(skill.name);
            }
        }
    }
    report.dirty_repositories = dirty_by_repo.len();
    report.local_ahead = dirty_by_repo.values().map(Vec::len).sum();
    report.stages.push(stage(
        "publish",
        "running",
        "Checking owned repositories before push",
    ));
    for skills in dirty_by_repo.into_values() {
        if skills.len() > 1 {
            let names = skills
                .iter()
                .map(|skill| skill.name.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            report.failures.push((
                names,
                "同一仓库有多个 Skill 同时存在本地修改；为避免稀疏仓库互相覆盖，已停止自动推送"
                    .to_string(),
            ));
            continue;
        }
        let skill = &skills[0];
        if !confirm_push {
            report.failures.push((
                skill.name.clone(),
                "需要 --yes 才能提交并推送本地修改".to_string(),
            ));
            continue;
        }
        match check_publish_revision(store, skill) {
            Ok(check)
                if !check.checkable
                    || check.current_revision.is_none()
                    || check.latest_revision.is_none() =>
            {
                report
                    .failures
                    .push((skill.name.clone(), "无法核实远端版本，已停止推送".into()));
                continue;
            }
            Ok(check)
                if check.latest_revision.is_some()
                    && check.current_revision.is_some()
                    && check.latest_revision != check.current_revision =>
            {
                report.failures.push((
                    skill.name.clone(),
                    "远端仓库已领先；请先处理本地修改与远端版本冲突".to_string(),
                ));
                continue;
            }
            Err(error) => {
                report
                    .failures
                    .push((skill.name.clone(), format!("远端版本检查失败: {error:#}")));
                continue;
            }
            _ => {}
        }
        match push_skill_cli(store, &skill.id, None) {
            Ok(result) if result.pushed => {
                if let Err(error) = refresh_git_snapshot(store, skill) {
                    report.failures.push((
                        skill.name.clone(),
                        format!("推送后保存 revision 失败: {error:#}"),
                    ));
                } else {
                    report.pushed.push(skill.name.clone());
                }
            }
            Ok(result) => report.failures.push((skill.name.clone(), result.message)),
            Err(error) => report
                .failures
                .push((skill.name.clone(), format!("推送失败: {error:#}"))),
        }
    }
    report.stages.push(stage(
        "publish",
        if report.failures.is_empty() {
            "completed"
        } else {
            "partial"
        },
        format!("Pushed {} Skill(s)", report.pushed.len()),
    ));

    let final_profile = synchronize_profile(store, false, false, false, ConflictStrategy::Abort)?;
    if profile_blocked(&mut report, "profile", &final_profile) {
        report.profile = Some(final_profile);
        return Ok(report);
    }
    report.stages.push(stage(
        "profile",
        "completed",
        "Published exact desired state to WebDAV Profile",
    ));
    report.profile = Some(final_profile);

    let config = load_app_config(store)?;
    let webdav = config
        .webdav
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("WebDAV 未配置"))?;
    let backup = export_full_backup(store)?;
    match upload_backup(webdav, &backup) {
        Ok(remote_path) => {
            report.backup_remote_path = Some(remote_path);
            report.stages.push(stage(
                "backup",
                "completed",
                "Uploaded lossless database backup",
            ));
        }
        Err(error) => {
            report.failures.push((
                "webdav-backup".to_string(),
                format!("完整备份上传失败: {error:#}"),
            ));
            report
                .stages
                .push(stage("backup", "failed", "Lossless backup upload failed"));
        }
    }
    report.state = if report.failures.is_empty() {
        "completed"
    } else {
        "partial"
    }
    .to_string();
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::app_config::{WebDavConfig, WEBDAV_CONFIG_KEY};

    fn skill(
        id: &str,
        source_type: &str,
        source_ref: Option<String>,
        central: &Path,
    ) -> SkillRecord {
        SkillRecord {
            id: id.to_string(),
            name: id.to_string(),
            description: None,
            source_type: source_type.to_string(),
            source_ref,
            source_subpath: None,
            source_revision: None,
            central_path: central.to_string_lossy().into_owned(),
            content_hash: None,
            created_at: 0,
            updated_at: 0,
            last_sync_at: None,
            last_seen_at: 0,
            status: "ok".to_string(),
        }
    }

    fn write_skill(path: &Path) {
        fs::create_dir(path).unwrap();
        fs::write(path.join("SKILL.md"), "---\nname: fixture\n---\n").unwrap();
    }

    fn register_target(store: &SkillStore, id: &str, path: &Path, mode: &str) {
        store
            .upsert_skill_target(&SkillTargetRecord {
                id: id.to_string(),
                skill_id: "local".to_string(),
                tool: id.to_string(),
                scope: "global".to_string(),
                project_path: None,
                target_path: path.to_string_lossy().into_owned(),
                mode: mode.to_string(),
                status: "ok".to_string(),
                last_error: None,
                synced_at: None,
            })
            .unwrap();
    }

    #[test]
    fn status_checks_local_paths_without_webdav() {
        let temp = tempfile::tempdir().unwrap();
        let store = SkillStore::new(temp.path().join("test.sqlite"));
        store.ensure_schema().unwrap();
        let central = temp.path().join("central");
        write_skill(&central);
        let source = temp.path().join("source");
        store
            .upsert_skill(&skill(
                "local",
                "local",
                Some(source.to_string_lossy().into_owned()),
                &central,
            ))
            .unwrap();
        let git_central = temp.path().join("git");
        fs::create_dir(&git_central).unwrap();
        store
            .upsert_skill(&skill(
                "git",
                "git",
                Some("https://example.invalid/repo.git".into()),
                &git_central,
            ))
            .unwrap();

        let good = temp.path().join("good-target");
        super::super::sync_engine::sync_dir_hybrid(&central, &good).unwrap();
        register_target(
            &store,
            "good",
            &good,
            if cfg!(windows) { "junction" } else { "symlink" },
        );

        let wrong = temp.path().join("wrong-target");
        let other = temp.path().join("other");
        write_skill(&other);
        super::super::sync_engine::sync_dir_hybrid(&other, &wrong).unwrap();
        register_target(&store, "wrong", &wrong, "symlink");
        register_target(&store, "copy", &temp.path().join("missing-copy"), "copy");
        let dangling = temp.path().join("dangling-target");
        let dangling_from = temp.path().join("remove-link-destination");
        write_skill(&dangling_from);
        super::super::sync_engine::sync_dir_hybrid(&dangling_from, &dangling).unwrap();
        fs::rename(&dangling_from, temp.path().join("moved-link-destination")).unwrap();
        register_target(&store, "dangling", &dangling, "junction");

        let report = device_status(&store).unwrap();
        assert_eq!(report.state, "partial");
        assert!(report.profile.is_none());
        let diagnostics = report.diagnostics.unwrap();
        assert_eq!(diagnostics.webdav, "not_configured");
        assert_eq!(diagnostics.remote_versions_unverified, 1);
        let actual = diagnostics
            .issues
            .iter()
            .map(|issue| {
                (
                    issue.skill_id.as_str(),
                    issue.code,
                    issue.target_id.as_deref(),
                )
            })
            .collect::<std::collections::BTreeSet<_>>();
        assert_eq!(
            actual,
            std::collections::BTreeSet::from([
                ("git", "central_missing", None),
                ("local", "source_missing", None),
                ("local", "agent_link_broken", Some("wrong")),
                ("local", "agent_link_broken", Some("dangling")),
                ("local", "agent_copy_missing", Some("copy")),
            ])
        );
        assert_eq!(diagnostics.issues.len(), actual.len());
        assert!(central.join("SKILL.md").is_file());
        assert!(wrong.join("SKILL.md").is_file());
    }

    #[test]
    fn status_preserves_local_diagnostics_when_webdav_fails() {
        let temp = tempfile::tempdir().unwrap();
        let store = SkillStore::new(temp.path().join("test.sqlite"));
        store.ensure_schema().unwrap();
        store
            .upsert_skill(&skill("local", "local", None, &temp.path().join("central")))
            .unwrap();
        let mut server = mockito::Server::new();
        let failure = server
            .mock("PROPFIND", "/")
            .with_status(503)
            .expect(1)
            .create();
        let config = WebDavConfig {
            url: server.url(),
            ..WebDavConfig::default()
        };
        store
            .set_setting(WEBDAV_CONFIG_KEY, &serde_json::to_string(&config).unwrap())
            .unwrap();
        let report = device_status(&store).unwrap();
        failure.assert();
        assert_eq!(report.state, "partial");
        assert!(report.profile.is_none());
        let diagnostics = report.diagnostics.unwrap();
        assert_eq!(diagnostics.webdav, "unavailable");
        assert_eq!(diagnostics.remote_versions_unverified, 0);
        assert_eq!(diagnostics.issues.len(), 2);
        assert_eq!(diagnostics.issues[0].code, "source_unknown");
        assert_eq!(diagnostics.issues[1].code, "central_missing");
    }
}
