//! Read a standalone release archive without extracting paths to disk.
use std::io::{Cursor, Read};

use anyhow::{ensure, Context, Result};
use flate2::bufread::GzDecoder;
use sha2::{Digest, Sha256};

use super::cli_update_manifest::CliAsset;

const MAX_BYTES: u64 = 256 * 1024 * 1024;
const TAR_OVERHEAD: u64 = 1024 * 1024;

pub(super) fn verified_binary(asset: &CliAsset, archive: &[u8]) -> Result<Vec<u8>> {
    ensure!(
        archive.len() as u64 == asset.size
            && (1..=MAX_BYTES).contains(&asset.size)
            && (1..=MAX_BYTES).contains(&asset.binary_size),
        "Unexpected standalone CLI asset length"
    );
    check_hash(archive, &asset.sha256).context("Standalone CLI archive integrity")?;
    let binary = if asset.asset.ends_with(".zip") {
        read_zip(archive, asset.binary_size)?
    } else if asset.asset.ends_with(".tar.gz") {
        read_tar(archive, asset.binary_size)?
    } else {
        anyhow::bail!("Unsupported standalone CLI archive")
    };
    check_hash(&binary, &asset.binary_sha256).context("Standalone CLI executable integrity")?;
    Ok(binary)
}

fn check_hash(data: &[u8], expected: &str) -> Result<()> {
    ensure!(
        hex::encode(Sha256::digest(data)) == expected,
        "SHA-256 mismatch"
    );
    Ok(())
}

fn exact_bytes(reader: impl Read, length: u64) -> Result<Vec<u8>> {
    let mut output = Vec::new();
    reader.take(length + 1).read_to_end(&mut output)?;
    ensure!(output.len() as u64 == length, "Executable length mismatch");
    Ok(output)
}

fn read_zip(archive: &[u8], length: u64) -> Result<Vec<u8>> {
    // The release job writes a single-disk ZIP with one entry and no comment.
    // ZipArchive indexes by name, so len() alone misses duplicate records.
    let end = archive.last_chunk::<22>().context("Truncated ZIP footer")?;
    ensure!(
        end.starts_with(b"PK\x05\x06\0\0\0\0\x01\0\x01\0") && end.ends_with(b"\0\0"),
        "Unexpected ZIP directory footer"
    );
    let mut zip = zip::ZipArchive::new(Cursor::new(archive))?;
    let directory = zip.central_directory_start();
    ensure!(
        zip.offset() == 0 && zip.len() == 1,
        "Expected one archive member"
    );
    let entry = zip.by_index(0)?;
    // A single central record (46-byte header + name + extras) must meet the footer.
    let record_size = 46 + entry.name_raw().len() + entry.extra_data().map_or(0, <[u8]>::len);
    ensure!(
        entry.comment().is_empty()
            && directory.checked_add(record_size as u64 + 22) == Some(archive.len() as u64),
        "Unexpected ZIP central directory"
    );
    let mut stream = archive;
    let local =
        zip::read::read_zipfile_from_stream(&mut stream)?.context("Missing local ZIP member")?;
    ensure!(
        entry.name_raw() == b"skilldo.exe"
            && entry.name() == "skilldo.exe"
            && local.name_raw() == entry.name_raw()
            && local.compression() == entry.compression()
            && local.size() == entry.size()
            && local.compressed_size() == entry.compressed_size()
            && local.crc32() == entry.crc32()
            && entry.header_start() == 0
            && entry.central_header_start() == directory
            && entry.data_start().checked_add(entry.compressed_size()) == Some(directory)
            && entry.is_file()
            && matches!(entry.unix_mode().unwrap_or(0) & 0o170000, 0 | 0o100000)
            && entry.size() == length,
        "Unexpected Windows archive member"
    );
    exact_bytes(entry, length)
}

