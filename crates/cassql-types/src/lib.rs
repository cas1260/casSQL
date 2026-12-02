pub mod collation;
pub mod convert;
pub mod datetime;
pub mod decimal;

use cassql_core::{CasError, CasResult};
use serde::{Deserialize, Serialize};
use std::fmt;
use uuid::Uuid;

pub use collation::{sql_cmp, sql_eq, sql_ge, sql_gt, sql_le, sql_lt, sql_ne, Collation, SqlBool};
pub use convert::{cast, convert, higher_precedence, parse, try_cast, try_convert, try_parse, type_precedence};
pub use datetime::DatePart;
pub use decimal::{divide_by_zero_error, format_decimal, overflow_error, SqlDecimal};

/// TYP: cancelamento cooperativo (TDS ATTENTION). O servidor marca o spid; WAITFOR e laços longos consultam.
pub mod cancel {
    use std::sync::Mutex;
    static PENDING: Mutex<Vec<u16>> = Mutex::new(Vec::new());
    pub fn request(spid: u16) {
        if let Ok(mut v) = PENDING.lock() {
            if !v.contains(&spid) {
                v.push(spid);
            }
        }
    }
    pub fn requested(spid: u16) -> bool {
        PENDING.lock().map(|v| v.contains(&spid)).unwrap_or(false)
    }
    pub fn clear(spid: u16) {
        if let Ok(mut v) = PENDING.lock() {
            v.retain(|s| *s != spid);
        }
    }
}

