use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use rusqlite::{backup::Backup, params, Connection, OptionalExtension};
use tauri::Manager;

const DB_FILE_NAME: &str = "skills_hub.db";
const LEGACY_APP_IDENTIFIERS: &[&str] = &[
    "com.qufei1993.skillshub",
    "com.tauri.dev.skillshub",
    "com.tauri.dev",
];

fn clear_auth_credentials(connection: &Connection) -> Result<()> {
    let has_settings: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='settings')",
        [],
        |row| row.get(0),
    )?;
    if !has_settings {
        return Ok(());
    }
    connection.pragma_update(None, "secure_delete", "ON")?;
    connection.execute(
        "UPDATE settings SET value = '' WHERE key = 'github_token'",
        [],
    )?;
    let webdav_config: Option<String> = connection
        .query_row(
            "SELECT value FROM settings WHERE key = 'webdav_config'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(raw) = webdav_config {
        let mut value = serde_json::from_str::<serde_json::Value>(&raw)
            .context("WebDAV 配置无法安全脱敏，已中止数据库快照")?;
        let object = value
            .as_object_mut()
            .context("WebDAV 配置格式无法安全脱敏，已中止数据库快照")?;
        if object.contains_key("password") {
            object.insert(
                "password".to_string(),
                serde_json::Value::String(String::new()),
            );
        }
        connection.execute(
            "UPDATE settings SET value = ?1 WHERE key = 'webdav_config'",
            [serde_json::to_string(&value)?],
        )?;
    }
    connection.execute_batch("VACUUM")?;
    Ok(())
}

// Schema versioning: bump when making changes and add a migration step.
pub(crate) const SCHEMA_VERSION: i32 = 6;

