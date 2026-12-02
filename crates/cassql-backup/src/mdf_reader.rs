//! Native reader for real Microsoft SQL Server `.mdf` data files (`CREATE DATABASE ... FOR ATTACH`).
//!
//! Reads the on-disk system catalog (`sysschobjs`, `syscolpars`, `sysrowsets`, `sysallocunits`,
//! `sysrscols`) by following the clustered page chains, then streams user rows in a single
//! sequential pass over the file, routing each page to its table by the page header's
//! `(obj_id, index_id)` pair, which holds the owning allocation unit id. The `.ldf` is not read.

use crate::mdf_types;
use crate::sql_page::{SqlPage, SqlRecordType, SQL_PAGE_HEADER_SIZE, SQL_PAGE_SIZE};
use cassql_core::{CasError, CasResult};
use cassql_types::SqlValue;
use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

const OBJ_SYSFILES1: u32 = 8;
const OBJ_SYSRSCOLS: u32 = 3;
const OBJ_SYSROWSETS: u32 = 5;
const OBJ_SYSALLOCUNITS: u32 = 7;
const OBJ_SYSSCHOBJS: u32 = 34;
const OBJ_SYSCOLPARS: u32 = 41;
/// Pages scanned from the start of the file when looking for the catalog chain heads. The system
/// catalog is allocated when the database is created, so it lives in the first extents.
const CATALOG_WINDOW_PAGES: u64 = 65_536;
const CHUNK_PAGES: usize = 1024;
/// A PFS page tracks this many pages; the first one is page 1 and covers pages 0..8087.
const PFS_INTERVAL: u64 = 8088;
/// Offset of the per-page byte array inside a PFS page.
const PFS_BODY: usize = 100;
/// `PFS` byte bit set while the page belongs to an allocation unit.
const PFS_ALLOCATED: u8 = 0x40;

/// One physical column of a user table, with the record layout needed to decode it.
#[derive(Debug, Clone)]
pub struct MdfColumn {
    pub name: String,
    /// `column_id` of `sys.columns`: the logical order the table was declared in.
    pub column_id: u32,
    pub type_name: String,
    pub nullable: bool,
    pub is_identity: bool,
    pub xtype: u8,
    pub max_length: i16,
    pub precision: u8,
    pub scale: u8,
    /// Absolute offset in the record for a fixed column, or `-ordinal` for a variable column.
    pub offset: i16,
    /// 1-based position in the record's null bitmap (0 = not nullable in the physical layout).
    pub null_bit: u16,
    /// Bit position inside the byte at `offset`, for `bit` columns packed together.
    pub bit_pos: u8,
}

#[derive(Debug, Clone)]
pub struct MdfTableInfo {
    pub object_id: u32,
    pub schema: String,
    pub name: String,
    pub columns: Vec<MdfColumn>,
}

