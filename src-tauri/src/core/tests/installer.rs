use std::fs;
use std::path::{Path, PathBuf};

use crate::core::skill_store::{SkillRecord, SkillStore, SkillTargetRecord};

fn make_store() -> (tempfile::TempDir, SkillStore) {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = SkillStore::new(dir.path().join("test.db"));
    store.ensure_schema().expect("ensure_schema");
    (dir, store)
}

#[test]
fn derives_repo_name_from_remote_locations() {
    for location in [
        "https://example.org/owner/sample.git",
        "https://example.org/owner/sample.git/",
        "ssh://git@example.org:2222/owner/sample.git",
        "git@example.org:owner/sample.git",
        "git@example.org:sample.git",
        "file:///tmp/sample.git",
    ] {
        assert_eq!(
            super::derive_name_from_repo_url(location),
            "sample",
            "{location}"
        );
    }
}

#[cfg(windows)]
#[test]
fn derives_repo_name_from_native_windows_paths() {
    for location in [
        r"C:\source tree\sample",
        r"C:\source tree\sample.git\",
        "C:/source tree/sample.git",
        r"\\server\share\sample.git",
        r"\\?\C:\source tree\sample.git",
        r".\source tree\sample.git",
    ] {
        assert_eq!(
            super::derive_name_from_repo_url(location),
            "sample",
            "{location}"
        );
    }
}

#[test]
fn remote_update_source_requires_a_valid_skill_directory() {
    let temp = tempfile::tempdir().unwrap();
    let skill_dir = temp.path().join("skill");
    fs::create_dir_all(&skill_dir).unwrap();

    let missing = super::validate_remote_update_source(&skill_dir).unwrap_err();
    assert!(missing
        .to_string()
        .contains("source skill path is missing or invalid in the remote revision"));

    fs::write(skill_dir.join("SKILL.md"), "---\nname: sample\n---\n").unwrap();
    super::validate_remote_update_source(&skill_dir).unwrap();
}

fn set_central_path(store: &SkillStore, central: &Path) {
    store
        .set_setting("central_repo_path", central.to_string_lossy().as_ref())
        .unwrap();
}

fn init_git_repo(dir: &Path) -> git2::Repository {
    let repo = git2::Repository::init(dir).unwrap();
    let sig = git2::Signature::now("t", "t@example.com").unwrap();

    let mut index = repo.index().unwrap();
    index
        .add_all(["*"].iter(), git2::IndexAddOption::DEFAULT, None)
        .unwrap();
    let tree_id = index.write_tree().unwrap();
    {
        let tree = repo.find_tree(tree_id).unwrap();
        repo.commit(Some("HEAD"), &sig, &sig, "init", &tree, &[])
            .unwrap();
    }
    repo
}

fn commit_all(repo: &git2::Repository, msg: &str) -> git2::Oid {
    let sig = git2::Signature::now("t", "t@example.com").unwrap();
    let mut index = repo.index().unwrap();
    index
        .add_all(["*"].iter(), git2::IndexAddOption::DEFAULT, None)
        .unwrap();
    let tree_id = index.write_tree().unwrap();
    let tree = repo.find_tree(tree_id).unwrap();

    let parent = repo
        .head()
        .ok()
        .and_then(|h| h.target())
        .and_then(|oid| repo.find_commit(oid).ok());
    match parent {
        Some(p) => repo
            .commit(Some("HEAD"), &sig, &sig, msg, &tree, &[&p])
            .unwrap(),
        None => repo
            .commit(Some("HEAD"), &sig, &sig, msg, &tree, &[])
            .unwrap(),
    }
}

#[test]
fn replacing_skill_subpath_preserves_repository_siblings() {
    let source = tempfile::tempdir().unwrap();
    fs::write(source.path().join("SKILL.md"), "updated skill").unwrap();

    let repo = tempfile::tempdir().unwrap();
    fs::create_dir(repo.path().join(".git")).unwrap();
    fs::create_dir_all(repo.path().join("skills/example")).unwrap();
    fs::write(repo.path().join("skills/example/old.txt"), "old").unwrap();
    fs::write(repo.path().join("README.md"), "keep me").unwrap();

    super::replace_dir_contents_preserving_git(source.path(), &repo.path().join("skills/example"))
        .unwrap();

    assert_eq!(
        fs::read_to_string(repo.path().join("skills/example/SKILL.md")).unwrap(),
        "updated skill"
    );
    assert!(!repo.path().join("skills/example/old.txt").exists());
    assert_eq!(
        fs::read_to_string(repo.path().join("README.md")).unwrap(),
        "keep me"
    );
    assert!(repo.path().join(".git").exists());
}

#[test]
fn parses_github_urls() {
    let p = super::parse_github_url("https://github.com/owner/repo");
    assert_eq!(p.clone_url, "https://github.com/owner/repo.git");
    assert!(p.branch.is_none());
    assert!(p.subpath.is_none());

    let p = super::parse_github_url("anthropics/skills");
    assert_eq!(p.clone_url, "https://github.com/anthropics/skills.git");
    assert!(p.branch.is_none());
    assert!(p.subpath.is_none());

    let p = super::parse_github_url("github.com/owner/repo");
    assert_eq!(p.clone_url, "https://github.com/owner/repo.git");
    assert!(p.branch.is_none());
    assert!(p.subpath.is_none());

    let p = super::parse_github_url("https://github.com/owner/repo/tree/main/skills/x");
    assert_eq!(p.clone_url, "https://github.com/owner/repo.git");
    assert_eq!(p.branch.as_deref(), Some("main"));
    assert_eq!(p.subpath.as_deref(), Some("skills/x"));

    let p = super::parse_github_url("owner/repo/tree/main/skills/x");
    assert_eq!(p.clone_url, "https://github.com/owner/repo.git");
    assert_eq!(p.branch.as_deref(), Some("main"));
    assert_eq!(p.subpath.as_deref(), Some("skills/x"));

    let p = super::parse_github_url("https://github.com/owner/repo/blob/main/skills/x/SKILL.md");
    assert_eq!(p.clone_url, "https://github.com/owner/repo.git");
    assert_eq!(p.branch.as_deref(), Some("main"));
    assert_eq!(p.subpath.as_deref(), Some("skills/x"));

    let p = super::parse_github_url("https://github.com/owner/repo/blob/main/SKILL.md");
    assert_eq!(p.clone_url, "https://github.com/owner/repo.git");
    assert_eq!(p.branch.as_deref(), Some("main"));
    assert_eq!(p.subpath.as_deref(), Some("."));

    let p = super::parse_github_url("/local/path/to/repo");
    assert_eq!(p.clone_url, "/local/path/to/repo");
}

