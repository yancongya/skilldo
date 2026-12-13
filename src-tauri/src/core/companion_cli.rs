//! Desktop companion registration, explicit standalone claiming, and CLI ownership evidence.
//! Never execute a discovered command or edit PATH.
use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::path::{Component, Path, PathBuf};
#[cfg(windows)]
use std::{
    os::windows::fs::{MetadataExt, OpenOptionsExt},
    path::{Components, Prefix},
};

use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::config::{APP_IDENTIFIER, CLI_NAME};

const RECEIPT: &str = ".skilldo-cli.json";
const RECEIPT_SCHEMA: u8 = 1;
const MAX_RECEIPT: u64 = 4096;
pub(super) const MAX_BINARY: u64 = 256 * 1024 * 1024;

#[cfg(windows)]
const REPARSE_POINT: u32 = 0x400;
#[cfg(windows)]
const OPEN_REPARSE_POINT: u32 = 0x0020_0000;
#[cfg(windows)]
const BACKUP_SEMANTICS: u32 = 0x0200_0000;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct CliIdentity {
    pub(crate) product: String,
    pub(crate) target: String,
    pub(crate) version: String,
    pub(crate) binary_sha256: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Owner {
    Desktop,
    Standalone,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Receipt {
    schema: u8,
    pub(crate) owner: Owner,
    pub(crate) identity: CliIdentity,
}

#[derive(Debug)]
pub(crate) struct OwnedInstallation {
    pub(crate) receipt: Receipt,
    /// Exact on-disk bytes, for binding a later transaction to this observation.
    // The Windows coordinator will consume this alongside the parsed receipt.
    #[allow(dead_code)]
    pub(crate) receipt_bytes: Vec<u8>,
}

#[cfg(windows)]
impl OwnedInstallation {
    /// Encode the validated replacement identity without changing channels or touching disk.
    /// The coordinator must authenticate the release and enforce update policy.
    #[allow(dead_code)] // Consumed by the Windows coordinator when integrated.
    pub(crate) fn replacement_receipt(&self, identity: &CliIdentity) -> Result<Vec<u8>> {
        encode_receipt(self.receipt.owner, identity)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum State {
    Installed,
    Current,
    NeedsUpdate,
    Newer,
}

#[derive(Debug)]
pub(super) struct Registration {
    pub(super) state: State,
    pub(super) command: PathBuf,
    pub(super) on_path: bool,
}

pub(super) fn command_name() -> String {
    format!("{CLI_NAME}{}", env::consts::EXE_SUFFIX)
}

/// The native caller must authenticate this identity against the signed release first.
/// Only the adjacent CLI and the standard per-user destination are eligible.
pub(super) fn register_bundled_cli(expected: CliIdentity) -> Result<Registration> {
    let bundle = env::current_exe()?.with_file_name(command_name());
    #[cfg(windows)]
    let bin = standard_windows_bin()?;
    #[cfg(not(windows))]
    let bin = user_bin(&dirs::home_dir().context("Missing home directory")?);
    let path = env::var_os("PATH").context("Cannot check command conflicts without PATH")?;
    register_in(&bundle, &bin, env::split_paths(&path), expected)
}

#[cfg(windows)]
pub(crate) fn standard_windows_bin() -> Result<PathBuf> {
    let base = dirs::data_local_dir().context("Missing local application directory")?;
    let bin = user_bin(&base);
    let _ = windows_disk(&bin)?;
    Ok(bin)
}

/// A point-in-time observation for the coordinator, not authorization to replace anything.
/// Only the fixed per-user command can qualify, regardless of what PATH would execute.
#[cfg(windows)]
#[allow(dead_code)] // Consumed by the Windows coordinator when integrated.
pub(crate) fn preflight_windows_owner(command: &Path) -> Result<OwnedInstallation> {
    preflight_windows_owner_in(&standard_windows_bin()?, command)
}

#[cfg(windows)]
fn preflight_windows_owner_in(bin: &Path, command: &Path) -> Result<OwnedInstallation> {
    exact_windows_command(bin, command)?;
    let _parents = pin_windows_directory(bin, false)?.context("No standard CLI directory")?;
    // Refuse sibling shims, but don't search any external PATH locations.
    check_path(bin, std::iter::empty())?;
    inspect_install(bin)?.context("No owned CLI at the standard per-user installation")
}

/// Claim the running, standard-path CLI after explicit user request. The fixed
/// official tag must authenticate this build; a checksum-only installer is not proof.
#[cfg(windows)]
pub(crate) fn claim_standalone() -> Result<()> {
    let bin = standard_windows_bin()?;
    let command = env::current_exe()?;
    claim_standalone_in(&bin, &command, || {
        let proof = super::cli_release_check::fetch_exact_release(env!("CARGO_PKG_VERSION"))
            .context(
                "No verifiable signed release for this CLI; use its original installation channel",
            )?;
        let asset = proof.asset();
        Ok((
            CliIdentity {
                product: format!("{APP_IDENTIFIER}.cli"),
                target: asset.target.clone(),
                version: proof.version().to_owned(),
                binary_sha256: asset.binary_sha256.clone(),
            },
            asset.binary_size,
        ))
    })
}

#[cfg(windows)]
fn claim_standalone_in(
    bin: &Path,
    command: &Path,
    authenticate: impl FnOnce() -> Result<(CliIdentity, u64)>,
) -> Result<()> {
    let expected = exact_windows_command(bin, command)?;
    let _parents = pin_windows_directory(bin, false)?.context("No standard CLI directory")?;
    require_unclaimed_bin(bin)?;
    let installed = open_file(&expected, MAX_BINARY)?.context("Missing standard CLI executable")?;
    let (identity, binary_size) = authenticate()?;
    validate_identity(&identity)?;
    ensure!(
        identity.version == env!("CARGO_PKG_VERSION")
            && (1..=MAX_BINARY).contains(&binary_size)
            && installed.metadata()?.len() == binary_size,
        "The installed CLI does not match the signed current version or size"
    );
    let mut hash = Sha256::new();
    let size = std::io::copy(&mut (&installed).take(binary_size + 1), &mut hash)?;
    ensure!(
        size == binary_size && hex::encode(hash.finalize()) == identity.binary_sha256,
        "The installed CLI does not match the signed release; use its original installation channel"
    );
    let receipt = encode_receipt(Owner::Standalone, &identity)?;
    // Detect transaction files and shims added during verification. Even if a
    // receipt arrives after this scan, publication never replaces it.
    require_unclaimed_bin(bin)?;
    publish(bin, &bin.join(RECEIPT), &receipt, false)
}

#[cfg(windows)]
fn require_unclaimed_bin(bin: &Path) -> Result<()> {
    let name = command_name();
    for entry in fs::read_dir(bin)? {
        ensure!(
            entry?.file_name() == std::ffi::OsStr::new(&name),
            "The CLI directory is not unclaimed and clean; use its original installation channel"
        );
    }
    Ok(())
}

#[cfg(windows)]
fn exact_windows_command(bin: &Path, command: &Path) -> Result<PathBuf> {
    let expected = bin.join(command_name());
    let (expected_drive, expected_components) = windows_disk(&expected)?;
    let (actual_drive, actual_components) = windows_disk(command)?;
    // Ignore only the optional Win32 verbatim-disk prefix. On case-sensitive NTFS
    // directories a differently cased name need not refer to the same file.
    ensure!(
        expected_drive == actual_drive && expected_components.eq(actual_components),
        "CLI command is outside the exact standard per-user installation"
    );
    Ok(expected)
}

#[cfg(windows)]
fn windows_disk(path: &Path) -> Result<(u8, Components<'_>)> {
    let mut components = path.components();
    ensure!(path.is_absolute(), "Expected an absolute local CLI path");
    let Some(Component::Prefix(prefix)) = components.next() else {
        anyhow::bail!("Expected a local drive for the CLI path");
    };
    match prefix.kind() {
        Prefix::Disk(drive) | Prefix::VerbatimDisk(drive) => Ok((drive, components)),
        _ => anyhow::bail!("Unsupported local CLI path"),
    }
}

#[cfg(windows)]
fn pin_windows_directory(path: &Path, create: bool) -> Result<Option<Vec<File>>> {
    let _ = windows_disk(path)?;
    let mut current = PathBuf::new();
    let mut pinned = Vec::new();
    for part in path.components() {
        current.push(part);
        match part {
            Component::Prefix(_) | Component::RootDir => continue,
            Component::Normal(name) => {
                let name = name.to_string_lossy();
                ensure!(
                    !name.contains(':') && !name.ends_with([' ', '.']),
                    "Ambiguous CLI directory"
                );
            }
            _ => anyhow::bail!("Unsupported CLI directory"),
        }
        // Keep each ancestor from being renamed while opening the next component.
        let mut options = OpenOptions::new();
        options
            .access_mode(0x81) // FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES participates in sharing
            .share_mode(3) // FILE_SHARE_READ | FILE_SHARE_WRITE (no FILE_SHARE_DELETE)
            .custom_flags(OPEN_REPARSE_POINT | BACKUP_SEMANTICS);
        let dir = match options.open(&current) {
            Err(error) if error.kind() == ErrorKind::NotFound => {
                if !create {
                    return Ok(None);
                }
                match fs::create_dir(&current) {
                    Ok(()) => (),
                    Err(error) if error.kind() == ErrorKind::AlreadyExists => (),
                    Err(error) => {
                        return Err(error)
                            .with_context(|| format!("Create CLI directory {current:?}"))
                    }
                }
                // A late arrival may have reserved this name. Verify it before using it.
                options.open(&current)
            }
            result => result,
        }
        .with_context(|| format!("Open CLI directory {current:?}"))?;
        let meta = dir.metadata()?;
        ensure!(
            meta.is_dir() && meta.file_attributes() & REPARSE_POINT == 0,
            "Redirected or invalid CLI directory"
        );
        pinned.push(dir);
    }
    ensure!(!pinned.is_empty(), "A drive root cannot own a CLI");
    Ok(Some(pinned))
}

fn user_bin(base: &Path) -> PathBuf {
    #[cfg(windows)]
    let subdir = super::config::PRODUCT_NAME;
    #[cfg(not(windows))]
    let subdir = ".local";
    base.join(subdir).join("bin")
}

pub(super) fn metadata(path: &Path) -> Result<Option<fs::Metadata>> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("Inspect {path:?}")),
    };
    #[cfg(windows)]
    {
        ensure!(
            meta.file_attributes() & REPARSE_POINT == 0,
            "CLI path is redirected"
        );
    }
    ensure!(!meta.is_symlink(), "CLI path is redirected");
    Ok(Some(meta))
}

pub(super) fn check_directory(path: &Path) -> Result<()> {
    ensure!(path.is_absolute(), "Expected an absolute directory");
    let mut current = PathBuf::new();
    for part in path.components() {
        ensure!(part != Component::ParentDir, "Unexpected parent traversal");
        current.push(part);
        if let Component::Normal(_) = part {
            if let Some(meta) = metadata(&current)? {
                ensure!(meta.is_dir(), "Not a CLI directory");
            }
        }
    }
    Ok(())
}

fn open_file(path: &Path, limit: u64) -> Result<Option<File>> {
    #[cfg(not(windows))]
    {
        let Some(meta) = metadata(path)? else {
            return Ok(None);
        };
        ensure!(meta.is_file(), "Invalid CLI file");
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    options
        .share_mode(1) // FILE_SHARE_READ (no writes or replacement while reading)
        .custom_flags(OPEN_REPARSE_POINT);
    let file = match options.open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).with_context(|| format!("Open CLI file {path:?}")),
    };
    let meta = file.metadata()?;
    #[cfg(windows)]
    ensure!(
        meta.file_attributes() & REPARSE_POINT == 0,
        "CLI file is redirected"
    );
    ensure!(
        meta.is_file() && (1..=limit).contains(&meta.len()),
        "Invalid CLI file"
    );
    Ok(Some(file))
}

