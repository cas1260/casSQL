//! Gera a interface em inglês na compilação: troca os literais em português dos `.js` pelos de `en.tsv`.
//! Só literais do código mudam; dados do usuário nunca passam por aqui.
//!
//! `en.tsv`: uma linha por texto, `português<TAB>inglês`, escritos como no fonte (`\n`, `\'`).
//! `${...}` vira `{0}`, `{1}`..., e `⏎` é uma quebra de linha real.

use std::collections::HashMap;

pub type Dict = HashMap<String, String>;

pub fn dict(tsv: &str) -> Dict {
    let mut d = Dict::new();
    for (n, l) in tsv.lines().enumerate().filter(|(_, l)| !l.is_empty()) {
        let (pt, en) = l.split_once('\t').unwrap_or_else(|| panic!("en.tsv, linha {}: falta a tabulação", n + 1));
        if d.insert(pt.replace('⏎', "\n"), en.replace('⏎', "\n")).is_some() {
            panic!("en.tsv, linha {}: texto repetido: {pt}", n + 1);
        }
    }
    d
}

pub fn translate(src: &str, d: &Dict) -> String {
    Js { s: src, b: src.as_bytes(), i: 0, d }.code(false)
}

struct Js<'a> {
    s: &'a str,
    b: &'a [u8],
    i: usize,
    d: &'a Dict,
}

impl Js<'_> {
    fn at(&self, k: usize) -> u8 {
        self.b.get(self.i + k).copied().unwrap_or(0)
    }

    /// Código comum; com `nested`, para no `}` que fecha um `${`.
    fn code(&mut self, nested: bool) -> String {
        let mut out = String::new();
        let (mut depth, mut prev, mut word) = (0usize, 0u8, String::new());
        while self.i < self.b.len() {
            let (c, start) = (self.b[self.i], self.i);
            match c {
                b'}' if nested && depth == 0 => {
                    self.i += 1;
                    return out;
                }
                b'/' if self.at(1) == b'/' => {
                    self.i = self.s[start..].find('\n').map_or(self.b.len(), |n| start + n);
                    out.push_str(&self.s[start..self.i]);
                    continue;
                }
                b'/' if self.at(1) == b'*' => {
                    self.i = self.s[start + 2..].find("*/").map_or(self.b.len(), |n| start + n + 4);
                    out.push_str(&self.s[start..self.i]);
                    continue;
                }
                b'/' if prev == 0 || b"(,=:[!&|?{};+-*%<>~^".contains(&prev) || matches!(word.as_str(), "return" | "typeof" | "case" | "in" | "of") => {
                    self.regex();
                    out.push_str(&self.s[start..self.i]);
                }
                b'\'' | b'"' => out.push_str(&self.string(c)),
                b'`' => out.push_str(&self.template()),
                _ => {
                    match c {
                        b'{' => depth += 1,
                        b'}' => depth = depth.saturating_sub(1),
                        _ => {}
                    }
                    let ch = self.s[start..].chars().next().unwrap();
                    self.i += ch.len_utf8();
                    out.push(ch);
                    if ch.is_whitespace() {
                        continue;
                    }
                    let id = |x: u8| x.is_ascii_alphanumeric() || x == b'_' || x == b'$' || x >= 0x80;
                    if !id(c) || start == 0 || !id(self.b[start - 1]) {
                        word.clear();
                    }
                    if id(c) {
                        word.push(ch);
                    }
                    prev = c;
                    continue;
                }
            }
            word.clear();
            prev = b'"';
        }
        out
    }

    fn regex(&mut self) {
        let mut class = false;
        self.i += 1;
        while self.i < self.b.len() && (class || self.b[self.i] != b'/') {
            match self.b[self.i] {
                b'\\' => self.i += 1,
                b'[' => class = true,
                b']' => class = false,
                _ => {}
            }
            self.i += 1;
        }
        self.i += 1;
    }

    fn string(&mut self, q: u8) -> String {
        self.i += 1;
        let start = self.i;
        while self.i < self.b.len() && self.b[self.i] != q {
            self.i += if self.b[self.i] == b'\\' { 2 } else { 1 };
        }
        let raw = &self.s[start..self.i];
        self.i += 1;
        let q = q as char;
        match self.d.get(raw) {
            Some(en) => format!("{q}{}{q}", escape(en, q)),
            None => format!("{q}{raw}{q}"),
        }
    }

    fn template(&mut self) -> String {
        self.i += 1;
        let (mut key, mut original) = (String::new(), String::from("`"));
        let mut holes: Vec<String> = Vec::new();
        while self.i < self.b.len() && self.b[self.i] != b'`' {
            if self.b[self.i] == b'$' && self.at(1) == b'{' {
                self.i += 2;
                let h = self.code(true);
                key.push_str(&format!("{{{}}}", holes.len()));
                original.push_str(&format!("${{{h}}}"));
                holes.push(h);
                continue;
            }
            let start = self.i;
            if self.b[self.i] == b'\\' {
                self.i += 1;
            }
            self.i += self.s[self.i..].chars().next().map_or(1, char::len_utf8);
            key.push_str(&self.s[start..self.i]);
            original.push_str(&self.s[start..self.i]);
        }
        self.i += 1;
        let Some(en) = self.d.get(&key) else { return original + "`" };
        let mut out = escape(en, '`');
        // De trás para a frente não basta: um furo pode conter "{0}". Troca numa passada só.
        let mut res = String::from("`");
        while let Some(a) = out.find('{') {
            let hole = out[a + 1..].find('}').and_then(|n| Some((n, holes.get(out[a + 1..a + 1 + n].parse::<usize>().ok()?)?)));
            res.push_str(&out[..a]);
            match hole {
                Some((n, h)) => {
                    res.push_str(&format!("${{{h}}}"));
                    out = out[a + n + 2..].to_string();
                }
                None => {
                    res.push('{');
                    out = out[a + 1..].to_string();
                }
            }
        }
        res + &out + "`"
    }
}

