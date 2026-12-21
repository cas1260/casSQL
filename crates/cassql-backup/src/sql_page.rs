//! Real SQL Server 8KB (8192-byte) Page & Record Binary Decoder.
//!
//! Parses exact Microsoft SQL Server on-disk 8192-byte pages:
//! - Exact 96-byte `PageHeader` (including 10-byte `PageLsn` and 32-bit `torn_bits` checksum)
//! - End-of-page reverse slot offset array (`slot_cnt` × `u16 LE`)
//! - Fixed-length + variable-length data record decoder (`statusA`, `statusB`, `fixed_len`,
//!   `col_count`, `null_bitmap`, `var_col_count`, `var_col_offsets`, variable column slices)
//! - Boot Page (Page 9, type 13) `DBINFO` metadata decoder
//! - File Header Page (Page 0, type 15) metadata decoder
//! - SQL Server 16-sector rotated-XOR page checksum computation & validation

use cassql_core::{CasError, CasResult};
use serde::{Deserialize, Serialize};
use std::fmt;

/// Exact SQL Server page size in bytes (8 KB).
pub const SQL_PAGE_SIZE: usize = 8192;
/// Exact SQL Server page header size in bytes.
pub const SQL_PAGE_HEADER_SIZE: usize = 96;

/// Page header `flag_bits` bit indicating checksum protection is enabled.
pub const PAGE_FLAG_CHECKSUM: u16 = 0x0200;
/// Page header `flag_bits` bit indicating torn-page detection is enabled.
pub const PAGE_FLAG_TORN_PAGE: u16 = 0x0100;

/// Known SQL Server page types (`m_type` at byte offset 1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SqlPageType {
    Data,       // 1
    Index,      // 2
    TextMix,    // 3
    TextTree,   // 4
    WorkFile,   // 6
    Sort,       // 7
    Gam,        // 8
    Sgam,       // 9
    Iam,        // 10
    Pfs,        // 11
    Boot,       // 13
    FileHeader, // 15
    DiffMap,    // 16
    MlMap,      // 17
    Unknown(u8),
}

impl SqlPageType {
    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Data,
            2 => Self::Index,
            3 => Self::TextMix,
            4 => Self::TextTree,
            6 => Self::WorkFile,
            7 => Self::Sort,
            8 => Self::Gam,
            9 => Self::Sgam,
            10 => Self::Iam,
            11 => Self::Pfs,
            13 => Self::Boot,
            15 => Self::FileHeader,
            16 => Self::DiffMap,
            17 => Self::MlMap,
            other => Self::Unknown(other),
        }
    }

    pub fn to_u8(self) -> u8 {
        match self {
            Self::Data => 1,
            Self::Index => 2,
            Self::TextMix => 3,
            Self::TextTree => 4,
            Self::WorkFile => 6,
            Self::Sort => 7,
            Self::Gam => 8,
            Self::Sgam => 9,
            Self::Iam => 10,
            Self::Pfs => 11,
            Self::Boot => 13,
            Self::FileHeader => 15,
            Self::DiffMap => 16,
            Self::MlMap => 17,
            Self::Unknown(v) => v,
        }
    }
}

/// 10-byte SQL Server Log Sequence Number (`VLF:Offset:Slot`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct PageLsn {
    pub vlf_seq: u32,
    pub block_offset: u32,
    pub slot: u16,
}

impl PageLsn {
    pub fn decode(buf: &[u8]) -> Self {
        Self {
            vlf_seq: read_u32_le(buf, 0),
            block_offset: read_u32_le(buf, 4),
            slot: read_u16_le(buf, 8),
        }
    }

    pub fn encode(&self, out: &mut [u8]) {
        out[0..4].copy_from_slice(&self.vlf_seq.to_le_bytes());
        out[4..8].copy_from_slice(&self.block_offset.to_le_bytes());
        out[8..10].copy_from_slice(&self.slot.to_le_bytes());
    }
}

impl fmt::Display for PageLsn {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{:08x}:{:08x}:{:04x}",
            self.vlf_seq, self.block_offset, self.slot
        )
    }
}

/// Exact 96-byte SQL Server `PageHeader`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SqlPageHeader {
    pub header_version: u8,
    pub page_type: SqlPageType,
    pub type_flag_bits: u8,
    pub level: u8,
    pub flag_bits: u16,
    pub index_id: u16,
    pub prev_page_id: u32,
    pub prev_file_id: u16,
    pub pminlen: u16,
    pub next_page_id: u32,
    pub next_file_id: u16,
    pub slot_cnt: u16,
    pub obj_id: u32,
    pub free_cnt: u16,
    pub free_data: u16,
    pub page_id: u32,
    pub file_id: u16,
    pub reserved_cnt: u16,
    pub lsn: PageLsn,
    pub xact_reserved: u16,
    pub xdes_id: u64,
    pub ghost_rec_cnt: u16,
    pub torn_bits: u32,
}

impl SqlPageHeader {
    /// Parse an exact 96-byte SQL Server page header.
    pub fn decode(buf: &[u8]) -> CasResult<Self> {
        if buf.len() < SQL_PAGE_HEADER_SIZE {
            return Err(CasError::Storage(format!(
                "truncated SQL Server page header: expected {} bytes, got {}",
                SQL_PAGE_HEADER_SIZE,
                buf.len()
            )));
        }
        let xdes_low = read_u32_le(buf, 52) as u64;
        let xdes_high = read_u16_le(buf, 56) as u64;
        let xdes_id = (xdes_high << 32) | xdes_low;

        Ok(Self {
            header_version: buf[0],
            page_type: SqlPageType::from_u8(buf[1]),
            type_flag_bits: buf[2],
            level: buf[3],
            flag_bits: read_u16_le(buf, 4),
            index_id: read_u16_le(buf, 6),
            prev_page_id: read_u32_le(buf, 8),
            prev_file_id: read_u16_le(buf, 12),
            pminlen: read_u16_le(buf, 14),
            next_page_id: read_u32_le(buf, 16),
            next_file_id: read_u16_le(buf, 20),
            slot_cnt: read_u16_le(buf, 22),
            obj_id: read_u32_le(buf, 24),
            free_cnt: read_u16_le(buf, 28),
            free_data: read_u16_le(buf, 30),
            page_id: read_u32_le(buf, 32),
            file_id: read_u16_le(buf, 36),
            reserved_cnt: read_u16_le(buf, 38),
            lsn: PageLsn::decode(&buf[40..50]),
            xact_reserved: read_u16_le(buf, 50),
            xdes_id,
            ghost_rec_cnt: read_u16_le(buf, 58),
            torn_bits: read_u32_le(buf, 60),
        })
    }

