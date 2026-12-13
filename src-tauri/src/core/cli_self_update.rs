//! Build the signed two-release plan before the Windows handoff can mutate files.
use std::io::Read;
use std::path::{Path, PathBuf};

use anyhow::{ensure, Context, Result};
use sha2::{Digest, Sha256};

use super::cli_release_check::{check_stable_release, fetch_exact_binary, fetch_exact_release};
use super::cli_update_manifest::{
    verify_manifest_exact, CliAsset, ExactReleaseProof, ReleaseState, VerifiedManifest,
};
use super::cli_update_ticket::{
    verify_ticket, ExpectedTicket, Owner, ReleaseProof, Ticket, VerifiedTicket,
};
use super::companion_cli::{self, CliIdentity};
use super::config::{APP_IDENTIFIER, GITHUB_REPO_PATH};

pub(crate) struct WindowsUpdatePlan {
    pub(crate) directory: PathBuf,
    pub(crate) ticket: VerifiedTicket,
    pub(crate) new_receipt: Vec<u8>,
    pub(crate) replacement: Vec<u8>,
}

pub(crate) fn assemble_windows_update(command: &Path) -> Result<Option<WindowsUpdatePlan>> {
    let installed = companion_cli::preflight_windows_owner(command)?;
    let original = &installed.receipt.identity;
    ensure!(
        original.version == env!("CARGO_PKG_VERSION"),
        "The running CLI does not match its installation receipt"
    );
    ensure!(
        installed.receipt_bytes == installed.replacement_receipt(original)?,
        "The existing CLI receipt is not canonical; reinstall via its original channel before self-updating"
    );
    let discovery = check_stable_release()?;
    if discovery.state == ReleaseState::Current {
        return Ok(None);
    }
    let old = fetch_exact_release(&original.version)?;
    let new = fetch_exact_release(&discovery.version)?;
    ensure!(
        identity_matches(original, &old)
            && projection_matches(&discovery.asset, new.asset())
            && companion_cli::version(old.version())? < companion_cli::version(new.version())?,
        "Installed or proposed CLI does not match the official release proof"
    );
    let identity = identity(&new);
    let replacement_receipt = installed.replacement_receipt(&identity)?;
    let nonce = uuid::Uuid::new_v4().simple().to_string();
    let owner = ticket_owner(installed.receipt.owner);
    let original_hash = digest(&installed.receipt_bytes);
    let replacement_hash = digest(&replacement_receipt);
    let expected = ExpectedTicket {
        nonce: &nonce,
        owner,
        target: &identity.target,
        original_receipt: original_hash,
        replacement_receipt: replacement_hash,
    };
    let ticket = verify_ticket(
        Ticket {
            schema: 1,
            nonce: nonce.clone(),
            owner,
            repository: GITHUB_REPO_PATH.to_owned(),
            target: identity.target.clone(),
            original: release_proof(&old, original_hash)?,
            replacement: release_proof(&new, replacement_hash)?,
        },
        &expected,
        authenticate_ticket_release,
    )?;
    Ok(Some(WindowsUpdatePlan {
        directory: companion_cli::standard_windows_bin()?,
        ticket,
        replacement: fetch_exact_binary(&new)?,
        new_receipt: replacement_receipt,
    }))
}

pub(crate) fn authenticate_ticket_release(
    raw: &[u8],
    signature: &str,
    version: &str,
) -> Result<VerifiedManifest> {
    let proof = verify_manifest_exact(raw, signature, version)?;
    let asset = proof.asset();
    // The state field does not authorize a switch. The ticket separately proves B > A.
    Ok(VerifiedManifest {
        state: ReleaseState::Current,
        version: proof.version().to_owned(),
        asset: CliAsset {
            target: asset.target.clone(),
            asset: asset.asset.clone(),
            size: asset.size,
            sha256: asset.sha256.clone(),
            binary_size: asset.binary_size,
            binary_sha256: asset.binary_sha256.clone(),
        },
    })
}