#[test]
fn parses_skill_md_frontmatter() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("SKILL.md");
    fs::write(
        &p,
        r#"---
name: "My Skill"
description: "Desc"
---

body
"#,
    )
    .unwrap();

    let (name, desc) = super::parse_skill_md(&p).unwrap();
    assert_eq!(name, "My Skill");
    assert_eq!(desc.as_deref(), Some("Desc"));
}

#[test]
fn parses_skill_md_frontmatter_literal_description() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("SKILL.md");
    fs::write(
        &p,
        r#"---
name: technical-writer
description: |
  Creates clear documentation, API references, guides, and
  technical content for developers and users.
author: awesome-llm-apps
---

body
"#,
    )
    .unwrap();

    let (name, desc) = super::parse_skill_md(&p).unwrap();
    assert_eq!(name, "technical-writer");
    assert_eq!(
        desc.as_deref(),
        Some("Creates clear documentation, API references, guides, and\ntechnical content for developers and users.")
    );
}

#[test]
fn parses_skill_md_frontmatter_folded_chomp_description() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("SKILL.md");
    fs::write(
        &p,
        r#"---
name: fireworks-tech-graph
description: >-
  Use when the user wants to create any technical diagram - architecture, data
  flow, flowchart, sequence, agent/memory, or concept map - and export as
  SVG+PNG.
---

body
"#,
    )
    .unwrap();

    let (name, desc) = super::parse_skill_md(&p).unwrap();
    assert_eq!(name, "fireworks-tech-graph");
    assert_eq!(
        desc.as_deref(),
        Some(
            "Use when the user wants to create any technical diagram - architecture, data flow, flowchart, sequence, agent/memory, or concept map - and export as SVG+PNG."
        )
    );
}

#[test]
fn backfill_skill_descriptions_replaces_stale_frontmatter_marker() {
    let (_dir, store) = make_store();
    let central = tempfile::tempdir().unwrap();
    fs::write(
        central.path().join("SKILL.md"),
        r#"---
name: fireworks-tech-graph
description: >-
  Correct folded description.
---
"#,
    )
    .unwrap();

    store
        .upsert_skill(&SkillRecord {
            id: "fireworks".to_string(),
            name: "fireworks-tech-graph".to_string(),
            description: Some(">-".to_string()),
            source_type: "local".to_string(),
            source_ref: None,
            source_subpath: None,
            source_revision: None,
            central_path: central.path().to_string_lossy().to_string(),
            content_hash: None,
            created_at: 1,
            updated_at: 1,
            last_sync_at: None,
            last_seen_at: 1,
            status: "ok".to_string(),
        })
        .unwrap();

    super::backfill_skill_descriptions(&store);

    let skill = store.get_skill_by_id("fireworks").unwrap().unwrap();
    assert_eq!(
        skill.description.as_deref(),
        Some("Correct folded description.")
    );
}

