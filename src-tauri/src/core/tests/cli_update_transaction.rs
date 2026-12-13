use super::*;
use crate::core::cli_update_journal::StopReason;
use crate::core::cli_update_manifest::{CliAsset, ReleaseState};
use crate::core::cli_update_ticket::{verify_ticket, ExpectedTicket, Ticket};
use crate::core::config::GITHUB_REPO_PATH;

const A: &[u8] = b"synthetic CLI A";
const B: &[u8] = b"synthetic CLI B";
const C: &[u8] = b"synthetic CLI C";
const NONCE: &str = "12121212121212121212121212121212";

struct Fixture {
    _root: tempfile::TempDir,
    directory: std::path::PathBuf,
    original_receipt: Vec<u8>,
    replacement_receipt: Vec<u8>,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().canonicalize().unwrap();
        let original_receipt = fake_receipt("1.0.1", A, "standalone");
        let replacement_receipt = fake_receipt("1.0.2", B, "standalone");
        fs::write(directory.join(format!("{CLI_NAME}.exe")), A).unwrap();
        fs::write(directory.join(OWNER_FILE), &original_receipt).unwrap();
        Self {
            _root: root,
            directory,
            original_receipt,
            replacement_receipt,
        }
    }

    fn expected(&self) -> ExpectedTicket<'_> {
        ExpectedTicket {
            nonce: NONCE,
            owner: Owner::Standalone,
            target: target(),
            original_receipt: digest(&self.original_receipt),
            replacement_receipt: digest(&self.replacement_receipt),
        }
    }

    fn signed(&self) -> VerifiedTicket {
        let expected = self.expected();
        let ticket = Ticket {
            schema: 1,
            nonce: expected.nonce.into(),
            owner: expected.owner,
            repository: GITHUB_REPO_PATH.into(),
            target: expected.target.into(),
            original: fake_proof(1, A, &self.original_receipt),
            replacement: fake_proof(2, B, &self.replacement_receipt),
        };
        verify_ticket(ticket, &expected, fake_authenticate).unwrap()
    }

    fn inspect(&self, healthy: Option<ContentHash>) -> Result<RecoveryDecision> {
        inspect(
            &self.directory,
            &self.expected(),
            healthy,
            fake_authenticate,
        )
    }

    fn assert_original(&self) {
        assert_eq!(
            fs::read(self.directory.join(format!("{CLI_NAME}.exe"))).unwrap(),
            A
        );
        assert_eq!(
            fs::read(self.directory.join(OWNER_FILE)).unwrap(),
            self.original_receipt
        );
    }

    fn record_b(&self) {
        prepare(&self.directory, &self.signed(), B).unwrap();
        switch_confirmed(&self.directory, &self.expected(), fake_authenticate).unwrap();
        assert_eq!(
            record_receipt(
                &self.directory,
                &self.expected(),
                &self.replacement_receipt,
                fake_authenticate,
            )
            .unwrap(),
            ReceiptCommit::Recorded
        );
    }

    fn assert_b(&self) {
        assert_eq!(
            fs::read(self.directory.join(format!("{CLI_NAME}.exe"))).unwrap(),
            B
        );
        assert_eq!(
            fs::read(self.directory.join(OWNER_FILE)).unwrap(),
            self.replacement_receipt
        );
    }
}

fn target() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "x86_64-pc-windows-msvc",
        "aarch64" => "aarch64-pc-windows-msvc",
        other => panic!("Unsupported fixture machine: {other}"),
    }
}

fn fake_receipt(release: &str, binary: &[u8], owner: &str) -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({
        "schema": 1, "owner": owner, "identity": {
            "product": format!("{APP_IDENTIFIER}.cli"), "target": target(),
            "version": release, "binarySha256": hex::encode(digest(binary))
        }
    }))
    .unwrap()
}

fn fake_proof(id: u8, binary: &[u8], receipt: &[u8]) -> ReleaseProof {
    ReleaseProof {
        version: format!("1.0.{id}"),
        archive_sha256: hex::encode([id; 32]),
        binary_sha256: hex::encode(digest(binary)),
        receipt_sha256: hex::encode(digest(receipt)),
        manifest: format!("fixture {id}\n"),
        signature: "dGVzdA==\r\n".into(),
    }
}

/// A deliberately fake authenticator for Windows filesystem tests only.
fn fake_authenticate(raw: &[u8], sig: &str, release: &str) -> Result<VerifiedManifest> {
    let (id, binary) = match (raw, sig, release) {
        (b"fixture 1\n", "dGVzdA==\r\n", "1.0.1") => (1, A),
        (b"fixture 2\n", "dGVzdA==\r\n", "1.0.2") => (2, B),
        (b"fixture 3\n", "dGVzdA==\r\n", "1.0.3") => (3, C),
        _ => anyhow::bail!("invalid test proof"),
    };
    Ok(VerifiedManifest {
        state: ReleaseState::Current,
        version: release.into(),
        asset: CliAsset {
            target: target().into(),
            asset: "fixture.zip".into(),
            size: 1,
            sha256: hex::encode([id; 32]),
            binary_size: binary.len() as u64,
            binary_sha256: hex::encode(digest(binary)),
        },
    })
}

