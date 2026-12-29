use super::{ClrType, MAX_FRAME, protocol};
use cassql_core::CasResult;
use cassql_types::SqlValue;
use std::io::{self, Read, Write};

#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub(super) enum Frame { Hello = 1, Load, Inspect, Call, Rows, Execute, Message, Result, Error, Udt }

impl Frame {
    pub fn read(input: &mut impl Read) -> io::Result<(Self, Vec<u8>)> {
        let mut size = [0; 4];
        input.read_exact(&mut size)?;
        let size = u32::from_le_bytes(size) as usize;
        if !(1..=MAX_FRAME).contains(&size) { return Err(io::ErrorKind::InvalidData.into()); }
        let mut kind = [0];
        input.read_exact(&mut kind)?;
        let kind = match kind[0] {
            1 => Self::Hello, 2 => Self::Load, 3 => Self::Inspect, 4 => Self::Call, 5 => Self::Rows,
            6 => Self::Execute, 7 => Self::Message, 8 => Self::Result, 9 => Self::Error, 10 => Self::Udt,
            _ => return Err(io::ErrorKind::InvalidData.into()),
        };
        let mut body = vec![0; size - 1];
        input.read_exact(&mut body)?;
        Ok((kind, body))
    }

    pub fn write(self, output: &mut impl Write, body: &[u8]) -> io::Result<()> {
        output.write_all(&((body.len() + 1) as u32).to_le_bytes())?;
        output.write_all(&[self as u8])?;
        output.write_all(body)?;
        output.flush()
    }
}

#[derive(Default)]
pub(super) struct Encode(pub Vec<u8>);

impl Encode {
    fn write(&mut self, bytes: &[u8]) -> CasResult<()> {
        if bytes.len() >= MAX_FRAME - self.0.len() { return Err(protocol()); }
        self.0.extend_from_slice(bytes);
        Ok(())
    }
    pub fn byte(&mut self, n: u8) -> CasResult<()> { self.write(&[n]) }
    pub fn int(&mut self, n: i32) -> CasResult<()> { self.write(&n.to_le_bytes()) }
    pub fn uint(&mut self, n: u32) -> CasResult<()> { self.write(&n.to_le_bytes()) }
    pub fn count(&mut self, n: usize, max: usize) -> CasResult<()> {
        if n > max { return Err(protocol()); }
        self.uint(n as u32)
    }
    pub fn bytes(&mut self, bytes: &[u8], max: usize) -> CasResult<()> {
        self.count(bytes.len(), max)?;
        self.write(bytes)
    }
    pub fn text(&mut self, text: &str, max: usize) -> CasResult<()> {
        let units = text.encode_utf16().count();
        self.count(units * 2, max)?;
        if units * 2 >= MAX_FRAME - self.0.len() { return Err(protocol()); }
        self.0.extend(text.encode_utf16().flat_map(u16::to_le_bytes));
        Ok(())
    }
    pub fn row(&mut self, row: &[SqlValue], types: &[ClrType]) -> CasResult<()> {
        if row.len() != types.len() { return Err(protocol()); }
        self.count(row.len(), super::MAX_FIELDS)?;
        for (value, kind) in row.iter().zip(types) { self.value(value, Some(*kind))?; }
        Ok(())
    }
    pub fn value(&mut self, value: &SqlValue, expected: Option<ClrType>) -> CasResult<()> {
        let kind = match value {
            SqlValue::Null => return self.byte(0),
            SqlValue::Bool(_) => ClrType::Bit, SqlValue::I8(_) => ClrType::TinyInt,
            SqlValue::I16(_) => ClrType::SmallInt, SqlValue::I32(_) => ClrType::Int, SqlValue::I64(_) => ClrType::BigInt,
            SqlValue::F32(_) => ClrType::Real, SqlValue::F64(_) => ClrType::Float,
            SqlValue::Decimal { .. } => expected.filter(|v| *v == ClrType::Money).unwrap_or(ClrType::Decimal),
            SqlValue::String(_) => expected.filter(|v| *v == ClrType::Xml).unwrap_or(ClrType::Text),
            SqlValue::Bytes(_) => ClrType::Binary, SqlValue::Date(_) => ClrType::Date, SqlValue::Time(_) => ClrType::Time,
            SqlValue::DateTime(_) => expected.filter(|v| *v == ClrType::DateTime).unwrap_or(ClrType::DateTime2),
            SqlValue::DateTimeOffset(..) => ClrType::DateTimeOffset, SqlValue::Guid(_) => ClrType::Guid,
            SqlValue::Vector(_) => return Err(protocol()),
        };
        if expected.is_some_and(|expected| expected != kind) { return Err(protocol()); }
        self.byte(kind as u8)?;
        match value {
            SqlValue::Null | SqlValue::Vector(_) => Err(protocol()),
            SqlValue::Bool(n) => self.byte(*n as u8), SqlValue::I8(n) => self.byte(*n as u8),
            SqlValue::I16(n) => self.write(&n.to_le_bytes()), SqlValue::I32(n) | SqlValue::Date(n) => self.int(*n),
            SqlValue::I64(n) | SqlValue::Time(n) | SqlValue::DateTime(n) => self.write(&n.to_le_bytes()),
            SqlValue::F32(n) => self.uint(n.to_bits()), SqlValue::F64(n) => self.write(&n.to_bits().to_le_bytes()),
            SqlValue::Decimal { value, scale } => { self.write(&value.to_le_bytes())?; self.byte(*scale) }
            SqlValue::String(text) => self.text(text, MAX_FRAME), SqlValue::Bytes(bytes) => self.bytes(bytes, MAX_FRAME),
            SqlValue::DateTimeOffset(ticks, offset) => { self.write(&ticks.to_le_bytes())?; self.int(*offset) }
            SqlValue::Guid(bytes) => self.write(bytes),
        }
    }
}