/// Põe `\` antes de cada `q` que ainda não tenha.
fn escape(s: &str, q: char) -> String {
    let (mut out, mut esc) = (String::new(), false);
    for c in s.chars() {
        if c == q && !esc {
            out.push('\\');
        }
        esc = c == '\\' && !esc;
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn troca_so_literais() {
        let d = dict("Sim\tYes\nNão há\tCan't\n{0} de {1}\t{1} has {0}\nErro\tError\n");
        let t = |s: &str| translate(s, &d);
        assert_eq!(t("x = 'Sim'; // 'Sim'\n/* 'Sim' */ Sim"), "x = 'Yes'; // 'Sim'\n/* 'Sim' */ Sim");
        assert_eq!(t("['Não há', \"Não há\", `Não há`]"), r#"['Can\'t', "Can't", `Can't`]"#);
        assert_eq!(t("`${a ? 'Sim' : `${b}`} de ${ {x: 1}.x }`"), "`${ {x: 1}.x } has ${a ? 'Yes' : `${b}`}`");
        assert_eq!(t(r"s.replace(/['`]/g, 'Erro') / 2 / 'Sim'"), r"s.replace(/['`]/g, 'Error') / 2 / 'Yes'");
        assert_eq!(t("return /'/.test(x) ? 'Sim' : 'outro'"), "return /'/.test(x) ? 'Yes' : 'outro'");
    }

    /// Sem dicionário, a saída tem de ser idêntica ao fonte: prova que o leitor entende todos os arquivos.
    #[test]
    fn sem_dicionario_nada_muda() {
        fn anda(d: &std::path::Path, n: &mut usize) {
            for e in std::fs::read_dir(d).unwrap().flatten() {
                let p = e.path();
                if p.is_dir() {
                    anda(&p, n);
                } else if p.extension().is_some_and(|x| x == "js") {
                    let s = std::fs::read_to_string(&p).unwrap();
                    assert!(translate(&s, &Dict::new()) == s, "{}", p.display());
                    *n += 1;
                }
            }
        }
        let mut n = 0;
        anda(&std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("ui/js"), &mut n);
        assert!(n > 90, "{n} arquivos");
    }
}
