//! Machine-local inventory. Registering a path does not adopt, copy or deploy it.
use std::collections::BTreeSet;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::{ensure, Context, Result};
use rusqlite::{Connection, OpenFlags};
use serde::Serialize;

use super::skill_store::{SkillStore, SCHEMA_VERSION};
use super::source_repair::{assess_local_git_source, LocalGitSourceAssessment};
use super::sync_engine::{is_same_link, link_mode_at, SyncMode};

const MAX_DEPTH: usize = 6;
const MAX_ENTRIES: usize = 10_000;
const MAX_SKILLS: usize = 512;

#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RegistryList {
    pub instances: Vec<RegistryInstance>,
    pub truncated: bool,
    pub skipped: usize,
}

#[derive(Debug, Serialize)]
pub struct Registration {
    pub added: bool,
    pub instance: RegistryInstance,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RegistryTarget {
    pub tool: String,
    pub scope: String,
    pub path: String,
    pub mode: String,
    pub actual_mode: Option<&'static str>,
    pub state: &'static str,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RegistryInstance {
    pub name: String,
    pub path: PathBuf,
    pub state: &'static str,
    pub registered: bool,
    pub managed_id: Option<String>,
    pub central_path: Option<PathBuf>,
    pub source_path: Option<PathBuf>,
    pub source_state: Option<&'static str>,
    pub source_type: &'static str,
    pub evidence: &'static str,
    pub repository: Option<String>,
    pub subpath: Option<String>,
    pub revision: Option<String>,
    pub dirty: Option<bool>,
    pub package: Option<String>,
    pub group_key: Option<String>,
    pub ownership: &'static str,
    pub visibility: &'static str,
    pub publish_permission: &'static str,
    pub targets: Vec<RegistryTarget>,
}

pub(crate) fn linked(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        meta.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    meta.file_type().is_symlink()
}

fn canonical(path: &Path) -> Result<PathBuf> {
    let resolved = path.canonicalize()?;
    let text = resolved.to_str().context("Invalid path encoding")?;
    #[cfg(windows)]
    if let Some(plain) = text.strip_prefix(r"\\?\") {
        if let Some(share) = plain.strip_prefix(r"UNC\") {
            return Ok(PathBuf::from(format!(r"\\{share}")));
        }
        if plain.as_bytes().get(1) == Some(&b':') {
            return Ok(PathBuf::from(plain));
        }
    }
    Ok(PathBuf::from(text))
}

pub(crate) fn directory_state(path: &Path) -> &'static str {
    // Inspect ancestors from the root down, before reading anything through a redirected path.
    let ancestors: Vec<_> = path.ancestors().collect();
    for part in ancestors.into_iter().rev() {
        if part.as_os_str().is_empty() {
            continue;
        }
        match fs::symlink_metadata(part) {
            Ok(meta) if linked(&meta) => {
                #[cfg(target_os = "macos")]
                if matches!(part.to_str(), Some("/var" | "/tmp"))
                    && canonical(part).ok().as_ref()
                        == Some(&Path::new("/private").join(part.file_name().unwrap()))
                {
                    continue;
                }
                return "redirected";
            }
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => return "invalid",
            Err(err) if err.kind() == ErrorKind::NotFound => return "missing",
            Err(_) => return "unreadable",
        }
    }
    "ready"
}

fn explicit_directory(path: &Path) -> Result<PathBuf> {
    let path = super::expand_home_path(path.to_str().context("Invalid path encoding")?)?;
    let path = std::env::current_dir()?.join(path);
    ensure!(
        directory_state(&path) == "ready",
        "Select a real directory without redirected parents"
    );
    canonical(&path)
}

fn skill_state(path: &Path) -> &'static str {
    let state = directory_state(path);
    if state != "ready" {
        return state;
    }
    match fs::symlink_metadata(path.join("SKILL.md")) {
        Ok(meta) if linked(&meta) => "redirected",
        Ok(meta) if meta.is_file() => "ready",
        Ok(_) => "invalid",
        Err(err) if err.kind() == ErrorKind::NotFound => "missing",
        Err(_) => "unreadable",
    }
}

