//! Funções `REGEXP_*` do SQL Server 2025 (escalares + as duas TVFs) sobre o motor RE2 de `regex.rs`.
//! Fonte: https://learn.microsoft.com/en-us/sql/t-sql/functions/regexp-like-transact-sql?view=sql-server-ver17 e
//! páginas irmãs; erros 19300..19311 da tabela oficial "Database Engine events and errors (19000 to 20999)".
//! Posições em caracteres; argumento NULL => resultado NULL (TVF: nenhuma linha).

use cassql_core::version::DEFAULT_COMPATIBILITY_LEVEL;
use cassql_core::{CasError, CasResult};
use cassql_types::SqlValue;
use std::fmt::Write as _;
use std::rc::Rc;

use crate::regex::{Captures, Flags, MatchError, Regex, MAX_WORK};
use crate::string_funcs::MAX_REPEAT_OUTPUT_BYTES;
use crate::{expect_args_range, FuncContext};

/// Limite de `string_expression` e `string_replacement`: 2 MB contados em UTF-8 (erro 19311).
const MAX_INPUT_BYTES: usize = 2 * 1024 * 1024;
/// Limite de `pattern_expression` ("maximum character length of 8,000 bytes").
const MAX_PATTERN_BYTES: usize = 8000;
/// Limite do argumento `flags` (erro 19302).
const MAX_FLAGS: usize = 30;
/// Custo fixo de memória de uma linha materializada das TVFs (Vec de `SqlValue` + cabeçalhos das Strings), medido
/// pelo Neo em ~250 B. Somado ao conteúdo e limitado a 16 MiB: o pior caso (2 MB, padrão vazio) para com 8152
/// em ~67 mil linhas em vez de 2 milhões. ponytail: limita também usos legítimos com muitas linhas curtas
/// (> ~60 mil); subir exige TVF em fluxo (linhas sob demanda) em vez de `Vec` materializado.
const ROW_OVERHEAD_BYTES: usize = 250;

/// Consultado pelo motor durante a busca; `true` interrompe com 3617 (ATTENTION do cliente).
type Cancel<'a> = &'a dyn Fn() -> bool;

/// Funções escalares `REGEXP_*` do SQL Server 2025.
pub fn eval_regexp_func(
    name: &str,
    args: &[SqlValue],
    ctx: &FuncContext,
) -> Option<CasResult<SqlValue>> {
    let spid = ctx.spid as u16;
    let cancel = move || cassql_types::cancel::requested(spid);
    Some(match name {
        // Abaixo do nível 170 o REGEXP_LIKE nem existe (as demais funcionam em qualquer nível).
        "REGEXP_LIKE" if ctx.compat_level < DEFAULT_COMPATIBILITY_LEVEL => Err(CasError::Sql {
            number: 195,
            message: "'REGEXP_LIKE' is not a recognized built-in function name.".into(),
        }),
        "REGEXP_LIKE" => regexp_like(args, &cancel),
        "REGEXP_REPLACE" => regexp_replace(args, &cancel, MAX_REPEAT_OUTPUT_BYTES),
        "REGEXP_SUBSTR" => regexp_substr(args, &cancel),
        "REGEXP_INSTR" => regexp_instr(args, &cancel),
        "REGEXP_COUNT" => regexp_count(args, &cancel),
        _ => return None,
    })
}

fn regexp_like(args: &[SqlValue], cancel: Cancel) -> CasResult<SqlValue> {
    expect_args_range("REGEXP_LIKE", args, 2, 3)?;
    if args.iter().any(SqlValue::is_null) {
        return Ok(SqlValue::Null);
    }
    let text = text_arg(&args[0])?;
    let re = compile(&args[1], args.get(2))?;
    Ok(SqlValue::Bool(re.try_is_match(&text, cancel).map_err(match_err)?))
}

fn regexp_replace(args: &[SqlValue], cancel: Cancel, cap: usize) -> CasResult<SqlValue> {
    const F: &str = "REGEXP_REPLACE";
    expect_args_range(F, args, 2, 6)?;
    if args.iter().any(SqlValue::is_null) {
        return Ok(SqlValue::Null);
    }
    let text = text_arg(&args[0])?;
    let repl = args.get(2).map(SqlValue::to_string_repr).unwrap_or_default();
    check_input_size(&repl, "string_replacement")?;
    let repl: Vec<char> = repl.chars().collect();
    let start = int_arg(args, 3, 1, 1, "start", F)?;
    let occ = int_arg(args, 4, 0, 0, "occurrence", F)?;
    let re = compile(&args[1], args.get(5))?;
    let Some(start) = start_index(start, &text) else {
        return Ok(SqlValue::String(text.iter().collect()));
    };
    let groups = replacement_groups(&repl);
    let mut out: String = text[..start].iter().collect();
    let mut cursor = start;
    for (i, m) in matches(&re, &text, start, &groups, cancel).enumerate() {
        let m = m?;
        if occ != 0 && (i as i64) + 1 < occ {
            continue;
        }
        let (s, e) = span(&m, 0).unwrap_or((cursor, cursor));
        out.extend(&text[cursor..s]);
        rewrite(&mut out, &repl, &m, &text, cap)?;
        // Teto a cada casamento: literais e trecho intermediário somam no máximo 2 MB + 2 MB antes desta checagem.
        check_output(out.len(), cap, F)?;
        cursor = e;
        if occ != 0 {
            break;
        }
    }
    out.extend(&text[cursor..]);
    check_output(out.len(), cap, F)?;
    Ok(SqlValue::String(out))
}

fn regexp_substr(args: &[SqlValue], cancel: Cancel) -> CasResult<SqlValue> {
    const F: &str = "REGEXP_SUBSTR";
    expect_args_range(F, args, 2, 6)?;
    if args.iter().any(SqlValue::is_null) {
        return Ok(SqlValue::Null);
    }
    let text = text_arg(&args[0])?;
    let start = int_arg(args, 2, 1, 1, "start", F)?;
    let occ = int_arg(args, 3, 1, 1, "occurrence", F)?;
    let group = int_arg(args, 5, 0, 0, "group", F)? as usize;
    let re = compile(&args[1], args.get(4))?;
    let Some(start) = start_index(start, &text) else {
        return Ok(SqlValue::Null);
    };
    Ok(nth_match(&re, &text, start, occ, group, cancel)?
        .and_then(|m| span(&m, group))
        .map_or(SqlValue::Null, |(s, e)| SqlValue::String(text[s..e].iter().collect())))
}

