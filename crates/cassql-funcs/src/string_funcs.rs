use cassql_core::{CasError, CasResult};
use cassql_types::{datetime, decimal::SqlDecimal, Collation, SqlValue};

use crate::{expect_args, expect_args_range, FuncContext};

/// Evaluates SQL Server string built-in functions.
pub fn eval_string_func(
    name: &str,
    args: &[SqlValue],
    ctx: &FuncContext,
) -> Option<CasResult<SqlValue>> {
    match name {
        "LEN" => Some(fn_len(args)),
        "DATALENGTH" => Some(fn_datalength(args)),
        "LEFT" => Some(fn_left(args)),
        "RIGHT" => Some(fn_right(args)),
        "SUBSTRING" => Some(fn_substring(args)),
        "CHARINDEX" => Some(fn_charindex(args, ctx.collation)),
        "PATINDEX" => Some(fn_patindex(args, ctx.collation)),
        "REPLACE" => Some(fn_replace(args, ctx.collation)),
        "TRANSLATE" => Some(fn_translate(args)),
        "STUFF" => Some(fn_stuff(args)),
        "TRIM" => Some(fn_trim(args)),
        "LTRIM" => Some(fn_ltrim(args)),
        "RTRIM" => Some(fn_rtrim(args)),
        "UPPER" => Some(fn_upper(args)),
        "LOWER" => Some(fn_lower(args)),
        "CONCAT" => Some(fn_concat(args)),
        "CONCAT_WS" => Some(fn_concat_ws(args)),
        "REPLICATE" => Some(fn_replicate(args)),
        "SPACE" => Some(fn_space(args)),
        "REVERSE" => Some(fn_reverse(args)),
        "ASCII" => Some(fn_ascii(args)),
        "CHAR" => Some(fn_char(args)),
        "UNICODE" => Some(fn_unicode(args)),
        "NCHAR" => Some(fn_nchar(args)),
        "QUOTENAME" => Some(fn_quotename(args)),
        "FORMAT" => Some(fn_format(args)),
        "STRING_SPLIT" => Some(fn_string_split_scalar(args)),
        "STR" => Some(fn_str(args)),
        "SOUNDEX" => Some(fn_soundex(args)),
        "DIFFERENCE" => Some(fn_difference(args)),
        "GREATEST" => Some(fn_greatest_least(args, ctx.collation, true)),
        "LEAST" => Some(fn_greatest_least(args, ctx.collation, false)),
        "STRING_ESCAPE" => Some(fn_string_escape(args)),
        _ => None,
    }
}

/// `STRING_ESCAPE(text, 'json')`.
fn fn_string_escape(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args("STRING_ESCAPE", args, 2)?;
    if args[0].is_null() {
        return Ok(SqlValue::Null);
    }
    if !args[1].to_string_repr().trim().eq_ignore_ascii_case("json") {
        return Err(CasError::Sql {
            number: 8116,
            message: "Argument data type is invalid for argument 2 of string_escape function.".into(),
        });
    }
    let mut out = String::new();
    for c in args[0].to_string_repr().chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '/' => out.push_str("\\/"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04X}", c as u32)),
            c => out.push(c),
        }
    }
    Ok(SqlValue::String(out))
}

/// Values of `GENERATE_SERIES(start, stop [, step])` (integer series; decimals keep the scale of the widest input).
pub fn generate_series(args: &[SqlValue]) -> CasResult<Vec<SqlValue>> {
    expect_args_range("GENERATE_SERIES", args, 2, 3)?;
    if args.iter().any(|a| a.is_null()) {
        return Ok(Vec::new());
    }
    let step = if args.len() == 3 { args[2].to_i64()? } else { 1 };
    if step == 0 {
        return Err(CasError::Sql {
            number: 8148,
            message: "Step argument cannot be zero for GENERATE_SERIES.".into(),
        });
    }
    let (a, b) = (args[0].to_i64()?, args[1].to_i64()?);
    let big = args.iter().any(|v| matches!(v, SqlValue::I64(_)));
    let mut out = Vec::new();
    let mut cur = a;
    while (step > 0 && cur <= b) || (step < 0 && cur >= b) {
        if out.len() >= 10_000_000 {
            return Err(CasError::Invalid("GENERATE_SERIES result too large".into()));
        }
        out.push(if big { SqlValue::I64(cur) } else { SqlValue::I32(cur as i32) });
        match cur.checked_add(step) {
            Some(n) => cur = n,
            None => break,
        }
    }
    Ok(out)
}

/// `STRING_SPLIT(text, sep, 1)`: pairs of (value, ordinal starting at 1).
pub fn string_split_ordinal(text: &SqlValue, sep: &SqlValue) -> CasResult<Vec<(SqlValue, i64)>> {
    Ok(string_split(text, sep)?.into_iter().enumerate().map(|(i, v)| (v, i as i64 + 1)).collect())
}

