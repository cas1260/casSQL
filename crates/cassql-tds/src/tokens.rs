use crate::login::DEFAULT_COLLATION;
use cassql_types::{SqlType, SqlValue};

/// MS-TDS Token type IDs (MS-TDS 2.2.7).
pub const TOKEN_RETURNSTATUS: u8 = 0x79;
pub const TOKEN_COLMETADATA: u8 = 0x81;
pub const TOKEN_ERROR: u8 = 0xAA;
pub const TOKEN_INFO: u8 = 0xAB;
pub const TOKEN_RETURNVALUE: u8 = 0xAC;
pub const TOKEN_ROW: u8 = 0xD1;
pub const TOKEN_DONE: u8 = 0xFD;
pub const TOKEN_DONEPROC: u8 = 0xFE;
pub const TOKEN_DONEINPROC: u8 = 0xFF;

/// MS-TDS DONE / DONEPROC / DONEINPROC status bitflags (MS-TDS 2.2.7.5).
pub const DONE_FINAL: u16 = 0x0000;
pub const DONE_MORE: u16 = 0x0001;
pub const DONE_ERROR: u16 = 0x0002;
pub const DONE_INXACT: u16 = 0x0004;
pub const DONE_COUNT: u16 = 0x0010;
pub const DONE_ATTN: u16 = 0x0020;
pub const DONE_SRVERROR: u16 = 0x0100;

/// MS-TDS Data Type IDs (MS-TDS 2.2.5.4).
pub const TYPE_NULL: u8 = 0x1F;
pub const TYPE_GUID: u8 = 0x24;
pub const TYPE_INTN: u8 = 0x26;
pub const TYPE_DATE: u8 = 0x28;
pub const TYPE_TIME: u8 = 0x29;
pub const TYPE_DATETIME2: u8 = 0x2A;
pub const TYPE_DATETIMEOFFSET: u8 = 0x2B;
pub const TYPE_INT1: u8 = 0x30;
pub const TYPE_BIT: u8 = 0x32;
pub const TYPE_INT2: u8 = 0x34;
pub const TYPE_INT4: u8 = 0x38;
pub const TYPE_DATETIM4: u8 = 0x3A;
pub const TYPE_FLT4: u8 = 0x3B;
pub const TYPE_MONEY: u8 = 0x3C;
pub const TYPE_DATETIME: u8 = 0x3D;
pub const TYPE_FLT8: u8 = 0x3E;
pub const TYPE_BITN: u8 = 0x68;
pub const TYPE_DECIMALN: u8 = 0x6A;
pub const TYPE_NUMERICN: u8 = 0x6C;
pub const TYPE_FLTN: u8 = 0x6D;
pub const TYPE_MONEYN: u8 = 0x6E;
pub const TYPE_DATETIMN: u8 = 0x6F;
pub const TYPE_MONEY4: u8 = 0x7A;
pub const TYPE_INT8: u8 = 0x7F;
pub const TYPE_BIGVARBIN: u8 = 0xA5;
pub const TYPE_BIGVARCHAR: u8 = 0xA7;
pub const TYPE_BIGBINARY: u8 = 0xAD;
pub const TYPE_BIGCHAR: u8 = 0xAF;
pub const TYPE_NVARCHAR: u8 = 0xE7;
pub const TYPE_NCHAR: u8 = 0xEF;
pub const TYPE_XML: u8 = 0xF1;
pub const TYPE_UDT: u8 = 0xF0;
/// SQL Server 2025 native types (need FeatureExt JSONSUPPORT / VECTORSUPPORT acknowledged).
pub const TYPE_JSON: u8 = 0xF4;
pub const TYPE_VECTOR: u8 = 0xF5;
pub const TYPE_SSVARIANT: u8 = 0x62;

/// Days between `0001-01-01` and Unix epoch `1970-01-01` (proleptic Gregorian).
pub const DAYS_0001_TO_1970: i64 = 719_162;
/// Days between `1900-01-01` and Unix epoch `1970-01-01`.
pub const DAYS_1900_TO_1970: i64 = 25_567;
/// 100 ns ticks in one 24-hour day (the unit of `SqlValue::Time`/`DateTime`/`DateTimeOffset`).
pub const TICKS_PER_DAY: i64 = cassql_types::datetime::TICKS_PER_DAY;

/// Column metadata specification for typed TDS result sets.
#[derive(Debug, Clone, PartialEq)]
pub struct ColumnSpec {
    pub name: String,
    pub sql_type: SqlType,
    pub nullable: bool,
}

impl ColumnSpec {
    pub fn new(name: impl Into<String>, sql_type: SqlType, nullable: bool) -> Self {
        Self {
            name: name.into(),
            sql_type,
            nullable,
        }
    }
}

/// Byte length of the time component for `TIME(scale)`, `DATETIME2(scale)`, `DATETIMEOFFSET(scale)`.
pub(crate) fn tds_time_byte_len(scale: u8) -> usize {
    match scale {
        0..=2 => 3,
        3..=4 => 4,
        _ => 5,
    }
}

/// Wire byte length (including 1 sign byte) for `DECIMALN`/`NUMERICN` by precision.
pub(crate) fn tds_decimal_byte_len(precision: u8) -> u8 {
    match precision {
        0..=9 => 5,
        10..=19 => 9,
        20..=28 => 13,
        _ => 17,
    }
}

const CP1252_HIGH: [char; 32] = [
    '\u{20AC}', '\u{81}', '\u{201A}', '\u{0192}', '\u{201E}', '\u{2026}', '\u{2020}', '\u{2021}',
    '\u{02C6}', '\u{2030}', '\u{0160}', '\u{2039}', '\u{0152}', '\u{8D}', '\u{017D}', '\u{8F}',
    '\u{90}', '\u{2018}', '\u{2019}', '\u{201C}', '\u{201D}', '\u{2022}', '\u{2013}', '\u{2014}',
    '\u{02DC}', '\u{2122}', '\u{0161}', '\u{203A}', '\u{0153}', '\u{9D}', '\u{017E}', '\u{0178}',
];

