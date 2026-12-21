//! Reader for backups written by Microsoft SQL Server (`BACKUP DATABASE ... TO DISK`).
//!
//! Every layout fact here was read from real files and checked against the server that wrote them
//! (SQL Server 2019 and 2025, plus Microsoft sample backups of 2012..2022): 46 backup sets in all.
//! Supported: full database backups in one file, not compressed, not encrypted. The data pages
//! are handed to [`MdfReader`]; the transaction log inside the backup is not replayed.

use crate::engine::{BackupFileEntry, BackupHeaderInfo, BackupLabelInfo, BackupSourceFormat, VerifyResult};
use crate::mdf_reader::{u16le, u32le, u64le, utf16, MdfReader, PageFile, NO_PAGE};
use crate::mtf::{CommonDblkHeader, MtfDateTime, SsetDblk, StreamHeader, TapeDblk};
use crate::sql_page::{compute_sql_page_checksum, PAGE_FLAG_CHECKSUM, SQL_PAGE_SIZE};
use cassql_core::{CasError, CasResult};
use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

/// `software_vendor_id` of the `TAPE` block in every backup written by SQL Server 2012..2025.
const MS_VENDOR_ID: u16 = 0x1200;
const PAGE: u64 = SQL_PAGE_SIZE as u64;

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
    pub files: Vec<MsBackupFile>,
    pub filegroups: Vec<(u32, String)>,
    /// `(offset, length)` of each non-empty page stream (`MQDA`), in file order.
    data: Vec<(u64, u64)>,
    /// A compression or encryption algorithm is declared somewhere in the set.
    transformed: bool,
}

pub struct MsBackup {
    path: PathBuf,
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

fn read_at(f: &mut File, pos: u64, buf: &mut [u8]) -> std::io::Result<()> {
    f.seek(SeekFrom::Start(pos))?;
    f.read_exact(buf)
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

impl MsBackupSet {
    /// Fills the set from an `MQCI` stream: a chain of sections (`tag`, `u32` length, body):
    /// `SCIN` = the set, `SFGI` = a filegroup, `SFIN` = a database file.
    fn read_metadata(&mut self, mqci: &[u8]) {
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
                b"SFIN" if len >= 56 => files.push(MsBackupFile {
                    file_id: u32le(s, 20),
                    file_type: u32le(s, 28),
                    status: u32le(s, 8),
                    filegroup_id: u32le(s, 36),
                    size_bytes: u64le(s, 40),
                    logical_name: text(s, 48),
                    physical_name: text(s, 52),
                }),
                _ => {}
            }
            pos += len;
        }
        (self.files, self.filegroups) = (files, groups);
    }
}

impl MsBackup {
    /// Opens `path` when it is a backup written by Microsoft SQL Server; `None` for anything else
    /// (a casSQL backup, or not a backup at all).
    pub fn open(path: &Path) -> CasResult<Option<Self>> {
        let Ok(mut f) = File::open(path) else { return Ok(None) };
        let len = f.metadata()?.len();
        let mut head = vec![0u8; len.min(4096) as usize];
        f.read_exact(&mut head)?;
        if head.starts_with(b"MSSQLBAK") {
            return Err(unsupported(
                path,
                "it was written with backup compression (container 'MSSQLBAK'). Take it again WITH NO_COMPRESSION and without ENCRYPTION",
            ));
        }
        if head.len() < 96 || &head[..4] != b"TAPE" || u16le(&head, 86) != MS_VENDOR_ID {
            return Ok(None);
        }
        let bad = |e: CasError| corrupt(path, e);
        let tape = TapeDblk::decode(&head).map_err(bad)?;
        // A soft filemark block (`SFMB`) has no streams and is this long.
        let sfmb = match u16le(&head, 64) as u64 * 512 {
            0 => 4096,
            n => n,
        };
        let block = tape.block_size() as u64;
        let mut me = Self { path: path.to_path_buf(), tape, media_set_id: String::new(), family_count: 1, family_sequence: 1, sets: Vec::new() };
        // Preliminary metadata comes in `MSCI`, the final one in `MSLS`: the last copy read wins.
        let (mut pos, mut sset_pos) = (0u64, 0u64);
        while pos + 52 <= len {
            let mut h = [0u8; 52];
            read_at(&mut f, pos, &mut h)?;
            let common = CommonDblkHeader::decode(&h).map_err(bad)?;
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
                // ponytail: one 52-byte read per block of container data; keep the container's own
                // length if that gets slow on very large containers.
                let mut next = pos + block;
                loop {
                    if next + 52 > len {
                        return Err(corrupt(path, "the memory-optimized container data runs past the end of the file"));
                    }
                    read_at(&mut f, next, &mut h)?;
                    match CommonDblkHeader::decode(&h) {
                        Ok(c) if &h[..4] == b"SFMB" || c.format_logical_address.checked_mul(block).and_then(|o| o.checked_add(sset_pos)) == Some(next) => break,
                        _ => next += block,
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
                read_at(&mut f, sp, &mut sh).map_err(|_| corrupt(path, "truncated stream header"))?;
                let s = StreamHeader::decode(&sh).map_err(bad)?;
                let end = (sp + 22).checked_add(s.stream_length).filter(|e| *e <= len);
                let end = end.ok_or_else(|| corrupt(path, format!("stream '{}' runs past the end of the file", s.id_str())))?;
                if s.is_pad() {
                    break end;
                }
                streams.push((s, sp + 22));
                sp = (end + 3) & !3;
            };
            let stream = |id: &[u8; 4], f: &mut File| -> CasResult<Option<Vec<u8>>> {
                let Some((s, at)) = streams.iter().find(|(s, _)| &s.stream_id == id) else { return Ok(None) };
                let mut b = vec![0u8; s.stream_length.min(16 << 20) as usize];
                read_at(f, *at, &mut b)?;
                Ok(Some(b))
            };
            match &h[..4] {
                b"TAPE" => {
                    // `RAID`: media set id, then how many files the media set is striped over.
                    if let Some(r) = stream(b"RAID", &mut f)?.filter(|r| r.len() >= 26) {
                        me.media_set_id = guid(&r[..16]);
                        (me.family_count, me.family_sequence) = (u16le(&r, 20), u16le(&r, 24));
                    }
                }
                b"SSET" => {
                    let mut block = vec![0u8; (end - pos).min(65_536) as usize];
                    read_at(&mut f, pos, &mut block)?;
                    let sset = SsetDblk::decode(&block).map_err(bad)?;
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
                        files: Vec::new(),
                        filegroups: Vec::new(),
                        data: Vec::new(),
                    });
                }
                _ => {}
            }
            if let (Some(set), false) = (me.sets.last_mut(), &h[..4] == b"SSET") {
                if let Some(mqci) = stream(b"MQCI", &mut f)? {
                    set.read_metadata(&mqci);
                }
                for (s, at) in &streams {
                    set.transformed |= s.encryption_algorithm != 0 || s.compression_algorithm != 0;
                    if &s.stream_id == b"MQDA" && s.stream_length > 0 {
                        set.data.push((*at, s.stream_length));
                    }
                }
            }
            pos = end;
        }
        if pos != len {
            return Err(corrupt(path, "the file is truncated"));
        }
        if let Some(i) = me.sets.iter().position(|s| s.kind == '?') {
            return Err(corrupt(path, format!("backup set {} has no metadata", i + 1)));
        }
        Ok(Some(me))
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

