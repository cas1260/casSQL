//! Motor de expressões regulares compatível com RE2 (base das funções `REGEXP_*` do SQL Server 2025).
//!
//! Contrato entre o motor (este arquivo) e as funções T-SQL (`regexp_funcs.rs`). Posições SEMPRE em
//! caracteres (code points), base 0, intervalo `[início, fim)`. O texto entra como `&[char]` para o chamador
//! converter uma vez só e iterar vários casamentos.
//!
//! Semântica: leftmost-first (preferência de Perl/RE2, não "mais longo"), tempo linear no tamanho do texto
//! (Pike VM: simulação de NFA com threads priorizadas, sem backtracking), sem retrorreferências e sem
//! lookaround (RE2 também não tem). Mensagens de erro = texto do RE2 (`RegexpStatus::Text`: "código: trecho").
//!
//! Iteração (responsabilidade do chamador): `find_at(texto, p)` devolve o primeiro casamento com início `>= p`;
//! âncoras e `\b` enxergam o texto inteiro (o caractere antes de `p` conta). Depois de um casamento `[s, e)`,
//! continue em `e`; se o casamento foi vazio (`s == e`) e colado ao fim do anterior, pule para `s + 1`
//! (avança 1 caractere), senão laço infinito. É o que `RE2::GlobalReplace` faz.
//!
//! Fontes: https://learn.microsoft.com/en-us/sql/relational-databases/regular-expressions/overview?view=sql-server-ver17
//! e https://github.com/google/re2/wiki/Syntax; mensagens e regras de análise copiadas de `re2/parse.cc` e
//! `re2/regexp.cc`. Tabelas Unicode no fim do arquivo geradas do UCD 15.1.

use std::sync::OnceLock;

/// Flags da função T-SQL: `i` (maiúsculas/minúsculas), `m` (multilinha), `s` (`.` casa `\n`); `c` = tudo falso.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Flags {
    pub case_insensitive: bool,
    pub multi_line: bool,
    pub dot_all: bool,
}

/// Padrão inválido ou grande demais; `message` no estilo do RE2 (ex.: "no argument for repetition operator: *").
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegexError {
    pub message: String,
}

/// Um casamento: `spans[0]` = casamento inteiro; `spans[n]` = grupo `n`; `None` = grupo que não participou.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Captures {
    pub spans: Vec<Option<(usize, usize)>>,
}

/// Padrão compilado.
#[derive(Debug, Clone)]
pub struct Regex {
    prog: Vec<Inst>,
    classes: Vec<Class>,
    groups: usize,
    pool: Pool,
}

/// Memória de execução guardada para a próxima busca (clone começa vazio).
#[derive(Debug, Default)]
struct Pool(std::sync::Mutex<Option<Scratch>>);

impl Clone for Pool {
    fn clone(&self) -> Pool {
        Pool::default()
    }
}

impl std::ops::Deref for Pool {
    type Target = std::sync::Mutex<Option<Scratch>>;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl Regex {
    /// Compila `pattern` (sintaxe RE2) com as `flags` da chamada.
    pub fn new(pattern: &str, flags: Flags) -> Result<Regex, RegexError> {
        let chars: Vec<char> = pattern.chars().collect();
        let mut p = Parser { p: &chars, pos: 0, ncap: 0, depth: 0, classes: Vec::new(), pending: Vec::new() };
        let mut pf = Pf { fold: flags.case_insensitive, multi: flags.multi_line, dot_nl: flags.dot_all, ungreedy: false };
        let root = p.parse_alt(&mut pf)?;
        if p.pos < chars.len() {
            return Err(err("unexpected )", &chars));
        }
        let mut c = Compiler { prog: Vec::new() };
        c.push(Inst::Save(0))?;
        c.emit(&root)?;
        c.push(Inst::Save(1))?;
        c.push(Inst::Match)?;
        let classes = p.classes.iter().map(ClassSpec::compile).collect();
        Ok(Regex { prog: c.prog, classes, groups: p.ncap, pool: Pool::default() })
    }

    /// Memória aproximada do padrão compilado (programa + classes).
    pub fn approx_bytes(&self) -> usize {
        self.prog.len() * std::mem::size_of::<Inst>()
            + self.classes.iter().map(|c| std::mem::size_of::<Class>() + c.ranges.len() * 8).sum::<usize>()
    }

    /// Número de grupos de captura, sem contar o grupo 0.
    pub fn group_count(&self) -> usize {
        self.groups
    }

    /// Primeiro casamento (leftmost-first) cujo início seja `>= start` (offset em caracteres).
    /// `cancel` é consultado na 1ª unidade de trabalho e depois a cada 4096 (cada posição do texto soma >= 1;
    /// ~110 µs no pior caso medido, 27 ns por posição).
    pub fn try_find_at(&self, text: &[char], start: usize, cancel: &dyn Fn() -> bool) -> Result<Option<Captures>, MatchError> {
        let all: Vec<usize> = (1..=self.groups).collect();
        self.find_limited(text, start, &all, cancel, LIMITS)
    }

    /// Como `try_find_at`, mas só calcula os grupos de `groups` (números >= 1; fora de `1..=group_count` são
    /// ignorados). `spans` mantém o tamanho `group_count + 1`; grupo não pedido vem `None`. Mesmo resultado de
    /// `try_find_at` para os grupos pedidos, com custo proporcional a `groups.len()` e não a `group_count`
    /// (ex.: `REGEXP_SUBSTR(..., group)` pede `&[group]`; `REGEXP_INSTR` com group 0 pede `&[]`).
    pub fn try_find_at_groups(
        &self,
        text: &[char],
        start: usize,
        groups: &[usize],
        cancel: &dyn Fn() -> bool,
    ) -> Result<Option<Captures>, MatchError> {
        self.find_limited(text, start, groups, cancel, LIMITS)
    }

    /// Como `try_find_at_groups`, com orçamento de trabalho compartilhado: a busca usa no máximo `work_left`, e nunca
    /// mais que `MAX_WORK` (passou = `TooComplex`), e desconta dele o que gastou. Uma chamada SQL com vários casamentos
    /// passa o mesmo contador a todas as buscas (teto por chamada, além do teto por busca).
    pub fn try_find_at_budget(
        &self,
        text: &[char],
        start: usize,
        groups: &[usize],
        cancel: &dyn Fn() -> bool,
        work_left: &mut u64,
    ) -> Result<Option<Captures>, MatchError> {
        let mut spent = 0;
        let r = self.find_spent(text, start, groups, cancel, Limits { work: (*work_left).min(MAX_WORK), ..LIMITS }, &mut spent);
        *work_left = work_left.saturating_sub(spent);
        r
    }

    /// `true` se existe algum casamento em `text`; não guarda capturas e para no primeiro casamento visto.
    pub fn try_is_match(&self, text: &[char], cancel: &dyn Fn() -> bool) -> Result<bool, MatchError> {
        self.is_match_limited(text, cancel, LIMITS)
    }

    fn find_limited(
        &self,
        text: &[char],
        start: usize,
        groups: &[usize],
        cancel: &dyn Fn() -> bool,
        lim: Limits,
    ) -> Result<Option<Captures>, MatchError> {
        self.find_spent(text, start, groups, cancel, lim, &mut 0)
    }

    /// `find_limited` que informa em `spent` o trabalho gasto.
    fn find_spent(
        &self,
        text: &[char],
        start: usize,
        groups: &[usize],
        cancel: &dyn Fn() -> bool,
        lim: Limits,
        spent: &mut u64,
    ) -> Result<Option<Captures>, MatchError> {
        if start > text.len() {
            return Ok(None);
        }
        if text.len() >= UNSET as usize {
            return Err(MatchError::OutOfMemory);
        }
        let mut vm = Vm::new(self, text, cancel, lim);
        let r = vm.find(start, groups);
        *spent = vm.x.work;
        vm.release();
        r
    }

    fn is_match_limited(&self, text: &[char], cancel: &dyn Fn() -> bool, lim: Limits) -> Result<bool, MatchError> {
        if text.len() >= UNSET as usize {
            return Err(MatchError::OutOfMemory);
        }
        let mut vm = Vm::new(self, text, cancel, lim);
        let r = vm.run(0, 0, None);
        vm.release();
        r
    }

    #[cfg(test)]
    fn find_at(&self, text: &[char], start: usize) -> Option<Captures> {
        self.try_find_at(text, start, &|| false).expect("sem cancelamento nem estouro")
    }

    #[cfg(test)]
    fn is_match(&self, text: &[char]) -> bool {
        self.try_is_match(text, &|| false).expect("sem cancelamento nem estouro")
    }
}

/// Falha de execução (o padrão é válido, mas a busca não terminou).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MatchError {
    /// A VM passaria do teto `MAX_VM_BYTES`.
    OutOfMemory,
    /// `cancel()` devolveu `true` (ex.: ATTENTION do cliente).
    Canceled,
    /// A busca passaria do teto de trabalho `MAX_WORK` (padrão caro demais para a Pike VM).
    TooComplex,
}

const TOO_COMPLEX: MatchError = MatchError::TooComplex;

/// Tetos de uma busca (os testes usam valores reduzidos).
#[derive(Debug, Clone, Copy)]
struct Limits {
    bytes: usize,
    work: u64,
}

const LIMITS: Limits = Limits { bytes: MAX_VM_BYTES, work: MAX_WORK };
// ponytail: o RE2 resolve a maioria das buscas num DFA de custo O(texto) e não precisa disto; a Pike VM custa
// O(texto × programa). Teto de trabalho por busca (1 unidade = 1 transição; cópia de capturas soma 1 por slot);
// a chamada SQL inteira tem o seu (`MAX_CALL_WORK` em `regexp_funcs.rs`, somado em `try_find_at_budget`). Medido
// ~300 milhões/s em release, então 2 bilhões ≈ 6-7 s de CPU; o pior caso legítimo medido (caso 1 do Neo,
// 200 × `(a{1000})` sobre 2000 `a`, com capturas) faz 0,48 bilhão. Subir exige um DFA.
// Estourou = `MatchError::TooComplex`, que `regexp_funcs.rs` entrega ao SQL como erro 8623 ("query processor ran
// out of internal resources"), não 701: faltou orçamento de CPU, não memória.
pub const MAX_WORK: u64 = 2_000_000_000;

const MAX_REPEAT: u32 = 1000;
// ponytail: o RE2 limita por memória (max_mem 8 MB, 2/3 para o programa, 16 bytes por instrução); aqui o mesmo
// teto em número de instruções, mas a contagem de instruções deste motor não é idêntica à do RE2.
const MAX_INST: usize = (8 << 20) * 2 / 3 / 16;
// ponytail: o RE2 2022 não limita aninhamento de grupos; aqui o teto protege a pilha (análise e compilação são
// recursivas; threads de teste/servidor têm 2 MB em debug). Subir exige trocar a recursão por pilha explícita.
const MAX_DEPTH: usize = 200;
const NONE: usize = usize::MAX;
// ponytail: o RE2 limita a execução a max_mem 8 MB (DFA + NFA); aqui um teto único de 128 MiB para listas de threads,
// pilha e capturas da Pike VM. Estourou = `MatchError::OutOfMemory`, nunca abort por alocação.
const MAX_VM_BYTES: usize = 128 << 20;
/// Posição de captura ainda não preenchida.
const UNSET: u32 = u32::MAX;

fn err(code: &str, arg: &[char]) -> RegexError {
    let message = if arg.is_empty() { code.to_string() } else { format!("{}: {}", code, arg.iter().collect::<String>()) };
    RegexError { message }
}

// ---------------------------------------------------------------- árvore e análise

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Look {
    BeginText,
    EndText,
    BeginLine,
    EndLine,
    Word,
    NotWord,
}

#[derive(Debug)]
enum Node {
    Empty,
    Lit(char, bool),
    Dot(bool),
    Class(usize),
    Look(Look),
    Cap(usize, Box<Node>),
    Concat(Vec<Node>),
    Alt(Vec<Node>),
    Rep { sub: Box<Node>, min: u32, max: Option<u32>, greedy: bool, counted: bool },
}

/// Flags de análise correntes (as inline `(?ismU)` valem até o `)` do grupo).
#[derive(Debug, Clone, Copy)]
struct Pf {
    fold: bool,
    multi: bool,
    dot_nl: bool,
    ungreedy: bool,
}

struct Parser<'a> {
    p: &'a [char],
    pos: usize,
    ncap: usize,
    depth: usize,
    classes: Vec<ClassSpec>,
    /// Literais de `\Q...\E` antes do último (ver `parse_backslash`).
    pending: Vec<Node>,
}

impl Parser<'_> {
    fn peek(&self, k: usize) -> Option<char> {
        self.p.get(self.pos + k).copied()
    }

    fn parse_alt(&mut self, pf: &mut Pf) -> Result<Node, RegexError> {
        let mut branches = vec![self.parse_concat(pf)?];
        while self.peek(0) == Some('|') {
            self.pos += 1;
            branches.push(self.parse_concat(pf)?);
        }
        Ok(if branches.len() == 1 { branches.pop().unwrap_or(Node::Empty) } else { Node::Alt(branches) })
    }

    fn parse_concat(&mut self, pf: &mut Pf) -> Result<Node, RegexError> {
        let mut items: Vec<Node> = Vec::new();
        let mut last_unary: Option<usize> = None;
        while let Some(c) = self.peek(0) {
            let atom = match c {
                ')' | '|' => break,
                '(' => match self.parse_paren(pf)? {
                    Some(n) => n,
                    None => {
                        last_unary = None;
                        continue;
                    }
                },
                '^' => {
                    self.pos += 1;
                    Node::Look(if pf.multi { Look::BeginLine } else { Look::BeginText })
                }
                '$' => {
                    self.pos += 1;
                    Node::Look(if pf.multi { Look::EndLine } else { Look::EndText })
                }
                '.' => {
                    self.pos += 1;
                    Node::Dot(pf.dot_nl)
                }
                '[' => {
                    let cls = self.parse_class(pf)?;
                    self.add_class(cls)
                }
                '*' | '+' | '?' | '{' => {
                    let op = self.pos;
                    let (min, max, counted) = match c {
                        '*' => (0, None, false),
                        '+' => (1, None, false),
                        '?' => (0, Some(1), false),
                        _ => match self.braces() {
                            Some((min, max, end)) => {
                                self.pos = end - 1;
                                (min, max, true)
                            }
                            None => {
                                self.pos += 1;
                                items.push(Node::Lit('{', pf.fold));
                                last_unary = None;
                                continue;
                            }
                        },
                    };
                    self.pos += 1;
                    let lazy = self.peek(0) == Some('?');
                    if lazy {
                        self.pos += 1;
                    }
                    if let Some(lu) = last_unary {
                        return Err(err("bad repetition operator", &self.p[lu..self.pos]));
                    }
                    let opstr = &self.p[op..self.pos];
                    if counted && (max.is_some_and(|m| m < min) || min > MAX_REPEAT || max.is_some_and(|m| m > MAX_REPEAT)) {
                        return Err(err("invalid repetition size", opstr));
                    }
                    let Some(sub) = items.pop() else {
                        return Err(err("no argument for repetition operator", opstr));
                    };
                    let greedy = lazy == pf.ungreedy;
                    let node = Node::Rep { sub: Box::new(sub), min, max, greedy, counted };
                    if counted && (min >= 2 || max.is_some_and(|m| m >= 2)) && rep_budget(&node, MAX_REPEAT) == 0 {
                        return Err(err("invalid repetition size", opstr));
                    }
                    items.push(node);
                    last_unary = Some(op);
                    continue;
                }
                '\\' => {
                    let n = self.parse_backslash(pf)?;
                    items.append(&mut self.pending);
                    match n {
                        Some(n) => n,
                        None => {
                            last_unary = None;
                            continue;
                        }
                    }
                }
                _ => {
                    self.pos += 1;
                    Node::Lit(c, pf.fold)
                }
            };
            items.push(atom);
            last_unary = None;
        }
        Ok(match items.len() {
            0 => Node::Empty,
            1 => items.pop().unwrap_or(Node::Empty),
            _ => Node::Concat(items),
        })
    }

    fn add_class(&mut self, cls: ClassSpec) -> Node {
        self.classes.push(cls);
        Node::Class(self.classes.len() - 1)
    }

    /// `{n}`, `{n,}`, `{n,m}` a partir de `pos`; `None` = não é repetição (o `{` vira literal).
    fn braces(&self) -> Option<(u32, Option<u32>, usize)> {
        let mut i = self.pos + 1;
        let int = |i: &mut usize| -> Option<u32> {
            let start = *i;
            let first = self.p.get(start)?.to_digit(10)?;
            if first == 0 && self.p.get(start + 1).is_some_and(|c| c.is_ascii_digit()) {
                return None;
            }
            let mut n: u32 = 0;
            while let Some(d) = self.p.get(*i).and_then(|c| c.to_digit(10)) {
                if n >= 100_000_000 {
                    return None;
                }
                n = n * 10 + d;
                *i += 1;
            }
            Some(n)
        };
        let min = int(&mut i)?;
        let max = if self.p.get(i) == Some(&',') {
            i += 1;
            if self.p.get(i) == Some(&'}') { None } else { Some(int(&mut i)?) }
        } else {
            Some(min)
        };
        (self.p.get(i) == Some(&'}')).then_some((min, max, i + 1))
    }

    /// `(`: grupo capturante, nomeado `(?P<n>`, não capturante `(?:`/`(?i:` ou só flags `(?i)` (devolve `None`).
    fn parse_paren(&mut self, pf: &mut Pf) -> Result<Option<Node>, RegexError> {
        let start = self.pos;
        let mut inner = *pf;
        let mut cap = None;
        if self.peek(1) != Some('?') {
            self.pos += 1;
            self.ncap += 1;
            cap = Some(self.ncap);
        } else if self.peek(2) == Some('P') && self.peek(3) == Some('<') && self.peek(4).is_some() {
            // Só `(?P<name>`: o SQL Server 2025 responde "invalid perl operator: (?<" para `(?<=` (RE2 anterior a
            // 2023, sem `(?<name>`), então `(?<name>`, `(?<=`, `(?=` caem no laço de flags abaixo com esse erro.
            let b = start + 4;
            let Some(end) = self.p[b..].iter().position(|&c| c == '>').map(|k| b + k) else {
                return Err(err("invalid named capture group", &self.p[start..]));
            };
            let name = &self.p[b..end];
            if name.is_empty() || !name.iter().all(|&c| capture_name_char(c)) {
                return Err(err("invalid named capture group", &self.p[start..=end]));
            }
            self.pos = end + 1;
            self.ncap += 1;
            cap = Some(self.ncap);
        } else {
            self.pos += 2;
            let mut negated = false;
            let mut saw = false;
            let mut nf = *pf;
            loop {
                let Some(c) = self.peek(0) else {
                    return Err(err("invalid perl operator", &self.p[start..self.pos]));
                };
                self.pos += 1;
                match c {
                    'i' => nf.fold = !negated,
                    'm' => nf.multi = !negated,
                    's' => nf.dot_nl = !negated,
                    'U' => nf.ungreedy = !negated,
                    '-' if !negated => {
                        negated = true;
                        saw = false;
                        continue;
                    }
                    ':' | ')' => {
                        if negated && !saw {
                            return Err(err("invalid perl operator", &self.p[start..self.pos]));
                        }
                        if c == ')' {
                            *pf = nf;
                            return Ok(None);
                        }
                        inner = nf;
                        break;
                    }
                    _ => return Err(err("invalid perl operator", &self.p[start..self.pos])),
                }
                saw = true;
            }
        }
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            return Err(RegexError { message: "pattern too large - compile failed".into() });
        }
        let body = self.parse_alt(&mut inner)?;
        if self.peek(0) != Some(')') {
            return Err(err("missing )", self.p));
        }
        self.pos += 1;
        self.depth -= 1;
        Ok(Some(match cap {
            Some(k) => Node::Cap(k, Box::new(body)),
            None => body,
        }))
    }

    /// `\` fora de classe; `None` = `\Q\E` vazio (nada a empilhar).
    fn parse_backslash(&mut self, pf: &Pf) -> Result<Option<Node>, RegexError> {
        let look = match self.peek(1) {
            Some('b') => Some(Look::Word),
            Some('B') => Some(Look::NotWord),
            Some('A') => Some(Look::BeginText),
            Some('z') => Some(Look::EndText),
            _ => None,
        };
        if let Some(l) = look {
            self.pos += 2;
            return Ok(Some(Node::Look(l)));
        }
        match self.peek(1) {
            // ponytail: `\C` (um byte no RE2) vira "qualquer caractere": aqui o texto é de code points, não bytes.
            Some('C') => {
                self.pos += 2;
                Ok(Some(Node::Dot(true)))
            }
            Some('Q') => {
                // Cada caractere de `\Q...\E` vira literal solto (um `*` depois pega só o último, como no RE2);
                // os anteriores vão direto para a concatenação via `self.pending`.
                self.pos += 2;
                let mut last = None;
                while let Some(c) = self.peek(0) {
                    if c == '\\' && self.peek(1) == Some('E') {
                        self.pos += 2;
                        break;
                    }
                    if let Some(prev) = last.replace(Node::Lit(c, pf.fold)) {
                        self.pending.push(prev);
                    }
                    self.pos += 1;
                }
                Ok(last)
            }
            Some('p' | 'P') => {
                let (set, neg) = self.parse_unicode()?;
                Ok(Some(self.add_class(ClassSpec { items: vec![Item::Set(set, neg)], negated: false, fold: pf.fold })))
            }
            Some(c) if perl_class(c).is_some() => {
                self.pos += 2;
                let (set, neg) = perl_class(c).unwrap_or((Set::Any, false));
                Ok(Some(self.add_class(ClassSpec { items: vec![Item::Set(set, neg)], negated: false, fold: pf.fold })))
            }
            _ => Ok(Some(Node::Lit(self.parse_escape()?, pf.fold))),
        }
    }

    /// Escape simples (`ParseEscape` do RE2): `\n`, `\x7F`, `\x{10FFFF}`, `\123`, `\.` etc.
    fn parse_escape(&mut self) -> Result<char, RegexError> {
        let begin = self.pos;
        self.pos += 1;
        let Some(c) = self.peek(0) else {
            return Err(err("trailing \\", &[]));
        };
        self.pos += 1;
        let bad = |s: &Self| Err(err("invalid escape sequence", &s.p[begin..s.pos]));
        let octal = |c: Option<char>| c.filter(|c| ('0'..='7').contains(c)).and_then(|c| c.to_digit(8));
        match c {
            '0'..='7' => {
                if c != '0' && octal(self.peek(0)).is_none() {
                    return bad(self);
                }
                let mut code = c as u32 - '0' as u32;
                for _ in 0..2 {
                    match octal(self.peek(0)) {
                        Some(d) => {
                            code = code * 8 + d;
                            self.pos += 1;
                        }
                        None => break,
                    }
                }
                char::from_u32(code).map_or_else(|| bad(self), Ok)
            }
            'x' => {
                let Some(c) = self.peek(0) else { return bad(self) };
                self.pos += 1;
                if c == '{' {
                    let mut code: u32 = 0;
                    let mut nhex = 0;
                    loop {
                        let Some(c) = self.peek(0) else { return bad(self) };
                        self.pos += 1;
                        match c.to_digit(16) {
                            Some(d) => {
                                nhex += 1;
                                code = code * 16 + d;
                                if code > 0x10FFFF {
                                    return bad(self);
                                }
                            }
                            None if c == '}' && nhex > 0 => return char::from_u32(code).map_or_else(|| bad(self), Ok),
                            None => return bad(self),
                        }
                    }
                }
                let Some(c1) = self.peek(0) else { return bad(self) };
                self.pos += 1;
                match (c.to_digit(16), c1.to_digit(16)) {
                    (Some(a), Some(b)) => char::from_u32(a * 16 + b).map_or_else(|| bad(self), Ok),
                    _ => bad(self),
                }
            }
            'n' => Ok('\n'),
            'r' => Ok('\r'),
            't' => Ok('\t'),
            'a' => Ok('\x07'),
            'f' => Ok('\x0C'),
            'v' => Ok('\x0B'),
            c if c.is_ascii() && !c.is_ascii_alphanumeric() => Ok(c),
            _ => bad(self),
        }
    }

    /// `\pL`, `\p{Greek}`, `\P{L}`, `\p{^Greek}` a partir de `pos` (no `\`).
    fn parse_unicode(&mut self) -> Result<(Set, bool), RegexError> {
        let start = self.pos;
        let mut neg = self.peek(1) == Some('P');
        self.pos += 2;
        let name: &[char] = match self.peek(0) {
            None => return Err(err("invalid character class range", &self.p[start..])),
            Some('{') => {
                let Some(end) = self.p[self.pos..].iter().position(|&c| c == '}').map(|k| self.pos + k) else {
                    return Err(err("invalid character class range", &self.p[start..]));
                };
                let n = &self.p[self.pos + 1..end];
                self.pos = end + 1;
                n
            }
            Some(_) => {
                self.pos += 1;
                &self.p[self.pos - 1..self.pos]
            }
        };
        let name = match name.split_first() {
            Some(('^', rest)) => {
                neg = !neg;
                rest
            }
            _ => name,
        };
        let name: String = name.iter().collect();
        match unicode_set(&name) {
            Some(s) => Ok((s, neg)),
            None => Err(err("invalid character class range", &self.p[start..self.pos])),
        }
    }

    /// `[...]` a partir de `pos` (no `[`).
    fn parse_class(&mut self, pf: &Pf) -> Result<ClassSpec, RegexError> {
        let start = self.pos;
        self.pos += 1;
        let negated = self.peek(0) == Some('^');
        if negated {
            self.pos += 1;
        }
        let missing = |s: &Self| err("missing ]", &s.p[start..]);
        let mut items = Vec::new();
        let mut first = true;
        loop {
            let Some(c) = self.peek(0) else { return Err(missing(self)) };
            if c == ']' && !first {
                self.pos += 1;
                break;
            }
            first = false;
            if c == '[' && self.peek(1) == Some(':') && self.peek(2).is_some() {
                let close = (self.pos + 2..self.p.len().saturating_sub(1)).find(|&q| self.p[q] == ':' && self.p[q + 1] == ']');
                if let Some(q) = close {
                    let whole = &self.p[self.pos..q + 2];
                    let inner: String = self.p[self.pos + 2..q].iter().collect();
                    let (name, neg) = match inner.strip_prefix('^') {
                        Some(n) => (n, true),
                        None => (inner.as_str(), false),
                    };
                    let Some(r) = posix_class(name) else {
                        return Err(err("invalid character class range", whole));
                    };
                    items.push(Item::Set(Set::Ascii(r), neg));
                    self.pos = q + 2;
                    continue;
                }
            }
            if c == '\\' && matches!(self.peek(1), Some('p' | 'P')) && self.peek(2).is_some() {
                let (set, neg) = self.parse_unicode()?;
                items.push(Item::Set(set, neg));
                continue;
            }
            if let Some((set, neg)) = self.peek(1).filter(|_| c == '\\').and_then(perl_class) {
                self.pos += 2;
                items.push(Item::Set(set, neg));
                continue;
            }
            let r0 = self.pos;
            let lo = self.class_char(start)?;
            let hi = if self.peek(0) == Some('-') && self.peek(1).is_some_and(|c| c != ']') {
                self.pos += 1;
                let hi = self.class_char(start)?;
                if hi < lo {
                    return Err(err("invalid character class range", &self.p[r0..self.pos]));
                }
                hi
            } else {
                lo
            };
            items.push(Item::Range(lo, hi));
        }
        Ok(ClassSpec { items, negated, fold: pf.fold })
    }

    fn class_char(&mut self, start: usize) -> Result<char, RegexError> {
        match self.peek(0) {
            None => Err(err("missing ]", &self.p[start..])),
            Some('\\') => self.parse_escape(),
            Some(c) => {
                self.pos += 1;
                Ok(c)
            }
        }
    }
}

/// Orçamento do `RepetitionWalker` do RE2: 0 = repetições aninhadas multiplicam mais de 1000 cópias.
fn rep_budget(n: &Node, budget: u32) -> u32 {
    match n {
        Node::Rep { sub, min, max, counted, .. } => {
            let mut b = budget;
            let m = max.unwrap_or(*min);
            if *counted && m > 0 {
                b /= m;
            }
            b.min(rep_budget(sub, b))
        }
        Node::Cap(_, sub) => rep_budget(sub, budget),
        Node::Concat(v) | Node::Alt(v) => v.iter().map(|x| rep_budget(x, budget)).fold(budget, u32::min),
        _ => budget,
    }
}

/// Nome de grupo: categorias Lu Ll Lt Lm Lo Nl Mn Mc Nd Pc (como `IsValidCaptureName` do RE2).
fn capture_name_char(c: char) -> bool {
    matches!(GC_NAMES[gc_index(c)], "Lu" | "Ll" | "Lt" | "Lm" | "Lo" | "Nl" | "Mn" | "Mc" | "Nd" | "Pc")
}

// ---------------------------------------------------------------- classes de caracteres

#[derive(Debug, Clone, Copy)]
enum Set {
    Any,
    Ascii(&'static [(char, char)]),
    /// Máscara de bits sobre os índices de `GC_NAMES`.
    Gc(u32),
    /// Índice em `SCRIPT_NAMES`.
    Script(u8),
}

impl Set {
    #[cfg(test)]
    fn contains(self, c: char) -> bool {
        match self {
            Set::Any => true,
            Set::Ascii(r) => r.iter().any(|&(lo, hi)| lo <= c && c <= hi),
            Set::Gc(mask) => mask & (1 << gc_index(c)) != 0,
            Set::Script(s) => script_index(c) == s as usize,
        }
    }

    /// Intervalos de code points do conjunto, ordenados e fundidos.
    fn ranges(self) -> Vec<(u32, u32)> {
        let bounds = |table: &[u32], shift: u32, hit: &dyn Fn(u32) -> bool| -> Vec<(u32, u32)> {
            let mut v = Vec::new();
            for (i, &b) in table.iter().enumerate() {
                if hit(b & ((1 << shift) - 1)) {
                    let hi = table.get(i + 1).map_or(MAX_CP, |&n| (n >> shift) - 1);
                    v.push((b >> shift, hi));
                }
            }
            norm(v)
        };
        match self {
            Set::Any => vec![(0, MAX_CP)],
            Set::Ascii(r) => norm(r.iter().map(|&(lo, hi)| (lo as u32, hi as u32)).collect()),
            Set::Gc(mask) => bounds(GC_BOUNDS, 5, &|k| mask & (1 << k) != 0),
            Set::Script(s) => bounds(SCRIPT_BOUNDS, 8, &|k| k == s as u32),
        }
    }
}

const MAX_CP: u32 = 0x10FFFF;

/// Ordena e funde intervalos sobrepostos ou adjacentes.
fn norm(mut v: Vec<(u32, u32)>) -> Vec<(u32, u32)> {
    v.sort_unstable();
    let mut out: Vec<(u32, u32)> = Vec::with_capacity(v.len());
    for (lo, hi) in v {
        match out.last_mut() {
            Some(last) if lo <= last.1.saturating_add(1) => last.1 = last.1.max(hi),
            _ => out.push((lo, hi)),
        }
    }
    out
}

/// Complemento em `0..=0x10FFFF` de intervalos normalizados.
fn complement(v: &[(u32, u32)]) -> Vec<(u32, u32)> {
    let mut out = Vec::with_capacity(v.len() + 1);
    let mut next = 0;
    for &(lo, hi) in v {
        if lo > next {
            out.push((next, lo - 1));
        }
        next = hi + 1;
    }
    if next <= MAX_CP {
        out.push((next, MAX_CP));
    }
    out
}

fn in_ranges(v: &[(u32, u32)], c: u32) -> bool {
    let i = v.partition_point(|r| r.1 < c);
    i < v.len() && v[i].0 <= c
}

/// Fecho por dobra de caixa: acrescenta a órbita inteira de todo caractere presente (como `AddFoldedRange`).
fn fold_closure(v: Vec<(u32, u32)>) -> Vec<(u32, u32)> {
    let inv = inv_fold();
    let mut extra = Vec::new();
    let mut i = 0;
    while i < inv.len() {
        let t = inv[i].0;
        let j = i + inv[i..].iter().take_while(|&&(x, _)| x == t).count();
        let group = &inv[i..j];
        if in_ranges(&v, t) || group.iter().any(|&(_, s)| in_ranges(&v, s)) {
            extra.push((t, t));
            extra.extend(group.iter().map(|&(_, s)| (s, s)));
        }
        i = j;
    }
    if extra.is_empty() {
        return v;
    }
    extra.extend(v);
    norm(extra)
}

#[derive(Debug, Clone)]
enum Item {
    Range(char, char),
    /// Conjunto nomeado; `true` = negado (`\D`, `\P{L}`, `[:^alpha:]`).
    Set(Set, bool),
}

/// Classe como foi escrita (saída do analisador); `compile` a transforma em `Class`.
#[derive(Debug, Clone)]
struct ClassSpec {
    items: Vec<Item>,
    negated: bool,
    fold: bool,
}

impl ClassSpec {
    /// Com `i`, como o RE2: cada item positivo vale com o fecho da dobra; item negado (`\P{L}`, `\D`) exclui a
    /// órbita inteira de quem pertence ao conjunto; a negação `[^...]` é aplicada por último.
    fn compile(&self) -> Class {
        let mut pos = Vec::new();
        let mut parts = Vec::new();
        for it in &self.items {
            match *it {
                Item::Range(lo, hi) => pos.push((lo as u32, hi as u32)),
                Item::Set(s, false) => pos.extend(s.ranges()),
                Item::Set(s, true) => {
                    let r = s.ranges();
                    parts.extend(complement(&if self.fold { fold_closure(r) } else { r }));
                }
            }
        }
        let pos = norm(pos);
        parts.extend(if self.fold { fold_closure(pos) } else { pos });
        let mut ranges = norm(parts);
        if self.negated {
            ranges = complement(&ranges);
        }
        let mut ascii = [0u64; 2];
        for &(lo, hi) in &ranges {
            for c in lo..=hi.min(127) {
                ascii[c as usize / 64] |= 1 << (c % 64);
            }
        }
        Class { ascii, ranges }
    }

