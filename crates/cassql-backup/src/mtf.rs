//! Real Microsoft Tape Format (MTF 1.0) Binary Reader & Writer.
//!
//! Implements the MTF 1.0 specification:
//! - 1024-byte-aligned Descriptor Blocks (DBLKs): `TAPE`, `SSET`, `VOLB`, `SFMB`, `ESET`, `EOTM`
//! - 52-byte common DBLK header with 16-bit XOR checksum validation
//! - 5-byte MTF packed date/time encoding/decoding
//! - UTF-16LE and ASCII `MTF_TAPE_ADDRESS` variable string storage
//! - 22-byte MTF `STREAM` headers (`SPAD`, `MQDA`, `MSCI`, `CSQL`, `CSMD`, `CSPG`, `CSLG`, etc.)
//!   with 16-bit XOR header checksum validation
//! - Multi-set backup container parsing (`FILE = n`) and append support
//! - SQL Server signature, compression, encryption, and truncation/corruption detection

use cassql_core::{CasError, CasResult};
use chrono::{DateTime, Datelike, NaiveDate, TimeZone, Timelike, Utc};
use serde::{Deserialize, Serialize};
use std::io::{Read, Seek, SeekFrom, Write};

/// Default MTF Format Logical Address (FLA) alignment in bytes.
pub const MTF_DEFAULT_BLOCK_SIZE: usize = 1024;
/// Fixed size of the common MTF DBLK header (`MTF_DB_HDR`).
pub const MTF_COMMON_HDR_SIZE: usize = 52;
/// Fixed size of an MTF `STREAM` header (`MTF_STREAM_HDR`).
pub const MTF_STREAM_HDR_SIZE: usize = 22;

/// Vendor ID used by casSQL native backups.
pub const CASSQL_VENDOR_ID: u16 = 0xCA55;
/// Software name written into `TAPE` DBLK for casSQL backups.
pub const CASSQL_SOFTWARE_NAME: &str = "casSQL Native Backup Engine 1.0";

/// MTF string encoding types (`string_type` in common header).
pub const MTF_STRING_NONE: u8 = 0;
pub const MTF_STRING_ANSI: u8 = 1;
pub const MTF_STRING_UNICODE: u8 = 2;

/// MTF encryption algorithm IDs.
pub const MTF_ENCRYPT_NONE: u16 = 0;
pub const MTF_ENCRYPT_CASSQL_AES256GCM: u16 = 1;

/// MTF compression algorithm IDs.
pub const MTF_COMPRESS_NONE: u16 = 0;
pub const MTF_COMPRESS_CASSQL_GZIP: u16 = 1;

/// MTF SSET attribute flags.
pub const MTF_SSET_TRANSFER: u32 = 0x0000_0001;
pub const MTF_SSET_COPY: u32 = 0x0000_0002;
pub const MTF_SSET_NORMAL: u32 = 0x0000_0004;
pub const MTF_SSET_DIFFERENTIAL: u32 = 0x0000_0008;
pub const MTF_SSET_INCREMENTAL: u32 = 0x0000_0010;
pub const MTF_SSET_DAILY: u32 = 0x0000_0020;

/// MTF STREAM media format attribute flags.
pub const MTF_STREAM_CONTINUATION: u16 = 0x0001;
pub const MTF_STREAM_COMPRESSED: u16 = 0x0002;
pub const MTF_STREAM_ENCRYPTED: u16 = 0x0004;
pub const MTF_STREAM_CHECKSUMMED: u16 = 0x0008;

/// Well-known 4-byte DBLK type identifiers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DblkType {
    Tape,
    Sset,
    Volb,
    Sfmb,
    Eset,
    Eotm,
    Unknown([u8; 4]),
}

impl DblkType {
    pub fn from_bytes(b: [u8; 4]) -> Self {
        match &b {
            b"TAPE" => Self::Tape,
            b"SSET" => Self::Sset,
            b"VOLB" => Self::Volb,
            b"SFMB" => Self::Sfmb,
            b"ESET" => Self::Eset,
            b"EOTM" => Self::Eotm,
            _ => Self::Unknown(b),
        }
    }

    pub fn to_bytes(self) -> [u8; 4] {
        match self {
            Self::Tape => *b"TAPE",
            Self::Sset => *b"SSET",
            Self::Volb => *b"VOLB",
            Self::Sfmb => *b"SFMB",
            Self::Eset => *b"ESET",
            Self::Eotm => *b"EOTM",
            Self::Unknown(b) => b,
        }
    }

    pub fn as_str(&self) -> String {
        let b = self.to_bytes();
        String::from_utf8_lossy(&b).to_string()
    }
}

/// 5-byte MTF packed date/time (`MTF_DATE_TIME`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MtfDateTime {
    pub year: u16,
    pub month: u8,
    pub day: u8,
    pub hour: u8,
    pub minute: u8,
    pub second: u8,
}

impl MtfDateTime {
    pub fn from_utc(dt: DateTime<Utc>) -> Self {
        Self {
            year: dt.year().clamp(0, 16383) as u16,
            month: dt.month() as u8,
            day: dt.day() as u8,
            hour: dt.hour() as u8,
            minute: dt.minute() as u8,
            second: dt.second().min(59) as u8,
        }
    }

    pub fn now() -> Self {
        Self::from_utc(Utc::now())
    }

    /// Encode into the exact MTF 1.0 5-byte (40-bit big-endian) packed format:
    /// 14-bit year | 4-bit month | 5-bit day | 5-bit hour | 6-bit minute | 6-bit second.
    pub fn encode(&self) -> [u8; 5] {
        let v: u64 = (((self.year as u64) & 0x3FFF) << 26)
            | (((self.month as u64) & 0x0F) << 22)
            | (((self.day as u64) & 0x1F) << 17)
            | (((self.hour as u64) & 0x1F) << 12)
            | (((self.minute as u64) & 0x3F) << 6)
            | ((self.second as u64) & 0x3F);
        [
            ((v >> 32) & 0xFF) as u8,
            ((v >> 24) & 0xFF) as u8,
            ((v >> 16) & 0xFF) as u8,
            ((v >> 8) & 0xFF) as u8,
            (v & 0xFF) as u8,
        ]
    }

    /// Decode from the 5-byte packed MTF date format.
    pub fn decode(b: &[u8; 5]) -> Self {
        let v: u64 = ((b[0] as u64) << 32)
            | ((b[1] as u64) << 24)
            | ((b[2] as u64) << 16)
            | ((b[3] as u64) << 8)
            | (b[4] as u64);
        Self {
            year: ((v >> 26) & 0x3FFF) as u16,
            month: ((v >> 22) & 0x0F) as u8,
            day: ((v >> 17) & 0x1F) as u8,
            hour: ((v >> 12) & 0x1F) as u8,
            minute: ((v >> 6) & 0x3F) as u8,
            second: (v & 0x3F) as u8,
        }
    }

    pub fn to_utc(&self) -> Option<DateTime<Utc>> {
        let date = NaiveDate::from_ymd_opt(self.year as i32, self.month as u32, self.day as u32)?;
        let naive = date.and_hms_opt(self.hour as u32, self.minute as u32, self.second as u32)?;
        Some(Utc.from_utc_datetime(&naive))
    }

    pub fn to_iso_string(&self) -> String {
        if let Some(dt) = self.to_utc() {
            dt.to_rfc3339()
        } else {
            format!(
                "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
                self.year, self.month, self.day, self.hour, self.minute, self.second
            )
        }
    }
}