fn valid_component(name: &str) -> bool {
    !matches!(name, "" | "." | "..")
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

// Never echo userinfo, credential-bearing query strings, local transports or raw commands.
pub(crate) fn repository_id(value: &str) -> Option<String> {
    let url = if let Some(ssh) = value.strip_prefix("git@") {
        let (host, path) = ssh.split_once(':')?;
        reqwest::Url::parse(&format!("ssh://{host}/{path}")).ok()?
    } else {
        reqwest::Url::parse(value).ok()?
    };
    if !matches!(url.scheme(), "http" | "https" | "git" | "ssh") {
        return None;
    }
    let host = url.host_str()?.to_ascii_lowercase();
    let port = match url.port() {
        None => String::new(),
        Some(22) if url.scheme() == "ssh" => String::new(),
        Some(port) => format!(":{port}"),
    };
    let path = url.path().trim_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    if !path.contains('/') || !path.split('/').all(valid_component) {
        return None;
    }
    let path = if host == "github.com" {
        path.to_ascii_lowercase()
    } else {
        path.into()
    };
    Some(format!("{host}{port}/{path}"))
}

pub(crate) fn safe_package(value: &str) -> Option<String> {
    let raw = value.trim();
    let package = if raw.starts_with('{') {
        serde_json::from_str::<serde_json::Value>(raw)
            .ok()?
            .get("package")?
            .as_str()?
            .to_owned()
    } else {
        raw.to_owned()
    };
    let name = if let Some(scoped) = package.strip_prefix('@') {
        let (scope, name) = scoped.split_once('/')?;
        if !valid_component(scope) {
            return None;
        }
        name
    } else {
        &package
    };
    let valid = name.split_once('@').map_or_else(
        || valid_component(name),
        |(name, version)| valid_component(name) && valid_component(version),
    );
    valid.then_some(package)
}

impl RegistryInstance {
    fn local(path: PathBuf, registered: bool) -> Self {
        let state = skill_state(&path);
        let name = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        Self {
            name,
            path,
            state,
            registered,
            managed_id: None,
            central_path: None,
            source_path: None,
            source_state: None,
            source_type: "local",
            evidence: "local_only",
            repository: None,
            subpath: None,
            revision: None,
            dirty: None,
            package: None,
            group_key: None,
            ownership: "unknown",
            visibility: "unknown",
            publish_permission: "unknown",
            targets: vec![],
        }
    }

    fn git(&mut self, remote: &str, subpath: Option<&str>, revision: Option<&str>) {
        self.source_type = "git";
        self.repository = repository_id(remote);
        self.revision = revision
            .filter(|r| r.len() == 40 && r.bytes().all(|b| b.is_ascii_hexdigit()))
            .map(str::to_owned);
        let subpath = subpath.unwrap_or("").replace('\\', "/");
        if !subpath.is_empty()
            && (subpath.split('/').any(|p| matches!(p, "" | "." | ".."))
                || subpath.contains(':')
                || subpath.chars().any(char::is_control))
        {
            return;
        }
        if let Some(repo) = &self.repository {
            self.group_key = Some(format!("git:{repo}#{subpath}"));
        }
        self.subpath = Some(subpath);
    }

    fn external(path: PathBuf, registered: bool) -> Self {
        let mut item = Self::local(path, registered);
        if item.state != "ready" {
            item.evidence = "unavailable";
            return item;
        }
        if canonical(&item.path).ok().as_ref() != Some(&item.path) {
            item.state = "redirected";
            item.evidence = "unavailable";
            return item;
        }
        if item.inspect_checkout().is_err() {
            item.evidence = "unverified";
        }
        item
    }

    fn inspect_checkout(&mut self) -> Result<()> {
        let Ok(repo) = git2::Repository::discover(&self.path) else {
            return Ok(());
        };
        self.evidence = "git_untracked";
        let root = canonical(repo.workdir().context("Not a checkout")?)?;
        let file = self.path.strip_prefix(root)?.join("SKILL.md");
        let tracked = repo
            .head()
            .and_then(|head| head.peel_to_tree())
            .and_then(|tree| tree.get_path(&file))
            .is_ok_and(|entry| matches!(entry.filemode(), 0o100644 | 0o100755));
        if !tracked {
            return Ok(());
        }
        let (dirty, source) = match assess_local_git_source(&self.path)? {
            LocalGitSourceAssessment::Clean(source) => (false, source),
            LocalGitSourceAssessment::Dirty(source) => (true, source),
            LocalGitSourceAssessment::NotGitWorktree => return Ok(()),
        };
        self.dirty = Some(dirty);
        if let Some(source) = source {
            self.git(
                &source.remote_url,
                source.subpath.as_deref(),
                source.revision.as_deref(),
            );
            self.evidence = if self.group_key.is_some() {
                "git_tracked"
            } else {
                "git_unverified_remote"
            };
        } else {
            self.evidence = "git_no_remote";
            self.revision = repo.head()?.target().map(|oid| oid.to_string());
        }
        Ok(())
    }
}

pub fn scan(root: &Path) -> Result<RegistryList> {
    let root = explicit_directory(root)?;
    let mut list = RegistryList::default();
    let mut stack = vec![(root, 0)];
    let mut remaining = MAX_ENTRIES;
    while let Some((directory, depth)) = stack.pop() {
        if remaining == 0 || list.instances.len() == MAX_SKILLS {
            list.truncated = true;
            break;
        }
        if directory_state(&directory) != "ready" {
            list.skipped += 1;
            continue;
        }
        if fs::symlink_metadata(directory.join("SKILL.md"))
            .is_ok_and(|m| m.is_file() && !linked(&m))
        {
            list.instances
                .push(RegistryInstance::external(directory.clone(), false));
        }
        let entries = match fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(err) if depth == 0 => return Err(err.into()),
            Err(_) => {
                list.skipped += 1;
                continue;
            }
        };
        for entry in entries {
            if remaining == 0 {
                list.truncated = true;
                break;
            }
            remaining -= 1;
            let Ok(entry) = entry else {
                list.skipped += 1;
                continue;
            };
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                list.skipped += 1;
                continue;
            };
            if linked(&meta) {
                list.skipped += 1;
                continue;
            }
            if !meta.is_dir() {
                continue;
            }
            let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
                list.skipped += 1;
                continue;
            };
            if matches!(name, ".git" | ".svn" | "node_modules" | ".venv" | "target") {
                list.skipped += 1;
                continue;
            }
            if depth >= MAX_DEPTH {
                list.truncated = true;
                continue;
            }
            stack.push((path, depth + 1));
        }
    }
    list.instances.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(list)
}