fn regexp_instr(args: &[SqlValue], cancel: Cancel) -> CasResult<SqlValue> {
    const F: &str = "REGEXP_INSTR";
    expect_args_range(F, args, 2, 7)?;
    if args.iter().any(SqlValue::is_null) {
        return Ok(SqlValue::Null);
    }
    let text = text_arg(&args[0])?;
    let start = int_arg(args, 2, 1, 1, "start", F)?;
    let occ = int_arg(args, 3, 1, 1, "occurrence", F)?;
    let ret_end = int_arg(args, 4, 0, 0, "return_option", F)?;
    if ret_end > 1 {
        // ponytail: a doc só diz "returns error for any other value"; texto da família 19301 (número real não documentado).
        return Err(CasError::Sql {
            number: 19301,
            message: format!("'return_option' value should be less than or equal to 1 but '{}' is provided in '{}' function.", ret_end, F),
        });
    }
    let group = int_arg(args, 6, 0, 0, "group", F)? as usize;
    let re = compile(&args[1], args.get(5))?;
    let Some(start) = start_index(start, &text) else {
        return Ok(SqlValue::I32(0));
    };
    let pos = nth_match(&re, &text, start, occ, group, cancel)?
        .and_then(|m| span(&m, group))
        .map_or(0, |(s, e)| if ret_end == 1 { e + 1 } else { s + 1 });
    Ok(SqlValue::I32(pos as i32))
}

fn regexp_count(args: &[SqlValue], cancel: Cancel) -> CasResult<SqlValue> {
    const F: &str = "REGEXP_COUNT";
    expect_args_range(F, args, 2, 4)?;
    if args.iter().any(SqlValue::is_null) {
        return Ok(SqlValue::Null);
    }
    let text = text_arg(&args[0])?;
    let start = int_arg(args, 2, 1, 1, "start", F)?;
    let re = compile(&args[1], args.get(3))?;
    let mut n = 0i32;
    if let Some(s) = start_index(start, &text) {
        for m in matches(&re, &text, s, &[], cancel) {
            m?;
            n += 1;
        }
    }
    Ok(SqlValue::I32(n))
}

/// Linhas de `REGEXP_MATCHES(string, pattern [, flags])`:
/// `match_id` bigint, `start_position` int, `end_position` int, `match_value`, `substring_matches` (json).
/// `spid` = sessão consultada para cancelamento (ATTENTION).
pub fn regexp_matches(args: &[SqlValue], spid: u16) -> CasResult<Vec<Vec<SqlValue>>> {
    regexp_matches_capped(args, &|| cassql_types::cancel::requested(spid), MAX_REPEAT_OUTPUT_BYTES)
}

fn regexp_matches_capped(args: &[SqlValue], cancel: Cancel, cap: usize) -> CasResult<Vec<Vec<SqlValue>>> {
    const F: &str = "REGEXP_MATCHES";
    expect_args_range(F, args, 2, 3)?;
    if args.iter().any(SqlValue::is_null) {
        return Ok(Vec::new());
    }
    let text = text_arg(&args[0])?;
    let re = compile(&args[1], args.get(2))?;
    let groups = re.group_count();
    // substring_matches lista todos os grupos
    let all: Vec<usize> = (1..=groups).collect();
    let mut rows = Vec::new();
    let mut total = 0usize;
    for (i, m) in matches(&re, &text, 0, &all, cancel).enumerate() {
        let m = m?;
        let (s, e) = span(&m, 0).unwrap_or_default();
        let value: String = text[s..e].iter().collect();
        let base = total + ROW_OVERHEAD_BYTES + value.len();
        check_rows(base, cap, F)?;
        // JSON montado grupo a grupo, com o teto conferido a cada grupo: estoura antes de materializar o resto.
        let mut json = String::from("[");
        for g in 1..=groups {
            if g > 1 {
                json.push(',');
            }
            match span(&m, g) {
                Some((a, b)) => {
                    let v = serde_json::Value::String(text[a..b].iter().collect());
                    let _ = write!(json, "{{\"value\":{},\"start\":{},\"length\":{}}}", v, a + 1, b - a);
                }
                // ponytail: grupo que não participou; formato real não documentado.
                None => json.push_str("{\"value\":null,\"start\":null,\"length\":null}"),
            }
            check_rows(base + json.len() + 1, cap, F)?;
        }
        json.push(']');
        total = base + json.len();
        check_rows(total, cap, F)?;
        rows.push(vec![
            SqlValue::I64(i as i64 + 1),
            SqlValue::I32(s as i32 + 1),
            SqlValue::I32(e as i32),
            SqlValue::String(value),
            SqlValue::String(json),
        ]);
    }
    Ok(rows)
}

/// Linhas de `REGEXP_SPLIT_TO_TABLE(string, pattern [, flags])`: `value`, `ordinal` bigint (base 1).
/// `spid` = sessão consultada para cancelamento (ATTENTION).
pub fn regexp_split_to_table(args: &[SqlValue], spid: u16) -> CasResult<Vec<Vec<SqlValue>>> {
    split_impl(args, &|| cassql_types::cancel::requested(spid))
}

fn split_impl(args: &[SqlValue], cancel: Cancel) -> CasResult<Vec<Vec<SqlValue>>> {
    const F: &str = "REGEXP_SPLIT_TO_TABLE";
    expect_args_range(F, args, 2, 3)?;
    if args.iter().any(SqlValue::is_null) {
        return Ok(Vec::new());
    }
    let text = text_arg(&args[0])?;
    let re = compile(&args[1], args.get(2))?;
    let mut parts = Vec::new();
    let mut cursor = 0;
    let mut total = 0usize;
    for m in matches(&re, &text, 0, &[], cancel) {
        let m = m?;
        let (s, e) = span(&m, 0).unwrap_or((cursor, cursor));
        // Casamento vazio no início/fim do texto não separa nada (como o regexp_split_to_table do PostgreSQL).
        if s == e && (s == 0 || s == text.len()) {
            continue;
        }
        let piece: String = text[cursor..s].iter().collect();
        total += ROW_OVERHEAD_BYTES + piece.len();
        check_rows(total, MAX_REPEAT_OUTPUT_BYTES, F)?;
        parts.push(piece);
        cursor = e;
    }
    parts.push(text[cursor..].iter().collect());
    Ok(parts
        .into_iter()
        .enumerate()
        .map(|(i, v)| vec![SqlValue::String(v), SqlValue::I64(i as i64 + 1)])
        .collect())
}

fn text_arg(v: &SqlValue) -> CasResult<Vec<char>> {
    let s = v.to_string_repr();
    check_input_size(&s, "string_expression")?;
    Ok(s.chars().collect())
}

/// Erro 19311 se `s` passa de 2 MB em UTF-8.
fn check_input_size(s: &str, param: &str) -> CasResult<()> {
    if s.len() > MAX_INPUT_BYTES {
        return Err(CasError::Sql {
            number: 19311,
            message: format!("The input for '{}' exceeds the maximum allowed size of 2MB. Please ensure the input size is within the allowed limit and try again.", param),
        });
    }
    Ok(())
}