/// 4-byte `MTF_TAPE_ADDRESS` pointer into a DBLK's variable string region.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TapeAddress {
    pub size: u16,
    pub offset: u16,
}

impl TapeAddress {
    pub fn decode(b: &[u8]) -> Self {
        Self {
            size: read_u16_le(b, 0),
            offset: read_u16_le(b, 2),
        }
    }

    pub fn encode(&self, out: &mut [u8]) {
        out[0..2].copy_from_slice(&self.size.to_le_bytes());
        out[2..4].copy_from_slice(&self.offset.to_le_bytes());
    }
}

/// 52-byte common MTF DBLK header (`MTF_DB_HDR`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommonDblkHeader {
    pub block_type: DblkType,
    pub block_attributes: u32,
    pub offset_to_first_event: u16,
    pub os_id: u8,
    pub os_version: u8,
    pub displayable_size: u64,
    pub format_logical_address: u64,
    pub reserved_for_mbc: u16,
    pub control_block_id: u32,
    pub os_specific_data: TapeAddress,
    pub string_type: u8,
    pub header_checksum: u16,
}

impl CommonDblkHeader {
    pub fn new(block_type: DblkType, fla: u64, control_block_id: u32) -> Self {
        Self {
            block_type,
            block_attributes: 0,
            offset_to_first_event: 0,
            os_id: 14, // Windows NT compatible ID
            os_version: 2,
            displayable_size: 0,
            format_logical_address: fla,
            reserved_for_mbc: 0,
            control_block_id,
            os_specific_data: TapeAddress::default(),
            string_type: MTF_STRING_UNICODE,
            header_checksum: 0,
        }
    }

    /// Parse and validate the 52-byte common DBLK header including its 16-bit XOR checksum.
    pub fn decode(buf: &[u8]) -> CasResult<Self> {
        if buf.len() < MTF_COMMON_HDR_SIZE {
            return Err(CasError::Storage(format!(
                "truncated MTF DBLK header: expected >= {} bytes, got {}",
                MTF_COMMON_HDR_SIZE,
                buf.len()
            )));
        }
        let stored_checksum = read_u16_le(buf, 50);
        let computed = compute_xor16_checksum(&buf[0..50]);
        if stored_checksum != computed {
            let sig = String::from_utf8_lossy(&buf[0..4]);
            return Err(CasError::Storage(format!(
                "corrupted MTF DBLK '{}' header checksum mismatch: stored 0x{:04X}, computed 0x{:04X}",
                sig, stored_checksum, computed
            )));
        }
        let mut sig = [0u8; 4];
        sig.copy_from_slice(&buf[0..4]);
        Ok(Self {
            block_type: DblkType::from_bytes(sig),
            block_attributes: read_u32_le(buf, 4),
            offset_to_first_event: read_u16_le(buf, 8),
            os_id: buf[10],
            os_version: buf[11],
            displayable_size: read_u64_le(buf, 12),
            format_logical_address: read_u64_le(buf, 20),
            reserved_for_mbc: read_u16_le(buf, 28),
            control_block_id: read_u32_le(buf, 36),
            os_specific_data: TapeAddress::decode(&buf[44..48]),
            string_type: buf[48],
            header_checksum: stored_checksum,
        })
    }

    /// Encode into 52 bytes with freshly computed 16-bit XOR header checksum.
    pub fn encode(&self, out: &mut [u8]) {
        assert!(out.len() >= MTF_COMMON_HDR_SIZE);
        out[0..52].fill(0);
        out[0..4].copy_from_slice(&self.block_type.to_bytes());
        out[4..8].copy_from_slice(&self.block_attributes.to_le_bytes());
        out[8..10].copy_from_slice(&self.offset_to_first_event.to_le_bytes());
        out[10] = self.os_id;
        out[11] = self.os_version;
        out[12..20].copy_from_slice(&self.displayable_size.to_le_bytes());
        out[20..28].copy_from_slice(&self.format_logical_address.to_le_bytes());
        out[28..30].copy_from_slice(&self.reserved_for_mbc.to_le_bytes());
        out[36..40].copy_from_slice(&self.control_block_id.to_le_bytes());
        self.os_specific_data.encode(&mut out[44..48]);
        out[48] = self.string_type;
        out[49] = 0;
        let csum = compute_xor16_checksum(&out[0..50]);
        out[50..52].copy_from_slice(&csum.to_le_bytes());
    }
}

/// `TAPE` Descriptor Block (Media Header).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TapeDblk {
    pub common: CommonDblkHeader,
    pub media_family_id: u32,
    pub tape_attributes: u32,
    pub media_sequence_number: u16,
    pub password_encryption_algorithm: u16,
    pub soft_filemark_block_size: u16,
    pub media_based_catalog_type: u16,
    pub media_name: String,
    pub media_description: String,
    pub media_password: String,
    pub software_name: String,
    pub format_logical_block_size: u16,
    pub software_vendor_id: u16,
    pub media_date: MtfDateTime,
    pub mtf_major_version: u8,
}

impl TapeDblk {
    pub fn block_size(&self) -> usize {
        if self.format_logical_block_size == 0 {
            MTF_DEFAULT_BLOCK_SIZE
        } else {
            self.format_logical_block_size as usize
        }
    }

    pub fn is_sql_server(&self) -> bool {
        let lower = self.software_name.to_ascii_lowercase();
        lower.contains("microsoft sql server") || lower.contains("mssql")
    }

    pub fn is_cassql(&self) -> bool {
        self.software_vendor_id == CASSQL_VENDOR_ID
            || self.software_name.to_ascii_lowercase().contains("cassql")
    }

    pub fn decode(buf: &[u8]) -> CasResult<Self> {
        let common = CommonDblkHeader::decode(buf)?;
        if common.block_type != DblkType::Tape {
            return Err(CasError::Storage(format!(
                "expected TAPE DBLK, found {}",
                common.block_type.as_str()
            )));
        }
        if buf.len() < 94 {
            return Err(CasError::Storage(format!(
                "truncated TAPE DBLK: {} bytes",
                buf.len()
            )));
        }
        let media_name_addr = TapeAddress::decode(&buf[68..72]);
        let media_desc_addr = TapeAddress::decode(&buf[72..76]);
        let media_pass_addr = TapeAddress::decode(&buf[76..80]);
        let sw_name_addr = TapeAddress::decode(&buf[80..84]);

        let mut date_bytes = [0u8; 5];
        date_bytes.copy_from_slice(&buf[88..93]);

        Ok(Self {
            media_family_id: read_u32_le(buf, 52),
            tape_attributes: read_u32_le(buf, 56),
            media_sequence_number: read_u16_le(buf, 60),
            password_encryption_algorithm: read_u16_le(buf, 62),
            soft_filemark_block_size: read_u16_le(buf, 64),
            media_based_catalog_type: read_u16_le(buf, 66),
            media_name: read_mtf_string(buf, media_name_addr, common.string_type),
            media_description: read_mtf_string(buf, media_desc_addr, common.string_type),
            media_password: read_mtf_string(buf, media_pass_addr, common.string_type),
            software_name: read_mtf_string(buf, sw_name_addr, common.string_type),
            format_logical_block_size: read_u16_le(buf, 84),
            software_vendor_id: read_u16_le(buf, 86),
            media_date: MtfDateTime::decode(&date_bytes),
            mtf_major_version: buf[93],
            common,
        })
    }