fn sidecar(store: &SkillStore) -> PathBuf {
    let mut path = store.db_path().as_os_str().to_owned();
    path.push(".registry.sqlite3");
    path.into()
}

fn regular_file(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            ensure!(
                meta.is_file() && !linked(&meta),
                "Expected a regular database file"
            );
            Ok(true)
        }
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err.into()),
    }
}

fn registry_db(path: &Path, write: bool) -> Result<Option<Connection>> {
    let new = !regular_file(path)?;
    if new {
        if !write {
            return Ok(None);
        }
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut options = fs::OpenOptions::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        options.create_new(true).write(true).open(path)?;
    }
    let mode = if write {
        OpenFlags::SQLITE_OPEN_READ_WRITE
    } else {
        OpenFlags::SQLITE_OPEN_READ_ONLY
    };
    let conn = Connection::open_with_flags(path, mode | OpenFlags::SQLITE_OPEN_NOFOLLOW)?;
    if new {
        conn.execute_batch("BEGIN; CREATE TABLE registry_paths(path TEXT PRIMARY KEY NOT NULL) WITHOUT ROWID; PRAGMA user_version=1; COMMIT;")?;
    }
    let version: i32 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    ensure!(version == 1, "Unsupported local registry schema");
    Ok(Some(conn))
}

