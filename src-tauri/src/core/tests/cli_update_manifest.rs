use super::*;

// Offline Tauri CLI 2.9.6 fixtures: synthetic payloads, disposable key, no signing secret.
// Explicit LF keeps signed bytes identical under Windows checkouts.
const KEY: &str = concat!(
    "dW50cnVzdGVkIGNvbW1lbnQ6IG1pbmlzaWduIHB1YmxpYyBrZXk6IDg3NzVFRTg5NTBCQTk5RTMKUldUam1icFFpZTUxaDJoYW",
    "xUS25XT2lhcUhRWXZuMTFZWW1KZXlacS9kbHhWcnQvMnVWTlBtVWYK",
);
const SIGNATURE: &str = concat!(
    "dW50cnVzdGVkIGNvbW1lbnQ6IHNpZ25hdHVyZSBmcm9tIHRhdXJpIHNlY3JldCBrZXkKUlVUam1icFFpZTUxaDdlcGtIekt2K3",
    "k0TWtUdHZiVFQzUld3NVRLU0RmdzkvZWhMam02V1FHUkluR1dOL0xhT2YvRFFwU29kaVJxbVBzbllaVWJLeUVjcXNNTDBxSlBU",
    "OHd3PQp0cnVzdGVkIGNvbW1lbnQ6IHRpbWVzdGFtcDoxNzk3MDk4MTkwCWZpbGU6Y2xpLXVwZGF0ZS5qc29uCmROS2JHZ01CNE",
    "dFcGg3aTFKaXJiTmpJOEd3YW40NFVhVkw2VkZOMWVaWEdaT0lpSU9IdkdoUnJBeUpwYWRBZXN4bEliZ3R6a3ZKT1hYV1RCWlpB",
    "a0JRPT0K",
);
const PARTIAL_SIGNATURE: &str = concat!(
    "dW50cnVzdGVkIGNvbW1lbnQ6IHNpZ25hdHVyZSBmcm9tIHRhdXJpIHNlY3JldCBrZXkKUlVUam1icFFpZTUxaDhRR1JjWEc3eH",
    "cxQ1pZdjc5Z09NdEI3cEZoMGtaUGhlaXFFVjM3aHVySnVjZjRJcFRsR1N4YXVjS0hOYWJQcVJTc3NleDcvODNhd1AwRTJzb3ZH",
    "YVFBPQp0cnVzdGVkIGNvbW1lbnQ6IHRpbWVzdGFtcDoxNzk3MDk4MTg5CWZpbGU6Y2xpLXVwZGF0ZS5qc29uCkpxMWQvVkVGan",
    "dvcnBZSWRwK0FWeS9IOW9qWWJDbUJYS2J1ZnFTTzYwVkRBNUVGT3hKWkVHQmFsZm5pWHRXTlltTWg1eFNvSE4rZ05kbWhGcVBZ",
    "T0NBPT0K",
);
const RAW: &[u8] = concat!(
    r#"{"schema":1,"product":"com.yancongya.skilldo.cli","version":"0.7.25","databaseSchema":6,"assets":["#,
    r#"{"target":"aarch64-apple-darwin","asset":"skilldo-cli-macos-aarch64.tar.gz","size":158,"sha256":"9cbb725c870bcbded3183351cbafa910bdc2f06ca2d2ab3ecc1e46642a812317","binarySize":66,"binarySha256":"dfc30671eac21adb1a829ac8a3cf53ee880d96e3ffcc06b79b624b7ef2356101"},"#,
    r#"{"target":"aarch64-pc-windows-msvc","asset":"skilldo-cli-windows-arm64.zip","size":263,"sha256":"9c1e8073430187823a39698af0cc5f0b3bdbc7b7caf3b35096df9edd02d8bdbc","binarySize":69,"binarySha256":"84e104b685f1c72a8e0438135ebe3c7928225ef2bc1c5de771460cd83c8a8f33"},"#,
    r#"{"target":"x86_64-apple-darwin","asset":"skilldo-cli-macos-x86_64.tar.gz","size":158,"sha256":"a675d300a609f779fb06531721e39eb1a497d2e9597c8397c0cc1e2dd9b75cf7","binarySize":65,"binarySha256":"d24f5aa80f8ed428f5ebb66cb7cd2c60f8af2fa23c235bbfe1bc74c4b2b22114"},"#,
    r#"{"target":"x86_64-pc-windows-msvc","asset":"skilldo-cli-windows-x64.zip","size":262,"sha256":"452739a81a368bf3a605c00c6809191cfb71dda9e08fad9bd2dbe367ca7ddd29","binarySize":68,"binarySha256":"aaabe6a2194eda8881865af02862f2a759efd23048805cf2abb8b1d0240e9a40"},"#,
    r#"{"target":"x86_64-unknown-linux-gnu","asset":"skilldo-cli-linux-x64.tar.gz","size":161,"sha256":"23b50124b0d574ad05c93331ffe3831daef437beb98f242d35fbbd0300d5f9b2","binarySize":70,"binarySha256":"d60150755a09719ad6c5867ea6befdf317689af4215a3420c49464a25b80fa33"}]}"#,
    "\n"
).as_bytes();