#[test]
fn cli_update_refreshes_stored_description_from_updated_skill_md() {
    let (dir, store) = make_store();
    let source = dir.path().join("source/my-skill");
    let central = dir.path().join("central/my-skill");
    fs::create_dir_all(&source).unwrap();
    fs::create_dir_all(&central).unwrap();
    fs::write(
        source.join("SKILL.md"),
        "---\nname: my-skill\ndescription: Updated from source\n---\n",
    )
    .unwrap();
    fs::write(
        central.join("SKILL.md"),
        "---\nname: my-skill\ndescription: Old central description\n---\n",
    )
    .unwrap();
    store
        .upsert_skill(&SkillRecord {
            id: "my-skill".to_string(),
            name: "my-skill".to_string(),
            description: Some("Old stored description".to_string()),
            source_type: "local".to_string(),
            source_ref: Some(source.to_string_lossy().to_string()),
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

    super::update_managed_skill_from_source_cli(&store, "my-skill").unwrap();

    let updated = store.get_skill_by_id("my-skill").unwrap().unwrap();
    assert_eq!(updated.description.as_deref(), Some("Updated from source"));
}

#[test]
fn installs_local_skill_and_updates_from_source() {
    let app = tauri::test::mock_app();
    let (_dir, store) = make_store();

    let central_root = tempfile::tempdir().unwrap();
    set_central_path(&store, central_root.path());

    let source = tempfile::tempdir().unwrap();
    fs::write(source.path().join("SKILL.md"), b"---\nname: x\n---\n").unwrap();
    fs::write(source.path().join("a.txt"), b"v1").unwrap();

    let res = super::install_local_skill(
        app.handle(),
        &store,
        source.path(),
        Some("local1".to_string()),
    )
    .unwrap();
    assert!(res.central_path.exists());

    let skill = store.get_skill_by_id(&res.skill_id).unwrap().unwrap();
    assert_eq!(skill.name, "local1");

    // add a copy target so update will resync it
    let target_root = tempfile::tempdir().unwrap();
    let target = target_root.path().join("target");
    let t = SkillTargetRecord {
        id: "t1".to_string(),
        skill_id: res.skill_id.clone(),
        tool: "unknown_tool".to_string(),
        scope: "global".to_string(),
        project_path: None,
        target_path: target.to_string_lossy().to_string(),
        mode: "copy".to_string(),
        status: "ok".to_string(),
        last_error: None,
        synced_at: None,
    };
    store.upsert_skill_target(&t).unwrap();

    fs::write(source.path().join("a.txt"), b"v2").unwrap();
    let up = super::update_managed_skill_from_source(app.handle(), &store, &res.skill_id).unwrap();
    assert_eq!(up.skill_id, res.skill_id);
    assert!(up.updated_targets.contains(&"unknown_tool".to_string()));
    assert!(PathBuf::from(
        store
            .get_skill_by_id(&res.skill_id)
            .unwrap()
            .unwrap()
            .central_path
    )
    .exists());
    assert!(
        target.join("a.txt").exists(),
        "目标路径应存在并包含同步后的文件"
    );
    assert_eq!(fs::read(target.join("a.txt")).unwrap(), b"v2");

    let err = match super::install_local_skill(
        app.handle(),
        &store,
        source.path(),
        Some("local1".to_string()),
    ) {
        Ok(_) => panic!("expected error"),
        Err(e) => e,
    };
    assert!(format!("{:#}", err).contains("skill already exists"));
}

#[test]
fn cli_reinstall_keeps_untracked_project_skill_as_local_source() {
    let (_dir, store) = make_store();
    let central_root = tempfile::tempdir().unwrap();
    set_central_path(&store, central_root.path());
    let central_path = central_root.path().join("reconnect");
    fs::create_dir_all(&central_path).unwrap();
    fs::write(central_path.join("SKILL.md"), "# Reconnect").unwrap();
    store
        .upsert_skill(&SkillRecord {
            id: "existing-id".to_string(),
            name: "reconnect".to_string(),
            description: None,
            source_type: "local".to_string(),
            source_ref: Some(central_path.to_string_lossy().to_string()),
            source_subpath: None,
            source_revision: None,
            central_path: central_path.to_string_lossy().to_string(),
            content_hash: None,
            created_at: 1,
            updated_at: 1,
            last_sync_at: None,
            last_seen_at: 1,
            status: "ok".to_string(),
        })
        .unwrap();

    let repo_dir = tempfile::tempdir().unwrap();
    let candidate = repo_dir.path().join("skills/reconnect");
    fs::create_dir_all(&candidate).unwrap();
    fs::write(candidate.join("SKILL.md"), "# Reconnect").unwrap();
    let repo = init_git_repo(repo_dir.path());
    repo.remote("origin", "https://github.com/example/skills.git")
        .unwrap();

    let result =
        super::install_local_skill_cli(&store, &candidate, Some("reconnect".to_string())).unwrap();
    assert_eq!(result.skill_id, "existing-id");
    let repaired = store.get_skill_by_id("existing-id").unwrap().unwrap();
    assert_eq!(repaired.source_type, "local");
    assert_eq!(
        repaired.source_ref.as_deref(),
        Some(candidate.to_string_lossy().as_ref())
    );
    assert_eq!(repaired.source_subpath, None);
    assert_eq!(repaired.source_revision, None);
    let origin = store.get_skill_origin("existing-id").unwrap().unwrap();
    assert_eq!(origin.origin_kind, "local");
    assert_eq!(origin.update_strategy, "local_copy");
}

#[test]
fn cli_install_keeps_untracked_skill_subdirectory_local() {
    let (_dir, store) = make_store();
    let central_root = tempfile::tempdir().unwrap();
    set_central_path(&store, central_root.path());

    let repo_dir = tempfile::tempdir().unwrap();
    let repo = init_git_repo(repo_dir.path());
    repo.remote("origin", "https://github.com/example/project.git")
        .unwrap();
    let candidate = repo_dir.path().join("skills/demo");
    fs::create_dir_all(&candidate).unwrap();
    fs::write(candidate.join("SKILL.md"), "---\nname: demo\n---\n").unwrap();

    super::install_local_skill_cli(&store, &candidate, Some("demo".to_string())).unwrap();

    let record = store
        .list_skills()
        .unwrap()
        .into_iter()
        .find(|skill| skill.name == "demo")
        .unwrap();
    assert_eq!(record.source_type, "local");
    assert_eq!(
        record.source_ref.as_deref(),
        Some(candidate.to_string_lossy().as_ref())
    );
    assert_eq!(record.source_subpath, None);
    assert_eq!(record.source_revision, None);
}

#[test]
fn lists_and_installs_git_skills_without_network() {
    let app = tauri::test::mock_app();
    let (_dir, store) = make_store();
    let central_root = tempfile::tempdir().unwrap();
    set_central_path(&store, central_root.path());

    let repo_dir = tempfile::tempdir().unwrap();
    fs::write(repo_dir.path().join("SKILL.md"), "---\nname: Root\n---\n").unwrap();
    fs::create_dir_all(repo_dir.path().join("skills/a")).unwrap();
    fs::write(
        repo_dir.path().join("skills/a/SKILL.md"),
        "---\nname: A\n---\n",
    )
    .unwrap();
    let repo = init_git_repo(repo_dir.path());
    commit_all(&repo, "add skills");

    let candidates = super::list_git_skills(
        app.handle(),
        &store,
        repo_dir.path().to_string_lossy().as_ref(),
    )
    .unwrap();
    let subpaths: Vec<String> = candidates.into_iter().map(|c| c.subpath).collect();
    assert!(subpaths.contains(&".".to_string()));
    assert!(subpaths.iter().any(|s| s.ends_with("skills/a")));

    let res = super::install_git_skill_from_selection(
        app.handle(),
        &store,
        repo_dir.path().to_string_lossy().as_ref(),
        "skills/a",
        None,
    )
    .unwrap();
    assert!(res.central_path.exists());
}

#[test]
fn install_git_skill_errors_on_multi_skills_repo_root() {
    let app = tauri::test::mock_app();
    let (_dir, store) = make_store();
    let central_root = tempfile::tempdir().unwrap();
    set_central_path(&store, central_root.path());

    let repo_dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(repo_dir.path().join("skills/a")).unwrap();
    fs::create_dir_all(repo_dir.path().join("skills/b")).unwrap();
    fs::write(
        repo_dir.path().join("skills/a/SKILL.md"),
        "---\nname: A\n---\n",
    )
    .unwrap();
    fs::write(
        repo_dir.path().join("skills/b/SKILL.md"),
        "---\nname: B\n---\n",
    )
    .unwrap();
    let repo = init_git_repo(repo_dir.path());
    commit_all(&repo, "multi skills");

    let err = match super::install_git_skill(
        app.handle(),
        &store,
        repo_dir.path().to_string_lossy().as_ref(),
        None,
        None,
    ) {
        Ok(_) => panic!("expected error"),
        Err(e) => e,
    };
    assert!(format!("{:#}", err).contains("MULTI_SKILLS|"));
}

#[test]
fn lists_local_skills_with_invalid_entries() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path();
    fs::create_dir_all(base.join("skills/a")).unwrap();
    fs::create_dir_all(base.join("skills/b")).unwrap();
    fs::create_dir_all(base.join("skills/c")).unwrap();
    fs::create_dir_all(base.join("skills/d")).unwrap();

    fs::write(base.join("skills/a/SKILL.md"), "---\nname: A\n---\n").unwrap();
    fs::write(base.join("skills/c/SKILL.md"), "name: C\n").unwrap();
    fs::write(base.join("skills/d/SKILL.md"), "---\ndescription: D\n---\n").unwrap();

    let list = super::list_local_skills(base).unwrap();

    let find = |subpath: &str| list.iter().find(|c| c.subpath == subpath).cloned();

    let a = find("skills/a").expect("skills/a");
    assert!(a.valid);
    assert_eq!(a.name, "A");

    let b = find("skills/b").expect("skills/b");
    assert!(!b.valid);
    assert_eq!(b.reason.as_deref(), Some("missing_skill_md"));

    let c = find("skills/c").expect("skills/c");
    assert!(!c.valid);
    assert_eq!(c.reason.as_deref(), Some("invalid_frontmatter"));

    let d = find("skills/d").expect("skills/d");
    assert!(!d.valid);
    assert_eq!(d.reason.as_deref(), Some("missing_name"));
}

#[test]
fn install_local_selection_validates_skill_md() {
    let app = tauri::test::mock_app();
    let (_dir, store) = make_store();

    let central_root = tempfile::tempdir().unwrap();
    set_central_path(&store, central_root.path());

    let base = tempfile::tempdir().unwrap();
    fs::create_dir_all(base.path().join("skills/a")).unwrap();
    fs::create_dir_all(base.path().join("skills/b")).unwrap();
    fs::write(
        base.path().join("skills/a/SKILL.md"),
        "---\nname: Local A\n---\n",
    )
    .unwrap();

    let res = super::install_local_skill_from_selection(
        app.handle(),
        &store,
        base.path(),
        "skills/a",
        None,
    )
    .unwrap();
    assert!(res.central_path.exists());
    let skill = store.get_skill_by_id(&res.skill_id).unwrap().unwrap();
    assert_eq!(skill.name, "Local A");

    let err = match super::install_local_skill_from_selection(
        app.handle(),
        &store,
        base.path(),
        "skills/b",
        None,
    ) {
        Ok(_) => panic!("expected error"),
        Err(e) => e,
    };
    assert!(format!("{:#}", err).contains("SKILL_INVALID|missing_skill_md"));
}

/// Issue #28: when a git subpath is "skills", the derived name should be replaced by the
/// SKILL.md name to avoid path duplication (e.g. `~/.claude/skills/skills/`).
#[test]
fn install_git_skill_uses_skill_md_name_over_subpath_skills() {
    let app = tauri::test::mock_app();
    let (_dir, store) = make_store();
    let central_root = tempfile::tempdir().unwrap();
    set_central_path(&store, central_root.path());

    // Build a repo with skills/<folder> where the folder is named "skills" (simulating
    // a URL like https://github.com/owner/repo/tree/main/skills).
    let repo_dir = tempfile::tempdir().unwrap();
    let skills_dir = repo_dir.path().join("skills");
    fs::create_dir_all(&skills_dir).unwrap();
    fs::write(
        skills_dir.join("SKILL.md"),
        "---\nname: my-real-skill\ndescription: A real skill\n---\n",
    )
    .unwrap();
    fs::write(skills_dir.join("helper.txt"), b"data").unwrap();
    let repo = init_git_repo(repo_dir.path());
    commit_all(&repo, "add skill in skills dir");

    // install_git_skill_from_selection with subpath "skills" (no user-provided name)
    let res = super::install_git_skill_from_selection(
        app.handle(),
        &store,
        repo_dir.path().to_string_lossy().as_ref(),
        "skills",
        None,
    )
    .unwrap();

    // The name should be "my-real-skill" from SKILL.md, NOT "skills" from the subpath.
    assert_eq!(res.name, "my-real-skill");
    assert!(res.central_path.ends_with("my-real-skill"));
    assert!(res.central_path.join("SKILL.md").exists());

    let skill = store.get_skill_by_id(&res.skill_id).unwrap().unwrap();
    assert_eq!(skill.name, "my-real-skill");
    assert_eq!(skill.description.as_deref(), Some("A real skill"));
}

#[test]
fn install_git_skill_rejects_container_subpath_without_skill_md() {
    let app = tauri::test::mock_app();
    let (_dir, store) = make_store();
    let central_root = tempfile::tempdir().unwrap();
    set_central_path(&store, central_root.path());

    let repo_dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(
        repo_dir
            .path()
            .join("awesome_agent_skills/technical-writer"),
    )
    .unwrap();
    fs::write(
        repo_dir
            .path()
            .join("awesome_agent_skills/technical-writer/SKILL.md"),
        "---\nname: technical-writer\n---\n",
    )
    .unwrap();
    let repo = init_git_repo(repo_dir.path());
    commit_all(&repo, "add container skill");

    let err = match super::install_git_skill_from_selection(
        app.handle(),
        &store,
        repo_dir.path().to_string_lossy().as_ref(),
        "awesome_agent_skills",
        None,
    ) {
        Ok(_) => panic!("expected invalid skill path"),
        Err(e) => e,
    };
    assert!(format!("{:#}", err).contains("SKILL_INVALID|missing_skill_md"));
}

#[test]
fn install_git_skill_selection_accepts_specific_child_under_container() {
    let app = tauri::test::mock_app();
    let (_dir, store) = make_store();
    let central_root = tempfile::tempdir().unwrap();
    set_central_path(&store, central_root.path());

    let repo_dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(
        repo_dir
            .path()
            .join("awesome_agent_skills/technical-writer"),
    )
    .unwrap();
    fs::write(
        repo_dir
            .path()
            .join("awesome_agent_skills/technical-writer/SKILL.md"),
        "---\nname: technical-writer\ndescription: docs\n---\n",
    )
    .unwrap();
    let repo = init_git_repo(repo_dir.path());
    commit_all(&repo, "add container skill");

    let res = super::install_git_skill_from_selection(
        app.handle(),
        &store,
        repo_dir.path().to_string_lossy().as_ref(),
        "awesome_agent_skills/technical-writer",
        None,
    )
    .unwrap();

    assert_eq!(res.name, "technical-writer");
    assert!(res.central_path.join("SKILL.md").exists());
}

/// Issue #28: when user explicitly provides a name, SKILL.md should NOT override it.
#[test]
fn install_git_skill_respects_user_provided_name() {
    let app = tauri::test::mock_app();
    let (_dir, store) = make_store();
    let central_root = tempfile::tempdir().unwrap();
    set_central_path(&store, central_root.path());

    let repo_dir = tempfile::tempdir().unwrap();
    let skills_dir = repo_dir.path().join("skills");
    fs::create_dir_all(&skills_dir).unwrap();
    fs::write(skills_dir.join("SKILL.md"), "---\nname: md-name\n---\n").unwrap();
    let repo = init_git_repo(repo_dir.path());
    commit_all(&repo, "add skill");

    let res = super::install_git_skill_from_selection(
        app.handle(),
        &store,
        repo_dir.path().to_string_lossy().as_ref(),
        "skills",
        Some("user-custom-name".to_string()),
    )
    .unwrap();

    // User-provided name takes priority.
    assert_eq!(res.name, "user-custom-name");
}

/// Issue #28: install_git_skill (non-selection variant) also uses SKILL.md name.
#[test]
fn install_git_skill_derives_name_from_skill_md() {
    let app = tauri::test::mock_app();
    let (_dir, store) = make_store();
    let central_root = tempfile::tempdir().unwrap();
    set_central_path(&store, central_root.path());

    let repo_dir = tempfile::tempdir().unwrap();
    fs::write(
        repo_dir.path().join("SKILL.md"),
        "---\nname: proper-name\ndescription: desc\n---\n",
    )
    .unwrap();
    let repo = init_git_repo(repo_dir.path());
    commit_all(&repo, "init");

    // The repo name (derived from path) will be something like a temp dir name.
    // After install, the name should be "proper-name" from SKILL.md.
    let res = super::install_git_skill(
        app.handle(),
        &store,
        repo_dir.path().to_string_lossy().as_ref(),
        None,
        None,
    )
    .unwrap();

    assert_eq!(res.name, "proper-name");
    assert!(res.central_path.ends_with("proper-name"));
}

/// Issue #18: repos with skills in root-level subdirectories (no `skills/` parent)
/// should be detected as multi-skill repos.
#[test]
fn install_git_skill_detects_root_level_multi_skills() {
    let app = tauri::test::mock_app();
    let (_dir, store) = make_store();
    let central_root = tempfile::tempdir().unwrap();
    set_central_path(&store, central_root.path());

    // Build a repo with skills directly in root subdirectories (no skills/ parent)
    let repo_dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(repo_dir.path().join("skill-a")).unwrap();
    fs::create_dir_all(repo_dir.path().join("skill-b")).unwrap();
    fs::write(
        repo_dir.path().join("skill-a/SKILL.md"),
        "---\nname: Skill A\n---\n",
    )
    .unwrap();
    fs::write(
        repo_dir.path().join("skill-b/SKILL.md"),
        "---\nname: Skill B\n---\n",
    )
    .unwrap();
    let repo = init_git_repo(repo_dir.path());
    commit_all(&repo, "add root-level skills");

    // install_git_skill should detect multiple skills and bail with MULTI_SKILLS
    let err = match super::install_git_skill(
        app.handle(),
        &store,
        repo_dir.path().to_string_lossy().as_ref(),
        None,
        None,
    ) {
        Ok(_) => panic!("expected MULTI_SKILLS error"),
        Err(e) => e,
    };
    assert!(format!("{:#}", err).contains("MULTI_SKILLS|"));
}

/// Issue #18: list_git_skills should discover skills in root-level subdirectories.
#[test]
fn list_git_skills_finds_root_level_skills() {
    let app = tauri::test::mock_app();
    let (_dir, store) = make_store();
    let central_root = tempfile::tempdir().unwrap();
    set_central_path(&store, central_root.path());

    let repo_dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(repo_dir.path().join("my-skill-1")).unwrap();
    fs::create_dir_all(repo_dir.path().join("my-skill-2")).unwrap();
    fs::create_dir_all(repo_dir.path().join("not-a-skill")).unwrap();
    fs::write(
        repo_dir.path().join("my-skill-1/SKILL.md"),
        "---\nname: First\n---\n",
    )
    .unwrap();
    fs::write(
        repo_dir.path().join("my-skill-2/SKILL.md"),
        "---\nname: Second\n---\n",
    )
    .unwrap();
    // not-a-skill has no SKILL.md — should NOT be discovered
    let repo = init_git_repo(repo_dir.path());
    commit_all(&repo, "add root-level skills");

    let candidates = super::list_git_skills(
        app.handle(),
        &store,
        repo_dir.path().to_string_lossy().as_ref(),
    )
    .unwrap();

    let names: Vec<String> = candidates.iter().map(|c| c.name.clone()).collect();
    assert!(names.contains(&"First".to_string()), "should find First");
    assert!(names.contains(&"Second".to_string()), "should find Second");
    // "not-a-skill" should NOT appear
    assert!(
        !candidates.iter().any(|c| c.subpath.contains("not-a-skill")),
        "should not find not-a-skill"
    );
}

#[test]
fn list_git_skills_finds_root_skill_container_layout() {
    let app = tauri::test::mock_app();
    let (_dir, store) = make_store();
    let central_root = tempfile::tempdir().unwrap();
    set_central_path(&store, central_root.path());

    let repo_dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(repo_dir.path().join("custom-agent-skills/technical-writer")).unwrap();
    fs::write(
        repo_dir
            .path()
            .join("custom-agent-skills/technical-writer/SKILL.md"),
        "---\nname: technical-writer\ndescription: docs\n---\n",
    )
    .unwrap();
    let repo = init_git_repo(repo_dir.path());
    commit_all(&repo, "add container skill");

    let candidates = super::list_git_skills(
        app.handle(),
        &store,
        repo_dir.path().to_string_lossy().as_ref(),
    )
    .unwrap();

    let candidate = candidates
        .iter()
        .find(|c| c.name == "technical-writer")
        .expect("technical-writer should be discovered");
    assert_eq!(candidate.subpath, "custom-agent-skills/technical-writer");
    assert_eq!(candidate.description.as_deref(), Some("docs"));
}

#[test]
fn collect_skill_dirs_finds_skills_under_explicit_container() {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(dir.path().join("technical-writer")).unwrap();
    fs::create_dir_all(dir.path().join("not-a-skill")).unwrap();
    fs::write(
        dir.path().join("technical-writer/SKILL.md"),
        "---\nname: technical-writer\n---\n",
    )
    .unwrap();

    let dirs = super::collect_skill_dirs(dir.path());
    let rels: Vec<String> = dirs
        .iter()
        .map(|p| {
            p.strip_prefix(dir.path())
                .unwrap_or(p)
                .to_string_lossy()
                .to_string()
        })
        .collect();
    assert_eq!(rels, vec!["technical-writer".to_string()]);
}

#[test]
fn collect_skill_dirs_finds_multiple_skills_under_explicit_container() {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(dir.path().join("technical-writer")).unwrap();
    fs::create_dir_all(dir.path().join("python-expert")).unwrap();
    fs::create_dir_all(dir.path().join("not-a-skill")).unwrap();
    fs::write(
        dir.path().join("technical-writer/SKILL.md"),
        "---\nname: technical-writer\n---\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("python-expert/SKILL.md"),
        "---\nname: python-expert\n---\n",
    )
    .unwrap();

    let dirs = super::collect_skill_dirs(dir.path());
    let rels: Vec<String> = dirs
        .iter()
        .map(|p| {
            p.strip_prefix(dir.path())
                .unwrap_or(p)
                .to_string_lossy()
                .to_string()
        })
        .collect();
    assert_eq!(
        rels,
        vec!["python-expert".to_string(), "technical-writer".to_string()]
    );
}

#[test]
fn collect_skill_dirs_scans_named_skill_containers_but_not_generic_dirs() {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(dir.path().join("agent-pack/hidden-skill")).unwrap();
    fs::create_dir_all(dir.path().join("agent-skills/visible-skill")).unwrap();
    fs::write(
        dir.path().join("agent-pack/hidden-skill/SKILL.md"),
        "---\nname: hidden\n---\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("agent-skills/visible-skill/SKILL.md"),
        "---\nname: visible\n---\n",
    )
    .unwrap();

    let dirs = super::collect_skill_dirs(dir.path());
    assert_eq!(
        dirs,
        vec![dir.path().join("agent-skills").join("visible-skill")]
    );
    assert_eq!(
        super::scan_skill_candidates_in_dir(dir.path()),
        vec![(
            "visible".to_string(),
            "agent-skills/visible-skill".to_string()
        )]
    );
}

#[test]
fn collect_skill_dirs_deduplicates_known_root_containers() {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(dir.path().join("skills/technical-writer")).unwrap();
    fs::write(
        dir.path().join("skills/technical-writer/SKILL.md"),
        "---\nname: technical-writer\n---\n",
    )
    .unwrap();

    let dirs = super::collect_skill_dirs(dir.path());
    assert_eq!(dirs.len(), 1);
    assert!(dirs[0].ends_with("skills/technical-writer"));
}

#[test]
fn sync_skill_target_cli_restores_global_override() {
    let (dir, store) = make_store();
    let central_path = dir.path().join("central/demo");
    fs::create_dir_all(&central_path).unwrap();
    fs::write(central_path.join("SKILL.md"), "---\nname: demo\n---\n").unwrap();
    store
        .upsert_skill(&SkillRecord {
            id: "restore-global".to_string(),
            name: "demo".to_string(),
            description: None,
            source_type: "git".to_string(),
            source_ref: Some("https://github.com/example/demo".to_string()),
            source_subpath: None,
            source_revision: None,
            central_path: central_path.to_string_lossy().to_string(),
            content_hash: None,
            created_at: 1,
            updated_at: 1,
            last_sync_at: None,
            last_seen_at: 1,
            status: "ok".to_string(),
        })
        .unwrap();
    let target_root = dir.path().join("codex-override");
    store
        .set_setting(
            "tool_global_dir_override_codex",
            target_root.to_string_lossy().as_ref(),
        )
        .unwrap();

    super::sync_skill_target_cli(&store, "restore-global", "codex", "global", None).unwrap();

    assert!(target_root.join("demo").exists());
    let targets = store.list_skill_targets("restore-global").unwrap();
    assert_eq!(targets.len(), 1);
    assert_eq!(targets[0].scope, "global");
}

#[test]
fn sync_skill_target_cli_restores_project_scope() {
    let (dir, store) = make_store();
    let central_path = dir.path().join("central/demo");
    fs::create_dir_all(&central_path).unwrap();
    fs::write(central_path.join("SKILL.md"), "---\nname: demo\n---\n").unwrap();
    store
        .upsert_skill(&SkillRecord {
            id: "restore-project".to_string(),
            name: "demo".to_string(),
            description: None,
            source_type: "git".to_string(),
            source_ref: Some("https://github.com/example/demo".to_string()),
            source_subpath: None,
            source_revision: None,
            central_path: central_path.to_string_lossy().to_string(),
            content_hash: None,
            created_at: 1,
            updated_at: 1,
            last_sync_at: None,
            last_seen_at: 1,
            status: "ok".to_string(),
        })
        .unwrap();
    let project_root = dir.path().join("project");
    fs::create_dir_all(&project_root).unwrap();

    super::sync_skill_target_cli(
        &store,
        "restore-project",
        "codex",
        "project",
        Some(project_root.to_string_lossy().as_ref()),
    )
    .unwrap();

    let targets = store.list_skill_targets("restore-project").unwrap();
    assert_eq!(targets.len(), 1);
    assert_eq!(targets[0].scope, "project");
    assert_eq!(
        targets[0].project_path.as_deref(),
        Some(project_root.to_string_lossy().as_ref())
    );
    assert!(Path::new(&targets[0].target_path).exists());
}

/// Regression: the CLI update path used to re-materialise *every* target with
/// `sync_dir_copy_with_overwrite`, silently replacing healthy symlinks with full
/// copies of the skill — while leaving the stored `mode` as `symlink`, so
/// `skilldo list` kept reporting a link that was no longer there.
#[cfg(unix)]
#[test]
fn cli_update_keeps_symlink_targets_linked() {
    use std::os::unix::fs::symlink;

    let (dir, store) = make_store();

    let source = dir.path().join("source/demo");
    fs::create_dir_all(&source).unwrap();
    fs::write(source.join("SKILL.md"), "---\nname: demo\n---\n").unwrap();
    fs::write(source.join("a.txt"), b"v1").unwrap();
    fs::write(source.join("new-only.txt"), b"source version").unwrap();

    let central_path = dir.path().join("central/demo");
    fs::create_dir_all(&central_path).unwrap();
    fs::write(central_path.join("SKILL.md"), "---\nname: demo\n---\n").unwrap();

    store
        .upsert_skill(&SkillRecord {
            id: "cli-update".to_string(),
            name: "demo".to_string(),
            description: None,
            source_type: "local".to_string(),
            source_ref: Some(source.to_string_lossy().to_string()),
            source_subpath: None,
            source_revision: None,
            central_path: central_path.to_string_lossy().to_string(),
            content_hash: None,
            created_at: 1,
            updated_at: 1,
            last_sync_at: None,
            last_seen_at: 1,
            status: "ok".to_string(),
        })
        .unwrap();

    // Both branches in one pass: a healthy symlink target and a copy target.
    let link_target = dir.path().join("tools/linked/demo");
    fs::create_dir_all(link_target.parent().unwrap()).unwrap();
    symlink(&central_path, &link_target).unwrap();

    let copy_target = dir.path().join("tools/copied/demo");
    fs::create_dir_all(&copy_target).unwrap();
    fs::write(copy_target.join("a.txt"), b"stale").unwrap();

    for (id, tool, mode, path) in [
        ("t-link", "linked_tool", "symlink", &link_target),
        ("t-copy", "copied_tool", "copy", &copy_target),
    ] {
        store
            .upsert_skill_target(&SkillTargetRecord {
                id: id.to_string(),
                skill_id: "cli-update".to_string(),
                tool: tool.to_string(),
                scope: "global".to_string(),
                project_path: None,
                target_path: path.to_string_lossy().to_string(),
                mode: mode.to_string(),
                status: "ok".to_string(),
                last_error: None,
                synced_at: None,
            })
            .unwrap();
    }

    let out = super::update_managed_skill_from_source_cli(&store, "cli-update").unwrap();

    let recovery_copy = fs::read_dir(central_path.parent().unwrap())
        .unwrap()
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .find(|path| {
            path.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with(".skilldo-old-")
        })
        .expect("old central content must be retained for recovery");
    assert_eq!(
        fs::read_to_string(recovery_copy.join("SKILL.md")).unwrap(),
        "---\nname: demo\n---\n"
    );
    assert!(!recovery_copy.join("new-only.txt").exists());

    // The link survived the update and still resolves to the (swapped) central
    // directory, so it picks up the new content for free.
    let meta = fs::symlink_metadata(&link_target).unwrap();
    assert!(
        meta.file_type().is_symlink(),
        "symlink target was materialised"
    );
    assert_eq!(fs::read_link(&link_target).unwrap(), central_path);
    assert_eq!(fs::read_to_string(link_target.join("a.txt")).unwrap(), "v1");
    assert!(
        !out.updated_targets.contains(&"linked_tool".to_string()),
        "a healthy link needs no re-sync"
    );

    // Copy targets keep the old behaviour: overwritten in place, not a link.
    assert!(out.updated_targets.contains(&"copied_tool".to_string()));
    assert!(!fs::symlink_metadata(&copy_target)
        .unwrap()
        .file_type()
        .is_symlink());
    assert_eq!(fs::read_to_string(copy_target.join("a.txt")).unwrap(), "v1");

    // Self-healing: a target that an older CLI update had already materialised
    // into a real directory is rebuilt as a link on the next pass.
    fs::remove_dir_all(&link_target).unwrap();
    fs::create_dir_all(&link_target).unwrap();
    fs::write(link_target.join("a.txt"), b"materialised").unwrap();

    let healed = super::update_managed_skill_from_source_cli(&store, "cli-update").unwrap();
    assert!(healed.updated_targets.contains(&"linked_tool".to_string()));
    assert!(fs::symlink_metadata(&link_target)
        .unwrap()
        .file_type()
        .is_symlink());
    assert_eq!(fs::read_link(&link_target).unwrap(), central_path);
}

#[test]
fn cli_local_update_copies_git_worktree_without_mutating_it() {
    let (dir, store) = make_store();
    let source = dir.path().join("source/demo");
    fs::create_dir_all(&source).unwrap();
    fs::write(source.join("SKILL.md"), "---\nname: demo\n---\n").unwrap();
    fs::write(source.join("content.txt"), "committed").unwrap();
    let repo = init_git_repo(&source);
    let committed_head = repo.head().unwrap().target().unwrap();
    fs::write(source.join("content.txt"), "working tree update").unwrap();

    let central_path = dir.path().join("central/demo");
    fs::create_dir_all(&central_path).unwrap();
    fs::write(central_path.join("SKILL.md"), "---\nname: demo\n---\n").unwrap();
    store
        .upsert_skill(&SkillRecord {
            id: "local-git-update".to_string(),
            name: "demo".to_string(),
            description: None,
            source_type: "local".to_string(),
            source_ref: Some(source.to_string_lossy().to_string()),
            source_subpath: None,
            source_revision: None,
            central_path: central_path.to_string_lossy().to_string(),
            content_hash: None,
            created_at: 1,
            updated_at: 1,
            last_sync_at: None,
            last_seen_at: 1,
            status: "ok".to_string(),
        })
        .unwrap();

    super::update_managed_skill_from_source_cli(&store, "local-git-update").unwrap();

    assert_eq!(
        fs::read_to_string(central_path.join("content.txt")).unwrap(),
        "working tree update"
    );
    assert_eq!(repo.head().unwrap().target().unwrap(), committed_head);
    assert_eq!(
        fs::read_to_string(source.join("content.txt")).unwrap(),
        "working tree update"
    );
}

#[test]
fn package_checks_and_updates_are_manual_for_both_clients() {
    let app = tauri::test::mock_app();
    let (dir, store) = make_store();
    let marker = dir.path().join("command-ran");
    let package = SkillRecord {
        id: "generator".into(),
        name: "skill-creator".into(),
        description: None,
        source_type: "package".into(),
        source_ref: Some(
            serde_json::json!({
                "package":"@example/generator",
                "command":format!("echo unexpected > {}",marker.display())
            })
            .to_string(),
        ),
        source_subpath: None,
        source_revision: None,
        central_path: dir.path().join("central").to_string_lossy().into_owned(),
        content_hash: None,
        created_at: 1,
        updated_at: 1,
        last_sync_at: None,
        last_seen_at: 1,
        status: "ok".into(),
    };
    store.upsert_skill(&package).unwrap();
    for check in [
        super::check_managed_skill_update(app.handle(), &store, &package.id).unwrap(),
        super::check_all_managed_skill_updates(app.handle(), &store)
            .unwrap()
            .remove(0),
        super::check_managed_skill_update_cli(&store, &package.id).unwrap(),
    ] {
        assert!(!check.checkable && !check.has_update);
        assert!(check.message.unwrap().starts_with("PACKAGE_MANUAL|"));
    }
    for result in [
        super::update_managed_skill_from_source(app.handle(), &store, &package.id),
        super::update_managed_skill_from_source_cli(&store, &package.id),
    ] {
        assert!(result
            .err()
            .unwrap()
            .to_string()
            .starts_with("PACKAGE_MANUAL|"));
    }
    assert!(!marker.exists());
    assert_eq!(
        store.get_skill_by_id(&package.id).unwrap().as_ref(),
        Some(&package)
    );
}

#[test]
fn git_updates_verify_exact_source_and_refuse_developer_content() {
    let app = tauri::test::mock_app();
    let (dir, store) = make_store();
    let root = dir.path().join("hub");
    set_central_path(&store, &root);
    let repo_path = dir.path().join("upstream");
    let source = repo_path.join("skills/fixture");
    fs::create_dir_all(&source).unwrap();
    let before = "---\nname: fixture\n---\nfirst\n";
    let after = "---\nname: fixture\n---\nsecond version\n";
    fs::write(source.join("SKILL.md"), before).unwrap();
    let repo = init_git_repo(&repo_path);
    let original = super::stage_pinned_git_skill(
        &store,
        repo_path.to_str().unwrap(),
        Some("skills/fixture"),
        "fixture",
        repo.head().unwrap().target().unwrap(),
        &crate::core::content_hash::profile_content_digest(&source).unwrap(),
    )
    .unwrap()
    .install(&store)
    .unwrap();
    let central = Path::new(&original.central_path);
    fs::write(source.join("SKILL.md"), after).unwrap();
    let next = commit_all(&repo, "change exact subpath");
    let check = super::check_managed_skill_update(app.handle(), &store, &original.id).unwrap();
    assert!(check.checkable && check.has_update, "{:?}", check.message);
    let assert_blocked = |prefix: &str| {
        let error = super::update_managed_skill_from_source_cli(&store, &original.id)
            .err()
            .unwrap();
        assert!(error.to_string().starts_with(prefix), "{error:#}");
        let check = super::check_managed_skill_update(app.handle(), &store, &original.id).unwrap();
        assert!(!check.checkable && !check.has_update);
        assert!(check.message.unwrap().starts_with(prefix));
    };
    let mut invalid = original.clone();
    invalid.source_revision = None;
    store.upsert_skill(&invalid).unwrap();
    assert_blocked("UPDATE_BASELINE|");
    invalid.source_type = "local".into();
    store.upsert_skill(&invalid).unwrap();
    assert!(super::update_with_scope(&store, &original.id, true).is_err());
    store.upsert_skill(&original).unwrap();
    fs::write(central.join(".git"), "gitdir: ../worktree").unwrap();
    assert_blocked("UPDATE_WORKTREE|");
    fs::remove_file(central.join(".git")).unwrap();
    fs::write(central.join("SKILL.md"), "user changes").unwrap();
    assert_blocked("UPDATE_DIRTY|");
    assert_eq!(
        fs::read_to_string(central.join("SKILL.md")).unwrap(),
        "user changes"
    );
    invalid = original.clone();
    invalid.content_hash = Some(super::hash_dir(central).unwrap());
    store.upsert_skill(&invalid).unwrap();
    assert_blocked("UPDATE_BASELINE|");
    store.upsert_skill(&original).unwrap();
    fs::write(central.join("SKILL.md"), before).unwrap();
    let updated =
        super::update_managed_skill_from_source(app.handle(), &store, &original.id).unwrap();
    assert!(updated.changed);
    assert_eq!(updated.source_revision, Some(next.to_string()));
    let stored = store.get_skill_by_id(&original.id).unwrap().unwrap();
    assert_eq!(stored.source_ref, original.source_ref);
    assert_eq!(stored.source_subpath, original.source_subpath);
    assert_eq!(fs::read_to_string(central.join("SKILL.md")).unwrap(), after);
    let current = super::update_with_scope(&store, &original.id, true).unwrap();
    assert!(!current.changed);
    assert_eq!(store.get_skill_by_id(&original.id).unwrap(), Some(stored));
}