#[test]
fn prepares_and_reopens_exact_ticket_and_stage_without_touching_installed_pair() {
    let fixture = Fixture::new();
    let signed = fixture.signed();
    assert_eq!(
        prepare(&fixture.directory, &signed, B).unwrap(),
        RecoveryDecision::AwaitSwitchApproval
    );
    fixture.assert_original();
    assert_eq!(
        fs::read(fixture.directory.join(TICKET)).unwrap(),
        signed.encode().unwrap()
    );
    assert_eq!(fs::read(fixture.directory.join(STAGED)).unwrap(), B);
    for name in [PREVIOUS, TICKET_PENDING, STAGE_PENDING] {
        absent(&fixture.directory.join(name)).unwrap();
    }
    assert_eq!(
        fixture.inspect(None).unwrap(),
        RecoveryDecision::AwaitSwitchApproval
    );
    assert!(prepare(&fixture.directory, &signed, B).is_err());
    fixture.assert_original();
}

#[test]
fn bound_ticket_verifies_the_external_hash_expectations_and_real_disk_slot() {
    let fixture = Fixture::new();
    let signed = fixture.signed();
    let directory = &fixture.directory;
    let raw = signed.encode().unwrap();
    prepare(directory, &signed, B).unwrap();
    assert_eq!(
        read_bound_ticket(
            directory,
            &fixture.expected(),
            digest(&raw),
            fake_authenticate
        )
        .unwrap()
        .encode()
        .unwrap(),
        raw
    );
    assert!(
        read_bound_ticket(directory, &fixture.expected(), [0; 32], |_, _, _| {
            panic!("a mismatched outer hash does not enter manifest verification")
        })
        .is_err()
    );
    let bad_expected = ExpectedTicket {
        owner: Owner::Desktop,
        ..fixture.expected()
    };
    assert!(read_bound_ticket(directory, &bad_expected, digest(&raw), fake_authenticate).is_err());
    let path = directory.join(TICKET);
    let alias = directory.join("independent-ticket");
    fs::hard_link(&path, &alias).unwrap();
    assert!(read_bound_ticket(
        directory,
        &fixture.expected(),
        digest(&raw),
        fake_authenticate
    )
    .is_err());
    fs::remove_file(alias).unwrap();
    fs::write(&path, vec![0; MAX_TICKET_BYTES as usize + 1]).unwrap();
    assert!(read_bound_ticket(
        directory,
        &fixture.expected(),
        digest(&raw),
        fake_authenticate
    )
    .is_err());
    fs::remove_file(&path).unwrap();
    let target = tempfile::tempdir().unwrap();
    junction::create(target.path(), &path).unwrap();
    assert!(read_bound_ticket(
        directory,
        &fixture.expected(),
        digest(&raw),
        fake_authenticate
    )
    .is_err());
    junction::delete(&path).unwrap();
    fixture.assert_original();
}

#[test]
fn resume_snapshot_reads_the_pinned_pair_and_wont_ignore_orphaned_slots() {
    let fixture = Fixture::new();
    let directory = &fixture.directory;
    let signed = fixture.signed();
    assert!(snapshot_resume(directory).unwrap().is_none());
    for name in [
        TICKET_PENDING,
        STAGE_PENDING,
        RECEIPT_PENDING,
        STAGED,
        PREVIOUS,
    ] {
        let path = directory.join(name);
        fs::write(&path, b"unknown orphan").unwrap();
        assert!(snapshot_resume(directory).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"unknown orphan");
        fs::remove_file(&path).unwrap();
    }

    let receipt = directory.join(OWNER_FILE);
    let held = open_owned_read(&receipt, MAX_RECEIPT_BYTES, 0)
        .unwrap()
        .unwrap();
    assert!(snapshot_resume(directory).is_err());
    drop(held);
    prepare(directory, &signed, B).unwrap();
    let observed = snapshot_resume(directory).unwrap().unwrap();
    assert_eq!(observed.ticket, signed.encode().unwrap());
    assert_eq!(observed.receipt, fixture.original_receipt);

    switch_confirmed(directory, &fixture.expected(), fake_authenticate).unwrap();
    let pending = directory.join(RECEIPT_PENDING);
    fs::write(&pending, &fixture.replacement_receipt).unwrap();
    // The installed receipt is returned, never the interrupted pending one.
    assert_eq!(
        snapshot_resume(directory).unwrap().unwrap().receipt,
        fixture.original_receipt
    );
    assert_eq!(
        record_receipt(
            directory,
            &fixture.expected(),
            &fixture.replacement_receipt,
            fake_authenticate
        )
        .unwrap(),
        ReceiptCommit::Recorded
    );
    assert_eq!(
        snapshot_resume(directory).unwrap().unwrap().receipt,
        fixture.replacement_receipt
    );
    let alias = directory.join("unrelated-receipt");
    fs::hard_link(&receipt, &alias).unwrap();
    assert!(snapshot_resume(directory).is_err());
    fs::remove_file(alias).unwrap();
    fs::remove_file(&receipt).unwrap();
    assert!(snapshot_resume(directory).is_err());
    assert_eq!(
        fs::read(directory.join(TICKET)).unwrap(),
        signed.encode().unwrap()
    );
}

