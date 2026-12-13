//! Windows on-disk preparation and reconciliation for an owned CLI install.
//! Intended as a child of cli_binary_switch so the directory and artifact policy is shared.
use std::io::Write;
use std::os::windows::{io::AsRawHandle, process::CommandExt};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{ensure, Context, Result};
use serde::Deserialize;

use super::{
    fs, pin_directory, switch_cli, verify, ApprovedSwitch, Digest, File, MetadataExt, OpenOptions,
    OpenOptionsExt, Path, Read, Sha256, APP_IDENTIFIER, CLI_NAME, MAX_BINARY, OPEN_REPARSE_POINT,
    OWNER_FILE, PREVIOUS, REPARSE_POINT, STAGED,
};
use crate::core::cli_update_journal::{
    decide_recovery, ContentHash, Evidence, Observation, PreviousHashes, RecoveryDecision,
    StopReason, UpdatePlan,
};
use crate::core::cli_update_manifest::VerifiedManifest;
use crate::core::cli_update_ticket::{
    decode_ticket, ExpectedTicket, Owner, ReleaseProof, Ticket, VerifiedTicket,
};
use crate::core::companion_cli::CliIdentity;

const TICKET: &str = ".skilldo-cli.update-ticket";
const TICKET_PENDING: &str = ".skilldo-cli.update-ticket.write";
const STAGE_PENDING: &str = ".skilldo-cli.next.write";
const RECEIPT_PENDING: &str = ".skilldo-cli.receipt.write";
const MAX_TICKET_BYTES: u64 = 512 * 1024;
const MAX_RECEIPT_BYTES: u64 = 4096;
const FILE_SHARE_READ: u32 = 1;
const GENERIC_READ: u32 = 0x8000_0000;
const DELETE: u32 = 0x0001_0000;
const FILE_ATTRIBUTE_READONLY: u32 = 1;
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const FILE_STANDARD_INFO: i32 = 1;
const FILE_DISPOSITION_INFO: i32 = 4;

#[repr(C)]
#[derive(Default)]
struct StandardInfo {
    allocation_size: i64,
    end_of_file: i64,
    number_of_links: u32,
    delete_pending: u8,
    directory: u8,
}

#[link(name = "kernel32")]
extern "system" {
    fn GetFileInformationByHandleEx(
        file: std::os::windows::io::RawHandle,
        class: i32,
        info: *mut std::ffi::c_void,
        size: u32,
    ) -> i32;
    fn SetFileInformationByHandle(
        file: std::os::windows::io::RawHandle,
        class: i32,
        info: *const std::ffi::c_void,
        size: u32,
    ) -> i32;
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InstalledReceipt {
    schema: u8,
    owner: Owner,
    identity: CliIdentity,
}

fn digest(bytes: &[u8]) -> ContentHash {
    Sha256::digest(bytes).into()
}

fn parse_hash(hex_value: &str) -> Result<ContentHash> {
    let mut result = [0; 32];
    hex::decode_to_slice(hex_value, &mut result).context("Invalid verified ticket hash")?;
    Ok(result)
}

fn plan(ticket: &Ticket, evidence: &[u8]) -> Result<UpdatePlan> {
    let target = format!("{}-pc-windows-msvc", std::env::consts::ARCH);
    ensure!(ticket.target == target, "Wrong local CLI update platform");
    Ok(UpdatePlan {
        original: parse_hash(&ticket.original.binary_sha256)?,
        replacement: parse_hash(&ticket.replacement.binary_sha256)?,
        old_receipt: parse_hash(&ticket.original.receipt_sha256)?,
        new_receipt: parse_hash(&ticket.replacement.receipt_sha256)?,
        recovery: digest(evidence),
    })
}

fn absent(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).context("Cannot inspect CLI update path"),
        Ok(_) => anyhow::bail!("CLI update path already occupied"),
    }
}

fn open_owned_read(path: &Path, limit: u64, shares: u32) -> Result<Option<File>> {
    let file = match OpenOptions::new()
        .read(true)
        .share_mode(shares)
        .custom_flags(OPEN_REPARSE_POINT)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).context("Cannot read CLI update file"),
    };
    let meta = file.metadata()?;
    ensure!(
        meta.is_file()
            && meta.file_attributes() & REPARSE_POINT == 0
            && (1..=limit).contains(&meta.len()),
        "Invalid or redirected CLI update file"
    );
    Ok(Some(file))
}

fn read_bounded(file: &File, limit: u64) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes)?;
    ensure!(
        (1..=limit).contains(&(bytes.len() as u64)),
        "CLI update file exceeds the expected size"
    );
    Ok(bytes)
}