    /// Encode this header into the exact 96-byte SQL Server layout.
    pub fn encode(&self, out: &mut [u8]) {
        assert!(out.len() >= SQL_PAGE_HEADER_SIZE);
        out[0..96].fill(0);
        out[0] = self.header_version;
        out[1] = self.page_type.to_u8();
        out[2] = self.type_flag_bits;
        out[3] = self.level;
        out[4..6].copy_from_slice(&self.flag_bits.to_le_bytes());
        out[6..8].copy_from_slice(&self.index_id.to_le_bytes());
        out[8..12].copy_from_slice(&self.prev_page_id.to_le_bytes());
        out[12..14].copy_from_slice(&self.prev_file_id.to_le_bytes());
        out[14..16].copy_from_slice(&self.pminlen.to_le_bytes());
        out[16..20].copy_from_slice(&self.next_page_id.to_le_bytes());
        out[20..22].copy_from_slice(&self.next_file_id.to_le_bytes());
        out[22..24].copy_from_slice(&self.slot_cnt.to_le_bytes());
        out[24..28].copy_from_slice(&self.obj_id.to_le_bytes());
        out[28..30].copy_from_slice(&self.free_cnt.to_le_bytes());
        out[30..32].copy_from_slice(&self.free_data.to_le_bytes());
        out[32..36].copy_from_slice(&self.page_id.to_le_bytes());
        out[36..38].copy_from_slice(&self.file_id.to_le_bytes());
        out[38..40].copy_from_slice(&self.reserved_cnt.to_le_bytes());
        self.lsn.encode(&mut out[40..50]);
        out[50..52].copy_from_slice(&self.xact_reserved.to_le_bytes());
        out[52..56].copy_from_slice(&(self.xdes_id as u32).to_le_bytes());
        out[56..58].copy_from_slice(&((self.xdes_id >> 32) as u16).to_le_bytes());
        out[58..60].copy_from_slice(&self.ghost_rec_cnt.to_le_bytes());
        out[60..64].copy_from_slice(&self.torn_bits.to_le_bytes());
    }

    /// Basic structural sanity check for a real SQL Server page header.
    pub fn is_plausible(&self) -> bool {
        if self.header_version != 1 {
            return false;
        }
        let max_slots = (SQL_PAGE_SIZE - SQL_PAGE_HEADER_SIZE) / 2;
        if (self.slot_cnt as usize) > max_slots {
            return false;
        }
        if self.free_data != 0
            && ((self.free_data as usize) < SQL_PAGE_HEADER_SIZE
                || (self.free_data as usize) > SQL_PAGE_SIZE)
        {
            return false;
        }
        if (self.free_cnt as usize) > SQL_PAGE_SIZE {
            return false;
        }
        !matches!(self.page_type, SqlPageType::Unknown(_))
    }

    pub fn has_checksum(&self) -> bool {
        (self.flag_bits & PAGE_FLAG_CHECKSUM) != 0
    }
}

/// Record type decoded from bits 1..3 of `status_a`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SqlRecordType {
    Primary,        // 0
    Forwarded,      // 1
    ForwardingStub, // 2
    Index,          // 3
    BlobFragment,   // 4
    GhostIndex,     // 5
    GhostData,      // 6
    GhostVersion,   // 7
}

impl SqlRecordType {
    pub fn from_status_a(status_a: u8) -> Self {
        match (status_a >> 1) & 0x07 {
            0 => Self::Primary,
            1 => Self::Forwarded,
            2 => Self::ForwardingStub,
            3 => Self::Index,
            4 => Self::BlobFragment,
            5 => Self::GhostIndex,
            6 => Self::GhostData,
            _ => Self::GhostVersion,
        }
    }
}

/// A decoded SQL Server fixed + variable-length data record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SqlDataRecord {
    pub slot_index: usize,
    pub page_offset: u16,
    pub status_a: u8,
    pub status_b: u8,
    pub record_type: SqlRecordType,
    pub fixed_len: u16,
    pub fixed_data: Vec<u8>,
    pub col_count: u16,
    pub null_bitmap: Vec<u8>,
    pub var_col_count: u16,
    /// `(raw_offset_entry, is_complex_or_overflow, bytes)` for each variable-length column.
    pub var_columns: Vec<SqlVarColumn>,
    pub has_versioning_tag: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SqlVarColumn {
    pub index: usize,
    pub end_offset: u16,
    pub is_complex: bool,
    pub bytes: Vec<u8>,
}

impl SqlDataRecord {
    /// Returns true if the 0-based column index is marked NULL in the record's null bitmap.
    pub fn is_column_null(&self, col_idx: usize) -> bool {
        let byte_idx = col_idx / 8;
        let bit_idx = col_idx % 8;
        if byte_idx >= self.null_bitmap.len() {
            return false;
        }
        (self.null_bitmap[byte_idx] & (1u8 << bit_idx)) != 0
    }

