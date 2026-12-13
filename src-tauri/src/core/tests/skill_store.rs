use std::path::PathBuf;

use crate::core::skill_store::{SkillOriginRecord, SkillRecord, SkillStore, SkillTargetRecord};
use rusqlite::Connection;
use sha2::{Digest, Sha256};

fn make_store() -> (tempfile::TempDir, SkillStore) {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = dir.path().join("test.db");
    let store = SkillStore::new(db);
    store.ensure_schema().expect("ensure_schema");
    (dir, store)
}

fn make_skill(id: &str, name: &str, central_path: &str, updated_at: i64) -> SkillRecord {
    SkillRecord {
        id: id.to_string(),
        name: name.to_string(),
        description: None,
        source_type: "local".to_string(),
        source_ref: Some("/tmp/source".to_string()),
        source_subpath: None,
        source_revision: None,
        central_path: central_path.to_string(),
        content_hash: None,
        created_at: 1,
        updated_at,
        last_sync_at: None,
        last_seen_at: 1,
        status: "ok".to_string(),
    }
}

#[test]
fn schema_is_idempotent() {
    let (_dir, store) = make_store();
    store.ensure_schema().expect("ensure_schema again");
}

#[test]
fn malformed_but_integral_restore_snapshot_does_not_replace_live_database() {
    let (dir, store) = make_store();
    store
        .upsert_skill(&make_skill("keep", "keep", "/central/keep", 1))
        .unwrap();
    let live_path = store.db_path().to_path_buf();
    let live_before = std::fs::read(&live_path).unwrap();
    let live_hash = Sha256::digest(&live_before);

    let malformed_path = dir.path().join("malformed.db");
    let malformed = Connection::open(&malformed_path).unwrap();
    malformed
        .execute_batch(
            "CREATE TABLE skills (id TEXT PRIMARY KEY, name TEXT); PRAGMA user_version = 6;",
        )
        .unwrap();
    let integrity: String = malformed
        .query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .unwrap();
    assert_eq!(integrity, "ok");
    drop(malformed);

    let error = store
        .import_database_snapshot(&std::fs::read(malformed_path).unwrap())
        .unwrap_err();
    assert!(error.to_string().contains("必需字段"));
    assert_eq!(Sha256::digest(std::fs::read(live_path).unwrap()), live_hash);
    assert_eq!(store.list_skills().unwrap()[0].id, "keep");
}

#[test]
fn valid_restore_keeps_a_readable_backup_of_the_previous_database() {
    let (_target_dir, target) = make_store();
    target
        .upsert_skill(&make_skill("old", "old", "/central/old", 1))
        .unwrap();
    let previous_db = target.db_path().to_path_buf();

    let (_source_dir, source) = make_store();
    source
        .upsert_skill(&make_skill("new", "new", "/central/new", 2))
        .unwrap();
    target
        .import_database_snapshot(&source.export_database_snapshot().unwrap())
        .unwrap();

    assert_eq!(target.list_skills().unwrap()[0].id, "new");
    let backup_path = std::fs::read_dir(previous_db.parent().unwrap())
        .unwrap()
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .find(|path| {
            path.file_name()
                .is_some_and(|name| name.to_string_lossy().contains("pre-restore-"))
        })
        .expect("pre-restore database snapshot is retained");
    let backup = Connection::open(backup_path).unwrap();
    let old_count: i64 = backup
        .query_row("SELECT COUNT(*) FROM skills WHERE id = 'old'", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(old_count, 1);
}

#[test]
fn schema_repairs_missing_origin_table_at_current_version() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = dir.path().join("test.db");
    let conn = Connection::open(&db).unwrap();
    conn.execute_batch(
        "CREATE TABLE skills (
          id TEXT PRIMARY KEY,
          name TEXT NOT NULL,
          description TEXT NULL,
          source_type TEXT NOT NULL,
          source_ref TEXT NULL,
          source_subpath TEXT NULL,
          source_revision TEXT NULL,
          central_path TEXT NOT NULL UNIQUE,
          content_hash TEXT NULL,
          created_at INTEGER NOT NULL,
          updated_at INTEGER NOT NULL,
          last_sync_at INTEGER NULL,
          last_seen_at INTEGER NOT NULL,
          status TEXT NOT NULL
        );
        CREATE TABLE skill_targets (
          id TEXT PRIMARY KEY,
          skill_id TEXT NOT NULL,
          tool TEXT NOT NULL,
          scope TEXT NOT NULL DEFAULT 'global',
          project_path TEXT NULL,
          target_path TEXT NOT NULL,
          mode TEXT NOT NULL,
          status TEXT NOT NULL,
          last_error TEXT NULL,
          synced_at INTEGER NULL
        );
        CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT NOT NULL);
        CREATE TABLE discovered_skills (
          id TEXT PRIMARY KEY,
          tool TEXT NOT NULL,
          found_path TEXT NOT NULL,
          name_guess TEXT NULL,
          fingerprint TEXT NULL,
          found_at INTEGER NOT NULL,
          imported_skill_id TEXT NULL
        );
        CREATE TABLE skill_tags (
          id INTEGER PRIMARY KEY AUTOINCREMENT,
          name TEXT NOT NULL UNIQUE COLLATE NOCASE,
          created_at INTEGER NOT NULL,
          updated_at INTEGER NOT NULL
        );
        CREATE TABLE skill_tag_links (
          skill_id TEXT NOT NULL,
          tag_id INTEGER NOT NULL,
          created_at INTEGER NOT NULL,
          PRIMARY KEY (skill_id, tag_id)
        );
        PRAGMA user_version = 6;",
    )
    .unwrap();
    drop(conn);

    let store = SkillStore::new(db.clone());
    store.ensure_schema().unwrap();

    let conn = Connection::open(&db).unwrap();
    let count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'skill_origins'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(count, 1);
}