/// Erro 8152 (padrão do REPLICATE) quando a saída acumulada passa de `cap` bytes.
fn check_output(len: usize, cap: usize, func: &str) -> CasResult<()> {
    if len > cap {
        return Err(CasError::Sql {
            number: 8152,
            message: format!("{} output size exceeds maximum allowed limit ({} bytes).", func, cap),
        });
    }
    Ok(())
}

/// Erro 8152 das TVFs: o total (custo fixo por linha + bytes de conteúdo) passou de `cap`.
fn check_rows(total: usize, cap: usize, func: &str) -> CasResult<()> {
    if total > cap {
        return Err(CasError::Sql {
            number: 8152,
            message: format!("{} output exceeds the maximum allowed limit ({} bytes).", func, cap),
        });
    }
    Ok(())
}

/// Texto oficial do erro 8623 (página MSSQLSERVER_8623, "Message Text").
const TOO_COMPLEX_MSG: &str = "The query processor ran out of internal resources and could not produce a query plan. This is a rare event and only expected for extremely complex queries or queries that reference a very large number of tables or partitions. Please simplify the query. If you believe you've received this message in error, contact Customer Support Services for more information.";

fn match_err(e: MatchError) -> CasError {
    match e {
        MatchError::OutOfMemory => CasError::Sql {
            number: 701,
            message: "There is insufficient system memory in resource pool 'default' to run this query.".into(),
        },
        MatchError::Canceled => CasError::Sql { number: 3617, message: "The batch was canceled by the client.".into() },
        // ponytail: rede de segurança nossa. O RE2 do SQL Server resolve num DFA e nunca chega aqui; o teto de
        // trabalho da Pike VM (regex.rs MAX_WORK) usa o análogo oficial "complexo demais", o 8623
        // (https://learn.microsoft.com/en-us/sql/relational-databases/errors-events/mssqlserver-8623-database-engine-error?view=sql-server-ver17).
        MatchError::TooComplex => CasError::Sql { number: 8623, message: TOO_COMPLEX_MSG.into() },
    }
}

/// Argumento inteiro opcional `args[idx]` (ausente => `default`); abaixo de `min` => erro 19301.
fn int_arg(args: &[SqlValue], idx: usize, default: i64, min: i64, param: &str, func: &str) -> CasResult<i64> {
    let Some(v) = args.get(idx) else { return Ok(default) };
    let n = v.to_i64()?;
    if n < min {
        return Err(CasError::Sql {
            number: 19301,
            message: format!("'{}' value should be greater than or equal to {} but '{}' is provided in '{}' function.", param, min, n, func),
        });
    }
    Ok(n)
}

/// `start` (base 1) => índice base 0; `None` se passou do fim do texto.
fn start_index(start: i64, text: &[char]) -> Option<usize> {
    (start as usize <= text.len()).then(|| start as usize - 1)
}

fn parse_flags(v: Option<&SqlValue>) -> CasResult<Flags> {
    let mut f = Flags::default();
    let Some(v) = v else { return Ok(f) };
    let s = v.to_string_repr();
    // ' ' (vazio) vale o padrão 'c'; espaços à direita não contam (semântica de char/varchar).
    let s = s.trim_end_matches(' ');
    let n = s.chars().count();
    if n > MAX_FLAGS {
        return Err(CasError::Sql {
            number: 19302,
            message: format!("Maximum of '{}' flags can be provided. But you provided '{}' flags.", MAX_FLAGS, n),
        });
    }
    let bad: String = s.chars().filter(|c| !"cism".contains(*c)).collect();
    if !bad.is_empty() {
        return Err(CasError::Sql {
            number: 19303,
            message: format!("Invalid flag provided. '{}' are not valid flags. Only {{c,i,s,m}} flags are valid.", bad),
        });
    }
    for c in s.chars() {
        match c {
            'i' => f.case_insensitive = true,
            'c' => f.case_insensitive = false,
            'm' => f.multi_line = true,
            _ => f.dot_all = true,
        }
    }
    Ok(f)
}

// ponytail: cache de 1 entrada por thread (último padrão compilado com sucesso), só para programas até
// CACHE_MAX_BYTES, para não reter ~15 MB por thread. Padrões alternados na mesma consulta recompilam a cada linha;
// upgrade: LRU pequeno por thread ou compilar uma vez no plano quando o padrão é constante. O `Regex` guardado leva o
// scratch da VM (até POOL_KEEP_BYTES, 32 MiB, em `regex.rs`): fica retido enquanto a thread vive (o tokio encerra a
// thread de bloqueio ociosa em 10 s).
const CACHE_MAX_BYTES: usize = 256 << 10;
thread_local! {
    static LAST: std::cell::RefCell<Option<(String, Flags, Rc<Regex>)>> = const { std::cell::RefCell::new(None) };
}

fn compile(pattern: &SqlValue, flags: Option<&SqlValue>) -> CasResult<Rc<Regex>> {
    let flags = parse_flags(flags)?;
    let pat = pattern.to_string_repr();
    let hit = LAST.with(|c| c.borrow().as_ref().filter(|(p, f, _)| *f == flags && *p == pat).map(|(_, _, r)| r.clone()));
    if let Some(re) = hit {
        return Ok(re);
    }
    let re = Rc::new(compile_new(pat.clone(), flags)?);
    if re.approx_bytes() <= CACHE_MAX_BYTES {
        LAST.with(|c| *c.borrow_mut() = Some((pat, flags, re.clone())));
    }
    Ok(re)
}

fn compile_new(pat: String, flags: Flags) -> CasResult<Regex> {
    if pat.len() > MAX_PATTERN_BYTES {
        // ponytail: a doc limita o padrão a 8000 bytes mas não documenta o número do erro; família 19300.
        let head: String = pat.chars().take(64).collect();
        return Err(CasError::Sql {
            number: 19300,
            message: format!(
                "An invalid Pattern '{}...' was provided. Error 'pattern exceeds the maximum of {} bytes' occurred during evaluation of the Pattern.",
                head, MAX_PATTERN_BYTES
            ),
        });
    }
    Regex::new(&pat, flags).map_err(|e| CasError::Sql {
        number: 19300,
        message: format!("An invalid Pattern '{}' was provided. Error '{}' occurred during evaluation of the Pattern.", pat, e.message),
    })
}

fn span(m: &Captures, group: usize) -> Option<(usize, usize)> {
    m.spans.get(group).copied().flatten()
}

/// `group` 0 = só o casamento inteiro (nenhum grupo calculado).
fn nth_match(re: &Regex, text: &[char], start: usize, occ: i64, group: usize, cancel: Cancel) -> CasResult<Option<Captures>> {
    let groups = [group];
    let groups: &[usize] = if group > 0 { &groups } else { &[] };
    // `nth` descartava um `Err` (8623/3617/701) anterior ao n-ésimo casamento e a função respondia "sem casamento" (`0`/`NULL`),
    // que um `UPDATE` gravava (R15-A2)
    for (i, m) in matches(re, text, start, groups, cancel).enumerate() {
        let m = m?;
        if i as i64 + 1 == occ {
            return Ok(Some(m));
        }
    }
    Ok(None)
}