    /// Parse a single SQL Server data record starting at `offset` inside an 8192-byte page.
    pub fn decode(page: &[u8], slot_index: usize, offset: u16, max_end: usize) -> CasResult<Self> {
        let start = offset as usize;
        if start < SQL_PAGE_HEADER_SIZE || start + 4 > max_end || max_end > page.len() {
            return Err(CasError::Storage(format!(
                "invalid SQL Server record offset {} (slot {})",
                offset, slot_index
            )));
        }
        let rec = &page[start..max_end];
        let status_a = rec[0];
        let record_type = SqlRecordType::from_status_a(status_a);
        // Index records (types 3 and 5) carry only the 1-byte status A: there is no status B
        // and no 2-byte fixed-length field; the fixed part (status byte included) is
        // `m_pminlen` bytes long, taken from the page header (bytes 14..16).
        let is_index_rec = matches!(record_type, SqlRecordType::Index | SqlRecordType::GhostIndex);
        let (status_b, fixed_len, data_start) = if is_index_rec {
            (0, read_u16_le(page, 14), 1)
        } else {
            (rec[1], read_u16_le(rec, 2), 4)
        };
        let has_null_bitmap = (status_a & 0x10) != 0;
        let has_var_cols = (status_a & 0x20) != 0;
        let has_versioning_tag = (status_a & 0x40) != 0;

        let fixed_end = (fixed_len as usize).max(data_start);
        if fixed_end > rec.len() {
            return Err(CasError::Storage(format!(
                "SQL Server record fixed_len {} exceeds available {} bytes (slot {})",
                fixed_len,
                rec.len(),
                slot_index
            )));
        }
        let fixed_data = rec[data_start..fixed_end].to_vec();

        let mut pos = fixed_end;
        let mut col_count = 0u16;
        let mut null_bitmap = Vec::new();
        if has_null_bitmap && pos + 2 <= rec.len() {
            col_count = read_u16_le(rec, pos);
            pos += 2;
            let bm_len = (col_count as usize).div_ceil(8);
            if pos + bm_len > rec.len() {
                return Err(CasError::Storage(format!(
                    "SQL Server record null bitmap ({} bytes) overflows page bounds (slot {})",
                    bm_len, slot_index
                )));
            }
            null_bitmap = rec[pos..pos + bm_len].to_vec();
            pos += bm_len;
        }

        let mut var_col_count = 0u16;
        let mut var_columns = Vec::new();
        if has_var_cols && pos + 2 <= rec.len() {
            var_col_count = read_u16_le(rec, pos);
            pos += 2;
            let offsets_bytes = (var_col_count as usize) * 2;
            if pos + offsets_bytes > rec.len() {
                return Err(CasError::Storage(format!(
                    "SQL Server record var_col_offsets ({} entries) overflow bounds (slot {})",
                    var_col_count, slot_index
                )));
            }
            let mut raw_offsets = Vec::with_capacity(var_col_count as usize);
            for i in 0..(var_col_count as usize) {
                raw_offsets.push(read_u16_le(rec, pos + i * 2));
            }
            pos += offsets_bytes;

            let mut var_start = pos;
            for (idx, &raw_off) in raw_offsets.iter().enumerate() {
                let is_complex = (raw_off & 0x8000) != 0;
                let end = (raw_off & 0x7FFF) as usize;
                if end < var_start || end > rec.len() {
                    return Err(CasError::Storage(format!(
                        "SQL Server record var column {} end offset {} invalid (start={}, max={})",
                        idx,
                        end,
                        var_start,
                        rec.len()
                    )));
                }
                var_columns.push(SqlVarColumn {
                    index: idx,
                    end_offset: end as u16,
                    is_complex,
                    bytes: rec[var_start..end].to_vec(),
                });
                var_start = end;
            }
        }

        Ok(Self {
            slot_index,
            page_offset: offset,
            status_a,
            status_b,
            record_type,
            fixed_len,
            fixed_data,
            col_count,
            null_bitmap,
            var_col_count,
            var_columns,
            has_versioning_tag,
        })
    }

    /// Encode a fixed + variable-length SQL Server primary data record for round-trip testing.
    pub fn encode_primary(
        fixed_data: &[u8],
        col_count: u16,
        null_cols: &[usize],
        var_cols: &[&[u8]],
    ) -> Vec<u8> {
        let mut status_a: u8 = 0x10; // Primary (0) + HasNullBitmap
        if !var_cols.is_empty() {
            status_a |= 0x20;
        }
        let fixed_len = (4 + fixed_data.len()) as u16;
        let bm_len = (col_count as usize).div_ceil(8);
        let mut null_bitmap = vec![0u8; bm_len];
        for &c in null_cols {
            if c < col_count as usize {
                null_bitmap[c / 8] |= 1u8 << (c % 8);
            }
        }

        let mut out = Vec::new();
        out.push(status_a);
        out.push(0u8); // status_b
        out.extend_from_slice(&fixed_len.to_le_bytes());
        out.extend_from_slice(fixed_data);
        out.extend_from_slice(&col_count.to_le_bytes());
        out.extend_from_slice(&null_bitmap);

        if !var_cols.is_empty() {
            out.extend_from_slice(&(var_cols.len() as u16).to_le_bytes());
            let data_start = out.len() + var_cols.len() * 2;
            let mut cur = data_start;
            for vc in var_cols {
                cur += vc.len();
                out.extend_from_slice(&(cur as u16).to_le_bytes());
            }
            for vc in var_cols {
                out.extend_from_slice(vc);
            }
        }
        out
    }
}

/// Decoded SQL Server Boot Page (Page 9, type 13) `DBINFO` metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BootPageInfo {
    pub db_version: u16,
    pub create_version: u16,
    pub status: u32,
    pub db_id: u16,
    pub db_name: String,
    pub compatibility_level: u8,
    pub create_lsn: PageLsn,
}

