use std::path::Path;

use anyhow::{Context, Result};
use sha2::{Digest, Sha256};
use walkdir::{DirEntry, WalkDir};

const IGNORE_NAMES: [&str; 6] = [
    ".git",
    ".DS_Store",
    "Thumbs.db",
    ".gitignore",
    ".skilldo-cache.json",
    "__pycache__",
];

fn is_ignored(entry: &DirEntry) -> bool {
    let file_name = entry.file_name().to_string_lossy();
    IGNORE_NAMES.iter().any(|name| name == &file_name.as_ref())
        || (entry.file_type().is_file() && entry.path().extension().is_some_and(|ext| ext == "pyc"))
}

pub fn hash_dir(path: &Path) -> Result<String> {
    let mut hasher = Sha256::new();

    for entry in WalkDir::new(path)
        .follow_links(false)
        .into_iter()
        .filter_entry(|entry| !is_ignored(entry))
    {
        let entry = entry?;
        if is_ignored(&entry) {
            continue;
        }

        let relative = entry
            .path()
            .strip_prefix(path)
            .with_context(|| format!("strip prefix {:?}", entry.path()))?;
        hasher.update(relative.to_string_lossy().as_bytes());

        if entry.file_type().is_file() {
            let bytes = std::fs::read(entry.path())
                .with_context(|| format!("read file {:?}", entry.path()))?;
            hasher.update(bytes);
        }
    }

    let digest = hasher.finalize();
    Ok(hex::encode(digest))
}

const PROFILE_DIGEST_PREFIX: &str = "sha256-v1:";

pub(crate) fn valid_profile_digest(value: &str) -> bool {
    value
        .strip_prefix(PROFILE_DIGEST_PREFIX)
        .is_some_and(|hash| hash.len() == 64 && hash.bytes().all(|byte| byte.is_ascii_hexdigit()))
}

pub(crate) fn profile_content_digest(root: &Path) -> Result<String> {
    let meta = std::fs::symlink_metadata(root).context("read Skill content root")?;
    if !meta.is_dir() || super::sync_engine::link_mode_at(root).is_some() {
        anyhow::bail!("Skill content is not an ordinary directory");
    }
    let mut files = Vec::new();
    for entry in WalkDir::new(root)
        .follow_links(false)
        .into_iter()
        .filter_entry(|entry| entry.file_name() != ".git")
    {
        let entry = entry?;
        if entry.file_type().is_symlink()
            || (!entry.file_type().is_file() && !entry.file_type().is_dir())
        {
            anyhow::bail!("Profile digest does not support links or special files");
        }
        if entry.file_type().is_file() {
            let relative = entry.path().strip_prefix(root)?;
            let key = relative
                .iter()
                .map(|part| part.to_str().context("non-UTF-8 Skill path"))
                .collect::<Result<Vec<_>>>()?
                .join("/");
            files.push((key, entry.into_path()));
        }
    }
    files.sort_unstable_by(|left, right| left.0.cmp(&right.0));
    let mut digest = Sha256::new();
    for (path, file) in files {
        let raw = std::fs::read(file).context("read Skill file for Profile digest")?;
        // Git may translate CRLF on checkout. Normalize UTF-8 text only.
        let text = if raw.contains(&0) {
            None
        } else {
            std::str::from_utf8(&raw).ok()
        };
        let normalized = text
            .filter(|text| text.contains("\r\n"))
            .map(|text| text.replace("\r\n", "\n"));
        let bytes = normalized
            .as_ref()
            .map_or(raw.as_slice(), |text| text.as_bytes());
        digest.update((path.len() as u64).to_be_bytes());
        digest.update(path.as_bytes());
        digest.update((bytes.len() as u64).to_be_bytes());
        digest.update(bytes);
    }
    Ok(format!(
        "{PROFILE_DIGEST_PREFIX}{}",
        hex::encode(digest.finalize())
    ))
}

#[cfg(test)]
#[path = "tests/content_hash.rs"]
mod tests;