    /// Implementação antiga (item a item, órbita a órbita): referência do teste de equivalência.
    #[cfg(test)]
    fn matches_ref(&self, c: char) -> bool {
        let hit = |c: char| -> bool {
            self.items.iter().any(|it| match *it {
                Item::Range(lo, hi) => lo <= c && c <= hi,
                Item::Set(s, neg) => s.contains(c) != neg,
            })
        };
        let inside = if !self.fold {
            hit(c)
        } else {
            let orbit = fold_orbit(c);
            self.items.iter().any(|it| match *it {
                Item::Range(lo, hi) => orbit.clone().any(|x| lo <= x && x <= hi),
                Item::Set(s, false) => orbit.clone().any(|x| s.contains(x)),
                Item::Set(s, true) => !orbit.clone().any(|x| s.contains(x)),
            })
        };
        inside != self.negated
    }
}

/// Classe compilada: intervalos ordenados e fundidos (dobra e negação já aplicadas) + atalho ASCII.
#[derive(Debug, Clone)]
struct Class {
    ascii: [u64; 2],
    ranges: Vec<(u32, u32)>,
}

impl Class {
    fn matches(&self, c: char) -> bool {
        let c = c as u32;
        if c < 128 {
            return self.ascii[c as usize / 64] & (1 << (c % 64)) != 0;
        }
        in_ranges(&self.ranges, c)
    }
}

const DIGIT: &[(char, char)] = &[('0', '9')];
const SPACE: &[(char, char)] = &[('\t', '\n'), ('\x0C', '\r'), (' ', ' ')];
const WORD: &[(char, char)] = &[('0', '9'), ('A', 'Z'), ('_', '_'), ('a', 'z')];

/// `\d \s \w` e negadas (ASCII, como a doc).
fn perl_class(c: char) -> Option<(Set, bool)> {
    let set = match c.to_ascii_lowercase() {
        'd' => DIGIT,
        's' => SPACE,
        'w' => WORD,
        _ => return None,
    };
    Some((Set::Ascii(set), c.is_ascii_uppercase()))
}

/// Classes POSIX `[:name:]` (tabela da doc).
fn posix_class(name: &str) -> Option<&'static [(char, char)]> {
    Some(match name {
        "alnum" => &[('0', '9'), ('A', 'Z'), ('a', 'z')],
        "alpha" => &[('A', 'Z'), ('a', 'z')],
        "ascii" => &[('\0', '\x7F')],
        "blank" => &[('\t', '\t'), (' ', ' ')],
        "cntrl" => &[('\0', '\x1F'), ('\x7F', '\x7F')],
        "digit" => DIGIT,
        "graph" => &[('!', '~')],
        "lower" => &[('a', 'z')],
        "print" => &[(' ', '~')],
        "punct" => &[('!', '/'), (':', '@'), ('[', '`'), ('{', '~')],
        "space" => &[('\t', '\r'), (' ', ' ')],
        "upper" => &[('A', 'Z')],
        "word" => WORD,
        "xdigit" => &[('0', '9'), ('A', 'F'), ('a', 'f')],
        _ => return None,
    })
}

/// Nome de `\p{...}`: `Any`, categoria geral (1 ou 2 letras, como o RE2: sem `Cn`/`LC`) ou script.
fn unicode_set(name: &str) -> Option<Set> {
    if name == "Any" {
        return Some(Set::Any);
    }
    let mask = GC_NAMES.iter().enumerate().fold(0u32, |m, (i, g)| {
        let hit = if name.len() == 1 { g.starts_with(name) } else { *g == name };
        if hit && *g != "Cn" { m | (1 << i) } else { m }
    });
    if mask != 0 {
        return Some(Set::Gc(mask));
    }
    SCRIPT_NAMES.iter().skip(1).position(|s| *s == name).map(|i| Set::Script((i + 1) as u8))
}

fn gc_index(c: char) -> usize {
    let c = c as u32;
    let i = GC_BOUNDS.partition_point(|&b| (b >> 5) <= c);
    (GC_BOUNDS[i - 1] & 31) as usize
}

#[cfg(test)]
fn script_index(c: char) -> usize {
    let c = c as u32;
    let i = SCRIPT_BOUNDS.partition_point(|&b| (b >> 8) <= c);
    (SCRIPT_BOUNDS[i - 1] & 0xFF) as usize
}

/// Dobra simples de caixa (CaseFolding.txt status C+S).
fn fold(c: char) -> char {
    match FOLD.binary_search_by_key(&(c as u32), |&(s, _)| s) {
        Ok(i) => char::from_u32(FOLD[i].1).unwrap_or(c),
        Err(_) => c,
    }
}

/// `FOLD` invertida: (alvo, origem) ordenada pelo alvo.
fn inv_fold() -> &'static [(u32, u32)] {
    static INV: OnceLock<Vec<(u32, u32)>> = OnceLock::new();
    INV.get_or_init(|| {
        let mut v: Vec<(u32, u32)> = FOLD.iter().map(|&(s, t)| (t, s)).collect();
        v.sort_unstable();
        v
    })
}

/// Todos os caracteres com a mesma dobra de `c` (ex.: `k`, `K`, `K` KELVIN SIGN); órbitas têm no máximo 4.
#[cfg(test)]
fn fold_orbit(c: char) -> impl Iterator<Item = char> + Clone {
    let inv = inv_fold();
    let f = fold(c);
    let lo = inv.partition_point(|&(t, _)| t < f as u32);
    let rest = inv[lo..].iter().take_while(move |&&(t, _)| t == f as u32).filter_map(|&(_, s)| char::from_u32(s));
    std::iter::once(f).chain(rest)
}

// ---------------------------------------------------------------- compilação

/// Instrução da VM; campos `u32` (MAX_INST cabe) para 12 bytes por instrução e menos falta de cache.
#[derive(Debug, Clone, Copy)]
enum Inst {
    Char(char, bool),
    Any(bool),
    Class(u32),
    Look(Look),
    Save(u32),
    Split(u32, u32),
    Jmp(u32),
    Match,
}

struct Compiler {
    prog: Vec<Inst>,
}

impl Compiler {
    fn push(&mut self, i: Inst) -> Result<usize, RegexError> {
        if self.prog.len() >= MAX_INST {
            return Err(RegexError { message: "pattern too large - compile failed".into() });
        }
        self.prog.push(i);
        Ok(self.prog.len() - 1)
    }

    fn patch(&mut self, at: usize, to: usize, second: bool) {
        let to = to as u32;
        match &mut self.prog[at] {
            Inst::Split(a, b) => *(if second { b } else { a }) = to,
            Inst::Jmp(a) => *a = to,
            _ => {}
        }
    }

    /// `Split` preferindo o corpo (`greedy`) ou a saída; devolve o pc para remendar a saída depois.
    fn split(&mut self, body: usize, greedy: bool) -> Result<(usize, bool), RegexError> {
        let (b, none) = (body as u32, NONE as u32);
        let pc = if greedy { self.push(Inst::Split(b, none))? } else { self.push(Inst::Split(none, b))? };
        Ok((pc, greedy))
    }