impl BootPageInfo {
    /// Human-readable SQL Server release corresponding to internal `dbi_version`.
    pub fn sql_server_version_name(&self) -> &'static str {
        match self.db_version {
            // o 2022 grava 957 e lê até 958; 959..997 são builds de pré-lançamento do 2025 (CTP 1.5 = 997) (R15-E)
            959..=u16::MAX => "SQL Server 2025",
            957..=958 => "SQL Server 2022",
            904..=956 => "SQL Server 2019",
            869..=903 => "SQL Server 2017",
            852..=868 => "SQL Server 2016",
            782..=851 => "SQL Server 2014",
            706..=781 => "SQL Server 2012",
            661..=705 => "SQL Server 2008 R2",
            655..=660 => "SQL Server 2008",
            611..=654 => "SQL Server 2005",
            _ => "Unknown/Legacy SQL Server",
        }
    }

    /// Decode `DBINFO` from a full 8192-byte Boot Page (type 13).
    pub fn decode_from_page(page: &SqlPage) -> CasResult<Self> {
        if page.header.page_type != SqlPageType::Boot {
            return Err(CasError::Storage(format!(
                "expected Boot page (type 13), found {:?}",
                page.header.page_type
            )));
        }
        let rec_off = page
            .slot_offsets
            .first()
            .copied()
            .filter(|&o| o >= SQL_PAGE_HEADER_SIZE as u16)
            .unwrap_or(SQL_PAGE_HEADER_SIZE as u16) as usize;
        // DBINFO starts immediately after the 4-byte record header (statusA, statusB, fixed_len).
        let base = rec_off + 4;
        if base + 312 > page.raw.len() {
            return Err(CasError::Storage(
                "Boot page DBINFO structure truncated".into(),
            ));
        }
        let dbi = &page.raw[base..];
        let db_version = read_u16_le(dbi, 0);
        let create_version = read_u16_le(dbi, 2);
        let status = read_u32_le(dbi, 4);
        // dbi_dbname is nchar(128) at 48..304 followed by its length in bytes (u32): the tail of
        // the buffer is not guaranteed to be NUL-filled, so the length is authoritative.
        let name_len = (read_u32_le(dbi, 304) as usize).min(256) & !1;
        let db_name = if name_len > 0 {
            decode_utf16le_trimmed(&dbi[48..48 + name_len])
        } else {
            decode_utf16le_trimmed(&dbi[48..304])
        };
        let db_id = read_u16_le(dbi, 308);
        let compatibility_level = read_u16_le(dbi, 310).min(u8::MAX as u16) as u8;
        // ponytail: dbi_createLSN is not located in public docs; use the boot page's m_lsn.
        let create_lsn = page.header.lsn;

        Ok(Self {
            db_version,
            create_version,
            status,
            db_id,
            db_name,
            compatibility_level,
            create_lsn,
        })
    }

    /// Build a genuine 8192-byte SQL Server Boot Page (Page 9, type 13) for tests/interop.
    pub fn encode_to_page(&self) -> [u8; SQL_PAGE_SIZE] {
        let mut raw = [0u8; SQL_PAGE_SIZE];
        let mut hdr = SqlPageHeader {
            header_version: 1,
            page_type: SqlPageType::Boot,
            type_flag_bits: 0,
            level: 0,
            flag_bits: PAGE_FLAG_CHECKSUM,
            index_id: 0,
            prev_page_id: 0,
            prev_file_id: 0,
            pminlen: 324,
            next_page_id: 0,
            next_file_id: 0,
            slot_cnt: 1,
            obj_id: 99,
            free_cnt: (SQL_PAGE_SIZE - SQL_PAGE_HEADER_SIZE - 328 - 2) as u16,
            free_data: (SQL_PAGE_HEADER_SIZE + 328) as u16,
            page_id: 9,
            file_id: 1,
            reserved_cnt: 0,
            lsn: self.create_lsn,
            xact_reserved: 0,
            xdes_id: 0,
            ghost_rec_cnt: 0,
            torn_bits: 0,
        };
        let rec_off = SQL_PAGE_HEADER_SIZE;
        raw[rec_off] = 0x10; // status_a: primary record
        raw[rec_off + 1] = 0x00;
        raw[rec_off + 2..rec_off + 4].copy_from_slice(&324u16.to_le_bytes());

        let base = rec_off + 4;
        raw[base..base + 2].copy_from_slice(&self.db_version.to_le_bytes());
        raw[base + 2..base + 4].copy_from_slice(&self.create_version.to_le_bytes());
        raw[base + 4..base + 8].copy_from_slice(&self.status.to_le_bytes());
        let units: Vec<u16> = self.db_name.encode_utf16().take(128).collect();
        for (i, u) in units.iter().enumerate() {
            let off = base + 48 + i * 2;
            raw[off..off + 2].copy_from_slice(&u.to_le_bytes());
        }
        raw[base + 304..base + 308].copy_from_slice(&((units.len() * 2) as u32).to_le_bytes());
        raw[base + 308..base + 310].copy_from_slice(&self.db_id.to_le_bytes());
        raw[base + 310..base + 312].copy_from_slice(&(self.compatibility_level as u16).to_le_bytes());

        // Slot 0 points to offset 96.
        raw[SQL_PAGE_SIZE - 2..SQL_PAGE_SIZE].copy_from_slice(&(rec_off as u16).to_le_bytes());

        hdr.encode(&mut raw[0..96]);
        let csum = compute_sql_page_checksum(&raw);
        hdr.torn_bits = csum;
        hdr.encode(&mut raw[0..96]);
        raw
    }
}

/// Decoded SQL Server File Header Page (Page 0, type 15) metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileHeaderInfo {
    pub file_id: u16,
    pub logical_name: String,
    pub physical_name: String,
    pub size_pages: u32,
    pub sector_size: u32,
    pub lsn: PageLsn,
    pub record_count: usize,
}

impl FileHeaderInfo {
    /// Decode key properties from a SQL Server File Header Page (Page 0, type 15).
    /// SQL Server stores file header properties as `(PropertyId: u16, ...)` records in slots.
    pub fn decode_from_page(page: &SqlPage) -> CasResult<Self> {
        if page.header.page_type != SqlPageType::FileHeader {
            return Err(CasError::Storage(format!(
                "expected FileHeader page (type 15), found {:?}",
                page.header.page_type
            )));
        }
        let records = page.decode_records();
        let mut logical_name = String::new();
        let mut physical_name = String::new();
        let mut size_pages = 0u32;
        let mut sector_size = 512u32;
        let mut file_id = page.header.file_id;

        // Parse property records (tag in fixed_data[0..2] or utf-16le var columns):
        // Property IDs in SQL Server File Header:
        // 1 = FileId, 5 = Size (pages), 7 = SectorSize, 13 = LogicalName, 14 = PhysicalName
        for rec in &records {
            if rec.fixed_data.len() >= 2 {
                let prop_id = read_u16_le(&rec.fixed_data, 0);
                match prop_id {
                    1 if rec.fixed_data.len() >= 4 => {
                        file_id = read_u16_le(&rec.fixed_data, 2);
                    }
                    5 if rec.fixed_data.len() >= 6 => {
                        size_pages = read_u32_le(&rec.fixed_data, 2);
                    }
                    7 if rec.fixed_data.len() >= 6 => {
                        sector_size = read_u32_le(&rec.fixed_data, 2);
                    }
                    13 => {
                        if let Some(vc) = rec.var_columns.first() {
                            logical_name = decode_utf16le_trimmed(&vc.bytes);
                        }
                    }
                    14 => {
                        if let Some(vc) = rec.var_columns.first() {
                            physical_name = decode_utf16le_trimmed(&vc.bytes);
                        }
                    }
                    _ => {}
                }
            }
        }

        Ok(Self {
            file_id,
            logical_name,
            physical_name,
            size_pages,
            sector_size,
            lsn: page.header.lsn,
            record_count: records.len(),
        })
    }

