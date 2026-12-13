use super::*;
use crate::core::cli_update_manifest::CliAsset;
use sha2::{Digest, Sha256};
use std::fs;

const BYTES: &[u8] = b"fixture CLI - never run";

fn manifest() -> VerifiedManifest {
    VerifiedManifest {
        state: ReleaseState::Current,
        version: env!("CARGO_PKG_VERSION").into(),
        asset: CliAsset {
            target: tauri::utils::platform::target_triple().unwrap(),
            asset: String::new(),
            size: 1,
            sha256: String::new(),
            binary_size: BYTES.len() as u64,
            binary_sha256: hex::encode(Sha256::digest(BYTES)),
        },
    }
}

struct Fixture {
    _temp: tempfile::TempDir,
    base: PathBuf,
    exe: PathBuf,
    source: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let exe = if cfg!(windows) {
            base.join(PRODUCT_NAME).join("app.exe")
        } else {
            base.join("Applications/SkillDo.app/Contents/MacOS/app")
        };
        let source = exe.with_file_name(companion_cli::command_name());
        fs::create_dir_all(exe.parent().unwrap()).unwrap();
        fs::write(&exe, b"desktop").unwrap();
        fs::write(&source, BYTES).unwrap();
        fs::write(
            installation_marker(&exe, &base, cfg!(windows)).unwrap(),
            b"marker",
        )
        .unwrap();
        Self {
            _temp: temp,
            base,
            exe,
            source,
        }
    }

    fn run(&self, verified: VerifiedManifest) -> DesktopCliStatus {
        setup_at(
            &self.exe,
            &self.base,
            Some(BundleType::Nsis),
            || Ok(verified),
            |expected| {
                companion_cli::register(&self.source, &self.base, std::iter::empty(), expected)
            },
        )
    }
}

#[test]
fn startup_and_ipc_are_inert_in_tests() {
    assert_eq!(on_startup().state, Outcome::Disabled);
    let setup = DesktopCliSetup::default();
    assert_eq!(snapshot(&setup).state, Outcome::Checking);
    setup.set(status(Outcome::Unverified)).unwrap();
    for _ in 0..2 {
        let json = serde_json::to_value(snapshot(&setup)).unwrap();
        assert_eq!(json, serde_json::json!({"state":"unverified"}));
    }
}

#[test]
fn noninstalled_and_incomplete_bundles_do_not_request_a_manifest() {
    let f = Fixture::new();
    let probe = |path: &Path| {
        setup_at(
            path,
            &f.base,
            Some(BundleType::Nsis),
            || panic!("network"),
            |_| panic!("publication"),
        )
        .state
    };
    assert_eq!(
        probe(&f.base.join("target/release/app.exe")),
        Outcome::NotInstalled
    );
    assert_eq!(
        probe(&f.base.join("Downloads/SkillDo.app/Contents/MacOS/app")),
        Outcome::NotInstalled
    );
    fs::remove_file(&f.source).unwrap();
    assert_eq!(probe(&f.exe), Outcome::InvalidBundle);
    fs::remove_file(installation_marker(&f.exe, &f.base, cfg!(windows)).unwrap()).unwrap();
    assert_eq!(probe(&f.exe), Outcome::NotInstalled);
}

#[test]
fn mac_layout_only_accepts_applications_and_rejects_translocation() {
    let f = Fixture::new();
    let exe = f.base.join("Applications/SkillDo.app/Contents/MacOS/app");
    assert_eq!(
        installation_marker(&exe, &f.base, false),
        Some(f.base.join("Applications/SkillDo.app/Contents/Info.plist"))
    );
    let temporary = f.base.join("AppTranslocation");
    assert!(installation_marker(
        &temporary.join("Applications/SkillDo.app/Contents/MacOS/app"),
        &temporary,
        false
    )
    .is_none());
    #[cfg(unix)]
    {
        assert!(installation_marker(
            Path::new("/Applications/SkillDo.app/Contents/MacOS/app"),
            &f.base,
            false
        )
        .is_some());
        assert!(installation_marker(
            Path::new("/Volumes/Installer/Applications/SkillDo.app/Contents/MacOS/app"),
            Path::new("/Volumes/Installer"),
            false
        )
        .is_none());
    }
}

#[cfg(windows)]
#[test]
fn matching_path_and_uninstaller_are_not_enough_without_nsis() {
    let f = Fixture::new();
    for bundle_type in [None, Some(BundleType::Msi)] {
        let result = setup_at(
            &f.exe,
            &f.base,
            bundle_type,
            || panic!("network"),
            |_| panic!("publication"),
        );
        assert_eq!(result.state, Outcome::NotInstalled);
    }
}

#[cfg(windows)]
#[test]
fn junction_installation_is_rejected_before_network() {
    let f = Fixture::new();
    let moved = f.base.join("ordinary");
    let installed = f.exe.parent().unwrap();
    fs::rename(installed, &moved).unwrap();
    junction::create(&moved, installed).unwrap();
    let result = setup_at(
        &f.exe,
        &f.base,
        Some(BundleType::Nsis),
        || panic!("network"),
        |_| panic!("publication"),
    );
    junction::delete(installed).unwrap();
    assert_eq!(result.state, Outcome::NotInstalled);
}

#[test]
fn rejects_offline_untrusted_mismatched_or_changed_bundles() {
    let f = Fixture::new();
    let result = setup_at(
        &f.exe,
        &f.base,
        Some(BundleType::Nsis),
        || anyhow::bail!("private network error"),
        |_| panic!("publication"),
    );
    assert_eq!(result.state, Outcome::Unverified);
    let mut altered = manifest();
    altered.state = ReleaseState::Available;
    assert_eq!(f.run(altered).state, Outcome::Unverified);
    let mut altered = manifest();
    altered.version = "9999.1.1".into();
    assert_eq!(f.run(altered).state, Outcome::Unverified);
    let mut altered = manifest();
    altered.asset.target = "other".into();
    assert_eq!(f.run(altered).state, Outcome::Unverified);
    let mut altered = manifest();
    altered.asset.binary_size += 1;
    assert_eq!(f.run(altered).state, Outcome::InvalidBundle);
    let mut altered = manifest();
    altered.asset.binary_sha256 = "0".repeat(64);
    assert_eq!(f.run(altered).state, Outcome::Blocked);
    assert_eq!(f.run(manifest()).state, Outcome::Installed);
}

#[test]
fn verified_registration_is_idempotent_and_not_equivalent_to_path_access() {
    let f = Fixture::new();
    let first = f.run(manifest());
    assert_eq!(first.state, Outcome::Installed);
    let command = first.command.as_ref().unwrap();
    assert_eq!(fs::read(command).unwrap(), BYTES);
    assert_eq!(serde_json::to_value(&first).unwrap()["onPath"], false);
    assert_eq!(f.run(manifest()).state, Outcome::Current);
    let other = f.base.join("other");
    fs::create_dir(&other).unwrap();
    fs::write(other.join(companion_cli::command_name()), b"another").unwrap();
    let conflict = setup_at(
        &f.exe,
        &f.base,
        Some(BundleType::Nsis),
        || Ok(manifest()),
        |expected| companion_cli::register(&f.source, &f.base, std::iter::once(other), expected),
    );
    assert_eq!(conflict.state, Outcome::Blocked);
    assert_eq!(fs::read(command).unwrap(), BYTES);
    fs::write(command, b"local install").unwrap();
    assert_eq!(f.run(manifest()).state, Outcome::Blocked);
    assert_eq!(fs::read(command).unwrap(), b"local install");
}