fn validate_receipt(bytes: &[u8], ticket: &Ticket, proof: &ReleaseProof) -> Result<()> {
    let receipt: InstalledReceipt = serde_json::from_slice(bytes)
        .map_err(|_| anyhow::anyhow!("Malformed CLI ownership receipt"))?;
    ensure!(
        receipt.schema == 1
            && receipt.owner == ticket.owner
            && receipt.identity.product == format!("{APP_IDENTIFIER}.cli")
            && receipt.identity.target == ticket.target
            && receipt.identity.version == proof.version
            && receipt.identity.binary_sha256 == proof.binary_sha256
            && digest(bytes) == parse_hash(&proof.receipt_sha256)?,
        "The CLI ownership receipt does not match the signed release and approved owner"
    );
    Ok(())
}

fn publish_new(dir: &Path, name: &str, pending: &str, bytes: &[u8]) -> Result<()> {
    let staging = dir.join(pending);
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .share_mode(0)
        .custom_flags(OPEN_REPARSE_POINT)
        .open(&staging)
        .context("Cannot reserve the CLI update write slot")?;
    let wrote = file.write_all(bytes).and_then(|_| file.sync_all());
    drop(file);
    let result = wrote
        .context("Cannot persist complete CLI update file")
        .and_then(|_| {
            fs::hard_link(&staging, dir.join(name))
                .context("Cannot publish CLI update file without replacing an existing path")
        });
    // This path was exclusively created by this call. Unknown slots are never deleted.
    let removed = fs::remove_file(staging).context("Cannot release the CLI update write slot");
    result.and(removed)
}

/// Test the fixed existing A and receipt permissions before staging a desktop update.
/// This is only a no-write preflight; promotion repeats its own guarded checks.
pub(in crate::core) fn check_desktop_switch_ready(directory: &Path) -> Result<()> {
    let _parents = pin_directory(directory)?;
    let receipt = super::exclusive(&directory.join(OWNER_FILE), MAX_RECEIPT_BYTES)?;
    let active = super::exclusive(&directory.join(format!("{CLI_NAME}.exe")), MAX_BINARY)?;
    ensure_unaliased(&receipt)?;
    ensure_unaliased(&active)
}

/// Read and exercise only a pinned publisher-verified B from the installed bundle,
/// before altering the existing CLI. The child only runs the read-only --version.
pub(in crate::core) fn read_and_probe_desktop_payload(
    source: &Path,
    size: u64,
    hash: ContentHash,
) -> Result<Vec<u8>> {
    let _parents = pin_directory(source.parent().context("Missing CLI bundle directory")?)?;
    let file = open_owned_read(source, MAX_BINARY, FILE_SHARE_READ)?
        .context("Cannot read the bundled desktop CLI")?;
    let bytes = read_bounded(&file, MAX_BINARY)?;
    ensure!(
        bytes.len() as u64 == size && digest(&bytes) == hash,
        "Bundled desktop CLI differs from its verified release"
    );
    ensure!(
        probe_startup(source, "--version", Duration::from_secs(5))?,
        "Bundled desktop CLI did not start; the original was not changed"
    );
    Ok(bytes)
}

/// Preparation only. The caller must derive the exact private per-user installation
/// directory from its trusted installation channel, never from input or PATH.
pub(crate) fn prepare(
    directory: &Path,
    signed: &VerifiedTicket,
    replacement: &[u8],
) -> Result<RecoveryDecision> {
    let _parents = pin_directory(directory)?;
    for name in [
        TICKET,
        STAGED,
        PREVIOUS,
        TICKET_PENDING,
        STAGE_PENDING,
        RECEIPT_PENDING,
    ] {
        absent(&directory.join(name))?;
    }

    let ticket = signed.ticket();
    let raw = signed.encode()?;
    let plan = plan(ticket, &raw)?;
    ensure!(
        (1..=MAX_BINARY).contains(&(replacement.len() as u64))
            && digest(replacement) == plan.replacement,
        "Unverified CLI replacement bytes"
    );

    // This read-only exclusive receipt handle serializes cooperating preparers.
    let receipt = open_owned_read(&directory.join(OWNER_FILE), MAX_RECEIPT_BYTES, 0)?
        .context("Missing owned CLI receipt")?;
    let receipt_bytes = read_bounded(&receipt, MAX_RECEIPT_BYTES)?;
    validate_receipt(&receipt_bytes, ticket, &ticket.original)?;
    let mut current = open_owned_read(&directory.join(format!("{CLI_NAME}.exe")), MAX_BINARY, 1)?
        .context("Missing original CLI binary")?;
    verify(&mut current, &plan.original)
        .context("The installed CLI no longer matches the ticket")?;

    // Publish the signed evidence first. Loss of power before the stage is published
    // leaves a ticket with MissingStage, not a permission to retry or delete anything.
    publish_new(directory, TICKET, TICKET_PENDING, &raw)?;
    publish_new(directory, STAGED, STAGE_PENDING, replacement)?;
    Ok(RecoveryDecision::AwaitSwitchApproval)
}