/// `STR(float [, length [, decimals]])`: right-aligned fixed-width text; `*` fill on overflow.
fn fn_str(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args_range("STR", args, 1, 3)?;
    if args.iter().any(|a| a.is_null()) {
        return Ok(SqlValue::Null);
    }
    let len = if args.len() > 1 { args[1].to_i64()?.max(0) as usize } else { 10 };
    let dec = if args.len() > 2 { args[2].to_i64()?.clamp(0, 16) as usize } else { 0 };
    let v = args[0].to_f64()?;
    // round half away from zero, like SQL Server
    let f = 10f64.powi(dec as i32);
    let rounded = (v.abs() * f + 1e-9).round() / f * v.signum();
    let mut s = format!("{:.*}", dec, rounded);
    if s.len() > len {
        // drop decimals to fit before giving up
        let int_len = s.split('.').next().map_or(0, |p| p.len());
        if int_len > len {
            return Ok(SqlValue::String("*".repeat(len)));
        }
        s = format!("{:.*}", len.saturating_sub(int_len + 1), rounded);
        s.truncate(len);
        if s.ends_with('.') {
            s.pop();
        }
    }
    Ok(SqlValue::String(format!("{:>width$}", s, width = len)))
}

fn soundex_code(s: &str) -> String {
    let code = |c: char| match c.to_ascii_uppercase() {
        'B' | 'F' | 'P' | 'V' => b'1',
        'C' | 'G' | 'J' | 'K' | 'Q' | 'S' | 'X' | 'Z' => b'2',
        'D' | 'T' => b'3',
        'L' => b'4',
        'M' | 'N' => b'5',
        'R' => b'6',
        _ => 0,
    };
    let letters: Vec<char> = s.chars().filter(|c| c.is_ascii_alphabetic()).collect();
    let Some(first) = letters.first() else {
        return "0000".to_string();
    };
    let mut out = String::new();
    out.push(first.to_ascii_uppercase());
    let mut last = code(*first);
    for &c in &letters[1..] {
        let cd = code(c);
        if cd != 0 && cd != last {
            out.push(cd as char);
            if out.len() == 4 {
                break;
            }
        }
        // H and W do not reset the previous code; vowels do
        if !matches!(c.to_ascii_uppercase(), 'H' | 'W') {
            last = cd;
        }
    }
    while out.len() < 4 {
        out.push('0');
    }
    out
}

fn fn_soundex(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args("SOUNDEX", args, 1)?;
    if args[0].is_null() {
        return Ok(SqlValue::Null);
    }
    Ok(SqlValue::String(soundex_code(&args[0].to_string_repr())))
}

fn fn_difference(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args("DIFFERENCE", args, 2)?;
    if args[0].is_null() || args[1].is_null() {
        return Ok(SqlValue::Null);
    }
    let a = soundex_code(&args[0].to_string_repr());
    let b = soundex_code(&args[1].to_string_repr());
    Ok(SqlValue::I32(a.chars().zip(b.chars()).filter(|(x, y)| x == y).count() as i32))
}

/// `GREATEST` / `LEAST`: NULL arguments are ignored (SQL Server 2022 behaviour).
fn fn_greatest_least(args: &[SqlValue], collation: Collation, greatest: bool) -> CasResult<SqlValue> {
    if args.is_empty() {
        return Err(CasError::Sql {
            number: 174,
            message: "The GREATEST/LEAST function requires at least 1 argument.".to_string(),
        });
    }
    let mut best: Option<&SqlValue> = None;
    for a in args.iter().filter(|a| !a.is_null()) {
        best = match best {
            None => Some(a),
            Some(b) => {
                let ord = cassql_types::sql_cmp(a, b, collation)?.unwrap_or(std::cmp::Ordering::Equal);
                if (greatest && ord == std::cmp::Ordering::Greater) || (!greatest && ord == std::cmp::Ordering::Less) {
                    Some(a)
                } else {
                    Some(b)
                }
            }
        };
    }
    Ok(best.cloned().unwrap_or(SqlValue::Null))
}

/// SQL Server `STRING_SPLIT(string, separator)` table-valued helper returning `Vec<SqlValue>`.
pub fn string_split(input: &SqlValue, separator: &SqlValue) -> CasResult<Vec<SqlValue>> {
    if input.is_null() || separator.is_null() {
        return Ok(Vec::new());
    }
    let text = input.to_string_repr();
    let sep = separator.to_string_repr();
    let mut sep_chars = sep.chars();
    let sep_ch = match (sep_chars.next(), sep_chars.next()) {
        (Some(c), None) => c,
        _ => {
            return Err(CasError::Sql {
                number: 214,
                message: "STRING_SPLIT separator must be a single character.".to_string(),
            });
        }
    };
    Ok(text
        .split(sep_ch)
        .map(|part| SqlValue::String(part.to_string()))
        .collect())
}

fn fn_string_split_scalar(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args("STRING_SPLIT", args, 2)?;
    let rows = string_split(&args[0], &args[1])?;
    let strings: Vec<String> = rows.into_iter().map(|v| v.to_string_repr()).collect();
    let json = serde_json::to_string(&strings)?;
    Ok(SqlValue::String(json))
}

/// SQL Server `LEN(string)`: character count EXCLUDING trailing spaces.
fn fn_len(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args("LEN", args, 1)?;
    if args[0].is_null() {
        return Ok(SqlValue::Null);
    }
    let s = args[0].to_string_repr();
    let trimmed = s.trim_end_matches(' ');
    Ok(SqlValue::I64(trimmed.chars().count() as i64))
}

