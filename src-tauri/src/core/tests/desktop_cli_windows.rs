use super::*;
use crate::core::cli_update_manifest::{CliAsset, ReleaseState};
use crate::core::config::CLI_NAME;
use std::fs::{self, OpenOptions};
use std::os::windows::fs::OpenOptionsExt;
use std::path::PathBuf;

const A: &[u8] = b"desktop release A (synthetic, not executable)";
const B: &[u8] = b"desktop release B (synthetic, not executable)";
const RECEIPT: &str = ".skilldo-cli.json";

struct Fixture {
    _tmp: tempfile::TempDir,
    bin: PathBuf,
    command: PathBuf,
    approval: Approval,
    receipt: Vec<u8>,
}

fn target() -> String {
    format!("{}-pc-windows-msvc", std::env::consts::ARCH)
}

fn auth(raw: &[u8], signature: &str, version: &str) -> Result<VerifiedManifest> {
    let payload = match (raw, signature, version) {
        (b"release-A", "dGVzdA==", "1.0.1") => A,
        (b"release-B", "dGVzdA==", "1.0.2") => B,
        _ => anyhow::bail!("Unrecognized synthetic release"),
    };
    Ok(VerifiedManifest {
        state: ReleaseState::Current,
        version: version.into(),
        asset: CliAsset {
            target: target(),
            asset: "fixture.zip".into(),
            size: 1,
            sha256: hex::encode(digest(raw)),
            binary_size: payload.len() as u64,
            binary_sha256: hex::encode(digest(payload)),
        },
    })
}

impl Fixture {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().canonicalize().unwrap();
        let command = bin.join(format!("{CLI_NAME}.exe"));
        let release_proof = |version: &'static str, marker: &'static str| {
            let result = auth(marker.as_bytes(), "dGVzdA==", version).unwrap();
            let receipt = serde_json::to_vec(&serde_json::json!({
                "schema": 1,
                "owner": "desktop",
                "identity": {
                    "product": format!("{APP_IDENTIFIER}.cli"),
                    "target": target(),
                    "version": version,
                    "binarySha256": result.asset.binary_sha256,
                },
            }))
            .unwrap();
            let release = ReleaseProof {
                version: version.into(),
                archive_sha256: result.asset.sha256,
                binary_sha256: result.asset.binary_sha256,
                receipt_sha256: hex::encode(digest(&receipt)),
                manifest: marker.into(),
                signature: "dGVzdA==".into(),
            };
            (release, receipt)
        };
        let (original, receipt) = release_proof("1.0.1", "release-A");
        let (replacement, replacement_receipt) = release_proof("1.0.2", "release-B");
        let nonce = "01010101010101010101010101010101";
        let owner = Owner::Desktop;
        let original_receipt = digest(&receipt);
        let ticket = verify_ticket(
            Ticket {
                schema: 1,
                nonce: nonce.into(),
                owner,
                repository: GITHUB_REPO_PATH.into(),
                target: target(),
                original,
                replacement,
            },
            &ExpectedTicket {
                nonce,
                owner,
                target: &target(),
                original_receipt,
                replacement_receipt: digest(&replacement_receipt),
            },
            auth,
        )
        .unwrap();
        fs::write(&command, A).unwrap();
        fs::write(bin.join(RECEIPT), &receipt).unwrap();
        Self {
            _tmp: tmp,
            bin,
            command,
            receipt,
            approval: Approval {
                ticket,
                original_receipt,
                replacement_receipt,
            },
        }
    }

    fn assert_a_untouched(&self) {
        assert_eq!(fs::read(&self.command).unwrap(), A);
        assert_eq!(fs::read(self.bin.join(RECEIPT)).unwrap(), self.receipt);
        assert!(!self.bin.join(".skilldo-cli.update-ticket").exists());
        assert!(!self.bin.join(".skilldo-cli.next").exists());
        assert!(!self.bin.join(".skilldo-cli.previous").exists());
    }
}

#[test]
fn successful_promotion_uses_same_ticket_for_binary_receipt_and_verified_cleanup() {
    let f = Fixture::new();
    let checked = std::cell::Cell::new(false);
    promote(&f.bin, &f.approval, B, auth, || {
        assert_eq!(fs::read(&f.command).unwrap(), B);
        assert_eq!(
            fs::read(f.bin.join(RECEIPT)).unwrap(),
            f.approval.replacement_receipt
        );
        assert_eq!(fs::read(f.bin.join(".skilldo-cli.previous")).unwrap(), A);
        checked.set(true);
        Ok(RecoveryDecision::Complete)
    })
    .unwrap();
    assert!(checked.get());
}

#[test]
fn a_busy_current_binary_and_untrusted_both_leave_the_old_installation_intact() {
    let f = Fixture::new();
    let busy = OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(&f.command)
        .unwrap();
    assert!(promote(&f.bin, &f.approval, B, auth, || panic!("cleanup")).is_err());
    drop(busy);
    f.assert_a_untouched();
    assert!(promote(&f.bin, &f.approval, b"tampered", auth, || panic!("cleanup")).is_err());
    f.assert_a_untouched();
}

#[test]
fn unknown_helper_is_not_executed_removed_or_overwritten() {
    let f = Fixture::new();
    let helper = f.bin.join(HELPER_NAME);
    fs::write(&helper, b"foreign").unwrap();
    assert!(promote(&f.bin, &f.approval, B, auth, || panic!("cleanup")).is_err());
    f.assert_a_untouched();
    assert_eq!(fs::read(helper).unwrap(), b"foreign");
}

#[test]
fn no_success_without_confirmed_health_and_retireable_recovery() {
    let f = Fixture::new();
    assert!(promote(&f.bin, &f.approval, B, auth, || anyhow::bail!("health")).is_err());
    assert_eq!(fs::read(f.bin.join(".skilldo-cli.previous")).unwrap(), A);
    assert!(f.bin.join(".skilldo-cli.update-ticket").exists());
}

#[test]
fn restart_never_calls_registration_for_b_with_a_retained_transaction() {
    let f = Fixture::new();
    let result = promote(&f.bin, &f.approval, B, auth, || anyhow::bail!("health"));
    assert!(result.is_err());
    assert_eq!(fs::read(&f.command).unwrap(), B);
    assert_eq!(
        fs::read(f.bin.join(RECEIPT)).unwrap(),
        f.approval.replacement_receipt
    );
    let recheck = register_when_quiescent(&f.bin, || panic!("false Current on restart"));
    assert!(recheck.is_err());
    assert_eq!(fs::read(f.bin.join(".skilldo-cli.previous")).unwrap(), A);
}

#[test]
fn first_registration_is_permitted_without_an_existing_bin_directory() {
    let f = Fixture::new();
    let absent = f.bin.join("new-user-bin");
    let result = register_when_quiescent(&absent, || {
        Ok(Registration {
            state: State::Installed,
            command: absent.join(companion_cli::command_name()),
            on_path: false,
        })
    });
    assert_eq!(result.unwrap().state, State::Installed);
}