    /// Calls `f` with the file offset and bytes of every page stored in the set. A page stream is
    /// 2 bytes `00 00` followed by 8192-byte slices, written by extent: a slice with file id 0 is
    /// either the zeroed place of an unallocated page or tail filler (page type 101), never a page.
    fn for_each_page(&self, set: &MsBackupSet, f: &mut dyn FnMut(u64, &[u8]) -> CasResult<()>) -> CasResult<()> {
        let mut src = BufReader::with_capacity(1 << 20, File::open(&self.path)?);
        let mut page = vec![0u8; SQL_PAGE_SIZE];
        for &(off, len) in &set.data {
            let mut prefix = [0xFFu8; 2];
            src.seek(SeekFrom::Start(off))?;
            src.read_exact(&mut prefix)?;
            if prefix != [0, 0] || (len - 2) % PAGE != 0 {
                return Err(corrupt(&self.path, format!("unexpected page stream framing at offset {off}")));
            }
            for i in 0..(len - 2) / PAGE {
                src.read_exact(&mut page)?;
                if u16le(&page, 36) != 0 {
                    f(off + 2 + i * PAGE, &page)?;
                }
            }
        }
        Ok(())
    }

    /// Opens the database inside backup set `file_number` for reading. The second value is `true`
    /// when the backup was taken while the database was being changed: its pages are then only
    /// consistent after replaying the log, which is not done, so it is refused unless `allow_fuzzy`.
    pub fn reader(&self, file_number: usize, allow_fuzzy: bool) -> CasResult<(MdfReader, bool)> {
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
        let mut max_lsn: Lsn = (0, 0, 0);
        self.for_each_page(set, &mut |off, page| {
            // The position of a page is in its own header: unallocated extents are simply left out.
            let (file_id, pid) = (u16le(page, 36), u32le(page, 32) as u64);
            if limits.get(&file_id).is_none_or(|limit| pid >= *limit) {
                return Err(corrupt(&self.path, format!("page {file_id}:{pid} is outside the files listed in the backup")));
            }
            let map = maps.entry(file_id).or_default();
            if map.len() as u64 <= pid {
                map.resize(pid as usize + 1, NO_PAGE);
            }
            // The first extents are stored twice by SQL Server 2019+; the later copy wins.
            map[pid as usize] = off;
            if page[0] == 1 {
                max_lsn = max_lsn.max(lsn(page, 40));
            }
            Ok(())
        })?;
        // ponytail: "nothing to recover" is inferred from the 46 sets studied (first LSN = checkpoint
        // LSN and no page newer than the checkpoint); replay the log (`MQTL`) to lift the restriction.
        let fuzzy = set.first_lsn != set.checkpoint_lsn || max_lsn > set.checkpoint_lsn;
        if fuzzy && !allow_fuzzy {
            return no("it was taken while the database was being changed, so its pages are only consistent after replaying the transaction log, which is not supported. Back up an idle database, or restore WITH CONTINUE_AFTER_ERROR to import the pages as they are (rows of unfinished transactions may be present)");
        }
        let files = maps
            .into_iter()
            .map(|(id, map)| PageFile::mapped(id, &self.path, map))
            .collect::<CasResult<Vec<_>>>()?;
        Ok((MdfReader::from_files(files, &missing)?, fuzzy))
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
                compressed_backup_size_bytes: s.backup_size,
                is_compressed: false,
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
            if u16le(page, 4) & PAGE_FLAG_CHECKSUM != 0 {
                let bytes: &[u8; SQL_PAGE_SIZE] = page.try_into().expect("one page");
                if compute_sql_page_checksum(bytes) != u32le(page, 60) {
                    return Err(corrupt(&self.path, format!("page {}:{} failed its checksum", u16le(page, 36), u32le(page, 32))));
                }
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
            is_compressed: false,
            is_encrypted: false,
            message: format!("Microsoft SQL Server backup set {} is readable: {pages} page(s), {checked} page checksum(s) valid.", file_number.max(1)),
            warnings: Vec::new(),
        })
    }
}