    /// Encode a SQL Server File Header Page (Page 0, type 15) for tests.
    pub fn encode_to_page(&self) -> [u8; SQL_PAGE_SIZE] {
        let mut records: Vec<Vec<u8>> = Vec::new();
        // Prop 1: FileId
        let mut f1 = Vec::new();
        f1.extend_from_slice(&1u16.to_le_bytes());
        f1.extend_from_slice(&self.file_id.to_le_bytes());
        records.push(SqlDataRecord::encode_primary(&f1, 2, &[], &[]));

        // Prop 5: Size in 8KB pages
        let mut f5 = Vec::new();
        f5.extend_from_slice(&5u16.to_le_bytes());
        f5.extend_from_slice(&self.size_pages.to_le_bytes());
        records.push(SqlDataRecord::encode_primary(&f5, 2, &[], &[]));

        // Prop 7: SectorSize
        let mut f7 = Vec::new();
        f7.extend_from_slice(&7u16.to_le_bytes());
        f7.extend_from_slice(&self.sector_size.to_le_bytes());
        records.push(SqlDataRecord::encode_primary(&f7, 2, &[], &[]));

        // Prop 13: LogicalName (UTF-16LE var col)
        let log_bytes = encode_utf16le(&self.logical_name);
        records.push(SqlDataRecord::encode_primary(
            &13u16.to_le_bytes(),
            2,
            &[],
            &[&log_bytes],
        ));

        // Prop 14: PhysicalName (UTF-16LE var col)
        let phys_bytes = encode_utf16le(&self.physical_name);
        records.push(SqlDataRecord::encode_primary(
            &14u16.to_le_bytes(),
            2,
            &[],
            &[&phys_bytes],
        ));

        build_sql_page(SqlPageType::FileHeader, self.file_id, 0, 0, self.lsn, &records)
    }
}

/// A parsed 8192-byte SQL Server page with header and slot offset array.
#[derive(Debug, Clone)]
pub struct SqlPage {
    pub header: SqlPageHeader,
    pub slot_offsets: Vec<u16>,
    /// Page bytes as SQL Server sees them in memory (torn-page bits already restored).
    pub raw: [u8; SQL_PAGE_SIZE],
    pub torn_page_ok: Option<bool>,
}

impl SqlPage {
    /// Parse an exact 8192-byte SQL Server page buffer.
    pub fn decode(buf: &[u8]) -> CasResult<Self> {
        if buf.len() != SQL_PAGE_SIZE {
            return Err(CasError::Storage(format!(
                "invalid SQL Server page size: expected {} bytes, got {}",
                SQL_PAGE_SIZE,
                buf.len()
            )));
        }
        let header = SqlPageHeader::decode(buf)?;
        let slot_cnt = header.slot_cnt as usize;
        let max_slots = (SQL_PAGE_SIZE - SQL_PAGE_HEADER_SIZE) / 2;
        if slot_cnt > max_slots {
            return Err(CasError::Storage(format!(
                "corrupted SQL Server page {}:{}: slot_cnt {} exceeds maximum {}",
                header.file_id, header.page_id, slot_cnt, max_slots
            )));
        }
        let mut raw = [0u8; SQL_PAGE_SIZE];
        raw.copy_from_slice(buf);
        // TORN_PAGE_DETECTION: on write the low 2 bits of the last byte of sectors 1..15 are
        // overwritten with the pattern kept in `m_tornBits` bits 0..1, and the original bits of
        // sector N are saved in `m_tornBits` bits 2N..2N+1. Verify, then restore the real bytes.
        let mut torn_page_ok = None;
        if !header.has_checksum() && (header.flag_bits & PAGE_FLAG_TORN_PAGE) != 0 {
            let pattern = (header.torn_bits & 3) as u8;
            let mut ok = true;
            for s in 1..16usize {
                let pos = s * 512 + 511;
                ok &= raw[pos] & 3 == pattern;
                raw[pos] = (raw[pos] & !3) | ((header.torn_bits >> (2 * s)) & 3) as u8;
            }
            torn_page_ok = Some(ok);
        }
        let slot_offsets = (0..slot_cnt)
            .map(|i| read_u16_le(&raw, SQL_PAGE_SIZE - (i + 1) * 2))
            .collect();
        Ok(Self {
            header,
            slot_offsets,
            raw,
            torn_page_ok,
        })
    }

    /// `Some(valid)` when the page uses TORN_PAGE_DETECTION (and not CHECKSUM), else `None`.
    pub fn verify_torn_page(&self) -> Option<bool> {
        self.torn_page_ok
    }

    /// Verify SQL Server's 16-sector rotated-XOR page checksum if `PAGE_FLAG_CHECKSUM` is set.
    /// Returns `Some(true)` if checksum valid, `Some(false)` if mismatch, `None` if checksum flag not set.
    pub fn verify_checksum(&self) -> Option<bool> {
        if !self.header.has_checksum() {
            return None;
        }
        Some(compute_sql_page_checksum(&self.raw) == self.header.torn_bits)
    }

    /// Decode all non-empty records referenced by the page's slot offset array.
    pub fn decode_records(&self) -> Vec<SqlDataRecord> {
        let slot_array_start = SQL_PAGE_SIZE - self.slot_offsets.len() * 2;
        let mut out = Vec::new();
        for (slot_idx, &off) in self.slot_offsets.iter().enumerate() {
            if off == 0 || (off as usize) < SQL_PAGE_HEADER_SIZE || (off as usize) >= slot_array_start
            {
                continue;
            }
            if let Ok(rec) = SqlDataRecord::decode(&self.raw, slot_idx, off, slot_array_start) {
                out.push(rec);
            }
        }
        out
    }

