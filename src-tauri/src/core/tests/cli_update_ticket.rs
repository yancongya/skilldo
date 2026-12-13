use super::*;
use crate::core::cli_update_manifest::{CliAsset, ReleaseState};

const TARGET: &str = "x86_64-pc-windows-msvc";

fn expected() -> ExpectedTicket<'static> {
    ExpectedTicket {
        nonce: "01010101010101010101010101010101",
        owner: Owner::Standalone,
        target: TARGET,
        original_receipt: [3; 32],
        replacement_receipt: [6; 32],
    }
}

fn proof(id: u8) -> ReleaseProof {
    let exact = if id == 1 { "before\r\n" } else { "after\n" };
    ReleaseProof {
        version: format!("1.0.{id}"),
        archive_sha256: hex::encode([id; 32]),
        binary_sha256: hex::encode([id + 1; 32]),
        receipt_sha256: hex::encode([id * 3; 32]),
        manifest: exact.to_string(),
        signature: "dGVzdA==\n".to_string(),
    }
}

fn ticket() -> Ticket {
    let expected = expected();
    Ticket {
        schema: SCHEMA,
        nonce: expected.nonce.to_string(),
        owner: expected.owner,
        repository: GITHUB_REPO_PATH.to_string(),
        target: expected.target.to_string(),
        original: proof(1),
        replacement: proof(2),
    }
}

/// A test seam, not a real signature validator.
fn fake_authenticate(raw: &[u8], sig: &str, release: &str) -> Result<VerifiedManifest> {
    let id = match (raw, sig, release) {
        (b"before\r\n", "dGVzdA==\n", "1.0.1") => 1,
        (b"after\n", "dGVzdA==\n", "1.0.2") => 2,
        _ => anyhow::bail!("test signature mismatch"),
    };
    Ok(VerifiedManifest {
        state: ReleaseState::Current,
        version: release.to_string(),
        asset: CliAsset {
            target: TARGET.to_string(),
            asset: "fixture.zip".to_string(),
            size: 1,
            sha256: hex::encode([id; 32]),
            binary_size: 1,
            binary_sha256: hex::encode([id + 1; 32]),
        },
    })
}

#[test]
fn round_trip_reauthenticates_both_exact_original_payloads_and_signatures() {
    let ticket = verify_ticket(ticket(), &expected(), fake_authenticate).unwrap();
    let raw = ticket.encode().unwrap();
    let mut calls = Vec::new();
    let read = decode_ticket(&raw, &expected(), |data, signature, release| {
        calls.push((data.to_vec(), signature.to_string(), release.to_string()));
        fake_authenticate(data, signature, release)
    })
    .unwrap();
    assert_eq!(
        calls,
        [
            (b"before\r\n".to_vec(), "dGVzdA==\n".into(), "1.0.1".into()),
            (b"after\n".to_vec(), "dGVzdA==\n".into(), "1.0.2".into())
        ]
    );
    assert_eq!(read.ticket().nonce, expected().nonce);
    assert_eq!(read.encode().unwrap(), raw);
}

#[test]
fn structural_validation_is_not_authentication() {
    let mut altered = ticket();
    altered.original.signature = "bm90LXZlcmlmaWVk\n".into();
    assert!(validate_structure(&altered, &expected()).is_ok());
    assert!(verify_ticket(altered, &expected(), fake_authenticate).is_err());

    for change in ["platform", "version", "archive", "binary"] {
        assert!(
            verify_ticket(ticket(), &expected(), |raw, sig, release| {
                let mut proof = fake_authenticate(raw, sig, release)?;
                match change {
                    "platform" => proof.asset.target = "aarch64-apple-darwin".into(),
                    "version" => proof.version = "1.0.0".into(),
                    "archive" => proof.asset.sha256 = hex::encode([9; 32]),
                    "binary" => proof.asset.binary_sha256 = hex::encode([9; 32]),
                    _ => unreachable!(),
                }
                Ok(proof)
            })
            .is_err(),
            "{change}"
        );
    }
}

#[test]
fn rejects_inconsistent_owner_nonce_platform_source_receipts_and_order() {
    for change in [
        "schema",
        "owner",
        "nonce",
        "zero-nonce",
        "target",
        "source",
        "receipt",
        "downgrade",
        "same-version",
        "uncanonical-version",
        "wrong-case",
        "same-binary",
        "details-oversize",
    ] {
        let mut ticket = ticket();
        match change {
            "schema" => ticket.schema += 1,
            "owner" => ticket.owner = Owner::Desktop,
            "nonce" => ticket.nonce = "02020202020202020202020202020202".into(),
            "zero-nonce" => ticket.nonce = "0".repeat(32),
            "target" => ticket.target = "aarch64-apple-darwin".into(),
            "source" => ticket.repository = "example/other".into(),
            "receipt" => ticket.replacement.receipt_sha256 = hex::encode([9; 32]),
            "downgrade" => ticket.replacement.version = "1.0.0".into(),
            "same-version" => ticket.replacement.version = ticket.original.version.clone(),
            "uncanonical-version" => ticket.replacement.version = "01.0.2".into(),
            "wrong-case" => ticket.replacement.binary_sha256 = "AB".repeat(32),
            "same-binary" => {
                ticket.replacement.binary_sha256 = ticket.original.binary_sha256.clone()
            }
            "details-oversize" => ticket.replacement.manifest = "x".repeat(MAX_MANIFEST + 1),
            _ => unreachable!(),
        }
        assert!(
            verify_ticket(ticket, &expected(), |_, _, _| panic!(
                "authenticated {change}"
            ))
            .is_err(),
            "{change}"
        );
    }
}

#[test]
fn rejects_unknown_and_duplicate_fields_before_authentication() {
    let raw = String::from_utf8(serde_json::to_vec(&ticket()).unwrap()).unwrap();
    for bad in [
        raw.replace("\"schema\":1", "\"schema\":1,\"schema\":1"),
        raw.replace("\"schema\":1", "\"schema\":1,\"command\":\"unknown\""),
        raw.replace("\"schema\":1", "\"schema\":1,\"targetPath\":\"unknown\""),
        raw.replace("\"schema\":1", "\"schema\":1,\"secret\":\"unknown\""),
        raw.replace(
            "\"version\":\"1.0.1\"",
            "\"version\":\"1.0.1\",\"version\":\"1.0.1\"",
        ),
        raw.replace(
            "\"version\":\"1.0.1\"",
            "\"version\":\"1.0.1\",\"path\":\"unknown\"",
        ),
        format!("{raw} {{}}"),
        " ".repeat(MAX_TICKET + 1),
    ] {
        assert!(decode_ticket(bad.as_bytes(), &expected(), |_, _, _| panic!(
            "authenticated invalid data"
        ))
        .is_err());
    }
}
