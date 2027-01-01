//! Reader for backups written by Microsoft SQL Server (`BACKUP DATABASE ... TO DISK`).
//!
//! Every layout fact here was read from real files and checked against the server that wrote them
//! (SQL Server 2019 and 2025, plus Microsoft sample backups of 2012..2022): 46 backup sets in all.
//! Supported: full database backups, in one or more files and with a differential (`ms_media`), plain
//! or MS_XPRESS, not encrypted. The data pages
//! are handed to [`MdfReader`]; `ms_log` replays the transaction log inside the backup.

use crate::engine::{BackupFileEntry, BackupHeaderInfo, BackupLabelInfo, BackupSourceFormat, VerifyResult};
use crate::mdf_reader::{u16le, u32le, u64le, utf16, MdfReader, PageFile, NO_PAGE};
use crate::ms_xpress;
use crate::mtf::{CommonDblkHeader, MtfDateTime, SsetDblk, StreamHeader, TapeDblk};
use crate::sql_page::{compute_sql_page_checksum, PAGE_FLAG_CHECKSUM, SQL_PAGE_SIZE};
use cassql_core::{CasError, CasResult};
use std::sync::{Arc, Mutex};
use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Take, Write};
use std::path::{Path, PathBuf};

#[path = "ms_media.rs"]
mod ms_media;
pub use ms_media::PendingBase;

/// `software_vendor_id` of the `TAPE` block in every backup written by SQL Server 2012..2025.
const MS_VENDOR_ID: u16 = 0x1200;
const PAGE: u64 = SQL_PAGE_SIZE as u64;
const XPRESS_START: u64 = 0x1e0;
const MAX_METADATA: u64 = 16 << 20;
const PFS_INTERVAL: u32 = 8088;
const PFS_BODY: u64 = 100;
const PFS_ALLOCATED: u8 = 0x40;

/// `SFIN` file type: data, log, memory-optimized container.
pub const FILE_DATA: u32 = 1;
pub const FILE_LOG: u32 = 2;
pub const FILE_MEMORY_OPTIMIZED: u32 = 7;
/// `SFIN` status bits, checked against `RESTORE FILELISTONLY` of 2019 and 2025: the file is in the
/// backup (`IsPresent`); read-only (`IsReadOnly`); removed from the database, still listed by the
/// backup but never by the server.
const FILE_PRESENT: u32 = 0x4;
const FILE_READ_ONLY: u32 = 0x40;
const FILE_REMOVED: u32 = 0x20;

/// Log sequence number: virtual log file, block, slot.
pub type Lsn = (u32, u32, u16);

#[derive(Debug, Clone)]
pub struct MsBackupFile {
    pub file_id: u32,
    /// `FILE_DATA`, `FILE_LOG` or `FILE_MEMORY_OPTIMIZED`.
    pub file_type: u32,
    pub status: u32,
    pub filegroup_id: u32,
    pub size_bytes: u64,
    pub logical_name: String,
    pub physical_name: String,
    /// GUID of the full backup a differential of this file starts from; nil when it has none.
    pub differential_base: String,
}

#[derive(Debug, Clone)]
pub struct MsBackupSet {
    pub name: String,
    pub description: String,
    pub user_name: String,
    pub guid: String,
    /// `D` full database, `I` differential, `L` log, `F` file or filegroup.
    pub kind: char,
    /// `RESTORE HEADERONLY` flags: 16 = page checksums, 1024 = copy-only.
    pub flags: u32,
    pub db_name: String,
    pub server_name: String,
    pub db_version: u16,
    pub compat_level: u8,
    pub software_major: u8,
    pub software_minor: u8,
    pub first_lsn: Lsn,
    pub last_lsn: Lsn,
    pub checkpoint_lsn: Lsn,
    pub database_backup_lsn: Lsn,
    pub db_created: MtfDateTime,
    /// Backup time. Start and finish fall in the same second in every set compared with the server,
    /// so which of the two this field is could not be told: it is reported for both.
    pub start: MtfDateTime,
    pub backup_size: u64,
    compressed_size: Option<u64>,
    pub files: Vec<MsBackupFile>,
    pub filegroups: Vec<(u32, String)>,
    /// The streams in file order, at logical MTF offsets in either container.
    streams: Vec<(StreamHeader, u64)>,
    /// A compression or encryption algorithm is declared somewhere in the set.
    transformed: bool,
}

pub struct MsBackup {
    path: PathBuf,
    compressed: bool,
    expanded: Option<ExpandedBackup>,
    staging_dir: Option<PathBuf>,
    pub tape: TapeDblk,
    pub media_set_id: String,
    pub family_count: u16,
    pub family_sequence: u16,
    pub sets: Vec<MsBackupSet>,
}

fn unsupported(path: &Path, why: &str) -> CasError {
    CasError::NotImplemented(format!("cannot restore the Microsoft SQL Server backup '{}': {why}", path.display()))
}

fn corrupt(path: &Path, why: impl std::fmt::Display) -> CasError {
    CasError::Storage(format!("corrupted backup file '{}': {why}", path.display()))
}

fn read_at(f: &mut (impl Read + Seek), pos: u64, buf: &mut [u8]) -> io::Result<()> {
    f.seek(SeekFrom::Start(pos))?;
    f.read_exact(buf)
}

/// One disk-backed MTF image. PageFile keeps open handles; they remain readable after unlink.
pub(crate) struct ExpandedBackup {
    path: PathBuf,
    pub(crate) file: File,
}

impl Drop for ExpandedBackup {
    fn drop(&mut self) {
        #[cfg(not(windows))]
        if let Err(e) = fs::remove_file(&self.path) {
            tracing::warn!(%e, "could not remove temporary SQL Server backup image");
        }
    }
}

impl ExpandedBackup {
    pub(crate) fn create(parent: &Path) -> io::Result<Self> {
        let dir = parent.join(".cassql-msxpress");
        #[cfg(unix)]
        let create = std::os::unix::fs::DirBuilderExt::mode(&mut fs::DirBuilder::new(), 0o700).create(&dir);
        #[cfg(not(unix))]
        let create = fs::create_dir(&dir);
        match create {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
        let meta = fs::symlink_metadata(&dir)?;
        if !meta.is_dir() {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "invalid MS_XPRESS staging directory"));
        }
        #[cfg(windows)]
        if std::os::windows::fs::MetadataExt::file_attributes(&meta) & 0x400 != 0 {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "MS_XPRESS staging directory is a reparse point"));
        }
        #[cfg(unix)]
        if std::os::unix::fs::PermissionsExt::mode(&meta.permissions()) & 0o077 != 0 {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "MS_XPRESS staging directory is not private"));
        }
        cassql_core::private_fs::try_protect(&dir)?;
        if cassql_core::private_fs::open_to_users(&dir, true) {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "MS_XPRESS staging directory is writable by other users"));
        }

        let path = dir.join(format!("{}.mtf", uuid::Uuid::new_v4()));
        let mut options = OpenOptions::new();
        options.read(true).write(true).create_new(true);
        #[cfg(windows)]
        // The kernel deletes the image on the last close, including process termination.
        std::os::windows::fs::OpenOptionsExt::custom_flags(&mut options, 0x0400_0000);
        #[cfg(unix)]
        {
            std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        }
        #[cfg(not(windows))]
        {
            // Protect the gap between creating an image and taking its per-file lock.
            let guard = OpenOptions::new().write(true).create(true).truncate(false).open(dir.join("lock"))?;
            guard.lock()?;
            for entry in fs::read_dir(&dir)? {
                let entry = entry?;
                let path = entry.path();
                if !entry.file_type()?.is_file() || path.extension().is_none_or(|ext| ext != "mtf")
                    || path.file_stem().and_then(|s| s.to_str()).and_then(|s| uuid::Uuid::parse_str(s).ok()).is_none() {
                    continue;
                }
                match OpenOptions::new().write(true).open(&path) {
                    Ok(stale) if stale.try_lock().is_ok() => match fs::remove_file(&path) {
                        Ok(()) => {}
                        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                        Err(e) => return Err(e),
                    },
                    Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
                    _ => {}
                }
            }
            let image = Self { file: options.open(&path)?, path };
            image.file.lock()?;
            Ok(image)
        }
        #[cfg(windows)]
        {
            let image = Self { file: options.open(&path)?, path };
            cassql_core::private_fs::try_protect(&image.path)?;
            if cassql_core::private_fs::open_to_users(&image.path, false) {
                return Err(io::Error::new(io::ErrorKind::PermissionDenied, "MS_XPRESS staging image is readable by other users"));
            }
            Ok(image)
        }
    }
}

