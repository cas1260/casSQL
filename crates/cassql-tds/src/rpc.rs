use crate::packet::{Packet, PacketType};
use crate::tokens::{
    encode_done_with_status, encode_type_info, encode_typed_value, DAYS_0001_TO_1970,
    DAYS_1900_TO_1970, DONE_ATTN, TICKS_PER_DAY, TYPE_BIGBINARY, TYPE_BIGCHAR, TYPE_BIGVARBIN,
    TYPE_BIGVARCHAR, TYPE_BIT, TYPE_BITN, TYPE_DATE, TYPE_DATETIME, TYPE_DATETIME2,
    TYPE_DATETIMEOFFSET, TYPE_DATETIM4, TYPE_DATETIMN, TYPE_DECIMALN, TYPE_FLT4, TYPE_FLT8,
    TYPE_FLTN, TYPE_GUID, TYPE_INT1, TYPE_INT2, TYPE_INT4, TYPE_INT8, TYPE_INTN, TYPE_MONEY,
    TYPE_MONEY4, TYPE_MONEYN, TYPE_NCHAR, TYPE_NULL, TYPE_NUMERICN, TYPE_NVARCHAR, TYPE_SSVARIANT,
    TYPE_JSON, TYPE_TIME, TYPE_UDT, TYPE_VECTOR, TYPE_XML,
};
use cassql_core::{CasError, CasResult, IsolationLevel};
use cassql_types::{SqlType, SqlValue};
use tracing::debug;

/// ALL_HEADERS header type IDs (MS-TDS 2.2.5.3).
pub const HEADER_QUERY_NOTIFICATIONS: u16 = 0x0001;
pub const HEADER_TRANSACTION_DESCRIPTOR: u16 = 0x0002;
pub const HEADER_TRACE_ACTIVITY: u16 = 0x0003;

/// RPC OptionFlags bitmasks (MS-TDS 2.2.6.6).
pub const RPC_OPT_WITH_RECOMP: u16 = 0x0001;
pub const RPC_OPT_NO_METADATA: u16 = 0x0002;
pub const RPC_OPT_REUSE_METADATA: u16 = 0x0004;

/// RPC Parameter StatusFlags bitmasks (MS-TDS 2.2.6.6).
pub const PARAM_STATUS_BY_REF: u8 = 0x01;
pub const PARAM_STATUS_DEFAULT: u8 = 0x02;
pub const PARAM_STATUS_ENCRYPTED: u8 = 0x08;

/// RPC Batch separator bytes (`0x80` for TDS 7.2+, `0xFF` for TDS 7.1).
pub const RPC_BATCH_SEP_72: u8 = 0x80;
pub const RPC_BATCH_SEP_71: u8 = 0xFF;

/// Parsed MS-TDS `ALL_HEADERS` section (MS-TDS 2.2.5.3).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AllHeaders {
    pub transaction_descriptor: [u8; 8],
    pub outstanding_request_count: u32,
    pub total_length: usize,
}

/// Parse `ALL_HEADERS` from the start of a SQL Batch, RPC, or Transaction Manager payload,
/// returning `(AllHeaders, remaining_payload)`.
pub fn parse_all_headers(data: &[u8]) -> CasResult<(AllHeaders, &[u8])> {
    if data.len() < 4 {
        return Err(CasError::Protocol(format!(
            "ALL_HEADERS too short: {} bytes (need at least 4)",
            data.len()
        )));
    }
    let total_length = u32::from_le_bytes([data[0], data[1], data[2], data[3]]) as usize;
    if total_length < 4 || total_length > data.len() {
        return Err(CasError::Protocol(format!(
            "invalid ALL_HEADERS total length: {} (payload len {})",
            total_length,
            data.len()
        )));
    }

    let mut headers = AllHeaders {
        transaction_descriptor: [0u8; 8],
        outstanding_request_count: 1,
        total_length,
    };

    let mut pos = 4usize;
    while pos < total_length {
        if pos + 6 > total_length {
            return Err(CasError::Protocol(format!(
                "truncated ALL_HEADERS entry at offset {}",
                pos
            )));
        }
        let hdr_len =
            u32::from_le_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]) as usize;
        let hdr_type = u16::from_le_bytes([data[pos + 4], data[pos + 5]]);
        if hdr_len < 6 || pos + hdr_len > total_length {
            return Err(CasError::Protocol(format!(
                "invalid ALL_HEADERS entry length {} at offset {} (total {})",
                hdr_len, pos, total_length
            )));
        }
        let body = &data[pos + 6..pos + hdr_len];
        if hdr_type == HEADER_TRANSACTION_DESCRIPTOR {
            if body.len() < 12 {
                return Err(CasError::Protocol(format!(
                    "TransactionDescriptor header too short: {} bytes (expected 12)",
                    body.len()
                )));
            }
            headers.transaction_descriptor.copy_from_slice(&body[0..8]);
            headers.outstanding_request_count =
                u32::from_le_bytes([body[8], body[9], body[10], body[11]]);
        }
        pos += hdr_len;
    }

    Ok((headers, &data[total_length..]))
}

/// Encode a standard TDS 7.2+ `ALL_HEADERS` containing a TransactionDescriptor header (`0x0002`).
pub fn encode_all_headers(txn_desc: [u8; 8], outstanding_request_count: u32) -> Vec<u8> {
    let total_len: u32 = 4 + 18; // TotalLength(4) + HeaderLen(4) + HeaderType(2) + TxnDesc(8) + OutReq(4)
    let hdr_len: u32 = 18;
    let mut buf = Vec::with_capacity(total_len as usize);
    buf.extend_from_slice(&total_len.to_le_bytes());
    buf.extend_from_slice(&hdr_len.to_le_bytes());
    buf.extend_from_slice(&HEADER_TRANSACTION_DESCRIPTOR.to_le_bytes());
    buf.extend_from_slice(&txn_desc);
    buf.extend_from_slice(&outstanding_request_count.to_le_bytes());
    buf
}

fn decode_utf16le(bytes: &[u8]) -> String {
    let mut units = Vec::with_capacity(bytes.len() / 2);
    for &chunk in bytes.as_chunks::<2>().0 {
        units.push(u16::from_le_bytes(chunk));
    }
    String::from_utf16_lossy(&units)
}

/// Parsed SQL Batch (`0x01`) request including `ALL_HEADERS` and UTF-16LE SQL text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SqlBatchRequest {
    pub headers: AllHeaders,
    pub sql: String,
}

/// Parse a full SQL Batch (`0x01`) packet payload.
pub fn parse_sql_batch_full(data: &[u8]) -> CasResult<SqlBatchRequest> {
    let (headers, rest) = parse_all_headers(data)?;
    let sql = decode_utf16le(rest);
    Ok(SqlBatchRequest { headers, sql })
}

/// Backward-compatible SQL Batch text parser.
/// Handles standard TDS 7.2+ `ALL_HEADERS` as well as legacy 4-byte-zero header payloads.
pub fn parse_sql_batch(data: &[u8]) -> String {
    if data.len() < 4 {
        return String::new();
    }
    if let Ok(req) = parse_sql_batch_full(data) {
        return req.sql;
    }
    let hdr_len = u32::from_le_bytes([data[0], data[1], data[2], data[3]]) as usize;
    let text_start = if hdr_len == 0 {
        4
    } else if hdr_len <= data.len() {
        hdr_len
    } else {
        return String::new();
    };
    decode_utf16le(&data[text_start..])
}

