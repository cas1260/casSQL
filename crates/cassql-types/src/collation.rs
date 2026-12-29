use cassql_core::{CasError, CasResult};
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;

use crate::decimal::SqlDecimal;
use crate::SqlValue;

/// SQL Server collations supported by casSQL.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum Collation {
    /// Default SQL Server collation: case-insensitive, accent-sensitive.
    #[default]
    SqlLatin1GeneralCp1CiAs,
    /// Case-sensitive, accent-sensitive dictionary collation.
    SqlLatin1GeneralCp1CsAs,
    /// Binary code-point comparison (case-sensitive, exact).
    Latin1GeneralBin2,
    /// UTF-8 case-insensitive, accent-sensitive collation.
    Utf8CiAs,
    /// Case-insensitive, accent-insensitive (`Latin1_General_CI_AI`).
    SqlLatin1GeneralCp1CiAi,
}

/// Latin-1 letter without its diacritic (input already lowercase).
fn strip_accent(c: char) -> char {
    match c {
        'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' | 'ā' | 'ă' | 'ą' => 'a',
        'ç' | 'ć' | 'č' => 'c',
        'è' | 'é' | 'ê' | 'ë' | 'ē' | 'ę' | 'ě' => 'e',
        'ì' | 'í' | 'î' | 'ï' | 'ī' => 'i',
        'ñ' | 'ń' | 'ň' => 'n',
        'ò' | 'ó' | 'ô' | 'õ' | 'ö' | 'ø' | 'ō' => 'o',
        'ù' | 'ú' | 'û' | 'ü' | 'ū' | 'ů' => 'u',
        'ý' | 'ÿ' => 'y',
        'š' | 'ś' => 's',
        'ž' | 'ź' | 'ż' => 'z',
        other => other,
    }
}

/// (primary base letter, accent weight) of a character, case-folded.
/// É a regra do `=`: toda chave ou hash que tenha de concordar com ele chama esta função.
pub fn fold_char(c: char) -> (char, u32) {
    // A única letra cuja minúscula são duas (`i` e o ponto): sem isto, virava um `i` comum.
    if c == 'İ' {
        return ('i', c as u32);
    }
    let l = c.to_lowercase().next().unwrap_or(c);
    let b = strip_accent(l);
    (b, if b == l { 0 } else { l as u32 })
}

/// Dictionary comparison: primary (base letters), then accents, then case (lowercase first).
fn cmp_dictionary(a: &str, b: &str, accent_sensitive: bool, case_sensitive: bool) -> Ordering {
    let ta = a.trim_end_matches(' ');
    let tb = b.trim_end_matches(' ');
    let fa: Vec<(char, u32)> = ta.chars().map(fold_char).collect();
    let fb: Vec<(char, u32)> = tb.chars().map(fold_char).collect();
    for (x, y) in fa.iter().zip(fb.iter()) {
        if x.0 != y.0 {
            return x.0.cmp(&y.0);
        }
    }
    if fa.len() != fb.len() {
        return fa.len().cmp(&fb.len());
    }
    if accent_sensitive {
        for (x, y) in fa.iter().zip(fb.iter()) {
            if x.1 != y.1 {
                return x.1.cmp(&y.1);
            }
        }
    }
    if case_sensitive {
        for (ca, cb) in ta.chars().zip(tb.chars()) {
            if ca != cb {
                return match (ca.is_uppercase(), cb.is_uppercase()) {
                    (false, true) => Ordering::Less,
                    (true, false) => Ordering::Greater,
                    _ => ca.cmp(&cb),
                };
            }
        }
    }
    Ordering::Equal
}

impl Collation {
    /// A página de códigos é independente das regras de comparação implementadas.
    pub fn uses_utf8(name: &str) -> bool {
        let name = name.trim();
        name.eq_ignore_ascii_case("utf8_ci_as") || name.eq_ignore_ascii_case("sql_utf8_ci_as")
            || name.as_bytes().get(name.len().saturating_sub(5)..).is_some_and(|end| end.eq_ignore_ascii_case(b"_UTF8"))
    }