    /// Encode this `TAPE` DBLK into a `block_size`-aligned buffer, appending a `SPAD` stream
    /// so any standard MTF 1.0 reader can seamlessly advance to the next DBLK.
    pub fn encode(&self) -> Vec<u8> {
        let block_size = self.block_size().max(MTF_DEFAULT_BLOCK_SIZE);
        let mut strings = Vec::new();
        let base = 96usize;
        let media_name_addr = push_mtf_string(&mut strings, base, &self.media_name, self.common.string_type);
        let media_desc_addr = push_mtf_string(&mut strings, base, &self.media_description, self.common.string_type);
        let media_pass_addr = push_mtf_string(&mut strings, base, &self.media_password, self.common.string_type);
        let sw_name_addr = push_mtf_string(&mut strings, base, &self.software_name, self.common.string_type);

        let first_event = align4(base + strings.len());
        let total_size = align_up(first_event + MTF_STREAM_HDR_SIZE, block_size);
        let mut buf = vec![0u8; total_size];

        let mut common = self.common.clone();
        common.block_type = DblkType::Tape;
        common.offset_to_first_event = first_event as u16;
        common.encode(&mut buf[0..52]);

        buf[52..56].copy_from_slice(&self.media_family_id.to_le_bytes());
        buf[56..60].copy_from_slice(&self.tape_attributes.to_le_bytes());
        buf[60..62].copy_from_slice(&self.media_sequence_number.to_le_bytes());
        buf[62..64].copy_from_slice(&self.password_encryption_algorithm.to_le_bytes());
        buf[64..66].copy_from_slice(&self.soft_filemark_block_size.to_le_bytes());
        buf[66..68].copy_from_slice(&self.media_based_catalog_type.to_le_bytes());
        media_name_addr.encode(&mut buf[68..72]);
        media_desc_addr.encode(&mut buf[72..76]);
        media_pass_addr.encode(&mut buf[76..80]);
        sw_name_addr.encode(&mut buf[80..84]);
        buf[84..86].copy_from_slice(&(block_size as u16).to_le_bytes());
        buf[86..88].copy_from_slice(&self.software_vendor_id.to_le_bytes());
        buf[88..93].copy_from_slice(&self.media_date.encode());
        buf[93] = self.mtf_major_version;

        buf[base..base + strings.len()].copy_from_slice(&strings);

        // Write SPAD stream padding to end of block
        let spad_len = (total_size - first_event - MTF_STREAM_HDR_SIZE) as u64;
        let spad = StreamHeader::new(*b"SPAD", spad_len);
        spad.encode(&mut buf[first_event..first_event + MTF_STREAM_HDR_SIZE]);
        buf
    }
}

/// `SSET` Descriptor Block (Start of Data Set / Backup Set).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SsetDblk {
    pub common: CommonDblkHeader,
    pub sset_attributes: u32,
    pub password_encryption_algorithm: u16,
    pub software_compression_algorithm: u16,
    pub software_vendor_id: u16,
    pub data_set_number: u16,
    pub data_set_name: String,
    pub data_set_description: String,
    pub data_set_password: String,
    pub user_name: String,
    pub physical_block_address: u64,
    pub media_write_date: MtfDateTime,
    pub software_major_version: u8,
    pub software_minor_version: u8,
    pub time_zone: i8,
    pub mtf_minor_version: u8,
    pub media_catalog_version: u8,
}

impl SsetDblk {
    pub fn is_compressed(&self) -> bool {
        self.software_compression_algorithm != MTF_COMPRESS_NONE
    }

    pub fn is_encrypted(&self) -> bool {
        self.password_encryption_algorithm != MTF_ENCRYPT_NONE
    }

    pub fn decode(buf: &[u8]) -> CasResult<Self> {
        let common = CommonDblkHeader::decode(buf)?;
        if common.block_type != DblkType::Sset {
            return Err(CasError::Storage(format!(
                "expected SSET DBLK, found {}",
                common.block_type.as_str()
            )));
        }
        if buf.len() < 98 {
            return Err(CasError::Storage(format!(
                "truncated SSET DBLK: {} bytes",
                buf.len()
            )));
        }
        let name_addr = TapeAddress::decode(&buf[64..68]);
        let desc_addr = TapeAddress::decode(&buf[68..72]);
        let pass_addr = TapeAddress::decode(&buf[72..76]);
        let user_addr = TapeAddress::decode(&buf[76..80]);

        let mut date_bytes = [0u8; 5];
        date_bytes.copy_from_slice(&buf[88..93]);

        Ok(Self {
            sset_attributes: read_u32_le(buf, 52),
            password_encryption_algorithm: read_u16_le(buf, 56),
            software_compression_algorithm: read_u16_le(buf, 58),
            software_vendor_id: read_u16_le(buf, 60),
            data_set_number: read_u16_le(buf, 62),
            data_set_name: read_mtf_string(buf, name_addr, common.string_type),
            data_set_description: read_mtf_string(buf, desc_addr, common.string_type),
            data_set_password: read_mtf_string(buf, pass_addr, common.string_type),
            user_name: read_mtf_string(buf, user_addr, common.string_type),
            physical_block_address: read_u64_le(buf, 80),
            media_write_date: MtfDateTime::decode(&date_bytes),
            software_major_version: buf[93],
            software_minor_version: buf[94],
            time_zone: buf[95] as i8,
            mtf_minor_version: buf[96],
            media_catalog_version: buf[97],
            common,
        })
    }

    /// Encode this `SSET` DBLK header + variable strings (without trailing SPAD so streams can
    /// immediately follow at `offset_to_first_event`, or padded if no streams follow).
    pub fn encode_header_only(&self) -> Vec<u8> {
        let base = 100usize;
        let mut strings = Vec::new();
        let name_addr = push_mtf_string(&mut strings, base, &self.data_set_name, self.common.string_type);
        let desc_addr = push_mtf_string(&mut strings, base, &self.data_set_description, self.common.string_type);
        let pass_addr = push_mtf_string(&mut strings, base, &self.data_set_password, self.common.string_type);
        let user_addr = push_mtf_string(&mut strings, base, &self.user_name, self.common.string_type);

        let first_event = align4(base + strings.len());
        let mut buf = vec![0u8; first_event];

        let mut common = self.common.clone();
        common.block_type = DblkType::Sset;
        common.offset_to_first_event = first_event as u16;
        common.encode(&mut buf[0..52]);

        buf[52..56].copy_from_slice(&self.sset_attributes.to_le_bytes());
        buf[56..58].copy_from_slice(&self.password_encryption_algorithm.to_le_bytes());
        buf[58..60].copy_from_slice(&self.software_compression_algorithm.to_le_bytes());
        buf[60..62].copy_from_slice(&self.software_vendor_id.to_le_bytes());
        buf[62..64].copy_from_slice(&self.data_set_number.to_le_bytes());
        name_addr.encode(&mut buf[64..68]);
        desc_addr.encode(&mut buf[68..72]);
        pass_addr.encode(&mut buf[72..76]);
        user_addr.encode(&mut buf[76..80]);
        buf[80..88].copy_from_slice(&self.physical_block_address.to_le_bytes());
        buf[88..93].copy_from_slice(&self.media_write_date.encode());
        buf[93] = self.software_major_version;
        buf[94] = self.software_minor_version;
        buf[95] = self.time_zone as u8;
        buf[96] = self.mtf_minor_version;
        buf[97] = self.media_catalog_version;

        buf[base..base + strings.len()].copy_from_slice(&strings);
        buf
    }
}