/// Grupos que o texto de substituição referencia (`\1`..`\9`); `\&` é o grupo 0, sempre calculado.
fn replacement_groups(repl: &[char]) -> Vec<usize> {
    let mut groups = Vec::new();
    let mut it = repl.iter();
    while let Some(&c) = it.next() {
        if c == '\\' {
            if let Some(g) = it.next().and_then(|d| d.to_digit(10)).filter(|&g| g > 0) {
                groups.push(g as usize);
            }
        }
    }
    groups
}

/// Casamentos sucessivos sem sobreposição a partir de `start`; casamento vazio colado ao fim do anterior é pulado
/// (mesma regra do `RE2::GlobalReplace`), o que garante avanço sem laço infinito. Só os grupos de `groups` são
/// calculados (custo proporcional a eles). Erro do motor (701/3617/8623) sai como `Err` e encerra a iteração.
fn matches<'a>(re: &'a Regex, text: &'a [char], start: usize, groups: &'a [usize], cancel: Cancel<'a>) -> Matches<'a> {
    Matches { re, text, pos: start, last_end: None, groups, cancel, done: false, work_left: MAX_CALL_WORK }
}

/// Teto de trabalho de uma chamada SQL inteira (todos os casamentos somados); cada busca segue limitada a `MAX_WORK`.
/// ponytail: 1,5 vez o caso documentado `(?s).*b|a` sobre 20 mil `a` (2.000.620.015 unidades, 6,5 s em release,
/// medido; o v21 respondia 20000 e com o teto da chamada igual ao da busca dava 8623): 3 bilhões, cerca de 10 s de CPU
/// por chamada. Subir exige um DFA.
const MAX_CALL_WORK: u64 = MAX_WORK + MAX_WORK / 2;
const _: () = assert!(MAX_CALL_WORK > 2_000_620_015, "o caso documentado de 20 mil caracteres tem de caber");

struct Matches<'a> {
    re: &'a Regex,
    text: &'a [char],
    pos: usize,
    last_end: Option<usize>,
    groups: &'a [usize],
    cancel: Cancel<'a>,
    done: bool,
    /// Orçamento de trabalho da chamada SQL inteira, descontado a cada busca (teto por chamada, não por casamento).
    work_left: u64,
}

impl Iterator for Matches<'_> {
    type Item = CasResult<Captures>;

    fn next(&mut self) -> Option<CasResult<Captures>> {
        while !self.done && self.pos <= self.text.len() {
            let m = match self.re.try_find_at_budget(self.text, self.pos, self.groups, self.cancel, &mut self.work_left) {
                Ok(Some(m)) => m,
                Ok(None) => break,
                Err(e) => {
                    self.done = true;
                    return Some(Err(match_err(e)));
                }
            };
            let (s, e) = span(&m, 0)?;
            if s == e && self.last_end == Some(s) {
                self.pos = s + 1;
                continue;
            }
            self.pos = e;
            self.last_end = Some(e);
            return Some(Ok(m));
        }
        self.done = true;
        None
    }
}