/// Well-known MS-TDS RPC Special Stored Procedure IDs (MS-TDS 2.2.6.6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u16)]
pub enum SpecialProcId {
    SpCursor = 1,
    SpCursorOpen = 2,
    SpCursorPrepare = 3,
    SpCursorExecute = 4,
    SpCursorPrepExec = 5,
    SpCursorUnprepare = 6,
    SpCursorFetch = 7,
    SpCursorOption = 8,
    SpCursorClose = 9,
    SpExecuteSql = 10,
    SpPrepare = 11,
    SpExecute = 12,
    SpPrepExec = 13,
    SpPrepExecRpc = 14,
    SpUnprepare = 15,
}

impl SpecialProcId {
    pub fn from_u16(id: u16) -> Option<Self> {
        match id {
            1 => Some(Self::SpCursor),
            2 => Some(Self::SpCursorOpen),
            3 => Some(Self::SpCursorPrepare),
            4 => Some(Self::SpCursorExecute),
            5 => Some(Self::SpCursorPrepExec),
            6 => Some(Self::SpCursorUnprepare),
            7 => Some(Self::SpCursorFetch),
            8 => Some(Self::SpCursorOption),
            9 => Some(Self::SpCursorClose),
            10 => Some(Self::SpExecuteSql),
            11 => Some(Self::SpPrepare),
            12 => Some(Self::SpExecute),
            13 => Some(Self::SpPrepExec),
            14 => Some(Self::SpPrepExecRpc),
            15 => Some(Self::SpUnprepare),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::SpCursor => "sp_cursor",
            Self::SpCursorOpen => "sp_cursoropen",
            Self::SpCursorPrepare => "sp_cursorprepare",
            Self::SpCursorExecute => "sp_cursorexecute",
            Self::SpCursorPrepExec => "sp_cursorprepexec",
            Self::SpCursorUnprepare => "sp_cursorunprepare",
            Self::SpCursorFetch => "sp_cursorfetch",
            Self::SpCursorOption => "sp_cursoroption",
            Self::SpCursorClose => "sp_cursorclose",
            Self::SpExecuteSql => "sp_executesql",
            Self::SpPrepare => "sp_prepare",
            Self::SpExecute => "sp_execute",
            Self::SpPrepExec => "sp_prepexec",
            Self::SpPrepExecRpc => "sp_prepexecrpc",
            Self::SpUnprepare => "sp_unprepare",
        }
    }
}

/// Target stored procedure of an MS-TDS RPC call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RpcProc {
    Named(String),
    Special(SpecialProcId),
    UnknownId(u16),
}

impl RpcProc {
    pub fn display_name(&self) -> String {
        match self {
            RpcProc::Named(s) => s.clone(),
            RpcProc::Special(id) => id.name().to_string(),
            RpcProc::UnknownId(id) => format!("proc_id_{}", id),
        }
    }
}

/// A single decoded RPC parameter.
#[derive(Debug, Clone, PartialEq)]
pub struct RpcParam {
    pub name: String,
    pub status_flags: u8,
    pub sql_type: SqlType,
    pub value: SqlValue,
}

impl RpcParam {
    pub fn is_output(&self) -> bool {
        (self.status_flags & PARAM_STATUS_BY_REF) != 0
    }

    pub fn is_default(&self) -> bool {
        (self.status_flags & PARAM_STATUS_DEFAULT) != 0
    }
}

/// Decoded MS-TDS RPC (`0x03`) request.
#[derive(Debug, Clone, PartialEq)]
pub struct RpcRequest {
    pub headers: AllHeaders,
    pub proc: RpcProc,
    pub option_flags: u16,
    pub params: Vec<RpcParam>,
}