/// `VOLB` Descriptor Block (Volume).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VolbDblk {
    pub common: CommonDblkHeader,
    pub volb_attributes: u32,
    pub device_name: String,
    pub volume_name: String,
    pub machine_name: String,
    pub media_write_date: MtfDateTime,
}

impl VolbDblk {
    pub fn decode(buf: &[u8]) -> CasResult<Self> {
        let common = CommonDblkHeader::decode(buf)?;
        if common.block_type != DblkType::Volb {
            return Err(CasError::Storage(format!(
                "expected VOLB DBLK, found {}",
                common.block_type.as_str()
            )));
        }
        if buf.len() < 73 {
            return Err(CasError::Storage(format!(
                "truncated VOLB DBLK: {} bytes",
                buf.len()
            )));
        }
        let dev_addr = TapeAddress::decode(&buf[56..60]);
        let vol_addr = TapeAddress::decode(&buf[60..64]);
        let mach_addr = TapeAddress::decode(&buf[64..68]);
        let mut date_bytes = [0u8; 5];
        date_bytes.copy_from_slice(&buf[68..73]);

        Ok(Self {
            volb_attributes: read_u32_le(buf, 52),
            device_name: read_mtf_string(buf, dev_addr, common.string_type),
            volume_name: read_mtf_string(buf, vol_addr, common.string_type),
            machine_name: read_mtf_string(buf, mach_addr, common.string_type),
            media_write_date: MtfDateTime::decode(&date_bytes),
            common,
        })
    }

    pub fn encode(&self, block_size: usize) -> Vec<u8> {
        let block_size = block_size.max(MTF_DEFAULT_BLOCK_SIZE);
        let base = 76usize;
        let mut strings = Vec::new();
        let dev_addr = push_mtf_string(&mut strings, base, &self.device_name, self.common.string_type);
        let vol_addr = push_mtf_string(&mut strings, base, &self.volume_name, self.common.string_type);
        let mach_addr = push_mtf_string(&mut strings, base, &self.machine_name, self.common.string_type);

        let first_event = align4(base + strings.len());
        let total_size = align_up(first_event + MTF_STREAM_HDR_SIZE, block_size);
        let mut buf = vec![0u8; total_size];

        let mut common = self.common.clone();
        common.block_type = DblkType::Volb;
        common.offset_to_first_event = first_event as u16;
        common.encode(&mut buf[0..52]);

        buf[52..56].copy_from_slice(&self.volb_attributes.to_le_bytes());
        dev_addr.encode(&mut buf[56..60]);
        vol_addr.encode(&mut buf[60..64]);
        mach_addr.encode(&mut buf[64..68]);
        buf[68..73].copy_from_slice(&self.media_write_date.encode());
        buf[base..base + strings.len()].copy_from_slice(&strings);

        let spad_len = (total_size - first_event - MTF_STREAM_HDR_SIZE) as u64;
        StreamHeader::new(*b"SPAD", spad_len)
            .encode(&mut buf[first_event..first_event + MTF_STREAM_HDR_SIZE]);
        buf
    }
}

/// `SFMB` Descriptor Block (Soft Filemark).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SfmbDblk {
    pub common: CommonDblkHeader,
    pub number_of_filemark_entries: u32,
    pub filemark_entries_used: u32,
    pub entries: Vec<u32>,
}

impl SfmbDblk {
    pub fn decode(buf: &[u8]) -> CasResult<Self> {
        let common = CommonDblkHeader::decode(buf)?;
        if common.block_type != DblkType::Sfmb {
            return Err(CasError::Storage(format!(
                "expected SFMB DBLK, found {}",
                common.block_type.as_str()
            )));
        }
        if buf.len() < 60 {
            return Err(CasError::Storage(format!(
                "truncated SFMB DBLK: {} bytes",
                buf.len()
            )));
        }
        let num = read_u32_le(buf, 52);
        let used = read_u32_le(buf, 56);
        let max_entries = ((buf.len() - 60) / 4).min(used as usize);
        let mut entries = Vec::with_capacity(max_entries);
        for i in 0..max_entries {
            entries.push(read_u32_le(buf, 60 + i * 4));
        }
        Ok(Self {
            common,
            number_of_filemark_entries: num,
            filemark_entries_used: used,
            entries,
        })
    }

    pub fn encode(&self, block_size: usize) -> Vec<u8> {
        let block_size = block_size.max(MTF_DEFAULT_BLOCK_SIZE);
        let needed = 60 + self.entries.len() * 4;
        let total = align_up(needed, block_size);
        let mut buf = vec![0u8; total];

        let mut common = self.common.clone();
        common.block_type = DblkType::Sfmb;
        common.offset_to_first_event = 0;
        common.encode(&mut buf[0..52]);

        let max_slots = ((total - 60) / 4) as u32;
        buf[52..56].copy_from_slice(&max_slots.to_le_bytes());
        buf[56..60].copy_from_slice(&(self.entries.len() as u32).to_le_bytes());
        for (i, entry) in self.entries.iter().enumerate() {
            let off = 60 + i * 4;
            buf[off..off + 4].copy_from_slice(&entry.to_le_bytes());
        }
        buf
    }
}

/// `ESET` Descriptor Block (End of Data Set).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EsetDblk {
    pub common: CommonDblkHeader,
    pub eset_attributes: u32,
    pub number_of_corrupt_files: u32,
    pub set_map_pba: u64,
    pub file_detail_pba: u64,
    pub fdd_media_sequence_number: u16,
    pub data_set_number: u16,
    pub media_write_date: MtfDateTime,
}

impl EsetDblk {
    pub fn decode(buf: &[u8]) -> CasResult<Self> {
        let common = CommonDblkHeader::decode(buf)?;
        if common.block_type != DblkType::Eset {
            return Err(CasError::Storage(format!(
                "expected ESET DBLK, found {}",
                common.block_type.as_str()
            )));
        }
        if buf.len() < 85 {
            return Err(CasError::Storage(format!(
                "truncated ESET DBLK: {} bytes",
                buf.len()
            )));
        }
        let mut date_bytes = [0u8; 5];
        date_bytes.copy_from_slice(&buf[80..85]);
        Ok(Self {
            common,
            eset_attributes: read_u32_le(buf, 52),
            number_of_corrupt_files: read_u32_le(buf, 56),
            set_map_pba: read_u64_le(buf, 60),
            file_detail_pba: read_u64_le(buf, 68),
            fdd_media_sequence_number: read_u16_le(buf, 76),
            data_set_number: read_u16_le(buf, 78),
            media_write_date: MtfDateTime::decode(&date_bytes),
        })
    }