/// Encodes text as Windows-1252 (the wire charset of the default collation); unmappable chars become `?`.
pub fn encode_cp1252(s: &str) -> Vec<u8> {
    s.chars()
        .map(|c| match c as u32 {
            0..=0x7F | 0xA0..=0xFF => c as u32 as u8,
            _ => CP1252_HIGH
                .iter()
                .position(|&h| h == c)
                .map(|i| 0x80 + i as u8)
                .unwrap_or(b'?'),
        })
        .collect()
}

/// Decodes Windows-1252 bytes into a `String`.
pub fn decode_cp1252(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|&b| match b {
            0x80..=0x9F => CP1252_HIGH[(b - 0x80) as usize],
            _ => b as char,
        })
        .collect()
}

pub(crate) fn push_b_varchar(buf: &mut Vec<u8>, s: &str) {
    let chars: Vec<u16> = s.encode_utf16().take(255).collect();
    buf.push(chars.len() as u8);
    for ch in chars {
        buf.extend_from_slice(&ch.to_le_bytes());
    }
}

fn push_us_varchar(buf: &mut Vec<u8>, s: &str) {
    let chars: Vec<u16> = s.encode_utf16().take(u16::MAX as usize).collect();
    buf.extend_from_slice(&(chars.len() as u16).to_le_bytes());
    for ch in chars {
        buf.extend_from_slice(&ch.to_le_bytes());
    }
}

/// Encode a `DONE` (`0xFD`) token with an 8-byte `u64 LE` rowcount (TDS 7.2/7.4/8.0).
pub fn encode_done_with_status(status: u16, cur_cmd: u16, rowcount: u64) -> Vec<u8> {
    encode_done_token(TOKEN_DONE, status, cur_cmd, rowcount)
}

/// Encode a `DONEPROC` (`0xFE`) token with an 8-byte `u64 LE` rowcount (TDS 7.2/7.4/8.0).
pub fn encode_doneproc(status: u16, cur_cmd: u16, rowcount: u64) -> Vec<u8> {
    encode_done_token(TOKEN_DONEPROC, status, cur_cmd, rowcount)
}

/// Encode a `DONEINPROC` (`0xFF`) token with an 8-byte `u64 LE` rowcount (TDS 7.2/7.4/8.0).
pub fn encode_doneinproc(status: u16, cur_cmd: u16, rowcount: u64) -> Vec<u8> {
    encode_done_token(TOKEN_DONEINPROC, status, cur_cmd, rowcount)
}

fn encode_done_token(token: u8, status: u16, cur_cmd: u16, rowcount: u64) -> Vec<u8> {
    let mut buf = Vec::with_capacity(13);
    buf.push(token);
    buf.extend_from_slice(&status.to_le_bytes());
    buf.extend_from_slice(&cur_cmd.to_le_bytes());
    buf.extend_from_slice(&rowcount.to_le_bytes());
    buf
}

/// Backward-compatible `DONE` token with `DONE_COUNT` status and 8-byte `u64 LE` rowcount.
pub fn encode_done(rowcount: usize) -> Vec<u8> {
    encode_done_with_status(DONE_COUNT, 0, rowcount as u64)
}

#[allow(clippy::too_many_arguments)]
fn encode_error_or_info(
    token: u8,
    number: i32,
    state: u8,
    severity: u8,
    message: &str,
    server: &str,
    proc_name: &str,
    line: i32,
) -> Vec<u8> {
    let mut buf = Vec::new();
    buf.push(token);
    let start = buf.len();
    buf.extend_from_slice(&0u16.to_le_bytes()); // length placeholder
    buf.extend_from_slice(&number.to_le_bytes());
    buf.push(state);
    buf.push(severity);
    // O comprimento do token é `u16` em BYTES: uma mensagem que cita um valor enorme (245 com um texto de 40 mil caracteres)
    // dava a volta no campo e o fluxo TDS saía malformado (o cliente perdia o lote seguinte). Teto em caracteres: ERROR 2047
    // (o máximo de mensagem do RAISERROR), INFO 8000 (o do PRINT); os dois cabem com folga no `u16`.
    // O teto conta unidades UTF-16 (o que vai no fio), sem partir um par substituto ao meio. ERROR acima de 2047 sai com as
    // primeiras 2044 e reticências, como o RAISERROR do SQL Server (Learn: RAISERROR, msg_str); PRINT é só cortado.
    let (teto, corte, fim) = if token == TOKEN_ERROR { (2047, 2044, "...") } else { (8000, 8000, "") };
    let message: String = if message.encode_utf16().count() <= teto {
        message.to_string()
    } else {
        let mut unidades = 0;
        let mut m: String = message.chars().take_while(|c| { unidades += c.len_utf16(); unidades <= corte }).collect();
        m.push_str(fim);
        m
    };
    push_us_varchar(&mut buf, &message);
    push_b_varchar(&mut buf, server);
    push_b_varchar(&mut buf, proc_name);
    buf.extend_from_slice(&line.to_le_bytes());
    // TDS token length = byte length AFTER the 2-byte length field itself.
    let payload_len = (buf.len() - start - 2) as u16;
    buf[start..start + 2].copy_from_slice(&payload_len.to_le_bytes());
    buf
}

/// Encode a rich `ERROR` (`0xAA`) token with exact MS-TDS 7.2+ wire layout.
pub fn encode_error_full(
    number: i32,
    state: u8,
    severity: u8,
    message: &str,
    server: &str,
    proc_name: &str,
    line: i32,
) -> Vec<u8> {
    encode_error_or_info(
        TOKEN_ERROR,
        number,
        state,
        severity,
        message,
        server,
        proc_name,
        line,
    )
}