    pub fn from_name(name: &str) -> Option<Self> {
        let norm = name.trim().to_ascii_lowercase();
        match norm.as_str() {
            "sql_latin1_general_cp1_ci_as" | "latin1_general_ci_as" | "ci_as" => {
                Some(Collation::SqlLatin1GeneralCp1CiAs)
            }
            "latin1_general_ci_ai" | "sql_latin1_general_cp1_ci_ai" | "ci_ai" => {
                Some(Collation::SqlLatin1GeneralCp1CiAi)
            }
            "sql_latin1_general_cp1_cs_as" | "latin1_general_cs_as" | "cs_as" => {
                Some(Collation::SqlLatin1GeneralCp1CsAs)
            }
            "latin1_general_bin2" | "latin1_general_bin" | "bin2" | "bin" => {
                Some(Collation::Latin1GeneralBin2)
            }
            "utf8_ci_as" | "latin1_general_100_ci_as_sc_utf8" | "sql_utf8_ci_as" => {
                Some(Collation::Utf8CiAs)
            }
            _ => None,
        }
    }

    pub fn name(&self) -> &'static str {
        match self {
            Collation::SqlLatin1GeneralCp1CiAs => "SQL_Latin1_General_CP1_CI_AS",
            Collation::SqlLatin1GeneralCp1CsAs => "SQL_Latin1_General_CP1_CS_AS",
            Collation::Latin1GeneralBin2 => "Latin1_General_BIN2",
            Collation::Utf8CiAs => "Latin1_General_100_CI_AS_SC_UTF8",
            Collation::SqlLatin1GeneralCp1CiAi => "Latin1_General_CI_AI",
        }
    }

    pub fn is_case_sensitive(&self) -> bool {
        matches!(
            self,
            Collation::SqlLatin1GeneralCp1CsAs | Collation::Latin1GeneralBin2
        )
    }

    pub fn is_binary(&self) -> bool {
        matches!(self, Collation::Latin1GeneralBin2)
    }

    /// Compares two strings according to this collation.
    /// Non-binary SQL Server collations ignore trailing spaces during comparison.
    pub fn cmp(&self, a: &str, b: &str) -> Ordering {
        match self {
            Collation::Latin1GeneralBin2 => a.cmp(b),
            Collation::SqlLatin1GeneralCp1CiAs | Collation::Utf8CiAs => {
                cmp_dictionary(a, b, true, false)
            }
            Collation::SqlLatin1GeneralCp1CiAi => cmp_dictionary(a, b, false, false),
            // Dictionary order with case tiebreak ('a' < 'A' < 'b' < 'B').
            Collation::SqlLatin1GeneralCp1CsAs => cmp_dictionary(a, b, true, true),
        }
    }

    /// Collation-aware string equality.
    pub fn eq(&self, a: &str, b: &str) -> bool {
        self.cmp(a, b) == Ordering::Equal
    }

    /// SQL Server `LIKE` pattern matching supporting `%`, `_`, `[a-z]`, `[abc]`, `[^a-z]`, and `ESCAPE`.
    pub fn like(&self, text: &str, pattern: &str, escape: Option<char>) -> bool {
        let tokens = compile_like_pattern(pattern, escape);
        let chars: Vec<char> = text.chars().collect();
        self.match_tokens(&chars, &tokens)
    }

    /// Finds the 1-based character index of the first occurrence matching a SQL Server `PATINDEX` pattern.
    /// Returns 0 if no match is found.
    pub fn patindex(&self, pattern: &str, text: &str) -> usize {
        if pattern.is_empty() {
            return 0;
        }
        let tokens = compile_like_pattern(pattern, None);
        if tokens.is_empty() {
            return 0;
        }
        // Fast check if pattern doesn't match the full text at all
        let chars: Vec<char> = text.chars().collect();
        if !self.match_tokens(&chars, &tokens) {
            return 0;
        }
        // If pattern does not start with %, match must begin at position 1
        if !matches!(tokens.first(), Some(LikeToken::AnySeq)) {
            return 1;
        }
        // Strip leading AnySeq tokens to find earliest starting position in `chars`
        let mut start_tok = 0;
        while start_tok < tokens.len() && matches!(tokens[start_tok], LikeToken::AnySeq) {
            start_tok += 1;
        }
        if start_tok == tokens.len() {
            // Pattern is only '%'
            return if chars.is_empty() { 0 } else { 1 };
        }
        let sub_tokens = &tokens[start_tok..];
        for i in 0..=chars.len() {
            if self.match_tokens(&chars[i..], sub_tokens) {
                return i + 1;
            }
        }
        0
    }

    fn char_matches(&self, text_ch: char, pat_ch: char) -> bool {
        if self.is_case_sensitive() {
            text_ch == pat_ch
        } else if matches!(self, Collation::SqlLatin1GeneralCp1CiAi) {
            fold_char(text_ch).0 == fold_char(pat_ch).0
        } else {
            text_ch.to_lowercase().eq(pat_ch.to_lowercase())
        }
    }

    fn char_in_range(&self, text_ch: char, start: char, end: char) -> bool {
        if self.is_case_sensitive() {
            text_ch >= start && text_ch <= end
        } else {
            let t_lo: String = text_ch.to_lowercase().collect();
            let s_lo: String = start.to_lowercase().collect();
            let e_lo: String = end.to_lowercase().collect();
            t_lo >= s_lo && t_lo <= e_lo
        }
    }

    fn match_tokens(&self, text: &[char], tokens: &[LikeToken]) -> bool {
        let n = text.len();
        let m = tokens.len();
        // DP table: dp[j] = whether text[..i] matches tokens[..j]
        let mut prev = vec![false; m + 1];
        let mut curr = vec![false; m + 1];
        prev[0] = true;
        for j in 1..=m {
            if matches!(tokens[j - 1], LikeToken::AnySeq) {
                prev[j] = prev[j - 1];
            }
        }
        for &ch in text.iter().take(n) {
            curr.fill(false);
            for j in 1..=m {
                match &tokens[j - 1] {
                    LikeToken::AnySeq => {
                        curr[j] = curr[j - 1] || prev[j];
                    }
                    LikeToken::AnyOne => {
                        curr[j] = prev[j - 1];
                    }
                    LikeToken::Literal(p) => {
                        curr[j] = prev[j - 1] && self.char_matches(ch, *p);
                    }
                    LikeToken::CharClass { negated, items } => {
                        let matched = items.iter().any(|item| match item {
                            ClassItem::Single(c) => self.char_matches(ch, *c),
                            ClassItem::Range(a, b) => self.char_in_range(ch, *a, *b),
                        });
                        curr[j] = prev[j - 1] && if *negated { !matched } else { matched };
                    }
                }
            }
            std::mem::swap(&mut prev, &mut curr);
        }
        prev[m]
    }
}