#[test]
fn rejects_bad_content_unknown_paths_or_another_owner_before_preparation() {
    let fixture = Fixture::new();
    let signed = fixture.signed();
    assert!(prepare(&fixture.directory, &signed, b"wrong").is_err());
    fixture.assert_original();
    absent(&fixture.directory.join(TICKET)).unwrap();
    absent(&fixture.directory.join(STAGED)).unwrap();

    for name in [TICKET, STAGED, PREVIOUS, TICKET_PENDING, STAGE_PENDING] {
        let path = fixture.directory.join(name);
        fs::write(&path, b"unknown preexisting artifact").unwrap();
        assert!(prepare(&fixture.directory, &signed, B).is_err());
        fixture.assert_original();
        assert_eq!(fs::read(&path).unwrap(), b"unknown preexisting artifact");
        fs::remove_file(path).unwrap();
    }

    let mut another = Fixture::new();
    another.original_receipt = fake_receipt("1.0.1", A, "desktop");
    fs::write(
        another.directory.join(OWNER_FILE),
        &another.original_receipt,
    )
    .unwrap();
    assert!(prepare(&another.directory, &another.signed(), B).is_err());
    another.assert_original();
    absent(&another.directory.join(TICKET)).unwrap();
}

#[test]
fn classifies_interruption_evidence_without_executing_or_cleaning_anything() {
    use RecoveryDecision::{Cleanup, Complete, RecordReceipt, Stop};
    use StopReason::*;

    let fixture = Fixture::new();
    prepare(&fixture.directory, &fixture.signed(), B).unwrap();
    let current = fixture.directory.join(format!("{CLI_NAME}.exe"));
    let stage = fixture.directory.join(STAGED);
    let previous = fixture.directory.join(PREVIOUS);
    let receipt = fixture.directory.join(OWNER_FILE);

    // Simulate loss of the stage before any switching side effect.
    fs::remove_file(&stage).unwrap();
    assert_eq!(fixture.inspect(None).unwrap(), Stop(MissingStage));
    fixture.assert_original();

    // A deliberately controlled simulation of a completed switch, not execution of the CLI.
    fs::write(&current, B).unwrap();
    assert_eq!(fixture.inspect(None).unwrap(), Stop(MissingPrevious));
    fs::write(&previous, A).unwrap();
    assert_eq!(fixture.inspect(None).unwrap(), RecordReceipt);
    assert_eq!(fs::read(&receipt).unwrap(), fixture.original_receipt);
    assert_eq!(fs::read(&previous).unwrap(), A);

    fs::write(&receipt, &fixture.replacement_receipt).unwrap();
    assert_eq!(
        fixture.inspect(None).unwrap(),
        Stop(UnverifiedReplacementHealth)
    );
    assert_eq!(
        fixture.inspect(Some(digest(A))).unwrap(),
        Stop(UnverifiedReplacementHealth)
    );
    assert_eq!(
        fixture.inspect(Some(digest(B))).unwrap(),
        Cleanup {
            stage: false,
            previous: true
        }
    );
    assert_eq!(fs::read(&previous).unwrap(), A);

    fs::remove_file(&previous).unwrap();
    assert_eq!(fixture.inspect(Some(digest(B))).unwrap(), Complete);
    assert_eq!(fs::read(&receipt).unwrap(), fixture.replacement_receipt);
    assert_eq!(fs::read(&current).unwrap(), B);
}

#[test]
fn refuses_redirected_install_and_artifact_paths_and_unauthentic_handoff() {
    let fixture = Fixture::new();
    let parent = tempfile::tempdir().unwrap();
    let link = parent.path().join("redirected-bin");
    junction::create(&fixture.directory, &link).unwrap();
    assert!(prepare(&link, &fixture.signed(), B).is_err());
    absent(&fixture.directory.join(TICKET)).unwrap();
    junction::delete(&link).unwrap();

    prepare(&fixture.directory, &fixture.signed(), B).unwrap();
    let state = inspect(&fixture.directory, &fixture.expected(), None, |_, _, _| {
        anyhow::bail!("unverified fixture")
    });
    assert!(state.is_err());

    let stage = fixture.directory.join(STAGED);
    fs::remove_file(&stage).unwrap();
    junction::create(parent.path(), &stage).unwrap();
    assert_eq!(
        fixture.inspect(None).unwrap(),
        RecoveryDecision::Stop(StopReason::UnverifiedStage)
    );
    junction::delete(&stage).unwrap();
    fixture.assert_original();
}

#[test]
fn preparation_and_existing_switch_interoperate_on_synthetic_files_only() {
    let fixture = Fixture::new();
    prepare(&fixture.directory, &fixture.signed(), B).unwrap();
    let switched = super::super::switch_cli(&super::super::ApprovedSwitch {
        directory: &fixture.directory,
        owner: "standalone",
        receipt_sha256: digest(&fixture.original_receipt),
        installed_sha256: digest(A),
        staged_sha256: digest(B),
    })
    .unwrap();

    assert_eq!(
        fixture.inspect(None).unwrap(),
        RecoveryDecision::RecordReceipt
    );
    assert_eq!(fs::read(switched.previous).unwrap(), A);
    assert_eq!(
        fs::read(fixture.directory.join(format!("{CLI_NAME}.exe"))).unwrap(),
        B
    );
    assert_eq!(
        fs::read(fixture.directory.join(OWNER_FILE)).unwrap(),
        fixture.original_receipt
    );
}