// Minimal schema for MVP: skills, skill_targets, settings, discovered_skills(optional).
const SCHEMA_V1: &str = r#"
CREATE TABLE IF NOT EXISTS skills (
  id TEXT PRIMARY KEY,
  name TEXT NOT NULL,
  source_type TEXT NOT NULL,
  source_ref TEXT NULL,
  source_revision TEXT NULL,
  central_path TEXT NOT NULL UNIQUE,
  content_hash TEXT NULL,
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL,
  last_sync_at INTEGER NULL,
  last_seen_at INTEGER NOT NULL,
  status TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS skill_targets (
  id TEXT PRIMARY KEY,
  skill_id TEXT NOT NULL,
  tool TEXT NOT NULL,
  scope TEXT NOT NULL DEFAULT 'global',
  project_path TEXT NULL,
  target_path TEXT NOT NULL,
  mode TEXT NOT NULL,
  status TEXT NOT NULL,
  last_error TEXT NULL,
  synced_at INTEGER NULL,
  FOREIGN KEY(skill_id) REFERENCES skills(id) ON DELETE CASCADE
);

CREATE UNIQUE INDEX IF NOT EXISTS idx_skill_targets_unique_scope
ON skill_targets(skill_id, tool, scope, COALESCE(project_path, ''));

CREATE TABLE IF NOT EXISTS settings (
  key TEXT PRIMARY KEY,
  value TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS discovered_skills (
  id TEXT PRIMARY KEY,
  tool TEXT NOT NULL,
  found_path TEXT NOT NULL,
  name_guess TEXT NULL,
  fingerprint TEXT NULL,
  found_at INTEGER NOT NULL,
  imported_skill_id TEXT NULL,
  FOREIGN KEY(imported_skill_id) REFERENCES skills(id) ON DELETE SET NULL
);

CREATE INDEX IF NOT EXISTS idx_skills_name ON skills(name);
CREATE INDEX IF NOT EXISTS idx_skills_updated_at ON skills(updated_at);

CREATE TABLE IF NOT EXISTS skill_tags (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  name TEXT NOT NULL UNIQUE COLLATE NOCASE,
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS skill_tag_links (
  skill_id TEXT NOT NULL,
  tag_id INTEGER NOT NULL,
  created_at INTEGER NOT NULL,
  PRIMARY KEY (skill_id, tag_id),
  FOREIGN KEY(skill_id) REFERENCES skills(id) ON DELETE CASCADE,
  FOREIGN KEY(tag_id) REFERENCES skill_tags(id) ON DELETE CASCADE
);

CREATE TABLE IF NOT EXISTS skill_origins (
  skill_id TEXT PRIMARY KEY,
  origin_kind TEXT NOT NULL,
  origin_role TEXT NOT NULL,
  provider TEXT NULL,
  remote_url TEXT NULL,
  owner TEXT NULL,
  repo TEXT NULL,
  branch TEXT NULL,
  subpath TEXT NULL,
  update_strategy TEXT NOT NULL,
  publish_strategy TEXT NOT NULL,
  manual_override INTEGER NOT NULL DEFAULT 0,
  reason TEXT NULL,
  updated_at INTEGER NOT NULL,
  FOREIGN KEY(skill_id) REFERENCES skills(id) ON DELETE CASCADE
);
"#;

#[derive(Clone, Debug)]
pub struct SkillStore {
    db_path: PathBuf,
    diagnostic_snapshot: Option<Arc<Mutex<Connection>>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SkillRecord {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
    pub source_type: String,
    pub source_ref: Option<String>,
    pub source_subpath: Option<String>,
    pub source_revision: Option<String>,
    pub central_path: String,
    pub content_hash: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
    pub last_sync_at: Option<i64>,
    pub last_seen_at: i64,
    pub status: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SkillTargetRecord {
    pub id: String,
    pub skill_id: String,
    pub tool: String,
    pub scope: String,
    pub project_path: Option<String>,
    pub target_path: String,
    pub mode: String,
    pub status: String,
    pub last_error: Option<String>,
    pub synced_at: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SkillOriginRecord {
    pub skill_id: String,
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
    pub manual_override: bool,
    pub reason: Option<String>,
    pub updated_at: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TagRecord {
    pub id: i64,
    pub name: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TagWithCountRecord {
    pub id: i64,
    pub name: String,
    pub skill_count: i64,
    pub updated_at: i64,
}

impl SkillStore {
    pub fn new(db_path: PathBuf) -> Self {
        Self {
            db_path,
            diagnostic_snapshot: None,
        }
    }

    pub(crate) fn open_device_diagnostics(db_path: PathBuf) -> Result<Option<Self>> {
        use rusqlite::{backup::StepResult, OpenFlags};
        let mut options = std::fs::OpenOptions::new();
        options.read(true);
        // On Windows, pin the file against writers and replacement until SQLite
        // has taken the snapshot. The normal store uses rollback journaling.
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            options.share_mode(1); // FILE_SHARE_READ
        }
        match std::fs::symlink_metadata(&db_path) {
            Ok(meta) => anyhow::ensure!(meta.is_file(), "Invalid diagnostic database path"),
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(_) => anyhow::bail!("The diagnostic database could not be inspected"),
        }
        let mut file = options
            .open(&db_path)
            .map_err(|_| anyhow::anyhow!("The diagnostic database is unavailable or in use"))?;
        #[cfg(unix)]
        let fingerprint = |meta: &std::fs::Metadata| {
            use std::os::unix::fs::MetadataExt;
            (
                meta.dev(),
                meta.ino(),
                meta.len(),
                meta.mtime(),
                meta.mtime_nsec(),
                meta.ctime(),
                meta.ctime_nsec(),
            )
        };
        #[cfg(unix)]
        let before = fingerprint(&file.metadata()?);

        let mut header = [0; 20];
        file.read_exact(&mut header).map_err(|_| {
            anyhow::anyhow!("The diagnostic database is not initialized or is unreadable")
        })?;
        anyhow::ensure!(
            &header[..16] == b"SQLite format 3\0",
            "Invalid diagnostic database format"
        );
        // Read-only SQLite connections can still create or modify WAL/SHM
        // sidecars on writable media. Do not treat an older main file as current.
        anyhow::ensure!(
            header[18..20] == [1, 1],
            "The diagnostic database uses WAL or an unsupported journal format"
        );
        let check_journals = || -> Result<()> {
            for suffix in ["-wal", "-shm", "-journal"] {
                let mut sidecar = db_path.as_os_str().to_owned();
                sidecar.push(suffix);
                match std::fs::symlink_metadata(sidecar) {
                    Err(error) if error.kind() == ErrorKind::NotFound => (),
                    Err(_) => anyhow::bail!("The diagnostic journal state could not be checked"),
                    Ok(_) => anyhow::bail!(
                        "The diagnostic database has active journal files; retry when idle"
                    ),
                }
            }
            Ok(())
        };
        check_journals()?;

        let read_flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW;
        #[cfg(windows)]
        let source = Connection::open_with_flags(&db_path, read_flags);
        // Unix does not offer Windows' deny-write sharing. Disable SQLite sidecar
        // writes even if another process changes journal mode while we read, and
        // discard this snapshot if the file or journal state changed.
        #[cfg(unix)]
        let source = {
            let canonical = db_path.canonicalize()?;
            let mut uri = tauri::Url::from_file_path(canonical)
                .map_err(|_| anyhow::anyhow!("Invalid diagnostic database location"))?;
            uri.query_pairs_mut().append_pair("immutable", "1");
            Connection::open_with_flags(uri.as_str(), read_flags | OpenFlags::SQLITE_OPEN_URI)
        };
        let source = source.map_err(|_| {
            anyhow::anyhow!("The diagnostic database could not be opened read-only")
        })?;
        source.busy_timeout(std::time::Duration::from_millis(250))?;
        source.execute_batch("BEGIN;")?;
        let version: i32 = source
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .map_err(|_| anyhow::anyhow!("The diagnostic database could not be read"))?;
        anyhow::ensure!(
            version == SCHEMA_VERSION,
            "The diagnostic database schema is unsupported; nothing was migrated"
        );
        let mut snapshot = Connection::open_in_memory()?;
        {
            let copied = Backup::new(&source, &mut snapshot)?.step(-1);
            anyhow::ensure!(
                matches!(copied, Ok(StepResult::Done)),
                "Could not capture a consistent diagnostic database snapshot"
            );
        }
        #[cfg(unix)]
        {
            let observed = std::fs::symlink_metadata(&db_path)?;
            anyhow::ensure!(
                observed.is_file()
                    && before == fingerprint(&observed)
                    && before == fingerprint(&file.metadata()?),
                "The diagnostic database changed during the read; retry when idle"
            );
            check_journals()?;
        }
        snapshot.execute_batch("PRAGMA query_only=ON; PRAGMA temp_store=MEMORY;")?;
        Ok(Some(Self {
            db_path,
            diagnostic_snapshot: Some(Arc::new(Mutex::new(snapshot))),
        }))
    }

    #[allow(dead_code)]
    pub fn db_path(&self) -> &Path {
        &self.db_path
    }

    // Separate from the portable database: journal writes must not change preview tokens or backups.
    fn profile_receipt_path(&self) -> Result<PathBuf> {
        let mut path = self.db_path.canonicalize()?.into_os_string();
        path.push(".profile-receipt.sqlite3");
        Ok(PathBuf::from(path))
    }

    pub(crate) fn read_profile_receipt(&self) -> Result<Option<String>> {
        use rusqlite::OpenFlags;
        let path = self.profile_receipt_path()?;
        match std::fs::symlink_metadata(&path) {
            Ok(meta) => anyhow::ensure!(meta.is_file(), "Invalid Profile receipt path"),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err.into()),
        }
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        let payload = conn
            .query_row(
                "SELECT payload FROM profile_receipt WHERE id=1",
                [],
                |row| row.get(0),
            )
            .context("Invalid Profile receipt database")?;
        Ok(Some(payload))
    }

    pub(crate) fn save_profile_receipt(&self, previous: Option<&str>, payload: &str) -> Result<()> {
        use rusqlite::OpenFlags;
        let path = self.profile_receipt_path()?;
        if previous.is_none() {
            let mut options = std::fs::OpenOptions::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            options.create_new(true).write(true).open(&path)?;
        }
        anyhow::ensure!(
            std::fs::symlink_metadata(&path)?.is_file(),
            "Invalid Profile receipt path"
        );
        let mut conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        let tx = conn.transaction()?;
        if let Some(previous) = previous {
            let changed = tx.execute(
                "UPDATE profile_receipt SET payload=?1 WHERE id=1 AND payload=?2",
                params![payload, previous],
            )?;
            anyhow::ensure!(
                changed == 1,
                "Profile receipt changed; review the latest execution"
            );
        } else {
            tx.execute_batch("CREATE TABLE profile_receipt(id INTEGER PRIMARY KEY CHECK(id=1), payload TEXT NOT NULL);")?;
            tx.execute("INSERT INTO profile_receipt VALUES(1, ?1)", [payload])?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn ensure_schema(&self) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute_batch("PRAGMA foreign_keys = ON;")?;

            let user_version: i32 = conn.query_row("PRAGMA user_version;", [], |row| row.get(0))?;
            if user_version == 0 {
                conn.execute_batch(SCHEMA_V1)?;
                // V2: add description column
                conn.execute_batch("ALTER TABLE skills ADD COLUMN description TEXT NULL;")?;
                // V3: add source_subpath column
                conn.execute_batch("ALTER TABLE skills ADD COLUMN source_subpath TEXT NULL;")?;
                migrate_skill_targets_to_v4(conn)?;
                conn.pragma_update(None, "user_version", SCHEMA_VERSION)?;
            } else if user_version < SCHEMA_VERSION {
                // Incremental migrations
                if user_version < 2 {
                    conn.execute_batch("ALTER TABLE skills ADD COLUMN description TEXT NULL;")?;
                }
                if user_version < 3 {
                    conn.execute_batch("ALTER TABLE skills ADD COLUMN source_subpath TEXT NULL;")?;
                }
                if user_version < 4 {
                    migrate_skill_targets_to_v4(conn)?;
                }
                if user_version < 5 {
                    migrate_tags_to_v5(conn)?;
                }
                if user_version < 6 {
                    migrate_skill_origins_to_v6(conn)?;
                }
                conn.pragma_update(None, "user_version", SCHEMA_VERSION)?;
            } else if user_version > SCHEMA_VERSION {
                anyhow::bail!(
                    "database schema version {} is newer than app supports {}",
                    user_version,
                    SCHEMA_VERSION
                );
            }

            // Some pre-release builds wrote user_version=6 before the origin table existed.
            // Keep this repair idempotent so existing user databases can self-heal on startup.
            migrate_skill_origins_to_v6(conn)?;

            Ok(())
        })
    }

    pub fn get_setting(&self, key: &str) -> Result<Option<String>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare("SELECT value FROM settings WHERE key = ?1")?;
            let mut rows = stmt.query(params![key])?;
            Ok(rows
                .next()?
                .map(|row| row.get::<_, String>(0))
                .transpose()?)
        })
    }

    pub fn set_setting(&self, key: &str, value: &str) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO settings (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                params![key, value],
            )?;
            Ok(())
        })
    }

    pub fn delete_setting(&self, key: &str) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute("DELETE FROM settings WHERE key = ?1", params![key])?;
            Ok(())
        })
    }

    /// Replace the legacy authentication settings with sanitized values,
    /// securely delete their previous SQLite pages where supported, then
    /// compact/checkpoint the database. Call only after credentials have been
    /// written to and verified in the external credential store.
    pub fn scrub_legacy_auth_settings(&self, sanitized_webdav: Option<&str>) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute_batch("PRAGMA secure_delete = ON; BEGIN IMMEDIATE;")?;
            let result = (|| -> Result<()> {
                conn.execute(
                    "UPDATE settings SET value = '' WHERE key = 'github_token'",
                    [],
                )?;
                if let Some(webdav) = sanitized_webdav {
                    conn.execute(
                        "UPDATE settings SET value = ?1 WHERE key = 'webdav_config'",
                        [webdav],
                    )?;
                }
                conn.execute_batch("COMMIT;")?;
                conn.execute_batch("VACUUM;")?;
                let (busy,): (i64,) =
                    conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
                        Ok((row.get(0)?,))
                    })?;
                if busy != 0 {
                    anyhow::bail!("数据库仍被其他进程占用，凭据已从活动设置移除但旧页面压缩未完成");
                }
                Ok(())
            })();
            if result.is_err() {
                let _ = conn.execute_batch("ROLLBACK;");
            }
            result
        })
    }

    /// Replace only the historical WebDAV setting after its password has been
    /// stored and verified in BWVault. This avoids clearing an unmigrated
    /// GitHub token when the user updates the WebDAV profile independently.
    pub fn scrub_legacy_webdav_config(&self, sanitized_webdav: &str) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute_batch("PRAGMA secure_delete = ON; BEGIN IMMEDIATE;")?;
            let result = (|| -> Result<()> {
                conn.execute(
                    "UPDATE settings SET value = ?1 WHERE key = 'webdav_config'",
                    [sanitized_webdav],
                )?;
                conn.execute_batch("COMMIT; VACUUM;")?;
                let busy: i64 =
                    conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| row.get(0))?;
                if busy != 0 {
                    anyhow::bail!("数据库仍被其他进程占用，WebDAV 旧凭据页面压缩未完成");
                }
                Ok(())
            })();
            if result.is_err() {
                let _ = conn.execute_batch("ROLLBACK;");
            }
            result
        })
    }

    /// Produce a consistent SQLite image containing every table, index,
    /// sequence, setting, and metadata row currently stored by SkillDo.
    pub fn export_database_snapshot(&self) -> Result<Vec<u8>> {
        let snapshot_path = self
            .db_path
            .with_extension(format!("snapshot-{}.db", uuid::Uuid::new_v4()));
        let result = (|| -> Result<Vec<u8>> {
            let source = Connection::open(&self.db_path)
                .with_context(|| format!("failed to open db at {:?}", self.db_path))?;
            let mut destination = Connection::open(&snapshot_path)
                .with_context(|| format!("failed to create snapshot at {snapshot_path:?}"))?;
            Backup::new(&source, &mut destination)?.run_to_completion(
                64,
                std::time::Duration::from_millis(10),
                None,
            )?;
            drop(destination);
            std::fs::read(&snapshot_path)
                .with_context(|| format!("failed to read snapshot at {snapshot_path:?}"))
        })();
        let _ = std::fs::remove_file(&snapshot_path);
        result
    }

    fn sanitized_snapshot(&self) -> Result<Connection> {
        let source = Connection::open(&self.db_path)
            .with_context(|| format!("failed to open db at {:?}", self.db_path))?;
        let mut snapshot = Connection::open_in_memory().context("创建备份快照失败")?;
        Backup::new(&source, &mut snapshot)?.run_to_completion(
            64,
            std::time::Duration::from_millis(10),
            None,
        )?;

        clear_auth_credentials(&snapshot)?;
        Ok(snapshot)
    }

    /// Profile approvals bind logical state, not SQLite page layout. Opening the
    /// desktop populates inferred origins, which are not part of a Profile.
    pub(crate) fn profile_database_digest(&self) -> Result<[u8; 32]> {
        use rusqlite::types::ValueRef;
        use sha2::{Digest, Sha256};

        let snapshot = self.sanitized_snapshot()?;
        let mut digest = Sha256::new();
        for query in [
            "PRAGMA user_version",
            "SELECT type, name, tbl_name, sql FROM sqlite_master ORDER BY type, name",
            "SELECT * FROM sqlite_sequence ORDER BY name",
            "SELECT * FROM settings ORDER BY key",
            "SELECT * FROM skills ORDER BY id",
            "SELECT * FROM skill_targets ORDER BY id",
            "SELECT * FROM discovered_skills ORDER BY id",
            "SELECT * FROM skill_tags ORDER BY id",
            "SELECT * FROM skill_tag_links ORDER BY skill_id, tag_id",
            "SELECT * FROM skill_origins WHERE manual_override != 0 ORDER BY skill_id",
        ] {
            digest.update([0xff]);
            digest.update(query.as_bytes());
            let mut statement = snapshot.prepare(query)?;
            let columns = statement.column_count();
            let mut rows = statement.query([])?;
            while let Some(row) = rows.next()? {
                digest.update([0xfe]);
                for index in 0..columns {
                    let value = row.get_ref(index)?;
                    match value {
                        ValueRef::Null => digest.update([0]),
                        ValueRef::Integer(n) => {
                            digest.update([1]);
                            digest.update(n.to_le_bytes());
                        }
                        ValueRef::Real(n) => {
                            digest.update([2]);
                            digest.update(n.to_le_bytes());
                        }
                        ValueRef::Text(bytes) | ValueRef::Blob(bytes) => {
                            digest.update([if matches!(value, ValueRef::Text(_)) {
                                3
                            } else {
                                4
                            }]);
                            digest.update((bytes.len() as u64).to_le_bytes());
                            digest.update(bytes);
                        }
                    }
                }
            }
        }
        Ok(digest.finalize().into())
    }

    /// Produce an in-memory SQLite image suitable for portable backups by
    /// clearing device-local authentication credentials from the snapshot.
    pub fn export_backup_database_snapshot(&self) -> Result<Vec<u8>> {
        let snapshot = self.sanitized_snapshot()?;
        let serialized = snapshot.serialize(rusqlite::DatabaseName::Main)?;
        Ok(serialized.to_vec())
    }

    /// Replace all database contents from a validated SQLite image. The live
    /// database file remains in place, so desktop and CLI paths stay stable.
    pub fn import_database_snapshot(&self, bytes: &[u8]) -> Result<()> {
        self.import_database_snapshot_impl(bytes, false)
    }

    /// Import a portable backup after removing credentials from the staged
    /// copy. This also protects restores of older backups that contain them.
    pub fn import_backup_database_snapshot(&self, bytes: &[u8]) -> Result<()> {
        self.import_database_snapshot_impl(bytes, true)
    }

    fn import_database_snapshot_impl(&self, bytes: &[u8], redact_credentials: bool) -> Result<()> {
        let snapshot_path = self
            .db_path
            .with_extension(format!("restore-{}.db", uuid::Uuid::new_v4()));
        let backup_path = self
            .db_path
            .with_extension(format!("pre-restore-{}.db", uuid::Uuid::new_v4()));
        let result = (|| -> Result<()> {
            std::fs::write(&snapshot_path, bytes)
                .with_context(|| format!("failed to stage snapshot at {snapshot_path:?}"))?;
            let source = Connection::open(&snapshot_path).context("打开快照数据库失败")?;
            let integrity: String = source
                .query_row("PRAGMA integrity_check;", [], |row| row.get(0))
                .context("检查快照完整性失败")?;
            if integrity != "ok" {
                anyhow::bail!("快照数据库完整性检查失败: {integrity}");
            }
            let version: i32 = source.query_row("PRAGMA user_version;", [], |row| row.get(0))?;
            if version > SCHEMA_VERSION {
                anyhow::bail!("快照数据库版本 {version} 高于当前支持版本 {SCHEMA_VERSION}");
            }
            drop(source);

            if redact_credentials {
                let staged = Connection::open(&snapshot_path).context("打开待恢复快照失败")?;
                clear_auth_credentials(&staged)?;
            }

            // Run all compatible migrations against the temporary copy first.
            // Never let a structurally invalid but SQLite-readable file replace
            // the live database before the application schema is verified.
            let staged_store = SkillStore::new(snapshot_path.clone());
            staged_store.ensure_schema().context("迁移备份快照失败")?;
            Self::validate_required_schema(&snapshot_path)?;

            // Keep a consistent, restorable image of the current database before
            // the SQLite backup API atomically replaces its contents.
            let current_snapshot = self.export_database_snapshot()?;
            std::fs::write(&backup_path, current_snapshot)
                .with_context(|| format!("保存恢复前数据库备份失败: {backup_path:?}"))?;

            let source = Connection::open(&snapshot_path).context("打开已验证快照失败")?;
            let mut destination = Connection::open(&self.db_path)
                .with_context(|| format!("failed to open db at {:?}", self.db_path))?;
            if let Err(error) = Backup::new(&source, &mut destination).and_then(|backup| {
                backup.run_to_completion(64, std::time::Duration::from_millis(10), None)
            }) {
                // A failed restore must not strand the live DB in a partial or
                // unusable state. The preserved snapshot is validated through
                // the same path before being copied back.
                let recovery = (|| -> Result<()> {
                    let recovery_source = Connection::open(&backup_path)?;
                    Backup::new(&recovery_source, &mut destination)?.run_to_completion(
                        64,
                        std::time::Duration::from_millis(10),
                        None,
                    )?;
                    Ok(())
                })();
                return Err(error).context(format!(
                    "替换数据库失败；恢复旧数据库结果: {}",
                    recovery
                        .err()
                        .map(|error| error.to_string())
                        .unwrap_or_else(|| "成功".to_string())
                ));
            }
            drop(destination);
            Ok(())
        })();
        let _ = std::fs::remove_file(&snapshot_path);
        result
    }

    /// Confirm the staged database contains every table and column required by
    /// the current application after supported migrations have run.
    fn validate_required_schema(path: &Path) -> Result<()> {
        let conn =
            Connection::open(path).with_context(|| format!("打开数据库结构失败: {path:?}"))?;
        let version: i32 = conn.query_row("PRAGMA user_version;", [], |row| row.get(0))?;
        if version != SCHEMA_VERSION {
            anyhow::bail!("数据库迁移后版本为 {version}，预期为 {SCHEMA_VERSION}");
        }

        let required: &[(&str, &[&str])] = &[
            (
                "skills",
                &[
                    "id",
                    "name",
                    "description",
                    "source_type",
                    "source_ref",
                    "source_revision",
                    "source_subpath",
                    "central_path",
                    "content_hash",
                    "created_at",
                    "updated_at",
                    "last_sync_at",
                    "last_seen_at",
                    "status",
                ],
            ),
            (
                "skill_targets",
                &[
                    "id",
                    "skill_id",
                    "tool",
                    "scope",
                    "project_path",
                    "target_path",
                    "mode",
                    "status",
                    "last_error",
                    "synced_at",
                ],
            ),
            ("settings", &["key", "value"]),
            (
                "discovered_skills",
                &[
                    "id",
                    "tool",
                    "found_path",
                    "name_guess",
                    "fingerprint",
                    "found_at",
                    "imported_skill_id",
                ],
            ),
            ("skill_tags", &["id", "name", "created_at", "updated_at"]),
            ("skill_tag_links", &["skill_id", "tag_id", "created_at"]),
            (
                "skill_origins",
                &[
                    "skill_id",
                    "origin_kind",
                    "origin_role",
                    "provider",
                    "remote_url",
                    "owner",
                    "repo",
                    "branch",
                    "subpath",
                    "update_strategy",
                    "publish_strategy",
                    "manual_override",
                    "reason",
                    "updated_at",
                ],
            ),
        ];
        for (table, columns) in required {
            let mut statement = conn.prepare(&format!("PRAGMA table_info(\"{table}\")"))?;
            let found = statement
                .query_map([], |row| row.get::<_, String>(1))?
                .collect::<rusqlite::Result<std::collections::HashSet<_>>>()?;
            if columns.iter().any(|column| !found.contains(*column)) {
                anyhow::bail!("数据库缺少 {table} 表或必需字段");
            }
        }
        let mut foreign_keys = conn.prepare("PRAGMA foreign_key_check")?;
        if foreign_keys.query([])?.next()?.is_some() {
            anyhow::bail!("数据库存在无效的外键引用");
        }
        Ok(())
    }

    #[allow(dead_code)]
    pub fn set_onboarding_completed(&self, completed: bool) -> Result<()> {
        self.set_setting(
            "onboarding_completed",
            if completed { "true" } else { "false" },
        )
    }

    pub fn upsert_skill(&self, record: &SkillRecord) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO skills (
          id, name, description, source_type, source_ref, source_subpath, source_revision, central_path, content_hash,
          created_at, updated_at, last_sync_at, last_seen_at, status
        ) VALUES (
          ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9,
          ?10, ?11, ?12, ?13, ?14
        )
        ON CONFLICT(id) DO UPDATE SET
          name = excluded.name,
          description = excluded.description,
          source_type = excluded.source_type,
          source_ref = excluded.source_ref,
          source_subpath = excluded.source_subpath,
          source_revision = excluded.source_revision,
          central_path = excluded.central_path,
          content_hash = excluded.content_hash,
          created_at = excluded.created_at,
          updated_at = excluded.updated_at,
          last_sync_at = excluded.last_sync_at,
          last_seen_at = excluded.last_seen_at,
          status = excluded.status",
                params![
                    record.id,
                    record.name,
                    record.description,
                    record.source_type,
                    record.source_ref,
                    record.source_subpath,
                    record.source_revision,
                    record.central_path,
                    record.content_hash,
                    record.created_at,
                    record.updated_at,
                    record.last_sync_at,
                    record.last_seen_at,
                    record.status
                ],
            )?;
            Ok(())
        })
    }

    pub fn upsert_skill_target(&self, record: &SkillTargetRecord) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO skill_targets (
          id, skill_id, tool, scope, project_path, target_path, mode, status, last_error, synced_at
        ) VALUES (
          ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10
        )
        ON CONFLICT DO UPDATE SET
          target_path = excluded.target_path,
          mode = excluded.mode,
          status = excluded.status,
          last_error = excluded.last_error,
          synced_at = excluded.synced_at",
                params![
                    record.id,
                    record.skill_id,
                    record.tool,
                    record.scope,
                    record.project_path,
                    record.target_path,
                    record.mode,
                    record.status,
                    record.last_error,
                    record.synced_at
                ],
            )?;
            Ok(())
        })
    }

    pub fn upsert_skill_origin(&self, record: &SkillOriginRecord) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO skill_origins (
                  skill_id, origin_kind, origin_role, provider, remote_url, owner, repo, branch,
                  subpath, update_strategy, publish_strategy, manual_override, reason, updated_at
                ) VALUES (
                  ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14
                )
                ON CONFLICT(skill_id) DO UPDATE SET
                  origin_kind = excluded.origin_kind,
                  origin_role = excluded.origin_role,
                  provider = excluded.provider,
                  remote_url = excluded.remote_url,
                  owner = excluded.owner,
                  repo = excluded.repo,
                  branch = excluded.branch,
                  subpath = excluded.subpath,
                  update_strategy = excluded.update_strategy,
                  publish_strategy = excluded.publish_strategy,
                  manual_override = excluded.manual_override,
                  reason = excluded.reason,
                  updated_at = excluded.updated_at",
                params![
                    record.skill_id,
                    record.origin_kind,
                    record.origin_role,
                    record.provider,
                    record.remote_url,
                    record.owner,
                    record.repo,
                    record.branch,
                    record.subpath,
                    record.update_strategy,
                    record.publish_strategy,
                    if record.manual_override { 1 } else { 0 },
                    record.reason,
                    record.updated_at
                ],
            )?;
            Ok(())
        })
    }

    pub fn get_skill_origin(&self, skill_id: &str) -> Result<Option<SkillOriginRecord>> {
        self.with_conn(|conn| read_skill_origin(conn, skill_id))
    }

    /// Atomically migrate an explicitly verified Git origin while preserving
    /// the Skill row and all associated metadata. The caller must provide the
    /// exact preflight snapshot so concurrent changes abort instead of being
    /// overwritten.
    pub fn migrate_skill_origin_to_git_tracked(
        &self,
        expected_skill: &SkillRecord,
        expected_origin: &SkillOriginRecord,
        migrated_origin: &SkillOriginRecord,
    ) -> Result<()> {
        if expected_skill.id != expected_origin.skill_id
            || expected_origin.skill_id != migrated_origin.skill_id
        {
            anyhow::bail!("迁移记录的 Skill ID 不一致");
        }
        if migrated_origin.origin_kind != "git"
            || migrated_origin.provider.as_deref() != Some("git")
            || migrated_origin.update_strategy != "git_pull"
            || migrated_origin.manual_override
        {
            anyhow::bail!("目标来源必须是无手动覆盖的 Git 拉取来源");
        }

        let mut conn = Connection::open(&self.db_path)
            .with_context(|| format!("failed to open db at {:?}", self.db_path))?;
        conn.execute_batch("PRAGMA foreign_keys = ON;")?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;

        let current_skill: Option<(String, Option<String>, Option<String>)> = tx
            .query_row(
                "SELECT source_type, source_ref, source_subpath FROM skills WHERE id = ?1",
                params![expected_skill.id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        let Some((source_type, source_ref, source_subpath)) = current_skill else {
            anyhow::bail!("迁移目标 Skill 已不存在");
        };
        if source_type != expected_skill.source_type
            || source_ref != expected_skill.source_ref
            || source_subpath != expected_skill.source_subpath
        {
            anyhow::bail!("Skill 来源在迁移期间已变化，请重新预览");
        }

        let current_origin = read_skill_origin(&tx, &expected_skill.id)?;
        if current_origin.as_ref() != Some(expected_origin) {
            anyhow::bail!("来源元数据在迁移期间已变化，请重新预览");
        }

        let changed = tx.execute(
            "UPDATE skill_origins
             SET origin_kind = ?2, provider = ?3, remote_url = ?4, owner = ?5, repo = ?6,
                 branch = ?7, subpath = ?8, update_strategy = ?9, manual_override = ?10,
                 reason = ?11, updated_at = ?12
             WHERE skill_id = ?1",
            params![
                migrated_origin.skill_id,
                migrated_origin.origin_kind,
                migrated_origin.provider,
                migrated_origin.remote_url,
                migrated_origin.owner,
                migrated_origin.repo,
                migrated_origin.branch,
                migrated_origin.subpath,
                migrated_origin.update_strategy,
                if migrated_origin.manual_override {
                    1
                } else {
                    0
                },
                migrated_origin.reason,
                migrated_origin.updated_at,
            ],
        )?;
        if changed != 1 {
            anyhow::bail!("来源元数据未能唯一更新");
        }
        tx.commit()?;
        Ok(())
    }

    pub fn list_skills(&self) -> Result<Vec<SkillRecord>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
        "SELECT id, name, description, source_type, source_ref, source_subpath, source_revision, central_path, content_hash,
                created_at, updated_at, last_sync_at, last_seen_at, status
         FROM skills
         ORDER BY updated_at DESC",
      )?;
            let rows = stmt.query_map([], |row| {
                Ok(SkillRecord {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    description: row.get(2)?,
                    source_type: row.get(3)?,
                    source_ref: row.get(4)?,
                    source_subpath: row.get(5)?,
                    source_revision: row.get(6)?,
                    central_path: row.get(7)?,
                    content_hash: row.get(8)?,
                    created_at: row.get(9)?,
                    updated_at: row.get(10)?,
                    last_sync_at: row.get(11)?,
                    last_seen_at: row.get(12)?,
                    status: row.get(13)?,
                })
            })?;

            let mut items = Vec::new();
            for row in rows {
                items.push(row?);
            }
            Ok(items)
        })
    }

    pub fn get_skill_by_id(&self, skill_id: &str) -> Result<Option<SkillRecord>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
        "SELECT id, name, description, source_type, source_ref, source_subpath, source_revision, central_path, content_hash,
                created_at, updated_at, last_sync_at, last_seen_at, status
         FROM skills
         WHERE id = ?1
         LIMIT 1",
      )?;
            let mut rows = stmt.query(params![skill_id])?;
            if let Some(row) = rows.next()? {
                Ok(Some(SkillRecord {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    description: row.get(2)?,
                    source_type: row.get(3)?,
                    source_ref: row.get(4)?,
                    source_subpath: row.get(5)?,
                    source_revision: row.get(6)?,
                    central_path: row.get(7)?,
                    content_hash: row.get(8)?,
                    created_at: row.get(9)?,
                    updated_at: row.get(10)?,
                    last_sync_at: row.get(11)?,
                    last_seen_at: row.get(12)?,
                    status: row.get(13)?,
                }))
            } else {
                Ok(None)
            }
        })
    }

    pub fn update_skill_description(
        &self,
        skill_id: &str,
        description: Option<&str>,
    ) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE skills SET description = ?1 WHERE id = ?2",
                params![description, skill_id],
            )?;
            Ok(())
        })
    }

    /// Mark a skill as sourced from a Git repository (used after repo-ification
    /// so subsequent updates route through `publish_managed_skill_to_remote`).
    pub fn update_skill_source(
        &self,
        skill_id: &str,
        source_type: &str,
        source_ref: &str,
    ) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE skills SET source_type = ?1, source_ref = ?2, source_subpath = NULL, source_revision = NULL, updated_at = ?3 WHERE id = ?4",
                params![source_type, source_ref, now_ms(), skill_id],
            )?;
            Ok(())
        })
    }

    /// Persist the Git baseline created by repo-ification. Without this, the
    /// first published skill appears unpinned until a later pull/update.
    pub fn update_skill_git_baseline(
        &self,
        skill_id: &str,
        source_type: &str,
        source_ref: &str,
        source_revision: Option<&str>,
        content_hash: Option<&str>,
    ) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE skills SET source_type = ?1, source_ref = ?2, source_revision = ?3, content_hash = ?4, updated_at = ?5 WHERE id = ?6",
                params![source_type, source_ref, source_revision, content_hash, now_ms(), skill_id],
            )?;
            Ok(())
        })
    }

    pub fn mark_skill_synced(&self, skill_id: &str) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE skills SET last_sync_at = ?1, updated_at = ?1 WHERE id = ?2",
                params![now_ms(), skill_id],
            )?;
            Ok(())
        })
    }

    pub fn delete_skill(&self, skill_id: &str) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute("DELETE FROM skills WHERE id = ?1", params![skill_id])?;
            Ok(())
        })
    }

    pub fn create_tag(&self, name: &str) -> Result<TagRecord> {
        let normalized = normalize_tag_name(name)?;
        self.with_conn(|conn| {
            let now = now_ms();
            conn.execute(
                "INSERT INTO skill_tags (name, created_at, updated_at) VALUES (?1, ?2, ?2)",
                params![normalized, now],
            )
            .with_context(|| format!("tag already exists: {}", normalized))?;
            let id = conn.last_insert_rowid();
            Ok(TagRecord {
                id,
                name: normalized,
            })
        })
    }

    pub fn rename_tag(&self, tag_id: i64, name: &str) -> Result<TagRecord> {
        let normalized = normalize_tag_name(name)?;
        self.with_conn(|conn| {
            let changed = conn
                .execute(
                    "UPDATE skill_tags SET name = ?1, updated_at = ?2 WHERE id = ?3",
                    params![normalized, now_ms(), tag_id],
                )
                .with_context(|| format!("tag already exists: {}", normalized))?;
            if changed == 0 {
                anyhow::bail!("tag not found: {}", tag_id);
            }
            Ok(TagRecord {
                id: tag_id,
                name: normalized,
            })
        })
    }

    pub fn delete_tag(&self, tag_id: i64) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute("DELETE FROM skill_tags WHERE id = ?1", params![tag_id])?;
            Ok(())
        })
    }

    pub fn list_tags_with_counts(&self) -> Result<Vec<TagWithCountRecord>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT t.id, t.name, COUNT(l.skill_id) AS skill_count,
                        COALESCE(MAX(l.created_at), t.updated_at) AS last_used_at
                 FROM skill_tags t
                 LEFT JOIN skill_tag_links l ON l.tag_id = t.id
                 GROUP BY t.id, t.name, t.updated_at
                 ORDER BY LOWER(t.name) ASC",
            )?;
            let rows = stmt.query_map([], |row| {
                Ok(TagWithCountRecord {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    skill_count: row.get(2)?,
                    updated_at: row.get(3)?,
                })
            })?;

            let mut items = Vec::new();
            for row in rows {
                items.push(row?);
            }
            Ok(items)
        })
    }

    pub fn get_skill_tags(&self, skill_id: &str) -> Result<Vec<TagRecord>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT t.id, t.name
                 FROM skill_tags t
                 INNER JOIN skill_tag_links l ON l.tag_id = t.id
                 WHERE l.skill_id = ?1
                 ORDER BY LOWER(t.name) ASC",
            )?;
            let rows = stmt.query_map(params![skill_id], |row| {
                Ok(TagRecord {
                    id: row.get(0)?,
                    name: row.get(1)?,
                })
            })?;

            let mut items = Vec::new();
            for row in rows {
                items.push(row?);
            }
            Ok(items)
        })
    }

    pub fn set_skill_tags(&self, skill_id: &str, tag_ids: &[i64]) -> Result<()> {
        self.with_conn(|conn| {
            let now = now_ms();
            conn.execute_batch("BEGIN;")?;
            let result = (|| -> Result<()> {
                conn.execute(
                    "DELETE FROM skill_tag_links WHERE skill_id = ?1",
                    params![skill_id],
                )?;
                for tag_id in tag_ids {
                    conn.execute(
                        "INSERT OR IGNORE INTO skill_tag_links (skill_id, tag_id, created_at)
                         VALUES (?1, ?2, ?3)",
                        params![skill_id, tag_id, now],
                    )?;
                }
                Ok(())
            })();

            match result {
                Ok(()) => {
                    conn.execute_batch("COMMIT;")?;
                    Ok(())
                }
                Err(err) => {
                    let _ = conn.execute_batch("ROLLBACK;");
                    Err(err)
                }
            }
        })
    }

    pub fn list_untagged_skill_ids(&self) -> Result<Vec<String>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT s.id
                 FROM skills s
                 WHERE NOT EXISTS (
                   SELECT 1 FROM skill_tag_links l WHERE l.skill_id = s.id
                 )
                 ORDER BY s.updated_at DESC",
            )?;
            let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
            let mut items = Vec::new();
            for row in rows {
                items.push(row?);
            }
            Ok(items)
        })
    }

    pub fn list_skill_targets(&self, skill_id: &str) -> Result<Vec<SkillTargetRecord>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, skill_id, tool, scope, project_path, target_path, mode, status, last_error, synced_at
         FROM skill_targets
         WHERE skill_id = ?1
         ORDER BY tool ASC, scope ASC, project_path ASC",
            )?;
            let rows = stmt.query_map(params![skill_id], |row| {
                Ok(SkillTargetRecord {
                    id: row.get(0)?,
                    skill_id: row.get(1)?,
                    tool: row.get(2)?,
                    scope: row.get(3)?,
                    project_path: row.get(4)?,
                    target_path: row.get(5)?,
                    mode: row.get(6)?,
                    status: row.get(7)?,
                    last_error: row.get(8)?,
                    synced_at: row.get(9)?,
                })
            })?;

            let mut items = Vec::new();
            for row in rows {
                items.push(row?);
            }
            Ok(items)
        })
    }

    pub fn list_all_skill_target_paths(&self) -> Result<Vec<(String, String)>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT tool, target_path
         FROM skill_targets",
            )?;
            let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;

            let mut items = Vec::new();
            for row in rows {
                items.push(row?);
            }
            Ok(items)
        })
    }

    pub fn get_skill_target(
        &self,
        skill_id: &str,
        tool: &str,
        scope: &str,
        project_path: Option<&str>,
    ) -> Result<Option<SkillTargetRecord>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, skill_id, tool, scope, project_path, target_path, mode, status, last_error, synced_at
         FROM skill_targets
         WHERE skill_id = ?1
           AND tool = ?2
           AND scope = ?3
           AND ((?4 IS NULL AND project_path IS NULL) OR project_path = ?4)",
            )?;
            let mut rows = stmt.query(params![skill_id, tool, scope, project_path])?;
            if let Some(row) = rows.next()? {
                Ok(Some(SkillTargetRecord {
                    id: row.get(0)?,
                    skill_id: row.get(1)?,
                    tool: row.get(2)?,
                    scope: row.get(3)?,
                    project_path: row.get(4)?,
                    target_path: row.get(5)?,
                    mode: row.get(6)?,
                    status: row.get(7)?,
                    last_error: row.get(8)?,
                    synced_at: row.get(9)?,
                }))
            } else {
                Ok(None)
            }
        })
    }

    pub fn find_skill_target(
        &self,
        skill_id: &str,
        tool: &str,
        scope: &str,
        project_path: Option<&str>,
    ) -> Result<Option<SkillTargetRecord>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, skill_id, tool, scope, project_path, target_path, mode, status,
                        last_error, synced_at
                 FROM skill_targets
                 WHERE skill_id = ?1
                   AND tool = ?2
                   AND scope = ?3
                   AND ((?4 IS NULL AND project_path IS NULL) OR project_path = ?4)
                 LIMIT 1",
            )?;
            let mut rows = stmt.query_map(params![skill_id, tool, scope, project_path], |row| {
                Ok(SkillTargetRecord {
                    id: row.get(0)?,
                    skill_id: row.get(1)?,
                    tool: row.get(2)?,
                    scope: row.get(3)?,
                    project_path: row.get(4)?,
                    target_path: row.get(5)?,
                    mode: row.get(6)?,
                    status: row.get(7)?,
                    last_error: row.get(8)?,
                    synced_at: row.get(9)?,
                })
            })?;
            if let Some(row) = rows.next() {
                Ok(Some(row?))
            } else {
                Ok(None)
            }
        })
    }

    pub fn delete_skill_target(
        &self,
        skill_id: &str,
        tool: &str,
        scope: &str,
        project_path: Option<&str>,
    ) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "DELETE FROM skill_targets
                 WHERE skill_id = ?1
                   AND tool = ?2
                   AND scope = ?3
                   AND ((?4 IS NULL AND project_path IS NULL) OR project_path = ?4)",
                params![skill_id, tool, scope, project_path],
            )?;
            Ok(())
        })
    }

    fn with_conn<T>(&self, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        if let Some(snapshot) = &self.diagnostic_snapshot {
            let conn = snapshot
                .lock()
                .map_err(|_| anyhow::anyhow!("Diagnostic snapshot is unavailable"))?;
            return f(&conn);
        }
        let conn = Connection::open(&self.db_path)
            .with_context(|| format!("failed to open db at {:?}", self.db_path))?;
        // Enforce foreign key constraints on every connection (rusqlite PRAGMA is per-connection).
        conn.execute_batch("PRAGMA foreign_keys = ON;")?;
        f(&conn)
    }
}