/// SQL Server `DATALENGTH(expr)`: byte length INCLUDING trailing spaces.
fn fn_datalength(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args("DATALENGTH", args, 1)?;
    let len: i64 = match &args[0] {
        SqlValue::Null => return Ok(SqlValue::Null),
        SqlValue::Bool(_) | SqlValue::I8(_) => 1,
        SqlValue::I16(_) => 2,
        SqlValue::I32(_) | SqlValue::F32(_) => 4,
        SqlValue::I64(_) | SqlValue::F64(_) | SqlValue::DateTime(_) => 8,
        SqlValue::Date(_) => 3,
        SqlValue::Time(_) => 5,
        SqlValue::DateTimeOffset(_, _) => 10,
        SqlValue::Guid(_) => 16,
        SqlValue::Vector(v) => (cassql_types::vector::HEADER_LEN + 4 * v.len()) as i64,
        SqlValue::Decimal { value, scale } => {
            let p = SqlDecimal::from_value_scale(*value, *scale)
                .map(|d| d.precision)
                .unwrap_or(38);
            match p {
                1..=9 => 5,
                10..=19 => 9,
                20..=28 => 13,
                _ => 17,
            }
        }
        // ponytail: sem tipo no valor; assume varchar (1 byte por caractere cp1252, 2 se fora do cp1252).
        // DATALENGTH(N'abc') exato e tratado no avaliador quando o argumento e literal N'..'.
        SqlValue::String(s) => s
            .chars()
            .map(|c| if (c as u32) <= 0xFF { 1 } else { 2 })
            .sum::<i64>(),
        SqlValue::Bytes(b) => b.len() as i64,
    };
    Ok(SqlValue::I64(len))
}

fn fn_left(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args("LEFT", args, 2)?;
    if args[0].is_null() || args[1].is_null() {
        return Ok(SqlValue::Null);
    }
    let n = args[1].to_i64()?;
    if n < 0 {
        return Err(CasError::Sql {
            number: 536,
            message: "Invalid length parameter passed to the LEFT function.".to_string(),
        });
    }
    let s = args[0].to_string_repr();
    Ok(SqlValue::String(s.chars().take(n as usize).collect()))
}

fn fn_right(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args("RIGHT", args, 2)?;
    if args[0].is_null() || args[1].is_null() {
        return Ok(SqlValue::Null);
    }
    let n = args[1].to_i64()?;
    if n < 0 {
        return Err(CasError::Sql {
            number: 536,
            message: "Invalid length parameter passed to the RIGHT function.".to_string(),
        });
    }
    let s = args[0].to_string_repr();
    let chars: Vec<char> = s.chars().collect();
    let take = (n as usize).min(chars.len());
    let start = chars.len() - take;
    Ok(SqlValue::String(chars[start..].iter().collect()))
}

/// Maximum output bytes allowed for REPLICATE / SPACE to prevent OOM DoS (16 MiB).
pub const MAX_REPEAT_OUTPUT_BYTES: usize = 16 * 1024 * 1024;

/// SQL Server 1-based `SUBSTRING(expr, start [, length])`; sem `length` (SQL Server 2025) vai até o fim.
fn fn_substring(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args_range("SUBSTRING", args, 2, 3)?;
    if args.iter().any(|a| a.is_null()) {
        return Ok(SqlValue::Null);
    }
    let start = args[1].to_i64()?;
    let length = args.get(2).map(|l| l.to_i64()).transpose()?;
    if length.is_some_and(|l| l < 0) {
        return Err(CasError::Sql {
            number: 537,
            message: "Invalid length parameter passed to the SUBSTRING function.".to_string(),
        });
    }

    // Janela 1-based [start, start + length) recortada a partir de 1; sem length vai até o fim. i128 não satura.
    let first = start.max(1);
    let end = length.map_or(i128::MAX, |l| start as i128 + l as i128);
    let eff_start0 = usize::try_from(first - 1).unwrap_or(usize::MAX);
    let eff_len = usize::try_from((end - first as i128).max(0)).unwrap_or(usize::MAX);

    match &args[0] {
        SqlValue::Bytes(b) => {
            if eff_start0 >= b.len() || eff_len == 0 {
                return Ok(SqlValue::Bytes(Vec::new()));
            }
            let end = (eff_start0.saturating_add(eff_len)).min(b.len());
            Ok(SqlValue::Bytes(b[eff_start0..end].to_vec()))
        }
        other => {
            let s = other.to_string_repr();
            let result: String = s.chars().skip(eff_start0).take(eff_len).collect();
            Ok(SqlValue::String(result))
        }
    }
}

/// SQL Server 1-based `CHARINDEX(expressionToFind, expressionToSearch [, start_location])`.
fn fn_charindex(args: &[SqlValue], collation: Collation) -> CasResult<SqlValue> {
    expect_args_range("CHARINDEX", args, 2, 3)?;
    if args[0].is_null() || args[1].is_null() {
        return Ok(SqlValue::Null);
    }
    let needle = args[0].to_string_repr();
    let haystack = args[1].to_string_repr();
    if needle.is_empty() {
        return Ok(SqlValue::I64(0));
    }
    let start_pos: usize = if args.len() == 3 {
        if args[2].is_null() {
            return Ok(SqlValue::Null);
        }
        let s = args[2].to_i64()?;
        if s <= 1 {
            0
        } else {
            (s - 1) as usize
        }
    } else {
        0
    };

    let h_chars: Vec<char> = haystack.chars().collect();
    let n_chars: Vec<char> = needle.chars().collect();
    if start_pos >= h_chars.len() || n_chars.len() > h_chars.len() - start_pos {
        return Ok(SqlValue::I64(0));
    }

    for i in start_pos..=(h_chars.len() - n_chars.len()) {
        let matched = n_chars.iter().enumerate().all(|(j, &nc)| {
            let hc = h_chars[i + j];
            if collation.is_case_sensitive() {
                hc == nc
            } else {
                hc.to_lowercase().eq(nc.to_lowercase())
            }
        });
        if matched {
            return Ok(SqlValue::I64((i + 1) as i64));
        }
    }
    Ok(SqlValue::I64(0))
}