#[test]
fn confirmed_switch_runs_once_and_only_the_exact_receipt_can_be_recorded() {
    let fixture = Fixture::new();
    let directory = &fixture.directory;
    let expected = fixture.expected();
    prepare(directory, &fixture.signed(), B).unwrap();

    assert!(record_receipt(
        directory,
        &expected,
        &fixture.replacement_receipt,
        fake_authenticate
    )
    .is_err());
    assert!(switch_confirmed(directory, &expected, |_, _, _| anyhow::bail!("denied")).is_err());
    fixture.assert_original();

    assert_eq!(
        switch_confirmed(directory, &expected, fake_authenticate).unwrap(),
        RecoveryDecision::RecordReceipt
    );
    assert!(switch_confirmed(directory, &expected, fake_authenticate).is_err());
    assert!(record_receipt(directory, &expected, b"invalid", fake_authenticate).is_err());
    absent(&directory.join(RECEIPT_PENDING)).unwrap();
    assert_eq!(
        fs::read(directory.join(OWNER_FILE)).unwrap(),
        fixture.original_receipt
    );
    assert_eq!(
        record_receipt(
            directory,
            &expected,
            &fixture.replacement_receipt,
            fake_authenticate
        )
        .unwrap(),
        ReceiptCommit::Recorded
    );
    assert_eq!(
        fs::read(directory.join(OWNER_FILE)).unwrap(),
        fixture.replacement_receipt
    );
    assert_eq!(fs::read(directory.join(PREVIOUS)).unwrap(), A);
    assert!(directory.join(TICKET).is_file());
    assert!(switch_confirmed(directory, &expected, fake_authenticate).is_err());
    assert!(record_receipt(
        directory,
        &expected,
        &fixture.replacement_receipt,
        fake_authenticate
    )
    .is_err());
}

#[test]
fn bound_switch_and_receipt_reject_wrong_handoff_hash_before_writing() {
    let fixture = Fixture::new();
    let directory = &fixture.directory;
    let expected = fixture.expected();
    let signed = fixture.signed();
    let hash = digest(&signed.encode().unwrap());
    prepare(directory, &signed, B).unwrap();
    assert!(switch_confirmed_bound(directory, &expected, [0; 32], fake_authenticate).is_err());
    fixture.assert_original();
    absent(&directory.join(PREVIOUS)).unwrap();
    assert_eq!(
        switch_confirmed_bound(directory, &expected, hash, fake_authenticate).unwrap(),
        RecoveryDecision::RecordReceipt
    );
    assert!(record_receipt_bound(
        directory,
        &expected,
        [0; 32],
        &fixture.replacement_receipt,
        fake_authenticate,
    )
    .is_err());
    absent(&directory.join(RECEIPT_PENDING)).unwrap();
    assert_eq!(
        fs::read(directory.join(OWNER_FILE)).unwrap(),
        fixture.original_receipt
    );
    assert_eq!(
        record_receipt_bound(
            directory,
            &expected,
            hash,
            &fixture.replacement_receipt,
            fake_authenticate,
        )
        .unwrap(),
        ReceiptCommit::Recorded
    );
    fixture.assert_b();
}

#[test]
fn receipt_reconciliation_refuses_aliased_binary_or_receipt_slots() {
    let fixture = Fixture::new();
    let directory = &fixture.directory;
    let signed = fixture.signed();
    let expected = fixture.expected();
    let hash = digest(&signed.encode().unwrap());
    prepare(directory, &signed, B).unwrap();
    switch_confirmed_bound(directory, &expected, hash, fake_authenticate).unwrap();
    let pending = directory.join(RECEIPT_PENDING);
    fs::write(&pending, &fixture.replacement_receipt).unwrap();
    let alias = directory.join("unrelated");
    for name in [
        PREVIOUS,
        &format!("{CLI_NAME}.exe"),
        OWNER_FILE,
        RECEIPT_PENDING,
    ] {
        fs::hard_link(directory.join(name), &alias).unwrap();
        assert!(record_receipt_bound(
            directory,
            &expected,
            hash,
            &fixture.replacement_receipt,
            fake_authenticate
        )
        .is_err());
        assert_eq!(
            fs::read(directory.join(OWNER_FILE)).unwrap(),
            fixture.original_receipt
        );
        assert_eq!(fs::read(&pending).unwrap(), fixture.replacement_receipt);
        fs::remove_file(&alias).unwrap();
    }
}

