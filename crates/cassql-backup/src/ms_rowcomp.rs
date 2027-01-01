//! SQL Server column-descriptor records and page compression information.

use crate::sql_page::{SqlPage, SQL_PAGE_HEADER_SIZE, SQL_PAGE_SIZE};
use crate::{codepage, mdf_types};
use cassql_core::{CasError, CasResult};
use cassql_types::SqlValue;
use std::borrow::Cow;
use std::collections::BTreeMap;

/// The error is the reason, ready for the note about the table and column.
pub(crate) type Decoded<T> = Result<T, &'static str>;

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Column<'a> {
    Null,
    Empty,
    Bit,
    Short(&'a [u8]),
    Long { bytes: &'a [u8], flags: u16 },
    Dictionary(u8),
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Record<'a> {
    pub columns: Vec<Column<'a>>,
    pub forwarded_from: Option<Rid>,
    pub version: Option<&'a [u8]>,
    size: usize,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Slot<'a> {
    Data(Record<'a>),
    Ghost,
    Forwarding(Rid),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Rid {
    pub file: u16,
    pub page: u32,
    pub slot: u16,
}

fn rid(bytes: &[u8], pos: &mut usize) -> Decoded<Rid> {
    let page = u32::from_le_bytes(array(take(bytes, pos, 4)?)?);
    let file = word(bytes, pos)?;
    let slot = word(bytes, pos)?;
    Ok(Rid { file, page, slot })
}

fn take<'a>(bytes: &'a [u8], pos: &mut usize, len: usize) -> Decoded<&'a [u8]> {
    let end = pos.checked_add(len).ok_or("length overflow")?;
    let out = bytes.get(*pos..end).ok_or("truncated")?;
    *pos = end;
    Ok(out)
}

fn word(bytes: &[u8], pos: &mut usize) -> Decoded<u16> {
    let b = take(bytes, pos, 2)?;
    Ok(u16::from_le_bytes([b[0], b[1]]))
}

fn array<const N: usize>(bytes: &[u8]) -> Decoded<[u8; N]> {
    bytes.try_into().map_err(|_| "unexpected field width")
}

pub(crate) fn parse_slot(bytes: &[u8]) -> Decoded<Slot<'_>> {
    let header = *bytes.first().ok_or("empty slot")?;
    if header & 1 == 0 {
        return Err("not a column-descriptor record");
    }
    if header & 0xc0 != 0 {
        return Err("unknown column-descriptor record flags");
    }
    match header & 0x1c {
        0 | 0x10 => parse(bytes).map(Slot::Data),
        0x08 => rid(bytes, &mut 1).map(Slot::Forwarding),
        // 0x04 = ghost version (a row deleted under snapshot isolation), 0x0c = ghost data
        0x04 | 0x0c => Ok(Slot::Ghost),
        _ => Err("unknown column-descriptor record kind"),
    }
}

/// Parses the descriptor and data regions, preserving type- and page-specific encodings.
fn parse(bytes: &[u8]) -> Decoded<Record<'_>> {
    let mut pos = 0;
    let header = take(bytes, &mut pos, 1)?[0];
    if header & 1 == 0 {
        return Err("not a column-descriptor record");
    }
    let count_first = take(bytes, &mut pos, 1)?[0];
    let count = if count_first & 0x80 != 0 {
        ((count_first as usize & 0x7f) << 8) | take(bytes, &mut pos, 1)?[0] as usize
    } else {
        count_first as usize
    };
    let descriptors = take(bytes, &mut pos, count.div_ceil(2))?;
    let clusters = count.saturating_sub(1) / 30;
    let short_clusters = take(bytes, &mut pos, clusters)?;
    let mut columns = Vec::with_capacity(count);
    let mut short_group_start = pos;
    let mut long_count = 0usize;
    for i in 0..count {
        if i > 0 && i % 30 == 0 {
            if pos - short_group_start != short_clusters[i / 30 - 1] as usize {
                return Err("short cluster length mismatch");
            }
            short_group_start = pos;
        }
        let d = (descriptors[i / 2] >> (4 * (i % 2))) & 15;
        columns.push(match d {
            0 => Column::Null,
            1 => Column::Empty,
            2..=9 => Column::Short(take(bytes, &mut pos, (d - 1) as usize)?),
            10 => {
                long_count += 1;
                Column::Long { bytes: &[], flags: 0 }
            }
            11 => Column::Bit,
            12 => Column::Dictionary(take(bytes, &mut pos, 1)?[0]),
            _ => return Err("unknown column descriptor"),
        });
    }
    if long_count != 0 {
        if header & 0x20 == 0 {
            return Err("missing long-data flag");
        }
        let marker = take(bytes, &mut pos, 1)?[0];
        if marker != 1 {
            return Err("unknown long-data header");
        }
        if word(bytes, &mut pos)? as usize != long_count {
            return Err("long-data count mismatch");
        }
        let mut offsets = Vec::with_capacity(long_count);
        for _ in 0..long_count {
            offsets.push(word(bytes, &mut pos)?);
        }
        let long_clusters = take(bytes, &mut pos, clusters)?;
        let base = pos;
        let mut last = 0usize;
        let mut n = 0usize;
        for (i, column) in columns.iter_mut().enumerate() {
            if i > 0 && i % 30 == 0 {
                let from = (i / 30 - 1) * 30;
                let expected = descriptors_between(descriptors, from, i);
                if long_clusters[i / 30 - 1] as usize != expected {
                    return Err("long cluster count mismatch");
                }
            }
            if matches!(column, Column::Long { .. }) {
                let raw = offsets[n];
                let end = (raw & 0x3fff) as usize;
                if end < last {
                    return Err("long-data offsets out of order");
                }
                let start = base.checked_add(last).ok_or("length overflow")?;
                let finish = base.checked_add(end).ok_or("length overflow")?;
                let value = bytes.get(start..finish).ok_or("truncated long data")?;
                *column = Column::Long { bytes: value, flags: raw & 0xc000 };
                last = end;
                n += 1;
            }
        }
        pos += last;
    } else if header & 0x20 != 0 {
        return Err("long-data flag without long columns");
    }
    // A forwarded heap row carries the eight-byte RID of its original slot, after the payload.
    let forwarded_from = if header & 0x10 != 0 { Some(rid(bytes, &mut pos)?) } else { None };
    let version = if header & 0x02 != 0 { Some(take(bytes, &mut pos, 14)?) } else { None };
    Ok(Record { columns, forwarded_from, version, size: pos })
}