/// SQL Server uses this checksum on compressed payloads and the seek table. Rotate the
/// accumulator once per little-endian word, padding the last partial word with zeros.
fn frame_checksum(bytes: &[u8]) -> u32 {
    bytes.chunks(4).fold(0u32, |acc, bytes| {
        let mut word = [0; 4];
        word[..bytes.len()].copy_from_slice(bytes);
        acc.rotate_left(1) ^ u32::from_le_bytes(word)
    })
}

fn check_container(path: &Path, head: &[u8]) -> CasResult<()> {
    let bad = |why| corrupt(path, why);
    if head.len() < 16 {
        return Err(bad("truncated MSSQLBAK header"));
    }
    let version = u32le(head, 8);
    let format = u32le(head, 12);
    match (version, format) {
        (2, 3) => Ok(()),
        (2, 5 | 7) => Err(unsupported(path, "encrypted SQL Server backup (WITH ENCRYPTION) is not supported")),
        // 0x1b in 2016, 0x2b from 2019 on
        (2, 0x1b | 0x2b) => Err(unsupported(path, TDE)),
        (2, 0x83) => Err(unsupported(path, "ZSTD backup compression is not supported")),
        _ => Err(unsupported(path, &format!("unknown MSSQLBAK version {version} or compression format {format:#04x}"))),
    }
}

fn sector_size(path: &Path, tape: &[u8]) -> CasResult<u64> {
    if tape.len() < 96 || tape.get(..4) != Some(b"TAPE") {
        return Err(corrupt(path, "the first MS_XPRESS frame does not contain a TAPE header"));
    }
    let sector = u64::from(u16le(tape, 64)) * 512;
    if !(512..=65_536).contains(&sector) || !sector.is_power_of_two() {
        return Err(corrupt(path, "invalid MSSQLBAK sector size"));
    }
    Ok(sector)
}

fn check_filemark(path: &Path, frame: &[u8], sector: u64) -> CasResult<()> {
    CommonDblkHeader::decode(frame).map_err(|e| corrupt(path, e))?;
    // The unsigned 16-bit field wraps at 64 KiB; TAPE stores the size in 512-byte units.
    if u16le(frame, 8) != sector as u16 {
        return Err(corrupt(path, "invalid MSSQLBAK filemark"));
    }
    Ok(())
}

fn read_frame(path: &Path, pos: u64, frame: &[u8], src: &mut impl Read, encoded: &mut Vec<u8>) -> CasResult<()> {
    let mut checksum = [0u8; 4];
    src.read_exact(&mut checksum).map_err(|e| corrupt(path, format!("frame at {pos:#x}: {e}")))?;
    encoded.resize(usize::from(u16le(frame, 2)), 0);
    src.read_exact(encoded).map_err(|e| corrupt(path, format!("frame at {pos:#x}: {e}")))?;
    if frame_checksum(encoded) != u32::from_le_bytes(checksum) {
        return Err(corrupt(path, format!("MS_XPRESS frame at {pos:#x} failed its checksum")));
    }
    // Intel's QATzip gzip extension, when the compressor emits a wrapped frame.
    if encoded.starts_with(&[0x1f, 0x8b, 8, 4]) && encoded.get(10..16) == Some(b"\x0c\0QZ\x08\0") {
        return Err(unsupported(path, "QAT_DEFLATE backup compression is not supported"));
    }
    Ok(())
}

/// Walk the physical container once. The optional MTF image is for random page access;
/// metadata callers keep only the position of each independent frame and decode on demand.
fn scan_frames(path: &Path, file: &mut File, len: u64, mut image: Option<(&mut dyn Write, &Path)>) -> CasResult<(Vec<Frame>, u64)> {
    let bad = |why| corrupt(path, why);
    let mut src = BufReader::with_capacity(1 << 20, file);
    let mut encoded = Vec::new();
    let mut frames = Vec::new();
    let mut logical = 0u64;
    let mut sector = 0;
    let mut pos = XPRESS_START;
    let mut closed = false;
    let mut last_set_end = None;
    let mut set_logical = 0;
    src.seek(SeekFrom::Start(pos))?;
    while pos < len {
        // Frames can end just before a sector boundary, even when the padding header
        // itself crosses it. Reposition after reading only their individual headers.
        let mut frame = [0u8; 24];
        src.read_exact(&mut frame).map_err(|e| corrupt(path, format!("frame at {pos:#x}: {e}")))?;
        closed = false;
        let count = match frame[0] {
            0x21 => {
                let size = usize::from(frame[1]) * 512;
                if size == 0 || size > ms_xpress::MAX_OUTPUT {
                    return Err(bad("invalid MS_XPRESS output size"));
                }
                read_frame(path, pos, &frame, &mut src, &mut encoded)?;
                if image.is_some() || pos == XPRESS_START {
                    let decoded = ms_xpress::decompress(&encoded, size)
                        .map_err(|e| corrupt(path, format!("MS_XPRESS frame at {pos:#x}: {e}")))?;
                    if pos == XPRESS_START {
                        sector = sector_size(path, &decoded)?;
                    }
                    if let Some((out, parent)) = &mut image {
                        out.write_all(&decoded).map_err(|e| staging_error(parent, e))?;
                    }
                }
                if image.is_none() {
                    frames.push(Frame { logical, physical: pos, size, stored: false });
                }
                logical = logical.checked_add(size as u64).ok_or_else(|| bad("logical size overflow"))?;
                28 + encoded.len() as u64
            }
            b'S' if &frame[..4] == b"SFMB" && sector != 0 && pos.is_multiple_of(sector) => {
                encoded.resize(sector as usize, 0);
                encoded[..frame.len()].copy_from_slice(&frame);
                src.read_exact(&mut encoded[frame.len()..]).map_err(|e| corrupt(path, format!("filemark at {pos:#x}: {e}")))?;
                check_filemark(path, &encoded, sector)?;
                // End-of-data filemarks precede ESET. The closing mark points back to them.
                let mark = u32le(&encoded, 56);
                let end_of_data = u32le(&encoded, 4) & 0x0004_0000 != 0;
                if end_of_data {
                    last_set_end = Some(pos);
                } else if mark != 0 {
                    if last_set_end != Some(u64le(&encoded, 72)) {
                        return Err(corrupt(path, format!("closing MSSQLBAK filemark at {pos:#x} does not point to the end of its set")));
                    }
                    closed = true;
                }
                if let Some((out, parent)) = &mut image {
                    out.write_all(&encoded).map_err(|e| staging_error(parent, e))?;
                } else {
                    frames.push(Frame { logical, physical: pos, size: sector as usize, stored: true });
                }
                logical = logical.checked_add(sector).ok_or_else(|| bad("logical size overflow"))?;
                if !end_of_data {
                    set_logical = logical;
                }
                sector
            }
            0x20 | 0x24 if sector != 0 => {
                let count = 24 + u64::from(u16le(&frame, 2));
                if frame[1] != 0 || !(pos + count).is_multiple_of(sector) {
                    return Err(bad("invalid MSSQLBAK sector padding"));
                }
                src.seek_relative((count - 24) as i64)?;
                count
            }
            0x2c if sector != 0 => {
                // The table lists pairs of logical and physical offsets. The MTF reader
                // walks the expanded image in order, so it needs only the validated framing.
                let mut index = [0u8; 16];
                src.read_exact(&mut index).map_err(|e| corrupt(path, format!("seek table at {pos:#x}: {e}")))?;
                let length = u64::from(u32le(&index, 8));
                let entries = u64::from(u32le(&index, 4)) * 16;
                if 16 + entries > length || pos + 24 + length > len || !(pos + 24 + length).is_multiple_of(sector) {
                    return Err(bad("invalid MSSQLBAK seek table length"));
                }
                let mut checksum = 0u32;
                for _ in 0..entries / 16 {
                    let mut pair = [0; 16];
                    src.read_exact(&mut pair)?;
                    checksum = checksum.rotate_left(4) ^ frame_checksum(&pair);
                    // The writer's seek table is sparse and its logical offsets restart per set.
                    // When building a full index, cross-check each physical/logical anchor.
                    if image.is_none() {
                        let physical = u64le(&pair, 8);
                        let relative = u64le(&pair, 0);
                        let actual = frames.binary_search_by_key(&physical, |f| f.physical).ok().map(|i| frames[i].logical);
                        if actual.is_none_or(|found| found != relative && Some(found) != set_logical.checked_add(relative)) {
                            return Err(bad("invalid MSSQLBAK seek table position"));
                        }
                    }
                }
                if checksum != u32le(&index, 12) {
                    return Err(bad("MSSQLBAK seek table failed its checksum"));
                }
                src.seek_relative((length - 16 - entries) as i64)?;
                24 + length
            }
            other => return Err(unsupported(path, &format!("unknown MSSQLBAK frame type {other:#04x} at {pos:#x}; only MS_XPRESS without backup encryption or TDE is supported"))),
        };
        pos += count;
    }
    if pos != len || !closed {
        return Err(bad("truncated MSSQLBAK backup: missing closing filemark"));
    }
    if let Some((out, parent)) = image {
        out.flush().map_err(|e| staging_error(parent, e))?;
    }
    Ok((frames, logical))
}