#[test]
fn atomic_receipt_replace_failure_preserves_b_a_and_evidence_then_resumes_receipt_only() {
    let fixture = Fixture::new();
    let directory = &fixture.directory;
    let expected = fixture.expected();
    prepare(directory, &fixture.signed(), B).unwrap();
    switch_confirmed(directory, &expected, fake_authenticate).unwrap();

    let receipt_path = directory.join(OWNER_FILE);
    let before_ticket = fs::read(directory.join(TICKET)).unwrap();
    let holds_no_delete = open_owned_read(&receipt_path, MAX_RECEIPT_BYTES, 1)
        .unwrap()
        .unwrap();
    assert_eq!(
        record_receipt(
            directory,
            &expected,
            &fixture.replacement_receipt,
            fake_authenticate
        )
        .unwrap(),
        ReceiptCommit::PendingAtomicReplace
    );
    assert_eq!(fs::read(&receipt_path).unwrap(), fixture.original_receipt);
    assert_eq!(
        fs::read(directory.join(format!("{CLI_NAME}.exe"))).unwrap(),
        B
    );
    assert_eq!(fs::read(directory.join(PREVIOUS)).unwrap(), A);
    assert_eq!(fs::read(directory.join(TICKET)).unwrap(), before_ticket);
    assert_eq!(
        fs::read(directory.join(RECEIPT_PENDING)).unwrap(),
        fixture.replacement_receipt
    );
    drop(holds_no_delete);

    assert_eq!(
        fixture.inspect(None).unwrap(),
        RecoveryDecision::RecordReceipt
    );
    assert_eq!(
        record_receipt(
            directory,
            &expected,
            &fixture.replacement_receipt,
            fake_authenticate
        )
        .unwrap(),
        ReceiptCommit::Recorded
    );
    assert_eq!(
        fs::read(&receipt_path).unwrap(),
        fixture.replacement_receipt
    );
    assert_eq!(fs::read(directory.join(PREVIOUS)).unwrap(), A);
    assert_eq!(fs::read(directory.join(TICKET)).unwrap(), before_ticket);
    absent(&directory.join(RECEIPT_PENDING)).unwrap();
}

#[test]
fn an_unknown_pending_receipt_never_gets_deleted_or_replaced() {
    let fixture = Fixture::new();
    let directory = &fixture.directory;
    let expected = fixture.expected();
    prepare(directory, &fixture.signed(), B).unwrap();
    switch_confirmed(directory, &expected, fake_authenticate).unwrap();

    let pending = directory.join(RECEIPT_PENDING);
    fs::write(&pending, b"interrupted invalid receipt").unwrap();
    assert!(fixture.inspect(None).is_err());
    assert!(record_receipt(
        directory,
        &expected,
        &fixture.replacement_receipt,
        fake_authenticate
    )
    .is_err());
    assert_eq!(fs::read(pending).unwrap(), b"interrupted invalid receipt");
    assert_eq!(
        fs::read(directory.join(OWNER_FILE)).unwrap(),
        fixture.original_receipt
    );
    assert_eq!(fs::read(directory.join(PREVIOUS)).unwrap(), A);
    assert_eq!(
        fs::read(directory.join(format!("{CLI_NAME}.exe"))).unwrap(),
        B
    );
}

#[test]
fn no_cleanup_before_the_new_receipt_and_healthy_startup() {
    let fixture = Fixture::new();
    let directory = &fixture.directory;
    let signed = fixture.signed();
    prepare(directory, &signed, B).unwrap();
    assert_eq!(
        cleanup_with_probe(directory, &signed, |_| panic!("must not start B")).unwrap(),
        RecoveryDecision::AwaitSwitchApproval
    );
    switch_confirmed(directory, &fixture.expected(), fake_authenticate).unwrap();
    assert_eq!(
        cleanup_with_probe(directory, &signed, |_| panic!("must not start B")).unwrap(),
        RecoveryDecision::RecordReceipt
    );
    assert_eq!(
        record_receipt(
            directory,
            &fixture.expected(),
            &fixture.replacement_receipt,
            fake_authenticate,
        )
        .unwrap(),
        ReceiptCommit::Recorded
    );
    // The synthetic bytes are not a launchable Windows executable.
    assert!(cleanup_after_health(directory, &signed).is_err());
    assert_eq!(
        cleanup_with_probe(directory, &signed, |_| Ok(false)).unwrap(),
        RecoveryDecision::Stop(StopReason::UnverifiedReplacementHealth)
    );
    fixture.assert_b();
    assert_eq!(fs::read(directory.join(PREVIOUS)).unwrap(), A);
    assert_eq!(
        fs::read(directory.join(TICKET)).unwrap(),
        signed.encode().unwrap()
    );
}

