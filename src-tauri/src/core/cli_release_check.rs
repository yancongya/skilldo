//! Read-only release check. It deliberately does not open the SkillDo database.
use std::{io::Read, time::Duration};

use anyhow::{ensure, Context, Result};
use reqwest::{blocking::Client, redirect::Policy, Url};

use super::cli_update_archive::verified_binary;
use super::cli_update_manifest::{
    release_version, verify_manifest, verify_manifest_exact, CliAsset, ExactReleaseProof,
    ReleaseState, VerifiedManifest, MAX_MANIFEST_BYTES, MAX_SIGNATURE_BYTES,
};
use super::config::GITHUB_REPO_PATH;

#[derive(Clone, Copy)]
enum ReleaseLocation<'a> {
    Latest,
    Exact(&'a str),
}

fn allowed_release_url(url: &Url) -> bool {
    if url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port_or_known_default() != Some(443)
        || url.fragment().is_some()
    {
        return false;
    }
    match url.host_str() {
        Some("github.com") => {
            url.path()
                .starts_with(&format!("/{GITHUB_REPO_PATH}/releases/"))
                && url.query().is_none()
        }
        Some("release-assets.githubusercontent.com" | "objects.githubusercontent.com") => true,
        _ => false,
    }
}

fn client() -> Result<Client> {
    Ok(Client::builder()
        .user_agent(concat!("SkillDo/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(25))
        .redirect(Policy::custom(|attempt| {
            if attempt.previous().len() < 6 && allowed_release_url(attempt.url()) {
                attempt.follow()
            } else {
                attempt.error("untrusted SkillDo release redirect")
            }
        }))
        .build()?)
}

fn release_url(location: ReleaseLocation<'_>, name: &str) -> Result<Url> {
    // No caller can substitute an arbitrary tag, path, host or asset URL.
    ensure!(
        !name.is_empty()
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b".-_".contains(&byte))
            && !matches!(name, "." | ".."),
        "Invalid SkillDo release asset name"
    );
    let tag_path = match location {
        ReleaseLocation::Latest => "latest/download".to_owned(),
        ReleaseLocation::Exact(version) => {
            release_version(version)?;
            format!("download/v{version}")
        }
    };
    let url = Url::parse(&format!(
        "https://github.com/{GITHUB_REPO_PATH}/releases/{tag_path}/{name}"
    ))?;
    ensure!(allowed_release_url(&url), "Invalid SkillDo release URL");
    Ok(url)
}

fn release_asset(
    client: &Client,
    location: ReleaseLocation<'_>,
    name: &str,
    limit: u64,
    timeout: Duration,
) -> Result<Vec<u8>> {
    let response = client
        .get(release_url(location, name)?)
        .timeout(timeout)
        .send()
        .map_err(|_| anyhow::anyhow!("Unable to read SkillDo release asset"))?;
    ensure!(
        response.status().is_success(),
        "SkillDo release asset unavailable (HTTP {})",
        response.status()
    );
    ensure!(
        !response.content_length().is_some_and(|n| n > limit),
        "SkillDo release asset exceeds size limit"
    );
    read_bounded(response, limit)
}

fn read_bounded(reader: impl Read, limit: u64) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    reader
        .take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| anyhow::anyhow!("Unable to read complete SkillDo release asset"))?;
    ensure!(
        !bytes.is_empty() && bytes.len() as u64 <= limit,
        "Invalid SkillDo release asset length"
    );
    Ok(bytes)
}

/// Reads only the signed release metadata. Never downloads or executes a binary.
pub fn check_stable_release() -> Result<VerifiedManifest> {
    read_latest_manifest(&client()?)
}

/// Never use latest for registration: the adjacent binary belongs to this release.
pub(super) fn check_bundled_release() -> Result<VerifiedManifest> {
    fetch_exact_release(env!("CARGO_PKG_VERSION"))?.into_bundled_manifest()
}

fn read_release_metadata(
    http: &Client,
    location: ReleaseLocation<'_>,
) -> Result<(Vec<u8>, String)> {
    let timeout = Duration::from_secs(25);
    let raw = release_asset(
        http,
        location,
        "cli-update.json",
        MAX_MANIFEST_BYTES as u64,
        timeout,
    )?;
    let signature = release_asset(
        http,
        location,
        "cli-update.json.sig",
        MAX_SIGNATURE_BYTES as u64,
        timeout,
    )?;
    Ok((
        raw,
        String::from_utf8(signature).context("Invalid SkillDo signature text")?,
    ))
}

fn read_latest_manifest(http: &Client) -> Result<VerifiedManifest> {
    let (raw, signature) = read_release_metadata(http, ReleaseLocation::Latest)?;
    verify_manifest(&raw, &signature)
}