fn file_hash(path: &Path, limit: u64) -> Result<Option<ContentHash>> {
    let Some(file) = open_owned_read(path, limit, 1)? else {
        return Ok(None);
    };
    let mut hash = Sha256::new();
    let len = std::io::copy(&mut file.take(limit + 1), &mut hash)?;
    ensure!((1..=limit).contains(&len), "Invalid CLI update file length");
    Ok(Some(hash.finalize().into()))
}

fn evidence<T>(read: Result<Option<T>>) -> Evidence<T> {
    match read {
        Ok(Some(hash)) => Evidence::Present(hash),
        Ok(None) => Evidence::Missing,
        Err(_) => Evidence::Unknown,
    }
}

fn receipt_evidence(directory: &Path, ticket: &Ticket) -> Result<Option<ContentHash>> {
    let Some(receipt) = open_owned_read(&directory.join(OWNER_FILE), MAX_RECEIPT_BYTES, 1)? else {
        return Ok(None);
    };
    let bytes = read_bounded(&receipt, MAX_RECEIPT_BYTES)?;
    if validate_receipt(&bytes, ticket, &ticket.original).is_err() {
        validate_receipt(&bytes, ticket, &ticket.replacement)?;
    }
    Ok(Some(digest(&bytes)))
}

struct AuthorizedTransaction<'a> {
    directory: &'a Path,
    ticket: VerifiedTicket,
    plan: UpdatePlan,
    _parents: Vec<File>,
    _ticket_file: File,
}

impl<'a> AuthorizedTransaction<'a> {
    #[cfg(test)]
    fn reopen(
        directory: &'a Path,
        expected: &ExpectedTicket<'_>,
        authenticate: impl FnMut(&[u8], &str, &str) -> Result<VerifiedManifest>,
    ) -> Result<Self> {
        Self::reopen_bound(directory, expected, None, authenticate)
    }

    fn reopen_bound(
        directory: &'a Path,
        expected: &ExpectedTicket<'_>,
        expected_raw_hash: Option<ContentHash>,
        authenticate: impl FnMut(&[u8], &str, &str) -> Result<VerifiedManifest>,
    ) -> Result<Self> {
        let parents = pin_directory(directory)?;
        for pending in [TICKET_PENDING, STAGE_PENDING] {
            absent(&directory.join(pending))?;
        }
        let file = open_owned_read(&directory.join(TICKET), MAX_TICKET_BYTES, 1)?
            .context("No safely published CLI update ticket")?;
        ensure_unaliased(&file)?;
        let raw = read_bounded(&file, MAX_TICKET_BYTES)?;
        if let Some(hash) = expected_raw_hash {
            ensure!(
                digest(&raw) == hash,
                "Disk ticket hash does not match approved CLI handoff"
            );
        }
        let ticket = decode_ticket(&raw, expected, authenticate)?;
        ensure!(
            ticket.encode()? == raw,
            "CLI update ticket is not canonical"
        );
        let plan = plan(ticket.ticket(), &raw)?;
        Ok(Self {
            directory,
            ticket,
            plan,
            _parents: parents,
            _ticket_file: file,
        })
    }

    fn observe(&self, healthy_replacement: Option<ContentHash>) -> RecoveryDecision {
        let directory = self.directory;
        let previous = file_hash(&directory.join(PREVIOUS), MAX_BINARY).map(|previous| {
            previous.map(|payload| PreviousHashes {
                payload,
                recovery: self.plan.recovery,
            })
        });
        let observation = Observation {
            current: evidence(file_hash(
                &directory.join(format!("{CLI_NAME}.exe")),
                MAX_BINARY,
            )),
            stage: evidence(file_hash(&directory.join(STAGED), MAX_BINARY)),
            previous: evidence(previous),
            receipt: evidence(receipt_evidence(directory, self.ticket.ticket())),
            replacement_healthy: healthy_replacement == Some(self.plan.replacement),
        };
        decide_recovery(&self.plan, &observation)
    }

    fn verify_pending_receipt(&self) -> Result<bool> {
        let Some(file) =
            open_owned_read(&self.directory.join(RECEIPT_PENDING), MAX_RECEIPT_BYTES, 1)?
        else {
            return Ok(false);
        };
        ensure_unaliased(&file)?;
        let ticket = self.ticket.ticket();
        validate_receipt(
            &read_bounded(&file, MAX_RECEIPT_BYTES)?,
            ticket,
            &ticket.replacement,
        )
        .context("Unrecognized pending CLI receipt; left untouched")?;
        Ok(true)
    }
}

pub(crate) struct ResumeSnapshot {
    pub(crate) ticket: Vec<u8>,
    pub(crate) receipt: Vec<u8>,
}