#[test]
fn wrong_evidence_or_locked_candidate_stops_before_removing_other_residue() {
    let fixture = Fixture::new();
    fixture.record_b();
    let directory = &fixture.directory;
    let signed = fixture.signed();
    let previous = directory.join(PREVIOUS);
    let stage = directory.join(STAGED);
    let ticket = directory.join(TICKET);
    let receipt = directory.join(OWNER_FILE);
    let check_no_probe = || cleanup_with_probe(directory, &signed, |_| panic!("must not start B"));
    let assert_kept = || {
        assert_eq!(fs::read(&ticket).unwrap(), signed.encode().unwrap());
        assert_eq!(fs::read(&stage).unwrap(), B);
    };
    fs::write(&stage, B).unwrap();

    fs::write(&receipt, fake_receipt("1.0.2", B, "desktop")).unwrap();
    assert_eq!(
        check_no_probe().unwrap(),
        RecoveryDecision::Stop(StopReason::UnverifiedReceipt)
    );
    assert_kept();
    fs::write(&receipt, &fixture.replacement_receipt).unwrap();

    let other_nonce = "34343434343434343434343434343434";
    let mut other_ticket: Ticket = serde_json::from_slice(&signed.encode().unwrap()).unwrap();
    other_ticket.nonce = other_nonce.into();
    let other = verify_ticket(
        other_ticket,
        &ExpectedTicket {
            nonce: other_nonce,
            ..fixture.expected()
        },
        fake_authenticate,
    )
    .unwrap();
    assert!(cleanup_with_probe(directory, &other, |_| panic!("must not start B")).is_err());
    assert_kept();

    fs::write(&previous, b"unknown bytes").unwrap();
    assert_eq!(
        check_no_probe().unwrap(),
        RecoveryDecision::Stop(StopReason::UnverifiedPrevious)
    );
    assert_kept();
    assert_eq!(fs::read(&previous).unwrap(), b"unknown bytes");
    fs::write(&previous, A).unwrap();

    let locks_cleanup = open_owned_read(&previous, MAX_BINARY, FILE_SHARE_READ)
        .unwrap()
        .unwrap();
    assert!(check_no_probe().is_err());
    assert_kept();
    drop(locks_cleanup);
    let alias = directory.join("unrelated");
    fs::hard_link(&previous, &alias).unwrap();
    assert!(check_no_probe().is_err());
    assert_kept();
    assert_eq!(fs::read(&alias).unwrap(), A);
    fs::remove_file(&alias).unwrap();

    fs::remove_file(&previous).unwrap();
    let unrelated = tempfile::tempdir().unwrap();
    junction::create(unrelated.path(), &previous).unwrap();
    assert!(check_no_probe().is_err());
    assert_kept();
    junction::delete(&previous).unwrap();

    let pending = directory.join(RECEIPT_PENDING);
    fs::write(&pending, &fixture.replacement_receipt).unwrap();
    assert!(check_no_probe().is_err());
    assert_kept();
    assert_eq!(fs::read(&pending).unwrap(), fixture.replacement_receipt);
    fixture.assert_b();
}

#[test]
fn startup_cannot_replace_b_and_a_late_unknown_slot_is_not_deleted() {
    let fixture = Fixture::new();
    fixture.record_b();
    let directory = &fixture.directory;
    let signed = fixture.signed();
    let occupied_late = directory.join(STAGED);
    assert!(cleanup_with_probe(directory, &signed, |cli| {
        assert_eq!(cli, directory.join(format!("{CLI_NAME}.exe")));
        assert!(fs::write(cli, C).is_err());
        assert!(fs::remove_file(cli).is_err());
        assert!(fs::remove_file(directory.join(PREVIOUS)).is_err());
        fs::write(&occupied_late, b"unknown arrived during probe").unwrap();
        Ok(true)
    })
    .is_err());
    fixture.assert_b();
    assert_eq!(
        fs::read(occupied_late).unwrap(),
        b"unknown arrived during probe"
    );
    assert_eq!(fs::read(directory.join(PREVIOUS)).unwrap(), A);
    assert_eq!(
        fs::read(directory.join(TICKET)).unwrap(),
        signed.encode().unwrap()
    );
}

#[test]
fn cleanup_removes_only_named_verified_files_and_allows_the_next_transaction() {
    for stage_already_gone in [false, true] {
        let fixture = Fixture::new();
        fixture.record_b();
        let directory = &fixture.directory;
        let signed = fixture.signed();
        let stage = directory.join(STAGED);
        fs::write(&stage, B).unwrap();
        if stage_already_gone {
            // Simulate interruption after the first deletion, with the ticket intact.
            fs::remove_file(&stage).unwrap();
        }
        let unrelated = directory.join(".skilldo-cli.previous.backup");
        fs::write(&unrelated, A).unwrap();
        for _ in 0..2 {
            assert_eq!(
                cleanup_with_probe(directory, &signed, |_| Ok(true)).unwrap(),
                RecoveryDecision::Complete
            );
            for name in [TICKET, STAGED, PREVIOUS] {
                absent(&directory.join(name)).unwrap();
            }
            assert_eq!(fs::read(&unrelated).unwrap(), A);
            fixture.assert_b();
        }
        // A stray residue without the matching ticket is never eligible, even
        // when its bytes happen to be identical to this release's previous copy.
        fs::write(directory.join(PREVIOUS), A).unwrap();
        assert!(cleanup_with_probe(directory, &signed, |_| panic!("missing ticket")).is_err());
        fs::remove_file(directory.join(PREVIOUS)).unwrap();

        let nonce = "34343434343434343434343434343434";
        let new_receipt = fake_receipt("1.0.3", C, "standalone");
        let expected = ExpectedTicket {
            nonce,
            original_receipt: digest(&fixture.replacement_receipt),
            replacement_receipt: digest(&new_receipt),
            ..fixture.expected()
        };
        let next = verify_ticket(
            Ticket {
                schema: 1,
                nonce: nonce.into(),
                owner: expected.owner,
                repository: GITHUB_REPO_PATH.into(),
                target: expected.target.into(),
                original: fake_proof(2, B, &fixture.replacement_receipt),
                replacement: fake_proof(3, C, &new_receipt),
            },
            &expected,
            fake_authenticate,
        )
        .unwrap();
        assert_eq!(
            prepare(directory, &next, C).unwrap(),
            RecoveryDecision::AwaitSwitchApproval
        );
        assert_eq!(
            inspect(directory, &expected, None, fake_authenticate).unwrap(),
            RecoveryDecision::AwaitSwitchApproval
        );
        assert!(cleanup_with_probe(directory, &signed, |_| panic!("superseded")).is_err());
        assert_eq!(fs::read(stage).unwrap(), C);
        fixture.assert_b();
    }
}