#[derive(Debug, Clone, Default)]
pub struct ScanReport {
    pub rows: u64,
    /// Values that could not be decoded (out-of-row LOB, row overflow, bad layout) and were
    /// imported as NULL.
    pub unsupported_values: u64,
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

pub struct MdfReader {
    file: File,
    page_count: u64,
    db_name: String,
    db_version: u16,
    tables: Vec<MdfTableInfo>,
    /// `(obj_id, index_id)` of a data page -> index into `tables`.
    page_owner: HashMap<(u32, u16), usize>,
    /// One `PFS` byte per page: a page whose `PFS_ALLOCATED` bit is clear was deallocated and
    /// still holds the records of its former owner, so it must not be read.
    pfs: Vec<u8>,
}

struct RawRecord {
    fixed: Vec<u8>,
    null_bitmap: Vec<u8>,
    var: Vec<(bool, Vec<u8>)>,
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

fn u16le(b: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([b[off], b[off + 1]])
}

/// Rows of a leaf data page. A slot pointing at or past `free_data` is stale (left behind when
/// rows were removed), and ghost/forwarding records carry no row of their own.
fn live_records(page: &SqlPage) -> Vec<crate::sql_page::SqlDataRecord> {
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

fn u32le(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

fn u64le(b: &[u8], off: usize) -> u64 {
    let mut v = [0u8; 8];
    v.copy_from_slice(&b[off..off + 8]);
    u64::from_le_bytes(v)
}

fn utf16(b: &[u8]) -> String {
    let units: Vec<u16> = b.as_chunks::<2>().0.iter().map(|c| u16le(c, 0)).collect();
    String::from_utf16_lossy(&units)
}

/// The page header keeps bits 16..48 of the allocation unit id in `obj_id` and bits 48..64 in
/// `index_id`; this is the key used to route a data page back to its table.
fn alloc_key(auid: u64) -> (u32, u16) {
    (((auid >> 16) & 0xFFFF_FFFF) as u32, (auid >> 48) as u16)
}

impl MdfReader {
    /// Opens the primary data file read-only. Extra files (secondary `.ndf`, the `.ldf`) are
    /// ignored: only the primary file is needed for the catalog and the in-row data.
    pub fn open(files: &[String]) -> CasResult<Self> {
        let primary = files.first().ok_or_else(|| {
            CasError::Invalid("FOR ATTACH requires at least one FILENAME".into())
        })?;
        Self::open_path(Path::new(primary))
    }

    pub fn open_path(path: &Path) -> CasResult<Self> {
        let file = File::open(path)?;
        let len = file.metadata()?.len();
        if len < 10 * SQL_PAGE_SIZE as u64 {
            return Err(CasError::Invalid(format!(
                "'{}' is too small to be a SQL Server data file",
                path.display()
            )));
        }
        let mut me = Self {
            file,
            page_count: len / SQL_PAGE_SIZE as u64,
            db_name: String::new(),
            db_version: 0,
            tables: Vec::new(),
            page_owner: HashMap::new(),
            pfs: Vec::new(),
        };
        me.read_boot()?;
        me.read_pfs()?;
        me.read_catalog()?;
        Ok(me)
    }

    /// Boot page + `sysfiles1` only: cheap enough for the SSMS "Attach" dialog on files of any size.
    pub fn probe(path: &Path) -> CasResult<MdfProbe> {
        let file = File::open(path)?;
        let len = file.metadata()?.len();
        if len < 10 * SQL_PAGE_SIZE as u64 {
            return Err(CasError::Invalid(format!(
                "'{}' is too small to be a SQL Server data file",
                path.display()
            )));
        }
        let mut me = Self {
            file,
            page_count: len / SQL_PAGE_SIZE as u64,
            db_name: String::new(),
            db_version: 0,
            tables: Vec::new(),
            page_owner: HashMap::new(),
            pfs: Vec::new(),
        };
        me.read_boot()?;
        let boot = me.read_page(9)?.ok_or_else(|| CasError::Invalid("missing boot page".into()))?;
        // dbi_collation follows the fixed DBINFO fields (offset 388 from the start of DBINFO).
        let dbi = boot.slot_offsets.first().copied().unwrap_or(SQL_PAGE_HEADER_SIZE as u16) as usize + 4;
        let collation_id = boot.raw.get(dbi + 388..dbi + 392).map_or(0, |b| u32le(b, 0));
        let mut files = Vec::new();
        for r in me.system_records(OBJ_SYSFILES1)? {
            // status int, fileid smallint, name nchar(128), filename nchar(260)
            if r.fixed.len() < 782 {
                continue;
            }
            let text = |b: &[u8]| utf16(b).trim_end_matches(['\0', ' ']).to_string();
            files.push(MdfFileEntry {
                status: u32le(&r.fixed, 0) as i32,
                file_id: u16le(&r.fixed, 4) as i16,
                name: text(&r.fixed[6..262]),
                filename: text(&r.fixed[262..782]),
            });
        }
        files.sort_by_key(|f| f.file_id);
        Ok(MdfProbe { db_name: me.db_name, db_version: me.db_version, collation_id, files })
    }

    pub fn db_name(&self) -> &str {
        &self.db_name
    }

    pub fn db_version(&self) -> u16 {
        self.db_version
    }

    pub fn tables(&self) -> &[MdfTableInfo] {
        &self.tables
    }

    fn read_page(&mut self, page_id: u64) -> CasResult<Option<SqlPage>> {
        if page_id >= self.page_count {
            return Ok(None);
        }
        let mut buf = vec![0u8; SQL_PAGE_SIZE];
        self.file
            .seek(SeekFrom::Start(page_id * SQL_PAGE_SIZE as u64))?;
        self.file.read_exact(&mut buf)?;
        Ok(SqlPage::decode(&buf).ok())
    }

    fn read_boot(&mut self) -> CasResult<()> {
        let page = self
            .read_page(9)?
            .ok_or_else(|| CasError::Invalid("missing boot page".into()))?;
        let info = crate::sql_page::BootPageInfo::decode_from_page(&page).map_err(|e| {
            CasError::Invalid(format!("not a SQL Server data file (boot page): {e}"))
        })?;
        self.db_name = info.db_name;
        self.db_version = info.db_version;
        Ok(())
    }

    /// Reads every PFS page into one byte per file page.
    fn read_pfs(&mut self) -> CasResult<()> {
        let mut pfs = vec![0u8; self.page_count as usize];
        let mut buf = vec![0u8; SQL_PAGE_SIZE];
        let mut pfs_page = 1u64;
        while pfs_page < self.page_count {
            self.file
                .seek(SeekFrom::Start(pfs_page * SQL_PAGE_SIZE as u64))?;
            self.file.read_exact(&mut buf)?;
            if buf[1] != 11 {
                return Err(CasError::Invalid(format!(
                    "expected a PFS page at page {pfs_page}, found page type {}",
                    buf[1]
                )));
            }
            // The first PFS page covers pages 0..8087; later ones start at their own page.
            let first = if pfs_page == 1 { 0 } else { pfs_page };
            for k in 0..PFS_INTERVAL {
                let page_id = first + k;
                let off = PFS_BODY + k as usize;
                if page_id >= self.page_count || off >= SQL_PAGE_SIZE {
                    break;
                }
                pfs[page_id as usize] = buf[off];
            }
            pfs_page = if pfs_page == 1 {
                PFS_INTERVAL
            } else {
                pfs_page + PFS_INTERVAL
            };
        }
        self.pfs = pfs;
        Ok(())
    }

    fn is_allocated(&self, page_id: u64) -> bool {
        self.pfs
            .get(page_id as usize)
            .is_some_and(|b| b & PFS_ALLOCATED != 0)
    }

    /// Records of a clustered system table, found by its chain head in the first extents and then
    /// followed page by page (the chain may run anywhere in the file).
    fn system_records(&mut self, obj_id: u32) -> CasResult<Vec<RawRecord>> {
        let window = self.page_count.min(CATALOG_WINDOW_PAGES);
        let mut head = None;
        let mut chunk = vec![0u8; CHUNK_PAGES * SQL_PAGE_SIZE];
        let mut page_id = 0u64;
        'outer: while page_id < window {
            let pages = (window - page_id).min(CHUNK_PAGES as u64) as usize;
            self.file
                .seek(SeekFrom::Start(page_id * SQL_PAGE_SIZE as u64))?;
            self.file.read_exact(&mut chunk[..pages * SQL_PAGE_SIZE])?;
            for i in 0..pages {
                let h = &chunk[i * SQL_PAGE_SIZE..];
                // page type 1 = data, level 0 = leaf, prev_page_id 0 = head of the chain
                if h[1] == 1 && h[3] == 0 && u32le(h, 24) == obj_id && u32le(h, 8) == 0 {
                    head = Some(page_id + i as u64);
                    break 'outer;
                }
            }
            page_id += pages as u64;
        }
        let mut out = Vec::new();
        let mut next = head;
        let mut seen = 0u64;
        while let Some(pid) = next {
            let Some(page) = self.read_page(pid)? else { break };
            if page.header.obj_id != obj_id || page.header.level != 0 {
                break;
            }
            for rec in page.decode_records() {
                if rec.record_type != SqlRecordType::Primary {
                    continue;
                }
                out.push(RawRecord {
                    fixed: rec.fixed_data,
                    null_bitmap: rec.null_bitmap,
                    var: rec
                        .var_columns
                        .into_iter()
                        .map(|c| (c.is_complex, c.bytes))
                        .collect(),
                });
            }
            seen += 1;
            if seen > self.page_count {
                break; // corrupt chain loop
            }
            next = match page.header.next_page_id {
                0 => None,
                p => Some(p as u64),
            };
        }
        Ok(out)
    }

    fn read_catalog(&mut self) -> CasResult<()> {
        // sysschobjs: user tables (type 'U ').
        let mut names: HashMap<u32, String> = HashMap::new();
        for r in self.system_records(OBJ_SYSSCHOBJS)? {
            if r.fixed.len() < 22 || r.var.is_empty() {
                continue;
            }
            if &r.fixed[13..15] == b"U " {
                names.insert(u32le(&r.fixed, 0), utf16(&r.var[0].1));
            }
        }

        // sysrowsets: heap/clustered rowset of each table.
        let mut rowset_of: HashMap<u64, u32> = HashMap::new();
        for r in self.system_records(OBJ_SYSROWSETS)? {
            if r.fixed.len() < 17 {
                continue;
            }
            let (rowset, major, minor) = (u64le(&r.fixed, 0), u32le(&r.fixed, 9), u32le(&r.fixed, 13));
            if minor <= 1 && names.contains_key(&major) {
                rowset_of.insert(rowset, major);
            }
        }

        // sysallocunits: in-row data allocation unit of each rowset.
        let mut alloc_of: HashMap<u32, u64> = HashMap::new();
        for r in self.system_records(OBJ_SYSALLOCUNITS)? {
            if r.fixed.len() < 17 {
                continue;
            }
            let (auid, kind, owner) = (u64le(&r.fixed, 0), r.fixed[8], u64le(&r.fixed, 9));
            if kind == 1 {
                if let Some(&obj) = rowset_of.get(&owner) {
                    alloc_of.insert(obj, auid);
                }
            }
        }

        // sysrscols: physical record layout, per rowset column.
        let mut layout: HashMap<(u64, u32), (i16, u16, u8)> = HashMap::new();
        for r in self.system_records(OBJ_SYSRSCOLS)? {
            if r.fixed.len() < 50 {
                continue;
            }
            let rowset = u64le(&r.fixed, 0);
            if !rowset_of.contains_key(&rowset) {
                continue;
            }
            let col = u32le(&r.fixed, 12);
            let offset = u16le(&r.fixed, 40) as i16;
            let null_bit = u16le(&r.fixed, 44);
            let bit_pos = r.fixed[48];
            layout.insert((rowset, col), (offset, null_bit, bit_pos));
        }
        let rowset_by_obj: HashMap<u32, u64> =
            rowset_of.iter().map(|(rs, obj)| (*obj, *rs)).collect();

        // syscolpars: column names and types (number == 0 selects table columns).
        let mut cols: HashMap<u32, Vec<MdfColumn>> = HashMap::new();
        for r in self.system_records(OBJ_SYSCOLPARS)? {
            if r.fixed.len() < 27 || r.var.is_empty() {
                continue;
            }
            let obj = u32le(&r.fixed, 0);
            if u16le(&r.fixed, 4) != 0 || !names.contains_key(&obj) {
                continue;
            }
            let colid = u32le(&r.fixed, 6);
            let xtype = r.fixed[10];
            let max_length = u16le(&r.fixed, 15) as i16;
            let (precision, scale) = (r.fixed[17], r.fixed[18]);
            let status = u32le(&r.fixed, 23);
            let Some(type_name) = mdf_types::type_name(xtype, max_length, precision, scale) else {
                continue;
            };
            let Some(&rowset) = rowset_by_obj.get(&obj) else {
                continue;
            };
            // A column with no physical slot (non-persisted computed, dropped) is not imported.
            let Some(&(offset, null_bit, bit_pos)) = layout.get(&(rowset, colid)) else {
                continue;
            };
            cols.entry(obj).or_default().push(MdfColumn {
                name: utf16(&r.var[0].1),
                column_id: colid,
                type_name,
                nullable: status & 1 == 0,
                is_identity: status & 4 != 0,
                xtype,
                max_length,
                precision,
                scale,
                offset,
                null_bit,
                bit_pos,
            });
        }

        let mut tables: Vec<MdfTableInfo> = Vec::new();
        for (obj, name) in names {
            let Some(mut columns) = cols.remove(&obj) else {
                continue;
            };
            columns.sort_by_key(|c| c.column_id);
            tables.push(MdfTableInfo {
                object_id: obj,
                schema: "dbo".to_string(),
                name,
                columns,
            });
        }
        tables.sort_by(|a, b| a.name.cmp(&b.name));
        for (idx, t) in tables.iter().enumerate() {
            if let Some(&auid) = alloc_of.get(&t.object_id) {
                self.page_owner.insert(alloc_key(auid), idx);
            }
        }
        self.tables = tables;
        Ok(())
    }

    fn decode_row(t: &MdfTableInfo, rec: &RawRecord, report: &mut ScanReport) -> Vec<SqlValue> {
        let mut row = Vec::with_capacity(t.columns.len());
        for c in &t.columns {
            if rec.is_null(c.null_bit) {
                row.push(SqlValue::Null);
                continue;
            }
            let bytes: Option<&[u8]> = if c.offset > 0 {
                // `offset` counts from the start of the record; `fixed` starts after its 4-byte header.
                let start = (c.offset as usize).saturating_sub(4);
                let len = if c.xtype == 104 { 1 } else { c.max_length.max(0) as usize };
                rec.fixed.get(start..start + len)
            } else if c.offset < 0 {
                match rec.var.get((-c.offset - 1) as usize) {
                    // Out-of-row LOB / row-overflow pointer: the value lives outside this record.
                    Some((true, _)) => {
                        report.unsupported_values += 1;
                        None
                    }
                    Some((false, b)) => Some(b.as_slice()),
                    None => None,
                }
            } else {
                None
            };
            let Some(bytes) = bytes else {
                row.push(SqlValue::Null);
                continue;
            };
            let value = if c.xtype == 104 {
                SqlValue::Bool(bytes[0] & (1u8 << c.bit_pos) != 0)
            } else {
                match mdf_types::decode_value(c.xtype, c.precision, c.scale, bytes) {
                    Ok(v) => v,
                    Err(_) => {
                        report.unsupported_values += 1;
                        SqlValue::Null
                    }
                }
            };
            row.push(value);
        }
        row
    }

    /// Streams every user row of the file in one sequential pass, calling `f` with the index into
    /// [`MdfReader::tables`] and the decoded row. Memory use is one chunk of pages, so files of any
    /// size can be attached.
    pub fn scan_all(
        &mut self,
        f: &mut dyn FnMut(usize, Vec<SqlValue>) -> CasResult<()>,
    ) -> CasResult<ScanReport> {
        let mut report = ScanReport::default();
        let mut chunk = vec![0u8; CHUNK_PAGES * SQL_PAGE_SIZE];
        let mut page_id = 0u64;
        self.file.seek(SeekFrom::Start(0))?;
        while page_id < self.page_count {
            let pages = (self.page_count - page_id).min(CHUNK_PAGES as u64) as usize;
            self.file
                .seek(SeekFrom::Start(page_id * SQL_PAGE_SIZE as u64))?;
            self.file.read_exact(&mut chunk[..pages * SQL_PAGE_SIZE])?;
            for i in 0..pages {
                let raw = &chunk[i * SQL_PAGE_SIZE..(i + 1) * SQL_PAGE_SIZE];
                if raw[1] != 1 || raw[3] != 0 {
                    continue; // not a leaf data page
                }
                let Some(&table_idx) = self.page_owner.get(&(u32le(raw, 24), u16le(raw, 6))) else {
                    continue;
                };
                if !self.is_allocated(page_id + i as u64) {
                    continue; // deallocated page still holding its former owner's records
                }
                let Ok(page) = SqlPage::decode(raw) else {
                    report.notes.push(format!("skipped unreadable page {}", page_id + i as u64));
                    continue;
                };
                let t = &self.tables[table_idx];
                for rec in live_records(&page) {
                    let rec = RawRecord {
                        fixed: rec.fixed_data,
                        null_bitmap: rec.null_bitmap,
                        var: rec
                            .var_columns
                            .into_iter()
                            .map(|c| (c.is_complex, c.bytes))
                            .collect(),
                    };
                    let row = Self::decode_row(t, &rec, &mut report);
                    report.rows += 1;
                    f(table_idx, row)?;
                }
            }
            page_id += pages as u64;
        }
        if report.unsupported_values > 0 {
            report.notes.push(format!(
                "{} value(s) stored outside the row (LOB/overflow) were imported as NULL",
                report.unsupported_values
            ));
        }
        Ok(report)
    }

    /// Reads a single table. Convenience for tests and small files: prefer [`MdfReader::scan_all`],
    /// which reads the file once for every table.
    pub fn scan_table(
        &mut self,
        table: &MdfTableInfo,
        f: &mut dyn FnMut(Vec<SqlValue>) -> CasResult<()>,
    ) -> CasResult<ScanReport> {
        let wanted = table.object_id;
        let Some(idx) = self.tables.iter().position(|t| t.object_id == wanted) else {
            return Err(CasError::NotFound(format!("table '{}' not in file", table.name)));
        };
        let mut report = ScanReport::default();
        let only = self
            .page_owner
            .iter()
            .find(|(_, &i)| i == idx)
            .map(|(k, _)| *k);
        let Some(key) = only else { return Ok(report) };
        let mut page_id = 0u64;
        let mut buf = vec![0u8; SQL_PAGE_SIZE];
        while page_id < self.page_count {
            self.file
                .seek(SeekFrom::Start(page_id * SQL_PAGE_SIZE as u64))?;
            self.file.read_exact(&mut buf)?;
            page_id += 1;
            if buf[1] != 1 || buf[3] != 0 || (u32le(&buf, 24), u16le(&buf, 6)) != key {
                continue;
            }
            if !self.is_allocated(page_id - 1) {
                continue;
            }
            let Ok(page) = SqlPage::decode(&buf) else { continue };
            for rec in live_records(&page) {
                let rec = RawRecord {
                    fixed: rec.fixed_data,
                    null_bitmap: rec.null_bitmap,
                    var: rec
                        .var_columns
                        .into_iter()
                        .map(|c| (c.is_complex, c.bytes))
                        .collect(),
                };
                let row = Self::decode_row(&self.tables[idx], &rec, &mut report);
                report.rows += 1;
                f(row)?;
            }
        }
        Ok(report)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alloc_key_splits_auid_like_the_page_header() {
        // auid 0x0100_0000_0000_4F00 -> obj_id 0x4F = 79, index_id 256
        assert_eq!(alloc_key(0x0100_0000_004F_0000), (79, 256));
    }

    #[test]
    fn null_bitmap_is_one_based() {
        let rec = RawRecord {
            fixed: vec![],
            null_bitmap: vec![0b0000_0101],
            var: vec![],
        };
        assert!(rec.is_null(1));
        assert!(!rec.is_null(2));
        assert!(rec.is_null(3));
        assert!(!rec.is_null(0));
        assert!(!rec.is_null(99));
    }

    fn col(name: &str, xtype: u8, len: i16, offset: i16, null_bit: u16, bit_pos: u8) -> MdfColumn {
        MdfColumn {
            name: name.into(),
            column_id: null_bit as u32,
            type_name: mdf_types::type_name(xtype, len, 10, 0).unwrap(),
            nullable: true,
            is_identity: false,
            xtype,
            max_length: len,
            precision: 10,
            scale: 0,
            offset,
            null_bit,
            bit_pos,
        }
    }

    #[test]
    fn decode_row_reads_fixed_bit_and_var_columns() {
        let t = MdfTableInfo {
            object_id: 1,
            schema: "dbo".into(),
            name: "t".into(),
            columns: vec![
                col("id", 56, 4, 4, 1, 0),      // int at record offset 4
                col("flag", 104, 1, 8, 2, 1),   // bit, second bit of the byte at offset 8
                col("nome", 167, 10, -1, 3, 0), // first variable column
                col("vazio", 56, 4, 12, 4, 0),  // NULL via bitmap
            ],
        };
        let mut fixed = Vec::new();
        fixed.extend_from_slice(&7i32.to_le_bytes()); // offset 4
        fixed.push(0b0000_0010); // offset 8: bit 1 set
        fixed.extend_from_slice(&[0, 0, 0]); // padding up to offset 12
        fixed.extend_from_slice(&0i32.to_le_bytes());
        let rec = RawRecord {
            fixed,
            null_bitmap: vec![0b0000_1000], // column 4 is NULL
            var: vec![(false, b"abc".to_vec())],
        };
        let mut report = ScanReport::default();
        let row = MdfReader::decode_row(&t, &rec, &mut report);
        assert_eq!(row[0], SqlValue::I32(7));
        assert_eq!(row[1], SqlValue::Bool(true));
        assert_eq!(row[2], SqlValue::String("abc".into()));
        assert_eq!(row[3], SqlValue::Null);
        assert_eq!(report.unsupported_values, 0);
    }

    #[test]
    fn out_of_row_value_becomes_null_and_is_counted() {
        let t = MdfTableInfo {
            object_id: 1,
            schema: "dbo".into(),
            name: "t".into(),
            columns: vec![col("texto", 167, -1, -1, 1, 0)],
        };
        let rec = RawRecord {
            fixed: vec![],
            null_bitmap: vec![0],
            var: vec![(true, vec![0xAA; 24])],
        };
        let mut report = ScanReport::default();
        let row = MdfReader::decode_row(&t, &rec, &mut report);
        assert_eq!(row[0], SqlValue::Null);
        assert_eq!(report.unsupported_values, 1);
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
