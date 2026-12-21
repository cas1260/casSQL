use cassql_core::{CasError, CasResult};
use cassql_types::{Collation, SqlValue};

use crate::{expect_args, expect_args_range, FuncContext};

/// Demais funções escalares novas do SQL Server 2025 (`BASE64_*`, `UNISTR`, `EDIT_DISTANCE*`, `JARO_WINKLER_*`).
/// As de vetor (`VECTOR_NORM`, `VECTOR_NORMALIZE`, `VECTORPROPERTY`) ficam em `cassql-exec` junto do `VECTOR_DISTANCE`.
pub fn eval_sql2025_func(
    name: &str,
    args: &[SqlValue],
    ctx: &FuncContext,
) -> Option<CasResult<SqlValue>> {
    match name {
        "BASE64_ENCODE" => Some(fn_base64_encode(args)),
        "BASE64_DECODE" => Some(fn_base64_decode(args)),
        "UNISTR" => Some(fn_unistr(args)),
        "EDIT_DISTANCE" => Some(fn_edit_distance(args, ctx.collation, ctx.spid as u16)),
        "EDIT_DISTANCE_SIMILARITY" => Some(fn_edit_distance_similarity(args, ctx.collation, ctx.spid as u16)),
        "JARO_WINKLER_DISTANCE" => Some(fuzzy2("JARO_WINKLER_DISTANCE", args, ctx.collation, |a, b| {
            SqlValue::F64(1.0 - jaro_winkler(a, b))
        })),
        "JARO_WINKLER_SIMILARITY" => Some(fuzzy2("JARO_WINKLER_SIMILARITY", args, ctx.collation, |a, b| {
            SqlValue::I32((jaro_winkler(a, b) * 100.0).round() as i32)
        })),
        _ => None,
    }
}

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
const B64_URL: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

fn bad_arg(func: &str, idx: usize, v: &SqlValue) -> CasError {
    let t = match v {
        SqlValue::String(_) => "varchar",
        SqlValue::Bytes(_) => "varbinary",
        SqlValue::Bool(_) => "bit",
        SqlValue::I8(_) => "tinyint",
        SqlValue::I16(_) => "smallint",
        SqlValue::I32(_) => "int",
        SqlValue::I64(_) => "bigint",
        SqlValue::F32(_) => "real",
        SqlValue::F64(_) => "float",
        SqlValue::Decimal { .. } => "decimal",
        SqlValue::Date(_) => "date",
        SqlValue::Time(_) => "time",
        SqlValue::DateTime(_) => "datetime2",
        SqlValue::DateTimeOffset(..) => "datetimeoffset",
        SqlValue::Guid(_) => "uniqueidentifier",
        SqlValue::Vector(_) => "vector",
        SqlValue::Null => "NULL",
    };
    CasError::Sql {
        number: 8116,
        message: format!("Argument data type {} is invalid for argument {} of {} function.", t, idx, func.to_ascii_lowercase()),
    }
}

/// `BASE64_ENCODE(varbinary [, url_safe])`: RFC 4648 tabela 1 com padding; url_safe usa a tabela 2 sem padding.
fn fn_base64_encode(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args_range("BASE64_ENCODE", args, 1, 2)?;
    if args.iter().any(|a| a.is_null()) {
        return Ok(SqlValue::Null);
    }
    let SqlValue::Bytes(bytes) = &args[0] else {
        return Err(bad_arg("BASE64_ENCODE", 1, &args[0]));
    };
    let url_safe = args.len() == 2 && args[1].to_i64()? != 0;
    let table = if url_safe { B64_URL } else { B64 };
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = chunk.iter().enumerate().fold(0u32, |acc, (i, b)| acc | (*b as u32) << (16 - 8 * i));
        for i in 0..=chunk.len() {
            out.push(table[(n >> (18 - 6 * i) & 63) as usize] as char);
        }
        if !url_safe {
            out.extend(std::iter::repeat_n('=', 3 - chunk.len()));
        }
    }
    Ok(SqlValue::String(out))
}

