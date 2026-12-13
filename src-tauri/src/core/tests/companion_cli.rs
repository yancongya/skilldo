use super::*;

const BUNDLED: &[u8] = b"isolated bundle bytes, never executed";

fn identity(bytes: &[u8]) -> CliIdentity {
    CliIdentity {
        product: format!("{APP_IDENTIFIER}.cli"),
        target: tauri::utils::platform::target_triple().unwrap(),
        version: env!("CARGO_PKG_VERSION").into(),
        binary_sha256: hex::encode(Sha256::digest(bytes)),
    }
}

struct Fixture {
    _temp: tempfile::TempDir,
    source: PathBuf,
    base: PathBuf,
    bin: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let source = root.join("desktop").join(command_name());
        fs::create_dir(source.parent().unwrap()).unwrap();
        fs::write(&source, BUNDLED).unwrap();
        let base = root.join("user");
        fs::create_dir(&base).unwrap();
        let bin = user_bin(&base);
        Self {
            _temp: temp,
            source,
            base,
            bin,
        }
    }

    fn run(&self) -> Result<Registration> {
        register(
            &self.source,
            &self.base,
            std::iter::empty(),
            identity(BUNDLED),
        )
    }

    fn existing(&self, owner: &str, old_version: &str, contents: &[u8]) {
        let mut old = identity(contents);
        old.version = old_version.into();
        let receipt = serde_json::json!({
            "schema": RECEIPT_SCHEMA,
            "owner": owner,
            "identity": old,
        });
        fs::create_dir_all(&self.bin).unwrap();
        fs::write(self.bin.join(command_name()), contents).unwrap();
        fs::write(
            self.bin.join(RECEIPT),
            serde_json::to_vec(&receipt).unwrap(),
        )
        .unwrap();
    }
}

#[test]
fn fresh_install_then_idempotent_check_without_editing_path() {
    let f = Fixture::new();
    let first = f.run().unwrap();
    assert_eq!(first.state, State::Installed);
    assert!(!first.on_path);
    assert_eq!(first.command, f.bin.join(command_name()));
    assert_eq!(fs::read(&first.command).unwrap(), BUNDLED);
    assert_eq!(fs::read_dir(&f.bin).unwrap().count(), 2);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&first.command).unwrap().permissions().mode() & 0o777,
            0o700
        );
    }
    let second = register(
        &f.source,
        &f.base,
        [f.bin.clone()].into_iter(),
        identity(BUNDLED),
    )
    .unwrap();
    assert_eq!(second.state, State::Current);
    assert!(second.on_path);
    assert_eq!(fs::read(&f.source).unwrap(), BUNDLED);
}

#[test]
fn rejects_mismatched_product_release_platform_and_payload_before_writing() {
    let f = Fixture::new();
    for field in ["product", "target", "version", "digest"] {
        let mut expected = identity(BUNDLED);
        match field {
            "product" => expected.product.push_str(".foreign"),
            "target" => expected.target.push_str("-other"),
            "version" => expected.version.push_str("-other"),
            _ => expected.binary_sha256 = "0".repeat(64),
        }
        assert!(register(&f.source, &f.base, std::iter::empty(), expected).is_err());
        assert!(!f.bin.exists());
    }
    fs::write(&f.source, []).unwrap();
    assert!(f.run().is_err());
    assert!(!f.bin.exists());
}

#[test]
fn unowned_identical_executable_and_orphan_receipt_are_never_adopted() {
    for (name, bytes) in [(command_name(), BUNDLED), (RECEIPT.into(), &b"x"[..])] {
        let f = Fixture::new();
        fs::create_dir_all(&f.bin).unwrap();
        let path = f.bin.join(name);
        fs::write(&path, bytes).unwrap();
        assert!(f.run().is_err());
        assert_eq!(fs::read(path).unwrap(), bytes);
        assert_eq!(fs::read_dir(&f.bin).unwrap().count(), 1);
    }
}