fn read_file(file: &File, limit: u64) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes)?;
    ensure!(
        (1..=limit).contains(&(bytes.len() as u64)),
        "Invalid CLI file size"
    );
    Ok(bytes)
}

fn validate_identity(identity: &CliIdentity) -> Result<()> {
    ensure!(
        identity.product == format!("{APP_IDENTIFIER}.cli")
            && identity.target == tauri::utils::platform::target_triple()?,
        "Invalid CLI receipt product or platform"
    );
    ensure!(
        version(&identity.version)?
            .iter()
            .all(|&n| n < (1u64 << 53)),
        "Unsupported CLI receipt version"
    );
    ensure!(
        identity.binary_sha256.len() == 64
            && identity
                .binary_sha256
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
        "Invalid CLI receipt SHA-256"
    );
    Ok(())
}

pub(crate) fn decode_receipt(bytes: &[u8]) -> Result<Receipt> {
    ensure!(
        (1..=MAX_RECEIPT).contains(&(bytes.len() as u64)),
        "Invalid CLI receipt size"
    );
    let record: Receipt = serde_json::from_slice(bytes).context("Invalid CLI ownership receipt")?;
    ensure!(
        record.schema == RECEIPT_SCHEMA,
        "Unknown CLI ownership receipt"
    );
    validate_identity(&record.identity)?;
    Ok(record)
}