/// `BASE64_DECODE(varchar)`: aceita as tabelas 1 e 2 da RFC 4648, padding opcional e ignora `\n \r \t` e espaço.
fn fn_base64_decode(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args("BASE64_DECODE", args, 1)?;
    let s = match &args[0] {
        SqlValue::Null => return Ok(SqlValue::Null),
        SqlValue::String(s) => s,
        other => return Err(bad_arg("BASE64_DECODE", 1, other)),
    };
    // ponytail: o SQL Server distingue os estados 20/21/23 do erro 9803; CasError não carrega estado.
    let invalid = || CasError::Sql { number: 9803, message: "Invalid data for type \"Base64Decode\".".into() };
    let mut sextets = Vec::with_capacity(s.len());
    let mut pad = 0;
    for c in s.chars().filter(|c| !matches!(c, '\n' | '\r' | '\t' | ' ')) {
        let v = match c {
            'A'..='Z' => c as u8 - b'A',
            'a'..='z' => c as u8 - b'a' + 26,
            '0'..='9' => c as u8 - b'0' + 52,
            '+' | '-' => 62,
            '/' | '_' => 63,
            '=' => {
                pad += 1;
                continue;
            }
            _ => return Err(invalid()),
        };
        if pad > 0 {
            return Err(invalid()); // padding seguido de dado válido (estado 23)
        }
        sextets.push(v);
    }
    if pad > 2 || sextets.len() % 4 == 1 || (pad > 0 && !(sextets.len() + pad).is_multiple_of(4)) {
        return Err(invalid());
    }
    let mut out = Vec::with_capacity(sextets.len() * 3 / 4);
    for chunk in sextets.chunks(4) {
        let n = chunk.iter().enumerate().fold(0u32, |acc, (i, v)| acc | (*v as u32) << (18 - 6 * i));
        for i in 0..chunk.len() - 1 {
            out.push((n >> (16 - 8 * i)) as u8);
        }
    }
    Ok(SqlValue::Bytes(out))
}

/// `UNISTR(text [, escape])`: `<esc>XXXX` (unidade UTF-16; pares substitutos se combinam), `<esc>+XXXXXX` e
/// `<esc><esc>` (escape literal).
fn fn_unistr(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args_range("UNISTR", args, 1, 2)?;
    if args.iter().any(|a| a.is_null()) {
        return Ok(SqlValue::Null);
    }
    let esc = if args.len() == 2 {
        let e = args[1].to_string_repr();
        let mut it = e.chars();
        match (it.next(), it.next()) {
            (Some(c), None) if (' '..='~').contains(&c) => {
                if matches!(c, '+' | '\'' | '"' | ' ') || c.is_ascii_hexdigit() {
                    return Err(CasError::Sql {
                        number: 9842,
                        message: "Invalid Unicode escape character was provided. The <UESCAPE character> cannot be <plus sign> <single quote> <double quotes> <space> <hexit>.".into(),
                    });
                }
                c
            }
            _ => {
                return Err(CasError::Sql {
                    number: 9843,
                    message: format!("Unicode escape character '{}' is invalid. Unicode escape character should be of 1 character length and a code point ranging from U+0020 up to U+007E.", e),
                })
            }
        }
    } else {
        '\\'
    };
    let bad = || CasError::Sql {
        number: 9841,
        message: "An invalid Unicode escape sequence was specified in the input. Unicode escape sequences should be specified as <UESCAPE character>XXXX or <UESCAPE character>+XXXXXX where X is a <hexit>.".into(),
    };
    let chars: Vec<char> = args[0].to_string_repr().chars().collect();
    let hex = |i: usize, n: usize| -> Option<u32> {
        let h: String = chars.get(i..i + n)?.iter().collect();
        if h.chars().all(|c| c.is_ascii_hexdigit()) { u32::from_str_radix(&h, 16).ok() } else { None }
    };
    let mut out = String::with_capacity(chars.len());
    let mut i = 0;
    while i < chars.len() {
        if chars[i] != esc {
            out.push(chars[i]);
            i += 1;
            continue;
        }
        // `<esc><esc>` = o próprio caractere de escape (SQL padrão <Unicode character escape value>).
        if chars.get(i + 1) == Some(&esc) {
            out.push(esc);
            i += 2;
            continue;
        }
        let cp = if chars.get(i + 1) == Some(&'+') {
            i += 8;
            hex(i - 6, 6).ok_or_else(bad)?
        } else {
            let u = hex(i + 1, 4).ok_or_else(bad)?;
            i += 5;
            if (0xD800..0xDC00).contains(&u) {
                // alto substituto: exige `<esc>XXXX` baixo logo em seguida
                let lo = (chars.get(i) == Some(&esc)).then(|| hex(i + 1, 4)).flatten().filter(|l| (0xDC00..0xE000).contains(l)).ok_or_else(bad)?;
                i += 5;
                0x10000 + ((u - 0xD800) << 10) + (lo - 0xDC00)
            } else {
                u
            }
        };
        out.push(char::from_u32(cp).ok_or_else(bad)?);
    }
    Ok(SqlValue::String(out))
}

/// Maior entrada aceita pelas funções de correspondência aproximada: a documentação proíbe `varchar(max)` e
/// `nvarchar(max)`, e acima de 8000 caracteres o valor só pode ter vindo de um tipo `max`.
const FUZZY_MAX_CHARS: usize = 8000;