/// Encode a rich `INFO` (`0xAB`) token with exact MS-TDS 7.2+ wire layout.
pub fn encode_info_full(
    number: i32,
    state: u8,
    severity: u8,
    message: &str,
    server: &str,
    proc_name: &str,
    line: i32,
) -> Vec<u8> {
    encode_error_or_info(
        TOKEN_INFO,
        number,
        state,
        severity,
        message,
        server,
        proc_name,
        line,
    )
}

/// Backward-compatible `ERROR` (`0xAA`) token.
pub fn encode_error(number: i32, message: &str) -> Vec<u8> {
    encode_error_full(number, 1, 16, message, "casSQL", "", 1)
}

/// Backward-compatible `INFO` (`0xAB`) token (severity 0).
pub fn encode_info(message: &str) -> Vec<u8> {
    encode_info_full(0, 1, 0, message, "casSQL", "", 1)
}

/// Encode a `RETURNSTATUS` (`0x79`) token (MS-TDS 2.2.7.18).
pub fn encode_returnstatus(status: i32) -> Vec<u8> {
    let mut buf = Vec::with_capacity(5);
    buf.push(TOKEN_RETURNSTATUS);
    buf.extend_from_slice(&status.to_le_bytes());
    buf
}

/// Infer a wire `SqlType` from a runtime `SqlValue`.
pub fn infer_sql_type(value: &SqlValue) -> SqlType {
    match value {
        SqlValue::Null => SqlType::NVarChar { max: Some(4000) },
        SqlValue::Bool(_) => SqlType::Bit,
        SqlValue::I8(_) => SqlType::TinyInt,
        SqlValue::I16(_) => SqlType::SmallInt,
        SqlValue::I32(_) => SqlType::Int,
        SqlValue::I64(_) => SqlType::BigInt,
        SqlValue::F32(_) => SqlType::Real,
        SqlValue::F64(_) => SqlType::Float { n: 53 },
        SqlValue::Decimal { scale, .. } => SqlType::Decimal {
            precision: 38,
            scale: *scale,
        },
        SqlValue::String(_) => SqlType::NVarChar { max: Some(4000) },
        SqlValue::Bytes(_) => SqlType::VarBinary { max: Some(8000) },
        SqlValue::Date(_) => SqlType::Date,
        SqlValue::Time(_) => SqlType::Time { scale: 7 },
        SqlValue::DateTime(_) => SqlType::DateTime2 { scale: 7 },
        SqlValue::DateTimeOffset(_, _) => SqlType::DateTimeOffset { scale: 7 },
        SqlValue::Guid(_) => SqlType::UniqueIdentifier,
        SqlValue::Vector(v) => SqlType::Vector { dims: v.len() as u16 },
    }
}

/// Encode a `RETURNVALUE` (`0xAC`) token with explicit ordinal, status, and SQL type.
/// `status`: `0x01` = OUTPUT parameter, `0x02` = UDF return value.
pub fn encode_returnvalue_typed(
    ordinal: u16,
    param_name: &str,
    status: u8,
    sql_type: &SqlType,
    value: &SqlValue,
) -> Vec<u8> {
    let mut buf = Vec::new();
    buf.push(TOKEN_RETURNVALUE);
    buf.extend_from_slice(&ordinal.to_le_bytes());
    push_b_varchar(&mut buf, param_name);
    buf.push(status);
    let user_type: u32 = if matches!(sql_type, SqlType::Vector { .. }) { 255 } else { 0 };
    buf.extend_from_slice(&user_type.to_le_bytes()); // UserType
    buf.extend_from_slice(&0x0001u16.to_le_bytes()); // Flags: nullable
    encode_type_info(&mut buf, sql_type);
    encode_typed_value(&mut buf, sql_type, value);
    buf
}

/// Encode a `RETURNVALUE` (`0xAC`) token for an OUTPUT parameter, inferring `SqlType` from `value`.
pub fn encode_returnvalue(param_name: &str, value: &SqlValue) -> Vec<u8> {
    let sql_type = infer_sql_type(value);
    encode_returnvalue_typed(0, param_name, 0x01, &sql_type, value)
}

/// Returns whether a variable-length string/binary `SqlType` uses PLP (`max_len == 0xFFFF`).
fn is_plp_type(sql_type: &SqlType) -> bool {
    match sql_type {
        SqlType::VarChar { max } => match max {
            Some(n) => *n > 8000,
            None => true,
        },
        SqlType::NVarChar { max } => match max {
            Some(n) => *n > 4000,
            None => true,
        },
        SqlType::VarBinary { max } => match max {
            Some(n) => *n > 8000,
            None => true,
        },
        _ => false,
    }
}

