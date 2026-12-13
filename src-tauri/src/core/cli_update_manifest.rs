//! Offline verification of the exact bytes emitted by scripts/cli-release.mjs.
//! No network, database access, installer, or runtime override for the release key.
use anyhow::{ensure, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use minisign_verify::{PublicKey, Signature};
use serde::{Deserialize, Serialize};

use super::companion_cli::{version, MAX_BINARY};
use super::config::APP_IDENTIFIER;
use super::skill_store::SCHEMA_VERSION;

pub(super) const MAX_MANIFEST_BYTES: usize = 32768;
pub(super) const MAX_SIGNATURE_BYTES: usize = 4096;

const TARGETS: [(&str, &str); 5] = [
    ("aarch64-apple-darwin", "skilldo-cli-macos-aarch64.tar.gz"),
    ("aarch64-pc-windows-msvc", "skilldo-cli-windows-arm64.zip"),
    ("x86_64-apple-darwin", "skilldo-cli-macos-x86_64.tar.gz"),
    ("x86_64-pc-windows-msvc", "skilldo-cli-windows-x64.zip"),
    ("x86_64-unknown-linux-gnu", "skilldo-cli-linux-x64.tar.gz"),
];

#[derive(Debug, PartialEq, Eq)]
pub enum ReleaseState {
    Current,
    Available,
}

#[derive(Debug)]
pub struct VerifiedManifest {
    pub state: ReleaseState,
    pub version: String,
    pub asset: CliAsset,
}

/// An exact-release proof is not an update decision. It can verify either side
/// of a recovery operation, including an older release. The covered bytes and
/// authenticated projection are kept together and cannot be modified by callers.
pub(crate) struct ExactReleaseProof {
    release: AuthenticatedRelease,
    #[cfg(any(windows, test))]
    manifest: Vec<u8>,
    #[cfg(any(windows, test))]
    signature: Vec<u8>,
}

impl ExactReleaseProof {
    pub(crate) fn version(&self) -> &str {
        &self.release.version
    }

    #[cfg(any(windows, test))]
    pub(crate) fn asset(&self) -> &CliAsset {
        &self.release.asset
    }

    #[cfg(any(windows, test))]
    pub(crate) fn manifest_bytes(&self) -> &[u8] {
        &self.manifest
    }

    #[cfg(any(windows, test))]
    pub(crate) fn signature_bytes(&self) -> &[u8] {
        &self.signature
    }

    pub(super) fn into_bundled_manifest(self) -> Result<VerifiedManifest> {
        ensure!(
            self.version() == env!("CARGO_PKG_VERSION"),
            "Unexpected bundled SkillDo release version"
        );
        Ok(VerifiedManifest {
            state: ReleaseState::Current,
            version: self.release.version,
            asset: self.release.asset,
        })
    }
}

struct AuthenticatedRelease {
    version: String,
    asset: CliAsset,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Manifest {
    schema: u8,
    product: String,
    version: String,
    database_schema: i32,
    assets: Vec<CliAsset>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CliAsset {
    pub target: String,
    pub asset: String,
    pub size: u64,
    pub sha256: String,
    pub binary_size: u64,
    pub binary_sha256: String,
}

/// Current retains the authenticated asset for same-version desktop registration.
/// Only Available is newer. Downgrades, missing targets and migration requests fail.
pub fn verify_manifest(raw: &[u8], signature: &str) -> Result<VerifiedManifest> {
    verify_signature(raw, signature, &embedded_release_key()?)?;
    validate_authenticated(
        raw,
        &tauri::utils::platform::target_triple()?,
        env!("CARGO_PKG_VERSION"),
        SCHEMA_VERSION,
    )
}

/// Reauthenticate persisted release bytes using the embedded official key,
/// this executable's platform and database schema, and a caller-selected exact
/// version. Unlike the latest-release check, recovery does not apply the
/// executable's version as a lower bound.
pub(crate) fn verify_manifest_exact(
    raw: &[u8],
    signature: &str,
    expected_version: &str,
) -> Result<ExactReleaseProof> {
    verify_exact_with_policy(
        raw,
        signature,
        &tauri::utils::platform::target_triple()?,
        expected_version,
        SCHEMA_VERSION,
        &embedded_release_key()?,
    )
}

fn embedded_release_key() -> Result<String> {
    let config: serde_json::Value = serde_json::from_str(include_str!("../../tauri.conf.json"))?;
    config
        .pointer("/plugins/updater/pubkey")
        .and_then(|v| v.as_str())
        .map(str::to_owned)
        .context("Missing embedded SkillDo update key")
}

fn verify_signature(raw: &[u8], signature: &str, key: &str) -> Result<()> {
    ensure!(
        (1..=MAX_MANIFEST_BYTES).contains(&raw.len()),
        "Invalid CLI manifest size"
    );
    ensure!(
        (1..=MAX_SIGNATURE_BYTES).contains(&signature.len()),
        "Invalid CLI signature size"
    );
    let key = String::from_utf8(STANDARD.decode(key)?)?;
    let signature = signature
        .strip_suffix("\r\n")
        .or_else(|| signature.strip_suffix('\n'))
        .unwrap_or(signature);
    let text = String::from_utf8(STANDARD.decode(signature)?)?;
    // minisign-verify accepts trailing lines. Require one complete Tauri signature only.
    ensure!(
        key.lines().count() == 2 && text.lines().count() == 4,
        "Invalid CLI signature envelope"
    );
    PublicKey::decode(&key)?
        .verify(raw, &Signature::decode(&text)?, false)
        .context("CLI manifest signature rejected")
}

fn valid_hash(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn validate_authenticated(
    raw: &[u8],
    target: &str,
    installed: &str,
    schema: i32,
) -> Result<VerifiedManifest> {
    let (release, parsed) = authenticated_release(raw, target, schema)?;
    let state = match parsed.cmp(&version(installed)?) {
        std::cmp::Ordering::Less => anyhow::bail!("CLI downgrade rejected"),
        std::cmp::Ordering::Equal => ReleaseState::Current,
        std::cmp::Ordering::Greater => ReleaseState::Available,
    };
    Ok(VerifiedManifest {
        state,
        version: release.version,
        asset: release.asset,
    })
}

fn verify_exact_with_policy(
    raw: &[u8],
    signature: &str,
    target: &str,
    expected_version: &str,
    schema: i32,
    key: &str,
) -> Result<ExactReleaseProof> {
    verify_signature(raw, signature, key)?;
    let expected = release_version(expected_version)?;
    let (release, parsed) = authenticated_release(raw, target, schema)?;
    ensure!(
        parsed == expected,
        "Unexpected exact SkillDo release version"
    );
    Ok(ExactReleaseProof {
        release,
        #[cfg(any(windows, test))]
        manifest: raw.to_vec(),
        #[cfg(any(windows, test))]
        signature: signature.as_bytes().to_vec(),
    })
}

/// Strict stable version syntax, also used before constructing a fixed tag URL.
pub(super) fn release_version(value: &str) -> Result<[u64; 3]> {
    let release = version(value)?;
    ensure!(
        release.iter().all(|&n| n < (1u64 << 53)),
        "Unsupported CLI version"
    );
    Ok(release)
}

fn authenticated_release(
    raw: &[u8],
    target: &str,
    schema: i32,
) -> Result<(AuthenticatedRelease, [u64; 3])> {
    let manifest: Manifest = serde_json::from_slice(raw).context("Invalid CLI manifest")?;
    let mut canonical = serde_json::to_vec(&manifest)?;
    canonical.push(b'\n');
    ensure!(canonical == raw, "Noncanonical CLI manifest");
    ensure!(
        manifest.schema == 1 && manifest.product == format!("{APP_IDENTIFIER}.cli"),
        "Wrong CLI product or manifest schema"
    );
    // An update crossing a DB schema boundary needs a separate migration contract.
    ensure!(
        manifest.database_schema == schema,
        "Incompatible SkillDo database schema"
    );
    let parsed = release_version(&manifest.version)?;

    ensure!(
        manifest.assets.len() == TARGETS.len(),
        "Incomplete CLI release"
    );
    for (item, (triple, filename)) in manifest.assets.iter().zip(TARGETS) {
        ensure!(
            item.target == triple && item.asset == filename,
            "Unexpected CLI target or asset"
        );
        ensure!(
            (1..=MAX_BINARY).contains(&item.size)
                && (1..=MAX_BINARY).contains(&item.binary_size)
                && valid_hash(&item.sha256)
                && valid_hash(&item.binary_sha256),
            "Invalid CLI asset size or digest"
        );
    }
    let asset = manifest
        .assets
        .into_iter()
        .find(|item| item.target == target)
        .context("No CLI release for the selected platform")?;
    Ok((
        AuthenticatedRelease {
            version: manifest.version,
            asset,
        },
        parsed,
    ))
}

#[cfg(test)]
#[path = "tests/cli_update_manifest.rs"]
mod tests;