    /// Slot array consistency: every live slot (non-zero) points inside the record area
    /// `[96, free_data)` and no two slots share an offset.
    pub fn check_slot_array(&self) -> CasResult<()> {
        let slot_array_start = SQL_PAGE_SIZE - self.slot_offsets.len() * 2;
        let limit = (self.header.free_data as usize).min(slot_array_start);
        let mut seen = std::collections::BTreeSet::new();
        for (i, &off) in self.slot_offsets.iter().enumerate() {
            if off == 0 {
                continue;
            }
            if (off as usize) < SQL_PAGE_HEADER_SIZE || (off as usize) >= limit {
                return Err(CasError::Storage(format!("slot {i} offset {off} outside [96,{limit})")));
            }
            if !seen.insert(off) {
                return Err(CasError::Storage(format!("slot {i} offset {off} duplicated")));
            }
        }
        Ok(())
    }

    /// Returns `(decoded, failed)` for live slots, bounding each record by the next record
    /// start (or `free_data`) so overlapping records count as failures.
    pub fn count_decodable_records(&self) -> (usize, usize) {
        let slot_array_start = SQL_PAGE_SIZE - self.slot_offsets.len() * 2;
        let limit = (self.header.free_data as usize).min(slot_array_start);
        let mut sorted: Vec<u16> = self.slot_offsets.iter().copied().filter(|&o| o != 0).collect();
        sorted.sort_unstable();
        let (mut ok, mut bad) = (0, 0);
        for (i, &off) in self.slot_offsets.iter().enumerate() {
            if off == 0 {
                continue;
            }
            let end = sorted
                .iter()
                .find(|&&o| o > off)
                .map(|&o| o as usize)
                .unwrap_or(limit);
            match SqlDataRecord::decode(&self.raw, i, off, end.max(off as usize)) {
                Ok(_) => ok += 1,
                Err(_) => bad += 1,
            }
        }
        (ok, bad)
    }
}

/// Build an 8192-byte SQL Server page with populated header, records, reverse slot array, and checksum.
pub fn build_sql_page(
    page_type: SqlPageType,
    file_id: u16,
    page_id: u32,
    obj_id: u32,
    lsn: PageLsn,
    records: &[Vec<u8>],
) -> [u8; SQL_PAGE_SIZE] {
    let mut raw = [0u8; SQL_PAGE_SIZE];
    let mut cursor = SQL_PAGE_HEADER_SIZE;
    let mut slots: Vec<u16> = Vec::with_capacity(records.len());

    for rec in records {
        let needed_end = cursor + rec.len();
        let slot_array_start = SQL_PAGE_SIZE - (slots.len() + 1) * 2;
        if needed_end > slot_array_start {
            break;
        }
        raw[cursor..needed_end].copy_from_slice(rec);
        slots.push(cursor as u16);
        cursor = needed_end;
    }

    for (i, &off) in slots.iter().enumerate() {
        let pos = SQL_PAGE_SIZE - (i + 1) * 2;
        raw[pos..pos + 2].copy_from_slice(&off.to_le_bytes());
    }

    let slot_bytes = slots.len() * 2;
    let free_cnt = (SQL_PAGE_SIZE - cursor - slot_bytes) as u16;
    let mut hdr = SqlPageHeader {
        header_version: 1,
        page_type,
        type_flag_bits: 0,
        level: 0,
        flag_bits: PAGE_FLAG_CHECKSUM,
        index_id: 0,
        prev_page_id: 0,
        prev_file_id: 0,
        pminlen: records
            .first()
            .and_then(|r| if r.len() >= 4 { Some(read_u16_le(r, 2)) } else { None })
            .unwrap_or(4),
        next_page_id: 0,
        next_file_id: 0,
        slot_cnt: slots.len() as u16,
        obj_id,
        free_cnt,
        free_data: cursor as u16,
        page_id,
        file_id,
        reserved_cnt: 0,
        lsn,
        xact_reserved: 0,
        xdes_id: 0,
        ghost_rec_cnt: 0,
        torn_bits: 0,
    };
    hdr.encode(&mut raw[0..96]);
    let csum = compute_sql_page_checksum(&raw);
    hdr.torn_bits = csum;
    hdr.encode(&mut raw[0..96]);
    raw
}

/// Compute SQL Server's documented 16-sector (512-byte sector) rotated-XOR 32-bit page checksum.
pub fn compute_sql_page_checksum(page: &[u8; SQL_PAGE_SIZE]) -> u32 {
    let mut final_checksum: u32 = 0;
    for sector in 0..16usize {
        let mut sector_xor: u32 = 0;
        let base = sector * 512;
        for word_idx in 0..128usize {
            let off = base + word_idx * 4;
            // Bytes 60..64 are `m_tornBits` itself and must be treated as zero.
            let val = if off == 60 {
                0u32
            } else {
                read_u32_le(page, off)
            };
            sector_xor ^= val;
        }
        // Rotate left by `15 - sector` bits (SQL Server sector checksum rotation).
        final_checksum ^= sector_xor.rotate_left((15 - sector) as u32);
    }
    final_checksum
}

/// Summary produced when scanning an external SQL Server `MQDA` stream for 8KB pages.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MqdaScanSummary {
    pub total_8kb_chunks_scanned: usize,
    pub valid_pages_found: usize,
    pub data_pages: usize,
    pub index_pages: usize,
    pub boot_page: Option<BootPageInfo>,
    pub file_headers: Vec<FileHeaderInfo>,
    pub decoded_data_records: usize,
    pub checksum_valid_pages: usize,
    pub checksum_invalid_pages: usize,
    pub distinct_object_ids: Vec<u32>,
}

