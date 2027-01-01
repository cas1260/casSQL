//! Native reader for real Microsoft SQL Server data files: `CREATE DATABASE ... FOR ATTACH` and
//! `RESTORE DATABASE` from a Microsoft `.bak` (see `msbak`).
//!
//! Reads the on-disk system catalog (`sysschobjs`, `sysclsobjs`, `syscolpars`, `sysrowsets`,
//! `sysallocunits`, `sysrscols`) by following the clustered page chains, then streams user rows in
//! one pass over every data file, routing each page to its table by the page header's
//! `(obj_id, index_id)` pair, which holds the owning allocation unit id. The log is not read.

use crate::codepage;
use crate::mdf_state;
use crate::mdf_types;
use crate::ms_rowcomp::{self, Cell, CompressionStats, Stored, ValueType};
use crate::ms_schema::{self, MsSchema, ObjValues, UserType};
use crate::sql_page::{BootPageInfo, PageLsn, SqlDataRecord, SqlPage, SqlRecordType, SQL_PAGE_HEADER_SIZE, SQL_PAGE_SIZE};
use cassql_core::{CasError, CasResult};
use cassql_types::SqlValue;
use crate::ms_log::RecoveredPages;
use std::sync::{Arc, Mutex, PoisonError};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::Path;

const OBJ_SYSRSCOLS: u32 = 3;
const OBJ_SYSROWSETS: u32 = 5;
const OBJ_SYSALLOCUNITS: u32 = 7;
/// Extent bitmap of an IAM page.
const IAM_BYTES: usize = 7988;
const OBJ_SYSFILES1: u32 = 8;
const OBJ_SYSSEOBJVALUES: u32 = 9;
const OBJ_SYSSCHOBJS: u32 = 34;
const OBJ_SYSCOLPARS: u32 = 41;
const OBJ_SYSNSOBJS: u32 = 44;
const OBJ_SYSCLSOBJS: u32 = 64;
/// Pages scanned from the start of the primary file when looking for the catalog chain heads. The
/// system catalog is allocated when the database is created, so it lives in the first extents.
const CATALOG_WINDOW_PAGES: u64 = 65_536;
/// A PFS page tracks this many pages; the first one is page 1 and covers pages 0..8087.
const PFS_INTERVAL: u64 = 8088;
/// Offset of the per-page byte array inside a PFS page.
const PFS_BODY: usize = 100;
/// `PFS` byte bit set while the page belongs to an allocation unit.
const PFS_ALLOCATED: u8 = 0x40;
/// Entry of a page map for a page the source does not hold (never allocated, so not in the backup).
pub const NO_PAGE: u64 = u64::MAX;
const LOB_MAX_DEPTH: u32 = 16;

/// `IDENTITY(seed, increment)` and the last value handed out (`generated` = false: none yet).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MdfIdentity {
    pub seed: i64,
    pub increment: i64,
    pub last: i64,
    pub generated: bool,
}

/// One physical column of a user table, with the record layout needed to decode it.
#[derive(Debug, Clone)]
pub struct MdfColumn {
    pub name: String,
    /// `column_id` of `sys.columns`: the logical order the table was declared in.
    pub column_id: u32,
    pub type_name: String,
    pub nullable: bool,
    pub identity: Option<MdfIdentity>,
    pub xtype: u8,
    pub max_length: i16,
    pub precision: u8,
    pub scale: u8,
    /// Code page of a `char`/`varchar`/`text` column (from its collation); 0 for every other type.
    pub code_page: u16,
    /// Collation of a text column; `None` for every other type and for an id that is not known.
    pub collation: Option<String>,
    /// Absolute offset in the record for a fixed column, or `-ordinal` for a variable column.
    pub offset: i16,
    /// 1-based position in the record's null bitmap.
    pub null_bit: u16,
    /// Bit position inside the byte at `offset`, for `bit` columns packed together.
    pub bit_pos: u8,
    /// Expression of a computed column. Without PERSISTED it has no stored value (`offset` 0) and reads as NULL.
    pub computed: Option<String>,
    /// Id of the column in the sparse vector of the record (`offset` 0): its `hbcolid`, which differs
    /// from `column_id` when the clustered key is not the leading column. `None` = not sparse.
    pub sparse: Option<u32>,
    /// Value of the rows written before the column was added with a DEFAULT: SQL Server Enterprise and
    /// Developer keep it only in the catalog.
    pub added_default: Option<SqlValue>,
    /// Schema and name of the alias type the column was declared with.
    pub alias: Option<(String, String)>,
}

#[derive(Debug, Clone)]
pub struct MdfTableInfo {
    pub object_id: u32,
    pub schema: String,
    pub name: String,
    pub columns: Vec<MdfColumn>,
    /// Row count kept by the catalog (`sys.partitions.rows`): what a complete scan must return.
    pub rows: i64,
}

#[derive(Debug, Clone, Default)]
pub struct ScanReport {
    pub rows: u64,
    /// Values that could not be decoded (broken LOB chain, unsupported code page, bad layout) and
    /// were imported as NULL.
    pub unsupported_values: u64,
    /// `xml` values kept in SQL Server's binary XML format, imported as those raw bytes.
    pub raw_xml_values: u64,
    /// Values imported as NULL: (index into `tables`, index into `columns`, reason) -> how many.
    pub lost: BTreeMap<(usize, usize, &'static str), u64>,
    pub notes: Vec<String>,
}

/// One row of `sysfiles1`: a file of the database as recorded at detach time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MdfFileEntry {
    /// `0x40` set = log file.
    pub status: i32,
    pub file_id: i16,
    pub name: String,
    pub filename: String,
}

/// Header facts of a primary data file (`DBCC CHECKPRIMARYFILE`), read without the catalog scan.
#[derive(Debug, Clone)]
pub struct MdfProbe {
    pub db_name: String,
    pub db_version: u16,
    pub collation_id: u32,
    pub files: Vec<MdfFileEntry>,
}

/// One data file of the database: a plain `.mdf`/`.ndf`, or the pages of that file inside a backup.
pub struct PageFile {
    file_id: u16,
    src: BufReader<File>,
    /// Second handle for random reads (LOB fragments): using `src` would throw its buffer away.
    random: File,
    /// Position of `src`: pages are mostly read in file order, so the buffer is rarely thrown away.
    pos: u64,
    /// Byte offset of each page in `src` (`NO_PAGE` = not stored). `None`: page `n` is at `n * 8192`.
    map: Option<Vec<u64>>,
    pages: u64,
    /// One `PFS` byte per page: a page whose `PFS_ALLOCATED` bit is clear was deallocated and still
    /// holds the records of its former owner, so it must not be read.
    pfs: Vec<u8>,
    /// Pages rebuilt from the log of the backup: they replace the copied ones.
    recovered: Option<Arc<Mutex<RecoveredPages>>>,
}

impl PageFile {
    /// Page count grows up to the last recovered page: the log may format pages after the copy.
    pub(crate) fn use_recovered(&mut self, recovered: Arc<Mutex<RecoveredPages>>) {
        let last = recovered.lock().unwrap_or_else(PoisonError::into_inner).last_page(self.file_id);
        self.pages = self.pages.max(last.map_or(0, |page| u64::from(page) + 1));
        self.recovered = Some(recovered);
    }

    fn read_recovered(&self, page_id: u64, buf: &mut [u8]) -> CasResult<bool> {
        let (Some(recovered), Ok(page)) = (&self.recovered, u32::try_from(page_id)) else { return Ok(false) };
        recovered.lock().unwrap_or_else(PoisonError::into_inner).read(self.file_id, page, buf)
    }

    pub fn plain(path: &Path) -> CasResult<Self> {
        let mut src = File::open(path)?;
        let len = src.metadata()?.len();
        let mut head = [0u8; 38];
        // page 0 of every data file is its file header page (type 15); `m_fileId` is at offset 36
        if len < 10 * SQL_PAGE_SIZE as u64 || src.read_exact(&mut head).is_err() || head[1] != 15 {
            return Err(CasError::Invalid(format!("'{}' is not a SQL Server data file", path.display())));
        }
        let file_id = u16le(&head, 36);
        Ok(Self { map: None, pages: len / SQL_PAGE_SIZE as u64, ..Self::mapped(file_id, path, Vec::new())? })
    }

    /// Pages of data file `file_id` scattered inside the file at `path`: `map[page_id]` is the byte offset.
    pub fn mapped(file_id: u16, path: &Path, map: Vec<u64>) -> CasResult<Self> {
        // two opens, not try_clone: a cloned handle shares the file position with the buffered one
        let (src, random) = (File::open(path)?, File::open(path)?);
        Ok(Self { file_id, src: BufReader::with_capacity(1 << 20, src), random, pos: 0, pages: map.len() as u64, map: Some(map), pfs: Vec::new(), recovered: None })
    }

    fn offset(&self, page_id: u64) -> Option<u64> {
        let off = match &self.map {
            _ if page_id >= self.pages => NO_PAGE,
            Some(m) => m.get(page_id as usize).copied().unwrap_or(NO_PAGE),
            None => page_id * SQL_PAGE_SIZE as u64,
        };
        (off != NO_PAGE).then_some(off)
    }

    /// Reads page `page_id` without disturbing the sequential scan buffer.
    fn read_random(&mut self, page_id: u64, buf: &mut [u8]) -> CasResult<bool> {
        if self.read_recovered(page_id, buf)? { return Ok(true); }
        let Some(off) = self.offset(page_id) else { return Ok(false) };
        self.random.seek(SeekFrom::Start(off))?;
        self.random.read_exact(buf)?;
        Ok(true)
    }

