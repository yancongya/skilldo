//! Private Windows CLI self-update transport. A successful parent call records
//! handoff, not installation. The coordinator must independently authenticate the
//! signed transaction and re-check the on-disk state before a switch.
#![cfg(windows)]

use std::ffi::{c_void, OsStr};
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, Write};
use std::os::windows::ffi::OsStringExt;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::{AsRawHandle, FromRawHandle, RawHandle};
use std::path::{Path, PathBuf};
use std::process::{self, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::{ensure, Context, Result};
use sha2::{Digest, Sha256};

use super::cli_binary_switch::pin_directory;

pub(crate) const HELPER_NAME: &str = "skilldo-update-helper.exe";
pub(crate) const HELPER_MODE: &str = "--internal-cli-update-handoff-v1";
const INSTALLED_NAME: &str = "skilldo.exe";
const MAX_BINARY: u64 = 256 * 1024 * 1024;
const OPEN_REPARSE_POINT: u32 = 0x0020_0000;
const REPARSE_POINT: u32 = 0x400;
const PROTOCOL_TIMEOUT: Duration = Duration::from_secs(5);
const EXIT_TIMEOUT_MS: u32 = 30_000;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Binding {
    pub(crate) nonce: [u8; 16],
    pub(crate) original_receipt_sha256: [u8; 32],
    pub(crate) replacement_receipt_sha256: [u8; 32],
    pub(crate) ticket_sha256: [u8; 32],
}

#[must_use = "An accepted handoff is not evidence of an installed update"]
#[derive(Debug)]
pub(crate) struct HandedOff;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Frame {
    pid: u32,
    marker: u64,
    binding: Binding,
}

const FRAME_BYTES: usize = 132;
const REQUEST: &[u8; 8] = b"SDREQ001";
const ACK: &[u8; 8] = b"SDACK001";
const RELEASE: &[u8; 8] = b"SDREL001";

impl Frame {
    fn encode(self, tag: &[u8; 8]) -> [u8; FRAME_BYTES] {
        let mut bytes = [0; FRAME_BYTES];
        bytes[..8].copy_from_slice(tag);
        bytes[8..12].copy_from_slice(&self.pid.to_le_bytes());
        bytes[12..20].copy_from_slice(&self.marker.to_le_bytes());
        bytes[20..36].copy_from_slice(&self.binding.nonce);
        bytes[36..68].copy_from_slice(&self.binding.original_receipt_sha256);
        bytes[68..100].copy_from_slice(&self.binding.replacement_receipt_sha256);
        bytes[100..].copy_from_slice(&self.binding.ticket_sha256);
        bytes
    }

    fn read(reader: &mut impl Read, tag: &[u8; 8]) -> Result<Self> {
        let mut bytes = [0; FRAME_BYTES];
        reader
            .read_exact(&mut bytes)
            .context("Incomplete CLI handoff frame")?;
        Self::decode(&bytes, tag)
    }

    fn decode(bytes: &[u8; FRAME_BYTES], tag: &[u8; 8]) -> Result<Self> {
        ensure!(&bytes[..8] == tag, "Invalid CLI handoff frame tag");
        let frame = Self {
            pid: u32::from_le_bytes(bytes[8..12].try_into()?),
            marker: u64::from_le_bytes(bytes[12..20].try_into()?),
            binding: Binding {
                nonce: bytes[20..36].try_into()?,
                original_receipt_sha256: bytes[36..68].try_into()?,
                replacement_receipt_sha256: bytes[68..100].try_into()?,
                ticket_sha256: bytes[100..].try_into()?,
            },
        };
        frame.validate()?;
        Ok(frame)
    }

    fn validate(self) -> Result<()> {
        let binding = self.binding;
        ensure!(
            self.pid != 0
                && self.marker != 0
                && binding.nonce != [0; 16]
                && binding.original_receipt_sha256 != [0; 32]
                && binding.replacement_receipt_sha256 != [0; 32]
                && binding.original_receipt_sha256 != binding.replacement_receipt_sha256
                && binding.ticket_sha256 != [0; 32],
            "Invalid CLI handoff identity"
        );
        Ok(())
    }
}

fn expect_eof(reader: &mut impl Read) -> Result<()> {
    ensure!(
        reader.read(&mut [0])? == 0,
        "Unexpected trailing CLI handoff bytes"
    );
    Ok(())
}

fn bounded<T: Send + 'static>(
    label: &'static str,
    action: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    let (sender, receiver) = mpsc::sync_channel(0);
    std::thread::Builder::new()
        .name(label.to_owned())
        .spawn(move || {
            let _ = sender.send(action());
        })
        .context("Cannot start handoff I/O")?;
    receiver
        .recv_timeout(PROTOCOL_TIMEOUT)
        .with_context(|| label.to_owned())?
}