/// Read one bounded and pinned pair for the recovery coordinator to authenticate.
/// This snapshot identifies no owner, grants no approval, and may be stale after
/// return. All mutating recovery steps must reopen and compare approved evidence.
pub(crate) fn snapshot_resume(directory: &Path) -> Result<Option<ResumeSnapshot>> {
    let _parents = pin_directory(directory)?;
    // Like cleanup, pin the active ownership receipt before inspecting the ticket.
    // Other cooperating writers cannot publish while this read pin is held.
    let receipt_path = directory.join(OWNER_FILE);
    let receipt = open_owned_read(&receipt_path, MAX_RECEIPT_BYTES, FILE_SHARE_READ)?;
    if let Some(file) = &receipt {
        ensure_unaliased(file)?;
    } else {
        absent(&receipt_path)?;
    }
    for slot in [TICKET_PENDING, STAGE_PENDING] {
        absent(&directory.join(slot))?;
    }
    let ticket_path = directory.join(TICKET);
    let Some(ticket) = open_owned_read(&ticket_path, MAX_TICKET_BYTES, FILE_SHARE_READ)? else {
        for path in [
            &ticket_path,
            &directory.join(STAGED),
            &directory.join(PREVIOUS),
            &directory.join(RECEIPT_PENDING),
        ] {
            absent(path)?;
        }
        return Ok(None);
    };
    ensure_unaliased(&ticket)?;
    let receipt = receipt.context("Missing owned CLI receipt for the observed ticket")?;
    // A pending receipt is resolved only by independently authenticated
    // inspection and reconciliation; do not accept it as the installed receipt.
    Ok(Some(ResumeSnapshot {
        ticket: read_bounded(&ticket, MAX_TICKET_BYTES)?,
        receipt: read_bounded(&receipt, MAX_RECEIPT_BYTES)?,
    }))
}

/// Read and authenticate the canonical disk ticket for an independently approved
/// handoff. The coordinator must supply the fixed private directory, expectations,
/// and raw hash from its authenticated outer channel, not from this disk ticket.
pub(crate) fn read_bound_ticket(
    directory: &Path,
    expected: &ExpectedTicket<'_>,
    expected_raw_hash: ContentHash,
    authenticate: impl FnMut(&[u8], &str, &str) -> Result<VerifiedManifest>,
) -> Result<VerifiedTicket> {
    Ok(AuthorizedTransaction::reopen_bound(
        directory,
        expected,
        Some(expected_raw_hash),
        authenticate,
    )?
    .ticket)
}

/// Reread evidence and reauthenticate both manifests, but do not act on the result.
/// A health result names the exact executable it checked, never just a version.
#[cfg(test)]
pub(crate) fn inspect(
    directory: &Path,
    expected: &ExpectedTicket<'_>,
    healthy_replacement: Option<ContentHash>,
    authenticate: impl FnMut(&[u8], &str, &str) -> Result<VerifiedManifest>,
) -> Result<RecoveryDecision> {
    let tx = AuthorizedTransaction::reopen(directory, expected, authenticate)?;
    let decision = tx.observe(healthy_replacement);
    if tx.verify_pending_receipt()? {
        ensure!(
            decision == RecoveryDecision::RecordReceipt,
            "Pending CLI receipt is inconsistent with the observed transaction"
        );
    }
    Ok(decision)
}

#[cfg(test)]
pub(crate) fn switch_confirmed(
    directory: &Path,
    expected: &ExpectedTicket<'_>,
    authenticate: impl FnMut(&[u8], &str, &str) -> Result<VerifiedManifest>,
) -> Result<RecoveryDecision> {
    let tx = AuthorizedTransaction::reopen(directory, expected, authenticate)?;
    switch_confirmed_inner(tx)
}

/// Call only after explicit execution approval for this transaction and installation.
/// Keep the exact approved ticket pinned for the entire switch.
pub(crate) fn switch_confirmed_bound(
    directory: &Path,
    expected: &ExpectedTicket<'_>,
    expected_raw_hash: ContentHash,
    authenticate: impl FnMut(&[u8], &str, &str) -> Result<VerifiedManifest>,
) -> Result<RecoveryDecision> {
    let tx = AuthorizedTransaction::reopen_bound(
        directory,
        expected,
        Some(expected_raw_hash),
        authenticate,
    )?;
    switch_confirmed_inner(tx)
}

fn switch_confirmed_inner(tx: AuthorizedTransaction<'_>) -> Result<RecoveryDecision> {
    absent(&tx.directory.join(RECEIPT_PENDING))?;
    ensure!(
        tx.observe(None) == RecoveryDecision::AwaitSwitchApproval,
        "CLI transaction is not prepared for a switch"
    );
    let owner = match tx.ticket.ticket().owner {
        Owner::Desktop => "desktop",
        Owner::Standalone => "standalone",
    };
    let _pending = switch_cli(&ApprovedSwitch {
        directory: tx.directory,
        owner,
        receipt_sha256: tx.plan.old_receipt,
        installed_sha256: tx.plan.original,
        staged_sha256: tx.plan.replacement,
    })
    .context("CLI switch did not confirm completion; inspect the existing transaction")?;
    ensure!(
        tx.observe(None) == RecoveryDecision::RecordReceipt,
        "CLI switched but its receipt state did not verify; inspect the existing transaction"
    );
    Ok(RecoveryDecision::RecordReceipt)
}