#[derive(Debug, Clone)]
enum ClassItem {
    Single(char),
    Range(char, char),
}

#[derive(Debug, Clone)]
enum LikeToken {
    AnySeq,
    AnyOne,
    Literal(char),
    CharClass {
        negated: bool,
        items: Vec<ClassItem>,
    },
}

fn compile_like_pattern(pattern: &str, escape: Option<char>) -> Vec<LikeToken> {
    let chars: Vec<char> = pattern.chars().collect();
    let mut tokens = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        if Some(ch) == escape {
            if i + 1 < chars.len() {
                tokens.push(LikeToken::Literal(chars[i + 1]));
                i += 2;
            } else {
                tokens.push(LikeToken::Literal(ch));
                i += 1;
            }
            continue;
        }
        match ch {
            '%' => {
                if !matches!(tokens.last(), Some(LikeToken::AnySeq)) {
                    tokens.push(LikeToken::AnySeq);
                }
                i += 1;
            }
            '_' => {
                tokens.push(LikeToken::AnyOne);
                i += 1;
            }
            '[' => {
                // Find closing ']'
                if let Some(close_rel) = chars[i + 1..].iter().position(|&c| c == ']') {
                    let close_idx = i + 1 + close_rel;
                    let inner = &chars[i + 1..close_idx];
                    if inner.is_empty() {
                        tokens.push(LikeToken::Literal('['));
                        tokens.push(LikeToken::Literal(']'));
                    } else {
                        let (negated, slice) = if inner[0] == '^' {
                            (true, &inner[1..])
                        } else {
                            (false, inner)
                        };
                        let mut items = Vec::new();
                        let mut k = 0;
                        while k < slice.len() {
                            if k + 2 < slice.len() && slice[k + 1] == '-' {
                                items.push(ClassItem::Range(slice[k], slice[k + 2]));
                                k += 3;
                            } else {
                                items.push(ClassItem::Single(slice[k]));
                                k += 1;
                            }
                        }
                        tokens.push(LikeToken::CharClass { negated, items });
                    }
                    i = close_idx + 1;
                } else {
                    // Unclosed '[' treated literally
                    tokens.push(LikeToken::Literal('['));
                    i += 1;
                }
            }
            other => {
                tokens.push(LikeToken::Literal(other));
                i += 1;
            }
        }
    }
    tokens
}