fn descriptors_between(descriptors: &[u8], start: usize, end: usize) -> usize {
    (start..end).filter(|&i| (descriptors[i / 2] >> (4 * (i % 2))) & 15 == 10).count()
}

#[derive(Default)]
pub(crate) struct PageCompression<'a> {
    pub size: usize,
    anchor: Vec<Option<&'a [u8]>>,
    dictionary: Vec<&'a [u8]>,
}

/// CI is at offset 96 only when m_typeFlagBits has 0x80 set.
impl<'a> PageCompression<'a> {
    pub(crate) fn parse(bytes: &'a [u8]) -> Decoded<Self> {
        let mut pos = 0;
        let flags = take(bytes, &mut pos, 1)?[0];
        if flags & !7 != 0 || flags & 6 == 0 {
            return Err("unknown compression information flags");
        }
        let _modifications = word(bytes, &mut pos)?;
        let dictionary_at = if flags & 6 == 6 { Some(word(bytes, &mut pos)? as usize) } else { None };
        let size = word(bytes, &mut pos)? as usize;
        let ci = bytes.get(..size).ok_or("truncated compression information")?;
        let anchor = if flags & 2 != 0 {
            let end = dictionary_at.unwrap_or(size);
            let anchor = parse(ci.get(pos..end).ok_or("invalid anchor offset")?)?;
            pos += anchor.size;
            if pos != end {
                return Err("anchor length mismatch");
            }
            anchor.columns.into_iter().map(|column| match column {
                Column::Null => Ok(None),
                Column::Short(bytes) | Column::Long { bytes, flags: 0 } => Ok(Some(bytes)),
                _ => Err("invalid anchor column"),
            }).collect::<Decoded<Vec<_>>>()?
        } else {
            Vec::new()
        };
        let mut dictionary = Vec::new();
        if flags & 4 != 0 {
            let bytes = ci.get(pos..).ok_or("invalid dictionary offset")?;
            let mut index = 0;
            let count = word(bytes, &mut index)? as usize;
            let mut start = 2 + count * 2;
            for _ in 0..count {
                let end = word(bytes, &mut index)? as usize;
                dictionary.push(bytes.get(start..end).ok_or("invalid dictionary entry")?);
                start = end;
            }
            if start != bytes.len() {
                return Err("dictionary length mismatch");
            }
        }
        Ok(Self { size, anchor, dictionary })
    }

    pub(crate) fn expand<'b>(&'b self, index: usize, column: &'b Column<'a>, stats: &mut CompressionStats) -> Decoded<Payload<'b>> {
        let bytes = match *column {
            Column::Null => return Ok(Payload::Null),
            Column::Bit => return Ok(Payload::True),
            Column::Empty => &[],
            Column::Short(bytes) | Column::Long { bytes, flags: 0 } => bytes,
            Column::Long { bytes, flags: 0x8000 } => return Ok(Payload::OffRow(bytes)),
            Column::Long { .. } => return Err("unknown long-data flags"),
            Column::Dictionary(symbol) => {
                stats.dictionary += 1;
                self.dictionary.get(symbol as usize).copied().ok_or("invalid dictionary symbol")?
            }
        };
        let Some(anchor) = self.anchor.get(index).copied().flatten() else {
            return Ok(Payload::Inline(Cow::Borrowed(bytes)));
        };
        let Some((first, _)) = bytes.split_first() else {
            stats.prefix += 1;
            return Ok(Payload::Inline(Cow::Borrowed(anchor)));
        };
        let mut pos = 1;
        let len = if first & 0x80 != 0 {
            (usize::from(first & 0x7f) << 8) | usize::from(take(bytes, &mut pos, 1)?[0])
        } else {
            usize::from(*first)
        };
        let prefix = anchor.get(..len).ok_or("prefix longer than anchor")?;
        let suffix = &bytes[pos..];
        if prefix.is_empty() {
            return Ok(Payload::Inline(Cow::Borrowed(suffix)));
        }
        stats.prefix += 1;
        if matches!(column, Column::Dictionary(_)) {
            stats.prefix_and_dictionary += 1;
        }
        if suffix.is_empty() {
            Ok(Payload::Inline(Cow::Borrowed(prefix)))
        } else {
            Ok(Payload::Inline(Cow::Owned([prefix, suffix].concat())))
        }
    }
}