/// Texto de substituição: `\1`..`\9` = grupo (inexistente => vazio), `\&` = casamento inteiro, `\\` = barra.
/// Qualquer outro caractere (inclusive `&` sozinho) é literal. Cada grupo inserido confere o teto `cap`
/// (literais somam no máximo o tamanho do replacement, já limitado a 2 MB).
fn rewrite(out: &mut String, repl: &[char], m: &Captures, text: &[char], cap: usize) -> CasResult<()> {
    let mut it = repl.iter().peekable();
    while let Some(&c) = it.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        let group = match it.peek().copied().copied() {
            Some(d @ '1'..='9') => d.to_digit(10).map(|n| n as usize),
            Some('&') => Some(0),
            Some('\\') => None,
            _ => {
                out.push('\\');
                continue;
            }
        };
        it.next();
        match group {
            Some(g) => {
                if let Some((s, e)) = span(m, g) {
                    out.extend(&text[s..e]);
                    check_output(out.len(), cap, "REGEXP_REPLACE")?;
                }
            }
            None => out.push('\\'),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(x: &str) -> SqlValue {
        SqlValue::String(x.into())
    }
    fn i(n: i32) -> SqlValue {
        SqlValue::I32(n)
    }
    fn call(name: &str, args: &[SqlValue]) -> CasResult<SqlValue> {
        eval_regexp_func(name, args, &FuncContext::default()).expect("REGEXP_* reconhecida")
    }
    fn ok(name: &str, args: &[SqlValue]) -> SqlValue {
        call(name, args).unwrap()
    }
    fn err(name: &str, args: &[SqlValue]) -> (i32, String) {
        match call(name, args) {
            Err(CasError::Sql { number, message }) => (number, message),
            other => panic!("esperava erro, veio {:?}", other),
        }
    }

    /// Alocador do binário de teste que mede o pico de bytes vivos alocados pela thread corrente.
    struct Counting;
    thread_local! {
        static LIVE: std::cell::Cell<(isize, isize)> = const { std::cell::Cell::new((0, 0)) };
    }
    fn track(d: isize) {
        let _ = LIVE.try_with(|c| {
            let (live, peak) = c.get();
            c.set((live + d, peak.max(live + d)));
        });
    }
    unsafe impl std::alloc::GlobalAlloc for Counting {
        unsafe fn alloc(&self, l: std::alloc::Layout) -> *mut u8 {
            track(l.size() as isize);
            std::alloc::System.alloc(l)
        }
        unsafe fn dealloc(&self, p: *mut u8, l: std::alloc::Layout) {
            track(-(l.size() as isize));
            std::alloc::System.dealloc(p, l)
        }
        unsafe fn realloc(&self, p: *mut u8, l: std::alloc::Layout, n: usize) -> *mut u8 {
            track(n as isize - l.size() as isize);
            std::alloc::System.realloc(p, l, n)
        }
    }
    #[global_allocator]
    static ALLOC: Counting = Counting;

    /// Pico de bytes vivos (acima do início) desta thread durante `f`.
    fn peak_bytes<T>(f: impl FnOnce() -> T) -> (T, usize) {
        LIVE.with(|c| c.set((c.get().0, c.get().0)));
        let start = LIVE.with(|c| c.get().0);
        let r = f();
        (r, (LIVE.with(|c| c.get().1) - start).max(0) as usize)
    }

    /// Revisão P0: REGEXP_MATCHES montava o JSON de todos os grupos (3 cópias, `\u0001` = 6 bytes) antes de
    /// conferir o teto. 20 mil CHAR(1) com 199 grupos aninhados = ~24 MB de JSON por cópia; com teto de 1 MiB o
    /// erro 8152 tem de sair com o pico perto de teto + 1 grupo (~120 KB), não com dezenas de MB montados.
    #[test]
    fn p0_matches_json_checks_cap_per_group() {
        let text = s(&"\u{1}".repeat(20_000));
        let pat = s(&format!("{}.*{}", "(".repeat(199), ")".repeat(199)));
        let never = || false;
        let (r, peak) = peak_bytes(|| regexp_matches_capped(&[text, pat, s("s")], &never, 1 << 20));
        assert!(
            matches!(&r, Err(CasError::Sql { number: 8152, message }) if message == "REGEXP_MATCHES output exceeds the maximum allowed limit (1048576 bytes)."),
            "{:?}",
            r.as_ref().map(Vec::len)
        );
        assert!(peak < 4 << 20, "pico {peak} bytes: JSON montado além do teto");
    }

    /// Cache de 1 entrada: mesmo (padrão, flags) reaproveita; flags ou padrão diferentes recompilam; padrão
    /// grande não fica retido; erro de compilação não entra.
    #[test]
    fn compile_cache_one_entry() {
        let a = compile(&s("a+"), None).unwrap();
        assert!(Rc::ptr_eq(&a, &compile(&s("a+"), None).unwrap()));
        assert!(!Rc::ptr_eq(&a, &compile(&s("a+"), Some(&s("i"))).unwrap()));
        assert_eq!(ok("REGEXP_LIKE", &[s("A"), s("a+")]), SqlValue::Bool(false));
        assert_eq!(ok("REGEXP_LIKE", &[s("A"), s("a+"), s("i")]), SqlValue::Bool(true));
        let big = s(&format!("(?:{}q)", "[a-z]{1000}|".repeat(300)));
        let b = compile(&big, None).unwrap();
        assert!(b.approx_bytes() > CACHE_MAX_BYTES);
        assert!(!Rc::ptr_eq(&b, &compile(&big, None).unwrap()));
        assert_eq!(err("REGEXP_LIKE", &[s("x"), s("(")]).0, 19300);
        assert_eq!(err("REGEXP_LIKE", &[s("x"), s("(")]).0, 19300);
    }

    /// Revisão P1: o teto de trabalho vale para a chamada SQL inteira, não para cada busca. `(?s)a(?:.*b)?` sobre
    /// 2000 `a` custa ~O(n) por casamento e ~O(n²) no total: cada busca cabe em 1 milhão, a soma não.
    #[test]
    fn p1_work_budget_is_per_call() {
        let text: Vec<char> = "a".repeat(2000).chars().collect();
        let re = Regex::new("(?s)a(?:.*b)?", Flags::default()).unwrap();
        let never = || false;
        let mut it = matches(&re, &text, 0, &[], &never);
        it.work_left = 1_000_000;
        let first = it.next().unwrap().unwrap();
        assert_eq!(span(&first, 0), Some((0, 1)));
        let r: CasResult<Vec<_>> = it.collect();
        assert!(matches!(r, Err(CasError::Sql { number: 8623, .. })), "{:?}", r.map(|v| v.len() + 1));
        // orçamento real (MAX_WORK) responde
        assert_eq!(ok("REGEXP_COUNT", &[s(&"a".repeat(2000)), s("(?s)a(?:.*b)?")]), i(2000));
    }

    /// R15-A2: com `occurrence` > 1, o erro do motor (aqui o 3617 do cancelamento) num casamento anterior ao pedido tem de
    /// sair como erro; `Iterator::nth` o descartava e a função respondia `0`/`NULL`.
    #[test]
    fn nth_match_propaga_erro_do_motor() {
        let calls = std::cell::Cell::new(0u32);
        let cancel = || {
            calls.set(calls.get() + 1);
            calls.get() > 3
        };
        let r = regexp_instr(&[s(&"ab".repeat(5000)), s("b"), i(1), i(4000)], &cancel);
        assert!(matches!(r, Err(CasError::Sql { number: 3617, .. })), "{r:?}");
        calls.set(0);
        let r = regexp_substr(&[s(&"ab".repeat(5000)), s("b"), i(1), i(4000)], &cancel);
        assert!(matches!(r, Err(CasError::Sql { number: 3617, .. })), "{r:?}");
    }

    /// QA SMO r18: `(?s).*b|a` sobre 20 mil `a` tem de caber no teto da chamada (com o teto igual ao da busca dava 8623
    /// onde o v21 dava 20000). Mede o trabalho real em 2 mil (o custo é quadrático: 10x o texto = ~100x o trabalho) em vez de
    /// comparar com um número escrito à mão: se o custo por passo do motor subir, este teste quebra (R15-F).
    #[test]
    fn orcamento_da_chamada_cobre_o_caso_documentado() {
        let text: Vec<char> = "a".repeat(2000).chars().collect();
        let re = Regex::new("(?s).*b|a", Flags::default()).unwrap();
        let never = || false;
        let mut it = matches(&re, &text, 0, &[], &never);
        let casamentos: Vec<Captures> = it.by_ref().collect::<CasResult<_>>().unwrap();
        assert_eq!(casamentos.len(), 2000);
        let usado = MAX_CALL_WORK - it.work_left;
        assert!(usado * 100 < MAX_CALL_WORK, "20 mil caracteres custariam ~{} de {}", usado * 100, MAX_CALL_WORK);
    }


    #[test]
    fn regexp_replace_doc_examples() {
        let phone = s("123-456-7890");
        let pat = s(r"(\d{3})-(\d{3})-(\d{4})");
        assert_eq!(ok("REGEXP_REPLACE", &[phone.clone(), pat.clone(), s(r"(\1) \2-\3")]), s("(123) 456-7890"));
        // \4 além do número de grupos é ignorado
        assert_eq!(ok("REGEXP_REPLACE", &[phone, pat, s(r"(\1) (\4)-xxxx")]), s("(123) ()-xxxx"));
        // exemplos da página com dados próprios
        assert_eq!(ok("REGEXP_REPLACE", &[s("Banana Apple"), s("[ae]"), s("X"), i(1), i(0), s("i")]), s("BXnXnX XpplX"));
        assert_eq!(ok("REGEXP_REPLACE", &[s("My Dog and cat"), s("cat|dog"), s("pet"), i(1), i(1), s("i")]), s("My pet and cat"));
        assert_eq!(ok("REGEXP_REPLACE", &[s("555-123-4567"), s(r"\d{4}$"), s("****")]), s("555-123-****"));
        // padrão sem replacement remove os casamentos
        assert_eq!(ok("REGEXP_REPLACE", &[s("a1b22c"), s(r"\d")]), s("abc"));
    }

    #[test]
    fn regexp_replace_occurrence_start_backrefs_and_empty_matches() {
        assert_eq!(ok("REGEXP_REPLACE", &[s("A-B-C-D"), s("-"), s("/"), i(1), i(2)]), s("A-B/C-D"));
        assert_eq!(ok("REGEXP_REPLACE", &[s("Salle 12, étage 3"), s(r"\d+"), s(r"[\&]")]), s("Salle [12], étage [3]"));
        assert_eq!(ok("REGEXP_REPLACE", &[s("123-456"), s(r"\d+"), s("[&]")]), s("[&]-[&]"));
        assert_eq!(ok("REGEXP_REPLACE", &[s("ab"), s("(a)"), s(r"\\1")]), s(r"\1b"));
        // start: prefixo preservado; start além do fim devolve a string
        assert_eq!(ok("REGEXP_REPLACE", &[s("aaaa"), s("a"), s("b"), i(3)]), s("aabb"));
        assert_eq!(ok("REGEXP_REPLACE", &[s("abc"), s("a"), s("b"), i(4)]), s("abc"));
        // casamentos vazios avançam 1 caractere (regra do RE2 GlobalReplace)
        assert_eq!(ok("REGEXP_REPLACE", &[s("abc"), s("x*"), s("-")]), s("-a-b-c-"));
        assert_eq!(ok("REGEXP_REPLACE", &[s("baaac"), s("a*"), s("-")]), s("-b-c-"));
        assert_eq!(ok("REGEXP_REPLACE", &[SqlValue::Null, s("a")]), SqlValue::Null);
    }

    #[test]
    fn regexp_substr_doc_examples() {
        assert_eq!(ok("REGEXP_SUBSTR", &[s("user@contoso.com"), s("@(.+)$"), i(1), i(1), s("i"), i(1)]), s("contoso.com"));
        assert_eq!(ok("REGEXP_SUBSTR", &[s("This is an apple"), s(r"\b[aeiou]\w*"), i(1), i(1), s("i")]), s("is"));
        assert_eq!(ok("REGEXP_SUBSTR", &[s("4111111111111111"), s(r"\d{4}$")]), s("1111"));
        assert_eq!(ok("REGEXP_SUBSTR", &[s("xaaab"), s("a+?b")]), s("aaab"));
        assert_eq!(ok("REGEXP_SUBSTR", &[s("a1 b2 c3"), s(r"\w\d"), i(1), i(3)]), s("c3"));
        assert_eq!(ok("REGEXP_SUBSTR", &[s("abc"), s("z")]), SqlValue::Null);
        assert_eq!(ok("REGEXP_SUBSTR", &[s("abc"), s("a"), i(4)]), SqlValue::Null);
        assert_eq!(ok("REGEXP_SUBSTR", &[s("abc"), s("(a)"), i(1), i(1), s("c"), i(2)]), SqlValue::Null);
    }

    #[test]
    fn regexp_instr_doc_examples() {
        assert_eq!(ok("REGEXP_INSTR", &[s("Product 123 v2"), s(r"\d+")]), i(9));
        assert_eq!(ok("REGEXP_INSTR", &[s("Banana"), s("a"), i(1), i(3), i(0), s("i")]), i(6));
        assert_eq!(ok("REGEXP_INSTR", &[s("the table"), s("t.*?e"), i(1), i(1), i(1)]), i(4));
        assert_eq!(ok("REGEXP_INSTR", &[s("abcdef"), s("cd"), i(1), i(1), i(1)]), i(5));
        assert_eq!(ok("REGEXP_INSTR", &[s("abcdef"), s("cd"), i(7)]), i(0));
        assert_eq!(ok("REGEXP_INSTR", &[s("abc1234567890987654321"), s(r"(\d{1})(\d{2})"), i(1), i(2), i(0), s(""), i(2)]), i(8));
        // group além do número de grupos => 0
        assert_eq!(ok("REGEXP_INSTR", &[s("abc"), s("(b)"), i(1), i(1), i(0), s("c"), i(5)]), i(0));
        assert_eq!(err("REGEXP_INSTR", &[s("abc"), s("b"), i(1), i(1), i(2)]).0, 19301);
    }

    #[test]
    fn regexp_count_doc_examples() {
        assert_eq!(ok("REGEXP_COUNT", &[s("Banana"), s("a")]), i(3));
        assert_eq!(ok("REGEXP_COUNT", &[s("Running"), s("ing$")]), i(1));
        assert_eq!(ok("REGEXP_COUNT", &[s("Strength"), s("[^aeiou]{3}"), i(1), s("i")]), i(2));
        assert_eq!(ok("REGEXP_COUNT", &[s("Banana"), s("a"), i(7)]), i(0));
        assert_eq!(ok("REGEXP_COUNT", &[s("Banana"), s("a"), i(3)]), i(2));
    }

    #[test]
    fn regexp_like_flags_and_compat() {
        assert_eq!(ok("REGEXP_LIKE", &[s("Abby"), s("^A.*Y$"), s("i")]), SqlValue::Bool(true));
        assert_eq!(ok("REGEXP_LIKE", &[s("Abby"), s("^A.*Y$")]), SqlValue::Bool(false));
        assert_eq!(ok("REGEXP_LIKE", &[s("ABC"), s("abc"), s("ic")]), SqlValue::Bool(false));
        assert_eq!(ok("REGEXP_LIKE", &[s("ABC"), s("abc"), s("ci")]), SqlValue::Bool(true));
        assert_eq!(ok("REGEXP_LIKE", &[s("abc"), s("b"), s(" ")]), SqlValue::Bool(true));
        assert_eq!(ok("REGEXP_LIKE", &[SqlValue::Null, s("b")]), SqlValue::Null);
        assert_eq!(
            err("REGEXP_LIKE", &[s("x"), s("x"), s("I")]),
            (19303, "Invalid flag provided. 'I' are not valid flags. Only {c,i,s,m} flags are valid.".into())
        );
        assert_eq!(err("REGEXP_LIKE", &[s("x"), s("x"), s(&"c".repeat(31))]).0, 19302);
        let (n, msg) = err("REGEXP_LIKE", &[s("x"), s("(?<=a)b")]);
        assert_eq!(n, 19300);
        assert!(msg.starts_with("An invalid Pattern '(?<=a)b' was provided. Error '"), "{msg}");

        let old = FuncContext { compat_level: cassql_core::version::LEGACY_COMPATIBILITY_LEVEL, ..Default::default() };
        assert!(matches!(
            eval_regexp_func("REGEXP_LIKE", &[s("a"), s("a")], &old),
            Some(Err(CasError::Sql { number: 195, .. }))
        ));
        assert_eq!(eval_regexp_func("REGEXP_COUNT", &[s("aa"), s("a")], &old).unwrap().unwrap(), i(2));
    }

    #[test]
    fn regexp_argument_errors() {
        assert_eq!(
            err("REGEXP_SUBSTR", &[s("abc"), s("a"), i(0)]),
            (19301, "'start' value should be greater than or equal to 1 but '0' is provided in 'REGEXP_SUBSTR' function.".into())
        );
        assert_eq!(err("REGEXP_COUNT", &[s("abc"), s("a"), i(0)]).0, 19301);
        assert_eq!(err("REGEXP_REPLACE", &[s("abc"), s("a"), s(""), i(1), i(-1)]).0, 19301);
        assert_eq!(err("REGEXP_INSTR", &[s("abc"), s("a"), i(1), i(0)]).0, 19301);
        assert_eq!(err("REGEXP_COUNT", &[s("abc")]).0, 174);
        assert_eq!(err("REGEXP_COUNT", &[s(&"a".repeat(MAX_INPUT_BYTES + 1)), s("a")]).0, 19311);
    }

    #[test]
    fn regexp_matches_doc_examples() {
        let rows = regexp_matches(&[s("Learning #AzureSQL #AzureSQLDB"), s("#([A-Za-z0-9_]+)")], 0).unwrap();
        assert_eq!(
            rows,
            vec![
                vec![SqlValue::I64(1), i(10), i(18), s("#AzureSQL"), s(r#"[{"value":"AzureSQL","start":11,"length":8}]"#)],
                vec![SqlValue::I64(2), i(20), i(30), s("#AzureSQLDB"), s(r#"[{"value":"AzureSQLDB","start":21,"length":10}]"#)],
            ]
        );
        let rows = regexp_matches(&[s("ABC"), s("^(A)(..)$")], 0).unwrap();
        assert_eq!(
            rows,
            vec![vec![
                SqlValue::I64(1),
                i(1),
                i(3),
                s("ABC"),
                s(r#"[{"value":"A","start":1,"length":1},{"value":"BC","start":2,"length":2}]"#)
            ]]
        );
        assert!(regexp_matches(&[s("abc"), s("z")], 0).unwrap().is_empty());
    }

    #[test]
    fn regexp_split_to_table_doc_example() {
        let rows = regexp_split_to_table(&[s("the quick brown fox jumps over the lazy dog"), s(r"\s+")], 0).unwrap();
        let words = ["the", "quick", "brown", "fox", "jumps", "over", "the", "lazy", "dog"];
        assert_eq!(
            rows,
            words.iter().enumerate().map(|(n, w)| vec![s(w), SqlValue::I64(n as i64 + 1)]).collect::<Vec<_>>()
        );
        assert_eq!(
            regexp_split_to_table(&[s("SQL, Python, Java, JavaScript"), s(r",\s*")], 0).unwrap().len(),
            4
        );
        // sem casamento: a string inteira
        assert_eq!(regexp_split_to_table(&[s("abc"), s(",")], 0).unwrap(), vec![vec![s("abc"), SqlValue::I64(1)]]);
    }

    #[test]
    fn p0_pattern_limit_8000_bytes() {
        let ok8000 = s(&"a".repeat(MAX_PATTERN_BYTES));
        assert_eq!(ok("REGEXP_COUNT", &[s("b"), ok8000]), i(0));
        let (n, msg) = err("REGEXP_COUNT", &[s("b"), s(&"a".repeat(MAX_PATTERN_BYTES + 1))]);
        assert_eq!(n, 19300);
        assert_eq!(
            msg,
            format!(
                "An invalid Pattern '{}...' was provided. Error 'pattern exceeds the maximum of 8000 bytes' occurred during evaluation of the Pattern.",
                "a".repeat(64)
            )
        );
    }

    #[test]
    fn p0_replacement_input_limit_2mb() {
        let big = s(&"x".repeat(MAX_INPUT_BYTES + 1));
        let (n, msg) = err("REGEXP_REPLACE", &[s("abc"), s("b"), big]);
        assert_eq!(n, 19311);
        assert!(msg.starts_with("The input for 'string_replacement' exceeds the maximum allowed size of 2MB."), "{msg}");
        assert_eq!(ok("REGEXP_REPLACE", &[s("abc"), s("b"), s(&"x".repeat(MAX_INPUT_BYTES))]).to_string_repr().len(), MAX_INPUT_BYTES + 2);
    }

    #[test]
    fn p0_output_caps_8152() {
        let never = || false;
        // caso medido pelo Neo (20 012 000 caracteres) com teto real de 16 MiB
        let (n, msg) = match regexp_replace(&[s(&"a".repeat(2000)), s(""), s(&"x".repeat(10000))], &never, MAX_REPEAT_OUTPUT_BYTES) {
            Err(CasError::Sql { number, message }) => (number, message),
            other => panic!("{other:?}"),
        };
        assert_eq!(
            (n, msg.as_str()),
            (8152, "REGEXP_REPLACE output size exceeds maximum allowed limit (16777216 bytes).")
        );
        // teto reduzido: um único `\&` repetido estoura dentro do rewrite, antes de acumular a substituição inteira
        let r = regexp_replace(&[s("abcdefghij"), s(".+"), s(&r"\&".repeat(100))], &never, 50);
        assert!(matches!(r, Err(CasError::Sql { number: 8152, .. })), "{r:?}");
        assert_eq!(regexp_replace(&[s("ab"), s("b"), s("x")], &never, 2).unwrap(), s("ax"));
        assert!(matches!(regexp_replace(&[s("ab"), s("b"), s("xy")], &never, 2), Err(CasError::Sql { number: 8152, .. })));
        // TVF REGEXP_MATCHES: soma de bytes das linhas
        let r = regexp_matches_capped(&[s("aaaa"), s("(a)")], &never, 10);
        assert!(matches!(r, Err(CasError::Sql { number: 8152, .. })), "{r:?}");
        // 4 linhas x (250 de custo fixo + 1 + 2) = 1012 bytes
        assert_eq!(regexp_matches_capped(&[s("aaaa"), s("a")], &never, 1012).unwrap().len(), 4);
        assert!(matches!(regexp_matches_capped(&[s("aaaa"), s("a")], &never, 1011), Err(CasError::Sql { number: 8152, .. })));
    }

    /// P1 do Neo: 2 MB com padrão vazio = 2 milhões de linhas; deve falhar rápido com 8152, sem materializar tudo.
    #[test]
    fn p1_tvf_row_cost_cap_2mb() {
        let big = s(&"a".repeat(MAX_INPUT_BYTES));
        let t = std::time::Instant::now();
        let r = regexp_matches(&[big.clone(), s("")], 0);
        assert!(
            matches!(&r, Err(CasError::Sql { number: 8152, message }) if message == "REGEXP_MATCHES output exceeds the maximum allowed limit (16777216 bytes)."),
            "{:?}",
            r.as_ref().map(Vec::len)
        );
        let r = regexp_split_to_table(&[big, s("")], 0);
        assert!(matches!(&r, Err(CasError::Sql { number: 8152, .. })), "{:?}", r.as_ref().map(Vec::len));
        assert!(t.elapsed() < std::time::Duration::from_secs(30), "{:?}", t.elapsed());
        // uso legítimo continua: 2 MB em palavras de 99 letras => ~21 mil linhas
        let words = s(&format!("{} ", "a".repeat(99)).repeat(MAX_INPUT_BYTES / 100));
        assert_eq!(regexp_split_to_table(&[words, s(" ")], 0).unwrap().len(), MAX_INPUT_BYTES / 100 + 1);
    }

    /// Caso do Neo (243 s antes): `cargo test --release -p cassql-funcs neo_substr_1991 -- --ignored --nocapture`.
    #[test]
    #[ignore = "medição em release"]
    fn neo_substr_1991_groups_release() {
        let pat = format!("(?:{}(a))+", "(a)|".repeat(1990));
        let t = std::time::Instant::now();
        let r = ok("REGEXP_SUBSTR", &[s(&"a".repeat(20_000)), s(&pat), i(1), i(1), s("c"), i(1991)]);
        eprintln!("REGEXP_SUBSTR 1991 grupos: {:?} -> {:?}", t.elapsed(), r);
    }

    #[test]
    fn p0_cancel_maps_to_3617() {
        // cancel vira verdadeiro depois de algumas consultas: a busca para no meio do texto
        let calls = std::cell::Cell::new(0u32);
        let cancel = || {
            calls.set(calls.get() + 1);
            calls.get() > 3
        };
        let r = regexp_count(&[s(&"ab".repeat(1000)), s("b")], &cancel);
        assert!(
            matches!(&r, Err(CasError::Sql { number: 3617, message }) if message == "The batch was canceled by the client."),
            "{r:?}"
        );
        assert!(calls.get() > 3);
        let r = split_impl(&[s("a b c"), s(" ")], &|| true);
        assert!(matches!(r, Err(CasError::Sql { number: 3617, .. })), "{r:?}");
        // via FuncContext: o spid da sessão marcado em cassql_types::cancel chega ao REGEXP_COUNT
        let spid = 30111u16;
        let ctx = FuncContext { spid: spid as i16, ..Default::default() };
        cassql_types::cancel::request(spid);
        let r = eval_regexp_func("REGEXP_COUNT", &[s("abc"), s("b")], &ctx).unwrap();
        cassql_types::cancel::clear(spid);
        assert!(matches!(r, Err(CasError::Sql { number: 3617, .. })), "{r:?}");
        assert_eq!(eval_regexp_func("REGEXP_COUNT", &[s("abc"), s("b")], &ctx).unwrap().unwrap(), i(1));
    }

    #[test]
    fn p0_out_of_memory_maps_to_701() {
        let e = match_err(MatchError::OutOfMemory);
        assert!(
            matches!(&e, CasError::Sql { number: 701, message }
                if message == "There is insufficient system memory in resource pool 'default' to run this query."),
            "{e:?}"
        );
        // caso hostil medido pelo Neo (127 s / 1,2 GB antes): resposta, 701 ou padrão grande demais (19300); nunca abort
        let pat = format!("{}(a{{1000}})b", "(a{1000})|".repeat(199));
        let r = call("REGEXP_LIKE", &[s(&"a".repeat(2000)), s(&pat)]);
        assert!(
            matches!(r, Ok(SqlValue::Bool(_)) | Err(CasError::Sql { number: 701 | 8623 | 19300, .. })),
            "{r:?}"
        );
    }

    #[test]
    fn match_errors_map_to_sql() {
        let num = |e| match match_err(e) {
            CasError::Sql { number, message } => (number, message),
            other => panic!("{other:?}"),
        };
        assert_eq!(num(MatchError::OutOfMemory).0, 701);
        assert_eq!(num(MatchError::Canceled), (3617, "The batch was canceled by the client.".to_string()));
        let (n, msg) = num(MatchError::TooComplex);
        assert_eq!(n, 8623);
        assert_eq!(msg, TOO_COMPLEX_MSG);
        assert!(msg.ends_with("If you believe you've received this message in error, contact Customer Support Services for more information."));
    }

    #[test]
    fn replacement_groups_only_referenced() {
        let g = |r: &str| replacement_groups(&r.chars().collect::<Vec<_>>());
        assert_eq!(g(r"(\1) \2-\3"), vec![1, 2, 3]);
        assert_eq!(g(r"[\&] \\1 x"), Vec::<usize>::new());
        assert_eq!(g("sem grupos"), Vec::<usize>::new());
        assert_eq!(g(r"\9\0"), vec![9]);
    }

    /// O custo de SUBSTR/INSTR/COUNT/REPLACE acompanha os grupos pedidos, não o total. Prova determinística pelo
    /// teto de trabalho do motor (MAX_WORK): com 1000 grupos sobre 1000 `a`, calcular todos (REGEXP_MATCHES)
    /// estoura com 8623; pedir 1 grupo ou nenhum termina com a resposta certa.
    #[test]
    fn group_cost_is_proportional_to_requested_groups() {
        let n = 1000;
        let pat = s(&format!("(?:{}(a))+", "(a)|".repeat(n - 1)));
        let text = s(&"a".repeat(1000));
        let t = std::time::Instant::now();
        let all = regexp_matches(&[text.clone(), pat.clone()], 0);
        let t_all = t.elapsed();
        assert!(matches!(&all, Err(CasError::Sql { number: 8623, .. })), "{:?}", all.map(|r| r.len()));
        let t = std::time::Instant::now();
        // leftmost-first: a 1ª alternativa sempre vence, então o grupo 1 participa e o `n` fica NULL
        assert_eq!(ok("REGEXP_SUBSTR", &[text.clone(), pat.clone(), i(1), i(1), s("c"), i(1)]), s("a"));
        assert_eq!(ok("REGEXP_SUBSTR", &[text.clone(), pat.clone(), i(1), i(1), s("c"), i(n as i32)]), SqlValue::Null);
        // o `+` repete: o grupo 1 guarda a última iteração (o último `a`, posição 1000)
        assert_eq!(ok("REGEXP_INSTR", &[text.clone(), pat.clone(), i(1), i(1), i(0), s("c"), i(1)]), i(1000));
        assert_eq!(ok("REGEXP_SUBSTR", &[text.clone(), pat.clone()]), s(&"a".repeat(1000)));
        assert_eq!(ok("REGEXP_COUNT", &[text.clone(), pat.clone()]), i(1));
        assert_eq!(ok("REGEXP_REPLACE", &[text.clone(), pat.clone(), s(r"<\1>")]), s("<a>"));
        assert_eq!(split_impl(&[text, pat], &|| false).unwrap().len(), 2);
        eprintln!("todos os grupos: 8623 em {t_all:?}; 1 grupo/nenhum (6 chamadas): {:?}", t.elapsed());
    }
}