fn encode_receipt(owner: Owner, identity: &CliIdentity) -> Result<Vec<u8>> {
    validate_identity(identity)?;
    Ok(serde_json::to_vec(&Receipt {
        schema: RECEIPT_SCHEMA,
        owner,
        identity: identity.clone(),
    })?)
}

// Caller has checked the directory and, on Windows, pinned all existing ancestors.
fn inspect_install(bin: &Path) -> Result<Option<OwnedInstallation>> {
    let command = open_file(&bin.join(command_name()), MAX_BINARY)?;
    let receipt = open_file(&bin.join(RECEIPT), MAX_RECEIPT)?;
    match (command, receipt) {
        (None, None) => Ok(None),
        (Some(command), Some(receipt)) => {
            let receipt_bytes = read_file(&receipt, MAX_RECEIPT)?;
            let record = decode_receipt(&receipt_bytes)?;
            let mut hash = Sha256::new();
            let size = std::io::copy(&mut (&command).take(MAX_BINARY + 1), &mut hash)?;
            ensure!(
                (1..=MAX_BINARY).contains(&size)
                    && hex::encode(hash.finalize()) == record.identity.binary_sha256,
                "Existing CLI changed"
            );
            Ok(Some(OwnedInstallation {
                receipt: record,
                receipt_bytes,
            }))
        }
        _ => anyhow::bail!("Unowned CLI command or incomplete registration"),
    }
}

