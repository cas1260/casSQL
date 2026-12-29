use cassql_core::{CasError, CasResult};
use chrono::{FixedOffset, TimeZone};
use uuid::Uuid;

use crate::datetime::{
    apply_time_scale, days_to_naive_date, dto_to_fixed_datetime, fixed_datetime_to_dto,
    format_date, format_datetime, format_datetime_with_style, format_datetimeoffset, format_time,
    ticks_to_naive_datetime, naive_date_to_days, naive_datetime_to_ticks, naive_time_to_ticks,
    parse_date, parse_datetime, parse_datetime_with_style, parse_datetimeoffset, parse_time,
    to_smalldatetime, validate_datetime_range,
};
use crate::decimal::{format_decimal, overflow_error};
use crate::{SqlType, SqlValue};

/// Returns the SQL Server data type precedence rank (higher value = higher precedence).
pub fn type_precedence(ty: &SqlType) -> u8 {
    match ty {
        SqlType::ClrUdt(_) => 120,
        SqlType::Json => 110,
        SqlType::SqlVariant => 100,
        SqlType::Xml => 95,
        SqlType::DateTimeOffset { .. } => 90,
        SqlType::DateTime2 { .. } => 85,
        SqlType::DateTime => 80,
        SqlType::SmallDateTime => 75,
        SqlType::Date => 70,
        SqlType::Time { .. } => 65,
        SqlType::Float { .. } => 60,
        SqlType::Real => 55,
        SqlType::Decimal { .. } | SqlType::Numeric { .. } => 50,
        SqlType::Money => 45,
        SqlType::SmallMoney => 40,
        SqlType::BigInt => 35,
        SqlType::Int => 30,
        SqlType::SmallInt => 25,
        SqlType::TinyInt => 20,
        SqlType::Bit => 15,
        SqlType::UniqueIdentifier => 12,
        SqlType::NVarChar { .. } => 10,
        SqlType::NChar { .. } => 9,
        SqlType::VarChar { .. } => 8,
        SqlType::Char { .. } => 7,
        SqlType::Vector { .. } => 6,
        SqlType::VarBinary { .. } => 5,
        SqlType::Binary { .. } => 4,
        SqlType::RowVersion => 3,
    }
}

/// Returns whichever of the two types has higher SQL Server precedence.
pub fn higher_precedence(a: &SqlType, b: &SqlType) -> SqlType {
    if type_precedence(a) >= type_precedence(b) {
        a.clone()
    } else {
        b.clone()
    }
}

/// SQL Server `CAST(expr AS target)`.
pub fn cast(val: &SqlValue, target: &SqlType) -> CasResult<SqlValue> {
    convert(val, target, None)
}

/// SQL Server `TRY_CAST(expr AS target)` — returns `SqlValue::Null` on conversion error.
pub fn try_cast(val: &SqlValue, target: &SqlType) -> SqlValue {
    cast(val, target).unwrap_or(SqlValue::Null)
}

/// SQL Server `TRY_CONVERT(target, expr [, style])` — returns `SqlValue::Null` on conversion error.
pub fn try_convert(val: &SqlValue, target: &SqlType, style: Option<i32>) -> SqlValue {
    convert(val, target, style).unwrap_or(SqlValue::Null)
}

/// SQL Server `CONVERT(target, expr [, style])`.
pub fn convert(val: &SqlValue, target: &SqlType, style: Option<i32>) -> CasResult<SqlValue> {
    convert_collated(val, target, style, false)
}

pub fn convert_collated(val: &SqlValue, target: &SqlType, style: Option<i32>, utf8: bool) -> CasResult<SqlValue> {
    if val.is_null() {
        return Ok(SqlValue::Null);
    }
    let legacy = cassql_core::det::is_active() && !cassql_core::det::is_raft_sql_v2();
    let utf8 = utf8 && !legacy;

    match target {
        SqlType::ClrUdt(_) => Err(CasError::Sql { number: 206, message: "A conversão para tipo definido em C# exige o auxiliar CLR.".into() }),
        SqlType::SqlVariant => Ok(val.clone()),
        SqlType::Bit => convert_to_bit(val),
        SqlType::TinyInt => convert_to_tinyint(val),
        SqlType::SmallInt => convert_to_smallint(val),
        SqlType::Int => convert_to_int(val),
        SqlType::BigInt => convert_to_bigint(val),
        SqlType::Real => convert_to_real(val),
        SqlType::Float { .. } => convert_to_float(val),
        SqlType::Decimal { precision, scale } | SqlType::Numeric { precision, scale } => {
            let dec = val.to_decimal()?;
            let rescaled = dec.rescale(*precision, *scale)?;
            Ok(rescaled.to_sql_value())
        }
        SqlType::Money => {
            let dec = money_operand(val)?;
            let m = dec.to_money()?;
            Ok(m.to_sql_value())
        }
        SqlType::SmallMoney => {
            let dec = money_operand(val)?;
            let sm = dec.to_smallmoney()?;
            Ok(sm.to_sql_value())
        }
        SqlType::Char { len } | SqlType::NChar { len } => {
            let unicode = matches!(target, SqlType::NChar { .. });
            let mut s = match val {
                SqlValue::Bytes(b) if unicode && style.unwrap_or(0) == 0 => utf16_text(b),
                _ => convert_to_string(val, style)?,
            };
            if !unicode && !utf8 {
                s = to_cp1252_repr(s);
            }
            Ok(SqlValue::String(fit_fixed_char(s, *len, unicode, !unicode && utf8)))
        }
        SqlType::VarChar { max } | SqlType::NVarChar { max } => {
            let unicode = matches!(target, SqlType::NVarChar { .. });
            let mut s = match val {
                SqlValue::Bytes(b) if unicode && style.unwrap_or(0) == 0 => utf16_text(b),
                _ => convert_to_string(val, style)?,
            };
            if !unicode && !utf8 {
                s = to_cp1252_repr(s);
            }
            Ok(SqlValue::String(fit_varchar_to(s, *max, unicode, !unicode && utf8, matches!(val, SqlValue::I8(_) | SqlValue::I16(_) | SqlValue::I32(_) | SqlValue::I64(_) | SqlValue::Decimal { .. } | SqlValue::F32(_) | SqlValue::F64(_)))))
        }
        SqlType::Binary { len } => {
            let mut b = convert_to_bytes(val, style)?;
            if !legacy && is_binary_integer(val) {
                let mut result = vec![0; *len];
                let n = b.len().min(*len);
                result[*len - n..].copy_from_slice(&b[b.len() - n..]);
                return Ok(SqlValue::Bytes(result));
            }
            b.resize(*len, 0);
            Ok(SqlValue::Bytes(b))
        }
        SqlType::VarBinary { max } => {
            let mut b = convert_to_bytes(val, style)?;
            if let Some(m) = max {
                if b.len() > *m {
                    if !legacy && is_binary_integer(val) {
                        return Ok(SqlValue::Bytes(b.split_off(b.len() - *m)));
                    }
                    b.truncate(*m);
                }
            }
            Ok(SqlValue::Bytes(b))
        }
        SqlType::RowVersion => {
            let mut b = convert_to_bytes(val, style)?;
            b.resize(8, 0);
            Ok(SqlValue::Bytes(b))
        }
        SqlType::Date => convert_to_date(val, style),
        SqlType::Time { scale } => convert_to_time(val, *scale),
        SqlType::DateTime => convert_to_datetime(val, style),
        SqlType::SmallDateTime => convert_to_smalldatetime(val, style),
        SqlType::DateTime2 { scale } => convert_to_datetime2(val, *scale, style),
        SqlType::DateTimeOffset { scale } => convert_to_datetimeoffset(val, *scale, style),
        SqlType::UniqueIdentifier => convert_to_guid(val),
        SqlType::Xml => convert_to_xml(val),
        // json: o texto e validado por quem conhece o tipo declarado (INSERT/CAST/DECLARE no executor).
        SqlType::Json => Ok(SqlValue::String(convert_to_string(val, style)?)),
        SqlType::Vector { dims } => convert_to_vector(val, (*dims > 0).then_some(*dims as usize)),
    }
}