#[derive(Debug, Eq, PartialEq)]
#[must_use = "Only Recorded confirms that the new receipt was installed and verified"]
pub(crate) enum ReceiptCommit {
    Recorded,
    /// The atomic replace did not report success; re-inspect rather than re-switching B.
    PendingAtomicReplace,
    /// Atomic replace succeeded, but reading and verifying the final receipt did not.
    VerificationRequired,
}

#[cfg(test)]
pub(crate) fn record_receipt(
    directory: &Path,
    expected: &ExpectedTicket<'_>,
    replacement_receipt: &[u8],
    authenticate: impl FnMut(&[u8], &str, &str) -> Result<VerifiedManifest>,
) -> Result<ReceiptCommit> {
    let tx = AuthorizedTransaction::reopen(directory, expected, authenticate)?;
    record_receipt_inner(tx, replacement_receipt)
}

/// Read-only recognition of B already active with A's receipt. Unlike the
/// normal ownership preflight, matching the active hash to the *old* receipt
/// would reject this exact state. Both signed releases and the canonical ticket
/// are bound by the caller before this can reveal a recovery nonce.
pub(crate) fn verify_pending_receipt_bound(
    directory: &Path,
    expected: &ExpectedTicket<'_>,
    expected_raw_hash: ContentHash,
    authenticate: impl FnMut(&[u8], &str, &str) -> Result<VerifiedManifest>,
) -> Result<()> {
    let tx = AuthorizedTransaction::reopen_bound(
        directory,
        expected,
        Some(expected_raw_hash),
        authenticate,
    )?;
    ensure!(
        tx.observe(None) == RecoveryDecision::RecordReceipt,
        "No verifiable switched CLI awaiting its receipt"
    );
    let mut current = open_owned_read(
        &directory.join(format!("{CLI_NAME}.exe")),
        MAX_BINARY,
        FILE_SHARE_READ,
    )?
    .context("Missing active replacement CLI")?;
    let mut previous = open_owned_read(&directory.join(PREVIOUS), MAX_BINARY, FILE_SHARE_READ)?
        .context("Missing original CLI recovery copy")?;
    let receipt = open_owned_read(
        &directory.join(OWNER_FILE),
        MAX_RECEIPT_BYTES,
        FILE_SHARE_READ,
    )?
    .context("Missing original CLI receipt")?;
    ensure_unaliased(&current)?;
    ensure_unaliased(&previous)?;
    ensure_unaliased(&receipt)?;
    verify(&mut current, &tx.plan.replacement)?;
    verify(&mut previous, &tx.plan.original)?;
    validate_receipt(
        &read_bounded(&receipt, MAX_RECEIPT_BYTES)?,
        tx.ticket.ticket(),
        &tx.ticket.ticket().original,
    )?;
    absent(&directory.join(STAGED))?;
    tx.verify_pending_receipt()?;
    Ok(())
}

/// Record the exact approved receipt of an already switched installation.
/// Both approval and the receipt bytes come from the trusted coordinator,
/// not from a command line or the transaction files themselves.
pub(crate) fn record_receipt_bound(
    directory: &Path,
    expected: &ExpectedTicket<'_>,
    expected_raw_hash: ContentHash,
    replacement_receipt: &[u8],
    authenticate: impl FnMut(&[u8], &str, &str) -> Result<VerifiedManifest>,
) -> Result<ReceiptCommit> {
    let tx = AuthorizedTransaction::reopen_bound(
        directory,
        expected,
        Some(expected_raw_hash),
        authenticate,
    )?;
    record_receipt_inner(tx, replacement_receipt)
}