#[test]
fn migrates_v3_targets_to_global_scope() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = dir.path().join("test.db");
    let conn = Connection::open(&db).unwrap();
    conn.execute_batch(
        "CREATE TABLE skills (
          id TEXT PRIMARY KEY,
          name TEXT NOT NULL,
          description TEXT NULL,
          source_type TEXT NOT NULL,
          source_ref TEXT NULL,
          source_subpath TEXT NULL,
          source_revision TEXT NULL,
          central_path TEXT NOT NULL UNIQUE,
          content_hash TEXT NULL,
          created_at INTEGER NOT NULL,
          updated_at INTEGER NOT NULL,
          last_sync_at INTEGER NULL,
          last_seen_at INTEGER NOT NULL,
          status TEXT NOT NULL
        );
        CREATE TABLE skill_targets (
          id TEXT PRIMARY KEY,
          skill_id TEXT NOT NULL,
          tool TEXT NOT NULL,
          target_path TEXT NOT NULL,
          mode TEXT NOT NULL,
          status TEXT NOT NULL,
          last_error TEXT NULL,
          synced_at INTEGER NULL,
          UNIQUE(skill_id, tool),
          FOREIGN KEY(skill_id) REFERENCES skills(id) ON DELETE CASCADE
        );
        CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT NOT NULL);
        CREATE TABLE discovered_skills (
          id TEXT PRIMARY KEY,
          tool TEXT NOT NULL,
          found_path TEXT NOT NULL,
          name_guess TEXT NULL,
          fingerprint TEXT NULL,
          found_at INTEGER NOT NULL,
          imported_skill_id TEXT NULL,
          FOREIGN KEY(imported_skill_id) REFERENCES skills(id) ON DELETE SET NULL
        );
        INSERT INTO skills (
          id, name, description, source_type, source_ref, source_subpath, source_revision,
          central_path, content_hash, created_at, updated_at, last_sync_at, last_seen_at, status
        ) VALUES (
          's1', 'S1', NULL, 'local', NULL, NULL, NULL,
          '/central/s1', NULL, 1, 2, NULL, 1, 'ok'
        );
        INSERT INTO skill_targets (
          id, skill_id, tool, target_path, mode, status, last_error, synced_at
        ) VALUES (
          't1', 's1', 'cursor', '/target/s1', 'copy', 'ok', NULL, 3
        );
        PRAGMA user_version = 3;",
    )
    .unwrap();
    drop(conn);

    let store = SkillStore::new(db);
    store.ensure_schema().unwrap();

    let target = store
        .get_skill_target("s1", "cursor", "global", None)
        .unwrap()
        .unwrap();
    assert_eq!(target.target_path, "/target/s1");
    assert_eq!(target.scope, "global");
    assert!(target.project_path.is_none());
}