/// Converte os dois textos em chaves de comparação da collation (CI/AI/BIN): depois disso igualdade é `==`.
/// Erro 8116 se algum lado passar de 8000 caracteres.
/// ponytail: a chave de cada caractere distinto é o primeiro de `a..z` ou da forma minúscula igual a ele pela
/// collation (vale para as collations do motor, onde a igualdade é por caractere); collation nova pede revisão.
fn fuzzy_keys(name: &str, args: &[SqlValue], coll: Collation) -> CasResult<(Vec<char>, Vec<char>)> {
    let mut cache = std::collections::HashMap::new();
    let mut key = |c: char| -> char {
        *cache.entry(c).or_insert_with(|| {
            let (mut bx, mut by) = ([0u8; 4], [0u8; 4]);
            let s = c.encode_utf8(&mut bx);
            ('a'..='z').chain(c.to_lowercase().take(1)).find(|k| coll.eq(s, k.encode_utf8(&mut by))).unwrap_or(c)
        })
    };
    let mut side = |idx: usize| -> CasResult<Vec<char>> {
        let text = args[idx].to_string_repr();
        if text.chars().nth(FUZZY_MAX_CHARS).is_some() {
            let t = if text.chars().any(|c| c as u32 > 0xFF) { "nvarchar(max)" } else { "varchar(max)" };
            return Err(CasError::Sql {
                number: 8116,
                message: format!("Argument data type {} is invalid for argument {} of {} function.", t, idx + 1, name.to_ascii_lowercase()),
            });
        }
        Ok(text.chars().map(&mut key).collect())
    };
    Ok((side(0)?, side(1)?))
}