#[test]
fn auxiliary_cleanup_only_runs_after_health_and_a_failure_keeps_its_ticket() {
    let fixture = Fixture::new();
    let directory = &fixture.directory;
    let signed = fixture.signed();
    fixture.record_b();
    let stage = directory.join(STAGED);
    fs::write(&stage, B).unwrap();
    assert_eq!(
        cleanup_with_probe_and_hook(
            directory,
            &signed,
            |_| Ok(false),
            || { panic!("must not retire helper without healthy B") }
        )
        .unwrap(),
        RecoveryDecision::Stop(StopReason::UnverifiedReplacementHealth)
    );
    let healthy = std::cell::Cell::new(false);
    assert!(cleanup_with_probe_and_hook(
        directory,
        &signed,
        |_| {
            healthy.set(true);
            Ok(true)
        },
        || {
            assert!(healthy.get());
            assert!(fs::remove_file(directory.join(TICKET)).is_err());
            assert!(fs::remove_file(directory.join(PREVIOUS)).is_err());
            anyhow::bail!("helper remains locked")
        },
    )
    .is_err());
    assert_eq!(
        fs::read(directory.join(TICKET)).unwrap(),
        signed.encode().unwrap()
    );
    assert_eq!(fs::read(directory.join(PREVIOUS)).unwrap(), A);
    assert_eq!(fs::read(&stage).unwrap(), B);
    fixture.assert_b();

    let hook_ran = std::cell::Cell::new(false);
    assert_eq!(
        cleanup_with_probe_and_hook(
            directory,
            &signed,
            |_| Ok(true),
            || {
                hook_ran.set(true);
                Ok(())
            }
        )
        .unwrap(),
        RecoveryDecision::Complete
    );
    assert!(hook_ran.get());
    assert_eq!(
        cleanup_with_probe_and_hook(
            directory,
            &signed,
            |_| Ok(true),
            || { panic!("missing ticket does not authorize auxiliary cleanup") }
        )
        .unwrap(),
        RecoveryDecision::Complete
    );
}

#[test]
fn cancellation_keeps_active_a_and_can_retry_after_a_busy_helper() {
    let fixture = Fixture::new();
    let directory = &fixture.directory;
    let signed = fixture.signed();
    let ticket = directory.join(TICKET);
    let stage = directory.join(STAGED);
    let previous = directory.join(PREVIOUS);
    let helper = directory.join("known-helper.exe");
    let unrelated = directory.join(".skilldo-cli.previous.unrelated");
    assert!(cancel_prepared_with(directory, &signed, || panic!("no ticket")).is_ok());
    prepare(directory, &signed, B).unwrap();
    fs::write(&previous, A).unwrap();
    fs::write(&helper, A).unwrap();
    fs::write(&unrelated, A).unwrap();

    let held_helper = open_owned_read(&helper, MAX_BINARY, FILE_SHARE_READ)
        .unwrap()
        .unwrap();
    let delete_helper = || -> Result<()> {
        let file = open_for_cleanup(&helper, MAX_BINARY)?.context("missing test helper")?;
        delete_locked(file)
    };
    assert!(cancel_prepared_with(directory, &signed, delete_helper).is_err());
    fixture.assert_original();
    assert_eq!(fs::read(&ticket).unwrap(), signed.encode().unwrap());
    assert_eq!(fs::read(&stage).unwrap(), B);
    assert_eq!(fs::read(&previous).unwrap(), A);
    assert_eq!(fs::read(&helper).unwrap(), A);
    drop(held_helper);

    cancel_prepared_with(directory, &signed, delete_helper).unwrap();
    for path in [&ticket, &stage, &previous, &helper] {
        absent(path).unwrap();
    }
    cancel_prepared_with(directory, &signed, || panic!("already canceled")).unwrap();
    assert_eq!(fs::read(unrelated).unwrap(), A);
    fixture.assert_original();
    assert_eq!(
        prepare(directory, &signed, B).unwrap(),
        RecoveryDecision::AwaitSwitchApproval
    );
}

