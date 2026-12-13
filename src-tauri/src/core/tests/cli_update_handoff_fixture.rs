//! Isolated Windows fixture, deliberately not wired into the application.
//! To run as an isolated binary (Rust 2021, anyhow and sha2), set
//! SKILLDO_FIXTURE_REAL_PIN to temporary Rust source containing the unmodified
//! OPEN_REPARSE_POINT, BACKUP_SEMANTICS, REPARSE_POINT and pin_directory
//! declarations extracted from cli_binary_switch.rs. This avoids bringing in
//! the production transaction module. Run without arguments; the fixture uses TEMP.
#![cfg(windows)]

mod cli_binary_switch {
    use std::fs::{File, OpenOptions};
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    use std::path::{Component, Path, PathBuf, Prefix};

    use anyhow::{ensure, Context, Result};

    include!(env!("SKILLDO_FIXTURE_REAL_PIN"));
}

#[path = "../cli_update_handoff.rs"]
mod handoff;

use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{self, Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{ensure, Context, Result};
use sha2::{Digest, Sha256};

use handoff::{Binding, HELPER_MODE, HELPER_NAME};

const BINDING: Binding = Binding {
    nonce: [17; 16],
    original_receipt_sha256: [34; 32],
    replacement_receipt_sha256: [51; 32],
    ticket_sha256: [68; 32],
};

fn root() -> Result<PathBuf> {
    Ok(std::env::current_exe()?
        .parent()
        .context("No fixture directory")?
        .to_owned())
}

fn flag(dir: &Path, name: &str) -> Result<()> {
    fs::write(dir.join(name), b"ok")?;
    Ok(())
}

fn wait_for(dir: &Path, name: &str, time: Duration) -> Result<()> {
    let deadline = Instant::now() + time;
    while !dir.join(name).exists() {
        ensure!(
            Instant::now() < deadline,
            "Fixture marker {name} did not appear"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    Ok(())
}

fn installed_hash(dir: &Path) -> Result<[u8; 32]> {
    Ok(Sha256::digest(fs::read(dir.join("skilldo.exe"))?).into())
}

fn parent() -> Result<()> {
    let dir = root()?;
    // A process-owned Windows file handle. The fixture write callback must be
    // unable to run early even though the parent already got a valid ACK.
    let _blocker = OpenOptions::new()
        .write(true)
        .create_new(true)
        .share_mode(0)
        .open(dir.join("parent-lock"))?;
    let _handed_off = handoff::hand_off(&dir, &installed_hash(&dir)?, BINDING)?;
    flag(&dir, "handoff")?;
    wait_for(&dir, "allow-parent-exit", Duration::from_secs(10))?;
    // process::exit deliberately does not run Rust destructors. The OS releases
    // parent-lock when this exact process object exits, not earlier.
    process::exit(0);
}

fn helper() -> Result<()> {
    let dir = root()?;
    let mode = fs::read_to_string(dir.join("fixture-mode"))?;
    match mode.as_str() {
        "no-ack" => return Ok(()),
        "pin-parent-chain" => {
            flag(&dir, "helper-before-pin")?;
            wait_for(&dir, "finish-pin-test", Duration::from_secs(4))?;
            return Ok(());
        }
        "timeout" => {
            let mut request = [0; 132];
            std::io::stdin().read_exact(&mut request)?;
            std::thread::sleep(Duration::from_secs(6));
            // Attempt ACK after the parent has already timed out. A release
            // would be the only path to a callback. No release may exist.
            request[..8].copy_from_slice(b"SDACK001");
            let _ = std::io::stdout().write_all(&request);
            ensure!(
                std::io::stdin().read(&mut [0])? == 0,
                "Parent released after an ACK deadline"
            );
            flag(&dir, "finished")?;
            return Ok(());
        }
        "truncated-ack" => {
            std::io::stdout().write_all(b"SDACK001")?;
            return Ok(());
        }
        "malformed-ack" => {
            std::io::stdout().write_all(&[1; 132])?;
            return Ok(());
        }
        "trailing-ack" => {
            let mut request = [0; 132];
            std::io::stdin().read_exact(&mut request)?;
            request[..8].copy_from_slice(b"SDACK001");
            let mut ack = std::io::stdout().lock();
            ack.write_all(&request)?;
            ack.write_all(&[1])?;
            return Ok(());
        }
        "wrong-binding-ack" => {
            let mut request = [0; 132];
            std::io::stdin().read_exact(&mut request)?;
            request[..8].copy_from_slice(b"SDACK001");
            request[20] ^= 1;
            std::io::stdout().write_all(&request)?;
            return Ok(());
        }
        "reject-auth" | "real" | "reject-release" | "wrong-pid" | "wrong-marker"
        | "wrong-image-name" | "wrong-image-dir" | "wait-timeout" => {}
        _ => anyhow::bail!("Unknown fixture mode: {mode}"),
    }
    let result = handoff::run_helper(
        |binding| {
            ensure!(binding == BINDING, "Fixture binding was altered");
            ensure!(
                mode != "reject-auth",
                "Synthetic transaction is not authorized"
            );
            flag(&dir, "authorized")?;
            Ok(dir.clone())
        },
        |authorized| {
            if mode == "real" {
                let _acquired = OpenOptions::new()
                    .write(true)
                    .share_mode(0)
                    .open(authorized.join("parent-lock"))?;
            }
            flag(&authorized, "callback")
        },
    );
    if mode != "real" {
        fs::write(dir.join("finished"), format!("{result:#?}"))?;
    }
    result
}

fn parent_error(mode: &str) -> Result<()> {
    let dir = root()?;
    let mut hash = installed_hash(&dir)?;
    if mode == "wrong-digest" {
        hash[0] ^= 0xff;
    }
    let result = handoff::hand_off(&dir, &hash, BINDING);
    let error = result.expect_err("A rejected handoff was reported successful");
    fs::write(dir.join("result"), format!("{error:#}"))?;
    Ok(())
}

// Direct adversarial transport fixture, not a callable pathway in SkillDo.
fn fake_parent(mode: &str) -> Result<()> {
    let dir = root()?;
    let helper_dir = if mode == "wrong-image-dir" {
        dir.parent()
            .context("Missing fixture owner sibling")?
            .join(mode)
    } else {
        dir
    };
    let mut helper = Command::new(helper_dir.join(HELPER_NAME))
        .arg(HELPER_MODE)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let pid = process::id();
    let marker = handoff::current_creation_marker()?;
    let mut request = [0; 132];
    request[..8].copy_from_slice(b"SDREQ001");
    request[8..12].copy_from_slice(
        &if mode == "wrong-pid" {
            helper.id()
        } else {
            pid
        }
        .to_le_bytes(),
    );
    request[12..20].copy_from_slice(
        &if mode == "wrong-marker" {
            marker ^ 1
        } else {
            marker
        }
        .to_le_bytes(),
    );
    request[20..36].copy_from_slice(&BINDING.nonce);
    request[36..68].copy_from_slice(&BINDING.original_receipt_sha256);
    request[68..100].copy_from_slice(&BINDING.replacement_receipt_sha256);
    request[100..].copy_from_slice(&BINDING.ticket_sha256);
    let mut input = helper.stdin.take().context("No fixture input")?;
    input.write_all(&request)?;
    let mut ack = Vec::new();
    helper
        .stdout
        .take()
        .context("No fixture output")?
        .read_to_end(&mut ack)?;
    if matches!(
        mode,
        "wrong-marker" | "wrong-pid" | "wrong-image-name" | "wrong-image-dir"
    ) {
        ensure!(ack.is_empty(), "A mismatched parent sent ACK");
    } else {
        ensure!(
            ack.len() == 132 && &ack[..8] == b"SDACK001",
            "Missing exact ACK"
        );
        if mode == "wait-timeout" {
            request[..8].copy_from_slice(b"SDREL001");
            input.write_all(&request)?;
        }
        // Otherwise close stdin and exit without the final release.
    }
    drop(input);
    if mode == "wait-timeout" {
        wait_for(&helper_dir, "finished", Duration::from_secs(33))?;
    }
    Ok(())
}

struct Suite(PathBuf);

impl Drop for Suite {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

impl Suite {
    fn create() -> Result<Self> {
        let stamp = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let dir = std::env::temp_dir().join(format!("skilldo-handoff-{}-{stamp}", process::id()));
        fs::create_dir(&dir)?;
        Ok(Self(dir))
    }

    fn case(&self, mode: &str) -> Result<PathBuf> {
        self.case_at(self.0.join(mode), mode)
    }

    fn case_at(&self, path: PathBuf, mode: &str) -> Result<PathBuf> {
        fs::create_dir_all(&path)?;
        fs::copy(std::env::current_exe()?, path.join("skilldo.exe"))?;
        fs::write(path.join("fixture-mode"), mode)?;
        Ok(path)
    }
}

fn require_parent_pins(suite: &Suite) -> Result<()> {
    let ancestor = suite.0.join("pin-ancestor");
    let dir = suite.case_at(ancestor.join("bin"), "pin-parent-chain")?;
    let probe_delete_access = |path: &Path| {
        OpenOptions::new()
            .access_mode(0x0001_0000)
            .share_mode(7)
            .custom_flags(0x0200_0000)
            .open(path)
    };
    // Request DELETE access without deleting or renaming anything. The
    // synthetic helper below deliberately has not called its own pin routine.
    drop(probe_delete_access(&ancestor)?);
    drop(probe_delete_access(&dir)?);
    let mut parent = Command::new(dir.join("skilldo.exe"))
        .args(["parent-error", "pin-parent-chain"])
        .spawn()?;
    wait_for(&dir, "helper-before-pin", Duration::from_secs(3))?;
    for path in [&ancestor, &dir] {
        let blocked = probe_delete_access(path).expect_err("Handoff directory was not pinned");
        ensure!(
            blocked.raw_os_error() == Some(32),
            "Expected Windows sharing violation: {blocked}"
        );
    }
    flag(&dir, "finish-pin-test")?;
    ensure!(parent.wait()?.success(), "Pin fixture parent failed");
    drop(probe_delete_access(&ancestor)?);
    drop(probe_delete_access(&dir)?);
    println!("directory pin: owner and ancestor denied DELETE access while parent awaited ACK, before helper pinning");
    Ok(())
}

fn exercise() -> Result<()> {
    let suite = Suite::create()?;
    require_parent_pins(&suite)?;
    let dir = suite.case("real")?;
    let mut parent = Command::new(dir.join("skilldo.exe"))
        .arg("parent")
        .spawn()?;
    wait_for(&dir, "handoff", Duration::from_secs(8))?;
    ensure!(
        dir.join("authorized").exists(),
        "ACK preceded authorization"
    );
    let signed_hash = installed_hash(&dir)?;
    ensure!(
        handoff::remove_verified_helper(&dir, &signed_hash).is_err()
            && dir.join(HELPER_NAME).is_file(),
        "Running helper must not be removed"
    );
    std::thread::sleep(Duration::from_millis(200));
    ensure!(
        parent.try_wait()?.is_none() && !dir.join("callback").exists(),
        "Callback ran before parent exit"
    );
    flag(&dir, "allow-parent-exit")?;
    ensure!(parent.wait()?.success(), "Fixture parent failed");
    wait_for(&dir, "callback", Duration::from_secs(3))?;
    println!("real: authorized -> ACK -> parent still alive/no callback -> parent exit -> callback acquired Windows lock");
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        match handoff::remove_verified_helper(&dir, &signed_hash) {
            Ok(true) => break,
            Err(_) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            other => anyhow::bail!("Exited authenticated helper was not removable: {other:?}"),
        }
    }
    ensure!(
        !dir.join(HELPER_NAME).exists() && !handoff::remove_verified_helper(&dir, &signed_hash)?,
        "Exact helper was not cleaned once"
    );
    println!("cleanup: running helper retained, exited authenticated helper removed");

    let linked = suite.case("linked-helper")?;
    let installed = linked.join("skilldo.exe");
    let alias = linked.join(HELPER_NAME);
    fs::hard_link(&installed, &alias)?;
    let hash = installed_hash(&linked)?;
    let error = handoff::remove_verified_helper(&linked, &hash)
        .expect_err("A linked helper was accepted for cleanup");
    ensure!(
        error.to_string().contains("linked CLI helper")
            && alias.is_file()
            && installed_hash(&linked)? == hash,
        "Cleanup changed a hard link or its source: {error:#}"
    );
    println!("cleanup: exact digest with multiple hard links retained");

    for (mode, expected) in [
        ("no-ack", "Incomplete CLI handoff frame"),
        ("truncated-ack", "Incomplete CLI handoff frame"),
        ("malformed-ack", "Invalid CLI handoff frame tag"),
        ("trailing-ack", "Unexpected trailing CLI handoff bytes"),
        ("wrong-binding-ack", "Mismatched CLI helper ACK"),
        ("reject-auth", "Incomplete CLI handoff frame"),
        ("timeout", "timed out"),
        ("wrong-digest", "does not match"),
        ("occupied", "existing files are not replaced"),
    ] {
        let dir = suite.case(mode)?;
        if mode == "occupied" {
            fs::write(dir.join(HELPER_NAME), b"keep this")?;
        }
        ensure!(
            Command::new(dir.join("skilldo.exe"))
                .args(["parent-error", mode])
                .status()?
                .success(),
            "Fixture didn't reject {mode}"
        );
        let result = fs::read_to_string(dir.join("result"))?;
        ensure!(
            result.contains(expected),
            "Unexpected result for {mode}: {result}"
        );
        if mode == "occupied" {
            ensure!(
                fs::read(dir.join(HELPER_NAME))? == b"keep this",
                "Occupied helper was overwritten"
            );
            ensure!(
                handoff::remove_verified_helper(&dir, &installed_hash(&dir)?).is_err()
                    && fs::read(dir.join(HELPER_NAME))? == b"keep this",
                "Unknown helper was deleted"
            );
        }
        if mode == "wrong-digest" {
            ensure!(
                !dir.join(HELPER_NAME).exists(),
                "Invalid A produced a helper"
            );
        }
        if matches!(mode, "timeout" | "reject-auth") {
            wait_for(&dir, "finished", Duration::from_secs(4))?;
        }
        ensure!(!dir.join("callback").exists(), "Callback ran for {mode}");
        println!("{mode}: rejected, no callback");
    }

    for (mode, expected) in [
        ("wrong-pid", "Wrong CLI helper creator PID"),
        ("wrong-marker", "CLI parent creation marker did not match"),
        (
            "wrong-image-name",
            "CLI helper parent is not the installed CLI",
        ),
        (
            "wrong-image-dir",
            "CLI helper parent is not the installed CLI",
        ),
        ("reject-release", "Incomplete CLI handoff frame"),
        ("wait-timeout", "CLI parent has not exited in time"),
    ] {
        let dir = suite.case(mode)?;
        fs::copy(dir.join("skilldo.exe"), dir.join(HELPER_NAME))?;
        let invoking_image = match mode {
            "wrong-image-name" => {
                let renamed = dir.join("renamed-cli.exe");
                fs::copy(dir.join("skilldo.exe"), &renamed)?;
                renamed
            }
            "wrong-image-dir" => suite.case("external-parent")?.join("skilldo.exe"),
            _ => dir.join("skilldo.exe"),
        };
        ensure!(
            Command::new(invoking_image)
                .args(["fake-parent", mode])
                .status()?
                .success(),
            "Adversarial fixture failed: {mode}"
        );
        wait_for(&dir, "finished", Duration::from_secs(3))?;
        let result = fs::read_to_string(dir.join("finished"))?;
        ensure!(
            result.contains(expected),
            "Unexpected result for {mode}: {result}"
        );
        ensure!(!dir.join("callback").exists(), "Callback ran for {mode}");
        if matches!(mode, "wrong-image-name" | "wrong-image-dir") {
            ensure!(
                !dir.join("authorized").exists(),
                "Authorization ran for {mode}"
            );
        }
        println!("{mode}: rejected, no callback");
    }
    Ok(())
}

fn main() -> Result<()> {
    let mut args = std::env::args();
    let _ = args.next();
    match args.next().as_deref() {
        Some(HELPER_MODE) => helper(),
        Some("parent") => parent(),
        Some("parent-error") => parent_error(&args.next().context("Missing fixture case")?),
        Some("fake-parent") => fake_parent(&args.next().context("Missing fixture case")?),
        None => exercise(),
        _ => anyhow::bail!("Unknown fixture invocation"),
    }
}