#[test]
fn ownership_and_versions_protect_existing_installs_including_standalone() {
    let release = env!("CARGO_PKG_VERSION");
    for (owner, old, status) in [
        ("standalone", "0.0.1", None),
        ("system", release, None),
        ("third-party", "0.0.1", None),
        ("desktop", release, None), // same version, different digest
        ("desktop", "01.2.3", None),
        ("desktop", "0.0.1", Some(State::NeedsUpdate)),
        ("desktop", "9999.0.0", Some(State::Newer)),
    ] {
        let f = Fixture::new();
        f.existing(owner, old, b"original");
        let metadata = fs::read(f.bin.join(RECEIPT)).unwrap();
        assert_eq!(f.run().ok().map(|r| r.state), status);
        assert_eq!(fs::read(f.bin.join(command_name())).unwrap(), b"original");
        assert_eq!(fs::read(f.bin.join(RECEIPT)).unwrap(), metadata);
    }
    assert!(version("0.10.0").unwrap() > version("0.9.99").unwrap());
}

#[test]
fn modified_binary_broken_or_wrong_identity_receipts_fail_closed() {
    for field in ["product", "target", "schema", "binary", "invalid"] {
        let f = Fixture::new();
        f.run().unwrap();
        let receipt = f.bin.join(RECEIPT);
        let mut data: Receipt = serde_json::from_slice(&fs::read(&receipt).unwrap()).unwrap();
        match field {
            "product" => data.identity.product.clear(),
            "target" => data.identity.target.clear(),
            "schema" => data.schema += 1,
            "binary" => fs::write(f.bin.join(command_name()), b"other").unwrap(),
            _ => (),
        }
        let bytes = if field == "invalid" {
            vec![0xff]
        } else {
            serde_json::to_vec(&data).unwrap()
        };
        fs::write(&receipt, &bytes).unwrap();
        assert!(f.run().is_err());
        assert_eq!(fs::read(&receipt).unwrap(), bytes);
    }
}

#[test]
fn refuses_to_shadow_commands_on_path_or_overwrite_a_late_arrival() {
    let f = Fixture::new();
    let system = f.base.join("other");
    fs::create_dir(&system).unwrap();
    let command = system.join(command_name());
    fs::write(&command, b"third-party executable").unwrap();
    assert!(register(
        &f.source,
        &f.base,
        [system.clone()].into_iter(),
        identity(BUNDLED)
    )
    .is_err());
    assert!(!f.bin.exists());
    assert!(publish(&system, &command, BUNDLED, true).is_err());
    assert_eq!(fs::read(&command).unwrap(), b"third-party executable");
    assert_eq!(fs::read_dir(system).unwrap().count(), 1);
}

#[cfg(windows)]
#[test]
fn windows_shell_wrappers_also_reserve_the_command_name() {
    for suffix in [".cmd", ".ps1", ".bat", ".com"] {
        let f = Fixture::new();
        fs::create_dir_all(&f.bin).unwrap();
        fs::write(f.bin.join(format!("{CLI_NAME}{suffix}")), b"wrapper").unwrap();
        assert!(f.run().is_err());
        assert!(!f.bin.join(command_name()).exists());
    }
}

#[test]
fn refuses_redirected_parent_and_never_writes_into_its_target() {
    let f = Fixture::new();
    let other = f.base.join("unrelated");
    fs::create_dir(&other).unwrap();
    let parent = f.bin.parent().unwrap();
    #[cfg(windows)]
    junction::create(&other, parent).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&other, parent).unwrap();
    assert!(f.run().is_err());
    assert_eq!(fs::read_dir(other).unwrap().count(), 0);
    #[cfg(windows)]
    junction::delete(parent).unwrap();
}