const WINDOWS: &str = "x86_64-pc-windows-msvc";

fn encoded(change: impl FnOnce(&mut Manifest)) -> Vec<u8> {
    let mut manifest: Manifest = serde_json::from_slice(RAW).unwrap();
    change(&mut manifest);
    let mut bytes = serde_json::to_vec(&manifest).unwrap();
    bytes.push(b'\n');
    bytes
}

fn invalid(change: impl FnOnce(&mut Manifest)) {
    assert!(validate_authenticated(&encoded(change), WINDOWS, "0.7.24", 6).is_err());
}

#[test]
fn genuine_tauri_signature_and_five_platforms_but_no_test_key_in_production() {
    verify_signature(RAW, SIGNATURE, KEY).unwrap();
    assert!(verify_manifest(RAW, SIGNATURE)
        .unwrap_err()
        .to_string()
        .contains("signature rejected"));
    for (target, file) in TARGETS {
        let result = validate_authenticated(RAW, target, "0.7.9", 6).unwrap();
        assert_eq!(result.state, ReleaseState::Available);
        assert_eq!(result.version, "0.7.25");
        assert_eq!(result.asset.target, target);
        assert_eq!(result.asset.asset, file);
        assert_ne!(result.asset.sha256, result.asset.binary_sha256);
    }
}

#[test]
fn tampered_raw_bytes_and_signature_fail_before_any_manifest_processing() {
    let mut tampered = RAW.to_vec();
    tampered[0] ^= 1;
    assert!(verify_signature(&tampered, SIGNATURE, KEY).is_err());
    assert!(verify_signature(&RAW[..RAW.len() - 1], SIGNATURE, KEY).is_err());
    assert!(verify_signature(RAW, PARTIAL_SIGNATURE, KEY).is_err());
    let mut sig = STANDARD.decode(SIGNATURE).unwrap();
    sig.extend_from_slice(b"extra\n");
    assert!(verify_signature(RAW, &STANDARD.encode(sig), KEY).is_err());
    assert!(verify_signature(RAW, "not-base64", KEY).is_err());
    assert!(verify_signature(RAW, &"A".repeat(4097), KEY).is_err());
    assert!(verify_signature(&[0; 32769], SIGNATURE, KEY).is_err());
    assert!(verify_signature(&[], SIGNATURE, KEY).is_err());
}

#[test]
fn genuine_partial_release_is_rejected_even_with_a_matching_target() {
    let subset = encoded(|m| {
        m.assets
            .retain(|a| a.target == WINDOWS || a.target == TARGETS[0].0)
    });
    verify_signature(&subset, PARTIAL_SIGNATURE, KEY).unwrap();
    assert!(validate_authenticated(&subset, WINDOWS, "0.7.24", 6).is_err());
}