    /// Reads page `page_id` into `buf`; `false` when the source does not hold it.
    fn read(&mut self, page_id: u64, buf: &mut [u8]) -> CasResult<bool> {
        if self.read_recovered(page_id, buf)? { return Ok(true); }
        let Some(off) = self.offset(page_id) else { return Ok(false) };
        if off != self.pos {
            self.src.seek_relative(off as i64 - self.pos as i64)?;
        }
        self.src.read_exact(buf)?;
        self.pos = off + SQL_PAGE_SIZE as u64;
        Ok(true)
    }

    fn allocated(&self, page_id: u64) -> bool {
        self.pfs.get(page_id as usize).is_some_and(|b| b & PFS_ALLOCATED != 0)
    }

    /// Reads every PFS page into one byte per file page.
    /// ponytail: a PFS page that fails its checksum is still trusted; verify it if that ever bites.
    fn load_pfs(&mut self) -> CasResult<()> {
        let mut pfs = vec![0u8; self.pages as usize];
        let mut buf = vec![0u8; SQL_PAGE_SIZE];
        let mut pfs_page = 1u64;
        while pfs_page < self.pages {
            if !self.read(pfs_page, &mut buf)? || buf[1] != 11 {
                return Err(CasError::Invalid(format!(
                    "data file {}: expected a PFS page at page {pfs_page}",
                    self.file_id
                )));
            }
            // The first PFS page covers pages 0..8087; later ones start at their own page.
            let first = if pfs_page == 1 { 0 } else { pfs_page } as usize;
            let n = PFS_INTERVAL.min(self.pages - first as u64) as usize;
            pfs[first..first + n].copy_from_slice(&buf[PFS_BODY..PFS_BODY + n]);
            pfs_page = if pfs_page == 1 { PFS_INTERVAL } else { pfs_page + PFS_INTERVAL };
        }
        self.pfs = pfs;
        Ok(())
    }
}

/// Every data file of the database, primary first, plus the last LOB page read (small values of
/// neighbouring rows share a page).
pub(crate) struct Pages {
    files: Vec<PageFile>,
    cache: Option<((u16, u64), SqlPage)>,
}

/// A page whose stored checksum does not match its bytes is damaged: reading it would import garbage.
fn checked(page: SqlPage, file_id: u16, page_id: u64) -> CasResult<SqlPage> {
    match page.verify_checksum() {
        Some(false) => Err(CasError::Storage(format!("page {file_id}:{page_id} failed its checksum: the data file or backup is damaged"))),
        _ => Ok(page),
    }
}

/// Row id as stored in pointers: page (u32), file (u16), slot (u16).
fn rid_of(b: &[u8]) -> (u16, u64, u16) {
    (u16le(b, 4), u32le(b, 0) as u64, u16le(b, 6))
}

impl Pages {
    fn page(&mut self, file_id: u16, page_id: u64) -> CasResult<Option<SqlPage>> {
        let mut buf = vec![0u8; SQL_PAGE_SIZE];
        let Some(f) = self.files.iter_mut().find(|f| f.file_id == file_id) else {
            return Ok(None);
        };
        if !f.read_random(page_id, &mut buf)? {
            return Ok(None);
        }
        SqlPage::decode(&buf).ok().map(|p| checked(p, file_id, page_id)).transpose()
    }

    /// Appends to `out` the bytes of the LOB fragment at `rid` (a record of a text page), following
    /// root and internal nodes. Fragment record: 4-byte header, blob id (u64), type (u16 at +12),
    /// body at +14; type 3 = data, 0 = small root, 5 = large root, 2 = internal node.
    fn lob_fragment(&mut self, rid: (u16, u64, u16), depth: u32, out: &mut Vec<u8>) -> Option<()> {
        if self.cache.as_ref().map(|c| c.0) != Some((rid.0, rid.1)) {
            self.cache = self.page(rid.0, rid.1).ok()?.map(|p| ((rid.0, rid.1), p));
        }
        let page = &self.cache.as_ref()?.1;
        let off = *page.slot_offsets.get(rid.2 as usize)? as usize;
        let len = u16le(page.raw.get(off + 2..off + 4)?, 0) as usize;
        let kind = u16le(page.raw.get(off + 12..off + 14)?, 0);
        let body = page.raw.get(off + 14..off + len)?.to_vec();
        // (offset of the first link, link size, offset of the row id inside a link)
        let (first, step, rid_at) = match kind {
            3 => {
                out.extend_from_slice(&body);
                return Some(());
            }
            0 => {
                let n = u16le(body.get(0..2)?, 0) as usize;
                out.extend_from_slice(body.get(6..6 + n)?);
                return Some(());
            }
            5 => (10, 12, 4),
            2 => (6, 16, 8),
            _ => return None,
        };
        if depth >= LOB_MAX_DEPTH || out.len() > i32::MAX as usize {
            return None;
        }
        for i in 0..u16le(body.get(2..4)?, 0) as usize {
            let at = first + i * step + rid_at;
            self.lob_fragment(rid_of(body.get(at..at + 8)?), depth + 1, out)?;
        }
        Some(())
    }

    /// Value stored outside the row. `ptr` is the in-row content of a variable column flagged complex.
    pub(crate) fn lob_value(&mut self, xtype: u8, ptr: &[u8]) -> Option<Vec<u8>> {
        let mut out = Vec::new();
        if matches!(xtype, 34 | 35 | 99 | 165 | 167 | 231 | 241) && ptr.len() == 16 {
            // text / ntext / image, and (max) types under 'large value types out of row': 16-byte text
            // pointer, row id at +8
            self.lob_fragment(rid_of(&ptr[8..]), 0, &mut out)?;
        } else {
            match u16le(ptr.get(0..2)?, 0) {
                // row overflow: 24-byte pointer, row id at +16
                2 if ptr.len() == 24 => self.lob_fragment(rid_of(&ptr[16..]), 0, &mut out)?,
                // (max) types and xml: 12-byte header, then 12-byte links (length, row id)
                4 => {
                    for link in ptr.get(12..)?.as_chunks::<12>().0 {
                        self.lob_fragment(rid_of(&link[4..]), 0, &mut out)?;
                    }
                }
                _ => return None,
            }
        }
        Some(out)
    }
}

pub struct MdfReader {
    pages: Pages,
    db_name: String,
    db_version: u16,
    collation_id: u32,
    tables: Vec<MdfTableInfo>,
    schema: MsSchema,
    /// `(obj_id, index_id)` of a data page -> index into `tables`.
    page_owner: HashMap<(u32, u16), usize>,
    /// Same key, only for the ROW/PAGE compressed partitions: where each column of the table is in the record.
    compressed: HashMap<(u32, u16), Vec<Option<Stored>>>,
    notes: Vec<String>,
    /// Last checkpoint of the primary file; only for `FOR ATTACH`.
    checkpoint: Option<PageLsn>,
}

pub(crate) struct RawRecord {
    pub(crate) fixed: Vec<u8>,
    /// Number of columns the record had when it was written.
    pub(crate) ncols: u16,
    null_bitmap: Vec<u8>,
    pub(crate) var: Vec<(bool, Vec<u8>)>,
}

impl RawRecord {
    fn is_null(&self, one_based: u16) -> bool {
        if one_based == 0 {
            return false;
        }
        let idx = (one_based - 1) as usize;
        let (byte, bit) = (idx / 8, idx % 8);
        self.null_bitmap
            .get(byte)
            .is_some_and(|b| b & (1u8 << bit) != 0)
    }
}

/// Bytes of column `id` in the sparse vector of a record: 5 (u16), column count, column ids,
/// end offsets from the start of the vector (high bit = stored outside the row), values.
fn sparse_value(vector: &[u8], id: u32) -> Option<(bool, &[u8])> {
    let at = |i: usize| vector.get(i..i + 2).map(|b| u16le(b, 0) as usize);
    let n = at(2)?;
    let i = (0..n).find(|i| at(4 + i * 2) == Some(id as usize))?;
    let end = at(4 + n * 2 + i * 2)?;
    let start = if i == 0 { 4 + n * 4 } else { at(2 + n * 2 + i * 2)? & 0x7FFF };
    Some((end & 0x8000 != 0, vector.get(start..end & 0x7FFF)?))
}

impl From<SqlDataRecord> for RawRecord {
    fn from(rec: SqlDataRecord) -> Self {
        let mut var: Vec<(bool, Vec<u8>)> = rec.var_columns.into_iter().map(|c| (c.is_complex, c.bytes)).collect();
        // A forwarded record ends with one extra variable entry, the 10-byte pointer back to its
        // forwarding stub. It is not a column.
        if rec.record_type == SqlRecordType::Forwarded && var.last().is_some_and(|(cx, b)| *cx && b.len() == 10) {
            var.pop();
        }
        Self { fixed: rec.fixed_data, ncols: rec.col_count, null_bitmap: rec.null_bitmap, var }
    }
}

pub(crate) fn u16le(b: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([b[off], b[off + 1]])
}

/// A table that is left out has one note, not also the ones that say how its columns were imported.
fn forget_columns(notes: &mut Vec<String>, schema: &str, table: &str) {
    let columns = format!("column {schema}.{table}.");
    notes.retain(|n| !n.starts_with(&columns));
}

/// Whether the database has a Ledger chain: a ledger table (`status2` of `sysschobjs`, +40: 0x40000 =
/// updatable, 0x80000 = append-only), one that was dropped, or recorded transactions or blocks.
/// The `sys.db_ledger_*` tables alone prove nothing: every database of SQL Server 2022 and later has them.
fn uses_ledger(objects: &[RawRecord], rowsets: &[RawRecord]) -> bool {
    objects.iter().filter(|r| r.fixed.len() >= 44 && !r.var.is_empty()).any(|r| {
        let name = utf16(&r.var[0].1).to_ascii_lowercase();
        match &r.fixed[13..15] {
            b"U " => u32le(&r.fixed, 40) & 0xC_0000 != 0 || name.starts_with("mssql_droppedledger"),
            b"IT" if matches!(name.as_str(), "db_ledger_transactions" | "db_ledger_blocks") && u32le(&r.fixed, 4) == 4 => rowsets.iter()
                .any(|p| p.fixed.len() >= 35 && p.fixed[9..13] == r.fixed[0..4] && u32le(&p.fixed, 13) <= 1 && u64le(&p.fixed, 27) != 0),
            _ => false,
        }
    })
}

