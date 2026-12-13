//! Bounded, authenticated handoff data for a future CLI update coordinator.
//! This module does not resolve paths, run commands, perform I/O, or authorize a switch.
use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};

use super::cli_update_manifest::VerifiedManifest;
use super::companion_cli::version;
use super::config::GITHUB_REPO_PATH;

const SCHEMA: u8 = 1;
const MAX_TICKET: usize = 512 * 1024;
const MAX_MANIFEST: usize = 32768;
const MAX_SIGNATURE: usize = 4096;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Owner {
    Desktop,
    Standalone,
}

/// Expectations come from the coordinator's trusted operation, not from decoding the ticket.
pub(crate) struct ExpectedTicket<'a> {
    pub(crate) nonce: &'a str,
    pub(crate) owner: Owner,
    pub(crate) target: &'a str,
    pub(crate) original_receipt: [u8; 32],
    pub(crate) replacement_receipt: [u8; 32],
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct ReleaseProof {
    pub(crate) version: String,
    pub(crate) archive_sha256: String,
    pub(crate) binary_sha256: String,
    pub(crate) receipt_sha256: String,
    /// JSON text, not parsed JSON: retain the exact UTF-8 bytes the signature covers.
    pub(crate) manifest: String,
    pub(crate) signature: String,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Ticket {
    pub(crate) schema: u8,
    pub(crate) nonce: String,
    pub(crate) owner: Owner,
    pub(crate) repository: String,
    pub(crate) target: String,
    pub(crate) original: ReleaseProof,
    pub(crate) replacement: ReleaseProof,
}

pub(crate) struct VerifiedTicket(Ticket);

impl VerifiedTicket {
    pub(crate) fn ticket(&self) -> &Ticket {
        &self.0
    }

    pub(crate) fn encode(&self) -> Result<Vec<u8>> {
        let bytes = serde_json::to_vec(&self.0)?;
        ensure!(bytes.len() <= MAX_TICKET, "CLI update ticket is too large");
        Ok(bytes)
    }
}

fn canonical_hex<const N: usize>(value: &str) -> Result<[u8; N]> {
    let mut bytes = [0; N];
    ensure!(
        value.len() == N * 2
            && hex::decode_to_slice(value, &mut bytes).is_ok()
            && value == hex::encode(bytes),
        "Invalid lowercase hex in CLI update ticket"
    );
    Ok(bytes)
}

fn validate_proof(proof: &ReleaseProof, expected_receipt: [u8; 32]) -> Result<[u64; 3]> {
    ensure!(
        canonical_hex::<32>(&proof.receipt_sha256)? == expected_receipt,
        "CLI update receipt proof does not match"
    );
    canonical_hex::<32>(&proof.archive_sha256)?;
    canonical_hex::<32>(&proof.binary_sha256)?;
    let parsed = version(&proof.version)?;
    ensure!(
        parsed.iter().all(|&n| n < (1u64 << 53)),
        "Unsupported CLI version in update ticket"
    );
    ensure!(
        (1..=MAX_MANIFEST).contains(&proof.manifest.len())
            && (1..=MAX_SIGNATURE).contains(&proof.signature.len()),
        "Invalid CLI update proof length"
    );
    let signature = proof
        .signature
        .strip_suffix("\r\n")
        .or_else(|| proof.signature.strip_suffix('\n'))
        .unwrap_or(&proof.signature);
    ensure!(
        !signature.is_empty()
            && signature
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"+/=".contains(&b)),
        "Invalid CLI update signature text"
    );
    Ok(parsed)
}

fn validate_structure(ticket: &Ticket, expected: &ExpectedTicket<'_>) -> Result<()> {
    ensure!(ticket.schema == SCHEMA, "Unknown CLI update ticket schema");
    ensure!(
        canonical_hex::<16>(&ticket.nonce)? != [0; 16] && ticket.nonce == expected.nonce,
        "CLI update transaction nonce does not match"
    );
    ensure!(
        ticket.owner == expected.owner
            && ticket.repository == GITHUB_REPO_PATH
            && ticket.target == expected.target
            && !ticket.target.is_empty(),
        "CLI update owner, official repository or platform does not match"
    );
    let original = validate_proof(&ticket.original, expected.original_receipt)?;
    let replacement = validate_proof(&ticket.replacement, expected.replacement_receipt)?;
    ensure!(original < replacement, "CLI update must increase version");
    ensure!(
        ticket.original.receipt_sha256 != ticket.replacement.receipt_sha256
            && ticket.original.binary_sha256 != ticket.replacement.binary_sha256,
        "CLI update does not describe a distinct replacement"
    );
    Ok(())
}

/// The verifier must use the embedded official public key and fixed runtime policy,
/// and authenticate these exact bytes against the version named by the proof. This
/// must work for the old version even when the helper's own version is newer.
pub(crate) fn verify_ticket(
    ticket: Ticket,
    expected: &ExpectedTicket<'_>,
    mut authenticate: impl FnMut(&[u8], &str, &str) -> Result<VerifiedManifest>,
) -> Result<VerifiedTicket> {
    validate_structure(&ticket, expected)?;
    for proof in [&ticket.original, &ticket.replacement] {
        let actual = authenticate(proof.manifest.as_bytes(), &proof.signature, &proof.version)
            .map_err(|_| anyhow::anyhow!("CLI update release proof was not authenticated"))?;
        ensure!(
            actual.version == proof.version
                && actual.asset.target == ticket.target
                && actual.asset.sha256 == proof.archive_sha256
                && actual.asset.binary_sha256 == proof.binary_sha256,
            "Authenticated CLI release does not match its update proof"
        );
    }
    Ok(VerifiedTicket(ticket))
}

pub(crate) fn decode_ticket(
    bytes: &[u8],
    expected: &ExpectedTicket<'_>,
    authenticate: impl FnMut(&[u8], &str, &str) -> Result<VerifiedManifest>,
) -> Result<VerifiedTicket> {
    ensure!(
        (1..=MAX_TICKET).contains(&bytes.len()),
        "Invalid CLI update ticket size"
    );
    let ticket = serde_json::from_slice(bytes)
        .map_err(|_| anyhow::anyhow!("Invalid CLI update ticket encoding"))?;
    verify_ticket(ticket, expected, authenticate)
}

#[cfg(test)]
#[path = "tests/cli_update_ticket.rs"]
mod tests;