fn read_skill_origin(conn: &Connection, skill_id: &str) -> Result<Option<SkillOriginRecord>> {
    Ok(conn
        .query_row(
            "SELECT skill_id, origin_kind, origin_role, provider, remote_url, owner, repo,
                    branch, subpath, update_strategy, publish_strategy, manual_override,
                    reason, updated_at
             FROM skill_origins WHERE skill_id = ?1 LIMIT 1",
            params![skill_id],
            |row| {
                Ok(SkillOriginRecord {
                    skill_id: row.get(0)?,
                    origin_kind: row.get(1)?,
                    origin_role: row.get(2)?,
                    provider: row.get(3)?,
                    remote_url: row.get(4)?,
                    owner: row.get(5)?,
                    repo: row.get(6)?,
                    branch: row.get(7)?,
                    subpath: row.get(8)?,
                    update_strategy: row.get(9)?,
                    publish_strategy: row.get(10)?,
                    manual_override: row.get::<_, i64>(11)? != 0,
                    reason: row.get(12)?,
                    updated_at: row.get(13)?,
                })
            },
        )
        .optional()?)
}

fn migrate_skill_targets_to_v4(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "BEGIN;
         DROP INDEX IF EXISTS idx_skill_targets_unique_scope;
         CREATE TABLE skill_targets_new (
           id TEXT PRIMARY KEY,
           skill_id TEXT NOT NULL,
           tool TEXT NOT NULL,
           scope TEXT NOT NULL DEFAULT 'global',
           project_path TEXT NULL,
           target_path TEXT NOT NULL,
           mode TEXT NOT NULL,
           status TEXT NOT NULL,
           last_error TEXT NULL,
           synced_at INTEGER NULL,
           FOREIGN KEY(skill_id) REFERENCES skills(id) ON DELETE CASCADE
         );
         INSERT INTO skill_targets_new (
           id, skill_id, tool, scope, project_path, target_path, mode, status, last_error, synced_at
         )
         SELECT id, skill_id, tool, 'global', NULL, target_path, mode, status, last_error, synced_at
         FROM skill_targets;
         DROP TABLE skill_targets;
         ALTER TABLE skill_targets_new RENAME TO skill_targets;
         CREATE UNIQUE INDEX idx_skill_targets_unique_scope
         ON skill_targets(skill_id, tool, scope, COALESCE(project_path, ''));
         COMMIT;",
    )?;
    Ok(())
}