fn open_executable(path: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .share_mode(1) // FILE_SHARE_READ; prevent writes/deletes through launch.
        .custom_flags(OPEN_REPARSE_POINT)
        .open(path)
        .context("Cannot lock CLI handoff executable")?;
    validate_executable(&file)?;
    Ok(file)
}

fn validate_executable(file: &File) -> Result<()> {
    let meta = file.metadata()?;
    ensure!(
        meta.is_file()
            && meta.file_attributes() & REPARSE_POINT == 0
            && (1..=MAX_BINARY).contains(&meta.len()),
        "Invalid or redirected CLI handoff executable"
    );
    Ok(())
}

fn verify_executable(mut file: &File, expected: &[u8; 32]) -> Result<()> {
    file.rewind()?;
    let mut hash = Sha256::new();
    let read = io::copy(&mut file.take(MAX_BINARY + 1), &mut hash)?;
    ensure!(
        (1..=MAX_BINARY).contains(&read) && <[u8; 32]>::from(hash.finalize()) == *expected,
        "CLI helper does not match the authenticated installed release"
    );
    file.rewind()?;
    Ok(())
}

fn stage_helper(directory: &Path, installed_sha256: &[u8; 32]) -> Result<File> {
    let installed = open_executable(&directory.join(INSTALLED_NAME))?;
    verify_executable(&installed, installed_sha256)?;
    let mut source = installed.take(MAX_BINARY + 1);
    let helper = directory.join(HELPER_NAME);
    let mut staged = OpenOptions::new()
        .write(true)
        .create_new(true)
        .share_mode(0)
        .custom_flags(OPEN_REPARSE_POINT)
        .open(&helper)
        .context("Cannot reserve a fresh CLI helper; existing files are not replaced")?;
    let copied = io::copy(&mut source, &mut staged)?;
    ensure!(
        (1..=MAX_BINARY).contains(&copied),
        "CLI helper source size changed"
    );
    staged.sync_all()?;
    drop(staged);

    let pinned = open_executable(&helper)?;
    verify_executable(&pinned, installed_sha256)?;
    Ok(pinned)
}

/// Recover only an exact, previously authorized helper from the fixed slot.
/// Call from a later non-helper process with the directory still pinned, using
/// the original installed digest authenticated from retained signed evidence.
/// Busy, unknown and redirected files are not removed.
pub(crate) fn remove_verified_helper(
    directory: &Path,
    installed_sha256: &[u8; 32],
) -> Result<bool> {
    ensure!(
        directory.is_absolute(),
        "Expected fixed absolute CLI directory"
    );
    ensure!(
        std::env::current_exe()?.file_name() != Some(OsStr::new(HELPER_NAME)),
        "A CLI helper cannot remove itself"
    );
    let file = match OpenOptions::new()
        .access_mode(0x8001_0000) // GENERIC_READ | DELETE
        .share_mode(0)
        .custom_flags(OPEN_REPARSE_POINT)
        .open(directory.join(HELPER_NAME))
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => {
            return Err(error).context("Cannot exclusively lock the CLI helper for cleanup")
        }
    };
    validate_executable(&file)?;
    verify_executable(&file, installed_sha256)?;
    ensure!(
        win::link_count(&file)? == 1,
        "A linked CLI helper is not eligible for cleanup"
    );
    win::mark_for_delete(&file)?;
    drop(file);
    Ok(true)
}

pub(crate) fn current_creation_marker() -> Result<u64> {
    win::marker(win::current())
}