/// Encode MS-TDS `TYPE_INFO` bytes for a given `SqlType`.
pub fn encode_type_info(buf: &mut Vec<u8>, sql_type: &SqlType) {
    match sql_type {
        SqlType::ClrUdt(ty) => {
            buf.push(TYPE_UDT);
            buf.extend_from_slice(&u16::try_from(ty.maximum).unwrap_or(u16::MAX).to_le_bytes());
            push_b_varchar(buf, &ty.database);
            push_b_varchar(buf, &ty.schema);
            push_b_varchar(buf, &ty.name);
            push_us_varchar(buf, &ty.assembly_qualified_name);
        }
        SqlType::Bit => {
            buf.push(TYPE_BITN);
            buf.push(1);
        }
        SqlType::TinyInt => {
            buf.push(TYPE_INTN);
            buf.push(1);
        }
        SqlType::SmallInt => {
            buf.push(TYPE_INTN);
            buf.push(2);
        }
        SqlType::Int => {
            buf.push(TYPE_INTN);
            buf.push(4);
        }
        SqlType::BigInt => {
            buf.push(TYPE_INTN);
            buf.push(8);
        }
        SqlType::Real => {
            buf.push(TYPE_FLTN);
            buf.push(4);
        }
        SqlType::Float { n } => {
            buf.push(TYPE_FLTN);
            buf.push(if *n <= 24 { 4 } else { 8 });
        }
        SqlType::Decimal { precision, scale } | SqlType::Numeric { precision, scale } => {
            let p = (*precision).clamp(1, 38);
            let s = (*scale).min(p);
            buf.push(if matches!(sql_type, SqlType::Numeric { .. }) { TYPE_NUMERICN } else { TYPE_DECIMALN });
            buf.push(tds_decimal_byte_len(p));
            buf.push(p);
            buf.push(s);
        }
        SqlType::Money => {
            buf.push(TYPE_MONEYN);
            buf.push(8);
        }
        SqlType::SmallMoney => {
            buf.push(TYPE_MONEYN);
            buf.push(4);
        }
        SqlType::Char { len } => {
            let max_bytes = (*len).clamp(1, 8000) as u16;
            // TYP: char(n) e BIGCHAR (0xAF) no SQL Server, nao BIGVARCHAR.
            buf.push(TYPE_BIGCHAR);
            buf.extend_from_slice(&max_bytes.to_le_bytes());
            buf.extend_from_slice(&DEFAULT_COLLATION);
        }
        SqlType::VarChar { max } => {
            let max_bytes = match max {
                Some(n) if *n <= 8000 => (*n).max(1) as u16,
                _ => 0xFFFF,
            };
            buf.push(TYPE_BIGVARCHAR);
            buf.extend_from_slice(&max_bytes.to_le_bytes());
            buf.extend_from_slice(&DEFAULT_COLLATION);
        }
        SqlType::NChar { len } => {
            let max_bytes = ((*len).clamp(1, 4000) * 2) as u16;
            buf.push(TYPE_NCHAR);
            buf.extend_from_slice(&max_bytes.to_le_bytes());
            buf.extend_from_slice(&DEFAULT_COLLATION);
        }
        SqlType::NVarChar { max } => {
            let max_bytes = match max {
                Some(n) if *n <= 4000 => ((*n).max(1) * 2) as u16,
                _ => 0xFFFF,
            };
            buf.push(TYPE_NVARCHAR);
            buf.extend_from_slice(&max_bytes.to_le_bytes());
            buf.extend_from_slice(&DEFAULT_COLLATION);
        }
        SqlType::Binary { len } => {
            let max_bytes = (*len).clamp(1, 8000) as u16;
            buf.push(TYPE_BIGBINARY);
            buf.extend_from_slice(&max_bytes.to_le_bytes());
        }
        SqlType::RowVersion => {
            // TYP: timestamp/rowversion = BIGBINARY(8) com UserType 80 (colmetadata).
            buf.push(TYPE_BIGBINARY);
            buf.extend_from_slice(&8u16.to_le_bytes());
        }
        SqlType::VarBinary { max } => {
            let max_bytes = match max {
                Some(n) if *n <= 8000 => (*n).max(1) as u16,
                _ => 0xFFFF,
            };
            buf.push(TYPE_BIGVARBIN);
            buf.extend_from_slice(&max_bytes.to_le_bytes());
        }
        SqlType::Date => {
            buf.push(TYPE_DATE);
        }
        SqlType::Time { scale } => {
            buf.push(TYPE_TIME);
            buf.push((*scale).min(7));
        }
        SqlType::DateTime => {
            buf.push(TYPE_DATETIMN);
            buf.push(8);
        }
        SqlType::SmallDateTime => {
            buf.push(TYPE_DATETIMN);
            buf.push(4);
        }
        SqlType::DateTime2 { scale } => {
            buf.push(TYPE_DATETIME2);
            buf.push((*scale).min(7));
        }
        SqlType::DateTimeOffset { scale } => {
            buf.push(TYPE_DATETIMEOFFSET);
            buf.push((*scale).min(7));
        }
        SqlType::UniqueIdentifier => {
            buf.push(TYPE_GUID);
            buf.push(16);
        }
        SqlType::Xml => {
            // TYP: XMLTYPE (0xF1) sem schema collection; valor em PLP UTF-16LE.
            buf.push(TYPE_XML);
            buf.push(0);
        }
        SqlType::SqlVariant => {
            buf.push(TYPE_SSVARIANT);
            buf.extend_from_slice(&8009u32.to_le_bytes());
        }
        // JSONTYPE: o byte do tipo e mais nada (MS-TDS 2.2.5.6).
        SqlType::Json => buf.push(TYPE_JSON),
        // VECTORTYPE: tamanho maximo (8 de cabecalho + 4 por float32) e o tipo do elemento (0 = float32).
        SqlType::Vector { dims } => {
            buf.push(TYPE_VECTOR);
            buf.extend_from_slice(&((cassql_types::vector::HEADER_LEN + 4 * *dims as usize) as u16).to_le_bytes());
            buf.push(0);
        }
    }
}

fn variant_nvarchar(s: &str) -> (u8, Vec<u8>, Vec<u8>) {
    let utf16: Vec<u8> = s.encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
    let mut p = DEFAULT_COLLATION.to_vec();
    p.extend_from_slice(&(utf16.len().clamp(2, 8000) as u16).to_le_bytes());
    (TYPE_NVARCHAR, p, utf16[..utf16.len().min(8000)].to_vec())
}