struct Frame {
    logical: u64,
    physical: u64,
    size: usize,
    stored: bool,
}

/// Logical MTF view for metadata. Only one frame is decompressed and cached at a time.
struct IndexedMtf<'a> {
    path: &'a Path,
    src: File,
    frames: Vec<Frame>,
    len: u64,
    pos: u64,
    active: Option<usize>,
    encoded: Vec<u8>,
    bytes: Vec<u8>,
}

impl Read for IndexedMtf<'_> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if self.pos >= self.len || out.is_empty() {
            return Ok(0);
        }
        let active = self.active.filter(|&i| {
            let frame = &self.frames[i];
            (frame.logical..frame.logical + frame.size as u64).contains(&self.pos)
        });
        let i = if let Some(i) = active {
            i
        } else {
            self.active = None;
            let i = self.frames.partition_point(|f| f.logical <= self.pos).checked_sub(1)
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing MS_XPRESS frame"))?;
            let frame = &self.frames[i];
            self.src.seek(SeekFrom::Start(frame.physical))?;
            if frame.stored {
                self.bytes.resize(frame.size, 0);
                self.src.read_exact(&mut self.bytes)?;
            } else {
                let mut head = [0; 24];
                self.src.read_exact(&mut head)?;
                if head[0] != 0x21 || usize::from(head[1]) * 512 != frame.size {
                    return Err(io::Error::new(io::ErrorKind::InvalidData, "MS_XPRESS frame changed while reading metadata"));
                }
                read_frame(self.path, frame.physical, &head, &mut self.src, &mut self.encoded).map_err(io::Error::other)?;
                self.bytes = ms_xpress::decompress(&self.encoded, frame.size)
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            }
            self.active = Some(i);
            i
        };
        let offset = (self.pos - self.frames[i].logical) as usize;
        let n = out.len().min(self.bytes.len() - offset);
        out[..n].copy_from_slice(&self.bytes[offset..offset + n]);
        self.pos += n as u64;
        Ok(n)
    }
}

impl Seek for IndexedMtf<'_> {
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        self.pos = match from {
            SeekFrom::Start(pos) => Some(pos),
            SeekFrom::Current(off) => self.pos.checked_add_signed(off),
            SeekFrom::End(off) => self.len.checked_add_signed(off),
        }.ok_or(io::ErrorKind::InvalidInput)?;
        Ok(self.pos)
    }
}

fn staging_error(parent: &Path, error: io::Error) -> CasError {
    let reason = if error.kind() == io::ErrorKind::StorageFull { "disk full" } else { "could not write the temporary MTF image" };
    CasError::Storage(format!("MS_XPRESS restore staging in '{}': {reason}: {error}", parent.display()))
}

fn guid(b: &[u8]) -> String {
    <[u8; 16]>::try_from(b).map(|g| uuid::Uuid::from_bytes_le(g).to_string()).unwrap_or_default()
}

/// String of a metadata section: `u16` size and `u16` offset (from the section start), UTF-16LE.
fn text(s: &[u8], at: usize) -> String {
    let (size, off) = (u16le(s, at) as usize, u16le(s, at + 2) as usize);
    s.get(off..off + size).map(utf16).unwrap_or_default()
}

fn lsn(s: &[u8], at: usize) -> Lsn {
    (u32le(s, at), u32le(s, at + 4), u16le(s, at + 8))
}

/// Decimal form used by `RESTORE HEADERONLY` and `msdb`.
fn lsn_decimal(l: Lsn) -> u64 {
    (l.0 as u64).saturating_mul(1_000_000_000_000_000).saturating_add(l.1 as u64 * 100_000 + l.2 as u64)
}

fn date(s: &[u8], at: usize) -> MtfDateTime {
    MtfDateTime::decode(s[at..at + 5].try_into().expect("5 bytes"))
}

fn has_page_header(page: &[u8]) -> bool {
    page[0] == 1 && (1..=25).contains(&page[1])
}

/// Read as they are, the encrypted pages of a database under TDE look like an empty database.
pub(crate) const TDE: &str = "the database is encrypted with Transparent Data Encryption (TDE), which is not supported, not even WITH CONTINUE_AFTER_ERROR. On the source server run ALTER DATABASE ... SET ENCRYPTION OFF, wait until sys.dm_database_encryption_keys shows encryption_state = 1, run DROP DATABASE ENCRYPTION KEY in that database, and back it up again";

/// Certificate record of an `SFIN` section: kind, thumbprint length, thumbprint (the `TDEThumbprint` of
/// `RESTORE FILELISTONLY`). The kind proves nothing: it is 3 in 2025, 1 in 2016, and 1 followed by leftovers in
/// 2019 and 2022. All zeros without TDE.
fn sfin_has_tde(sfin: &[u8]) -> bool {
    sfin.get(0x1c0..0x1dc).is_some_and(|cert| u32le(cert, 4) == 20 && cert[8..].iter().any(|&b| b != 0))
}

fn unallocated_slot(
    path: &Path,
    at: u64,
    index: usize,
    anchor: Option<(u16, u32)>,
    pfs: &HashMap<(u16, u32), u64>,
    src: &mut (impl Read + Seek),
) -> CasResult<(u16, u32)> {
    let bad = || corrupt(path, format!("invalid page header at offset {at}; cannot confirm an unallocated slot in PFS"));
    let (id, base) = anchor.ok_or_else(bad)?;
    let pid = base + index as u32;
    let first = pid / PFS_INTERVAL * PFS_INTERVAL;
    let pos = pfs.get(&(id, first.max(1))).ok_or_else(bad)?;
    let mut flag = [0];
    read_at(src, pos + PFS_BODY + u64::from(pid - first), &mut flag)?;
    if flag[0] & PFS_ALLOCATED != 0 {
        return Err(corrupt(path, format!("invalid allocated page header at offset {at} ({id}:{pid})")));
    }
    Ok((id, pid))
}

