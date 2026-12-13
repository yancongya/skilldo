//! Windows desktop-owned companion upgrade using the existing signed update journal.
//! This is reached only after the native release startup gate, never from IPC.
use std::{env, path::Path};

use anyhow::{ensure, Context, Result};
use sha2::{Digest, Sha256};

use super::cli_binary_switch::transaction::{self, ReceiptCommit};
use super::cli_release_check::fetch_exact_release;
use super::cli_self_update::authenticate_ticket_release;
use super::cli_update_handoff::HELPER_NAME;
use super::cli_update_journal::RecoveryDecision;
use super::cli_update_manifest::{ExactReleaseProof, VerifiedManifest};
use super::cli_update_ticket::{
    verify_ticket, ExpectedTicket, Owner, ReleaseProof, Ticket, VerifiedTicket,
};
use super::companion_cli::{self, CliIdentity, OwnedInstallation, Registration, State};
use super::config::{APP_IDENTIFIER, GITHUB_REPO_PATH};

pub(super) fn register_and_follow(expected: CliIdentity) -> Result<Registration> {
    let directory = companion_cli::standard_windows_bin()?;
    let mut registration = register_when_quiescent(&directory, || {
        companion_cli::register_bundled_cli(expected.clone())
    })?;
    if registration.state != State::NeedsUpdate {
        return Ok(registration);
    }

    let active = companion_cli::preflight_windows_owner(&registration.command)?;
    let source = env::current_exe()?.with_file_name(companion_cli::command_name());
    let old = fetch_exact_release(&active.receipt.identity.version)?;
    let new = fetch_exact_release(&expected.version)?;
    let approval = approve(&active, &expected, &old, &new)?;
    ensure!(
        new.version() == env!("CARGO_PKG_VERSION"),
        "Companion upgrade does not match the running desktop"
    );
    let replacement = transaction::read_and_probe_desktop_payload(
        &source,
        new.asset().binary_size,
        hash_from_hex(&new.asset().binary_sha256)?,
    )?;
    promote(
        &directory,
        &approval,
        &replacement,
        authenticate_ticket_release,
        || {
            transaction::cleanup_after_health_with(&directory, &approval.ticket, || {
                require_no_helper(&directory)
            })
        },
    )?;

    ensure_quiescent(&directory)?;
    registration.state = State::Current;
    Ok(registration)
}

struct Approval {
    ticket: VerifiedTicket,
    original_receipt: [u8; 32],
    replacement_receipt: Vec<u8>,
}

impl Approval {
    fn expected(&self) -> ExpectedTicket<'_> {
        let ticket = self.ticket.ticket();
        ExpectedTicket {
            nonce: &ticket.nonce,
            owner: Owner::Desktop,
            target: &ticket.target,
            original_receipt: self.original_receipt,
            replacement_receipt: digest(&self.replacement_receipt),
        }
    }
}

fn approve(
    active: &OwnedInstallation,
    expected: &CliIdentity,
    old: &ExactReleaseProof,
    new: &ExactReleaseProof,
) -> Result<Approval> {
    let prior = &active.receipt.identity;
    ensure!(
        active.receipt.owner == companion_cli::Owner::Desktop
            && matches_release(prior, old)
            && matches_release(expected, new)
            && prior.target == expected.target
            && companion_cli::version(&prior.version)? < companion_cli::version(&expected.version)?
            && active.receipt_bytes == active.replacement_receipt(prior)?,
        "Only an older, verified desktop-owned CLI may follow a desktop upgrade"
    );
    let original_receipt = digest(&active.receipt_bytes);
    let replacement_receipt = active.replacement_receipt(expected)?;
    let next_receipt = digest(&replacement_receipt);
    let nonce = uuid::Uuid::new_v4().simple().to_string();
    let ticket = verify_ticket(
        Ticket {
            schema: 1,
            nonce: nonce.clone(),
            owner: Owner::Desktop,
            repository: GITHUB_REPO_PATH.to_owned(),
            target: expected.target.clone(),
            original: proof(old, original_receipt)?,
            replacement: proof(new, next_receipt)?,
        },
        &ExpectedTicket {
            nonce: &nonce,
            owner: Owner::Desktop,
            target: &expected.target,
            original_receipt,
            replacement_receipt: next_receipt,
        },
        authenticate_ticket_release,
    )?;

    Ok(Approval {
        ticket,
        original_receipt,
        replacement_receipt,
    })
}