/// Encodes a `sql_variant` value body: `[u32 total][base type][prop len][props][data]` (0 total = NULL).
fn encode_variant_value(buf: &mut Vec<u8>, value: &SqlValue) {
    let (base, props, data): (u8, Vec<u8>, Vec<u8>) = match value {
        SqlValue::Null => {
            buf.extend_from_slice(&0u32.to_le_bytes());
            return;
        }
        SqlValue::Bool(b) => (TYPE_BIT, vec![], vec![*b as u8]),
        SqlValue::I8(v) => (TYPE_INT1, vec![], vec![*v as u8]),
        SqlValue::I16(v) => (TYPE_INT2, vec![], v.to_le_bytes().to_vec()),
        SqlValue::I32(v) => (TYPE_INT4, vec![], v.to_le_bytes().to_vec()),
        SqlValue::I64(v) => (TYPE_INT8, vec![], v.to_le_bytes().to_vec()),
        SqlValue::F32(v) => (TYPE_FLT4, vec![], v.to_le_bytes().to_vec()),
        SqlValue::F64(v) => (TYPE_FLT8, vec![], v.to_le_bytes().to_vec()),
        SqlValue::Decimal { value: v, scale } => {
            let digits = v.unsigned_abs().to_string().len() as u8;
            let p = digits.max(*scale).clamp(1, 38);
            // sql_variant numeric always carries sign + 16 magnitude bytes (SqlClient reads a fixed 17).
            let mut d = vec![if *v < 0 { 0 } else { 1 }];
            d.extend_from_slice(&v.unsigned_abs().to_le_bytes());
            (TYPE_NUMERICN, vec![p, *scale], d)
        }
        SqlValue::String(s) => variant_nvarchar(s),
        // sql_variant nao guarda vector: vai o texto.
        SqlValue::Vector(v) => variant_nvarchar(&cassql_types::vector::format_text(v)),
        SqlValue::Bytes(b) => {
            let b = &b[..b.len().min(8000)];
            (TYPE_BIGVARBIN, (b.len().max(1) as u16).to_le_bytes().to_vec(), b.to_vec())
        }
        SqlValue::Date(_) => {
            let mut d = Vec::new();
            if let SqlValue::Date(days) = value {
                encode_date_days_u24(*days as i64, &mut d);
            }
            (TYPE_DATE, vec![], d)
        }
        SqlValue::Time(us) => {
            let mut d = Vec::new();
            encode_time_units(*us, 7, &mut d);
            (TYPE_TIME, vec![7], d)
        }
        SqlValue::DateTime(us) => {
            let mut d = Vec::new();
            encode_time_units(us.rem_euclid(TICKS_PER_DAY), 7, &mut d);
            encode_date_days_u24(us.div_euclid(TICKS_PER_DAY), &mut d);
            (TYPE_DATETIME2, vec![7], d)
        }
        SqlValue::DateTimeOffset(us, tz) => {
            let mut d = Vec::new();
            encode_time_units(us.rem_euclid(TICKS_PER_DAY), 7, &mut d);
            encode_date_days_u24(us.div_euclid(TICKS_PER_DAY), &mut d);
            d.extend_from_slice(&((tz / 60) as i16).to_le_bytes());
            (TYPE_DATETIMEOFFSET, vec![7], d)
        }
        SqlValue::Guid(g) => (TYPE_GUID, vec![], cassql_types::guid_swap(*g).to_vec()),
    };
    buf.extend_from_slice(&((2 + props.len() + data.len()) as u32).to_le_bytes());
    buf.push(base);
    buf.push(props.len() as u8);
    buf.extend_from_slice(&props);
    buf.extend_from_slice(&data);
}

fn encode_plp_null(buf: &mut Vec<u8>) {
    buf.extend_from_slice(&0xFFFF_FFFF_FFFF_FFFFu64.to_le_bytes());
}

/// PLP com tamanho total desconhecido (`UNKNOWN_PLP_LEN`), a forma que o SQL Server usa para `json`.
fn encode_plp_unknown_len(buf: &mut Vec<u8>, bytes: &[u8]) {
    buf.extend_from_slice(&0xFFFF_FFFF_FFFF_FFFEu64.to_le_bytes());
    if !bytes.is_empty() {
        buf.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
        buf.extend_from_slice(bytes);
    }
    buf.extend_from_slice(&0u32.to_le_bytes());
}

fn encode_plp_bytes(buf: &mut Vec<u8>, bytes: &[u8]) {
    buf.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
    if !bytes.is_empty() {
        buf.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
        buf.extend_from_slice(bytes);
    }
    buf.extend_from_slice(&0u32.to_le_bytes()); // PLP terminator chunk
}

fn encode_time_units(ticks_since_midnight: i64, scale: u8, buf: &mut Vec<u8>) {
    let s = scale.min(7);
    let units = ticks_since_midnight.max(0) as u64 / 10u64.pow((7 - s) as u32);
    let len = tds_time_byte_len(s);
    let le = units.to_le_bytes();
    buf.extend_from_slice(&le[..len]);
}

fn encode_date_days_u24(days_since_epoch: i64, buf: &mut Vec<u8>) {
    let days = (days_since_epoch + DAYS_0001_TO_1970).clamp(0, 0x00FF_FFFF) as u32;
    let le = days.to_le_bytes();
    buf.extend_from_slice(&le[..3]);
}

fn rescale_decimal(value: i128, from_scale: u8, to_scale: u8) -> i128 {
    if from_scale == to_scale {
        value
    } else if to_scale > from_scale {
        let diff = (to_scale - from_scale) as u32;
        value.saturating_mul(10i128.saturating_pow(diff))
    } else {
        let diff = (from_scale - to_scale) as u32;
        let div = 10i128.saturating_pow(diff);
        if div == 0 {
            0
        } else {
            value / div
        }
    }
}