fn verify_page_checksum(path: &Path, page: &[u8; SQL_PAGE_SIZE]) -> CasResult<()> {
    if compute_sql_page_checksum(page) != u32le(page, 60) {
        return Err(corrupt(path, format!("page {}:{} failed its checksum", u16le(page, 36), u32le(page, 32))));
    }
    Ok(())
}

impl MsBackupSet {
    /// Fills the set from an `MQCI` stream: a chain of sections (`tag`, `u32` length, body):
    /// `SCIN` = the set, `SFGI` = a filegroup, `SFIN` = a database file.
    fn read_metadata(&mut self, mqci: &[u8], path: &Path) -> CasResult<()> {
        let (mut pos, mut files, mut groups) = (0usize, Vec::new(), Vec::new());
        while pos + 8 <= mqci.len() {
            let len = u32le(mqci, pos + 4) as usize;
            let Some(s) = mqci.get(pos..pos + len).filter(|_| len >= 8) else { break };
            match &s[..4] {
                b"SCIN" if len >= 112 => {
                    self.flags = u32le(s, 8);
                    (self.software_minor, self.software_major) = (s[26], s[27]);
                    self.first_lsn = lsn(s, 32);
                    self.last_lsn = lsn(s, 42);
                    self.checkpoint_lsn = lsn(s, 52);
                    self.database_backup_lsn = lsn(s, 62);
                    (self.db_created, self.start) = (date(s, 72), date(s, 77));
                    self.kind = s[87] as char;
                    self.compat_level = s[91];
                    self.db_version = u16le(s, 94);
                    self.backup_size = u64le(s, 96);
                    self.db_name = text(s, 104);
                    self.server_name = text(s, 108);
                }
                b"SFGI" if len >= 20 => groups.push((u32le(s, 12), text(s, 16))),
                b"SFIN" if len >= 56 => {
                    if sfin_has_tde(s) {
                        return Err(unsupported(path, TDE));
                    }
                    files.push(MsBackupFile {
                        file_id: u32le(s, 20),
                        file_type: u32le(s, 28),
                        status: u32le(s, 8),
                        filegroup_id: u32le(s, 36),
                        size_bytes: u64le(s, 40),
                        logical_name: text(s, 48),
                        physical_name: text(s, 52),
                        differential_base: guid(s.get(170..186).unwrap_or(&[0; 16])),
                    });
                }
                _ => {}
            }
            pos += len;
        }
        (self.files, self.filegroups) = (files, groups);
        Ok(())
    }
}

impl MsBackup {
    pub(crate) fn recovery_scratch(&self) -> CasResult<ExpandedBackup> {
        let dir = self.staging_dir.as_deref().ok_or_else(|| CasError::Invalid("open the backup for restore before recovering its log".into()))?;
        ExpandedBackup::create(dir).map_err(|error| staging_error(dir, error))
    }

    /// Opens `path` when it is a backup written by Microsoft SQL Server; `None` for anything else
    /// (a casSQL backup, or not a backup at all).
    pub fn open(path: &Path) -> CasResult<Option<Self>> {
        Self::open_inner(path, Some(&std::env::temp_dir()))
    }

    /// Keep the temporary MTF image on the server's data volume, not in the service's TEMP.
    pub fn open_for_restore(path: &Path, data_dir: &Path) -> CasResult<Option<Self>> {
        Self::open_inner(path, Some(data_dir))
    }

    pub(crate) fn open_metadata(path: &Path) -> CasResult<Option<Self>> {
        Self::open_inner(path, None)
    }

    fn open_inner(path: &Path, parent: Option<&Path>) -> CasResult<Option<Self>> {
        let Ok(mut f) = File::open(path) else { return Ok(None) };
        let physical_len = f.metadata()?.len();
        let mut head = vec![0u8; physical_len.min(4096) as usize];
        f.read_exact(&mut head)?;
        if head.starts_with(b"MSSQLBAK") {
            check_container(path, &head)?;
            if let Some(parent) = parent {
                let mut expanded = ExpandedBackup::create(parent).map_err(|e| staging_error(parent, e))?;
                let (_, len) = scan_frames(path, &mut f, physical_len, Some((&mut BufWriter::with_capacity(1 << 20, &mut expanded.file), parent)))?;
                let mut backup = Self::read_mtf(path, BufReader::with_capacity(1 << 20, File::open(&expanded.path)?), len, Some(physical_len), false)?;
                backup.expanded = Some(expanded);
                backup.staging_dir = Some(parent.to_path_buf());
                return Ok(Some(backup));
            }
            let (frames, len) = scan_frames(path, &mut f, physical_len, None)?;
            let src = IndexedMtf { path, src: f, frames, len, pos: 0, active: None, encoded: Vec::new(), bytes: Vec::new() };
            return Self::read_mtf(path, BufReader::new(src), len, Some(physical_len), true).map(Some);
        }
        if head.len() < 96 || &head[..4] != b"TAPE" || u16le(&head, 86) != MS_VENDOR_ID {
            return Ok(None);
        }
        let mut backup = Self::read_mtf(path, BufReader::with_capacity(1 << 20, f), physical_len, None, false)?;
        backup.staging_dir = parent.map(Path::to_path_buf);
        Ok(Some(backup))
    }