fn release_proof(proof: &ExactReleaseProof, receipt: [u8; 32]) -> Result<ReleaseProof> {
    Ok(ReleaseProof {
        version: proof.version().to_owned(),
        archive_sha256: proof.asset().sha256.clone(),
        binary_sha256: proof.asset().binary_sha256.clone(),
        receipt_sha256: hex::encode(receipt),
        manifest: std::str::from_utf8(proof.manifest_bytes())?.to_owned(),
        signature: std::str::from_utf8(proof.signature_bytes())?.to_owned(),
    })
}

fn digest(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

fn identity(proof: &ExactReleaseProof) -> CliIdentity {
    CliIdentity {
        product: format!("{APP_IDENTIFIER}.cli"),
        version: proof.version().to_owned(),
        target: proof.asset().target.clone(),
        binary_sha256: proof.asset().binary_sha256.clone(),
    }
}

fn identity_matches(observed: &CliIdentity, proof: &ExactReleaseProof) -> bool {
    let signed = identity(proof);
    observed.product == signed.product
        && observed.version == signed.version
        && observed.target == signed.target
        && observed.binary_sha256 == signed.binary_sha256
}

fn projection_matches(first: &CliAsset, exact: &CliAsset) -> bool {
    first.target == exact.target
        && first.asset == exact.asset
        && first.size == exact.size
        && first.sha256 == exact.sha256
        && first.binary_size == exact.binary_size
        && first.binary_sha256 == exact.binary_sha256
}

use super::cli_binary_switch::transaction::{self, ReceiptCommit};
use super::cli_update_handoff::{self, Binding};
use super::cli_update_journal::RecoveryDecision;

#[derive(Debug)]
pub(crate) enum WindowsUpdate {
    Current,
    Submitted {
        version: String,
        transaction: String,
    },
}

/// Only the explicitly requested Windows self-update command reaches this path.
pub(crate) fn start_windows_update(command: &Path) -> Result<WindowsUpdate> {
    let Some(plan) = assemble_windows_update(command)? else {
        return Ok(WindowsUpdate::Current);
    };
    let ticket = plan.ticket.ticket();
    let old_hash = decode_digest::<32>(&ticket.original.binary_sha256)?;
    let encoded = plan.ticket.encode()?;
    let binding = Binding {
        nonce: decode_digest::<16>(&ticket.nonce)?,
        original_receipt_sha256: decode_digest::<32>(&ticket.original.receipt_sha256)?,
        replacement_receipt_sha256: digest(&plan.new_receipt),
        ticket_sha256: digest(&encoded),
    };
    ensure!(
        companion_cli::metadata(&plan.directory.join(cli_update_handoff::HELPER_NAME))?.is_none(),
        "An existing SkillDo update helper requires recovery; nothing was replaced"
    );
    ensure!(
        transaction::prepare(&plan.directory, &plan.ticket, &plan.replacement)?
            == RecoveryDecision::AwaitSwitchApproval,
        "SkillDo update was not ready for handoff"
    );
    // Handoff reports only that a signed old helper accepted the request.
    let cli_update_handoff::HandedOff =
        cli_update_handoff::hand_off(&plan.directory, &old_hash, binding).with_context(|| {
            format!("Update was not handed off. If still on the old CLI, inspect transaction {} before cancelling", ticket.nonce)
        })?;
    Ok(WindowsUpdate::Submitted {
        version: ticket.replacement.version.clone(),
        transaction: ticket.nonce.clone(),
    })
}

pub(crate) const HELPER_MODE: &str = cli_update_handoff::HELPER_MODE;

struct HelperApproval {
    binding: Binding,
    directory: PathBuf,
    nonce: String,
    owner: Owner,
    target: String,
    new_receipt: Vec<u8>,
}

impl HelperApproval {
    fn expected(&self) -> ExpectedTicket<'_> {
        ExpectedTicket {
            nonce: &self.nonce,
            owner: self.owner,
            target: &self.target,
            original_receipt: self.binding.original_receipt_sha256,
            replacement_receipt: self.binding.replacement_receipt_sha256,
        }
    }
}