fn value_to_i128_scaled(val: &SqlValue, target_scale: u8) -> i128 {
    match val {
        SqlValue::Decimal { value, scale } => rescale_decimal(*value, *scale, target_scale),
        SqlValue::I8(v) => rescale_decimal(*v as u8 as i128, 0, target_scale),
        SqlValue::I16(v) => rescale_decimal(*v as i128, 0, target_scale),
        SqlValue::I32(v) => rescale_decimal(*v as i128, 0, target_scale),
        SqlValue::I64(v) => rescale_decimal(*v as i128, 0, target_scale),
        SqlValue::Bool(b) => rescale_decimal(if *b { 1 } else { 0 }, 0, target_scale),
        SqlValue::F32(f) => (*f as f64 * 10f64.powi(target_scale as i32)).round() as i128,
        SqlValue::F64(f) => (*f * 10f64.powi(target_scale as i32)).round() as i128,
        _ => 0,
    }
}

fn value_to_i64(val: &SqlValue) -> i64 {
    match val {
        SqlValue::Bool(b) => if *b { 1 } else { 0 },
        SqlValue::I8(v) => *v as u8 as i64,
        SqlValue::I16(v) => *v as i64,
        SqlValue::I32(v) => *v as i64,
        SqlValue::I64(v) => *v,
        SqlValue::F32(f) => *f as i64,
        SqlValue::F64(f) => *f as i64,
        SqlValue::Decimal { value, scale } => rescale_decimal(*value, *scale, 0) as i64,
        SqlValue::String(s) => s.trim().parse::<i64>().unwrap_or(0),
        _ => 0,
    }
}

fn value_to_f64(val: &SqlValue) -> f64 {
    match val {
        SqlValue::F32(f) => *f as f64,
        SqlValue::F64(f) => *f,
        SqlValue::I8(v) => *v as u8 as f64,
        SqlValue::I16(v) => *v as f64,
        SqlValue::I32(v) => *v as f64,
        SqlValue::I64(v) => *v as f64,
        SqlValue::Bool(b) => if *b { 1.0 } else { 0.0 },
        SqlValue::Decimal { value, scale } => (*value as f64) / 10f64.powi(*scale as i32),
        SqlValue::String(s) => s.trim().parse::<f64>().unwrap_or(0.0),
        _ => 0.0,
    }
}