#[test]
fn settings_roundtrip_and_update() {
    let (_dir, store) = make_store();

    assert_eq!(store.get_setting("missing").unwrap(), None);
    store.set_setting("k", "v1").unwrap();
    assert_eq!(store.get_setting("k").unwrap().as_deref(), Some("v1"));
    store.set_setting("k", "v2").unwrap();
    assert_eq!(store.get_setting("k").unwrap().as_deref(), Some("v2"));

    store.set_onboarding_completed(true).unwrap();
    assert_eq!(
        store
            .get_setting("onboarding_completed")
            .unwrap()
            .as_deref(),
        Some("true")
    );
    store.set_onboarding_completed(false).unwrap();
    assert_eq!(
        store
            .get_setting("onboarding_completed")
            .unwrap()
            .as_deref(),
        Some("false")
    );
}

#[test]
fn skills_upsert_list_get_delete() {
    let (_dir, store) = make_store();

    let a = make_skill("a", "A", "/central/a", 10);
    let b = make_skill("b", "B", "/central/b", 20);
    store.upsert_skill(&a).unwrap();
    store.upsert_skill(&b).unwrap();

    let listed = store.list_skills().unwrap();
    assert_eq!(listed.len(), 2);
    assert_eq!(listed[0].id, "b");
    assert_eq!(listed[1].id, "a");

    let got = store.get_skill_by_id("a").unwrap().unwrap();
    assert_eq!(got.name, "A");

    let mut a2 = a.clone();
    a2.name = "A2".to_string();
    a2.updated_at = 30;
    store.upsert_skill(&a2).unwrap();
    assert_eq!(store.get_skill_by_id("a").unwrap().unwrap().name, "A2");
    assert_eq!(store.list_skills().unwrap()[0].id, "a");

    store.delete_skill("a").unwrap();
    assert!(store.get_skill_by_id("a").unwrap().is_none());
}

#[test]
fn skill_targets_upsert_unique_constraint_and_list_order() {
    let (_dir, store) = make_store();
    let skill = make_skill("s1", "S1", "/central/s1", 1);
    store.upsert_skill(&skill).unwrap();

    let t1 = SkillTargetRecord {
        id: "t1".to_string(),
        skill_id: "s1".to_string(),
        tool: "cursor".to_string(),
        scope: "global".to_string(),
        project_path: None,
        target_path: "/target/1".to_string(),
        mode: "copy".to_string(),
        status: "ok".to_string(),
        last_error: None,
        synced_at: None,
    };
    store.upsert_skill_target(&t1).unwrap();
    assert_eq!(
        store
            .get_skill_target("s1", "cursor", "global", None)
            .unwrap()
            .unwrap()
            .target_path,
        "/target/1"
    );

    let mut t1b = t1.clone();
    t1b.id = "t2".to_string();
    t1b.target_path = "/target/2".to_string();
    store.upsert_skill_target(&t1b).unwrap();
    assert_eq!(
        store
            .get_skill_target("s1", "cursor", "global", None)
            .unwrap()
            .unwrap()
            .id,
        "t1",
        "unique(skill_id, tool) 冲突时应更新现有行而不是替换 id"
    );
    assert_eq!(
        store
            .get_skill_target("s1", "cursor", "global", None)
            .unwrap()
            .unwrap()
            .target_path,
        "/target/2"
    );

    let t2 = SkillTargetRecord {
        id: "t3".to_string(),
        skill_id: "s1".to_string(),
        tool: "claude_code".to_string(),
        scope: "global".to_string(),
        project_path: None,
        target_path: "/target/cc".to_string(),
        mode: "copy".to_string(),
        status: "ok".to_string(),
        last_error: None,
        synced_at: None,
    };
    store.upsert_skill_target(&t2).unwrap();

    let targets = store.list_skill_targets("s1").unwrap();
    assert_eq!(targets.len(), 2);
    assert_eq!(targets[0].tool, "claude_code");
    assert_eq!(targets[1].tool, "cursor");

    store
        .delete_skill_target("s1", "cursor", "global", None)
        .unwrap();
    assert!(store
        .get_skill_target("s1", "cursor", "global", None)
        .unwrap()
        .is_none());
}