/// SQL Server three-valued logic (TRUE / FALSE / UNKNOWN).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SqlBool {
    True,
    False,
    Unknown,
}

impl SqlBool {
    pub fn from_bool(b: bool) -> Self {
        if b {
            SqlBool::True
        } else {
            SqlBool::False
        }
    }

    pub fn from_option(opt: Option<bool>) -> Self {
        match opt {
            Some(true) => SqlBool::True,
            Some(false) => SqlBool::False,
            None => SqlBool::Unknown,
        }
    }

    pub fn to_option(self) -> Option<bool> {
        match self {
            SqlBool::True => Some(true),
            SqlBool::False => Some(false),
            SqlBool::Unknown => None,
        }
    }

    pub fn is_true(self) -> bool {
        matches!(self, SqlBool::True)
    }

    pub fn is_false(self) -> bool {
        matches!(self, SqlBool::False)
    }

    pub fn is_unknown(self) -> bool {
        matches!(self, SqlBool::Unknown)
    }

    /// SQL three-valued AND:
    /// FALSE AND anything = FALSE; TRUE AND TRUE = TRUE; otherwise UNKNOWN.
    pub fn and(self, rhs: SqlBool) -> SqlBool {
        match (self, rhs) {
            (SqlBool::False, _) | (_, SqlBool::False) => SqlBool::False,
            (SqlBool::True, SqlBool::True) => SqlBool::True,
            _ => SqlBool::Unknown,
        }
    }

    /// SQL three-valued OR:
    /// TRUE OR anything = TRUE; FALSE OR FALSE = FALSE; otherwise UNKNOWN.
    pub fn or(self, rhs: SqlBool) -> SqlBool {
        match (self, rhs) {
            (SqlBool::True, _) | (_, SqlBool::True) => SqlBool::True,
            (SqlBool::False, SqlBool::False) => SqlBool::False,
            _ => SqlBool::Unknown,
        }
    }

    /// SQL three-valued NOT:
    /// NOT TRUE = FALSE; NOT FALSE = TRUE; NOT UNKNOWN = UNKNOWN.
    #[allow(clippy::should_implement_trait)]
    pub fn not(self) -> SqlBool {
        match self {
            SqlBool::True => SqlBool::False,
            SqlBool::False => SqlBool::True,
            SqlBool::Unknown => SqlBool::Unknown,
        }
    }

    pub fn to_sql_value(self) -> SqlValue {
        match self {
            SqlBool::True => SqlValue::Bool(true),
            SqlBool::False => SqlValue::Bool(false),
            SqlBool::Unknown => SqlValue::Null,
        }
    }

    pub fn from_sql_value(v: &SqlValue) -> CasResult<Self> {
        if v.is_null() {
            return Ok(SqlBool::Unknown);
        }
        Ok(SqlBool::from_bool(v.to_bool()?))
    }
}