/// Scan an external SQL Server `MQDA` stream payload for valid 8192-byte SQL Server pages.
///
/// In real SQL Server `.bak` files, `MQDA` contains a stream of SQL Server backup headers
/// followed by 8KB database pages (often aligned on 8KB or 512-byte boundaries). This scanner
/// locates real 8KB pages honestly by verifying `PageHeader::is_plausible()` and page checksums
/// (when set), decodes any Boot Page (type 13), File Header Pages (type 15), and Data Pages
/// (type 1) with their fixed+variable records.
pub fn scan_mqda_pages(mqda: &[u8]) -> MqdaScanSummary {
    let mut summary = MqdaScanSummary::default();
    let mut obj_ids = std::collections::BTreeSet::new();

    if mqda.len() < SQL_PAGE_SIZE {
        return summary;
    }

    // Scan at 8KB steps first; if offset 0 isn't page-aligned, also try finding first 512-byte aligned page.
    let mut offset = 0usize;
    while offset + SQL_PAGE_SIZE <= mqda.len() {
        let slice = &mqda[offset..offset + SQL_PAGE_SIZE];
        if let Ok(page) = SqlPage::decode(slice) {
            if page.header.is_plausible()
                && (page.header.page_id > 0 || page.header.file_id > 0 || page.header.obj_id > 0)
            {
                let csum_check = page.verify_checksum();
                // If checksum flag is set, require checksum match or record invalid count.
                let accept = match csum_check {
                    Some(true) => {
                        summary.checksum_valid_pages += 1;
                        true
                    }
                    Some(false) => {
                        // Only count as invalid if page looks structurally real (e.g. non-zero LSN or known boot/file header)
                        if page.header.lsn.vlf_seq > 0
                            || matches!(
                                page.header.page_type,
                                SqlPageType::Boot | SqlPageType::FileHeader | SqlPageType::Data
                            )
                        {
                            summary.checksum_invalid_pages += 1;
                            true
                        } else {
                            false
                        }
                    }
                    None => true,
                };

                if accept {
                    summary.total_8kb_chunks_scanned += 1;
                    summary.valid_pages_found += 1;
                    if page.header.obj_id != 0 {
                        obj_ids.insert(page.header.obj_id);
                    }
                    match page.header.page_type {
                        SqlPageType::Data => {
                            summary.data_pages += 1;
                            summary.decoded_data_records += page.decode_records().len();
                        }
                        SqlPageType::Index => {
                            summary.index_pages += 1;
                        }
                        SqlPageType::Boot => {
                            if summary.boot_page.is_none() {
                                if let Ok(boot) = BootPageInfo::decode_from_page(&page) {
                                    summary.boot_page = Some(boot);
                                }
                            }
                        }
                        SqlPageType::FileHeader => {
                            if let Ok(fh) = FileHeaderInfo::decode_from_page(&page) {
                                summary.file_headers.push(fh);
                            }
                        }
                        _ => {}
                    }
                    offset += SQL_PAGE_SIZE;
                    continue;
                }
            }
        }
        // Advance by 512 bytes if not yet locked onto an 8KB page boundary, else 8KB.
        offset += if summary.valid_pages_found == 0 {
            512
        } else {
            SQL_PAGE_SIZE
        };
    }

    summary.distinct_object_ids = obj_ids.into_iter().collect();
    summary
}

fn read_u16_le(b: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([b[off], b[off + 1]])
}

fn read_u32_le(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

fn decode_utf16le_trimmed(bytes: &[u8]) -> String {
    let units: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&c| u16::from_le_bytes(c))
        .take_while(|&u| u != 0)
        .collect();
    String::from_utf16_lossy(&units)
}