    fn read_mtf<R: Read + Seek>(path: &Path, mut src: BufReader<R>, len: u64, physical_len: Option<u64>, metadata_only: bool) -> CasResult<Self> {
        let mut head = vec![0u8; len.min(4096) as usize];
        read_at(&mut src, 0, &mut head)?;
        if head.len() < 96 || &head[..4] != b"TAPE" || u16le(&head, 86) != MS_VENDOR_ID {
            return Err(corrupt(path, "invalid TAPE header in MSSQLBAK container"));
        }
        let compressed = physical_len.is_some();
        let bad = |e: CasError| corrupt(path, e);
        let tape = TapeDblk::decode(&head).map_err(bad)?;
        // A soft filemark block (`SFMB`) has no streams and is this long.
        let sfmb = match u16le(&head, 64) as u64 * 512 {
            0 => 4096,
            n => n,
        };
        let block = tape.block_size() as u64;
        let mut me = Self { path: path.to_path_buf(), compressed, expanded: None, staging_dir: None, tape, media_set_id: String::new(), family_count: 1, family_sequence: 1, sets: Vec::new() };
        // Preliminary metadata comes in `MSCI`, the final one in `MSLS`: the last copy read wins.
        let (mut pos, mut sset_pos) = (0u64, 0u64);
        // the last set ends with `ESET` and a filemark: a file cut at a block boundary has no other sign
        let (mut closed, mut ended) = (false, false);
        while pos + 52 <= len {
            let mut h = [0u8; 52];
            read_at(&mut src, pos, &mut h)?;
            let common = CommonDblkHeader::decode(&h).map_err(bad)?;
            closed = &h[..4] == b"SFMB" && (closed || ended);
            ended = &h[..4] == b"ESET";
            if &h[..4] == b"SFMB" {
                pos += sfmb;
                continue;
            }
            if &h[..4] == b"SSET" {
                sset_pos = pos;
            }
            if &h[..4] == b"PH6S" {
                // The files of a memory-optimized container, in a layout of their own (no MTF streams).
                // A block starts at `SSET + FLA * block size`: the next one is the first block boundary
                // whose header checksum holds and whose FLA points back at it.
                let mut next = pos;
                loop {
                    next += block;
                    if next + 52 > len {
                        return Err(corrupt(path, "the memory-optimized container data runs past the end of the file"));
                    }
                    src.seek_relative(block as i64 - h.len() as i64)?;
                    src.read_exact(&mut h)?;
                    if let Ok(c) = CommonDblkHeader::decode(&h) {
                        if &h[..4] == b"SFMB" || c.format_logical_address.checked_mul(block).and_then(|o| o.checked_add(sset_pos)) == Some(next) {
                            break;
                        }
                    }
                }
                pos = next;
                continue;
            }
            // Streams: 22-byte header + data, the next one on a 4-byte boundary; `SPAD` runs to the next block.
            let mut streams: Vec<(StreamHeader, u64)> = Vec::new();
            let mut sp = pos + common.offset_to_first_event as u64;
            let end = loop {
                let mut sh = [0u8; 22];
                read_at(&mut src, sp, &mut sh).map_err(|_| corrupt(path, "truncated stream header"))?;
                let s = StreamHeader::decode(&sh).map_err(bad)?;
                let end = (sp + 22).checked_add(s.stream_length).filter(|e| *e <= len);
                let end = end.ok_or_else(|| corrupt(path, format!("stream '{}' runs past the end of the file", s.id_str())))?;
                if s.is_pad() {
                    break end;
                }
                streams.push((s, sp + 22));
                sp = (end + 3) & !3;
            };
            let stream = |id: &[u8; 4], f: &mut BufReader<R>| -> CasResult<Option<Vec<u8>>> {
                let Some((s, at)) = streams.iter().find(|(s, _)| &s.stream_id == id) else { return Ok(None) };
                if compressed && s.stream_length > MAX_METADATA {
                    return Err(corrupt(path, format!("stream '{}' exceeds the metadata limit", s.id_str())));
                }
                let mut b = vec![0u8; s.stream_length.min(MAX_METADATA) as usize];
                read_at(f, *at, &mut b)?;
                Ok(Some(b))
            };
            match &h[..4] {
                b"TAPE" => {
                    // `RAID`: media set id, then how many files the media set is striped over.
                    if let Some(r) = stream(b"RAID", &mut src)?.filter(|r| r.len() >= 26) {
                        me.media_set_id = guid(&r[..16]);
                        (me.family_count, me.family_sequence) = (u16le(&r, 20), u16le(&r, 24));
                    }
                }
                b"SSET" => {
                    let mut block = vec![0u8; (end - pos).min(65_536) as usize];
                    read_at(&mut src, pos, &mut block)?;
                    let sset = SsetDblk::decode(&block).map_err(bad)?;
                    if compressed {
                        if sset.password_encryption_algorithm != 0 {
                            return Err(unsupported(path, "the backup set declares encryption"));
                        }
                        if sset.software_compression_algorithm != 0 {
                            return Err(unsupported(path, "the backup set declares an unknown inner compression algorithm"));
                        }
                    }
                    let os = sset.common.os_specific_data;
                    me.sets.push(MsBackupSet {
                        guid: block.get(os.offset as usize..os.offset as usize + 16).map(guid).unwrap_or_default(),
                        transformed: sset.password_encryption_algorithm != 0 || sset.software_compression_algorithm != 0,
                        name: sset.data_set_name,
                        description: sset.data_set_description,
                        user_name: sset.user_name,
                        kind: '?',
                        flags: 0,
                        db_name: String::new(),
                        server_name: String::new(),
                        db_version: 0,
                        compat_level: 0,
                        software_major: sset.software_major_version,
                        software_minor: sset.software_minor_version,
                        first_lsn: (0, 0, 0),
                        last_lsn: (0, 0, 0),
                        checkpoint_lsn: (0, 0, 0),
                        database_backup_lsn: (0, 0, 0),
                        db_created: sset.media_write_date,
                        start: sset.media_write_date,
                        backup_size: 0,
                        compressed_size: None,
                        files: Vec::new(),
                        filegroups: Vec::new(),
                        streams: Vec::new(),
                    });
                }
                b"ESET" => {
                    if let (Some(physical_len), Some((s, offset))) = (physical_len, streams.iter().find(|(s, _)| &s.stream_id == b"TSMP")) {
                        src.seek(SeekFrom::Start(*offset))?;
                        me.read_compressed_sizes(&mut (&mut src).take(s.stream_length), physical_len)?;
                    }
                }
                _ => {}
            }
            if let (Some(set), false) = (me.sets.last_mut(), &h[..4] == b"SSET") {
                if let Some(mqci) = stream(b"MQCI", &mut src)? {
                    set.read_metadata(&mqci, path)?;
                }
                for (s, _) in &streams {
                    if compressed {
                        if s.encryption_algorithm != 0 {
                            return Err(unsupported(path, "the backup stream declares encryption"));
                        }
                        if s.compression_algorithm != 0 {
                            return Err(unsupported(path, "the backup stream declares an unknown inner compression algorithm"));
                        }
                    }
                    set.transformed |= s.encryption_algorithm != 0 || s.compression_algorithm != 0;
                }
                if !metadata_only {
                    // the mark of the block, under its own id: `ms_media` pairs the blocks of the files of a set
                    set.streams.push((StreamHeader::new([h[0], h[1], h[2], h[3]], 0), pos));
                    set.streams.extend(streams);
                }
            }
            pos = end;
        }
        if pos != len || !closed {
            return Err(corrupt(path, "the file is truncated"));
        }
        if let Some(i) = me.sets.iter().position(|s| s.kind == '?') {
            return Err(corrupt(path, format!("backup set {} has no metadata", i + 1)));
        }
        if compressed && (me.sets.is_empty() || me.sets.iter().any(|s| s.compressed_size.is_none())) {
            return Err(corrupt(path, "MSSQLBAK backup is missing the final set map"));
        }
        Ok(me)
    }

    /// The `TSMP` Media Set Map contains the compressed size at offset 52 of each set entry.
    /// Matched against `RESTORE HEADERONLY`; the on-disk size includes media metadata and padding.
    fn read_compressed_sizes<R: Read>(&mut self, src: &mut Take<&mut R>, physical_len: u64) -> CasResult<()> {
        let bad = || corrupt(&self.path, "invalid or truncated MSSQLBAK set map (TSMP)");
        let read = |src: &mut Take<&mut R>, buf: &mut [u8]| src.read_exact(buf).map_err(|_| bad());
        let mut header = [0; 8];
        read(src, &mut header)?;
        if u32le(&header, 0) != self.tape.media_family_id {
            return Err(bad());
        }
        let mut discard = [0; 512];
        let skip_bytes = |src: &mut Take<&mut R>, mut n: u64, buf: &mut [u8; 512]| -> CasResult<()> {
            while n != 0 {
                let count = n.min(buf.len() as u64) as usize;
                read(src, &mut buf[..count])?;
                n -= count as u64;
            }
            Ok(())
        };
        for _ in 0..u16le(&header, 4) {
            let mut entry = [0; 62];
            read(src, &mut entry)?;
            let skip = u64::from(u16le(&entry, 0)).checked_sub(entry.len() as u64).ok_or_else(bad)?;
            let size = u64le(&entry, 52);
            let number = usize::from(u16le(&entry, 30));
            let set = number.checked_sub(1).and_then(|i| self.sets.get_mut(i)).ok_or_else(bad)?;
            if size == 0 || (self.family_count == 1 && size > physical_len) || set.compressed_size.is_some_and(|s| s != size) {
                return Err(bad());
            }
            set.compressed_size = Some(size);
            skip_bytes(src, skip, &mut discard)?;
            for _ in 0..u16le(&entry, 60) {
                let mut volume = [0; 6];
                read(src, &mut volume)?;
                let skip = u64::from(u16le(&volume, 0)).checked_sub(volume.len() as u64).ok_or_else(bad)?;
                if &volume[2..] != b"VOLB" {
                    return Err(bad());
                }
                skip_bytes(src, skip, &mut discard)?;
            }
        }
        Ok(())
    }

    pub(crate) fn is_compressed(&self) -> bool {
        self.compressed
    }

    fn mtf_path(&self) -> &Path {
        self.expanded.as_ref().map_or(&self.path, |image| &image.path)
    }

    /// Backup set `file_number` (`WITH FILE = n`, 1-based).
    pub fn set(&self, file_number: usize) -> CasResult<&MsBackupSet> {
        self.sets.get(file_number.max(1) - 1).ok_or_else(|| CasError::Sql {
            number: 3013,
            message: format!(
                "Cannot restore FILE = {}: the backup device '{}' only holds {} backup set(s).",
                file_number,
                self.path.display(),
                self.sets.len()
            ),
        })
    }