    pub fn encode(&self, block_size: usize) -> Vec<u8> {
        let block_size = block_size.max(MTF_DEFAULT_BLOCK_SIZE);
        let first_event = 88usize;
        let total = align_up(first_event + MTF_STREAM_HDR_SIZE, block_size);
        let mut buf = vec![0u8; total];

        let mut common = self.common.clone();
        common.block_type = DblkType::Eset;
        common.offset_to_first_event = first_event as u16;
        common.encode(&mut buf[0..52]);

        buf[52..56].copy_from_slice(&self.eset_attributes.to_le_bytes());
        buf[56..60].copy_from_slice(&self.number_of_corrupt_files.to_le_bytes());
        buf[60..68].copy_from_slice(&self.set_map_pba.to_le_bytes());
        buf[68..76].copy_from_slice(&self.file_detail_pba.to_le_bytes());
        buf[76..78].copy_from_slice(&self.fdd_media_sequence_number.to_le_bytes());
        buf[78..80].copy_from_slice(&self.data_set_number.to_le_bytes());
        buf[80..85].copy_from_slice(&self.media_write_date.encode());

        let spad_len = (total - first_event - MTF_STREAM_HDR_SIZE) as u64;
        StreamHeader::new(*b"SPAD", spad_len)
            .encode(&mut buf[first_event..first_event + MTF_STREAM_HDR_SIZE]);
        buf
    }
}

/// `EOTM` Descriptor Block (End of Tape Media).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EotmDblk {
    pub common: CommonDblkHeader,
    pub last_eset_pba: u64,
    /// casSQL extension (bytes 60..64 of the EOTM block, 0 = absent): whole-file CRC32 of every
    /// byte in the container with these 4 bytes treated as zero. Stamped only for `WITH CHECKSUM`.
    pub file_crc32: u32,
}

impl EotmDblk {
    pub fn decode(buf: &[u8]) -> CasResult<Self> {
        let common = CommonDblkHeader::decode(buf)?;
        if common.block_type != DblkType::Eotm {
            return Err(CasError::Storage(format!(
                "expected EOTM DBLK, found {}",
                common.block_type.as_str()
            )));
        }
        if buf.len() < 60 {
            return Err(CasError::Storage(format!(
                "truncated EOTM DBLK: {} bytes",
                buf.len()
            )));
        }
        Ok(Self {
            common,
            last_eset_pba: read_u64_le(buf, 52),
            file_crc32: if buf.len() >= 64 { read_u32_le(buf, 60) } else { 0 },
        })
    }

    pub fn encode(&self, block_size: usize) -> Vec<u8> {
        let block_size = block_size.max(MTF_DEFAULT_BLOCK_SIZE);
        let first_event = 64usize;
        let total = align_up(first_event + MTF_STREAM_HDR_SIZE, block_size);
        let mut buf = vec![0u8; total];

        let mut common = self.common.clone();
        common.block_type = DblkType::Eotm;
        common.offset_to_first_event = first_event as u16;
        common.encode(&mut buf[0..52]);

        buf[52..60].copy_from_slice(&self.last_eset_pba.to_le_bytes());
        buf[60..64].copy_from_slice(&self.file_crc32.to_le_bytes());

        let spad_len = (total - first_event - MTF_STREAM_HDR_SIZE) as u64;
        StreamHeader::new(*b"SPAD", spad_len)
            .encode(&mut buf[first_event..first_event + MTF_STREAM_HDR_SIZE]);
        buf
    }
}

/// 22-byte MTF `STREAM` Header (`MTF_STREAM_HDR`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamHeader {
    pub stream_id: [u8; 4],
    pub fs_attributes: u16,
    pub media_format_attributes: u16,
    pub stream_length: u64,
    pub encryption_algorithm: u16,
    pub compression_algorithm: u16,
    pub header_checksum: u16,
}

impl StreamHeader {
    pub fn new(stream_id: [u8; 4], stream_length: u64) -> Self {
        Self {
            stream_id,
            fs_attributes: 0,
            media_format_attributes: 0,
            stream_length,
            encryption_algorithm: MTF_ENCRYPT_NONE,
            compression_algorithm: MTF_COMPRESS_NONE,
            header_checksum: 0,
        }
    }

    pub fn id_str(&self) -> String {
        String::from_utf8_lossy(&self.stream_id).to_string()
    }

    pub fn is_pad(&self) -> bool {
        &self.stream_id == b"SPAD"
    }

    pub fn decode(buf: &[u8]) -> CasResult<Self> {
        if buf.len() < MTF_STREAM_HDR_SIZE {
            return Err(CasError::Storage(format!(
                "truncated MTF STREAM header: expected {} bytes, got {}",
                MTF_STREAM_HDR_SIZE,
                buf.len()
            )));
        }
        let stored = read_u16_le(buf, 20);
        let computed = compute_xor16_checksum(&buf[0..20]);
        if stored != computed {
            let sid = String::from_utf8_lossy(&buf[0..4]);
            return Err(CasError::Storage(format!(
                "corrupted MTF STREAM '{}' header checksum mismatch: stored 0x{:04X}, computed 0x{:04X}",
                sid, stored, computed
            )));
        }
        let mut id = [0u8; 4];
        id.copy_from_slice(&buf[0..4]);
        Ok(Self {
            stream_id: id,
            fs_attributes: read_u16_le(buf, 4),
            media_format_attributes: read_u16_le(buf, 6),
            stream_length: read_u64_le(buf, 8),
            encryption_algorithm: read_u16_le(buf, 16),
            compression_algorithm: read_u16_le(buf, 18),
            header_checksum: stored,
        })
    }

    pub fn encode(&self, out: &mut [u8]) {
        assert!(out.len() >= MTF_STREAM_HDR_SIZE);
        out[0..4].copy_from_slice(&self.stream_id);
        out[4..6].copy_from_slice(&self.fs_attributes.to_le_bytes());
        out[6..8].copy_from_slice(&self.media_format_attributes.to_le_bytes());
        out[8..16].copy_from_slice(&self.stream_length.to_le_bytes());
        out[16..18].copy_from_slice(&self.encryption_algorithm.to_le_bytes());
        out[18..20].copy_from_slice(&self.compression_algorithm.to_le_bytes());
        let csum = compute_xor16_checksum(&out[0..20]);
        out[20..22].copy_from_slice(&csum.to_le_bytes());
    }
}

/// A parsed MTF stream entry (header + byte offset of its payload in the file).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MtfStreamRef {
    pub header: StreamHeader,
    pub data_offset: u64,
}

/// A parsed backup set (`SSET` .. `ESET`) inside an MTF container.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MtfBackupSet {
    pub set_index: usize,
    pub sset_offset: u64,
    pub sset: SsetDblk,
    pub volb: Option<VolbDblk>,
    pub streams: Vec<MtfStreamRef>,
    pub eset: Option<EsetDblk>,
}

impl MtfBackupSet {
    pub fn has_stream(&self, id: &[u8; 4]) -> bool {
        self.streams.iter().any(|s| &s.header.stream_id == id)
    }

    pub fn find_stream(&self, id: &[u8; 4]) -> Option<&MtfStreamRef> {
        self.streams.iter().find(|s| &s.header.stream_id == id)
    }

    pub fn stream_ids(&self) -> Vec<String> {
        self.streams.iter().map(|s| s.header.id_str()).collect()
    }

    pub fn is_sql_server_format(&self) -> bool {
        self.has_stream(b"MQDA") || self.has_stream(b"MSCI") || self.has_stream(b"MQCI")
    }

    pub fn is_cassql_format(&self) -> bool {
        self.has_stream(b"CSMD") || self.has_stream(b"CSPG") || self.has_stream(b"CSQL")
    }

    pub fn has_compression(&self) -> bool {
        self.sset.is_compressed()
            || self.streams.iter().any(|s| {
                s.header.compression_algorithm != MTF_COMPRESS_NONE
                    || (s.header.media_format_attributes & MTF_STREAM_COMPRESSED) != 0
            })
    }