struct WireReader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> WireReader<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    fn remaining(&self) -> usize {
        self.buf.len().saturating_sub(self.pos)
    }

    fn peek_u8(&self) -> Option<u8> {
        self.buf.get(self.pos).copied()
    }

    fn read_bytes(&mut self, n: usize) -> CasResult<&'a [u8]> {
        let end = self
            .pos
            .checked_add(n)
            .ok_or_else(|| CasError::Protocol("wire reader offset overflow".into()))?;
        if end > self.buf.len() {
            return Err(CasError::Protocol(format!(
                "unexpected EOF: need {} bytes at offset {}, total {}",
                n,
                self.pos,
                self.buf.len()
            )));
        }
        let slice = &self.buf[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    fn read_u8(&mut self) -> CasResult<u8> {
        Ok(self.read_bytes(1)?[0])
    }

    fn read_u16_le(&mut self) -> CasResult<u16> {
        let b = self.read_bytes(2)?;
        Ok(u16::from_le_bytes([b[0], b[1]]))
    }

    fn read_i16_le(&mut self) -> CasResult<i16> {
        let b = self.read_bytes(2)?;
        Ok(i16::from_le_bytes([b[0], b[1]]))
    }

    fn read_u32_le(&mut self) -> CasResult<u32> {
        let b = self.read_bytes(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn read_i32_le(&mut self) -> CasResult<i32> {
        let b = self.read_bytes(4)?;
        Ok(i32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn read_u64_le(&mut self) -> CasResult<u64> {
        let b = self.read_bytes(8)?;
        Ok(u64::from_le_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
    }

    fn read_i64_le(&mut self) -> CasResult<i64> {
        let b = self.read_bytes(8)?;
        Ok(i64::from_le_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
    }

    fn read_b_varchar(&mut self) -> CasResult<String> {
        let cch = self.read_u8()? as usize;
        if cch == 0 {
            return Ok(String::new());
        }
        let bytes = self.read_bytes(cch * 2)?;
        Ok(decode_utf16le(bytes))
    }

    fn read_plp(&mut self) -> CasResult<Option<Vec<u8>>> {
        let total = self.read_u64_le()?;
        if total == 0xFFFF_FFFF_FFFF_FFFF {
            return Ok(None);
        }
        let mut out = if total != 0xFFFF_FFFF_FFFF_FFFE && total <= 16 * 1024 * 1024 {
            Vec::with_capacity(total as usize)
        } else {
            Vec::new()
        };
        loop {
            let chunk_len = self.read_u32_le()? as usize;
            if chunk_len == 0 {
                break;
            }
            let chunk = self.read_bytes(chunk_len)?;
            out.extend_from_slice(chunk);
        }
        Ok(Some(out))
    }

    fn read_udt_name(&mut self) -> CasResult<String> {
        let length = usize::from(self.read_u8()?);
        let raw = self.read_bytes(length * 2)?;
        let units = raw.as_chunks::<2>().0.iter().copied().map(u16::from_le_bytes);
        let name = char::decode_utf16(units).collect::<Result<String, _>>().map_err(|_| CasError::Protocol("Nome UDT inválido.".into()))?;
        if length > 128 || name.contains('\0') { return Err(CasError::Protocol("Nome UDT inválido.".into())); }
        Ok(name)
    }

    /// TYPE_INFO de UDT em RPC: banco, schema e nome.
    fn read_udt_type(&mut self) -> CasResult<cassql_types::ClrUdtType> {
        let database = self.read_udt_name()?;
        let schema = self.read_udt_name()?;
        let name = self.read_udt_name()?;
        if name.is_empty() { return Err(CasError::Protocol("Nome UDT ausente.".into())); }
        Ok(cassql_types::ClrUdtType { database, schema, name, assembly_qualified_name: String::new(), maximum: -1, byte_ordered: false })
    }

    fn read_udt_plp(&mut self) -> CasResult<SqlValue> {
        const UNKNOWN: u64 = u64::MAX - 1;
        let total = self.read_u64_le()?;
        if total == u64::MAX { return Ok(SqlValue::Null); }
        if total != UNKNOWN && total > 64 * 1024 * 1024 - 32 {
            return Err(CasError::Protocol("O valor UDT excede o limite CLR.".into()));
        }
        let mut bytes = Vec::new();
        loop {
            let size = self.read_u32_le()? as usize;
            if size == 0 { break; }
            let length = bytes.len().saturating_add(size);
            if length > 64 * 1024 * 1024 - 32 || length as u64 > total {
                return Err(CasError::Protocol("Tamanho PLP inválido no parâmetro UDT.".into()));
            }
            bytes.extend_from_slice(self.read_bytes(size)?);
        }
        if total != UNKNOWN && bytes.len() as u64 != total {
            return Err(CasError::Protocol("Tamanho PLP inválido no parâmetro UDT.".into()));
        }
        Ok(SqlValue::Bytes(bytes))
    }
}

fn decode_time_units_to_ticks(bytes: &[u8], scale: u8) -> i64 {
    let mut le = [0u8; 8];
    let n = bytes.len().min(8);
    le[..n].copy_from_slice(&bytes[..n]);
    let units = u64::from_le_bytes(le);
    (units * 10u64.pow((7 - scale.min(7)) as u32)) as i64
}

fn decode_date_u24_to_epoch_days(bytes: &[u8]) -> i32 {
    let days_0001 = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], 0]) as i64;
    (days_0001 - DAYS_0001_TO_1970) as i32
}

fn decode_decimal_bytes(bytes: &[u8], scale: u8) -> CasResult<SqlValue> {
    if bytes.is_empty() {
        return Ok(SqlValue::Null);
    }
    if bytes.len() > 17 {
        return Err(CasError::Protocol(format!(
            "invalid TDS DECIMAL byte length: {} (max 17)",
            bytes.len()
        )));
    }
    let sign = bytes[0];
    if sign != 0 && sign != 1 {
        return Err(CasError::Protocol(format!(
            "invalid TDS DECIMAL sign byte: 0x{:02X} (expected 0 or 1)",
            sign
        )));
    }
    let mut mag_buf = [0u8; 16];
    let mag_len = bytes.len() - 1;
    mag_buf[..mag_len].copy_from_slice(&bytes[1..]);
    let mag = u128::from_le_bytes(mag_buf);
    if mag > i128::MAX as u128 {
        return Err(CasError::Protocol(format!(
            "TDS DECIMAL magnitude {} exceeds i128::MAX",
            mag
        )));
    }
    let value = if sign == 0 {
        -(mag as i128)
    } else {
        mag as i128
    };
    Ok(SqlValue::Decimal { value, scale })
}

fn decode_money8(hi_lo: &[u8]) -> SqlValue {
    let hi = i32::from_le_bytes([hi_lo[0], hi_lo[1], hi_lo[2], hi_lo[3]]) as i64;
    let lo = u32::from_le_bytes([hi_lo[4], hi_lo[5], hi_lo[6], hi_lo[7]]) as i64;
    let scaled = (hi << 32) | lo;
    SqlValue::Decimal {
        value: scaled as i128,
        scale: 4,
    }
}

fn decode_datetime8(bytes: &[u8]) -> SqlValue {
    let days_1900 = i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as i64;
    let ticks_300hz = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]) as i64;
    let days_epoch = days_1900 - DAYS_1900_TO_1970;
    // TYP: datetime = 1/300 s; SQL Server mostra o tick arredondado ao ms (ticks 37 -> .123, nao .123333).
    let time_ticks = ((ticks_300hz * 10 + 1) / 3) * 10_000;
    SqlValue::DateTime(days_epoch * TICKS_PER_DAY + time_ticks)
}

fn decode_datetime4(bytes: &[u8]) -> SqlValue {
    let days_1900 = u16::from_le_bytes([bytes[0], bytes[1]]) as i64;
    let minutes = u16::from_le_bytes([bytes[2], bytes[3]]) as i64;
    let days_epoch = days_1900 - DAYS_1900_TO_1970;
    SqlValue::DateTime(days_epoch * TICKS_PER_DAY + minutes * 600_000_000)
}

fn decode_typed_param(reader: &mut WireReader<'_>) -> CasResult<(SqlType, SqlValue)> {
    let type_id = reader.read_u8()?;
    match type_id {
        TYPE_NULL => Ok((SqlType::NVarChar { max: Some(4000) }, SqlValue::Null)),
        TYPE_BIT => {
            let b = reader.read_u8()?;
            Ok((SqlType::Bit, SqlValue::Bool(b != 0)))
        }
        TYPE_INT1 => {
            let v = reader.read_u8()?;
            Ok((SqlType::TinyInt, SqlValue::I8(v as i8)))
        }
        TYPE_INT2 => {
            let v = reader.read_i16_le()?;
            Ok((SqlType::SmallInt, SqlValue::I16(v)))
        }
        TYPE_INT4 => {
            let v = reader.read_i32_le()?;
            Ok((SqlType::Int, SqlValue::I32(v)))
        }
        TYPE_INT8 => {
            let v = reader.read_i64_le()?;
            Ok((SqlType::BigInt, SqlValue::I64(v)))
        }
        TYPE_FLT4 => {
            let b = reader.read_bytes(4)?;
            Ok((
                SqlType::Real,
                SqlValue::F32(f32::from_le_bytes([b[0], b[1], b[2], b[3]])),
            ))
        }
        TYPE_FLT8 => {
            let b = reader.read_bytes(8)?;
            Ok((
                SqlType::Float { n: 53 },
                SqlValue::F64(f64::from_le_bytes([
                    b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
                ])),
            ))
        }
        TYPE_MONEY => {
            let b = reader.read_bytes(8)?;
            Ok((SqlType::Money, decode_money8(b)))
        }
        TYPE_MONEY4 => {
            let v = reader.read_i32_le()?;
            Ok((
                SqlType::SmallMoney,
                SqlValue::Decimal {
                    value: v as i128,
                    scale: 4,
                },
            ))
        }
        TYPE_DATETIME => {
            let b = reader.read_bytes(8)?;
            Ok((SqlType::DateTime, decode_datetime8(b)))
        }
        TYPE_DATETIM4 => {
            let b = reader.read_bytes(4)?;
            Ok((SqlType::SmallDateTime, decode_datetime4(b)))
        }
        TYPE_BITN => {
            let _max_len = reader.read_u8()?;
            let len = reader.read_u8()?;
            if len == 0 {
                Ok((SqlType::Bit, SqlValue::Null))
            } else {
                let b = reader.read_u8()?;
                Ok((SqlType::Bit, SqlValue::Bool(b != 0)))
            }
        }
        TYPE_INTN => {
            let max_len = reader.read_u8()?;
            let sql_type = match max_len {
                1 => SqlType::TinyInt,
                2 => SqlType::SmallInt,
                4 => SqlType::Int,
                8 => SqlType::BigInt,
                other => {
                    return Err(CasError::Protocol(format!(
                        "invalid INTN max_len: {}",
                        other
                    )))
                }
            };
            let len = reader.read_u8()?;
            let val = match len {
                0 => SqlValue::Null,
                1 => SqlValue::I8(reader.read_u8()? as i8),
                2 => SqlValue::I16(reader.read_i16_le()?),
                4 => SqlValue::I32(reader.read_i32_le()?),
                8 => SqlValue::I64(reader.read_i64_le()?),
                other => {
                    return Err(CasError::Protocol(format!(
                        "invalid INTN value len: {}",
                        other
                    )))
                }
            };
            Ok((sql_type, val))
        }
        TYPE_FLTN => {
            let max_len = reader.read_u8()?;
            let sql_type = if max_len <= 4 {
                SqlType::Real
            } else {
                SqlType::Float { n: 53 }
            };
            let len = reader.read_u8()?;
            let val = match len {
                0 => SqlValue::Null,
                4 => {
                    let b = reader.read_bytes(4)?;
                    SqlValue::F32(f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
                }
                8 => {
                    let b = reader.read_bytes(8)?;
                    SqlValue::F64(f64::from_le_bytes([
                        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
                    ]))
                }
                other => {
                    return Err(CasError::Protocol(format!(
                        "invalid FLTN value len: {}",
                        other
                    )))
                }
            };
            Ok((sql_type, val))
        }
        TYPE_DECIMALN | TYPE_NUMERICN => {
            let _max_len = reader.read_u8()?;
            let precision = reader.read_u8()?;
            let scale = reader.read_u8()?;
            let sql_type = if type_id == TYPE_DECIMALN {
                SqlType::Decimal { precision, scale }
            } else {
                SqlType::Numeric { precision, scale }
            };
            let len = reader.read_u8()? as usize;
            if len == 0 {
                Ok((sql_type, SqlValue::Null))
            } else {
                let b = reader.read_bytes(len)?;
                Ok((sql_type, decode_decimal_bytes(b, scale)?))
            }
        }
        TYPE_MONEYN => {
            let max_len = reader.read_u8()?;
            let sql_type = if max_len <= 4 {
                SqlType::SmallMoney
            } else {
                SqlType::Money
            };
            let len = reader.read_u8()?;
            let val = match len {
                0 => SqlValue::Null,
                4 => SqlValue::Decimal {
                    value: reader.read_i32_le()? as i128,
                    scale: 4,
                },
                8 => {
                    let b = reader.read_bytes(8)?;
                    decode_money8(b)
                }
                other => {
                    return Err(CasError::Protocol(format!(
                        "invalid MONEYN value len: {}",
                        other
                    )))
                }
            };
            Ok((sql_type, val))
        }
        TYPE_GUID => {
            let _max_len = reader.read_u8()?;
            let len = reader.read_u8()?;
            match len {
                0 => Ok((SqlType::UniqueIdentifier, SqlValue::Null)),
                16 => {
                    let b = reader.read_bytes(16)?;
                    let mut g = [0u8; 16];
                    g.copy_from_slice(b);
                    Ok((SqlType::UniqueIdentifier, SqlValue::Guid(cassql_types::guid_swap(g))))
                }
                other => Err(CasError::Protocol(format!(
                    "invalid GUID value len: {}",
                    other
                ))),
            }
        }
        TYPE_DATE => {
            let len = reader.read_u8()?;
            match len {
                0 => Ok((SqlType::Date, SqlValue::Null)),
                3 => {
                    let b = reader.read_bytes(3)?;
                    Ok((SqlType::Date, SqlValue::Date(decode_date_u24_to_epoch_days(b))))
                }
                other => Err(CasError::Protocol(format!(
                    "invalid DATE value len: {}",
                    other
                ))),
            }
        }
        TYPE_TIME => {
            let scale = reader.read_u8()?;
            let len = reader.read_u8()? as usize;
            if len == 0 {
                Ok((SqlType::Time { scale }, SqlValue::Null))
            } else {
                let b = reader.read_bytes(len)?;
                Ok((
                    SqlType::Time { scale },
                    SqlValue::Time(decode_time_units_to_ticks(b, scale)),
                ))
            }
        }
        TYPE_DATETIME2 => {
            let scale = reader.read_u8()?;
            let len = reader.read_u8()? as usize;
            if len == 0 {
                Ok((SqlType::DateTime2 { scale }, SqlValue::Null))
            } else if len >= 6 {
                let b = reader.read_bytes(len)?;
                let time_len = len - 3;
                let time_ticks = decode_time_units_to_ticks(&b[..time_len], scale);
                let days_epoch = decode_date_u24_to_epoch_days(&b[time_len..]) as i64;
                Ok((
                    SqlType::DateTime2 { scale },
                    SqlValue::DateTime(days_epoch * TICKS_PER_DAY + time_ticks),
                ))
            } else {
                Err(CasError::Protocol(format!(
                    "invalid DATETIME2 value len: {}",
                    len
                )))
            }
        }
        TYPE_DATETIMEOFFSET => {
            let scale = reader.read_u8()?;
            let len = reader.read_u8()? as usize;
            if len == 0 {
                Ok((SqlType::DateTimeOffset { scale }, SqlValue::Null))
            } else if len >= 8 {
                let b = reader.read_bytes(len)?;
                let time_len = len - 5;
                let time_ticks = decode_time_units_to_ticks(&b[..time_len], scale);
                let days_epoch =
                    decode_date_u24_to_epoch_days(&b[time_len..time_len + 3]) as i64;
                let tz_minutes =
                    i16::from_le_bytes([b[time_len + 3], b[time_len + 4]]) as i32;
                Ok((
                    SqlType::DateTimeOffset { scale },
                    SqlValue::DateTimeOffset(days_epoch * TICKS_PER_DAY + time_ticks, tz_minutes * 60),
                ))
            } else {
                Err(CasError::Protocol(format!(
                    "invalid DATETIMEOFFSET value len: {}",
                    len
                )))
            }
        }
        TYPE_DATETIMN => {
            let max_len = reader.read_u8()?;
            let sql_type = if max_len <= 4 {
                SqlType::SmallDateTime
            } else {
                SqlType::DateTime
            };
            let len = reader.read_u8()?;
            let val = match len {
                0 => SqlValue::Null,
                4 => {
                    let b = reader.read_bytes(4)?;
                    decode_datetime4(b)
                }
                8 => {
                    let b = reader.read_bytes(8)?;
                    decode_datetime8(b)
                }
                other => {
                    return Err(CasError::Protocol(format!(
                        "invalid DATETIMN value len: {}",
                        other
                    )))
                }
            };
            Ok((sql_type, val))
        }
        0x63 => {
            // NTEXTTYPE (0x63): 4-byte max_len, 5-byte collation, 4-byte byte_len (0xFFFFFFFF = NULL), UTF-16LE data
            let _max_len = reader.read_u32_le()?;
            let _collation = reader.read_bytes(5)?;
            let len = reader.read_u32_le()?;
            let val = if len == 0xFFFF_FFFF {
                SqlValue::Null
            } else {
                let bytes = reader.read_bytes(len as usize)?;
                SqlValue::String(decode_utf16le(bytes))
            };
            Ok((SqlType::NVarChar { max: None }, val))
        }
        0x23 => {
            // TEXTTYPE (0x23): 4-byte max_len, 5-byte collation, 4-byte byte_len (0xFFFFFFFF = NULL), ASCII/UTF-8 data
            let _max_len = reader.read_u32_le()?;
            let _collation = reader.read_bytes(5)?;
            let len = reader.read_u32_le()?;
            let val = if len == 0xFFFF_FFFF {
                SqlValue::Null
            } else {
                let bytes = reader.read_bytes(len as usize)?;
                SqlValue::String(crate::tokens::decode_cp1252(bytes))
            };
            Ok((SqlType::VarChar { max: None }, val))
        }
        0x22 => {
            // IMAGETYPE (0x22): 4-byte max_len, 4-byte byte_len (0xFFFFFFFF = NULL), raw bytes
            let _max_len = reader.read_u32_le()?;
            let len = reader.read_u32_le()?;
            let val = if len == 0xFFFF_FFFF {
                SqlValue::Null
            } else {
                let bytes = reader.read_bytes(len as usize)?;
                SqlValue::Bytes(bytes.to_vec())
            };
            Ok((SqlType::VarBinary { max: None }, val))
        }
        TYPE_NVARCHAR | TYPE_NCHAR => {
            let max_len = reader.read_u16_le()?;
            let _collation = reader.read_bytes(5)?;
            let sql_type = if type_id == TYPE_NCHAR {
                SqlType::NChar {
                    len: (max_len as usize) / 2,
                }
            } else if max_len == 0xFFFF {
                SqlType::NVarChar { max: None }
            } else {
                SqlType::NVarChar {
                    max: Some((max_len as usize) / 2),
                }
            };
            let val = if max_len == 0xFFFF {
                match reader.read_plp()? {
                    None => SqlValue::Null,
                    Some(bytes) => SqlValue::String(decode_utf16le(&bytes)),
                }
            } else {
                let len = reader.read_u16_le()?;
                if len == 0xFFFF {
                    SqlValue::Null
                } else {
                    let bytes = reader.read_bytes(len as usize)?;
                    SqlValue::String(decode_utf16le(bytes))
                }
            };
            Ok((sql_type, val))
        }
        TYPE_BIGVARCHAR | TYPE_BIGCHAR => {
            let max_len = reader.read_u16_le()?;
            let _collation = reader.read_bytes(5)?;
            let sql_type = if type_id == TYPE_BIGCHAR {
                SqlType::Char {
                    len: max_len as usize,
                }
            } else if max_len == 0xFFFF {
                SqlType::VarChar { max: None }
            } else {
                SqlType::VarChar {
                    max: Some(max_len as usize),
                }
            };
            let val = if max_len == 0xFFFF {
                match reader.read_plp()? {
                    None => SqlValue::Null,
                    Some(bytes) => SqlValue::String(crate::tokens::decode_cp1252(&bytes)),
                }
            } else {
                let len = reader.read_u16_le()?;
                if len == 0xFFFF {
                    SqlValue::Null
                } else {
                    let bytes = reader.read_bytes(len as usize)?;
                    SqlValue::String(crate::tokens::decode_cp1252(bytes))
                }
            };
            Ok((sql_type, val))
        }
        TYPE_BIGVARBIN | TYPE_BIGBINARY => {
            let max_len = reader.read_u16_le()?;
            let sql_type = if type_id == TYPE_BIGBINARY {
                SqlType::Binary {
                    len: max_len as usize,
                }
            } else if max_len == 0xFFFF {
                SqlType::VarBinary { max: None }
            } else {
                SqlType::VarBinary {
                    max: Some(max_len as usize),
                }
            };
            let val = if max_len == 0xFFFF {
                match reader.read_plp()? {
                    None => SqlValue::Null,
                    Some(bytes) => SqlValue::Bytes(bytes),
                }
            } else {
                let len = reader.read_u16_le()?;
                if len == 0xFFFF {
                    SqlValue::Null
                } else {
                    let bytes = reader.read_bytes(len as usize)?;
                    SqlValue::Bytes(bytes.to_vec())
                }
            };
            Ok((sql_type, val))
        }
        TYPE_UDT => {
            let ty = reader.read_udt_type()?;
            Ok((SqlType::ClrUdt(Box::new(ty)), reader.read_udt_plp()?))
        }
        // TYP: XMLTYPE (0xF1): schema-present byte (+ db/owner/collection when 1), then PLP UTF-16LE.
        TYPE_XML => {
            if reader.read_u8()? != 0 {
                let _db = reader.read_b_varchar()?;
                let _owner = reader.read_b_varchar()?;
                let n = reader.read_u16_le()? as usize;
                reader.read_bytes(n * 2)?;
            }
            let val = match reader.read_plp()? {
                None => SqlValue::Null,
                // SqlClient envia o XML em UTF-16 com BOM (U+FEFF); o SQL Server o descarta.
                Some(bytes) => SqlValue::String(decode_utf16le(&bytes).trim_start_matches('\u{feff}').to_string()),
            };
            Ok((SqlType::Xml, val))
        }
        // JSONTYPE (0xF4): sem bytes de TYPE_INFO; valor em PLP UTF-8.
        TYPE_JSON => {
            let val = match reader.read_plp()? {
                None => SqlValue::Null,
                Some(bytes) => SqlValue::String(String::from_utf8(bytes).map_err(|_| {
                    CasError::Protocol("json parameter is not valid UTF-8".into())
                })?),
            };
            Ok((SqlType::Json, val))
        }
        // VECTORTYPE (0xF5): tamanho maximo (u16) + tipo do elemento, depois tamanho (u16, 0xFFFF = NULL) + valor.
        TYPE_VECTOR => {
            let max_len = reader.read_u16_le()? as usize;
            let elem = reader.read_u8()?;
            if elem != 0 {
                return Err(CasError::Protocol(format!(
                    "unsupported vector element type 0x{:02X} (only float32 is supported)",
                    elem
                )));
            }
            let ty = SqlType::Vector {
                dims: (max_len.saturating_sub(cassql_types::vector::HEADER_LEN) / 4) as u16,
            };
            let len = reader.read_u16_le()?;
            if len == 0xFFFF {
                return Ok((ty, SqlValue::Null));
            }
            let vals = cassql_types::vector::from_wire(reader.read_bytes(len as usize)?)
                .ok_or_else(|| CasError::Protocol("malformed vector parameter value".into()))?;
            Ok((ty, SqlValue::Vector(vals)))
        }
        // TYP: sql_variant (0x62): u32 max, then u32 length + base type + props + data (0 length = NULL).
        TYPE_SSVARIANT => {
            let _max = reader.read_u32_le()?;
            let total = reader.read_u32_le()? as usize;
            if total == 0 {
                return Ok((SqlType::SqlVariant, SqlValue::Null));
            }
            let body = reader.read_bytes(total)?;
            if body.len() < 2 {
                return Err(CasError::Protocol("short sql_variant value".into()));
            }
            let (base, plen) = (body[0], body[1] as usize);
            if body.len() < 2 + plen {
                return Err(CasError::Protocol("short sql_variant properties".into()));
            }
            let (props, data) = (&body[2..2 + plen], &body[2 + plen..]);
            let val = match base {
                TYPE_BIT => SqlValue::Bool(data.first().copied().unwrap_or(0) != 0),
                TYPE_INT1 => SqlValue::I8(data.first().copied().unwrap_or(0) as i8),
                TYPE_INT2 if data.len() >= 2 => SqlValue::I16(i16::from_le_bytes([data[0], data[1]])),
                TYPE_INT4 if data.len() >= 4 => SqlValue::I32(i32::from_le_bytes([data[0], data[1], data[2], data[3]])),
                TYPE_INT8 if data.len() >= 8 => SqlValue::I64(i64::from_le_bytes(data[..8].try_into().unwrap())),
                TYPE_FLT4 if data.len() >= 4 => SqlValue::F32(f32::from_le_bytes([data[0], data[1], data[2], data[3]])),
                TYPE_FLT8 if data.len() >= 8 => SqlValue::F64(f64::from_le_bytes(data[..8].try_into().unwrap())),
                TYPE_DECIMALN | TYPE_NUMERICN if props.len() >= 2 => decode_decimal_bytes(data, props[1])?,
                TYPE_NVARCHAR | TYPE_NCHAR => SqlValue::String(decode_utf16le(data)),
                TYPE_BIGVARCHAR | TYPE_BIGCHAR => SqlValue::String(crate::tokens::decode_cp1252(data)),
                TYPE_BIGVARBIN | TYPE_BIGBINARY => SqlValue::Bytes(data.to_vec()),
                TYPE_DATE if data.len() >= 3 => SqlValue::Date(decode_date_u24_to_epoch_days(data)),
                TYPE_DATETIME if data.len() >= 8 => decode_datetime8(data),
                TYPE_DATETIM4 if data.len() >= 4 => decode_datetime4(data),
                TYPE_GUID if data.len() >= 16 => {
                    let mut g = [0u8; 16];
                    g.copy_from_slice(&data[..16]);
                    SqlValue::Guid(cassql_types::guid_swap(g))
                }
                TYPE_MONEY if data.len() >= 8 => decode_money8(data),
                other => {
                    return Err(CasError::Protocol(format!(
                        "unsupported sql_variant base type: 0x{:02X}",
                        other
                    )))
                }
            };
            Ok((SqlType::SqlVariant, val))
        }
        // CAT2: table-valued parameter (SqlDbType.Structured). Rows come back as a private byte blob
        // (`TVP_MAGIC`) that cassql-exec decodes against the user table type; see `decode_tvp_param`.
        TYPE_TVP => decode_tvp_param(reader),
        other => Err(CasError::Protocol(format!(
            "unsupported TDS RPC parameter type: 0x{:02X}",
            other
        ))),
    }
}

/// CAT2: TDS TVP type id (MS-TDS 2.2.5.5.5.5).
const TYPE_TVP: u8 = 0xF3;
/// CAT2: prefix of the byte blob that carries decoded TVP rows to the executor.
/// Layout: magic, u16 ncols (LE), per CLR column `0x02` + u16 index + database, schema, name (u16 len + UTF-8; its cells are raw bytes), then per row `0x01` + ncols cells, `0x00` end; cell = flag(0 null/1 value) + u32 len + UTF-8 text.
/// ponytail: cells travel as text (`to_string_repr`); the executor converts them to the table type column types.
pub const TVP_MAGIC: &[u8] = b"\x01CASTVP\x01";

fn tvp_type_info_len(type_id: u8) -> CasResult<usize> {
    Ok(match type_id {
        TYPE_INT1 | TYPE_BIT | TYPE_INT2 | TYPE_INT4 | TYPE_INT8 | TYPE_FLT4 | TYPE_FLT8 | TYPE_MONEY | TYPE_MONEY4
        | TYPE_DATETIME | TYPE_DATETIM4 | TYPE_DATE => 0,
        TYPE_INTN | TYPE_BITN | TYPE_FLTN | TYPE_MONEYN | TYPE_DATETIMN | TYPE_GUID | TYPE_TIME | TYPE_DATETIME2
        | TYPE_DATETIMEOFFSET => 1,
        TYPE_DECIMALN | TYPE_NUMERICN => 3,
        TYPE_BIGVARBIN | TYPE_BIGBINARY => 2,
        TYPE_NVARCHAR | TYPE_NCHAR | TYPE_BIGVARCHAR | TYPE_BIGCHAR => 7,
        other => {
            return Err(CasError::Protocol(format!(
                "unsupported TVP column type: 0x{:02X}",
                other
            )))
        }
    })
}

fn decode_tvp_param(reader: &mut WireReader<'_>) -> CasResult<(SqlType, SqlValue)> {
    let _db = reader.read_b_varchar()?;
    let _schema = reader.read_b_varchar()?;
    let _type_name = reader.read_b_varchar()?;
    let ncols = reader.read_u16_le()?;
    let mut blob = TVP_MAGIC.to_vec();
    if ncols == 0xFFFF {
        // TVP_NULL_TOKEN: no metadata, no rows.
        blob.extend_from_slice(&0u16.to_le_bytes());
        blob.push(0);
        let _ = reader.read_u8()?; // TVP_END_TOKEN
        return Ok((SqlType::VarBinary { max: None }, SqlValue::Bytes(blob)));
    }
    blob.extend_from_slice(&ncols.to_le_bytes());
    let mut col_infos: Vec<Vec<u8>> = Vec::with_capacity(ncols as usize);
    for index in 0..ncols {
        let _user_type = reader.read_u32_le()?;
        let _flags = reader.read_u16_le()?;
        let tid = reader.read_u8()?;
        let mut ti = vec![tid];
        if tid == TYPE_UDT {
            let ty = reader.read_udt_type()?;
            blob.push(2);
            blob.extend_from_slice(&index.to_le_bytes());
            for part in [ty.database, ty.schema, ty.name] {
                blob.extend_from_slice(&(part.len() as u16).to_le_bytes());
                blob.extend_from_slice(part.as_bytes());
            }
        } else {
            ti.extend_from_slice(reader.read_bytes(tvp_type_info_len(tid)?)?);
        }
        let _col_name = reader.read_b_varchar()?;
        col_infos.push(ti);
    }
    // optional TVP_ORDER_UNIQUE (0x10) / TVP_COLUMN_ORDERING (0x11), then TVP_END_TOKEN (0x00)
    loop {
        match reader.read_u8()? {
            0x00 => break,
            0x10 => {
                let n = reader.read_u16_le()? as usize;
                reader.read_bytes(n * 3)?;
            }
            0x11 => {
                let n = reader.read_u16_le()? as usize;
                reader.read_bytes(n * 2)?;
            }
            other => {
                return Err(CasError::Protocol(format!(
                    "unexpected token 0x{:02X} in TVP metadata",
                    other
                )))
            }
        }
    }
    loop {
        match reader.read_u8()? {
            0x00 => break,
            0x01 => {
                blob.push(1);
                for ti in &col_infos {
                    if ti[0] == TYPE_UDT {
                        match reader.read_udt_plp()? {
                            SqlValue::Bytes(bytes) => {
                                blob.push(1);
                                blob.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
                                blob.extend_from_slice(&bytes);
                            }
                            _ => blob.extend_from_slice(&[0; 5]),
                        }
                        continue;
                    }
                    // Decode the cell with the regular typed-value decoder: prefix the column type info
                    // to the remaining bytes, then advance by what the value itself consumed.
                    let rest = &reader.buf[reader.pos..];
                    let mut consumed = None;
                    let mut cell = SqlValue::Null;
                    for win in [512usize, rest.len()] {
                        let w = win.min(rest.len());
                        let mut tmp = ti.clone();
                        tmp.extend_from_slice(&rest[..w]);
                        let mut r2 = WireReader::new(&tmp);
                        if let Ok((_, v)) = decode_typed_param(&mut r2) {
                            consumed = Some(r2.pos - ti.len());
                            cell = v;
                            break;
                        }
                    }
                    let Some(n) = consumed else {
                        return Err(CasError::Protocol("invalid TVP row value".into()));
                    };
                    reader.read_bytes(n)?;
                    match cell {
                        SqlValue::Null => {
                            blob.push(0);
                            blob.extend_from_slice(&0u32.to_le_bytes());
                        }
                        v => {
                            let s = match v {
                                SqlValue::Bool(b) => (b as u8).to_string(),
                                other => other.to_string_repr(),
                            };
                            blob.push(1);
                            blob.extend_from_slice(&(s.len() as u32).to_le_bytes());
                            blob.extend_from_slice(s.as_bytes());
                        }
                    }
                }
            }
            other => {
                return Err(CasError::Protocol(format!(
                    "unexpected token 0x{:02X} in TVP rows",
                    other
                )))
            }
        }
    }
    blob.push(0);
    Ok((SqlType::VarBinary { max: None }, SqlValue::Bytes(blob)))
}

/// Parse an MS-TDS RPC (`0x03`) packet payload (ALL_HEADERS + proc name/ID + options + typed parameters).
pub fn parse_rpc(data: &[u8]) -> CasResult<RpcRequest> {
    parse_first_rpc(data).map(|(request, _)| request)
}

/// Como `parse_rpc`, mas recusa a mensagem com mais de uma chamada, em vez de executar só a primeira.
pub fn parse_single_rpc(data: &[u8]) -> CasResult<RpcRequest> {
    match parse_first_rpc(data)? {
        (request, 0) => Ok(request),
        _ => Err(CasError::Protocol("more than one RPC in the same message".into())),
    }
}

/// Devolve também quantos bytes sobraram depois da primeira chamada.
fn parse_first_rpc(data: &[u8]) -> CasResult<(RpcRequest, usize)> {
    let (headers, body) = parse_all_headers(data)?;
    let mut reader = WireReader::new(body);

    let name_len = reader.read_u16_le()?;
    let proc = if name_len == 0xFFFF {
        let proc_id = reader.read_u16_le()?;
        match SpecialProcId::from_u16(proc_id) {
            Some(sp) => RpcProc::Special(sp),
            None => RpcProc::UnknownId(proc_id),
        }
    } else {
        let name_bytes = reader.read_bytes((name_len as usize) * 2)?;
        RpcProc::Named(decode_utf16le(name_bytes))
    };

    let option_flags = reader.read_u16_le()?;
    let mut params = Vec::new();

    while reader.remaining() > 0 {
        if let Some(next) = reader.peek_u8() {
            if next == RPC_BATCH_SEP_72 || next == RPC_BATCH_SEP_71 {
                break;
            }
        }
        let name = reader.read_b_varchar()?;
        let status_flags = reader.read_u8()?;
        let (sql_type, value) = decode_typed_param(&mut reader)?;
        params.push(RpcParam {
            name,
            status_flags,
            sql_type,
            value,
        });
    }

    debug!(
        proc = %proc.display_name(),
        option_flags,
        param_count = params.len(),
        "parsed TDS RPC packet"
    );

    let rest = reader.remaining();
    Ok((RpcRequest {
        headers,
        proc,
        option_flags,
        params,
    }, rest))
}

/// Encode an `RpcRequest` into MS-TDS RPC (`0x03`) wire format (useful for testing and client tooling).
pub fn encode_rpc_request(req: &RpcRequest) -> Vec<u8> {
    let mut buf = encode_all_headers(
        req.headers.transaction_descriptor,
        req.headers.outstanding_request_count,
    );
    match &req.proc {
        RpcProc::Named(name) => {
            let units: Vec<u16> = name.encode_utf16().collect();
            buf.extend_from_slice(&(units.len() as u16).to_le_bytes());
            for u in units {
                buf.extend_from_slice(&u.to_le_bytes());
            }
        }
        RpcProc::Special(sp) => {
            buf.extend_from_slice(&0xFFFFu16.to_le_bytes());
            buf.extend_from_slice(&(*sp as u16).to_le_bytes());
        }
        RpcProc::UnknownId(id) => {
            buf.extend_from_slice(&0xFFFFu16.to_le_bytes());
            buf.extend_from_slice(&id.to_le_bytes());
        }
    }
    buf.extend_from_slice(&req.option_flags.to_le_bytes());
    for param in &req.params {
        let units: Vec<u16> = param.name.encode_utf16().take(128).collect();
        buf.push(units.len() as u8);
        for u in units {
            buf.extend_from_slice(&u.to_le_bytes());
        }
        buf.push(param.status_flags);
        if let SqlType::ClrUdt(ty) = &param.sql_type {
            buf.push(TYPE_UDT);
            crate::tokens::push_b_varchar(&mut buf, &ty.database);
            crate::tokens::push_b_varchar(&mut buf, &ty.schema);
            crate::tokens::push_b_varchar(&mut buf, &ty.name);
        } else {
            encode_type_info(&mut buf, &param.sql_type);
        }
        encode_typed_value(&mut buf, &param.sql_type, &param.value);
    }
    buf
}

/// MS-TDS Transaction Manager Request types (MS-TDS 2.2.6.8).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u16)]
pub enum TmRequestType {
    GetDtcAddress = 0,
    PropagateXact = 1,
    BeginXact = 5,
    PromoteXact = 6,
    CommitXact = 7,
    RollbackXact = 8,
    SaveXact = 9,
}

impl TmRequestType {
    pub fn from_u16(v: u16) -> Option<Self> {
        match v {
            0 => Some(Self::GetDtcAddress),
            1 => Some(Self::PropagateXact),
            5 => Some(Self::BeginXact),
            6 => Some(Self::PromoteXact),
            7 => Some(Self::CommitXact),
            8 => Some(Self::RollbackXact),
            9 => Some(Self::SaveXact),
            _ => None,
        }
    }
}

/// Decode MS-TDS Transaction Manager isolation level byte (MS-TDS 2.2.6.8).
pub fn decode_tm_isolation_level(byte: u8) -> CasResult<Option<IsolationLevel>> {
    match byte {
        0x00 => Ok(None), // No change / default
        0x01 => Ok(Some(IsolationLevel::ReadUncommitted)),
        0x02 => Ok(Some(IsolationLevel::ReadCommitted)),
        0x03 => Ok(Some(IsolationLevel::RepeatableRead)),
        0x04 => Ok(Some(IsolationLevel::Serializable)),
        0x05 => Ok(Some(IsolationLevel::Snapshot)),
        other => Err(CasError::Protocol(format!(
            "unknown TransactionManager isolation level: 0x{:02X}",
            other
        ))),
    }
}

/// Encode an `IsolationLevel` to its MS-TDS Transaction Manager wire byte.
pub fn encode_tm_isolation_level(iso: Option<IsolationLevel>) -> u8 {
    match iso {
        None => 0x00,
        Some(IsolationLevel::ReadUncommitted) => 0x01,
        Some(IsolationLevel::ReadCommitted) | Some(IsolationLevel::ReadCommittedSnapshot) => 0x02,
        Some(IsolationLevel::RepeatableRead) => 0x03,
        Some(IsolationLevel::Serializable) => 0x04,
        Some(IsolationLevel::Snapshot) => 0x05,
    }
}

/// Parsed MS-TDS Transaction Manager (`0x0E` / `0x0F`) packet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransactionManagerRequest {
    pub headers: AllHeaders,
    pub request_type: TmRequestType,
    pub isolation_level: Option<IsolationLevel>,
    pub name: Option<String>,
    pub flags: u8,
    pub chained_begin_isolation: Option<IsolationLevel>,
    pub chained_begin_name: Option<String>,
    pub payload: Vec<u8>,
}

/// Parse an MS-TDS Transaction Manager packet payload (MS-TDS 2.2.6.8).
pub fn parse_transaction_manager(data: &[u8]) -> CasResult<TransactionManagerRequest> {
    let (headers, body) = parse_all_headers(data)?;
    let mut reader = WireReader::new(body);

    let req_type_raw = reader.read_u16_le()?;
    let request_type = TmRequestType::from_u16(req_type_raw).ok_or_else(|| {
        CasError::Protocol(format!(
            "unknown TransactionManager request type: {}",
            req_type_raw
        ))
    })?;

    let mut isolation_level = None;
    let mut name = None;
    let mut flags = 0u8;
    let mut chained_begin_isolation = None;
    let mut chained_begin_name = None;
    let mut payload = Vec::new();

    match request_type {
        TmRequestType::GetDtcAddress | TmRequestType::PropagateXact => {
            if reader.remaining() >= 2 {
                let len = reader.read_u16_le()? as usize;
                if len > 0 {
                    payload = reader.read_bytes(len)?.to_vec();
                }
            }
        }
        TmRequestType::BeginXact => {
            let iso_byte = reader.read_u8()?;
            isolation_level = decode_tm_isolation_level(iso_byte)?;
            if reader.remaining() > 0 {
                let n = reader.read_b_varchar()?;
                if !n.is_empty() {
                    name = Some(n);
                }
            }
        }
        TmRequestType::PromoteXact => {}
        TmRequestType::CommitXact | TmRequestType::RollbackXact => {
            if reader.remaining() > 0 {
                let n = reader.read_b_varchar()?;
                if !n.is_empty() {
                    name = Some(n);
                }
            }
            if reader.remaining() > 0 {
                flags = reader.read_u8()?;
                if (flags & 0x01) != 0 && reader.remaining() > 0 {
                    let iso_byte = reader.read_u8()?;
                    chained_begin_isolation = decode_tm_isolation_level(iso_byte)?;
                    if reader.remaining() > 0 {
                        let cn = reader.read_b_varchar()?;
                        if !cn.is_empty() {
                            chained_begin_name = Some(cn);
                        }
                    }
                }
            }
        }
        TmRequestType::SaveXact => {
            if reader.remaining() > 0 {
                let n = reader.read_b_varchar()?;
                if !n.is_empty() {
                    name = Some(n);
                }
            }
        }
    }

    debug!(
        ?request_type,
        ?isolation_level,
        ?name,
        flags,
        "parsed TDS TransactionManager packet"
    );

    Ok(TransactionManagerRequest {
        headers,
        request_type,
        isolation_level,
        name,
        flags,
        chained_begin_isolation,
        chained_begin_name,
        payload,
    })
}

fn push_tm_name(buf: &mut Vec<u8>, name: Option<&str>) {
    match name {
        Some(s) if !s.is_empty() => {
            let units: Vec<u16> = s.encode_utf16().take(255).collect();
            buf.push(units.len() as u8);
            for u in units {
                buf.extend_from_slice(&u.to_le_bytes());
            }
        }
        _ => buf.push(0),
    }
}

/// Encode a `TransactionManagerRequest` into MS-TDS wire format.
pub fn encode_transaction_manager(req: &TransactionManagerRequest) -> Vec<u8> {
    let mut buf = encode_all_headers(
        req.headers.transaction_descriptor,
        req.headers.outstanding_request_count,
    );
    buf.extend_from_slice(&(req.request_type as u16).to_le_bytes());
    match req.request_type {
        TmRequestType::GetDtcAddress | TmRequestType::PropagateXact => {
            buf.extend_from_slice(&(req.payload.len() as u16).to_le_bytes());
            buf.extend_from_slice(&req.payload);
        }
        TmRequestType::BeginXact => {
            buf.push(encode_tm_isolation_level(req.isolation_level));
            push_tm_name(&mut buf, req.name.as_deref());
        }
        TmRequestType::PromoteXact => {}
        TmRequestType::CommitXact | TmRequestType::RollbackXact => {
            push_tm_name(&mut buf, req.name.as_deref());
            buf.push(req.flags);
            if (req.flags & 0x01) != 0 {
                buf.push(encode_tm_isolation_level(req.chained_begin_isolation));
                push_tm_name(&mut buf, req.chained_begin_name.as_deref());
            }
        }
        TmRequestType::SaveXact => {
            push_tm_name(&mut buf, req.name.as_deref());
        }
    }
    buf
}

/// Parsed MS-TDS Attention (`0x06`) cancellation signal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AttentionRequest {
    pub status: u8,
}

/// Returns true if `pkt` is an MS-TDS Attention (`0x06`) cancellation packet.
pub fn is_attention_packet(pkt: &Packet) -> bool {
    pkt.ptype == (PacketType::Attention as u8)
}

/// Validate and parse an MS-TDS Attention (`0x06`) packet.
pub fn parse_attention(pkt: &Packet) -> CasResult<AttentionRequest> {
    if !is_attention_packet(pkt) {
        return Err(CasError::Protocol(format!(
            "expected Attention packet (0x06), got 0x{:02X}",
            pkt.ptype
        )));
    }
    Ok(AttentionRequest { status: pkt.status })
}

/// Build the MS-TDS Attention ACK `DONE` token (`DONE_ATTN = 0x0020`, `cur_cmd = 0`, `rowcount = 0`).
pub fn encode_attention_ack() -> Vec<u8> {
    encode_done_with_status(DONE_ATTN, 0, 0)
}