fn record_receipt_inner(
    tx: AuthorizedTransaction<'_>,
    replacement_receipt: &[u8],
) -> Result<ReceiptCommit> {
    let directory = tx.directory;
    let ticket = tx.ticket.ticket();
    ensure!(
        (1..=MAX_RECEIPT_BYTES).contains(&(replacement_receipt.len() as u64)),
        "Invalid replacement CLI receipt length"
    );
    validate_receipt(replacement_receipt, ticket, &ticket.replacement)?;
    ensure!(
        tx.observe(None) == RecoveryDecision::RecordReceipt,
        "CLI transaction does not require a new receipt"
    );

    // Keep both binary slots pinned against modification during receipt publication.
    let mut current = open_owned_read(&directory.join(format!("{CLI_NAME}.exe")), MAX_BINARY, 1)?
        .context("Missing replaced CLI")?;
    let mut previous = open_owned_read(&directory.join(PREVIOUS), MAX_BINARY, 1)?
        .context("Missing original CLI recovery file")?;
    ensure_unaliased(&current)?;
    ensure_unaliased(&previous)?;
    verify(&mut current, &tx.plan.replacement)?;
    verify(&mut previous, &tx.plan.original)?;
    let target = directory.join(OWNER_FILE);
    let old_receipt = open_owned_read(&target, MAX_RECEIPT_BYTES, 5)?
        .context("Missing original ownership receipt")?;
    ensure_unaliased(&old_receipt)?;
    validate_receipt(
        &read_bounded(&old_receipt, MAX_RECEIPT_BYTES)?,
        ticket,
        &ticket.original,
    )?;

    let pending = directory.join(RECEIPT_PENDING);
    if !tx.verify_pending_receipt()? {
        let mut stage = OpenOptions::new()
            .write(true)
            .create_new(true)
            .share_mode(0)
            .custom_flags(OPEN_REPARSE_POINT)
            .open(&pending)
            .context("Cannot reserve the CLI receipt write slot")?;
        stage.write_all(replacement_receipt)?;
        stage.sync_all()?;
    }
    let staged = open_owned_read(&pending, MAX_RECEIPT_BYTES, 5)?
        .context("Missing pending replacement receipt")?;
    ensure_unaliased(&staged)?;
    validate_receipt(
        &read_bounded(&staged, MAX_RECEIPT_BYTES)?,
        ticket,
        &ticket.replacement,
    )?;

    if fs::rename(&pending, &target).is_err() {
        return Ok(ReceiptCommit::PendingAtomicReplace);
    }
    drop((old_receipt, staged));
    let checked = receipt_evidence(directory, ticket);
    match checked {
        Ok(Some(digest)) if digest == tx.plan.new_receipt => Ok(ReceiptCommit::Recorded),
        _ => Ok(ReceiptCommit::VerificationRequired),
    }
}

fn ensure_unaliased(file: &File) -> Result<()> {
    let mut info = StandardInfo::default();
    // SAFETY: The handle remains open and info has the Windows FILE_STANDARD_INFO layout.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FILE_STANDARD_INFO,
            (&mut info as *mut StandardInfo).cast(),
            std::mem::size_of::<StandardInfo>() as u32,
        )
    };
    if ok == 0 {
        return Err(std::io::Error::last_os_error()).context("Cannot inspect CLI file links");
    }
    ensure!(
        info.number_of_links == 1 && info.delete_pending == 0 && info.directory == 0,
        "The CLI update file is aliased, pending deletion, or not a regular file"
    );
    Ok(())
}

fn open_for_cleanup(path: &Path, limit: u64) -> Result<Option<File>> {
    let file = match OpenOptions::new()
        .access_mode(GENERIC_READ | DELETE)
        .share_mode(0)
        .custom_flags(OPEN_REPARSE_POINT)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            absent(path)?;
            return Ok(None);
        }
        Err(error) => return Err(error).context("Cannot lock CLI cleanup file"),
    };
    let meta = file.metadata()?;
    ensure!(
        meta.is_file()
            && meta.file_attributes() & (REPARSE_POINT | FILE_ATTRIBUTE_READONLY) == 0
            && (1..=limit).contains(&meta.len()),
        "Invalid, protected or redirected CLI cleanup file"
    );
    ensure_unaliased(&file)?;
    Ok(Some(file))
}

fn locked_binary_evidence(file: &mut Option<File>) -> Result<Option<ContentHash>> {
    use std::io::Seek;
    let Some(file) = file else {
        return Ok(None);
    };
    file.rewind()?;
    let mut hash = Sha256::new();
    let len = std::io::copy(&mut file.take(MAX_BINARY + 1), &mut hash)?;
    ensure!(
        (1..=MAX_BINARY).contains(&len),
        "Invalid CLI cleanup file length"
    );
    Ok(Some(hash.finalize().into()))
}

fn delete_locked(file: File) -> Result<()> {
    ensure_unaliased(&file)?;
    let delete: u8 = 1; // FILE_DISPOSITION_INFO contains one Windows BOOLEAN.
                        // SAFETY: The live handle has DELETE access and the BOOLEAN has the required layout.
    let ok = unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle(),
            FILE_DISPOSITION_INFO,
            (&delete as *const u8).cast(),
            std::mem::size_of_val(&delete) as u32,
        )
    };
    if ok == 0 {
        return Err(std::io::Error::last_os_error())
            .context("Cannot delete locked CLI cleanup file");
    }
    drop(file);
    Ok(())
}

fn probe_startup(executable: &Path, arg: &str, timeout: Duration) -> Result<bool> {
    let started = Instant::now();
    let mut child = Command::new(executable)
        .arg(arg)
        .current_dir(
            executable
                .parent()
                .context("Missing CLI startup directory")?,
        )
        .env_clear()
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("Verified replacement CLI could not start")?;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status.success() && started.elapsed() <= timeout),
            Ok(None) if started.elapsed() < timeout => {
                std::thread::sleep(Duration::from_millis(20));
            }
            wait => {
                // Observe only this child process. Never kill another running CLI.
                // Kill can race a natural exit; waiting then collects either outcome.
                let killed = child.kill();
                if killed.is_ok() || child.try_wait()?.is_some() {
                    child
                        .wait()
                        .context("Cannot reap replacement CLI health probe")?;
                } else {
                    killed.context("Cannot stop replacement CLI health probe")?;
                }
                wait.context("Cannot observe replacement CLI health probe")?;
                return Ok(false);
            }
        }
    }
}

