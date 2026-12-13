//! Explicit Windows update recovery or cancellation. Neither path can switch the CLI.
use std::path::{Component, Path, PathBuf, Prefix};

use anyhow::{ensure, Result};
use sha2::{Digest, Sha256};

use super::cli_binary_switch::transaction::{self, ReceiptCommit};
use super::cli_self_update::authenticate_ticket_release;
use super::cli_update_handoff::{self, HELPER_NAME};
use super::cli_update_journal::RecoveryDecision;
use super::cli_update_manifest::VerifiedManifest;
use super::cli_update_ticket::{
    verify_ticket, ExpectedTicket, Owner, ReleaseProof, Ticket, VerifiedTicket,
};
use super::companion_cli::{self, CliIdentity, OwnedInstallation};
use super::config::APP_IDENTIFIER;

#[derive(Debug, Eq, PartialEq)]
pub(crate) enum WindowsResume {
    Completed {
        version: String,
    },
    /// Nothing to resume. This does not prove that this nonce ever succeeded.
    NoPending,
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) enum WindowsCancel {
    Cancelled {
        version: String,
    },
    /// Nothing to cancel. This does not prove that this nonce was pending.
    NoPending,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Operation {
    Resume,
    Cancel,
}

#[derive(Debug, Eq, PartialEq)]
enum ReceiptState {
    Original,
    Replacement,
}

struct ApprovedTransaction {
    ticket: VerifiedTicket,
    ticket_hash: [u8; 32],
    owner: Owner,
    old_receipt_hash: [u8; 32],
    new_receipt_hash: [u8; 32],
    new_receipt: Vec<u8>,
    state: ReceiptState,
}

impl ApprovedTransaction {
    fn expected<'a>(
        &'a self,
        approved_nonce: &'a str,
        local_target: &'a str,
    ) -> ExpectedTicket<'a> {
        ExpectedTicket {
            nonce: approved_nonce,
            owner: self.owner,
            target: local_target,
            original_receipt: self.old_receipt_hash,
            replacement_receipt: self.new_receipt_hash,
        }
    }
}