#[test]
fn receipt_parser_requires_known_owner_and_strict_identity() {
    let raw =
        String::from_utf8(encode_receipt(Owner::Desktop, &identity(BUNDLED)).unwrap()).unwrap();
    assert_eq!(
        decode_receipt(raw.as_bytes()).unwrap().owner,
        Owner::Desktop
    );
    for (field, with) in [
        (r#""schema":1"#, r#""schema":2"#),
        (r#""schema":1"#, r#""schema":1,"schema":1"#),
        (r#""schema":1"#, r#""schema":1,"extra":true"#),
        (r#""owner":"desktop""#, r#""owner":"npm""#),
        (r#""owner":"desktop""#, r#""owner":"Desktop""#),
        (
            r#""owner":"desktop""#,
            r#""owner":"desktop","owner":"standalone""#,
        ),
        (
            r#""identity":{"product":"#,
            r#""identity":{"unexpected":0,"product":"#,
        ),
    ] {
        assert!(raw.contains(field));
        assert!(decode_receipt(raw.replace(field, with).as_bytes()).is_err());
    }
    for invalid in ["01.2.3", "1.2", "1.2.3-alpha", "9007199254740992.0.0"] {
        let bytes = raw.replace(env!("CARGO_PKG_VERSION"), invalid);
        assert!(decode_receipt(bytes.as_bytes()).is_err());
        let mut invalid_identity = identity(BUNDLED);
        invalid_identity.version = invalid.into();
        assert!(encode_receipt(Owner::Standalone, &invalid_identity).is_err());
    }
    let hash = identity(BUNDLED).binary_sha256;
    for invalid in [hash.to_uppercase(), "g".repeat(64), "1".repeat(63)] {
        assert!(decode_receipt(raw.replace(&hash, &invalid).as_bytes()).is_err());
    }
    let oversized = raw + &" ".repeat(MAX_RECEIPT as usize);
    assert!(decode_receipt(oversized.as_bytes()).is_err());
}

#[cfg(windows)]
#[test]
fn windows_owned_preflight_preserves_channels_and_exact_existing_receipt() {
    for (owner, owner_str) in [
        (Owner::Desktop, "desktop"),
        (Owner::Standalone, "standalone"),
    ] {
        let f = Fixture::new();
        f.existing(owner_str, "1.2.3", BUNDLED);
        let command = f.bin.join(command_name());
        let receipt = f.bin.join(RECEIPT);
        let original =
            serde_json::from_slice::<serde_json::Value>(&fs::read(&receipt).unwrap()).unwrap();
        let mut bytes = serde_json::to_vec_pretty(&original).unwrap();
        bytes.extend(b"\r\n");
        fs::write(&receipt, &bytes).unwrap();

        let found = preflight_windows_owner_in(&f.bin, &command).unwrap();
        assert_eq!(found.receipt.owner, owner);
        assert_eq!(found.receipt.identity.version, "1.2.3");
        assert_eq!(
            found.receipt.identity.binary_sha256,
            identity(BUNDLED).binary_sha256
        );
        assert_eq!(found.receipt_bytes, bytes);
        let mut next = identity(b"other official binary fixture bytes");
        next.version = "1.2.4".into();
        let replacement = found.replacement_receipt(&next).unwrap();
        let expected = format!(
            r#"{{"schema":1,"owner":"{owner_str}","identity":{{"product":"{}","target":"{}","version":"1.2.4","binarySha256":"{}"}}}}"#,
            next.product, next.target, next.binary_sha256,
        );
        assert_eq!(replacement, expected.into_bytes());
        assert_eq!(decode_receipt(&replacement).unwrap().owner, owner);
        assert_eq!(fs::read(receipt).unwrap(), bytes);
        assert_eq!(fs::read(command).unwrap(), BUNDLED);
        assert_eq!(fs::read_dir(&f.bin).unwrap().count(), 2);
    }
}

#[cfg(windows)]
#[test]
fn windows_preflight_does_not_adopt_external_or_unowned_commands() {
    let f = Fixture::new();
    let command = f.bin.join(command_name());
    let receipt = f.bin.join(RECEIPT);
    assert!(preflight_windows_owner_in(&f.bin, &command).is_err());
    assert!(!f.bin.exists());

    fs::create_dir_all(&f.bin).unwrap();
    fs::write(&command, BUNDLED).unwrap(); // Existing direct install without a receipt.
    assert!(preflight_windows_owner_in(&f.bin, &command).is_err());
    assert_eq!(fs::read_dir(&f.bin).unwrap().count(), 1);

    f.existing("desktop", "1.2.3", BUNDLED);
    let npm = f.base.join("npm");
    fs::create_dir(&npm).unwrap();
    fs::copy(&command, npm.join(command_name())).unwrap();
    fs::copy(&receipt, npm.join(RECEIPT)).unwrap();
    for wrong in [
        npm.join(command_name()),
        npm.join("skilldo.cmd"),
        f.bin.join("SKILLDO.exe"),
        f.bin.join("skilldo.exe:stream"),
        PathBuf::from(format!(r"{}\..\bin\{}", f.bin.display(), command_name())),
        PathBuf::from(command_name()),
    ] {
        assert!(
            preflight_windows_owner_in(&f.bin, &wrong).is_err(),
            "{wrong:?}"
        );
    }

    let npm_shim = f.bin.join("skilldo.cmd");
    fs::write(&npm_shim, b"npm wrapper").unwrap();
    assert!(preflight_windows_owner_in(&f.bin, &command).is_err());
    assert_eq!(fs::read(npm_shim).unwrap(), b"npm wrapper");
    assert_eq!(fs::read(command).unwrap(), BUNDLED);
}

#[cfg(windows)]
#[test]
fn windows_preflight_refuses_redirected_ancestors_and_either_file_slot() {
    let f = Fixture::new();
    f.existing("standalone", "1.2.3", BUNDLED);
    let outside = f.base.join("actual");
    let parent = f.bin.parent().unwrap();
    fs::rename(parent, &outside).unwrap();
    junction::create(&outside, parent).unwrap();
    let command = f.bin.join(command_name());
    assert!(preflight_windows_owner_in(&f.bin, &command).is_err());
    assert_eq!(
        fs::read(outside.join("bin").join(command_name())).unwrap(),
        BUNDLED
    );
    junction::delete(parent).unwrap();
    fs::remove_dir(parent).unwrap();

    fs::rename(outside, parent).unwrap();
    let unrelated = f.base.join("unrelated");
    fs::create_dir(&unrelated).unwrap();
    for name in [command_name(), RECEIPT.into()] {
        let link = f.bin.join(&name);
        let saved = f.bin.join("original");
        fs::rename(&link, &saved).unwrap();
        junction::create(&unrelated, &link).unwrap();
        assert!(preflight_windows_owner_in(&f.bin, &command).is_err());
        assert_eq!(fs::read_dir(&unrelated).unwrap().count(), 0);
        junction::delete(&link).unwrap();
        fs::remove_dir(&link).unwrap();
        fs::rename(&saved, &link).unwrap();
    }
    assert!(preflight_windows_owner_in(&f.bin, &command).is_ok());
}

#[cfg(windows)]
#[test]
fn windows_preflight_rejects_changed_or_busy_executable_without_writing() {
    let f = Fixture::new();
    f.existing("desktop", "1.2.3", BUNDLED);
    let command = f.bin.join(command_name());
    let receipt = f.bin.join(RECEIPT);
    let bytes = fs::read(&receipt).unwrap();
    let lock = OpenOptions::new()
        .write(true)
        .share_mode(0)
        .open(&command)
        .unwrap();
    assert!(preflight_windows_owner_in(&f.bin, &command).is_err());
    drop(lock);
    fs::write(&command, b"changed executable").unwrap();
    assert!(preflight_windows_owner_in(&f.bin, &command).is_err());
    assert_eq!(fs::read(&receipt).unwrap(), bytes);
    assert_eq!(fs::read(&command).unwrap(), b"changed executable");
}

#[cfg(windows)]
fn standalone_proof() -> Result<(CliIdentity, u64)> {
    Ok((identity(BUNDLED), BUNDLED.len() as u64))
}

#[cfg(windows)]
#[test]
fn standalone_claim_publishes_only_the_canonical_receipt() {
    let f = Fixture::new();
    fs::create_dir_all(&f.bin).unwrap();
    let command = f.bin.join(command_name());
    fs::write(&command, BUNDLED).unwrap();
    assert!(preflight_windows_owner_in(&f.bin, &command).is_err());
    claim_standalone_in(&f.bin, &command, standalone_proof).unwrap();
    let observed = preflight_windows_owner_in(&f.bin, &command).unwrap();
    assert_eq!(observed.receipt.owner, Owner::Standalone);
    assert_eq!(
        observed.receipt_bytes,
        encode_receipt(Owner::Standalone, &identity(BUNDLED)).unwrap()
    );
    assert_eq!(fs::read(&command).unwrap(), BUNDLED);
    assert_eq!(fs::read_dir(&f.bin).unwrap().count(), 2);
    assert!(claim_standalone_in(&f.bin, &command, || panic!("already owned")).is_err());
}

#[cfg(windows)]
#[test]
fn standalone_claim_never_transfers_desktop_or_claims_conflicting_directories() {
    let f = Fixture::new();
    let command = f.bin.join(command_name());
    f.existing("desktop", env!("CARGO_PKG_VERSION"), BUNDLED);
    let receipt = f.bin.join(RECEIPT);
    let existing = fs::read(&receipt).unwrap();
    assert!(claim_standalone_in(&f.bin, &command, || panic!("already owned")).is_err());
    assert_eq!(fs::read(&receipt).unwrap(), existing);
    fs::remove_file(&receipt).unwrap();

    for slot in [
        "skilldo.cmd",
        ".skilldo-cli.update-ticket",
        ".skilldo-cli.next",
        ".skilldo-cli.previous",
        ".skilldo-install-in-progress.tmp",
        "unknown",
    ] {
        let conflict = f.bin.join(slot);
        fs::write(&conflict, b"unrelated").unwrap();
        assert!(claim_standalone_in(&f.bin, &command, || panic!("not clean")).is_err());
        assert!(!receipt.exists());
        assert_eq!(fs::read(&conflict).unwrap(), b"unrelated");
        fs::remove_file(conflict).unwrap();
    }
    assert!(claim_standalone_in(&f.bin, &f.source, || panic!("outside standard path")).is_err());
}

#[cfg(windows)]
#[test]
fn standalone_claim_requires_verified_current_bytes_and_rechecks_conflicts() {
    let f = Fixture::new();
    fs::create_dir_all(&f.bin).unwrap();
    let command = f.bin.join(command_name());
    let receipt = f.bin.join(RECEIPT);
    fs::write(&command, BUNDLED).unwrap();
    assert!(
        claim_standalone_in(&f.bin, &command, || anyhow::bail!("No official signature")).is_err()
    );
    for mismatch in ["version", "target", "digest", "size"] {
        assert!(claim_standalone_in(&f.bin, &command, || {
            let (mut proof, mut size) = standalone_proof()?;
            match mismatch {
                "version" => proof.version = "1.2.3".into(),
                "target" => proof.target = "aarch64-apple-darwin".into(),
                "digest" => proof.binary_sha256 = "0".repeat(64),
                _ => size += 1,
            }
            Ok((proof, size))
        })
        .is_err());
        assert!(!receipt.exists());
        assert_eq!(fs::read(&command).unwrap(), BUNDLED);
    }
    assert!(claim_standalone_in(&f.bin, &command, || {
        fs::write(&receipt, b"late existing receipt").unwrap();
        standalone_proof()
    })
    .is_err());
    assert_eq!(fs::read(receipt).unwrap(), b"late existing receipt");
    assert_eq!(fs::read(command).unwrap(), BUNDLED);
}

#[cfg(windows)]
#[test]
fn windows_pin_prevents_delete_access_until_released() {
    let f = Fixture::new();
    fs::create_dir_all(&f.bin).unwrap();
    let request_delete_access = || {
        OpenOptions::new()
            .access_mode(0x1_0000) // DELETE: no deletion is performed
            .share_mode(7)
            .custom_flags(OPEN_REPARSE_POINT | BACKUP_SEMANTICS)
            .open(&f.bin)
    };
    drop(request_delete_access().unwrap());
    let pins = pin_windows_directory(&f.bin, false).unwrap().unwrap();
    assert_eq!(
        request_delete_access().unwrap_err().raw_os_error(),
        Some(32)
    );
    drop(pins);
    drop(request_delete_access().unwrap());
}
