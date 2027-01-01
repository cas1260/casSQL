//! Column type names and on-disk value decoding for native `.mdf` reading.
//!
//! `xtype` is the `system_type_id` of `sys.types`. Values are the raw fixed/variable column bytes
//! of a data record (already sliced by the caller); results use the same `SqlValue` shapes as the
//! TDS decoder (`cassql-tds::rpc`).

use crate::codepage;
use cassql_core::{CasError, CasResult};
use cassql_types::{guid_swap, SqlValue};

const DAYS_0001_TO_1970: i64 = 719_162;
const DAYS_1900_TO_1970: i64 = 25_567;
const TICKS_PER_DAY: i64 = cassql_types::datetime::TICKS_PER_DAY;

/// SQL Server type name (`sys.types.name` with length/precision/scale) or `None` if unsupported.
/// `length` is `max_length` in bytes (`-1` = max); n(var)char halves it.
pub fn type_name(xtype: u8, length: i16, precision: u8, scale: u8) -> Option<String> {
    let sized = |base: &str, div: i16| {
        if length == -1 {
            format!("{base}(max)")
        } else {
            format!("{base}({})", length / div)
        }
    };
    Some(match xtype {
        34 => "image".into(),
        35 => "text".into(),
        36 => "uniqueidentifier".into(),
        40 => "date".into(),
        41 => format!("time({scale})"),
        42 => format!("datetime2({scale})"),
        43 => format!("datetimeoffset({scale})"),
        48 => "tinyint".into(),
        52 => "smallint".into(),
        56 => "int".into(),
        58 => "smalldatetime".into(),
        59 => "real".into(),
        60 => "money".into(),
        61 => "datetime".into(),
        62 => "float".into(),
        98 => "sql_variant".into(),
        99 => "ntext".into(),
        104 => "bit".into(),
        106 => format!("decimal({precision},{scale})"),
        108 => format!("numeric({precision},{scale})"),
        122 => "smallmoney".into(),
        127 => "bigint".into(),
        165 => sized("varbinary", 1),
        167 => sized("varchar", 1),
        173 => sized("binary", 1),
        175 => sized("char", 1),
        189 => "timestamp".into(),
        231 => sized("nvarchar", 2),
        239 => sized("nchar", 2),
        241 => "xml".into(),
        _ => return None,
    })
}

fn invalid(msg: String) -> CasError {
    CasError::Invalid(msg)
}

fn exact(bytes: &[u8], n: usize, name: &str) -> CasResult<()> {
    if bytes.len() == n {
        Ok(())
    } else {
        Err(invalid(format!("{name}: expected {n} bytes, got {}", bytes.len())))
    }
}

const CP1252_80_9F: [u16; 32] = [
    0x20AC, 0x0081, 0x201A, 0x0192, 0x201E, 0x2026, 0x2020, 0x2021, 0x02C6, 0x2030, 0x0160, 0x2039,
    0x0152, 0x008D, 0x017D, 0x008F, 0x0090, 0x2018, 0x2019, 0x201C, 0x201D, 0x2022, 0x2013, 0x2014,
    0x02DC, 0x2122, 0x0161, 0x203A, 0x0153, 0x009D, 0x017E, 0x0178,
];

pub(crate) fn cp1252(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|&b| match b {
            0x80..=0x9F => char::from_u32(CP1252_80_9F[(b - 0x80) as usize] as u32).unwrap_or('\u{FFFD}'),
            _ => b as char,
        })
        .collect()
}

fn utf16le(bytes: &[u8], name: &str) -> CasResult<String> {
    if !bytes.len().is_multiple_of(2) {
        return Err(invalid(format!("{name}: odd UTF-16 byte length {}", bytes.len())));
    }
    let units: Vec<u16> = bytes.as_chunks::<2>().0.iter().map(|&c| u16::from_le_bytes(c)).collect();
    Ok(String::from_utf16_lossy(&units))
}

fn time_len(scale: u8) -> CasResult<usize> {
    match scale {
        0..=2 => Ok(3),
        3..=4 => Ok(4),
        5..=7 => Ok(5),
        _ => Err(invalid(format!("invalid time scale {scale}"))),
    }
}

fn time_ticks(b: &[u8], scale: u8) -> i64 {
    let mut le = [0u8; 8];
    le[..b.len()].copy_from_slice(b);
    let units = u64::from_le_bytes(le);
    (units * 10u64.pow(7 - scale as u32)) as i64
}