fn matches_release(identity: &CliIdentity, signed: &ExactReleaseProof) -> bool {
    identity.product == format!("{APP_IDENTIFIER}.cli")
        && identity.target == signed.asset().target
        && identity.version == signed.version()
        && identity.binary_sha256 == signed.asset().binary_sha256
}

fn proof(release: &ExactReleaseProof, receipt: [u8; 32]) -> Result<ReleaseProof> {
    Ok(ReleaseProof {
        version: release.version().to_owned(),
        archive_sha256: release.asset().sha256.clone(),
        binary_sha256: release.asset().binary_sha256.clone(),
        receipt_sha256: hex::encode(receipt),
        manifest: std::str::from_utf8(release.manifest_bytes())?.to_owned(),
        signature: std::str::from_utf8(release.signature_bytes())?.to_owned(),
    })
}

fn digest(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

fn hash_from_hex(value: &str) -> Result<[u8; 32]> {
    let mut bytes = [0; 32];
    hex::decode_to_slice(value, &mut bytes)?;
    Ok(bytes)
}

// A partial transaction can already have B plus its new receipt. Do not
// report Current (or make another first-install write) based only on those files.
fn register_when_quiescent(
    directory: &Path,
    register: impl FnOnce() -> Result<Registration>,
) -> Result<Registration> {
    ensure_quiescent(directory)?;
    let registration = register()?;
    ensure_quiescent(directory)?;
    Ok(registration)
}

fn ensure_quiescent(directory: &Path) -> Result<()> {
    companion_cli::check_directory(directory)?;
    if companion_cli::metadata(directory)?.is_some() {
        require_no_helper(directory)?;
        ensure!(
            transaction::snapshot_resume(directory)?.is_none(),
            "A CLI transaction requires recovery; inspect skilldo self-update --status"
        );
    }
    Ok(())
}

fn require_no_helper(directory: &Path) -> Result<()> {
    ensure!(
        companion_cli::metadata(&directory.join(HELPER_NAME))?.is_none(),
        "Existing CLI helper requires reconciliation; left untouched"
    );
    Ok(())
}

fn promote<F>(
    directory: &Path,
    approval: &Approval,
    replacement: &[u8],
    authenticate: F,
    cleanup: impl FnOnce() -> Result<RecoveryDecision>,
) -> Result<()>
where
    F: Fn(&[u8], &str, &str) -> Result<VerifiedManifest>,
{
    let ticket = &approval.ticket;
    let expected = approval.expected();
    let raw_hash = digest(&ticket.encode()?);
    ensure!(
        ticket.ticket().owner == Owner::Desktop,
        "Non-desktop update refused"
    );
    require_no_helper(directory)?;
    transaction::check_desktop_switch_ready(directory)?;
    ensure!(
        transaction::prepare(directory, ticket, replacement)?
            == RecoveryDecision::AwaitSwitchApproval,
        "The desktop companion promotion is not prepared"
    );

    // We are the independently authenticated B desktop, not the old running CLI.
    // Never bypass the old CLI helper's separate handoff or process-identity checks.
    let switched = require_no_helper(directory).and_then(|()| {
        transaction::switch_confirmed_bound(directory, &expected, raw_hash, &authenticate)
    });
    match switched {
        Ok(RecoveryDecision::RecordReceipt) => {}
        failure => {
            // Cancel only when the journal can still prove the original A is active.
            // A raced busy process can safely defer this installation to a later startup.
            let _ = transaction::cancel_prepared_with(directory, ticket, || {
                require_no_helper(directory)
            });
            failure.context(
                "Desktop CLI switch not confirmed; inspect the existing update evidence",
            )?;
            anyhow::bail!("Desktop CLI switch not confirmed");
        }
    }

    ensure!(
        transaction::record_receipt_bound(
            directory,
            &expected,
            raw_hash,
            &approval.replacement_receipt,
            &authenticate,
        )? == ReceiptCommit::Recorded,
        "Desktop CLI moved but its receipt is not verified; signed previous copy retained"
    );
    ensure!(
        cleanup()? == RecoveryDecision::Complete,
        "Desktop CLI health or final cleanup not verified; recovery evidence retained"
    );
    Ok(())
}

#[cfg(test)]
#[path = "tests/desktop_cli_windows.rs"]
mod tests;