fn fn_patindex(args: &[SqlValue], collation: Collation) -> CasResult<SqlValue> {
    expect_args("PATINDEX", args, 2)?;
    if args[0].is_null() || args[1].is_null() {
        return Ok(SqlValue::Null);
    }
    let pattern = args[0].to_string_repr();
    let text = args[1].to_string_repr();
    let pos = collation.patindex(&pattern, &text);
    Ok(SqlValue::I64(pos as i64))
}

fn fn_replace(args: &[SqlValue], collation: Collation) -> CasResult<SqlValue> {
    expect_args("REPLACE", args, 3)?;
    if args[0].is_null() || args[1].is_null() || args[2].is_null() {
        return Ok(SqlValue::Null);
    }
    let src = args[0].to_string_repr();
    let from = args[1].to_string_repr();
    let to = args[2].to_string_repr();
    if from.is_empty() {
        return Ok(SqlValue::String(src));
    }
    if collation.is_case_sensitive() {
        return Ok(SqlValue::String(src.replace(&from, &to)));
    }
    // Case-insensitive replacement
    let s_chars: Vec<char> = src.chars().collect();
    let f_chars: Vec<char> = from.chars().collect();
    let mut out = String::with_capacity(src.len());
    let mut i = 0;
    while i < s_chars.len() {
        if i + f_chars.len() <= s_chars.len()
            && f_chars
                .iter()
                .enumerate()
                .all(|(j, &fc)| s_chars[i + j].to_lowercase().eq(fc.to_lowercase()))
        {
            out.push_str(&to);
            i += f_chars.len();
        } else {
            out.push(s_chars[i]);
            i += 1;
        }
    }
    Ok(SqlValue::String(out))
}

fn fn_translate(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args("TRANSLATE", args, 3)?;
    if args[0].is_null() || args[1].is_null() || args[2].is_null() {
        return Ok(SqlValue::Null);
    }
    let input = args[0].to_string_repr();
    let chars_from: Vec<char> = args[1].to_string_repr().chars().collect();
    let chars_to: Vec<char> = args[2].to_string_repr().chars().collect();
    if chars_from.len() != chars_to.len() {
        return Err(CasError::Sql {
            number: 9828,
            message: "The second and third arguments of the TRANSLATE built-in function must contain an equal number of characters.".to_string(),
        });
    }
    let out: String = input
        .chars()
        .map(|c| {
            if let Some(pos) = chars_from.iter().position(|&f| f == c) {
                chars_to[pos]
            } else {
                c
            }
        })
        .collect();
    Ok(SqlValue::String(out))
}

fn fn_stuff(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args("STUFF", args, 4)?;
    if args[0].is_null() || args[1].is_null() || args[2].is_null() {
        return Ok(SqlValue::Null);
    }
    let src = args[0].to_string_repr();
    let start = args[1].to_i64()?;
    let length = args[2].to_i64()?;
    let chars: Vec<char> = src.chars().collect();
    if start <= 0 || (start as usize) > chars.len() || length < 0 {
        return Ok(SqlValue::Null);
    }
    let replace = if args[3].is_null() {
        String::new()
    } else {
        args[3].to_string_repr()
    };
    let start0 = (start - 1) as usize;
    let end0 = (start0.saturating_add(length as usize)).min(chars.len());
    let mut out = String::new();
    for &c in &chars[..start0] {
        out.push(c);
    }
    out.push_str(&replace);
    for &c in &chars[end0..] {
        out.push(c);
    }
    Ok(SqlValue::String(out))
}

fn fn_trim(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args_range("TRIM", args, 1, 2)?;
    if args.iter().any(|a| a.is_null()) {
        return Ok(SqlValue::Null);
    }
    if args.len() == 1 {
        Ok(SqlValue::String(
            args[0].to_string_repr().trim_matches(' ').to_string(),
        ))
    } else {
        // SQL Server TRIM(characters FROM string) -> passed as (characters, string)
        let trim_chars: Vec<char> = args[0].to_string_repr().chars().collect();
        let target = args[1].to_string_repr();
        Ok(SqlValue::String(
            target.trim_matches(trim_chars.as_slice()).to_string(),
        ))
    }
}

fn fn_ltrim(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args_range("LTRIM", args, 1, 2)?;
    if args.iter().any(|a| a.is_null()) {
        return Ok(SqlValue::Null);
    }
    let target = args[0].to_string_repr();
    if args.len() == 1 {
        Ok(SqlValue::String(target.trim_start_matches(' ').to_string()))
    } else {
        let trim_chars: Vec<char> = args[1].to_string_repr().chars().collect();
        Ok(SqlValue::String(
            target.trim_start_matches(trim_chars.as_slice()).to_string(),
        ))
    }
}