    pub fn has_encryption(&self) -> bool {
        self.sset.is_encrypted()
            || self.streams.iter().any(|s| {
                s.header.encryption_algorithm != MTF_ENCRYPT_NONE
                    || (s.header.media_format_attributes & MTF_STREAM_ENCRYPTED) != 0
            })
    }
}

/// Parsed structure of an entire MTF 1.0 container (potentially containing multiple backup sets).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MtfContainer {
    pub file_size: u64,
    pub block_size: usize,
    pub tape: TapeDblk,
    pub sets: Vec<MtfBackupSet>,
    pub sfmb_count: usize,
    pub eotm: Option<EotmDblk>,
    pub eotm_offset: Option<u64>,
    pub warnings: Vec<String>,
}

impl MtfContainer {
    pub fn is_sql_server_backup(&self) -> bool {
        self.tape.is_sql_server() || self.sets.iter().any(|s| s.is_sql_server_format())
    }

    pub fn is_cassql_backup(&self) -> bool {
        self.tape.is_cassql() || self.sets.iter().any(|s| s.is_cassql_format())
    }

    /// Fetch backup set by 1-based SQL Server `FILE = n` position.
    pub fn get_set(&self, file_number: usize) -> CasResult<&MtfBackupSet> {
        if file_number == 0 || file_number > self.sets.len() {
            return Err(CasError::Invalid(format!(
                "backup set FILE = {} out of range (container has {} backup set(s))",
                file_number,
                self.sets.len()
            )));
        }
        Ok(&self.sets[file_number - 1])
    }
}

/// Read the raw payload of a specific `MtfStreamRef` from any seekable reader.
pub fn read_stream_data<R: Read + Seek>(reader: &mut R, stream: &MtfStreamRef) -> CasResult<Vec<u8>> {
    reader.seek(SeekFrom::Start(stream.data_offset))?;
    let len = usize::try_from(stream.header.stream_length)
        .map_err(|_| CasError::Storage("MTF stream length overflows usize".into()))?;
    let mut data = vec![0u8; len];
    reader.read_exact(&mut data).map_err(|e| {
        CasError::Storage(format!(
            "truncated MTF stream '{}' payload (expected {} bytes at offset {}): {}",
            stream.header.id_str(),
            len,
            stream.data_offset,
            e
        ))
    })?;
    Ok(data)
}

/// Parse an entire MTF 1.0 container from a seekable reader, validating every DBLK and STREAM
/// header checksum and rejecting truncated or corrupted blocks.
pub fn parse_mtf_container<R: Read + Seek>(reader: &mut R) -> CasResult<MtfContainer> {
    let file_size = reader.seek(SeekFrom::End(0))?;
    if file_size < MTF_COMMON_HDR_SIZE as u64 {
        return Err(CasError::Storage(format!(
            "file too small ({} bytes) to be a valid MTF 1.0 container",
            file_size
        )));
    }
    reader.seek(SeekFrom::Start(0))?;

    // Read initial 1024-byte (or available) buffer for TAPE DBLK.
    let initial_len = (file_size as usize).min(4096);
    let mut head_buf = vec![0u8; initial_len];
    reader.read_exact(&mut head_buf)?;

    if &head_buf[0..4] != b"TAPE" {
        let sig = String::from_utf8_lossy(&head_buf[0..4]);
        return Err(CasError::Storage(format!(
            "invalid MTF signature '{}': expected 'TAPE' at offset 0",
            sig
        )));
    }

    let tape = TapeDblk::decode(&head_buf)?;
    let block_size = tape.block_size().max(512);
    let mut warnings = Vec::new();

    // Advance past TAPE DBLK (and any attached streams).
    let mut cursor = advance_after_dblk(reader, 0, &tape.common, block_size, file_size, &mut None)?;

    let mut sets: Vec<MtfBackupSet> = Vec::new();
    let mut current_set: Option<MtfBackupSet> = None;
    let mut sfmb_count = 0usize;
    let mut eotm: Option<EotmDblk> = None;
    let mut eotm_offset: Option<u64> = None;

    while cursor < file_size {
        if file_size - cursor < MTF_COMMON_HDR_SIZE as u64 {
            // Trailing zero padding at EOF is allowed only if all remaining bytes are 0;
            // otherwise it is a truncated DBLK!
            let rem = (file_size - cursor) as usize;
            let mut tail = vec![0u8; rem];
            reader.seek(SeekFrom::Start(cursor))?;
            reader.read_exact(&mut tail)?;
            if tail.iter().all(|&b| b == 0) {
                break;
            }
            return Err(CasError::Storage(format!(
                "truncated MTF DBLK at offset {}: only {} bytes remaining",
                cursor, rem
            )));
        }

        let read_len = ((file_size - cursor) as usize).min(block_size.max(2048));
        let mut blk = vec![0u8; read_len];
        reader.seek(SeekFrom::Start(cursor))?;
        reader.read_exact(&mut blk)?;

        // Check for zero-filled alignment padding between sets / at end of file.
        if blk[0..4] == [0, 0, 0, 0] && blk.iter().all(|&b| b == 0) {
            cursor = align_up_u64(cursor + blk.len() as u64, block_size as u64);
            continue;
        }

        let common = CommonDblkHeader::decode(&blk)?;
        match common.block_type {
            DblkType::Sset => {
                if let Some(prev) = current_set.take() {
                    warnings.push(format!(
                        "backup set {} missing closing ESET block before next SSET",
                        prev.set_index
                    ));
                    sets.push(prev);
                }
                let sset = SsetDblk::decode(&blk)?;
                let sset_offset = sset
                    .physical_block_address
                    .checked_mul(block_size as u64)
                    .ok_or_else(|| {
                        CasError::Storage(format!(
                            "MTF SSET physical_block_address ({}) overflows byte offset for block_size {}",
                            sset.physical_block_address, block_size
                        ))
                    })?;
                let mut streams = Vec::new();
                cursor = advance_after_dblk(
                    reader,
                    cursor,
                    &sset.common,
                    block_size,
                    file_size,
                    &mut Some(&mut streams),
                )?;
                let set_index = sets.len() + 1;
                current_set = Some(MtfBackupSet {
                    set_index,
                    sset_offset,
                    sset,
                    volb: None,
                    streams,
                    eset: None,
                });
            }
            DblkType::Volb => {
                let volb = VolbDblk::decode(&blk)?;
                let mut streams = Vec::new();
                cursor = advance_after_dblk(
                    reader,
                    cursor,
                    &volb.common,
                    block_size,
                    file_size,
                    &mut Some(&mut streams),
                )?;
                if let Some(ref mut set) = current_set {
                    set.volb = Some(volb);
                    set.streams.extend(streams);
                }
            }
            DblkType::Sfmb => {
                let _sfmb = SfmbDblk::decode(&blk)?;
                sfmb_count += 1;
                cursor = advance_after_dblk(reader, cursor, &common, block_size, file_size, &mut None)?;
            }
            DblkType::Eset => {
                let eset = EsetDblk::decode(&blk)?;
                cursor = advance_after_dblk(reader, cursor, &eset.common, block_size, file_size, &mut None)?;
                if let Some(mut set) = current_set.take() {
                    set.eset = Some(eset);
                    sets.push(set);
                } else {
                    warnings.push("encountered orphan ESET without matching SSET".into());
                }
            }
            DblkType::Eotm => {
                let parsed = EotmDblk::decode(&blk)?;
                eotm_offset = Some(cursor);
                eotm = Some(parsed);
                if let Some(prev) = current_set.take() {
                    warnings.push(format!(
                        "backup set {} missing closing ESET block before EOTM",
                        prev.set_index
                    ));
                    sets.push(prev);
                }
                break;
            }
            DblkType::Tape => {
                // Unexpected second TAPE in single file: advance past it cleanly.
                warnings.push(format!("unexpected additional TAPE block at offset {}", cursor));
                cursor = advance_after_dblk(reader, cursor, &common, block_size, file_size, &mut None)?;
            }
            DblkType::Unknown(_) => {
                // Standard MTF allows DIRB/FILE/CFIL/ESPB/vendor DBLKs; parse their streams too!
                let mut streams = Vec::new();
                cursor = advance_after_dblk(
                    reader,
                    cursor,
                    &common,
                    block_size,
                    file_size,
                    &mut Some(&mut streams),
                )?;
                if let Some(ref mut set) = current_set {
                    set.streams.extend(streams);
                }
            }
        }
    }

    if let Some(unclosed) = current_set.take() {
        warnings.push(format!(
            "backup set {} did not have a closing ESET descriptor block",
            unclosed.set_index
        ));
        sets.push(unclosed);
    }

    Ok(MtfContainer {
        file_size,
        block_size,
        tape,
        sets,
        sfmb_count,
        eotm,
        eotm_offset,
        warnings,
    })
}