#[test]
fn cancellation_preflights_all_slots_and_rejects_switched_or_unknown_transactions() {
    let fixture = Fixture::new();
    let directory = &fixture.directory;
    let signed = fixture.signed();
    let previous = directory.join(PREVIOUS);
    let stage = directory.join(STAGED);
    let receipt = directory.join(OWNER_FILE);
    let ticket = directory.join(TICKET);
    let cancel_denied = || {
        assert!(
            cancel_prepared_with(directory, &signed, || panic!("must not touch helper")).is_err()
        );
    };
    prepare(directory, &signed, B).unwrap();
    for name in [TICKET_PENDING, STAGE_PENDING, RECEIPT_PENDING] {
        let pending = directory.join(name);
        fs::write(&pending, b"unknown pending").unwrap();
        cancel_denied();
        assert_eq!(fs::read(&pending).unwrap(), b"unknown pending");
        fs::remove_file(pending).unwrap();
    }
    fs::write(&previous, b"unknown previous").unwrap();
    cancel_denied();
    assert_eq!(fs::read(&previous).unwrap(), b"unknown previous");
    fs::write(&previous, A).unwrap();
    let alias = directory.join("unrelated");
    fs::hard_link(&previous, &alias).unwrap();
    cancel_denied();
    assert_eq!(fs::read(&alias).unwrap(), A);
    fs::remove_file(alias).unwrap();
    let held = open_owned_read(&previous, MAX_BINARY, FILE_SHARE_READ)
        .unwrap()
        .unwrap();
    cancel_denied();
    drop(held);
    fs::remove_file(&previous).unwrap();
    let target = tempfile::tempdir().unwrap();
    junction::create(target.path(), &previous).unwrap();
    cancel_denied();
    junction::delete(&previous).unwrap();
    fs::remove_dir(&previous).unwrap();
    fs::write(&stage, C).unwrap();
    cancel_denied();
    assert_eq!(fs::read(&stage).unwrap(), C);
    fs::write(&stage, B).unwrap();
    fs::write(&receipt, fake_receipt("1.0.1", A, "desktop")).unwrap();
    cancel_denied();
    fs::write(&receipt, &fixture.original_receipt).unwrap();
    fs::write(&ticket, b"unknown ticket").unwrap();
    cancel_denied();
    fs::write(&ticket, signed.encode().unwrap()).unwrap();
    fixture.assert_original();
    assert_eq!(fs::read(&stage).unwrap(), B);

    switch_confirmed(directory, &fixture.expected(), fake_authenticate).unwrap();
    cancel_denied();
    assert_eq!(
        fs::read(directory.join(format!("{CLI_NAME}.exe"))).unwrap(),
        B
    );
    assert_eq!(fs::read(&receipt).unwrap(), fixture.original_receipt);
    assert_eq!(fs::read(&previous).unwrap(), A);
    assert_eq!(fs::read(&ticket).unwrap(), signed.encode().unwrap());
}

#[test]
fn cancellation_resumes_partial_cleanup_without_guessing_about_a_late_unknown_slot() {
    let fixture = Fixture::new();
    let directory = &fixture.directory;
    let signed = fixture.signed();
    let stage = directory.join(STAGED);
    let previous = directory.join(PREVIOUS);
    let ticket = directory.join(TICKET);
    prepare(directory, &signed, B).unwrap();
    fs::remove_file(&stage).unwrap();
    fs::write(&previous, A).unwrap();
    assert!(cancel_prepared_with(directory, &signed, || {
        fs::write(&stage, b"arrived during hook")?;
        Ok(())
    })
    .is_err());
    assert_eq!(fs::read(&stage).unwrap(), b"arrived during hook");
    assert_eq!(fs::read(&previous).unwrap(), A);
    assert_eq!(fs::read(&ticket).unwrap(), signed.encode().unwrap());
    fs::remove_file(&stage).unwrap();
    cancel_prepared_with(directory, &signed, || Ok(())).unwrap();
    fixture.assert_original();
    absent(&ticket).unwrap();
    absent(&previous).unwrap();
    // A matching previous is still orphaned if the approved ticket is missing.
    fs::write(&previous, A).unwrap();
    assert!(cancel_prepared_with(directory, &signed, || panic!("orphan")).is_err());
    assert_eq!(fs::read(previous).unwrap(), A);
}

#[test]
fn windows_can_launch_an_absolute_executable_held_read_only_without_delete_sharing() {
    let fixture = Fixture::new();
    let executable = fixture.directory.join(format!("{CLI_NAME}.exe"));
    fs::copy(std::env::current_exe().unwrap(), &executable).unwrap();
    let mut pinned = open_owned_read(&executable, MAX_BINARY, FILE_SHARE_READ)
        .unwrap()
        .unwrap();
    let hash = file_hash(&executable, MAX_BINARY).unwrap().unwrap();
    // The Rust test executable supports --help, not the installed CLI's --version.
    assert!(probe_startup(&executable, "--help", Duration::from_secs(5)).unwrap());
    assert!(!probe_startup(&executable, "--not-a-real-option", Duration::from_secs(5)).unwrap());
    verify(&mut pinned, &hash).unwrap();
}

// Status must remain read-only when B is active but publishing its receipt failed.
#[test]
fn recognises_only_the_verified_post_switch_receipt_recovery_state() {
    let f = Fixture::new();
    let signed = f.signed();
    let hash = digest(&signed.encode().unwrap());
    let run = || verify_pending_receipt_bound(&f.directory, &f.expected(), hash, fake_authenticate);
    prepare(&f.directory, &signed, B).unwrap();
    assert!(run().is_err(), "A is still active");
    switch_confirmed(&f.directory, &f.expected(), fake_authenticate).unwrap();
    run().unwrap();
    assert_eq!(
        fs::read(f.directory.join(OWNER_FILE)).unwrap(),
        f.original_receipt
    );
    assert_eq!(fs::read(f.directory.join(PREVIOUS)).unwrap(), A);
    let pend = f.directory.join(RECEIPT_PENDING);
    fs::write(&pend, b"foreign receipt").unwrap();
    assert!(run().is_err(), "unrecognized pending receipt");
    assert_eq!(fs::read(&pend).unwrap(), b"foreign receipt");
    fs::write(&pend, &f.replacement_receipt).unwrap();
    run().unwrap();
    assert_eq!(fs::read(&pend).unwrap(), f.replacement_receipt);
    fs::write(f.directory.join(PREVIOUS), C).unwrap();
    assert!(run().is_err(), "tampered original recovery copy");
    assert_eq!(fs::read(f.directory.join(PREVIOUS)).unwrap(), C);
}