    /// Visits each stream with the given ID, in set order. Each reader is limited to the
    /// stream length. Offsets refer to the logical MTF image in either container.
    pub(crate) fn for_each_stream(
        &self,
        set: &MsBackupSet,
        id: &[u8; 4],
        mut visit: impl FnMut(u64, u64, &mut dyn Read) -> CasResult<()>,
    ) -> CasResult<()> {
        if self.compressed && self.expanded.is_none() {
            return Err(CasError::Invalid("MS_XPRESS streams require opening the backup for restore".into()));
        }
        let mut src = BufReader::with_capacity(1 << 20, File::open(self.mtf_path())?);
        for (stream, off) in set.streams.iter().filter(|(s, _)| &s.stream_id == id) {
            src.seek(SeekFrom::Start(*off))?;
            visit(*off, stream.stream_length, &mut (&mut src).take(stream.stream_length))?;
        }
        Ok(())
    }

    /// Calls `f` with the file offset and bytes of every page stored in the set. A page stream is
    /// 2 bytes `00 00` followed by 8192-byte slices, written by extent: a slice with file id 0 is
    /// either the zeroed place of an unallocated page or tail filler (page type 101), never a page.
    fn for_each_page(&self, set: &MsBackupSet, f: &mut dyn FnMut(u64, &[u8]) -> CasResult<()>) -> CasResult<()> {
        let validate_extents = self.is_compressed();
        let mut extent = vec![0u8; 8 * SQL_PAGE_SIZE];
        let mut pfs = HashMap::new();
        let mut pfs_src = validate_extents.then(|| File::open(self.mtf_path()).map(BufReader::new)).transpose()?;
        self.for_each_stream(set, b"MQDA", |off, len, src| {
            if len == 0 {
                return Ok(());
            }
            if len < 2 || !(len - 2).is_multiple_of(PAGE) {
                return Err(corrupt(&self.path, format!("unexpected page stream framing at offset {off}")));
            }
            let mut prefix = [0u8; 2];
            src.read_exact(&mut prefix)?;
            if prefix != [0, 0] {
                return Err(corrupt(&self.path, format!("unexpected page stream framing at offset {off}")));
            }
            let pages = (len - 2) / PAGE;
            let step = if validate_extents { 8 } else { 1 };
            for i in (0..pages).step_by(step) {
                let bytes = &mut extent[..(pages - i).min(step as u64) as usize * SQL_PAGE_SIZE];
                src.read_exact(bytes)?;
                let pages = bytes.as_chunks::<SQL_PAGE_SIZE>().0;
                let extent_at = off + 2 + i * PAGE;
                // Xpress backups can preserve stale bytes in unallocated extent slots. A slot
                // without a valid page header and checksum is padding only if PFS confirms it.
                let mut anchor = None;
                let mut conflicting = false;
                for (j, page) in pages.iter().enumerate() {
                    let (id, pid) = (u16le(page, 36), u32le(page, 32));
                    if !validate_extents || id == 0 || !has_page_header(page) || pid % 8 != j as u32 {
                        continue;
                    }
                    let identity = (id, pid - j as u32);
                    conflicting |= anchor.is_some_and(|previous| previous != identity);
                    anchor = Some(identity);
                    if page[1] == 11 && pid == 1.max(pid / PFS_INTERVAL * PFS_INTERVAL)
                        && u16le(page, 4) & PAGE_FLAG_CHECKSUM != 0
                    {
                        verify_page_checksum(&self.path, page)?;
                        pfs.insert((id, pid), extent_at + j as u64 * PAGE);
                    }
                }
                for (j, page) in pages.iter().enumerate() {
                    let at = extent_at + j as u64 * PAGE;
                    let id = u16le(page, 36);
                    let no_id = id == 0;
                    if let Some(pfs_src) = pfs_src.as_mut().filter(|_| !has_page_header(page)) {
                        if no_id && page[1] == 101 {
                            continue;
                        }
                        if no_id && page.iter().all(|&b| b == 0) {
                            if let Some((id, base)) = anchor.filter(|_| !conflicting) {
                                let pid = base + j as u32;
                                if pfs.contains_key(&(id, (pid / PFS_INTERVAL * PFS_INTERVAL).max(1))) {
                                    unallocated_slot(&self.path, at, j, Some((id, base)), &pfs, pfs_src)?;
                                }
                            }
                            continue;
                        }
                        let mut identity = anchor.filter(|_| !conflicting);
                        let pid = u32le(page, 32);
                        // A deallocated extent may contain only a zeroed header with an address
                        // and a valid checksum (observed during an index build). Still require PFS.
                        if identity.is_none() && !conflicting && !no_id && pid % 8 == j as u32
                            && u16le(page, 4) == PAGE_FLAG_CHECKSUM
                            && page[..4].iter().chain(&page[6..32]).chain(&page[38..60]).chain(&page[64..]).all(|&b| b == 0)
                            && compute_sql_page_checksum(page) == u32le(page, 60)
                        {
                            identity = Some((id, pid - j as u32));
                        }
                        let (expected_id, pid) = unallocated_slot(&self.path, at, j, identity, &pfs, pfs_src)?;
                        if id != expected_id || u32le(page, 32) != pid {
                            continue;
                        }
                        verify_page_checksum(&self.path, page)?;
                    } else if validate_extents && no_id && page[1] != 101 {
                        return Err(corrupt(&self.path, format!("page at offset {at} has file id zero")));
                    }
                    if no_id {
                        continue;
                    }
                    f(at, page)?;
                }
            }
            Ok(())
        })
    }

    /// Abre o backup para leitura. O segundo valor indica importação sem recuperação confirmada.
    pub fn reader(&self, file_number: usize, allow_fuzzy: bool) -> CasResult<(MdfReader, bool)> {
        self.reader_with_warning(file_number, allow_fuzzy).map(|(reader, warning)| (reader, warning.is_some()))
    }