/// Compares two `SqlValue`s under SQL Server semantics, returning `Ok(None)` if either is NULL.
pub fn sql_cmp(a: &SqlValue, b: &SqlValue, collation: Collation) -> CasResult<Option<Ordering>> {
    if a.is_null() || b.is_null() {
        return Ok(None);
    }
    let ord = match (a, b) {
        (SqlValue::String(sa), SqlValue::String(sb)) => collation.cmp(sa, sb),
        (SqlValue::Bytes(ba), SqlValue::Bytes(bb)) => ba.cmp(bb),
        (SqlValue::Guid(ga), SqlValue::Guid(gb)) => ga.cmp(gb),
        (SqlValue::Bool(ba), SqlValue::Bool(bb)) => ba.cmp(bb),
        (SqlValue::Date(da), SqlValue::Date(db)) => da.cmp(db),
        (SqlValue::Time(ta), SqlValue::Time(tb)) => ta.cmp(tb),
        (SqlValue::DateTime(dta), SqlValue::DateTime(dtb)) => dta.cmp(dtb),
        (SqlValue::DateTimeOffset(ua, _), SqlValue::DateTimeOffset(ub, _)) => ua.cmp(ub),
        (SqlValue::Date(d), SqlValue::DateTime(dt)) => {
            let d_us = (*d as i64) * crate::datetime::TICKS_PER_DAY;
            d_us.cmp(dt)
        }
        (SqlValue::DateTime(dt), SqlValue::Date(d)) => {
            let d_us = (*d as i64) * crate::datetime::TICKS_PER_DAY;
            dt.cmp(&d_us)
        }
        // Numeric comparisons (exact decimal or float)
        (x, y) if is_numeric_or_bit(x) && is_numeric_or_bit(y) => {
            if matches!(x, SqlValue::F32(_) | SqlValue::F64(_))
                || matches!(y, SqlValue::F32(_) | SqlValue::F64(_))
            {
                let fx = x.to_f64()?;
                let fy = y.to_f64()?;
                fx.partial_cmp(&fy).unwrap_or(Ordering::Equal)
            } else {
                let dx = to_decimal_fast(x)?;
                let dy = to_decimal_fast(y)?;
                dx.cmp(&dy)
            }
        }
        // String vs numeric: promote string to numeric (SQL Server precedence)
        (SqlValue::String(_), y) if is_numeric_or_bit(y) => {
            let dx = str_to_decimal_245(a, y)?;
            let dy = to_decimal_fast(y)?;
            dx.cmp(&dy)
        }
        (x, SqlValue::String(_)) if is_numeric_or_bit(x) => {
            let dx = to_decimal_fast(x)?;
            let dy = str_to_decimal_245(b, x)?;
            dx.cmp(&dy)
        }
        // String vs temporal/guid: the string is implicitly converted to the other type (precedence)
        (SqlValue::String(_), y) if temporal_target(y).is_some() => {
            let cv = crate::convert::convert(a, &temporal_target(y).unwrap(), None)?;
            return sql_cmp(&cv, y, collation);
        }
        (x, SqlValue::String(_)) if temporal_target(x).is_some() => {
            let cv = crate::convert::convert(b, &temporal_target(x).unwrap(), None)?;
            return sql_cmp(x, &cv, collation);
        }
        _ => {
            return Err(CasError::Sql {
                number: 206,
                message: format!("Operand type clash: cannot compare {:?} and {:?}", a.sql_type(), b.sql_type()),
            });
        }
    };
    Ok(Some(ord))
}

/// `v` na forma em que `sql_cmp` o compara com um valor do tipo de `other`: dois valores são iguais quando as duas formas são. `None` se
/// não há essa forma. Cada caso chama a mesma conversão que `sql_cmp`; o que mudar lá muda aqui.
pub fn comparable(v: &SqlValue, other: &SqlValue) -> CasResult<Option<SqlValue>> {
    let float = |x: &SqlValue| matches!(x, SqlValue::F32(_) | SqlValue::F64(_));
    Ok(match (v, other) {
        (x, y) if is_numeric_or_bit(x) && is_numeric_or_bit(y) => {
            if float(x) || float(y) {
                // NaN é igual a tudo em `sql_cmp`, e nenhuma forma representa isso.
                Some(x.to_f64()?).filter(|f| !f.is_nan()).map(SqlValue::F64)
            } else {
                Some(to_decimal_fast(x)?.to_sql_value())
            }
        }
        (SqlValue::String(_), y) if is_numeric_or_bit(y) => Some(str_to_decimal_245(v, y)?.to_sql_value()),
        (x, SqlValue::String(_)) if is_numeric_or_bit(x) => Some(to_decimal_fast(x)?.to_sql_value()),
        (SqlValue::Date(d), SqlValue::DateTime(_)) => Some(SqlValue::DateTime((*d as i64) * crate::datetime::TICKS_PER_DAY)),
        (SqlValue::DateTime(_), SqlValue::Date(_)) => Some(v.clone()),
        (SqlValue::String(_), y) => match temporal_target(y) {
            Some(target) => Some(crate::convert::convert(v, &target, None)?),
            None => None,
        },
        (x, SqlValue::String(_)) if temporal_target(x).is_some() => Some(v.clone()),
        _ => None,
    })
}