/// Converts between the canonical (big-endian text order) GUID bytes held in `SqlValue::Guid` and
/// the SQL Server binary / TDS layout (first three groups little-endian). The swap is its own inverse.
pub fn guid_swap(g: [u8; 16]) -> [u8; 16] {
    let mut o = g;
    o[0..4].copy_from_slice(&[g[3], g[2], g[1], g[0]]);
    o[4..6].copy_from_slice(&[g[5], g[4]]);
    o[6..8].copy_from_slice(&[g[7], g[6]]);
    o
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum SqlValue {
    Null,
    Bool(bool),
    I8(i8),
    I16(i16),
    I32(i32),
    I64(i64),
    F32(f32),
    F64(f64),
    Decimal { value: i128, scale: u8 },
    String(String),
    Bytes(Vec<u8>),
    Date(i32),                // days since 1970-01-01
    Time(i64),                // microseconds since midnight
    DateTime(i64),            // microseconds since 1970-01-01 00:00:00
    DateTimeOffset(i64, i32), // UTC micros since epoch, tz offset seconds
    Guid([u8; 16]),
}

impl SqlValue {
    pub fn is_null(&self) -> bool {
        matches!(self, SqlValue::Null)
    }

    /// Returns the runtime `SqlType` corresponding to this value.
    pub fn sql_type(&self) -> SqlType {
        match self {
            SqlValue::Null => SqlType::SqlVariant,
            SqlValue::Bool(_) => SqlType::Bit,
            SqlValue::I8(_) => SqlType::TinyInt,
            SqlValue::I16(_) => SqlType::SmallInt,
            SqlValue::I32(_) => SqlType::Int,
            SqlValue::I64(_) => SqlType::BigInt,
            SqlValue::F32(_) => SqlType::Real,
            SqlValue::F64(_) => SqlType::Float { n: 53 },
            SqlValue::Decimal { value, scale } => {
                let prec = SqlDecimal::from_value_scale(*value, *scale)
                    .map(|d| d.precision)
                    .unwrap_or(38);
                SqlType::Decimal {
                    precision: prec,
                    scale: *scale,
                }
            }
            SqlValue::String(s) => SqlType::NVarChar {
                max: Some(s.chars().count().max(1)),
            },
            SqlValue::Bytes(b) => SqlType::VarBinary {
                max: Some(b.len().max(1)),
            },
            SqlValue::Date(_) => SqlType::Date,
            SqlValue::Time(_) => SqlType::Time { scale: 6 },
            SqlValue::DateTime(_) => SqlType::DateTime2 { scale: 6 },
            SqlValue::DateTimeOffset(_, _) => SqlType::DateTimeOffset { scale: 6 },
            SqlValue::Guid(_) => SqlType::UniqueIdentifier,
        }
    }

    pub fn to_i64(&self) -> CasResult<i64> {
        match self {
            // NOTE: `I8` guarda o byte de um tinyint (0..=255); lido sempre como u8.
            SqlValue::I8(v) => Ok(*v as u8 as i64),
            SqlValue::I16(v) => Ok(*v as i64),
            SqlValue::I32(v) => Ok(*v as i64),
            SqlValue::I64(v) => Ok(*v),
            SqlValue::Bool(b) => Ok(if *b { 1 } else { 0 }),
            SqlValue::F32(v) => {
                if !v.is_finite() || *v < (i64::MIN as f32) || *v >= (i64::MAX as f32) {
                    return Err(overflow_error("bigint"));
                }
                Ok(*v as i64)
            }
            SqlValue::F64(v) => {
                if !v.is_finite() || *v < (i64::MIN as f64) || *v >= (i64::MAX as f64) {
                    return Err(overflow_error("bigint"));
                }
                Ok(*v as i64)
            }
            SqlValue::Decimal { value, scale } => {
                let dec = SqlDecimal::from_value_scale(*value, *scale)?;
                dec.to_i64_truncated()
            }
            SqlValue::String(s) => {
                let trimmed = s.trim();
                if trimmed.is_empty() {
                    return Ok(0);
                }
                if let Ok(v) = trimmed.parse::<i64>() {
                    return Ok(v);
                }
                // Try decimal string truncation if it contains '.'
                if let Ok(dec) = SqlDecimal::parse(trimmed) {
                    return dec.to_i64_truncated();
                }
                Err(CasError::Sql {
                    number: 245,
                    message: format!(
                        "Conversion failed when converting the varchar value '{}' to data type int.",
                        s
                    ),
                })
            }
            SqlValue::Bytes(b) => {
                if b.is_empty() {
                    return Ok(0);
                }
                if b.len() > 8 {
                    return Err(overflow_error("bigint"));
                }
                let mut acc: u64 = 0;
                for &byte in b {
                    acc = (acc << 8) | (byte as u64);
                }
                Ok(acc as i64)
            }
            other => Err(CasError::Sql {
                number: 529,
                message: format!(
                    "Explicit conversion from data type {} to int is not allowed.",
                    match other {
                        SqlValue::Date(_) => "date",
                        SqlValue::Time(_) => "time",
                        SqlValue::DateTime(_) => "datetime2",
                        SqlValue::DateTimeOffset(_, _) => "datetimeoffset",
                        SqlValue::Guid(_) => "uniqueidentifier",
                        _ => "sql_variant",
                    }
                ),
            }),
        }
    }

    pub fn to_f64(&self) -> CasResult<f64> {
        match self {
            SqlValue::Bool(b) => Ok(if *b { 1.0 } else { 0.0 }),
            SqlValue::I8(v) => Ok(*v as u8 as f64),
            SqlValue::I16(v) => Ok(*v as f64),
            SqlValue::I32(v) => Ok(*v as f64),
            SqlValue::I64(v) => Ok(*v as f64),
            SqlValue::F32(v) => Ok(*v as f64),
            SqlValue::F64(v) => Ok(*v),
            SqlValue::Decimal { value, scale } => {
                let dec = SqlDecimal::from_value_scale(*value, *scale)?;
                Ok(dec.to_f64())
            }
            SqlValue::String(s) => {
                let trimmed = s.trim();
                if trimmed.is_empty() {
                    return Ok(0.0);
                }
                trimmed.parse::<f64>().map_err(|_| CasError::Sql {
                    number: 8114,
                    message: format!("Error converting data type varchar to float: '{}'", s),
                })
            }
            // datetime -> float: days since 1900-01-01 (SQL Server)
            SqlValue::DateTime(us) => {
                Ok((*us as i128 + MICROS_1900_TO_1970 as i128) as f64 / 86_400_000_000.0)
            }
            SqlValue::Date(d) => Ok((*d as i64 + 25_567) as f64),
            _ => Err(CasError::Sql {
                number: 8114,
                message: "Cannot convert value to float".to_string(),
            }),
        }
    }

    pub fn to_bool(&self) -> CasResult<bool> {
        match self {
            SqlValue::Bool(b) => Ok(*b),
            SqlValue::I8(v) => Ok(*v != 0),
            SqlValue::I16(v) => Ok(*v != 0),
            SqlValue::I32(v) => Ok(*v != 0),
            SqlValue::I64(v) => Ok(*v != 0),
            SqlValue::F32(v) => Ok(*v != 0.0),
            SqlValue::F64(v) => Ok(*v != 0.0),
            SqlValue::Decimal { value, .. } => Ok(*value != 0),
            SqlValue::String(s) => match s.trim().to_ascii_lowercase().as_str() {
                "true" | "1" => Ok(true),
                "false" | "0" | "" => Ok(false),
                _ => {
                    if let Ok(n) = s.trim().parse::<i64>() {
                        Ok(n != 0)
                    } else {
                        Err(CasError::Sql {
                            number: 245,
                            message: format!(
                                "Conversion failed when converting varchar '{}' to bit.",
                                s
                            ),
                        })
                    }
                }
            },
            _ => Err(CasError::Sql {
                number: 245,
                message: "Cannot convert value to bit".to_string(),
            }),
        }
    }

    pub fn to_decimal(&self) -> CasResult<SqlDecimal> {
        match self {
            SqlValue::Bool(b) => Ok(SqlDecimal::from_i64(if *b { 1 } else { 0 })),
            SqlValue::I8(v) => Ok(SqlDecimal::from_i64(*v as u8 as i64)),
            SqlValue::I16(v) => Ok(SqlDecimal::from_i64(*v as i64)),
            SqlValue::I32(v) => Ok(SqlDecimal::from_i32(*v)),
            SqlValue::I64(v) => Ok(SqlDecimal::from_i64(*v)),
            SqlValue::F32(v) => {
                if !v.is_finite() {
                    return Err(overflow_error("numeric"));
                }
                SqlDecimal::parse(&v.to_string())
            }
            SqlValue::F64(v) => {
                if !v.is_finite() {
                    return Err(overflow_error("numeric"));
                }
                SqlDecimal::parse(&v.to_string())
            }
            SqlValue::Decimal { value, scale } => SqlDecimal::from_value_scale(*value, *scale),
            SqlValue::String(s) => SqlDecimal::parse(s),
            _ => Err(CasError::Sql {
                number: 8114,
                message: "Cannot convert value to decimal".to_string(),
            }),
        }
    }

    pub fn to_string_repr(&self) -> String {
        match self {
            SqlValue::Null => "NULL".to_string(),
            SqlValue::Bool(b) => if *b { "1" } else { "0" }.to_string(),
            SqlValue::I8(v) => (*v as u8).to_string(),
            SqlValue::I16(v) => v.to_string(),
            SqlValue::I32(v) => v.to_string(),
            SqlValue::I64(v) => v.to_string(),
            SqlValue::F32(v) => v.to_string(),
            SqlValue::F64(v) => v.to_string(),
            SqlValue::Decimal { value, scale } => format_decimal(*value, *scale),
            SqlValue::String(s) => s.clone(),
            SqlValue::Bytes(b) => hex::encode(b),
            SqlValue::Date(d) => datetime::format_date(*d),
            SqlValue::Time(t) => datetime::format_time(*t, None),
            SqlValue::DateTime(dt) => datetime::format_datetime(*dt, None),
            SqlValue::DateTimeOffset(dt, tz) => datetime::format_datetimeoffset(*dt, *tz, None),
            SqlValue::Guid(g) => Uuid::from_bytes(*g).to_string().to_uppercase(),
        }
    }

    /// Unary negation (`-x`) with NULL propagation and overflow checks (error 8115).
    pub fn negate(&self) -> CasResult<SqlValue> {
        match self {
            SqlValue::Null => Ok(SqlValue::Null),
            // tinyint negation yields int in SQL Server (-5 literal parses as negate(5) of int; kept safe here)
            SqlValue::I8(v) => Ok(SqlValue::I32(-(*v as u8 as i32))),
            SqlValue::I16(v) => v
                .checked_neg()
                .map(SqlValue::I16)
                .ok_or_else(|| overflow_error("smallint")),
            SqlValue::I32(v) => v
                .checked_neg()
                .map(SqlValue::I32)
                .ok_or_else(|| overflow_error("int")),
            SqlValue::I64(v) => v
                .checked_neg()
                .map(SqlValue::I64)
                .ok_or_else(|| overflow_error("bigint")),
            SqlValue::F32(v) => Ok(SqlValue::F32(-*v)),
            SqlValue::F64(v) => Ok(SqlValue::F64(-*v)),
            SqlValue::Decimal { value, scale } => {
                let d = SqlDecimal::from_value_scale(*value, *scale)?;
                Ok(d.negate()?.to_sql_value())
            }
            _ => Err(CasError::Sql {
                number: 8117,
                message: format!("Operand data type {:?} is invalid for unary minus.", self.sql_type()),
            }),
        }
    }

    /// Addition (`+`) with SQL Server NULL propagation, string concatenation, and type promotion.
    pub fn add(&self, rhs: &SqlValue) -> CasResult<SqlValue> {
        if self.is_null() || rhs.is_null() {
            return Ok(SqlValue::Null);
        }
        if let (SqlValue::String(a), SqlValue::String(b)) = (self, rhs) {
            return Ok(SqlValue::String(format!("{}{}", a, b)));
        }
        numeric_binary_op(self, rhs, ArithOp::Add)
    }

    /// Subtraction (`-`) with SQL Server NULL propagation and type promotion.
    pub fn sub(&self, rhs: &SqlValue) -> CasResult<SqlValue> {
        if self.is_null() || rhs.is_null() {
            return Ok(SqlValue::Null);
        }
        numeric_binary_op(self, rhs, ArithOp::Sub)
    }

    /// Multiplication (`*`) with SQL Server NULL propagation and type promotion.
    pub fn mul(&self, rhs: &SqlValue) -> CasResult<SqlValue> {
        if self.is_null() || rhs.is_null() {
            return Ok(SqlValue::Null);
        }
        numeric_binary_op(self, rhs, ArithOp::Mul)
    }

    /// Division (`/`) with SQL Server NULL propagation, type promotion, and error 8134 on divide by zero.
    pub fn div(&self, rhs: &SqlValue) -> CasResult<SqlValue> {
        if self.is_null() || rhs.is_null() {
            return Ok(SqlValue::Null);
        }
        numeric_binary_op(self, rhs, ArithOp::Div)
    }

    /// Remainder (`%`) with SQL Server NULL propagation, type promotion, and error 8134 on divide by zero.
    pub fn rem(&self, rhs: &SqlValue) -> CasResult<SqlValue> {
        if self.is_null() || rhs.is_null() {
            return Ok(SqlValue::Null);
        }
        numeric_binary_op(self, rhs, ArithOp::Rem)
    }
}

#[derive(Clone, Copy)]
enum ArithOp {
    Add,
    Sub,
    Mul,
    Div,
    Rem,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum NumKind {
    Int8 = 1,
    Int16 = 2,
    Int32 = 3,
    Int64 = 4,
    Decimal = 5,
    Float32 = 6,
    Float64 = 7,
}

fn classify_numeric(v: &SqlValue) -> Option<NumKind> {
    match v {
        SqlValue::Bool(_) | SqlValue::I8(_) => Some(NumKind::Int8),
        SqlValue::I16(_) => Some(NumKind::Int16),
        SqlValue::I32(_) => Some(NumKind::Int32),
        SqlValue::I64(_) => Some(NumKind::Int64),
        SqlValue::Bytes(b) if b.len() <= 4 => Some(NumKind::Int32),
        SqlValue::Bytes(b) if b.len() <= 8 => Some(NumKind::Int64),
        SqlValue::Decimal { .. } => Some(NumKind::Decimal),
        SqlValue::F32(_) => Some(NumKind::Float32),
        SqlValue::F64(_) => Some(NumKind::Float64),
        _ => None,
    }
}

/// Microseconds from 1900-01-01 to the Unix epoch (datetime day zero is 1900-01-01).
const MICROS_1900_TO_1970: i64 = 25_567 * 86_400_000_000;

/// datetime +/- number of days, datetime - datetime (result is a datetime offset from 1900-01-01).
/// NOTE: `SqlValue::DateTime` nao distingue datetime de datetime2; a aritmetica segue a regra do datetime.
fn datetime_arith(lhs: &SqlValue, rhs: &SqlValue, op: ArithOp) -> Option<CasResult<SqlValue>> {
    const DAY: f64 = 86_400_000_000.0;
    match (lhs, rhs, op) {
        (SqlValue::DateTime(a), SqlValue::DateTime(b), ArithOp::Sub) => {
            // difference as an interval measured from the 1900-01-01 datetime origin
            Some(Ok(SqlValue::DateTime(a - b - MICROS_1900_TO_1970)))
        }
        (SqlValue::DateTime(a), n, ArithOp::Add | ArithOp::Sub)
            if classify_numeric(n).is_some() || matches!(n, SqlValue::String(_)) =>
        {
            Some(n.to_f64().map(|d| {
                let delta = (d * DAY).round() as i64;
                SqlValue::DateTime(if matches!(op, ArithOp::Add) { a + delta } else { a - delta })
            }))
        }
        (n, SqlValue::DateTime(b), ArithOp::Add) if classify_numeric(n).is_some() => {
            Some(n.to_f64().map(|d| SqlValue::DateTime(b + (d * DAY).round() as i64)))
        }
        _ => None,
    }
}

fn numeric_binary_op(lhs: &SqlValue, rhs: &SqlValue, op: ArithOp) -> CasResult<SqlValue> {
    if let Some(r) = datetime_arith(lhs, rhs, op) {
        return r;
    }
    // Promote numeric strings to the other operand's numeric kind (SQL Server precedence)
    let kind = match (classify_numeric(lhs), classify_numeric(rhs)) {
        (Some(a), Some(b)) => a.max(b),
        (Some(a), None) if matches!(rhs, SqlValue::String(_)) => a,
        (None, Some(b)) if matches!(lhs, SqlValue::String(_)) => b,
        _ => {
            return Err(CasError::Sql {
                number: 8117,
                message: format!(
                    "Operand data types {:?} and {:?} are invalid for arithmetic operator.",
                    lhs.sql_type(),
                    rhs.sql_type()
                ),
            });
        }
    };

    match kind {
        NumKind::Int8 => {
            let a = lhs.to_i64()?;
            let b = rhs.to_i64()?;
            // SQL Server: tinyint op tinyint stays tinyint (0..=255); 250+10 -> error 8115.
            let res = apply_int_op(a, b, op, "tinyint")?;
            let v = u8::try_from(res).map_err(|_| overflow_error("tinyint"))?;
            Ok(SqlValue::I8(v as i8))
        }
        NumKind::Int16 => {
            let a = lhs.to_i64()?;
            let b = rhs.to_i64()?;
            let res = apply_int_op(a, b, op, "smallint")?;
            let v = i16::try_from(res).map_err(|_| overflow_error("smallint"))?;
            Ok(SqlValue::I16(v))
        }
        NumKind::Int32 => {
            let a = lhs.to_i64()?;
            let b = rhs.to_i64()?;
            let res = apply_int_op(a, b, op, "int")?;
            let v = i32::try_from(res).map_err(|_| overflow_error("int"))?;
            Ok(SqlValue::I32(v))
        }
        NumKind::Int64 => {
            let a = lhs.to_i64()?;
            let b = rhs.to_i64()?;
            let res = apply_int_op(a, b, op, "bigint")?;
            Ok(SqlValue::I64(res))
        }
        NumKind::Decimal => {
            // NOTE: em divisao, inteiros entram com precisao minima (como literais do SQL Server:
            // 7.0/2 = 3.500000); uma coluna int real teria precisao 10. Sem tipo estatico no valor.
            let narrow = |v: &SqlValue| -> CasResult<SqlDecimal> {
                match v {
                    SqlValue::I8(_) | SqlValue::I16(_) | SqlValue::I32(_) | SqlValue::I64(_) => {
                        SqlDecimal::from_value_scale(v.to_i64()? as i128, 0)
                    }
                    other => other.to_decimal(),
                }
            };
            let (a, b) = if matches!(op, ArithOp::Div) {
                (narrow(lhs)?, narrow(rhs)?)
            } else {
                (lhs.to_decimal()?, rhs.to_decimal()?)
            };
            let res = match op {
                ArithOp::Add => a.checked_add(&b)?,
                ArithOp::Sub => a.checked_sub(&b)?,
                ArithOp::Mul => a.checked_mul(&b)?,
                ArithOp::Div => a.checked_div(&b)?,
                ArithOp::Rem => a.checked_rem(&b)?,
            };
            Ok(res.to_sql_value())
        }
        NumKind::Float32 => {
            let a = lhs.to_f64()? as f32;
            let b = rhs.to_f64()? as f32;
            let res = match op {
                ArithOp::Add => a + b,
                ArithOp::Sub => a - b,
                ArithOp::Mul => a * b,
                ArithOp::Div => {
                    if b == 0.0 {
                        return Err(divide_by_zero_error());
                    }
                    a / b
                }
                ArithOp::Rem => {
                    if b == 0.0 {
                        return Err(divide_by_zero_error());
                    }
                    a % b
                }
            };
            if !res.is_finite() {
                return Err(overflow_error("real"));
            }
            Ok(SqlValue::F32(res))
        }
        NumKind::Float64 => {
            let a = lhs.to_f64()?;
            let b = rhs.to_f64()?;
            let res = match op {
                ArithOp::Add => a + b,
                ArithOp::Sub => a - b,
                ArithOp::Mul => a * b,
                ArithOp::Div => {
                    if b == 0.0 {
                        return Err(divide_by_zero_error());
                    }
                    a / b
                }
                ArithOp::Rem => {
                    if b == 0.0 {
                        return Err(divide_by_zero_error());
                    }
                    a % b
                }
            };
            if !res.is_finite() {
                return Err(overflow_error("float"));
            }
            Ok(SqlValue::F64(res))
        }
    }
}

fn apply_int_op(a: i64, b: i64, op: ArithOp, target: &str) -> CasResult<i64> {
    match op {
        ArithOp::Add => a.checked_add(b).ok_or_else(|| overflow_error(target)),
        ArithOp::Sub => a.checked_sub(b).ok_or_else(|| overflow_error(target)),
        ArithOp::Mul => a.checked_mul(b).ok_or_else(|| overflow_error(target)),
        ArithOp::Div => {
            if b == 0 {
                return Err(divide_by_zero_error());
            }
            a.checked_div(b).ok_or_else(|| overflow_error(target))
        }
        ArithOp::Rem => {
            if b == 0 {
                return Err(divide_by_zero_error());
            }
            a.checked_rem(b).ok_or_else(|| overflow_error(target))
        }
    }
}

impl fmt::Display for SqlValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.to_string_repr())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum SqlType {
    Bit,
    TinyInt,
    SmallInt,
    Int,
    BigInt,
    Decimal { precision: u8, scale: u8 },
    Numeric { precision: u8, scale: u8 },
    Money,
    SmallMoney,
    Float { n: u8 },
    Real,
    Char { len: usize },
    VarChar { max: Option<usize> },
    NChar { len: usize },
    NVarChar { max: Option<usize> },
    Binary { len: usize },
    VarBinary { max: Option<usize> },
    Date,
    Time { scale: u8 },
    DateTime,
    DateTime2 { scale: u8 },
    SmallDateTime,
    DateTimeOffset { scale: u8 },
    UniqueIdentifier,
    Xml,
    SqlVariant,
    RowVersion,
}

impl SqlType {
    pub fn from_name(name: &str) -> Option<Self> {
        let n = name.trim().to_ascii_lowercase();
        match n.as_str() {
            "bit" => Some(SqlType::Bit),
            "tinyint" => Some(SqlType::TinyInt),
            "smallint" => Some(SqlType::SmallInt),
            "int" | "integer" => Some(SqlType::Int),
            "bigint" => Some(SqlType::BigInt),
            "decimal" | "dec" => Some(SqlType::Decimal {
                precision: 18,
                scale: 0,
            }),
            "numeric" => Some(SqlType::Numeric {
                precision: 18,
                scale: 0,
            }),
            "money" => Some(SqlType::Money),
            "smallmoney" => Some(SqlType::SmallMoney),
            "float" => Some(SqlType::Float { n: 53 }),
            "real" => Some(SqlType::Real),
            "char" => Some(SqlType::Char { len: 1 }),
            "varchar" => Some(SqlType::VarChar { max: None }),
            "nchar" => Some(SqlType::NChar { len: 1 }),
            "nvarchar" => Some(SqlType::NVarChar { max: None }),
            "sysname" => Some(SqlType::NVarChar { max: Some(128) }),
            "binary" => Some(SqlType::Binary { len: 1 }),
            "varbinary" => Some(SqlType::VarBinary { max: None }),
            "date" => Some(SqlType::Date),
            "time" => Some(SqlType::Time { scale: 7 }),
            "datetime" => Some(SqlType::DateTime),
            "datetime2" => Some(SqlType::DateTime2 { scale: 7 }),
            "smalldatetime" => Some(SqlType::SmallDateTime),
            "datetimeoffset" => Some(SqlType::DateTimeOffset { scale: 7 }),
            "uniqueidentifier" => Some(SqlType::UniqueIdentifier),
            "xml" => Some(SqlType::Xml),
            "sql_variant" => Some(SqlType::SqlVariant),
            "rowversion" | "timestamp" => Some(SqlType::RowVersion),
            _ => None,
        }
    }
}

pub fn implicit_convert(v: &SqlValue, target: &SqlType) -> CasResult<SqlValue> {
    convert::convert(v, target, None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::NaiveDate;

    #[test]
    fn test_decimal_formatting_bug_fixed() {
        assert_eq!(format_decimal(-5, 2), "-0.05");
        assert_eq!(format_decimal(5, 2), "0.05");
        assert_eq!(format_decimal(-50, 2), "-0.50");
        assert_eq!(format_decimal(-105, 2), "-1.05");
        assert_eq!(format_decimal(0, 2), "0.00");
        assert_eq!(format_decimal(-1, 4), "-0.0001");
        assert_eq!(format_decimal(123456, 0), "123456");
        assert_eq!(
            SqlValue::Decimal { value: -5, scale: 2 }.to_string_repr(),
            "-0.05"
        );
    }

    #[test]
    fn test_decimal_arithmetic_and_overflow() {
        let a = SqlDecimal::parse("123.45").unwrap();
        let b = SqlDecimal::parse("0.55").unwrap();
        let sum = a.checked_add(&b).unwrap();
        assert_eq!(sum.to_string(), "124.00");

        let diff = b.checked_sub(&a).unwrap();
        assert_eq!(diff.to_string(), "-122.90");

        let prod = SqlDecimal::parse("12.34")
            .unwrap()
            .checked_mul(&SqlDecimal::parse("-2.5").unwrap())
            .unwrap();
        assert_eq!(prod.to_string(), "-30.850");

        let quot = SqlDecimal::parse("10")
            .unwrap()
            .checked_div(&SqlDecimal::parse("4").unwrap())
            .unwrap();
        assert_eq!(quot.to_string(), "2.500000");

        let rem = SqlDecimal::parse("10.5")
            .unwrap()
            .checked_rem(&SqlDecimal::parse("3").unwrap())
            .unwrap();
        assert_eq!(rem.to_string(), "1.5");

        // Divide by zero -> SQL error 8134
        let err = a.checked_div(&SqlDecimal::from_i64(0)).unwrap_err();
        match err {
            CasError::Sql { number, .. } => assert_eq!(number, 8134),
            other => panic!("expected sql error 8134, got {:?}", other),
        }

        // Precision overflow -> SQL error 8115
        let ov = SqlDecimal::new(1000, 3, 0).unwrap_err();
        match ov {
            CasError::Sql { number, .. } => assert_eq!(number, 8115),
            other => panic!("expected sql error 8115, got {:?}", other),
        }

        // Round & truncate
        let r = SqlDecimal::parse("123.456").unwrap();
        assert_eq!(r.round(2).unwrap().to_string(), "123.460");
        assert_eq!(r.truncate(2).unwrap().to_string(), "123.450");
        assert_eq!(r.round(-1).unwrap().to_string(), "120.000");
        assert_eq!(
            SqlDecimal::parse("-123.455").unwrap().round(2).unwrap().to_string(),
            "-123.460"
        );

        // Money / SmallMoney bounds
        let sm_ok = SqlDecimal::parse("214748.3647").unwrap().to_smallmoney().unwrap();
        assert_eq!(sm_ok.to_string(), "214748.3647");
        let sm_ov = SqlDecimal::parse("214748.3648").unwrap().to_smallmoney().unwrap_err();
        assert!(matches!(sm_ov, CasError::Sql { number: 8115, .. }));
    }

    #[test]
    fn test_decimal_precision_38() {
        let big1 = SqlDecimal::parse("99999999999999999999.123456").unwrap();
        let big2 = SqlDecimal::parse("100000000000.000000").unwrap();
        let prod = big1.checked_mul(&big2).unwrap();
        assert!(prod.to_string().starts_with("99999999999999999999123456"));
    }

    #[test]
    fn test_datetime_helpers_and_datediff_boundaries() {
        // Boundary crossing semantics!
        let d1 = SqlValue::String("2023-12-31 23:59:59".to_string());
        let d2 = SqlValue::String("2024-01-01 00:00:00".to_string());
        assert_eq!(datetime::datediff(DatePart::Year, &d1, &d2).unwrap(), 1);
        assert_eq!(datetime::datediff(DatePart::Quarter, &d1, &d2).unwrap(), 1);
        assert_eq!(datetime::datediff(DatePart::Month, &d1, &d2).unwrap(), 1);
        assert_eq!(datetime::datediff(DatePart::Day, &d1, &d2).unwrap(), 1);
        assert_eq!(datetime::datediff(DatePart::Hour, &d1, &d2).unwrap(), 1);
        assert_eq!(datetime::datediff(DatePart::Minute, &d1, &d2).unwrap(), 1);
        assert_eq!(datetime::datediff(DatePart::Second, &d1, &d2).unwrap(), 1);

        // DATEADD month clamping on leap year vs non-leap year
        let jan31_2024 = SqlValue::Date(datetime::naive_date_to_days(
            NaiveDate::from_ymd_opt(2024, 1, 31).unwrap(),
        ));
        let feb29_2024 = datetime::dateadd(DatePart::Month, 1, &jan31_2024).unwrap();
        assert_eq!(feb29_2024.to_string_repr(), "2024-02-29");

        let jan31_2023 = SqlValue::Date(datetime::naive_date_to_days(
            NaiveDate::from_ymd_opt(2023, 1, 31).unwrap(),
        ));
        let feb28_2023 = datetime::dateadd(DatePart::Month, 1, &jan31_2023).unwrap();
        assert_eq!(feb28_2023.to_string_repr(), "2023-02-28");

        // EOMONTH
        let eom = datetime::eomonth(&SqlValue::String("2024-02-10".into()), 0).unwrap();
        assert_eq!(eom.to_string_repr(), "2024-02-29");
        let eom_next = datetime::eomonth(&SqlValue::String("2024-02-10".into()), 1).unwrap();
        assert_eq!(eom_next.to_string_repr(), "2024-03-31");

        // DATEPART / DATENAME
        let dt = SqlValue::String("2024-07-04 15:30:45".into());
        assert_eq!(datetime::datepart(DatePart::Year, &dt).unwrap(), 2024);
        assert_eq!(datetime::datepart(DatePart::Quarter, &dt).unwrap(), 3);
        assert_eq!(datetime::datename(DatePart::Month, &dt).unwrap(), "July");
        assert_eq!(datetime::datename(DatePart::Weekday, &dt).unwrap(), "Thursday");
    }

    #[test]
    fn test_collations_ci_cs_bin_and_like() {
        let ci = Collation::SqlLatin1GeneralCp1CiAs;
        let cs = Collation::SqlLatin1GeneralCp1CsAs;
        let bin = Collation::Latin1GeneralBin2;

        // Equality & trailing space semantics
        assert!(ci.eq("Hello", "hello"));
        assert!(ci.eq("Hello", "hello   "));
        assert!(!cs.eq("Hello", "hello"));
        assert!(cs.eq("Hello", "Hello  "));
        assert!(!bin.eq("Hello", "hello"));
        assert!(!bin.eq("Hello", "Hello "));

        // Ordering: BIN2 has 'B' (66) < 'a' (97), whereas CS dictionary has 'a' < 'A' < 'b' < 'B'
        assert_eq!(bin.cmp("B", "a"), std::cmp::Ordering::Less);
        assert_eq!(cs.cmp("a", "A"), std::cmp::Ordering::Less);
        assert_eq!(cs.cmp("A", "b"), std::cmp::Ordering::Less);
        assert_eq!(ci.cmp("a", "B"), std::cmp::Ordering::Less);

        // LIKE patterns
        assert!(ci.like("Hello World", "hello%", None));
        assert!(!cs.like("Hello World", "hello%", None));
        assert!(ci.like("cat", "[a-z]a_", None));
        assert!(ci.like("Cat", "[a-z]a_", None));
        assert!(!cs.like("Cat", "[a-z]a_", None));
        assert!(cs.like("cat", "[^A-Z]at", None));
        assert!(!cs.like("Cat", "[^A-Z]at", None));
        assert!(ci.like("50%", "50!%", Some('!')));
        assert!(!ci.like("500", "50!%", Some('!')));
    }

    #[test]
    fn test_three_valued_logic() {
        assert_eq!(SqlBool::False.and(SqlBool::Unknown), SqlBool::False);
        assert_eq!(SqlBool::True.and(SqlBool::Unknown), SqlBool::Unknown);
        assert_eq!(SqlBool::True.or(SqlBool::Unknown), SqlBool::True);
        assert_eq!(SqlBool::False.or(SqlBool::Unknown), SqlBool::Unknown);
        assert_eq!(SqlBool::Unknown.not(), SqlBool::Unknown);

        assert_eq!(
            sql_eq(&SqlValue::I32(5), &SqlValue::Null, Collation::default()).unwrap(),
            SqlBool::Unknown
        );
        assert_eq!(
            sql_eq(
                &SqlValue::I32(5),
                &SqlValue::Decimal { value: 500, scale: 2 },
                Collation::default()
            )
            .unwrap(),
            SqlBool::True
        );
    }

    #[test]
    fn test_convert_styles_and_try_parse() {
        let dt = cast(
            &SqlValue::String("2024-03-15 14:30:45.123".into()),
            &SqlType::DateTime,
        )
        .unwrap();

        assert_eq!(
            convert(&dt, &SqlType::VarChar { max: None }, Some(101)).unwrap(),
            SqlValue::String("03/15/2024".into())
        );
        assert_eq!(
            convert(&dt, &SqlType::VarChar { max: None }, Some(103)).unwrap(),
            SqlValue::String("15/03/2024".into())
        );
        assert_eq!(
            convert(&dt, &SqlType::VarChar { max: None }, Some(112)).unwrap(),
            SqlValue::String("20240315".into())
        );
        assert_eq!(
            convert(&dt, &SqlType::VarChar { max: None }, Some(120)).unwrap(),
            SqlValue::String("2024-03-15 14:30:45".into())
        );
        assert_eq!(
            convert(&dt, &SqlType::VarChar { max: None }, Some(121)).unwrap(),
            SqlValue::String("2024-03-15 14:30:45.123".into())
        );
        assert_eq!(
            convert(&dt, &SqlType::VarChar { max: None }, Some(126)).unwrap(),
            SqlValue::String("2024-03-15T14:30:45.123".into())
        );
        assert_eq!(
            convert(&dt, &SqlType::VarChar { max: None }, Some(127)).unwrap(),
            SqlValue::String("2024-03-15T14:30:45.123Z".into())
        );

        // Parse back with style 103 (dd/mm/yyyy)
        let parsed = convert(
            &SqlValue::String("15/03/2024".into()),
            &SqlType::Date,
            Some(103),
        )
        .unwrap();
        assert_eq!(parsed.to_string_repr(), "2024-03-15");

        // TRY_CAST returns Null on error
        assert_eq!(
            try_cast(&SqlValue::String("not-a-number".into()), &SqlType::Int),
            SqlValue::Null
        );

        // PARSE with culture de-DE
        let euro = parse(
            "1.234,56",
            &SqlType::Decimal {
                precision: 10,
                scale: 2,
            },
            Some("de-DE"),
        )
        .unwrap();
        assert_eq!(euro.to_string_repr(), "1234.56");
    }

    #[test]
    fn test_sqlvalue_arithmetic_and_promotion() {
        assert_eq!(
            SqlValue::I32(10).add(&SqlValue::I64(20)).unwrap(),
            SqlValue::I64(30)
        );
        assert_eq!(
            SqlValue::I32(10).add(&SqlValue::Null).unwrap(),
            SqlValue::Null
        );
        assert_eq!(
            SqlValue::String("hello ".into())
                .add(&SqlValue::String("world".into()))
                .unwrap(),
            SqlValue::String("hello world".into())
        );
        let div0 = SqlValue::I32(10).div(&SqlValue::I32(0)).unwrap_err();
        assert!(matches!(div0, CasError::Sql { number: 8134, .. }));
        let rem0 = SqlValue::I32(10).rem(&SqlValue::I32(0)).unwrap_err();
        assert!(matches!(rem0, CasError::Sql { number: 8134, .. }));
        assert_eq!(
            SqlValue::I32(10).rem(&SqlValue::I32(3)).unwrap(),
            SqlValue::I32(1)
        );
        assert_eq!(
            SqlValue::I64(42).negate().unwrap(),
            SqlValue::I64(-42)
        );
        assert!(matches!(
            SqlValue::I64(i64::MIN).negate().unwrap_err(),
            CasError::Sql { number: 8115, .. }
        ));
        assert_eq!(
            SqlValue::Decimal { value: 150, scale: 2 }
                .add(&SqlValue::I32(2))
                .unwrap()
                .to_string_repr(),
            "3.50"
        );
        assert_eq!(
            SqlValue::I32(5).mul(&SqlValue::F64(2.5)).unwrap(),
            SqlValue::F64(12.5)
        );
    }

    #[test]
    fn test_smalldatetime_guid_binary_and_precedence() {
        // SmallDateTime rounds >= 30s up to next minute
        let sdt = cast(
            &SqlValue::String("2024-05-10 14:29:35".into()),
            &SqlType::SmallDateTime,
        )
        .unwrap();
        assert_eq!(sdt.to_string_repr(), "2024-05-10 14:30:00");

        // UniqueIdentifier round-trip
        let g = cast(
            &SqlValue::String("6f9619ff-8b86-d011-b42d-00c04fc964ff".into()),
            &SqlType::UniqueIdentifier,
        )
        .unwrap();
        assert_eq!(g.to_string_repr(), "6F9619FF-8B86-D011-B42D-00C04FC964FF");

        // Binary hex styles 1 and 2
        let b = convert(
            &SqlValue::String("0xDEADBEEF".into()),
            &SqlType::VarBinary { max: None },
            Some(1),
        )
        .unwrap();
        assert_eq!(
            convert(&b, &SqlType::VarChar { max: None }, Some(1)).unwrap(),
            SqlValue::String("0xDEADBEEF".into())
        );
        assert_eq!(
            convert(&b, &SqlType::VarChar { max: None }, Some(2)).unwrap(),
            SqlValue::String("DEADBEEF".into())
        );

        // Fixed CHAR padding and VARCHAR truncation
        assert_eq!(
            cast(&SqlValue::String("hi".into()), &SqlType::Char { len: 5 }).unwrap(),
            SqlValue::String("hi   ".into())
        );
        assert_eq!(
            cast(&SqlValue::String("abcdef".into()), &SqlType::VarChar { max: Some(3) }).unwrap(),
            SqlValue::String("abc".into())
        );

        // Type precedence
        assert!(type_precedence(&SqlType::DateTime2 { scale: 7 }) > type_precedence(&SqlType::Date));
        assert!(type_precedence(&SqlType::Float { n: 53 }) > type_precedence(&SqlType::Decimal { precision: 18, scale: 2 }));
        assert!(type_precedence(&SqlType::BigInt) > type_precedence(&SqlType::Int));
        assert!(type_precedence(&SqlType::Int) > type_precedence(&SqlType::VarChar { max: None }));
        assert_eq!(
            higher_precedence(&SqlType::Int, &SqlType::BigInt),
            SqlType::BigInt
        );

        // Decimal ROUND overflow -> 8115
        let d = SqlDecimal::new(9999, 4, 1).unwrap(); // 999.9
        assert!(matches!(d.round(0).unwrap_err(), CasError::Sql { number: 8115, .. }));

        // Backward-compatible SqlType::from_name & implicit_convert
        assert_eq!(SqlType::from_name("int"), Some(SqlType::Int));
        assert_eq!(SqlType::from_name("timestamp"), Some(SqlType::RowVersion));
        assert_eq!(
            implicit_convert(&SqlValue::I32(42), &SqlType::BigInt).unwrap(),
            SqlValue::I64(42)
        );
    }

    #[test]
    fn test_regression_utf8_tz_and_dateadd_overflow() {
        // Finding #1: multi-byte UTF-8 string where len - 6 is mid-codepoint must not panic
        let utf8_str = SqlValue::String("héllo世界!!".to_string());
        assert!(datetime::sql_value_to_datetime_parts(&utf8_str).is_err());
        let emoji_str = SqlValue::String("🚀🎉🔥✨".to_string());
        assert!(datetime::sql_value_to_datetime_parts(&emoji_str).is_err());

        // Finding #2: huge DATEADD values on Date, DateTime, and Time must return Err or wrap cleanly without panicking
        let d = SqlValue::Date(datetime::naive_date_to_days(
            NaiveDate::from_ymd_opt(2024, 1, 1).unwrap(),
        ));
        assert!(datetime::dateadd(DatePart::Day, i64::MAX, &d).is_err());
        assert!(datetime::dateadd(DatePart::Day, i64::MIN, &d).is_err());
        assert!(datetime::dateadd(DatePart::Week, i64::MAX, &d).is_err());
        assert!(datetime::dateadd(DatePart::Day, 5_000_000, &d).is_err());

        let dt = SqlValue::DateTime(0);
        assert!(datetime::dateadd(DatePart::Day, i64::MAX, &dt).is_err());
        assert!(datetime::dateadd(DatePart::Week, i64::MAX, &dt).is_err());
        assert!(datetime::dateadd(DatePart::Hour, i64::MAX, &dt).is_err());
        assert!(datetime::dateadd(DatePart::Minute, i64::MAX, &dt).is_err());
        assert!(datetime::dateadd(DatePart::Second, i64::MAX, &dt).is_err());
        assert!(datetime::dateadd(DatePart::Millisecond, i64::MAX, &dt).is_err());
        assert!(datetime::dateadd(DatePart::Microsecond, i64::MAX, &dt).is_err());
        // i64::MAX ns is ~292 years (valid from 1970 -> 2262, overflows from 9999)
        assert!(matches!(
            datetime::dateadd(DatePart::Nanosecond, i64::MAX, &dt).unwrap(),
            SqlValue::DateTime(_)
        ));
        let dt_9999 = SqlValue::String("9999-12-31 23:59:59".into());
        assert!(datetime::dateadd(DatePart::Nanosecond, i64::MAX, &dt_9999).is_err());

        let t = SqlValue::Time(0);
        assert!(matches!(
            datetime::dateadd(DatePart::Hour, i64::MAX, &t).unwrap(),
            SqlValue::Time(_)
        ));
    }

    #[test]
    fn test_w5_tinyint_range_guid_collation_datecmp() {
        // tinyint 0..=255
        assert_eq!(cast(&SqlValue::I32(255), &SqlType::TinyInt).unwrap().to_i64().unwrap(), 255);
        assert!(matches!(cast(&SqlValue::I32(256), &SqlType::TinyInt), Err(CasError::Sql { number: 8115, .. })));
        assert!(cast(&SqlValue::I32(-1), &SqlType::TinyInt).is_err());
        let a = cast(&SqlValue::I32(250), &SqlType::TinyInt).unwrap();
        let b = cast(&SqlValue::I32(10), &SqlType::TinyInt).unwrap();
        assert!(matches!(a.add(&b), Err(CasError::Sql { number: 8115, .. })));
        assert_eq!(a.add(&SqlValue::I32(10)).unwrap(), SqlValue::I32(260));

        // guid <-> binary(16) is mixed-endian
        let g = cast(&SqlValue::String("6F9619FF-8B86-D011-B42D-00C04FC964FF".into()), &SqlType::UniqueIdentifier).unwrap();
        let bin = cast(&g, &SqlType::Binary { len: 16 }).unwrap();
        assert_eq!(bin, SqlValue::Bytes(hex::decode("FF19966F868B11D0B42D00C04FC964FF").unwrap()));
        assert_eq!(cast(&bin, &SqlType::UniqueIdentifier).unwrap(), g);

        // collation: CI_AS keeps accents distinct, CI_AI folds them; accent sorts after its base letter
        let ci = Collation::SqlLatin1GeneralCp1CiAs;
        assert!(ci.eq("a", "A"));
        assert!(!ci.eq("alvaro", "Álvaro"));
        assert_eq!(ci.cmp("Ana", "Álvaro"), std::cmp::Ordering::Greater);
        assert_eq!(ci.cmp("Álvaro", "Ana"), std::cmp::Ordering::Less);
        assert_eq!(ci.cmp("Álvaro", "Zé"), std::cmp::Ordering::Less);
        let ai = Collation::from_name("Latin1_General_CI_AI").unwrap();
        assert!(ai.eq("alvaro", "ÁLVARO"));

        // date column vs string literal
        let d = SqlValue::Date(datetime::naive_date_to_days(NaiveDate::from_ymd_opt(2024, 1, 6).unwrap()));
        assert_eq!(sql_eq(&d, &SqlValue::String("2024-01-06".into()), ci).unwrap(), SqlBool::True);
        assert_eq!(sql_gt(&SqlValue::String("2024-07-01".into()), &d, ci).unwrap(), SqlBool::True);
        // id = 'abc' -> 245
        assert!(matches!(
            sql_eq(&SqlValue::I32(1), &SqlValue::String("abc".into()), ci),
            Err(CasError::Sql { number: 245, .. })
        ));

        // CAST(12 AS VARCHAR(1)) = '*'; accents survive varchar, other scripts become '?'
        assert_eq!(cast(&SqlValue::I32(12), &SqlType::VarChar { max: Some(1) }).unwrap(), SqlValue::String("*".into()));
        assert_eq!(cast(&SqlValue::String("\u{3bb}".into()), &SqlType::VarChar { max: Some(5) }).unwrap(), SqlValue::String("?".into()));
        assert_eq!(cast(&SqlValue::String("Álvaro".into()), &SqlType::VarChar { max: Some(10) }).unwrap(), SqlValue::String("Álvaro".into()));

        // CONVERT(varchar, x) without style
        assert_eq!(cast(&SqlValue::F64(1.5e20), &SqlType::VarChar { max: None }).unwrap(), SqlValue::String("1.5e+020".into()));
        assert_eq!(cast(&SqlValue::F64(1234567.0), &SqlType::VarChar { max: None }).unwrap(), SqlValue::String("1.23457e+006".into()));
        assert_eq!(cast(&SqlValue::F64(1e10), &SqlType::VarChar { max: None }).unwrap(), SqlValue::String("1e+10".into()));
        assert_eq!(cast(&SqlValue::F64(1.5), &SqlType::VarChar { max: None }).unwrap(), SqlValue::String("1.5".into()));
        assert_eq!(
            cast(&cast(&SqlValue::String("2026-11-25 07:50:00".into()), &SqlType::DateTime).unwrap(), &SqlType::VarChar { max: None }).unwrap(),
            SqlValue::String("Nov 25 2026  7:50AM".into())
        );

        // 7.0/2 = 3.500000 ; datetime + 1 day
        let seven = SqlValue::Decimal { value: 70, scale: 1 };
        assert_eq!(seven.div(&SqlValue::I32(2)).unwrap().to_string_repr(), "3.500000");
        let dt = cast(&SqlValue::String("2024-03-05".into()), &SqlType::DateTime).unwrap();
        assert_eq!(dt.add(&SqlValue::I32(1)).unwrap().to_string_repr(), "2024-03-06 00:00:00");
    }

    #[test]
    fn test_empty_and_whitespace_string_casts_to_zero() {
        let empty = SqlValue::String(String::new());
        let spaces = SqlValue::String("   \t ".to_string());

        assert_eq!(cast(&empty, &SqlType::Int).unwrap(), SqlValue::I32(0));
        assert_eq!(cast(&spaces, &SqlType::BigInt).unwrap(), SqlValue::I64(0));
        assert_eq!(cast(&empty, &SqlType::SmallInt).unwrap(), SqlValue::I16(0));
        assert_eq!(cast(&spaces, &SqlType::TinyInt).unwrap(), SqlValue::I8(0));
        assert_eq!(cast(&empty, &SqlType::Bit).unwrap(), SqlValue::Bool(false));
        assert_eq!(cast(&spaces, &SqlType::Bit).unwrap(), SqlValue::Bool(false));
        assert_eq!(cast(&empty, &SqlType::Float { n: 53 }).unwrap(), SqlValue::F64(0.0));
        assert_eq!(cast(&spaces, &SqlType::Real).unwrap(), SqlValue::F32(0.0));

        // Decimal and non-empty invalid strings must still error
        assert!(cast(&empty, &SqlType::Decimal { precision: 10, scale: 2 }).is_err());
        assert!(cast(&SqlValue::String("abc".into()), &SqlType::Int).is_err());
        assert!(cast(&SqlValue::String("abc".into()), &SqlType::Float { n: 53 }).is_err());
        assert!(cast(&SqlValue::String("abc".into()), &SqlType::Bit).is_err());
    }

    #[test]
    fn test_cast_datetime_float_real_roundtrip() {
        let f64_ty = SqlType::Float { n: 53 };

        // 1900-01-01 00:00:00 -> 0.0
        let dt_epoch = cast(&SqlValue::String("1900-01-01 00:00:00".into()), &SqlType::DateTime).unwrap();
        assert_eq!(cast(&dt_epoch, &f64_ty).unwrap(), SqlValue::F64(0.0));
        assert_eq!(cast(&dt_epoch, &SqlType::Real).unwrap(), SqlValue::F32(0.0));
        assert_eq!(cast(&SqlValue::F64(0.0), &SqlType::DateTime).unwrap(), dt_epoch);

        // 1900-01-02 12:00:00 -> 1.5 and back
        let dt_1_5 = cast(&SqlValue::String("1900-01-02 12:00:00".into()), &SqlType::DateTime).unwrap();
        assert_eq!(cast(&dt_1_5, &f64_ty).unwrap(), SqlValue::F64(1.5));
        assert_eq!(cast(&dt_1_5, &SqlType::Real).unwrap(), SqlValue::F32(1.5));
        assert_eq!(cast(&SqlValue::F64(1.5), &SqlType::DateTime).unwrap(), dt_1_5);
        assert_eq!(cast(&SqlValue::F32(1.5), &SqlType::DateTime).unwrap(), dt_1_5);

        // 1970-01-01 00:00:00 -> 25567.0
        let dt_1970 = cast(&SqlValue::String("1970-01-01 00:00:00".into()), &SqlType::DateTime).unwrap();
        assert_eq!(cast(&dt_1970, &f64_ty).unwrap(), SqlValue::F64(25_567.0));
        assert_eq!(cast(&SqlValue::F64(25_567.0), &SqlType::DateTime).unwrap(), dt_1970);

        // 2024-01-01 06:00:00 -> 45290.25 and back
        let dt_2024 = cast(&SqlValue::String("2024-01-01 06:00:00".into()), &SqlType::DateTime).unwrap();
        assert_eq!(cast(&dt_2024, &f64_ty).unwrap(), SqlValue::F64(45_290.25));
        assert_eq!(cast(&SqlValue::F64(45_290.25), &SqlType::DateTime).unwrap(), dt_2024);

        // Negative offset before 1900-01-01: 1899-12-31 12:00:00 -> -0.5 and back
        let dt_neg = cast(&SqlValue::String("1899-12-31 12:00:00".into()), &SqlType::DateTime).unwrap();
        assert_eq!(cast(&dt_neg, &f64_ty).unwrap(), SqlValue::F64(-0.5));
        assert_eq!(cast(&SqlValue::F64(-0.5), &SqlType::DateTime).unwrap(), dt_neg);

        // SmallDateTime from float
        let sdt = cast(&SqlValue::F64(1.5), &SqlType::SmallDateTime).unwrap();
        assert_eq!(sdt.to_string_repr(), "1900-01-02 12:00:00");

        // Out-of-range float -> SQL error 242
        let err = cast(&SqlValue::F64(1e12), &SqlType::DateTime).unwrap_err();
        assert!(matches!(err, CasError::Sql { number: 242, .. }));
        assert!(cast(&SqlValue::F64(f64::NAN), &SqlType::DateTime).is_err());
    }

    #[test]
    fn test_parse_and_try_parse_cultures() {
        let dec2 = SqlType::Decimal { precision: 12, scale: 2 };

        // pt-BR numbers & currency
        assert_eq!(parse("1.234,56", &dec2, Some("pt-BR")).unwrap().to_string_repr(), "1234.56");
        assert_eq!(parse("R$ 1.234,56", &SqlType::Money, Some("pt-BR")).unwrap().to_string_repr(), "1234.5600");
        assert_eq!(parse("-R$ 1.234,56", &SqlType::Money, Some("pt-BR")).unwrap().to_string_repr(), "-1234.5600");
        assert_eq!(parse("R$ -1.234,56", &SqlType::Money, Some("pt-BR")).unwrap().to_string_repr(), "-1234.5600");
        assert_eq!(parse("(1.234,56)", &dec2, Some("pt-BR")).unwrap().to_string_repr(), "-1234.56");
        assert_eq!(parse("1.234,5", &SqlType::Float { n: 53 }, Some("pt-BR")).unwrap(), SqlValue::F64(1234.5));
        assert_eq!(parse("1.234", &SqlType::Int, Some("pt-BR")).unwrap(), SqlValue::I32(1234));

        // de-DE & fr-FR numbers
        assert_eq!(parse("€ 2.500,75", &SqlType::Money, Some("de-DE")).unwrap().to_string_repr(), "2500.7500");
        assert_eq!(parse("1\u{00A0}234,56 €", &dec2, Some("fr-FR")).unwrap().to_string_repr(), "1234.56");

        // en-US numbers & currency
        assert_eq!(parse("1,234.56", &dec2, Some("en-US")).unwrap().to_string_repr(), "1234.56");
        assert_eq!(parse("$1,234.56", &SqlType::Money, Some("en-US")).unwrap().to_string_repr(), "1234.5600");
        assert_eq!(parse("($1,234.56)", &SqlType::Money, Some("en-US")).unwrap().to_string_repr(), "-1234.5600");
        assert_eq!(parse("1,234", &SqlType::Int, Some("en-US")).unwrap(), SqlValue::I32(1234));

        // Misplaced separators must be rejected per culture
        assert!(parse("1,234.56", &dec2, Some("pt-BR")).is_err());
        assert_eq!(try_parse("1,234.56", &dec2, Some("pt-BR")), SqlValue::Null);
        assert!(parse("1.234,56", &dec2, Some("en-US")).is_err());
        assert_eq!(try_parse("1.234,56", &dec2, Some("en-US")), SqlValue::Null);

        // Culture-specific dates: ambiguous 03/05/2024 differs between pt-BR and en-US
        assert_eq!(parse("03/05/2024", &SqlType::Date, Some("pt-BR")).unwrap().to_string_repr(), "2024-05-03");
        assert_eq!(parse("03/05/2024", &SqlType::Date, Some("en-US")).unwrap().to_string_repr(), "2024-03-05");
        assert_eq!(parse("15/03/2024", &SqlType::Date, Some("pt-BR")).unwrap().to_string_repr(), "2024-03-15");
        assert_eq!(parse("15-03-2024", &SqlType::Date, Some("pt-BR")).unwrap().to_string_repr(), "2024-03-15");
        assert_eq!(parse("15.03.2024", &SqlType::Date, Some("de-DE")).unwrap().to_string_repr(), "2024-03-15");
        assert_eq!(parse("03/15/2024", &SqlType::Date, Some("en-US")).unwrap().to_string_repr(), "2024-03-15");
        assert_eq!(
            parse("15/03/2024 14:30:45", &SqlType::DateTime, Some("pt-BR")).unwrap().to_string_repr(),
            "2024-03-15 14:30:45"
        );
        assert_eq!(
            parse("15.03.2024 14:30:00", &SqlType::DateTime, Some("de-DE")).unwrap().to_string_repr(),
            "2024-03-15 14:30:00"
        );
        assert_eq!(
            parse("03/15/2024 2:30 PM", &SqlType::DateTime, Some("en-US")).unwrap().to_string_repr(),
            "2024-03-15 14:30:00"
        );

        // Localized month names & ISO dates
        assert_eq!(parse("15 de março de 2024", &SqlType::Date, Some("pt-BR")).unwrap().to_string_repr(), "2024-03-15");
        assert_eq!(parse("Montag, 13. Dezember 2010", &SqlType::Date, Some("de-DE")).unwrap().to_string_repr(), "2010-12-13");
        assert_eq!(parse("2024-03-15", &SqlType::Date, Some("pt-BR")).unwrap().to_string_repr(), "2024-03-15");

        // Invalid date for culture must fail (no silent cross-culture fallback)
        assert!(parse("12/25/2024", &SqlType::Date, Some("pt-BR")).is_err());
        assert_eq!(try_parse("12/25/2024", &SqlType::Date, Some("pt-BR")), SqlValue::Null);
        assert!(parse("25/12/2024", &SqlType::Date, Some("en-US")).is_err());
        assert_eq!(try_parse("25/12/2024", &SqlType::Date, Some("en-US")), SqlValue::Null);
    }
}