/// Retrieve and authenticate the original metadata bytes from the official
/// fixed stable tag. Never fall back to latest or accept a URL from a caller.
pub(crate) fn fetch_exact_release(expected_version: &str) -> Result<ExactReleaseProof> {
    let (raw, signature) =
        read_release_metadata(&client()?, ReleaseLocation::Exact(expected_version))?;
    verify_manifest_exact(&raw, &signature, expected_version)
}

/// Fetch only the platform binary named and hashed by the authenticated proof.
/// Recovery code is responsible for deciding which exact release is authorized.
#[cfg(windows)]
pub(crate) fn fetch_exact_binary(proof: &ExactReleaseProof) -> Result<Vec<u8>> {
    download_binary(&client()?, proof.version(), proof.asset())
}

fn download_binary(http: &Client, version: &str, asset: &CliAsset) -> Result<Vec<u8>> {
    let timeout = Duration::from_secs(if asset.size > 64 * 1024 { 120 } else { 25 });
    let archive = release_asset(
        http,
        ReleaseLocation::Exact(version),
        &asset.asset,
        asset.size,
        timeout,
    )?;
    verified_binary(asset, &archive)
}

/// Fetch a newer, verified standalone binary without writing to disk or launching it.
pub fn fetch_stable_binary() -> Result<(VerifiedManifest, Vec<u8>)> {
    let http = client()?;
    let release = read_latest_manifest(&http)?;
    ensure!(
        release.state == ReleaseState::Available,
        "No newer signed SkillDo CLI release"
    );
    let bytes = download_binary(&http, &release.version, &release.asset)?;
    Ok((release, bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_manifest_is_pinned_to_the_running_version() {
        let version = env!("CARGO_PKG_VERSION");
        for name in ["cli-update.json", "cli-update.json.sig"] {
            let url = release_url(ReleaseLocation::Exact(version), name).unwrap();
            assert_eq!(
                url.as_str(),
                format!(
                    "https://github.com/{GITHUB_REPO_PATH}/releases/download/v{version}/{name}"
                )
            );
        }
    }

    #[test]
    fn exact_metadata_is_pinned_and_rejects_nonstable_tags_and_url_inputs() {
        for name in ["cli-update.json", "cli-update.json.sig"] {
            let latest = release_url(ReleaseLocation::Latest, name).unwrap();
            assert!(latest.path().ends_with(&format!("/latest/download/{name}")));
            for version in ["0.7.23", "0.7.25"] {
                let exact = release_url(ReleaseLocation::Exact(version), name).unwrap();
                assert!(exact
                    .path()
                    .ends_with(&format!("/download/v{version}/{name}")));
            }
            for version in [
                "latest",
                "v0.7.25",
                "0.07.25",
                "0.7.25-rc.1",
                "0.7.25+meta",
                "0.7.25?query",
                "0.7.25#fragment",
                "../latest",
                "9007199254740992.0.0",
                "https://example.org/0.7.25",
            ] {
                assert!(release_url(ReleaseLocation::Exact(version), name).is_err());
            }
        }
        for name in [
            "..",
            "../other",
            "path/asset",
            "?query",
            "#fragment",
            "%2Fasset",
        ] {
            assert!(release_url(ReleaseLocation::Exact("0.7.25"), name).is_err());
        }
    }

    #[test]
    fn transport_reads_at_most_limit_plus_one_and_never_returns_partial_oversize() {
        let mut reader = std::io::repeat(b'x').take((MAX_MANIFEST_BYTES + 10) as u64);
        assert!(read_bounded(&mut reader, MAX_MANIFEST_BYTES as u64).is_err());
        assert_eq!(reader.limit(), 9);
        assert_eq!(read_bounded(&b"bytes"[..], 5).unwrap(), b"bytes");
        assert!(read_bounded(&b""[..], 5).is_err());
    }

    #[test]
    fn follows_only_official_https_release_hosts() {
        for url in [
            "https://github.com/yancongya/skilldo/releases/latest/download/cli-update.json",
            "https://github.com/yancongya/skilldo/releases/download/v1.1.1/cli-update.json.sig",
            "https://release-assets.githubusercontent.com/deployed?a=b",
        ] {
            assert!(allowed_release_url(&Url::parse(url).unwrap()));
        }
        for url in [
            "https://github.com/other/project/releases/download/anything",
            "https://github.com/yancongya/skilldo/issues/1",
            "https://github.com:444/yancongya/skilldo/releases/latest/download/cli-update.json",
            "https://github.com/yancongya/skilldo/releases/latest/download/cli-update.json?unsafe",
            "https://release-assets.githubusercontent.com/deployed#fragment",
            "http://release-assets.githubusercontent.com/deployed",
            "https://release-assets.githubusercontent.com.example.com/deployed",
            "https://a:b@release-assets.githubusercontent.com/deployed",
            "file:///cli-update.json",
        ] {
            assert!(!allowed_release_url(&Url::parse(url).unwrap()));
        }
    }
}