/// Implicit string -> number conversion in a comparison; failure is error 245 naming the other operand's type.
fn str_to_decimal_245(s: &SqlValue, other: &SqlValue) -> CasResult<SqlDecimal> {
    // empty string compares as 0 for integer types
    if let SqlValue::String(t) = s {
        if t.trim().is_empty() {
            return Ok(SqlDecimal::from_i64(0));
        }
    }
    s.to_decimal().map_err(|_| {
        let tn = match other {
            SqlValue::Bool(_) => "bit",
            SqlValue::I8(_) => "tinyint",
            SqlValue::I16(_) => "smallint",
            SqlValue::I32(_) => "int",
            SqlValue::I64(_) => "bigint",
            SqlValue::F32(_) => "real",
            SqlValue::F64(_) => "float",
            _ => "numeric",
        };
        CasError::Sql {
            number: 245,
            message: format!(
                "Conversion failed when converting the varchar value '{}' to data type {}.",
                s.to_string_repr(),
                tn
            ),
        }
    })
}

fn temporal_target(v: &SqlValue) -> Option<crate::SqlType> {
    use crate::SqlType;
    match v {
        SqlValue::Date(_) => Some(SqlType::Date),
        SqlValue::Time(_) => Some(SqlType::Time { scale: 7 }),
        SqlValue::DateTime(_) => Some(SqlType::DateTime2 { scale: 7 }),
        SqlValue::DateTimeOffset(_, _) => Some(SqlType::DateTimeOffset { scale: 7 }),
        SqlValue::Guid(_) => Some(SqlType::UniqueIdentifier),
        _ => None,
    }
}

fn is_numeric_or_bit(v: &SqlValue) -> bool {
    matches!(
        v,
        SqlValue::Bool(_)
            | SqlValue::I8(_)
            | SqlValue::I16(_)
            | SqlValue::I32(_)
            | SqlValue::I64(_)
            | SqlValue::F32(_)
            | SqlValue::F64(_)
            | SqlValue::Decimal { .. }
    )
}

fn to_decimal_fast(v: &SqlValue) -> CasResult<SqlDecimal> {
    match v {
        SqlValue::Bool(b) => Ok(SqlDecimal::from_i64(if *b { 1 } else { 0 })),
        SqlValue::I8(x) => Ok(SqlDecimal::from_i64(*x as u8 as i64)),
        SqlValue::I16(x) => Ok(SqlDecimal::from_i64(*x as i64)),
        SqlValue::I32(x) => Ok(SqlDecimal::from_i64(*x as i64)),
        SqlValue::I64(x) => Ok(SqlDecimal::from_i64(*x)),
        SqlValue::Decimal { value, scale } => SqlDecimal::from_value_scale(*value, *scale),
        _ => v.to_decimal(),
    }
}

pub fn sql_eq(a: &SqlValue, b: &SqlValue, collation: Collation) -> CasResult<SqlBool> {
    Ok(SqlBool::from_option(
        sql_cmp(a, b, collation)?.map(|o| o == Ordering::Equal),
    ))
}

pub fn sql_ne(a: &SqlValue, b: &SqlValue, collation: Collation) -> CasResult<SqlBool> {
    Ok(SqlBool::from_option(
        sql_cmp(a, b, collation)?.map(|o| o != Ordering::Equal),
    ))
}

pub fn sql_lt(a: &SqlValue, b: &SqlValue, collation: Collation) -> CasResult<SqlBool> {
    Ok(SqlBool::from_option(
        sql_cmp(a, b, collation)?.map(|o| o == Ordering::Less),
    ))
}

pub fn sql_le(a: &SqlValue, b: &SqlValue, collation: Collation) -> CasResult<SqlBool> {
    Ok(SqlBool::from_option(
        sql_cmp(a, b, collation)?.map(|o| o != Ordering::Greater),
    ))
}

pub fn sql_gt(a: &SqlValue, b: &SqlValue, collation: Collation) -> CasResult<SqlBool> {
    Ok(SqlBool::from_option(
        sql_cmp(a, b, collation)?.map(|o| o == Ordering::Greater),
    ))
}

pub fn sql_ge(a: &SqlValue, b: &SqlValue, collation: Collation) -> CasResult<SqlBool> {
    Ok(SqlBool::from_option(
        sql_cmp(a, b, collation)?.map(|o| o != Ordering::Less),
    ))
}