/// SQL Server `PARSE(string_value AS data_type [USING culture])`.
pub fn parse(text: &str, target: &SqlType, culture: Option<&str>) -> CasResult<SqlValue> {
    let culture_raw = culture.unwrap_or("en-US").trim();
    let culture_norm = culture_raw.to_ascii_lowercase();
    let trimmed = text.trim();

    match target {
        SqlType::Date
        | SqlType::DateTime
        | SqlType::DateTime2 { .. }
        | SqlType::SmallDateTime
        | SqlType::DateTimeOffset { .. } => {
            if let Some((sep, short_year)) = detect_non_iso_numeric_date(trimmed) {
                let day_first = is_day_first_culture(&culture_norm);
                let style = if day_first {
                    match sep {
                        '.' => Some(if short_year { 4 } else { 104 }),
                        '-' => Some(if short_year { 5 } else { 105 }),
                        '/' => Some(if short_year { 3 } else { 103 }),
                        _ => None,
                    }
                } else {
                    match sep {
                        '/' => Some(if short_year { 1 } else { 101 }),
                        '-' => Some(if short_year { 10 } else { 110 }),
                        _ => None,
                    }
                };
                return match style {
                    Some(st) => convert(&SqlValue::String(trimmed.to_string()), target, Some(st))
                        .map_err(|_| parse_error(trimmed, target, culture_raw)),
                    None => Err(parse_error(trimmed, target, culture_raw)),
                };
            }
            let normalized = normalize_localized_date(trimmed);
            convert(&SqlValue::String(normalized), target, None)
                .map_err(|_| parse_error(trimmed, target, culture_raw))
        }
        SqlType::Decimal { .. }
        | SqlType::Numeric { .. }
        | SqlType::Money
        | SqlType::SmallMoney
        | SqlType::Float { .. }
        | SqlType::Real
        | SqlType::BigInt
        | SqlType::Int
        | SqlType::SmallInt
        | SqlType::TinyInt => {
            let comma_decimal = is_comma_decimal_culture(&culture_norm);
            let normalized = normalize_culture_number(trimmed, comma_decimal)
                .ok_or_else(|| parse_error(trimmed, target, culture_raw))?;
            convert(&SqlValue::String(normalized), target, None)
                .map_err(|e| match e {
                    CasError::Sql { number: 8115, .. } => e,
                    _ => parse_error(trimmed, target, culture_raw),
                })
        }
        _ => convert(&SqlValue::String(trimmed.to_string()), target, None),
    }
}

/// SQL Server `TRY_PARSE(string_value AS data_type [USING culture])`.
pub fn try_parse(text: &str, target: &SqlType, culture: Option<&str>) -> SqlValue {
    parse(text, target, culture).unwrap_or(SqlValue::Null)
}

fn parse_error(text: &str, target: &SqlType, culture: &str) -> CasError {
    CasError::Sql {
        number: 9819,
        message: format!(
            "Error converting string value '{}' into data type {:?} using culture '{}'.",
            text, target, culture
        ),
    }
}

fn is_day_first_culture(culture: &str) -> bool {
    matches!(
        culture,
        "en-gb"
            | "en-au"
            | "en-nz"
            | "en-ie"
            | "en-za"
            | "en-in"
            | "de-de"
            | "de-at"
            | "de-ch"
            | "de"
            | "fr-fr"
            | "fr-be"
            | "fr-ch"
            | "fr"
            | "pt-br"
            | "pt-pt"
            | "pt"
            | "es-es"
            | "es-mx"
            | "es-ar"
            | "es-cl"
            | "es-co"
            | "es"
            | "it-it"
            | "it-ch"
            | "it"
            | "nl-nl"
            | "nl-be"
            | "nl"
            | "pl-pl"
            | "ru-ru"
            | "da-dk"
            | "nb-no"
            | "fi-fi"
            | "tr-tr"
            | "cs-cz"
            | "el-gr"
            | "ro-ro"
            | "vi-vn"
            | "id-id"
    )
}

fn is_comma_decimal_culture(culture: &str) -> bool {
    matches!(
        culture,
        "de-de"
            | "de-at"
            | "de"
            | "fr-fr"
            | "fr-be"
            | "fr-ca"
            | "fr"
            | "pt-br"
            | "pt-pt"
            | "pt"
            | "es-es"
            | "es-ar"
            | "es-cl"
            | "es-co"
            | "es"
            | "it-it"
            | "it"
            | "nl-nl"
            | "nl-be"
            | "nl"
            | "pl-pl"
            | "ru-ru"
            | "sv-se"
            | "da-dk"
            | "nb-no"
            | "fi-fi"
            | "tr-tr"
            | "cs-cz"
            | "el-gr"
            | "ro-ro"
            | "hu-hu"
            | "vi-vn"
            | "id-id"
    )
}

/// Detects a 3-part numeric date whose first component is NOT a 4-digit year (`a<sep>b<sep>c`),
/// returning `(separator, has_short_year)`.
fn detect_non_iso_numeric_date(s: &str) -> Option<(char, bool)> {
    let date_part = s.split(|c: char| c.is_whitespace() || c == 'T').next()?;
    let sep = ['/', '.', '-'].into_iter().find(|c| date_part.contains(*c))?;
    let parts: Vec<&str> = date_part.split(sep).collect();
    if parts.len() != 3
        || parts
            .iter()
            .any(|p| p.is_empty() || !p.chars().all(|c| c.is_ascii_digit()))
    {
        return None;
    }
    if parts[0].len() == 4 {
        return None;
    }
    Some((sep, parts[2].len() <= 2))
}