pub(super) fn version(value: &str) -> Result<[u64; 3]> {
    let mut parts = value.split('.');
    let mut result = [0; 3];
    for component in &mut result {
        let raw = parts.next().context("Incomplete CLI version")?;
        *component = raw.parse().context("Invalid CLI version")?;
        ensure!(raw == component.to_string(), "Noncanonical CLI version");
    }
    ensure!(parts.next().is_none(), "Invalid CLI version");
    Ok(result)
}

fn check_path(bin: &Path, paths: impl Iterator<Item = PathBuf>) -> Result<bool> {
    let mut on_path = false;
    #[cfg(windows)]
    let suffixes = [".exe", ".com", ".cmd", ".bat", ".ps1", ""];
    #[cfg(not(windows))]
    let suffixes = [""];
    for (dir, from_path) in paths
        .map(|dir| (dir, true))
        .chain([(bin.to_path_buf(), false)])
    {
        let same =
            dir == bin || (cfg!(windows) && dir.as_os_str().eq_ignore_ascii_case(bin.as_os_str()));
        for suffix in suffixes {
            if same && suffix == env::consts::EXE_SUFFIX {
                continue;
            }
            let path = dir.join(format!("{CLI_NAME}{suffix}"));
            ensure!(
                metadata(&path)?.is_none(),
                "Conflicting CLI command: {path:?}"
            );
        }
        on_path |= same && from_path;
    }
    Ok(on_path)
}