/// Retire recovery only when the coordinator has independently authorized this
/// exact private installation directory and authenticated the exact ticket.
/// A ticket recovered from disk alone is not approval. A failed startup check or
/// an unknown/blocked residue leaves recovery in place. An I/O error partway
/// through deletion retains the ticket so cleanup can be reverified and resumed.
#[cfg(test)]
pub(crate) fn cleanup_after_health(
    directory: &Path,
    approved: &VerifiedTicket,
) -> Result<RecoveryDecision> {
    cleanup_after_health_with(directory, approved, || Ok(()))
}

/// The recovery coordinator may retire its independently validated helper
/// after the health check and before the first transaction removal. The hook
/// must be idempotent and must not reopen pinned transaction files. A failed
/// hook retains the ticket and transaction scratch; no ticket means no hook.
pub(crate) fn cleanup_after_health_with(
    directory: &Path,
    approved: &VerifiedTicket,
    before_cleanup: impl FnOnce() -> Result<()>,
) -> Result<RecoveryDecision> {
    cleanup_with_probe_and_hook(
        directory,
        approved,
        |executable| {
            // --version exercises local process startup without opening the user database.
            probe_startup(executable, "--version", Duration::from_secs(5))
        },
        before_cleanup,
    )
}

#[cfg(test)]
fn cleanup_with_probe(
    directory: &Path,
    approved: &VerifiedTicket,
    probe: impl FnOnce(&Path) -> Result<bool>,
) -> Result<RecoveryDecision> {
    cleanup_with_probe_and_hook(directory, approved, probe, || Ok(()))
}

fn cleanup_with_probe_and_hook(
    directory: &Path,
    approved: &VerifiedTicket,
    probe: impl FnOnce(&Path) -> Result<bool>,
    before_cleanup: impl FnOnce() -> Result<()>,
) -> Result<RecoveryDecision> {
    let _parents = pin_directory(directory)?;
    let ticket = approved.ticket();
    let raw = approved.encode()?;
    let plan = plan(ticket, &raw)?;
    let receipt = open_owned_read(&directory.join(OWNER_FILE), MAX_RECEIPT_BYTES, 0)?
        .context("Missing owned CLI receipt during cleanup")?;
    ensure_unaliased(&receipt)?;
    let receipt_bytes = read_bounded(&receipt, MAX_RECEIPT_BYTES)?;
    let receipt_evidence = if validate_receipt(&receipt_bytes, ticket, &ticket.original).is_ok() {
        Evidence::Present(plan.old_receipt)
    } else if validate_receipt(&receipt_bytes, ticket, &ticket.replacement).is_ok() {
        Evidence::Present(plan.new_receipt)
    } else {
        Evidence::Unknown
    };
    let check_pending = || -> Result<()> {
        for name in [TICKET_PENDING, STAGE_PENDING, RECEIPT_PENDING] {
            absent(&directory.join(name))?;
        }
        Ok(())
    };
    check_pending()?;
    let ticket_file = open_for_cleanup(&directory.join(TICKET), MAX_TICKET_BYTES)?;
    if let Some(file) = &ticket_file {
        ensure!(
            read_bounded(file, MAX_TICKET_BYTES)? == raw,
            "Disk ticket does not match the independently approved transaction"
        );
    }
    let current_path = directory.join(format!("{CLI_NAME}.exe"));
    let mut current = open_owned_read(&current_path, MAX_BINARY, FILE_SHARE_READ)?;
    if let Some(file) = &current {
        ensure_unaliased(file)?;
    }
    let stage_path = directory.join(STAGED);
    let previous_path = directory.join(PREVIOUS);
    let mut stage = open_for_cleanup(&stage_path, MAX_BINARY)?;
    let mut previous = open_for_cleanup(&previous_path, MAX_BINARY)?;
    ensure!(
        ticket_file.is_some() || (stage.is_none() && previous.is_none()),
        "No authenticated disk ticket for the observed CLI cleanup files"
    );
    let mut observed = Observation {
        current: evidence(locked_binary_evidence(&mut current)),
        stage: evidence(locked_binary_evidence(&mut stage)),
        previous: evidence(locked_binary_evidence(&mut previous).map(|hash| {
            hash.map(|payload| PreviousHashes {
                payload,
                recovery: plan.recovery,
            })
        })),
        receipt: receipt_evidence,
        replacement_healthy: false,
    };
    let decision = decide_recovery(&plan, &observed);
    if decision != RecoveryDecision::Stop(StopReason::UnverifiedReplacementHealth) {
        return Ok(decision);
    }
    if !probe(&current_path)? {
        return Ok(decision);
    }
    let active = current
        .as_mut()
        .context("Verified CLI disappeared during startup")?;
    ensure_unaliased(active)?;
    verify(active, &plan.replacement)?;
    // Present files were pinned without write/delete sharing for the whole probe.
    // Missing names can still be created, so recheck them before any deletion.
    let check_slots = || -> Result<()> {
        check_pending()?;
        for (path, file) in [(&stage_path, &stage), (&previous_path, &previous)] {
            match file {
                Some(file) => ensure_unaliased(file)?,
                None => absent(path)?,
            }
        }
        if let Some(file) = &ticket_file {
            ensure_unaliased(file)?;
        } else {
            absent(&directory.join(TICKET))?;
        }
        Ok(())
    };
    check_slots()?;
    observed.replacement_healthy = true;
    match decide_recovery(&plan, &observed) {
        RecoveryDecision::Cleanup { .. } | RecoveryDecision::Complete => {
            if ticket_file.is_some() {
                before_cleanup().context("Cannot retire the verified CLI update helper")?;
                check_slots()?;
            }
            // Delete newest scratch first, previous second, and ticket last. The
            // journal recognizes either residual subset on retry. Never move B.
            for file in [stage, previous].into_iter().flatten() {
                delete_locked(file)?;
            }
            check_pending()?;
            absent(&stage_path)?;
            absent(&previous_path)?;
            if let Some(file) = ticket_file {
                delete_locked(file)?;
                absent(&directory.join(TICKET))?;
            }
            Ok(RecoveryDecision::Complete)
        }
        other => Ok(other),
    }
}