fn fn_rtrim(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args_range("RTRIM", args, 1, 2)?;
    if args.iter().any(|a| a.is_null()) {
        return Ok(SqlValue::Null);
    }
    let target = args[0].to_string_repr();
    if args.len() == 1 {
        Ok(SqlValue::String(target.trim_end_matches(' ').to_string()))
    } else {
        let trim_chars: Vec<char> = args[1].to_string_repr().chars().collect();
        Ok(SqlValue::String(
            target.trim_end_matches(trim_chars.as_slice()).to_string(),
        ))
    }
}

fn fn_upper(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args("UPPER", args, 1)?;
    if args[0].is_null() {
        return Ok(SqlValue::Null);
    }
    Ok(SqlValue::String(args[0].to_string_repr().to_uppercase()))
}

fn fn_lower(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args("LOWER", args, 1)?;
    if args[0].is_null() {
        return Ok(SqlValue::Null);
    }
    Ok(SqlValue::String(args[0].to_string_repr().to_lowercase()))
}

fn fn_concat(args: &[SqlValue]) -> CasResult<SqlValue> {
    if args.len() < 2 {
        return Err(CasError::Sql {
            number: 189,
            message: "The CONCAT function requires 2 or more arguments.".to_string(),
        });
    }
    let mut out = String::new();
    for arg in args {
        if !arg.is_null() {
            out.push_str(&arg.to_string_repr());
        }
    }
    Ok(SqlValue::String(out))
}

fn fn_concat_ws(args: &[SqlValue]) -> CasResult<SqlValue> {
    if args.len() < 3 {
        return Err(CasError::Sql {
            number: 189,
            message: "The CONCAT_WS function requires at least 3 arguments.".to_string(),
        });
    }
    let sep = if args[0].is_null() {
        String::new()
    } else {
        args[0].to_string_repr()
    };
    let parts: Vec<String> = args[1..]
        .iter()
        .filter(|a| !a.is_null())
        .map(|a| a.to_string_repr())
        .collect();
    Ok(SqlValue::String(parts.join(&sep)))
}

fn fn_replicate(args: &[SqlValue]) -> CasResult<SqlValue> {
    replicate(args, None)
}

/// REPLICATE de nvarchar/nchar de tamanho limitado: gera apenas o prefixo que cabe em 8000 bytes UTF-16.
pub fn replicate_bounded_unicode(args: &[SqlValue]) -> CasResult<SqlValue> {
    replicate(args, Some(4000))
}

fn replicate(args: &[SqlValue], utf16_limit: Option<usize>) -> CasResult<SqlValue> {
    expect_args("REPLICATE", args, 2)?;
    if args[0].is_null() || args[1].is_null() {
        return Ok(SqlValue::Null);
    }
    let count = args[1].to_i64()?;
    if count < 0 {
        return Ok(SqlValue::Null);
    }
    let s = args[0].to_string_repr();
    if s.is_empty() || count == 0 {
        return Ok(SqlValue::String(String::new()));
    }
    if let Some(limit) = utf16_limit {
        let width = cassql_types::convert::utf16_len(&s);
        let copies = limit / width;
        if count > copies as i64 {
            let mut result = s.repeat(copies);
            result.push_str(cassql_types::convert::utf16_prefix(&s, limit % width));
            return Ok(SqlValue::String(result));
        }
    }
    let count_usize = usize::try_from(count).map_err(|_| CasError::Sql {
        number: 8152,
        message: format!(
            "REPLICATE output size exceeds maximum allowed limit ({} bytes).",
            MAX_REPEAT_OUTPUT_BYTES
        ),
    })?;
    let total_bytes = s.len().checked_mul(count_usize).ok_or_else(|| CasError::Sql {
        number: 8152,
        message: format!(
            "REPLICATE output size exceeds maximum allowed limit ({} bytes).",
            MAX_REPEAT_OUTPUT_BYTES
        ),
    })?;
    if total_bytes > MAX_REPEAT_OUTPUT_BYTES {
        return Err(CasError::Sql {
            number: 8152,
            message: format!(
                "REPLICATE output size ({} bytes) exceeds maximum allowed limit ({} bytes).",
                total_bytes, MAX_REPEAT_OUTPUT_BYTES
            ),
        });
    }
    Ok(SqlValue::String(s.repeat(count_usize)))
}

fn fn_space(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args("SPACE", args, 1)?;
    if args[0].is_null() {
        return Ok(SqlValue::Null);
    }
    let count = args[0].to_i64()?;
    if count < 0 {
        return Ok(SqlValue::Null);
    }
    let count_usize = usize::try_from(count).map_err(|_| CasError::Sql {
        number: 8152,
        message: format!(
            "SPACE output size exceeds maximum allowed limit ({} bytes).",
            MAX_REPEAT_OUTPUT_BYTES
        ),
    })?;
    if count_usize > MAX_REPEAT_OUTPUT_BYTES {
        return Err(CasError::Sql {
            number: 8152,
            message: format!(
                "SPACE output size ({} bytes) exceeds maximum allowed limit ({} bytes).",
                count_usize, MAX_REPEAT_OUTPUT_BYTES
            ),
        });
    }
    Ok(SqlValue::String(" ".repeat(count_usize)))
}

fn fn_reverse(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args("REVERSE", args, 1)?;
    if args[0].is_null() {
        return Ok(SqlValue::Null);
    }
    let s = args[0].to_string_repr();
    Ok(SqlValue::String(s.chars().rev().collect()))
}