fn normalize_localized_date(s: &str) -> String {
    let mut work = s.trim();
    if let Some((before, after)) = work.split_once(',') {
        let low = before.trim().to_ascii_lowercase();
        let is_weekday = matches!(
            low.as_str(),
            "monday"
                | "tuesday"
                | "wednesday"
                | "thursday"
                | "friday"
                | "saturday"
                | "sunday"
                | "montag"
                | "dienstag"
                | "mittwoch"
                | "donnerstag"
                | "freitag"
                | "samstag"
                | "sonntag"
                | "segunda"
                | "segunda-feira"
                | "terça"
                | "terca"
                | "terça-feira"
                | "terca-feira"
                | "quarta"
                | "quarta-feira"
                | "quinta"
                | "quinta-feira"
                | "sexta"
                | "sexta-feira"
                | "sábado"
                | "sabado"
                | "domingo"
                | "lundi"
                | "mardi"
                | "mercredi"
                | "jeudi"
                | "vendredi"
                | "samedi"
                | "dimanche"
                | "lunes"
                | "martes"
                | "miércoles"
                | "miercoles"
                | "jueves"
                | "viernes"
                | "lunedì"
                | "martedì"
                | "mercoledì"
                | "giovedì"
                | "venerdì"
                | "sabato"
                | "domenica"
        );
        if is_weekday {
            work = after.trim();
        }
    }

    let mut changed = false;
    let mut tokens: Vec<String> = Vec::new();
    for raw_tok in work.split_whitespace() {
        let low = raw_tok.to_lowercase();
        if low == "de" {
            changed = true;
            continue;
        }
        let cleaned = low.trim_end_matches('.');
        if let Some(eng) = map_localized_month(cleaned) {
            changed = true;
            tokens.push(eng.to_string());
        } else if raw_tok.ends_with('.')
            && raw_tok[..raw_tok.len() - 1]
                .chars()
                .all(|c| c.is_ascii_digit())
            && !raw_tok[..raw_tok.len() - 1].is_empty()
        {
            changed = true;
            tokens.push(raw_tok[..raw_tok.len() - 1].to_string());
        } else {
            tokens.push(raw_tok.to_string());
        }
    }

    if changed {
        tokens.join(" ")
    } else {
        work.to_string()
    }
}

fn map_localized_month(token: &str) -> Option<&'static str> {
    match token {
        "janeiro" | "januar" | "janvier" | "enero" | "gennaio" => Some("Jan"),
        "fevereiro" | "fev" | "februar" | "février" | "fevrier" | "febrero" | "febbraio" => {
            Some("Feb")
        }
        "março" | "marco" | "märz" | "marz" | "mär" | "mars" | "marzo" => Some("Mar"),
        "abril" | "abr" | "avril" | "avr" | "aprile" => Some("Apr"),
        "maio" | "mai" | "mayo" | "maggio" | "mag" => Some("May"),
        "junho" | "juni" | "juin" | "junio" | "giugno" | "giu" => Some("Jun"),
        "julho" | "juli" | "juillet" | "juil" | "julio" | "luglio" | "lug" => Some("Jul"),
        "agosto" | "ago" | "août" | "aout" => Some("Aug"),
        "setembro" | "set" | "septembre" | "septiembre" | "settembre" => Some("Sep"),
        "outubro" | "out" | "oktober" | "okt" | "octobre" | "octubre" | "ottobre" | "ott" => {
            Some("Oct")
        }
        "novembro" | "novembre" | "noviembre" => Some("Nov"),
        "dezembro" | "dez" | "dezember" | "décembre" | "decembre" | "déc" | "diciembre"
        | "dic" | "dicembre" => Some("Dec"),
        _ => None,
    }
}

fn normalize_culture_number(s: &str, comma_decimal: bool) -> Option<String> {
    let mut work = s.trim();
    if work.is_empty() {
        return None;
    }

    let mut negative = false;
    let mut sign_seen = false;

    // Accounting format: "(1.234,56)" or "($1,234.56)"
    if let Some(inner) = work.strip_prefix('(').and_then(|r| r.strip_suffix(')')) {
        negative = true;
        sign_seen = true;
        work = inner.trim();
    }

    // Remove all whitespace (regular spaces, NBSP \u{00A0}, narrow NBSP \u{202F})
    let compact: String = work.chars().filter(|c| !c.is_whitespace()).collect();
    let mut rest = compact.as_str();

    // Leading sign before currency (e.g. "-R$1.234,56" or "-$1,234.56")
    if let Some(r) = rest.strip_prefix('-') {
        if sign_seen {
            return None;
        }
        negative = true;
        sign_seen = true;
        rest = r;
    } else if let Some(r) = rest.strip_prefix('+') {
        if sign_seen {
            return None;
        }
        sign_seen = true;
        rest = r;
    }

    // Strip leading currency prefix/symbol
    for cur in [
        "R$", "US$", "CA$", "AU$", "NZ$", "HK$", "BRL", "USD", "EUR", "GBP", "CHF", "JPY", "€",
        "£", "$", "¥",
    ] {
        if let Some(r) = rest.strip_prefix(cur) {
            rest = r;
            break;
        }
    }

    // Leading sign after currency (e.g. "R$-1.234,56")
    if let Some(r) = rest.strip_prefix('-') {
        if sign_seen {
            return None;
        }
        negative = true;
        sign_seen = true;
        rest = r;
    } else if let Some(r) = rest.strip_prefix('+') {
        if sign_seen {
            return None;
        }
        sign_seen = true;
        rest = r;
    }

    // Strip trailing currency symbol/code (e.g. "1.234,56€" or "1.234,56 EUR")
    for cur in ["BRL", "USD", "EUR", "GBP", "CHF", "JPY", "€", "£", "$", "¥"] {
        if let Some(r) = rest.strip_suffix(cur) {
            rest = r;
            break;
        }
    }

    // Trailing sign (e.g. "1.234,56-")
    if let Some(r) = rest.strip_suffix('-') {
        if sign_seen {
            return None;
        }
        negative = true;
        rest = r;
    } else if let Some(r) = rest.strip_suffix('+') {
        if sign_seen {
            return None;
        }
        rest = r;
    }

    if rest.is_empty() {
        return None;
    }

    let normalized_body = if comma_decimal {
        let comma_count = rest.chars().filter(|&c| c == ',').count();
        if comma_count > 1 {
            return None;
        }
        if let Some(comma_idx) = rest.find(',') {
            // Thousands separator '.' cannot appear after decimal separator ','
            if rest[comma_idx + 1..].contains('.') {
                return None;
            }
        }
        rest.replace('.', "").replace(',', ".")
    } else {
        let dot_count = rest.chars().filter(|&c| c == '.').count();
        if dot_count > 1 {
            return None;
        }
        if let Some(dot_idx) = rest.find('.') {
            // Thousands separator ',' cannot appear after decimal separator '.'
            if rest[dot_idx + 1..].contains(',') {
                return None;
            }
        }
        rest.replace(',', "")
    };

    if negative {
        Some(format!("-{}", normalized_body))
    } else {
        Some(normalized_body)
    }
}