pub(super) struct Decode<'a>(pub &'a [u8]);
impl<'a> Decode<'a> {
    fn take(&mut self, size: usize) -> CasResult<&'a [u8]> {
        let (head, tail) = self.0.split_at_checked(size).ok_or_else(protocol)?;
        self.0 = tail;
        Ok(head)
    }
    pub(super) fn fixed<const N: usize>(&mut self) -> CasResult<[u8; N]> { self.take(N)?.try_into().map_err(|_| protocol()) }
    pub fn end(&self) -> CasResult<()> { if self.0.is_empty() { Ok(()) } else { Err(protocol()) } }
    pub fn byte(&mut self) -> CasResult<u8> { Ok(self.fixed::<1>()?[0]) }
    pub fn bool(&mut self) -> CasResult<bool> { match self.byte()? { 0 => Ok(false), 1 => Ok(true), _ => Err(protocol()) } }
    pub fn short(&mut self) -> CasResult<u16> { Ok(u16::from_le_bytes(self.fixed()?)) }
    pub fn int(&mut self) -> CasResult<i32> { Ok(i32::from_le_bytes(self.fixed()?)) }
    pub fn uint(&mut self) -> CasResult<u32> { Ok(u32::from_le_bytes(self.fixed()?)) }
    pub fn count(&mut self, max: usize, min_bytes: usize) -> CasResult<usize> {
        let n = self.uint()? as usize;
        if n > max || n.checked_mul(min_bytes).is_none_or(|minimum| minimum > self.0.len()) { return Err(protocol()); }
        Ok(n)
    }
    pub fn bytes(&mut self, max: usize) -> CasResult<&'a [u8]> {
        let len = self.count(max, 1)?;
        self.take(len)
    }
    pub fn text(&mut self, max: usize) -> CasResult<String> {
        let bytes = self.bytes(max)?;
        let (units, tail) = bytes.as_chunks::<2>();
        if !tail.is_empty() { return Err(protocol()); }
        char::decode_utf16(units.iter().copied().map(u16::from_le_bytes)).collect::<Result<String, _>>().map_err(|_| protocol())
    }
    pub fn value(&mut self, expected: Option<ClrType>) -> CasResult<SqlValue> {
        let tag = self.byte()?;
        if tag == 0 { return Ok(SqlValue::Null); }
        let kind = ClrType::tag(tag)?;
        if expected.is_some_and(|expected| expected != kind) { return Err(protocol()); }
        Ok(match kind {
            ClrType::Bit => SqlValue::Bool(self.bool()?), ClrType::TinyInt => SqlValue::I8(self.byte()? as i8),
            ClrType::SmallInt => SqlValue::I16(i16::from_le_bytes(self.fixed()?)), ClrType::Int => SqlValue::I32(self.int()?),
            ClrType::BigInt => SqlValue::I64(i64::from_le_bytes(self.fixed()?)),
            ClrType::Real => {
                let n = f32::from_bits(self.uint()?);
                if !n.is_finite() { return Err(protocol()); }
                SqlValue::F32(n)
            }
            ClrType::Float => {
                let n = f64::from_bits(u64::from_le_bytes(self.fixed()?));
                if !n.is_finite() { return Err(protocol()); }
                SqlValue::F64(n)
            }
            ClrType::Decimal | ClrType::Money => {
                let value = i128::from_le_bytes(self.fixed()?);
                let scale = self.byte()?;
                if scale > 38 || value.unsigned_abs() >= 10u128.pow(38) { return Err(protocol()); }
                if kind == ClrType::Money {
                    let money = if scale <= 4 { value.checked_mul(10i128.pow(u32::from(4 - scale))) }
                    else { let divisor = 10i128.pow(u32::from(scale - 4)); (value % divisor == 0).then(|| value / divisor) };
                    if money.and_then(|n| i64::try_from(n).ok()).is_none() { return Err(protocol()); }
                }
                SqlValue::Decimal { value, scale }
            }
            ClrType::Text | ClrType::Xml => SqlValue::String(self.text(MAX_FRAME)?),
            ClrType::Binary => SqlValue::Bytes(self.bytes(MAX_FRAME)?.to_vec()),
            ClrType::Date => {
                let days = self.int()?;
                if !(-719_162..=2_932_896).contains(&days) { return Err(protocol()); }
                SqlValue::Date(days)
            }
            ClrType::Time => {
                let ticks = i64::from_le_bytes(self.fixed()?);
                if !(0..864_000_000_000).contains(&ticks) { return Err(protocol()); }
                SqlValue::Time(ticks)
            }
            ClrType::DateTime2 | ClrType::DateTime => {
                let ticks = i64::from_le_bytes(self.fixed()?);
                check_date(ticks)?;
                if kind == ClrType::DateTime && ticks < -68_478_048_000_000_000 { return Err(protocol()); }
                SqlValue::DateTime(ticks)
            }
            ClrType::DateTimeOffset => {
                let utc = i64::from_le_bytes(self.fixed()?);
                let offset = self.int()?;
                if offset.unsigned_abs() > 14 * 3600 || offset % 60 != 0 { return Err(protocol()); }
                check_date(utc)?;
                check_date(utc + i64::from(offset) * 10_000_000)?;
                SqlValue::DateTimeOffset(utc, offset)
            }
            ClrType::Guid => SqlValue::Guid(self.fixed()?),
        })
    }
    pub fn row(&mut self, types: &[ClrType]) -> CasResult<Vec<SqlValue>> {
        if self.count(super::MAX_FIELDS, 1)? != types.len() { return Err(protocol()); }
        types.iter().map(|kind| self.value(Some(*kind))).collect()
    }
}

fn check_date(ticks: i64) -> CasResult<()> {
    if (-621_355_968_000_000_000..=2_534_023_007_999_999_999).contains(&ticks) { Ok(()) } else { Err(protocol()) }
}