pub fn register(store: &SkillStore, path: &Path) -> Result<Registration> {
    let instance = RegistryInstance::external(explicit_directory(path)?, true);
    ensure!(
        instance.state == "ready",
        "Select a directory containing a regular SKILL.md"
    );
    let file = sidecar(store);
    let parent = std::env::current_dir()?.join(&file);
    let ancestor = parent
        .ancestors()
        .skip(1)
        .find(|p| p.exists())
        .context("Invalid registry directory")?;
    ensure!(
        directory_state(ancestor) == "ready" && !canonical(ancestor)?.starts_with(&instance.path),
        "Store the registry outside the Skill directory"
    );
    let conn = registry_db(&file, true)?.context("Cannot open local registry")?;
    let added = conn.execute(
        "INSERT INTO registry_paths(path) VALUES (?1) ON CONFLICT(path) DO NOTHING",
        [instance.path.to_str().context("Invalid Skill path")?],
    )? == 1;
    Ok(Registration { added, instance })
}

fn target_status(
    row: &rusqlite::Row<'_>,
    central: &Path,
    central_ready: bool,
) -> rusqlite::Result<RegistryTarget> {
    let path: String = row.get(2)?;
    let mode: String = row.get(3)?;
    let destination = Path::new(&path);
    let parent = destination.parent().map_or("invalid", directory_state);
    let link = if parent == "ready" {
        link_mode_at(destination)
    } else {
        None
    };
    let actual_mode = match link {
        // A dangling Windows Junction is indistinguishable from a symlink to link_mode_at.
        #[cfg(windows)]
        Some(SyncMode::Symlink) if !destination.exists() => None,
        Some(SyncMode::Junction) => Some("junction"),
        Some(SyncMode::Symlink) => Some("symlink"),
        _ if parent == "ready" && destination.is_dir() => Some("copy"),
        _ => None,
    };
    let state = if matches!(parent, "redirected" | "unreadable" | "invalid") {
        parent
    } else if link.is_some() {
        if !central_ready || actual_mode.is_none() || !is_same_link(destination, central) {
            "broken_link"
        } else if actual_mode != Some(mode.as_str()) {
            "mode_mismatch"
        } else {
            "ready"
        }
    } else if matches!(mode.as_str(), "symlink" | "junction") {
        "broken_link"
    } else {
        skill_state(destination)
    };
    Ok(RegistryTarget {
        tool: row.get(0)?,
        scope: row.get(1)?,
        path,
        mode,
        actual_mode,
        state,
    })
}