/// Comprimento de texto Unicode no SQL Server, sem decodificar ASCII.
pub fn utf16_len(s: &str) -> usize {
    if s.is_ascii() { s.len() } else { s.encode_utf16().count() }
}

/// Prefixo que cabe no limite UTF-16, sempre em uma fronteira válida de UTF-8.
pub fn utf16_prefix(s: &str, limit: usize) -> &str {
    if s.len() <= limit { return s; }
    &s[..text_prefix(s, limit, true, false).0]
}

/// Posição do corte em bytes e unidades ainda livres no tamanho declarado.
fn text_prefix(s: &str, limit: usize, unicode: bool, utf8: bool) -> (usize, usize) {
    let end = s.len().min(limit);
    if s.as_bytes()[..end].is_ascii() { return (end, limit - end); }
    let mut remaining = limit;
    for (index, ch) in s.char_indices() {
        let width = if unicode { ch.len_utf16() } else if utf8 { ch.len_utf8() } else { 1 };
        if width > remaining { return (index, remaining); }
        remaining -= width;
    }
    (s.len(), remaining)
}

fn fit_fixed_char(mut s: String, len: usize, unicode: bool, utf8: bool) -> String {
    let (end, padding) = text_prefix(&s, len, unicode, utf8);
    s.truncate(end);
    s.extend(std::iter::repeat_n(' ', padding));
    s
}

/// Truncates to `max`; a number that does not fit becomes `*` (SQL Server behaviour).
fn fit_varchar_to(mut s: String, max: Option<usize>, unicode: bool, utf8: bool, numeric: bool) -> String {
    let Some(limit) = max.filter(|&limit| s.len() > limit) else { return s };
    let (end, _) = text_prefix(&s, limit, unicode, utf8);
    if numeric && end < s.len() { return "*".into(); }
    s.truncate(end);
    s
}

/// Maps characters outside Windows-1252 to `?` (what a varchar column of the default collation stores).
fn to_cp1252_repr(s: String) -> String {
    const HIGH: &str = "\u{20AC}\u{201A}\u{0192}\u{201E}\u{2026}\u{2020}\u{2021}\u{02C6}\u{2030}\u{0160}\u{2039}\u{0152}\u{017D}\u{2018}\u{2019}\u{201C}\u{201D}\u{2022}\u{2013}\u{2014}\u{02DC}\u{2122}\u{0161}\u{203A}\u{0153}\u{017E}\u{0178}";
    if s.chars().all(|c| (c as u32) <= 0xFF || HIGH.contains(c)) {
        return s;
    }
    s.chars()
        .map(|c| if (c as u32) <= 0xFF || HIGH.contains(c) { c } else { '?' })
        .collect()
}

/// SQL Server converte `''` (ou só espaços) em money/smallmoney como `0.00`; em decimal/numeric dá erro 8114.
fn money_operand(val: &SqlValue) -> CasResult<crate::decimal::SqlDecimal> {
    match val {
        SqlValue::String(s) if s.trim().is_empty() => crate::decimal::SqlDecimal::new(0, 1, 0),
        other => other.to_decimal(),
    }
}

fn convert_to_bit(val: &SqlValue) -> CasResult<SqlValue> {
    Ok(SqlValue::Bool(val.to_bool()?))
}

fn convert_to_tinyint(val: &SqlValue) -> CasResult<SqlValue> {
    let n = val.to_i64()?;
    // ponytail: tinyint 0..=255 guardado em I8 como o mesmo byte (reinterpretado via `as u8`).
    let b = u8::try_from(n).map_err(|_| integer_overflow(val, "tinyint"))?;
    Ok(SqlValue::I8(b as i8))
}

fn convert_to_smallint(val: &SqlValue) -> CasResult<SqlValue> {
    let n = val.to_i64()?;
    let s = i16::try_from(n).map_err(|_| integer_overflow(val, "smallint"))?;
    Ok(SqlValue::I16(s))
}

fn convert_to_int(val: &SqlValue) -> CasResult<SqlValue> {
    let n = val.to_i64()?;
    let i = i32::try_from(n).map_err(|_| integer_overflow(val, "int"))?;
    Ok(SqlValue::I32(i))
}

/// O número do erro de estouro no SQL Server depende do tipo de origem.
// ponytail: `money` chega como `Decimal` (8115) e `nvarchar` como `varchar`; distinguir exige o tipo declarado da origem.
fn integer_overflow(val: &SqlValue, target: &str) -> CasError {
    let (number, message) = match val {
        SqlValue::I8(_) | SqlValue::I16(_) | SqlValue::I32(_) => (
            220,
            format!("Arithmetic overflow error for data type {target}, value = {}.", val.to_i64().unwrap_or_default()),
        ),
        SqlValue::F32(_) | SqlValue::F64(_) => (
            232,
            format!("Arithmetic overflow error for type {target}, value = {:.6}.", val.to_f64().unwrap_or_default()),
        ),
        SqlValue::String(s) if target == "int" => (
            248,
            format!("The conversion of the varchar value '{s}' overflowed an int column."),
        ),
        SqlValue::String(s) => {
            let column = if target == "tinyint" { "INT1" } else { "INT2" };
            (244, format!("The conversion of the varchar value '{s}' overflowed an {column} column. Use a larger integer column."))
        }
        _ => return overflow_error(target),
    };
    CasError::Sql { number, message }
}

fn convert_to_bigint(val: &SqlValue) -> CasResult<SqlValue> {
    Ok(SqlValue::I64(val.to_i64()?))
}

fn convert_to_real(val: &SqlValue) -> CasResult<SqlValue> {
    let f = val.to_f64()?;
    let f32_v = f as f32;
    if !f32_v.is_finite() {
        return Err(overflow_error("real"));
    }
    Ok(SqlValue::F32(f32_v))
}

fn convert_to_float(val: &SqlValue) -> CasResult<SqlValue> {
    let f = val.to_f64()?;
    if !f.is_finite() {
        return Err(overflow_error("float"));
    }
    Ok(SqlValue::F64(f))
}

/// Windows-1252 0x80..=0x9F; the five undefined positions keep their own code point.
const CP1252_80_9F: [char; 32] = [
    '\u{20AC}', '\u{81}', '\u{201A}', '\u{0192}', '\u{201E}', '\u{2026}', '\u{2020}', '\u{2021}',
    '\u{02C6}', '\u{2030}', '\u{0160}', '\u{2039}', '\u{0152}', '\u{8D}', '\u{017D}', '\u{8F}',
    '\u{90}', '\u{2018}', '\u{2019}', '\u{201C}', '\u{201D}', '\u{2022}', '\u{2013}', '\u{2014}',
    '\u{02DC}', '\u{2122}', '\u{0161}', '\u{203A}', '\u{0153}', '\u{9D}', '\u{017E}', '\u{0178}',
];