/// Encode a single typed `SqlValue` matching the wire format emitted by `encode_type_info(sql_type)`.
pub fn encode_typed_value(buf: &mut Vec<u8>, sql_type: &SqlType, value: &SqlValue) {
    if matches!(value, SqlValue::Null) {
        match sql_type {
            SqlType::Char { .. }
            | SqlType::NChar { .. }
            | SqlType::Binary { .. }
            | SqlType::RowVersion => {
                buf.extend_from_slice(&0xFFFFu16.to_le_bytes());
            }
            SqlType::Xml | SqlType::Json | SqlType::ClrUdt(_) => encode_plp_null(buf),
            SqlType::Vector { .. } => buf.extend_from_slice(&0xFFFFu16.to_le_bytes()),
            SqlType::SqlVariant => buf.extend_from_slice(&0u32.to_le_bytes()),
            SqlType::VarChar { .. } | SqlType::NVarChar { .. } | SqlType::VarBinary { .. } => {
                if is_plp_type(sql_type) {
                    encode_plp_null(buf);
                } else {
                    buf.extend_from_slice(&0xFFFFu16.to_le_bytes());
                }
            }
            // All byte-length-prefixed nullable types use length 0 for NULL.
            _ => {
                buf.push(0);
            }
        }
        return;
    }

    match sql_type {
        SqlType::ClrUdt(_) => {
            if let SqlValue::Bytes(bytes) = value { encode_plp_bytes(buf, bytes); }
            else { encode_plp_null(buf); }
        }
        SqlType::Bit => {
            let b = match value {
                SqlValue::Bool(v) => *v,
                other => value_to_i64(other) != 0,
            };
            buf.push(1);
            buf.push(if b { 1 } else { 0 });
        }
        SqlType::TinyInt => {
            buf.push(1);
            buf.push(value_to_i64(value) as u8);
        }
        SqlType::SmallInt => {
            buf.push(2);
            buf.extend_from_slice(&(value_to_i64(value) as i16).to_le_bytes());
        }
        SqlType::Int => {
            buf.push(4);
            buf.extend_from_slice(&(value_to_i64(value) as i32).to_le_bytes());
        }
        SqlType::BigInt => {
            buf.push(8);
            buf.extend_from_slice(&value_to_i64(value).to_le_bytes());
        }
        SqlType::Real => {
            let f = match value {
                SqlValue::F32(v) => *v,
                other => value_to_f64(other) as f32,
            };
            buf.push(4);
            buf.extend_from_slice(&f.to_le_bytes());
        }
        SqlType::Float { n } => {
            if *n <= 24 {
                let f = match value {
                    SqlValue::F32(v) => *v,
                    other => value_to_f64(other) as f32,
                };
                buf.push(4);
                buf.extend_from_slice(&f.to_le_bytes());
            } else {
                let f = value_to_f64(value);
                buf.push(8);
                buf.extend_from_slice(&f.to_le_bytes());
            }
        }
        SqlType::Decimal { precision, scale } | SqlType::Numeric { precision, scale } => {
            let p = (*precision).clamp(1, 38);
            let s = (*scale).min(p);
            let max_len = tds_decimal_byte_len(p) as usize;
            let scaled = value_to_i128_scaled(value, s);
            // MS-TDS sign byte: 0 = negative, 1 = positive/zero.
            let sign: u8 = if scaled < 0 { 0 } else { 1 };
            let mag: u128 = scaled.unsigned_abs();
            let mag_le = mag.to_le_bytes();
            buf.push(max_len as u8);
            buf.push(sign);
            buf.extend_from_slice(&mag_le[..max_len - 1]);
        }
        SqlType::Money => {
            let scaled = value_to_i128_scaled(value, 4) as i64;
            // MS-TDS 8-byte MONEY: high i32 LE first, then low u32 LE.
            let hi = (scaled >> 32) as i32;
            let lo = (scaled & 0xFFFF_FFFF) as u32;
            buf.push(8);
            buf.extend_from_slice(&hi.to_le_bytes());
            buf.extend_from_slice(&lo.to_le_bytes());
        }
        SqlType::SmallMoney => {
            let scaled = value_to_i128_scaled(value, 4) as i32;
            buf.push(4);
            buf.extend_from_slice(&scaled.to_le_bytes());
        }
        SqlType::Char { .. } | SqlType::VarChar { .. } => {
            let s = match value {
                SqlValue::String(st) => st.clone(),
                other => other.to_string_repr(),
            };
            let cp = encode_cp1252(&s);
            let bytes = cp.as_slice();
            if is_plp_type(sql_type) {
                encode_plp_bytes(buf, bytes);
            } else {
                let len = bytes.len().min(8000);
                buf.extend_from_slice(&(len as u16).to_le_bytes());
                buf.extend_from_slice(&bytes[..len]);
            }
        }
        SqlType::SqlVariant => encode_variant_value(buf, value),
        // json: PLP em UTF-8, sem BOM (MS-TDS 2.2.5.5.6).
        SqlType::Json => {
            let owned;
            let s: &str = match value {
                SqlValue::String(st) => st,
                other => {
                    owned = other.to_string_repr();
                    &owned
                }
            };
            encode_plp_unknown_len(buf, s.as_bytes());
        }
        // vector: tamanho (u16) + cabecalho de 8 bytes + float32 LE. Linhas antigas guardam o texto `[..]`.
        SqlType::Vector { .. } => match cassql_types::convert::convert_to_vector(value, None) {
            Ok(SqlValue::Vector(v)) => {
                let wire = cassql_types::vector::to_wire(&v);
                buf.extend_from_slice(&(wire.len() as u16).to_le_bytes());
                buf.extend_from_slice(&wire);
            }
            _ => buf.extend_from_slice(&0xFFFFu16.to_le_bytes()),
        },
        SqlType::Xml => {
            let s = match value {
                SqlValue::String(st) => st.clone(),
                other => other.to_string_repr(),
            };
            let utf16: Vec<u8> = s.encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
            encode_plp_bytes(buf, &utf16);
        }
        SqlType::NChar { .. } | SqlType::NVarChar { .. } => {
            let s = match value {
                SqlValue::String(st) => st.clone(),
                other => other.to_string_repr(),
            };
            let mut utf16 = Vec::with_capacity(s.len() * 2);
            for ch in s.encode_utf16() {
                utf16.extend_from_slice(&ch.to_le_bytes());
            }
            if is_plp_type(sql_type) {
                encode_plp_bytes(buf, &utf16);
            } else {
                let len = utf16.len().min(8000);
                buf.extend_from_slice(&(len as u16).to_le_bytes());
                buf.extend_from_slice(&utf16[..len]);
            }
        }
        SqlType::Binary { .. } | SqlType::VarBinary { .. } | SqlType::RowVersion => {
            let owned;
            let bytes: &[u8] = match value {
                SqlValue::Bytes(b) => b.as_slice(),
                SqlValue::String(s) => s.as_bytes(),
                other => {
                    owned = other.to_string_repr().into_bytes();
                    &owned
                }
            };
            if is_plp_type(sql_type) {
                encode_plp_bytes(buf, bytes);
            } else {
                let len = bytes.len().min(8000);
                buf.extend_from_slice(&(len as u16).to_le_bytes());
                buf.extend_from_slice(&bytes[..len]);
            }
        }
        SqlType::Date => {
            let days_epoch = match value {
                SqlValue::Date(d) => *d as i64,
                SqlValue::DateTime(us) => us.div_euclid(TICKS_PER_DAY),
                SqlValue::DateTimeOffset(us, _) => us.div_euclid(TICKS_PER_DAY),
                _ => 0,
            };
            buf.push(3);
            encode_date_days_u24(days_epoch, buf);
        }
        SqlType::Time { scale } => {
            let s = (*scale).min(7);
            let ticks = match value {
                SqlValue::Time(us) => *us,
                SqlValue::DateTime(us) => us.rem_euclid(TICKS_PER_DAY),
                SqlValue::DateTimeOffset(us, _) => us.rem_euclid(TICKS_PER_DAY),
                _ => 0,
            };
            let len = tds_time_byte_len(s) as u8;
            buf.push(len);
            encode_time_units(ticks, s, buf);
        }
        SqlType::DateTime2 { scale } => {
            let s = (*scale).min(7);
            let ticks = match value {
                SqlValue::DateTime(us) => *us,
                SqlValue::DateTimeOffset(us, _) => *us,
                SqlValue::Date(d) => (*d as i64) * TICKS_PER_DAY,
                _ => 0,
            };
            let days_epoch = ticks.div_euclid(TICKS_PER_DAY);
            let time_ticks = ticks.rem_euclid(TICKS_PER_DAY);
            let time_len = tds_time_byte_len(s);
            buf.push((time_len + 3) as u8);
            encode_time_units(time_ticks, s, buf);
            encode_date_days_u24(days_epoch, buf);
        }
        SqlType::DateTimeOffset { scale } => {
            let s = (*scale).min(7);
            let (ticks, tz_secs) = match value {
                SqlValue::DateTimeOffset(us, tz) => (*us, *tz),
                SqlValue::DateTime(us) => (*us, 0),
                SqlValue::Date(d) => ((*d as i64) * TICKS_PER_DAY, 0),
                _ => (0, 0),
            };
            let days_epoch = ticks.div_euclid(TICKS_PER_DAY);
            let time_ticks = ticks.rem_euclid(TICKS_PER_DAY);
            let tz_minutes = (tz_secs / 60) as i16;
            let time_len = tds_time_byte_len(s);
            buf.push((time_len + 5) as u8);
            encode_time_units(time_ticks, s, buf);
            encode_date_days_u24(days_epoch, buf);
            buf.extend_from_slice(&tz_minutes.to_le_bytes());
        }
        SqlType::DateTime => {
            let ticks = match value {
                SqlValue::DateTime(us) => *us,
                SqlValue::DateTimeOffset(us, _) => *us,
                SqlValue::Date(d) => (*d as i64) * TICKS_PER_DAY,
                _ => 0,
            };
            let mut days_epoch = ticks.div_euclid(TICKS_PER_DAY);
            let time_ticks = ticks.rem_euclid(TICKS_PER_DAY);
            // datetime tem resolucao de 1/300 s: arredonda (nao trunca) e propaga o dia ao fim de 24h.
            let mut ticks_300hz = ((time_ticks * 3 + 50_000) / 100_000) as u32;
            if ticks_300hz >= 25_920_000 {
                ticks_300hz = 0;
                days_epoch += 1;
            }
            let days_1900 = (days_epoch + DAYS_1900_TO_1970) as i32;
            buf.push(8);
            buf.extend_from_slice(&days_1900.to_le_bytes());
            buf.extend_from_slice(&ticks_300hz.to_le_bytes());
        }
        SqlType::SmallDateTime => {
            let ticks = match value {
                SqlValue::DateTime(us) => *us,
                SqlValue::DateTimeOffset(us, _) => *us,
                SqlValue::Date(d) => (*d as i64) * TICKS_PER_DAY,
                _ => 0,
            };
            let days_epoch = ticks.div_euclid(TICKS_PER_DAY);
            let time_ticks = ticks.rem_euclid(TICKS_PER_DAY);
            let days_1900 = (days_epoch + DAYS_1900_TO_1970).clamp(0, u16::MAX as i64) as u16;
            let minutes = (time_ticks / 600_000_000) as u16;
            buf.push(4);
            buf.extend_from_slice(&days_1900.to_le_bytes());
            buf.extend_from_slice(&minutes.to_le_bytes());
        }
        SqlType::UniqueIdentifier => {
            let guid = match value {
                SqlValue::Guid(g) => *g,
                SqlValue::Bytes(b) if b.len() >= 16 => {
                    let mut g = [0u8; 16];
                    g.copy_from_slice(&b[..16]);
                    g
                }
                _ => [0u8; 16],
            };
            buf.push(16);
            buf.extend_from_slice(&cassql_types::guid_swap(guid));
        }
    }
}