fn migrate_tags_to_v5(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS skill_tags (
           id INTEGER PRIMARY KEY AUTOINCREMENT,
           name TEXT NOT NULL UNIQUE COLLATE NOCASE,
           created_at INTEGER NOT NULL,
           updated_at INTEGER NOT NULL
         );

         CREATE TABLE IF NOT EXISTS skill_tag_links (
           skill_id TEXT NOT NULL,
           tag_id INTEGER NOT NULL,
           created_at INTEGER NOT NULL,
           PRIMARY KEY (skill_id, tag_id),
           FOREIGN KEY(skill_id) REFERENCES skills(id) ON DELETE CASCADE,
           FOREIGN KEY(tag_id) REFERENCES skill_tags(id) ON DELETE CASCADE
         );",
    )?;
    Ok(())
}

fn migrate_skill_origins_to_v6(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS skill_origins (
           skill_id TEXT PRIMARY KEY,
           origin_kind TEXT NOT NULL,
           origin_role TEXT NOT NULL,
           provider TEXT NULL,
           remote_url TEXT NULL,
           owner TEXT NULL,
           repo TEXT NULL,
           branch TEXT NULL,
           subpath TEXT NULL,
           update_strategy TEXT NOT NULL,
           publish_strategy TEXT NOT NULL,
           manual_override INTEGER NOT NULL DEFAULT 0,
           reason TEXT NULL,
           updated_at INTEGER NOT NULL,
           FOREIGN KEY(skill_id) REFERENCES skills(id) ON DELETE CASCADE
         );",
    )?;
    Ok(())
}

