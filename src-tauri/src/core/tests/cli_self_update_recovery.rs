use super::*;
use crate::core::cli_update_manifest::{CliAsset, ReleaseState};
use crate::core::config::GITHUB_REPO_PATH;
use std::cell::Cell;

const NONCE: &str = "33ee7100dca844d6a50594d321407fbe";

fn receipt(owner: Owner, target: &str, version: &str, hex_digit: &str) -> Vec<u8> {
    let owner = match owner {
        Owner::Desktop => "desktop",
        Owner::Standalone => "standalone",
    };
    serde_json::to_vec(&FixtureReceipt {
        schema: 1,
        owner,
        identity: CliIdentity {
            product: format!("{APP_IDENTIFIER}.cli"),
            target: target.into(),
            version: version.into(),
            binary_sha256: hex_digit.repeat(64),
        },
    })
    .unwrap()
}

#[derive(serde::Serialize)]
struct FixtureReceipt<'a> {
    schema: u8,
    owner: &'a str,
    identity: CliIdentity,
}

fn fixture(owner: Owner) -> (String, Ticket, Vec<u8>, Vec<u8>) {
    let target = tauri::utils::platform::target_triple().unwrap();
    let old = receipt(owner, &target, "1.2.3", "a");
    let new = receipt(owner, &target, "1.2.4", "b");
    let release = |version: &str, hex_digit: &str, receipt: &[u8]| ReleaseProof {
        version: version.into(),
        archive_sha256: "c".repeat(64),
        binary_sha256: hex_digit.repeat(64),
        receipt_sha256: hex::encode(digest(receipt)),
        manifest: format!("raw bytes for {version}\r\n"),
        signature: "c2ln\r\n".into(),
    };
    let ticket = Ticket {
        schema: 1,
        nonce: NONCE.into(),
        owner,
        repository: GITHUB_REPO_PATH.into(),
        target: target.clone(),
        original: release("1.2.3", "a", &old),
        replacement: release("1.2.4", "b", &new),
    };
    (target, ticket, old, new)
}

fn verify_fixture(
    target: &str,
    raw: &[u8],
    signature: &str,
    version: &str,
) -> Result<VerifiedManifest> {
    ensure!(
        raw == format!("raw bytes for {version}\r\n").as_bytes() && signature == "c2ln\r\n",
        "wrong raw proof"
    );
    let digit = match version {
        "1.2.3" => "a",
        "1.2.4" => "b",
        _ => anyhow::bail!("unknown fixture version"),
    };
    Ok(VerifiedManifest {
        version: version.into(),
        state: ReleaseState::Current,
        asset: CliAsset {
            target: target.into(),
            asset: "fixture".into(),
            size: 1,
            sha256: "c".repeat(64),
            binary_size: 1,
            binary_sha256: digit.repeat(64),
        },
    })
}

#[test]
fn explicit_recovery_rebuilds_both_exact_receipts_without_changing_owner() {
    for owner in [Owner::Desktop, Owner::Standalone] {
        let (target, ticket, old, new) = fixture(owner);
        let raw = serde_json::to_vec(&ticket).unwrap();
        for (observed, phase) in [
            (&old, ReceiptState::Original),
            (&new, ReceiptState::Replacement),
        ] {
            let calls = Cell::new(0);
            let plan = authorize_transaction(
                Operation::Resume,
                &raw,
                observed,
                NONCE,
                &target,
                "1.2.4",
                |m, s, v| {
                    calls.set(calls.get() + 1);
                    verify_fixture(&target, m, s, v)
                },
            )
            .unwrap();
            assert_eq!(calls.get(), 2);
            assert_eq!(plan.state, phase);
            assert_eq!(plan.owner, owner);
            assert_eq!(plan.new_receipt, new);
            assert_eq!(plan.ticket_hash, digest(&raw));
            assert_eq!(plan.old_receipt_hash, digest(&old));
        }
    }
}

#[test]
fn running_a_wrong_nonce_noncanonical_receipts_and_unknown_owner_all_stop() {
    let (target, ticket, old, new) = fixture(Owner::Desktop);
    let raw = serde_json::to_vec(&ticket).unwrap();
    let verify = |m: &[u8], s: &str, v: &str| verify_fixture(&target, m, s, v);
    assert!(authorize_transaction(
        Operation::Resume,
        &raw,
        &old,
        NONCE,
        &target,
        "1.2.3",
        verify
    )
    .is_err());
    assert!(authorize_transaction(
        Operation::Resume,
        &raw,
        &old,
        &"f".repeat(32),
        &target,
        "1.2.4",
        verify
    )
    .is_err());
    for mut receipt in [old, new] {
        receipt.push(b' ');
        assert!(authorize_transaction(
            Operation::Resume,
            &raw,
            &receipt,
            NONCE,
            &target,
            "1.2.4",
            verify
        )
        .is_err());
    }
    let alternate = receipt(Owner::Standalone, &target, "1.2.4", "b");
    assert!(authorize_transaction(
        Operation::Resume,
        &raw,
        &alternate,
        NONCE,
        &target,
        "1.2.4",
        verify
    )
    .is_err());
}