#[test]
fn current_is_a_status_downgrades_unknown_targets_and_schema_changes_are_errors() {
    let now = validate_authenticated(RAW, WINDOWS, "0.7.25", 6).unwrap();
    assert_eq!(now.state, ReleaseState::Current);
    assert_eq!(now.asset.size, 262);
    assert_eq!(now.asset.binary_size, 68);
    assert!(validate_authenticated(RAW, WINDOWS, "0.8.0", 6).is_err());
    assert!(validate_authenticated(RAW, "aarch64-unknown-linux-gnu", "0.7.24", 6).is_err());
    for schema in [5, 7] {
        assert!(validate_authenticated(RAW, WINDOWS, "0.7.24", schema).is_err());
    }
    for version in [
        "0.07.25",
        "0.7.25-rc.1",
        "0.7.25+build",
        "9007199254740992.1.0",
    ] {
        invalid(|m| m.version = version.into());
    }
}

#[test]
fn exact_release_can_reauthenticate_an_older_security_proof_without_allowing_latest_downgrades() {
    assert!(validate_authenticated(RAW, WINDOWS, "0.8.0", 6)
        .unwrap_err()
        .to_string()
        .contains("downgrade"));
    // Preserve transport framing byte for byte, rather than storing reserialized JSON
    // or a normalized signature. Recovery must be able to pass these bytes back in.
    let signature = format!("{SIGNATURE}\r\n");
    let proof = verify_exact_with_policy(RAW, &signature, WINDOWS, "0.7.25", 6, KEY).unwrap();
    assert_eq!(proof.manifest_bytes(), RAW);
    assert_eq!(proof.signature_bytes(), signature.as_bytes());
    assert_eq!(proof.version(), "0.7.25");
    assert_eq!(proof.asset().target, WINDOWS);
    assert_eq!(proof.asset().binary_size, 68);
    let reauthenticated = verify_exact_with_policy(
        proof.manifest_bytes(),
        std::str::from_utf8(proof.signature_bytes()).unwrap(),
        WINDOWS,
        proof.version(),
        6,
        KEY,
    )
    .unwrap();
    assert_eq!(
        reauthenticated.asset().binary_sha256,
        proof.asset().binary_sha256
    );
}

#[test]
fn exact_release_refuses_other_versions_targets_schemas_and_nonofficial_proofs() {
    for expected in ["0.7.24", "0.7.26", "0.07.25", "0.7.25-rc.1"] {
        assert!(verify_exact_with_policy(RAW, SIGNATURE, WINDOWS, expected, 6, KEY).is_err());
    }
    assert!(verify_exact_with_policy(RAW, SIGNATURE, "unsupported", "0.7.25", 6, KEY).is_err());
    assert!(verify_exact_with_policy(RAW, SIGNATURE, WINDOWS, "0.7.25", 7, KEY).is_err());
    assert!(verify_exact_with_policy(RAW, PARTIAL_SIGNATURE, WINDOWS, "0.7.25", 6, KEY).is_err());
    assert!(
        verify_exact_with_policy(RAW, &format!("{SIGNATURE}\n\n"), WINDOWS, "0.7.25", 6, KEY)
            .is_err()
    );
    let tampered = encoded(|m| m.assets[3].binary_size += 1);
    assert!(verify_exact_with_policy(&tampered, SIGNATURE, WINDOWS, "0.7.25", 6, KEY).is_err());
    match verify_manifest_exact(RAW, SIGNATURE, "0.7.25") {
        Err(error) => assert!(error.to_string().contains("signature rejected")),
        Ok(_) => panic!("accepted proof signed by the disposable test key"),
    }
}

#[test]
fn all_platform_records_must_pass_not_just_the_selected_one() {
    invalid(|m| m.schema = 2);
    invalid(|m| m.product.push_str(".other"));
    invalid(|m| m.assets.swap(0, 1));
    invalid(|m| m.assets[0].target = WINDOWS.into());
    invalid(|m| m.assets[0].asset = "../skilldo-cli-macos-aarch64.tar.gz".into());
    invalid(|m| m.assets[0].size = 0);
    invalid(|m| m.assets[0].binary_size = MAX_BINARY + 1);
    invalid(|m| m.assets[0].sha256 = "0".repeat(63));
    invalid(|m| m.assets[0].binary_sha256 = "A".repeat(64));
    for replacement in [r#"{"schema":1,"#, r#"{"additional":false,"#, "{ "] {
        let text = std::str::from_utf8(RAW)
            .unwrap()
            .replacen('{', replacement, 1);
        assert!(validate_authenticated(text.as_bytes(), WINDOWS, "0.7.24", 6).is_err());
    }
}