/// Rows of a leaf data page. A slot pointing at or past `free_data` is stale (left behind when
/// rows were removed), and ghost/forwarding records carry no row of their own.
fn live_records(page: &SqlPage) -> Vec<SqlDataRecord> {
    let slot_array_start = SQL_PAGE_SIZE - page.slot_offsets.len() * 2;
    let free_data = page.header.free_data as usize;
    let limit = if free_data > SQL_PAGE_HEADER_SIZE && free_data <= SQL_PAGE_SIZE {
        free_data
    } else {
        slot_array_start
    };
    page.decode_records()
        .into_iter()
        .filter(|r| (r.page_offset as usize) < limit)
        .filter(|r| {
            matches!(
                r.record_type,
                SqlRecordType::Primary | SqlRecordType::Forwarded
            )
        })
        .collect()
}

pub(crate) fn u32le(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

pub(crate) fn u64le(b: &[u8], off: usize) -> u64 {
    let mut v = [0u8; 8];
    v.copy_from_slice(&b[off..off + 8]);
    u64::from_le_bytes(v)
}

pub(crate) fn utf16(b: &[u8]) -> String {
    let units: Vec<u16> = b.as_chunks::<2>().0.iter().map(|c| u16le(c, 0)).collect();
    String::from_utf16_lossy(&units)
}

/// The page header keeps bits 16..48 of the allocation unit id in `obj_id` and bits 48..64 in
/// `index_id`; this is the key used to route a data page back to its table.
fn alloc_key(auid: u64) -> (u32, u16) {
    (((auid >> 16) & 0xFFFF_FFFF) as u32, (auid >> 48) as u16)
}

/// Little-endian integer of 1, 2, 4 or 8 bytes, or a 20-byte decimal: length, precision, scale,
/// sign (1 = positive), 16-byte magnitude. `None` when it does not fit 64 bits.
pub(crate) fn decimal_or_int(v: &[u8]) -> Option<i64> {
    Some(match v.len() {
        1 => v[0] as i64,
        2 => i16::from_le_bytes([v[0], v[1]]) as i64,
        4 => i32::from_le_bytes(v.try_into().ok()?) as i64,
        8 => i64::from_le_bytes(v.try_into().ok()?),
        // ponytail: sign 0 = negative as in a data record; confirmed only on the minimum of a decimal sequence.
        20 => {
            let mag = i64::try_from(u128::from_le_bytes(v[4..].try_into().ok()?)).ok()?;
            if v[3] == 0 { -mag } else { mag }
        }
        _ => return None,
    })
}

/// Identity state kept in the second variable column of a `syscolpars` row: last value, increment
/// and seed, each as wide as the column type, then a flag byte that is 1 while no value was generated.
fn parse_identity(b: &[u8]) -> Option<MdfIdentity> {
    let n = match b.len() {
        4 => 1,
        7 => 2,
        13 => 4,
        25 => 8,
        61 => 20,
        _ => return None,
    };
    let num = |i: usize| decimal_or_int(&b[i * n..(i + 1) * n]);
    Some(MdfIdentity { last: num(0)?, increment: num(1)?, seed: num(2)?, generated: b[b.len() - 1] == 0 })
}

impl MdfReader {
    /// Opens the data files of a database for `FOR ATTACH`. The first name is the primary file;
    /// every other name must be a data file of the same database (the caller leaves the log out).
    /// As SQL Server does, a data file the primary file records (`sysfiles1`) but no name gives is
    /// opened at its recorded path, error 5120 when it is not there. A named file the primary does
    /// not record is still read, and when `sysfiles1` cannot be read only the named files are.
    pub fn open(files: &[String]) -> CasResult<Self> {
        if files.is_empty() {
            return Err(CasError::Invalid("FOR ATTACH requires at least one FILENAME".into()));
        }
        let mut pages: Vec<PageFile> = files.iter().map(|f| PageFile::plain(Path::new(f))).collect::<CasResult<_>>()?;
        let mut ids: Vec<u16> = pages.iter().map(|p| p.file_id).collect();
        ids.sort_unstable();
        if let Some(w) = ids.windows(2).find(|w| w[0] == w[1]) {
            return Err(CasError::Invalid(format!("data file id {} was given more than once", w[0])));
        }
        let primary = files.iter().zip(&pages).find(|(_, p)| p.file_id == 1).map(|(f, _)| f);
        let recorded = primary.and_then(|f| Self::probe(Path::new(f)).ok()).map(|p| p.files).unwrap_or_default();
        for r in recorded.iter().filter(|r| r.status & 0x40 == 0) {
            let path = Path::new(&r.filename);
            // ponytail: a FILESTREAM folder holds no pages; untested, LocalDB has no FILESTREAM.
            if pages.iter().any(|p| p.file_id == r.file_id as u16) || path.is_dir() {
                continue;
            }
            if !path.is_file() {
                return Err(CasError::Sql {
                    number: 5120,
                    message: format!(
                        "Unable to open the physical file \"{}\". Operating system error 2: \"2(The system cannot find the file specified.)\".",
                        r.filename
                    ),
                });
            }
            let file = PageFile::plain(path)?;
            if file.file_id != r.file_id as u16 {
                return Err(CasError::Sql {
                    number: 5173,
                    message: format!("One or more files do not match the primary file of the database: '{}' is not data file {}.", r.filename, r.file_id),
                });
            }
            pages.push(file);
        }
        let mut me = Self::boot(pages)?;
        let warning = me.check_state()?;
        me.read_catalog(&[])?;
        me.notes.extend(warning);
        Ok(me)
    }

    /// Refuses data files that need the log, are encrypted, or do not belong together (see `mdf_state`).
    /// Pages newer than the primary file are found by `scan`, which reads every page anyway.
    fn check_state(&mut self) -> CasResult<Option<String>> {
        let (checkpoint, warning) = mdf_state::check_boot(&self.boot_page()?)?;
        self.checkpoint = checkpoint;
        let (mut headers, mut buf) = (Vec::new(), vec![0u8; SQL_PAGE_SIZE]);
        for f in &mut self.pages.files {
            f.read_random(1, &mut buf)?;
            mdf_state::check_encryption(u16le(&buf, 4))?;
            let first = (f.pages - 1) / PFS_INTERVAL * PFS_INTERVAL;
            f.read_random(first.max(1), &mut buf)?;
            mdf_state::check_encryption(u16le(&buf, 4))?;
            mdf_state::check_length(&buf, (f.pages - first) as usize, f.file_id)?;
            f.read_random(0, &mut buf)?;
            headers.push((f.file_id, SqlPage::decode(&buf)?));
        }
        mdf_state::check_binding(&headers)?;
        let Some(head) = self.chain_heads(&[OBJ_SYSALLOCUNITS])?.get(&OBJ_SYSALLOCUNITS).copied() else {
            return Err(CasError::Invalid("the system catalog (sysallocunits) was not found in the primary data file".into()));
        };
        for unit in self.system_records(OBJ_SYSALLOCUNITS, Some((1, head)))? {
            if let Some((at, owner)) = mdf_state::first_iam(&unit.fixed) {
                mdf_state::check_iam(self.pages.page(at.0, at.1)?.as_ref(), at, owner)?;
            }
        }
        Ok(warning)
    }

    pub fn open_path(path: &Path) -> CasResult<Self> {
        Self::from_files(vec![PageFile::plain(path)?], &[])
    }

    /// Reads the catalog of a database given all its data files (file id 1 is the primary one).
    /// `missing`: filegroups `(id, name)` whose files the source does not hold (a partial backup);
    /// their tables are left out with a note instead of coming back empty.
    pub fn from_files(files: Vec<PageFile>, missing: &[(u32, String)]) -> CasResult<Self> {
        let mut me = Self::boot(files)?;
        me.read_catalog(missing)?;
        // The replay leaves nonclustered indexes out: none of them may be the source of a table.
        if let Some(recovered) = me.pages.files.iter().find_map(|f| f.recovered.as_ref()) {
            let recovered = recovered.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some((_, &table)) = me.page_owner.iter().find(|(unit, _)| recovered.skipped(**unit)) {
                return Err(crate::ms_log::invalid(format!("the changes of table {} were taken for those of a nonclustered index", me.tables[table].name)));
            }
        }
        Ok(me)
    }

    fn boot(mut files: Vec<PageFile>) -> CasResult<Self> {
        files.sort_by_key(|f| f.file_id);
        if files.first().map(|f| f.file_id) != Some(1) {
            return Err(CasError::Invalid("the primary data file (file id 1) is missing".into()));
        }
        if let Some(w) = files.windows(2).find(|w| w[0].file_id == w[1].file_id) {
            return Err(CasError::Invalid(format!("data file id {} was given more than once", w[0].file_id)));
        }
        for f in &mut files {
            f.load_pfs()?;
        }
        let mut me = Self {
            pages: Pages { files, cache: None },
            db_name: String::new(),
            db_version: 0,
            collation_id: 0,
            tables: Vec::new(),
            schema: MsSchema::default(),
            page_owner: HashMap::new(),
            compressed: HashMap::new(),
            notes: Vec::new(),
            checkpoint: None,
        };
        let boot = me.boot_page()?;
        // dbi_collation follows the fixed DBINFO fields (offset 388 from the start of DBINFO).
        let dbi = boot.slot_offsets.first().copied().unwrap_or(SQL_PAGE_HEADER_SIZE as u16) as usize + 4;
        me.collation_id = boot.raw.get(dbi + 388..dbi + 392).map_or(0, |b| u32le(b, 0));
        let info = BootPageInfo::decode_from_page(&boot)
            .map_err(|e| CasError::Invalid(format!("not a SQL Server data file (boot page): {e}")))?;
        me.db_name = info.db_name;
        me.db_version = info.db_version;
        Ok(me)
    }

    fn boot_page(&mut self) -> CasResult<SqlPage> {
        self.pages.page(1, 9)?.ok_or_else(|| CasError::Invalid("missing boot page".into()))
    }

    /// Boot page + `sysfiles1` only: cheap enough for the SSMS "Attach" dialog on files of any size.
    pub fn probe(path: &Path) -> CasResult<MdfProbe> {
        let mut me = Self::boot(vec![PageFile::plain(path)?])?;
        let head = me.chain_heads(&[OBJ_SYSFILES1])?.get(&OBJ_SYSFILES1).map(|p| (1, *p));
        let mut files = Vec::new();
        for r in me.system_records(OBJ_SYSFILES1, head)? {
            // status int, fileid smallint, name nchar(128), filename nchar(260)
            if r.fixed.len() < 782 {
                continue;
            }
            let text = |b: &[u8]| utf16(b).trim_end_matches(['\0', ' ']).to_string();
            // ponytail: status 0x4 was only seen on a file removed from the database (0x6), which
            // sysfiles1 keeps; left out as RESTORE FILELISTONLY does. What the server's own
            // CHECKPRIMARYFILE prints for it was not captured.
            if u32le(&r.fixed, 0) & 0x4 != 0 {
                continue;
            }
            files.push(MdfFileEntry {
                status: u32le(&r.fixed, 0) as i32,
                file_id: u16le(&r.fixed, 4) as i16,
                name: text(&r.fixed[6..262]),
                filename: text(&r.fixed[262..782]),
            });
        }
        files.sort_by_key(|f| f.file_id);
        Ok(MdfProbe { db_name: me.db_name, db_version: me.db_version, collation_id: me.collation_id, files })
    }

    pub fn db_name(&self) -> &str {
        &self.db_name
    }

    pub fn db_version(&self) -> u16 {
        self.db_version
    }

    /// Collation of the database, or its id when the id is not known.
    pub fn collation(&self) -> Result<String, u32> {
        ms_schema::collation_name(self.collation_id).ok_or(self.collation_id)
    }

    pub fn tables(&self) -> &[MdfTableInfo] {
        &self.tables
    }

    /// Indexes, constraints, sequences, alias types and definition texts of the database.
    pub fn schema(&self) -> &MsSchema {
        &self.schema
    }

    /// What the catalog holds that is not imported: skipped tables and columns, with the reason.
    pub fn notes(&self) -> &[String] {
        &self.notes
    }

    /// First page of the clustered chain (or heap) of each wanted system table, found in one pass
    /// over the first extents of the primary file.
    pub(crate) fn chain_heads(&mut self, wanted: &[u32]) -> CasResult<HashMap<u32, u64>> {
        let mut heads = HashMap::new();
        let mut buf = vec![0u8; SQL_PAGE_SIZE];
        let file = &mut self.pages.files[0];
        for pid in 0..file.pages.min(CATALOG_WINDOW_PAGES) {
            if heads.len() == wanted.len() {
                break;
            }
            // page type 1 = data, level 0 = leaf, prev_page_id 0 = head of the chain; index id 0 or 1
            // tells a system table apart from a user allocation unit with the same number (index id 256)
            if file.read(pid, &mut buf)?
                && buf[1] == 1
                && buf[3] == 0
                && u32le(&buf, 8) == 0
                && u16le(&buf, 6) <= 1
                && wanted.contains(&u32le(&buf, 24))
                && file.allocated(pid)
            {
                heads.entry(u32le(&buf, 24)).or_insert(pid);
            }
        }
        Ok(heads)
    }

    /// Records of a system table, following its page chain from `head` (it may run through any
    /// file of the primary filegroup).
    pub(crate) fn system_records(&mut self, obj_id: u32, head: Option<(u16, u64)>) -> CasResult<Vec<RawRecord>> {
        let mut out = Vec::new();
        let mut next = head;
        let mut budget: u64 = self.pages.files.iter().map(|f| f.pages).sum(); // corrupt chain loop
        while let Some((file_id, page_id)) = next {
            let Some(page) = self.pages.page(file_id, page_id)? else {
                return Err(CasError::Storage(format!("page {file_id}:{page_id} of the system catalog is missing: the data file or backup is damaged")));
            };
            if page.header.obj_id != obj_id || page.header.level != 0 || budget == 0 {
                break;
            }
            budget -= 1;
            out.extend(
                page.decode_records()
                    .into_iter()
                    .filter(|r| r.record_type == SqlRecordType::Primary)
                    .map(RawRecord::from),
            );
            next = (page.header.next_page_id != 0)
                .then_some((page.header.next_file_id, page.header.next_page_id as u64));
        }
        Ok(out)
    }

    /// The first of `pages` that belongs to an allocation unit of the catalog, by the IAM chain of each unit.
    pub(crate) fn owned_page(&mut self, pages: &[(u16, u32)]) -> CasResult<Option<(u16, u32)>> {
        if pages.is_empty() {
            return Ok(None);
        }
        let head = self.chain_heads(&[OBJ_SYSALLOCUNITS])?.get(&OBJ_SYSALLOCUNITS).map(|p| (1, *p));
        let mut budget: u64 = self.pages.files.iter().map(|f| f.pages).sum(); // corrupt chain loop
        for unit in self.system_records(OBJ_SYSALLOCUNITS, head)? {
            let Some((mut at, owner)) = mdf_state::first_iam(&unit.fixed) else { continue };
            while at.1 != 0 {
                let iam = self.pages.page(at.0, at.1)?.filter(|p| p.raw[1] == 10 && (p.header.obj_id, p.header.index_id) == owner && budget > 0);
                let Some((iam, bits)) = iam.and_then(|p| Some((p.slot_offsets.get(1).copied()? as usize + 4, p)).filter(|(at, _)| at + IAM_BYTES <= SQL_PAGE_SIZE)).map(|(at, p)| (p, at)) else {
                    return Err(CasError::Storage(format!("page {}:{} is not the allocation map the catalog says: the data file or backup is damaged", at.0, at.1)));
                };
                budget -= 1;
                let (raw, first) = (&iam.raw, u32le(&iam.raw, 136));
                let owned = |&&(file, pid): &&(u16, u32)| {
                    let extent = (pid.wrapping_sub(first) / 8) as usize;
                    (file == u16le(raw, 140) && pid >= first && extent < IAM_BYTES * 8 && raw[bits + extent / 8] >> (extent % 8) & 1 != 0)
                        || (0..8).any(|i| (u16le(raw, 146 + 6 * i), u32le(raw, 142 + 6 * i)) == (file, pid))
                };
                if let Some(page) = pages.iter().find(owned) {
                    return Ok(Some(*page));
                }
                at = (iam.header.next_file_id, iam.header.next_page_id as u64);
            }
        }
        Ok(None)
    }

    /// Records of a system table found through its own row in `sysallocunits`, whose `pgfirst` (+23) is
    /// the first leaf page. Page 0 = the table is empty. The scan of `chain_heads` is the fallback.
    fn catalog_table(&mut self, obj_id: u32, rowsets: &[RawRecord], units: &[RawRecord]) -> CasResult<Vec<RawRecord>> {
        let rowset = rowsets.iter().find(|r| r.fixed.len() >= 17 && u32le(&r.fixed, 9) == obj_id && u32le(&r.fixed, 13) <= 1);
        let unit = rowset.and_then(|rs| {
            units.iter().find(|u| u.fixed.len() >= 29 && u.fixed[8] == 1 && u.fixed[9..17] == rs.fixed[0..8])
        });
        if let Some(u) = unit {
            let (page_id, file_id) = (u32le(&u.fixed, 23) as u64, u16le(&u.fixed, 27));
            if page_id == 0 {
                return Ok(Vec::new());
            }
            let first = self.pages.page(file_id, page_id)?;
            if first.is_some_and(|p| p.header.obj_id == obj_id && p.header.level == 0 && p.header.prev_page_id == 0) {
                return self.system_records(obj_id, Some((file_id, page_id)));
            }
        }
        let head = self.chain_heads(&[obj_id])?.get(&obj_id).map(|p| (1, *p));
        self.system_records(obj_id, head)
    }

    fn read_catalog(&mut self, missing: &[(u32, String)]) -> CasResult<()> {
        let heads = self.chain_heads(&[
            OBJ_SYSRSCOLS,
            OBJ_SYSROWSETS,
            OBJ_SYSALLOCUNITS,
            OBJ_SYSSCHOBJS,
            OBJ_SYSCOLPARS,
            OBJ_SYSCLSOBJS,
        ])?;
        let mut recs = |id: u32| self.system_records(id, heads.get(&id).map(|p| (1, *p)));
        let mut notes = Vec::new();

        // sysclsobjs: schema names (class 50).
        let mut schemas: HashMap<u32, String> = HashMap::new();
        for r in recs(OBJ_SYSCLSOBJS)? {
            if r.fixed.len() >= 5 && !r.var.is_empty() {
                let name = utf16(&r.var[0].1);
                match r.fixed[0] {
                    50 => { schemas.insert(u32le(&r.fixed, 1), name); }
                    30 => notes.push(format!("partition function {name} not imported (the engine does not store partition boundaries)")),
                    31 if r.fixed.get(9..11) == Some(b"PS") => notes.push(format!("partition scheme {name} not imported (the engine uses one partition)")),
                    _ => {}
                }
            }
        }

        // sysschobjs: user tables (type 'U ') -> (name, schema id).
        let mut names: HashMap<u32, (String, u32)> = HashMap::new();
        let mut in_memory: HashSet<u32> = HashSet::new();
        let (object_rows, rowset_rows) = (recs(OBJ_SYSSCHOBJS)?, recs(OBJ_SYSROWSETS)?);
        if uses_ledger(&object_rows, &rowset_rows) {
            return Err(CasError::NotImplemented("A importação do SQL Server não preserva a cadeia Ledger. Use um backup nativo do casSQL para anexar uma cadeia do casSQL.".into()));
        }
        for r in &object_rows {
            if r.fixed.len() >= 22 && !r.var.is_empty() && &r.fixed[13..15] == b"U " {
                names.insert(u32le(&r.fixed, 0), (utf16(&r.var[0].1), u32le(&r.fixed, 4)));
                // `status2`: 8 = memory-optimized
                if r.fixed.len() >= 44 && u32le(&r.fixed, 40) & 8 != 0 {
                    in_memory.insert(u32le(&r.fixed, 0));
                }
            }
        }

        // sysrowsets: heap/clustered rowset of each table, one per partition: (partition number, rowset id).
        let mut rowsets: HashMap<u32, Vec<(u32, u64)>> = HashMap::new();
        let mut owner_of: HashMap<u64, u32> = HashMap::new();
        let mut row_count: HashMap<u32, i64> = HashMap::new();
        let mut compression: HashMap<u64, u8> = HashMap::new();
        let mut compressed_indexes = HashSet::new();
        for r in &rowset_rows {
            if r.fixed.len() < 35 {
                continue;
            }
            let (rowset, major, minor) = (u64le(&r.fixed, 0), u32le(&r.fixed, 9), u32le(&r.fixed, 13));
            if minor > 1 && matches!(r.fixed.get(35), Some(1 | 2)) {
                compressed_indexes.insert((major, minor));
            }
            if minor <= 1 && names.contains_key(&major) {
                rowsets.entry(major).or_default().push((u32le(&r.fixed, 17), rowset));
                owner_of.insert(rowset, major);
                *row_count.entry(major).or_default() += u64le(&r.fixed, 27) as i64;
                // cmprlevel, one per partition: 1 = ROW, 2 = PAGE (records in the compressed format)
                compression.insert(rowset, r.fixed.get(35).copied().unwrap_or(0));
            }
        }
        for v in rowsets.values_mut() {
            v.sort_unstable();
        }

        // sysallocunits: in-row data allocation unit (type 1) of each rowset -> (object id, unit id, rowset id).
        // `fgid` (+21) is the filegroup of every unit (in-row, LOB, row-overflow) of the table.
        let mut in_row: Vec<(u32, u64, u64)> = Vec::new();
        let mut in_missing: HashMap<u32, &str> = HashMap::new();
        let unit_rows = recs(OBJ_SYSALLOCUNITS)?;
        for r in &unit_rows {
            if r.fixed.len() < 23 {
                continue;
            }
            let Some(&obj) = owner_of.get(&u64le(&r.fixed, 9)) else { continue };
            if r.fixed[8] == 1 {
                in_row.push((obj, u64le(&r.fixed, 0), u64le(&r.fixed, 9)));
            }
            if let Some((_, g)) = missing.iter().find(|(id, _)| *id == u16le(&r.fixed, 21) as u32) {
                in_missing.insert(obj, g);
            }
        }

        // sysrscols: physical record layout, per rowset column. `rscolid` (+8) is the `colid` of
        // syscolpars; `hbcolid` (+12) is the position in the record and differs from it whenever the
        // clustered key is not the leading column, the index is not unique or a column is computed.
        let mut layout: HashMap<(u64, u32), (i16, u16, u8, u32)> = HashMap::new();
        for r in recs(OBJ_SYSRSCOLS)? {
            if r.fixed.len() >= 50 && owner_of.contains_key(&u64le(&r.fixed, 0)) {
                layout.insert(
                    (u64le(&r.fixed, 0), u32le(&r.fixed, 8)),
                    (u16le(&r.fixed, 40) as i16, u16le(&r.fixed, 44), r.fixed[48], u32le(&r.fixed, 12)),
                );
            }
        }

        let column_rows = recs(OBJ_SYSCOLPARS)?;
        let mut table_of = |id: u32| self.catalog_table(id, &rowset_rows, &unit_rows);
        // sysseobjvalues, class 1: rowset (+1), hbcolid (+9) -> default of a column added without rewriting the rows
        let mut added: HashMap<(u64, u32), Option<SqlValue>> = HashMap::new();
        for r in table_of(OBJ_SYSSEOBJVALUES)?.iter().filter(|r| r.fixed.len() >= 21 && r.fixed[0] == 1 && u32le(&r.fixed, 17) == 0) {
            added.insert((u64le(&r.fixed, 1), u32le(&r.fixed, 9)), r.var.first().and_then(|v| mdf_types::decode_variant(&v.1)));
        }
        let type_rows = table_of(ms_schema::OBJ_SYSSCALARTYPES)?;
        let mut collections = HashMap::new();
        if column_rows.iter().any(|r| r.fixed.len() >= 33 && r.fixed[10] == 241 && u32le(&r.fixed, 29) != 0) {
            for r in table_of(OBJ_SYSNSOBJS)? {
                if r.fixed.len() >= 9 && r.fixed[0] == 27 && !r.var.is_empty() {
                    let schema = schemas.get(&u32le(&r.fixed, 5)).map_or("dbo", String::as_str);
                    collections.insert(u32le(&r.fixed, 1), format!("{schema}.{}", utf16(&r.var[0].1)));
                }
            }
        }
        let (idxstats, iscols) = (table_of(ms_schema::OBJ_SYSIDXSTATS)?, table_of(ms_schema::OBJ_SYSISCOLS)?);
        let (refs, value_rows) = (table_of(ms_schema::OBJ_SYSSINGLEOBJREFS)?, table_of(ms_schema::OBJ_SYSOBJVALUES)?);
        let types = ms_schema::user_types(&type_rows, &schemas, &mut notes);
        let values = ObjValues::read(&mut self.pages, value_rows, &mut notes);
        let objects = ms_schema::objects(&object_rows, &schemas);

        // syscolpars: column names and types (number == 0 selects table columns).
        let mut cols: HashMap<u32, Vec<MdfColumn>> = HashMap::new();
        let mut column_names: HashMap<(u32, u32), String> = HashMap::new();
        let mut unpadded: HashSet<(u32, u32)> = HashSet::new();
        for r in &column_rows {
            if r.fixed.len() < 41 || r.var.is_empty() || u16le(&r.fixed, 4) != 0 {
                continue;
            }
            let obj = u32le(&r.fixed, 0);
            let (colid, mut xtype, utype, name) = (u32le(&r.fixed, 6), r.fixed[10], u32le(&r.fixed, 11), utf16(&r.var[0].1));
            column_names.insert((obj, colid), name.clone());
            let (Some((table, nsid)), Some(parts)) = (names.get(&obj), rowsets.get(&obj)) else {
                continue;
            };
            let table = format!("{}.{table}", schemas.get(nsid).map_or("dbo", String::as_str));
            let max_length = u16le(&r.fixed, 15) as i16;
            let (precision, scale, status) = (r.fixed[17], r.fixed[18], u32le(&r.fixed, 23));
            // the offsets that matter are the ones of an uncompressed partition, if there is one
            let rowset = parts.iter().find(|(_, rs)| compression[rs] == 0).unwrap_or(&parts[0]).1;
            let slot = layout.get(&(rowset, colid)).copied();
            // status: 1 = NOT NULL, 2 = created under ANSI_PADDING ON
            if status & 3 == 0 {
                unpadded.insert((obj, colid));
            }
            // status: 0x10 = computed, 0x1000000 = sparse, 0x2000000 = column set (the sparse columns as one xml)
            let computed = if status & 0x10 != 0 { values.computed(obj, colid).map(str::to_string) } else { None };
            let sparse = status & 0x100_0000 != 0;
            let spatial = match utype {
                128 => Some("hierarchyid"),
                129 => Some("geometry"),
                130 => Some("geography"),
                _ => None,
            };
            if let (240, Some(kind)) = (xtype, spatial) {
                xtype = 165;
                notes.push(format!("column {table}.{name} imported as varbinary with the raw bytes of its {kind} values"));
            } else if utype == 255 {
                notes.push(format!("column {table}.{name} imported as varbinary with the raw bytes of its vector values"));
            }
            let (type_name, (offset, null_bit, bit_pos, hbcol)) =
                match (mdf_types::type_name(xtype, max_length, precision, scale), slot) {
                    (Some(t), s) if status & 0x200_0000 == 0
                        && (computed.is_some() || status & 0x10 == 0 && s.is_some_and(|s| s.0 != 0 || sparse)) => (t, s.unwrap_or_default()),
                    (t, _) => {
                        let why = match t {
                            None => "unsupported type",
                            _ if status & 0x200_0000 != 0 => "column set: its sparse columns are imported one by one",
                            _ if status & 0x10 != 0 => "computed column whose expression could not be read",
                            _ => "its position in the record is unknown",
                        };
                        notes.push(format!("column {table}.{name} not imported ({why})"));
                        continue;
                    }
                };
            if sparse {
                notes.push(format!("column {table}.{name} imported without the SPARSE property"));
            }
            if xtype == 241 && u32le(&r.fixed, 29) != 0 {
                let id = u32le(&r.fixed, 29);
                let collection = collections.get(&id).cloned().unwrap_or_else(|| format!("id {id}"));
                notes.push(format!("column {table}.{name} imported without XML schema collection {collection} (XML schema validation is not supported)"));
            }
            if xtype == 36 && status & 8 != 0 {
                notes.push(format!("column {table}.{name} imported without ROWGUIDCOL (the engine stores the GUID only)"));
            }
            if status & 0x10004 == 0x10004 {
                notes.push(format!("column {table}.{name} imported without IDENTITY NOT FOR REPLICATION (the engine has no replication agent)"));
            }
            if xtype == 98 {
                notes.push(format!("column {table}.{name} (sql_variant) imported with its values, but not the declared type of each one: money and smallmoney become decimal, varchar becomes nvarchar, datetime and smalldatetime become datetime2, and lengths, precision and collations are lost"));
            }
            if values.is_masked(obj, colid) {
                notes.push(format!("column {table}.{name} imported without its data mask (MASKED WITH): every reader of the table sees the real values"));
            }
            let (default_id, rule_id) = (u32le(&r.fixed, 33), u32le(&r.fixed, 37));
            if default_id != 0 && objects.iter().any(|o| o.object_id == default_id && o.parent_id == 0) {
                notes.push(format!("column {table}.{name} imported without the default bound to it (sp_bindefault)"));
            }
            if rule_id != 0 {
                notes.push(format!("column {table}.{name} imported without the rule bound to it (sp_bindrule)"));
            }
            let added_default = parts.iter().find_map(|(_, rs)| added.get(&(*rs, hbcol))).cloned().flatten();
            let alias = match types.get(&utype) {
                _ if utype == 256 && xtype == 231 => Some(("sys".into(), "sysname".into())),
                Some(UserType::Alias(a)) => Some((a.schema.clone(), a.name.clone())),
                _ => None,
            };
            let code_page = if matches!(xtype, 35 | 167 | 175) { codepage::of_collation(u32le(&r.fixed, 19)) } else { 0 };
            let collation_id = u32le(&r.fixed, 19);
            let collation = if matches!(xtype, 35 | 99 | 167 | 175 | 231 | 239) { ms_schema::collation_name(collation_id) } else { None };
            if collation.is_none() && matches!(xtype, 35 | 99 | 167 | 175 | 231 | 239) {
                notes.push(format!("column {table}.{name} imported with the collation of the database (its collation id {collation_id:#x} is not known): comparison, sorting and uniqueness may change"));
            }
            // The engine sends char/varchar/text as code page 1252: text of any other code page only
            // survives in the Unicode type (`nvarchar(n)` holds whatever `varchar(n)` did).
            let type_name = if matches!(code_page, 0 | 1252) {
                type_name
            } else {
                notes.push(format!("column {table}.{name} imported as n{type_name} (its collation uses code page {code_page})"));
                format!("n{type_name}")
            };
            let identity = (status & 4 != 0).then(|| {
                r.var.get(1).and_then(|v| parse_identity(&v.1)).unwrap_or_else(|| {
                    notes.push(format!("column {table}.{name}: IDENTITY not readable, assumed (1,1); reseed it"));
                    MdfIdentity { seed: 1, increment: 1, last: 0, generated: false }
                })
            });
            cols.entry(obj).or_default().push(MdfColumn {
                name,
                column_id: colid,
                type_name,
                nullable: status & 1 == 0,
                identity,
                xtype,
                max_length,
                precision,
                scale,
                code_page,
                collation,
                offset,
                null_bit,
                bit_pos,
                computed,
                sparse: sparse.then_some(hbcol),
                added_default,
                alias,
            });
        }

        let mut tables: Vec<MdfTableInfo> = Vec::new();
        for (obj, (name, nsid)) in names {
            let Some(mut columns) = cols.remove(&obj) else {
                continue;
            };
            let schema = schemas.get(&nsid).cloned().unwrap_or_else(|| "dbo".to_string());
            let parts = &rowsets[&obj];
            // a compressed partition has its own column positions; the others must agree
            let mut plain = parts.iter().filter(|(_, rs)| compression[rs] == 0);
            let same_layout = plain.next().is_none_or(|(_, first)| {
                plain.all(|(_, rs)| columns.iter().all(|c| layout.get(&(*rs, c.column_id)) == layout.get(&(*first, c.column_id))))
            });
            let unknown = parts.iter().any(|(_, rs)| compression[rs] > 2);
            if unknown || !same_layout {
                // sysidxstats: object, index (+4), type (+17), 5 = clustered columnstore
                let columnstore = idxstats.iter().any(|r| r.fixed.len() >= 18 && u32le(&r.fixed, 0) == obj && u32le(&r.fixed, 4) == 1 && r.fixed[17] == 5);
                let why = if columnstore {
                    "clustered columnstore index"
                } else if unknown {
                    "unknown data compression"
                } else {
                    "partitions with different record layouts"
                };
                forget_columns(&mut notes, &schema, &name);
                notes.push(format!("table {schema}.{name} not imported ({why})"));
                continue;
            }
            if in_memory.contains(&obj) && row_count[&obj] == 0 {
                forget_columns(&mut notes, &schema, &name);
                notes.push(format!("table {schema}.{name} not imported (memory-optimized table)"));
                continue;
            }
            if let Some(g) = in_missing.get(&obj) {
                forget_columns(&mut notes, &schema, &name);
                notes.push(format!("table {schema}.{name} not imported (it is in filegroup {g}, which is not in this backup)"));
                continue;
            }
            if values.has_period(obj) {
                notes.push(format!("table {schema}.{name} imported as a plain table (SYSTEM_VERSIONING and PERIOD FOR SYSTEM_TIME are not kept)"));
            }
            if parts.len() > 1 || parts.iter().any(|(_, rs)| compression[rs] != 0) {
                notes.push(format!("table {schema}.{name} imported as one uncompressed partition (the engine does not preserve partitioning or ROW/PAGE compression)"));
            }
            columns.sort_by_key(|c| c.column_id);
            tables.push(MdfTableInfo { object_id: obj, schema, name, columns, rows: row_count[&obj] });
        }
        tables.sort_by(|a, b| (&a.schema, &a.name).cmp(&(&b.schema, &b.name)));
        let idx_of: HashMap<u32, usize> = tables.iter().enumerate().map(|(i, t)| (t.object_id, i)).collect();
        for (obj, auid, rowset) in in_row {
            let Some(&idx) = idx_of.get(&obj) else { continue };
            self.page_owner.insert(alloc_key(auid), idx);
            if compression[&rowset] != 0 {
                let stored = tables[idx].columns.iter().map(|c| {
                    let position = layout.get(&(rowset, c.column_id)).and_then(|s| s.3.checked_sub(1))? as usize;
                    let ty = ValueType {
                        xtype: c.xtype,
                        length: c.max_length,
                        precision: c.precision,
                        scale: c.scale,
                        code_page: c.code_page,
                        unpadded: unpadded.contains(&(obj, c.column_id)),
                    };
                    Some(Stored { position, ty })
                });
                self.compressed.insert(alloc_key(auid), stored.collect());
            }
        }
        self.schema = ms_schema::build(
            ms_schema::Source { objects, values, types, columns: &column_names, tables: &tables, idxstats, iscols, refs },
            &mut notes,
        );
        self.schema.schemas = schemas.into_iter().filter_map(|(id, name)| (5..16384).contains(&id).then_some(name)).collect();
        self.schema.schemas.sort();
        for index in &self.schema.indexes {
            if compressed_indexes.contains(&(index.table_id, index.index_id)) {
                let t = &tables[idx_of[&index.table_id]];
                notes.push(format!("index {}.{}.{} imported without ROW/PAGE compression (the engine stores uncompressed indexes)", t.schema, t.name, index.name));
            }
        }
        notes.sort();
        self.notes = notes;
        self.tables = tables;
        Ok(())
    }

    fn decode_row(pages: &mut Pages, (ti, t): (usize, &MdfTableInfo), rec: &mut RawRecord, report: &mut ScanReport, xml: &mut BTreeMap<(usize, usize), u64>) -> Vec<SqlValue> {
        let mut row = Vec::with_capacity(t.columns.len());
        // The sparse vector is an extra variable entry after the ones of the ordinary columns.
        let vector = if t.columns.iter().any(|c| c.sparse.is_some()) {
            rec.var.pop_if(|(complex, b)| *complex && b.starts_with(&[5, 0])).map(|v| v.1)
        } else {
            None
        };
        for (ci, c) in t.columns.iter().enumerate() {
            let sparse = if c.offset != 0 {
                None
            } else if let Some(v) = vector.as_deref().zip(c.sparse).and_then(|(v, id)| sparse_value(v, id)) {
                Some(v)
            } else {
                row.push(SqlValue::Null);
                continue;
            };
            // Column added after this record was written: the rows keep the default it was added with, or NULL.
            if rec.ncols > 0 && c.null_bit > rec.ncols {
                if c.added_default.is_none() && !c.nullable {
                    report.unsupported_values += 1;
                    *report.lost.entry((ti, ci, "NOT NULL column added later, and the value of the older rows could not be read")).or_default() += 1;
                }
                row.push(c.added_default.clone().unwrap_or(SqlValue::Null));
                continue;
            }
            if rec.is_null(c.null_bit) {
                row.push(SqlValue::Null);
                continue;
            }
            let lob;
            let bytes: Option<&[u8]> = if let Some((complex, b)) = sparse {
                if complex {
                    lob = pages.lob_value(c.xtype, b);
                    lob.as_deref()
                } else {
                    Some(b)
                }
            } else if c.offset > 0 {
                // `offset` counts from the start of the record; `fixed` starts after its 4-byte header.
                let start = (c.offset as usize).saturating_sub(4);
                let len = if c.xtype == 104 { 1 } else { c.max_length.max(0) as usize };
                rec.fixed.get(start..start + len)
            } else {
                match rec.var.get((-(c.offset as i32) - 1) as usize) {
                    Some((true, ptr)) => {
                        lob = pages.lob_value(c.xtype, ptr);
                        lob.as_deref()
                    }
                    Some((false, b)) => Some(b.as_slice()),
                    // Trailing empty values are left out of the offset array: empty, not NULL.
                    None => Some(&[]),
                }
            };
            let value = match bytes {
                None => None,
                Some(b) if c.xtype == 104 => b.first().map(|x| SqlValue::Bool(x >> (c.bit_pos & 7) & 1 != 0)),
                Some(b) if c.xtype == 98 => mdf_types::decode_variant(b),
                Some(b) if c.code_page != 0 => codepage::decode(c.code_page, b).map(SqlValue::String),
                Some(b) => mdf_types::decode_value(c.xtype, c.precision, c.scale, b).ok(),
            };
            if value.is_none() {
                let why = match bytes {
                    None => "stored outside the row, in pages that could not be read",
                    Some(_) if c.code_page != 0 => "text in a code page this system cannot convert",
                    Some(_) => "bytes that do not match the type of the column",
                };
                report.unsupported_values += 1;
                *report.lost.entry((ti, ci, why)).or_default() += 1;
            }
            if c.xtype == 241 && matches!(value, Some(SqlValue::Bytes(_))) {
                report.raw_xml_values += 1;
                *xml.entry((ti, ci)).or_default() += 1;
            }
            row.push(value.unwrap_or(SqlValue::Null));
        }
        row
    }

    /// Row of a compressed partition, with the same rules of `decode_row` for what has no value.
    fn compressed_row((ti, t): (usize, &MdfTableInfo), cells: Vec<Cell>, report: &mut ScanReport, xml: &mut BTreeMap<(usize, usize), u64>) -> Vec<SqlValue> {
        let mut row = Vec::with_capacity(cells.len());
        for (ci, (c, cell)) in t.columns.iter().zip(cells).enumerate() {
            let value = match cell {
                Some(value) => value,
                None if c.added_default.is_none() && !c.nullable => Err("NOT NULL column added later, and the value of the older rows could not be read"),
                None => Ok(c.added_default.clone().unwrap_or(SqlValue::Null)),
            };
            if let Err(why) = value {
                report.unsupported_values += 1;
                *report.lost.entry((ti, ci, why)).or_default() += 1;
            }
            if c.xtype == 241 && matches!(value, Ok(SqlValue::Bytes(_))) {
                report.raw_xml_values += 1;
                *xml.entry((ti, ci)).or_default() += 1;
            }
            row.push(value.unwrap_or(SqlValue::Null));
        }
        row
    }

    /// Streams every user row in one pass over the data files, calling `f` with the index into
    /// [`MdfReader::tables`] and the decoded row. Memory use is one page plus the row being decoded.
    pub fn scan_all(&mut self, f: &mut dyn FnMut(usize, Vec<SqlValue>) -> CasResult<()>) -> CasResult<ScanReport> {
        self.scan(None, f)
    }

    /// Reads a single table. Convenience for tests: prefer [`MdfReader::scan_all`], which reads
    /// the files once for every table.
    pub fn scan_table(
        &mut self,
        table: &MdfTableInfo,
        f: &mut dyn FnMut(Vec<SqlValue>) -> CasResult<()>,
    ) -> CasResult<ScanReport> {
        let Some(idx) = self.tables.iter().position(|t| t.object_id == table.object_id) else {
            return Err(CasError::NotFound(format!("table '{}' not in file", table.name)));
        };
        self.scan(Some(idx), &mut |_, row| f(row))
    }

    fn scan(
        &mut self,
        only: Option<usize>,
        f: &mut dyn FnMut(usize, Vec<SqlValue>) -> CasResult<()>,
    ) -> CasResult<ScanReport> {
        let mut report = ScanReport::default();
        let mut xml = BTreeMap::new();
        let mut stats = CompressionStats::default();
        let mut replaced: BTreeMap<(usize, usize), u64> = BTreeMap::new();
        let mut buf = vec![0u8; SQL_PAGE_SIZE];
        for fi in 0..self.pages.files.len() {
            for page_id in 0..self.pages.files[fi].pages {
                let file = &mut self.pages.files[fi];
                // a freed page keeps its old records
                if !file.allocated(page_id) || !file.read(page_id, &mut buf)? {
                    continue;
                }
                mdf_state::check_page(&buf, self.checkpoint, file.file_id, page_id)?;
                // leaf data page (type 1, level 0)
                if buf[1] != 1 || buf[3] != 0 {
                    continue;
                }
                let Some(&idx) = self.page_owner.get(&(u32le(&buf, 24), u16le(&buf, 6))) else {
                    continue;
                };
                if only.is_some_and(|o| o != idx) {
                    continue;
                }
                let file_id = file.file_id;
                let Ok(page) = SqlPage::decode(&buf) else {
                    report.notes.push(format!("skipped unreadable page {file_id}:{page_id}"));
                    continue;
                };
                let page = checked(page, file_id, page_id)?;
                if let Some(stored) = self.compressed.get(&(page.header.obj_id, page.header.index_id)) {
                    let (pages, t) = (&mut self.pages, &self.tables[idx]);
                    ms_rowcomp::read_page(&format!("{}.{}", t.schema, t.name), &page, stored, &mut stats, &mut |x, ptr| pages.lob_value(x, ptr), &mut |cells| {
                        let row = Self::compressed_row((idx, t), cells, &mut report, &mut xml);
                        report.rows += 1;
                        f(idx, row)
                    })?;
                    for (ci, n) in std::mem::take(&mut stats.replaced) {
                        *replaced.entry((idx, ci)).or_default() += n;
                    }
                    continue;
                }
                for rec in live_records(&page) {
                    let row = Self::decode_row(&mut self.pages, (idx, &self.tables[idx]), &mut rec.into(), &mut report, &mut xml);
                    report.rows += 1;
                    f(idx, row)?;
                }
            }
        }
        let label = |ti: usize, ci: usize| {
            let t = &self.tables[ti];
            format!("column {}.{}.{}", t.schema, t.name, t.columns[ci].name)
        };
        for ((ti, ci), n) in xml {
            report.notes.push(format!(
                "{}: {n} xml value(s) imported as raw bytes, not as text (they are in SQL Server's binary XML format)",
                label(ti, ci)
            ));
        }
        for ((ti, ci), n) in replaced {
            report.notes.push(format!("{}: {n} value(s) with an unpaired UTF-16 surrogate, imported with U+FFFD in its place", label(ti, ci)));
        }
        for ((ti, ci, why), n) in &report.lost {
            report.notes.push(format!("{}: {n} value(s) imported as NULL ({why})", label(*ti, *ci)));
        }
        Ok(report)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn no_pages() -> Pages {
        Pages { files: Vec::new(), cache: None }
    }

    #[test]
    fn alloc_key_splits_auid_like_the_page_header() {
        // auid 0x0100_0000_0000_4F00 -> obj_id 0x4F = 79, index_id 256
        assert_eq!(alloc_key(0x0100_0000_004F_0000), (79, 256));
    }

    #[test]
    fn null_bitmap_is_one_based() {
        let rec = RawRecord { fixed: vec![], ncols: 8, null_bitmap: vec![0b0000_0101], var: vec![] };
        assert!(rec.is_null(1));
        assert!(!rec.is_null(2));
        assert!(rec.is_null(3));
        assert!(!rec.is_null(0));
        assert!(!rec.is_null(99));
    }

    /// `status2` values and names seen in SQL Server 2025; the last case is what every database has.
    #[test]
    fn only_a_database_with_a_ledger_chain_is_refused() {
        let object = |kind: &[u8; 2], schema: u8, name: &str, status2: u32| {
            let mut fixed = vec![0u8; 44];
            (fixed[0], fixed[4]) = (7, schema);
            fixed[13..15].copy_from_slice(kind);
            fixed[40..].copy_from_slice(&status2.to_le_bytes());
            let name = name.encode_utf16().flat_map(u16::to_le_bytes).collect();
            [RawRecord { fixed, ncols: 12, null_bitmap: vec![0; 2], var: vec![(false, name)] }]
        };
        let rowset = |rows: u8| {
            let mut fixed = vec![0u8; 51];
            (fixed[9], fixed[27]) = (7, rows);
            [RawRecord { fixed, ncols: 17, null_bitmap: vec![0; 3], var: vec![] }]
        };
        assert!(uses_ledger(&object(b"U ", 1, "lu", 0x4_0000), &[]));
        assert!(uses_ledger(&object(b"U ", 1, "la", 0x8_0000), &[]));
        assert!(uses_ledger(&object(b"U ", 1, "MSSQL_DroppedLedgerTable_a_6B94", 0), &[]));
        assert!(!uses_ledger(&object(b"U ", 1, "normal", 0), &rowset(9)));
        assert!(uses_ledger(&object(b"IT", 4, "db_ledger_transactions", 0), &rowset(3)));
        assert!(!uses_ledger(&object(b"IT", 4, "db_ledger_transactions", 0), &rowset(0)));
    }

    fn col(name: &str, xtype: u8, len: i16, offset: i16, null_bit: u16, bit_pos: u8) -> MdfColumn {
        MdfColumn {
            name: name.into(),
            column_id: null_bit as u32,
            type_name: mdf_types::type_name(xtype, len, 10, 0).unwrap(),
            nullable: true,
            identity: None,
            xtype,
            max_length: len,
            precision: 10,
            scale: 0,
            code_page: if xtype == 167 { 1252 } else { 0 },
            collation: None,
            offset,
            null_bit,
            bit_pos,
            computed: None,
            sparse: None,
            added_default: None,
            alias: None,
        }
    }

    fn table(columns: Vec<MdfColumn>) -> MdfTableInfo {
        MdfTableInfo { object_id: 1, schema: "dbo".into(), name: "t".into(), columns, rows: 0 }
    }

    #[test]
    fn decode_row_reads_fixed_bit_and_var_columns() {
        let t = table(vec![
            col("id", 56, 4, 4, 1, 0),      // int at record offset 4
            col("flag", 104, 1, 8, 2, 1),   // bit, second bit of the byte at offset 8
            col("nome", 167, 10, -1, 3, 0), // first variable column
            col("vazio", 56, 4, 12, 4, 0),  // NULL via bitmap
            col("fim", 167, 10, -2, 5, 0),  // empty: left out of the offset array
            col("nova", 56, 4, 16, 6, 0),   // added after the record was written
        ]);
        let mut fixed = Vec::new();
        fixed.extend_from_slice(&7i32.to_le_bytes()); // offset 4
        fixed.push(0b0000_0010); // offset 8: bit 1 set
        fixed.extend_from_slice(&[0, 0, 0]); // padding up to offset 12
        fixed.extend_from_slice(&0i32.to_le_bytes());
        let mut rec = RawRecord {
            fixed,
            ncols: 5,
            null_bitmap: vec![0b0000_1000], // column 4 is NULL
            var: vec![(false, b"abc".to_vec())],
        };
        let mut report = ScanReport::default();
        let row = MdfReader::decode_row(&mut no_pages(), (0, &t), &mut rec, &mut report, &mut BTreeMap::new());
        assert_eq!(row[0], SqlValue::I32(7));
        assert_eq!(row[1], SqlValue::Bool(true));
        assert_eq!(row[2], SqlValue::String("abc".into()));
        assert_eq!(row[3], SqlValue::Null);
        assert_eq!(row[4], SqlValue::String(String::new()));
        assert_eq!(row[5], SqlValue::Null);
        assert_eq!(report.unsupported_values, 0);
    }

    #[test]
    fn unreachable_out_of_row_value_becomes_null_and_is_counted() {
        let t = table(vec![col("texto", 167, -1, -1, 1, 0)]);
        let mut ptr = vec![0u8; 24];
        ptr[0] = 2; // row-overflow pointer to a page that does not exist
        let mut rec = RawRecord { fixed: vec![], ncols: 1, null_bitmap: vec![0], var: vec![(true, ptr)] };
        let mut report = ScanReport::default();
        let row = MdfReader::decode_row(&mut no_pages(), (0, &t), &mut rec, &mut report, &mut BTreeMap::new());
        assert_eq!(row[0], SqlValue::Null);
        assert_eq!(report.unsupported_values, 1);
        assert_eq!(report.lost.keys().next().map(|k| (k.0, k.1)), Some((0, 0)));
    }

    /// Record of a SQL Server 2019 table with sparse columns 7 (int), 8 (bit) and 10 (decimal).
    #[test]
    fn sparse_vector_gives_each_column_its_bytes() {
        let v = [5, 0, 3, 0, 7, 0, 8, 0, 10, 0, 0x14, 0, 0x15, 0, 0x1A, 0, 0x4D, 0, 0, 0, 1, 1, 0x7D, 0, 0, 0];
        assert_eq!(sparse_value(&v, 7), Some((false, &[0x4D, 0, 0, 0][..])));
        assert_eq!(sparse_value(&v, 8), Some((false, &[1][..])));
        assert_eq!(sparse_value(&v, 10), Some((false, &[1, 0x7D, 0, 0, 0][..])));
        assert_eq!(sparse_value(&v, 9), None);
        assert_eq!(sparse_value(&v[..12], 10), None);
        // `t(s int sparse, a varchar(5), k int primary key)`: column 1 is number 2 in the record
        let mut s = col("s", 56, 4, 0, 0, 0);
        (s.column_id, s.sparse) = (1, Some(2));
        let mut rec = RawRecord { fixed: vec![], ncols: 2, null_bitmap: vec![0], var: vec![(true, vec![5, 0, 1, 0, 2, 0, 12, 0, 17, 0, 0, 0])] };
        let row = MdfReader::decode_row(&mut no_pages(), (0, &table(vec![s])), &mut rec, &mut ScanReport::default(), &mut BTreeMap::new());
        assert_eq!(row, [SqlValue::I32(17)]);
    }

    #[test]
    fn column_added_later_takes_the_default_kept_in_the_catalog() {
        let mut c = col("nova", 56, 4, 8, 2, 0);
        c.nullable = false;
        let read = |c: &MdfColumn| {
            let mut rec = RawRecord { fixed: vec![0; 4], ncols: 1, null_bitmap: vec![0], var: vec![] };
            let mut report = ScanReport::default();
            let row = MdfReader::decode_row(&mut no_pages(), (0, &table(vec![c.clone()])), &mut rec, &mut report, &mut BTreeMap::new());
            (row[0].clone(), report.unsupported_values)
        };
        assert_eq!(read(&c), (SqlValue::Null, 1));
        c.added_default = Some(SqlValue::I32(42));
        assert_eq!(read(&c), (SqlValue::I32(42), 0));
    }

    #[test]
    fn forwarded_record_drops_its_back_pointer() {
        let var = |cx: bool, n: usize| crate::sql_page::SqlVarColumn { index: 0, end_offset: 0, is_complex: cx, bytes: vec![0; n] };
        let rec = SqlDataRecord {
            slot_index: 0,
            page_offset: 96,
            status_a: 0x32,
            status_b: 0,
            record_type: SqlRecordType::Forwarded,
            fixed_len: 4,
            fixed_data: vec![],
            col_count: 2,
            null_bitmap: vec![0],
            var_col_count: 2,
            var_columns: vec![var(false, 3), var(true, 10)],
            has_versioning_tag: false,
        };
        let mut primary = rec.clone();
        primary.record_type = SqlRecordType::Primary;
        assert_eq!(RawRecord::from(rec).var.len(), 1);
        assert_eq!(RawRecord::from(primary).var.len(), 2);
    }

    /// Bytes captured from `syscolpars` of a SQL Server 2019 database, next to `sys.identity_columns`.
    #[test]
    fn identity_state_matches_sys_identity_columns() {
        let hex = |s: &str| -> Vec<u8> { (0..s.len() / 2).map(|i| u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).unwrap()).collect() };
        let id = |s: &str| parse_identity(&hex(s)).map(|i| (i.seed, i.increment, i.last, i.generated));
        assert_eq!(id("07020300"), Some((3, 2, 7, true)));
        assert_eq!(id("92fffbff9cff00"), Some((-100, -5, -110, true)));
        assert_eq!(id("09000400090001"), Some((9, 4, 9, false)));
        assert_eq!(id("f4010000010000000100000000"), Some((1, 1, 500, true)));
        assert_eq!(
            id("fae58ee7fdfffffffdffffffffffffff00e68ee7fdffffff00"),
            Some((-9_000_000_000, -3, -9_000_000_006, true))
        );
        assert_eq!(
            id("091200010ef2052a01000000000000000000000005120001070000000000000000000000000000000912000100f2052a01000000000000000000000000"),
            Some((5_000_000_000, 7, 5_000_000_014, true))
        );
        assert_eq!(id("0102"), None);
    }

    /// `DBCC CHECKPRIMARYFILE` data of a real `.mdf` in `$CASSQL_MDF_FIXTURES` (ignored by default).
    #[test]
    #[ignore]
    fn probe_real_mdf_reads_name_version_collation_and_files() {
        let Ok(dir) = std::env::var("CASSQL_MDF_FIXTURES") else {
            return;
        };
        let p = MdfReader::probe(&Path::new(&dir).join("NG_Fiscal.mdf")).unwrap();
        assert_eq!((p.db_name.as_str(), p.db_version, p.collation_id), ("NG_Fiscal", 896, 872468488));
        let got: Vec<_> = p.files.iter().map(|f| (f.status & 0x40 != 0, f.file_id, f.name.as_str())).collect();
        assert_eq!(got, vec![(false, 1, "NG_Fiscal"), (true, 2, "NG_Fiscal_log")]);
        assert!(p.files[1].filename.ends_with("NG_Fiscal_log.ldf"), "{}", p.files[1].filename);
    }

    #[test]
    fn probe_rejects_a_non_mdf_file() {
        let f = std::env::temp_dir().join(format!("cassql_not_mdf_{}.bin", std::process::id()));
        std::fs::write(&f, vec![0u8; 12 * SQL_PAGE_SIZE]).unwrap();
        assert!(MdfReader::probe(&f).is_err());
        let _ = std::fs::remove_file(&f);
    }

    /// Reads the real `.mdf` files in `$CASSQL_MDF_FIXTURES` (ignored by default).
    #[test]
    #[ignore]
    fn report_real_mdf_tables() {
        let Ok(dir) = std::env::var("CASSQL_MDF_FIXTURES") else {
            return;
        };
        let path = Path::new(&dir).join("NG_Custom.mdf");
        let mut r = MdfReader::open_path(&path).unwrap();
        assert_eq!(r.db_name(), "NG_Custom");
        assert_eq!(r.db_version(), 896);
        let names: Vec<String> = r.tables().iter().map(|t| t.name.clone()).collect();
        assert_eq!(
            names,
            vec![
                "gen_flh_sincronizacaomponto".to_string(),
                "gen_flh_sincronizacaompontoitens".to_string(),
            ]
        );
        let t = r.tables()[0].clone();
        assert_eq!(
            t.columns.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(),
            vec![
                "idsincronizacaomponto",
                "codigosincronizacaomponto",
                "descricao",
                "idusuariolog",
                "datahoralog",
            ]
        );
        let mut rows = Vec::new();
        let rep = r.scan_table(&t, &mut |row| {
            rows.push(row);
            Ok(())
        })
        .unwrap();
        assert_eq!(rep.rows, 5);
        let descr: Vec<String> = rows
            .iter()
            .map(|r| match &r[2] {
                SqlValue::String(s) => s.clone(),
                other => panic!("expected string, got {other:?}"),
            })
            .collect();
        assert_eq!(descr[0], "Centro de Custo");
        assert_eq!(descr[1], "Departamento");
    }
}