fn fn_ascii(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args("ASCII", args, 1)?;
    if args[0].is_null() {
        return Ok(SqlValue::Null);
    }
    let s = args[0].to_string_repr();
    match s.as_bytes().first() {
        Some(&b) => Ok(SqlValue::I32(b as i32)),
        None => Ok(SqlValue::Null),
    }
}

fn fn_char(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args("CHAR", args, 1)?;
    if args[0].is_null() {
        return Ok(SqlValue::Null);
    }
    let code = args[0].to_i64()?;
    if !(0..=255).contains(&code) {
        return Ok(SqlValue::Null);
    }
    Ok(SqlValue::String(((code as u8) as char).to_string()))
}

fn fn_unicode(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args("UNICODE", args, 1)?;
    if args[0].is_null() {
        return Ok(SqlValue::Null);
    }
    let s = args[0].to_string_repr();
    match s.chars().next() {
        Some(c) => Ok(SqlValue::I32(c as i32)),
        None => Ok(SqlValue::Null),
    }
}

fn fn_nchar(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args("NCHAR", args, 1)?;
    if args[0].is_null() {
        return Ok(SqlValue::Null);
    }
    let code = args[0].to_i64()?;
    if !(0..=0x10_FFFF).contains(&code) {
        return Ok(SqlValue::Null);
    }
    match char::from_u32(code as u32) {
        Some(c) => Ok(SqlValue::String(c.to_string())),
        None => Ok(SqlValue::Null),
    }
}

fn fn_quotename(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args_range("QUOTENAME", args, 1, 2)?;
    if args[0].is_null() {
        return Ok(SqlValue::Null);
    }
    let input = args[0].to_string_repr();
    if input.chars().count() > 128 {
        return Ok(SqlValue::Null);
    }
    let quote_char = if args.len() == 2 {
        if args[1].is_null() {
            return Ok(SqlValue::Null);
        }
        let q = args[1].to_string_repr();
        q.chars().next().unwrap_or('[')
    } else {
        '['
    };
    let (open, close) = match quote_char {
        '[' | ']' => ('[', ']'),
        '\'' => ('\'', '\''),
        '"' => ('"', '"'),
        '(' | ')' => ('(', ')'),
        '<' | '>' => ('<', '>'),
        '{' | '}' => ('{', '}'),
        '`' => ('`', '`'),
        _ => return Ok(SqlValue::Null),
    };
    let escaped = input.replace(close, &format!("{}{}", close, close));
    Ok(SqlValue::String(format!("{}{}{}", open, escaped, close)))
}

/// Basic SQL Server `FORMAT(value, format [, culture])` for numbers and dates.
fn fn_format(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args_range("FORMAT", args, 2, 3)?;
    if args[0].is_null() || args[1].is_null() {
        return Ok(SqlValue::Null);
    }
    let val = &args[0];
    let fmt_str = args[1].to_string_repr();
    let culture = if args.len() == 3 && !args[2].is_null() {
        args[2].to_string_repr().to_ascii_lowercase()
    } else {
        "en-us".to_string()
    };

    match val {
        SqlValue::Date(_) | SqlValue::Time(_) | SqlValue::DateTime(_) | SqlValue::DateTimeOffset(_, _) => {
            let (dt, _) = datetime::sql_value_to_datetime_parts(val)?;
            let out = format_datetime_pattern(dt, &fmt_str, &culture);
            Ok(SqlValue::String(out))
        }
        SqlValue::I8(_)
        | SqlValue::I16(_)
        | SqlValue::I32(_)
        | SqlValue::I64(_)
        | SqlValue::F32(_)
        | SqlValue::F64(_)
        | SqlValue::Decimal { .. } => {
            let f = val.to_f64()?;
            let out = format_number_pattern(f, &fmt_str, &culture);
            Ok(SqlValue::String(out))
        }
        _ => Ok(SqlValue::String(val.to_string_repr())),
    }
}

/// Culture-aware month / weekday names (en-US default, pt-BR/pt-PT, es, fr, de).
fn culture_names(culture: &str) -> (&'static [&'static str; 12], &'static [&'static str; 7]) {
    const EN_M: [&str; 12] = ["January", "February", "March", "April", "May", "June", "July", "August", "September", "October", "November", "December"];
    const EN_D: [&str; 7] = ["Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday"];
    const PT_M: [&str; 12] = ["janeiro", "fevereiro", "março", "abril", "maio", "junho", "julho", "agosto", "setembro", "outubro", "novembro", "dezembro"];
    const PT_D: [&str; 7] = ["domingo", "segunda-feira", "terça-feira", "quarta-feira", "quinta-feira", "sexta-feira", "sábado"];
    const ES_M: [&str; 12] = ["enero", "febrero", "marzo", "abril", "mayo", "junio", "julio", "agosto", "septiembre", "octubre", "noviembre", "diciembre"];
    const ES_D: [&str; 7] = ["domingo", "lunes", "martes", "miércoles", "jueves", "viernes", "sábado"];
    const FR_M: [&str; 12] = ["janvier", "février", "mars", "avril", "mai", "juin", "juillet", "août", "septembre", "octobre", "novembre", "décembre"];
    const FR_D: [&str; 7] = ["dimanche", "lundi", "mardi", "mercredi", "jeudi", "vendredi", "samedi"];
    const DE_M: [&str; 12] = ["Januar", "Februar", "März", "April", "Mai", "Juni", "Juli", "August", "September", "Oktober", "November", "Dezember"];
    const DE_D: [&str; 7] = ["Sonntag", "Montag", "Dienstag", "Mittwoch", "Donnerstag", "Freitag", "Samstag"];
    match culture.split('-').next().unwrap_or("en") {
        "pt" => (&PT_M, &PT_D),
        "es" => (&ES_M, &ES_D),
        "fr" => (&FR_M, &FR_D),
        "de" => (&DE_M, &DE_D),
        _ => (&EN_M, &EN_D),
    }
}