/// Encode a typed `COLMETADATA` (`0x81`) token for `ColumnSpec` definitions.
pub fn encode_typed_colmetadata(cols: &[ColumnSpec]) -> Vec<u8> {
    let mut buf = Vec::new();
    buf.push(TOKEN_COLMETADATA);
    if cols.is_empty() {
        buf.extend_from_slice(&0xFFFFu16.to_le_bytes()); // NoMetaData
        return buf;
    }
    buf.extend_from_slice(&(cols.len() as u16).to_le_bytes());
    for col in cols {
        // TYP: UserType 80 = timestamp/rowversion (SqlClient reporta "timestamp").
        // vector: UserType 255, como o SQL Server 2025 envia.
        let user_type: u32 = match col.sql_type {
            SqlType::RowVersion => 80,
            SqlType::Vector { .. } => 255,
            _ => 0,
        };
        buf.extend_from_slice(&user_type.to_le_bytes()); // UserType
        // ponytail: tipos *N (INTN/BITN/FLTN/MONEYN/DATETIMN/GUID) exigem flag nullable; sem ele o SqlClient lê como tipo fixo sem o byte de tamanho (SELECT * corrompido).
        let nullable_wire = matches!(
            col.sql_type,
            SqlType::Bit
                | SqlType::TinyInt
                | SqlType::SmallInt
                | SqlType::Int
                | SqlType::BigInt
                | SqlType::Real
                | SqlType::Float { .. }
                | SqlType::Money
                | SqlType::SmallMoney
                | SqlType::DateTime
                | SqlType::SmallDateTime
                | SqlType::UniqueIdentifier
        );
        let flags: u16 = if col.nullable || nullable_wire { 0x0001 } else { 0x0000 };
        buf.extend_from_slice(&flags.to_le_bytes());
        encode_type_info(&mut buf, &col.sql_type);
        push_b_varchar(&mut buf, &col.name);
    }
    buf
}

/// Encode a typed `ROW` (`0xD1`) token whose column wire encodings match `cols`.
pub fn encode_typed_row(cols: &[ColumnSpec], values: &[SqlValue]) -> Vec<u8> {
    let mut buf = Vec::new();
    buf.push(TOKEN_ROW);
    for (i, col) in cols.iter().enumerate() {
        let val = values.get(i).unwrap_or(&SqlValue::Null);
        encode_typed_value(&mut buf, &col.sql_type, val);
    }
    buf
}

/// Backward-compatible string `COLMETADATA` (`0x81`) token encoding all columns as `NVARCHAR(4000)`.
pub fn encode_colmetadata(columns: &[String]) -> Vec<u8> {
    let specs: Vec<ColumnSpec> = columns
        .iter()
        .map(|name| ColumnSpec::new(name.clone(), SqlType::NVarChar { max: Some(4000) }, true))
        .collect();
    encode_typed_colmetadata(&specs)
}

/// Backward-compatible string `ROW` (`0xD1`) token (`"NULL"` encodes as `0xFFFF`).
pub fn encode_row(values: &[String]) -> Vec<u8> {
    let mut buf = Vec::new();
    buf.push(TOKEN_ROW);
    for v in values {
        if v == "NULL" {
            buf.extend_from_slice(&0xFFFFu16.to_le_bytes());
        } else {
            let chars: Vec<u16> = v.encode_utf16().collect();
            let byte_len = (chars.len() * 2) as u16;
            buf.extend_from_slice(&byte_len.to_le_bytes());
            for ch in chars {
                buf.extend_from_slice(&ch.to_le_bytes());
            }
        }
    }
    buf
}