fn date_days(b: &[u8]) -> i32 {
    (u32::from_le_bytes([b[0], b[1], b[2], 0]) as i64 - DAYS_0001_TO_1970) as i32
}

fn decode_decimal(precision: u8, scale: u8, bytes: &[u8]) -> CasResult<SqlValue> {
    if precision == 0 || precision > 38 || scale > precision {
        return Err(invalid(format!("decimal: invalid precision/scale ({precision},{scale})")));
    }
    let n = match precision {
        1..=9 => 5,
        10..=19 => 9,
        20..=28 => 13,
        _ => 17,
    };
    exact(bytes, n, "decimal")?;
    let mut mag = [0u8; 16];
    mag[..n - 1].copy_from_slice(&bytes[1..]);
    let mag = u128::from_le_bytes(mag);
    if mag > i128::MAX as u128 {
        return Err(invalid("decimal: magnitude exceeds i128".into()));
    }
    // ponytail: sign byte 1 = positive, 0 = negative (as TDS); any non-zero read as positive.
    let value = if bytes[0] == 0 { -(mag as i128) } else { mag as i128 };
    Ok(SqlValue::Decimal { value, scale })
}

fn decode_xml(b: &[u8]) -> CasResult<SqlValue> {
    // ponytail: only textual XML (UTF-16LE, with/without BOM, or UTF-8); SQL Server's internal
    // binary XML format is returned as raw `Bytes`.
    if b.starts_with(&[0xFF, 0xFE]) {
        return Ok(SqlValue::String(utf16le(&b[2..], "xml")?));
    }
    if b.len() >= 2 && b.len().is_multiple_of(2) && b[0] == b'<' && b[1] == 0 {
        return Ok(SqlValue::String(utf16le(b, "xml")?));
    }
    let t = b.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(b);
    match std::str::from_utf8(t) {
        Ok(s) if s.trim_start().starts_with('<') => Ok(SqlValue::String(s.to_string())),
        _ => Ok(SqlValue::Bytes(b.to_vec())),
    }
}

/// Value of a `sql_variant`: base type, version (1), the properties of that type (precision and scale;
/// scale; maximum length and collation id; maximum length), then the value as in a column of the type.
pub fn decode_variant(b: &[u8]) -> Option<SqlValue> {
    let (&xtype, rest) = b.split_first()?;
    let rest = rest.strip_prefix(&[1])?;
    let props = match xtype {
        106 | 108 | 165 | 173 => 2,
        41..=43 => 1,
        167 | 175 | 231 | 239 => 6,
        _ => 0,
    };
    let (p, data) = rest.split_at_checked(props)?;
    match xtype {
        167 | 175 => codepage::decode(codepage::of_collation(u32::from_le_bytes(p[2..6].try_into().ok()?)), data).map(SqlValue::String),
        // the magnitude is stored without its high zero bytes, whatever the declared precision
        106 | 108 if (2..=17).contains(&data.len()) => {
            let mut full = [0u8; 17];
            full[..data.len()].copy_from_slice(data);
            decode_value(xtype, 38, p[1], &full).ok()
        }
        41..=43 => decode_value(xtype, 0, p[0], data).ok(),
        34 | 35 | 99 | 189 | 241 => None,
        _ => decode_value(xtype, 0, 0, data).ok(),
    }
}

