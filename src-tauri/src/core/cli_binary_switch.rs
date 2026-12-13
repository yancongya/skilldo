//! Windows promotion primitive. A trusted coordinator must
//! independently authorize the directory, ownership receipt and both release digests.
//! Never derive approval from a discovered executable or a sibling JSON file.
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek};
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf, Prefix};

use anyhow::{ensure, Context, Result};
use sha2::{Digest, Sha256};

use super::companion_cli::MAX_BINARY;
use super::config::{APP_IDENTIFIER, CLI_NAME};

const OWNER_FILE: &str = ".skilldo-cli.json";
const STAGED: &str = ".skilldo-cli.next";
const PREVIOUS: &str = ".skilldo-cli.previous";
const OPEN_REPARSE_POINT: u32 = 0x0020_0000;
const BACKUP_SEMANTICS: u32 = 0x0200_0000;
const REPARSE_POINT: u32 = 0x400;

struct ApprovedSwitch<'a> {
    directory: &'a Path,
    owner: &'a str,
    receipt_sha256: [u8; 32],
    installed_sha256: [u8; 32],
    staged_sha256: [u8; 32],
}

// Hold each directory without FILE_SHARE_DELETE; never traverse a reparse point.
pub(super) fn pin_directory(directory: &Path) -> Result<Vec<File>> {
    ensure!(
        directory.is_absolute(),
        "Expected an absolute CLI directory"
    );
    let mut path = PathBuf::new();
    let mut pinned = Vec::new();
    for part in directory.components() {
        path.push(part);
        match part {
            Component::Prefix(p)
                if matches!(p.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)) =>
            {
                continue
            }
            Component::RootDir => continue,
            Component::Normal(name) => {
                let name = name.to_string_lossy();
                ensure!(
                    !name.contains(':') && !name.ends_with([' ', '.']),
                    "Ambiguous CLI path"
                );
            }
            _ => anyhow::bail!("Unsupported CLI directory"),
        }
        let dir = OpenOptions::new()
            .access_mode(0x81) // FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES
            .share_mode(3) // FILE_SHARE_READ | FILE_SHARE_WRITE
            .custom_flags(BACKUP_SEMANTICS | OPEN_REPARSE_POINT)
            .open(&path)
            .context("Cannot pin CLI directory")?;
        let meta = dir.metadata()?;
        ensure!(
            meta.is_dir() && meta.file_attributes() & REPARSE_POINT == 0,
            "Redirected CLI directory"
        );
        pinned.push(dir);
    }
    ensure!(!pinned.is_empty(), "A drive root cannot own a CLI");
    Ok(pinned)
}

fn exclusive(path: &Path, max_size: u64) -> Result<File> {
    // Request write access without truncating or writing. A mapped executable or
    // another process already using this file must stop the upgrade here.
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .share_mode(0)
        .custom_flags(OPEN_REPARSE_POINT)
        .open(path)
        .context("Missing, busy, or protected CLI file")?;
    let meta = file.metadata()?;
    ensure!(
        meta.is_file()
            && meta.file_attributes() & REPARSE_POINT == 0
            && (1..=max_size).contains(&meta.len()),
        "Invalid CLI file"
    );
    Ok(file)
}

fn verify(file: &mut File, expected: &[u8; 32]) -> Result<()> {
    file.rewind()?;
    let mut hash = Sha256::new();
    let size = std::io::copy(&mut file.take(MAX_BINARY + 1), &mut hash)?;
    ensure!(
        size <= MAX_BINARY && <[u8; 32]>::from(hash.finalize()) == *expected,
        "CLI digest mismatch"
    );
    file.rewind()?;
    Ok(())
}

#[must_use = "The installed bytes still require receipt reconciliation"]
struct PendingReceipt {
    #[cfg(test)]
    previous: PathBuf,
}

fn switch_cli(approved: &ApprovedSwitch<'_>) -> Result<PendingReceipt> {
    ensure!(
        approved.installed_sha256 != approved.staged_sha256,
        "No change to install"
    );
    let bin = approved.directory;
    let _parents = pin_directory(bin)?;
    let current = bin.join(format!("{CLI_NAME}.exe"));
    let next = bin.join(STAGED);
    let previous = bin.join(PREVIOUS);
    // The open process image also prevents selecting this helper via a hard-link alias.
    let _running = File::open(std::env::current_exe()?)?;
    // The already-owned receipt doubles as an exclusive lock for cooperating installers.
    let mut owner = exclusive(&bin.join(OWNER_FILE), 4096)?;
    verify(&mut owner, &approved.receipt_sha256)?;
    let receipt: serde_json::Value = serde_json::from_reader(&mut owner)?;
    let identity = &receipt["identity"];
    ensure!(
        matches!(approved.owner, "desktop" | "standalone")
            && receipt["schema"] == 1
            && receipt["owner"] == approved.owner
            && identity["product"] == format!("{APP_IDENTIFIER}.cli")
            && identity["target"] == format!("{}-pc-windows-msvc", std::env::consts::ARCH)
            && identity["binarySha256"] == hex::encode(approved.installed_sha256),
        "Unrecognized CLI installation"
    );
    let mut installed = exclusive(&current, MAX_BINARY)?;
    let mut staged = exclusive(&next, MAX_BINARY)?;
    verify(&mut installed, &approved.installed_sha256)?;
    verify(&mut staged, &approved.staged_sha256)?;
    staged.sync_all()?;

    // Never overwrite a previous or interrupted recovery. Even an incomplete recovery
    // blocks further attempts until its contents and the active receipt are reconciled.
    let mut recovery = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .share_mode(0)
        .custom_flags(OPEN_REPARSE_POINT)
        .open(&previous)
        .context("Cannot reserve CLI recovery file")?;
    std::io::copy(&mut installed, &mut recovery)?;
    recovery.sync_all()?;
    verify(&mut recovery, &approved.installed_sha256)?;

    // One same-directory rename, never delete/move the old name first. std::fs::rename
    // takes paths, not handles; this requires a private installer-controlled directory.
    drop(staged);
    drop(installed);
    fs::rename(&next, &current).context("CLI promotion failed; inspect the saved previous copy")?;
    let mut promoted = exclusive(&current, MAX_BINARY)
        .context("CLI switched; verify the active file before writing a receipt")?;
    verify(&mut promoted, &approved.staged_sha256)
        .context("CLI switched; reconcile the active file and saved previous copy")?;
    Ok(PendingReceipt {
        #[cfg(test)]
        previous,
    })
}

#[path = "cli_update_transaction.rs"]
pub(crate) mod transaction;

#[cfg(test)]
#[path = "tests/cli_binary_switch.rs"]
mod tests;