// A hard link publishes the complete file only if the final name is still free.
// No rename/copy fallback: those could replace a command created after preflight.
fn publish(bin: &Path, destination: &Path, bytes: &[u8], executable: bool) -> Result<()> {
    let stage = bin.join(format!(".skilldo-{}.tmp", uuid::Uuid::new_v4()));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(if executable { 0o700 } else { 0o600 });
    }
    #[cfg(not(unix))]
    let _ = executable;
    let mut file = options.open(&stage)?;
    let result = (|| -> Result<()> {
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        fs::hard_link(&stage, destination).context("Publish CLI without replacing existing files")
    })();
    let _ = fs::remove_file(stage);
    result
}

#[cfg(test)]
pub(super) fn register(
    source: &Path,
    base: &Path,
    paths: impl Iterator<Item = PathBuf>,
    expected: CliIdentity,
) -> Result<Registration> {
    register_in(source, &user_bin(base), paths, expected)
}

fn register_in(
    source: &Path,
    bin: &Path,
    paths: impl Iterator<Item = PathBuf>,
    expected: CliIdentity,
) -> Result<Registration> {
    validate_identity(&expected)?;
    ensure!(
        expected.version == env!("CARGO_PKG_VERSION"),
        "Companion identity does not match this desktop"
    );
    let bundled_version = version(&expected.version)?;
    let command = bin.join(command_name());
    let receipt = bin.join(RECEIPT);
    check_directory(bin)?;
    let source_parent = source.parent().context("Missing CLI bundle directory")?;
    check_directory(source_parent)?;
    let on_path = check_path(bin, paths)?;
    #[cfg(windows)]
    let _source_parents =
        pin_windows_directory(source_parent, false)?.context("Missing CLI bundle directory")?;
    let bundle = open_file(source, MAX_BINARY)?.context("Missing bundled CLI")?;
    let bytes = read_file(&bundle, MAX_BINARY).context("Read bundled CLI")?;
    ensure!(
        hex::encode(Sha256::digest(&bytes)) == expected.binary_sha256,
        "Bundled CLI digest mismatch"
    );
    #[cfg(windows)]
    let parents = pin_windows_directory(bin, false)?;
    #[cfg(windows)]
    let installed = if parents.is_some() {
        inspect_install(bin)?
    } else {
        None
    };
    #[cfg(not(windows))]
    let installed = inspect_install(bin)?;

    let state = match installed {
        None => {
            let json = encode_receipt(Owner::Desktop, &expected)?;
            #[cfg(windows)]
            let _parents = pin_windows_directory(bin, true)?.context("Missing CLI directory")?;
            #[cfg(not(windows))]
            {
                fs::create_dir_all(bin)?;
                check_directory(bin)?;
            }
            ensure!(inspect_install(bin)?.is_none(), "CLI already exists");
            publish(bin, &command, &bytes, true)?;
            // An interrupted registration without its receipt stays unowned, never adopted.
            publish(bin, &receipt, &json, false)?;
            State::Installed
        }
        Some(owned) => {
            ensure!(
                owned.receipt.owner == Owner::Desktop,
                "Existing CLI not owned by this desktop"
            );
            let old = owned.receipt.identity;
            match version(&old.version)?.cmp(&bundled_version) {
                std::cmp::Ordering::Less => State::NeedsUpdate,
                std::cmp::Ordering::Greater => State::Newer,
                std::cmp::Ordering::Equal => {
                    ensure!(
                        old.binary_sha256 == expected.binary_sha256,
                        "Same-version CLI conflict"
                    );
                    State::Current
                }
            }
        }
    };
    Ok(Registration {
        state,
        command,
        on_path,
    })
}

#[cfg(test)]
#[path = "tests/companion_cli.rs"]
mod tests;