/// Windows-1252 bytes of `text`, or `None` when some character has no byte there.
fn cp1252_bytes(text: &str) -> Option<Vec<u8>> {
    text.chars()
        .map(|c| match u32::from(c) {
            n @ (0..=0x7F | 0xA0..=0xFF) => Some(n as u8),
            _ => CP1252_80_9F.iter().position(|&h| h == c).map(|i| 0x80 + i as u8),
        })
        .collect()
}

/// UTF-16LE bytes, the storage form of `nchar`/`nvarchar`.
pub fn utf16_bytes(text: &str) -> Vec<u8> {
    text.encode_utf16().flat_map(u16::to_le_bytes).collect()
}

/// UTF-16LE text; a trailing odd byte is padded with zero.
fn utf16_text(bytes: &[u8]) -> String {
    let units: Vec<u16> = bytes
        .chunks(2)
        .map(|c| u16::from_le_bytes([c[0], c.get(1).copied().unwrap_or(0)]))
        .collect();
    String::from_utf16_lossy(&units)
}

fn convert_to_string(val: &SqlValue, style: Option<i32>) -> CasResult<String> {
    match val {
        SqlValue::Null => Ok("NULL".to_string()),
        SqlValue::String(s) => Ok(s.clone()),
        SqlValue::Bool(b) => Ok(if *b { "1" } else { "0" }.to_string()),
        SqlValue::I8(v) => Ok((*v as u8).to_string()),
        SqlValue::I16(v) => Ok(v.to_string()),
        SqlValue::I32(v) => Ok(v.to_string()),
        SqlValue::I64(v) => Ok(v.to_string()),
        SqlValue::F32(v) => Ok(format_float_with_style(*v as f64, style)),
        SqlValue::F64(v) => Ok(format_float_with_style(*v, style)),
        SqlValue::Decimal { value, scale } => Ok(format_decimal_with_style(*value, *scale, style)),
        SqlValue::Bytes(b) => match style.unwrap_or(0) {
            1 => Ok(format!("0x{}", hex::encode_upper(b))),
            2 => Ok(hex::encode_upper(b)),
            // TYP: binary -> varchar sem estilo reinterpreta os bytes como caracteres (cp1252), nao UTF-8.
            _ => Ok(b
                .iter()
                .map(|&x| match x {
                    0x80..=0x9F => CP1252_80_9F[usize::from(x - 0x80)],
                    _ => x as char,
                })
                .collect()),
        },
        SqlValue::Date(days) => {
            if let Some(st) = style {
                let dt = days_to_naive_date(*days)?.and_hms_opt(0, 0, 0).unwrap();
                format_datetime_with_style(dt, st, None)
            } else {
                Ok(format_date(*days))
            }
        }
        SqlValue::Time(us) => {
            if let Some(st) = style {
                let base = chrono::NaiveDate::from_ymd_opt(1900, 1, 1).unwrap();
                let t = crate::datetime::ticks_to_naive_time(*us)?;
                format_datetime_with_style(base.and_time(t), st, None)
            } else {
                Ok(format_time(*us, None))
            }
        }
        SqlValue::DateTime(us) => {
            if let Some(st) = style {
                let dt = ticks_to_naive_datetime(*us)?;
                format_datetime_with_style(dt, st, None)
            } else if us % 10_000 == 0 {
                // ponytail: o valor nao distingue datetime de datetime2; resolucao de ms => datetime
                // ('Nov 25 2026  7:50AM'); sub-ms => datetime2 (ISO).
                let dt = ticks_to_naive_datetime(*us)?;
                format_datetime_with_style(dt, 100, None)
            } else {
                Ok(format_datetime(*us, None))
            }
        }
        SqlValue::DateTimeOffset(us, off) => {
            if let Some(st) = style {
                let dto = dto_to_fixed_datetime(*us, *off)?;
                format_datetime_with_style(dto.naive_local(), st, Some(*off))
            } else {
                Ok(format_datetimeoffset(*us, *off, None))
            }
        }
        SqlValue::Guid(g) => Ok(Uuid::from_bytes(*g).to_string().to_uppercase()),
        SqlValue::Vector(v) => Ok(crate::vector::format_text(v)),
    }
}

/// Value -> `vector`: a vector, its JSON-array text or its binary form. `dims = None` accepts any size.
pub fn convert_to_vector(val: &SqlValue, dims: Option<usize>) -> CasResult<SqlValue> {
    let bad = || CasError::Sql {
        number: 13670,
        message: "Error converting value to vector: the input must be a JSON array of numbers.".into(),
    };
    let vals = match val {
        SqlValue::Null => return Ok(SqlValue::Null),
        SqlValue::Vector(v) => v.clone(),
        SqlValue::String(s) => crate::vector::parse_text(s).ok_or_else(bad)?,
        SqlValue::Bytes(b) => crate::vector::from_wire(b).ok_or_else(bad)?,
        _ => return Err(bad()),
    };
    match dims {
        Some(n) if vals.len() != n => Err(CasError::Sql {
            number: 42204,
            message: format!("The vector dimensions {} and {} do not match.", vals.len(), n),
        }),
        _ => Ok(SqlValue::Vector(vals)),
    }
}

/// C-style `%.{sig}g` with SQL Server's exponent text (`e+010`). ponytail: um expoente de 2 digitos so
/// quando a mantissa e de 1 digito (`1e+10`), senao 3 digitos (`1.23457e+006`), como nos exemplos do SQL Server.
fn format_float_g(v: f64, sig: usize, force_sci: bool) -> String {
    if v == 0.0 {
        return if force_sci { format!("{:.*e}", sig - 1, 0.0).replace("e0", "e+000") } else { "0".to_string() };
    }
    let sci = format!("{:.*e}", sig - 1, v);
    let (mant, exp) = sci.split_once('e').unwrap_or((&sci, "0"));
    let exp: i32 = exp.parse().unwrap_or(0);
    if force_sci || exp < -4 || exp >= sig as i32 {
        let mant = if mant.contains('.') && !force_sci { mant.trim_end_matches('0').trim_end_matches('.') } else { mant };
        let sign = if exp < 0 { '-' } else { '+' };
        let width = if !mant.contains('.') && !force_sci { 2 } else { 3 };
        format!("{}e{}{:0w$}", mant, sign, exp.abs(), w = width)
    } else {
        let decimals = (sig as i32 - 1 - exp).max(0) as usize;
        let s = format!("{:.*}", decimals, v);
        if s.contains('.') { s.trim_end_matches('0').trim_end_matches('.').to_string() } else { s }
    }
}

fn format_float_with_style(v: f64, style: Option<i32>) -> String {
    match style.unwrap_or(0) {
        1 => format_float_g(v, 9, true),
        2 => format_float_g(v, 16, true),
        3 => format_float_g(v, 17, true),
        // style 0: at most 6 significant digits
        _ => format_float_g(v, 6, false),
    }
}

fn format_decimal_with_style(value: i128, scale: u8, style: Option<i32>) -> String {
    let raw = format_decimal(value, scale);
    match style {
        Some(1) => {
            // Insert thousands commas (SQL Server money style 1)
            insert_thousands_commas(&raw)
        }
        _ => raw,
    }
}