#[test]
fn project_targets_coexist_by_project_path_and_delete_precisely() {
    let (_dir, store) = make_store();
    let skill = make_skill("s1", "S1", "/central/s1", 1);
    store.upsert_skill(&skill).unwrap();

    let global = SkillTargetRecord {
        id: "global".to_string(),
        skill_id: "s1".to_string(),
        tool: "cursor".to_string(),
        scope: "global".to_string(),
        project_path: None,
        target_path: "/global/cursor/s1".to_string(),
        mode: "copy".to_string(),
        status: "ok".to_string(),
        last_error: None,
        synced_at: Some(1),
    };
    let project_a = SkillTargetRecord {
        id: "project-a".to_string(),
        skill_id: "s1".to_string(),
        tool: "cursor".to_string(),
        scope: "project".to_string(),
        project_path: Some("/projects/a".to_string()),
        target_path: "/projects/a/.agents/skills/s1".to_string(),
        mode: "symlink".to_string(),
        status: "ok".to_string(),
        last_error: None,
        synced_at: Some(2),
    };
    let project_b = SkillTargetRecord {
        id: "project-b".to_string(),
        skill_id: "s1".to_string(),
        tool: "cursor".to_string(),
        scope: "project".to_string(),
        project_path: Some("/projects/b".to_string()),
        target_path: "/projects/b/.agents/skills/s1".to_string(),
        mode: "symlink".to_string(),
        status: "ok".to_string(),
        last_error: None,
        synced_at: Some(3),
    };

    store.upsert_skill_target(&global).unwrap();
    store.upsert_skill_target(&project_a).unwrap();
    store.upsert_skill_target(&project_b).unwrap();

    assert_eq!(store.list_skill_targets("s1").unwrap().len(), 3);
    assert_eq!(
        store
            .get_skill_target("s1", "cursor", "global", None)
            .unwrap()
            .unwrap()
            .target_path,
        "/global/cursor/s1"
    );
    assert_eq!(
        store
            .get_skill_target("s1", "cursor", "project", Some("/projects/a"))
            .unwrap()
            .unwrap()
            .target_path,
        "/projects/a/.agents/skills/s1"
    );
    assert_eq!(
        store
            .get_skill_target("s1", "cursor", "project", Some("/projects/b"))
            .unwrap()
            .unwrap()
            .target_path,
        "/projects/b/.agents/skills/s1"
    );

    let mut updated_project_a = project_a.clone();
    updated_project_a.id = "project-a-new-id".to_string();
    updated_project_a.target_path = "/projects/a/.agents/skills/s1-updated".to_string();
    store.upsert_skill_target(&updated_project_a).unwrap();

    let got_project_a = store
        .get_skill_target("s1", "cursor", "project", Some("/projects/a"))
        .unwrap()
        .unwrap();
    assert_eq!(got_project_a.id, "project-a");
    assert_eq!(
        got_project_a.target_path,
        "/projects/a/.agents/skills/s1-updated"
    );
    assert_eq!(store.list_skill_targets("s1").unwrap().len(), 3);

    store
        .delete_skill_target("s1", "cursor", "project", Some("/projects/a"))
        .unwrap();

    assert!(store
        .get_skill_target("s1", "cursor", "project", Some("/projects/a"))
        .unwrap()
        .is_none());
    assert!(store
        .get_skill_target("s1", "cursor", "project", Some("/projects/b"))
        .unwrap()
        .is_some());
    assert!(store
        .get_skill_target("s1", "cursor", "global", None)
        .unwrap()
        .is_some());
}

#[test]
fn deleting_skill_cascades_targets() {
    let (_dir, store) = make_store();
    let skill = make_skill("s1", "S1", "/central/s1", 1);
    store.upsert_skill(&skill).unwrap();

    let t = SkillTargetRecord {
        id: "t1".to_string(),
        skill_id: "s1".to_string(),
        tool: "cursor".to_string(),
        scope: "global".to_string(),
        project_path: None,
        target_path: "/target/1".to_string(),
        mode: "copy".to_string(),
        status: "ok".to_string(),
        last_error: None,
        synced_at: None,
    };
    store.upsert_skill_target(&t).unwrap();
    assert_eq!(store.list_skill_targets("s1").unwrap().len(), 1);

    store.delete_skill("s1").unwrap();
    assert_eq!(store.list_skill_targets("s1").unwrap().len(), 0);
}