/// Walk streams attached to a DBLK starting at `dblk_offset + common.offset_to_first_event`,
/// validating every 22-byte STREAM header checksum and verifying payload bounds.
fn advance_after_dblk<R: Read + Seek>(
    reader: &mut R,
    dblk_offset: u64,
    common: &CommonDblkHeader,
    block_size: usize,
    file_size: u64,
    out_streams: &mut Option<&mut Vec<MtfStreamRef>>,
) -> CasResult<u64> {
    let first_event = common.offset_to_first_event as u64;
    if first_event == 0 {
        let next = dblk_offset
            .checked_add(block_size as u64)
            .ok_or_else(|| CasError::Storage("MTF DBLK offset overflow".into()))?;
        return Ok(align_up_u64(next, block_size as u64));
    }
    let mut pos = dblk_offset
        .checked_add(first_event)
        .ok_or_else(|| CasError::Storage("MTF DBLK offset_to_first_event overflow".into()))?;
    if pos > file_size {
        return Err(CasError::Storage(format!(
            "MTF DBLK '{}' offset_to_first_event ({}) exceeds file size ({})",
            common.block_type.as_str(),
            pos,
            file_size
        )));
    }

    loop {
        let hdr_end = pos.checked_add(MTF_STREAM_HDR_SIZE as u64).ok_or_else(|| {
            CasError::Storage(format!("MTF STREAM header offset overflow at {}", pos))
        })?;
        if hdr_end > file_size {
            return Err(CasError::Storage(format!(
                "truncated MTF STREAM header at offset {} (file size {})",
                pos, file_size
            )));
        }
        let mut sh_buf = [0u8; MTF_STREAM_HDR_SIZE];
        reader.seek(SeekFrom::Start(pos))?;
        reader.read_exact(&mut sh_buf)?;
        let sh = StreamHeader::decode(&sh_buf)?;
        let data_offset = pos + MTF_STREAM_HDR_SIZE as u64;
        let data_end = data_offset.checked_add(sh.stream_length).ok_or_else(|| {
            CasError::Storage(format!("MTF stream '{}' length overflow", sh.id_str()))
        })?;
        if data_end > file_size {
            return Err(CasError::Storage(format!(
                "truncated MTF stream '{}' payload at offset {}: declared {} bytes exceeds file size {}",
                sh.id_str(),
                data_offset,
                sh.stream_length,
                file_size
            )));
        }

        if sh.is_pad() {
            // SPAD ends the stream chain for this DBLK and brings us to the next block boundary.
            let next = align_up_u64(data_end, block_size as u64);
            return Ok(next);
        }

        if let Some(ref mut list) = out_streams {
            list.push(MtfStreamRef {
                header: sh,
                data_offset,
            });
        }

        // Next stream header starts at 4-byte aligned offset after payload.
        pos = align4_u64(data_end);
        if pos >= file_size {
            return Ok(file_size);
        }
    }
}

/// Specification for one stream to be written into an MTF backup set.
#[derive(Debug, Clone)]
pub struct MtfStreamWrite<'a> {
    pub stream_id: [u8; 4],
    pub media_format_attributes: u16,
    pub encryption_algorithm: u16,
    pub compression_algorithm: u16,
    pub payload: &'a [u8],
}

/// High-level MTF 1.0 Writer supporting both fresh (`INIT`) container creation and
/// multi-set (`NOINIT`) append (overwriting the prior `EOTM` block cleanly).
pub struct MtfWriter<W: Write + Seek> {
    writer: W,
    block_size: usize,
    next_control_id: u32,
    next_set_number: u16,
}

impl<W: Write + Seek> MtfWriter<W> {
    /// Initialize a brand-new MTF 1.0 container (`WITH INIT`), writing the `TAPE` DBLK at offset 0.
    pub fn create(mut writer: W, tape: &TapeDblk) -> CasResult<Self> {
        let block_size = tape.block_size().max(MTF_DEFAULT_BLOCK_SIZE);
        writer.seek(SeekFrom::Start(0))?;
        let encoded = tape.encode();
        writer.write_all(&encoded)?;
        Ok(Self {
            writer,
            block_size,
            next_control_id: 2,
            next_set_number: 1,
        })
    }

    /// Open an existing MTF 1.0 container for appending a new backup set (`WITH NOINIT`).
    /// Positions the writer at the previous `EOTM` offset (or end of file aligned to `block_size`)
    /// so the newly appended set becomes `FILE = N + 1`.
    pub fn open_for_append(mut writer: W, existing: &MtfContainer) -> CasResult<Self> {
        let block_size = existing.block_size.max(MTF_DEFAULT_BLOCK_SIZE);
        let append_pos = existing
            .eotm_offset
            .unwrap_or_else(|| align_up_u64(existing.file_size, block_size as u64));
        writer.seek(SeekFrom::Start(append_pos))?;
        let next_set_number = (existing.sets.len() as u16).saturating_add(1);
        let next_control_id = (existing.sets.len() as u32 * 4) + 10;
        Ok(Self {
            writer,
            block_size,
            next_control_id,
            next_set_number,
        })
    }

    pub fn next_set_number(&self) -> u16 {
        self.next_set_number
    }