fn managed(
    store: &SkillStore,
    registrations: &mut BTreeSet<PathBuf>,
) -> Result<Vec<RegistryInstance>> {
    if !regular_file(store.db_path())? {
        return Ok(vec![]);
    }
    let conn = Connection::open_with_flags(
        store.db_path(),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    let tx = conn.unchecked_transaction()?;
    let version: i32 = tx.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    ensure!(
        version == SCHEMA_VERSION,
        "Registry requires the current SkillDo database schema; no migration performed"
    );
    let mut skills = tx.prepare(
        "SELECT s.id,s.name,s.central_path,s.source_type,s.source_ref,s.source_subpath,s.source_revision,o.origin_role
         FROM skills s LEFT JOIN skill_origins o ON s.id=o.skill_id AND o.manual_override=1 ORDER BY s.id",
    )?;
    let mut targets = tx.prepare(
        "SELECT tool,scope,target_path,mode FROM skill_targets WHERE skill_id=?1 ORDER BY tool,scope,target_path",
    )?;
    let mut items = Vec::new();
    let mut rows = skills.query([])?;
    while let Some(row) = rows.next()? {
        let id: String = row.get(0)?;
        let central = PathBuf::from(row.get::<_, String>(2)?);
        let kind: String = row.get(3)?;
        let source: Option<String> = row.get(4)?;
        let local = source
            .as_deref()
            .map(PathBuf::from)
            .filter(|p| kind == "local" && p.is_absolute());
        let inspectable = central
            .parent()
            .is_some_and(|p| directory_state(p) == "ready");
        let is_link = inspectable && link_mode_at(&central).is_some();
        let linked_source = is_link
            && local
                .as_ref()
                .is_some_and(|p| directory_state(p) == "ready" && is_same_link(&central, p));
        let actual = if !inspectable || (is_link && !linked_source) {
            central.clone()
        } else {
            canonical(&central).unwrap_or_else(|_| central.clone())
        };
        let registered = registrations.remove(&actual);
        let mut item = if kind == "local" && (registered || linked_source) {
            RegistryInstance::external(actual, registered)
        } else {
            RegistryInstance::local(actual, registered)
        };
        item.name = row.get(1)?;
        item.central_path = Some(central.clone());
        item.ownership = match row.get::<_, Option<String>>(7)?.as_deref() {
            Some("mine") => "mine",
            Some("third_party") => "third_party",
            Some("official") => "official",
            Some("repository") => "repository",
            _ => "unknown",
        };
        match kind.as_str() {
            "git" => {
                item.git(
                    source.as_deref().unwrap_or_default(),
                    row.get::<_, Option<String>>(5)?.as_deref(),
                    row.get::<_, Option<String>>(6)?.as_deref(),
                );
                item.evidence = if item.group_key.is_some() {
                    "recorded_git"
                } else {
                    "unverified"
                };
            }
            "package" => {
                item.source_type = "package";
                item.package = source.as_deref().and_then(safe_package);
                item.evidence = if item.package.is_some() {
                    "recorded_package"
                } else {
                    "unverified"
                };
            }
            "local" => {
                item.source_state = local.as_deref().map(skill_state);
                item.source_path = local;
                if !registered && !linked_source {
                    item.evidence = "recorded_local";
                }
            }
            _ => {
                item.source_type = "unknown";
                item.evidence = "unverified";
            }
        }
        item.targets = targets
            .query_map([&id], |row| {
                target_status(row, &central, item.state == "ready")
            })?
            .collect::<rusqlite::Result<_>>()?;
        item.managed_id = Some(id);
        items.push(item);
    }
    Ok(items)
}

pub fn list(store: &SkillStore) -> Result<RegistryList> {
    let mut paths = BTreeSet::new();
    if let Some(conn) = registry_db(&sidecar(store), false)? {
        let mut stmt = conn.prepare("SELECT path FROM registry_paths")?;
        for row in stmt.query_map([], |row| row.get::<_, String>(0))? {
            let path = PathBuf::from(row?);
            ensure!(path.is_absolute(), "Invalid local registry entry");
            paths.insert(path);
        }
    }
    let mut instances = managed(store, &mut paths)?;
    instances.extend(
        paths
            .into_iter()
            .map(|p| RegistryInstance::external(p, true)),
    );
    instances.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(RegistryList {
        instances,
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(path: &Path) {
        fs::create_dir_all(path).unwrap();
        fs::write(path.join("SKILL.md"), "---\nname: same\n---\n").unwrap();
    }

    #[test]
    fn registration_only_writes_the_local_index_and_preserves_missing_instances() {
        let temp = tempfile::tempdir().unwrap();
        let store = SkillStore::new(temp.path().join("data/missing.db"));
        let source = temp.path().join("dev/one");
        fixture(&source);
        assert!(list(&store).unwrap().instances.is_empty());
        assert_eq!(scan(temp.path()).unwrap().instances.len(), 1);
        assert!(register(&store, temp.path()).is_err());
        assert!(!temp.path().join("data").exists());
        let first = register(&store, &source).unwrap();
        assert!(first.added && first.instance.registered);
        assert!(!register(&store, &source).unwrap().added);
        assert!(!store.db_path().exists());
        assert_eq!(fs::read_dir(&source).unwrap().count(), 1);
        fs::rename(&source, temp.path().join("moved")).unwrap();
        let index = list(&store).unwrap();
        assert_eq!(index.instances.len(), 1);
        assert_eq!(index.instances[0].state, "missing");
        assert_eq!(index.instances[0].path, first.instance.path);
    }

    #[test]
    fn git_groups_require_the_committed_marker_and_distinguish_exact_subpaths_and_forks() {
        let temp = tempfile::tempdir().unwrap();
        let repo = git2::Repository::init(temp.path()).unwrap();
        repo.remote(
            "origin",
            "https://user:SECRET@github.com/Owner/Repo.git?credential=SECRET",
        )
        .unwrap();
        for name in ["first", "second"] {
            fixture(&temp.path().join(name));
        }
        let stray = temp.path().join("stray");
        fs::create_dir(&stray).unwrap();
        fs::write(stray.join("README.md"), "tracked").unwrap();
        let mut index = repo.index().unwrap();
        index
            .add_all(["*"].iter(), git2::IndexAddOption::DEFAULT, None)
            .unwrap();
        index.write().unwrap();
        let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
        let signer = git2::Signature::now("Fixture", "fixture@example.invalid").unwrap();
        repo.commit(Some("HEAD"), &signer, &signer, "fixture", &tree, &[])
            .unwrap();
        fixture(&stray);
        fs::write(temp.path().join("second/SKILL.md"), "modified").unwrap();

        let list = scan(temp.path()).unwrap();
        assert_eq!(list.instances.len(), 3);
        let first = &list.instances[0];
        let second = &list.instances[1];
        assert_eq!(
            first.group_key.as_deref(),
            Some("git:github.com/owner/repo#first")
        );
        assert_eq!(first.dirty, Some(false));
        assert_eq!(second.dirty, Some(true));
        assert_ne!(first.group_key, second.group_key);
        assert_eq!(list.instances[2].group_key, None);
        assert_eq!(list.instances[2].ownership, "unknown");
        assert!(!serde_json::to_string(&list).unwrap().contains("SECRET"));
        assert_eq!(
            repository_id("git@github.com:owner/repo.git"),
            first.repository
        );
        assert_ne!(
            repository_id("git@github.com:fork/repo.git"),
            first.repository
        );
        assert_ne!(
            first.group_key.as_deref(),
            Some("git:github.com/owner/repo#First")
        );
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn never_traverse_nested_links_or_redirect_registered_paths() {
        let temp = tempfile::tempdir().unwrap();
        let store = SkillStore::new(temp.path().join("skills.db"));
        let root = temp.path().join("scan");
        let inner = root.join("inner");
        let path = inner.join("demo");
        fixture(&path);
        let original = register(&store, &path).unwrap();
        let moved = temp.path().join("outside");
        fs::rename(&inner, &moved).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&moved, &inner).unwrap();
        #[cfg(windows)]
        junction::create(&moved, &inner).unwrap();
        assert!(scan(&root).unwrap().instances.is_empty());
        assert!(scan(&path).is_err());
        assert!(register(&store, &path).is_err());
        let index = list(&store).unwrap();
        assert_eq!(index.instances[0].state, "redirected");
        assert_eq!(index.instances[0].path, original.instance.path);
    }

    #[test]
    fn managed_inventory_checks_actual_targets_and_never_echoes_package_commands() {
        let temp = tempfile::tempdir().unwrap();
        let store = SkillStore::new(temp.path().join("skills.db"));
        store.ensure_schema().unwrap();
        let path = temp.path().join("installed");
        fixture(&path);
        let conn = Connection::open(store.db_path()).unwrap();
        conn.execute(
            "INSERT INTO skills(id,name,source_type,source_ref,central_path,created_at,updated_at,last_seen_at,status)
             VALUES ('id','demo','package',?1,?2,1,1,1,'ok')",
            [r#"{"package":"@scope/name@1.0.0","command":"must-not-be-printed"}"#,path.to_str().unwrap()]
        ).unwrap();
        let target = temp.path().join("target");
        conn.execute(
            "INSERT INTO skill_targets(id,skill_id,tool,target_path,mode,status) VALUES ('t','id','codex',?1,'copy','ok')",
            [target.to_str().unwrap()]
        ).unwrap();
        drop(conn);
        let before = fs::read(store.db_path()).unwrap();
        register(&store, &path).unwrap();
        let inventory = list(&store).unwrap();
        assert_eq!(inventory.instances.len(), 1);
        let item = &inventory.instances[0];
        assert!(item.registered && item.managed_id.is_some());
        assert_eq!(item.package.as_deref(), Some("@scope/name@1.0.0"));
        assert_eq!(item.targets[0].state, "missing");
        assert!(!serde_json::to_string(&inventory)
            .unwrap()
            .contains("must-not-be-printed"));
        fixture(&target);
        assert_eq!(list(&store).unwrap().instances[0].targets[0].state, "ready");
        assert_eq!(fs::read(store.db_path()).unwrap(), before);
    }
}