/// The coordinator supplies its fixed owner directory and must ensure that its
/// transaction and the installed digest came from the same signed ticket. This
/// bridge pins the directory and its parents through staging, ACK and release.
/// No occupied helper slot is reused or unlinked here, even after a failure.
/// Before calling this, release any lock the non-mutating helper check needs.
pub(crate) fn hand_off(
    directory: &Path,
    installed_sha256: &[u8; 32],
    binding: Binding,
) -> Result<HandedOff> {
    let _directories = pin_directory(directory)?;
    let frame = Frame {
        pid: process::id(),
        marker: current_creation_marker()?,
        binding,
    };
    frame.validate()?;
    let pinned = stage_helper(directory, installed_sha256)?;
    let mut child = Command::new(directory.join(HELPER_NAME))
        .arg(HELPER_MODE)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("Cannot start the authenticated CLI helper")?;
    drop(pinned);

    let mut input = child
        .stdin
        .take()
        .context("Missing CLI helper input pipe")?;
    let mut output = child.stdout.take().context("Missing CLI helper ACK pipe")?;
    // The first frame fits in the new empty pipe; the reply is read only
    // after peeking availability. No I/O thread is left behind on parent timeout.
    input
        .write_all(&frame.encode(REQUEST))
        .context("Incomplete CLI handoff frame: CLI helper closed before ACK")?;
    read_ack(&mut output, frame)?;

    // Only the calling thread can release this request. On a timeout the I/O
    // worker may finish late, but cannot send a release. This fresh pipe is now
    // empty (the ACK came after consuming the whole request) and fits a frame.
    input
        .write_all(&frame.encode(RELEASE))
        .context("Cannot release CLI helper")?;
    drop(input);
    Ok(HandedOff)
}