/// Distância de edição (inserção, remoção, substituição), limitada a `limit`: acima dele devolve `limit + 1`.
/// Faixa diagonal de `2*limit+1` células com saída antecipada; memória O(min(n, m)) (duas linhas).
/// ponytail: a página fala em Damerau-Levenshtein com transposição, mas os exemplos oficiais (Centre/Center,
/// Theatre/Theater, Metre/Meter = 2) só saem sem transposição; seguimos os exemplos.
fn edit_distance(a: &[char], b: &[char], limit: Option<usize>, canceled: &dyn Fn() -> bool) -> CasResult<usize> {
    // Prefixo e sufixo comuns não mudam a distância (as chaves já são a igualdade da collation). Como a distância
    // nunca passa do maior comprimento, min(d, limite + 1) é o mesmo antes e depois do corte.
    let pre = a.iter().zip(b).take_while(|(x, y)| x == y).count();
    let (a, b) = (&a[pre..], &b[pre..]);
    let suf = a.iter().rev().zip(b.iter().rev()).take_while(|(x, y)| x == y).count();
    let (a, b) = (&a[..a.len() - suf], &b[..b.len() - suf]);
    let (a, b) = if a.len() < b.len() { (b, a) } else { (a, b) };
    let (n, m) = (a.len(), b.len());
    let k = limit.unwrap_or(n).min(n);
    let inf = k + 1;
    if n - m > k {
        return Ok(inf);
    }
    let mut prev: Vec<usize> = (0..=m).map(|j| if j <= k { j } else { inf }).collect();
    let mut cur = vec![inf; m + 1];
    for i in 1..=n {
        // ATTENTION do cliente (8000 x 8000 leva segundos): consultado na 1ª linha da tabela e depois a cada 256; só a cada 256,
        // uma consulta com muitas chamadas de texto curto nunca consultava (QA SMO r20)
        if i % 256 == 1 && canceled() {
            return Err(CasError::Sql { number: 3617, message: "The batch was canceled by the client.".into() });
        }
        let (lo, hi) = (i.saturating_sub(k), (i + k).min(m));
        let mut row_min = inf;
        if lo == 0 {
            cur[0] = i.min(inf);
            row_min = cur[0];
        } else {
            cur[lo - 1] = inf;
        }
        for j in lo.max(1)..=hi {
            let v = (prev[j] + 1).min(cur[j - 1] + 1).min(prev[j - 1] + usize::from(a[i - 1] != b[j - 1])).min(inf);
            cur[j] = v;
            row_min = row_min.min(v);
        }
        if row_min > k {
            return Ok(inf);
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    Ok(prev[m])
}

/// `EDIT_DISTANCE(a, b [, maximum_distance])`: acima do máximo (>= 0) devolve máximo + 1; máximo NULL devolve NULL.
fn fn_edit_distance(args: &[SqlValue], coll: Collation, spid: u16) -> CasResult<SqlValue> {
    expect_args_range("EDIT_DISTANCE", args, 2, 3)?;
    if args.iter().any(|a| a.is_null()) {
        return Ok(SqlValue::Null);
    }
    let max = if args.len() == 3 { args[2].to_i64()? } else { -1 };
    let (a, b) = fuzzy_keys("EDIT_DISTANCE", args, coll)?;
    let limit = usize::try_from(max).ok();
    Ok(SqlValue::I32(edit_distance(&a, &b, limit, &|| cassql_types::cancel::requested(spid))? as i32))
}

/// `EDIT_DISTANCE_SIMILARITY(a, b)` = `(1 - distância / maior comprimento) * 100`, arredondado.
fn fn_edit_distance_similarity(args: &[SqlValue], coll: Collation, spid: u16) -> CasResult<SqlValue> {
    expect_args("EDIT_DISTANCE_SIMILARITY", args, 2)?;
    if args.iter().any(|a| a.is_null()) {
        return Ok(SqlValue::Null);
    }
    let (a, b) = fuzzy_keys("EDIT_DISTANCE_SIMILARITY", args, coll)?;
    let len = a.len().max(b.len());
    if len == 0 {
        return Ok(SqlValue::I32(100));
    }
    let same = len - edit_distance(&a, &b, None, &|| cassql_types::cancel::requested(spid))?;
    // round(100 * same / len) em inteiros: metade arredonda para cima (Organise/Organize 87,5 -> 88).
    Ok(SqlValue::I32(((200 * same + len) / (2 * len)) as i32))
}

fn fuzzy2(name: &str, args: &[SqlValue], coll: Collation, f: impl Fn(&[char], &[char]) -> SqlValue) -> CasResult<SqlValue> {
    expect_args(name, args, 2)?;
    if args.iter().any(|a| a.is_null()) {
        return Ok(SqlValue::Null);
    }
    let (a, b) = fuzzy_keys(name, args, coll)?;
    Ok(f(&a, &b))
}

/// Similaridade Jaro-Winkler (fator 0,1, prefixo comum de até 4 caracteres, sem limiar de boost: o exemplo
/// Microsoft/Msft = 0,491666666666667 só sai aplicando o prefixo mesmo com Jaro < 0,7).
/// Recebe chaves de `fuzzy_keys` (igualdade da collation já resolvida).
fn jaro_winkler(a: &[char], b: &[char]) -> f64 {
    let eq = |x: char, y: char| x == y;
    if a.is_empty() && b.is_empty() {
        return 1.0;
    }
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    let window = (a.len().max(b.len()) / 2).saturating_sub(1);
    let (mut ma, mut mb) = (vec![false; a.len()], vec![false; b.len()]);
    let mut m = 0usize;
    // Posições ainda livres de cada caractere de `b`, em ordem. Como o início da janela só cresce, a frente da
    // fila (descartadas as que ficaram para trás) é o primeiro j livre e igual na janela: o mesmo que a varredura
    // clássica, em O(n + m) em vez de O(n * janela).
    let mut free: std::collections::HashMap<char, std::collections::VecDeque<usize>> = std::collections::HashMap::new();
    for (j, c) in b.iter().enumerate() {
        free.entry(*c).or_default().push_back(j);
    }
    for (i, c) in a.iter().enumerate() {
        let Some(q) = free.get_mut(c) else { continue };
        let lo = i.saturating_sub(window);
        while q.front().is_some_and(|j| *j < lo) {
            q.pop_front();
        }
        if let Some(&j) = q.front().filter(|j| **j <= i + window) {
            q.pop_front();
            ma[i] = true;
            mb[j] = true;
            m += 1;
        }
    }
    if m == 0 {
        return 0.0;
    }
    let bm: Vec<char> = b.iter().zip(&mb).filter(|(_, f)| **f).map(|(c, _)| *c).collect();
    let am = a.iter().zip(&ma).filter(|(_, f)| **f).map(|(c, _)| *c);
    let t = am.zip(&bm).filter(|(x, y)| !eq(*x, **y)).count() as f64 / 2.0;
    let mf = m as f64;
    let jaro = (mf / a.len() as f64 + mf / b.len() as f64 + (mf - t) / mf) / 3.0;
    let prefix = a.iter().zip(b).take(4).take_while(|(x, y)| eq(**x, **y)).count() as f64;
    jaro + prefix * 0.1 * (1.0 - jaro)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::eval_function;

    fn s(x: &str) -> SqlValue {
        SqlValue::String(x.into())
    }
    fn call(name: &str, args: &[SqlValue]) -> CasResult<SqlValue> {
        eval_function(name, args, &FuncContext::default())
    }

    /// R15-J: `EDIT_DISTANCE` de 8000 x 8000 leva segundos; o ATTENTION do cliente interrompe com 3617.
    #[test]
    fn edit_distance_honra_cancelamento() {
        let spid = 30222u16;
        let ctx = FuncContext { spid: spid as i16, ..Default::default() };
        let (a, b) = (s(&"ab".repeat(4000)), s(&"ba".repeat(4000)));
        cassql_types::cancel::request(spid);
        let r1 = eval_function("EDIT_DISTANCE", &[a.clone(), b.clone()], &ctx);
        let r2 = eval_function("EDIT_DISTANCE_SIMILARITY", &[a, b], &ctx);
        cassql_types::cancel::clear(spid);
        assert!(matches!(r1, Err(CasError::Sql { number: 3617, .. })), "{r1:?}");
        assert!(matches!(r2, Err(CasError::Sql { number: 3617, .. })), "{r2:?}");
        // texto curto (uma chamada por linha numa consulta grande) também atende
        cassql_types::cancel::request(spid);
        let r3 = eval_function("EDIT_DISTANCE", &[s("abc"), s("abd")], &ctx);
        cassql_types::cancel::clear(spid);
        assert!(matches!(r3, Err(CasError::Sql { number: 3617, .. })), "{r3:?}");
        assert_eq!(eval_function("EDIT_DISTANCE", &[s("ab"), s("ba")], &ctx).unwrap(), SqlValue::I32(2));
    }
    fn num(r: CasResult<SqlValue>) -> i32 {
        match r {
            Err(CasError::Sql { number, .. }) => number,
            other => panic!("esperava erro, veio {other:?}"),
        }
    }

    /// Referência: Levenshtein completo, matriz inteira, sem atalhos.
    fn levenshtein_ref(a: &[char], b: &[char]) -> usize {
        let mut d = vec![vec![0usize; b.len() + 1]; a.len() + 1];
        for (i, row) in d.iter_mut().enumerate() {
            row[0] = i;
        }
        d[0] = (0..=b.len()).collect();
        for i in 1..=a.len() {
            for j in 1..=b.len() {
                d[i][j] = (d[i - 1][j] + 1).min(d[i][j - 1] + 1).min(d[i - 1][j - 1] + usize::from(a[i - 1] != b[j - 1]));
            }
        }
        d[a.len()][b.len()]
    }

    /// Referência: Jaro-Winkler com a varredura clássica da janela.
    fn jaro_winkler_ref(a: &[char], b: &[char]) -> f64 {
        if a.is_empty() && b.is_empty() {
            return 1.0;
        }
        if a.is_empty() || b.is_empty() {
            return 0.0;
        }
        let w = (a.len().max(b.len()) / 2).saturating_sub(1);
        let (mut ma, mut mb, mut m) = (vec![false; a.len()], vec![false; b.len()], 0usize);
        for i in 0..a.len() {
            for j in i.saturating_sub(w)..(i + w + 1).min(b.len()) {
                if !mb[j] && a[i] == b[j] {
                    (ma[i], mb[j], m) = (true, true, m + 1);
                    break;
                }
            }
        }
        if m == 0 {
            return 0.0;
        }
        let bm: Vec<char> = b.iter().zip(&mb).filter(|x| *x.1).map(|x| *x.0).collect();
        let t = a.iter().zip(&ma).filter(|x| *x.1).zip(&bm).filter(|((x, _), y)| *x != *y).count() as f64 / 2.0;
        let mf = m as f64;
        let j = (mf / a.len() as f64 + mf / b.len() as f64 + (mf - t) / mf) / 3.0;
        let p = a.iter().zip(b).take(4).take_while(|(x, y)| x == y).count() as f64;
        j + p * 0.1 * (1.0 - j)
    }

    #[test]
    fn edit_distance_e_jaro_iguais_a_referencia_para_pares_gerados() {
        // LCG determinístico; alfabeto pequeno para haver casamentos e quase-casamentos.
        let mut seed = 0x2545_F491_4F6C_DD1Du64;
        let mut next = |n: u64| {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (seed >> 33) % n
        };
        for _ in 0..600 {
            let a: Vec<char> = (0..next(25)).map(|_| (b'a' + next(4) as u8) as char).collect();
            let mut b = a.clone();
            for _ in 0..next(6) {
                let p = next(b.len() as u64 + 1) as usize;
                match next(3) {
                    0 => b.insert(p, (b'a' + next(4) as u8) as char),
                    1 if p < b.len() => drop(b.remove(p)),
                    _ if p < b.len() => b[p] = (b'a' + next(4) as u8) as char,
                    _ => b.push('d'),
                }
            }
            let full = levenshtein_ref(&a, &b);
            assert_eq!(edit_distance(&a, &b, None, &|| false).unwrap(), full, "{a:?}/{b:?}");
            for k in [0usize, 1, 2, 3, 5, 8, 30] {
                assert_eq!(edit_distance(&a, &b, Some(k), &|| false).unwrap(), full.min(k + 1), "{a:?}/{b:?} k={k}");
            }
            let (sa, sb): (String, String) = (a.iter().collect(), b.iter().collect());
            assert_eq!(
                call("EDIT_DISTANCE", &[s(&sa), s(&sb), SqlValue::I32(2)]).unwrap(),
                SqlValue::I32(full.min(3) as i32)
            );
            assert_eq!(jaro_winkler(&a, &b).to_bits(), jaro_winkler_ref(&a, &b).to_bits(), "{a:?}/{b:?}");
        }
    }

    #[test]
    fn fuzzy_limite_de_8000_e_tempo() {
        let x = |n: usize, c: &str| SqlValue::String(c.repeat(n));
        // exatamente 8000 é aceito; 8001 é tipo (max) => 8116
        assert_eq!(call("EDIT_DISTANCE", &[x(8000, "x"), x(8000, "x"), SqlValue::I32(0)]).unwrap(), SqlValue::I32(0));
        for f in ["EDIT_DISTANCE", "EDIT_DISTANCE_SIMILARITY", "JARO_WINKLER_DISTANCE", "JARO_WINKLER_SIMILARITY"] {
            match call(f, &[s("a"), x(8001, "y")]) {
                Err(CasError::Sql { number: 8116, message }) => assert_eq!(
                    message,
                    format!("Argument data type varchar(max) is invalid for argument 2 of {} function.", f.to_ascii_lowercase())
                ),
                other => panic!("{f}: {other:?}"),
            }
        }
        match call("EDIT_DISTANCE", &[x(8001, "ç"), s("a")]) {
            Err(CasError::Sql { number: 8116, message }) => assert!(message.starts_with("Argument data type varchar(max) is invalid for argument 1 of edit_distance"), "{message}"),
            other => panic!("{other:?}"),
        }
        match call("JARO_WINKLER_SIMILARITY", &[x(8001, "は"), s("a")]) {
            Err(CasError::Sql { number: 8116, message }) => assert!(message.starts_with("Argument data type nvarchar(max) "), "{message}"),
            other => panic!("{other:?}"),
        }
        // tempo: maximum_distance = 0 corta na hora; sem máximo fica abaixo do teto
        let t = std::time::Instant::now();
        assert_eq!(call("EDIT_DISTANCE", &[x(8000, "x"), x(8000, "y"), SqlValue::I32(0)]).unwrap(), SqlValue::I32(1));
        assert_eq!(call("EDIT_DISTANCE", &[x(8000, "x"), x(7000, "x"), SqlValue::I32(10)]).unwrap(), SqlValue::I32(11));
        assert!(t.elapsed().as_millis() < 500, "{:?}", t.elapsed());
        let t = std::time::Instant::now();
        assert_eq!(call("JARO_WINKLER_SIMILARITY", &[x(8000, "x"), x(8000, "y")]).unwrap(), SqlValue::I32(0));
        let d = call("JARO_WINKLER_DISTANCE", &[x(4000, "ab"), x(4000, "ba")]).unwrap();
        assert!(t.elapsed().as_millis() < 2000, "{:?}", t.elapsed());
        let (ab, ba): (Vec<char>, Vec<char>) = ("ab".repeat(4000).chars().collect(), "ba".repeat(4000).chars().collect());
        assert_eq!(d, SqlValue::F64(1.0 - jaro_winkler_ref(&ab, &ba)));
        let t = std::time::Instant::now();
        assert_eq!(call("EDIT_DISTANCE", &[x(8000, "x"), x(8000, "y")]).unwrap(), SqlValue::I32(8000));
        assert!(t.elapsed().as_secs() < 10, "{:?}", t.elapsed());
    }

    #[test]
    fn base64_exemplos_da_documentacao() {
        let b = |v: &[u8]| SqlValue::Bytes(v.to_vec());
        assert_eq!(call("BASE64_ENCODE", &[b(&[0xA9])]).unwrap(), s("qQ=="));
        assert_eq!(call("BASE64_ENCODE", &[b(b"hello world")]).unwrap(), s("aGVsbG8gd29ybGQ="));
        assert_eq!(call("BASE64_ENCODE", &[b(&[0xCA, 0xFE, 0xCA, 0xFE])]).unwrap(), s("yv7K/g=="));
        assert_eq!(call("BASE64_ENCODE", &[b(&[0xCA, 0xFE, 0xCA, 0xFE]), SqlValue::I32(1)]).unwrap(), s("yv7K_g"));
        assert_eq!(call("BASE64_ENCODE", &[SqlValue::Null]).unwrap(), SqlValue::Null);
        assert_eq!(call("BASE64_DECODE", &[s("qQ==")]).unwrap(), b(&[0xA9]));
        assert_eq!(call("BASE64_DECODE", &[s("yv7K/g==")]).unwrap(), b(&[0xCA, 0xFE, 0xCA, 0xFE]));
        assert_eq!(call("BASE64_DECODE", &[s("yv7K_g")]).unwrap(), b(&[0xCA, 0xFE, 0xCA, 0xFE]));
        assert_eq!(call("BASE64_DECODE", &[s("aGVs\r\n bG8g d29y\tbGQ=")]).unwrap(), b(b"hello world"));
        assert_eq!(num(call("BASE64_DECODE", &[s("qQ!!")])), 9803);
        assert_eq!(num(call("BASE64_DECODE", &[s("qQ===")])), 9803);
        assert_eq!(num(call("BASE64_DECODE", &[s("qQ==qQ==")])), 9803);
        assert_eq!(num(call("BASE64_DECODE", &[s("q")])), 9803);
        // ida e volta de todos os bytes
        let all: Vec<u8> = (0..=255).collect();
        let enc = call("BASE64_ENCODE", &[b(&all)]).unwrap();
        assert_eq!(call("BASE64_DECODE", &[enc]).unwrap(), b(&all));
    }

    #[test]
    fn unistr_exemplos_da_documentacao() {
        // A página mostra 😃 para os dois, mas D83D DE00 é U+1F600 (😀), igual a NCHAR(0xd83d) + NCHAR(0xde00).
        assert_eq!(call("UNISTR", &[s("Hello! \\D83D\\DE00")]).unwrap(), s("Hello! \u{1F600}"));
        assert_eq!(call("UNISTR", &[s("Hello! \\+01F603")]).unwrap(), s("Hello! 😃"));
        assert_eq!(call("UNISTR", &[s("ABC#00C0#0181#0187"), s("#")]).unwrap(), s("ABCÀƁƇ"));
        assert_eq!(call("UNISTR", &[s("I $2665 Azure SQL."), s("$")]).unwrap(), s("I ♥ Azure SQL."));
        assert_eq!(call("UNISTR", &[s("\\306F\\3044")]).unwrap(), s("はい"));
        assert_eq!(num(call("UNISTR", &[s("\\+1F603")])), 9841);
        assert_eq!(num(call("UNISTR", &[s("\\D83D")])), 9841);
        assert_eq!(num(call("UNISTR", &[s("\\12G4")])), 9841);
        assert_eq!(num(call("UNISTR", &[s("x"), s("+")])), 9842);
        assert_eq!(num(call("UNISTR", &[s("x"), s("##")])), 9843);
    }

    #[test]
    fn unistr_escape_dobrado_e_literal() {
        // MSSQLTips 11787: UNISTR(N'C:\\Logs') -> C:\Logs; vale para escape customizado também.
        assert_eq!(call("UNISTR", &[s("C:\\\\Logs")]).unwrap(), s("C:\\Logs"));
        assert_eq!(call("UNISTR", &[s("\\\\\\\\")]).unwrap(), s("\\\\"));
        assert_eq!(call("UNISTR", &[s("\\\\0041\\0041")]).unwrap(), s("\\0041A"));
        assert_eq!(call("UNISTR", &[s("a##b#0041"), s("#")]).unwrap(), s("a#bA"));
        assert_eq!(num(call("UNISTR", &[s("C:\\Logs")])), 9841);
    }

    #[test]
    fn substring_sem_length_start_extremo() {
        for st in [i64::MIN, i64::MIN + 1, -5, 0, 1] {
            assert_eq!(call("SUBSTRING", &[s("abc"), SqlValue::I64(st)]).unwrap(), s("abc"), "start={st}");
        }
        assert_eq!(call("SUBSTRING", &[s("abc"), SqlValue::I64(i64::MAX)]).unwrap(), s(""));
        assert_eq!(call("SUBSTRING", &[s("abc"), SqlValue::I64(i64::MIN), SqlValue::I64(i64::MAX)]).unwrap(), s(""));
        assert_eq!(call("SUBSTRING", &[s("abcdef"), SqlValue::I64(-1), SqlValue::I64(5)]).unwrap(), s("abc"));
        assert_eq!(call("SUBSTRING", &[s("abc"), SqlValue::I64(2), SqlValue::I64(i64::MAX)]).unwrap(), s("bc"));
        assert_eq!(call("SUBSTRING", &[SqlValue::Bytes(vec![1, 2, 3]), SqlValue::I64(i64::MIN)]).unwrap(), SqlValue::Bytes(vec![1, 2, 3]));
    }

    #[test]
    fn type_id_type_name_tipos_2025_e_legados() {
        for (n, id) in [("image", 34), ("text", 35), ("ntext", 99), ("vector", 255), ("sysname", 256), ("nvarchar", 231), ("json", 244)] {
            assert_eq!(call("TYPE_ID", &[s(n)]).unwrap(), SqlValue::I32(id), "{n}");
            assert_eq!(call("TYPE_NAME", &[SqlValue::I32(id)]).unwrap(), s(n), "{id}");
        }
    }

    #[test]
    fn substring_sem_length_e_dateadd_bigint() {
        // SUBSTRING: exemplos D e E da página
        assert_eq!(call("SUBSTRING", &[s("123abc"), SqlValue::I32(4)]).unwrap(), s("abc"));
        assert_eq!(call("SUBSTRING", &[s("123abc"), SqlValue::I32(4), SqlValue::Null]).unwrap(), SqlValue::Null);
        assert_eq!(call("SUBSTRING", &[s("abcdef"), SqlValue::I32(2), SqlValue::I32(3)]).unwrap(), s("bcd"));
        assert_eq!(call("SUBSTRING", &[s("123abc"), SqlValue::I32(-1)]).unwrap(), s("123abc"));
        assert_eq!(call("SUBSTRING", &[SqlValue::Bytes(vec![1, 2, 3]), SqlValue::I32(2)]).unwrap(), SqlValue::Bytes(vec![2, 3]));
        assert_eq!(num(call("SUBSTRING", &[s("x")])), 174);
        // DATEADD: number bigint
        let dt = s("2000-01-01");
        assert_eq!(
            call("DATEADD", &[s("second"), SqlValue::I64(3_000_000_000), dt.clone()]).unwrap().to_string_repr(),
            "2095-01-24 05:20:00"
        );
        // exemplos da página: fora do intervalo do tipo => 517
        for n in [2_147_483_647i64, -2_147_483_647] {
            let err = call("DATEADD", &[s("year"), SqlValue::I64(n), s("20240731")]).unwrap_err();
            assert_eq!(err.to_string(), CasError::Sql { number: 517, message: "Adding a value to a 'datetime' column caused an overflow.".into() }.to_string());
        }
        assert_eq!(num(call("DATEADD", &[s("year"), SqlValue::I32(8000), s("2015-01-31")])), 517);
        assert_eq!(num(call("DATEADD", &[s("year"), SqlValue::I32(-263), s("2015-01-31")])), 517); // datetime começa em 1753
        assert_eq!(num(call("DATEADD", &[s("day"), SqlValue::I64(i64::MAX), SqlValue::Date(0)])), 517);
        assert_eq!(call("DATEADD", &[s("year"), SqlValue::I32(7984), s("2015-01-31")]).unwrap().to_string_repr(), "9999-01-31 00:00:00");
        // bigint além do limite (Decimal) => 8115
        assert_eq!(num(call("DATEADD", &[s("nanosecond"), SqlValue::Decimal { value: 9_223_372_036_854_775_808, scale: 0 }, dt])), 8115);
    }

    #[test]
    fn fuzzy_exemplos_da_documentacao() {
        let ed = |a: &str, b: &str| call("EDIT_DISTANCE", &[s(a), s(b)]).unwrap();
        assert_eq!(ed("Colour", "Color"), SqlValue::I32(1));
        assert_eq!(ed("Chocolate", "Sweets"), SqlValue::I32(8));
        assert_eq!(call("EDIT_DISTANCE", &[s("Chocolate"), s("Sweets"), SqlValue::I32(2)]).unwrap(), SqlValue::I32(3));
        assert_eq!(call("EDIT_DISTANCE", &[s("Chocolate"), s("Sweets"), SqlValue::I32(-1)]).unwrap(), SqlValue::I32(8));
        assert_eq!(call("EDIT_DISTANCE", &[s("a"), s("b"), SqlValue::Null]).unwrap(), SqlValue::Null);
        // exemplo B da visão geral: sem transposição
        for (a, b, v) in [("Centre", "Center", 2), ("Theatre", "Theater", 2), ("Metre", "Meter", 2), ("Practise", "Practice", 1), ("Practice", "Practice", 0)] {
            assert_eq!(ed(a, b), SqlValue::I32(v), "{a}/{b}");
        }
        assert_eq!(ed("DWAYNE", "DUANE"), SqlValue::I32(2));
        assert_eq!(ed("CRATE", "TRACE"), SqlValue::I32(2));
        let eds = |a: &str, b: &str| call("EDIT_DISTANCE_SIMILARITY", &[s(a), s(b)]).unwrap();
        for (a, b, v) in [("Colour", "Color", 83), ("Travelling", "Traveling", 90), ("Aluminium", "Aluminum", 89), ("Organise", "Organize", 88), ("Defence", "Defense", 86), ("Catalogue", "Catalog", 78), ("Grey", "Gray", 75), ("Colour", "Yellow", 17), ("Microsoft", "Msft", 44), ("Black", "Red", 0), ("Regex", "Regex", 100)] {
            assert_eq!(eds(a, b), SqlValue::I32(v), "{a}/{b}");
        }
        let jwd = |a: &str, b: &str| call("JARO_WINKLER_DISTANCE", &[s(a), s(b)]).unwrap().to_f64().unwrap();
        for (a, b, v) in [("Colour", "Color", 0.0333333333333333), ("DWAYNE", "DUANE", 0.16), ("CRATE", "TRACE", 0.266666666666667), ("Black", "Red", 1.0), ("Colour", "Yellow", 0.444444444444445), ("Microsoft", "Msft", 0.491666666666667), ("Regex", "Regex", 0.0), ("Neighbour", "Neighbor", 0.0222222222222223), ("Theatre", "Theater", 0.0285714285714286), ("Metre", "Meter", 0.0466666666666667)] {
            assert!((jwd(a, b) - v).abs() < 1e-14, "{a}/{b}: {}", jwd(a, b));
        }
        let jws = |a: &str, b: &str| call("JARO_WINKLER_SIMILARITY", &[s(a), s(b)]).unwrap();
        for (a, b, v) in [("Colour", "Color", 97), ("Aluminium", "Aluminum", 98), ("Catalogue", "Catalog", 96), ("Metre", "Meter", 95), ("Organise", "Organize", 95), ("Analyse", "Analyze", 94), ("Practice", "Practice", 100)] {
            assert_eq!(jws(a, b), SqlValue::I32(v), "{a}/{b}");
        }
        assert_eq!(call("JARO_WINKLER_SIMILARITY", &[SqlValue::Null, s("x")]).unwrap(), SqlValue::Null);
        // collation padrão CI: caixa não conta; BIN2 conta
        assert_eq!(ed("ABC", "abc"), SqlValue::I32(0));
        let bin = FuncContext { collation: Collation::Latin1GeneralBin2, ..Default::default() };
        assert_eq!(eval_function("EDIT_DISTANCE", &[s("ABC"), s("abc")], &bin).unwrap(), SqlValue::I32(3));
    }
}