    /// Write a complete backup set (`SSET` + streams + `SPAD` + `VOLB` + `ESET` + `SFMB`).
    /// Returns `(set_number, eset_pba)`.
    pub fn write_backup_set(
        &mut self,
        mut sset: SsetDblk,
        volb: Option<VolbDblk>,
        streams: &[MtfStreamWrite<'_>],
    ) -> CasResult<(u16, u64)> {
        let pos = self.writer.stream_position()?;
        let aligned_pos = align_up_u64(pos, self.block_size as u64);
        if aligned_pos > pos {
            let pad = vec![0u8; (aligned_pos - pos) as usize];
            self.writer.write_all(&pad)?;
        }

        let set_number = self.next_set_number;
        let sset_pba = aligned_pos / self.block_size as u64;
        sset.data_set_number = set_number;
        sset.physical_block_address = sset_pba;
        sset.common.format_logical_address = sset_pba;
        sset.common.control_block_id = self.next_control_id;
        self.next_control_id += 1;

        let sset_hdr = sset.encode_header_only();
        self.writer.write_all(&sset_hdr)?;
        let mut cursor = aligned_pos + sset_hdr.len() as u64;

        // Write every payload stream with 22-byte MTF STREAM header + 4-byte inter-stream alignment.
        for s in streams {
            let mut sh = StreamHeader::new(s.stream_id, s.payload.len() as u64);
            sh.media_format_attributes = s.media_format_attributes;
            sh.encryption_algorithm = s.encryption_algorithm;
            sh.compression_algorithm = s.compression_algorithm;
            let mut sh_buf = [0u8; MTF_STREAM_HDR_SIZE];
            sh.encode(&mut sh_buf);
            self.writer.write_all(&sh_buf)?;
            self.writer.write_all(s.payload)?;
            cursor += MTF_STREAM_HDR_SIZE as u64 + s.payload.len() as u64;

            let next4 = align4_u64(cursor);
            if next4 > cursor {
                let pad = [0u8; 4];
                self.writer.write_all(&pad[..(next4 - cursor) as usize])?;
                cursor = next4;
            }
        }

        // Write terminating SPAD stream to reach next block_size alignment boundary.
        let after_spad_hdr = cursor + MTF_STREAM_HDR_SIZE as u64;
        let block_end = align_up_u64(after_spad_hdr, self.block_size as u64);
        let spad_len = block_end - after_spad_hdr;
        let mut spad_hdr = [0u8; MTF_STREAM_HDR_SIZE];
        StreamHeader::new(*b"SPAD", spad_len).encode(&mut spad_hdr);
        self.writer.write_all(&spad_hdr)?;
        if spad_len > 0 {
            let zeros = vec![0u8; spad_len as usize];
            self.writer.write_all(&zeros)?;
        }

        // Optional VOLB block
        if let Some(mut v) = volb {
            let vol_pos = self.writer.stream_position()?;
            v.common.format_logical_address = vol_pos / self.block_size as u64;
            v.common.control_block_id = self.next_control_id;
            self.next_control_id += 1;
            self.writer.write_all(&v.encode(self.block_size))?;
        }

        // Write ESET block
        let eset_pos = self.writer.stream_position()?;
        let eset_pba = eset_pos / self.block_size as u64;
        let eset = EsetDblk {
            common: CommonDblkHeader::new(DblkType::Eset, eset_pba, self.next_control_id),
            eset_attributes: 0,
            number_of_corrupt_files: 0,
            set_map_pba: 0,
            file_detail_pba: 0,
            fdd_media_sequence_number: 1,
            data_set_number: set_number,
            media_write_date: MtfDateTime::now(),
        };
        self.next_control_id += 1;
        self.writer.write_all(&eset.encode(self.block_size))?;

        // Write SFMB (Soft Filemark) block
        let sfmb_pos = self.writer.stream_position()?;
        let sfmb_pba = sfmb_pos / self.block_size as u64;
        let sfmb = SfmbDblk {
            common: CommonDblkHeader::new(DblkType::Sfmb, sfmb_pba, self.next_control_id),
            number_of_filemark_entries: 1,
            filemark_entries_used: 1,
            entries: vec![eset_pba as u32],
        };
        self.next_control_id += 1;
        self.writer.write_all(&sfmb.encode(self.block_size))?;

        self.next_set_number = self.next_set_number.saturating_add(1);
        Ok((set_number, eset_pba))
    }

    /// Write the closing `EOTM` trailer block and flush the underlying writer.
    pub fn finish(mut self, last_eset_pba: u64) -> CasResult<W> {
        let pos = self.writer.stream_position()?;
        let aligned = align_up_u64(pos, self.block_size as u64);
        if aligned > pos {
            let pad = vec![0u8; (aligned - pos) as usize];
            self.writer.write_all(&pad)?;
        }
        let eotm_pba = aligned / self.block_size as u64;
        let eotm = EotmDblk {
            common: CommonDblkHeader::new(DblkType::Eotm, eotm_pba, self.next_control_id),
            last_eset_pba,
            file_crc32: 0,
        };
        self.writer.write_all(&eotm.encode(self.block_size))?;
        self.writer.flush()?;
        Ok(self.writer)
    }
}

/// Compute the MTF 1.0 16-bit XOR checksum over an even-length byte slice.
pub fn compute_xor16_checksum(bytes: &[u8]) -> u16 {
    let mut acc: u16 = 0;
    for &chunk in bytes.as_chunks::<2>().0 {
        let word = u16::from_le_bytes(chunk);
        acc ^= word;
    }
    acc
}

fn read_u16_le(b: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([b[off], b[off + 1]])
}

fn read_u32_le(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

fn read_u64_le(b: &[u8], off: usize) -> u64 {
    u64::from_le_bytes([
        b[off],
        b[off + 1],
        b[off + 2],
        b[off + 3],
        b[off + 4],
        b[off + 5],
        b[off + 6],
        b[off + 7],
    ])
}

fn align4(v: usize) -> usize {
    (v + 3) & !3
}

fn align4_u64(v: u64) -> u64 {
    v.saturating_add(3) & !3
}

fn align_up(v: usize, align: usize) -> usize {
    if align == 0 {
        return v;
    }
    let rem = v % align;
    if rem == 0 {
        v
    } else {
        v.saturating_add(align - rem)
    }
}

fn align_up_u64(v: u64, align: u64) -> u64 {
    if align == 0 {
        return v;
    }
    let rem = v % align;
    if rem == 0 {
        v
    } else {
        v.saturating_add(align - rem)
    }
}

fn push_mtf_string(strings: &mut Vec<u8>, base_offset: usize, s: &str, string_type: u8) -> TapeAddress {
    if s.is_empty() || string_type == MTF_STRING_NONE {
        return TapeAddress::default();
    }
    let offset = (base_offset + strings.len()) as u16;
    if string_type == MTF_STRING_UNICODE {
        let units: Vec<u16> = s.encode_utf16().collect();
        for u in &units {
            strings.extend_from_slice(&u.to_le_bytes());
        }
        TapeAddress {
            size: (units.len() * 2) as u16,
            offset,
        }
    } else {
        let bytes = s.as_bytes();
        strings.extend_from_slice(bytes);
        TapeAddress {
            size: bytes.len() as u16,
            offset,
        }
    }
}

fn read_mtf_string(buf: &[u8], addr: TapeAddress, string_type: u8) -> String {
    if addr.size == 0 || string_type == MTF_STRING_NONE {
        return String::new();
    }
    let start = addr.offset as usize;
    let end = start.saturating_add(addr.size as usize);
    if start >= buf.len() || end > buf.len() {
        return String::new();
    }
    let slice = &buf[start..end];
    if string_type == MTF_STRING_UNICODE {
        let units: Vec<u16> = slice
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&c| u16::from_le_bytes(c))
            .collect();
        String::from_utf16_lossy(&units)
            .trim_end_matches('\0')
            .to_string()
    } else {
        String::from_utf8_lossy(slice)
            .trim_end_matches('\0')
            .to_string()
    }
}