fn insert_thousands_commas(s: &str) -> String {
    let (sign, rest) = if let Some(r) = s.strip_prefix('-') {
        ("-", r)
    } else {
        ("", s)
    };
    let (int_part, frac_part) = match rest.split_once('.') {
        Some((i, f)) => (i, Some(f)),
        None => (rest, None),
    };
    let mut grouped = String::with_capacity(int_part.len() + int_part.len() / 3);
    let len = int_part.len();
    for (idx, ch) in int_part.chars().enumerate() {
        if idx > 0 && (len - idx) % 3 == 0 {
            grouped.push(',');
        }
        grouped.push(ch);
    }
    match frac_part {
        Some(f) => format!("{}{}.{}", sign, grouped, f),
        None => format!("{}{}", sign, grouped),
    }
}

fn is_binary_integer(val: &SqlValue) -> bool {
    matches!(val, SqlValue::I8(_) | SqlValue::I16(_) | SqlValue::I32(_) | SqlValue::I64(_))
}

fn convert_to_bytes(val: &SqlValue, style: Option<i32>) -> CasResult<Vec<u8>> {
    match val {
        SqlValue::Bytes(b) => Ok(b.clone()),
        SqlValue::String(s) => match style.unwrap_or(0) {
            1 => {
                let hex_str = s
                    .trim()
                    .strip_prefix("0x")
                    .or_else(|| s.trim().strip_prefix("0X"))
                    .ok_or_else(|| conversion_error("Expected 0x-prefixed hex string for style 1"))?;
                hex::decode(hex_str).map_err(|_| conversion_error("Invalid hex string"))
            }
            2 => hex::decode(s.trim()).map_err(|_| conversion_error("Invalid hex string")),
            _ if cassql_core::det::is_active() && !cassql_core::det::is_raft_sql_v2() => Ok(s.as_bytes().to_vec()),
            _ => Ok(cp1252_bytes(s).unwrap_or_else(|| utf16_bytes(s))),
        },
        SqlValue::Bool(b) => Ok(vec![if *b { 1 } else { 0 }]),
        SqlValue::I8(v) => Ok(vec![*v as u8]),
        SqlValue::I16(v) => Ok(v.to_be_bytes().to_vec()),
        SqlValue::I32(v) => Ok(v.to_be_bytes().to_vec()),
        SqlValue::I64(v) => Ok(v.to_be_bytes().to_vec()),
        SqlValue::F32(v) => Ok(v.to_be_bytes().to_vec()),
        SqlValue::F64(v) => Ok(v.to_be_bytes().to_vec()),
        SqlValue::Guid(g) => Ok(crate::guid_swap(*g).to_vec()),
        SqlValue::Decimal { value, scale } => {
            let mut out = Vec::with_capacity(17);
            out.push(*scale);
            out.extend_from_slice(&value.to_be_bytes());
            Ok(out)
        }
        _ => Err(conversion_error("Cannot convert value to binary")),
    }
}

fn convert_to_date(val: &SqlValue, style: Option<i32>) -> CasResult<SqlValue> {
    match val {
        SqlValue::Date(d) => Ok(SqlValue::Date(*d)),
        SqlValue::DateTime(us) => {
            let dt = ticks_to_naive_datetime(*us)?;
            Ok(SqlValue::Date(naive_date_to_days(dt.date())))
        }
        SqlValue::DateTimeOffset(us, off) => {
            let dto = dto_to_fixed_datetime(*us, *off)?;
            Ok(SqlValue::Date(naive_date_to_days(dto.date_naive())))
        }
        SqlValue::String(s) => {
            let d = if let Some(st) = style {
                parse_datetime_with_style(s, st)?.date()
            } else {
                parse_date(s)?
            };
            Ok(SqlValue::Date(naive_date_to_days(d)))
        }
        _ => Err(conversion_error("Cannot convert value to DATE")),
    }
}

fn convert_to_time(val: &SqlValue, scale: u8) -> CasResult<SqlValue> {
    let us = match val {
        SqlValue::Time(t) => *t,
        SqlValue::DateTime(dt_us) => {
            let dt = ticks_to_naive_datetime(*dt_us)?;
            naive_time_to_ticks(dt.time())
        }
        SqlValue::DateTimeOffset(dt_us, off) => {
            let dto = dto_to_fixed_datetime(*dt_us, *off)?;
            naive_time_to_ticks(dto.time())
        }
        SqlValue::String(s) => naive_time_to_ticks(parse_time(s)?),
        _ => return Err(conversion_error("Cannot convert value to TIME")),
    };
    let scaled = apply_time_scale(us, scale) % crate::datetime::TICKS_PER_DAY;
    Ok(SqlValue::Time(scaled))
}

fn convert_to_datetime(val: &SqlValue, style: Option<i32>) -> CasResult<SqlValue> {
    let dt = match val {
        SqlValue::DateTime(us) => ticks_to_naive_datetime(*us)?,
        SqlValue::Date(d) => days_to_naive_date(*d)?.and_hms_opt(0, 0, 0).unwrap(),
        SqlValue::Time(t) => {
            let base = chrono::NaiveDate::from_ymd_opt(1900, 1, 1).unwrap();
            base.and_time(crate::datetime::ticks_to_naive_time(*t)?)
        }
        SqlValue::DateTimeOffset(us, off) => dto_to_fixed_datetime(*us, *off)?.naive_local(),
        SqlValue::String(s) => match style {
            Some(st) => parse_datetime_with_style(s, st)?,
            None => parse_datetime(s)?,
        },
        SqlValue::I8(_) | SqlValue::I16(_) | SqlValue::I32(_) | SqlValue::I64(_) => {
            let days = val.to_i64()?;
            let base = chrono::NaiveDate::from_ymd_opt(1900, 1, 1)
                .unwrap()
                .and_hms_opt(0, 0, 0)
                .unwrap();
            let delta = chrono::TimeDelta::try_days(days)
                .ok_or_else(|| conversion_error("Numeric value out of range for DATETIME"))?;
            base.checked_add_signed(delta)
                .ok_or_else(|| conversion_error("Numeric value out of range for DATETIME"))?
        }
        SqlValue::F32(_) | SqlValue::F64(_) | SqlValue::Decimal { .. } => {
            let days_f = val.to_f64()?;
            if !days_f.is_finite() || !(-53_691.0..=2_958_465.0).contains(&days_f) {
                return Err(CasError::Sql {
                    number: 242,
                    message: format!(
                        "The conversion resulted in an out-of-range datetime value: {}",
                        days_f
                    ),
                });
            }
            let micros = (days_f * 86_400_000_000.0).round() as i64;
            let base = chrono::NaiveDate::from_ymd_opt(1900, 1, 1)
                .unwrap()
                .and_hms_opt(0, 0, 0)
                .unwrap();
            let delta = chrono::TimeDelta::microseconds(micros);
            base.checked_add_signed(delta)
                .ok_or_else(|| conversion_error("Numeric value out of range for DATETIME"))?
        }
        _ => return Err(conversion_error("Cannot convert value to DATETIME")),
    };
    validate_datetime_range(dt)?;
    Ok(SqlValue::DateTime(naive_datetime_to_ticks(dt)))
}