/// Decodes one column value from its on-disk bytes. `precision`/`scale` apply to
/// decimal/numeric and the time types; `bytes` is the exact value payload (no length prefix).
pub fn decode_value(xtype: u8, precision: u8, scale: u8, bytes: &[u8]) -> CasResult<SqlValue> {
    match xtype {
        48 => {
            exact(bytes, 1, "tinyint")?;
            Ok(SqlValue::I8(bytes[0] as i8))
        }
        52 => {
            exact(bytes, 2, "smallint")?;
            Ok(SqlValue::I16(i16::from_le_bytes([bytes[0], bytes[1]])))
        }
        56 => {
            exact(bytes, 4, "int")?;
            Ok(SqlValue::I32(i32::from_le_bytes(bytes.try_into().unwrap())))
        }
        127 => {
            exact(bytes, 8, "bigint")?;
            Ok(SqlValue::I64(i64::from_le_bytes(bytes.try_into().unwrap())))
        }
        104 => {
            exact(bytes, 1, "bit")?;
            Ok(SqlValue::Bool(bytes[0] != 0))
        }
        62 => {
            exact(bytes, 8, "float")?;
            Ok(SqlValue::F64(f64::from_le_bytes(bytes.try_into().unwrap())))
        }
        59 => {
            exact(bytes, 4, "real")?;
            Ok(SqlValue::F32(f32::from_le_bytes(bytes.try_into().unwrap())))
        }
        106 | 108 => decode_decimal(precision, scale, bytes),
        // ponytail: on-disk money is a plain little-endian i64 (TDS sends hi/lo dwords instead).
        60 => {
            exact(bytes, 8, "money")?;
            Ok(SqlValue::Decimal { value: i64::from_le_bytes(bytes.try_into().unwrap()) as i128, scale: 4 })
        }
        122 => {
            exact(bytes, 4, "smallmoney")?;
            Ok(SqlValue::Decimal { value: i32::from_le_bytes(bytes.try_into().unwrap()) as i128, scale: 4 })
        }
        // on disk: time first (1/300 s ticks), then days since 1900-01-01.
        61 => {
            exact(bytes, 8, "datetime")?;
            let ticks = u32::from_le_bytes(bytes[0..4].try_into().unwrap()) as i64;
            let days = i32::from_le_bytes(bytes[4..8].try_into().unwrap()) as i64;
            let frac = ((ticks * 10 + 1) / 3) * 10_000;
            Ok(SqlValue::DateTime((days - DAYS_1900_TO_1970) * TICKS_PER_DAY + frac))
        }
        58 => {
            exact(bytes, 4, "smalldatetime")?;
            let minutes = u16::from_le_bytes([bytes[0], bytes[1]]) as i64;
            let days = u16::from_le_bytes([bytes[2], bytes[3]]) as i64;
            Ok(SqlValue::DateTime((days - DAYS_1900_TO_1970) * TICKS_PER_DAY + minutes * 600_000_000))
        }
        40 => {
            exact(bytes, 3, "date")?;
            Ok(SqlValue::Date(date_days(bytes)))
        }
        41 => {
            exact(bytes, time_len(scale)?, "time")?;
            Ok(SqlValue::Time(time_ticks(bytes, scale)))
        }
        42 => {
            let tl = time_len(scale)?;
            exact(bytes, tl + 3, "datetime2")?;
            let days = date_days(&bytes[tl..]) as i64;
            Ok(SqlValue::DateTime(days * TICKS_PER_DAY + time_ticks(&bytes[..tl], scale)))
        }
        43 => {
            let tl = time_len(scale)?;
            exact(bytes, tl + 5, "datetimeoffset")?;
            let days = date_days(&bytes[tl..tl + 3]) as i64;
            let tz = i16::from_le_bytes([bytes[tl + 3], bytes[tl + 4]]) as i32;
            Ok(SqlValue::DateTimeOffset(days * TICKS_PER_DAY + time_ticks(&bytes[..tl], scale), tz * 60))
        }
        36 => {
            exact(bytes, 16, "uniqueidentifier")?;
            Ok(SqlValue::Guid(guid_swap(bytes.try_into().unwrap())))
        }
        167 | 175 | 35 => Ok(SqlValue::String(cp1252(bytes))),
        231 | 239 | 99 => Ok(SqlValue::String(utf16le(bytes, "nchar")?)),
        165 | 173 | 34 | 189 => Ok(SqlValue::Bytes(bytes.to_vec())),
        241 => decode_xml(bytes),
        other => Err(invalid(format!("unsupported xtype {other}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dec(value: i128, scale: u8) -> SqlValue {
        SqlValue::Decimal { value, scale }
    }

    #[test]
    fn mdf_types_names() {
        assert_eq!(type_name(56, 4, 10, 0).as_deref(), Some("int"));
        assert_eq!(type_name(231, 100, 0, 0).as_deref(), Some("nvarchar(50)"));
        assert_eq!(type_name(231, -1, 0, 0).as_deref(), Some("nvarchar(max)"));
        assert_eq!(type_name(239, 20, 0, 0).as_deref(), Some("nchar(10)"));
        assert_eq!(type_name(167, 30, 0, 0).as_deref(), Some("varchar(30)"));
        assert_eq!(type_name(175, 8, 0, 0).as_deref(), Some("char(8)"));
        assert_eq!(type_name(165, -1, 0, 0).as_deref(), Some("varbinary(max)"));
        assert_eq!(type_name(173, 8, 0, 0).as_deref(), Some("binary(8)"));
        assert_eq!(type_name(106, 9, 18, 2).as_deref(), Some("decimal(18,2)"));
        assert_eq!(type_name(108, 5, 9, 0).as_deref(), Some("numeric(9,0)"));
        assert_eq!(type_name(41, 5, 16, 7).as_deref(), Some("time(7)"));
        assert_eq!(type_name(42, 8, 27, 7).as_deref(), Some("datetime2(7)"));
        assert_eq!(type_name(43, 10, 34, 3).as_deref(), Some("datetimeoffset(3)"));
        for (x, n) in [
            (34, "image"), (35, "text"), (36, "uniqueidentifier"), (40, "date"), (48, "tinyint"),
            (52, "smallint"), (58, "smalldatetime"), (59, "real"), (60, "money"), (61, "datetime"),
            (62, "float"), (99, "ntext"), (104, "bit"), (122, "smallmoney"), (127, "bigint"),
            (189, "timestamp"), (241, "xml"),
        ] {
            assert_eq!(type_name(x, 0, 0, 0).as_deref(), Some(n));
        }
        assert_eq!(type_name(98, 0, 0, 0).as_deref(), Some("sql_variant"));
        assert_eq!(type_name(240, 0, 0, 0), None);
        assert_eq!(type_name(0, 0, 0, 0), None);
    }

    #[test]
    fn mdf_types_integers_bit() {
        assert_eq!(decode_value(48, 0, 0, &[255]).unwrap(), SqlValue::I8(-1));
        assert_eq!(decode_value(52, 0, 0, &(-2i16).to_le_bytes()).unwrap(), SqlValue::I16(-2));
        assert_eq!(decode_value(56, 0, 0, &123_456i32.to_le_bytes()).unwrap(), SqlValue::I32(123_456));
        assert_eq!(decode_value(127, 0, 0, &i64::MIN.to_le_bytes()).unwrap(), SqlValue::I64(i64::MIN));
        assert_eq!(decode_value(104, 0, 0, &[1]).unwrap(), SqlValue::Bool(true));
        assert_eq!(decode_value(104, 0, 0, &[0]).unwrap(), SqlValue::Bool(false));
        assert!(decode_value(56, 0, 0, &[1, 2, 3]).is_err());
        assert!(decode_value(127, 0, 0, &[]).is_err());
    }

    #[test]
    fn mdf_types_floats() {
        assert_eq!(decode_value(62, 53, 0, &1.5f64.to_le_bytes()).unwrap(), SqlValue::F64(1.5));
        assert_eq!(decode_value(59, 24, 0, &(-2.25f32).to_le_bytes()).unwrap(), SqlValue::F32(-2.25));
        assert!(decode_value(62, 53, 0, &[0; 4]).is_err());
    }

    #[test]
    fn mdf_types_decimal() {
        // decimal(9,2) 123.45 -> 12345 = 0x3039
        assert_eq!(decode_value(106, 9, 2, &[1, 0x39, 0x30, 0, 0]).unwrap(), dec(12345, 2));
        assert_eq!(decode_value(108, 9, 2, &[0, 0x39, 0x30, 0, 0]).unwrap(), dec(-12345, 2));
        let mut b9 = vec![1u8];
        b9.extend_from_slice(&9_999_999_999_999_999_999u64.to_le_bytes());
        assert_eq!(decode_value(106, 19, 0, &b9).unwrap(), dec(9_999_999_999_999_999_999, 0));
        let mut b13 = vec![0u8];
        b13.extend_from_slice(&(10u128.pow(27)).to_le_bytes()[..12]);
        assert_eq!(decode_value(106, 28, 4, &b13).unwrap(), dec(-(10i128.pow(27)), 4));
        let mut b17 = vec![1u8];
        b17.extend_from_slice(&(10u128.pow(37)).to_le_bytes());
        assert_eq!(decode_value(106, 38, 0, &b17).unwrap(), dec(10i128.pow(37), 0));
        assert!(decode_value(106, 9, 2, &[1, 0, 0]).is_err());
        assert!(decode_value(106, 0, 0, &[1, 0, 0, 0, 0]).is_err());
        assert!(decode_value(106, 9, 10, &[1, 0, 0, 0, 0]).is_err());
    }

    #[test]
    fn mdf_types_money() {
        assert_eq!(decode_value(60, 19, 4, &1_000_000i64.to_le_bytes()).unwrap(), dec(1_000_000, 4));
        assert_eq!(decode_value(60, 19, 4, &(-1i64).to_le_bytes()).unwrap(), dec(-1, 4));
        assert_eq!(decode_value(122, 10, 4, &(-5_000i32).to_le_bytes()).unwrap(), dec(-5_000, 4));
        assert!(decode_value(122, 10, 4, &[0; 8]).is_err());
    }

    #[test]
    fn mdf_types_datetime_smalldatetime() {
        let mut epoch = vec![0u8; 4];
        epoch.extend_from_slice(&25_567i32.to_le_bytes());
        assert_eq!(decode_value(61, 23, 3, &epoch).unwrap(), SqlValue::DateTime(0));
        // 1900-01-01 00:00:00.123 (ticks 37 -> .123), day 0
        let mut d = 37u32.to_le_bytes().to_vec();
        d.extend_from_slice(&0i32.to_le_bytes());
        assert_eq!(
            decode_value(61, 23, 3, &d).unwrap(),
            SqlValue::DateTime(-25_567 * TICKS_PER_DAY + 1_230_000)
        );
        // smalldatetime 1970-01-01 01:30
        let mut s = 90u16.to_le_bytes().to_vec();
        s.extend_from_slice(&25_567u16.to_le_bytes());
        assert_eq!(decode_value(58, 16, 0, &s).unwrap(), SqlValue::DateTime(90 * 600_000_000));
        assert!(decode_value(61, 23, 3, &[0; 4]).is_err());
        assert!(decode_value(58, 16, 0, &[0; 8]).is_err());
    }

    #[test]
    fn mdf_types_date_time_family() {
        // date 1970-01-01 = day 719162 = 0x0AF93A
        assert_eq!(decode_value(40, 10, 0, &[0x3A, 0xF9, 0x0A]).unwrap(), SqlValue::Date(0));
        assert_eq!(decode_value(40, 10, 0, &[1, 0, 0]).unwrap(), SqlValue::Date(-719_161));
        // time(0) 00:01:01, time(7) 00:00:01, time(3) 1.5 s, time(5)
        assert_eq!(decode_value(41, 8, 0, &[61, 0, 0]).unwrap(), SqlValue::Time(610_000_000));
        assert_eq!(decode_value(41, 16, 7, &[0x80, 0x96, 0x98, 0, 0]).unwrap(), SqlValue::Time(10_000_000));
        assert_eq!(decode_value(41, 12, 3, &1500u32.to_le_bytes()).unwrap(), SqlValue::Time(15_000_000));
        assert_eq!(decode_value(41, 14, 5, &[0x10, 0x27, 0, 0, 0]).unwrap(), SqlValue::Time(1_000_000));
        assert!(decode_value(41, 16, 7, &[0; 3]).is_err());
        assert!(decode_value(41, 16, 8, &[0; 5]).is_err());
        // datetime2(0) epoch and datetime2(3) epoch + 1.5 s
        assert_eq!(decode_value(42, 19, 0, &[0, 0, 0, 0x3A, 0xF9, 0x0A]).unwrap(), SqlValue::DateTime(0));
        let mut d2 = 1500u32.to_le_bytes().to_vec();
        d2.extend_from_slice(&[0x3A, 0xF9, 0x0A]);
        assert_eq!(decode_value(42, 23, 3, &d2).unwrap(), SqlValue::DateTime(15_000_000));
        let mut d7 = vec![0x80, 0x96, 0x98, 0, 0];
        d7.extend_from_slice(&[0x3A, 0xF9, 0x0A]);
        assert_eq!(decode_value(42, 27, 7, &d7).unwrap(), SqlValue::DateTime(10_000_000));
        assert!(decode_value(42, 19, 0, &[0; 5]).is_err());
        // datetimeoffset(0) epoch with -03:00
        let mut o = vec![0, 0, 0, 0x3A, 0xF9, 0x0A];
        o.extend_from_slice(&(-180i16).to_le_bytes());
        assert_eq!(decode_value(43, 26, 0, &o).unwrap(), SqlValue::DateTimeOffset(0, -10_800));
        assert!(decode_value(43, 26, 0, &o[..7]).is_err());
    }

    #[test]
    fn mdf_types_guid() {
        let disk = [
            0x33, 0x22, 0x11, 0x00, 0x55, 0x44, 0x77, 0x66, 0x88, 0x99, 0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF,
        ];
        let canon = [
            0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF,
        ];
        assert_eq!(decode_value(36, 0, 0, &disk).unwrap(), SqlValue::Guid(canon));
        assert!(decode_value(36, 0, 0, &disk[..15]).is_err());
    }

    #[test]
    fn mdf_types_char_cp1252() {
        assert_eq!(decode_value(167, 0, 0, b"abc").unwrap(), SqlValue::String("abc".into()));
        assert_eq!(decode_value(167, 0, 0, b"").unwrap(), SqlValue::String(String::new()));
        assert_eq!(
            decode_value(175, 0, 0, &[0x80, 0x41, 0xE9, 0x99, 0x20]).unwrap(),
            SqlValue::String("€Aé™ ".into())
        );
        assert_eq!(
            decode_value(35, 0, 0, &[0x93, b'x', 0x94, 0x96, 0xFF]).unwrap(),
            SqlValue::String("“x”–ÿ".into())
        );
        assert_eq!(cp1252(&[0x81, 0x8D, 0x8F, 0x90, 0x9D]), "\u{81}\u{8D}\u{8F}\u{90}\u{9D}");
        // every 0x80..=0x9F maps to a distinct char; 0xA0..=0xFF is Latin-1
        let all: Vec<u8> = (0x80..=0x9F).collect();
        assert_eq!(cp1252(&all).chars().count(), 32);
        assert_eq!(cp1252(&[0xA0, 0xFF]), "\u{A0}ÿ");
    }

    #[test]
    fn mdf_types_nchar_utf16() {
        let b: Vec<u8> = "aé€😀".encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
        assert_eq!(decode_value(231, 0, 0, &b).unwrap(), SqlValue::String("aé€😀".into()));
        assert_eq!(decode_value(239, 0, 0, &b).unwrap(), SqlValue::String("aé€😀".into()));
        assert_eq!(decode_value(99, 0, 0, &b).unwrap(), SqlValue::String("aé€😀".into()));
        assert_eq!(decode_value(231, 0, 0, &[]).unwrap(), SqlValue::String(String::new()));
        assert!(decode_value(231, 0, 0, &[0x61, 0x00, 0x62]).is_err());
    }

    #[test]
    fn mdf_types_binary_family() {
        for x in [165u8, 173, 34, 189] {
            assert_eq!(decode_value(x, 0, 0, &[1, 2, 3]).unwrap(), SqlValue::Bytes(vec![1, 2, 3]));
            assert_eq!(decode_value(x, 0, 0, &[]).unwrap(), SqlValue::Bytes(vec![]));
        }
    }

    #[test]
    fn mdf_types_xml() {
        let utf16 = |s: &str| -> Vec<u8> { s.encode_utf16().flat_map(|u| u.to_le_bytes()).collect() };
        let mut bom = vec![0xFF, 0xFE];
        bom.extend(utf16("<a>é</a>"));
        assert_eq!(decode_value(241, 0, 0, &bom).unwrap(), SqlValue::String("<a>é</a>".into()));
        assert_eq!(decode_value(241, 0, 0, &utf16("<a/>")).unwrap(), SqlValue::String("<a/>".into()));
        assert_eq!(decode_value(241, 0, 0, b"<a/>").unwrap(), SqlValue::String("<a/>".into()));
        let bin = vec![0xDF, 0xFF, 0x00, 0x01];
        assert_eq!(decode_value(241, 0, 0, &bin).unwrap(), SqlValue::Bytes(bin));
    }

    /// Bytes captured from data pages and `sysseobjvalues` of SQL Server 2019.
    #[test]
    fn mdf_types_variant() {
        assert_eq!(decode_variant(&[0xA7, 1, 0x0A, 0, 8, 0xD0, 0, 0, b'a', b'b', b'c']), Some(SqlValue::String("abc".into())));
        assert_eq!(decode_variant(&[0x6A, 1, 9, 2, 1, 0x7D, 0, 0, 0]), Some(dec(125, 2)));
        // decimal(20,6): 13 bytes in a column of the type
        assert_eq!(decode_variant(&[0x6A, 1, 20, 6, 0, 0x15, 0xCD, 0x5B, 0x07]), Some(dec(-123_456_789, 6)));
        assert_eq!(decode_variant(&[0x6A, 1, 20, 6]), None);
        assert_eq!(decode_variant(&[0x68, 1, 1]), Some(SqlValue::Bool(true)));
        assert_eq!(decode_variant(&[0x38, 1, 5, 0, 0, 0]), Some(SqlValue::I32(5)));
        assert_eq!(decode_variant(&[0x38, 2, 5, 0, 0, 0]), None);
        assert_eq!(decode_variant(&[0xA7, 1, 0x0A]), None);
        assert_eq!(decode_variant(&[]), None);
    }

    #[test]
    fn mdf_types_unknown_xtype() {
        assert!(decode_value(98, 0, 0, &[0; 4]).is_err());
        assert!(decode_value(0, 0, 0, &[]).is_err());
    }
}