#[test]
fn unknown_or_modified_signed_projection_cannot_authorize_recovery() {
    let (target, mut ticket, old, new) = fixture(Owner::Desktop);
    let verify = |m: &[u8], s: &str, v: &str| verify_fixture(&target, m, s, v);
    let mut noncanonical = serde_json::to_vec(&ticket).unwrap();
    noncanonical.push(b'\n');
    assert!(authorize_transaction(
        Operation::Resume,
        &noncanonical,
        &old,
        NONCE,
        &target,
        "1.2.4",
        verify
    )
    .is_err());

    ticket.original.signature = "dGFtcGVyZWQ=".into();
    let raw = serde_json::to_vec(&ticket).unwrap();
    assert!(authorize_transaction(
        Operation::Resume,
        &raw,
        &new,
        NONCE,
        &target,
        "1.2.4",
        verify
    )
    .is_err());
    ticket.original.signature = "c2ln\r\n".into();

    ticket.original.receipt_sha256 = "d".repeat(64);
    let raw = serde_json::to_vec(&ticket).unwrap();
    assert!(authorize_transaction(
        Operation::Resume,
        &raw,
        &new,
        NONCE,
        &target,
        "1.2.4",
        verify
    )
    .is_err());
    ticket.original.receipt_sha256 = hex::encode(digest(&old));
    let mut raw = serde_json::to_string(&ticket).unwrap();
    raw.insert_str(1, "\"phase\":\"switched\",");
    assert!(authorize_transaction(
        Operation::Resume,
        raw.as_bytes(),
        &new,
        NONCE,
        &target,
        "1.2.4",
        verify
    )
    .is_err());
}

#[test]
fn only_nonzero_lowercase_nonces_and_exact_local_disk_paths_are_eligible() {
    assert!(validate_nonce(NONCE).is_ok());
    for nonce in ["", "0", &"0".repeat(32), &"F".repeat(32), &"g".repeat(32)] {
        assert!(validate_nonce(nonce).is_err());
    }

    let fixed = Path::new(r"C:\Users\u\AppData\Local\SkillDo\bin\skilldo.exe");
    assert!(exact_local_path(
        fixed,
        Path::new(r"\\?\C:\Users\u\AppData\Local\SkillDo\bin\skilldo.exe")
    ));
    for path in [
        r"skilldo.exe",
        r"D:\Users\u\AppData\Local\SkillDo\bin\skilldo.exe",
        r"C:\Users\u\AppData\Local\SkillDo\bin\SKILLDO.EXE",
        r"C:\Users\u\AppData\Local\SkillDo\bin\skilldo.exe:ads",
        r"C:\Users\u\AppData\Local\SkillDo\bin\stage\..\skilldo.exe",
        r"C:\Users\u\AppData\Local\SkillDo\bin\skilldo-update-helper.exe",
        r"\\example\share\skilldo.exe",
    ] {
        assert!(!exact_local_path(fixed, Path::new(path)));
    }
}

#[test]
fn cancellation_requires_running_a_confirmed_owner_original_receipt_and_two_signed_proofs() {
    for owner in [Owner::Desktop, Owner::Standalone] {
        let (target, mut ticket, old, new) = fixture(owner);
        let raw = serde_json::to_vec(&ticket).unwrap();
        let verify = |m: &[u8], s: &str, v: &str| verify_fixture(&target, m, s, v);
        let calls = Cell::new(0);
        let approved = authorize_transaction(
            Operation::Cancel,
            &raw,
            &old,
            NONCE,
            &target,
            "1.2.3",
            |m, s, v| {
                calls.set(calls.get() + 1);
                verify(m, s, v)
            },
        )
        .unwrap();
        assert_eq!(calls.get(), 2);
        assert_eq!(approved.ticket_hash, digest(&raw));
        assert_eq!(approved.state, ReceiptState::Original);
        for (receipt, nonce, runtime) in [
            (&old, NONCE, "1.2.4"),
            (&new, NONCE, "1.2.3"),
            (&new, NONCE, "1.2.4"),
            (&old, &"0".repeat(32), "1.2.3"),
        ] {
            assert!(authorize_transaction(
                Operation::Cancel,
                &raw,
                receipt,
                nonce,
                &target,
                runtime,
                verify
            )
            .is_err());
        }
        ticket.replacement.manifest.push(' ');
        let raw = serde_json::to_vec(&ticket).unwrap();
        assert!(authorize_transaction(
            Operation::Cancel,
            &raw,
            &old,
            NONCE,
            &target,
            "1.2.3",
            verify
        )
        .is_err());
    }
}