#[test]
fn tags_can_be_created_renamed_linked_and_deleted() {
    let (_dir, store) = make_store();
    let skill = make_skill("s1", "S1", "/central/s1", 1);
    store.upsert_skill(&skill).unwrap();

    let frontend = store.create_tag(" Frontend ").unwrap();
    assert_eq!(frontend.name, "Frontend");
    assert!(store.create_tag("frontend").is_err());

    let docs = store.create_tag("Docs").unwrap();
    store.set_skill_tags("s1", &[frontend.id, docs.id]).unwrap();
    store
        .set_skill_tags("s1", &[frontend.id, frontend.id, docs.id])
        .unwrap();

    let linked = store.get_skill_tags("s1").unwrap();
    assert_eq!(linked.len(), 2);
    assert_eq!(linked[0].name, "Docs");
    assert_eq!(linked[1].name, "Frontend");

    let renamed = store.rename_tag(frontend.id, "UI").unwrap();
    assert_eq!(renamed.name, "UI");
    assert!(store.rename_tag(renamed.id, "docs").is_err());

    let tags = store.list_tags_with_counts().unwrap();
    assert_eq!(tags.len(), 2);
    assert_eq!(tags[0].name, "Docs");
    assert_eq!(tags[0].skill_count, 1);
    assert_eq!(tags[1].name, "UI");
    assert_eq!(tags[1].skill_count, 1);

    store.delete_tag(docs.id).unwrap();
    let linked = store.get_skill_tags("s1").unwrap();
    assert_eq!(linked.len(), 1);
    assert_eq!(linked[0].name, "UI");
}

#[test]
fn tag_links_are_removed_when_skill_is_deleted_and_untagged_is_counted() {
    let (_dir, store) = make_store();
    let tagged = make_skill("tagged", "Tagged", "/central/tagged", 2);
    let untagged = make_skill("untagged", "Untagged", "/central/untagged", 1);
    store.upsert_skill(&tagged).unwrap();
    store.upsert_skill(&untagged).unwrap();

    let tag = store.create_tag("Frontend").unwrap();
    store.set_skill_tags("tagged", &[tag.id]).unwrap();

    assert_eq!(store.list_untagged_skill_ids().unwrap(), vec!["untagged"]);

    store.delete_skill("tagged").unwrap();
    assert!(store.get_skill_tags("tagged").unwrap().is_empty());
    assert_eq!(store.list_tags_with_counts().unwrap()[0].skill_count, 0);
}

#[test]
fn description_stored_and_retrieved() {
    let (_dir, store) = make_store();
    let mut skill = make_skill("d1", "D1", "/central/d1", 1);
    skill.description = Some("A test skill description".to_string());
    store.upsert_skill(&skill).unwrap();

    let got = store.get_skill_by_id("d1").unwrap().unwrap();
    assert_eq!(got.description.as_deref(), Some("A test skill description"));
}

#[test]
fn description_null_by_default() {
    let (_dir, store) = make_store();
    let skill = make_skill("d2", "D2", "/central/d2", 1);
    store.upsert_skill(&skill).unwrap();

    let got = store.get_skill_by_id("d2").unwrap().unwrap();
    assert!(got.description.is_none());
}

#[test]
fn update_skill_description_backfills() {
    let (_dir, store) = make_store();
    let skill = make_skill("d3", "D3", "/central/d3", 1);
    store.upsert_skill(&skill).unwrap();

    assert!(store
        .get_skill_by_id("d3")
        .unwrap()
        .unwrap()
        .description
        .is_none());

    store
        .update_skill_description("d3", Some("backfilled"))
        .unwrap();
    assert_eq!(
        store
            .get_skill_by_id("d3")
            .unwrap()
            .unwrap()
            .description
            .as_deref(),
        Some("backfilled")
    );
}

#[test]
fn skill_origin_roundtrip_and_cascades() {
    let (_dir, store) = make_store();
    let skill = make_skill("origin-skill", "Origin", "/central/origin", 1);
    store.upsert_skill(&skill).unwrap();

    let origin = SkillOriginRecord {
        skill_id: "origin-skill".to_string(),
        origin_kind: "git".to_string(),
        origin_role: "mine".to_string(),
        provider: Some("git".to_string()),
        remote_url: Some("https://github.com/me/repo.git".to_string()),
        owner: Some("me".to_string()),
        repo: Some("repo".to_string()),
        branch: Some("main".to_string()),
        subpath: Some("skills/foo".to_string()),
        update_strategy: "git_pull".to_string(),
        publish_strategy: "git_push".to_string(),
        manual_override: true,
        reason: Some("test".to_string()),
        updated_at: 42,
    };
    store.upsert_skill_origin(&origin).unwrap();

    let got = store.get_skill_origin("origin-skill").unwrap().unwrap();
    assert_eq!(got, origin);

    store.delete_skill("origin-skill").unwrap();
    assert!(store.get_skill_origin("origin-skill").unwrap().is_none());
}