fn encode_utf16le(s: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len() * 2);
    for u in s.encode_utf16() {
        out.extend_from_slice(&u.to_le_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fmt::Write as _;

    /// Validates every page of real `.mdf` files found in `$CASSQL_MDF_FIXTURES`; the report
    /// goes to `%TEMP%\cassql_p2_relatorio_paginas.txt` (never into the repository).
    #[test]
    #[ignore]
    fn report_real_mdf_pages() {
        let Ok(dir) = std::env::var("CASSQL_MDF_FIXTURES") else { return };
        let mut rep = String::new();
        let mut entries: Vec<_> = std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.path()).collect();
        entries.sort();
        for path in entries {
            let bytes = std::fs::read(&path).unwrap();
            let _ = writeln!(rep, "=== {} ({} bytes, {} pages)", path.display(), bytes.len(), bytes.len() / SQL_PAGE_SIZE);
            let mut types = std::collections::BTreeMap::<String, usize>::new();
            let (mut ck_ok, mut ck_bad, mut torn, mut torn_bad, mut none, mut undecodable) = (0, 0, 0, 0, 0, 0);
            let (mut slots_ok, mut slots_bad, mut recs_ok, mut recs_bad) = (0usize, 0usize, 0usize, 0usize);
            let mut bad_examples = Vec::new();
            for (pno, chunk) in bytes.as_chunks::<SQL_PAGE_SIZE>().0.iter().enumerate() {
                let Ok(page) = SqlPage::decode(chunk) else { undecodable += 1; continue };
                *types.entry(format!("{:?}", page.header.page_type)).or_default() += 1;
                match page.verify_checksum() {
                    Some(true) => ck_ok += 1,
                    Some(false) => {
                        ck_bad += 1;
                        if bad_examples.len() < 5 { bad_examples.push(format!("checksum p{pno}")); }
                    }
                    None => match page.verify_torn_page() {
                        Some(true) => torn += 1,
                        Some(false) => torn_bad += 1,
                        None => none += 1,
                    },
                }
                if pno == 0 {
                    let _ = writeln!(rep, "page0 header: {:?}", page.header);
                    let _ = writeln!(rep, "page0 file header: {:?}", FileHeaderInfo::decode_from_page(&page));
                    for r in page.decode_records() {
                        let _ = writeln!(rep, "  rec slot={} fixed={} cols={} var={}", r.slot_index, r.fixed_data.len(), r.col_count, r.var_col_count);
                        for v in &r.var_columns {
                            let _ = writeln!(rep, "    var[{}] len={} complex={} utf16={:?}", v.index, v.bytes.len(), v.is_complex, decode_utf16le_trimmed(&v.bytes));
                        }
                    }
                }
                if pno == 9 {
                    let _ = writeln!(rep, "page9 header: {:?}", page.header);
                    let _ = writeln!(rep, "page9 boot: {:?}", BootPageInfo::decode_from_page(&page));
                }
                if matches!(page.header.page_type, SqlPageType::Data | SqlPageType::Index) {
                    match page.check_slot_array() {
                        Ok(()) => slots_ok += 1,
                        Err(e) => {
                            slots_bad += 1;
                            if bad_examples.len() < 10 { bad_examples.push(format!("slots p{pno}: {e}")); }
                        }
                    }
                    let (ok, bad) = page.count_decodable_records();
                    recs_ok += ok;
                    recs_bad += bad;
                    if bad > 0 && bad_examples.len() < 15 {
                        bad_examples.push(format!("records p{pno} type={:?} bad={bad}", page.header.page_type));
                    }
                }
            }
            let _ = writeln!(rep, "types: {types:?}");
            let _ = writeln!(rep, "checksum ok={ck_ok} bad={ck_bad} torn_page_ok={torn} torn_page_bad={torn_bad} none={none} undecodable={undecodable}");
            let _ = writeln!(rep, "data/index slot arrays ok={slots_ok} bad={slots_bad}; records ok={recs_ok} bad={recs_bad}");
            let _ = writeln!(rep, "examples: {bad_examples:?}\n");
        }
        let out = std::env::temp_dir().join("cassql_p2_relatorio_paginas.txt");
        std::fs::write(&out, rep).unwrap();
    }

    fn page_with(page_type: SqlPageType, pminlen: u16, recs: &[Vec<u8>]) -> [u8; SQL_PAGE_SIZE] {
        let mut raw = build_sql_page(page_type, 1, 50, 7, PageLsn::default(), recs);
        raw[14..16].copy_from_slice(&pminlen.to_le_bytes());
        raw
    }

    #[test]
    fn index_record_has_no_status_b_and_uses_pminlen() {
        // status A 0x06 = index record (type 3), no null bitmap: [status][fixed key 4B][child page 4B][file 2B]
        let mut rec = vec![0x06u8];
        rec.extend_from_slice(&0x0102_0304u32.to_le_bytes());
        rec.extend_from_slice(&77u32.to_le_bytes());
        rec.extend_from_slice(&1u16.to_le_bytes());
        // Index record with null bitmap + one var column: 0x36.
        let mut rec2 = vec![0x36u8, 9, 0, 0, 0, 0, 0, 0, 0, 1, 0];
        rec2.extend_from_slice(&2u16.to_le_bytes()); // col count
        rec2.push(0); // null bitmap
        rec2.extend_from_slice(&1u16.to_le_bytes()); // var col count
        rec2.extend_from_slice(&((rec2.len() + 2 + 3) as u16).to_le_bytes());
        rec2.extend_from_slice(b"abc");
        let raw = page_with(SqlPageType::Index, 11, &[rec, rec2]);
        let page = SqlPage::decode(&raw).unwrap();
        assert_eq!(page.check_slot_array().map_err(|e| e.to_string()), Ok(()));
        assert_eq!(page.count_decodable_records(), (2, 0));
        let r = page.decode_records();
        assert_eq!(r[0].record_type, SqlRecordType::Index);
        assert_eq!(r[0].fixed_data.len(), 10);
        assert_eq!(&r[0].fixed_data[0..4], &0x0102_0304u32.to_le_bytes());
        assert_eq!(r[1].col_count, 2);
        assert_eq!(r[1].var_columns[0].bytes, b"abc");
    }

    #[test]
    fn torn_page_bits_are_verified_and_restored() {
        let rec = SqlDataRecord::encode_primary(&[0xAB; 8], 2, &[], &[]);
        let mut raw = page_with(SqlPageType::Data, 12, &[rec]);
        raw[4..6].copy_from_slice(&PAGE_FLAG_TORN_PAGE.to_le_bytes());
        // Sectors 1..14 end in arbitrary bytes; sector 15 ends in slot 0's high byte.
        for s in 1..15usize {
            raw[s * 512 + 511] = 0x40 | (s as u8 & 3);
        }
        let pattern = 1u32;
        let mut torn = pattern;
        let mut original = raw;
        original[60..64].fill(0);
        for s in 1..16usize {
            let pos = s * 512 + 511;
            torn |= ((raw[pos] & 3) as u32) << (2 * s);
            raw[pos] = (raw[pos] & !3) | pattern as u8; // write-time substitution
        }
        raw[60..64].copy_from_slice(&torn.to_le_bytes());
        original[60..64].copy_from_slice(&torn.to_le_bytes());
        let page = SqlPage::decode(&raw).unwrap();
        assert_eq!(page.verify_checksum(), None);
        assert_eq!(page.verify_torn_page(), Some(true));
        assert!(page.raw == original);
        assert_eq!(page.slot_offsets[0], SQL_PAGE_HEADER_SIZE as u16);
        assert_eq!(page.count_decodable_records(), (1, 0));
        // A sector written partially keeps the old pattern -> torn.
        raw[5 * 512 + 511] = (raw[5 * 512 + 511] & !3) | 2;
        assert_eq!(SqlPage::decode(&raw).unwrap().verify_torn_page(), Some(false));
    }

    #[test]
    fn boot_page_name_uses_length_and_id_compat_follow_it() {
        let boot = BootPageInfo {
            db_version: 984,
            create_version: 984,
            status: 0,
            db_id: 4,
            db_name: "msdb".into(),
            compatibility_level: 170,
            create_lsn: PageLsn { vlf_seq: 84, block_offset: 104, slot: 1 },
        };
        let mut raw = boot.encode_to_page();
        // Garbage after the name inside nchar(128) must be ignored thanks to the length field.
        let base = SQL_PAGE_HEADER_SIZE + 4;
        for b in &mut raw[base + 56..base + 304] {
            *b = 0x20;
        }
        let page = SqlPage::decode(&raw).unwrap();
        let got = BootPageInfo::decode_from_page(&page).unwrap();
        assert_eq!(got.db_name, "msdb");
        assert_eq!(got.db_id, 4);
        assert_eq!(got.compatibility_level, 170);
        assert_eq!(read_u32_le(&raw, base + 304), 8);
    }
}