fn digest(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

fn validate_nonce(nonce: &str) -> Result<()> {
    ensure!(
        nonce.len() == 32
            && nonce
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            && nonce != "00000000000000000000000000000000",
        "Expected the exact transaction nonce printed by the SkillDo update handoff"
    );
    Ok(())
}

fn exact_local_path(expected: &Path, actual: &Path) -> bool {
    fn split(path: &Path) -> Option<(u8, std::path::Components<'_>)> {
        if !path.is_absolute() {
            return None;
        }
        let mut components = path.components();
        let Component::Prefix(prefix) = components.next()? else {
            return None;
        };
        match prefix.kind() {
            Prefix::Disk(drive) | Prefix::VerbatimDisk(drive) => Some((drive, components)),
            _ => None,
        }
    }
    match (split(expected), split(actual)) {
        (Some((a, a_parts)), Some((b, b_parts))) => a == b && a_parts.eq(b_parts),
        _ => false,
    }
}

fn canonical_receipt(
    installed: &OwnedInstallation,
    target: &str,
    release: &ReleaseProof,
) -> Result<Vec<u8>> {
    installed.replacement_receipt(&CliIdentity {
        product: format!("{APP_IDENTIFIER}.cli"),
        version: release.version.clone(),
        target: target.to_owned(),
        binary_sha256: release.binary_sha256.clone(),
    })
}

fn parse_ticket(raw_ticket: &[u8]) -> Result<Ticket> {
    serde_json::from_slice(raw_ticket)
        .map_err(|_| anyhow::anyhow!("Invalid CLI update ticket encoding"))
}

// Parsing the bounded snapshot identifies candidates only. The independently
// supplied expectations are the explicit nonce, the local target/runtime, the
// observed owner, and the hashes of locally reconstructed canonical receipts.
fn authorize_transaction(
    operation: Operation,
    raw_ticket: &[u8],
    observed_receipt: &[u8],
    nonce: &str,
    local_target: &str,
    runtime_version: &str,
    authenticate: impl FnMut(&[u8], &str, &str) -> Result<VerifiedManifest>,
) -> Result<ApprovedTransaction> {
    let receipt = companion_cli::decode_receipt(observed_receipt)?;
    let owner = match receipt.owner {
        companion_cli::Owner::Desktop => Owner::Desktop,
        companion_cli::Owner::Standalone => Owner::Standalone,
    };
    let installed = OwnedInstallation {
        receipt,
        receipt_bytes: observed_receipt.to_vec(),
    };
    let ticket = parse_ticket(raw_ticket)?;
    match operation {
        Operation::Resume => ensure!(
            ticket.replacement.version == runtime_version,
            "Recovery can only run from the installed replacement CLI; it will not switch or downgrade the CLI"
        ),
        Operation::Cancel => ensure!(
            ticket.original.version == runtime_version,
            "Cancellation must run from the original CLI, before any switch"
        ),
    }
    let old_receipt = canonical_receipt(&installed, local_target, &ticket.original)?;
    let new_receipt = canonical_receipt(&installed, local_target, &ticket.replacement)?;
    let old_receipt_hash = digest(&old_receipt);
    let new_receipt_hash = digest(&new_receipt);
    let state = if observed_receipt == old_receipt {
        ReceiptState::Original
    } else if observed_receipt == new_receipt {
        ReceiptState::Replacement
    } else {
        anyhow::bail!(
            "The installed CLI receipt is not the exact original or replacement owner receipt"
        );
    };
    ensure!(
        operation != Operation::Cancel || state == ReceiptState::Original,
        "Cancellation requires the exact original CLI ownership receipt"
    );
    let expect = ExpectedTicket {
        nonce,
        owner,
        target: local_target,
        original_receipt: old_receipt_hash,
        replacement_receipt: new_receipt_hash,
    };
    let verified = verify_ticket(ticket, &expect, authenticate)?;
    ensure!(
        verified.encode()? == raw_ticket,
        "CLI update ticket is not canonical"
    );

    Ok(ApprovedTransaction {
        ticket: verified,
        ticket_hash: digest(raw_ticket),
        owner,
        old_receipt_hash,
        new_receipt_hash,
        new_receipt,
        state,
    })
}

fn exact_installation_directory(command: &Path) -> Result<PathBuf> {
    let directory = companion_cli::standard_windows_bin()?;
    let expected_command = directory.join(companion_cli::command_name());
    ensure!(
        exact_local_path(&expected_command, command)
            && exact_local_path(&expected_command, &std::env::current_exe()?),
        "CLI update recovery must run from the exact standard per-user installation"
    );
    Ok(directory)
}

fn ensure_no_pending_helper(directory: &Path) -> Result<()> {
    ensure!(
        companion_cli::metadata(&directory.join(HELPER_NAME))?.is_none(),
        "A CLI update helper remains without a verifiable update ticket; nothing was removed"
    );
    Ok(())
}

fn verify_no_pending_installation(command: &Path, directory: &Path) -> Result<()> {
    ensure_no_pending_helper(directory)?;
    let installed = companion_cli::preflight_windows_owner(command)?;
    ensure!(
        installed.receipt.identity.version == env!("CARGO_PKG_VERSION"),
        "The running CLI does not match its installation receipt"
    );
    Ok(())
}

fn remove_approved_helper(directory: &Path, ticket: &VerifiedTicket) -> Result<()> {
    let mut old_binary = [0; 32];
    hex::decode_to_slice(&ticket.ticket().original.binary_sha256, &mut old_binary)?;
    cli_update_handoff::remove_verified_helper(directory, &old_binary)?;
    Ok(())
}

/// Resume only an observed B + canonical A/B receipt for a user-confirmed nonce.
/// The transaction routines recheck the exact ticket and disk evidence under
/// pinned handles. Neither the CLI executable nor an unknown file is rewritten.
pub(crate) fn resume_windows(command: &Path, nonce: &str) -> Result<WindowsResume> {
    validate_nonce(nonce)?;
    let directory = exact_installation_directory(command)?;
    let runtime_version = env!("CARGO_PKG_VERSION");
    let local_target = tauri::utils::platform::target_triple()?.to_string();
    let Some(snapshot) = transaction::snapshot_resume(&directory)? else {
        verify_no_pending_installation(command, &directory)?;
        return Ok(WindowsResume::NoPending);
    };
    let approved = authorize_transaction(
        Operation::Resume,
        &snapshot.ticket,
        &snapshot.receipt,
        nonce,
        &local_target,
        runtime_version,
        authenticate_ticket_release,
    )?;
    if approved.state == ReceiptState::Original {
        ensure!(
            transaction::record_receipt_bound(
                &directory,
                &approved.expected(nonce, &local_target),
                approved.ticket_hash,
                &approved.new_receipt,
                authenticate_ticket_release,
            )? == ReceiptCommit::Recorded,
            "The installed CLI receipt was not confirmed; retry this recovery after resolving the reported conflict"
        );
    }
    let result = transaction::cleanup_after_health_with(&directory, &approved.ticket, || {
        remove_approved_helper(&directory, &approved.ticket)
    })?;
    ensure!(
        result == RecoveryDecision::Complete,
        "The CLI replacement or recovery evidence was not confirmed ({result:?}); update files were left for recovery"
    );
    // A cooperating concurrent recovery may have already deleted the ticket,
    // in which case transaction cleanup did not need to run our hook.
    ensure_no_pending_helper(&directory)?;
    Ok(WindowsResume::Completed {
        version: runtime_version.to_owned(),
    })
}

/// Discard an explicitly identified update only while the original A is still
/// installed. The transaction must pin and recheck A, the old receipt, the exact
/// canonical approved ticket and any removable residue before touching a slot.
pub(crate) fn cancel_windows(command: &Path, nonce: &str) -> Result<WindowsCancel> {
    validate_nonce(nonce)?;
    let directory = exact_installation_directory(command)?;
    let runtime_version = env!("CARGO_PKG_VERSION");
    let local_target = tauri::utils::platform::target_triple()?.to_string();
    let Some(snapshot) = transaction::snapshot_resume(&directory)? else {
        verify_no_pending_installation(command, &directory)?;
        return Ok(WindowsCancel::NoPending);
    };
    let approved = authorize_transaction(
        Operation::Cancel,
        &snapshot.ticket,
        &snapshot.receipt,
        nonce,
        &local_target,
        runtime_version,
        authenticate_ticket_release,
    )?;
    transaction::cancel_prepared_with(&directory, &approved.ticket, || {
        remove_approved_helper(&directory, &approved.ticket)
    })?;
    ensure_no_pending_helper(&directory)?;
    Ok(WindowsCancel::Cancelled {
        version: runtime_version.to_owned(),
    })
}

/// Read the nonce for an interrupted launch before it could print one, without
/// obtaining approval or enabling any mutation. The normal ownership preflight
/// requires that the live executable already agree with its formal receipt.
pub(crate) fn pending_windows_nonce(command: &Path) -> Result<Option<String>> {
    let directory = exact_installation_directory(command)?;
    let Some(snapshot) = transaction::snapshot_resume(&directory)? else {
        ensure_no_pending_helper(&directory)?;
        return Ok(None);
    };
    let runtime_version = env!("CARGO_PKG_VERSION");
    let local_target = tauri::utils::platform::target_triple()?.to_string();
    let observed = parse_ticket(&snapshot.ticket)?;
    let operation = if observed.original.version == runtime_version {
        Operation::Cancel
    } else {
        Operation::Resume
    };
    let nonce = observed.nonce;
    validate_nonce(&nonce)?;
    let approved = authorize_transaction(
        operation,
        &snapshot.ticket,
        &snapshot.receipt,
        &nonce,
        &local_target,
        runtime_version,
        authenticate_ticket_release,
    )?;
    if operation == Operation::Resume && approved.state == ReceiptState::Original {
        transaction::verify_pending_receipt_bound(
            &directory,
            &approved.expected(&nonce, &local_target),
            approved.ticket_hash,
            authenticate_ticket_release,
        )?;
        return Ok(Some(nonce));
    }
    let installed = companion_cli::preflight_windows_owner(command)?;
    ensure!(
        installed.receipt.identity.version == runtime_version
            && installed.receipt_bytes == snapshot.receipt,
        "CLI update evidence does not match the running owned installation"
    );
    Ok(Some(nonce))
}

#[cfg(test)]
#[path = "tests/cli_self_update_recovery.rs"]
mod tests;