fn read_ack(output: &mut (impl Read + AsRawHandle), frame: Frame) -> Result<()> {
    let deadline = Instant::now() + PROTOCOL_TIMEOUT;
    let mut bytes = [0; FRAME_BYTES];
    let mut received = 0;
    loop {
        match win::peek(output)? {
            Some(0) => {}
            Some(count) => {
                let count = count as usize;
                ensure!(
                    count <= FRAME_BYTES - received,
                    "Unexpected trailing CLI handoff bytes"
                );
                let end = received + count;
                output.read_exact(&mut bytes[received..end])?;
                received = end;
                if received == FRAME_BYTES {
                    ensure!(
                        Frame::decode(&bytes, ACK)? == frame,
                        "Mismatched CLI helper ACK"
                    );
                }
            }
            None => {
                ensure!(received == FRAME_BYTES, "Incomplete CLI handoff frame");
                return Ok(());
            }
        }
        ensure!(Instant::now() < deadline, "CLI helper ACK timed out");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Dispatch only for exactly the private helper invocation. 'authorize' is a
/// read-only check: rederive the owner from trusted install policy, authenticate
/// the fixed on-disk ticket/receipts, and match all of 'binding' before returning
/// context. 'after_exit' must reconcile and revalidate live state before writing.
/// The helper process must exit on return or error; it must not reuse stdio.
pub(crate) fn run_helper<T>(
    authorize: impl FnOnce(Binding) -> Result<T>,
    after_exit: impl FnOnce(T) -> Result<()>,
) -> Result<()> {
    let mut args = std::env::args_os();
    let _ = args.next();
    ensure!(
        args.next().as_deref() == Some(OsStr::new(HELPER_MODE))
            && args.next().is_none()
            && std::env::current_exe()?.file_name() == Some(OsStr::new(HELPER_NAME)),
        "Unexpected CLI helper invocation"
    );
    let (mut input, mut output) = win::take_pipes()?;
    let (frame, mut input) = bounded("CLI handoff request timed out", move || {
        let frame = Frame::read(&mut input, REQUEST)?;
        Ok((frame, input))
    })?;
    let parent = win::open_creator(frame.pid, frame.marker)?;
    // Query the kernel's image path on the already bound process object. The
    // executable path is not part of the wire format and is never caller supplied.
    let helper_image = win::process_image(win::current())?;
    let directory = helper_image
        .parent()
        .context("CLI helper has no local directory")?;
    let _directories = pin_directory(directory)?;
    ensure!(
        win::parent_image(&parent)? == directory.join(INSTALLED_NAME),
        "CLI helper parent is not the installed CLI in the same directory"
    );
    let approved = authorize(frame.binding)?;
    ensure!(!win::exited(&parent, 0)?, "CLI parent exited before ACK");

    bounded("CLI handoff release timed out", move || {
        output.write_all(&frame.encode(ACK))?;
        drop(output);
        ensure!(
            Frame::read(&mut input, RELEASE)? == frame,
            "Mismatched CLI helper release"
        );
        expect_eof(&mut input)
    })?;
    ensure!(
        win::exited(&parent, EXIT_TIMEOUT_MS)?,
        "CLI parent has not exited in time"
    );
    after_exit(approved)
}

mod win {
    use super::*;

    type Handle = *mut c_void;
    const INVALID: Handle = -1_isize as Handle;
    const FILE_TYPE_PIPE: u32 = 3;

    struct Owned(Handle);

    impl Drop for Owned {
        fn drop(&mut self) {
            unsafe { CloseHandle(self.0) };
        }
    }

    pub(super) struct Parent(Owned);

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct Filetime {
        low: u32,
        high: u32,
    }

    #[repr(C)]
    struct FileInformation {
        attributes: u32,
        creation: Filetime,
        access: Filetime,
        write: Filetime,
        volume: u32,
        size_high: u32,
        size_low: u32,
        links: u32,
        index_high: u32,
        index_low: u32,
    }

    #[repr(C)]
    struct ProcessEntry {
        size: u32,
        usage: u32,
        pid: u32,
        default_heap: usize,
        module: u32,
        threads: u32,
        parent: u32,
        priority: i32,
        flags: u32,
        image: [u16; 260],
    }

    #[link(name = "Kernel32")]
    extern "system" {
        fn GetCurrentProcess() -> Handle;
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> Handle;
        fn GetProcessTimes(
            handle: Handle,
            c: *mut Filetime,
            e: *mut Filetime,
            k: *mut Filetime,
            u: *mut Filetime,
        ) -> i32;
        fn QueryFullProcessImageNameW(
            handle: Handle,
            flags: u32,
            name: *mut u16,
            size: *mut u32,
        ) -> i32;
        fn WaitForSingleObject(handle: Handle, milliseconds: u32) -> u32;
        fn CloseHandle(handle: Handle) -> i32;
        fn CreateToolhelp32Snapshot(flags: u32, process: u32) -> Handle;
        fn Process32FirstW(snapshot: Handle, entry: *mut ProcessEntry) -> i32;
        fn Process32NextW(snapshot: Handle, entry: *mut ProcessEntry) -> i32;
        fn GetStdHandle(which: u32) -> Handle;
        fn SetStdHandle(which: u32, handle: Handle) -> i32;
        fn GetFileType(handle: Handle) -> u32;
        fn GetFileInformationByHandle(handle: Handle, info: *mut FileInformation) -> i32;
        fn PeekNamedPipe(
            pipe: Handle,
            buffer: *mut c_void,
            length: u32,
            read: *mut u32,
            total: *mut u32,
            remaining: *mut u32,
        ) -> i32;
        fn SetFileInformationByHandle(
            file: Handle,
            kind: i32,
            info: *const c_void,
            size: u32,
        ) -> i32;
    }

    pub(super) fn current() -> Handle {
        unsafe { GetCurrentProcess() }
    }

    pub(super) fn marker(handle: Handle) -> Result<u64> {
        let (mut created, mut end, mut kernel, mut user) = Default::default();
        if unsafe { GetProcessTimes(handle, &mut created, &mut end, &mut kernel, &mut user) } == 0 {
            return Err(io::Error::last_os_error()).context("Cannot read real CLI process marker");
        }
        Ok((u64::from(created.high) << 32) | u64::from(created.low))
    }

    pub(super) fn process_image(handle: Handle) -> Result<PathBuf> {
        // NT's maximum non-null UTF-16 path length is 32,767. Request the
        // Win32 path format from the same API for both images so no user
        // spelling, PATH, symlink resolution or case folding enters comparison.
        let mut name = vec![0u16; 32_768];
        let mut size = name.len() as u32;
        if unsafe { QueryFullProcessImageNameW(handle, 0, name.as_mut_ptr(), &mut size) } == 0 {
            return Err(io::Error::last_os_error()).context("Cannot query bound CLI process image");
        }
        ensure!(
            (1..name.len()).contains(&(size as usize)),
            "Invalid bound CLI process image path"
        );
        let path = PathBuf::from(std::ffi::OsString::from_wide(&name[..size as usize]));
        ensure!(
            path.is_absolute(),
            "Bound CLI process image path is not absolute"
        );
        Ok(path)
    }

    pub(super) fn parent_image(parent: &Parent) -> Result<PathBuf> {
        process_image(parent.0 .0)
    }

    fn creator_pid() -> Result<u32> {
        let snapshot = unsafe { CreateToolhelp32Snapshot(2, 0) }; // TH32CS_SNAPPROCESS
        if snapshot == INVALID {
            return Err(io::Error::last_os_error()).context("Cannot identify CLI helper creator");
        }
        let snapshot = Owned(snapshot);
        // PROCESSENTRY32W contains only integral C fields.
        let mut entry: ProcessEntry = unsafe { std::mem::zeroed() };
        entry.size = std::mem::size_of::<ProcessEntry>() as u32;
        let mut found = unsafe { Process32FirstW(snapshot.0, &mut entry) };
        while found != 0 {
            if entry.pid == process::id() {
                return Ok(entry.parent);
            }
            found = unsafe { Process32NextW(snapshot.0, &mut entry) };
        }
        anyhow::bail!("CLI helper creator is not in the process snapshot")
    }

    pub(super) fn open_creator(pid: u32, expected_marker: u64) -> Result<Parent> {
        ensure!(
            creator_pid()? == pid && pid != process::id(),
            "Wrong CLI helper creator PID"
        );
        // SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION. Non-inheritable.
        let handle = unsafe { OpenProcess(0x0010_1000, 0, pid) };
        if handle.is_null() {
            return Err(io::Error::last_os_error()).context("Cannot open CLI parent process");
        }
        let parent = Parent(Owned(handle));
        let actual = marker(parent.0 .0)?;
        // If the original creator exited and its PID was recycled, its new
        // creation timestamp cannot be older than this running helper.
        ensure!(
            actual == expected_marker && actual < marker(current())? && !exited(&parent, 0)?,
            "CLI parent creation marker did not match a live creator"
        );
        Ok(parent)
    }

    pub(super) fn exited(parent: &Parent, timeout_ms: u32) -> Result<bool> {
        match unsafe { WaitForSingleObject(parent.0 .0, timeout_ms) } {
            0 => Ok(true),      // WAIT_OBJECT_0
            0x102 => Ok(false), // WAIT_TIMEOUT
            _ => Err(io::Error::last_os_error()).context("Cannot wait on CLI parent process"),
        }
    }

    pub(super) fn take_pipes() -> Result<(File, File)> {
        const INPUT: u32 = (-10_i32) as u32;
        const OUTPUT: u32 = (-11_i32) as u32;
        let input = unsafe { GetStdHandle(INPUT) };
        let output = unsafe { GetStdHandle(OUTPUT) };
        ensure!(
            input != output
                && [input, output].iter().all(|&handle| {
                    !handle.is_null()
                        && handle != INVALID
                        && unsafe { GetFileType(handle) } == FILE_TYPE_PIPE
                }),
            "CLI helper requires private pipe stdio"
        );
        // Transfer ownership once; EOF on stdout is part of the ACK. This
        // private entry point has not used, and must not later use, stdio.
        let take = |which, handle| -> Result<File> {
            if unsafe { SetStdHandle(which, std::ptr::null_mut()) } == 0 {
                return Err(io::Error::last_os_error()).context("Cannot detach CLI helper pipe");
            }
            Ok(unsafe { File::from_raw_handle(handle as RawHandle) })
        };
        Ok((take(INPUT, input)?, take(OUTPUT, output)?))
    }

    pub(super) fn peek(pipe: &impl AsRawHandle) -> Result<Option<u32>> {
        let mut total = 0;
        let null = std::ptr::null_mut();
        if unsafe {
            PeekNamedPipe(
                pipe.as_raw_handle(),
                null,
                0,
                std::ptr::null_mut(),
                &mut total,
                std::ptr::null_mut(),
            )
        } != 0
        {
            return Ok(Some(total));
        }
        let error = io::Error::last_os_error();
        match error.raw_os_error() {
            Some(109 | 232 | 233) => Ok(None), // BROKEN_PIPE, NO_DATA, PIPE_NOT_CONNECTED
            _ => Err(error).context("Cannot read CLI helper ACK pipe"),
        }
    }

    pub(super) fn mark_for_delete(file: &File) -> Result<()> {
        let delete = true; // FILE_DISPOSITION_INFO.DeleteFile (BOOLEAN)
        if unsafe {
            SetFileInformationByHandle(file.as_raw_handle(), 4, (&delete as *const bool).cast(), 1)
        } == 0
        {
            return Err(io::Error::last_os_error()).context("Cannot mark CLI helper for cleanup");
        }
        Ok(())
    }

    pub(super) fn link_count(file: &File) -> Result<u32> {
        let mut info = std::mem::MaybeUninit::<FileInformation>::uninit();
        if unsafe { GetFileInformationByHandle(file.as_raw_handle(), info.as_mut_ptr()) } == 0 {
            return Err(io::Error::last_os_error()).context("Cannot inspect CLI helper file links");
        }
        Ok(unsafe { info.assume_init() }.links)
    }
}