    fn emit(&mut self, n: &Node) -> Result<(), RegexError> {
        match n {
            Node::Empty => {}
            Node::Lit(c, f) => {
                self.push(Inst::Char(if *f { fold(*c) } else { *c }, *f))?;
            }
            Node::Dot(nl) => {
                self.push(Inst::Any(*nl))?;
            }
            Node::Class(k) => {
                self.push(Inst::Class(*k as u32))?;
            }
            Node::Look(l) => {
                self.push(Inst::Look(*l))?;
            }
            Node::Cap(k, sub) => {
                self.push(Inst::Save(2 * *k as u32))?;
                self.emit(sub)?;
                self.push(Inst::Save(2 * *k as u32 + 1))?;
            }
            Node::Concat(v) => {
                for x in v {
                    self.emit(x)?;
                }
            }
            Node::Alt(v) => {
                let mut jumps = Vec::new();
                for (i, x) in v.iter().enumerate() {
                    if i + 1 == v.len() {
                        self.emit(x)?;
                        break;
                    }
                    let s = self.push(Inst::Split(NONE as u32, NONE as u32))?;
                    self.patch(s, s + 1, false);
                    self.emit(x)?;
                    jumps.push(self.push(Inst::Jmp(NONE as u32))?);
                    let next = self.prog.len();
                    self.patch(s, next, true);
                }
                let end = self.prog.len();
                for j in jumps {
                    self.patch(j, end, false);
                }
            }
            Node::Rep { sub, min, max, greedy, .. } => {
                let g = *greedy;
                match max {
                    None if *min > 0 => {
                        // x{n,} = x{n-1}x+ : o laço volta para o início da última cópia.
                        for _ in 1..*min {
                            self.emit(sub)?;
                        }
                        let last = self.prog.len();
                        self.emit(sub)?;
                        let (s, gr) = self.split(last, g)?;
                        let end = self.prog.len();
                        self.patch(s, end, gr);
                    }
                    None => self.star(sub, g)?,
                    Some(m) => {
                        for _ in 0..*min {
                            self.emit(sub)?;
                        }
                        let mut exits = Vec::new();
                        for _ in *min..*m {
                            let here = self.prog.len();
                            let (s, gr) = self.split(here + 1, g)?;
                            exits.push((s, gr));
                            self.emit(sub)?;
                        }
                        let end = self.prog.len();
                        for (s, gr) in exits {
                            self.patch(s, end, gr);
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// `x*`; com `x` anulável o RE2 compila `(x+)?` para manter a prioridade certa.
    fn star(&mut self, sub: &Node, greedy: bool) -> Result<(), RegexError> {
        if nullable(sub) {
            let here = self.prog.len();
            let (q, qg) = self.split(here + 1, greedy)?;
            let body = self.prog.len();
            self.emit(sub)?;
            let (s, gr) = self.split(body, greedy)?;
            let end = self.prog.len();
            self.patch(s, end, gr);
            self.patch(q, end, qg);
            return Ok(());
        }
        let here = self.prog.len();
        let (s, gr) = self.split(here + 1, greedy)?;
        self.emit(sub)?;
        self.push(Inst::Jmp(here as u32))?;
        let end = self.prog.len();
        self.patch(s, end, gr);
        Ok(())
    }
}

// ---------------------------------------------------------------- execução (Pike VM)

/// Conjunto esparso dos pcs visitados num passo + threads vivas (as que consomem caractere, ou `Match`).
#[derive(Debug, Default)]
struct Threads {
    sparse: Vec<u32>,
    dense: Vec<u32>,
    /// (pc, deslocamento do vetor de capturas em `caps`), em ordem de prioridade.
    run: Vec<(u32, u32)>,
    caps: Vec<u32>,
}

impl Threads {
    /// Dimensiona para `n` instruções. `sparse` pode trazer lixo de buscas anteriores: a pertinência é
    /// confirmada em `dense`, então não precisa zerar (é o que torna o reaproveitamento O(1)).
    fn fit(&mut self, n: usize) -> Result<(), MatchError> {
        if self.sparse.len() < n {
            self.sparse.try_reserve_exact(n - self.sparse.len()).map_err(|_| MatchError::OutOfMemory)?;
            self.sparse.resize(n, 0);
        }
        self.dense.try_reserve_exact(n).map_err(|_| MatchError::OutOfMemory)?;
        self.run.try_reserve_exact(n).map_err(|_| MatchError::OutOfMemory)
    }

    fn clear(&mut self) {
        self.dense.clear();
        self.run.clear();
        self.caps.clear();
    }

    /// Marca `pc` como visitado; `false` se já estava.
    fn insert(&mut self, pc: usize) -> bool {
        let i = self.sparse[pc] as usize;
        if i < self.dense.len() && self.dense[i] as usize == pc {
            return false;
        }
        self.sparse[pc] = self.dense.len() as u32;
        self.dense.push(pc as u32);
        true
    }

    fn bytes(&self) -> usize {
        (self.sparse.capacity() + self.dense.capacity() + self.caps.capacity()) * 4 + self.run.capacity() * 8
    }
}

#[derive(Debug, Clone, Copy)]
enum Frame {
    Pc(u32),
    Restore(u32, u32),
}

/// Memória da VM reaproveitada entre buscas do mesmo `Regex` (sem custo O(programa) a cada `try_find_at`).
#[derive(Debug, Default)]
struct Scratch {
    clist: Threads,
    nlist: Threads,
    stack: Vec<Frame>,
    caps: Vec<u32>,
    best: Vec<u32>,
    slot_map: Vec<u32>,
}

impl Scratch {
    fn bytes(&self) -> usize {
        self.clist.bytes()
            + self.nlist.bytes()
            + self.stack.capacity() * std::mem::size_of::<Frame>()
            + (self.caps.capacity() + self.best.capacity() + self.slot_map.capacity()) * 4
    }
}

// ponytail: scratch maior que isto não volta ao pool (não segura memória depois de uma busca enorme).
const POOL_KEEP_BYTES: usize = 32 << 20;

/// Texto, orçamentos de memória e de trabalho e cancelamento de uma busca.
struct Exec<'a> {
    text: &'a [char],
    used: usize,
    limit: usize,
    /// Trabalho já feito nesta chamada (transições + slots copiados), somado entre as passadas.
    work: u64,
    work_limit: u64,
    /// Próximo valor de `work` em que `cancel()` é consultado.
    next_check: u64,
    /// O erro devolvido veio do teto de trabalho (distingue de `OutOfMemory` real; ver `TOO_COMPLEX`).
    too_complex: bool,
    cancel: &'a dyn Fn() -> bool,
}

impl Exec<'_> {
    /// Conta `n` unidades de trabalho; a cada ~4096 confere teto e cancelamento.
    #[inline]
    fn tick(&mut self, n: u64) -> Result<(), MatchError> {
        self.work += n;
        if self.work >= self.next_check {
            self.next_check = self.work + 4096;
            if self.work > self.work_limit {
                self.too_complex = true;
                return Err(TOO_COMPLEX);
            }
            if (self.cancel)() {
                return Err(MatchError::Canceled);
            }
        }
        Ok(())
    }

    /// Espaço para mais `extra` itens em `v` sem passar do teto e sem abortar se o alocador falhar.
    fn reserve<T>(&mut self, v: &mut Vec<T>, extra: usize) -> Result<(), MatchError> {
        if v.capacity() - v.len() >= extra {
            return Ok(());
        }
        let size = std::mem::size_of::<T>();
        let before = v.capacity();
        let fits = |cap: usize| self.used + (cap - before) * size <= self.limit;
        let doubled = (before * 2).max(v.len() + extra).max(64);
        let want = if fits(doubled) { doubled } else { v.len() + extra };
        if !fits(want) {
            return Err(MatchError::OutOfMemory);
        }
        v.try_reserve_exact(want - v.len()).map_err(|_| MatchError::OutOfMemory)?;
        self.used += (v.capacity() - before) * size;
        Ok(())
    }
}

fn look(l: Look, t: &[char], i: usize) -> bool {
    let before = i.checked_sub(1).and_then(|j| t.get(j)).copied();
    let after = t.get(i).copied();
    let word = |c: Option<char>| c.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
    match l {
        Look::BeginText => i == 0,
        Look::EndText => i == t.len(),
        Look::BeginLine => i == 0 || before == Some('\n'),
        Look::EndLine => i == t.len() || after == Some('\n'),
        Look::Word => word(before) != word(after),
        Look::NotWord => word(before) == word(after),
    }
}

/// Uma busca: pega o `Scratch` do pool do `Regex` e devolve em `release`.
struct Vm<'a> {
    re: &'a Regex,
    s: Scratch,
    x: Exec<'a>,
}

impl<'a> Vm<'a> {
    fn new(re: &'a Regex, text: &'a [char], cancel: &'a dyn Fn() -> bool, lim: Limits) -> Vm<'a> {
        let s = re.pool.lock().ok().and_then(|mut g| g.take()).unwrap_or_default();
        let x = Exec { text, used: 0, limit: lim.bytes, work: 0, work_limit: lim.work, next_check: 0, too_complex: false, cancel };
        Vm { re, s, x }
    }

    fn release(self) {
        if self.s.bytes() <= POOL_KEEP_BYTES {
            if let Ok(mut g) = self.re.pool.lock() {
                *g = Some(self.s);
            }
        }
    }

    /// Grupo 0 numa passada barata (2 slots); os grupos pedidos numa 2ª passada ancorada em `[s, e)` que só
    /// guarda os slots deles (a prioridade das threads não depende das capturas, então o resultado é o mesmo).
    fn find(&mut self, start: usize, groups: &[usize]) -> Result<Option<Captures>, MatchError> {
        let total = self.re.groups;
        let mut want: Vec<usize> = groups.iter().copied().filter(|&g| (1..=total).contains(&g)).collect();
        want.sort_unstable();
        want.dedup();
        self.set_map(&[]);
        if !self.run(2, start, None)? {
            return Ok(None);
        }
        let (s, e) = (self.s.best[0] as usize, self.s.best[1] as usize);
        let mut spans = vec![None; total + 1];
        spans[0] = Some((s, e));
        if !want.is_empty() {
            self.set_map(&want);
            if self.run(2 * (want.len() + 1), s, Some(e))? {
                debug_assert_eq!((self.s.best[0] as usize, self.s.best[1] as usize), (s, e));
                for (k, &g) in want.iter().enumerate() {
                    let p = &self.s.best[2 * (k + 1)..2 * (k + 2)];
                    if p[0] != UNSET && p[1] != UNSET {
                        spans[g] = Some((p[0] as usize, p[1] as usize));
                    }
                }
            }
        }
        Ok(Some(Captures { spans }))
    }

    /// `slot_map[s]` = slot compacto do slot de programa `s` (grupo 0 sempre nos slots 0 e 1; depois os grupos
    /// de `want`, em ordem); `UNSET` = não guardado.
    fn set_map(&mut self, want: &[usize]) {
        let m = &mut self.s.slot_map;
        m.clear();
        m.resize(2 * (self.re.groups + 1), UNSET);
        m[0] = 0;
        m[1] = 1;
        for (k, &g) in want.iter().enumerate() {
            m[2 * g] = 2 * (k as u32 + 1);
            m[2 * g + 1] = 2 * (k as u32 + 1) + 1;
        }
    }

    /// Pike VM. `slots` = posições de captura guardadas por thread (0 = só "existe casamento?", para no
    /// primeiro `Match`; senão `slot_map` diz quais slots do programa são guardados). `end = Some(e)`: busca
    /// ancorada em `start` que para na posição `e` (2ª passada). Casamento em `self.s.best`.
    fn run(&mut self, slots: usize, start: usize, end: Option<usize>) -> Result<bool, MatchError> {
        let re = self.re;
        let n = re.prog.len();
        if slots == 0 {
            self.s.slot_map.clear();
        }
        if self.s.bytes() > self.x.limit {
            let slot_map = std::mem::take(&mut self.s.slot_map);
            self.s = Scratch { slot_map, ..Scratch::default() };
        }
        {
            let s = &mut self.s;
            s.clist.clear();
            s.nlist.clear();
            s.stack.clear();
            s.caps.clear();
            s.best.clear();
            s.clist.fit(n)?;
            s.nlist.fit(n)?;
        }
        self.x.used = self.s.bytes();
        if self.x.used > self.x.limit {
            return Err(MatchError::OutOfMemory);
        }
        let Scratch { clist, nlist, stack, caps, best, slot_map } = &mut self.s;
        let map: &[u32] = slot_map;
        let x = &mut self.x;
        x.reserve(stack, n + 1)?;
        x.reserve(caps, slots)?;
        caps.resize(slots, UNSET);
        x.reserve(best, slots)?;
        let text = x.text;
        let mut found = false;
        let mut pos = start;
        loop {
            if !found && (end.is_none() || pos == start) {
                caps.fill(UNSET);
                re.add(clist, stack, caps, map, x, 0, pos)?;
            }
            x.tick(clist.run.len() as u64)?;
            // Sem threads vivas: acabou se não nascem mais threads (já casou ou busca ancorada); senão avança.
            if clist.run.is_empty() && (found || end.is_some() || pos >= text.len()) {
                break;
            }
            let c = text.get(pos).copied();
            let mut cf = None;
            for &(pc, off) in &clist.run {
                let (pc, off) = (pc as usize, off as usize);
                let ok = match re.prog[pc] {
                    Inst::Match => {
                        if slots == 0 {
                            return Ok(true);
                        }
                        // Thread de maior prioridade que casou: as de menor prioridade morrem aqui.
                        best.clear();
                        best.extend_from_slice(&clist.caps[off..off + slots]);
                        found = true;
                        break;
                    }
                    Inst::Char(ch, false) => c == Some(ch),
                    Inst::Char(ch, true) => c.is_some_and(|c| *cf.get_or_insert_with(|| fold(c)) == ch),
                    Inst::Any(nl) => c.is_some_and(|c| nl || c != '\n'),
                    Inst::Class(k) => c.is_some_and(|c| re.classes[k as usize].matches(c)),
                    _ => false,
                };
                if ok {
                    caps.copy_from_slice(&clist.caps[off..off + slots]);
                    re.add(nlist, stack, caps, map, x, pc + 1, pos + 1)?;
                }
            }
            if pos >= text.len() || end == Some(pos) {
                break;
            }
            std::mem::swap(clist, nlist);
            nlist.clear();
            pos += 1;
        }
        Ok(found)
    }
}

impl Regex {
    /// Segue as transições vazias a partir de `pc0` em ordem de prioridade (pilha explícita, sem recursão).
    /// `caps` = capturas compactas da thread corrente (vazio no modo sem capturas: `Save` vira no-op);
    /// `map` traduz o slot do programa para o compacto (`UNSET` = slot não guardado).
    #[allow(clippy::too_many_arguments)]
    fn add(
        &self,
        list: &mut Threads,
        stack: &mut Vec<Frame>,
        caps: &mut [u32],
        map: &[u32],
        x: &mut Exec,
        pc0: usize,
        pos: usize,
    ) -> Result<(), MatchError> {
        let slots = caps.len();
        // Atalho do caso comum (`a` seguido de `a`): a próxima instrução já consome, sem transições vazias.
        if matches!(self.prog[pc0], Inst::Char(..) | Inst::Any(_) | Inst::Class(_) | Inst::Match) {
            x.tick(1 + slots as u64)?;
            if list.insert(pc0) {
                let off = list.caps.len();
                if slots > 0 {
                    x.reserve(&mut list.caps, slots)?;
                    list.caps.extend_from_slice(caps);
                }
                list.run.push((pc0 as u32, off as u32));
            }
            return Ok(());
        }
        // A pilha tem capacidade `prog.len() + 1` reservada em `run`: cada pc entra uma vez e empilha <= 1 quadro.
        stack.push(Frame::Pc(pc0 as u32));
        while let Some(f) = stack.pop() {
            let mut pc = match f {
                Frame::Pc(pc) => pc as usize,
                Frame::Restore(s, v) => {
                    caps[s as usize] = v;
                    continue;
                }
            };
            while list.insert(pc) {
                x.tick(1)?;
                match self.prog[pc] {
                    Inst::Jmp(t) => pc = t as usize,
                    Inst::Split(a, b) => {
                        stack.push(Frame::Pc(b));
                        pc = a as usize;
                    }
                    Inst::Save(s) if slots > 0 && map[s as usize] != UNSET => {
                        let k = map[s as usize];
                        stack.push(Frame::Restore(k, caps[k as usize]));
                        caps[k as usize] = pos as u32;
                        pc += 1;
                    }
                    Inst::Save(_) => pc += 1,
                    Inst::Look(l) if look(l, x.text, pos) => pc += 1,
                    Inst::Look(_) => break,
                    _ => {
                        let off = list.caps.len();
                        if slots > 0 {
                            x.tick(slots as u64)?;
                            x.reserve(&mut list.caps, slots)?;
                            list.caps.extend_from_slice(caps);
                        }
                        // `run` tem capacidade `n` reservada em `fit`: cada pc entra uma vez por passo.
                        list.run.push((pc as u32, off as u32));
                        break;
                    }
                }
            }
        }
        Ok(())
    }
}


fn nullable(n: &Node) -> bool {
    match n {
        Node::Empty | Node::Look(_) => true,
        Node::Lit(..) | Node::Dot(_) | Node::Class(_) => false,
        Node::Cap(_, s) => nullable(s),
        Node::Concat(v) => v.iter().all(nullable),
        Node::Alt(v) => v.iter().any(nullable),
        Node::Rep { sub, min, .. } => *min == 0 || nullable(sub),
    }
}

// --- Tabelas geradas do Unicode 15.1 (UCD: DerivedGeneralCategory.txt, Scripts.txt, CaseFolding.txt C+S). ---
const GC_NAMES: &[&str] = &["Cn", "Cc", "Cf", "Co", "Cs", "Ll", "Lm", "Lo", "Lt", "Lu", "Mc", "Me", "Mn", "Nd", "Nl", "No", "Pc", "Pd", "Pe", "Pf", "Pi", "Po", "Ps", "Sc", "Sk", "Sm", "So", "Zl", "Zp", "Zs"];
/// `início << 5 | índice em GC_NAMES`; vale até a próxima entrada.
const GC_BOUNDS: &[u32] = &[
    0x1, 0x41D, 0x435, 0x497, 0x4B5, 0x516, 0x532, 0x555, 0x579, 0x595, 0x5B1, 0x5D5,
    0x60D, 0x755, 0x799, 0x7F5, 0x829, 0xB76, 0xB95, 0xBB2, 0xBD8, 0xBF0, 0xC18, 0xC25,
    0xF76, 0xF99, 0xFB2, 0xFD9, 0xFE1, 0x141D, 0x1435, 0x1457, 0x14DA, 0x14F5, 0x1518, 0x153A,
    0x1547, 0x1574, 0x1599, 0x15A2, 0x15DA, 0x15F8, 0x161A, 0x1639, 0x164F, 0x1698, 0x16A5, 0x16D5,
    0x1718, 0x172F, 0x1747, 0x1773, 0x178F, 0x17F5, 0x1809, 0x1AF9, 0x1B09, 0x1BE5, 0x1EF9, 0x1F05,
    0x2009, 0x2025, 0x2049, 0x2065, 0x2089, 0x20A5, 0x20C9, 0x20E5, 0x2109, 0x2125, 0x2149, 0x2165,
    0x2189, 0x21A5, 0x21C9, 0x21E5, 0x2209, 0x2225, 0x2249, 0x2265, 0x2289, 0x22A5, 0x22C9, 0x22E5,
    0x2309, 0x2325, 0x2349, 0x2365, 0x2389, 0x23A5, 0x23C9, 0x23E5, 0x2409, 0x2425, 0x2449, 0x2465,
    0x2489, 0x24A5, 0x24C9, 0x24E5, 0x2509, 0x2525, 0x2549, 0x2565, 0x2589, 0x25A5, 0x25C9, 0x25E5,
    0x2609, 0x2625, 0x2649, 0x2665, 0x2689, 0x26A5, 0x26C9, 0x26E5, 0x2729, 0x2745, 0x2769, 0x2785,
    0x27A9, 0x27C5, 0x27E9, 0x2805, 0x2829, 0x2845, 0x2869, 0x2885, 0x28A9, 0x28C5, 0x28E9, 0x2905,
    0x2949, 0x2965, 0x2989, 0x29A5, 0x29C9, 0x29E5, 0x2A09, 0x2A25, 0x2A49, 0x2A65, 0x2A89, 0x2AA5,
    0x2AC9, 0x2AE5, 0x2B09, 0x2B25, 0x2B49, 0x2B65, 0x2B89, 0x2BA5, 0x2BC9, 0x2BE5, 0x2C09, 0x2C25,
    0x2C49, 0x2C65, 0x2C89, 0x2CA5, 0x2CC9, 0x2CE5, 0x2D09, 0x2D25, 0x2D49, 0x2D65, 0x2D89, 0x2DA5,
    0x2DC9, 0x2DE5, 0x2E09, 0x2E25, 0x2E49, 0x2E65, 0x2E89, 0x2EA5, 0x2EC9, 0x2EE5, 0x2F09, 0x2F45,
    0x2F69, 0x2F85, 0x2FA9, 0x2FC5, 0x3029, 0x3065, 0x3089, 0x30A5, 0x30C9, 0x3105, 0x3129, 0x3185,
    0x31C9, 0x3245, 0x3269, 0x32A5, 0x32C9, 0x3325, 0x3389, 0x33C5, 0x33E9, 0x3425, 0x3449, 0x3465,
    0x3489, 0x34A5, 0x34C9, 0x3505, 0x3529, 0x3545, 0x3589, 0x35A5, 0x35C9, 0x3605, 0x3629, 0x3685,
    0x36A9, 0x36C5, 0x36E9, 0x3725, 0x3767, 0x3789, 0x37A5, 0x3807, 0x3889, 0x38A8, 0x38C5, 0x38E9,
    0x3908, 0x3925, 0x3949, 0x3968, 0x3985, 0x39A9, 0x39C5, 0x39E9, 0x3A05, 0x3A29, 0x3A45, 0x3A69,
    0x3A85, 0x3AA9, 0x3AC5, 0x3AE9, 0x3B05, 0x3B29, 0x3B45, 0x3B69, 0x3B85, 0x3BC9, 0x3BE5, 0x3C09,
    0x3C25, 0x3C49, 0x3C65, 0x3C89, 0x3CA5, 0x3CC9, 0x3CE5, 0x3D09, 0x3D25, 0x3D49, 0x3D65, 0x3D89,
    0x3DA5, 0x3DC9, 0x3DE5, 0x3E29, 0x3E48, 0x3E65, 0x3E89, 0x3EA5, 0x3EC9, 0x3F25, 0x3F49, 0x3F65,
    0x3F89, 0x3FA5, 0x3FC9, 0x3FE5, 0x4009, 0x4025, 0x4049, 0x4065, 0x4089, 0x40A5, 0x40C9, 0x40E5,
    0x4109, 0x4125, 0x4149, 0x4165, 0x4189, 0x41A5, 0x41C9, 0x41E5, 0x4209, 0x4225, 0x4249, 0x4265,
    0x4289, 0x42A5, 0x42C9, 0x42E5, 0x4309, 0x4325, 0x4349, 0x4365, 0x4389, 0x43A5, 0x43C9, 0x43E5,
    0x4409, 0x4425, 0x4449, 0x4465, 0x4489, 0x44A5, 0x44C9, 0x44E5, 0x4509, 0x4525, 0x4549, 0x4565,
    0x4589, 0x45A5, 0x45C9, 0x45E5, 0x4609, 0x4625, 0x4649, 0x4665, 0x4749, 0x4785, 0x47A9, 0x47E5,
    0x4829, 0x4845, 0x4869, 0x48E5, 0x4909, 0x4925, 0x4949, 0x4965, 0x4989, 0x49A5, 0x49C9, 0x49E5,
    0x5287, 0x52A5, 0x5606, 0x5858, 0x58C6, 0x5A58, 0x5C06, 0x5CB8, 0x5D86, 0x5DB8, 0x5DC6, 0x5DF8,
    0x600C, 0x6E09, 0x6E25, 0x6E49, 0x6E65, 0x6E86, 0x6EB8, 0x6EC9, 0x6EE5, 0x6F00, 0x6F46, 0x6F65,
    0x6FD5, 0x6FE9, 0x7000, 0x7098, 0x70C9, 0x70F5, 0x7109, 0x7160, 0x7189, 0x71A0, 0x71C9, 0x7205,
    0x7229, 0x7440, 0x7469, 0x7585, 0x79E9, 0x7A05, 0x7A49, 0x7AA5, 0x7B09, 0x7B25, 0x7B49, 0x7B65,
    0x7B89, 0x7BA5, 0x7BC9, 0x7BE5, 0x7C09, 0x7C25, 0x7C49, 0x7C65, 0x7C89, 0x7CA5, 0x7CC9, 0x7CE5,
    0x7D09, 0x7D25, 0x7D49, 0x7D65, 0x7D89, 0x7DA5, 0x7DC9, 0x7DE5, 0x7E89, 0x7EA5, 0x7ED9, 0x7EE9,
    0x7F05, 0x7F29, 0x7F65, 0x7FA9, 0x8605, 0x8C09, 0x8C25, 0x8C49, 0x8C65, 0x8C89, 0x8CA5, 0x8CC9,
    0x8CE5, 0x8D09, 0x8D25, 0x8D49, 0x8D65, 0x8D89, 0x8DA5, 0x8DC9, 0x8DE5, 0x8E09, 0x8E25, 0x8E49,
    0x8E65, 0x8E89, 0x8EA5, 0x8EC9, 0x8EE5, 0x8F09, 0x8F25, 0x8F49, 0x8F65, 0x8F89, 0x8FA5, 0x8FC9,
    0x8FE5, 0x9009, 0x9025, 0x905A, 0x906C, 0x910B, 0x9149, 0x9165, 0x9189, 0x91A5, 0x91C9, 0x91E5,
    0x9209, 0x9225, 0x9249, 0x9265, 0x9289, 0x92A5, 0x92C9, 0x92E5, 0x9309, 0x9325, 0x9349, 0x9365,
    0x9389, 0x93A5, 0x93C9, 0x93E5, 0x9409, 0x9425, 0x9449, 0x9465, 0x9489, 0x94A5, 0x94C9, 0x94E5,
    0x9509, 0x9525, 0x9549, 0x9565, 0x9589, 0x95A5, 0x95C9, 0x95E5, 0x9609, 0x9625, 0x9649, 0x9665,
    0x9689, 0x96A5, 0x96C9, 0x96E5, 0x9709, 0x9725, 0x9749, 0x9765, 0x9789, 0x97A5, 0x97C9, 0x97E5,
    0x9809, 0x9845, 0x9869, 0x9885, 0x98A9, 0x98C5, 0x98E9, 0x9905, 0x9929, 0x9945, 0x9969, 0x9985,
    0x99A9, 0x99C5, 0x9A09, 0x9A25, 0x9A49, 0x9A65, 0x9A89, 0x9AA5, 0x9AC9, 0x9AE5, 0x9B09, 0x9B25,
    0x9B49, 0x9B65, 0x9B89, 0x9BA5, 0x9BC9, 0x9BE5, 0x9C09, 0x9C25, 0x9C49, 0x9C65, 0x9C89, 0x9CA5,
    0x9CC9, 0x9CE5, 0x9D09, 0x9D25, 0x9D49, 0x9D65, 0x9D89, 0x9DA5, 0x9DC9, 0x9DE5, 0x9E09, 0x9E25,
    0x9E49, 0x9E65, 0x9E89, 0x9EA5, 0x9EC9, 0x9EE5, 0x9F09, 0x9F25, 0x9F49, 0x9F65, 0x9F89, 0x9FA5,
    0x9FC9, 0x9FE5, 0xA009, 0xA025, 0xA049, 0xA065, 0xA089, 0xA0A5, 0xA0C9, 0xA0E5, 0xA109, 0xA125,
    0xA149, 0xA165, 0xA189, 0xA1A5, 0xA1C9, 0xA1E5, 0xA209, 0xA225, 0xA249, 0xA265, 0xA289, 0xA2A5,
    0xA2C9, 0xA2E5, 0xA309, 0xA325, 0xA349, 0xA365, 0xA389, 0xA3A5, 0xA3C9, 0xA3E5, 0xA409, 0xA425,
    0xA449, 0xA465, 0xA489, 0xA4A5, 0xA4C9, 0xA4E5, 0xA509, 0xA525, 0xA549, 0xA565, 0xA589, 0xA5A5,
    0xA5C9, 0xA5E5, 0xA600, 0xA629, 0xAAE0, 0xAB26, 0xAB55, 0xAC05, 0xB135, 0xB151, 0xB160, 0xB1BA,
    0xB1F7, 0xB200, 0xB22C, 0xB7D1, 0xB7EC, 0xB815, 0xB82C, 0xB875, 0xB88C, 0xB8D5, 0xB8EC, 0xB900,
    0xBA07, 0xBD60, 0xBDE7, 0xBE75, 0xBEA0, 0xC002, 0xC0D9, 0xC135, 0xC177, 0xC195, 0xC1DA, 0xC20C,
    0xC375, 0xC382, 0xC3B5, 0xC407, 0xC806, 0xC827, 0xC96C, 0xCC0D, 0xCD55, 0xCDC7, 0xCE0C, 0xCE27,
    0xDA95, 0xDAA7, 0xDACC, 0xDBA2, 0xDBDA, 0xDBEC, 0xDCA6, 0xDCEC, 0xDD3A, 0xDD4C, 0xDDC7, 0xDE0D,
    0xDF47, 0xDFBA, 0xDFE7, 0xE015, 0xE1C0, 0xE1E2, 0xE207, 0xE22C, 0xE247, 0xE60C, 0xE960, 0xE9A7,
    0xF4CC, 0xF627, 0xF640, 0xF80D, 0xF947, 0xFD6C, 0xFE86, 0xFEDA, 0xFEF5, 0xFF46, 0xFF60, 0xFFAC,
    0xFFD7, 0x10007, 0x102CC, 0x10346, 0x1036C, 0x10486, 0x104AC, 0x10506, 0x1052C, 0x105C0, 0x10615, 0x107E0,
    0x10807, 0x10B2C, 0x10B80, 0x10BD5, 0x10BE0, 0x10C07, 0x10D60, 0x10E07, 0x11118, 0x11127, 0x111E0, 0x11202,
    0x11240, 0x1130C, 0x11407, 0x11926, 0x1194C, 0x11C42, 0x11C6C, 0x1206A, 0x12087, 0x1274C, 0x1276A, 0x1278C,
    0x127A7, 0x127CA, 0x1282C, 0x1292A, 0x129AC, 0x129CA, 0x12A07, 0x12A2C, 0x12B07, 0x12C4C, 0x12C95, 0x12CCD,
    0x12E15, 0x12E26, 0x12E47, 0x1302C, 0x1304A, 0x13080, 0x130A7, 0x131A0, 0x131E7, 0x13220, 0x13267, 0x13520,
    0x13547, 0x13620, 0x13647, 0x13660, 0x136C7, 0x13740, 0x1378C, 0x137A7, 0x137CA, 0x1382C, 0x138A0, 0x138EA,
    0x13920, 0x1396A, 0x139AC, 0x139C7, 0x139E0, 0x13AEA, 0x13B00, 0x13B87, 0x13BC0, 0x13BE7, 0x13C4C, 0x13C80,
    0x13CCD, 0x13E07, 0x13E57, 0x13E8F, 0x13F5A, 0x13F77, 0x13F87, 0x13FB5, 0x13FCC, 0x13FE0, 0x1402C, 0x1406A,
    0x14080, 0x140A7, 0x14160, 0x141E7, 0x14220, 0x14267, 0x14520, 0x14547, 0x14620, 0x14647, 0x14680, 0x146A7,
    0x146E0, 0x14707, 0x14740, 0x1478C, 0x147A0, 0x147CA, 0x1482C, 0x14860, 0x148EC, 0x14920, 0x1496C, 0x149C0,
    0x14A2C, 0x14A40, 0x14B27, 0x14BA0, 0x14BC7, 0x14BE0, 0x14CCD, 0x14E0C, 0x14E47, 0x14EAC, 0x14ED5, 0x14EE0,
    0x1502C, 0x1506A, 0x15080, 0x150A7, 0x151C0, 0x151E7, 0x15240, 0x15267, 0x15520, 0x15547, 0x15620, 0x15647,
    0x15680, 0x156A7, 0x15740, 0x1578C, 0x157A7, 0x157CA, 0x1582C, 0x158C0, 0x158EC, 0x1592A, 0x15940, 0x1596A,
    0x159AC, 0x159C0, 0x15A07, 0x15A20, 0x15C07, 0x15C4C, 0x15C80, 0x15CCD, 0x15E15, 0x15E37, 0x15E40, 0x15F27,
    0x15F4C, 0x16000, 0x1602C, 0x1604A, 0x16080, 0x160A7, 0x161A0, 0x161E7, 0x16220, 0x16267, 0x16520, 0x16547,
    0x16620, 0x16647, 0x16680, 0x166A7, 0x16740, 0x1678C, 0x167A7, 0x167CA, 0x167EC, 0x1680A, 0x1682C, 0x168A0,
    0x168EA, 0x16920, 0x1696A, 0x169AC, 0x169C0, 0x16AAC, 0x16AEA, 0x16B00, 0x16B87, 0x16BC0, 0x16BE7, 0x16C4C,
    0x16C80, 0x16CCD, 0x16E1A, 0x16E27, 0x16E4F, 0x16F00, 0x1704C, 0x17067, 0x17080, 0x170A7, 0x17160, 0x171C7,
    0x17220, 0x17247, 0x172C0, 0x17327, 0x17360, 0x17387, 0x173A0, 0x173C7, 0x17400, 0x17467, 0x174A0, 0x17507,
    0x17560, 0x175C7, 0x17740, 0x177CA, 0x1780C, 0x1782A, 0x17860, 0x178CA, 0x17920, 0x1794A, 0x179AC, 0x179C0,
    0x17A07, 0x17A20, 0x17AEA, 0x17B00, 0x17CCD, 0x17E0F, 0x17E7A, 0x17F37, 0x17F5A, 0x17F60, 0x1800C, 0x1802A,
    0x1808C, 0x180A7, 0x181A0, 0x181C7, 0x18220, 0x18247, 0x18520, 0x18547, 0x18740, 0x1878C, 0x187A7, 0x187CC,
    0x1882A, 0x188A0, 0x188CC, 0x18920, 0x1894C, 0x189C0, 0x18AAC, 0x18AE0, 0x18B07, 0x18B60, 0x18BA7, 0x18BC0,
    0x18C07, 0x18C4C, 0x18C80, 0x18CCD, 0x18E00, 0x18EF5, 0x18F0F, 0x18FFA, 0x19007, 0x1902C, 0x1904A, 0x19095,
    0x190A7, 0x191A0, 0x191C7, 0x19220, 0x19247, 0x19520, 0x19547, 0x19680, 0x196A7, 0x19740, 0x1978C, 0x197A7,
    0x197CA, 0x197EC, 0x1980A, 0x198A0, 0x198CC, 0x198EA, 0x19920, 0x1994A, 0x1998C, 0x199C0, 0x19AAA, 0x19AE0,
    0x19BA7, 0x19BE0, 0x19C07, 0x19C4C, 0x19C80, 0x19CCD, 0x19E00, 0x19E27, 0x19E6A, 0x19E80, 0x1A00C, 0x1A04A,
    0x1A087, 0x1A1A0, 0x1A1C7, 0x1A220, 0x1A247, 0x1A76C, 0x1A7A7, 0x1A7CA, 0x1A82C, 0x1A8A0, 0x1A8CA, 0x1A920,
    0x1A94A, 0x1A9AC, 0x1A9C7, 0x1A9FA, 0x1AA00, 0x1AA87, 0x1AAEA, 0x1AB0F, 0x1ABE7, 0x1AC4C, 0x1AC80, 0x1ACCD,
    0x1AE0F, 0x1AF3A, 0x1AF47, 0x1B000, 0x1B02C, 0x1B04A, 0x1B080, 0x1B0A7, 0x1B2E0, 0x1B347, 0x1B640, 0x1B667,
    0x1B780, 0x1B7A7, 0x1B7C0, 0x1B807, 0x1B8E0, 0x1B94C, 0x1B960, 0x1B9EA, 0x1BA4C, 0x1BAA0, 0x1BACC, 0x1BAE0,
    0x1BB0A, 0x1BC00, 0x1BCCD, 0x1BE00, 0x1BE4A, 0x1BE95, 0x1BEA0, 0x1C027, 0x1C62C, 0x1C647, 0x1C68C, 0x1C760,
    0x1C7F7, 0x1C807, 0x1C8C6, 0x1C8EC, 0x1C9F5, 0x1CA0D, 0x1CB55, 0x1CB80, 0x1D027, 0x1D060, 0x1D087, 0x1D0A0,
    0x1D0C7, 0x1D160, 0x1D187, 0x1D480, 0x1D4A7, 0x1D4C0, 0x1D4E7, 0x1D62C, 0x1D647, 0x1D68C, 0x1D7A7, 0x1D7C0,
    0x1D807, 0x1D8A0, 0x1D8C6, 0x1D8E0, 0x1D90C, 0x1D9E0, 0x1DA0D, 0x1DB40, 0x1DB87, 0x1DC00, 0x1E007, 0x1E03A,
    0x1E095, 0x1E27A, 0x1E295, 0x1E2BA, 0x1E30C, 0x1E35A, 0x1E40D, 0x1E54F, 0x1E69A, 0x1E6AC, 0x1E6DA, 0x1E6EC,
    0x1E71A, 0x1E72C, 0x1E756, 0x1E772, 0x1E796, 0x1E7B2, 0x1E7CA, 0x1E807, 0x1E900, 0x1E927, 0x1EDA0, 0x1EE2C,
    0x1EFEA, 0x1F00C, 0x1F0B5, 0x1F0CC, 0x1F107, 0x1F1AC, 0x1F300, 0x1F32C, 0x1F7A0, 0x1F7DA, 0x1F8CC, 0x1F8FA,
    0x1F9A0, 0x1F9DA, 0x1FA15, 0x1FABA, 0x1FB35, 0x1FB60, 0x20007, 0x2056A, 0x205AC, 0x2062A, 0x2064C, 0x2070A,
    0x2072C, 0x2076A, 0x207AC, 0x207E7, 0x2080D, 0x20955, 0x20A07, 0x20ACA, 0x20B0C, 0x20B47, 0x20BCC, 0x20C27,
    0x20C4A, 0x20CA7, 0x20CEA, 0x20DC7, 0x20E2C, 0x20EA7, 0x2104C, 0x2106A, 0x210AC, 0x210EA, 0x211AC, 0x211C7,
    0x211EA, 0x2120D, 0x2134A, 0x213AC, 0x213DA, 0x21409, 0x218C0, 0x218E9, 0x21900, 0x219A9, 0x219C0, 0x21A05,
    0x21F75, 0x21F86, 0x21FA5, 0x22007, 0x24920, 0x24947, 0x249C0, 0x24A07, 0x24AE0, 0x24B07, 0x24B20, 0x24B47,
    0x24BC0, 0x24C07, 0x25120, 0x25147, 0x251C0, 0x25207, 0x25620, 0x25647, 0x256C0, 0x25707, 0x257E0, 0x25807,
    0x25820, 0x25847, 0x258C0, 0x25907, 0x25AE0, 0x25B07, 0x26220, 0x26247, 0x262C0, 0x26307, 0x26B60, 0x26BAC,
    0x26C15, 0x26D2F, 0x26FA0, 0x27007, 0x2721A, 0x27340, 0x27409, 0x27EC0, 0x27F05, 0x27FC0, 0x28011, 0x28027,
    0x2CDBA, 0x2CDD5, 0x2CDE7, 0x2D01D, 0x2D027, 0x2D376, 0x2D392, 0x2D3A0, 0x2D407, 0x2DD75, 0x2DDCE, 0x2DE27,
    0x2DF20, 0x2E007, 0x2E24C, 0x2E2AA, 0x2E2C0, 0x2E3E7, 0x2E64C, 0x2E68A, 0x2E6B5, 0x2E6E0, 0x2E807, 0x2EA4C,
    0x2EA80, 0x2EC07, 0x2EDA0, 0x2EDC7, 0x2EE20, 0x2EE4C, 0x2EE80, 0x2F007, 0x2F68C, 0x2F6CA, 0x2F6EC, 0x2F7CA,
    0x2F8CC, 0x2F8EA, 0x2F92C, 0x2FA95, 0x2FAE6, 0x2FB15, 0x2FB77, 0x2FB87, 0x2FBAC, 0x2FBC0, 0x2FC0D, 0x2FD40,
    0x2FE0F, 0x2FF40, 0x30015, 0x300D1, 0x300F5, 0x3016C, 0x301C2, 0x301EC, 0x3020D, 0x30340, 0x30407, 0x30866,
    0x30887, 0x30F20, 0x31007, 0x310AC, 0x310E7, 0x3152C, 0x31547, 0x31560, 0x31607, 0x31EC0, 0x32007, 0x323E0,
    0x3240C, 0x3246A, 0x324EC, 0x3252A, 0x32580, 0x3260A, 0x3264C, 0x3266A, 0x3272C, 0x32780, 0x3281A, 0x32820,
    0x32895, 0x328CD, 0x32A07, 0x32DC0, 0x32E07, 0x32EA0, 0x33007, 0x33580, 0x33607, 0x33940, 0x33A0D, 0x33B4F,
    0x33B60, 0x33BDA, 0x34007, 0x342EC, 0x3432A, 0x3436C, 0x34380, 0x343D5, 0x34407, 0x34AAA, 0x34ACC, 0x34AEA,
    0x34B0C, 0x34BE0, 0x34C0C, 0x34C2A, 0x34C4C, 0x34C6A, 0x34CAC, 0x34DAA, 0x34E6C, 0x34FA0, 0x34FEC, 0x3500D,
    0x35140, 0x3520D, 0x35340, 0x35415, 0x354E6, 0x35515, 0x355C0, 0x3560C, 0x357CB, 0x357EC, 0x359E0, 0x3600C,
    0x3608A, 0x360A7, 0x3668C, 0x366AA, 0x366CC, 0x3676A, 0x3678C, 0x367AA, 0x3684C, 0x3686A, 0x368A7, 0x369A0,
    0x36A0D, 0x36B55, 0x36C3A, 0x36D6C, 0x36E9A, 0x36FB5, 0x36FE0, 0x3700C, 0x3704A, 0x37067, 0x3742A, 0x3744C,
    0x374CA, 0x3750C, 0x3754A, 0x3756C, 0x375C7, 0x3760D, 0x37747, 0x37CCC, 0x37CEA, 0x37D0C, 0x37D4A, 0x37DAC,
    0x37DCA, 0x37DEC, 0x37E4A, 0x37E80, 0x37F95, 0x38007, 0x3848A, 0x3858C, 0x3868A, 0x386CC, 0x38700, 0x38775,
    0x3880D, 0x38940, 0x389A7, 0x38A0D, 0x38B47, 0x38F06, 0x38FD5, 0x39005, 0x39120, 0x39209, 0x39760, 0x397A9,
    0x39815, 0x39900, 0x39A0C, 0x39A75, 0x39A8C, 0x39C2A, 0x39C4C, 0x39D27, 0x39DAC, 0x39DC7, 0x39E8C, 0x39EA7,
    0x39EEA, 0x39F0C, 0x39F47, 0x39F60, 0x3A005, 0x3A586, 0x3AD65, 0x3AF06, 0x3AF25, 0x3B366, 0x3B80C, 0x3C009,
    0x3C025, 0x3C049, 0x3C065, 0x3C089, 0x3C0A5, 0x3C0C9, 0x3C0E5, 0x3C109, 0x3C125, 0x3C149, 0x3C165, 0x3C189,
    0x3C1A5, 0x3C1C9, 0x3C1E5, 0x3C209, 0x3C225, 0x3C249, 0x3C265, 0x3C289, 0x3C2A5, 0x3C2C9, 0x3C2E5, 0x3C309,
    0x3C325, 0x3C349, 0x3C365, 0x3C389, 0x3C3A5, 0x3C3C9, 0x3C3E5, 0x3C409, 0x3C425, 0x3C449, 0x3C465, 0x3C489,
    0x3C4A5, 0x3C4C9, 0x3C4E5, 0x3C509, 0x3C525, 0x3C549, 0x3C565, 0x3C589, 0x3C5A5, 0x3C5C9, 0x3C5E5, 0x3C609,
    0x3C625, 0x3C649, 0x3C665, 0x3C689, 0x3C6A5, 0x3C6C9, 0x3C6E5, 0x3C709, 0x3C725, 0x3C749, 0x3C765, 0x3C789,
    0x3C7A5, 0x3C7C9, 0x3C7E5, 0x3C809, 0x3C825, 0x3C849, 0x3C865, 0x3C889, 0x3C8A5, 0x3C8C9, 0x3C8E5, 0x3C909,
    0x3C925, 0x3C949, 0x3C965, 0x3C989, 0x3C9A5, 0x3C9C9, 0x3C9E5, 0x3CA09, 0x3CA25, 0x3CA49, 0x3CA65, 0x3CA89,
    0x3CAA5, 0x3CAC9, 0x3CAE5, 0x3CB09, 0x3CB25, 0x3CB49, 0x3CB65, 0x3CB89, 0x3CBA5, 0x3CBC9, 0x3CBE5, 0x3CC09,
    0x3CC25, 0x3CC49, 0x3CC65, 0x3CC89, 0x3CCA5, 0x3CCC9, 0x3CCE5, 0x3CD09, 0x3CD25, 0x3CD49, 0x3CD65, 0x3CD89,
    0x3CDA5, 0x3CDC9, 0x3CDE5, 0x3CE09, 0x3CE25, 0x3CE49, 0x3CE65, 0x3CE89, 0x3CEA5, 0x3CEC9, 0x3CEE5, 0x3CF09,
    0x3CF25, 0x3CF49, 0x3CF65, 0x3CF89, 0x3CFA5, 0x3CFC9, 0x3CFE5, 0x3D009, 0x3D025, 0x3D049, 0x3D065, 0x3D089,
    0x3D0A5, 0x3D0C9, 0x3D0E5, 0x3D109, 0x3D125, 0x3D149, 0x3D165, 0x3D189, 0x3D1A5, 0x3D1C9, 0x3D1E5, 0x3D209,
    0x3D225, 0x3D249, 0x3D265, 0x3D289, 0x3D2A5, 0x3D3C9, 0x3D3E5, 0x3D409, 0x3D425, 0x3D449, 0x3D465, 0x3D489,
    0x3D4A5, 0x3D4C9, 0x3D4E5, 0x3D509, 0x3D525, 0x3D549, 0x3D565, 0x3D589, 0x3D5A5, 0x3D5C9, 0x3D5E5, 0x3D609,
    0x3D625, 0x3D649, 0x3D665, 0x3D689, 0x3D6A5, 0x3D6C9, 0x3D6E5, 0x3D709, 0x3D725, 0x3D749, 0x3D765, 0x3D789,
    0x3D7A5, 0x3D7C9, 0x3D7E5, 0x3D809, 0x3D825, 0x3D849, 0x3D865, 0x3D889, 0x3D8A5, 0x3D8C9, 0x3D8E5, 0x3D909,
    0x3D925, 0x3D949, 0x3D965, 0x3D989, 0x3D9A5, 0x3D9C9, 0x3D9E5, 0x3DA09, 0x3DA25, 0x3DA49, 0x3DA65, 0x3DA89,
    0x3DAA5, 0x3DAC9, 0x3DAE5, 0x3DB09, 0x3DB25, 0x3DB49, 0x3DB65, 0x3DB89, 0x3DBA5, 0x3DBC9, 0x3DBE5, 0x3DC09,
    0x3DC25, 0x3DC49, 0x3DC65, 0x3DC89, 0x3DCA5, 0x3DCC9, 0x3DCE5, 0x3DD09, 0x3DD25, 0x3DD49, 0x3DD65, 0x3DD89,
    0x3DDA5, 0x3DDC9, 0x3DDE5, 0x3DE09, 0x3DE25, 0x3DE49, 0x3DE65, 0x3DE89, 0x3DEA5, 0x3DEC9, 0x3DEE5, 0x3DF09,
    0x3DF25, 0x3DF49, 0x3DF65, 0x3DF89, 0x3DFA5, 0x3DFC9, 0x3DFE5, 0x3E109, 0x3E205, 0x3E2C0, 0x3E309, 0x3E3C0,
    0x3E405, 0x3E509, 0x3E605, 0x3E709, 0x3E805, 0x3E8C0, 0x3E909, 0x3E9C0, 0x3EA05, 0x3EB00, 0x3EB29, 0x3EB40,
    0x3EB69, 0x3EB80, 0x3EBA9, 0x3EBC0, 0x3EBE9, 0x3EC05, 0x3ED09, 0x3EE05, 0x3EFC0, 0x3F005, 0x3F108, 0x3F205,
    0x3F308, 0x3F405, 0x3F508, 0x3F605, 0x3F6A0, 0x3F6C5, 0x3F709, 0x3F788, 0x3F7B8, 0x3F7C5, 0x3F7F8, 0x3F845,
    0x3F8A0, 0x3F8C5, 0x3F909, 0x3F988, 0x3F9B8, 0x3FA05, 0x3FA80, 0x3FAC5, 0x3FB09, 0x3FB80, 0x3FBB8, 0x3FC05,
    0x3FD09, 0x3FDB8, 0x3FE00, 0x3FE45, 0x3FEA0, 0x3FEC5, 0x3FF09, 0x3FF88, 0x3FFB8, 0x3FFE0, 0x4001D, 0x40162,
    0x40211, 0x402D5, 0x40314, 0x40333, 0x40356, 0x40374, 0x403B3, 0x403D6, 0x403F4, 0x40415, 0x4051B, 0x4053C,
    0x40542, 0x405FD, 0x40615, 0x40734, 0x40753, 0x40775, 0x407F0, 0x40835, 0x40899, 0x408B6, 0x408D2, 0x408F5,
    0x40A59, 0x40A75, 0x40A90, 0x40AB5, 0x40BFD, 0x40C02, 0x40CA0, 0x40CC2, 0x40E0F, 0x40E26, 0x40E40, 0x40E8F,
    0x40F59, 0x40FB6, 0x40FD2, 0x40FE6, 0x4100F, 0x41159, 0x411B6, 0x411D2, 0x411E0, 0x41206, 0x413A0, 0x41417,
    0x41820, 0x41A0C, 0x41BAB, 0x41C2C, 0x41C4B, 0x41CAC, 0x41E20, 0x4201A, 0x42049, 0x4207A, 0x420E9, 0x4211A,
    0x42145, 0x42169, 0x421C5, 0x42209, 0x42265, 0x4229A, 0x422A9, 0x422DA, 0x42319, 0x42329, 0x423DA, 0x42489,
    0x424BA, 0x424C9, 0x424FA, 0x42509, 0x4253A, 0x42549, 0x425DA, 0x425E5, 0x42609, 0x42685, 0x426A7, 0x42725,
    0x4275A, 0x42785, 0x427C9, 0x42819, 0x428A9, 0x428C5, 0x4295A, 0x42979, 0x4299A, 0x429C5, 0x429FA, 0x42A0F,
    0x42C0E, 0x43069, 0x43085, 0x430AE, 0x4312F, 0x4315A, 0x43180, 0x43219, 0x432BA, 0x43359, 0x4339A, 0x43419,
    0x4343A, 0x43479, 0x4349A, 0x434D9, 0x434FA, 0x435D9, 0x435FA, 0x439D9, 0x43A1A, 0x43A59, 0x43A7A, 0x43A99,
    0x43ABA, 0x43E99, 0x4601A, 0x46116, 0x46132, 0x46156, 0x46172, 0x4619A, 0x46419, 0x4645A, 0x46536, 0x46552,
    0x4657A, 0x46F99, 0x46FBA, 0x47379, 0x4769A, 0x47B99, 0x47C5A, 0x484E0, 0x4881A, 0x48960, 0x48C0F, 0x4939A,
    0x49D4F, 0x4A01A, 0x4B6F9, 0x4B71A, 0x4B839, 0x4B85A, 0x4BF19, 0x4C01A, 0x4CDF9, 0x4CE1A, 0x4ED16, 0x4ED32,
    0x4ED56, 0x4ED72, 0x4ED96, 0x4EDB2, 0x4EDD6, 0x4EDF2, 0x4EE16, 0x4EE32, 0x4EE56, 0x4EE72, 0x4EE96, 0x4EEB2,
    0x4EECF, 0x4F29A, 0x4F819, 0x4F8B6, 0x4F8D2, 0x4F8F9, 0x4FCD6, 0x4FCF2, 0x4FD16, 0x4FD32, 0x4FD56, 0x4FD72,
    0x4FD96, 0x4FDB2, 0x4FDD6, 0x4FDF2, 0x4FE19, 0x5001A, 0x52019, 0x53076, 0x53092, 0x530B6, 0x530D2, 0x530F6,
    0x53112, 0x53136, 0x53152, 0x53176, 0x53192, 0x531B6, 0x531D2, 0x531F6, 0x53212, 0x53236, 0x53252, 0x53276,
    0x53292, 0x532B6, 0x532D2, 0x532F6, 0x53312, 0x53339, 0x53B16, 0x53B32, 0x53B56, 0x53B72, 0x53B99, 0x53F96,
    0x53FB2, 0x53FD9, 0x5601A, 0x56619, 0x568BA, 0x568F9, 0x569BA, 0x56E80, 0x56EDA, 0x572C0, 0x572FA, 0x58009,
    0x58605, 0x58C09, 0x58C25, 0x58C49, 0x58CA5, 0x58CE9, 0x58D05, 0x58D29, 0x58D45, 0x58D69, 0x58D85, 0x58DA9,
    0x58E25, 0x58E49, 0x58E65, 0x58EA9, 0x58EC5, 0x58F86, 0x58FC9, 0x59025, 0x59049, 0x59065, 0x59089, 0x590A5,
    0x590C9, 0x590E5, 0x59109, 0x59125, 0x59149, 0x59165, 0x59189, 0x591A5, 0x591C9, 0x591E5, 0x59209, 0x59225,
    0x59249, 0x59265, 0x59289, 0x592A5, 0x592C9, 0x592E5, 0x59309, 0x59325, 0x59349, 0x59365, 0x59389, 0x593A5,
    0x593C9, 0x593E5, 0x59409, 0x59425, 0x59449, 0x59465, 0x59489, 0x594A5, 0x594C9, 0x594E5, 0x59509, 0x59525,
    0x59549, 0x59565, 0x59589, 0x595A5, 0x595C9, 0x595E5, 0x59609, 0x59625, 0x59649, 0x59665, 0x59689, 0x596A5,
    0x596C9, 0x596E5, 0x59709, 0x59725, 0x59749, 0x59765, 0x59789, 0x597A5, 0x597C9, 0x597E5, 0x59809, 0x59825,
    0x59849, 0x59865, 0x59889, 0x598A5, 0x598C9, 0x598E5, 0x59909, 0x59925, 0x59949, 0x59965, 0x59989, 0x599A5,
    0x599C9, 0x599E5, 0x59A09, 0x59A25, 0x59A49, 0x59A65, 0x59A89, 0x59AA5, 0x59AC9, 0x59AE5, 0x59B09, 0x59B25,
    0x59B49, 0x59B65, 0x59B89, 0x59BA5, 0x59BC9, 0x59BE5, 0x59C09, 0x59C25, 0x59C49, 0x59C65, 0x59CBA, 0x59D69,
    0x59D85, 0x59DA9, 0x59DC5, 0x59DEC, 0x59E49, 0x59E65, 0x59E80, 0x59F35, 0x59FAF, 0x59FD5, 0x5A005, 0x5A4C0,
    0x5A4E5, 0x5A500, 0x5A5A5, 0x5A5C0, 0x5A607, 0x5AD00, 0x5ADE6, 0x5AE15, 0x5AE20, 0x5AFEC, 0x5B007, 0x5B2E0,
    0x5B407, 0x5B4E0, 0x5B507, 0x5B5E0, 0x5B607, 0x5B6E0, 0x5B707, 0x5B7E0, 0x5B807, 0x5B8E0, 0x5B907, 0x5B9E0,
    0x5BA07, 0x5BAE0, 0x5BB07, 0x5BBE0, 0x5BC0C, 0x5C015, 0x5C054, 0x5C073, 0x5C094, 0x5C0B3, 0x5C0D5, 0x5C134,
    0x5C153, 0x5C175, 0x5C194, 0x5C1B3, 0x5C1D5, 0x5C2F1, 0x5C315, 0x5C351, 0x5C375, 0x5C394, 0x5C3B3, 0x5C3D5,
    0x5C414, 0x5C433, 0x5C456, 0x5C472, 0x5C496, 0x5C4B2, 0x5C4D6, 0x5C4F2, 0x5C516, 0x5C532, 0x5C555, 0x5C5E6,
    0x5C615, 0x5C751, 0x5C795, 0x5C811, 0x5C835, 0x5C856, 0x5C875, 0x5CA1A, 0x5CA55, 0x5CAB6, 0x5CAD2, 0x5CAF6,
    0x5CB12, 0x5CB36, 0x5CB52, 0x5CB76, 0x5CB92, 0x5CBB1, 0x5CBC0, 0x5D01A, 0x5D340, 0x5D37A, 0x5DE80, 0x5E01A,
    0x5FAC0, 0x5FE1A, 0x6001D, 0x60035, 0x6009A, 0x600A6, 0x600C7, 0x600EE, 0x60116, 0x60132, 0x60156, 0x60172,
    0x60196, 0x601B2, 0x601D6, 0x601F2, 0x60216, 0x60232, 0x6025A, 0x60296, 0x602B2, 0x602D6, 0x602F2, 0x60316,
    0x60332, 0x60356, 0x60372, 0x60391, 0x603B6, 0x603D2, 0x6041A, 0x6042E, 0x6054C, 0x605CA, 0x60611, 0x60626,
    0x606DA, 0x6070E, 0x60766, 0x60787, 0x607B5, 0x607DA, 0x60800, 0x60827, 0x612E0, 0x6132C, 0x61378, 0x613A6,
    0x613E7, 0x61411, 0x61427, 0x61F75, 0x61F86, 0x61FE7, 0x62000, 0x620A7, 0x62600, 0x62627, 0x631E0, 0x6321A,
    0x6324F, 0x632DA, 0x63407, 0x6381A, 0x63C80, 0x63DFA, 0x63E07, 0x6401A, 0x643E0, 0x6440F, 0x6455A, 0x6490F,
    0x64A1A, 0x64A2F, 0x64C1A, 0x6500F, 0x6515A, 0x6562F, 0x6581A, 0x68007, 0x9B81A, 0x9C007, 0x1402A6, 0x1402C7,
    0x1491A0, 0x14921A, 0x1498E0, 0x149A07, 0x149F06, 0x149FD5, 0x14A007, 0x14C186, 0x14C1B5, 0x14C207, 0x14C40D, 0x14C547,
    0x14C580, 0x14C809, 0x14C825, 0x14C849, 0x14C865, 0x14C889, 0x14C8A5, 0x14C8C9, 0x14C8E5, 0x14C909, 0x14C925, 0x14C949,
    0x14C965, 0x14C989, 0x14C9A5, 0x14C9C9, 0x14C9E5, 0x14CA09, 0x14CA25, 0x14CA49, 0x14CA65, 0x14CA89, 0x14CAA5, 0x14CAC9,
    0x14CAE5, 0x14CB09, 0x14CB25, 0x14CB49, 0x14CB65, 0x14CB89, 0x14CBA5, 0x14CBC9, 0x14CBE5, 0x14CC09, 0x14CC25, 0x14CC49,
    0x14CC65, 0x14CC89, 0x14CCA5, 0x14CCC9, 0x14CCE5, 0x14CD09, 0x14CD25, 0x14CD49, 0x14CD65, 0x14CD89, 0x14CDA5, 0x14CDC7,
    0x14CDEC, 0x14CE0B, 0x14CE75, 0x14CE8C, 0x14CFD5, 0x14CFE6, 0x14D009, 0x14D025, 0x14D049, 0x14D065, 0x14D089, 0x14D0A5,
    0x14D0C9, 0x14D0E5, 0x14D109, 0x14D125, 0x14D149, 0x14D165, 0x14D189, 0x14D1A5, 0x14D1C9, 0x14D1E5, 0x14D209, 0x14D225,
    0x14D249, 0x14D265, 0x14D289, 0x14D2A5, 0x14D2C9, 0x14D2E5, 0x14D309, 0x14D325, 0x14D349, 0x14D365, 0x14D386, 0x14D3CC,
    0x14D407, 0x14DCCE, 0x14DE0C, 0x14DE55, 0x14DF00, 0x14E018, 0x14E2E6, 0x14E418, 0x14E449, 0x14E465, 0x14E489, 0x14E4A5,
    0x14E4C9, 0x14E4E5, 0x14E509, 0x14E525, 0x14E549, 0x14E565, 0x14E589, 0x14E5A5, 0x14E5C9, 0x14E5E5, 0x14E649, 0x14E665,
    0x14E689, 0x14E6A5, 0x14E6C9, 0x14E6E5, 0x14E709, 0x14E725, 0x14E749, 0x14E765, 0x14E789, 0x14E7A5, 0x14E7C9, 0x14E7E5,
    0x14E809, 0x14E825, 0x14E849, 0x14E865, 0x14E889, 0x14E8A5, 0x14E8C9, 0x14E8E5, 0x14E909, 0x14E925, 0x14E949, 0x14E965,
    0x14E989, 0x14E9A5, 0x14E9C9, 0x14E9E5, 0x14EA09, 0x14EA25, 0x14EA49, 0x14EA65, 0x14EA89, 0x14EAA5, 0x14EAC9, 0x14EAE5,
    0x14EB09, 0x14EB25, 0x14EB49, 0x14EB65, 0x14EB89, 0x14EBA5, 0x14EBC9, 0x14EBE5, 0x14EC09, 0x14EC25, 0x14EC49, 0x14EC65,
    0x14EC89, 0x14ECA5, 0x14ECC9, 0x14ECE5, 0x14ED09, 0x14ED25, 0x14ED49, 0x14ED65, 0x14ED89, 0x14EDA5, 0x14EDC9, 0x14EDE5,
    0x14EE06, 0x14EE25, 0x14EF29, 0x14EF45, 0x14EF69, 0x14EF85, 0x14EFA9, 0x14EFE5, 0x14F009, 0x14F025, 0x14F049, 0x14F065,
    0x14F089, 0x14F0A5, 0x14F0C9, 0x14F0E5, 0x14F106, 0x14F138, 0x14F169, 0x14F185, 0x14F1A9, 0x14F1C5, 0x14F1E7, 0x14F209,
    0x14F225, 0x14F249, 0x14F265, 0x14F2C9, 0x14F2E5, 0x14F309, 0x14F325, 0x14F349, 0x14F365, 0x14F389, 0x14F3A5, 0x14F3C9,
    0x14F3E5, 0x14F409, 0x14F425, 0x14F449, 0x14F465, 0x14F489, 0x14F4A5, 0x14F4C9, 0x14F4E5, 0x14F509, 0x14F525, 0x14F549,
    0x14F5E5, 0x14F609, 0x14F6A5, 0x14F6C9, 0x14F6E5, 0x14F709, 0x14F725, 0x14F749, 0x14F765, 0x14F789, 0x14F7A5, 0x14F7C9,
    0x14F7E5, 0x14F809, 0x14F825, 0x14F849, 0x14F865, 0x14F889, 0x14F905, 0x14F929, 0x14F945, 0x14F960, 0x14FA09, 0x14FA25,
    0x14FA40, 0x14FA65, 0x14FA80, 0x14FAA5, 0x14FAC9, 0x14FAE5, 0x14FB09, 0x14FB25, 0x14FB40, 0x14FE46, 0x14FEA9, 0x14FEC5,
    0x14FEE7, 0x14FF06, 0x14FF45, 0x14FF67, 0x15004C, 0x150067, 0x1500CC, 0x1500E7, 0x15016C, 0x150187, 0x15046A, 0x1504AC,
    0x1504EA, 0x15051A, 0x15058C, 0x1505A0, 0x15060F, 0x1506DA, 0x150717, 0x15073A, 0x150740, 0x150807, 0x150E95, 0x150F00,
    0x15100A, 0x151047, 0x15168A, 0x15188C, 0x1518C0, 0x1519D5, 0x151A0D, 0x151B40, 0x151C0C, 0x151E47, 0x151F15, 0x151F67,
    0x151F95, 0x151FA7, 0x151FEC, 0x15200D, 0x152147, 0x1524CC, 0x1525D5, 0x152607, 0x1528EC, 0x152A4A, 0x152A80, 0x152BF5,
    0x152C07, 0x152FA0, 0x15300C, 0x15306A, 0x153087, 0x15366C, 0x15368A, 0x1536CC, 0x15374A, 0x15378C, 0x1537CA, 0x153835,
    0x1539C0, 0x1539E6, 0x153A0D, 0x153B40, 0x153BD5, 0x153C07, 0x153CAC, 0x153CC6, 0x153CE7, 0x153E0D, 0x153F47, 0x153FE0,
    0x154007, 0x15452C, 0x1545EA, 0x15462C, 0x15466A, 0x1546AC, 0x1546E0, 0x154807, 0x15486C, 0x154887, 0x15498C, 0x1549AA,
    0x1549C0, 0x154A0D, 0x154B40, 0x154B95, 0x154C07, 0x154E06, 0x154E27, 0x154EFA, 0x154F47, 0x154F6A, 0x154F8C, 0x154FAA,
    0x154FC7, 0x15560C, 0x155627, 0x15564C, 0x1556A7, 0x1556EC, 0x155727, 0x1557CC, 0x155807, 0x15582C, 0x155847, 0x155860,
    0x155B67, 0x155BA6, 0x155BD5, 0x155C07, 0x155D6A, 0x155D8C, 0x155DCA, 0x155E15, 0x155E47, 0x155E66, 0x155EAA, 0x155ECC,
    0x155EE0, 0x156027, 0x1560E0, 0x156127, 0x1561E0, 0x156227, 0x1562E0, 0x156407, 0x1564E0, 0x156507, 0x1565E0, 0x156605,
    0x156B78, 0x156B86, 0x156C05, 0x156D26, 0x156D58, 0x156D80, 0x156E05, 0x157807, 0x157C6A, 0x157CAC, 0x157CCA, 0x157D0C,
    0x157D2A, 0x157D75, 0x157D8A, 0x157DAC, 0x157DC0, 0x157E0D, 0x157F40, 0x158007, 0x1AF480, 0x1AF607, 0x1AF8E0, 0x1AF967,
    0x1AFF80, 0x1B0004, 0x1C0003, 0x1F2007, 0x1F4DC0, 0x1F4E07, 0x1F5B40, 0x1F6005, 0x1F60E0, 0x1F6265, 0x1F6300, 0x1F63A7,
    0x1F63CC, 0x1F63E7, 0x1F6539, 0x1F6547, 0x1F66E0, 0x1F6707, 0x1F67A0, 0x1F67C7, 0x1F67E0, 0x1F6807, 0x1F6840, 0x1F6867,
    0x1F68A0, 0x1F68C7, 0x1F7658, 0x1F7860, 0x1F7A67, 0x1FA7D2, 0x1FA7F6, 0x1FA81A, 0x1FAA07, 0x1FB200, 0x1FB247, 0x1FB900,
    0x1FB9FA, 0x1FBA00, 0x1FBE07, 0x1FBF97, 0x1FBFBA, 0x1FC00C, 0x1FC215, 0x1FC2F6, 0x1FC312, 0x1FC335, 0x1FC340, 0x1FC40C,
    0x1FC615, 0x1FC631, 0x1FC670, 0x1FC6B6, 0x1FC6D2, 0x1FC6F6, 0x1FC712, 0x1FC736, 0x1FC752, 0x1FC776, 0x1FC792, 0x1FC7B6,
    0x1FC7D2, 0x1FC7F6, 0x1FC812, 0x1FC836, 0x1FC852, 0x1FC876, 0x1FC892, 0x1FC8B5, 0x1FC8F6, 0x1FC912, 0x1FC935, 0x1FC9B0,
    0x1FCA15, 0x1FCA60, 0x1FCA95, 0x1FCB11, 0x1FCB36, 0x1FCB52, 0x1FCB76, 0x1FCB92, 0x1FCBB6, 0x1FCBD2, 0x1FCBF5, 0x1FCC59,
    0x1FCC71, 0x1FCC99, 0x1FCCE0, 0x1FCD15, 0x1FCD37, 0x1FCD55, 0x1FCD80, 0x1FCE07, 0x1FCEA0, 0x1FCEC7, 0x1FDFA0, 0x1FDFE2,
    0x1FE000, 0x1FE035, 0x1FE097, 0x1FE0B5, 0x1FE116, 0x1FE132, 0x1FE155, 0x1FE179, 0x1FE195, 0x1FE1B1, 0x1FE1D5, 0x1FE20D,
    0x1FE355, 0x1FE399, 0x1FE3F5, 0x1FE429, 0x1FE776, 0x1FE795, 0x1FE7B2, 0x1FE7D8, 0x1FE7F0, 0x1FE818, 0x1FE825, 0x1FEB76,
    0x1FEB99, 0x1FEBB2, 0x1FEBD9, 0x1FEBF6, 0x1FEC12, 0x1FEC35, 0x1FEC56, 0x1FEC72, 0x1FEC95, 0x1FECC7, 0x1FEE06, 0x1FEE27,
    0x1FF3C6, 0x1FF407, 0x1FF7E0, 0x1FF847, 0x1FF900, 0x1FF947, 0x1FFA00, 0x1FFA47, 0x1FFB00, 0x1FFB47, 0x1FFBA0, 0x1FFC17,
    0x1FFC59, 0x1FFC78, 0x1FFC9A, 0x1FFCB7, 0x1FFCE0, 0x1FFD1A, 0x1FFD39, 0x1FFDBA, 0x1FFDE0, 0x1FFF22, 0x1FFF9A, 0x1FFFC0,
    0x200007, 0x200180, 0x2001A7, 0x2004E0, 0x200507, 0x200760, 0x200787, 0x2007C0, 0x2007E7, 0x2009C0, 0x200A07, 0x200BC0,
    0x201007, 0x201F60, 0x202015, 0x202060, 0x2020EF, 0x202680, 0x2026FA, 0x20280E, 0x202EAF, 0x202F3A, 0x20314F, 0x20319A,
    0x2031E0, 0x20321A, 0x2033A0, 0x20341A, 0x203420, 0x203A1A, 0x203FAC, 0x203FC0, 0x205007, 0x2053A0, 0x205407, 0x205A20,
    0x205C0C, 0x205C2F, 0x205F80, 0x206007, 0x20640F, 0x206480, 0x2065A7, 0x20682E, 0x206847, 0x20694E, 0x206960, 0x206A07,
    0x206ECC, 0x206F60, 0x207007, 0x2073C0, 0x2073F5, 0x207407, 0x207880, 0x207907, 0x207A15, 0x207A2E, 0x207AC0, 0x208009,
    0x208505, 0x208A07, 0x2093C0, 0x20940D, 0x209540, 0x209609, 0x209A80, 0x209B05, 0x209F80, 0x20A007, 0x20A500, 0x20A607,
    0x20AC80, 0x20ADF5, 0x20AE09, 0x20AF60, 0x20AF89, 0x20B160, 0x20B189, 0x20B260, 0x20B289, 0x20B2C0, 0x20B2E5, 0x20B440,
    0x20B465, 0x20B640, 0x20B665, 0x20B740, 0x20B765, 0x20B7A0, 0x20C007, 0x20E6E0, 0x20E807, 0x20EAC0, 0x20EC07, 0x20ED00,
    0x20F006, 0x20F0C0, 0x20F0E6, 0x20F620, 0x20F646, 0x20F760, 0x210007, 0x2100C0, 0x210107, 0x210120, 0x210147, 0x2106C0,
    0x2106E7, 0x210720, 0x210787, 0x2107A0, 0x2107E7, 0x210AC0, 0x210AF5, 0x210B0F, 0x210C07, 0x210EFA, 0x210F2F, 0x211007,
    0x2113E0, 0x2114EF, 0x211600, 0x211C07, 0x211E60, 0x211E87, 0x211EC0, 0x211F6F, 0x212007, 0x2122CF, 0x212380, 0x2123F5,
    0x212407, 0x212740, 0x2127F5, 0x212800, 0x213007, 0x213700, 0x21378F, 0x2137C7, 0x21380F, 0x213A00, 0x213A4F, 0x214007,
    0x21402C, 0x214080, 0x2140AC, 0x2140E0, 0x21418C, 0x214207, 0x214280, 0x2142A7, 0x214300, 0x214327, 0x2146C0, 0x21470C,
    0x214760, 0x2147EC, 0x21480F, 0x214920, 0x214A15, 0x214B20, 0x214C07, 0x214FAF, 0x214FF5, 0x215007, 0x2153AF, 0x215400,
    0x215807, 0x21591A, 0x215927, 0x215CAC, 0x215CE0, 0x215D6F, 0x215E15, 0x215EE0, 0x216007, 0x2166C0, 0x216735, 0x216807,
    0x216AC0, 0x216B0F, 0x216C07, 0x216E60, 0x216F0F, 0x217007, 0x217240, 0x217335, 0x2173A0, 0x21752F, 0x217600, 0x218007,
    0x218920, 0x219009, 0x219660, 0x219805, 0x219E60, 0x219F4F, 0x21A007, 0x21A48C, 0x21A500, 0x21A60D, 0x21A740, 0x21CC0F,
    0x21CFE0, 0x21D007, 0x21D540, 0x21D56C, 0x21D5B1, 0x21D5C0, 0x21D607, 0x21D640, 0x21DFAC, 0x21E007, 0x21E3AF, 0x21E4E7,
    0x21E500, 0x21E607, 0x21E8CC, 0x21EA2F, 0x21EAB5, 0x21EB40, 0x21EE07, 0x21F04C, 0x21F0D5, 0x21F140, 0x21F607, 0x21F8AF,
    0x21F980, 0x21FC07, 0x21FEE0, 0x22000A, 0x22002C, 0x22004A, 0x220067, 0x22070C, 0x2208F5, 0x2209C0, 0x220A4F, 0x220CCD,
    0x220E0C, 0x220E27, 0x220E6C, 0x220EA7, 0x220EC0, 0x220FEC, 0x22104A, 0x221067, 0x22160A, 0x22166C, 0x2216EA, 0x22172C,
    0x221775, 0x2217A2, 0x2217D5, 0x22184C, 0x221860, 0x2219A2, 0x2219C0, 0x221A07, 0x221D20, 0x221E0D, 0x221F40, 0x22200C,
    0x222067, 0x2224EC, 0x22258A, 0x2225AC, 0x2226A0, 0x2226CD, 0x222815, 0x222887, 0x2228AA, 0x2228E7, 0x222900, 0x222A07,
    0x222E6C, 0x222E95, 0x222EC7, 0x222EE0, 0x22300C, 0x22304A, 0x223067, 0x22366A, 0x2236CC, 0x2237EA, 0x223827, 0x2238B5,
    0x22392C, 0x2239B5, 0x2239CA, 0x2239EC, 0x223A0D, 0x223B47, 0x223B75, 0x223B87, 0x223BB5, 0x223C00, 0x223C2F, 0x223EA0,
    0x224007, 0x224240, 0x224267, 0x22458A, 0x2245EC, 0x22464A, 0x22468C, 0x2246AA, 0x2246CC, 0x224715, 0x2247CC, 0x2247E7,
    0x22482C, 0x224840, 0x225007, 0x2250E0, 0x225107, 0x225120, 0x225147, 0x2251C0, 0x2251E7, 0x2253C0, 0x2253E7, 0x225535,
    0x225540, 0x225607, 0x225BEC, 0x225C0A, 0x225C6C, 0x225D60, 0x225E0D, 0x225F40, 0x22600C, 0x22604A, 0x226080, 0x2260A7,
    0x2261A0, 0x2261E7, 0x226220, 0x226267, 0x226520, 0x226547, 0x226620, 0x226647, 0x226680, 0x2266A7, 0x226740, 0x22676C,
    0x2267A7, 0x2267CA, 0x22680C, 0x22682A, 0x2268A0, 0x2268EA, 0x226920, 0x22696A, 0x2269C0, 0x226A07, 0x226A20, 0x226AEA,
    0x226B00, 0x226BA7, 0x226C4A, 0x226C80, 0x226CCC, 0x226DA0, 0x226E0C, 0x226EA0, 0x228007, 0x2286AA, 0x22870C, 0x22880A,
    0x22884C, 0x2288AA, 0x2288CC, 0x2288E7, 0x228975, 0x228A0D, 0x228B55, 0x228B80, 0x228BB5, 0x228BCC, 0x228BE7, 0x228C40,
    0x229007, 0x22960A, 0x22966C, 0x22972A, 0x22974C, 0x22976A, 0x2297EC, 0x22982A, 0x22984C, 0x229887, 0x2298D5, 0x2298E7,
    0x229900, 0x229A0D, 0x229B40, 0x22B007, 0x22B5EA, 0x22B64C, 0x22B6C0, 0x22B70A, 0x22B78C, 0x22B7CA, 0x22B7EC, 0x22B835,
    0x22BB07, 0x22BB8C, 0x22BBC0, 0x22C007, 0x22C60A, 0x22C66C, 0x22C76A, 0x22C7AC, 0x22C7CA, 0x22C7EC, 0x22C835, 0x22C887,
    0x22C8A0, 0x22CA0D, 0x22CB40, 0x22CC15, 0x22CDA0, 0x22D007, 0x22D56C, 0x22D58A, 0x22D5AC, 0x22D5CA, 0x22D60C, 0x22D6CA,
    0x22D6EC, 0x22D707, 0x22D735, 0x22D740, 0x22D80D, 0x22D940, 0x22E007, 0x22E360, 0x22E3AC, 0x22E40A, 0x22E44C, 0x22E4CA,
    0x22E4EC, 0x22E580, 0x22E60D, 0x22E74F, 0x22E795, 0x22E7FA, 0x22E807, 0x22E8E0, 0x230007, 0x23058A, 0x2305EC, 0x23070A,
    0x23072C, 0x230775, 0x230780, 0x231409, 0x231805, 0x231C0D, 0x231D4F, 0x231E60, 0x231FE7, 0x2320E0, 0x232127, 0x232140,
    0x232187, 0x232280, 0x2322A7, 0x2322E0, 0x232307, 0x23260A, 0x2326C0, 0x2326EA, 0x232720, 0x23276C, 0x2327AA, 0x2327CC,
    0x2327E7, 0x23280A, 0x232827, 0x23284A, 0x23286C, 0x232895, 0x2328E0, 0x232A0D, 0x232B40, 0x233407, 0x233500, 0x233547,
    0x233A2A, 0x233A8C, 0x233B00, 0x233B4C, 0x233B8A, 0x233C0C, 0x233C27, 0x233C55, 0x233C67, 0x233C8A, 0x233CA0, 0x234007,
    0x23402C, 0x234167, 0x23466C, 0x23472A, 0x234747, 0x23476C, 0x2347F5, 0x2348EC, 0x234900, 0x234A07, 0x234A2C, 0x234AEA,
    0x234B2C, 0x234B87, 0x23514C, 0x2352EA, 0x23530C, 0x235355, 0x2353A7, 0x2353D5, 0x235460, 0x235607, 0x235F20, 0x236015,
    0x236140, 0x238007, 0x238120, 0x238147, 0x2385EA, 0x23860C, 0x2386E0, 0x23870C, 0x2387CA, 0x2387EC, 0x238807, 0x238835,
    0x2388C0, 0x238A0D, 0x238B4F, 0x238DA0, 0x238E15, 0x238E47, 0x239200, 0x23924C, 0x239500, 0x23952A, 0x23954C, 0x23962A,
    0x23964C, 0x23968A, 0x2396AC, 0x2396E0, 0x23A007, 0x23A0E0, 0x23A107, 0x23A140, 0x23A167, 0x23A62C, 0x23A6E0, 0x23A74C,
    0x23A760, 0x23A78C, 0x23A7C0, 0x23A7EC, 0x23A8C7, 0x23A8EC, 0x23A900, 0x23AA0D, 0x23AB40, 0x23AC07, 0x23ACC0, 0x23ACE7,
    0x23AD20, 0x23AD47, 0x23B14A, 0x23B1E0, 0x23B20C, 0x23B240, 0x23B26A, 0x23B2AC, 0x23B2CA, 0x23B2EC, 0x23B307, 0x23B320,
    0x23B40D, 0x23B540, 0x23DC07, 0x23DE6C, 0x23DEAA, 0x23DEF5, 0x23DF20, 0x23E00C, 0x23E047, 0x23E06A, 0x23E087, 0x23E220,
    0x23E247, 0x23E68A, 0x23E6CC, 0x23E760, 0x23E7CA, 0x23E80C, 0x23E82A, 0x23E84C, 0x23E875, 0x23EA0D, 0x23EB40, 0x23F607,
    0x23F620, 0x23F80F, 0x23FABA, 0x23FBB7, 0x23FC3A, 0x23FE40, 0x23FFF5, 0x240007, 0x247340, 0x24800E, 0x248DE0, 0x248E15,
    0x248EA0, 0x249007, 0x24A880, 0x25F207, 0x25FE35, 0x25FE60, 0x260007, 0x268602, 0x26880C, 0x268827, 0x2688EC, 0x268AC0,
    0x288007, 0x28C8E0, 0x2D0007, 0x2D4720, 0x2D4807, 0x2D4BE0, 0x2D4C0D, 0x2D4D40, 0x2D4DD5, 0x2D4E07, 0x2D57E0, 0x2D580D,
    0x2D5940, 0x2D5A07, 0x2D5DC0, 0x2D5E0C, 0x2D5EB5, 0x2D5EC0, 0x2D6007, 0x2D660C, 0x2D66F5, 0x2D679A, 0x2D6806, 0x2D6895,
    0x2D68BA, 0x2D68C0, 0x2D6A0D, 0x2D6B40, 0x2D6B6F, 0x2D6C40, 0x2D6C67, 0x2D6F00, 0x2D6FA7, 0x2D7200, 0x2DC809, 0x2DCC05,
    0x2DD00F, 0x2DD2F5, 0x2DD360, 0x2DE007, 0x2DE960, 0x2DE9EC, 0x2DEA07, 0x2DEA2A, 0x2DF100, 0x2DF1EC, 0x2DF266, 0x2DF400,
    0x2DFC06, 0x2DFC55, 0x2DFC66, 0x2DFC8C, 0x2DFCA0, 0x2DFE0A, 0x2DFE40, 0x2E0007, 0x30FF00, 0x310007, 0x319AC0, 0x31A007,
    0x31A120, 0x35FE06, 0x35FE80, 0x35FEA6, 0x35FF80, 0x35FFA6, 0x35FFE0, 0x360007, 0x362460, 0x362647, 0x362660, 0x362A07,
    0x362A60, 0x362AA7, 0x362AC0, 0x362C87, 0x362D00, 0x362E07, 0x365F80, 0x378007, 0x378D60, 0x378E07, 0x378FA0, 0x379007,
    0x379120, 0x379207, 0x379340, 0x37939A, 0x3793AC, 0x3793F5, 0x379402, 0x379480, 0x39E00C, 0x39E5C0, 0x39E60C, 0x39E8E0,
    0x39EA1A, 0x39F880, 0x3A001A, 0x3A1EC0, 0x3A201A, 0x3A24E0, 0x3A253A, 0x3A2CAA, 0x3A2CEC, 0x3A2D5A, 0x3A2DAA, 0x3A2E62,
    0x3A2F6C, 0x3A307A, 0x3A30AC, 0x3A319A, 0x3A354C, 0x3A35DA, 0x3A3D60, 0x3A401A, 0x3A484C, 0x3A48BA, 0x3A48C0, 0x3A580F,
    0x3A5A80, 0x3A5C0F, 0x3A5E80, 0x3A601A, 0x3A6AE0, 0x3A6C0F, 0x3A6F20, 0x3A8009, 0x3A8345, 0x3A8689, 0x3A89C5, 0x3A8AA0,
    0x3A8AC5, 0x3A8D09, 0x3A9045, 0x3A9389, 0x3A93A0, 0x3A93C9, 0x3A9400, 0x3A9449, 0x3A9460, 0x3A94A9, 0x3A94E0, 0x3A9529,
    0x3A95A0, 0x3A95C9, 0x3A96C5, 0x3A9740, 0x3A9765, 0x3A9780, 0x3A97A5, 0x3A9880, 0x3A98A5, 0x3A9A09, 0x3A9D45, 0x3AA089,
    0x3AA0C0, 0x3AA0E9, 0x3AA160, 0x3AA1A9, 0x3AA2A0, 0x3AA2C9, 0x3AA3A0, 0x3AA3C5, 0x3AA709, 0x3AA740, 0x3AA769, 0x3AA7E0,
    0x3AA809, 0x3AA8A0, 0x3AA8C9, 0x3AA8E0, 0x3AA949, 0x3AAA20, 0x3AAA45, 0x3AAD89, 0x3AB0C5, 0x3AB409, 0x3AB745, 0x3ABA89,
    0x3ABDC5, 0x3AC109, 0x3AC445, 0x3AC789, 0x3ACAC5, 0x3ACE09, 0x3AD145, 0x3AD4C0, 0x3AD509, 0x3AD839, 0x3AD845, 0x3ADB79,
    0x3ADB85, 0x3ADC49, 0x3ADF79, 0x3ADF85, 0x3AE2B9, 0x3AE2C5, 0x3AE389, 0x3AE6B9, 0x3AE6C5, 0x3AE9F9, 0x3AEA05, 0x3AEAC9,
    0x3AEDF9, 0x3AEE05, 0x3AF139, 0x3AF145, 0x3AF209, 0x3AF539, 0x3AF545, 0x3AF879, 0x3AF885, 0x3AF949, 0x3AF965, 0x3AF980,
    0x3AF9CD, 0x3B001A, 0x3B400C, 0x3B46FA, 0x3B476C, 0x3B4DBA, 0x3B4EAC, 0x3B4EDA, 0x3B508C, 0x3B50BA, 0x3B50F5, 0x3B5180,
    0x3B536C, 0x3B5400, 0x3B542C, 0x3B5600, 0x3BE005, 0x3BE147, 0x3BE165, 0x3BE3E0, 0x3BE4A5, 0x3BE560, 0x3C000C, 0x3C00E0,
    0x3C010C, 0x3C0320, 0x3C036C, 0x3C0440, 0x3C046C, 0x3C04A0, 0x3C04CC, 0x3C0560, 0x3C0606, 0x3C0DC0, 0x3C11EC, 0x3C1200,
    0x3C2007, 0x3C25A0, 0x3C260C, 0x3C26E6, 0x3C27C0, 0x3C280D, 0x3C2940, 0x3C29C7, 0x3C29FA, 0x3C2A00, 0x3C5207, 0x3C55CC,
    0x3C55E0, 0x3C5807, 0x3C5D8C, 0x3C5E0D, 0x3C5F40, 0x3C5FF7, 0x3C6000, 0x3C9A07, 0x3C9D66, 0x3C9D8C, 0x3C9E0D, 0x3C9F40,
    0x3CFC07, 0x3CFCE0, 0x3CFD07, 0x3CFD80, 0x3CFDA7, 0x3CFDE0, 0x3CFE07, 0x3CFFE0, 0x3D0007, 0x3D18A0, 0x3D18EF, 0x3D1A0C,
    0x3D1AE0, 0x3D2009, 0x3D2445, 0x3D288C, 0x3D2966, 0x3D2980, 0x3D2A0D, 0x3D2B40, 0x3D2BD5, 0x3D2C00, 0x3D8E2F, 0x3D959A,
    0x3D95AF, 0x3D9617, 0x3D962F, 0x3D96A0, 0x3DA02F, 0x3DA5DA, 0x3DA5EF, 0x3DA7C0, 0x3DC007, 0x3DC080, 0x3DC0A7, 0x3DC400,
    0x3DC427, 0x3DC460, 0x3DC487, 0x3DC4A0, 0x3DC4E7, 0x3DC500, 0x3DC527, 0x3DC660, 0x3DC687, 0x3DC700, 0x3DC727, 0x3DC740,
    0x3DC767, 0x3DC780, 0x3DC847, 0x3DC860, 0x3DC8E7, 0x3DC900, 0x3DC927, 0x3DC940, 0x3DC967, 0x3DC980, 0x3DC9A7, 0x3DCA00,
    0x3DCA27, 0x3DCA60, 0x3DCA87, 0x3DCAA0, 0x3DCAE7, 0x3DCB00, 0x3DCB27, 0x3DCB40, 0x3DCB67, 0x3DCB80, 0x3DCBA7, 0x3DCBC0,
    0x3DCBE7, 0x3DCC00, 0x3DCC27, 0x3DCC60, 0x3DCC87, 0x3DCCA0, 0x3DCCE7, 0x3DCD60, 0x3DCD87, 0x3DCE60, 0x3DCE87, 0x3DCF00,
    0x3DCF27, 0x3DCFA0, 0x3DCFC7, 0x3DCFE0, 0x3DD007, 0x3DD140, 0x3DD167, 0x3DD380, 0x3DD427, 0x3DD480, 0x3DD4A7, 0x3DD540,
    0x3DD567, 0x3DD780, 0x3DDE19, 0x3DDE40, 0x3E001A, 0x3E0580, 0x3E061A, 0x3E1280, 0x3E141A, 0x3E15E0, 0x3E163A, 0x3E1800,
    0x3E183A, 0x3E1A00, 0x3E1A3A, 0x3E1EC0, 0x3E200F, 0x3E21BA, 0x3E35C0, 0x3E3CDA, 0x3E4060, 0x3E421A, 0x3E4780, 0x3E481A,
    0x3E4920, 0x3E4A1A, 0x3E4A40, 0x3E4C1A, 0x3E4CC0, 0x3E601A, 0x3E7F78, 0x3E801A, 0x3EDB00, 0x3EDB9A, 0x3EDDA0, 0x3EDE1A,
    0x3EDFA0, 0x3EE01A, 0x3EEEE0, 0x3EEF7A, 0x3EFB40, 0x3EFC1A, 0x3EFD80, 0x3EFE1A, 0x3EFE20, 0x3F001A, 0x3F0180, 0x3F021A,
    0x3F0900, 0x3F0A1A, 0x3F0B40, 0x3F0C1A, 0x3F1100, 0x3F121A, 0x3F15C0, 0x3F161A, 0x3F1640, 0x3F201A, 0x3F4A80, 0x3F4C1A,
    0x3F4DC0, 0x3F4E1A, 0x3F4FA0, 0x3F501A, 0x3F5120, 0x3F521A, 0x3F57C0, 0x3F57FA, 0x3F58C0, 0x3F59DA, 0x3F5B80, 0x3F5C1A,
    0x3F5D20, 0x3F5E1A, 0x3F5F20, 0x3F601A, 0x3F7260, 0x3F729A, 0x3F7960, 0x3F7E0D, 0x3F7F40, 0x400007, 0x54DC00, 0x54E007,
    0x56E740, 0x56E807, 0x5703C0, 0x570407, 0x59D440, 0x59D607, 0x5D7C20, 0x5D7E07, 0x5DCBC0, 0x5F0007, 0x5F43C0, 0x600007,
    0x626960, 0x626A07, 0x647600, 0x1C00022, 0x1C00040, 0x1C00402, 0x1C01000, 0x1C0200C, 0x1C03E00, 0x1E00003, 0x1FFFFC0, 0x2000003,
    0x21FFFC0,
];
const SCRIPT_NAMES: &[&str] = &[
    "Unknown", "Adlam", "Ahom", "Anatolian_Hieroglyphs", "Arabic", "Armenian", "Avestan", "Balinese",
    "Bamum", "Bassa_Vah", "Batak", "Bengali", "Bhaiksuki", "Bopomofo", "Brahmi", "Braille",
    "Buginese", "Buhid", "Canadian_Aboriginal", "Carian", "Caucasian_Albanian", "Chakma", "Cham", "Cherokee",
    "Chorasmian", "Common", "Coptic", "Cuneiform", "Cypriot", "Cypro_Minoan", "Cyrillic", "Deseret",
    "Devanagari", "Dives_Akuru", "Dogra", "Duployan", "Egyptian_Hieroglyphs", "Elbasan", "Elymaic", "Ethiopic",
    "Georgian", "Glagolitic", "Gothic", "Grantha", "Greek", "Gujarati", "Gunjala_Gondi", "Gurmukhi",
    "Han", "Hangul", "Hanifi_Rohingya", "Hanunoo", "Hatran", "Hebrew", "Hiragana", "Imperial_Aramaic",
    "Inherited", "Inscriptional_Pahlavi", "Inscriptional_Parthian", "Javanese", "Kaithi", "Kannada", "Katakana", "Kawi",
    "Kayah_Li", "Kharoshthi", "Khitan_Small_Script", "Khmer", "Khojki", "Khudawadi", "Lao", "Latin",
    "Lepcha", "Limbu", "Linear_A", "Linear_B", "Lisu", "Lycian", "Lydian", "Mahajani",
    "Makasar", "Malayalam", "Mandaic", "Manichaean", "Marchen", "Masaram_Gondi", "Medefaidrin", "Meetei_Mayek",
    "Mende_Kikakui", "Meroitic_Cursive", "Meroitic_Hieroglyphs", "Miao", "Modi", "Mongolian", "Mro", "Multani",
    "Myanmar", "Nabataean", "Nag_Mundari", "Nandinagari", "New_Tai_Lue", "Newa", "Nko", "Nushu",
    "Nyiakeng_Puachue_Hmong", "Ogham", "Ol_Chiki", "Old_Hungarian", "Old_Italic", "Old_North_Arabian", "Old_Permic", "Old_Persian",
    "Old_Sogdian", "Old_South_Arabian", "Old_Turkic", "Old_Uyghur", "Oriya", "Osage", "Osmanya", "Pahawh_Hmong",
    "Palmyrene", "Pau_Cin_Hau", "Phags_Pa", "Phoenician", "Psalter_Pahlavi", "Rejang", "Runic", "Samaritan",
    "Saurashtra", "Sharada", "Shavian", "Siddham", "SignWriting", "Sinhala", "Sogdian", "Sora_Sompeng",
    "Soyombo", "Sundanese", "Syloti_Nagri", "Syriac", "Tagalog", "Tagbanwa", "Tai_Le", "Tai_Tham",
    "Tai_Viet", "Takri", "Tamil", "Tangsa", "Tangut", "Telugu", "Thaana", "Thai",
    "Tibetan", "Tifinagh", "Tirhuta", "Toto", "Ugaritic", "Vai", "Vithkuqi", "Wancho",
    "Warang_Citi", "Yezidi", "Yi", "Zanabazar_Square",
];
/// `início << 8 | índice em SCRIPT_NAMES` (0 = Unknown); vale até a próxima entrada.
const SCRIPT_BOUNDS: &[u32] = &[
    0x19, 0x4147, 0x5B19, 0x6147, 0x7B19, 0xAA47, 0xAB19, 0xBA47, 0xBB19, 0xC047, 0xD719, 0xD847,
    0xF719, 0xF847, 0x2B919, 0x2E047, 0x2E519, 0x2EA0D, 0x2EC19, 0x30038, 0x3702C, 0x37419, 0x3752C, 0x37800,
    0x37A2C, 0x37E19, 0x37F2C, 0x38000, 0x3842C, 0x38519, 0x3862C, 0x38719, 0x3882C, 0x38B00, 0x38C2C, 0x38D00,
    0x38E2C, 0x3A200, 0x3A32C, 0x3E21A, 0x3F02C, 0x4001E, 0x48538, 0x4871E, 0x53000, 0x53105, 0x55700, 0x55905,
    0x58B00, 0x58D05, 0x59000, 0x59135, 0x5C800, 0x5D035, 0x5EB00, 0x5EF35, 0x5F500, 0x60004, 0x60519, 0x60604,
    0x60C19, 0x60D04, 0x61B19, 0x61C04, 0x61F19, 0x62004, 0x64019, 0x64104, 0x64B38, 0x65604, 0x67038, 0x67104,
    0x6DD19, 0x6DE04, 0x7008B, 0x70E00, 0x70F8B, 0x74B00, 0x74D8B, 0x75004, 0x78096, 0x7B200, 0x7C066, 0x7FB00,
    0x7FD66, 0x8007F, 0x82E00, 0x8307F, 0x83F00, 0x84052, 0x85C00, 0x85E52, 0x85F00, 0x8608B, 0x86B00, 0x87004,
    0x88F00, 0x89004, 0x89200, 0x89804, 0x8E219, 0x8E304, 0x90020, 0x95138, 0x95520, 0x96419, 0x96620, 0x9800B,
    0x98400, 0x9850B, 0x98D00, 0x98F0B, 0x99100, 0x9930B, 0x9A900, 0x9AA0B, 0x9B100, 0x9B20B, 0x9B300, 0x9B60B,
    0x9BA00, 0x9BC0B, 0x9C500, 0x9C70B, 0x9C900, 0x9CB0B, 0x9CF00, 0x9D70B, 0x9D800, 0x9DC0B, 0x9DE00, 0x9DF0B,
    0x9E400, 0x9E60B, 0x9FF00, 0xA012F, 0xA0400, 0xA052F, 0xA0B00, 0xA0F2F, 0xA1100, 0xA132F, 0xA2900, 0xA2A2F,
    0xA3100, 0xA322F, 0xA3400, 0xA352F, 0xA3700, 0xA382F, 0xA3A00, 0xA3C2F, 0xA3D00, 0xA3E2F, 0xA4300, 0xA472F,
    0xA4900, 0xA4B2F, 0xA4E00, 0xA512F, 0xA5200, 0xA592F, 0xA5D00, 0xA5E2F, 0xA5F00, 0xA662F, 0xA7700, 0xA812D,
    0xA8400, 0xA852D, 0xA8E00, 0xA8F2D, 0xA9200, 0xA932D, 0xAA900, 0xAAA2D, 0xAB100, 0xAB22D, 0xAB400, 0xAB52D,
    0xABA00, 0xABC2D, 0xAC600, 0xAC72D, 0xACA00, 0xACB2D, 0xACE00, 0xAD02D, 0xAD100, 0xAE02D, 0xAE400, 0xAE62D,
    0xAF200, 0xAF92D, 0xB0000, 0xB0174, 0xB0400, 0xB0574, 0xB0D00, 0xB0F74, 0xB1100, 0xB1374, 0xB2900, 0xB2A74,
    0xB3100, 0xB3274, 0xB3400, 0xB3574, 0xB3A00, 0xB3C74, 0xB4500, 0xB4774, 0xB4900, 0xB4B74, 0xB4E00, 0xB5574,
    0xB5800, 0xB5C74, 0xB5E00, 0xB5F74, 0xB6400, 0xB6674, 0xB7800, 0xB8292, 0xB8400, 0xB8592, 0xB8B00, 0xB8E92,
    0xB9100, 0xB9292, 0xB9600, 0xB9992, 0xB9B00, 0xB9C92, 0xB9D00, 0xB9E92, 0xBA000, 0xBA392, 0xBA500, 0xBA892,
    0xBAB00, 0xBAE92, 0xBBA00, 0xBBE92, 0xBC300, 0xBC692, 0xBC900, 0xBCA92, 0xBCE00, 0xBD092, 0xBD100, 0xBD792,
    0xBD800, 0xBE692, 0xBFB00, 0xC0095, 0xC0D00, 0xC0E95, 0xC1100, 0xC1295, 0xC2900, 0xC2A95, 0xC3A00, 0xC3C95,
    0xC4500, 0xC4695, 0xC4900, 0xC4A95, 0xC4E00, 0xC5595, 0xC5700, 0xC5895, 0xC5B00, 0xC5D95, 0xC5E00, 0xC6095,
    0xC6400, 0xC6695, 0xC7000, 0xC7795, 0xC803D, 0xC8D00, 0xC8E3D, 0xC9100, 0xC923D, 0xCA900, 0xCAA3D, 0xCB400,
    0xCB53D, 0xCBA00, 0xCBC3D, 0xCC500, 0xCC63D, 0xCC900, 0xCCA3D, 0xCCE00, 0xCD53D, 0xCD700, 0xCDD3D, 0xCDF00,
    0xCE03D, 0xCE400, 0xCE63D, 0xCF000, 0xCF13D, 0xCF400, 0xD0051, 0xD0D00, 0xD0E51, 0xD1100, 0xD1251, 0xD4500,
    0xD4651, 0xD4900, 0xD4A51, 0xD5000, 0xD5451, 0xD6400, 0xD6651, 0xD8000, 0xD8185, 0xD8400, 0xD8585, 0xD9700,
    0xD9A85, 0xDB200, 0xDB385, 0xDBC00, 0xDBD85, 0xDBE00, 0xDC085, 0xDC700, 0xDCA85, 0xDCB00, 0xDCF85, 0xDD500,
    0xDD685, 0xDD700, 0xDD885, 0xDE000, 0xDE685, 0xDF000, 0xDF285, 0xDF500, 0xE0197, 0xE3B00, 0xE3F19, 0xE4097,
    0xE5C00, 0xE8146, 0xE8300, 0xE8446, 0xE8500, 0xE8646, 0xE8B00, 0xE8C46, 0xEA400, 0xEA546, 0xEA600, 0xEA746,
    0xEBE00, 0xEC046, 0xEC500, 0xEC646, 0xEC700, 0xEC846, 0xECF00, 0xED046, 0xEDA00, 0xEDC46, 0xEE000, 0xF0098,
    0xF4800, 0xF4998, 0xF6D00, 0xF7198, 0xF9800, 0xF9998, 0xFBD00, 0xFBE98, 0xFCD00, 0xFCE98, 0xFD519, 0xFD998,
    0xFDB00, 0x100060, 0x10A028, 0x10C600, 0x10C728, 0x10C800, 0x10CD28, 0x10CE00, 0x10D028, 0x10FB19, 0x10FC28, 0x110031,
    0x120027, 0x124900, 0x124A27, 0x124E00, 0x125027, 0x125700, 0x125827, 0x125900, 0x125A27, 0x125E00, 0x126027, 0x128900,
    0x128A27, 0x128E00, 0x129027, 0x12B100, 0x12B227, 0x12B600, 0x12B827, 0x12BF00, 0x12C027, 0x12C100, 0x12C227, 0x12C600,
    0x12C827, 0x12D700, 0x12D827, 0x131100, 0x131227, 0x131600, 0x131827, 0x135B00, 0x135D27, 0x137D00, 0x138027, 0x139A00,
    0x13A017, 0x13F600, 0x13F817, 0x13FE00, 0x140012, 0x168069, 0x169D00, 0x16A07E, 0x16EB19, 0x16EE7E, 0x16F900, 0x17008C,
    0x171600, 0x171F8C, 0x172033, 0x173519, 0x173700, 0x174011, 0x175400, 0x17608D, 0x176D00, 0x176E8D, 0x177100, 0x17728D,
    0x177400, 0x178043, 0x17DE00, 0x17E043, 0x17EA00, 0x17F043, 0x17FA00, 0x18005D, 0x180219, 0x18045D, 0x180519, 0x18065D,
    0x181A00, 0x18205D, 0x187900, 0x18805D, 0x18AB00, 0x18B012, 0x18F600, 0x190049, 0x191F00, 0x192049, 0x192C00, 0x193049,
    0x193C00, 0x194049, 0x194100, 0x194449, 0x19508E, 0x196E00, 0x19708E, 0x197500, 0x198064, 0x19AC00, 0x19B064, 0x19CA00,
    0x19D064, 0x19DB00, 0x19DE64, 0x19E043, 0x1A0010, 0x1A1C00, 0x1A1E10, 0x1A208F, 0x1A5F00, 0x1A608F, 0x1A7D00, 0x1A7F8F,
    0x1A8A00, 0x1A908F, 0x1A9A00, 0x1AA08F, 0x1AAE00, 0x1AB038, 0x1ACF00, 0x1B0007, 0x1B4D00, 0x1B5007, 0x1B7F00, 0x1B8089,
    0x1BC00A, 0x1BF400, 0x1BFC0A, 0x1C0048, 0x1C3800, 0x1C3B48, 0x1C4A00, 0x1C4D48, 0x1C506A, 0x1C801E, 0x1C8900, 0x1C9028,
    0x1CBB00, 0x1CBD28, 0x1CC089, 0x1CC800, 0x1CD038, 0x1CD319, 0x1CD438, 0x1CE119, 0x1CE238, 0x1CE919, 0x1CED38, 0x1CEE19,
    0x1CF438, 0x1CF519, 0x1CF838, 0x1CFA19, 0x1CFB00, 0x1D0047, 0x1D262C, 0x1D2B1E, 0x1D2C47, 0x1D5D2C, 0x1D6247, 0x1D662C,
    0x1D6B47, 0x1D781E, 0x1D7947, 0x1DBF2C, 0x1DC038, 0x1E0047, 0x1F002C, 0x1F1600, 0x1F182C, 0x1F1E00, 0x1F202C, 0x1F4600,
    0x1F482C, 0x1F4E00, 0x1F502C, 0x1F5800, 0x1F592C, 0x1F5A00, 0x1F5B2C, 0x1F5C00, 0x1F5D2C, 0x1F5E00, 0x1F5F2C, 0x1F7E00,
    0x1F802C, 0x1FB500, 0x1FB62C, 0x1FC500, 0x1FC62C, 0x1FD400, 0x1FD62C, 0x1FDC00, 0x1FDD2C, 0x1FF000, 0x1FF22C, 0x1FF500,
    0x1FF62C, 0x1FFF00, 0x200019, 0x200C38, 0x200E19, 0x206500, 0x206619, 0x207147, 0x207200, 0x207419, 0x207F47, 0x208019,
    0x208F00, 0x209047, 0x209D00, 0x20A019, 0x20C100, 0x20D038, 0x20F100, 0x210019, 0x21262C, 0x212719, 0x212A47, 0x212C19,
    0x213247, 0x213319, 0x214E47, 0x214F19, 0x216047, 0x218919, 0x218C00, 0x219019, 0x242700, 0x244019, 0x244B00, 0x246019,
    0x28000F, 0x290019, 0x2B7400, 0x2B7619, 0x2B9600, 0x2B9719, 0x2C0029, 0x2C6047, 0x2C801A, 0x2CF400, 0x2CF91A, 0x2D0028,
    0x2D2600, 0x2D2728, 0x2D2800, 0x2D2D28, 0x2D2E00, 0x2D3099, 0x2D6800, 0x2D6F99, 0x2D7100, 0x2D7F99, 0x2D8027, 0x2D9700,
    0x2DA027, 0x2DA700, 0x2DA827, 0x2DAF00, 0x2DB027, 0x2DB700, 0x2DB827, 0x2DBF00, 0x2DC027, 0x2DC700, 0x2DC827, 0x2DCF00,
    0x2DD027, 0x2DD700, 0x2DD827, 0x2DDF00, 0x2DE01E, 0x2E0019, 0x2E5E00, 0x2E8030, 0x2E9A00, 0x2E9B30, 0x2EF400, 0x2F0030,
    0x2FD600, 0x2FF019, 0x300530, 0x300619, 0x300730, 0x300819, 0x302130, 0x302A38, 0x302E31, 0x303019, 0x303830, 0x303C19,
    0x304000, 0x304136, 0x309700, 0x309938, 0x309B19, 0x309D36, 0x30A019, 0x30A13E, 0x30FB19, 0x30FD3E, 0x310000, 0x31050D,
    0x313000, 0x313131, 0x318F00, 0x319019, 0x31A00D, 0x31C019, 0x31E400, 0x31EF19, 0x31F03E, 0x320031, 0x321F00, 0x322019,
    0x326031, 0x327F19, 0x32D03E, 0x32FF19, 0x33003E, 0x335819, 0x340030, 0x4DC019, 0x4E0030, 0xA000A2, 0xA48D00, 0xA490A2,
    0xA4C700, 0xA4D04C, 0xA5009D, 0xA62C00, 0xA6401E, 0xA6A008, 0xA6F800, 0xA70019, 0xA72247, 0xA78819, 0xA78B47, 0xA7CB00,
    0xA7D047, 0xA7D200, 0xA7D347, 0xA7D400, 0xA7D547, 0xA7DA00, 0xA7F247, 0xA8008A, 0xA82D00, 0xA83019, 0xA83A00, 0xA8407A,
    0xA87800, 0xA88080, 0xA8C600, 0xA8CE80, 0xA8DA00, 0xA8E020, 0xA90040, 0xA92E19, 0xA92F40, 0xA9307D, 0xA95400, 0xA95F7D,
    0xA96031, 0xA97D00, 0xA9803B, 0xA9CE00, 0xA9CF19, 0xA9D03B, 0xA9DA00, 0xA9DE3B, 0xA9E060, 0xA9FF00, 0xAA0016, 0xAA3700,
    0xAA4016, 0xAA4E00, 0xAA5016, 0xAA5A00, 0xAA5C16, 0xAA6060, 0xAA8090, 0xAAC300, 0xAADB90, 0xAAE057, 0xAAF700, 0xAB0127,
    0xAB0700, 0xAB0927, 0xAB0F00, 0xAB1127, 0xAB1700, 0xAB2027, 0xAB2700, 0xAB2827, 0xAB2F00, 0xAB3047, 0xAB5B19, 0xAB5C47,
    0xAB652C, 0xAB6647, 0xAB6A19, 0xAB6C00, 0xAB7017, 0xABC057, 0xABEE00, 0xABF057, 0xABFA00, 0xAC0031, 0xD7A400, 0xD7B031,
    0xD7C700, 0xD7CB31, 0xD7FC00, 0xF90030, 0xFA6E00, 0xFA7030, 0xFADA00, 0xFB0047, 0xFB0700, 0xFB1305, 0xFB1800, 0xFB1D35,
    0xFB3700, 0xFB3835, 0xFB3D00, 0xFB3E35, 0xFB3F00, 0xFB4035, 0xFB4200, 0xFB4335, 0xFB4500, 0xFB4635, 0xFB5004, 0xFBC300,
    0xFBD304, 0xFD3E19, 0xFD4004, 0xFD9000, 0xFD9204, 0xFDC800, 0xFDCF04, 0xFDD000, 0xFDF004, 0xFE0038, 0xFE1019, 0xFE1A00,
    0xFE2038, 0xFE2E1E, 0xFE3019, 0xFE5300, 0xFE5419, 0xFE6700, 0xFE6819, 0xFE6C00, 0xFE7004, 0xFE7500, 0xFE7604, 0xFEFD00,
    0xFEFF19, 0xFF0000, 0xFF0119, 0xFF2147, 0xFF3B19, 0xFF4147, 0xFF5B19, 0xFF663E, 0xFF7019, 0xFF713E, 0xFF9E19, 0xFFA031,
    0xFFBF00, 0xFFC231, 0xFFC800, 0xFFCA31, 0xFFD000, 0xFFD231, 0xFFD800, 0xFFDA31, 0xFFDD00, 0xFFE019, 0xFFE700, 0xFFE819,
    0xFFEF00, 0xFFF919, 0xFFFE00, 0x100004B, 0x1000C00, 0x1000D4B, 0x1002700, 0x100284B, 0x1003B00, 0x1003C4B, 0x1003E00, 0x1003F4B,
    0x1004E00, 0x100504B, 0x1005E00, 0x100804B, 0x100FB00, 0x1010019, 0x1010300, 0x1010719, 0x1013400, 0x1013719, 0x101402C, 0x1018F00,
    0x1019019, 0x1019D00, 0x101A02C, 0x101A100, 0x101D019, 0x101FD38, 0x101FE00, 0x102804D, 0x1029D00, 0x102A013, 0x102D100, 0x102E038,
    0x102E119, 0x102FC00, 0x103006C, 0x1032400, 0x1032D6C, 0x103302A, 0x1034B00, 0x103506E, 0x1037B00, 0x103809C, 0x1039E00, 0x1039F9C,
    0x103A06F, 0x103C400, 0x103C86F, 0x103D600, 0x104001F, 0x1045082, 0x1048076, 0x1049E00, 0x104A076, 0x104AA00, 0x104B075, 0x104D400,
    0x104D875, 0x104FC00, 0x1050025, 0x1052800, 0x1053014, 0x1056400, 0x1056F14, 0x105709E, 0x1057B00, 0x1057C9E, 0x1058B00, 0x1058C9E,
    0x1059300, 0x105949E, 0x1059600, 0x105979E, 0x105A200, 0x105A39E, 0x105B200, 0x105B39E, 0x105BA00, 0x105BB9E, 0x105BD00, 0x106004A,
    0x1073700, 0x107404A, 0x1075600, 0x107604A, 0x1076800, 0x1078047, 0x1078600, 0x1078747, 0x107B100, 0x107B247, 0x107BB00, 0x108001C,
    0x1080600, 0x108081C, 0x1080900, 0x1080A1C, 0x1083600, 0x108371C, 0x1083900, 0x1083C1C, 0x1083D00, 0x1083F1C, 0x1084037, 0x1085600,
    0x1085737, 0x1086078, 0x1088061, 0x1089F00, 0x108A761, 0x108B000, 0x108E034, 0x108F300, 0x108F434, 0x108F600, 0x108FB34, 0x109007B,
    0x1091C00, 0x1091F7B, 0x109204E, 0x1093A00, 0x1093F4E, 0x1094000, 0x109805A, 0x109A059, 0x109B800, 0x109BC59, 0x109D000, 0x109D259,
    0x10A0041, 0x10A0400, 0x10A0541, 0x10A0700, 0x10A0C41, 0x10A1400, 0x10A1541, 0x10A1800, 0x10A1941, 0x10A3600, 0x10A3841, 0x10A3B00,
    0x10A3F41, 0x10A4900, 0x10A5041, 0x10A5900, 0x10A6071, 0x10A806D, 0x10AA000, 0x10AC053, 0x10AE700, 0x10AEB53, 0x10AF700, 0x10B0006,
    0x10B3600, 0x10B3906, 0x10B403A, 0x10B5600, 0x10B583A, 0x10B6039, 0x10B7300, 0x10B7839, 0x10B807C, 0x10B9200, 0x10B997C, 0x10B9D00,
    0x10BA97C, 0x10BB000, 0x10C0072, 0x10C4900, 0x10C806B, 0x10CB300, 0x10CC06B, 0x10CF300, 0x10CFA6B, 0x10D0032, 0x10D2800, 0x10D3032,
    0x10D3A00, 0x10E6004, 0x10E7F00, 0x10E80A1, 0x10EAA00, 0x10EABA1, 0x10EAE00, 0x10EB0A1, 0x10EB200, 0x10EFD04, 0x10F0070, 0x10F2800,
    0x10F3086, 0x10F5A00, 0x10F7073, 0x10F8A00, 0x10FB018, 0x10FCC00, 0x10FE026, 0x10FF700, 0x110000E, 0x1104E00, 0x110520E, 0x1107600,
    0x1107F0E, 0x110803C, 0x110C300, 0x110CD3C, 0x110CE00, 0x110D087, 0x110E900, 0x110F087, 0x110FA00, 0x1110015, 0x1113500, 0x1113615,
    0x1114800, 0x111504F, 0x1117700, 0x1118081, 0x111E000, 0x111E185, 0x111F500, 0x1120044, 0x1121200, 0x1121344, 0x1124200, 0x112805F,
    0x1128700, 0x112885F, 0x1128900, 0x1128A5F, 0x1128E00, 0x1128F5F, 0x1129E00, 0x1129F5F, 0x112AA00, 0x112B045, 0x112EB00, 0x112F045,
    0x112FA00, 0x113002B, 0x1130400, 0x113052B, 0x1130D00, 0x1130F2B, 0x1131100, 0x113132B, 0x1132900, 0x1132A2B, 0x1133100, 0x113322B,
    0x1133400, 0x113352B, 0x1133A00, 0x1133B38, 0x1133C2B, 0x1134500, 0x113472B, 0x1134900, 0x1134B2B, 0x1134E00, 0x113502B, 0x1135100,
    0x113572B, 0x1135800, 0x1135D2B, 0x1136400, 0x113662B, 0x1136D00, 0x113702B, 0x1137500, 0x1140065, 0x1145C00, 0x1145D65, 0x1146200,
    0x114809A, 0x114C800, 0x114D09A, 0x114DA00, 0x1158083, 0x115B600, 0x115B883, 0x115DE00, 0x116005C, 0x1164500, 0x116505C, 0x1165A00,
    0x116605D, 0x1166D00, 0x1168091, 0x116BA00, 0x116C091, 0x116CA00, 0x1170002, 0x1171B00, 0x1171D02, 0x1172C00, 0x1173002, 0x1174700,
    0x1180022, 0x1183C00, 0x118A0A0, 0x118F300, 0x118FFA0, 0x1190021, 0x1190700, 0x1190921, 0x1190A00, 0x1190C21, 0x1191400, 0x1191521,
    0x1191700, 0x1191821, 0x1193600, 0x1193721, 0x1193900, 0x1193B21, 0x1194700, 0x1195021, 0x1195A00, 0x119A063, 0x119A800, 0x119AA63,
    0x119D800, 0x119DA63, 0x119E500, 0x11A00A3, 0x11A4800, 0x11A5088, 0x11AA300, 0x11AB012, 0x11AC079, 0x11AF900, 0x11B0020, 0x11B0A00,
    0x11C000C, 0x11C0900, 0x11C0A0C, 0x11C3700, 0x11C380C, 0x11C4600, 0x11C500C, 0x11C6D00, 0x11C7054, 0x11C9000, 0x11C9254, 0x11CA800,
    0x11CA954, 0x11CB700, 0x11D0055, 0x11D0700, 0x11D0855, 0x11D0A00, 0x11D0B55, 0x11D3700, 0x11D3A55, 0x11D3B00, 0x11D3C55, 0x11D3E00,
    0x11D3F55, 0x11D4800, 0x11D5055, 0x11D5A00, 0x11D602E, 0x11D6600, 0x11D672E, 0x11D6900, 0x11D6A2E, 0x11D8F00, 0x11D902E, 0x11D9200,
    0x11D932E, 0x11D9900, 0x11DA02E, 0x11DAA00, 0x11EE050, 0x11EF900, 0x11F003F, 0x11F1100, 0x11F123F, 0x11F3B00, 0x11F3E3F, 0x11F5A00,
    0x11FB04C, 0x11FB100, 0x11FC092, 0x11FF200, 0x11FFF92, 0x120001B, 0x1239A00, 0x124001B, 0x1246F00, 0x124701B, 0x1247500, 0x124801B,
    0x1254400, 0x12F901D, 0x12FF300, 0x1300024, 0x1345600, 0x1440003, 0x1464700, 0x1680008, 0x16A3900, 0x16A405E, 0x16A5F00, 0x16A605E,
    0x16A6A00, 0x16A6E5E, 0x16A7093, 0x16ABF00, 0x16AC093, 0x16ACA00, 0x16AD009, 0x16AEE00, 0x16AF009, 0x16AF600, 0x16B0077, 0x16B4600,
    0x16B5077, 0x16B5A00, 0x16B5B77, 0x16B6200, 0x16B6377, 0x16B7800, 0x16B7D77, 0x16B9000, 0x16E4056, 0x16E9B00, 0x16F005B, 0x16F4B00,
    0x16F4F5B, 0x16F8800, 0x16F8F5B, 0x16FA000, 0x16FE094, 0x16FE167, 0x16FE230, 0x16FE442, 0x16FE500, 0x16FF030, 0x16FF200, 0x1700094,
    0x187F800, 0x1880094, 0x18B0042, 0x18CD600, 0x18D0094, 0x18D0900, 0x1AFF03E, 0x1AFF400, 0x1AFF53E, 0x1AFFC00, 0x1AFFD3E, 0x1AFFF00,
    0x1B0003E, 0x1B00136, 0x1B1203E, 0x1B12300, 0x1B13236, 0x1B13300, 0x1B15036, 0x1B15300, 0x1B1553E, 0x1B15600, 0x1B1643E, 0x1B16800,
    0x1B17067, 0x1B2FC00, 0x1BC0023, 0x1BC6B00, 0x1BC7023, 0x1BC7D00, 0x1BC8023, 0x1BC8900, 0x1BC9023, 0x1BC9A00, 0x1BC9C23, 0x1BCA019,
    0x1BCA400, 0x1CF0038, 0x1CF2E00, 0x1CF3038, 0x1CF4700, 0x1CF5019, 0x1CFC400, 0x1D00019, 0x1D0F600, 0x1D10019, 0x1D12700, 0x1D12919,
    0x1D16738, 0x1D16A19, 0x1D17B38, 0x1D18319, 0x1D18538, 0x1D18C19, 0x1D1AA38, 0x1D1AE19, 0x1D1EB00, 0x1D2002C, 0x1D24600, 0x1D2C019,
    0x1D2D400, 0x1D2E019, 0x1D2F400, 0x1D30019, 0x1D35700, 0x1D36019, 0x1D37900, 0x1D40019, 0x1D45500, 0x1D45619, 0x1D49D00, 0x1D49E19,
    0x1D4A000, 0x1D4A219, 0x1D4A300, 0x1D4A519, 0x1D4A700, 0x1D4A919, 0x1D4AD00, 0x1D4AE19, 0x1D4BA00, 0x1D4BB19, 0x1D4BC00, 0x1D4BD19,
    0x1D4C400, 0x1D4C519, 0x1D50600, 0x1D50719, 0x1D50B00, 0x1D50D19, 0x1D51500, 0x1D51619, 0x1D51D00, 0x1D51E19, 0x1D53A00, 0x1D53B19,
    0x1D53F00, 0x1D54019, 0x1D54500, 0x1D54619, 0x1D54700, 0x1D54A19, 0x1D55100, 0x1D55219, 0x1D6A600, 0x1D6A819, 0x1D7CC00, 0x1D7CE19,
    0x1D80084, 0x1DA8C00, 0x1DA9B84, 0x1DAA000, 0x1DAA184, 0x1DAB000, 0x1DF0047, 0x1DF1F00, 0x1DF2547, 0x1DF2B00, 0x1E00029, 0x1E00700,
    0x1E00829, 0x1E01900, 0x1E01B29, 0x1E02200, 0x1E02329, 0x1E02500, 0x1E02629, 0x1E02B00, 0x1E0301E, 0x1E06E00, 0x1E08F1E, 0x1E09000,
    0x1E10068, 0x1E12D00, 0x1E13068, 0x1E13E00, 0x1E14068, 0x1E14A00, 0x1E14E68, 0x1E15000, 0x1E2909B, 0x1E2AF00, 0x1E2C09F, 0x1E2FA00,
    0x1E2FF9F, 0x1E30000, 0x1E4D062, 0x1E4FA00, 0x1E7E027, 0x1E7E700, 0x1E7E827, 0x1E7EC00, 0x1E7ED27, 0x1E7EF00, 0x1E7F027, 0x1E7FF00,
    0x1E80058, 0x1E8C500, 0x1E8C758, 0x1E8D700, 0x1E90001, 0x1E94C00, 0x1E95001, 0x1E95A00, 0x1E95E01, 0x1E96000, 0x1EC7119, 0x1ECB500,
    0x1ED0119, 0x1ED3E00, 0x1EE0004, 0x1EE0400, 0x1EE0504, 0x1EE2000, 0x1EE2104, 0x1EE2300, 0x1EE2404, 0x1EE2500, 0x1EE2704, 0x1EE2800,
    0x1EE2904, 0x1EE3300, 0x1EE3404, 0x1EE3800, 0x1EE3904, 0x1EE3A00, 0x1EE3B04, 0x1EE3C00, 0x1EE4204, 0x1EE4300, 0x1EE4704, 0x1EE4800,
    0x1EE4904, 0x1EE4A00, 0x1EE4B04, 0x1EE4C00, 0x1EE4D04, 0x1EE5000, 0x1EE5104, 0x1EE5300, 0x1EE5404, 0x1EE5500, 0x1EE5704, 0x1EE5800,
    0x1EE5904, 0x1EE5A00, 0x1EE5B04, 0x1EE5C00, 0x1EE5D04, 0x1EE5E00, 0x1EE5F04, 0x1EE6000, 0x1EE6104, 0x1EE6300, 0x1EE6404, 0x1EE6500,
    0x1EE6704, 0x1EE6B00, 0x1EE6C04, 0x1EE7300, 0x1EE7404, 0x1EE7800, 0x1EE7904, 0x1EE7D00, 0x1EE7E04, 0x1EE7F00, 0x1EE8004, 0x1EE8A00,
    0x1EE8B04, 0x1EE9C00, 0x1EEA104, 0x1EEA400, 0x1EEA504, 0x1EEAA00, 0x1EEAB04, 0x1EEBC00, 0x1EEF004, 0x1EEF200, 0x1F00019, 0x1F02C00,
    0x1F03019, 0x1F09400, 0x1F0A019, 0x1F0AF00, 0x1F0B119, 0x1F0C000, 0x1F0C119, 0x1F0D000, 0x1F0D119, 0x1F0F600, 0x1F10019, 0x1F1AE00,
    0x1F1E619, 0x1F20036, 0x1F20119, 0x1F20300, 0x1F21019, 0x1F23C00, 0x1F24019, 0x1F24900, 0x1F25019, 0x1F25200, 0x1F26019, 0x1F26600,
    0x1F30019, 0x1F6D800, 0x1F6DC19, 0x1F6ED00, 0x1F6F019, 0x1F6FD00, 0x1F70019, 0x1F77700, 0x1F77B19, 0x1F7DA00, 0x1F7E019, 0x1F7EC00,
    0x1F7F019, 0x1F7F100, 0x1F80019, 0x1F80C00, 0x1F81019, 0x1F84800, 0x1F85019, 0x1F85A00, 0x1F86019, 0x1F88800, 0x1F89019, 0x1F8AE00,
    0x1F8B019, 0x1F8B200, 0x1F90019, 0x1FA5400, 0x1FA6019, 0x1FA6E00, 0x1FA7019, 0x1FA7D00, 0x1FA8019, 0x1FA8900, 0x1FA9019, 0x1FABE00,
    0x1FABF19, 0x1FAC600, 0x1FACE19, 0x1FADC00, 0x1FAE019, 0x1FAE900, 0x1FAF019, 0x1FAF900, 0x1FB0019, 0x1FB9300, 0x1FB9419, 0x1FBCB00,
    0x1FBF019, 0x1FBFA00, 0x2000030, 0x2A6E000, 0x2A70030, 0x2B73A00, 0x2B74030, 0x2B81E00, 0x2B82030, 0x2CEA200, 0x2CEB030, 0x2EBE100,
    0x2EBF030, 0x2EE5E00, 0x2F80030, 0x2FA1E00, 0x3000030, 0x3134B00, 0x3135030, 0x323B000, 0xE000119, 0xE000200, 0xE002019, 0xE008000,
    0xE010038, 0xE01F000,
];
/// Dobra simples de caixa (origem, alvo), ordenada pela origem.
const FOLD: &[(u32, u32)] = &[
    (0x41, 0x61), (0x42, 0x62), (0x43, 0x63), (0x44, 0x64), (0x45, 0x65), (0x46, 0x66), (0x47, 0x67), (0x48, 0x68),
    (0x49, 0x69), (0x4A, 0x6A), (0x4B, 0x6B), (0x4C, 0x6C), (0x4D, 0x6D), (0x4E, 0x6E), (0x4F, 0x6F), (0x50, 0x70),
    (0x51, 0x71), (0x52, 0x72), (0x53, 0x73), (0x54, 0x74), (0x55, 0x75), (0x56, 0x76), (0x57, 0x77), (0x58, 0x78),
    (0x59, 0x79), (0x5A, 0x7A), (0xB5, 0x3BC), (0xC0, 0xE0), (0xC1, 0xE1), (0xC2, 0xE2), (0xC3, 0xE3), (0xC4, 0xE4),
    (0xC5, 0xE5), (0xC6, 0xE6), (0xC7, 0xE7), (0xC8, 0xE8), (0xC9, 0xE9), (0xCA, 0xEA), (0xCB, 0xEB), (0xCC, 0xEC),
    (0xCD, 0xED), (0xCE, 0xEE), (0xCF, 0xEF), (0xD0, 0xF0), (0xD1, 0xF1), (0xD2, 0xF2), (0xD3, 0xF3), (0xD4, 0xF4),
    (0xD5, 0xF5), (0xD6, 0xF6), (0xD8, 0xF8), (0xD9, 0xF9), (0xDA, 0xFA), (0xDB, 0xFB), (0xDC, 0xFC), (0xDD, 0xFD),
    (0xDE, 0xFE), (0x100, 0x101), (0x102, 0x103), (0x104, 0x105), (0x106, 0x107), (0x108, 0x109), (0x10A, 0x10B), (0x10C, 0x10D),
    (0x10E, 0x10F), (0x110, 0x111), (0x112, 0x113), (0x114, 0x115), (0x116, 0x117), (0x118, 0x119), (0x11A, 0x11B), (0x11C, 0x11D),
    (0x11E, 0x11F), (0x120, 0x121), (0x122, 0x123), (0x124, 0x125), (0x126, 0x127), (0x128, 0x129), (0x12A, 0x12B), (0x12C, 0x12D),
    (0x12E, 0x12F), (0x132, 0x133), (0x134, 0x135), (0x136, 0x137), (0x139, 0x13A), (0x13B, 0x13C), (0x13D, 0x13E), (0x13F, 0x140),
    (0x141, 0x142), (0x143, 0x144), (0x145, 0x146), (0x147, 0x148), (0x14A, 0x14B), (0x14C, 0x14D), (0x14E, 0x14F), (0x150, 0x151),
    (0x152, 0x153), (0x154, 0x155), (0x156, 0x157), (0x158, 0x159), (0x15A, 0x15B), (0x15C, 0x15D), (0x15E, 0x15F), (0x160, 0x161),
    (0x162, 0x163), (0x164, 0x165), (0x166, 0x167), (0x168, 0x169), (0x16A, 0x16B), (0x16C, 0x16D), (0x16E, 0x16F), (0x170, 0x171),
    (0x172, 0x173), (0x174, 0x175), (0x176, 0x177), (0x178, 0xFF), (0x179, 0x17A), (0x17B, 0x17C), (0x17D, 0x17E), (0x17F, 0x73),
    (0x181, 0x253), (0x182, 0x183), (0x184, 0x185), (0x186, 0x254), (0x187, 0x188), (0x189, 0x256), (0x18A, 0x257), (0x18B, 0x18C),
    (0x18E, 0x1DD), (0x18F, 0x259), (0x190, 0x25B), (0x191, 0x192), (0x193, 0x260), (0x194, 0x263), (0x196, 0x269), (0x197, 0x268),
    (0x198, 0x199), (0x19C, 0x26F), (0x19D, 0x272), (0x19F, 0x275), (0x1A0, 0x1A1), (0x1A2, 0x1A3), (0x1A4, 0x1A5), (0x1A6, 0x280),
    (0x1A7, 0x1A8), (0x1A9, 0x283), (0x1AC, 0x1AD), (0x1AE, 0x288), (0x1AF, 0x1B0), (0x1B1, 0x28A), (0x1B2, 0x28B), (0x1B3, 0x1B4),
    (0x1B5, 0x1B6), (0x1B7, 0x292), (0x1B8, 0x1B9), (0x1BC, 0x1BD), (0x1C4, 0x1C6), (0x1C5, 0x1C6), (0x1C7, 0x1C9), (0x1C8, 0x1C9),
    (0x1CA, 0x1CC), (0x1CB, 0x1CC), (0x1CD, 0x1CE), (0x1CF, 0x1D0), (0x1D1, 0x1D2), (0x1D3, 0x1D4), (0x1D5, 0x1D6), (0x1D7, 0x1D8),
    (0x1D9, 0x1DA), (0x1DB, 0x1DC), (0x1DE, 0x1DF), (0x1E0, 0x1E1), (0x1E2, 0x1E3), (0x1E4, 0x1E5), (0x1E6, 0x1E7), (0x1E8, 0x1E9),
    (0x1EA, 0x1EB), (0x1EC, 0x1ED), (0x1EE, 0x1EF), (0x1F1, 0x1F3), (0x1F2, 0x1F3), (0x1F4, 0x1F5), (0x1F6, 0x195), (0x1F7, 0x1BF),
    (0x1F8, 0x1F9), (0x1FA, 0x1FB), (0x1FC, 0x1FD), (0x1FE, 0x1FF), (0x200, 0x201), (0x202, 0x203), (0x204, 0x205), (0x206, 0x207),
    (0x208, 0x209), (0x20A, 0x20B), (0x20C, 0x20D), (0x20E, 0x20F), (0x210, 0x211), (0x212, 0x213), (0x214, 0x215), (0x216, 0x217),
    (0x218, 0x219), (0x21A, 0x21B), (0x21C, 0x21D), (0x21E, 0x21F), (0x220, 0x19E), (0x222, 0x223), (0x224, 0x225), (0x226, 0x227),
    (0x228, 0x229), (0x22A, 0x22B), (0x22C, 0x22D), (0x22E, 0x22F), (0x230, 0x231), (0x232, 0x233), (0x23A, 0x2C65), (0x23B, 0x23C),
    (0x23D, 0x19A), (0x23E, 0x2C66), (0x241, 0x242), (0x243, 0x180), (0x244, 0x289), (0x245, 0x28C), (0x246, 0x247), (0x248, 0x249),
    (0x24A, 0x24B), (0x24C, 0x24D), (0x24E, 0x24F), (0x345, 0x3B9), (0x370, 0x371), (0x372, 0x373), (0x376, 0x377), (0x37F, 0x3F3),
    (0x386, 0x3AC), (0x388, 0x3AD), (0x389, 0x3AE), (0x38A, 0x3AF), (0x38C, 0x3CC), (0x38E, 0x3CD), (0x38F, 0x3CE), (0x391, 0x3B1),
    (0x392, 0x3B2), (0x393, 0x3B3), (0x394, 0x3B4), (0x395, 0x3B5), (0x396, 0x3B6), (0x397, 0x3B7), (0x398, 0x3B8), (0x399, 0x3B9),
    (0x39A, 0x3BA), (0x39B, 0x3BB), (0x39C, 0x3BC), (0x39D, 0x3BD), (0x39E, 0x3BE), (0x39F, 0x3BF), (0x3A0, 0x3C0), (0x3A1, 0x3C1),
    (0x3A3, 0x3C3), (0x3A4, 0x3C4), (0x3A5, 0x3C5), (0x3A6, 0x3C6), (0x3A7, 0x3C7), (0x3A8, 0x3C8), (0x3A9, 0x3C9), (0x3AA, 0x3CA),
    (0x3AB, 0x3CB), (0x3C2, 0x3C3), (0x3CF, 0x3D7), (0x3D0, 0x3B2), (0x3D1, 0x3B8), (0x3D5, 0x3C6), (0x3D6, 0x3C0), (0x3D8, 0x3D9),
    (0x3DA, 0x3DB), (0x3DC, 0x3DD), (0x3DE, 0x3DF), (0x3E0, 0x3E1), (0x3E2, 0x3E3), (0x3E4, 0x3E5), (0x3E6, 0x3E7), (0x3E8, 0x3E9),
    (0x3EA, 0x3EB), (0x3EC, 0x3ED), (0x3EE, 0x3EF), (0x3F0, 0x3BA), (0x3F1, 0x3C1), (0x3F4, 0x3B8), (0x3F5, 0x3B5), (0x3F7, 0x3F8),
    (0x3F9, 0x3F2), (0x3FA, 0x3FB), (0x3FD, 0x37B), (0x3FE, 0x37C), (0x3FF, 0x37D), (0x400, 0x450), (0x401, 0x451), (0x402, 0x452),
    (0x403, 0x453), (0x404, 0x454), (0x405, 0x455), (0x406, 0x456), (0x407, 0x457), (0x408, 0x458), (0x409, 0x459), (0x40A, 0x45A),
    (0x40B, 0x45B), (0x40C, 0x45C), (0x40D, 0x45D), (0x40E, 0x45E), (0x40F, 0x45F), (0x410, 0x430), (0x411, 0x431), (0x412, 0x432),
    (0x413, 0x433), (0x414, 0x434), (0x415, 0x435), (0x416, 0x436), (0x417, 0x437), (0x418, 0x438), (0x419, 0x439), (0x41A, 0x43A),
    (0x41B, 0x43B), (0x41C, 0x43C), (0x41D, 0x43D), (0x41E, 0x43E), (0x41F, 0x43F), (0x420, 0x440), (0x421, 0x441), (0x422, 0x442),
    (0x423, 0x443), (0x424, 0x444), (0x425, 0x445), (0x426, 0x446), (0x427, 0x447), (0x428, 0x448), (0x429, 0x449), (0x42A, 0x44A),
    (0x42B, 0x44B), (0x42C, 0x44C), (0x42D, 0x44D), (0x42E, 0x44E), (0x42F, 0x44F), (0x460, 0x461), (0x462, 0x463), (0x464, 0x465),
    (0x466, 0x467), (0x468, 0x469), (0x46A, 0x46B), (0x46C, 0x46D), (0x46E, 0x46F), (0x470, 0x471), (0x472, 0x473), (0x474, 0x475),
    (0x476, 0x477), (0x478, 0x479), (0x47A, 0x47B), (0x47C, 0x47D), (0x47E, 0x47F), (0x480, 0x481), (0x48A, 0x48B), (0x48C, 0x48D),
    (0x48E, 0x48F), (0x490, 0x491), (0x492, 0x493), (0x494, 0x495), (0x496, 0x497), (0x498, 0x499), (0x49A, 0x49B), (0x49C, 0x49D),
    (0x49E, 0x49F), (0x4A0, 0x4A1), (0x4A2, 0x4A3), (0x4A4, 0x4A5), (0x4A6, 0x4A7), (0x4A8, 0x4A9), (0x4AA, 0x4AB), (0x4AC, 0x4AD),
    (0x4AE, 0x4AF), (0x4B0, 0x4B1), (0x4B2, 0x4B3), (0x4B4, 0x4B5), (0x4B6, 0x4B7), (0x4B8, 0x4B9), (0x4BA, 0x4BB), (0x4BC, 0x4BD),
    (0x4BE, 0x4BF), (0x4C0, 0x4CF), (0x4C1, 0x4C2), (0x4C3, 0x4C4), (0x4C5, 0x4C6), (0x4C7, 0x4C8), (0x4C9, 0x4CA), (0x4CB, 0x4CC),
    (0x4CD, 0x4CE), (0x4D0, 0x4D1), (0x4D2, 0x4D3), (0x4D4, 0x4D5), (0x4D6, 0x4D7), (0x4D8, 0x4D9), (0x4DA, 0x4DB), (0x4DC, 0x4DD),
    (0x4DE, 0x4DF), (0x4E0, 0x4E1), (0x4E2, 0x4E3), (0x4E4, 0x4E5), (0x4E6, 0x4E7), (0x4E8, 0x4E9), (0x4EA, 0x4EB), (0x4EC, 0x4ED),
    (0x4EE, 0x4EF), (0x4F0, 0x4F1), (0x4F2, 0x4F3), (0x4F4, 0x4F5), (0x4F6, 0x4F7), (0x4F8, 0x4F9), (0x4FA, 0x4FB), (0x4FC, 0x4FD),
    (0x4FE, 0x4FF), (0x500, 0x501), (0x502, 0x503), (0x504, 0x505), (0x506, 0x507), (0x508, 0x509), (0x50A, 0x50B), (0x50C, 0x50D),
    (0x50E, 0x50F), (0x510, 0x511), (0x512, 0x513), (0x514, 0x515), (0x516, 0x517), (0x518, 0x519), (0x51A, 0x51B), (0x51C, 0x51D),
    (0x51E, 0x51F), (0x520, 0x521), (0x522, 0x523), (0x524, 0x525), (0x526, 0x527), (0x528, 0x529), (0x52A, 0x52B), (0x52C, 0x52D),
    (0x52E, 0x52F), (0x531, 0x561), (0x532, 0x562), (0x533, 0x563), (0x534, 0x564), (0x535, 0x565), (0x536, 0x566), (0x537, 0x567),
    (0x538, 0x568), (0x539, 0x569), (0x53A, 0x56A), (0x53B, 0x56B), (0x53C, 0x56C), (0x53D, 0x56D), (0x53E, 0x56E), (0x53F, 0x56F),
    (0x540, 0x570), (0x541, 0x571), (0x542, 0x572), (0x543, 0x573), (0x544, 0x574), (0x545, 0x575), (0x546, 0x576), (0x547, 0x577),
    (0x548, 0x578), (0x549, 0x579), (0x54A, 0x57A), (0x54B, 0x57B), (0x54C, 0x57C), (0x54D, 0x57D), (0x54E, 0x57E), (0x54F, 0x57F),
    (0x550, 0x580), (0x551, 0x581), (0x552, 0x582), (0x553, 0x583), (0x554, 0x584), (0x555, 0x585), (0x556, 0x586), (0x10A0, 0x2D00),
    (0x10A1, 0x2D01), (0x10A2, 0x2D02), (0x10A3, 0x2D03), (0x10A4, 0x2D04), (0x10A5, 0x2D05), (0x10A6, 0x2D06), (0x10A7, 0x2D07), (0x10A8, 0x2D08),
    (0x10A9, 0x2D09), (0x10AA, 0x2D0A), (0x10AB, 0x2D0B), (0x10AC, 0x2D0C), (0x10AD, 0x2D0D), (0x10AE, 0x2D0E), (0x10AF, 0x2D0F), (0x10B0, 0x2D10),
    (0x10B1, 0x2D11), (0x10B2, 0x2D12), (0x10B3, 0x2D13), (0x10B4, 0x2D14), (0x10B5, 0x2D15), (0x10B6, 0x2D16), (0x10B7, 0x2D17), (0x10B8, 0x2D18),
    (0x10B9, 0x2D19), (0x10BA, 0x2D1A), (0x10BB, 0x2D1B), (0x10BC, 0x2D1C), (0x10BD, 0x2D1D), (0x10BE, 0x2D1E), (0x10BF, 0x2D1F), (0x10C0, 0x2D20),
    (0x10C1, 0x2D21), (0x10C2, 0x2D22), (0x10C3, 0x2D23), (0x10C4, 0x2D24), (0x10C5, 0x2D25), (0x10C7, 0x2D27), (0x10CD, 0x2D2D), (0x13F8, 0x13F0),
    (0x13F9, 0x13F1), (0x13FA, 0x13F2), (0x13FB, 0x13F3), (0x13FC, 0x13F4), (0x13FD, 0x13F5), (0x1C80, 0x432), (0x1C81, 0x434), (0x1C82, 0x43E),
    (0x1C83, 0x441), (0x1C84, 0x442), (0x1C85, 0x442), (0x1C86, 0x44A), (0x1C87, 0x463), (0x1C88, 0xA64B), (0x1C90, 0x10D0), (0x1C91, 0x10D1),
    (0x1C92, 0x10D2), (0x1C93, 0x10D3), (0x1C94, 0x10D4), (0x1C95, 0x10D5), (0x1C96, 0x10D6), (0x1C97, 0x10D7), (0x1C98, 0x10D8), (0x1C99, 0x10D9),
    (0x1C9A, 0x10DA), (0x1C9B, 0x10DB), (0x1C9C, 0x10DC), (0x1C9D, 0x10DD), (0x1C9E, 0x10DE), (0x1C9F, 0x10DF), (0x1CA0, 0x10E0), (0x1CA1, 0x10E1),
    (0x1CA2, 0x10E2), (0x1CA3, 0x10E3), (0x1CA4, 0x10E4), (0x1CA5, 0x10E5), (0x1CA6, 0x10E6), (0x1CA7, 0x10E7), (0x1CA8, 0x10E8), (0x1CA9, 0x10E9),
    (0x1CAA, 0x10EA), (0x1CAB, 0x10EB), (0x1CAC, 0x10EC), (0x1CAD, 0x10ED), (0x1CAE, 0x10EE), (0x1CAF, 0x10EF), (0x1CB0, 0x10F0), (0x1CB1, 0x10F1),
    (0x1CB2, 0x10F2), (0x1CB3, 0x10F3), (0x1CB4, 0x10F4), (0x1CB5, 0x10F5), (0x1CB6, 0x10F6), (0x1CB7, 0x10F7), (0x1CB8, 0x10F8), (0x1CB9, 0x10F9),
    (0x1CBA, 0x10FA), (0x1CBD, 0x10FD), (0x1CBE, 0x10FE), (0x1CBF, 0x10FF), (0x1E00, 0x1E01), (0x1E02, 0x1E03), (0x1E04, 0x1E05), (0x1E06, 0x1E07),
    (0x1E08, 0x1E09), (0x1E0A, 0x1E0B), (0x1E0C, 0x1E0D), (0x1E0E, 0x1E0F), (0x1E10, 0x1E11), (0x1E12, 0x1E13), (0x1E14, 0x1E15), (0x1E16, 0x1E17),
    (0x1E18, 0x1E19), (0x1E1A, 0x1E1B), (0x1E1C, 0x1E1D), (0x1E1E, 0x1E1F), (0x1E20, 0x1E21), (0x1E22, 0x1E23), (0x1E24, 0x1E25), (0x1E26, 0x1E27),
    (0x1E28, 0x1E29), (0x1E2A, 0x1E2B), (0x1E2C, 0x1E2D), (0x1E2E, 0x1E2F), (0x1E30, 0x1E31), (0x1E32, 0x1E33), (0x1E34, 0x1E35), (0x1E36, 0x1E37),
    (0x1E38, 0x1E39), (0x1E3A, 0x1E3B), (0x1E3C, 0x1E3D), (0x1E3E, 0x1E3F), (0x1E40, 0x1E41), (0x1E42, 0x1E43), (0x1E44, 0x1E45), (0x1E46, 0x1E47),
    (0x1E48, 0x1E49), (0x1E4A, 0x1E4B), (0x1E4C, 0x1E4D), (0x1E4E, 0x1E4F), (0x1E50, 0x1E51), (0x1E52, 0x1E53), (0x1E54, 0x1E55), (0x1E56, 0x1E57),
    (0x1E58, 0x1E59), (0x1E5A, 0x1E5B), (0x1E5C, 0x1E5D), (0x1E5E, 0x1E5F), (0x1E60, 0x1E61), (0x1E62, 0x1E63), (0x1E64, 0x1E65), (0x1E66, 0x1E67),
    (0x1E68, 0x1E69), (0x1E6A, 0x1E6B), (0x1E6C, 0x1E6D), (0x1E6E, 0x1E6F), (0x1E70, 0x1E71), (0x1E72, 0x1E73), (0x1E74, 0x1E75), (0x1E76, 0x1E77),
    (0x1E78, 0x1E79), (0x1E7A, 0x1E7B), (0x1E7C, 0x1E7D), (0x1E7E, 0x1E7F), (0x1E80, 0x1E81), (0x1E82, 0x1E83), (0x1E84, 0x1E85), (0x1E86, 0x1E87),
    (0x1E88, 0x1E89), (0x1E8A, 0x1E8B), (0x1E8C, 0x1E8D), (0x1E8E, 0x1E8F), (0x1E90, 0x1E91), (0x1E92, 0x1E93), (0x1E94, 0x1E95), (0x1E9B, 0x1E61),
    (0x1E9E, 0xDF), (0x1EA0, 0x1EA1), (0x1EA2, 0x1EA3), (0x1EA4, 0x1EA5), (0x1EA6, 0x1EA7), (0x1EA8, 0x1EA9), (0x1EAA, 0x1EAB), (0x1EAC, 0x1EAD),
    (0x1EAE, 0x1EAF), (0x1EB0, 0x1EB1), (0x1EB2, 0x1EB3), (0x1EB4, 0x1EB5), (0x1EB6, 0x1EB7), (0x1EB8, 0x1EB9), (0x1EBA, 0x1EBB), (0x1EBC, 0x1EBD),
    (0x1EBE, 0x1EBF), (0x1EC0, 0x1EC1), (0x1EC2, 0x1EC3), (0x1EC4, 0x1EC5), (0x1EC6, 0x1EC7), (0x1EC8, 0x1EC9), (0x1ECA, 0x1ECB), (0x1ECC, 0x1ECD),
    (0x1ECE, 0x1ECF), (0x1ED0, 0x1ED1), (0x1ED2, 0x1ED3), (0x1ED4, 0x1ED5), (0x1ED6, 0x1ED7), (0x1ED8, 0x1ED9), (0x1EDA, 0x1EDB), (0x1EDC, 0x1EDD),
    (0x1EDE, 0x1EDF), (0x1EE0, 0x1EE1), (0x1EE2, 0x1EE3), (0x1EE4, 0x1EE5), (0x1EE6, 0x1EE7), (0x1EE8, 0x1EE9), (0x1EEA, 0x1EEB), (0x1EEC, 0x1EED),
    (0x1EEE, 0x1EEF), (0x1EF0, 0x1EF1), (0x1EF2, 0x1EF3), (0x1EF4, 0x1EF5), (0x1EF6, 0x1EF7), (0x1EF8, 0x1EF9), (0x1EFA, 0x1EFB), (0x1EFC, 0x1EFD),
    (0x1EFE, 0x1EFF), (0x1F08, 0x1F00), (0x1F09, 0x1F01), (0x1F0A, 0x1F02), (0x1F0B, 0x1F03), (0x1F0C, 0x1F04), (0x1F0D, 0x1F05), (0x1F0E, 0x1F06),
    (0x1F0F, 0x1F07), (0x1F18, 0x1F10), (0x1F19, 0x1F11), (0x1F1A, 0x1F12), (0x1F1B, 0x1F13), (0x1F1C, 0x1F14), (0x1F1D, 0x1F15), (0x1F28, 0x1F20),
    (0x1F29, 0x1F21), (0x1F2A, 0x1F22), (0x1F2B, 0x1F23), (0x1F2C, 0x1F24), (0x1F2D, 0x1F25), (0x1F2E, 0x1F26), (0x1F2F, 0x1F27), (0x1F38, 0x1F30),
    (0x1F39, 0x1F31), (0x1F3A, 0x1F32), (0x1F3B, 0x1F33), (0x1F3C, 0x1F34), (0x1F3D, 0x1F35), (0x1F3E, 0x1F36), (0x1F3F, 0x1F37), (0x1F48, 0x1F40),
    (0x1F49, 0x1F41), (0x1F4A, 0x1F42), (0x1F4B, 0x1F43), (0x1F4C, 0x1F44), (0x1F4D, 0x1F45), (0x1F59, 0x1F51), (0x1F5B, 0x1F53), (0x1F5D, 0x1F55),
    (0x1F5F, 0x1F57), (0x1F68, 0x1F60), (0x1F69, 0x1F61), (0x1F6A, 0x1F62), (0x1F6B, 0x1F63), (0x1F6C, 0x1F64), (0x1F6D, 0x1F65), (0x1F6E, 0x1F66),
    (0x1F6F, 0x1F67), (0x1F88, 0x1F80), (0x1F89, 0x1F81), (0x1F8A, 0x1F82), (0x1F8B, 0x1F83), (0x1F8C, 0x1F84), (0x1F8D, 0x1F85), (0x1F8E, 0x1F86),
    (0x1F8F, 0x1F87), (0x1F98, 0x1F90), (0x1F99, 0x1F91), (0x1F9A, 0x1F92), (0x1F9B, 0x1F93), (0x1F9C, 0x1F94), (0x1F9D, 0x1F95), (0x1F9E, 0x1F96),
    (0x1F9F, 0x1F97), (0x1FA8, 0x1FA0), (0x1FA9, 0x1FA1), (0x1FAA, 0x1FA2), (0x1FAB, 0x1FA3), (0x1FAC, 0x1FA4), (0x1FAD, 0x1FA5), (0x1FAE, 0x1FA6),
    (0x1FAF, 0x1FA7), (0x1FB8, 0x1FB0), (0x1FB9, 0x1FB1), (0x1FBA, 0x1F70), (0x1FBB, 0x1F71), (0x1FBC, 0x1FB3), (0x1FBE, 0x3B9), (0x1FC8, 0x1F72),
    (0x1FC9, 0x1F73), (0x1FCA, 0x1F74), (0x1FCB, 0x1F75), (0x1FCC, 0x1FC3), (0x1FD3, 0x390), (0x1FD8, 0x1FD0), (0x1FD9, 0x1FD1), (0x1FDA, 0x1F76),
    (0x1FDB, 0x1F77), (0x1FE3, 0x3B0), (0x1FE8, 0x1FE0), (0x1FE9, 0x1FE1), (0x1FEA, 0x1F7A), (0x1FEB, 0x1F7B), (0x1FEC, 0x1FE5), (0x1FF8, 0x1F78),
    (0x1FF9, 0x1F79), (0x1FFA, 0x1F7C), (0x1FFB, 0x1F7D), (0x1FFC, 0x1FF3), (0x2126, 0x3C9), (0x212A, 0x6B), (0x212B, 0xE5), (0x2132, 0x214E),
    (0x2160, 0x2170), (0x2161, 0x2171), (0x2162, 0x2172), (0x2163, 0x2173), (0x2164, 0x2174), (0x2165, 0x2175), (0x2166, 0x2176), (0x2167, 0x2177),
    (0x2168, 0x2178), (0x2169, 0x2179), (0x216A, 0x217A), (0x216B, 0x217B), (0x216C, 0x217C), (0x216D, 0x217D), (0x216E, 0x217E), (0x216F, 0x217F),
    (0x2183, 0x2184), (0x24B6, 0x24D0), (0x24B7, 0x24D1), (0x24B8, 0x24D2), (0x24B9, 0x24D3), (0x24BA, 0x24D4), (0x24BB, 0x24D5), (0x24BC, 0x24D6),
    (0x24BD, 0x24D7), (0x24BE, 0x24D8), (0x24BF, 0x24D9), (0x24C0, 0x24DA), (0x24C1, 0x24DB), (0x24C2, 0x24DC), (0x24C3, 0x24DD), (0x24C4, 0x24DE),
    (0x24C5, 0x24DF), (0x24C6, 0x24E0), (0x24C7, 0x24E1), (0x24C8, 0x24E2), (0x24C9, 0x24E3), (0x24CA, 0x24E4), (0x24CB, 0x24E5), (0x24CC, 0x24E6),
    (0x24CD, 0x24E7), (0x24CE, 0x24E8), (0x24CF, 0x24E9), (0x2C00, 0x2C30), (0x2C01, 0x2C31), (0x2C02, 0x2C32), (0x2C03, 0x2C33), (0x2C04, 0x2C34),
    (0x2C05, 0x2C35), (0x2C06, 0x2C36), (0x2C07, 0x2C37), (0x2C08, 0x2C38), (0x2C09, 0x2C39), (0x2C0A, 0x2C3A), (0x2C0B, 0x2C3B), (0x2C0C, 0x2C3C),
    (0x2C0D, 0x2C3D), (0x2C0E, 0x2C3E), (0x2C0F, 0x2C3F), (0x2C10, 0x2C40), (0x2C11, 0x2C41), (0x2C12, 0x2C42), (0x2C13, 0x2C43), (0x2C14, 0x2C44),
    (0x2C15, 0x2C45), (0x2C16, 0x2C46), (0x2C17, 0x2C47), (0x2C18, 0x2C48), (0x2C19, 0x2C49), (0x2C1A, 0x2C4A), (0x2C1B, 0x2C4B), (0x2C1C, 0x2C4C),
    (0x2C1D, 0x2C4D), (0x2C1E, 0x2C4E), (0x2C1F, 0x2C4F), (0x2C20, 0x2C50), (0x2C21, 0x2C51), (0x2C22, 0x2C52), (0x2C23, 0x2C53), (0x2C24, 0x2C54),
    (0x2C25, 0x2C55), (0x2C26, 0x2C56), (0x2C27, 0x2C57), (0x2C28, 0x2C58), (0x2C29, 0x2C59), (0x2C2A, 0x2C5A), (0x2C2B, 0x2C5B), (0x2C2C, 0x2C5C),
    (0x2C2D, 0x2C5D), (0x2C2E, 0x2C5E), (0x2C2F, 0x2C5F), (0x2C60, 0x2C61), (0x2C62, 0x26B), (0x2C63, 0x1D7D), (0x2C64, 0x27D), (0x2C67, 0x2C68),
    (0x2C69, 0x2C6A), (0x2C6B, 0x2C6C), (0x2C6D, 0x251), (0x2C6E, 0x271), (0x2C6F, 0x250), (0x2C70, 0x252), (0x2C72, 0x2C73), (0x2C75, 0x2C76),
    (0x2C7E, 0x23F), (0x2C7F, 0x240), (0x2C80, 0x2C81), (0x2C82, 0x2C83), (0x2C84, 0x2C85), (0x2C86, 0x2C87), (0x2C88, 0x2C89), (0x2C8A, 0x2C8B),
    (0x2C8C, 0x2C8D), (0x2C8E, 0x2C8F), (0x2C90, 0x2C91), (0x2C92, 0x2C93), (0x2C94, 0x2C95), (0x2C96, 0x2C97), (0x2C98, 0x2C99), (0x2C9A, 0x2C9B),
    (0x2C9C, 0x2C9D), (0x2C9E, 0x2C9F), (0x2CA0, 0x2CA1), (0x2CA2, 0x2CA3), (0x2CA4, 0x2CA5), (0x2CA6, 0x2CA7), (0x2CA8, 0x2CA9), (0x2CAA, 0x2CAB),
    (0x2CAC, 0x2CAD), (0x2CAE, 0x2CAF), (0x2CB0, 0x2CB1), (0x2CB2, 0x2CB3), (0x2CB4, 0x2CB5), (0x2CB6, 0x2CB7), (0x2CB8, 0x2CB9), (0x2CBA, 0x2CBB),
    (0x2CBC, 0x2CBD), (0x2CBE, 0x2CBF), (0x2CC0, 0x2CC1), (0x2CC2, 0x2CC3), (0x2CC4, 0x2CC5), (0x2CC6, 0x2CC7), (0x2CC8, 0x2CC9), (0x2CCA, 0x2CCB),
    (0x2CCC, 0x2CCD), (0x2CCE, 0x2CCF), (0x2CD0, 0x2CD1), (0x2CD2, 0x2CD3), (0x2CD4, 0x2CD5), (0x2CD6, 0x2CD7), (0x2CD8, 0x2CD9), (0x2CDA, 0x2CDB),
    (0x2CDC, 0x2CDD), (0x2CDE, 0x2CDF), (0x2CE0, 0x2CE1), (0x2CE2, 0x2CE3), (0x2CEB, 0x2CEC), (0x2CED, 0x2CEE), (0x2CF2, 0x2CF3), (0xA640, 0xA641),
    (0xA642, 0xA643), (0xA644, 0xA645), (0xA646, 0xA647), (0xA648, 0xA649), (0xA64A, 0xA64B), (0xA64C, 0xA64D), (0xA64E, 0xA64F), (0xA650, 0xA651),
    (0xA652, 0xA653), (0xA654, 0xA655), (0xA656, 0xA657), (0xA658, 0xA659), (0xA65A, 0xA65B), (0xA65C, 0xA65D), (0xA65E, 0xA65F), (0xA660, 0xA661),
    (0xA662, 0xA663), (0xA664, 0xA665), (0xA666, 0xA667), (0xA668, 0xA669), (0xA66A, 0xA66B), (0xA66C, 0xA66D), (0xA680, 0xA681), (0xA682, 0xA683),
    (0xA684, 0xA685), (0xA686, 0xA687), (0xA688, 0xA689), (0xA68A, 0xA68B), (0xA68C, 0xA68D), (0xA68E, 0xA68F), (0xA690, 0xA691), (0xA692, 0xA693),
    (0xA694, 0xA695), (0xA696, 0xA697), (0xA698, 0xA699), (0xA69A, 0xA69B), (0xA722, 0xA723), (0xA724, 0xA725), (0xA726, 0xA727), (0xA728, 0xA729),
    (0xA72A, 0xA72B), (0xA72C, 0xA72D), (0xA72E, 0xA72F), (0xA732, 0xA733), (0xA734, 0xA735), (0xA736, 0xA737), (0xA738, 0xA739), (0xA73A, 0xA73B),
    (0xA73C, 0xA73D), (0xA73E, 0xA73F), (0xA740, 0xA741), (0xA742, 0xA743), (0xA744, 0xA745), (0xA746, 0xA747), (0xA748, 0xA749), (0xA74A, 0xA74B),
    (0xA74C, 0xA74D), (0xA74E, 0xA74F), (0xA750, 0xA751), (0xA752, 0xA753), (0xA754, 0xA755), (0xA756, 0xA757), (0xA758, 0xA759), (0xA75A, 0xA75B),
    (0xA75C, 0xA75D), (0xA75E, 0xA75F), (0xA760, 0xA761), (0xA762, 0xA763), (0xA764, 0xA765), (0xA766, 0xA767), (0xA768, 0xA769), (0xA76A, 0xA76B),
    (0xA76C, 0xA76D), (0xA76E, 0xA76F), (0xA779, 0xA77A), (0xA77B, 0xA77C), (0xA77D, 0x1D79), (0xA77E, 0xA77F), (0xA780, 0xA781), (0xA782, 0xA783),
    (0xA784, 0xA785), (0xA786, 0xA787), (0xA78B, 0xA78C), (0xA78D, 0x265), (0xA790, 0xA791), (0xA792, 0xA793), (0xA796, 0xA797), (0xA798, 0xA799),
    (0xA79A, 0xA79B), (0xA79C, 0xA79D), (0xA79E, 0xA79F), (0xA7A0, 0xA7A1), (0xA7A2, 0xA7A3), (0xA7A4, 0xA7A5), (0xA7A6, 0xA7A7), (0xA7A8, 0xA7A9),
    (0xA7AA, 0x266), (0xA7AB, 0x25C), (0xA7AC, 0x261), (0xA7AD, 0x26C), (0xA7AE, 0x26A), (0xA7B0, 0x29E), (0xA7B1, 0x287), (0xA7B2, 0x29D),
    (0xA7B3, 0xAB53), (0xA7B4, 0xA7B5), (0xA7B6, 0xA7B7), (0xA7B8, 0xA7B9), (0xA7BA, 0xA7BB), (0xA7BC, 0xA7BD), (0xA7BE, 0xA7BF), (0xA7C0, 0xA7C1),
    (0xA7C2, 0xA7C3), (0xA7C4, 0xA794), (0xA7C5, 0x282), (0xA7C6, 0x1D8E), (0xA7C7, 0xA7C8), (0xA7C9, 0xA7CA), (0xA7D0, 0xA7D1), (0xA7D6, 0xA7D7),
    (0xA7D8, 0xA7D9), (0xA7F5, 0xA7F6), (0xAB70, 0x13A0), (0xAB71, 0x13A1), (0xAB72, 0x13A2), (0xAB73, 0x13A3), (0xAB74, 0x13A4), (0xAB75, 0x13A5),
    (0xAB76, 0x13A6), (0xAB77, 0x13A7), (0xAB78, 0x13A8), (0xAB79, 0x13A9), (0xAB7A, 0x13AA), (0xAB7B, 0x13AB), (0xAB7C, 0x13AC), (0xAB7D, 0x13AD),
    (0xAB7E, 0x13AE), (0xAB7F, 0x13AF), (0xAB80, 0x13B0), (0xAB81, 0x13B1), (0xAB82, 0x13B2), (0xAB83, 0x13B3), (0xAB84, 0x13B4), (0xAB85, 0x13B5),
    (0xAB86, 0x13B6), (0xAB87, 0x13B7), (0xAB88, 0x13B8), (0xAB89, 0x13B9), (0xAB8A, 0x13BA), (0xAB8B, 0x13BB), (0xAB8C, 0x13BC), (0xAB8D, 0x13BD),
    (0xAB8E, 0x13BE), (0xAB8F, 0x13BF), (0xAB90, 0x13C0), (0xAB91, 0x13C1), (0xAB92, 0x13C2), (0xAB93, 0x13C3), (0xAB94, 0x13C4), (0xAB95, 0x13C5),
    (0xAB96, 0x13C6), (0xAB97, 0x13C7), (0xAB98, 0x13C8), (0xAB99, 0x13C9), (0xAB9A, 0x13CA), (0xAB9B, 0x13CB), (0xAB9C, 0x13CC), (0xAB9D, 0x13CD),
    (0xAB9E, 0x13CE), (0xAB9F, 0x13CF), (0xABA0, 0x13D0), (0xABA1, 0x13D1), (0xABA2, 0x13D2), (0xABA3, 0x13D3), (0xABA4, 0x13D4), (0xABA5, 0x13D5),
    (0xABA6, 0x13D6), (0xABA7, 0x13D7), (0xABA8, 0x13D8), (0xABA9, 0x13D9), (0xABAA, 0x13DA), (0xABAB, 0x13DB), (0xABAC, 0x13DC), (0xABAD, 0x13DD),
    (0xABAE, 0x13DE), (0xABAF, 0x13DF), (0xABB0, 0x13E0), (0xABB1, 0x13E1), (0xABB2, 0x13E2), (0xABB3, 0x13E3), (0xABB4, 0x13E4), (0xABB5, 0x13E5),
    (0xABB6, 0x13E6), (0xABB7, 0x13E7), (0xABB8, 0x13E8), (0xABB9, 0x13E9), (0xABBA, 0x13EA), (0xABBB, 0x13EB), (0xABBC, 0x13EC), (0xABBD, 0x13ED),
    (0xABBE, 0x13EE), (0xABBF, 0x13EF), (0xFB05, 0xFB06), (0xFF21, 0xFF41), (0xFF22, 0xFF42), (0xFF23, 0xFF43), (0xFF24, 0xFF44), (0xFF25, 0xFF45),
    (0xFF26, 0xFF46), (0xFF27, 0xFF47), (0xFF28, 0xFF48), (0xFF29, 0xFF49), (0xFF2A, 0xFF4A), (0xFF2B, 0xFF4B), (0xFF2C, 0xFF4C), (0xFF2D, 0xFF4D),
    (0xFF2E, 0xFF4E), (0xFF2F, 0xFF4F), (0xFF30, 0xFF50), (0xFF31, 0xFF51), (0xFF32, 0xFF52), (0xFF33, 0xFF53), (0xFF34, 0xFF54), (0xFF35, 0xFF55),
    (0xFF36, 0xFF56), (0xFF37, 0xFF57), (0xFF38, 0xFF58), (0xFF39, 0xFF59), (0xFF3A, 0xFF5A), (0x10400, 0x10428), (0x10401, 0x10429), (0x10402, 0x1042A),
    (0x10403, 0x1042B), (0x10404, 0x1042C), (0x10405, 0x1042D), (0x10406, 0x1042E), (0x10407, 0x1042F), (0x10408, 0x10430), (0x10409, 0x10431), (0x1040A, 0x10432),
    (0x1040B, 0x10433), (0x1040C, 0x10434), (0x1040D, 0x10435), (0x1040E, 0x10436), (0x1040F, 0x10437), (0x10410, 0x10438), (0x10411, 0x10439), (0x10412, 0x1043A),
    (0x10413, 0x1043B), (0x10414, 0x1043C), (0x10415, 0x1043D), (0x10416, 0x1043E), (0x10417, 0x1043F), (0x10418, 0x10440), (0x10419, 0x10441), (0x1041A, 0x10442),
    (0x1041B, 0x10443), (0x1041C, 0x10444), (0x1041D, 0x10445), (0x1041E, 0x10446), (0x1041F, 0x10447), (0x10420, 0x10448), (0x10421, 0x10449), (0x10422, 0x1044A),
    (0x10423, 0x1044B), (0x10424, 0x1044C), (0x10425, 0x1044D), (0x10426, 0x1044E), (0x10427, 0x1044F), (0x104B0, 0x104D8), (0x104B1, 0x104D9), (0x104B2, 0x104DA),
    (0x104B3, 0x104DB), (0x104B4, 0x104DC), (0x104B5, 0x104DD), (0x104B6, 0x104DE), (0x104B7, 0x104DF), (0x104B8, 0x104E0), (0x104B9, 0x104E1), (0x104BA, 0x104E2),
    (0x104BB, 0x104E3), (0x104BC, 0x104E4), (0x104BD, 0x104E5), (0x104BE, 0x104E6), (0x104BF, 0x104E7), (0x104C0, 0x104E8), (0x104C1, 0x104E9), (0x104C2, 0x104EA),
    (0x104C3, 0x104EB), (0x104C4, 0x104EC), (0x104C5, 0x104ED), (0x104C6, 0x104EE), (0x104C7, 0x104EF), (0x104C8, 0x104F0), (0x104C9, 0x104F1), (0x104CA, 0x104F2),
    (0x104CB, 0x104F3), (0x104CC, 0x104F4), (0x104CD, 0x104F5), (0x104CE, 0x104F6), (0x104CF, 0x104F7), (0x104D0, 0x104F8), (0x104D1, 0x104F9), (0x104D2, 0x104FA),
    (0x104D3, 0x104FB), (0x10570, 0x10597), (0x10571, 0x10598), (0x10572, 0x10599), (0x10573, 0x1059A), (0x10574, 0x1059B), (0x10575, 0x1059C), (0x10576, 0x1059D),
    (0x10577, 0x1059E), (0x10578, 0x1059F), (0x10579, 0x105A0), (0x1057A, 0x105A1), (0x1057C, 0x105A3), (0x1057D, 0x105A4), (0x1057E, 0x105A5), (0x1057F, 0x105A6),
    (0x10580, 0x105A7), (0x10581, 0x105A8), (0x10582, 0x105A9), (0x10583, 0x105AA), (0x10584, 0x105AB), (0x10585, 0x105AC), (0x10586, 0x105AD), (0x10587, 0x105AE),
    (0x10588, 0x105AF), (0x10589, 0x105B0), (0x1058A, 0x105B1), (0x1058C, 0x105B3), (0x1058D, 0x105B4), (0x1058E, 0x105B5), (0x1058F, 0x105B6), (0x10590, 0x105B7),
    (0x10591, 0x105B8), (0x10592, 0x105B9), (0x10594, 0x105BB), (0x10595, 0x105BC), (0x10C80, 0x10CC0), (0x10C81, 0x10CC1), (0x10C82, 0x10CC2), (0x10C83, 0x10CC3),
    (0x10C84, 0x10CC4), (0x10C85, 0x10CC5), (0x10C86, 0x10CC6), (0x10C87, 0x10CC7), (0x10C88, 0x10CC8), (0x10C89, 0x10CC9), (0x10C8A, 0x10CCA), (0x10C8B, 0x10CCB),
    (0x10C8C, 0x10CCC), (0x10C8D, 0x10CCD), (0x10C8E, 0x10CCE), (0x10C8F, 0x10CCF), (0x10C90, 0x10CD0), (0x10C91, 0x10CD1), (0x10C92, 0x10CD2), (0x10C93, 0x10CD3),
    (0x10C94, 0x10CD4), (0x10C95, 0x10CD5), (0x10C96, 0x10CD6), (0x10C97, 0x10CD7), (0x10C98, 0x10CD8), (0x10C99, 0x10CD9), (0x10C9A, 0x10CDA), (0x10C9B, 0x10CDB),
    (0x10C9C, 0x10CDC), (0x10C9D, 0x10CDD), (0x10C9E, 0x10CDE), (0x10C9F, 0x10CDF), (0x10CA0, 0x10CE0), (0x10CA1, 0x10CE1), (0x10CA2, 0x10CE2), (0x10CA3, 0x10CE3),
    (0x10CA4, 0x10CE4), (0x10CA5, 0x10CE5), (0x10CA6, 0x10CE6), (0x10CA7, 0x10CE7), (0x10CA8, 0x10CE8), (0x10CA9, 0x10CE9), (0x10CAA, 0x10CEA), (0x10CAB, 0x10CEB),
    (0x10CAC, 0x10CEC), (0x10CAD, 0x10CED), (0x10CAE, 0x10CEE), (0x10CAF, 0x10CEF), (0x10CB0, 0x10CF0), (0x10CB1, 0x10CF1), (0x10CB2, 0x10CF2), (0x118A0, 0x118C0),
    (0x118A1, 0x118C1), (0x118A2, 0x118C2), (0x118A3, 0x118C3), (0x118A4, 0x118C4), (0x118A5, 0x118C5), (0x118A6, 0x118C6), (0x118A7, 0x118C7), (0x118A8, 0x118C8),
    (0x118A9, 0x118C9), (0x118AA, 0x118CA), (0x118AB, 0x118CB), (0x118AC, 0x118CC), (0x118AD, 0x118CD), (0x118AE, 0x118CE), (0x118AF, 0x118CF), (0x118B0, 0x118D0),
    (0x118B1, 0x118D1), (0x118B2, 0x118D2), (0x118B3, 0x118D3), (0x118B4, 0x118D4), (0x118B5, 0x118D5), (0x118B6, 0x118D6), (0x118B7, 0x118D7), (0x118B8, 0x118D8),
    (0x118B9, 0x118D9), (0x118BA, 0x118DA), (0x118BB, 0x118DB), (0x118BC, 0x118DC), (0x118BD, 0x118DD), (0x118BE, 0x118DE), (0x118BF, 0x118DF), (0x16E40, 0x16E60),
    (0x16E41, 0x16E61), (0x16E42, 0x16E62), (0x16E43, 0x16E63), (0x16E44, 0x16E64), (0x16E45, 0x16E65), (0x16E46, 0x16E66), (0x16E47, 0x16E67), (0x16E48, 0x16E68),
    (0x16E49, 0x16E69), (0x16E4A, 0x16E6A), (0x16E4B, 0x16E6B), (0x16E4C, 0x16E6C), (0x16E4D, 0x16E6D), (0x16E4E, 0x16E6E), (0x16E4F, 0x16E6F), (0x16E50, 0x16E70),
    (0x16E51, 0x16E71), (0x16E52, 0x16E72), (0x16E53, 0x16E73), (0x16E54, 0x16E74), (0x16E55, 0x16E75), (0x16E56, 0x16E76), (0x16E57, 0x16E77), (0x16E58, 0x16E78),
    (0x16E59, 0x16E79), (0x16E5A, 0x16E7A), (0x16E5B, 0x16E7B), (0x16E5C, 0x16E7C), (0x16E5D, 0x16E7D), (0x16E5E, 0x16E7E), (0x16E5F, 0x16E7F), (0x1E900, 0x1E922),
    (0x1E901, 0x1E923), (0x1E902, 0x1E924), (0x1E903, 0x1E925), (0x1E904, 0x1E926), (0x1E905, 0x1E927), (0x1E906, 0x1E928), (0x1E907, 0x1E929), (0x1E908, 0x1E92A),
    (0x1E909, 0x1E92B), (0x1E90A, 0x1E92C), (0x1E90B, 0x1E92D), (0x1E90C, 0x1E92E), (0x1E90D, 0x1E92F), (0x1E90E, 0x1E930), (0x1E90F, 0x1E931), (0x1E910, 0x1E932),
    (0x1E911, 0x1E933), (0x1E912, 0x1E934), (0x1E913, 0x1E935), (0x1E914, 0x1E936), (0x1E915, 0x1E937), (0x1E916, 0x1E938), (0x1E917, 0x1E939), (0x1E918, 0x1E93A),
    (0x1E919, 0x1E93B), (0x1E91A, 0x1E93C), (0x1E91B, 0x1E93D), (0x1E91C, 0x1E93E), (0x1E91D, 0x1E93F), (0x1E91E, 0x1E940), (0x1E91F, 0x1E941), (0x1E920, 0x1E942),
    (0x1E921, 0x1E943),
];

#[cfg(test)]
mod tests {
    use super::*;

    const C: Flags = Flags { case_insensitive: false, multi_line: false, dot_all: false };
    const I: Flags = Flags { case_insensitive: true, multi_line: false, dot_all: false };
    const M: Flags = Flags { case_insensitive: false, multi_line: true, dot_all: false };
    const S: Flags = Flags { case_insensitive: false, multi_line: false, dot_all: true };

    fn chars(s: &str) -> Vec<char> {
        s.chars().collect()
    }
    fn re(p: &str, f: Flags) -> Regex {
        Regex::new(p, f).unwrap_or_else(|e| panic!("{p}: {}", e.message))
    }
    /// Texto do casamento inteiro (ou `None`).
    fn find(p: &str, f: Flags, t: &str) -> Option<String> {
        let t = chars(t);
        re(p, f).find_at(&t, 0).and_then(|m| m.spans[0]).map(|(s, e)| t[s..e].iter().collect())
    }
    fn m(p: &str, t: &str) -> Option<String> {
        find(p, C, t)
    }
    fn yes(p: &str, f: Flags, t: &str) -> bool {
        re(p, f).is_match(&chars(t))
    }
    /// Todos os grupos como texto (`None` = não participou).
    fn groups(p: &str, f: Flags, t: &str) -> Vec<Option<String>> {
        let t = chars(t);
        let c = re(p, f).find_at(&t, 0).expect("casamento");
        c.spans.iter().map(|s| s.map(|(a, b)| t[a..b].iter().collect())).collect()
    }
    fn e(p: &str) -> String {
        Regex::new(p, C).expect_err(p).message
    }
    fn g(v: &[Option<&str>]) -> Vec<Option<String>> {
        v.iter().map(|x| x.map(String::from)).collect()
    }

    #[test]
    fn regex_literals_and_escapes() {
        assert_eq!(m("abc", "xxabcxx").as_deref(), Some("abc"));
        assert_eq!(m("abd", "abc"), None);
        assert_eq!(m(r"a\.b", "a.b axb").as_deref(), Some("a.b"));
        assert_eq!(m(r"a\.b", "axb"), None);
        assert_eq!(m(r"\*\+\?\(\)\[\]\{\}\|\\\^\$", r"*+?()[]{}|\^$").as_deref(), Some(r"*+?()[]{}|\^$"));
        assert_eq!(m(r"\n\r\t\f\v\a", "\n\r\t\x0C\x0B\x07").as_deref(), Some("\n\r\t\x0C\x0B\x07"));
        assert_eq!(m(r"\x41\x{1F600}\x{e9}", "A😀é").as_deref(), Some("A😀é"));
        assert_eq!(m(r"\101\0\12", "A\0\n").as_deref(), Some("A\0\n"));
        assert_eq!(m(r"\_", "_").as_deref(), Some("_"));
        assert_eq!(m(r"\Qa.b*c\E+", "a.b*cc").as_deref(), Some("a.b*cc"));
        assert_eq!(m(r"\Qa.b", "xa.b").as_deref(), Some("a.b"));
        assert_eq!(m(r"x\Q\Ey", "xy").as_deref(), Some("xy"));
        // `{` que não forma repetição é literal
        assert_eq!(m("a{", "a{").as_deref(), Some("a{"));
        assert_eq!(m("a{,2}", "a{,2}").as_deref(), Some("a{,2}"));
        assert_eq!(m("a{1", "a{1").as_deref(), Some("a{1"));
        assert_eq!(m("a{01}", "a{01}").as_deref(), Some("a{01}"));
        assert_eq!(m("]", "]").as_deref(), Some("]"));
        assert_eq!(m("}", "}").as_deref(), Some("}"));
        assert_eq!(m("é", "café").as_deref(), Some("é"));
    }

    #[test]
    fn regex_dot_and_flag_s() {
        assert_eq!(m("a.c", "abc").as_deref(), Some("abc"));
        assert_eq!(m("a.c", "a\nc"), None);
        assert_eq!(find("a.c", S, "a\nc").as_deref(), Some("a\nc"));
        assert_eq!(m("(?s)a.c", "a\nc").as_deref(), Some("a\nc"));
        assert_eq!(find("(?-s)a.c", S, "a\nc"), None);
        assert_eq!(m(".", "😀").as_deref(), Some("😀"));
        // `[^a]` e `\D` casam `\n` mesmo sem `s` (ClassNL do RE2)
        assert_eq!(m("[^a]", "\n").as_deref(), Some("\n"));
        assert_eq!(m(r"\D", "\n").as_deref(), Some("\n"));
    }

    #[test]
    fn regex_char_classes() {
        assert_eq!(m("[xyz]+", "axzyb").as_deref(), Some("xzy"));
        assert_eq!(m("[^xyz]+", "xyabcz").as_deref(), Some("abc"));
        assert_eq!(m("[a-c0-2]+", "zzb1c2d").as_deref(), Some("b1c2"));
        assert_eq!(m("[]a]+", "x]a]").as_deref(), Some("]a]"));
        assert_eq!(m("[^]a]", "]ab").as_deref(), Some("b"));
        assert_eq!(m("[a-]+", "x-a-").as_deref(), Some("-a-"));
        assert_eq!(m("[-a]+", "x-a").as_deref(), Some("-a"));
        assert_eq!(m(r"[\]\\]+", r"x]\").as_deref(), Some(r"]\"));
        assert_eq!(m(r"[\x41-\x43]+", "ABCD").as_deref(), Some("ABC"));
        assert_eq!(m(r"[\d.]+", "v1.25x").as_deref(), Some("1.25"));
        assert_eq!(m(r"[^\d]+", "12ab3").as_deref(), Some("ab"));
        assert_eq!(m(r"[\D]+", "12ab3").as_deref(), Some("ab"));
        assert_eq!(m(r"[^\D]+", "ab12c").as_deref(), Some("12"));
        assert_eq!(m("[[:alpha:]]+", "12abC3").as_deref(), Some("abC"));
        assert_eq!(m("[[:^alpha:]]+", "ab12c").as_deref(), Some("12"));
        assert_eq!(m("[^[:digit:]]+", "12ab3").as_deref(), Some("ab"));
        assert_eq!(m("[[:alpha:][:digit:]_]+", "!a1_!").as_deref(), Some("a1_"));
        // `[:alpha:]` fora de `[...]` é só uma classe de caracteres `[:alph]`
        assert_eq!(m("[:alpha:]", "p").as_deref(), Some("p"));
        // tabela de classes ASCII da doc
        let table: &[(&str, &str, &str)] = &[
            ("alnum", "aZ9", "_ é"),
            ("alpha", "aZ", "9_"),
            ("ascii", "\0\x7F", "é"),
            ("blank", "\t ", "\n"),
            ("cntrl", "\0\x1F\x7F", " "),
            ("digit", "09", "a"),
            ("graph", "!~", " \x7F"),
            ("lower", "az", "A"),
            ("print", " ~", "\x7F"),
            ("punct", "!/:@[`{~", "a0 "),
            ("space", "\t\n\x0B\x0C\r ", "a"),
            ("upper", "AZ", "a"),
            ("word", "a_9", "-"),
            ("xdigit", "0aF", "g"),
        ];
        for (name, inside, outside) in table {
            let r = re(&format!("^[[:{name}:]]$"), C);
            for c in inside.chars() {
                assert!(r.is_match(&[c]), "{name} deveria casar {c:?}");
            }
            for c in outside.chars() {
                assert!(!r.is_match(&[c]), "{name} não deveria casar {c:?}");
            }
        }
    }

    #[test]
    fn regex_perl_classes_are_ascii() {
        assert_eq!(m(r"\d+", "ab123c").as_deref(), Some("123"));
        assert_eq!(m(r"\d", "٣"), None); // dígito árabe-índico: fora de \d (ASCII)
        assert_eq!(m(r"\D+", "12ab3").as_deref(), Some("ab"));
        assert_eq!(m(r"\s+", "a \t\n\x0C\rb").as_deref(), Some(" \t\n\x0C\r"));
        assert_eq!(m(r"\s", "\x0B"), None); // \v não está em \s, só em [[:space:]]
        assert_eq!(m(r"\S+", "  ab  ").as_deref(), Some("ab"));
        assert_eq!(m(r"\w+", "café").as_deref(), Some("caf"));
        assert_eq!(m(r"\W+", "ab-+cd").as_deref(), Some("-+"));
    }

    #[test]
    fn regex_unicode_classes() {
        assert_eq!(m(r"\p{L}", "é").as_deref(), Some("é"));
        assert_eq!(m(r"\pL+", "1café2").as_deref(), Some("café"));
        assert_eq!(m(r"\p{Lu}+", "abÉÇDe").as_deref(), Some("ÉÇD"));
        assert_eq!(m(r"\p{Ll}+", "ABéçdE").as_deref(), Some("éçd"));
        assert_eq!(m(r"\p{Greek}+", "abc αβγ").as_deref(), Some("αβγ"));
        assert_eq!(m(r"\P{Greek}+", "αβxyγ").as_deref(), Some("xy"));
        assert_eq!(m(r"\p{^Greek}+", "αβxyγ").as_deref(), Some("xy"));
        assert_eq!(m(r"\PL+", "ab12c").as_deref(), Some("12"));
        assert_eq!(m(r"\pN+", "x١٢3Ⅻ½y").as_deref(), Some("١٢3Ⅻ½"));
        assert_eq!(m(r"\p{Nd}+", "x١٢3Ⅻ").as_deref(), Some("١٢3"));
        assert_eq!(m(r"\p{Nl}", "xⅫ").as_deref(), Some("Ⅻ"));
        assert_eq!(m(r"\p{No}", "x½").as_deref(), Some("½"));
        assert_eq!(m(r"\p{P}+", "a!?¿b").as_deref(), Some("!?¿"));
        assert_eq!(m(r"\p{S}+", "a$+€b").as_deref(), Some("$+€"));
        assert_eq!(m(r"\p{Sc}", "a$").as_deref(), Some("$"));
        assert_eq!(m(r"\p{Z}+", "a \u{A0}\u{2028}b").as_deref(), Some(" \u{A0}\u{2028}"));
        assert_eq!(m(r"\p{Zs}", "a\u{3000}").as_deref(), Some("\u{3000}"));
        assert_eq!(m(r"\p{Cc}", "a\x01").as_deref(), Some("\x01"));
        assert_eq!(m(r"\p{C}", "a\u{200B}").as_deref(), Some("\u{200B}"));
        assert_eq!(m(r"\p{Lt}", "aǅ").as_deref(), Some("ǅ"));
        assert_eq!(m(r"\p{Lm}", "aʰ").as_deref(), Some("ʰ"));
        assert_eq!(m(r"\p{Lo}", "aא").as_deref(), Some("א"));
        assert_eq!(m(r"\p{M}", "e\u{301}").as_deref(), Some("\u{301}"));
        assert_eq!(m(r"\p{Mn}", "e\u{301}").as_deref(), Some("\u{301}"));
        assert_eq!(m(r"\p{Latin}+", "αcaféβ").as_deref(), Some("café"));
        assert_eq!(m(r"\p{Cyrillic}+", "aпривет").as_deref(), Some("привет"));
        assert_eq!(m(r"\p{Han}+", "a漢字b").as_deref(), Some("漢字"));
        assert_eq!(m(r"\p{Hiragana}+", "aひらがな").as_deref(), Some("ひらがな"));
        assert_eq!(m(r"\p{Katakana}+", "aカタカナ").as_deref(), Some("カタカナ"));
        assert_eq!(m(r"\p{Arabic}+", "aعربي").as_deref(), Some("عربي"));
        assert_eq!(m(r"\p{Hebrew}+", "aעברית").as_deref(), Some("עברית"));
        assert_eq!(m(r"\p{Thai}+", "aไทย").as_deref(), Some("ไทย"));
        assert_eq!(m(r"\p{Hangul}+", "a한국어").as_deref(), Some("한국어"));
        assert_eq!(m(r"\p{Devanagari}+", "aहिन्दी").as_deref(), Some("हिन्दी"));
        assert_eq!(m(r"\p{Common}+", "a1 !b").as_deref(), Some("1 !"));
        assert_eq!(m(r"\p{Any}+", "a\nb").as_deref(), Some("a\nb"));
        assert_eq!(m(r"[\p{Greek}\d]+", "xα1β2y").as_deref(), Some("α1β2"));
        assert_eq!(m(r"[^\p{L}]+", "ab12c").as_deref(), Some("12"));
        assert_eq!(e(r"\p{Klingon}"), r"invalid character class range: \p{Klingon}");
        assert_eq!(e(r"\pX"), r"invalid character class range: \pX");
        assert_eq!(e(r"\p{Cn}"), r"invalid character class range: \p{Cn}");
        assert_eq!(e(r"\p{L"), r"invalid character class range: \p{L");
        assert_eq!(e(r"[\p{Foo}]"), r"invalid character class range: \p{Foo}");
    }

    #[test]
    fn regex_case_insensitive() {
        assert!(yes("abc", I, "xABCx"));
        assert!(!yes("abc", C, "xABCx"));
        assert!(yes("é", I, "É"));
        assert!(yes("É", I, "é"));
        assert!(yes("straße", I, "STRAßE"));
        assert!(yes("σ", I, "Σ"));
        assert!(yes("σ", I, "ς")); // sigma final: mesma órbita de dobra no RE2
        assert!(yes("k", I, "\u{212A}")); // KELVIN SIGN
        assert!(yes("[a-c]+", I, "B"));
        assert!(yes("[à-ä]", I, "Ä"));
        assert!(yes(r"\p{Lu}", I, "a")); // RE2: \p{Lu} com i também casa minúsculas
        assert!(!yes(r"\P{Lu}", I, "a"));
        assert!(!yes("[^a]", I, "A"));
        assert!(yes("[[:upper:]]", I, "q"));
        assert!(yes("(?i)abc", C, "ABC"));
        assert!(yes("a(?i)bc", C, "aBC"));
        assert!(!yes("a(?i)bc", C, "ABC"));
        assert!(yes("(?i:a)b", C, "Ab"));
        assert!(!yes("(?i:a)b", C, "AB"));
        assert!(!yes("(?-i)abc", I, "ABC"));
        assert!(yes("(?i)a(?-i)b", C, "Ab"));
        assert!(!yes("(?i)a(?-i)b", C, "AB"));
        assert!(yes(r"\Qa.B\E", I, "A.b"));
        assert_eq!(find("(?i)banana", C, "BaNaNa").as_deref(), Some("BaNaNa"));
    }

    #[test]
    fn regex_anchors_and_multiline() {
        assert_eq!(m("^ab", "ab ab").map(|_| ()), Some(()));
        assert_eq!(m("^b", "ab"), None);
        assert_eq!(m("b$", "ab\n"), None); // `$` é `\z`, não `\Z`
        assert_eq!(m("b$", "ab").as_deref(), Some("b"));
        assert_eq!(m("^$", "").as_deref(), Some(""));
        assert_eq!(m("^b$", "a\nb\nc"), None);
        assert_eq!(find("^b$", M, "a\nb\nc").as_deref(), Some("b"));
        assert_eq!(find("^$", M, "a\n\nb").as_deref(), Some(""));
        assert_eq!(m("(?m)^c", "a\nc").as_deref(), Some("c"));
        assert_eq!(find("(?-m)^c", M, "a\nc"), None);
        assert_eq!(find(r"\Ac", M, "a\nc"), None);
        assert_eq!(find(r"a\z", M, "a\nb"), None);
        assert_eq!(find(r"b\z", M, "a\nb").as_deref(), Some("b"));
        assert_eq!(find(r"^\w$", M, "a\nb").as_deref(), Some("a"));
        // contagem do artigo da SQLAuthority (REGEXP_COUNT 'a'+CHAR(10)+'b'): sem m 0, com m 2
        let t = chars("a\nb");
        assert!(re(r"^\w$", C).find_at(&t, 0).is_none());
        let r = re(r"^\w$", M);
        assert_eq!(r.find_at(&t, 0).and_then(|c| c.spans[0]), Some((0, 1)));
        assert_eq!(r.find_at(&t, 1).and_then(|c| c.spans[0]), Some((2, 3)));
        assert_eq!(find("a.b", S, "a\nb").as_deref(), Some("a\nb"));
        // `^*` é aceito pelo RE2
        assert_eq!(m("^*a", "a").as_deref(), Some("a"));
    }

    #[test]
    fn regex_word_boundary() {
        assert_eq!(m(r"\bfoo\b", "a foo b").as_deref(), Some("foo"));
        assert_eq!(m(r"\bfoo\b", "afoo"), None);
        assert_eq!(m(r"\Boo\B", "foox").as_deref(), Some("oo"));
        assert_eq!(m(r"\b", "").map(|_| ()), None);
        assert_eq!(m(r"\B", "").as_deref(), Some(""));
        // ASCII: `é` não é caractere de palavra
        assert_eq!(m(r"\bcaf\b", "café").as_deref(), Some("caf"));
        assert_eq!(find(r"\b[aeiou]\w*", I, "This is an apple").as_deref(), Some("is"));
        // `find_at` enxerga o caractere anterior ao `start`
        let t = chars("abc def");
        let r = re(r"\b\w", C);
        assert_eq!(r.find_at(&t, 1).and_then(|c| c.spans[0]), Some((4, 5)));
        let r = re("^a", C);
        assert!(r.find_at(&chars("aa"), 1).is_none());
    }

    #[test]
    fn regex_groups() {
        assert_eq!(groups("(a)(b)?(c)", C, "ac"), g(&[Some("ac"), Some("a"), None, Some("c")]));
        assert_eq!(groups("(?P<x>a)(?:b)(c)", C, "abc"), g(&[Some("abc"), Some("a"), Some("c")]));
        assert_eq!(re("(?P<x>a)(?:b)(c)", C).group_count(), 2);
        assert_eq!(re("(?i:a)(?s)(b)", C).group_count(), 1);
        assert_eq!(groups("(?P<nome_1>\\d+)-(?P<café>\\d+)", C, "12-34"), g(&[Some("12-34"), Some("12"), Some("34")]));
        assert_eq!(groups("((a)|b)+", C, "ab"), g(&[Some("ab"), Some("b"), Some("a")]));
        assert_eq!(groups("(a*)+", C, "b"), g(&[Some(""), Some("")]));
        assert_eq!(groups("(a|b)*", C, "ab"), g(&[Some("ab"), Some("b")]));
        assert_eq!(groups("(a)|b", C, "b"), g(&[Some("b"), None]));
        assert_eq!(groups("()", C, "x"), g(&[Some(""), Some("")]));
        assert_eq!(
            groups(r"^(\d{3})-(\d{3})-(\d{4})$", C, "123-456-7890"),
            g(&[Some("123-456-7890"), Some("123"), Some("456"), Some("7890")])
        );
        assert_eq!(groups("@(.+)$", I, "user@contoso.com"), g(&[Some("@contoso.com"), Some("contoso.com")]));
        assert_eq!(groups("#([A-Za-z0-9_]+)", C, "Learning #AzureSQL #AzureSQLDB"), g(&[Some("#AzureSQL"), Some("AzureSQL")]));
    }

    #[test]
    fn regex_leftmost_first_preference() {
        assert_eq!(m("a|ab", "ab").as_deref(), Some("a"));
        assert_eq!(m("ab|a", "ab").as_deref(), Some("ab"));
        assert_eq!(m("a*?", "aaa").as_deref(), Some(""));
        assert_eq!(m("a+?", "aaa").as_deref(), Some("a"));
        assert_eq!(m("a??", "a").as_deref(), Some(""));
        assert_eq!(m("a{2,4}?", "aaaa").as_deref(), Some("aa"));
        assert_eq!(m("a{2,}?", "aaaa").as_deref(), Some("aa"));
        assert_eq!(m("a{2}?", "aaaa").as_deref(), Some("aa"));
        assert_eq!(m("a{2,4}", "aaaaa").as_deref(), Some("aaaa"));
        assert_eq!(groups("(a+?)(a*)", C, "aaa"), g(&[Some("aaa"), Some("a"), Some("aa")]));
        assert_eq!(groups("(a+)(a*)", C, "aaa"), g(&[Some("aaa"), Some("aaa"), Some("")]));
        assert_eq!(groups("(a|ab)(c|bcd)(d*)", C, "abcd"), g(&[Some("abcd"), Some("a"), Some("bcd"), Some("")]));
        assert_eq!(groups("(a*)(a|b)", C, "aab"), g(&[Some("aab"), Some("aa"), Some("b")]));
        assert_eq!(m("x*", "baaac").as_deref(), Some(""));
        assert_eq!(m("a*", "baaac").as_deref(), Some(""));
        assert_eq!(m("t.*?e", "the table").as_deref(), Some("the"));
        assert_eq!(m("t.*e", "the table").as_deref(), Some("the table"));
        assert_eq!(m("a+?b", "xaaab").as_deref(), Some("aaab"));
        // `(?U)` troca guloso/preguiçoso
        assert_eq!(m("(?U)a+", "aaa").as_deref(), Some("a"));
        assert_eq!(m("(?U)a+?", "aaa").as_deref(), Some("aaa"));
        assert_eq!(groups("(a*)*", C, "b"), g(&[Some(""), Some("")]));
        assert_eq!(groups("(a?)*?b", C, "ab"), g(&[Some("ab"), Some("a")]));
    }

    #[test]
    fn regex_counted_repetition() {
        assert_eq!(m("a{3}", "aaaa").as_deref(), Some("aaa"));
        assert_eq!(m("a{3}", "aa"), None);
        assert_eq!(m("a{0}b", "ab").as_deref(), Some("b"));
        assert_eq!(m("(ab){2,}", "abababx").as_deref(), Some("ababab"));
        assert_eq!(m("x{1000}", &"x".repeat(1000)).map(|s| s.len()), Some(1000));
        assert_eq!(m("x{2,1000}", &"x".repeat(1500)).map(|s| s.len()), Some(1000));
        assert_eq!(m("x{1000,}", &"x".repeat(1500)).map(|s| s.len()), Some(1500));
        assert_eq!(e("a{1001}"), "invalid repetition size: {1001}");
        assert_eq!(e("a{1,1001}"), "invalid repetition size: {1,1001}");
        assert_eq!(e("a{1001,}"), "invalid repetition size: {1001,}");
        assert_eq!(e("a{2,1}"), "invalid repetition size: {2,1}");
        assert_eq!(e("((a{100}){100}){100}"), "invalid repetition size: {100}");
        assert_eq!(e("(a{2}){501}"), "invalid repetition size: {501}");
        assert!(Regex::new("(a{2}){500}", C).is_ok());
        assert!(Regex::new("(a*){1000}", C).is_ok());
    }

    #[test]
    fn regex_microsoft_doc_examples() {
        assert!(yes("^A.*Y$", I, "Abby"));
        assert!(!yes("^A.*Y$", C, "Abby"));
        assert!(yes(r"2020-02-\d\d", C, "x 2020-02-29 y"));
        assert!(!yes(r"2020-02-\d\d", C, "2020-02-2x"));
        assert!(yes("[AEIOU]{3,}", I, "Queueing"));
        assert!(!yes("[AEIOU]{3,}", C, "Queueing"));
        let email = r"^[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}$";
        assert!(yes(email, C, "john.doe@contoso.com"));
        assert!(!yes(email, C, "john.doe@contoso"));
        assert!(!yes(email, C, "john doe@contoso.com"));
        assert_eq!(m(r"\d{4}$", "4111111111111111").as_deref(), Some("1111"));
        assert_eq!(find("[^aeiou]{3}", I, "Strength").as_deref(), Some("Str"));
        // REGEXP_COUNT da SQLAuthority: `\w+` em "one two  three" = 3 casamentos
        let t = chars("one two  three");
        let r = re(r"\w+", C);
        let mut n = 0;
        let mut p = 0;
        while let Some(c) = r.find_at(&t, p) {
            let (_, e) = c.spans[0].expect("grupo 0");
            n += 1;
            p = e;
        }
        assert_eq!(n, 3);
    }

    #[test]
    fn regex_empty_matches_and_find_at() {
        let t = chars("baaac");
        let r = re("a*", C);
        assert_eq!(r.find_at(&t, 0).and_then(|c| c.spans[0]), Some((0, 0)));
        assert_eq!(r.find_at(&t, 1).and_then(|c| c.spans[0]), Some((1, 4)));
        assert_eq!(r.find_at(&t, 4).and_then(|c| c.spans[0]), Some((4, 4)));
        assert_eq!(r.find_at(&t, 5).and_then(|c| c.spans[0]), Some((5, 5)));
        assert!(r.find_at(&t, 6).is_none());
        let r = re("", C);
        assert_eq!(r.find_at(&chars(""), 0).and_then(|c| c.spans[0]), Some((0, 0)));
        let r = re("a", C);
        assert_eq!(r.find_at(&chars("abca"), 1).and_then(|c| c.spans[0]), Some((3, 4)));
        assert!(r.find_at(&chars("abca"), 4).is_none());
        let r = re("|b", C);
        assert_eq!(r.find_at(&chars("b"), 0).and_then(|c| c.spans[0]), Some((0, 0)));
    }

    #[test]
    fn regex_pattern_errors() {
        // mensagens do RE2 (`RegexpStatus::Text`) e as citadas em erros 19300 reais do SQL Server
        assert_eq!(e(r"(.)\1"), r"invalid escape sequence: \1");
        assert_eq!(e(r"\b(\w+)\s+\1\b"), r"invalid escape sequence: \1");
        assert_eq!(e(r"\8"), r"invalid escape sequence: \8");
        assert_eq!(e(r"\e"), r"invalid escape sequence: \e");
        assert_eq!(e(r"\Z"), r"invalid escape sequence: \Z");
        assert_eq!(e(r"\cK"), r"invalid escape sequence: \c");
        assert_eq!(e(r"\xZ1"), r"invalid escape sequence: \xZ1");
        assert_eq!(e(r"\x{110000}"), r"invalid escape sequence: \x{110000");
        assert_eq!(e(r"\x{}"), r"invalid escape sequence: \x{}");
        assert_eq!(e(r"\é"), r"invalid escape sequence: \é");
        assert_eq!(e("a\\"), "trailing \\");
        assert_eq!(e("(?=a)"), "invalid perl operator: (?=");
        assert_eq!(e(",(?=(?:[^\"]*\"[^\"]*\")*[^\"]*$)"), "invalid perl operator: (?=");
        assert_eq!(e("(?!a)"), "invalid perl operator: (?!");
        assert_eq!(e(r"(?<=^\pL).+"), "invalid perl operator: (?<");
        assert_eq!(e("(?<!a)b"), "invalid perl operator: (?<");
        // o RE2 do SQL Server é anterior ao `(?<name>` (o erro de `(?<=` acima prova isso)
        assert_eq!(e("(?<n>a)"), "invalid perl operator: (?<");
        assert_eq!(e("(?>a)"), "invalid perl operator: (?>");
        assert_eq!(e("(?#c)"), "invalid perl operator: (?#");
        assert_eq!(e("(?i"), "invalid perl operator: (?i");
        assert_eq!(e("(?-)"), "invalid perl operator: (?-)");
        assert_eq!(e("(?i-)"), "invalid perl operator: (?i-)");
        assert_eq!(e("(?P<n>a"), "missing ): (?P<n>a");
        assert_eq!(e("(?P<n"), "invalid named capture group: (?P<n");
        assert_eq!(e("(?P<a-b>x)"), "invalid named capture group: (?P<a-b>");
        assert_eq!(e("(?P<>x)"), "invalid named capture group: (?P<>");
        assert_eq!(e("*"), "no argument for repetition operator: *");
        assert_eq!(e("a|*"), "no argument for repetition operator: *");
        assert_eq!(e("(+a)"), "no argument for repetition operator: +");
        assert_eq!(e("??"), "no argument for repetition operator: ??");
        assert_eq!(e("{2}"), "no argument for repetition operator: {2}");
        assert_eq!(e("a**"), "bad repetition operator: **");
        assert_eq!(e("a*+"), "bad repetition operator: *+");
        assert_eq!(e("a++"), "bad repetition operator: ++");
        assert_eq!(e("a{2}{3}"), "bad repetition operator: {2}{3}");
        assert_eq!(e("a*??"), "bad repetition operator: *??");
        assert_eq!(e("(a"), "missing ): (a");
        assert_eq!(e("((a)"), "missing ): ((a)");
        assert_eq!(e("a)"), "unexpected ): a)");
        assert_eq!(e(")"), "unexpected ): )");
        assert_eq!(e("[a"), "missing ]: [a");
        assert_eq!(e("["), "missing ]: [");
        assert_eq!(e("[]"), "missing ]: []");
        assert_eq!(e("[^]"), "missing ]: [^]");
        assert_eq!(e("[z-a]"), "invalid character class range: z-a");
        assert_eq!(e("[@-&]"), "invalid character class range: @-&");
        // com PerlX (padrão do RE2) `-` solto no meio da classe é literal
        assert_eq!(m("[a-b-c]+", "x-cb").as_deref(), Some("-cb"));
        assert_eq!(e("[[:foo:]]"), "invalid character class range: [:foo:]");
        assert_eq!(e(r"[\1]"), r"invalid escape sequence: \1");
        assert_eq!(e("a{1001}"), "invalid repetition size: {1001}");
    }

    #[test]
    fn regex_size_limits() {
        // padrão de 8000 caracteres (limite da função T-SQL)
        let p = "[a-z0-9]".repeat(1000);
        assert_eq!(p.chars().count(), 8000);
        let r = re(&p, C);
        assert!(r.is_match(&chars(&"a1".repeat(500))));
        let p = format!("({})", "a|".repeat(3999));
        assert!(Regex::new(&p, C).is_ok());
        // programa grande demais: erro, não estouro de memória
        let big = "[a-z]{1000}".repeat(400);
        assert_eq!(Regex::new(&big, C).expect_err("grande").message, "pattern too large - compile failed");
        // aninhamento profundo: aceita até o limite, recusa acima
        let deep = format!("{}a{}", "(".repeat(MAX_DEPTH), ")".repeat(MAX_DEPTH));
        assert_eq!(re(&deep, C).group_count(), MAX_DEPTH);
        let deeper = format!("{}a{}", "(".repeat(MAX_DEPTH + 1), ")".repeat(MAX_DEPTH + 1));
        assert!(Regex::new(&deeper, C).is_err());
    }

    #[test]
    fn regex_linear_time() {
        let start = std::time::Instant::now();
        let text: Vec<char> = "a".repeat(200_000).chars().collect();
        assert!(re("(a*)*b", C).find_at(&text, 0).is_none());
        assert!(re("(a|aa)+$", C).is_match(&text));
        assert!(re("(x+x+)+y", C).find_at(&text, 0).is_none());
        assert!(!re("(a?){50}a{50}c", C).is_match(&text[..1000]));
        assert!(start.elapsed() < std::time::Duration::from_secs(2), "{:?}", start.elapsed());
    }

    /// Caso 1 do Neo: `branches` ramos `(a{1000})` (o real tem 200) sobre 2000 `a`.
    fn neo_case1(branches: usize) -> (Regex, Vec<char>) {
        (re(&format!("{}(a{{1000}})b", "(a{1000})|".repeat(branches - 1)), C), chars(&"a".repeat(2000)))
    }
    /// Caso 2 do Neo: 2000 ramos `(a)` sobre `len` letras `b` (o real tem 20000).
    fn neo_case2(len: usize) -> (Regex, Vec<char>) {
        (re(&format!("{}(a)", "(a)|".repeat(1999)), C), chars(&"b".repeat(len)))
    }
    fn mem(bytes: usize) -> Limits {
        Limits { bytes, ..LIMITS }
    }
    fn all(r: &Regex) -> Vec<usize> {
        (1..=r.group_count()).collect()
    }

    /// Casamentos sucessivos como o REGEXP_COUNT faz.
    fn count_all(r: &Regex, t: &[char]) -> Result<usize, MatchError> {
        let (mut n, mut p, mut last) = (0, 0, None);
        while p <= t.len() {
            let Some(c) = r.try_find_at(t, p, &|| false)? else { break };
            let (s, e) = c.spans[0].expect("grupo 0");
            if s == e && last == Some(s) {
                p = s + 1;
                continue;
            }
            n += 1;
            p = e;
            last = Some(e);
        }
        Ok(n)
    }

    /// Medição dos 3 casos do Neo: `cargo test --release -p cassql-funcs --lib regex_bench -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn regex_bench_neo_cases() {
        let t = std::time::Instant::now();
        let (r, x) = neo_case1(200);
        let r1 = r.try_is_match(&x, &|| false);
        eprintln!("caso1 is_match {:?} {r1:?}", t.elapsed());
        let t = std::time::Instant::now();
        let r1f = r.try_find_at(&x, 0, &|| false).map(|c| c.is_some());
        eprintln!("caso1 find_at {:?} {r1f:?}", t.elapsed());
        let mut vm = Vm::new(&r, &x, &|| false, LIMITS);
        let _ = vm.find(0, &all(&r));
        eprintln!("caso1 trabalho find_at = {}", vm.x.work);
        let (r2, x2) = neo_case2(20_000);
        let mut vm = Vm::new(&r2, &x2, &|| false, LIMITS);
        let t = std::time::Instant::now();
        let _ = vm.run(0, 0, None);
        eprintln!("caso2 trabalho is_match = {} em {:?}", vm.x.work, t.elapsed());
        let t = std::time::Instant::now();
        let (r, x) = neo_case2(20_000);
        let r2 = r.try_is_match(&x, &|| false);
        eprintln!("caso2 {:?} {r2:?}", t.elapsed());
        let t = std::time::Instant::now();
        let r3 = count_all(&re("(?s).*b|a", C), &chars(&"a".repeat(20000)));
        eprintln!("caso3 {:?} {r3:?}", t.elapsed());
        // rodada 2 (padrões do `neo\probe gen`)
        for (nome, p, n) in [
            ("negfold2000", format!("(?i)(?:[^{}]){{1000}}Z", "d-f".repeat(2600)), 2000),
            ("negfold4000", format!("(?i)(?:[^{}]){{1000}}Z", "d-f".repeat(2600)), 4000),
            ("neg2000", format!("(?:[^{}]){{1000}}Z", "d-f".repeat(2600)), 2000),
        ] {
            let r = re(&p, C);
            let t = std::time::Instant::now();
            let v = r.try_is_match(&chars(&"b".repeat(n)), &|| false);
            eprintln!("{nome} {:?} {v:?}", t.elapsed());
        }
        let r = re(&format!("(?:{}(a))+", "(a)|".repeat(1990)), C);
        let x = chars(&"a".repeat(20000));
        let t = std::time::Instant::now();
        let v = r.try_find_at_groups(&x, 0, &[1991], &|| false).map(|c| c.map(|c| c.spans[1991]));
        eprintln!("grpstar try_find_at_groups(&[1991]) {:?} {v:?}", t.elapsed());
        let t = std::time::Instant::now();
        let v = r.try_find_at(&x, 0, &|| false).map(|c| c.map(|c| c.spans[1991]));
        eprintln!("grpstar try_find_at (todos) {:?} {v:?}", t.elapsed());
    }

    #[test]
    fn regex_neo_case1_many_big_groups() {
        // o real (200 ramos, padrão de 2000 chars) está no bench release; aqui 20 ramos para caber no debug
        let (r, x) = neo_case1(20);
        assert_eq!(r.group_count(), 20);
        assert_eq!(r.try_is_match(&x, &|| false), Ok(true));
        let c = r.try_find_at(&x, 0, &|| false).expect("sem erro").expect("casa");
        assert_eq!(c.spans[0], Some((0, 1000)));
        assert_eq!(c.spans[1], Some((0, 1000)));
        assert!(c.spans[2..].iter().all(Option::is_none));
    }

    #[test]
    fn regex_neo_case2_wide_alternation() {
        let (r, x) = neo_case2(2_000);
        assert_eq!(r.try_is_match(&x, &|| false), Ok(false));
        assert_eq!(r.try_find_at(&x, 0, &|| false), Ok(None));
        let mut y = x.clone();
        y[1_500] = 'a';
        let c = r.try_find_at(&y, 0, &|| false).expect("sem erro").expect("casa");
        assert_eq!((c.spans[0], c.spans[1], c.spans[2]), (Some((1_500, 1_501)), Some((1_500, 1_501)), None));
    }

    #[test]
    fn regex_neo_case3_rescans_rest_of_text() {
        // `(?s).*b|a` sem `b`: cada casamento varre o resto do texto (quadrático também no RE2); 20000 no bench
        assert_eq!(count_all(&re("(?s).*b|a", C), &chars(&"a".repeat(1000))), Ok(1000));
        assert_eq!(count_all(&re("(?s).*b|a", C), &chars("aab")), Ok(1));
        assert_eq!(count_all(&re("", C), &chars("abc")), Ok(4));
    }

    #[test]
    fn regex_out_of_memory_is_an_error_not_an_abort() {
        // 1000 grupos x 2002 slots: cada thread que consome copia 8 KB de capturas; com teto de 1 MiB estoura
        let p = format!("{}(a)", "(a)|".repeat(999));
        let r = re(&p, C);
        let x = chars(&"a".repeat(10));
        assert_eq!(r.find_limited(&x, 0, &all(&r), &|| false, mem(1 << 20)), Err(MatchError::OutOfMemory));
        // a mesma busca cabe no teto real, pedindo só 1 grupo cabe no teto pequeno, e o `is_match` também
        assert_eq!(r.find_limited(&x, 0, &all(&r), &|| false, LIMITS).map(|c| c.and_then(|c| c.spans[1])), Ok(Some((0, 1))));
        assert_eq!(r.find_limited(&x, 0, &[1], &|| false, mem(1 << 20)).map(|c| c.and_then(|c| c.spans[1])), Ok(Some((0, 1))));
        assert_eq!(r.is_match_limited(&x, &|| false, mem(1 << 20)), Ok(true));
        // teto menor que as próprias listas de threads
        assert_eq!(re("a*b", C).is_match_limited(&x, &|| false, mem(16)), Err(MatchError::OutOfMemory));
        // depois do erro o `Regex` continua utilizável
        assert_eq!(r.try_is_match(&chars("zzz"), &|| false), Ok(false));
    }

    #[test]
    fn regex_is_match_keeps_no_captures() {
        let (r, x) = neo_case1(20);
        let mut vm = Vm::new(&r, &x, &|| false, LIMITS);
        assert_eq!(vm.run(0, 0, None), Ok(true));
        assert!(vm.s.clist.caps.capacity() == 0 && vm.s.nlist.caps.capacity() == 0 && vm.s.caps.is_empty());
        assert!(vm.s.best.is_empty());
        // e cabe num teto em que só as listas de threads (≈20 mil pcs) cabem
        assert_eq!(r.is_match_limited(&x, &|| false, mem(1 << 20)), Ok(true));
        // com capturas (2ª passada ancorada, como `try_find_at`) o mesmo texto guarda slots: contraste
        let mut vm = Vm::new(&r, &x, &|| false, LIMITS);
        vm.set_map(&all(&r));
        assert_eq!(vm.run(2 * 21, 0, Some(1000)), Ok(true));
        assert_eq!(vm.s.best.len(), 2 * 21);
        assert!(vm.s.clist.caps.capacity() + vm.s.nlist.caps.capacity() >= 20 * 2 * 21);
        // todas as capturas SEM ancorar (≈20 mil threads × 42 slots) não cabem em 2 MiB; `try_find_at` cabe
        // porque acha o grupo 0 antes, com 2 slots, e só então roda as capturas ancoradas
        let mut vm = Vm::new(&r, &x, &|| false, mem(2 << 20));
        vm.set_map(&all(&r));
        assert_eq!(vm.run(2 * 21, 0, None), Err(MatchError::OutOfMemory));
        assert_eq!(r.find_limited(&x, 0, &all(&r), &|| false, mem(2 << 20)).map(|c| c.and_then(|c| c.spans[1])), Ok(Some((0, 1000))));
    }

    /// Gerador determinístico (LCG) para os testes de equivalência.
    struct Lcg(u64);
    impl Lcg {
        fn next(&mut self, n: u64) -> u64 {
            self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (self.0 >> 33) % n
        }
    }

    #[test]
    fn regex_class_ranges_equal_reference() {
        // ~200 classes aleatórias × ~2000 caracteres: a classe compilada (intervalos) responde igual à antiga
        let mut g = Lcg(0x5EED);
        let named = ["L", "Lu", "Ll", "Lt", "N", "Nd", "P", "S", "Z", "C", "Greek", "Latin", "Cyrillic", "Han", "Any"];
        let cp = |g: &mut Lcg| -> char {
            let r = match g.next(6) {
                0 => g.next(128) as u32,
                1 => 0x80 + g.next(0x780) as u32,
                2 => 0x1E00 + g.next(0x300) as u32,
                3 => 0x2100 + g.next(0x200) as u32,
                4 => 0x10000 + g.next(0x10000) as u32,
                _ => g.next(0x110000) as u32,
            };
            char::from_u32(r).unwrap_or('\u{FFFD}')
        };
        let mut sample: Vec<char> = "aAkKsSßẞσςΣ\u{212A}\u{17F}\nıİǅǄǆ\u{10400}\u{10428}\u{D7FF}\u{E000}\u{10FFFF}".chars().collect();
        while sample.len() < 2000 {
            sample.push(cp(&mut g));
        }
        let mut diffs = 0;
        for k in 0..200 {
            let mut items = Vec::new();
            for _ in 0..1 + g.next(6) {
                items.push(match g.next(5) {
                    0 | 1 => {
                        let (a, b) = (cp(&mut g), cp(&mut g));
                        if g.next(2) == 0 { Item::Range(a.min(b), a.max(b)) } else { Item::Range(a, a) }
                    }
                    2 => Item::Set(unicode_set(named[g.next(named.len() as u64) as usize]).expect("nome"), g.next(2) == 0),
                    3 => Item::Set(perl_class(['d', 's', 'w', 'D', 'S', 'W'][g.next(6) as usize]).expect("perl").0, g.next(2) == 0),
                    _ => Item::Set(Set::Ascii(posix_class(["alpha", "upper", "lower", "space", "punct"][g.next(5) as usize]).expect("posix")), g.next(2) == 0),
                });
            }
            let spec = ClassSpec { items, negated: g.next(2) == 0, fold: k % 2 == 0 };
            let cls = spec.compile();
            for &c in &sample {
                if cls.matches(c) != spec.matches_ref(c) {
                    diffs += 1;
                    assert!(diffs < 5, "{spec:?} {c:?} nova={} antiga={}", cls.matches(c), spec.matches_ref(c));
                }
            }
        }
        assert_eq!(diffs, 0);
    }

    #[test]
    fn regex_two_passes_equal_one_pass_random() {
        // Equivalente reduzido do `neo\probe semeq` (97 583 buscas lá): 2 passadas == 1 passada com todas as
        // capturas, e pedir só alguns grupos dá os mesmos spans para esses grupos.
        let mut g = Lcg(0x9E37_79B9_7F4A_7C15);
        let atoms = ["a", "b", ".", "[ab]", "[^a]", "\\b", "^", "$", "(a)", "(b)", "(a|b)", "(a*)", "(ab|a)", "(|a)", "x", "(?:a|ab)", "(a?)", "(\\w+)", "(.)"];
        let quants = ["", "", "", "*", "+", "?", "*?", "+?", "??", "{0,2}", "{1,3}?"];
        let (mut total, mut diff) = (0, 0);
        for _ in 0..1500 {
            let mut p = String::new();
            for _ in 0..1 + g.next(5) {
                if g.next(6) == 0 {
                    p.push('(');
                    for _ in 0..1 + g.next(3) {
                        p.push_str(atoms[g.next(atoms.len() as u64) as usize]);
                        p.push_str(quants[g.next(quants.len() as u64) as usize]);
                    }
                    p.push_str(if g.next(2) == 0 { "|" } else { "" });
                    p.push_str(atoms[g.next(atoms.len() as u64) as usize]);
                    p.push(')');
                } else {
                    p.push_str(atoms[g.next(atoms.len() as u64) as usize]);
                }
                p.push_str(quants[g.next(quants.len() as u64) as usize]);
            }
            let fl = Flags { case_insensitive: g.next(4) == 0, multi_line: g.next(3) == 0, dot_all: g.next(3) == 0 };
            let Ok(r) = Regex::new(&p, fl) else { continue };
            for _ in 0..4 {
                let t: Vec<char> = (0..g.next(12)).map(|_| ['a', 'b', 'A', ' ', '\n', 'x'][g.next(6) as usize]).collect();
                for st in 0..=t.len() {
                    total += 1;
                    let two = r.find_at(&t, st).map(|c| c.spans);
                    let mut vm = Vm::new(&r, &t, &|| false, LIMITS);
                    vm.set_map(&all(&r));
                    let one = vm.run(2 * (r.groups + 1), st, None).expect("sem erro").then(|| {
                        vm.s.best.chunks(2).map(|q| (q[0] != UNSET && q[1] != UNSET).then_some((q[0] as usize, q[1] as usize))).collect::<Vec<_>>()
                    });
                    let some = r.groups.max(1);
                    let pick = [some, 1 + (st % some)];
                    let part = r.try_find_at_groups(&t, st, &pick, &|| false).expect("sem erro").map(|c| c.spans);
                    let part_ok = match (&two, &part) {
                        (Some(a), Some(b)) => {
                            b.len() == a.len() && b.iter().enumerate().all(|(i, s)| if i == 0 || pick.contains(&i) { *s == a[i] } else { s.is_none() })
                        }
                        (None, None) => true,
                        _ => false,
                    };
                    if two != one || !part_ok {
                        diff += 1;
                        assert!(diff < 5, "/{p}/ {fl:?} {t:?} st={st}: 2p={two:?} 1p={one:?} parcial={part:?}");
                    }
                }
            }
        }
        assert!(total > 30_000, "{total}");
        assert_eq!(diff, 0);
    }

    #[test]
    fn regex_requested_groups_only() {
        let r = re("(a)(b)?(c)", C);
        let t = chars("xac");
        assert_eq!(r.try_find_at_groups(&t, 0, &[3], &|| false), Ok(Some(Captures { spans: vec![Some((1, 3)), None, None, Some((2, 3))] })));
        assert_eq!(r.try_find_at_groups(&t, 0, &[], &|| false), Ok(Some(Captures { spans: vec![Some((1, 3)), None, None, None] })));
        // fora do intervalo e repetidos são ignorados
        assert_eq!(r.try_find_at_groups(&t, 0, &[9, 0, 1, 1], &|| false).map(|c| c.map(|c| c.spans)), Ok(Some(vec![Some((1, 3)), Some((1, 2)), None, None])));
        assert_eq!(r.try_find_at_groups(&chars("zz"), 0, &[1], &|| false), Ok(None));
    }

    #[test]
    fn regex_work_limit_is_an_error() {
        let lim = Limits { work: 1_000_000, ..LIMITS };
        let (r, x) = neo_case2(2_000);
        let mut vm = Vm::new(&r, &x, &|| false, lim);
        assert_eq!(vm.run(0, 0, None), Err(MatchError::TooComplex));
        assert!(vm.x.too_complex);
        assert_eq!(r.find_limited(&x, 0, &[1], &|| false, lim), Err(MatchError::TooComplex));
        // abaixo do teto a mesma busca termina; e um padrão simples passa folgado
        assert_eq!(r.is_match_limited(&x[..100], &|| false, lim), Ok(false));
        assert_eq!(re("a+", C).is_match_limited(&chars(&"a".repeat(100_000)), &|| false, lim), Ok(true));
    }

    /// Mede o tempo de `f` (melhor de 3, para tirar ruído de agendamento).
    fn best_of(f: &dyn Fn()) -> std::time::Duration {
        (0..3)
            .map(|_| {
                let t = std::time::Instant::now();
                f();
                t.elapsed()
            })
            .min()
            .expect("3 medições")
    }

    #[test]
    fn regex_big_negated_folded_class_is_linear() {
        // `neo\probe gen negfold`: classe negada com 2600 intervalos e `i` repetida 1000x. O custo por caractere
        // não pode depender do número de itens: classe de 2600 itens ≈ classe de 1 item.
        let x = chars(&"b".repeat(300));
        let big = re(&format!("(?i)(?:[^{}]){{100}}Z", "d-f".repeat(2600)), C);
        let small = re("(?i)(?:[^d-f]){100}Z", C);
        let x2 = chars(&"b".repeat(600));
        let folga = std::time::Duration::from_millis(5);
        // Tempo de parede: com a máquina carregada (testes em paralelo, outros processos) uma rodada isolada estoura a folga (já
        // medido: 300 = 3,3 ms e 600 = 20 ms). O defeito procurado, custo por caractere proporcional ao número de itens da
        // classe, estoura em TODAS as rodadas; por isso basta uma das 5 respeitar as duas razões.
        let mut medidas = String::new();
        let ok = (0..5).any(|_| {
            let tb = best_of(&|| assert!(!big.is_match(&x)));
            let ts = best_of(&|| assert!(!small.is_match(&x)));
            // ~linear no texto: 2x texto ≈ 2x tempo (folga para ruído)
            let t2 = best_of(&|| assert!(!big.is_match(&x2)));
            medidas = format!("grande {tb:?} pequena {ts:?}; 300 {tb:?} 600 {t2:?}");
            tb < ts * 4 + folga && t2 < tb * 4 + folga
        });
        assert!(ok, "{medidas}");
    }

    #[test]
    fn regex_one_group_of_thousands_is_cheap() {
        // `neo\probe gen grpstar` reduzido: pedir só o último grupo custa como pedir nenhum, não como todos
        let r = re(&format!("(?:{}(a))+", "(a)|".repeat(300)), C);
        let x = chars(&"a".repeat(300));
        let last = r.group_count();
        let c = r.try_find_at_groups(&x, 0, &[last], &|| false).expect("sem erro").expect("casa");
        assert_eq!((c.spans[0], c.spans[last], c.spans[1]), (Some((0, 300)), None, None));
        assert_eq!(r.find_at(&x, 0).map(|c| (c.spans[1], c.spans[last])), Some((Some((299, 300)), None)));
        // trabalho (transições + slots copiados) contado pela VM, determinístico
        let work = |groups: &[usize]| {
            let mut vm = Vm::new(&r, &x, &|| false, LIMITS);
            assert!(vm.find(0, groups).expect("sem erro").is_some());
            vm.x.work
        };
        let (w0, w1, wa) = (work(&[]), work(&[last]), work(&all(&r)));
        assert!(w1 < w0 * 3, "1 grupo {w1} nenhum {w0}");
        assert!(wa > w1 * 20, "todos {wa} 1 grupo {w1}");
    }

    #[test]
    fn regex_cancel_stops_quickly() {
        use std::cell::Cell;
        let calls = Cell::new(0u32);
        let cancel = || {
            calls.set(calls.get() + 1);
            calls.get() > 50
        };
        let text = chars(&"a".repeat(2_000_000));
        let t = std::time::Instant::now();
        assert_eq!(re("(a|aa)+$", C).try_is_match(&text, &cancel), Err(MatchError::Canceled));
        assert!(t.elapsed() < std::time::Duration::from_millis(100), "{:?}", t.elapsed());
        // casos 1 e 2 do Neo em tamanho real, interrompidos em < 100 ms (cada passo do caso 1 chega a 200 mil
        // threads; o corte também acontece dentro de `add`, a cada 4096 transições)
        let (r, x) = neo_case1(200);
        calls.set(0);
        let t = std::time::Instant::now();
        assert_eq!(r.try_is_match(&x, &cancel), Err(MatchError::Canceled));
        assert!(t.elapsed() < std::time::Duration::from_millis(100), "{:?}", t.elapsed());
        let (r, x) = neo_case2(20_000);
        calls.set(0);
        let t = std::time::Instant::now();
        assert_eq!(r.try_find_at(&x, 0, &cancel), Err(MatchError::Canceled));
        assert!(t.elapsed() < std::time::Duration::from_millis(100), "{:?}", t.elapsed());
        assert!(calls.get() <= 52);
        // cancelamento já pedido: nem começa
        assert_eq!(re("a", C).try_find_at(&chars("a"), 0, &|| true), Err(MatchError::Canceled));
    }

    #[test]
    fn regex_scratch_is_reused_between_searches() {
        let r = re("(a)|b", C);
        let x = chars("xxa");
        assert!(r.find_at(&x, 0).is_some());
        assert!(r.pool.lock().expect("pool").is_some());
        // a busca seguinte reaproveita o `sparse` sujo e continua correta
        assert_eq!(r.find_at(&chars("b"), 0).map(|c| c.spans), Some(vec![Some((0, 1)), None]));
        assert_eq!(r.clone().find_at(&x, 0).map(|c| c.spans), Some(vec![Some((2, 3)), Some((2, 3))]));
    }

    #[test]
    fn regex_unicode_tables_are_sane() {
        assert_eq!(GC_NAMES[gc_index('A')], "Lu");
        assert_eq!(GC_NAMES[gc_index('é')], "Ll");
        assert_eq!(GC_NAMES[gc_index('\u{10FFFF}')], "Cn");
        assert_eq!(GC_NAMES[gc_index('\u{E000}')], "Co");
        assert_eq!(SCRIPT_NAMES[script_index('α')], "Greek");
        assert_eq!(SCRIPT_NAMES[script_index('漢')], "Han");
        assert_eq!(SCRIPT_NAMES[script_index('\u{E000}')], "Unknown");
        assert!(FOLD.windows(2).all(|w| w[0].0 < w[1].0));
        // conferência com a biblioteca padrão: toda letra minúscula/maiúscula de `char` está em L
        for c in ['a', 'Z', 'ß', 'Ω', 'ж', 'ǅ'] {
            assert!(unicode_set("L").is_some_and(|s| s.contains(c)) && c.is_alphabetic());
        }
    }
}