fn normalize_tag_name(name: &str) -> Result<String> {
    let normalized = name.trim().to_string();
    if normalized.is_empty() {
        anyhow::bail!("tag name cannot be empty");
    }
    Ok(normalized)
}

fn now_ms() -> i64 {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::SystemTime::UNIX_EPOCH)
        .unwrap_or_default();
    now.as_millis() as i64
}

pub fn default_db_path<R: tauri::Runtime>(app: &tauri::AppHandle<R>) -> Result<PathBuf> {
    let app_dir = app
        .path()
        .app_data_dir()
        .context("failed to resolve app data dir")?;
    std::fs::create_dir_all(&app_dir)
        .with_context(|| format!("failed to create app data dir {:?}", app_dir))?;
    Ok(app_dir.join(DB_FILE_NAME))
}

/// App identifier, must match `identifier` in `tauri.conf.json` so the CLI and
/// the Tauri GUI resolve the exact same SQLite database path.
pub use super::config::APP_IDENTIFIER;

/// Resolve the default database path without a Tauri `AppHandle`.
///
/// Mirrors [`default_db_path`] (which uses `app.path().app_data_dir()`) by
/// composing `dirs::data_dir()` with the app identifier, so the CLI shares the
/// same on-disk database as the desktop client.
pub fn default_db_path_cli() -> Result<PathBuf> {
    let data_dir = dirs::data_dir().context("failed to resolve user data dir")?;
    let app_dir = data_dir.join(APP_IDENTIFIER);
    std::fs::create_dir_all(&app_dir)
        .with_context(|| format!("failed to create app data dir {:?}", app_dir))?;
    Ok(app_dir.join(DB_FILE_NAME))
}