/// .NET-style custom date/time pattern (d, dd, ddd, dddd, M.., y.., h, H, m, s, f.., tt, 'literal', \x).
fn format_datetime_custom(dt: chrono::NaiveDateTime, custom: &str, culture: &str) -> String {
    use chrono::{Datelike, Timelike};
    let (months, days) = culture_names(culture);
    let wd = dt.weekday().num_days_from_sunday() as usize;
    let chars: Vec<char> = custom.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let mut n = 1;
        while i + n < chars.len() && chars[i + n] == c {
            n += 1;
        }
        let h12 = match dt.hour() % 12 { 0 => 12, h => h };
        match c {
            'd' => out.push_str(&match n {
                1 => dt.day().to_string(),
                2 => format!("{:02}", dt.day()),
                3 => days[wd].chars().take(3).collect::<String>(),
                _ => days[wd].to_string(),
            }),
            'M' => out.push_str(&match n {
                1 => dt.month().to_string(),
                2 => format!("{:02}", dt.month()),
                3 => months[dt.month0() as usize].chars().take(3).collect::<String>(),
                _ => months[dt.month0() as usize].to_string(),
            }),
            'y' => out.push_str(&match n {
                1 => (dt.year() % 100).to_string(),
                2 => format!("{:02}", dt.year() % 100),
                _ => format!("{:04}", dt.year()),
            }),
            'h' => out.push_str(&if n == 1 { h12.to_string() } else { format!("{:02}", h12) }),
            'H' => out.push_str(&if n == 1 { dt.hour().to_string() } else { format!("{:02}", dt.hour()) }),
            'm' => out.push_str(&if n == 1 { dt.minute().to_string() } else { format!("{:02}", dt.minute()) }),
            's' => out.push_str(&if n == 1 { dt.second().to_string() } else { format!("{:02}", dt.second()) }),
            'f' | 'F' => {
                let frac = format!("{:09}", dt.nanosecond());
                out.push_str(&frac[..n.min(9)]);
            }
            't' => {
                let s = if dt.hour() < 12 { "AM" } else { "PM" };
                out.push_str(if n == 1 { &s[..1] } else { s });
            }
            '\'' | '"' => {
                let mut j = i + 1;
                while j < chars.len() && chars[j] != c {
                    out.push(chars[j]);
                    j += 1;
                }
                i = j + 1;
                continue;
            }
            '\\' if i + 1 < chars.len() => {
                out.push(chars[i + 1]);
                i += 2;
                continue;
            }
            '/' => out.push('/'),
            other => {
                for _ in 0..n {
                    out.push(other);
                }
            }
        }
        i += n;
    }
    out
}

fn format_datetime_pattern(dt: chrono::NaiveDateTime, fmt: &str, culture: &str) -> String {
    let c = culture.split('-').next().unwrap_or("en");
    let day_first = c != "en" || matches!(culture, "en-gb" | "en-au" | "en-in");
    match fmt {
        "d" => format_datetime_custom(dt, if day_first { "dd/MM/yyyy" } else { "M/d/yyyy" }, culture),
        "D" => format_datetime_custom(dt, if c == "pt" || c == "es" { "dddd, d 'de' MMMM 'de' yyyy" } else if day_first { "dddd, d MMMM yyyy" } else { "dddd, MMMM d, yyyy" }, culture),
        "m" | "M" => format_datetime_custom(dt, if day_first { "d 'de' MMMM" } else { "MMMM d" }, culture),
        "y" | "Y" => format_datetime_custom(dt, "MMMM yyyy", culture),
        "f" => format_datetime_custom(dt, "dddd, MMMM d, yyyy h:mm tt", culture),
        "F" => format_datetime_custom(dt, "dddd, MMMM d, yyyy h:mm:ss tt", culture),
        "u" => dt.format("%Y-%m-%d %H:%M:%SZ").to_string(),
        s if s.len() > 1 || !matches!(s, "t" | "T" | "g" | "G" | "s" | "o" | "O") => format_datetime_custom(dt, s, culture),
        _ => format_datetime_pattern_basic(dt, fmt),
    }
}