    /// Retorna o motivo quando CONTINUE_AFTER_ERROR permite importar páginas sem aplicar o log.
    pub fn reader_with_warning(&self, file_number: usize, allow_fuzzy: bool) -> CasResult<(MdfReader, Option<String>)> {
        let set = self.set(file_number)?;
        let no = |why: &str| Err(unsupported(&self.path, why));
        if self.family_count > 1 {
            return no(&format!("it is file {} of a media set striped over {} files", self.family_sequence, self.family_count));
        }
        if set.transformed {
            return no("the backup set declares compression or encryption");
        }
        // A partial backup (`READ_WRITE_FILEGROUPS`) is read like a full one: the filegroups it
        // leaves out are reported by the catalog reader and their tables skipped.
        match set.kind {
            'D' | 'P' => {}
            'I' => return no("it is a differential backup; only full database backups are supported"),
            'L' => return no("it is a transaction log backup; only full database backups are supported"),
            'F' => return no("it is a file or filegroup backup; only full database backups are supported"),
            'G' | 'Q' => return no("it is a differential backup; only full database backups are supported"),
            k => return no(&format!("unknown backup type '{k}'")),
        }
        let pending = match crate::ms_log::check_without_replay(self, set) {
            Ok(()) => None,
            Err(error @ CasError::Sql { .. }) => Some(error),
            Err(error) => return Err(error),
        };
        let data = || set.files.iter().filter(|x| x.file_type == FILE_DATA && x.status & FILE_REMOVED == 0);
        let limits: HashMap<u16, u64> =
            data().filter(|x| x.status & FILE_PRESENT != 0).map(|x| (x.file_id as u16, x.size_bytes / PAGE)).collect();
        let missing: Vec<(u32, String)> = set
            .filegroups
            .iter()
            .filter(|g| data().any(|x| x.filegroup_id == g.0 && x.status & FILE_PRESENT == 0))
            .cloned()
            .collect();
        // ponytail: 8 bytes of map per page of the database (about 1 GB per TB); index by extent if that weighs.
        let mut maps: BTreeMap<u16, Vec<u64>> = BTreeMap::new();
        self.for_each_page(set, &mut |off, page| {
            // The position of a page is in its own header: unallocated extents are simply left out.
            let (file_id, pid) = (u16le(page, 36), u32le(page, 32) as u64);
            if limits.get(&file_id).is_none_or(|limit| pid >= *limit) {
                return Err(corrupt(&self.path, format!("page {file_id}:{pid} is outside the files listed in the backup")));
            }
            // every page, also the ones the import does not read: a damaged one may be of an object it would then miss
            if u16le(page, 4) & PAGE_FLAG_CHECKSUM != 0 {
                verify_page_checksum(&self.path, page.try_into().expect("one page"))?;
            }
            let map = maps.entry(file_id).or_default();
            if map.len() as u64 <= pid {
                map.resize(pid as usize + 1, NO_PAGE);
            }
            // The first extents are stored twice by SQL Server 2019+; the later copy wins.
            map[pid as usize] = off;
            Ok(())
        })?;
        let (mut warning, mut recovered) = (None, None);
        if let Some(error) = pending {
            let mut src = File::open(self.mtf_path())?;
            let replayed = if set.kind != 'D' { Err(error) } else {
                crate::ms_log::recover(self, set, |id, page, dst| {
                    let Some(&off) = maps.get(&id).and_then(|m| m.get(page as usize)).filter(|&&off| off != NO_PAGE) else { return Ok(false) };
                    read_at(&mut src, off, dst)?;
                    Ok(true)
                })
            };
            match replayed {
                Ok(pages) => recovered = Some(pages),
                Err(CasError::Sql { message, .. }) if allow_fuzzy => warning = Some(message),
                Err(CasError::Sql { number, message }) => return Err(CasError::Sql { number, message: format!("{message} {}", crate::ms_log::REMEDY) }),
                Err(error) => return Err(error),
            }
        }
        // after the replay: the log may allocate and format pages the copy does not hold
        let (warning, unheld) = match (self.check_allocated(&limits, &maps, recovered.as_mut()), warning) {
            (Ok(unheld), warning) => (warning, unheld),
            (Err(error), Some(warning)) => (Some(format!("{warning} {error}")), Vec::new()),
            (Err(error), None) if allow_fuzzy => (Some(error.to_string()), Vec::new()),
            (Err(error), None) => return Err(error),
        };
        let recovered = recovered.map(|pages| Arc::new(Mutex::new(pages)));
        let files = maps
            .into_iter()
            .map(|(id, map)| {
                let mut file = PageFile::mapped(id, self.mtf_path(), map)?;
                if let Some(pages) = &recovered { file.use_recovered(pages.clone()); }
                Ok(file)
            })
            .collect::<CasResult<Vec<_>>>()?;
        let mut reader = MdfReader::from_files(files, &missing)?;
        match reader.owned_page(&unheld)?.map(|(file, pid)| self.not_held(file, pid)) {
            Some(error) if allow_fuzzy => Ok((reader, Some(error.to_string()))),
            Some(error) => Err(error),
            None => Ok((reader, warning)),
        }
    }

    /// `RESTORE HEADERONLY`.
    pub fn headers(&self) -> Vec<BackupHeaderInfo> {
        let rows = self.sets.iter().enumerate().map(|(i, s)| {
            let (code, type_name) = match s.kind {
                'I' => (5, "Database Differential"),
                'L' => (2, "Transaction Log"),
                'F' => (4, "File or Filegroup"),
                'G' => (6, "File Differential"),
                'P' => (7, "Partial"),
                'Q' => (8, "Partial Differential"),
                _ => (1, "Database"),
            };
            BackupHeaderInfo {
                backup_name: s.name.clone(),
                backup_description: s.description.clone(),
                backup_type: code,
                backup_type_name: type_name.to_string(),
                database_name: s.db_name.clone(),
                server_name: s.server_name.clone(),
                user_name: s.user_name.clone(),
                position: i + 1,
                backup_start_date: s.start.to_iso_string(),
                backup_finish_date: s.start.to_iso_string(),
                backup_size_bytes: s.backup_size,
                compressed_backup_size_bytes: s.compressed_size.unwrap_or(s.backup_size),
                is_compressed: self.is_compressed(),
                is_encrypted: false,
                is_copy_only: s.flags & 1024 != 0,
                has_checksum: s.flags & 16 != 0,
                compatibility_level: s.compat_level,
                software_version_major: s.software_major,
                software_version_minor: s.software_minor,
                first_lsn: lsn_decimal(s.first_lsn),
                last_lsn: lsn_decimal(s.last_lsn),
                checkpoint_lsn: lsn_decimal(s.checkpoint_lsn),
                database_backup_lsn: lsn_decimal(s.database_backup_lsn),
                backup_set_guid: s.guid.clone(),
                media_family_id: self.tape.media_family_id,
                source_format: BackupSourceFormat::MicrosoftSqlServerMtf,
                collation: String::new(),
                backup_kind: s.kind.to_string(),
                database_creation_ms: s.db_created.to_utc().map_or(0, |d| d.timestamp_millis()),
                // ponytail: the recovery model is not among the fields identified in the backup; reported as FULL.
                recovery_model: 1,
                expiration_date: None,
                stripe_count: self.family_count as u32,
                database_version: s.db_version,
            }
        });
        rows.collect()
    }

    /// `RESTORE FILELISTONLY`.
    pub fn file_list(&self, file_number: usize) -> CasResult<Vec<BackupFileEntry>> {
        let set = self.set(file_number)?;
        let group = |id: u32| set.filegroups.iter().find(|g| g.0 == id).map(|g| g.1.clone());
        let rows = set.files.iter().filter(|f| f.status & FILE_REMOVED == 0).map(|f| BackupFileEntry {
            logical_name: f.logical_name.clone(),
            physical_name: f.physical_name.clone(),
            // ponytail: FILESTREAM ('S' too on the server) has no sample; its type code is unknown, so it shows as 'D'.
            file_type: match f.file_type {
                FILE_LOG => "L",
                FILE_MEMORY_OPTIMIZED => "S",
                _ => "D",
            }
            .to_string(),
            file_group_name: group(f.filegroup_id),
            file_group_id: f.filegroup_id,
            size_bytes: f.size_bytes,
            max_size_bytes: if f.file_type == FILE_MEMORY_OPTIMIZED { 0 } else { -1 },
            file_id: f.file_id,
            create_lsn: 0,
            drop_lsn: 0,
            is_read_only: f.status & FILE_READ_ONLY != 0,
            is_present: f.status & FILE_PRESENT != 0,
        });
        Ok(rows.collect())
    }

    /// `RESTORE LABELONLY`.
    pub fn label(&self) -> BackupLabelInfo {
        BackupLabelInfo {
            media_name: self.tape.media_name.clone(),
            media_set_id: self.media_set_id.clone(),
            media_family_id: self.tape.media_family_id,
            family_count: self.family_count,
            family_sequence_number: self.family_sequence,
            media_sequence_number: self.tape.media_sequence_number,
            media_label_present: !self.tape.media_name.is_empty(),
            media_description: self.tape.media_description.clone(),
            software_name: self.tape.software_name.clone(),
            software_vendor_id: self.tape.software_vendor_id,
            mtf_major_version: self.tape.mtf_major_version,
            block_size: self.tape.block_size(),
            media_date: self.tape.media_date.to_iso_string(),
            backup_set_count: self.sets.len(),
            is_compressed: self.is_compressed(),
        }
    }