/// Cancel only while the approved original installation is still in place.
/// The coordinator independently approves the exact private directory and ticket.
/// A failed attempt may leave a verified copy of A in the previous slot.
/// Do not restore it: confirm active A and the old receipt, then remove only
/// the matching scratch copy. A missing ticket never authorizes the helper hook.
pub(crate) fn cancel_prepared_with(
    directory: &Path,
    approved: &VerifiedTicket,
    before_cancel: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let _parents = pin_directory(directory)?;
    let proof = approved.ticket();
    let raw = approved.encode()?;
    let plan = plan(proof, &raw)?;
    let receipt = open_owned_read(&directory.join(OWNER_FILE), MAX_RECEIPT_BYTES, 0)?
        .context("Missing owned CLI receipt during cancellation")?;
    ensure_unaliased(&receipt)?;
    validate_receipt(
        &read_bounded(&receipt, MAX_RECEIPT_BYTES)?,
        proof,
        &proof.original,
    )?;
    let current = directory.join(format!("{CLI_NAME}.exe"));
    let mut active = open_owned_read(&current, MAX_BINARY, FILE_SHARE_READ)?
        .context("Missing original CLI during cancellation")?;
    ensure_unaliased(&active)?;
    verify(&mut active, &plan.original).context("Original CLI changed; cannot cancel safely")?;

    let check_unused_slots = || -> Result<()> {
        for name in [TICKET_PENDING, STAGE_PENDING, RECEIPT_PENDING] {
            absent(&directory.join(name))?;
        }
        Ok(())
    };
    check_unused_slots()?;
    let stage_path = directory.join(STAGED);
    let previous_path = directory.join(PREVIOUS);
    let ticket_path = directory.join(TICKET);
    let Some(ticket_file) = open_for_cleanup(&ticket_path, MAX_TICKET_BYTES)? else {
        absent(&stage_path)?;
        absent(&previous_path)?;
        return Ok(());
    };
    ensure!(
        read_bounded(&ticket_file, MAX_TICKET_BYTES)? == raw,
        "Disk ticket does not match the independently approved cancellation"
    );
    let mut stage = open_for_cleanup(&stage_path, MAX_BINARY)?;
    let mut previous = open_for_cleanup(&previous_path, MAX_BINARY)?;
    if let Some(file) = stage.as_mut() {
        verify(file, &plan.replacement).context("Unverified CLI stage; cannot cancel safely")?;
    }
    if let Some(file) = previous.as_mut() {
        verify(file, &plan.original)
            .context("Unverified CLI recovery copy; cannot cancel safely")?;
    }
    // A ticket may remain after earlier removal of the verified stage. A and its
    // old receipt are still pinned; the idempotent hook may finish or no-op.
    before_cancel().context("Cannot retire the verified CLI update helper during cancellation")?;
    check_unused_slots()?;
    ensure_unaliased(&ticket_file)?;
    for (path, file) in [(&previous_path, &previous), (&stage_path, &stage)] {
        match file {
            Some(file) => ensure_unaliased(file)?,
            None => absent(path)?,
        }
    }
    for file in [previous, stage].into_iter().flatten() {
        delete_locked(file)?;
    }
    absent(&stage_path)?;
    absent(&previous_path)?;
    check_unused_slots()?;
    delete_locked(ticket_file)?;
    absent(&ticket_path)
}

#[cfg(test)]
#[path = "tests/cli_update_transaction.rs"]
mod tests;