/// Entry to the fixed, private Windows helper. It derives its directory and
/// target locally and receives only the parent-authorized hashes over a pipe.
pub(crate) fn run_windows_update_helper() -> Result<()> {
    cli_update_handoff::run_helper(authorize_helper, complete_switch)
}

fn authorize_helper(binding: Binding) -> Result<HelperApproval> {
    let directory = companion_cli::standard_windows_bin()?;
    let helper = std::env::current_exe()?;
    ensure!(
        helper == directory.join(cli_update_handoff::HELPER_NAME),
        "Unexpected SkillDo helper location"
    );
    let installed =
        companion_cli::preflight_windows_owner(&directory.join(companion_cli::command_name()))?;
    let mut auth = HelperApproval {
        binding,
        directory,
        nonce: hex::encode(binding.nonce),
        owner: ticket_owner(installed.receipt.owner),
        target: installed.receipt.identity.target.clone(),
        new_receipt: Vec::new(),
    };
    ensure!(
        digest(&installed.receipt_bytes) == auth.binding.original_receipt_sha256,
        "The installed CLI receipt has changed"
    );
    let ticket = transaction::read_bound_ticket(
        &auth.directory,
        &auth.expected(),
        auth.binding.ticket_sha256,
        authenticate_ticket_release,
    )?;
    let next = &ticket.ticket().replacement;
    let previous = &ticket.ticket().original;
    let old = &installed.receipt.identity;
    ensure!(
        previous.version == old.version && previous.binary_sha256 == old.binary_sha256,
        "The active CLI has changed after approval"
    );
    let helper_meta =
        companion_cli::metadata(&helper)?.context("Missing running SkillDo helper")?;
    ensure!(
        helper_meta.is_file() && (1..=companion_cli::MAX_BINARY).contains(&helper_meta.len()),
        "Unexpected SkillDo helper file"
    );
    let mut helper_hash = Sha256::new();
    let read = std::io::copy(
        &mut std::fs::File::open(&helper)?.take(companion_cli::MAX_BINARY + 1),
        &mut helper_hash,
    )?;
    ensure!(
        read == helper_meta.len() && hex::encode(helper_hash.finalize()) == previous.binary_sha256,
        "The running SkillDo helper does not match the signed original CLI"
    );
    auth.new_receipt = installed.replacement_receipt(&CliIdentity {
        product: format!("{APP_IDENTIFIER}.cli"),
        version: next.version.clone(),
        target: auth.target.clone(),
        binary_sha256: next.binary_sha256.clone(),
    })?;
    ensure!(
        digest(&auth.new_receipt) == auth.binding.replacement_receipt_sha256,
        "The new CLI receipt does not match approval"
    );
    Ok(auth)
}

fn complete_switch(auth: HelperApproval) -> Result<()> {
    let expected = auth.expected();
    transaction::read_bound_ticket(
        &auth.directory,
        &expected,
        auth.binding.ticket_sha256,
        authenticate_ticket_release,
    )?;
    ensure!(
        transaction::switch_confirmed_bound(
            &auth.directory,
            &expected,
            auth.binding.ticket_sha256,
            authenticate_ticket_release
        )? == RecoveryDecision::RecordReceipt,
        "SkillDo update did not switch"
    );
    ensure!(
        matches!(
            transaction::record_receipt_bound(
                &auth.directory,
                &expected,
                auth.binding.ticket_sha256,
                &auth.new_receipt,
                authenticate_ticket_release,
            )?,
            ReceiptCommit::Recorded
        ),
        "SkillDo CLI changed; its receipt needs recovery"
    );
    // Keep the signed transaction and helper until a later healthy invocation.
    Ok(())
}

fn ticket_owner(owner: companion_cli::Owner) -> Owner {
    match owner {
        companion_cli::Owner::Desktop => Owner::Desktop,
        companion_cli::Owner::Standalone => Owner::Standalone,
    }
}

fn decode_digest<const N: usize>(value: &str) -> Result<[u8; N]> {
    let mut bytes = [0; N];
    hex::decode_to_slice(value, &mut bytes)?;
    Ok(bytes)
}
