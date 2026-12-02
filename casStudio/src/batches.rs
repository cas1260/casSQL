//! Divisao de scripts em lotes por `GO [n]` (mesma regra do lexer do casSQL), guardando a linha inicial de cada lote.

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Batch {
    /// Texto bruto do lote (com as linhas em branco iniciais: o servidor conta as linhas a partir delas).
    pub text: String,
    /// Linha (1-based) do script em que o lote comeca.
    pub start_line: usize,
    pub repeat: usize,
}

fn go_line(line: &str) -> Option<usize> {
    let t = line.trim();
    let code = match t.find("--") {
        Some(i) => t[..i].trim(),
        None => t,
    };
    let mut parts = code.split_whitespace();
    if !parts.next()?.eq_ignore_ascii_case("go") {
        return None;
    }
    match parts.next() {
        None => Some(1),
        Some(n) => {
            if parts.next().is_some() {
                return None;
            }
            match n.parse::<usize>().ok()? {
                0 => None,
                n => Some(n),
            }
        }
    }
}

pub fn split(sql: &str) -> Vec<Batch> {
    let mut out = Vec::new();
    let (mut cur, mut cur_start) = (String::new(), 1usize);
    let (mut in_str, mut in_br, mut in_dq, mut depth) = (false, false, false, 0usize);
    let flush = |cur: &mut String, start: usize, repeat: usize, out: &mut Vec<Batch>| {
        if !cur.trim().is_empty() {
            out.push(Batch { text: std::mem::take(cur), start_line: start, repeat });
        } else {
            cur.clear();
        }
    };
    let mut line_no = 0usize;
    for raw in sql.split_inclusive('\n') {
        line_no += 1;
        let line = raw.trim_end_matches(['\r', '\n']);
        if !in_str && !in_br && !in_dq && depth == 0 {
            if let Some(n) = go_line(line) {
                flush(&mut cur, cur_start, n, &mut out);
                cur_start = line_no + 1;
                continue;
            }
        }
        let c: Vec<char> = line.chars().collect();
        let mut i = 0;
        while i < c.len() {
            let ch = c[i];
            let nx = c.get(i + 1).copied();
            if depth > 0 {
                if ch == '/' && nx == Some('*') {
                    depth += 1;
                    i += 2;
                } else if ch == '*' && nx == Some('/') {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
                continue;
            }
            if in_str {
                if ch == '\'' {
                    if nx == Some('\'') {
                        i += 2;
                        continue;
                    }
                    in_str = false;
                }
                i += 1;
                continue;
            }
            if in_br {
                if ch == ']' {
                    if nx == Some(']') {
                        i += 2;
                        continue;
                    }
                    in_br = false;
                }
                i += 1;
                continue;
            }
            if in_dq {
                if ch == '"' {
                    if nx == Some('"') {
                        i += 2;
                        continue;
                    }
                    in_dq = false;
                }
                i += 1;
                continue;
            }
            if ch == '-' && nx == Some('-') {
                break;
            }
            if ch == '/' && nx == Some('*') {
                depth = 1;
                i += 2;
                continue;
            }
            match ch {
                '\'' => in_str = true,
                '[' => in_br = true,
                '"' => in_dq = true,
                _ => {}
            }
            i += 1;
        }
        if cur.is_empty() {
            cur_start = line_no;
        }
        cur.push_str(raw);
    }
    flush(&mut cur, cur_start, 1, &mut out);
    out
}

/// Estado de `SET NOCOUNT` depois de executar `text` (o servidor sempre manda DONE_COUNT; quem esconde e o cliente, como o SSMS).
/// Ignora comentarios e literais; lotes que criam procedimento/gatilho/funcao/view nao mudam o estado da sessao.
pub fn nocount_after(text: &str, current: bool) -> bool {
    let c: Vec<char> = text.chars().collect();
    let mut toks: Vec<String> = Vec::new();
    let mut i = 0;
    while i < c.len() {
        let (ch, nx) = (c[i], c.get(i + 1).copied());
        if ch == '-' && nx == Some('-') {
            while i < c.len() && c[i] != '\n' {
                i += 1;
            }
        } else if ch == '/' && nx == Some('*') {
            let mut d = 1;
            i += 2;
            while i < c.len() && d > 0 {
                if c[i] == '/' && c.get(i + 1) == Some(&'*') {
                    d += 1;
                    i += 2;
                } else if c[i] == '*' && c.get(i + 1) == Some(&'/') {
                    d -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
        } else if ch == '\'' || ch == '"' || ch == '[' {
            let close = if ch == '[' { ']' } else { ch };
            i += 1;
            while i < c.len() {
                if c[i] == close {
                    if c.get(i + 1) == Some(&close) {
                        i += 2;
                        continue;
                    }
                    break;
                }
                i += 1;
            }
            i += 1;
            toks.push("?".into());
        } else if ch.is_alphanumeric() || matches!(ch, '_' | '@' | '#' | '$') {
            let s = i;
            while i < c.len() && (c[i].is_alphanumeric() || matches!(c[i], '_' | '@' | '#' | '$')) {
                i += 1;
            }
            toks.push(c[s..i].iter().collect::<String>().to_lowercase());
        } else {
            if !ch.is_whitespace() {
                toks.push(ch.to_string());
            }
            i += 1;
        }
    }
    if toks.len() >= 2 && matches!(toks[0].as_str(), "create" | "alter") && matches!(toks[1].as_str(), "proc" | "procedure" | "trigger" | "function" | "view") {
        return current;
    }
    let mut state = current;
    for w in toks.windows(3) {
        if w[0] == "set" && w[1] == "nocount" {
            match w[2].as_str() {
                "on" => state = true,
                "off" => state = false,
                _ => {}
            }
        }
    }
    state
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn divide_por_go_e_guarda_linhas() {
        let b = split("select 1\ngo\n\nselect 2\nselect 3\nGO 3\nselect 4");
        assert_eq!(b.len(), 3);
        assert_eq!((b[0].text.as_str(), b[0].start_line, b[0].repeat), ("select 1\n", 1, 1));
        assert_eq!((b[1].start_line, b[1].repeat), (3, 3));
        assert!(b[1].text.starts_with("\nselect 2"));
        assert_eq!((b[2].start_line, b[2].text.as_str()), (7, "select 4"));
    }

    #[test]
    fn go_dentro_de_literais_e_comentarios_nao_separa() {
        let b = split("select 'a\ngo\nb'\n/* x\ngo\n*/ select 1\n[a\ngo]\nGO -- fim\nselect 2");
        assert_eq!(b.len(), 2);
        assert_eq!(b[1].start_line, 10);
        assert_eq!(split("go\n  \ngo 2\n").len(), 0);
        assert_eq!(split("select 1 -- go\nselect 2").len(), 1);
        assert_eq!(split("go 0\nselect 1").len(), 1);
        assert_eq!(split("go x\nselect 1").len(), 1);
    }

    #[test]
    fn nocount_no_script() {
        assert!(nocount_after("SET NOCOUNT ON", false));
        assert!(nocount_after("set nocount on; select 1", false));
        assert!(!nocount_after("SET NOCOUNT OFF", true));
        assert!(nocount_after("select 1", true));
        assert!(!nocount_after("select 1", false));
        assert!(!nocount_after("-- set nocount on", false));
        assert!(!nocount_after("/* set nocount on */ select 'set nocount on'", false));
        assert!(!nocount_after("CREATE PROCEDURE p AS SET NOCOUNT ON; SELECT 1", false));
        assert!(nocount_after("select 1\nset nocount on\nselect 2", false));
        assert!(!nocount_after("SET NOCOUNT ON; SET NOCOUNT OFF", false));
        assert!(!nocount_after("SET NOCOUNTER ON", false));
    }

    #[test]
    fn concorda_com_o_lexer_do_casql() {
        for s in ["a\ngo\nb\ngo 2\nc", "\n\nx\n\ngo\n\n\ny\ngo\n", "'q\ngo'\ngo\nz", "a\r\ngo\r\nb"] {
            let mine: Vec<String> = split(s).into_iter().flat_map(|b| vec![b.text.trim().to_string(); b.repeat]).collect();
            let theirs: Vec<String> = cassql_sql_lexer::split_batches_with_lines(s).into_iter().map(|(_, t)| t).collect();
            assert_eq!(mine, theirs, "{s:?}");
        }
    }
}
