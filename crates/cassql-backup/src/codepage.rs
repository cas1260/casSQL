//! Code page of a SQL Server collation and decoding of `char`/`varchar`/`text` bytes.

/// Code page of a collation id as stored in `syscolpars` (`sys.syscolumns.collationid`).
///
/// Bit 0x80 marks the UTF-8 collations; the top byte is the sort id of a `SQL_` collation and
/// the low 7 bits identify the locale of a Windows collation. Rule and tables come from the 5030
/// collations that accept `varchar` on SQL Server 2019 and 2025, compared with
/// `COLLATIONPROPERTY(name, 'CodePage')`: no mismatch.
/// ponytail: an id outside those tables is read as 1252; add it here when a newer server brings one.
pub fn of_collation(id: u32) -> u16 {
    if id & 0x80 != 0 {
        return 65001;
    }
    match id >> 24 {
        0 => match id & 0x7F {
            25 => 874,
            16 | 43 | 48 | 72 | 73 => 932,
            36 | 46 | 49 | 50 | 67 | 68 => 936,
            17 | 64 => 949,
            3 | 47 | 51 | 52 | 62 | 65 | 66 | 69 | 70 => 950,
            4 | 13 | 19 | 20 | 22 | 23 | 24 | 28 | 42 | 76 | 78 | 88 => 1250,
            6 | 21 | 27 | 55 | 57 | 58 | 77 | 79 | 84 | 100 => 1251,
            7 => 1253,
            26 | 56 | 99 => 1254,
            12 => 1255,
            1 | 2 | 37 | 80 | 81 => 1256,
            29..=31 => 1257,
            32 => 1258,
            _ => 1252,
        },
        30..=34 => 437,
        40..=44 | 49 | 55..=61 => 850,
        81..=96 => 1250,
        105..=108 => 1251,
        113 | 114 | 120 | 122 | 124 => 1253,
        129 | 130 => 1254,
        137 | 138 => 1255,
        145 | 146 => 1256,
        153..=160 => 1257,
        _ => 1252,
    }
}

/// Text of `bytes` in `code_page`, or `None` when this platform cannot decode that code page.
/// ponytail: only 1252 and UTF-8 are decoded here; other code pages go through the operating
/// system (Windows). Elsewhere their non-ASCII values are refused, so the caller imports NULL and
/// reports the count: embed the tables (or `encoding_rs`) if that matters off Windows.
pub fn decode(code_page: u16, bytes: &[u8]) -> Option<String> {
    match code_page {
        1252 => Some(crate::mdf_types::cp1252(bytes)),
        65001 => Some(String::from_utf8_lossy(bytes).into_owned()),
        // every Windows code page keeps ASCII in 0x00..=0x7F
        _ if bytes.is_ascii() => Some(String::from_utf8_lossy(bytes).into_owned()),
        _ => os_decode(code_page, bytes),
    }
}

#[cfg(windows)]
fn os_decode(code_page: u16, bytes: &[u8]) -> Option<String> {
    use windows_sys::Win32::Globalization::MultiByteToWideChar;
    let len = i32::try_from(bytes.len()).ok()?;
    // SAFETY: `bytes` is valid for `len` bytes; a null output with size 0 only measures.
    let n = unsafe { MultiByteToWideChar(code_page as u32, 0, bytes.as_ptr(), len, std::ptr::null_mut(), 0) };
    if n <= 0 {
        return None;
    }
    let mut wide = vec![0u16; n as usize];
    // SAFETY: `wide` holds exactly the `n` UTF-16 units measured above.
    let n = unsafe { MultiByteToWideChar(code_page as u32, 0, bytes.as_ptr(), len, wide.as_mut_ptr(), n) };
    (n > 0).then(|| String::from_utf16_lossy(&wide[..n as usize]))
}

#[cfg(not(windows))]
fn os_decode(_code_page: u16, _bytes: &[u8]) -> Option<String> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Ids and code pages read from `sys.syscolumns` / `COLLATIONPROPERTY` of a real SQL Server.
    #[test]
    fn collation_ids_map_to_the_code_page_sql_server_reports() {
        for (id, cp) in [
            (0x3400d008u32, 1252u16), // SQL_Latin1_General_CP1_CI_AS
            (0x2c00f008, 850),        // SQL_Latin1_General_CP850_CI_AI
            (0x2000d008, 437),        // SQL_Latin1_General_CP437_CI_AS
            (0x0000d008, 1252),       // Latin1_General_CI_AS
            (0x0004d188, 65001),      // Latin1_General_100_CI_AS_SC_UTF8
            (0x0000d013, 1250),       // Polish_CI_AS
            (0x0000d015, 1251),       // Cyrillic_General_CI_AS
            (0x0000d010, 932),        // Japanese_CI_AS
            (0x0000d007, 1253),       // Greek_CI_AS
            (0x0000d028, 1252),       // Modern_Spanish_CI_AS
        ] {
            assert_eq!(of_collation(id), cp, "{id:#010x}");
        }
    }

    #[test]
    fn decodes_1252_utf8_and_ascii_everywhere() {
        assert_eq!(decode(1252, &[0x80, b'A', 0xE9]).as_deref(), Some("€Aé"));
        assert_eq!(decode(65001, "São Paulo €".as_bytes()).as_deref(), Some("São Paulo €"));
        assert_eq!(decode(932, b"ascii").as_deref(), Some("ascii"));
        assert_eq!(decode(1250, b"").as_deref(), Some(""));
    }

    /// `Polish_CI_AS` value of the real fixture: bytes `A3 6F 64 9F`.
    #[cfg(windows)]
    #[test]
    fn other_code_pages_go_through_the_operating_system() {
        assert_eq!(decode(1250, &[0xA3, 0x6F, 0x64, 0x9F]).as_deref(), Some("Łodź"));
    }
}
