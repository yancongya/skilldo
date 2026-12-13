use super::*;

const OLD: &[u8] = b"synthetic previous CLI, never executed";
const NEW: &[u8] = b"synthetic staged CLI, never executed";

struct Fixture {
    _temp: tempfile::TempDir,
    bin: PathBuf,
    receipt: Vec<u8>,
}

impl Fixture {
    fn new(owner: &str) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let bin = temp
            .path()
            .canonicalize()
            .unwrap()
            .join("SkillDo test")
            .join("bin");
        fs::create_dir_all(&bin).unwrap();
        let receipt = serde_json::to_vec(&serde_json::json!({
            "schema": 1,
            "owner": owner,
            "identity": {
                "product": format!("{APP_IDENTIFIER}.cli"),
                "target": format!("{}-pc-windows-msvc", std::env::consts::ARCH),
                "version":"0.1.0",
                "binarySha256":hex::encode(Sha256::digest(OLD))
            }
        }))
        .unwrap();
        fs::write(bin.join(OWNER_FILE), &receipt).unwrap();
        fs::write(bin.join(format!("{CLI_NAME}.exe")), OLD).unwrap();
        fs::write(bin.join(STAGED), NEW).unwrap();
        Self {
            _temp: temp,
            bin,
            receipt,
        }
    }

    fn approve(&self) -> ApprovedSwitch<'_> {
        ApprovedSwitch {
            directory: &self.bin,
            owner: "desktop",
            installed_sha256: Sha256::digest(OLD).into(),
            staged_sha256: Sha256::digest(NEW).into(),
            receipt_sha256: Sha256::digest(&self.receipt).into(),
        }
    }

    fn assert_original(&self) {
        assert_eq!(
            fs::read(self.bin.join(format!("{CLI_NAME}.exe"))).unwrap(),
            OLD
        );
        assert_eq!(fs::read(self.bin.join(STAGED)).unwrap(), NEW);
        assert!(!self.bin.join(PREVIOUS).exists());
    }
}

#[test]
fn promotion_preserves_previous_and_requires_separate_receipt_commit() {
    for owner in ["desktop", "standalone"] {
        let f = Fixture::new(owner);
        let mut approved = f.approve();
        approved.owner = owner;
        let pending = switch_cli(&approved).unwrap();
        assert_eq!(fs::read(pending.previous).unwrap(), OLD);
        assert_eq!(
            fs::read(f.bin.join(format!("{CLI_NAME}.exe"))).unwrap(),
            NEW
        );
        assert_eq!(fs::read(f.bin.join(OWNER_FILE)).unwrap(), f.receipt);
        assert!(!f.bin.join(STAGED).exists());
        assert!(switch_cli(&approved).is_err());
    }
}

#[test]
fn rejects_missing_unowned_or_changed_ownership_even_with_matching_cli_bytes() {
    let f = Fixture::new("standalone");
    assert!(switch_cli(&f.approve()).is_err());
    f.assert_original();
    fs::write(f.bin.join(OWNER_FILE), b"changed").unwrap();
    assert!(switch_cli(&f.approve()).is_err());
    fs::remove_file(f.bin.join(OWNER_FILE)).unwrap();
    assert!(switch_cli(&f.approve()).is_err());
    f.assert_original();
}

#[test]
fn changed_installed_or_staged_bytes_never_replace_an_entry() {
    for name in [format!("{CLI_NAME}.exe"), STAGED.into()] {
        let f = Fixture::new("desktop");
        fs::write(f.bin.join(&name), b"foreign").unwrap();
        assert!(switch_cli(&f.approve()).is_err());
        assert_eq!(fs::read(f.bin.join(&name)).unwrap(), b"foreign");
        assert!(!f.bin.join(PREVIOUS).exists());
    }
}

#[test]
fn real_open_handles_block_promotion_and_a_second_updater() {
    let f = Fixture::new("desktop");
    for name in [format!("{CLI_NAME}.exe"), STAGED.into(), OWNER_FILE.into()] {
        // Even a reader which would allow FILE_SHARE_DELETE must not be bypassed.
        let busy = File::open(f.bin.join(&name)).unwrap();
        assert!(switch_cli(&f.approve()).is_err());
        drop(busy);
        f.assert_original();
    }
    let owner = exclusive(&f.bin.join(OWNER_FILE), 4096).unwrap();
    assert!(switch_cli(&f.approve()).is_err());
    drop(owner);
    f.assert_original();
}

#[test]
fn read_only_or_interrupted_recovery_is_not_overwritten() {
    let f = Fixture::new("desktop");
    let old = f.bin.join(format!("{CLI_NAME}.exe"));
    let permissions = fs::metadata(&old).unwrap().permissions();
    let mut protected = permissions.clone();
    protected.set_readonly(true);
    fs::set_permissions(&old, protected).unwrap();
    let refused = switch_cli(&f.approve()).is_err();
    fs::set_permissions(&old, permissions).unwrap();
    assert!(refused);
    f.assert_original();
    let previous = f.bin.join(PREVIOUS);
    fs::write(&previous, b"interrupted").unwrap();
    assert!(switch_cli(&f.approve()).is_err());
    assert_eq!(fs::read(previous).unwrap(), b"interrupted");
    assert_eq!(fs::read(old).unwrap(), OLD);
    assert_eq!(fs::read(f.bin.join(STAGED)).unwrap(), NEW);
}

#[test]
fn refuses_junction_ancestors_and_redirected_files() {
    let f = Fixture::new("desktop");
    let junction = f._temp.path().join("redirect");
    junction::create(f.bin.parent().unwrap(), &junction).unwrap();
    let aliased = junction.join("bin");
    let mut approved = f.approve();
    approved.directory = &aliased;
    assert!(switch_cli(&approved).is_err());
    junction::delete(&junction).unwrap();
    f.assert_original();
    let stage = f.bin.join(STAGED);
    fs::remove_file(&stage).unwrap();
    junction::create(f._temp.path(), &stage).unwrap();
    assert!(switch_cli(&f.approve()).is_err());
    junction::delete(&stage).unwrap();
    assert_eq!(
        fs::read(f.bin.join(format!("{CLI_NAME}.exe"))).unwrap(),
        OLD
    );
    assert!(!f.bin.join(PREVIOUS).exists());
}