pub(crate) enum Payload<'a> {
    Null,
    True,
    Inline(Cow<'a, [u8]>),
    OffRow(&'a [u8]),
}

#[derive(Debug, Default)]
pub(crate) struct CompressionStats {
    pub prefix: u64,
    pub dictionary: u64,
    pub prefix_and_dictionary: u64,
    pub scsu: u64,
    /// Unpaired UTF-16 surrogates replaced by U+FFFD: `SqlValue::String` cannot hold them.
    replaced_surrogates: u64,
    /// Values that lost a surrogate, by index into the `columns` of [`read_page`].
    pub replaced: BTreeMap<usize, u64>,
}

/// The sign bit of a reduced signed integer is flipped in its first (most significant) byte.
fn signed(bytes: &[u8], width: usize) -> Decoded<i64> {
    if bytes.len() > width || width > 8 {
        return Err("oversized reduced integer");
    }
    let Some((&first, rest)) = bytes.split_first() else { return Ok(0) };
    Ok(rest.iter().fold((first ^ 0x80) as i8 as i64, |n, &byte| (n << 8) | i64::from(byte)))
}

fn decimal(bytes: &[u8], precision: u8, scale: u8) -> Decoded<SqlValue> {
    if !(1..=38).contains(&precision) || scale > precision {
        return Err("invalid decimal precision or scale");
    }
    let Some((&header, digits)) = bytes.split_first() else { return Ok(SqlValue::Decimal { value: 0, scale }) };
    // The exponent is the number of decimal digits before the point, biased by 0x3f.
    // The significand is packed big-endian, three decimal digits per 10 bits, zero-filled on
    // the right. Whole zero bytes at the end are omitted (1 => c0 19, 11 => c1 1b 80).
    let exponent = i32::from(header & 0x7f) - 0x3f;
    if digits.is_empty() || digits.len() > 17 || !(-37..=38).contains(&exponent) {
        return Err("invalid compressed decimal");
    }
    let mut buffer = 0u32;
    let mut bits = 0;
    let mut value = 0i128;
    let mut places = exponent + i32::from(scale);
    for &byte in digits.iter().chain(std::iter::once(&0)) {
        buffer = (buffer << 8) | u32::from(byte);
        bits += 8;
        if bits >= 10 {
            bits -= 10;
            let group = i128::from(buffer >> bits & 0x3ff);
            if group > 999 {
                return Err("invalid decimal digit group");
            }
            let n = places.clamp(0, 3) as u32;
            let divisor = 10i128.pow(3 - n);
            if group % divisor != 0 {
                return Err("decimal exceeds the declared scale");
            }
            value = value.checked_mul(10i128.pow(n)).and_then(|v| v.checked_add(group / divisor))
                .ok_or("decimal overflow")?;
            places -= n as i32;
        }
    }
    if places > 0 {
        value = 10i128.checked_pow(places as u32).and_then(|m| value.checked_mul(m))
            .ok_or("decimal overflow")?;
    }
    if value >= 10i128.pow(u32::from(precision)) {
        return Err("decimal exceeds the declared precision");
    }
    if header & 0x80 == 0 {
        value = -value;
    }
    Ok(SqlValue::Decimal { value, scale })
}

fn scsu(bytes: &[u8]) -> Decoded<Vec<u16>> {
    let mut dynamic = [0x0080, 0x00c0, 0x0400, 0x0600, 0x0900, 0x3040, 0x30a0, 0xff00];
    let fixed = [0, 0x0080, 0x0100, 0x0300, 0x2000, 0x2080, 0x2100, 0x3000];
    let mut window = 0;
    let mut unicode = false;
    let mut pos = 0;
    let mut out = Vec::with_capacity(bytes.len());
    while pos < bytes.len() {
        let byte = take(bytes, &mut pos, 1)?[0];
        let select = match (unicode, byte) {
            (false, 0x10..=0x17) => Some(byte - 0x10),
            (true, 0xe0..=0xe7) => Some(byte - 0xe0),
            _ => None,
        };
        if let Some(index) = select {
            window = usize::from(index);
            unicode = false;
            continue;
        }
        let define = match (unicode, byte) {
            (false, 0x18..=0x1f) => Some(byte - 0x18),
            (true, 0xe8..=0xef) => Some(byte - 0xe8),
            _ => None,
        };
        if let Some(index) = define {
            window = usize::from(index);
            let offset = take(bytes, &mut pos, 1)?[0];
            dynamic[window] = match offset {
                1..=0x67 => u32::from(offset) * 0x80,
                0x68..=0xa7 => u32::from(offset) * 0x80 + 0xac00,
                0xf9..=0xff => [0x00c0, 0x0250, 0x0370, 0x0530, 0x3040, 0x30a0, 0xff60][usize::from(offset - 0xf9)],
                _ => return Err("reserved SCSU window offset"),
            };
            unicode = false;
            continue;
        }
        let unit = match (unicode, byte) {
            (false, 0x0b) | (true, 0xf1) => {
                let data = u16::from_be_bytes(array(take(bytes, &mut pos, 2)?)?);
                window = (data >> 13) as usize;
                dynamic[window] = 0x10000 + u32::from(data & 0x1fff) * 0x80;
                unicode = false;
                continue;
            }
            (false, 0x0f) => {
                unicode = true;
                continue;
            }
            (false, 0x0e) | (true, 0xf0) => u32::from(u16::from_be_bytes(array(take(bytes, &mut pos, 2)?)?)),
            (false, 1..=8) => {
                let index = usize::from(byte - 1);
                let value = take(bytes, &mut pos, 1)?[0];
                if value < 0x80 { fixed[index] + u32::from(value) } else { dynamic[index] + u32::from(value - 0x80) }
            }
            (false, 0 | 9 | 10 | 13 | 0x20..=0x7f) => u32::from(byte),
            (false, 0x80..=0xff) => dynamic[window] + u32::from(byte - 0x80),
            (true, 0..=0xdf | 0xf3..=0xff) => u32::from(u16::from_be_bytes([byte, take(bytes, &mut pos, 1)?[0]])),
            _ => return Err("reserved SCSU command"),
        };
        if unit <= 0xffff {
            out.push(unit as u16);
        } else {
            let scalar = char::from_u32(unit).ok_or("invalid SCSU scalar")?;
            out.extend_from_slice(scalar.encode_utf16(&mut [0; 2]));
        }
    }
    Ok(out)
}

/// A column of a compressed partition: its position in the record (`hbcolid` - 1) and its type.
#[derive(Clone, Copy)]
pub(crate) struct Stored {
    pub position: usize,
    pub ty: ValueType,
}

/// A decoded value, or `None` when the record is older than the column.
pub(crate) type Cell = Option<Decoded<SqlValue>>;

/// Reads a value stored outside the row, from its type and in-row pointer (`Pages::lob_value`).
pub(crate) type Lob<'a> = dyn FnMut(u8, &[u8]) -> Option<Vec<u8>> + 'a;

/// Calls `f` with every live row of a leaf page of a ROW or PAGE compressed partition, one cell per
/// entry of `columns` (`None` there = a column with no stored value). A record that cannot be split
/// into columns is an error: skipping it would lose the row.
pub(crate) fn read_page(
    table: &str,
    page: &SqlPage,
    columns: &[Option<Stored>],
    stats: &mut CompressionStats,
    lob: &mut Lob<'_>,
    f: &mut dyn FnMut(Vec<Cell>) -> CasResult<()>,
) -> CasResult<()> {
    let bad = |slot: usize, why: &str| CasError::Invalid(format!("table {table}, page {}:{} slot {slot}: compressed record: {why}", page.header.file_id, page.header.page_id));
    // a page of a PAGE partition has no compression information while it is only ROW compressed
    let ci = if page.header.type_flag_bits & 0x80 != 0 {
        PageCompression::parse(&page.raw[SQL_PAGE_HEADER_SIZE..]).map_err(|e| bad(0, e))?
    } else {
        PageCompression::default()
    };
    let start = SQL_PAGE_HEADER_SIZE + ci.size;
    let limit = (page.header.free_data as usize).min(SQL_PAGE_SIZE.saturating_sub(page.slot_offsets.len() * 2));
    for (slot, &off) in page.slot_offsets.iter().enumerate() {
        // offset 0 = free slot of a heap; as in `live_records`, one at or past `free_data` is stale
        let Some(bytes) = page.raw.get(off as usize..limit).filter(|b| !b.is_empty() && off != 0) else { continue };
        if (off as usize) < start {
            return Err(bad(slot, "record inside the page header"));
        }
        let Slot::Data(rec) = parse_slot(bytes).map_err(|e| bad(slot, e))? else { continue };
        let row = columns.iter().enumerate().map(|(i, c)| {
            let Some(c) = c else { return Some(Ok(SqlValue::Null)) };
            let column = rec.columns.get(c.position)?;
            let before = stats.replaced_surrogates;
            let value = ci.expand(c.position, column, stats).and_then(|p| c.ty.decode(p, stats, |ptr| lob(c.ty.xtype, ptr)));
            if stats.replaced_surrogates != before {
                *stats.replaced.entry(i).or_default() += 1;
            }
            Some(value)
        });
        f(row.collect())?;
    }
    Ok(())
}

/// Metadata needed to decode a compressed payload after resolving the physical column position.
#[derive(Clone, Copy)]
pub(crate) struct ValueType {
    pub xtype: u8,
    pub length: i16,
    pub precision: u8,
    pub scale: u8,
    pub code_page: u16,
    /// Nullable `char`/`binary` created under ANSI_PADDING OFF: it is not filled up to its length.
    pub unpadded: bool,
}

impl ValueType {
    pub(crate) fn decode(self, payload: Payload<'_>, stats: &mut CompressionStats, lob: impl FnOnce(&[u8]) -> Option<Vec<u8>>) -> Decoded<SqlValue> {
        match payload {
            Payload::Null => Ok(SqlValue::Null),
            Payload::True if self.xtype == 104 => Ok(SqlValue::Bool(true)),
            Payload::True => Err("bit descriptor on a non-bit column"),
            Payload::Inline(bytes) => self.inline(&bytes, stats),
            Payload::OffRow(_) if !matches!(self.xtype, 34 | 35 | 98 | 99 | 165 | 167 | 231 | 240 | 241) => Err("off-row pointer on a fixed-length column"),
            Payload::OffRow(ptr) => {
                let bytes = lob(ptr).ok_or("unreadable off-row value")?;
                self.regular(&bytes, stats)
            }
        }
    }

    /// Value in the layout of an uncompressed record: (max), off-row and exact-width types.
    fn regular(self, bytes: &[u8], stats: &mut CompressionStats) -> Decoded<SqlValue> {
        // three bytes hold days past 9999-12-31, which overflow the tick count of `decode_value`
        let date = match self.xtype {
            42 => bytes.len().checked_sub(3),
            43 => bytes.len().checked_sub(5),
            _ => None,
        };
        if date.and_then(|i| bytes.get(i..i + 3)).is_some_and(|d| u32::from_le_bytes([d[0], d[1], d[2], 0]) > 3_652_058) {
            return Err("date outside its range");
        }
        match self.xtype {
            35 | 167 | 175 if self.code_page != 0 => codepage::decode(self.code_page, bytes)
                .map(SqlValue::String).ok_or("unreadable text code page"),
            99 | 231 | 239 if bytes.len().is_multiple_of(2) => {
                let units: Vec<u16> = bytes.as_chunks::<2>().0.iter().map(|&u| u16::from_le_bytes(u)).collect();
                Ok(unicode(&units, stats))
            }
            98 => variant(bytes, stats),
            240 => Ok(SqlValue::Bytes(bytes.to_vec())),
            // a token this module does not know: raw bytes, as for an uncompressed row
            241 => xml(bytes).or_else(|_| Ok(SqlValue::Bytes(bytes.to_vec()))),
            _ => mdf_types::decode_value(self.xtype, self.precision, self.scale, bytes)
                .map_err(|_| "bytes that do not match the type of the column"),
        }
    }

    fn inline(self, bytes: &[u8], stats: &mut CompressionStats) -> Decoded<SqlValue> {
        let exact = |len| if bytes.len() == len { Ok(()) } else { Err("invalid compressed type width") };
        match self.xtype {
            48 => match bytes { [] => Ok(SqlValue::I8(0)), [b] => Ok(SqlValue::I8(*b as i8)), _ => Err("oversized tinyint") },
            52 => Ok(SqlValue::I16(signed(bytes, 2)? as i16)),
            56 => Ok(SqlValue::I32(signed(bytes, 4)? as i32)),
            127 => Ok(SqlValue::I64(signed(bytes, 8)?)),
            60 | 122 => Ok(SqlValue::Decimal { value: i128::from(signed(bytes, if self.xtype == 60 { 8 } else { 4 })?), scale: 4 }),
            104 if bytes.is_empty() => Ok(SqlValue::Bool(false)),
            104 => Err("unexpected bit payload"),
            106 | 108 => decimal(bytes, self.precision, self.scale),
            59 | 62 => {
                // Floating point values omit their least significant zero bytes.
                let len: usize = if self.xtype == 59 { 4 } else { 8 };
                let start = len.checked_sub(bytes.len()).ok_or("oversized floating-point value")?;
                let mut full = [0; 8];
                full[start..len].copy_from_slice(bytes);
                self.regular(&full[..len], stats)
            }
            58 | 61 => legacy_datetime(self.xtype, bytes),
            40 => { exact(3)?; self.regular(bytes, stats) }
            41..=43 => {
                let time = match self.scale { 0..=2 => 3, 3..=4 => 4, 5..=7 => 5, _ => return Err("invalid time scale") };
                exact(time + match self.xtype { 42 => 3, 43 => 5, _ => 0 })?;
                self.regular(bytes, stats)
            }
            36 => { exact(16)?; self.regular(bytes, stats) }
            189 => {
                let start = 8usize.checked_sub(bytes.len()).ok_or("oversized rowversion")?;
                let mut full = vec![0; 8];
                full[start..].copy_from_slice(bytes);
                Ok(SqlValue::Bytes(full))
            }
            175 | 173 => {
                let len = self.length.max(0) as usize;
                if bytes.len() > len { return Err("oversized fixed-length value"); }
                let mut padded = bytes.to_vec();
                // without padding the shortest value is one filler byte
                padded.resize(if self.unpadded { bytes.len().max(1) } else { len }, if self.xtype == 175 { b' ' } else { 0 });
                self.regular(&padded, stats)
            }
            231 | 239 if self.length >= 0 => {
                let mut units = if bytes.len().is_multiple_of(2) {
                    bytes.as_chunks::<2>().0.iter().map(|&u| u16::from_le_bytes(u)).collect()
                } else {
                    stats.scsu += 1;
                    scsu(bytes)?
                };
                let len = self.length as usize / 2;
                if units.len() > len { return Err("oversized Unicode value"); }
                if self.xtype == 239 { units.resize(len, 0x20); }
                Ok(unicode(&units, stats))
            }
            _ => self.regular(bytes, stats),
        }
    }
}

fn unicode(units: &[u16], stats: &mut CompressionStats) -> SqlValue {
    stats.replaced_surrogates += char::decode_utf16(units.iter().copied()).filter(Result::is_err).count() as u64;
    SqlValue::String(String::from_utf16_lossy(units))
}

fn legacy_datetime(xtype: u8, bytes: &[u8]) -> Decoded<SqlValue> {
    let (days, ticks) = if xtype == 61 {
        // With no days, the time is a single reduced integer. Otherwise the reduced
        // day comes first, followed by four big-endian bytes of 1/300-second ticks.
        if bytes.len() <= 4 {
            (0, signed(bytes, 4)?)
        } else {
            let (days, ticks) = bytes.split_at(bytes.len() - 4);
            (signed(days, 4)?, i64::from(u32::from_be_bytes(array(ticks)?)))
        }
    } else {
        // With no minutes, only the little-endian days are stored.
        let (days, minutes) = match bytes {
            [] => (0, 0),
            [lo, hi] => (u16::from_le_bytes([*lo, *hi]), 0),
            [m0, m1, d0, d1] => (u16::from_le_bytes([*d0, *d1]), u16::from_le_bytes([*m0, *m1])),
            _ => return Err("invalid compressed smalldatetime width"),
        };
        (i64::from(days), i64::from(minutes) * 18_000)
    };
    if !(-53_690..=2_958_463).contains(&days) || !(0..25_920_000).contains(&ticks) {
        return Err("compressed datetime outside its range");
    }
    let mut full = [0; 8];
    full[..4].copy_from_slice(&(ticks as u32).to_le_bytes());
    full[4..].copy_from_slice(&(days as i32).to_le_bytes());
    mdf_types::decode_value(61, 0, 0, &full).map_err(|_| "invalid compressed datetime")
}

fn xml(bytes: &[u8]) -> Decoded<SqlValue> {
    let Some(tokens) = bytes.strip_prefix(&[0xdf, 0xff, 1, 0xb0, 4]) else {
        return Err("unknown binary XML header");
    };
    let mut pos = 0;
    let mut names = vec![String::new()];
    let mut qualified = vec![String::new()];
    let mut stack = Vec::new();
    let mut text = String::new();
    let mut open = false;
    let mut attribute = false;
    // SQL Server's binary XML token stream. Refuse tokens whose textual form has not been verified.
    while pos < tokens.len() {
        let token = take(tokens, &mut pos, 1)?[0];
        match token {
            0xf0 => names.push(xml_text(tokens, &mut pos)?),
            0xef => {
                let ns = xml_number(tokens, &mut pos)?;
                let prefix = xml_number(tokens, &mut pos)?;
                let local = xml_number(tokens, &mut pos)?;
                let get = |n| names.get(n).map(String::as_str).ok_or("invalid binary XML name");
                get(ns)?;
                let (prefix, local) = (get(prefix)?, get(local)?);
                let qname = match (prefix.is_empty(), local.is_empty()) {
                    (false, false) => format!("{prefix}:{local}"),
                    (false, true) => prefix.to_owned(),
                    (true, _) => local.to_owned(),
                };
                qualified.push(qname);
            }
            0xf8 => {
                if attribute { return Err("unterminated binary XML attribute"); }
                if open { text.push('>'); }
                let name = qualified.get(xml_number(tokens, &mut pos)?).ok_or("invalid binary XML QName")?;
                if name.is_empty() { return Err("empty binary XML QName"); }
                text.push('<');
                text.push_str(name);
                stack.push(name.clone());
                open = true;
            }
            0xf7 => {
                if attribute { return Err("unterminated binary XML attribute"); }
                let name = stack.pop().ok_or("unexpected binary XML end element")?;
                if open {
                    text.push_str("/>");
                    open = false;
                } else {
                    text.push_str("</");
                    text.push_str(&name);
                    text.push('>');
                }
            }
            // 0xf6 starts an attribute; 0xf5 ends the list, so it is the next 0xf6 that closes the previous one
            0xf6 if open => {
                if attribute { text.push('"'); }
                let name = qualified.get(xml_number(tokens, &mut pos)?).ok_or("invalid binary XML attribute QName")?;
                if name.is_empty() { return Err("empty binary XML attribute QName"); }
                text.push(' ');
                text.push_str(name);
                text.push_str("=\"");
                attribute = true;
            }
            0xf5 if attribute => {
                text.push('"');
                attribute = false;
            }
            0xf3 | 0xf4 if !attribute => {
                if open { text.push('>'); open = false; }
                if token == 0xf3 {
                    text.push_str("<!--");
                    text.push_str(&xml_text(tokens, &mut pos)?);
                    text.push_str("-->");
                } else {
                    let name = names.get(xml_number(tokens, &mut pos)?).ok_or("invalid binary XML processing instruction")?;
                    let body = xml_text(tokens, &mut pos)?;
                    text.push_str("<?");
                    text.push_str(name);
                    text.push(' ');
                    text.push_str(&body);
                    text.push_str("?>");
                }
            }
            0x11 => {
                if open && !attribute { text.push('>'); open = false; }
                let value = xml_text(tokens, &mut pos)?;
                // SQL Server writes the last character of a white space node as an entity
                let blank = !attribute && value.chars().all(|c| matches!(c, ' ' | '\t' | '\n'));
                for (i, ch) in value.char_indices() {
                    let entity = attribute || blank && i + 1 == value.len();
                    match ch {
                        ' ' if entity && !attribute => text.push_str("&#x20;"),
                        '&' => text.push_str("&amp;"),
                        '<' => text.push_str("&lt;"),
                        '>' => text.push_str("&gt;"),
                        '"' if attribute => text.push_str("&quot;"),
                        '\n' if entity => text.push_str("&#x0A;"),
                        '\t' if entity => text.push_str("&#x09;"),
                        '\r' => text.push_str("&#x0D;"),
                        _ => text.push(ch),
                    }
                }
            }
            _ => return Err("unsupported binary XML token"),
        }
    }
    if !stack.is_empty() { return Err("unclosed binary XML element"); }
    Ok(SqlValue::String(text))
}

fn xml_number(bytes: &[u8], pos: &mut usize) -> Decoded<usize> {
    let mut value = 0usize;
    for shift in (0..28).step_by(7) {
        let byte = take(bytes, pos, 1)?[0];
        value |= usize::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 { return Ok(value); }
    }
    Err("oversized binary XML integer")
}

fn xml_text(bytes: &[u8], pos: &mut usize) -> Decoded<String> {
    let size = xml_number(bytes, pos)? * 2;
    let bytes = take(bytes, pos, size)?;
    let units: Vec<_> = bytes.as_chunks::<2>().0.iter().map(|&u| u16::from_le_bytes(u)).collect();
    String::from_utf16(&units).map_err(|_| "invalid binary XML text")
}

/// Decodes the nested, ordinary SQL Server value.
fn variant(bytes: &[u8], stats: &mut CompressionStats) -> Decoded<SqlValue> {
    let mut pos = 0;
    let header = take(bytes, &mut pos, 2)?;
    if header[1] != 1 { return Err("unknown sql_variant version"); }
    let mut ty = ValueType { xtype: header[0], length: 0, precision: 0, scale: 0, code_page: 0, unpadded: false };
    match ty.xtype {
        106 | 108 => {
            let meta = take(bytes, &mut pos, 2)?;
            ty.precision = meta[0];
            ty.scale = meta[1];
        }
        41..=43 => ty.scale = take(bytes, &mut pos, 1)?[0],
        165 | 173 => ty.length = word(bytes, &mut pos)? as i16,
        167 | 175 | 231 | 239 => {
            ty.length = word(bytes, &mut pos)? as i16;
            let collation = u32::from_le_bytes(array(take(bytes, &mut pos, 4)?)?);
            if matches!(ty.xtype, 167 | 175) { ty.code_page = codepage::of_collation(collation); }
        }
        36 | 40 | 48 | 52 | 56 | 58..=62 | 104 | 122 | 127 => {}
        _ => return Err("unsupported sql_variant base type"),
    }
    let data = &bytes[pos..];
    let mut full = [0; 17];
    match (ty.xtype, full.get_mut(..data.len())) {
        // the magnitude is stored without its high zero bytes, whatever the declared precision
        (106 | 108, Some(low)) if data.len() > 1 => {
            low.copy_from_slice(data);
            ValueType { precision: 38, ..ty }.regular(&full, stats)
        }
        _ => ty.regular(data, stats),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCSU_ROW: &[u8] = &[0x21, 3, 0xa2, 0x14, 0x81, b'a', b'b', b'c', 1, 1, 0, 15, 0,
        b's', 0xf3, b' ', b'A', b'S', b'C', b'I', b'I', b' ', b'd', b'e', b'p', b'o', b'i', b's'];

    #[test]
    fn reads_real_scsu_record() {
        // RowComp16.dbo.Scsu, page 1:5432, slot 0, DBCC PAGE (..., 3).
        let bytes = SCSU_ROW;
        let row = parse(bytes).unwrap();
        assert_eq!(row.columns, vec![Column::Short(&[0x81]), Column::Long { bytes: &bytes[13..], flags: 0 }, Column::Short(b"abc")]);
        let mut stats = CompressionStats::default();
        let ty = ValueType { xtype: 231, length: 800, precision: 0, scale: 0, code_page: 0, unpadded: false };
        let page = PageCompression::default();
        let payload = page.expand(1, &row.columns[1], &mut stats).unwrap();
        let value = ty.decode(payload, &mut stats, |_| None).unwrap();
        assert_eq!(value, SqlValue::String("só ASCII depois".into()));
        assert_eq!(stats.scsu, 1);
        for n in 0..bytes.len() {
            assert!(parse(&bytes[..n]).is_err());
        }
    }

    #[test]
    fn reads_real_decimal_and_versioned_row() {
        // LocalDB 2019, Vardecimal, page 1:2376, slot 2.
        let bytes = [1, 2, 0x32, 0x83, 0x40, 0x19, 0, 0, 0];
        let Slot::Data(row) = parse_slot(&bytes).unwrap() else { panic!("expected data slot") };
        let Column::Short(bytes) = row.columns[1] else { panic!("expected short decimal") };
        assert_eq!(decimal(bytes, 38, 18).unwrap(), SqlValue::Decimal { value: -1_000_000_000_000_000_000, scale: 18 });
        // SondaMeta, page 1:8112, slot 0, with dropped column [b] still present physically.
        let bytes = [3, 6, 0x22, 0x25, 0x20, 0x81, 0xa8, b'd', b'r', b'o', b'p', 0xb2, 0xa0,
            0x50, 1, 0, 0, 1, 0, 0, 0, 0xce, 5, 0, 0, 0, 0];
        let Slot::Data(row) = parse_slot(&bytes).unwrap() else { panic!("expected data slot") };
        assert_eq!(row.version, Some(&bytes[13..]));
        assert_eq!(row.columns[2], Column::Short(b"drop"));
        assert_eq!(row.columns[4], Column::Null);
        assert_eq!(row.columns[5], Column::Short(&[0xa0]));
    }

    #[test]
    fn reads_real_page_prefix() {
        // LocalDB 2019, Prefixo, page 1:752. Anchor data begins after the five-byte CI header.
        let mut ci = vec![2, 0, 0, 111, 0, 0x21, 4, 0xa0, 0xaa, 1, 3, 0, 46, 0, 79, 0, 93, 0];
        ci.extend_from_slice(b"/var/lib/aplicacao/modulo/dados/cliente/158380Rua das Arauc\xe1rias, n\xfamero 15838\x10");
        ci.extend_from_slice(&[0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff, 0, 0x11, 0x22, 0x33, 0, 0, 0, 1]);
        let page = PageCompression::parse(&ci).unwrap();
        let records = b"\x01\x04\x62\x16\x81\x28\x37\x39\x31\x39\x1b\x37\x39\x31\x39";
        let Slot::Data(row) = parse_slot(records).unwrap() else { panic!("expected data slot") };
        let mut stats = CompressionStats::default();
        let Payload::Inline(path) = page.expand(1, &row.columns[1], &mut stats).unwrap() else { panic!("expected prefix") };
        assert_eq!(&*path, b"/var/lib/aplicacao/modulo/dados/cliente/7919");
        assert_eq!(stats.prefix, 1);
    }

    #[test]
    fn reads_real_dictionary() {
        // LocalDB 2019, Dicionario, page 1:576: anchor and dictionary, slots 0 and 2
        let mut ci = vec![6, 0, 0, 43, 0, 148, 0, 0x21, 5, 0xa0, 8, 0x16];
        ci.extend_from_slice(b"Paran\xe1\x10\x44\xf6\xe8\xe4\xb0\x01\x01\0\x0e\0Belo Horizonte");
        ci.extend_from_slice(&[11, 0, 27, 0, 30, 0, 33, 0, 38, 0, 44, 0, 50, 0, 56, 0, 65, 0, 78, 0, 91, 0, 105, 0]);
        ci.extend_from_slice(b"\x8f\x42\x40\x9e\x84\x80\xad\xc6\xc0\0\x71\x67\xac\x4e\0Cear\xe1\0Goi\xe1s\0\xc4\x1e\xdc\x8a\xf0");
        ci.extend_from_slice(b"\0Curitiba\0Campo Grande\0Porto Alegre\0Florianopolis");
        let page = PageCompression::parse(&ci).unwrap();
        let ty = |xtype, length, precision, scale| ValueType { xtype, length, precision, scale, code_page: 0, unpadded: false };
        let types = [ty(56, 4, 10, 0), ty(167, 40, 0, 0), ty(231, 80, 0, 0), ty(56, 4, 10, 0), ty(106, 9, 12, 2)];
        let mut stats = CompressionStats::default();
        let mut read = |slot: &[u8]| -> Vec<SqlValue> {
            let Slot::Data(row) = parse_slot(slot).unwrap() else { panic!("expected data slot") };
            types.iter().enumerate().map(|(i, t)| t.decode(page.expand(i, &row.columns[i], &mut stats).unwrap(), &mut stats, |_| None).unwrap()).collect()
        };
        let text = |s: &str| SqlValue::String(s.into());
        let money = |value| SqlValue::Decimal { value, scale: 2 };
        assert_eq!(read(&[1, 5, 0xc2, 0xcc, 0x11, 0x81, 10, 4, 1]), [SqlValue::I32(1), text("Florianopolis"), text("Cear\u{e1}"), SqlValue::I32(2_000_000), money(-9_876_543)]);
        assert_eq!(read(&[1, 5, 0x12, 0xc0, 0x1c, 0x83, 2, 6, 0]), [SqlValue::I32(3), text("Belo Horizonte"), SqlValue::Null, SqlValue::I32(3_000_000), money(1_234_567)]);
        assert_eq!((stats.dictionary, stats.scsu), (5, 1));
    }

    #[test]
    fn reads_real_heap_moves_and_deleted_rows() {
        // HeapFwd, page 1:2352 slot 9; SondaFwd, page 1:2840 slot 149 (DBCC: GHOST_VERSION_RECORD)
        assert_eq!(parse_slot(&[9, 0x34, 9, 0, 0, 1, 0, 0x80, 0]).unwrap(), Slot::Forwarding(Rid { file: 1, page: 2356, slot: 128 }));
        assert_eq!(parse_slot(&[7, 0x51, 1, 0, 0, 1, 0, 0, 0, 0x86, 6, 0, 0, 0, 0]).unwrap(), Slot::Ghost);
        // SondaFwd, page 1:2843 slot 70, with the 1000 bytes of the value: forwarded and versioned
        let mut b = vec![0x33, 2, 0xa2, 0xb2, 1, 1, 0, 0xe8, 3];
        b.extend_from_slice(&[b'b'; 1000]);
        b.extend_from_slice(&[0x18, 0x0b, 0, 0, 1, 0, 0x31, 0, 0x50, 1, 0, 0, 1, 0, 0, 0, 0x80, 6, 0, 0, 0, 0]);
        let Slot::Data(row) = parse_slot(&b).unwrap() else { panic!("expected data slot") };
        assert_eq!(row.forwarded_from, Some(Rid { file: 1, page: 2840, slot: 49 }));
        assert_eq!(row.version, Some(&b[1017..]));
    }

    #[test]
    fn reads_real_binary_xml() {
        // LocalDB 2019, SondaXml, rows 3 and 4
        let b = b"\xdf\xff\x01\xb0\x04\xf0\x01r\0\xf0\x05u\0r\0n\0:\0t\0\xf0\x01p\0\xef\x02\x03\x01\xf8\x01\xf0\x07x\0m\0l\0n\0s\0:\0p\0\xef\0\x04\0\xf6\x02\x11\x05u\0r\0n\0:\0t\0\xf0\x01a\0\xef\x02\x03\x05\xf6\x03\x11\x01x\0\xf5\x11\x05 \0 \0A\0 \0 \0\xf7";
        assert_eq!(xml(b), Ok(SqlValue::String("<p:r xmlns:p=\"urn:t\" p:a=\"x\">  A  </p:r>".into())));
        let b = b"\xdf\xff\x01\xb0\x04\xf3\x03a\0b\0c\0\xf0\x02p\0i\0\xf4\x01\x04t\0e\0x\0t\0\xf0\x01x\0\xef\0\0\x02\xf8\x01\x11\x03a\0<\0b\0\xf7";
        assert_eq!(xml(b), Ok(SqlValue::String("<!--abc--><?pi text?><x>a&lt;b</x>".into())));
    }

    #[test]
    fn arbitrary_bytes_do_not_panic() {
        let mut state = 0x9e37_79b9u32;
        for len in 0..1024 {
            let mut bytes = vec![0; len];
            for byte in &mut bytes {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                *byte = state as u8;
            }
            let _ = parse_slot(&bytes);
            let _ = PageCompression::parse(&bytes);
            let _ = scsu(&bytes);
            let _ = decimal(&bytes, 38, 18);
            let _ = xml(&[&[0xdf, 0xff, 1, 0xb0, 4], &bytes[..]].concat());
            for xtype in 0..=255 {
                for scale in [0, 7, 255] {
                    let ty = ValueType { xtype, length: 8, precision: 38, scale, code_page: 1252, unpadded: false };
                    let _ = ty.decode(Payload::Inline(Cow::Borrowed(&bytes[..len % 24])), &mut CompressionStats::default(), |_| None);
                }
            }
        }
        for index in 0..SCSU_ROW.len() {
            for bit in 0..8 {
                let mut bytes = SCSU_ROW.to_vec();
                bytes[index] ^= 1 << bit;
                let _ = parse_slot(&bytes);
            }
        }
    }
}