fn convert_to_smalldatetime(val: &SqlValue, style: Option<i32>) -> CasResult<SqlValue> {
    let dt = match val {
        SqlValue::DateTime(us) => ticks_to_naive_datetime(*us)?,
        SqlValue::Date(d) => days_to_naive_date(*d)?.and_hms_opt(0, 0, 0).unwrap(),
        SqlValue::DateTimeOffset(us, off) => dto_to_fixed_datetime(*us, *off)?.naive_local(),
        SqlValue::String(s) => match style {
            Some(st) => parse_datetime_with_style(s, st)?,
            None => parse_datetime(s)?,
        },
        SqlValue::I8(_) | SqlValue::I16(_) | SqlValue::I32(_) | SqlValue::I64(_) => {
            let days = val.to_i64()?;
            let base = chrono::NaiveDate::from_ymd_opt(1900, 1, 1)
                .unwrap()
                .and_hms_opt(0, 0, 0)
                .unwrap();
            let delta = chrono::TimeDelta::try_days(days)
                .ok_or_else(|| conversion_error("Numeric value out of range for SMALLDATETIME"))?;
            base.checked_add_signed(delta)
                .ok_or_else(|| conversion_error("Numeric value out of range for SMALLDATETIME"))?
        }
        SqlValue::F32(_) | SqlValue::F64(_) | SqlValue::Decimal { .. } => {
            let days_f = val.to_f64()?;
            if !days_f.is_finite() || !(-1.0..=65_600.0).contains(&days_f) {
                return Err(CasError::Sql {
                    number: 242,
                    message: format!("SmallDateTime value out of range: {}", days_f),
                });
            }
            let micros = (days_f * 86_400_000_000.0).round() as i64;
            let base = chrono::NaiveDate::from_ymd_opt(1900, 1, 1)
                .unwrap()
                .and_hms_opt(0, 0, 0)
                .unwrap();
            let delta = chrono::TimeDelta::microseconds(micros);
            base.checked_add_signed(delta)
                .ok_or_else(|| conversion_error("Numeric value out of range for SMALLDATETIME"))?
        }
        _ => return Err(conversion_error("Cannot convert value to SMALLDATETIME")),
    };
    let rounded = to_smalldatetime(dt)?;
    Ok(SqlValue::DateTime(naive_datetime_to_ticks(rounded)))
}

fn convert_to_datetime2(val: &SqlValue, scale: u8, style: Option<i32>) -> CasResult<SqlValue> {
    let dt = match val {
        SqlValue::DateTime(us) => ticks_to_naive_datetime(*us)?,
        SqlValue::Date(d) => days_to_naive_date(*d)?.and_hms_opt(0, 0, 0).unwrap(),
        SqlValue::Time(t) => {
            let base = chrono::NaiveDate::from_ymd_opt(1900, 1, 1).unwrap();
            base.and_time(crate::datetime::ticks_to_naive_time(*t)?)
        }
        SqlValue::DateTimeOffset(us, off) => dto_to_fixed_datetime(*us, *off)?.naive_local(),
        SqlValue::String(s) => match style {
            Some(st) => parse_datetime_with_style(s, st)?,
            None => parse_datetime(s)?,
        },
        _ => return Err(conversion_error("Cannot convert value to DATETIME2")),
    };
    let us = apply_time_scale(naive_datetime_to_ticks(dt), scale);
    Ok(SqlValue::DateTime(us))
}

fn convert_to_datetimeoffset(val: &SqlValue, scale: u8, style: Option<i32>) -> CasResult<SqlValue> {
    let (utc_us, off) = match val {
        SqlValue::DateTimeOffset(us, off) => (*us, *off),
        SqlValue::DateTime(us) => (*us, 0),
        SqlValue::Time(t) if !(cassql_core::det::is_active() && !cassql_core::det::is_raft_sql_v2()) => {
            let base = chrono::NaiveDate::from_ymd_opt(1900, 1, 1).unwrap();
            (naive_datetime_to_ticks(base.and_time(crate::datetime::ticks_to_naive_time(*t)?)), 0)
        }
        SqlValue::Date(d) => {
            let dt = days_to_naive_date(*d)?.and_hms_opt(0, 0, 0).unwrap();
            (naive_datetime_to_ticks(dt), 0)
        }
        SqlValue::String(s) => {
            if let Some(st) = style {
                let dt = parse_datetime_with_style(s, st)?;
                let utc = FixedOffset::east_opt(0).unwrap();
                fixed_datetime_to_dto(utc.from_local_datetime(&dt).unwrap())
            } else {
                fixed_datetime_to_dto(parse_datetimeoffset(s)?)
            }
        }
        _ => return Err(conversion_error("Cannot convert value to DATETIMEOFFSET")),
    };
    let scaled = apply_time_scale(utc_us, scale);
    Ok(SqlValue::DateTimeOffset(scaled, off))
}

fn convert_to_guid(val: &SqlValue) -> CasResult<SqlValue> {
    match val {
        SqlValue::Guid(g) => Ok(SqlValue::Guid(*g)),
        SqlValue::String(s) => {
            let prefix = if s.len() > 36 && !(cassql_core::det::is_active() && !cassql_core::det::is_raft_sql_v2()) {
                s.get(..36)
            } else {
                None
            };
            let u = prefix.and_then(|p| Uuid::parse_str(p).ok()).map_or_else(|| Uuid::parse_str(s.trim()), Ok).map_err(|_| CasError::Sql {
                number: 8169,
                message: format!("Conversion failed when converting from a character string '{}' to uniqueidentifier.", s),
            })?;
            Ok(SqlValue::Guid(*u.as_bytes()))
        }
        SqlValue::Bytes(b) if b.len() == 16 => {
            let mut arr = [0_u8; 16];
            arr.copy_from_slice(b);
            Ok(SqlValue::Guid(crate::guid_swap(arr)))
        }
        _ => Err(conversion_error("Cannot convert value to UNIQUEIDENTIFIER")),
    }
}

pub fn decode_xml_bytes(bytes: &[u8]) -> CasResult<String> {
    let bad = || CasError::Sql { number: 9400, message: "XML parsing failed: invalid binary encoding".into() };
    let utf16 = |data: &[u8], big_endian| {
        let (units, rest) = data.as_chunks::<2>();
        if !rest.is_empty() { return Err(bad()); }
        let units: Vec<_> = units.iter().map(|&unit| {
            if big_endian { u16::from_be_bytes(unit) } else { u16::from_le_bytes(unit) }
        }).collect();
        String::from_utf16(&units).map_err(|_| bad())
    };
    if let Some(data) = bytes.strip_prefix(&[0xff, 0xfe]) { return utf16(data, false); }
    if let Some(data) = bytes.strip_prefix(&[0xfe, 0xff]) { return utf16(data, true); }
    if bytes.get(1) == Some(&0) { return utf16(bytes, false); }
    if bytes.first() == Some(&0) { return utf16(bytes, true); }
    std::str::from_utf8(bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(bytes))
        .map(str::to_owned).map_err(|_| bad())
}