#[test]
fn error_context_includes_db_path() {
    let store = SkillStore::new(PathBuf::from("/this/path/should/not/exist/test.db"));
    let err = store.ensure_schema().unwrap_err();
    let msg = format!("{:#}", err);
    assert!(msg.contains("failed to open db at"), "{msg}");
}

#[test]
fn database_snapshot_roundtrips_every_table_and_secret() {
    let (_dir, store) = make_store();
    let skill = make_skill("snapshot-skill", "Snapshot", "/central/snapshot", 9);
    store.upsert_skill(&skill).unwrap();
    store.set_setting("github_token", "top-secret").unwrap();
    store
        .with_conn(|conn| {
            conn.execute(
                "INSERT INTO discovered_skills
                 (id, tool, found_path, name_guess, fingerprint, found_at, imported_skill_id)
                 VALUES ('discovered-1', 'codex', '/tmp/found', 'Found', 'hash', 3, NULL)",
                [],
            )?;
            conn.execute(
                "INSERT INTO skill_tags (id, name, created_at, updated_at)
                 VALUES (17, 'portable', 4, 5)",
                [],
            )?;
            conn.execute(
                "INSERT INTO skill_tag_links (skill_id, tag_id, created_at)
                 VALUES ('snapshot-skill', 17, 6)",
                [],
            )?;
            Ok(())
        })
        .unwrap();

    let snapshot = store.export_database_snapshot().unwrap();
    store.delete_skill("snapshot-skill").unwrap();
    store.delete_setting("github_token").unwrap();
    store
        .with_conn(|conn| {
            conn.execute("DELETE FROM discovered_skills", [])?;
            Ok(())
        })
        .unwrap();

    store.import_database_snapshot(&snapshot).unwrap();

    assert_eq!(
        store.get_setting("github_token").unwrap().as_deref(),
        Some("top-secret")
    );
    assert!(store.get_skill_by_id("snapshot-skill").unwrap().is_some());
    assert_eq!(
        store.get_skill_tags("snapshot-skill").unwrap()[0].name,
        "portable"
    );
    let discovered: i64 = store
        .with_conn(|conn| {
            Ok(conn.query_row(
                "SELECT COUNT(*) FROM discovered_skills WHERE id='discovered-1'",
                [],
                |row| row.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(discovered, 1);
}

#[test]
fn device_diagnostics_does_not_create_missing_database() {
    let dir = tempfile::tempdir().unwrap();
    let parent = dir.path().join("missing");
    assert!(SkillStore::open_device_diagnostics(parent.join("test.db"))
        .unwrap()
        .is_none());
    assert!(!parent.exists());
}

#[test]
fn device_diagnostics_snapshot_preserves_database_and_rejects_writes() {
    let (dir, store) = make_store();
    store.set_setting("language", "en").unwrap();
    let path = store.db_path();
    let before = std::fs::read(path).unwrap();
    let diagnostics = SkillStore::open_device_diagnostics(path.to_owned())
        .unwrap()
        .unwrap();
    assert_eq!(
        diagnostics.get_setting("language").unwrap().as_deref(),
        Some("en")
    );
    assert!(diagnostics.set_setting("language", "zh").is_err());
    assert_eq!(std::fs::read(path).unwrap(), before);
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);

    store.set_setting("language", "zh").unwrap();
    assert_eq!(
        diagnostics.get_setting("language").unwrap().as_deref(),
        Some("en")
    );
}

#[test]
fn device_diagnostics_rejects_legacy_schema_without_migrating() {
    let (dir, store) = make_store();
    let path = store.db_path();
    let conn = Connection::open(path).unwrap();
    conn.pragma_update(None, "user_version", 5).unwrap();
    drop(conn);
    let before = std::fs::read(path).unwrap();
    let error = SkillStore::open_device_diagnostics(path.to_owned()).unwrap_err();
    assert!(error.to_string().contains("nothing was migrated"));
    assert_eq!(std::fs::read(path).unwrap(), before);
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
}

#[test]
fn device_diagnostics_does_not_create_wal_sidecars() {
    let (dir, store) = make_store();
    let path = store.db_path();
    let conn = Connection::open(path).unwrap();
    conn.pragma_update(None, "journal_mode", "WAL").unwrap();
    drop(conn);
    let before = std::fs::read(path).unwrap();
    assert_eq!(&before[18..20], &[2, 2]);
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    let error = SkillStore::open_device_diagnostics(path.to_owned()).unwrap_err();
    assert!(error.to_string().contains("uses WAL"));
    assert_eq!(std::fs::read(path).unwrap(), before);
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
}