    /// `RESTORE VERIFYONLY`: the container was walked by `open` (every block and stream header
    /// checksum); this checks the checksum of every stored page that carries one.
    /// ponytail: the backup-level `CSUM` streams of `WITH CHECKSUM` are not checked (algorithm not identified).
    pub fn verify(&self, file_number: usize, require_checksum: bool) -> CasResult<VerifyResult> {
        let set = self.set(file_number)?;
        if require_checksum && set.flags & 16 == 0 {
            return Err(CasError::Sql {
                number: 3187,
                message: "RESTORE WITH CHECKSUM cannot be specified because the backup set does not contain checksum information.".into(),
            });
        }
        let (mut pages, mut checked) = (0u64, 0u64);
        self.for_each_page(set, &mut |_, page| {
            pages += 1;
            if u16le(page, 4) & PAGE_FLAG_CHECKSUM != 0 || (self.is_compressed() && !has_page_header(page)) {
                verify_page_checksum(&self.path, page.try_into().expect("one page"))?;
                checked += 1;
            }
            Ok(())
        })?;
        Ok(VerifyResult {
            valid: true,
            backup_set_count: self.sets.len(),
            checked_file_number: file_number.max(1),
            source_format: BackupSourceFormat::MicrosoftSqlServerMtf,
            checksum_verified: checked > 0,
            is_compressed: self.is_compressed(),
            is_encrypted: false,
            message: format!("Microsoft SQL Server backup set {} is readable: {pages} page(s), {checked} page checksum(s) valid.", file_number.max(1)),
            warnings: Vec::new(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mtf::DblkType;

    #[test]
    fn filemark_64_kib_uses_wrapped_offset() {
        let path = Path::new("backup.bak");
        let mut tape = [0; 96];
        tape[..4].copy_from_slice(b"TAPE");
        tape[64..66].copy_from_slice(&128u16.to_le_bytes());
        let sector = sector_size(path, &tape).unwrap();
        assert_eq!(sector, 65_536);
        let mut mark = [0; 52];
        CommonDblkHeader::new(DblkType::Sfmb, 0, 0).encode(&mut mark);
        check_filemark(path, &mark, sector).unwrap();
        assert!(check_filemark(path, &mark, 4096).is_err());
    }

    #[test]
    fn identifies_only_verified_container_formats() {
        let path = Path::new("backup.bak");
        let mut head = *b"MSSQLBAK\x02\0\0\0\x03\0\0\0";
        check_container(path, &head).unwrap();
        for (format, message) in [(5, "WITH ENCRYPTION"), (7, "WITH ENCRYPTION"), (0x1b, "TDE"), (0x2b, "TDE"), (0x83, "ZSTD"), (0xff, "unknown")] {
            head[12] = format;
            assert!(check_container(path, &head).unwrap_err().to_string().contains(message));
        }
    }

    #[test]
    fn the_tde_certificate_is_recognized_in_every_version() {
        // kind and start of the thumbprint in real backups of 2016, 2019, 2022 and 2025
        for (kind, thumbprint) in [
            ([1, 0, 0, 0], [0x23, 0xd1, 0xc1, 0x41]),
            ([1, 0xa4, 0x31, 0x20], [0xb6, 0xb7, 0x7d, 0x0f]),
            ([1, 0, 0x75, 0], [0xa3, 0x80, 0x4e, 0x0b]),
            ([3, 0, 0, 0], [0x7f, 0x91, 0x9a, 0x84]),
        ] {
            let mut file = [0u8; 0x1dc];
            assert!(!sfin_has_tde(&file));
            file[0x1c0..0x1c4].copy_from_slice(&kind);
            file[0x1c4] = 20;
            assert!(!sfin_has_tde(&file));
            file[0x1c8..0x1cc].copy_from_slice(&thumbprint);
            assert!(sfin_has_tde(&file));
            assert!(!sfin_has_tde(&file[..0x1db]));
        }
    }

    #[test]
    fn verify_rejects_corrupted_allocated_page_even_before_pfs() {
        let root = std::env::temp_dir();
        let make_page = |pid: u32, kind| {
            let mut page = [0; SQL_PAGE_SIZE];
            page[0] = 1;
            page[1] = kind;
            page[4..6].copy_from_slice(&PAGE_FLAG_CHECKSUM.to_le_bytes());
            page[32..36].copy_from_slice(&pid.to_le_bytes());
            page[36..38].copy_from_slice(&1u16.to_le_bytes());
            page
        };
        let checksum = |page: &mut [u8; SQL_PAGE_SIZE]| {
            let sum = compute_sql_page_checksum(page);
            page[60..64].copy_from_slice(&sum.to_le_bytes());
        };
        for pfs_first in [true, false] {
            for corrupted in [false, true] {
                let mut pfs = make_page(1, 11);
                pfs[PFS_BODY as usize + 9] = PFS_ALLOCATED;
                pfs[PFS_BODY as usize + 10] = PFS_ALLOCATED;
                checksum(&mut pfs);
                let mut anchor = make_page(9, 1);
                checksum(&mut anchor);
                let mut page = make_page(10, 1);
                checksum(&mut page);
                if corrupted { page[0] = 0; }
                let mut extent = vec![0; 8 * SQL_PAGE_SIZE];
                extent[SQL_PAGE_SIZE..2 * SQL_PAGE_SIZE].copy_from_slice(&anchor);
                extent[2 * SQL_PAGE_SIZE..3 * SQL_PAGE_SIZE].copy_from_slice(&page);
                let mut pfs_extent = vec![0; 8 * SQL_PAGE_SIZE];
                pfs_extent[SQL_PAGE_SIZE..2 * SQL_PAGE_SIZE].copy_from_slice(&pfs);

                let mut image = ExpandedBackup::create(&root).unwrap();
                image.file.write_all(&[0, 0]).unwrap();
                let extents = if pfs_first { [&pfs_extent, &extent] } else { [&extent, &pfs_extent] };
                for extent in extents { image.file.write_all(extent).unwrap(); }
                let tape = TapeDblk::decode(&{
                    let mut tape = [0; 96];
                    CommonDblkHeader::new(DblkType::Tape, 0, 0).encode(&mut tape);
                    tape
                }).unwrap();
                let backup = MsBackup {
                    path: PathBuf::from("backup.bak"), compressed: true, expanded: Some(image), staging_dir: Some(root.clone()), tape,
                    media_set_id: String::new(), family_count: 1, family_sequence: 1,
                    sets: vec![MsBackupSet {
                        name: String::new(), description: String::new(), user_name: String::new(), guid: String::new(),
                        kind: 'D', flags: 16, db_name: String::new(), server_name: String::new(), db_version: 0,
                        compat_level: 0, software_major: 0, software_minor: 0, first_lsn: (0, 0, 0),
                        last_lsn: (0, 0, 0), checkpoint_lsn: (0, 0, 0), database_backup_lsn: (0, 0, 0),
                        db_created: MtfDateTime::decode(&[0; 5]), start: MtfDateTime::decode(&[0; 5]),
                        backup_size: 0, compressed_size: None, files: Vec::new(), filegroups: Vec::new(), transformed: false,
                        streams: vec![(StreamHeader::new(*b"MQDA", 2 + 16 * PAGE), 0)],
                    }],
                };
                let result = backup.verify(1, true);
                if corrupted {
                    let expected = if pfs_first { "invalid allocated page header" } else { "cannot confirm an unallocated slot in PFS" };
                    assert!(result.unwrap_err().to_string().contains(expected));
                } else {
                    assert!(result.unwrap().message.contains("3 page checksum(s) valid"));
                }
            }
        }
    }

    #[test]
    fn staging_is_private_and_disk_full_drops_the_image() {
        let root = std::env::temp_dir().join(format!("cassql-msxpress-test-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        let (path, error) = {
            let image = ExpandedBackup::create(&root).unwrap();
            assert!(image.path.starts_with(&root));
            assert!(!cassql_core::private_fs::open_to_users(&image.path, false));
            #[cfg(unix)]
            assert_eq!(std::os::unix::fs::PermissionsExt::mode(&image.file.metadata().unwrap().permissions()) & 0o777, 0o600);
            assert!(File::open(&image.path).is_ok());
            (image.path.clone(), staging_error(&root, io::ErrorKind::StorageFull.into()))
        };
        assert!(error.to_string().contains("disk full"));
        assert!(!path.exists());
        fs::remove_dir_all(root).unwrap();
    }
}