fn format_datetime_pattern_basic(dt: chrono::NaiveDateTime, fmt: &str) -> String {
    match fmt {
        "d" => dt.format("%m/%d/%Y").to_string(),
        "D" => dt.format("%A, %B %d, %Y").to_string(),
        "t" => dt.format("%I:%M %p").to_string(),
        "T" => dt.format("%I:%M:%S %p").to_string(),
        "g" => dt.format("%m/%d/%Y %I:%M %p").to_string(),
        "G" => dt.format("%m/%d/%Y %I:%M:%S %p").to_string(),
        "s" => dt.format("%Y-%m-%dT%H:%M:%S").to_string(),
        "o" | "O" => dt.format("%Y-%m-%dT%H:%M:%S%.6f").to_string(),
        custom => {
            // Translate common .NET/SQL Server date format tokens into chrono strftime
            let mut out = String::new();
            let chars: Vec<char> = custom.chars().collect();
            let mut i = 0;
            while i < chars.len() {
                let rem: String = chars[i..].iter().collect();
                if rem.starts_with("yyyy") {
                    out.push_str(&dt.format("%Y").to_string());
                    i += 4;
                } else if rem.starts_with("yy") {
                    out.push_str(&dt.format("%y").to_string());
                    i += 2;
                } else if rem.starts_with("MMMM") {
                    out.push_str(&dt.format("%B").to_string());
                    i += 4;
                } else if rem.starts_with("MMM") {
                    out.push_str(&dt.format("%b").to_string());
                    i += 3;
                } else if rem.starts_with("MM") {
                    out.push_str(&dt.format("%m").to_string());
                    i += 2;
                } else if rem.starts_with("dd") {
                    out.push_str(&dt.format("%d").to_string());
                    i += 2;
                } else if rem.starts_with("HH") {
                    out.push_str(&dt.format("%H").to_string());
                    i += 2;
                } else if rem.starts_with("hh") {
                    out.push_str(&dt.format("%I").to_string());
                    i += 2;
                } else if rem.starts_with("mm") {
                    out.push_str(&dt.format("%M").to_string());
                    i += 2;
                } else if rem.starts_with("ss") {
                    out.push_str(&dt.format("%S").to_string());
                    i += 2;
                } else if rem.starts_with("tt") {
                    out.push_str(&dt.format("%p").to_string());
                    i += 2;
                } else {
                    out.push(chars[i]);
                    i += 1;
                }
            }
            out
        }
    }
}

fn format_number_pattern(v: f64, fmt: &str, culture: &str) -> String {
    let trimmed = fmt.trim();
    let comma_dec = matches!(culture, "de-de" | "pt-br" | "fr-fr" | "es-es");
    let (thou_sep, dec_sep) = if comma_dec { ('.', ',') } else { (',', '.') };

    if let Some(first) = trimmed.chars().next() {
        let rest = &trimmed[first.len_utf8()..];
        let prec: Option<usize> = if rest.is_empty() {
            None
        } else {
            rest.parse::<usize>().ok()
        };
        if rest.is_empty() || prec.is_some() {
            match first {
                'N' | 'n' => {
                    let p = prec.unwrap_or(2);
                    return format_grouped(v, p, thou_sep, dec_sep);
                }
                'F' | 'f' => {
                    let p = prec.unwrap_or(2);
                    let s = format!("{:.*}", p, v);
                    return if comma_dec { s.replace('.', ",") } else { s };
                }
                'C' | 'c' => {
                    let p = prec.unwrap_or(2);
                    let sym = match culture {
                        "de-de" | "fr-fr" | "es-es" => "€",
                        "en-gb" => "£",
                        "pt-br" => "R$",
                        _ => "$",
                    };
                    let neg = v < 0.0;
                    let body = format_grouped(v.abs(), p, thou_sep, dec_sep);
                    return if neg {
                        format!("-{}{}", sym, body)
                    } else {
                        format!("{}{}", sym, body)
                    };
                }
                'P' | 'p' => {
                    let p = prec.unwrap_or(2);
                    let body = format_grouped(v * 100.0, p, thou_sep, dec_sep);
                    return format!("{}%", body);
                }
                'D' | 'd' => {
                    let width = prec.unwrap_or(0);
                    let iv = v.trunc() as i64;
                    if iv < 0 {
                        return format!("-{:0width$}", iv.unsigned_abs(), width = width);
                    }
                    return format!("{:0width$}", iv, width = width);
                }
                'X' => {
                    let width = prec.unwrap_or(0);
                    return format!("{:0width$X}", v.trunc() as i64, width = width);
                }
                'x' => {
                    let width = prec.unwrap_or(0);
                    return format!("{:0width$x}", v.trunc() as i64, width = width);
                }
                _ => {}
            }
        }
    }

    // Custom format like "#,##0.00" or "0.00"
    let has_commas = trimmed.contains(',');
    let frac_digits = trimmed
        .split_once('.')
        .map(|(_, f)| f.chars().filter(|&c| c == '0' || c == '#').count())
        .unwrap_or(0);
    if has_commas {
        format_grouped(v, frac_digits, thou_sep, dec_sep)
    } else {
        let s = format!("{:.*}", frac_digits, v);
        if comma_dec {
            s.replace('.', ",")
        } else {
            s
        }
    }
}

fn format_grouped(v: f64, decimals: usize, thou_sep: char, dec_sep: char) -> String {
    let neg = v < 0.0;
    let raw = format!("{:.*}", decimals, v.abs());
    let (int_part, frac_part) = match raw.split_once('.') {
        Some((i, f)) => (i, Some(f)),
        None => (raw.as_str(), None),
    };
    let mut grouped = String::new();
    let len = int_part.len();
    for (idx, ch) in int_part.chars().enumerate() {
        if idx > 0 && (len - idx) % 3 == 0 {
            grouped.push(thou_sep);
        }
        grouped.push(ch);
    }
    let mut out = String::new();
    if neg {
        out.push('-');
    }
    out.push_str(&grouped);
    if let Some(f) = frac_part {
        out.push(dec_sep);
        out.push_str(f);
    }
    out
}