pub fn migrate_legacy_db_if_needed(target_db_path: &Path) -> Result<()> {
    let Some(data_dir) = dirs::data_dir() else {
        return Ok(());
    };

    if let Ok(true) = db_has_any_skills(target_db_path) {
        return Ok(());
    }

    let legacy_db_path = LEGACY_APP_IDENTIFIERS
        .iter()
        .map(|id| data_dir.join(id).join(DB_FILE_NAME))
        .find(|path| path.exists());

    let Some(legacy_db_path) = legacy_db_path else {
        return Ok(());
    };

    if legacy_db_path == target_db_path {
        return Ok(());
    }

    if let Some(parent) = target_db_path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create app data dir {:?}", parent))?;
    }

    if target_db_path.exists() {
        let backup = target_db_path.with_extension(format!(
            "bak-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs()
        ));
        std::fs::rename(target_db_path, &backup).with_context(|| {
            format!(
                "failed to backup existing db {:?} -> {:?}",
                target_db_path, backup
            )
        })?;
    }

    std::fs::copy(&legacy_db_path, target_db_path).with_context(|| {
        format!(
            "failed to migrate legacy db {:?} -> {:?}",
            legacy_db_path, target_db_path
        )
    })?;

    Ok(())
}

fn db_has_any_skills(db_path: &Path) -> Result<bool> {
    if !db_path.exists() {
        return Ok(false);
    }

    let conn =
        Connection::open(db_path).with_context(|| format!("failed to open db at {:?}", db_path))?;
    let has_table: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='skills';",
        [],
        |row| row.get(0),
    )?;
    if has_table == 0 {
        return Ok(false);
    }

    let count: i64 = conn.query_row("SELECT COUNT(*) FROM skills;", [], |row| row.get(0))?;
    Ok(count > 0)
}

#[cfg(test)]
#[path = "tests/skill_store.rs"]
mod tests;