fn convert_to_xml(val: &SqlValue) -> CasResult<SqlValue> {
    let s = match val {
        SqlValue::Bytes(bytes) if cassql_core::det::is_active() && !cassql_core::det::is_raft_sql_v2() => {
            bytes.iter().map(|&byte| byte as char).collect()
        }
        SqlValue::Bytes(bytes) => decode_xml_bytes(bytes)?,
        _ => convert_to_string(val, None)?,
    };
    // Basic well-formedness check for XML content
    let trimmed = s.trim();
    if !trimmed.is_empty() && !is_basic_xml_well_formed(trimmed) {
        return Err(CasError::Sql {
            number: 9400,
            message: format!("XML parsing failed: malformed XML '{}'", trimmed),
        });
    }
    Ok(SqlValue::String(s))
}

/// Validates basic XML tag nesting well-formedness.
pub fn is_basic_xml_well_formed(xml: &str) -> bool {
    let antigo = cassql_core::det::is_active() && !cassql_core::det::is_raft_sql_v2();
    let bytes = xml.as_bytes();
    let mut i = 0;
    let mut stack: Vec<String> = Vec::new();
    while i < bytes.len() {
        if bytes[i] == b'<' {
            // Comment <!-- ... -->
            if xml[i..].starts_with("<!--") {
                if let Some(end) = xml[i + 4..].find("-->") {
                    i += 4 + end + 3;
                    continue;
                } else {
                    return false;
                }
            }
            // Processing instruction <? ... ?>
            if xml[i..].starts_with("<?") {
                if let Some(end) = xml[i + 2..].find("?>") {
                    i += 2 + end + 2;
                    continue;
                } else {
                    return false;
                }
            }
            // CDATA <![CDATA[ ... ]]>
            if xml[i..].starts_with("<![CDATA[") {
                if let Some(end) = xml[i + 9..].find("]]>") {
                    i += 9 + end + 3;
                    continue;
                } else {
                    return false;
                }
            }
            let mut quote = None;
            let Some(close_rel) = bytes[i + 1..].iter().position(|&byte| {
                match (quote, byte) {
                    (None, b'>') => return true,
                    (None, b'\'' | b'"') if !antigo => quote = Some(byte),
                    (Some(open), _) if open == byte => quote = None,
                    _ => {}
                }
                false
            }) else {
                return false;
            };
            let inside = xml[i + 1..i + 1 + close_rel].trim();
            if inside.is_empty() {
                return false;
            }
            if let Some(closing) = inside.strip_prefix('/') {
                let tag_name = closing.trim();
                match stack.pop() {
                    Some(open) if open == tag_name => {}
                    _ => return false,
                }
            } else if inside.ends_with('/') {
                // Self-closing tag
                let tag_name = inside
                    .trim_end_matches('/')
                    .split_whitespace()
                    .next()
                    .unwrap_or("");
                if tag_name.is_empty() {
                    return false;
                }
            } else {
                let tag_name = inside.split_whitespace().next().unwrap_or("");
                if tag_name.is_empty() {
                    return false;
                }
                stack.push(tag_name.to_string());
            }
            i += close_rel + 2;
        } else {
            i += 1;
        }
    }
    stack.is_empty()
}

fn conversion_error(msg: &str) -> CasError {
    CasError::Sql {
        number: 245,
        message: msg.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xml_ignora_maior_entre_aspas_de_atributo() {
        for xml in [r#"<a v=">"/>"#, r#"<a v='" >' w="' >">t</a>"#] {
            let val = SqlValue::String(xml.into());
            assert_eq!(convert(&val, &SqlType::Xml, None).unwrap(), val);
        }
        assert!(!is_basic_xml_well_formed(r#"<a v=">/>"#));
        let val = SqlValue::String(r#"<a v=">"/>"#.into());
        let bin = SqlValue::Bytes(b"<a v='\xe9'/>".to_vec());
        let run = || convert(&val, &SqlType::Xml, None);
        cassql_core::det::scope(cassql_core::det::DetSeed::fresh(), || {
            assert!(matches!(run(), Err(CasError::Sql { number: 9400, .. })));
            assert_eq!(convert(&bin, &SqlType::Xml, None).unwrap(), SqlValue::String("<a v='é'/>".into()));
            assert_eq!(cassql_core::det::raft_sql_v2_scope(1, run).unwrap(), val);
        });
    }

    #[test]
    fn binario_e_texto_usam_utf16_e_cp1252() {
        let nv = SqlType::NVarChar { max: None };
        let v = SqlType::VarChar { max: None };
        let vb = SqlType::VarBinary { max: None };
        let bin = |b: &[u8]| SqlValue::Bytes(b.to_vec());
        let text = |s: &str| SqlValue::String(s.to_string());
        let conv = |val: &SqlValue, ty: &SqlType, st: Option<i32>| convert(val, ty, st).unwrap();

        assert_eq!(conv(&bin(&[0x6F, 0, 0x6C, 0, 0xE1, 0]), &nv, None), text("olá"));
        assert_eq!(conv(&bin(&[0x6F, 0x6C, 0xE1]), &v, None), text("olá"));
        let euro = [0x6F, 0x6C, 0xE1, 0x20, 0x80];
        assert_eq!(conv(&text("olá €"), &vb, None), bin(&euro));
        assert_eq!(conv(&bin(&euro), &v, Some(0)), text("olá €"));

        let all: Vec<u8> = (0..=255).collect();
        assert_eq!(conv(&conv(&bin(&all), &v, None), &vb, None), bin(&all));

        assert_eq!(conv(&text("a日"), &vb, None), bin(&[0x61, 0, 0xE5, 0x65]));
        assert_eq!(utf16_bytes("a日"), [0x61, 0, 0xE5, 0x65]);

        assert_eq!(conv(&bin(&[0x6F, 0, 0x6C]), &nv, None), text("ol"));
        assert_eq!(conv(&bin(&[0x6F, 0, 0x6C]), &SqlType::NChar { len: 3 }, Some(0)), text("ol "));

        assert_eq!(conv(&bin(&[0x6F, 0x80]), &nv, Some(1)), text("0x6F80"));
        assert_eq!(conv(&bin(&[0x6F, 0x80]), &nv, Some(2)), text("6F80"));
        assert_eq!(conv(&text("0x6F80"), &vb, Some(1)), bin(&[0x6F, 0x80]));
        assert_eq!(conv(&text("6F80"), &vb, Some(2)), bin(&[0x6F, 0x80]));
    }
}