fn read_tar(archive: &[u8], length: u64) -> Result<Vec<u8>> {
    let limit = length + TAR_OVERHEAD;
    let mut decoded = Vec::new();
    let mut gzip = GzDecoder::new(Cursor::new(archive));
    gzip.by_ref().take(limit + 1).read_to_end(&mut decoded)?;
    ensure!(decoded.len() as u64 <= limit, "Oversize tar payload");
    ensure!(
        gzip.into_inner().position() == archive.len() as u64,
        "Unexpected data follows gzip stream"
    );
    let mut tar = tar::Archive::new(Cursor::new(decoded));
    tar.set_ignore_zeros(true);
    let mut entries = tar.entries()?.raw(true);
    let entry = entries.next().context("Empty tar archive")??;
    ensure!(
        entry.path_bytes().as_ref() == b"skilldo"
            && entry.header().entry_type().is_file()
            && entry.size() == length,
        "Unexpected Unix archive member"
    );
    let binary = exact_bytes(entry, length)?;
    ensure!(entries.next().is_none(), "Expected one archive member");
    Ok(binary)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    const DATA: &[u8] = b"fixture; not a runnable executable";

    fn asset(name: &str, bytes: &[u8], binary: &[u8]) -> CliAsset {
        CliAsset {
            target: String::new(),
            asset: name.to_owned(),
            size: bytes.len() as u64,
            sha256: hex::encode(Sha256::digest(bytes)),
            binary_size: binary.len() as u64,
            binary_sha256: hex::encode(Sha256::digest(binary)),
        }
    }

    fn zip(entries: &[&str]) -> Vec<u8> {
        let mut file = zip::ZipWriter::new(Cursor::new(Vec::new()));
        for name in entries {
            file.start_file(*name, zip::write::SimpleFileOptions::default())
                .unwrap();
            file.write_all(DATA).unwrap();
        }
        file.finish().unwrap().into_inner()
    }

    fn tar(name: &str, kind: tar::EntryType) -> Vec<u8> {
        let gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        let mut file = tar::Builder::new(gzip);
        let mut header = tar::Header::new_ustar();
        header.set_entry_type(kind);
        header.set_size(if kind.is_file() { DATA.len() as u64 } else { 0 });
        if kind.is_symlink() {
            header.set_link_name("other").unwrap();
        }
        header.set_mode(0o755);
        header.set_cksum();
        let bytes = if kind.is_file() { DATA } else { &[] };
        file.append_data(&mut header, name, bytes).unwrap();
        file.into_inner().unwrap().finish().unwrap()
    }

    #[test]
    fn accepts_exact_release_archives() {
        for (name, bytes) in [
            ("skilldo-cli-windows-x64.zip", zip(&["skilldo.exe"])),
            (
                "skilldo-cli-macos-aarch64.tar.gz",
                tar("skilldo", tar::EntryType::Regular),
            ),
        ] {
            assert_eq!(
                verified_binary(&asset(name, &bytes, DATA), &bytes).unwrap(),
                DATA
            );
        }
    }

    #[test]
    fn rejects_unexpected_paths_links_and_extra_members_even_with_matching_archive_digest() {
        for (name, bytes) in [
            ("a.zip", zip(&["wrap/skilldo.exe"])),
            ("a.zip", zip(&["skilldo.exe", "extra"])),
            ("a.tar.gz", tar("wrap/skilldo", tar::EntryType::Regular)),
            ("a.tar.gz", tar("skilldo", tar::EntryType::Symlink)),
        ] {
            assert!(verified_binary(&asset(name, &bytes, DATA), &bytes).is_err());
        }
    }

    #[test]
    fn rejects_duplicate_names_divergent_local_headers_and_trailing_zip_data() {
        let mut duplicate = zip(&["skilldo.exe", "skillex.exe"]);
        // ZipWriter rejects duplicate names. Rename both headers of the second entry.
        while let Some(i) = duplicate.windows(11).position(|s| s == b"skillex.exe") {
            duplicate[i..i + 11].copy_from_slice(b"skilldo.exe");
        }
        // A second central record is still invalid if the count falsely declares one.
        let mut hidden = zip(&["skilldo.exe"]);
        let mut footer = hidden.split_off(hidden.len() - 22);
        let size = u32::from_le_bytes(footer[12..16].try_into().unwrap());
        hidden.extend_from_within(hidden.len() - size as usize..);
        footer[12..16].copy_from_slice(&(size * 2).to_le_bytes());
        hidden.extend(footer);
        let mut mismatch = zip(&["skilldo.exe"]);
        mismatch[30] = b'x'; // The first byte of the local name, not the central name.
        let mut trailing = zip(&["skilldo.exe"]);
        trailing.push(0);
        for bytes in [duplicate, hidden, mismatch, trailing] {
            assert!(verified_binary(&asset("a.zip", &bytes, DATA), &bytes).is_err());
        }
    }

    #[test]
    fn rejects_tampering_and_unknown_formats() {
        let mut bytes = zip(&["skilldo.exe"]);
        let meta = asset("a.zip", &bytes, DATA);
        let wrong_binary = asset("a.zip", &bytes, &[0; DATA.len()]);
        assert!(verified_binary(&wrong_binary, &bytes).is_err());
        assert!(verified_binary(&asset("a.bin", &bytes, DATA), &bytes).is_err());
        let trailing = [tar("skilldo", tar::EntryType::Regular), vec![0]].concat();
        assert!(verified_binary(&asset("a.tar.gz", &trailing, DATA), &trailing).is_err());
        bytes[0] ^= 1;
        assert!(verified_binary(&meta, &bytes).is_err());
        assert!(verified_binary(&meta, &bytes[1..]).is_err());
    }
}
