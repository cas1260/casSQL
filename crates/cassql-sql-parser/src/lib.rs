pub mod ast;
pub mod availability;
mod broker;
mod clr;
mod ledger;
mod query_store;
pub mod expr;

pub use ast::*;

use cassql_core::{CasError, CasResult};
use cassql_sql_lexer::{split_batches_with_lines, tokenize_spanned, Span, SpannedToken, Token};

type InlineIndexSpec = (
    String,
    Option<bool>,
    Vec<OrderByExpr>,
    Vec<String>,
    Option<Expr>,
);

pub struct Parser {
    toks: Vec<SpannedToken>,
    pos: usize,
    // PAR: guarda de recursão (nesting de parênteses/subconsultas/BEGIN/NOT/unário) e de cadeias
    // left-assoc (a+b+c..., OR, AND). Estourar vira erro 191/8631 em vez de stack overflow.
    depth: usize,
    max_depth: usize,
    max_chain: usize,
    in_subquery: bool,
    in_output: bool,
    temp_object_seen: bool,
    sequence_seen: bool,
    // PAR: texto-fonte (chars) para citar o token no erro 102/156; vazio = usa o texto do token.
    src: Vec<char>,
    // RT: `Some(base)` => emite `Statement::Label("\u{1}line:N")` antes de cada instrucao (N = linha 1-based + base);
    // so o executor usa isso (ERROR_LINE()/LineNumber). `None` (padrao) nao altera o AST.
    emit_lines: Option<usize>,
    // CAT2: `INDEX ix [CLUSTERED|NONCLUSTERED] (cols)` inline em CREATE TABLE: (nome, clustered, colunas).
    // PAR: (nome, clustered, colunas, INCLUDE, WHERE)
    inline_indexes: Vec<InlineIndexSpec>,
    // PAR: viu PERIOD FOR SYSTEM_TIME / GENERATED ALWAYS AS ROW START|END / SYSTEM_VERSIONING = ON
    // (tabela temporal): o CREATE TABLE vira um THROW 40000 claro na execução.
    pub(crate) temporal_seen: bool,
    ledger: Option<LedgerOptions>,
    query_store_spans: Option<Vec<(Statement, std::ops::Range<usize>)>>,
}

/// RT: prefixo dos marcadores de linha (`Statement::Label`) emitidos por `parse_sql_lined`.
pub const LINE_MARKER_PREFIX: &str = "\u{1}line:";

/// PAR: limites para parser E executor (recursivos) caberem na pilha de 256 MB da runtime do servidor
/// (main.rs, gancho PAR) mesmo em build debug (~45 KB/nível de parêntese no parser).
/// ponytail: se o motor rodar em thread de pilha menor, baixar estes limites.
const INLINE_MAX_DEPTH: usize = 300;
const INLINE_MAX_CHAIN: usize = 2000;

impl Parser {
    pub fn new(toks: Vec<Token>) -> Self {
        let spanned = toks
            .into_iter()
            .map(|token| SpannedToken {
                token,
                span: Span::default(),
            })
            .collect();
        Self::new_spanned(spanned)
    }

    pub fn new_spanned(toks: Vec<SpannedToken>) -> Self {
        Self {
            toks,
            pos: 0,
            depth: 0,
            max_depth: INLINE_MAX_DEPTH,
            max_chain: INLINE_MAX_CHAIN,
            in_subquery: false,
            in_output: false,
            temp_object_seen: false,
            sequence_seen: false,
            src: Vec::new(),
            emit_lines: None,
            inline_indexes: Vec::new(),
            temporal_seen: false,
            ledger: None,
            query_store_spans: None,
        }
    }

    /// PAR: posição do `(` de `WINDOW nome AS (...)` na MESMA consulta (varre à frente no mesmo nível de
    /// parênteses até o fim da consulta). Usado por `OVER nome` e `OVER (nome ...)`.
    pub(crate) fn find_window_def(&self, name: &str, inside_paren: bool) -> Option<usize> {
        // PAR: a definição pode estar ANTES da posição atual quando uma janela nomeada referencia outra
        // (`WINDOW w AS (...), w2 AS (w)`): nesse caso tenta de novo desde o início do lote.
        self.find_window_def_from(self.pos, name, inside_paren)
            .or_else(|| self.find_window_def_from(0, name, false))
    }

    fn find_window_def_from(&self, start: usize, name: &str, inside_paren: bool) -> Option<usize> {
        let t = |i: usize| self.toks.get(i).map(|st| &st.token);
        let mut i = start;
        // dentro de `OVER ( ... )` o `)` de fechamento leva a profundidade de 1 para 0
        let mut depth = if inside_paren { 1i32 } else { 0i32 };
        while let Some(tok) = t(i) {
            match tok {
                Token::Eof | Token::Go => return None,
                Token::Semicolon if depth == 0 => return None,
                Token::LParen => depth += 1,
                Token::RParen => {
                    depth -= 1;
                    if depth < 0 {
                        return None;
                    }
                }
                Token::Ident(s)
                    if depth == 0
                        && s.eq_ignore_ascii_case("window")
                        && matches!(t(i + 1), Some(Token::Ident(_)))
                        && matches!(t(i + 2), Some(Token::As))
                        && matches!(t(i + 3), Some(Token::LParen)) =>
                {
                    let mut j = i + 1;
                    loop {
                        let Some(Token::Ident(n)) = t(j) else { return None };
                        if !matches!(t(j + 1), Some(Token::As)) || !matches!(t(j + 2), Some(Token::LParen)) {
                            return None;
                        }
                        if n.eq_ignore_ascii_case(name) {
                            return Some(j + 2);
                        }
                        let mut d = 0i32;
                        j += 2;
                        while let Some(x) = t(j) {
                            match x {
                                Token::LParen => d += 1,
                                Token::RParen => {
                                    d -= 1;
                                    if d == 0 {
                                        j += 1;
                                        break;
                                    }
                                }
                                Token::Eof => return None,
                                _ => {}
                            }
                            j += 1;
                        }
                        if matches!(t(j), Some(Token::Comma)) {
                            j += 1;
                        } else {
                            return None;
                        }
                    }
                }
                _ => {}
            }
            i += 1;
        }
        None
    }

    /// PAR: `WINDOW w AS (...) [, w2 AS (...)]` no fim do SELECT: já resolvido por `find_window_def`; só consome.
    fn skip_window_clause(&mut self) -> CasResult<()> {
        if matches!(self.peek(), Token::Ident(s) if s.eq_ignore_ascii_case("window"))
            && matches!(self.peek_at(1), Token::Ident(_))
            && matches!(self.peek_at(2), Token::As)
            && matches!(self.peek_at(3), Token::LParen)
        {
            self.advance();
            loop {
                self.advance(); // nome
                self.advance(); // AS
                self.skip_balanced_parens()?;
                if matches!(self.peek(), Token::Comma) {
                    self.advance();
                } else {
                    break;
                }
            }
        }
        Ok(())
    }

    /// PAR: THROW 40000 usado no lugar de DDL temporal (a execução falha com mensagem clara).
    fn temporal_unsupported(what: &str) -> Statement {
        Statement::Throw {
            error_number: Some(Expr::Literal(Literal::Int(40000))),
            message: Some(Expr::Literal(Literal::String(format!(
                "{} is not supported yet (system-versioned temporal tables).",
                what
            )))),
            state: Some(Expr::Literal(Literal::Int(1))),
        }
    }

    /// PAR: marca `temporal_seen` se `SYSTEM_VERSIONING = ON` aparece entre os tokens [from, to).
    fn note_system_versioning(&mut self, from: usize, to: usize) {
        let mut i = from;
        while i + 2 < to.min(self.toks.len()) {
            if matches!(&self.toks[i].token, Token::Ident(s) if s.eq_ignore_ascii_case("system_versioning"))
                && matches!(self.toks[i + 1].token, Token::Eq)
                && matches!(self.toks[i + 2].token, Token::On)
            {
                self.temporal_seen = true;
            }
            i += 1;
        }
    }

    fn ledger_on(tokens: &[SpannedToken]) -> bool {
        matches!(tokens, [SpannedToken { token: Token::Ident(option), .. },
            SpannedToken { token: Token::Eq, .. }, SpannedToken { token: Token::On, .. }, ..]
            if option.eq_ignore_ascii_case("ledger"))
    }

    /// PAR: entra em um nível de recursão; erro 191 se passar do limite.
    pub(crate) fn enter(&mut self) -> CasResult<()> {
        self.depth += 1;
        if self.depth > self.max_depth {
            return Err(CasError::Sql {
                number: 191,
                message: "Some part of your SQL statement is nested too deeply. Rewrite the query or break it up into smaller queries.".into(),
            });
        }
        Ok(())
    }

    pub(crate) fn leave(&mut self) {
        self.depth = self.depth.saturating_sub(1);
    }

    /// PAR: `n` = elos já vistos numa cadeia left-assoc (a+b+c, OR, AND); erro 8631 se passar do limite.
    pub(crate) fn chain_step(&self, n: usize) -> CasResult<()> {
        if n > self.max_chain {
            return Err(CasError::Sql {
                number: 8631,
                message: "Internal error: Server stack limit has been reached. Please look for potentially deep nesting in your query, and try to simplify it.".into(),
            });
        }
        Ok(())
    }

    pub(crate) fn peek(&self) -> &Token {
        self.toks
            .get(self.pos)
            .map(|st| &st.token)
            .unwrap_or(&Token::Eof)
    }

    pub(crate) fn peek_at(&self, offset: usize) -> &Token {
        self.toks
            .get(self.pos + offset)
            .map(|st| &st.token)
            .unwrap_or(&Token::Eof)
    }

    pub(crate) fn current_span(&self) -> Span {
        self.toks
            .get(self.pos)
            .map(|st| st.span)
            .unwrap_or_default()
    }

    pub(crate) fn advance(&mut self) -> Token {
        let t = self.peek().clone();
        if self.pos < self.toks.len() {
            self.pos += 1;
        }
        t
    }

    /// PAR: erro no formato do SQL Server: `Incorrect syntax near 'x'.` (102) ou
    /// `Incorrect syntax near the keyword 'X'.` (156, palavra reservada). A linha (relativa ao lote)
    /// vai para `cassql_sql_lexer::take_error_line()`. O detalhe `_msg` é descartado de propósito.
    pub(crate) fn error(&self, _msg: impl Into<String>) -> CasError {
        // No fim do lote o SQL Server aponta o último token lido.
        let at_eof = matches!(self.peek(), Token::Eof);
        let idx = if at_eof { self.pos.saturating_sub(1) } else { self.pos };
        let idx = idx.min(self.toks.len().saturating_sub(1));
        let (tok, span) = match self.toks.get(idx) {
            Some(st) => (st.token.clone(), st.span),
            None => (Token::Eof, Span::default()),
        };
        cassql_sql_lexer::set_error_line(span.line.max(1));
        let text = if !self.src.is_empty() && span.len > 0 && span.offset + span.len <= self.src.len() {
            self.src[span.offset..span.offset + span.len].iter().collect::<String>()
        } else {
            Self::token_to_display_str(tok.clone())
        };
        let reserved = !at_eof
            && !matches!(tok, Token::Ident(_) | Token::QuotedIdent(_))
            && tok.keyword_str().is_some()
            && tok.is_reserved_clause_keyword();
        if reserved {
            CasError::Sql {
                number: 156,
                message: format!("Incorrect syntax near the keyword '{}'.", text),
            }
        } else if matches!(tok, Token::Eof) && text.is_empty() {
            CasError::Sql {
                number: 102,
                message: "Incorrect syntax near ''.".to_string(),
            }
        } else {
            CasError::Sql {
                number: 102,
                message: format!("Incorrect syntax near '{}'.", text),
            }
        }
    }

    pub(crate) fn expect(&mut self, expected: &Token) -> CasResult<()> {
        if std::mem::discriminant(self.peek()) == std::mem::discriminant(expected) {
            self.advance();
            Ok(())
        } else {
            Err(self.error(format!("expected {:?}, got {:?}", expected, self.peek())))
        }
    }

    fn consume_if(&mut self, expected: &Token) -> bool {
        if std::mem::discriminant(self.peek()) == std::mem::discriminant(expected) {
            self.advance();
            true
        } else {
            false
        }
    }

    /// Expect an identifier or a non-reserved keyword.
    pub(crate) fn expect_ident(&mut self) -> CasResult<String> {
        match self.peek().clone() {
            Token::Ident(s) | Token::QuotedIdent(s) => {
                self.advance();
                Ok(s)
            }
            ref t if t.keyword_str().is_some() && !t.is_reserved_clause_keyword() => {
                let s = t.keyword_str().unwrap().to_string();
                self.advance();
                Ok(s)
            }
            other => Err(self.error(format!("expected identifier, got {:?}", other))),
        }
    }

    /// Expect an identifier or ANY keyword (for places like after `.` or `AS`, where only an identifier can appear).
    pub(crate) fn expect_ident_any(&mut self) -> CasResult<String> {
        match self.peek().clone() {
            Token::Ident(s) | Token::QuotedIdent(s) => {
                self.advance();
                Ok(s)
            }
            ref t if t.keyword_str().is_some() => {
                let s = t.keyword_str().unwrap().to_string();
                self.advance();
                Ok(s)
            }
            other => Err(self.error(format!("expected identifier, got {:?}", other))),
        }
    }

    fn expect_var_name(&mut self) -> CasResult<String> {
        match self.peek().clone() {
            Token::Ident(s) if s.starts_with('@') => {
                self.advance();
                Ok(s)
            }
            other => Err(self.error(format!("expected @variable, got {:?}", other))),
        }
    }

    fn expect_string_lit(&mut self) -> CasResult<String> {
        match self.peek().clone() {
            Token::StringLit(s) | Token::NStringLit(s) => {
                self.advance();
                Ok(s)
            }
            other => Err(self.error(format!("expected string literal, got {:?}", other))),
        }
    }

    fn expect_signed_i64(&mut self) -> CasResult<i64> {
        let neg = if matches!(self.peek(), Token::Minus) {
            self.advance();
            true
        } else {
            if matches!(self.peek(), Token::Plus) {
                self.advance();
            }
            false
        };
        match self.peek().clone() {
            Token::Number(s) => {
                self.advance();
                // PAR: `-9223372036854775808` (i64::MIN) gerado pelo SMO em CREATE SEQUENCE
                if neg && s == "9223372036854775808" {
                    return Ok(i64::MIN);
                }
                let v: i64 = s
                    .parse()
                    .map_err(|_| self.error(format!("expected integer, got '{}'", s)))?;
                Ok(if neg { -v } else { v })
            }
            other => Err(self.error(format!("expected integer literal, got {:?}", other))),
        }
    }

    fn expect_usize(&mut self) -> CasResult<usize> {
        match self.peek().clone() {
            Token::Number(s) => {
                self.advance();
                s.parse::<usize>()
                    .map_err(|_| self.error(format!("expected positive integer, got '{}'", s)))
            }
            other => Err(self.error(format!("expected integer literal, got {:?}", other))),
        }
    }

    fn expect_u8(&mut self) -> CasResult<u8> {
        match self.peek().clone() {
            Token::Number(s) => {
                self.advance();
                s.parse::<u8>()
                    .map_err(|_| self.error(format!("expected small integer, got '{}'", s)))
            }
            other => Err(self.error(format!("expected integer literal, got {:?}", other))),
        }
    }

    fn parse_object_name(&mut self) -> CasResult<ObjectName> {
        let name = self.parse_name_parts()?;
        self.temp_object_seen |= name.name().starts_with('#');
        Ok(name)
    }

    /// Nome que não é de tabela nem de procedure (coluna, tipo, sequência): nele o `#` não indica objeto temporário.
    fn parse_name_parts(&mut self) -> CasResult<ObjectName> {
        let mut parts = vec![self.expect_ident()?];
        while matches!(self.peek(), Token::Dot) {
            self.advance();
            // Handle db..table syntax (empty schema implies default schema)
            if matches!(self.peek(), Token::Dot) {
                parts.push(String::new());
            } else {
                parts.push(self.expect_ident_any()?);
            }
        }
        Ok(ObjectName::from_parts(parts))
    }

    fn parse_assign_op(&mut self) -> Option<AssignOp> {
        let op = match self.peek() {
            Token::Eq => AssignOp::Eq,
            Token::PlusEq => AssignOp::PlusEq,
            Token::MinusEq => AssignOp::MinusEq,
            Token::StarEq => AssignOp::StarEq,
            Token::SlashEq => AssignOp::SlashEq,
            Token::PercentEq => AssignOp::ModEq,
            Token::AmpEq => AssignOp::BitAndEq,
            Token::PipeEq => AssignOp::BitOrEq,
            Token::CaretEq => AssignOp::BitXorEq,
            Token::ConcatEq => AssignOp::ConcatEq,
            _ => return None,
        };
        self.advance();
        Some(op)
    }

    fn is_assign_op(tok: &Token) -> bool {
        matches!(
            tok,
            Token::Eq
                | Token::PlusEq
                | Token::MinusEq
                | Token::StarEq
                | Token::SlashEq
                | Token::PercentEq
                | Token::AmpEq
                | Token::PipeEq
                | Token::CaretEq
                | Token::ConcatEq
        )
    }

    /// True when the current `Ident` token starts a statement introduced by a non-reserved word
    /// (OPEN/CLOSE/DEALLOCATE cursor, WAITFOR, KILL, REVERT, RECONFIGURE).
    fn is_stmt_start_ident(&self) -> bool {
        let Token::Ident(s) = self.peek() else {
            return false;
        };
        let next = self.peek_at(1);
        match s.to_ascii_lowercase().as_str() {
            "open" | "deallocate" => matches!(next, Token::Ident(_) | Token::QuotedIdent(_)),
            "close" => {
                matches!(next, Token::Ident(_) | Token::QuotedIdent(_))
                    || (matches!(next, Token::All)
                        && matches!(self.peek_at(2), Token::Ident(c) if c.eq_ignore_ascii_case("symmetric")))
            }
            "waitfor" => {
                self.is_waitfor_broker()
                    || matches!(next, Token::Time)
                    || matches!(next, Token::Ident(d) if d.eq_ignore_ascii_case("delay") || d.eq_ignore_ascii_case("time"))
            }
            "kill" => {
                matches!(next, Token::Number(_)) || matches!(next, Token::Ident(v) if v.starts_with('@'))
            }
            "revert" | "reconfigure" | "checkpoint" => true,
            _ => false,
        }
    }

    fn is_statement_terminator(&self) -> bool {
        self.is_stmt_start_ident()
            || matches!(self.peek(), Token::Fetch)
            || self.is_statement_terminator_core()
    }

    fn is_statement_terminator_core(&self) -> bool {
        matches!(
            self.peek(),
            Token::Eof
                | Token::Semicolon
                | Token::Go
                | Token::End
                | Token::Else
                | Token::Select
                | Token::Insert
                | Token::Update
                | Token::Delete
                | Token::Merge
                | Token::With
                | Token::Create
                | Token::Alter
                | Token::Drop
                | Token::Truncate
                | Token::Use
                | Token::Declare
                | Token::Set
                | Token::If
                | Token::While
                | Token::Break
                | Token::Continue
                | Token::Begin
                | Token::Commit
                | Token::Rollback
                | Token::Save
                | Token::Return
                | Token::Throw
                | Token::Raiserror
                | Token::Goto
                | Token::Exec
                | Token::Execute
                | Token::Print
                | Token::Dbcc
                | Token::Grant
                | Token::Deny
                | Token::Revoke
                | Token::Backup
                | Token::Restore
        )
    }

    // ========================================================================
    // Top-level entry points
    // ========================================================================

    pub fn parse_all(&mut self) -> CasResult<Vec<Statement>> {
        let mut stmts = Vec::new();
        loop {
            loop {
                match self.peek() {
                    Token::Semicolon => {
                        self.advance();
                    }
                    Token::Go => {
                        let go_line = self.current_span().line;
                        self.advance();
                        // Skip optional batch repeat count on the same line, e.g. `GO 5`
                        if matches!(self.peek(), Token::Number(_))
                            && (go_line == 0 || self.current_span().line == go_line)
                        {
                            self.advance();
                        }
                    }
                    _ => break,
                }
            }
            if matches!(self.peek(), Token::Eof) {
                break;
            }
            self.line_marker(&mut stmts); // RT:
            stmts.push(self.parse_one()?);
            while matches!(self.peek(), Token::Semicolon) {
                self.advance();
            }
        }
        Ok(stmts)
    }

    /// RT: empurra o marcador de linha da proxima instrucao (so em modo `emit_lines`).
    fn line_marker(&self, out: &mut Vec<Statement>) {
        if let Some(base) = self.emit_lines {
            let line = self.current_span().line;
            if line > 0 {
                out.push(Statement::Label(format!("{}{}", LINE_MARKER_PREFIX, line + base)));
            }
        }
    }

    pub fn parse_one(&mut self) -> CasResult<Statement> {
        // PAR: guarda de profundidade (BEGIN/IF/WHILE/TRY aninhados)
        self.enter()?;
        let start = self.current_span().offset;
        let r = self.parse_one_inner();
        self.leave();
        if let (Some(spans), Ok(stmt)) = (&mut self.query_store_spans, &r) {
            if matches!(stmt, Statement::Query(_) | Statement::Insert { .. } | Statement::Update { .. } | Statement::Delete { .. } | Statement::Merge { .. }
                | Statement::CreateTable { .. } | Statement::AlterTable { .. } | Statement::DropTable { .. } | Statement::CreateIndex { .. }
                | Statement::DropIndex { .. } | Statement::CreateSequence { .. } | Statement::AlterSequence { .. } | Statement::DropSequence { .. }
                | Statement::CreateDatabase { .. } | Statement::AlterDatabase { .. } | Statement::DropDatabase { .. } | Statement::Dbcc { .. }
                | Statement::CreateLogin { .. } | Statement::AlterLogin { .. } | Statement::DropLogin { .. } | Statement::CreateUser { .. }
                | Statement::AlterUser { .. } | Statement::DropUser { .. } | Statement::CreateRole { .. } | Statement::AlterRole { .. }
                | Statement::DropRole { .. } | Statement::CreateServerRole { .. } | Statement::AlterServerRole { .. }
                | Statement::DropServerRole { .. } | Statement::Permission { .. } | Statement::DropView { .. } | Statement::DropProcedure { .. }
                | Statement::DropFunction { .. } | Statement::DropTrigger { .. } | Statement::EnableDisableTrigger { .. }
                | Statement::CreateSchema { .. } | Statement::DropSchema { .. } | Statement::CreateSynonym { .. } | Statement::DropSynonym { .. }
                | Statement::CreateType { .. } | Statement::DropType { .. } | Statement::Exec(_) | Statement::Broker(_)
                | Statement::Clr(_) | Statement::Reconfigure { .. }) {
                let last = self.toks[self.pos - 1].span;
                spans.push((stmt.clone(), start..last.offset + last.len));
            }
        }
        r
    }

    fn parse_one_inner(&mut self) -> CasResult<Statement> {
        // PAR: `UPDATE STATISTICS t [ix] [WITH ...]`: sem estatísticas no motor; só a permissão é conferida
        if matches!(self.peek(), Token::Update)
            && matches!(self.peek_at(1), Token::Ident(s) if s.eq_ignore_ascii_case("statistics"))
        {
            self.advance();
            self.advance();
            let table = self.parse_object_name()?;
            self.skip_to_statement_end();
            return Ok(Self::statistics(table));
        }
        // Check for `label:`
        if matches!(self.peek(), Token::Ident(_) | Token::QuotedIdent(_))
            && matches!(self.peek_at(1), Token::Colon)
        {
            let label = self.expect_ident()?;
            self.advance(); // ':'
            return Ok(Statement::Label(label));
        }

        if self.is_broker_command() {
            return self.parse_broker_command();
        }

        match self.peek() {
            Token::With => self.parse_with_statement(),
            Token::Select | Token::LParen => {
                let q = self.parse_query()?;
                Ok(Self::desugar_var_assign_aggregates(q))
            }
            Token::Insert => self.parse_insert(Vec::new()),
            Token::Update => self.parse_update(Vec::new()),
            Token::Delete => self.parse_delete(Vec::new()),
            Token::Merge => self.parse_merge(Vec::new()),
            Token::Truncate => self.parse_truncate(),
            Token::Create => {
                self.advance();
                self.parse_create()
            }
            Token::Alter => {
                self.advance();
                self.parse_alter()
            }
            Token::Drop => {
                self.advance();
                self.parse_drop()
            }
            Token::Use => {
                self.advance();
                let database = self.expect_ident()?;
                Ok(Statement::Use { database })
            }
            Token::Declare => self.parse_declare(),
            Token::Set => self.parse_set(),
            Token::If => self.parse_if(),
            Token::While => self.parse_while(),
            Token::Break => {
                self.advance();
                Ok(Statement::Break)
            }
            Token::Continue => {
                self.advance();
                Ok(Statement::Continue)
            }
            Token::Begin => self.parse_begin(),
            Token::Commit => self.parse_commit(),
            Token::Rollback => self.parse_rollback(),
            Token::Save => self.parse_save_tran(),
            Token::Throw => self.parse_throw(),
            Token::Raiserror => self.parse_raiserror(),
            Token::Return => self.parse_return(),
            Token::Goto => {
                self.advance();
                let label = self.expect_ident()?;
                Ok(Statement::Goto(label))
            }
            Token::Exec | Token::Execute if matches!(self.peek_at(1), Token::As) => {
                self.parse_execute_as()
            }
            Token::Exec | Token::Execute => {
                let exec = self.parse_exec()?;
                Ok(Statement::Exec(exec))
            }
            Token::Print => {
                self.advance();
                let expr = self.parse_expr()?;
                Ok(Statement::Print(expr))
            }
            Token::Dbcc => self.parse_dbcc(),
            // W1: cursors, WAITFOR, KILL, RECONFIGURE, REVERT, ENABLE/DISABLE TRIGGER
            Token::Fetch => self.parse_fetch(),
            Token::Enable | Token::Disable if matches!(self.peek_at(1), Token::Trigger) => {
                self.parse_enable_disable_trigger()
            }
            // SEC: CLOSE ALL SYMMETRIC KEYS
            Token::Ident(s)
                if s.eq_ignore_ascii_case("close")
                    && matches!(self.peek_at(1), Token::All)
                    && matches!(self.peek_at(2), Token::Ident(c) if c.eq_ignore_ascii_case("symmetric"))
                    && matches!(self.peek_at(3), Token::Ident(k) if k.eq_ignore_ascii_case("keys")) =>
            {
                self.advance();
                self.advance();
                self.advance();
                self.advance();
                Ok(Statement::CryptoDdl {
                    verb: "CLOSE".to_string(),
                    kind: "ALL SYMMETRIC KEYS".to_string(),
                    name: String::new(),
                    words: Vec::new(),
                })
            }
            // SEC: OPEN|CLOSE SYMMETRIC KEY / MASTER KEY (antes do cursor)
            Token::Ident(s)
                if (s.eq_ignore_ascii_case("open") || s.eq_ignore_ascii_case("close"))
                    && matches!(self.peek_at(1), Token::Ident(c) if c.eq_ignore_ascii_case("symmetric") || c.eq_ignore_ascii_case("master")) =>
            {
                let verb = if s.eq_ignore_ascii_case("open") { "OPEN" } else { "CLOSE" };
                self.advance();
                self.parse_crypto_ddl(verb)
            }
            Token::Ident(s)
                if s.eq_ignore_ascii_case("open")
                    && matches!(self.peek_at(1), Token::Ident(_) | Token::QuotedIdent(_)) =>
            {
                self.advance();
                let name = self.parse_cursor_name()?;
                Ok(Statement::OpenCursor { name })
            }
            Token::Ident(s)
                if s.eq_ignore_ascii_case("close")
                    && matches!(self.peek_at(1), Token::Ident(_) | Token::QuotedIdent(_)) =>
            {
                self.advance();
                let name = self.parse_cursor_name()?;
                Ok(Statement::CloseCursor { name })
            }
            Token::Ident(s)
                if s.eq_ignore_ascii_case("deallocate")
                    && matches!(self.peek_at(1), Token::Ident(_) | Token::QuotedIdent(_)) =>
            {
                self.advance();
                let name = self.parse_cursor_name()?;
                Ok(Statement::DeallocateCursor { name })
            }
            Token::Ident(s)
                if s.eq_ignore_ascii_case("waitfor")
                    && (matches!(self.peek_at(1), Token::Time)
                        || matches!(self.peek_at(1), Token::Ident(d) if d.eq_ignore_ascii_case("delay") || d.eq_ignore_ascii_case("time"))) =>
            {
                self.advance();
                let kind = match self.advance() {
                    Token::Time => WaitForKind::Time,
                    Token::Ident(d) if d.eq_ignore_ascii_case("time") => WaitForKind::Time,
                    _ => WaitForKind::Delay,
                };
                let value = self.parse_expr()?;
                Ok(Statement::WaitFor { kind, value })
            }
            Token::Ident(s)
                if s.eq_ignore_ascii_case("kill")
                    && (matches!(self.peek_at(1), Token::Number(_))
                        || matches!(self.peek_at(1), Token::Ident(v) if v.starts_with('@'))) =>
            {
                self.advance();
                let spid = self.parse_unary()?;
                if matches!(self.peek(), Token::With) && matches!(self.peek_at(1), Token::Ident(_)) {
                    self.advance();
                    self.advance();
                }
                Ok(Statement::Kill { spid })
            }
            Token::Ident(s) if s.eq_ignore_ascii_case("reconfigure") => {
                self.advance();
                let mut with_override = false;
                if matches!(self.peek(), Token::With)
                    && matches!(self.peek_at(1), Token::Ident(o) if o.eq_ignore_ascii_case("override"))
                {
                    self.advance();
                    self.advance();
                    with_override = true;
                }
                Ok(Statement::Reconfigure { with_override })
            }
            Token::Ident(s) if s.eq_ignore_ascii_case("checkpoint") => {
                self.advance();
                let duration = if matches!(self.peek(), Token::Minus)
                    && matches!(self.peek_at(1), Token::Number(_))
                {
                    self.advance();
                    if let Token::Number(n) = self.advance() {
                        Some(-n.parse::<i64>().map_err(|_| {
                            self.error(format!("invalid CHECKPOINT duration: -{}", n))
                        })?)
                    } else {
                        unreachable!()
                    }
                } else if matches!(self.peek(), Token::Number(_)) {
                    if let Token::Number(n) = self.advance() {
                        Some(n.parse::<i64>().map_err(|_| {
                            self.error(format!("invalid CHECKPOINT duration: {}", n))
                        })?)
                    } else {
                        unreachable!()
                    }
                } else {
                    None
                };
                Ok(Statement::Checkpoint { duration })
            }
            Token::Ident(s) if s.eq_ignore_ascii_case("revert") => {
                self.advance();
                // optional `WITH COOKIE = @c`
                if matches!(self.peek(), Token::With)
                    && matches!(self.peek_at(1), Token::Ident(o) if o.eq_ignore_ascii_case("cookie"))
                {
                    self.advance();
                    self.advance();
                    if matches!(self.peek(), Token::Eq) {
                        self.advance();
                        self.advance();
                    }
                }
                Ok(Statement::Revert)
            }
            Token::Grant => self.parse_permission(PermissionAction::Grant),
            Token::Deny => self.parse_permission(PermissionAction::Deny),
            Token::Revoke => self.parse_permission(PermissionAction::Revoke),
            Token::Backup => self.parse_backup(),
            Token::Restore => self.parse_restore(),
            // Bare stored procedure execution without leading EXEC/EXECUTE (e.g. `sp_who`, `sp_datatype_info_100 @ODBCVer=3`)
            Token::Ident(s) if !s.starts_with('@') => {
                let exec = self.parse_exec_body()?;
                Ok(Statement::Exec(exec))
            }
            Token::QuotedIdent(_) => {
                let exec = self.parse_exec_body()?;
                Ok(Statement::Exec(exec))
            }
            other => Err(self.error(format!("unexpected token at start of statement: {:?}", other))),
        }
    }

    // ========================================================================
    // Data Types
    // ========================================================================

    pub fn parse_data_type(&mut self) -> CasResult<DataType> {
        // W1: `[nvarchar](50)`, `[decimal](10,2)`, `[varchar](max)` (SSMS/SMO scripts quote built-in types):
        // re-classify a bracketed built-in type name as its keyword token, unless it is `[x].[y]` (custom type).
        if let Token::QuotedIdent(s) = self.peek().clone() {
            if !matches!(self.peek_at(1), Token::Dot) {
                let kw = cassql_sql_lexer::lookup_keyword(&s);
                if matches!(
                    kw,
                    Token::TinyInt
                        | Token::SmallInt
                        | Token::Int
                        | Token::BigInt
                        | Token::Bit
                        | Token::Decimal
                        | Token::Numeric
                        | Token::Money
                        | Token::SmallMoney
                        | Token::Float
                        | Token::Real
                        | Token::Char
                        | Token::Varchar
                        | Token::NChar
                        | Token::Nvarchar
                        | Token::Binary
                        | Token::VarBinary
                        | Token::Text
                        | Token::NText
                        | Token::Image
                        | Token::Date
                        | Token::Time
                        | Token::DateTime
                        | Token::DateTime2
                        | Token::SmallDateTime
                        | Token::DateTimeOffset
                        | Token::UniqueIdentifier
                        | Token::Xml
                        | Token::SqlVariant
                        | Token::RowVersion
                        | Token::Timestamp
                ) {
                    self.toks[self.pos].token = kw;
                }
            }
        }
        match self.peek().clone() {
            Token::TinyInt => {
                self.advance();
                Ok(DataType::TinyInt)
            }
            Token::SmallInt => {
                self.advance();
                Ok(DataType::SmallInt)
            }
            Token::Int => {
                self.advance();
                Ok(DataType::Int)
            }
            Token::BigInt => {
                self.advance();
                Ok(DataType::BigInt)
            }
            Token::Bit => {
                self.advance();
                Ok(DataType::Bit)
            }
            Token::Decimal => {
                self.advance();
                let (p, s) = self.parse_optional_precision_scale()?;
                Ok(DataType::Decimal(p, s))
            }
            Token::Numeric => {
                self.advance();
                let (p, s) = self.parse_optional_precision_scale()?;
                Ok(DataType::Numeric(p, s))
            }
            Token::Money => {
                self.advance();
                Ok(DataType::Money)
            }
            Token::SmallMoney => {
                self.advance();
                Ok(DataType::SmallMoney)
            }
            Token::Float => {
                self.advance();
                let n = self.parse_optional_u8_paren()?;
                Ok(DataType::Float(n))
            }
            Token::Real => {
                self.advance();
                Ok(DataType::Real)
            }
            Token::Char => {
                self.advance();
                let len = self.parse_optional_usize_paren()?;
                Ok(DataType::Char(len))
            }
            Token::Varchar => {
                self.advance();
                let len = self.parse_optional_max_or_len()?;
                Ok(DataType::Varchar(len))
            }
            Token::NChar => {
                self.advance();
                let len = self.parse_optional_usize_paren()?;
                Ok(DataType::NChar(len))
            }
            Token::Nvarchar => {
                self.advance();
                let len = self.parse_optional_max_or_len()?;
                Ok(DataType::NVarchar(len))
            }
            Token::Binary => {
                self.advance();
                let len = self.parse_optional_usize_paren()?;
                Ok(DataType::Binary(len))
            }
            Token::VarBinary => {
                self.advance();
                let len = self.parse_optional_max_or_len()?;
                Ok(DataType::VarBinary(len))
            }
            Token::Text => {
                self.advance();
                Ok(DataType::Text)
            }
            Token::NText => {
                self.advance();
                Ok(DataType::NText)
            }
            Token::Image => {
                self.advance();
                Ok(DataType::Image)
            }
            Token::Date => {
                self.advance();
                Ok(DataType::Date)
            }
            Token::Time => {
                self.advance();
                let scale = self.parse_optional_u8_paren()?;
                Ok(DataType::Time(scale))
            }
            Token::DateTime => {
                self.advance();
                Ok(DataType::DateTime)
            }
            Token::DateTime2 => {
                self.advance();
                let scale = self.parse_optional_u8_paren()?;
                Ok(DataType::DateTime2(scale))
            }
            Token::SmallDateTime => {
                self.advance();
                Ok(DataType::SmallDateTime)
            }
            Token::DateTimeOffset => {
                self.advance();
                let scale = self.parse_optional_u8_paren()?;
                Ok(DataType::DateTimeOffset(scale))
            }
            Token::UniqueIdentifier => {
                self.advance();
                Ok(DataType::UniqueIdentifier)
            }
            Token::Xml => {
                self.advance();
                Ok(DataType::Xml)
            }
            Token::SqlVariant => {
                self.advance();
                Ok(DataType::SqlVariant)
            }
            Token::RowVersion => {
                self.advance();
                Ok(DataType::RowVersion)
            }
            Token::Timestamp => {
                self.advance();
                Ok(DataType::Timestamp)
            }
            // P3: SQL Server 2025 `json` / `vector(n)` ficam como tipo nomeado ("json", "vector(3)").
            Token::Json => {
                self.advance();
                Ok(DataType::Custom(ObjectName::single("json")))
            }
            // `vector(n)`, `vector(n, float32)` e `[vector](n)` (o SMO do SSMS 21/22 envia e gera o tipo entre colchetes e com
            // o tipo base). Só `float32` existe; `float16` é preview no SQL Server 2025 e é recusado.
            Token::Ident(s) | Token::QuotedIdent(s)
                if s.eq_ignore_ascii_case("vector") && matches!(self.peek_at(1), Token::LParen) =>
            {
                self.advance();
                self.advance();
                let n = self.expect_usize()?;
                if matches!(self.peek(), Token::Comma) {
                    self.advance();
                    match self.peek().clone() {
                        Token::Ident(base) if base.eq_ignore_ascii_case("float32") => {
                            self.advance();
                        }
                        _ => return Err(self.error("vector base type must be float32")),
                    }
                }
                self.expect(&Token::RParen)?;
                // A página do tipo: float32 vai de 1 a 1998 dimensões; fora disso o erro é o 42203.
                if !(1..=1998).contains(&n) {
                    return Err(CasError::Sql {
                        number: 42203,
                        message: format!("The provided dimension for the vector ({}) is not within the allowed range [1-1998].", n),
                    });
                }
                Ok(DataType::Custom(ObjectName::single(format!("vector({})", n))))
            }
            Token::Ident(_) | Token::QuotedIdent(_) => {
                let name = self.parse_name_parts()?;
                Ok(DataType::Custom(name))
            }
            other => Err(self.error(format!("expected SQL data type, got {:?}", other))),
        }
    }

    fn parse_optional_precision_scale(&mut self) -> CasResult<(Option<u8>, Option<u8>)> {
        if !matches!(self.peek(), Token::LParen) {
            return Ok((None, None));
        }
        self.advance();
        let p = self.expect_u8()?;
        let s = if matches!(self.peek(), Token::Comma) {
            self.advance();
            Some(self.expect_u8()?)
        } else {
            None
        };
        self.expect(&Token::RParen)?;
        Ok((Some(p), s))
    }

    fn parse_optional_u8_paren(&mut self) -> CasResult<Option<u8>> {
        if !matches!(self.peek(), Token::LParen) {
            return Ok(None);
        }
        self.advance();
        let v = self.expect_u8()?;
        self.expect(&Token::RParen)?;
        Ok(Some(v))
    }

    fn parse_optional_usize_paren(&mut self) -> CasResult<Option<usize>> {
        if !matches!(self.peek(), Token::LParen) {
            return Ok(None);
        }
        self.advance();
        let v = self.expect_usize()?;
        self.expect(&Token::RParen)?;
        Ok(Some(v))
    }

    fn parse_optional_max_or_len(&mut self) -> CasResult<Option<MaxOrLen>> {
        if !matches!(self.peek(), Token::LParen) {
            return Ok(None);
        }
        self.advance();
        let val = if matches!(self.peek(), Token::Max) {
            self.advance();
            MaxOrLen::Max
        } else {
            MaxOrLen::Len(self.expect_usize()?)
        };
        self.expect(&Token::RParen)?;
        Ok(Some(val))
    }

    // ========================================================================
    // CTEs and Queries (SELECT, Set Operations, ORDER BY, OFFSET/FETCH, FOR)
    // ========================================================================

    fn parse_with_statement(&mut self) -> CasResult<Statement> {
        let ctes = self.parse_ctes()?;
        match self.peek() {
            Token::Select | Token::LParen => {
                let mut q = self.parse_query_body_with_clauses()?;
                q.ctes = ctes;
                Ok(Statement::Query(Box::new(q)))
            }
            Token::Insert => self.parse_insert(ctes),
            Token::Update => self.parse_update(ctes),
            Token::Delete => self.parse_delete(ctes),
            Token::Merge => self.parse_merge(ctes),
            other => Err(self.error(format!(
                "expected SELECT, INSERT, UPDATE, DELETE, or MERGE after WITH CTE, got {:?}",
                other
            ))),
        }
    }

    fn parse_ctes(&mut self) -> CasResult<Vec<Cte>> {
        self.expect(&Token::With)?;
        let mut ctes = Vec::new();
        loop {
            let name = self.expect_ident()?;
            let mut columns = Vec::new();
            if matches!(self.peek(), Token::LParen) {
                self.advance();
                loop {
                    columns.push(self.expect_ident()?);
                    if matches!(self.peek(), Token::Comma) {
                        self.advance();
                    } else {
                        break;
                    }
                }
                self.expect(&Token::RParen)?;
            }
            self.expect(&Token::As)?;
            self.expect(&Token::LParen)?;
            let query = self.parse_subquery()?;
            self.expect(&Token::RParen)?;
            ctes.push(Cte {
                name,
                columns,
                query: Box::new(query),
            });
            if matches!(self.peek(), Token::Comma) {
                self.advance();
            } else {
                break;
            }
        }
        Ok(ctes)
    }

    pub fn parse_query(&mut self) -> CasResult<Query> {
        // PAR: guarda de profundidade (subconsultas / derivadas / CTE aninhadas)
        self.enter()?;
        let r = self.parse_query_inner();
        self.leave();
        r
    }

    fn parse_subquery(&mut self) -> CasResult<Query> {
        if self.in_output {
            cassql_sql_lexer::set_error_line(self.toks.get(self.pos).map_or(1, |tok| tok.span.line.max(1)));
            return Err(CasError::Sql { number: 10705, message: "Subqueries are not allowed in the OUTPUT clause.".into() });
        }
        let previous = std::mem::replace(&mut self.in_subquery, true);
        let result = self.parse_query();
        self.in_subquery = previous;
        result
    }

    fn parse_query_inner(&mut self) -> CasResult<Query> {
        let ctes = if matches!(self.peek(), Token::With) {
            self.parse_ctes()?
        } else {
            Vec::new()
        };
        let mut q = self.parse_query_body_with_clauses()?;
        q.ctes = ctes;
        Ok(q)
    }

    fn parse_query_body_with_clauses(&mut self) -> CasResult<Query> {
        let body = self.parse_set_expr()?;

        let order_by = if matches!(self.peek(), Token::Order) {
            self.advance();
            self.expect(&Token::By)?;
            self.parse_order_by_list()?
        } else {
            Vec::new()
        };

        let offset_fetch = if matches!(self.peek(), Token::Offset) {
            self.advance();
            let offset = self.parse_expr()?;
            if matches!(self.peek(), Token::Row | Token::Rows) {
                self.advance();
            } else {
                return Err(self.error("expected ROW or ROWS after OFFSET expression"));
            }
            let fetch = if matches!(self.peek(), Token::Fetch) {
                self.advance();
                if matches!(self.peek(), Token::Next | Token::First) {
                    self.advance();
                } else {
                    return Err(self.error("expected NEXT or FIRST after FETCH"));
                }
                let count = self.parse_expr()?;
                if matches!(self.peek(), Token::Row | Token::Rows) {
                    self.advance();
                } else {
                    return Err(self.error("expected ROW or ROWS after FETCH count"));
                }
                self.expect(&Token::Only)?;
                Some(count)
            } else {
                None
            };
            Some(OffsetFetch { offset, fetch })
        } else {
            None
        };

        // `FOR UPDATE` / `FOR READ ONLY` (cursor declarations) are not query FOR clauses
        let for_clause = if matches!(self.peek(), Token::For)
            && matches!(self.peek_at(1), Token::Json | Token::Xml)
        {
            Some(self.parse_for_clause()?)
        } else {
            None
        };

        // Optional query hint `OPTION (...)`; only MAXRECURSION n is kept.
        let mut max_recursion = None;
        if matches!(self.peek(), Token::Option) && matches!(self.peek_at(1), Token::LParen) {
            self.advance();
            let start = self.pos;
            self.skip_balanced_parens()?;
            let mut i = start + 1;
            while i + 1 < self.pos {
                if matches!(&self.toks[i].token, Token::Ident(s) if s.eq_ignore_ascii_case("maxrecursion")) {
                    if let Token::Number(n) = &self.toks[i + 1].token {
                        max_recursion = n.parse::<u32>().ok();
                    }
                }
                i += 1;
            }
        }

        Ok(Query {
            ctes: Vec::new(),
            body,
            order_by,
            offset_fetch,
            for_clause,
            max_recursion,
        })
    }

    fn parse_set_expr(&mut self) -> CasResult<SetExpr> {
        let mut left = self.parse_set_intersect()?;
        loop {
            let op = match self.peek() {
                Token::Union => {
                    self.advance();
                    if matches!(self.peek(), Token::All) {
                        self.advance();
                        SetOperator::UnionAll
                    } else {
                        SetOperator::Union
                    }
                }
                Token::Except => {
                    self.advance();
                    SetOperator::Except
                }
                _ => break,
            };
            let right = self.parse_set_intersect()?;
            left = SetExpr::SetOperation {
                op,
                left: Box::new(left),
                right: Box::new(right),
            };
        }
        Ok(left)
    }

    fn parse_set_intersect(&mut self) -> CasResult<SetExpr> {
        let mut left = self.parse_set_primary()?;
        while matches!(self.peek(), Token::Intersect) {
            self.advance();
            let right = self.parse_set_primary()?;
            left = SetExpr::SetOperation {
                op: SetOperator::Intersect,
                left: Box::new(left),
                right: Box::new(right),
            };
        }
        Ok(left)
    }

    fn parse_set_primary(&mut self) -> CasResult<SetExpr> {
        match self.peek() {
            Token::Select => Ok(SetExpr::Select(Box::new(self.parse_select()?))),
            Token::LParen => {
                self.advance();
                let q = self.parse_query()?; // PAR: parse_query já conta profundidade
                self.expect(&Token::RParen)?;
                Ok(SetExpr::Query(Box::new(q)))
            }
            Token::Values => {
                let rows = self.parse_values_rows()?;
                Ok(SetExpr::Values(rows))
            }
            other => Err(self.error(format!("expected SELECT or '(', got {:?}", other))),
        }
    }

    fn parse_select(&mut self) -> CasResult<Select> {
        self.expect(&Token::Select)?;

        let mut distinct = false;
        let mut top = None;

        // Accept both `SELECT DISTINCT TOP ...` (standard T-SQL) and `SELECT TOP ... DISTINCT`
        if matches!(self.peek(), Token::Distinct) {
            self.advance();
            distinct = true;
        } else if matches!(self.peek(), Token::All) {
            self.advance();
        }

        if matches!(self.peek(), Token::Top) {
            top = Some(self.parse_top_clause()?);
        }

        if !distinct && matches!(self.peek(), Token::Distinct) {
            self.advance();
            distinct = true;
        }

        // Projection list
        let mut projection = Vec::new();
        loop {
            projection.push(self.parse_select_item()?);
            if matches!(self.peek(), Token::Comma) {
                self.advance();
            } else {
                break;
            }
        }

        // Optional INTO table
        let into = if matches!(self.peek(), Token::Into) {
            self.advance();
            Some(self.parse_object_name()?)
        } else {
            None
        };

        // Optional FROM clause
        let from = if matches!(self.peek(), Token::From) {
            self.advance();
            self.parse_from_list()?
        } else {
            Vec::new()
        };

        // Optional WHERE clause
        let where_clause = if matches!(self.peek(), Token::Where) {
            self.advance();
            Some(self.parse_expr()?)
        } else {
            None
        };

        // Optional GROUP BY clause
        let group_by = if matches!(self.peek(), Token::Group) {
            self.advance();
            self.expect(&Token::By)?;
            let mut g = self.parse_group_by_list()?;
            // PAR: `GROUP BY a, b WITH ROLLUP|CUBE` (sintaxe antiga) => ROLLUP(a, b) / CUBE(a, b)
            if matches!(self.peek(), Token::With)
                && matches!(self.peek_at(1), Token::Rollup | Token::Cube)
            {
                self.advance();
                let rollup = matches!(self.advance(), Token::Rollup);
                let exprs: Vec<Expr> = g
                    .drain(..)
                    .filter_map(|x| if let GroupByExpr::Expr(e) = x { Some(e) } else { None })
                    .collect();
                g.push(if rollup { GroupByExpr::Rollup(exprs) } else { GroupByExpr::Cube(exprs) });
            }
            g
        } else {
            Vec::new()
        };

        // Optional HAVING clause
        let having = if matches!(self.peek(), Token::Having) {
            self.advance();
            Some(self.parse_expr()?)
        } else {
            None
        };
        self.skip_window_clause()?; // PAR: `WINDOW w AS (...)` (já usado por find_window_def)

        Ok(Select {
            distinct,
            top,
            projection,
            into,
            from,
            where_clause,
            group_by,
            having,
        })
    }

    fn parse_top_clause(&mut self) -> CasResult<TopClause> {
        self.expect(&Token::Top)?;
        let count = if matches!(self.peek(), Token::LParen) {
            self.advance();
            let e = if matches!(self.peek(), Token::Select | Token::With) {
                // W1: `TOP (SELECT ...)`
                Expr::Subquery(std::sync::Arc::new(self.parse_subquery()?))
            } else {
                self.parse_expr()?
            };
            self.expect(&Token::RParen)?;
            e
        } else {
            self.parse_primary()?
        };

        let percent = self.consume_if(&Token::Percent);
        let with_ties = if matches!(self.peek(), Token::With) && matches!(self.peek_at(1), Token::Ties) {
            self.advance();
            self.advance();
            true
        } else {
            false
        };

        Ok(TopClause {
            count: Box::new(count),
            percent,
            with_ties,
        })
    }

    fn parse_select_item(&mut self) -> CasResult<SelectItem> {
        // Variable assignment: `SELECT @x = expr` or `SELECT @x += expr`
        if let Token::Ident(ref s) = self.peek().clone() {
            if s.starts_with('@') && !s.starts_with("@@") && Self::is_assign_op(self.peek_at(1)) {
                let variable = s.clone();
                self.advance();
                let op = self.parse_assign_op().unwrap();
                let expr = self.parse_expr()?;
                return Ok(SelectItem::VarAssign { variable, op, expr });
            }
        }

        if matches!(self.peek(), Token::Star) {
            self.advance();
            return Ok(SelectItem::Wildcard);
        }

        // W1: `alias = expr` (T-SQL column alias assignment)
        if matches!(self.peek_at(1), Token::Eq) {
            let alias = match self.peek().clone() {
                Token::Ident(s) if !s.starts_with('@') => Some(s),
                Token::QuotedIdent(s) | Token::StringLit(s) | Token::NStringLit(s) => Some(s),
                ref t if t.keyword_str().is_some() && !t.is_reserved_clause_keyword() => {
                    t.keyword_str().map(|s| s.to_string())
                }
                _ => None,
            };
            if let Some(alias) = alias {
                self.advance();
                self.advance();
                let expr = self.parse_expr()?;
                return Ok(SelectItem::Expr {
                    expr,
                    alias: Some(alias),
                });
            }
        }

        let expr = self.parse_expr()?;
        if let Expr::QualifiedStar(parts) = expr {
            return Ok(SelectItem::QualifiedWildcard(parts));
        }

        let alias = self.parse_optional_column_alias()?;
        Ok(SelectItem::Expr { expr, alias })
    }

    fn parse_optional_column_alias(&mut self) -> CasResult<Option<String>> {
        if matches!(self.peek(), Token::As) {
            self.advance();
            match self.peek().clone() {
                Token::StringLit(s) | Token::NStringLit(s) => {
                    self.advance();
                    Ok(Some(s))
                }
                _ => Ok(Some(self.expect_ident_any()?)),
            }
        } else {
            match self.peek().clone() {
                Token::Ident(s) if !s.starts_with('@') && !self.is_stmt_start_ident() => {
                    self.advance();
                    Ok(Some(s))
                }
                Token::QuotedIdent(s) => {
                    self.advance();
                    Ok(Some(s))
                }
                Token::StringLit(s) | Token::NStringLit(s) => {
                    self.advance();
                    Ok(Some(s))
                }
                ref t if t.keyword_str().is_some() && !t.is_reserved_clause_keyword() => {
                    let s = t.keyword_str().unwrap().to_string();
                    self.advance();
                    Ok(Some(s))
                }
                _ => Ok(None),
            }
        }
    }

    fn parse_from_list(&mut self) -> CasResult<Vec<TableWithJoins>> {
        let mut list = Vec::new();
        loop {
            list.push(self.parse_table_with_joins()?);
            if matches!(self.peek(), Token::Comma) {
                self.advance();
            } else {
                break;
            }
        }
        Ok(list)
    }

    fn parse_table_with_joins(&mut self) -> CasResult<TableWithJoins> {
        let relation = self.parse_table_factor()?;
        let mut joins = Vec::new();

        loop {
            let join_type = match self.peek() {
                Token::Join => {
                    self.advance();
                    JoinType::Inner
                }
                Token::Inner => {
                    self.advance();
                    self.skip_join_hint();
                    self.expect(&Token::Join)?;
                    JoinType::Inner
                }
                Token::Left => {
                    self.advance();
                    self.consume_if(&Token::Outer);
                    self.skip_join_hint();
                    self.expect(&Token::Join)?;
                    JoinType::Left
                }
                Token::Right => {
                    self.advance();
                    self.consume_if(&Token::Outer);
                    self.skip_join_hint();
                    self.expect(&Token::Join)?;
                    JoinType::Right
                }
                Token::Full => {
                    self.advance();
                    self.consume_if(&Token::Outer);
                    self.skip_join_hint();
                    self.expect(&Token::Join)?;
                    JoinType::Full
                }
                Token::Cross => {
                    self.advance();
                    if matches!(self.peek(), Token::Apply) {
                        self.advance();
                        JoinType::CrossApply
                    } else {
                        self.expect(&Token::Join)?;
                        JoinType::Cross
                    }
                }
                Token::Outer if matches!(self.peek_at(1), Token::Apply) => {
                    self.advance();
                    self.advance();
                    JoinType::OuterApply
                }
                _ => break,
            };

            let right = self.parse_table_factor()?;
            let on = if matches!(
                join_type,
                JoinType::Cross | JoinType::CrossApply | JoinType::OuterApply
            ) {
                None
            } else {
                self.expect(&Token::On)?;
                Some(self.parse_expr()?)
            };

            joins.push(Join {
                join_type,
                relation: right,
                on,
            });
        }

        Ok(TableWithJoins { relation, joins })
    }

    fn parse_table_factor(&mut self) -> CasResult<TableFactor> {
        if matches!(self.peek(), Token::LParen) {
            self.advance();
            if matches!(self.peek(), Token::Select | Token::With | Token::Values) {
                let subquery = self.parse_subquery()?;
                self.expect(&Token::RParen)?;
                let alias = self.parse_optional_table_alias()?;
                let derived = TableFactor::Derived {
                    subquery: Box::new(subquery),
                    alias,
                };
                return self.maybe_pivot(derived);
            } else {
                let nested = self.parse_table_with_joins()?;
                self.expect(&Token::RParen)?;
                return Ok(TableFactor::NestedJoin(Box::new(nested)));
            }
        }

        let name = self.parse_object_name()?;
        if matches!(self.peek(), Token::LParen) {
            self.advance();
            let mut args = Vec::new();
            if !matches!(self.peek(), Token::RParen) {
                loop {
                    args.push(self.parse_expr()?);
                    if matches!(self.peek(), Token::Comma) {
                        self.advance();
                    } else {
                        break;
                    }
                }
            }
            self.expect(&Token::RParen)?;
            // PAR: OPENJSON(...) WITH (cols)
            if name.parts.len() == 1
                && name.name().eq_ignore_ascii_case("openjson")
                && matches!(self.peek(), Token::With)
                && matches!(self.peek_at(1), Token::LParen)
                && !args.is_empty()
            {
                return self.parse_openjson_with(args);
            }
            let alias = self.parse_optional_table_alias()?;
            return Ok(TableFactor::TableFunction { name, args, alias });
        }

        self.skip_for_system_time()?; // PAR
        let alias = self.parse_optional_table_alias()?;
        self.skip_for_system_time()?; // PAR
        self.skip_tablesample()?; // PAR
        let hints = self.parse_optional_table_hints()?;
        Ok(TableFactor::Table { name, alias, hints })
    }

    fn parse_optional_table_alias(&mut self) -> CasResult<Option<TableAlias>> {
        let name = if matches!(self.peek(), Token::As) {
            self.advance();
            self.expect_ident_any()?
        } else {
            match self.peek().clone() {
                Token::Ident(s)
                    if !s.starts_with('@')
                        && !self.is_stmt_start_ident()
                        // PAR: `FROM t TABLESAMPLE (..)` e `FROM t WINDOW w AS (..)` não são alias
                        && !(s.eq_ignore_ascii_case("tablesample"))
                        && !(s.eq_ignore_ascii_case("window")
                            && matches!(self.peek_at(1), Token::Ident(_))
                            && matches!(self.peek_at(2), Token::As))
                        && !((s.eq_ignore_ascii_case("pivot") || s.eq_ignore_ascii_case("unpivot"))
                            && matches!(self.peek_at(1), Token::LParen)) =>
                {
                    self.advance();
                    s
                }
                Token::QuotedIdent(s) => {
                    self.advance();
                    s
                }
                ref t if t.keyword_str().is_some() && !t.is_reserved_clause_keyword() => {
                    let s = t.keyword_str().unwrap().to_string();
                    self.advance();
                    s
                }
                _ => return Ok(None),
            }
        };

        let mut columns = Vec::new();
        if matches!(self.peek(), Token::LParen) {
            self.advance();
            loop {
                columns.push(self.expect_ident()?);
                if matches!(self.peek(), Token::Comma) {
                    self.advance();
                } else {
                    break;
                }
            }
            self.expect(&Token::RParen)?;
        }

        Ok(Some(TableAlias { name, columns }))
    }

    fn parse_optional_table_hints(&mut self) -> CasResult<Vec<String>> {
        let mut hints = Vec::new();
        if matches!(self.peek(), Token::With) && matches!(self.peek_at(1), Token::LParen) {
            self.advance(); // WITH
            self.advance(); // (
            loop {
                let hint = self.expect_ident_any()?;
                let index = hint.eq_ignore_ascii_case("INDEX");
                hints.push(hint);
                // Só INDEX guarda argumentos; as outras dicas continuam aceitas como antes.
                if matches!(self.peek(), Token::LParen) {
                    let start = self.pos + 1;
                    self.skip_balanced_parens()?;
                    if index {
                        let args = &self.toks[start..self.pos - 1];
                        if !args.iter().any(|token| matches!(token.token, Token::LParen | Token::RParen)) {
                            for item in args.split(|token| matches!(token.token, Token::Comma)) {
                                if let [token] = item { Self::push_index_hint(&mut hints, &token.token); }
                            }
                        }
                    }
                } else if matches!(self.peek(), Token::Eq) {
                    self.advance();
                    let arg = self.advance();
                    if index { Self::push_index_hint(&mut hints, &arg); }
                }
                if matches!(self.peek(), Token::Comma) {
                    self.advance();
                } else {
                    break;
                }
            }
            self.expect(&Token::RParen)?;
        }
        Ok(hints)
    }

    fn push_index_hint(hints: &mut Vec<String>, token: &Token) {
        match token {
            Token::Number(number) => hints.push(format!("INDEX#{number}")),
            Token::Ident(name) | Token::QuotedIdent(name) => hints.push(format!("INDEX={name}")),
            token => {
                if let Some(name) = token.keyword_str() { hints.push(format!("INDEX={name}")); }
            }
        }
    }

    /// PAR: `TABLESAMPLE [SYSTEM] (n [PERCENT|ROWS]) [REPEATABLE (seed)]`. ponytail: lido e ignorado
    /// (devolve todas as linhas; a amostragem do SQL Server é aleatória por página, então qualquer
    /// subconjunto é válido). Implementar no executor se algum teste exigir menos linhas.
    fn skip_tablesample(&mut self) -> CasResult<()> {
        if matches!(self.peek(), Token::Ident(s) if s.eq_ignore_ascii_case("tablesample")) {
            self.advance();
            if matches!(self.peek(), Token::Ident(s) if s.eq_ignore_ascii_case("system")) {
                self.advance();
            }
            self.skip_balanced_parens()?;
            if matches!(self.peek(), Token::Repeatable)
                || matches!(self.peek(), Token::Ident(s) if s.eq_ignore_ascii_case("repeatable"))
            {
                self.advance();
                self.skip_balanced_parens()?;
            }
        }
        Ok(())
    }

    /// PAR: `OPTION (RECOMPILE, MAXDOP n, ...)` após UPDATE/DELETE/INSERT/MERGE (dicas ignoradas).
    fn skip_option_hint(&mut self) -> CasResult<()> {
        if matches!(self.peek(), Token::Option) && matches!(self.peek_at(1), Token::LParen) {
            self.advance();
            self.skip_balanced_parens()?;
        }
        Ok(())
    }

    /// PAR: `FOR SYSTEM_TIME {AS OF e | ALL | FROM e TO e | BETWEEN e AND e | CONTAINED IN (e, e)}` (tabela temporal).
    /// ponytail: lido e ignorado (devolve as linhas correntes); implementar quando houver tabelas temporais.
    fn skip_for_system_time(&mut self) -> CasResult<()> {
        if matches!(self.peek(), Token::For)
            && matches!(self.peek_at(1), Token::Ident(s) if s.eq_ignore_ascii_case("system_time"))
        {
            self.advance();
            self.advance();
            match self.peek().clone() {
                Token::As => {
                    self.advance();
                    self.advance(); // OF
                    self.parse_unary()?;
                }
                Token::All => {
                    self.advance();
                }
                Token::From => {
                    self.advance();
                    self.parse_unary()?;
                    self.advance(); // TO
                    self.parse_unary()?;
                }
                Token::Between => {
                    self.advance();
                    self.parse_unary()?;
                    self.expect(&Token::And)?;
                    self.parse_unary()?;
                }
                Token::Ident(s) if s.eq_ignore_ascii_case("contained") => {
                    self.advance();
                    self.advance(); // IN
                    self.skip_balanced_parens()?;
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// PAR: dica de algoritmo de junção (`INNER HASH JOIN`, `LEFT LOOP JOIN`, `MERGE`, `REMOTE`), ignorada.
    fn skip_join_hint(&mut self) {
        if (matches!(self.peek(), Token::Merge)
            || matches!(self.peek(), Token::Ident(s) if matches!(s.to_ascii_lowercase().as_str(), "hash" | "loop" | "remote" | "merge")))
            && matches!(self.peek_at(1), Token::Join)
        {
            self.advance();
        }
    }

    /// PAR: `OPENJSON(js [, path]) WITH (col tipo ['$.p'] [AS JSON], ...)` reescrito como tabela derivada
    /// sobre `OPENJSON(js [, path])` (uma linha por elemento) com `CAST(JSON_VALUE(j.value, caminho) AS tipo)`
    /// ou `JSON_QUERY(j.value, caminho)` para `AS JSON`. Documento objeto vira array de 1 elemento.
    fn parse_openjson_with(&mut self, mut args: Vec<Expr>) -> CasResult<TableFactor> {
        self.expect(&Token::With)?;
        self.expect(&Token::LParen)?;
        let mut cols: Vec<(String, DataType, Option<String>, bool)> = Vec::new();
        loop {
            let name = self.expect_ident()?;
            let dt = self.parse_data_type()?;
            let path = if let Token::StringLit(p) | Token::NStringLit(p) = self.peek().clone() {
                self.advance();
                Some(p)
            } else {
                None
            };
            let mut as_json = false;
            if matches!(self.peek(), Token::As) && matches!(self.peek_at(1), Token::Json) {
                self.advance();
                self.advance();
                as_json = true;
            }
            cols.push((name, dt, path, as_json));
            if matches!(self.peek(), Token::Comma) {
                self.advance();
            } else {
                break;
            }
        }
        self.expect(&Token::RParen)?;
        let alias = self.parse_optional_table_alias()?;

        let call = |n: &str, a: Vec<Expr>| Expr::Function {
            name: ObjectName::single(n),
            distinct: false,
            args: a.into_iter().map(FunctionArg::Expr).collect(),
            over: None,
            within_group: Vec::new(),
        };
        let lit = |s: &str| Expr::Literal(Literal::String(s.to_string()));
        let mut doc = args.remove(0);
        if !args.is_empty() {
            doc = call("JSON_QUERY", vec![doc, args.remove(0)]);
        }
        // objeto => [objeto]
        let wrapped = Expr::Case {
            operand: None,
            when_clauses: vec![(
                Expr::Binary {
                    left: Box::new(call("LEFT", vec![call("LTRIM", vec![doc.clone()]), Expr::Literal(Literal::Int(1))])),
                    op: BinOp::Eq,
                    right: Box::new(lit("{")),
                },
                Expr::Binary {
                    left: Box::new(Expr::Binary { left: Box::new(lit("[")), op: BinOp::Add, right: Box::new(doc.clone()) }),
                    op: BinOp::Add,
                    right: Box::new(lit("]")),
                },
            )],
            else_result: Some(Box::new(doc)),
        };
        let item = || Expr::CompoundIdentifier(vec!["j".to_string(), "value".to_string()]);
        let projection = cols
            .into_iter()
            .map(|(name, dt, path, as_json)| {
                let p = path.unwrap_or_else(|| format!("$.{}", name));
                let expr = if as_json {
                    call("JSON_QUERY", vec![item(), lit(&p)])
                } else {
                    Expr::Cast {
                        expr: Box::new(call("JSON_VALUE", vec![item(), lit(&p)])),
                        data_type: dt,
                        try_cast: false,
                    }
                };
                SelectItem::Expr { expr, alias: Some(name) }
            })
            .collect();
        let inner = Select {
            distinct: false,
            top: None,
            projection,
            into: None,
            from: vec![TableWithJoins {
                relation: TableFactor::TableFunction {
                    name: ObjectName::single("OPENJSON"),
                    args: vec![wrapped],
                    alias: Some(TableAlias { name: "j".to_string(), columns: Vec::new() }),
                },
                joins: Vec::new(),
            }],
            where_clause: None,
            group_by: Vec::new(),
            having: None,
        };
        Ok(TableFactor::Derived {
            subquery: Box::new(Query {
                ctes: Vec::new(),
                body: SetExpr::Select(Box::new(inner)),
                order_by: Vec::new(),
                offset_fetch: None,
                for_clause: None,
                max_recursion: None,
            }),
            alias,
        })
    }

    fn parse_group_by_list(&mut self) -> CasResult<Vec<GroupByExpr>> {
        let mut items = Vec::new();
        loop {
            if matches!(self.peek(), Token::Rollup) && matches!(self.peek_at(1), Token::LParen) {
                self.advance();
                let exprs = self.parse_paren_expr_list()?;
                items.push(GroupByExpr::Rollup(exprs));
            } else if matches!(self.peek(), Token::Cube) && matches!(self.peek_at(1), Token::LParen)
            {
                self.advance();
                let exprs = self.parse_paren_expr_list()?;
                items.push(GroupByExpr::Cube(exprs));
            } else if matches!(self.peek(), Token::Grouping)
                && matches!(self.peek_at(1), Token::Sets)
            {
                self.advance();
                self.advance();
                self.expect(&Token::LParen)?;
                let mut sets = Vec::new();
                loop {
                    if matches!(self.peek(), Token::LParen) {
                        sets.push(self.parse_paren_expr_list()?);
                    } else {
                        sets.push(vec![self.parse_expr()?]);
                    }
                    if matches!(self.peek(), Token::Comma) {
                        self.advance();
                    } else {
                        break;
                    }
                }
                self.expect(&Token::RParen)?;
                items.push(GroupByExpr::GroupingSets(sets));
            } else {
                items.push(GroupByExpr::Expr(self.parse_expr()?));
            }

            if matches!(self.peek(), Token::Comma) {
                self.advance();
            } else {
                break;
            }
        }
        Ok(items)
    }

    fn parse_paren_expr_list(&mut self) -> CasResult<Vec<Expr>> {
        self.expect(&Token::LParen)?;
        let mut exprs = Vec::new();
        if !matches!(self.peek(), Token::RParen) {
            loop {
                exprs.push(self.parse_expr()?);
                if matches!(self.peek(), Token::Comma) {
                    self.advance();
                } else {
                    break;
                }
            }
        }
        self.expect(&Token::RParen)?;
        Ok(exprs)
    }

    pub(crate) fn parse_order_by_list(&mut self) -> CasResult<Vec<OrderByExpr>> {
        let mut items = Vec::new();
        loop {
            let expr = self.parse_expr()?;
            let asc = if matches!(self.peek(), Token::Asc) {
                self.advance();
                Some(true)
            } else if matches!(self.peek(), Token::Desc) {
                self.advance();
                Some(false)
            } else {
                None
            };
            items.push(OrderByExpr { expr, asc });
            if matches!(self.peek(), Token::Comma) {
                self.advance();
            } else {
                break;
            }
        }
        Ok(items)
    }

    fn parse_for_clause(&mut self) -> CasResult<ForClause> {
        self.expect(&Token::For)?;
        match self.peek() {
            Token::Json => {
                self.advance();
                let mode = match self.peek() {
                    Token::Path => {
                        self.advance();
                        ForJsonMode::Path
                    }
                    Token::Auto => {
                        self.advance();
                        ForJsonMode::Auto
                    }
                    other => {
                        return Err(self.error(format!(
                            "expected PATH or AUTO after FOR JSON, got {:?}",
                            other
                        )))
                    }
                };
                let mut options = Vec::new();
                while matches!(self.peek(), Token::Comma) {
                    self.advance();
                    options.push(self.parse_for_option_text()?);
                }
                Ok(ForClause::Json { mode, options })
            }
            Token::Xml => {
                self.advance();
                let mode = match self.peek() {
                    Token::Path => {
                        self.advance();
                        ForXmlMode::Path
                    }
                    Token::Raw => {
                        self.advance();
                        ForXmlMode::Raw
                    }
                    Token::Auto => {
                        self.advance();
                        ForXmlMode::Auto
                    }
                    Token::Explicit => {
                        self.advance();
                        ForXmlMode::Explicit
                    }
                    other => {
                        return Err(self.error(format!(
                            "expected PATH, RAW, AUTO, or EXPLICIT after FOR XML, got {:?}",
                            other
                        )))
                    }
                };
                let element_name = if matches!(self.peek(), Token::LParen) {
                    self.advance();
                    let name = self.expect_string_lit()?;
                    self.expect(&Token::RParen)?;
                    Some(name)
                } else {
                    None
                };
                let mut options = Vec::new();
                while matches!(self.peek(), Token::Comma) {
                    self.advance();
                    options.push(self.parse_for_option_text()?);
                }
                Ok(ForClause::Xml {
                    mode,
                    element_name,
                    options,
                })
            }
            other => Err(self.error(format!("expected JSON or XML after FOR, got {:?}", other))),
        }
    }

    fn parse_for_option_text(&mut self) -> CasResult<String> {
        let mut s = self.expect_ident_any()?;
        if matches!(self.peek(), Token::LParen) {
            self.advance();
            s.push('(');
            if let Token::StringLit(inner) | Token::NStringLit(inner) = self.peek().clone() {
                self.advance();
                s.push('\'');
                s.push_str(&inner);
                s.push('\'');
            } else {
                s.push_str(&self.expect_ident_any()?);
            }
            self.expect(&Token::RParen)?;
            s.push(')');
        }
        Ok(s)
    }

    // ========================================================================
    // DML: INSERT, UPDATE, DELETE, MERGE, TRUNCATE
    // ========================================================================

    fn parse_output_clause(&mut self) -> CasResult<OutputClause> {
        self.expect(&Token::Output)?;
        let mut items = Vec::new();
        self.in_output = true;
        loop {
            items.push(self.parse_select_item()?);
            if matches!(self.peek(), Token::Comma) {
                self.advance();
            } else {
                break;
            }
        }
        self.in_output = false;
        let mut into_table = None;
        let mut into_columns = Vec::new();
        if matches!(self.peek(), Token::Into) {
            self.advance();
            into_table = Some(self.parse_object_name()?);
            if matches!(self.peek(), Token::LParen) {
                self.advance();
                loop {
                    into_columns.push(self.expect_ident()?);
                    if matches!(self.peek(), Token::Comma) {
                        self.advance();
                    } else {
                        break;
                    }
                }
                self.expect(&Token::RParen)?;
            }
        }
        Ok(OutputClause {
            items,
            into_table,
            into_columns,
        })
    }

    fn parse_values_rows(&mut self) -> CasResult<Vec<Vec<Expr>>> {
        self.expect(&Token::Values)?;
        let mut rows = Vec::new();
        loop {
            self.expect(&Token::LParen)?;
            let mut row = Vec::new();
            if !matches!(self.peek(), Token::RParen) {
                loop {
                    row.push(self.parse_expr()?);
                    if matches!(self.peek(), Token::Comma) {
                        self.advance();
                    } else {
                        break;
                    }
                }
            }
            self.expect(&Token::RParen)?;
            rows.push(row);
            if matches!(self.peek(), Token::Comma) {
                self.advance();
            } else {
                break;
            }
        }
        Ok(rows)
    }

    fn parse_insert(&mut self, ctes: Vec<Cte>) -> CasResult<Statement> {
        self.expect(&Token::Insert)?;
        // PAR: `INSERT TOP (n) [INTO]` (TOP lido e ignorado)
        if matches!(self.peek(), Token::Top) {
            self.parse_top_clause()?;
        }
        self.consume_if(&Token::Into);
        let table = self.parse_object_name()?;
        self.parse_optional_table_hints()?; // PAR: `INSERT t WITH (TABLOCK)`

        let mut columns = Vec::new();
        if matches!(self.peek(), Token::LParen)
            && !matches!(self.peek_at(1), Token::Select | Token::With)
        {
            self.advance();
            loop {
                columns.push(self.expect_ident()?);
                if matches!(self.peek(), Token::Comma) {
                    self.advance();
                } else {
                    break;
                }
            }
            self.expect(&Token::RParen)?;
        }

        let output = if matches!(self.peek(), Token::Output) {
            Some(self.parse_output_clause()?)
        } else {
            None
        };

        let source = match self.peek() {
            Token::Values => InsertSource::Values(self.parse_values_rows()?),
            Token::Select | Token::With | Token::LParen => {
                InsertSource::Query(Box::new(self.parse_query()?))
            }
            Token::Default => {
                self.advance();
                self.expect(&Token::Values)?;
                InsertSource::DefaultValues
            }
            Token::Exec | Token::Execute => InsertSource::Exec(self.parse_exec()?),
            other => {
                return Err(self.error(format!(
                    "expected VALUES, SELECT, DEFAULT VALUES, or EXEC in INSERT, got {:?}",
                    other
                )))
            }
        };

        self.skip_option_hint()?; // PAR
        Ok(Statement::Insert {
            ctes,
            table,
            columns,
            output,
            source,
        })
    }

    fn parse_assignments(&mut self) -> CasResult<Vec<Assignment>> {
        let mut assignments = Vec::new();
        loop {
            let target = self.parse_name_parts()?;
            if target.parts.len() >= 2 && matches!(self.peek(), Token::LParen) {
                let mut parts = target.parts;
                let member = parts.pop().unwrap();
                let receiver = if parts.len() == 1 { Expr::Identifier(parts[0].clone()) } else { Expr::CompoundIdentifier(parts.clone()) };
                let value = expr::udt_member_expr("mutate", member, receiver, self.parse_paren_expr_list()?);
                assignments.push(Assignment { target: ObjectName::from_parts(parts), op: AssignOp::Eq, value });
                if self.consume_if(&Token::Comma) { continue; }
                break;
            }
            let op = self
                .parse_assign_op()
                .ok_or_else(|| self.error(format!("expected assignment operator, got {:?}", self.peek())))?;
            // `SET @v = coluna = expressão` (Learn, UPDATE): a variável e a coluna recebem a expressão. Antes virava
            // `@v = (coluna = expressão)`, a coluna não mudava e `@v` recebia a comparação (NEO5A r19).
            // ponytail: a expressão é avaliada duas vezes (coluna e variável); com NEWID()/RAND() os dois valores diferem.
            if target.name().starts_with('@')
                && op == AssignOp::Eq
                && matches!(self.peek(), Token::Ident(s) if !s.starts_with('@'))
                && matches!(self.peek_at(1), Token::Eq)
            {
                let coluna = self.parse_name_parts()?;
                self.expect(&Token::Eq)?;
                let value = self.parse_expr()?;
                assignments.push(Assignment { target: coluna, op: AssignOp::Eq, value: value.clone() });
                assignments.push(Assignment { target, op, value });
                if matches!(self.peek(), Token::Comma) {
                    self.advance();
                    continue;
                }
                break;
            }
            let value = self.parse_expr()?;
            assignments.push(Assignment { target, op, value });
            if matches!(self.peek(), Token::Comma) {
                self.advance();
            } else {
                break;
            }
        }
        Ok(assignments)
    }

    fn parse_update(&mut self, ctes: Vec<Cte>) -> CasResult<Statement> {
        self.expect(&Token::Update)?;
        let top = if matches!(self.peek(), Token::Top) {
            Some(self.parse_top_clause()?)
        } else {
            None
        };
        let target = self.parse_object_name()?;
        self.parse_optional_table_hints()?; // PAR: `UPDATE t WITH (ROWLOCK) SET`
        self.expect(&Token::Set)?;
        let assignments = self.parse_assignments()?;

        let output = if matches!(self.peek(), Token::Output) {
            Some(self.parse_output_clause()?)
        } else {
            None
        };

        let from = if matches!(self.peek(), Token::From) {
            self.advance();
            self.parse_from_list()?
        } else {
            Vec::new()
        };

        let where_clause = if matches!(self.peek(), Token::Where) {
            self.advance();
            Some(self.parse_expr()?)
        } else {
            None
        };
        self.skip_option_hint()?; // PAR

        Ok(Statement::Update {
            ctes,
            top,
            target,
            assignments,
            output,
            from,
            where_clause,
        })
    }

    fn parse_delete(&mut self, ctes: Vec<Cte>) -> CasResult<Statement> {
        self.expect(&Token::Delete)?;
        let top = if matches!(self.peek(), Token::Top) {
            Some(self.parse_top_clause()?)
        } else {
            None
        };
        self.consume_if(&Token::From);
        let target = self.parse_object_name()?;
        self.parse_optional_table_hints()?; // PAR: `DELETE FROM t WITH (TABLOCK)`

        let output = if matches!(self.peek(), Token::Output) {
            Some(self.parse_output_clause()?)
        } else {
            None
        };

        let from = if matches!(self.peek(), Token::From) {
            self.advance();
            self.parse_from_list()?
        } else {
            Vec::new()
        };

        let where_clause = if matches!(self.peek(), Token::Where) {
            self.advance();
            Some(self.parse_expr()?)
        } else {
            None
        };
        self.skip_option_hint()?; // PAR

        Ok(Statement::Delete {
            ctes,
            top,
            target,
            output,
            from,
            where_clause,
        })
    }

    fn parse_merge(&mut self, ctes: Vec<Cte>) -> CasResult<Statement> {
        self.expect(&Token::Merge)?;
        self.consume_if(&Token::Into);
        let target = self.parse_object_name()?;
        self.parse_optional_table_hints()?;

        let target_alias = if matches!(self.peek(), Token::As) {
            self.advance();
            Some(self.expect_ident_any()?)
        } else if !matches!(self.peek(), Token::Using) {
            match self.peek().clone() {
                Token::Ident(s) | Token::QuotedIdent(s) if !self.is_stmt_start_ident() => {
                    self.advance();
                    Some(s)
                }
                ref t if t.keyword_str().is_some() && !t.is_reserved_clause_keyword() => {
                    let s = t.keyword_str().unwrap().to_string();
                    self.advance();
                    Some(s)
                }
                _ => None,
            }
        } else {
            None
        };

        self.parse_optional_table_hints()?;
        self.expect(&Token::Using)?;
        let source = self.parse_table_factor()?;
        self.expect(&Token::On)?;
        let on = self.parse_expr()?;

        let mut clauses = Vec::new();
        while matches!(self.peek(), Token::When) {
            self.advance();
            if matches!(self.peek(), Token::Matched) {
                self.advance();
                let condition = if matches!(self.peek(), Token::And) {
                    self.advance();
                    Some(self.parse_expr()?)
                } else {
                    None
                };
                self.expect(&Token::Then)?;
                let action = self.parse_merge_matched_action()?;
                clauses.push(MergeClause::Matched { condition, action });
            } else if matches!(self.peek(), Token::Not) {
                self.advance();
                self.expect(&Token::Matched)?;
                let mut by_source = false;
                if matches!(self.peek(), Token::By) {
                    self.advance();
                    if matches!(self.peek(), Token::Source) {
                        self.advance();
                        by_source = true;
                    } else if matches!(self.peek(), Token::Target) {
                        self.advance();
                    } else {
                        return Err(self.error("expected SOURCE or TARGET after BY in MERGE"));
                    }
                }
                let condition = if matches!(self.peek(), Token::And) {
                    self.advance();
                    Some(self.parse_expr()?)
                } else {
                    None
                };
                self.expect(&Token::Then)?;
                if by_source {
                    let action = self.parse_merge_matched_action()?;
                    clauses.push(MergeClause::NotMatchedBySource { condition, action });
                } else {
                    self.expect(&Token::Insert)?;
                    let mut columns = Vec::new();
                    if matches!(self.peek(), Token::LParen) {
                        self.advance();
                        loop {
                            columns.push(self.expect_ident()?);
                            if matches!(self.peek(), Token::Comma) {
                                self.advance();
                            } else {
                                break;
                            }
                        }
                        self.expect(&Token::RParen)?;
                    }
                    let (values, default_values) = if matches!(self.peek(), Token::Default) {
                        self.advance();
                        self.expect(&Token::Values)?;
                        (Vec::new(), true)
                    } else {
                        self.expect(&Token::Values)?;
                        (self.parse_paren_expr_list()?, false)
                    };
                    clauses.push(MergeClause::NotMatchedByTarget {
                        condition,
                        columns,
                        values,
                        default_values,
                    });
                }
            } else {
                return Err(self.error("expected MATCHED or NOT MATCHED after WHEN in MERGE"));
            }
        }

        let output = if matches!(self.peek(), Token::Output) {
            Some(self.parse_output_clause()?)
        } else {
            None
        };
        self.skip_option_hint()?; // PAR

        Ok(Statement::Merge {
            ctes,
            target,
            target_alias,
            source,
            on,
            clauses,
            output,
        })
    }

    fn parse_merge_matched_action(&mut self) -> CasResult<MergeMatchedAction> {
        match self.peek() {
            Token::Update => {
                self.advance();
                self.expect(&Token::Set)?;
                Ok(MergeMatchedAction::Update(self.parse_assignments()?))
            }
            Token::Delete => {
                self.advance();
                Ok(MergeMatchedAction::Delete)
            }
            other => Err(self.error(format!(
                "expected UPDATE SET or DELETE in MERGE THEN clause, got {:?}",
                other
            ))),
        }
    }

    fn parse_truncate(&mut self) -> CasResult<Statement> {
        self.expect(&Token::Truncate)?;
        self.expect(&Token::Table)?;
        let table = self.parse_object_name()?;
        // PAR: `WITH (PARTITIONS (1, 2 TO 4))` (sem partições: lido e ignorado; trunca a tabela toda)
        if matches!(self.peek(), Token::With) && matches!(self.peek_at(1), Token::LParen) {
            self.advance();
            self.skip_balanced_parens()?;
        }
        Ok(Statement::TruncateTable { table })
    }

    // ========================================================================
    // DDL: CREATE / ALTER / DROP
    // ========================================================================

    fn parse_create(&mut self) -> CasResult<Statement> {
        let or_alter = if matches!(self.peek(), Token::Or) && matches!(self.peek_at(1), Token::Alter)
        {
            self.advance();
            self.advance();
            true
        } else {
            false
        };

        match self.peek() {
            Token::Ident(_) if !or_alter && self.is_broker_ddl() => self.parse_broker_ddl("CREATE"),
            Token::Ident(_) if !or_alter && self.broker_is("assembly") => self.parse_create_assembly(),
            Token::Ident(_) if !or_alter && self.broker_is("aggregate") => self.parse_create_aggregate(),
            Token::Database => self.parse_create_database(),
            Token::Table => self.parse_create_table(),
            Token::Unique | Token::Clustered | Token::NonClustered | Token::Index => {
                self.parse_create_index()
            }
            Token::View => self.parse_create_view(or_alter),
            Token::Schema => self.parse_create_schema(),
            Token::Procedure | Token::Proc => self.parse_create_procedure(or_alter),
            Token::Function => self.parse_create_function(or_alter),
            Token::Trigger => self.parse_create_trigger(or_alter),
            Token::Sequence => self.parse_create_sequence(),
            Token::Synonym => self.parse_create_synonym(),
            Token::Login => self.parse_create_login(),
            Token::User => self.parse_create_user(),
            Token::Role => self.parse_create_role(),
            // SEC: CREATE SERVER ROLE r [AUTHORIZATION owner]
            Token::Ident(s)
                if s.eq_ignore_ascii_case("server") && matches!(self.peek_at(1), Token::Role) =>
            {
                self.advance();
                let Statement::CreateRole {
                    name,
                    authorization,
                } = self.parse_create_role()?
                else {
                    unreachable!()
                };
                Ok(Statement::CreateServerRole {
                    name,
                    authorization,
                })
            }
            // SEC: CREATE MASTER KEY / CERTIFICATE / SYMMETRIC KEY / ASYMMETRIC KEY
            Token::Ident(s) if Self::is_crypto_kind_word(s) => self.parse_crypto_ddl("CREATE"),
            Token::Ident(_) if self.is_availability_word(0, "availability") => self.parse_create_availability_group(),
            // PAR: CREATE TYPE (alias / TABLE type)
            Token::Ident(s) if s.eq_ignore_ascii_case("type") => self.parse_create_type(),
            // PAR: CREATE [NONCLUSTERED|CLUSTERED] COLUMNSTORE INDEX é lido como índice comum (ver parse_create_index)
            Token::Ident(s) if s.eq_ignore_ascii_case("columnstore") => self.parse_create_index(),
            // PAR: CREATE STATISTICS st ON t (cols) [WITH ...]: como o UPDATE STATISTICS
            Token::Ident(s) if s.eq_ignore_ascii_case("statistics") => {
                self.advance();
                self.expect_ident()?;
                self.expect(&Token::On)?;
                let table = self.parse_object_name()?;
                self.skip_to_statement_end();
                Ok(Self::statistics(table))
            }
            other => Err(self.error(format!(
                "unsupported CREATE target: {:?}",
                other
            ))),
        }
    }

    /// PAR: descarta tokens até o fim do comando (`;`, GO, EOF ou início de outro comando).
    fn skip_to_statement_end(&mut self) {
        let mut depth = 0usize;
        loop {
            match self.peek() {
                Token::Eof | Token::Go => break,
                Token::Semicolon if depth == 0 => break,
                Token::LParen => depth += 1,
                Token::RParen => depth = depth.saturating_sub(1),
                _ => {}
            }
            self.advance();
        }
    }

    /// PAR: `CREATE TYPE [s.]t FROM base [NULL|NOT NULL]` | `CREATE TYPE [s.]t AS TABLE (...)`.
    fn parse_create_type(&mut self) -> CasResult<Statement> {
        self.advance(); // TYPE
        let name = self.parse_object_name()?;
        if self.broker_is("external") {
            return self.parse_create_external_type(name);
        }
        if matches!(self.peek(), Token::As) {
            self.advance();
            self.expect(&Token::Table)?;
            let table = self.parse_table_elements()?;
            return Ok(Statement::CreateType { name, base: None, not_null: false, table: Some(table) });
        }
        self.expect(&Token::From)?;
        let base = self.parse_data_type()?;
        let mut not_null = false;
        if matches!(self.peek(), Token::Not) && matches!(self.peek_at(1), Token::Null) {
            self.advance();
            self.advance();
            not_null = true;
        } else if matches!(self.peek(), Token::Null) {
            self.advance();
        }
        Ok(Statement::CreateType { name, base: Some(base), not_null, table: None })
    }

    fn parse_create_database(&mut self) -> CasResult<Statement> {
        self.expect(&Token::Database)?;
        let name = self.expect_ident()?;
        let mut options = Vec::new();
        let mut files = Vec::new();
        let mut depth = 0usize;
        let mut attach: Option<bool> = None;
        let mut ledger = false;
        let mut collation = None;
        while !matches!(self.peek(), Token::Eof | Token::Semicolon | Token::Go) {
            ledger |= depth == 0 && Self::ledger_on(&self.toks[self.pos..]);
            match self.peek() {
                Token::LParen => depth += 1,
                Token::RParen => depth = depth.saturating_sub(1),
                Token::Collate if depth == 0 => {
                    options.push(format!("{:?}", self.advance()));
                    options.push(format!("{:?}", self.peek()));
                    collation = Some(self.expect_ident()?);
                    continue;
                }
                // C2: COMPATIBILITY_LEVEL não é opção de CREATE DATABASE (só de ALTER DATABASE) => 102 nele.
                // https://learn.microsoft.com/en-us/sql/t-sql/statements/create-database-transact-sql?view=sql-server-ver17
                Token::Ident(s) if depth == 0 && s.eq_ignore_ascii_case("compatibility_level") => {
                    return Err(self.error("COMPATIBILITY_LEVEL is not a CREATE DATABASE option"));
                }
                Token::Ident(s)
                    if depth > 0
                        && s.eq_ignore_ascii_case("filename")
                        && matches!(self.peek_at(1), Token::Eq)
                        && matches!(self.peek_at(2), Token::StringLit(_) | Token::NStringLit(_)) =>
                {
                    self.advance();
                    self.advance();
                    files.push(self.expect_string_lit()?);
                    continue;
                }
                Token::For if depth == 0 && attach.is_none() => {
                    if let Token::Ident(s) = self.peek_at(1) {
                        if s.eq_ignore_ascii_case("attach") {
                            attach = Some(false);
                        } else if s.eq_ignore_ascii_case("attach_rebuild_log") {
                            attach = Some(true);
                        }
                    }
                }
                _ => {}
            }
            options.push(format!("{:?}", self.advance()));
        }
        // ponytail: LEDGER com FOR ATTACH é recusado já no parser; a AST do ATTACH não guarda a opção.
        if ledger && attach.is_some() {
            return Ok(self.broker_unsupported("FOR ATTACH WITH LEDGER = ON"));
        }
        match attach {
            Some(rebuild_log) => Ok(Statement::AttachDatabase { name, files, rebuild_log }),
            None => Ok(Statement::CreateDatabase { name, options, ledger, collation }),
        }
    }

    fn parse_create_table(&mut self) -> CasResult<Statement> {
        self.expect(&Token::Table)?;
        let name = self.parse_object_name()?;
        self.inline_indexes.clear();
        self.temporal_seen = false;
        self.ledger = None;
        let (columns, constraints) = self.parse_table_elements()?;
        let idxs = std::mem::take(&mut self.inline_indexes);
        // W1: `ON [PRIMARY]`, `TEXTIMAGE_ON [PRIMARY]`, `WITH (...)` are accepted and ignored
        self.skip_storage_options()?;
        let ledger = self.ledger.take();
        // Com LEDGER = ON, versionamento e período fazem parte da tabela ledger atualizável.
        if std::mem::take(&mut self.temporal_seen) && ledger.as_ref().is_none_or(|options| options.disabled) {
            return Ok(Self::temporal_unsupported(&format!("CREATE TABLE '{}' with PERIOD FOR SYSTEM_TIME / SYSTEM_VERSIONING", name.full_name())));
        }
        let create = Statement::CreateTable {
            name: name.clone(),
            columns,
            constraints,
            ledger,
        };
        if idxs.is_empty() {
            return Ok(create);
        }
        // CAT2: inline `INDEX ix (col)` => CREATE TABLE seguido de CREATE INDEX (um Block).
        let mut v = vec![create];
        for (iname, clustered, cols, include, where_clause) in idxs {
            v.push(Statement::CreateIndex {
                unique: false,
                clustered,
                drop_existing: false,
                name: iname,
                table: name.clone(),
                columns: cols,
                include,
                where_clause,
            });
        }
        Ok(Statement::Block(v))
    }

    fn parse_table_elements(&mut self) -> CasResult<(Vec<ColumnDef>, Vec<TableConstraint>)> {
        self.expect(&Token::LParen)?;
        let mut columns = Vec::new();
        let mut constraints = Vec::new();

        while !matches!(self.peek(), Token::RParen | Token::Eof) {
            if matches!(self.peek(), Token::Index) {
                // CAT2: `INDEX ix [CLUSTERED|NONCLUSTERED] (col [ASC|DESC], ...) [WITH (...)]`
                self.advance();
                let iname = self.expect_ident()?;
                let clustered = self.parse_optional_clustered();
                self.expect(&Token::LParen)?;
                let cols = self.parse_order_by_list()?;
                self.expect(&Token::RParen)?;
                // PAR: `INCLUDE (c, ...)` e `WHERE filtro`
                let mut include = Vec::new();
                if matches!(self.peek(), Token::Include) {
                    self.advance();
                    self.expect(&Token::LParen)?;
                    loop {
                        include.push(self.expect_ident()?);
                        if matches!(self.peek(), Token::Comma) {
                            self.advance();
                        } else {
                            break;
                        }
                    }
                    self.expect(&Token::RParen)?;
                }
                let where_clause = if matches!(self.peek(), Token::Where) {
                    self.advance();
                    Some(self.parse_expr()?)
                } else {
                    None
                };
                self.skip_storage_options()?;
                self.inline_indexes.push((iname, clustered, cols, include, where_clause));
            } else if matches!(self.peek(), Token::Ident(s) if s.eq_ignore_ascii_case("period"))
                && matches!(self.peek_at(1), Token::For)
            {
                // PAR: `PERIOD FOR SYSTEM_TIME (inicio, fim)` (tabela temporal: só parse)
                self.advance();
                self.advance();
                self.advance(); // SYSTEM_TIME
                self.skip_balanced_parens()?;
                self.temporal_seen = true;
            } else if self.is_table_constraint_start() {
                constraints.push(self.parse_table_constraint()?);
            } else {
                columns.push(self.parse_column_def()?);
            }
            if matches!(self.peek(), Token::Comma) {
                self.advance();
            } else {
                break;
            }
        }

        self.expect(&Token::RParen)?;
        Ok((columns, constraints))
    }

    fn is_table_constraint_start(&self) -> bool {
        matches!(
            self.peek(),
            Token::Constraint | Token::Primary | Token::Unique | Token::Foreign | Token::Check
        )
    }

    fn parse_column_def(&mut self) -> CasResult<ColumnDef> {
        let name = self.expect_ident()?;

        // Computed column: `col AS (expr) [PERSISTED]`
        if matches!(self.peek(), Token::As) {
            self.advance();
            let expr = self.parse_expr()?;
            let persisted = self.consume_if(&Token::Persisted);
            let (constraints, generated) = self.parse_column_constraints()?;
            return Ok(ColumnDef {
                name,
                data_type: None,
                computed: Some(ComputedColumn { expr, persisted }),
                constraints,
                generated,
            });
        }

        let data_type = self.parse_data_type()?;
        let (constraints, generated) = self.parse_column_constraints()?;
        Ok(ColumnDef {
            name,
            data_type: Some(data_type),
            computed: None,
            constraints,
            generated,
        })
    }

    fn parse_column_constraints(&mut self) -> CasResult<(Vec<ColumnConstraint>, Option<LedgerGenerated>)> {
        let mut constraints = Vec::new();
        let mut generated = None;
        loop {
            match self.peek() {
                Token::Comma | Token::RParen | Token::Semicolon | Token::Eof => break,
                // W1: ROWGUIDCOL / SPARSE / FILESTREAM column attributes are accepted and ignored
                Token::Ident(s)
                    if s.eq_ignore_ascii_case("rowguidcol")
                        || s.eq_ignore_ascii_case("sparse")
                        || s.eq_ignore_ascii_case("filestream") =>
                {
                    self.advance();
                }
                // PAR: `GENERATED ALWAYS AS ROW START|END [HIDDEN]` (coluna de período temporal: só parse)
                Token::Ident(s)
                    if s.eq_ignore_ascii_case("generated")
                        && matches!(self.peek_at(1), Token::Ident(a) if a.eq_ignore_ascii_case("always")) =>
                {
                    self.advance();
                    self.advance();
                    self.expect(&Token::As)?;
                    if self.broker_is("transaction_id") || self.broker_is("sequence_number") {
                        generated = Some(self.parse_ledger_generated()?);
                        continue;
                    }
                    self.advance(); // ROW
                    self.advance(); // START | END
                    if matches!(self.peek(), Token::Ident(h) if h.eq_ignore_ascii_case("hidden")) {
                        self.advance();
                    }
                    self.temporal_seen = true;
                }
                // W1: `NOT FOR REPLICATION` (after IDENTITY / FK / CHECK)
                Token::Not if matches!(self.peek_at(1), Token::For) => {
                    self.advance();
                    self.advance();
                    if matches!(self.peek(), Token::Ident(s) if s.eq_ignore_ascii_case("replication")) {
                        self.advance();
                    }
                }
                Token::Constraint => {
                    self.advance();
                    let cname = self.expect_ident()?;
                    let inner = self.parse_single_column_constraint()?;
                    constraints.push(ColumnConstraint::Named {
                        name: cname,
                        constraint: Box::new(inner),
                    });
                }
                _ => {
                    if let Some(c) = self.try_parse_single_column_constraint()? {
                        constraints.push(c);
                    } else {
                        break;
                    }
                }
            }
        }
        Ok((constraints, generated))
    }

    fn parse_single_column_constraint(&mut self) -> CasResult<ColumnConstraint> {
        self.try_parse_single_column_constraint()?
            .ok_or_else(|| self.error(format!("expected column constraint, got {:?}", self.peek())))
    }

    fn try_parse_single_column_constraint(&mut self) -> CasResult<Option<ColumnConstraint>> {
        match self.peek() {
            Token::Not if matches!(self.peek_at(1), Token::Null) => {
                self.advance();
                self.advance();
                Ok(Some(ColumnConstraint::NotNull))
            }
            Token::Null => {
                self.advance();
                Ok(Some(ColumnConstraint::Null))
            }
            Token::Primary => {
                self.advance();
                self.expect(&Token::Key)?;
                let clustered = self.parse_optional_clustered();
                self.skip_storage_options()?;
                Ok(Some(ColumnConstraint::PrimaryKey { clustered }))
            }
            Token::Unique => {
                self.advance();
                let clustered = self.parse_optional_clustered();
                self.skip_storage_options()?;
                Ok(Some(ColumnConstraint::Unique { clustered }))
            }
            Token::Identity => {
                self.advance();
                let (seed, increment) = if matches!(self.peek(), Token::LParen) {
                    self.advance();
                    let seed = self.expect_signed_i64()?;
                    self.expect(&Token::Comma)?;
                    let inc = self.expect_signed_i64()?;
                    self.expect(&Token::RParen)?;
                    (seed, inc)
                } else {
                    (1, 1)
                };
                Ok(Some(ColumnConstraint::Identity { seed, increment }))
            }
            Token::Default => {
                self.advance();
                let expr = self.parse_expr()?;
                Ok(Some(ColumnConstraint::Default(expr)))
            }
            Token::Check => {
                self.advance();
                self.expect(&Token::LParen)?;
                let expr = self.parse_expr()?;
                self.expect(&Token::RParen)?;
                Ok(Some(ColumnConstraint::Check(expr)))
            }
            Token::Foreign | Token::References => {
                if matches!(self.peek(), Token::Foreign) {
                    self.advance();
                    self.expect(&Token::Key)?;
                }
                self.expect(&Token::References)?;
                let ref_table = self.parse_object_name()?;
                let mut ref_columns = Vec::new();
                if matches!(self.peek(), Token::LParen) {
                    self.advance();
                    loop {
                        ref_columns.push(self.expect_ident()?);
                        if matches!(self.peek(), Token::Comma) {
                            self.advance();
                        } else {
                            break;
                        }
                    }
                    self.expect(&Token::RParen)?;
                }
                let (on_delete, on_update) = self.parse_referential_actions()?;
                Ok(Some(ColumnConstraint::ForeignKey {
                    ref_table,
                    ref_columns,
                    on_delete,
                    on_update,
                }))
            }
            Token::Collate => {
                self.advance();
                let col = self.expect_ident()?;
                Ok(Some(ColumnConstraint::Collate(col)))
            }
            _ => Ok(None),
        }
    }

    fn parse_optional_clustered(&mut self) -> Option<bool> {
        if matches!(self.peek(), Token::Clustered) {
            self.advance();
            Some(true)
        } else if matches!(self.peek(), Token::NonClustered) {
            self.advance();
            Some(false)
        } else {
            None
        }
    }

    fn parse_referential_actions(
        &mut self,
    ) -> CasResult<(Option<ReferentialAction>, Option<ReferentialAction>)> {
        let mut on_delete = None;
        let mut on_update = None;
        while matches!(self.peek(), Token::On) {
            self.advance();
            let is_delete = match self.peek() {
                Token::Delete => {
                    self.advance();
                    true
                }
                Token::Update => {
                    self.advance();
                    false
                }
                other => {
                    return Err(self.error(format!(
                        "expected DELETE or UPDATE after ON, got {:?}",
                        other
                    )))
                }
            };
            let action = match self.peek() {
                Token::Cascade => {
                    self.advance();
                    ReferentialAction::Cascade
                }
                Token::No => {
                    self.advance();
                    self.expect(&Token::Action)?;
                    ReferentialAction::NoAction
                }
                Token::Set => {
                    self.advance();
                    if matches!(self.peek(), Token::Null) {
                        self.advance();
                        ReferentialAction::SetNull
                    } else if matches!(self.peek(), Token::Default) {
                        self.advance();
                        ReferentialAction::SetDefault
                    } else {
                        return Err(self.error("expected NULL or DEFAULT after SET"));
                    }
                }
                other => {
                    return Err(self.error(format!(
                        "expected CASCADE, NO ACTION, SET NULL, or SET DEFAULT, got {:?}",
                        other
                    )))
                }
            };
            if is_delete {
                on_delete = Some(action);
            } else {
                on_update = Some(action);
            }
        }
        Ok((on_delete, on_update))
    }

    fn parse_table_constraint(&mut self) -> CasResult<TableConstraint> {
        let name = if matches!(self.peek(), Token::Constraint) {
            self.advance();
            Some(self.expect_ident()?)
        } else {
            None
        };

        match self.peek() {
            Token::Primary => {
                self.advance();
                self.expect(&Token::Key)?;
                let clustered = self.parse_optional_clustered();
                self.expect(&Token::LParen)?;
                let columns = self.parse_order_by_list()?;
                self.expect(&Token::RParen)?;
                self.skip_storage_options()?;
                Ok(TableConstraint::PrimaryKey {
                    name,
                    clustered,
                    columns,
                })
            }
            Token::Unique => {
                self.advance();
                let clustered = self.parse_optional_clustered();
                self.expect(&Token::LParen)?;
                let columns = self.parse_order_by_list()?;
                self.expect(&Token::RParen)?;
                self.skip_storage_options()?;
                Ok(TableConstraint::Unique {
                    name,
                    clustered,
                    columns,
                })
            }
            Token::Foreign => {
                self.advance();
                self.expect(&Token::Key)?;
                self.expect(&Token::LParen)?;
                let mut columns = Vec::new();
                loop {
                    columns.push(self.expect_ident()?);
                    if matches!(self.peek(), Token::Comma) {
                        self.advance();
                    } else {
                        break;
                    }
                }
                self.expect(&Token::RParen)?;
                self.expect(&Token::References)?;
                let ref_table = self.parse_object_name()?;
                let mut ref_columns = Vec::new();
                if matches!(self.peek(), Token::LParen) {
                    self.advance();
                    loop {
                        ref_columns.push(self.expect_ident()?);
                        if matches!(self.peek(), Token::Comma) {
                            self.advance();
                        } else {
                            break;
                        }
                    }
                    self.expect(&Token::RParen)?;
                }
                let (on_delete, on_update) = self.parse_referential_actions()?;
                Ok(TableConstraint::ForeignKey {
                    name,
                    columns,
                    ref_table,
                    ref_columns,
                    on_delete,
                    on_update,
                })
            }
            Token::Check => {
                self.advance();
                self.expect(&Token::LParen)?;
                let expr = self.parse_expr()?;
                self.expect(&Token::RParen)?;
                Ok(TableConstraint::Check { name, expr })
            }
            Token::Default => {
                self.advance();
                let expr = self.parse_expr()?;
                self.expect(&Token::For)?;
                let for_column = self.expect_ident()?;
                Ok(TableConstraint::Default {
                    name,
                    expr,
                    for_column,
                })
            }
            other => Err(self.error(format!("expected table constraint, got {:?}", other))),
        }
    }

    fn parse_create_index(&mut self) -> CasResult<Statement> {
        let unique = self.consume_if(&Token::Unique);
        let clustered = self.parse_optional_clustered();
        // PAR: `[NON]CLUSTERED COLUMNSTORE INDEX` (tratado como índice comum; sem armazenamento colunar)
        let mut columnstore = false;
        if matches!(self.peek(), Token::Ident(s) if s.eq_ignore_ascii_case("columnstore")) {
            self.advance();
            columnstore = true;
        }
        self.expect(&Token::Index)?;
        let name = self.expect_ident()?;
        self.expect(&Token::On)?;
        let table = self.parse_object_name()?;
        let columns = if columnstore && !matches!(self.peek(), Token::LParen) {
            Vec::new()
        } else {
            self.expect(&Token::LParen)?;
            let c = self.parse_order_by_list()?;
            self.expect(&Token::RParen)?;
            c
        };

        let mut include = Vec::new();
        if matches!(self.peek(), Token::Include) {
            self.advance();
            self.expect(&Token::LParen)?;
            loop {
                include.push(self.expect_ident()?);
                if matches!(self.peek(), Token::Comma) {
                    self.advance();
                } else {
                    break;
                }
            }
            self.expect(&Token::RParen)?;
        }

        let where_clause = if matches!(self.peek(), Token::Where) {
            self.advance();
            Some(self.parse_expr()?)
        } else {
            None
        };

        let drop_existing = self.storage_options()?;

        Ok(Statement::CreateIndex {
            unique,
            clustered,
            drop_existing,
            name,
            table,
            columns,
            include,
            where_clause,
        })
    }

    fn parse_create_view(&mut self, or_alter: bool) -> CasResult<Statement> {
        self.expect(&Token::View)?;
        let name = self.parse_object_name()?;
        let mut columns = Vec::new();
        if matches!(self.peek(), Token::LParen) {
            self.advance();
            loop {
                columns.push(self.expect_ident()?);
                if matches!(self.peek(), Token::Comma) {
                    self.advance();
                } else {
                    break;
                }
            }
            self.expect(&Token::RParen)?;
        }
        self.parse_routine_with_options(false)?; // PAR: `WITH SCHEMABINDING, ENCRYPTION, VIEW_METADATA`
        self.expect(&Token::As)?;
        let query = Box::new(self.parse_query()?);
        // PAR: `WITH CHECK OPTION` no fim da view (aceito; sem verificação)
        if matches!(self.peek(), Token::With)
            && matches!(self.peek_at(1), Token::Check)
            && matches!(self.peek_at(2), Token::Option)
        {
            self.advance();
            self.advance();
            self.advance();
        }
        Ok(Statement::CreateView {
            or_alter,
            name,
            columns,
            query,
        })
    }

    fn parse_create_schema(&mut self) -> CasResult<Statement> {
        self.expect(&Token::Schema)?;
        let name = self.expect_ident()?;
        let authorization = if matches!(self.peek(), Token::Authorization) {
            self.advance();
            Some(self.expect_ident()?)
        } else {
            None
        };
        Ok(Statement::CreateSchema {
            name,
            authorization,
        })
    }

    fn parse_proc_params(&mut self, parenthesized: bool) -> CasResult<Vec<ProcParam>> {
        if parenthesized {
            self.expect(&Token::LParen)?;
        }
        let mut params = Vec::new();
        loop {
            if parenthesized && matches!(self.peek(), Token::RParen) {
                break;
            }
            if !parenthesized && matches!(self.peek(), Token::As | Token::With | Token::For) {
                break;
            }
            if !matches!(self.peek(), Token::Ident(s) if s.starts_with('@')) {
                break;
            }
            let name = self.expect_var_name()?;
            let data_type = self.parse_data_type()?;
            // CAT2: `@cur CURSOR VARYING OUTPUT` (VARYING é ruído)
            if matches!(self.peek(), Token::Ident(s) if s.eq_ignore_ascii_case("varying")) {
                self.advance();
            }
            let default = if matches!(self.peek(), Token::Eq) {
                self.advance();
                Some(self.parse_expr()?)
            } else {
                None
            };
            let mut output = false;
            let mut readonly = false;
            loop {
                if matches!(self.peek(), Token::Output | Token::Out) {
                    self.advance();
                    output = true;
                } else if matches!(self.peek(), Token::ReadOnly) {
                    self.advance();
                    readonly = true;
                } else {
                    break;
                }
            }
            params.push(ProcParam {
                name,
                data_type,
                default,
                output,
                readonly,
            });
            if matches!(self.peek(), Token::Comma) {
                self.advance();
            } else {
                break;
            }
        }
        if parenthesized {
            self.expect(&Token::RParen)?;
        }
        Ok(params)
    }

    fn parse_routine_body(&mut self) -> CasResult<Vec<Statement>> {
        // Só `BEGIN ... END` envolve o corpo inteiro. `BEGIN TRY`, `BEGIN TRAN`, `BEGIN DIALOG` e
        // `BEGIN CONVERSATION TIMER` são o primeiro comando de um corpo que continua até GO.
        let starts_statement = matches!(self.peek_at(1), Token::Tran | Token::Transaction | Token::Try)
            || matches!(self.peek_at(1), Token::Ident(s) if s.eq_ignore_ascii_case("distributed"))
                && matches!(self.peek_at(2), Token::Tran | Token::Transaction)
            || self.is_broker_begin(1);
        if matches!(self.peek(), Token::Begin) && !starts_statement {
            let stmt = self.parse_begin()?;
            match stmt {
                Statement::Block(stmts) => Ok(stmts),
                other => Ok(vec![other]),
            }
        } else {
            // Unwrapped body: parse statements until GO or EOF
            let mut stmts = Vec::new();
            while !matches!(self.peek(), Token::Eof | Token::Go) {
                while matches!(self.peek(), Token::Semicolon) {
                    self.advance();
                }
                if matches!(self.peek(), Token::Eof | Token::Go) {
                    break;
                }
                stmts.push(self.parse_one()?);
                while matches!(self.peek(), Token::Semicolon) {
                    self.advance();
                }
            }
            Ok(stmts)
        }
    }

    fn parse_routine_implementation(&mut self) -> CasResult<(Vec<Statement>, Option<ExternalName>)> {
        let external = self.parse_external_name()?;
        let body = if external.is_some() { Vec::new() } else { self.parse_routine_body()? };
        Ok((body, external))
    }

    fn parse_create_procedure(&mut self, or_alter: bool) -> CasResult<Statement> {
        self.advance(); // PROCEDURE or PROC
        let name = self.parse_object_name()?;
        let params = if matches!(self.peek(), Token::LParen) {
            self.parse_proc_params(true)?
        } else {
            self.parse_proc_params(false)?
        };
        self.parse_routine_with_options(false)?;
        self.expect(&Token::As)?;
        let (body, external) = self.parse_routine_implementation()?;
        Ok(Statement::CreateProcedure {
            or_alter,
            name,
            params,
            body,
            external,
        })
    }

    fn parse_create_function(&mut self, or_alter: bool) -> CasResult<Statement> {
        self.expect(&Token::Function)?;
        let name = self.parse_object_name()?;
        let params = self.parse_proc_params(true)?;
        self.expect(&Token::Returns)?;

        let returns = if matches!(self.peek(), Token::Table) {
            self.advance();
            if matches!(self.peek(), Token::LParen) {
                self.parse_clr_table_return()?
            } else {
                FunctionReturn::Table
            }
        } else if matches!(self.peek(), Token::Ident(s) if s.starts_with('@')) {
            let var_name = self.expect_var_name()?;
            self.expect(&Token::Table)?;
            let (columns, constraints) = self.parse_table_elements()?;
            FunctionReturn::TableVar {
                name: var_name,
                columns,
                constraints,
            }
        } else {
            FunctionReturn::Scalar(self.parse_data_type()?)
        };

        let null_on_null_input = self.parse_routine_with_options(true)?;
        if matches!(returns, FunctionReturn::ClrTable { .. }) && self.consume_if(&Token::Order) {
            self.parse_clr_table_order()?;
        }
        self.expect(&Token::As)?;
        let external = self.parse_external_name()?;
        (self.temp_object_seen, self.sequence_seen) = (false, false);
        let body = match (&returns, &external) {
            (FunctionReturn::ClrTable { .. }, None) => {
                return Err(self.error("RETURNS TABLE (columns) requires EXTERNAL NAME"));
            }
            (FunctionReturn::Table | FunctionReturn::TableVar { .. }, Some(_)) => {
                return Err(self.error("EXTERNAL NAME requires column definitions for RETURNS TABLE"));
            }
            (_, Some(_)) => Vec::new(),
            (FunctionReturn::Table, None) if !matches!(self.peek(), Token::Begin) => {
                vec![self.parse_inline_tvf_return()?]
            }
            _ => self.parse_routine_body()?,
        };
        Ok(Statement::CreateFunction {
            or_alter,
            name,
            params,
            returns,
            body,
            external,
            null_on_null_input,
            uses_temp: self.temp_object_seen,
            uses_sequence: self.sequence_seen,
        })
    }

    fn parse_trigger_header(
        &mut self,
    ) -> CasResult<(ObjectName, ObjectName, TriggerTiming, Vec<TriggerEvent>)> {
        self.expect(&Token::Trigger)?;
        let name = self.parse_object_name()?;
        self.expect(&Token::On)?;
        let table = self.parse_object_name()?;
        // `WITH ENCRYPTION, EXECUTE AS OWNER` entre a tabela e o FOR/AFTER (ignorados, como nas procedures); antes dava 156 (NEO4B r18)
        if matches!(self.peek(), Token::With) {
            while !matches!(self.peek(), Token::After | Token::For | Token::Instead | Token::Eof) {
                self.advance();
            }
        }

        let timing = match self.peek() {
            Token::After => {
                self.advance();
                TriggerTiming::After
            }
            Token::For => {
                self.advance();
                TriggerTiming::For
            }
            Token::Instead => {
                self.advance();
                self.expect(&Token::Of)?;
                TriggerTiming::InsteadOf
            }
            other => {
                return Err(self.error(format!(
                    "expected AFTER, FOR, or INSTEAD OF in TRIGGER, got {:?}",
                    other
                )))
            }
        };

        let mut events = Vec::new();
        loop {
            let ev = match self.peek() {
                Token::Insert => {
                    self.advance();
                    TriggerEvent::Insert
                }
                Token::Update => {
                    self.advance();
                    TriggerEvent::Update
                }
                Token::Delete => {
                    self.advance();
                    TriggerEvent::Delete
                }
                other => {
                    return Err(self.error(format!(
                        "expected INSERT, UPDATE, or DELETE in TRIGGER, got {:?}",
                        other
                    )))
                }
            };
            events.push(ev);
            if matches!(self.peek(), Token::Comma) {
                self.advance();
            } else {
                break;
            }
        }

        self.expect(&Token::As)?;
        Ok((name, table, timing, events))
    }

    fn parse_create_trigger(&mut self, or_alter: bool) -> CasResult<Statement> {
        let (name, table, timing, events) = self.parse_trigger_header()?;
        let (body, external) = self.parse_routine_implementation()?;
        Ok(Statement::CreateTrigger {
            or_alter,
            name,
            table,
            timing,
            events,
            body,
            external,
        })
    }

    fn parse_create_sequence(&mut self) -> CasResult<Statement> {
        self.expect(&Token::Sequence)?;
        let name = self.parse_object_name()?;
        let mut data_type = None;
        let mut start_with = None;
        let mut increment_by = None;
        let mut min_value = None;
        let mut max_value = None;
        let mut cycle = None;
        let mut cache = None;

        loop {
            match self.peek() {
                Token::As => {
                    self.advance();
                    data_type = Some(self.parse_data_type()?);
                }
                Token::Start => {
                    self.advance();
                    self.expect(&Token::With)?;
                    start_with = Some(self.expect_signed_i64()?);
                }
                Token::Increment => {
                    self.advance();
                    self.expect(&Token::By)?;
                    increment_by = Some(self.expect_signed_i64()?);
                }
                Token::MinValue => {
                    self.advance();
                    min_value = Some(self.expect_signed_i64()?);
                }
                Token::MaxValue => {
                    self.advance();
                    max_value = Some(self.expect_signed_i64()?);
                }
                Token::Cycle => {
                    self.advance();
                    cycle = Some(true);
                }
                Token::No => {
                    self.advance();
                    match self.peek() {
                        Token::Cycle => {
                            self.advance();
                            cycle = Some(false);
                        }
                        Token::MinValue | Token::MaxValue | Token::Cache => {
                            self.advance();
                        }
                        other => {
                            return Err(self.error(format!(
                                "unexpected token after NO in CREATE SEQUENCE: {:?}",
                                other
                            )))
                        }
                    }
                }
                Token::Cache => {
                    self.advance();
                    if matches!(self.peek(), Token::Number(_) | Token::Plus | Token::Minus) {
                        cache = Some(self.expect_signed_i64()?);
                    }
                }
                _ => break,
            }
        }

        Ok(Statement::CreateSequence {
            name,
            data_type,
            start_with,
            increment_by,
            min_value,
            max_value,
            cycle,
            cache,
        })
    }

    /// PAR: `ALTER SEQUENCE s.q [RESTART [WITH n]] [INCREMENT BY n] [MINVALUE n|NO MINVALUE] ...`.
    fn parse_alter_sequence(&mut self) -> CasResult<Statement> {
        self.expect(&Token::Sequence)?;
        let name = self.parse_object_name()?;
        let (mut restart, mut increment_by, mut min_value, mut max_value, mut cycle, mut cache) =
            (None, None, None, None, None, None);
        loop {
            match self.peek().clone() {
                Token::Ident(s) if s.eq_ignore_ascii_case("restart") => {
                    self.advance();
                    if matches!(self.peek(), Token::With) {
                        self.advance();
                        restart = Some(Some(self.expect_signed_i64()?));
                    } else {
                        restart = Some(None);
                    }
                }
                Token::Increment => {
                    self.advance();
                    self.expect(&Token::By)?;
                    increment_by = Some(self.expect_signed_i64()?);
                }
                Token::MinValue => {
                    self.advance();
                    min_value = Some(self.expect_signed_i64()?);
                }
                Token::MaxValue => {
                    self.advance();
                    max_value = Some(self.expect_signed_i64()?);
                }
                Token::Cycle => {
                    self.advance();
                    cycle = Some(true);
                }
                Token::No => {
                    self.advance();
                    match self.advance() {
                        Token::Cycle => cycle = Some(false),
                        Token::MinValue | Token::MaxValue | Token::Cache => {}
                        _ => return Err(self.error("unexpected token after NO in ALTER SEQUENCE")),
                    }
                }
                Token::Cache => {
                    self.advance();
                    if matches!(self.peek(), Token::Number(_) | Token::Plus | Token::Minus) {
                        cache = Some(self.expect_signed_i64()?);
                    }
                }
                _ => break,
            }
        }
        Ok(Statement::AlterSequence { name, restart, increment_by, min_value, max_value, cycle, cache })
    }

    fn parse_create_synonym(&mut self) -> CasResult<Statement> {
        self.expect(&Token::Synonym)?;
        let name = self.parse_object_name()?;
        self.expect(&Token::For)?;
        let target = self.parse_object_name()?;
        Ok(Statement::CreateSynonym { name, target })
    }

    // --- ALTER ---

    fn parse_alter(&mut self) -> CasResult<Statement> {
        match self.peek() {
            Token::Database if self.is_availability_word(2, "set") && self.is_availability_word(3, "hadr") => {
                self.reject_availability_command()
            }
            Token::Ident(_) if self.is_broker_ddl() => self.parse_broker_ddl("ALTER"),
            Token::Ident(_) if self.is_availability_word(0, "availability") => self.parse_alter_availability_group(),
            Token::Ident(_) if self.broker_is("assembly") => self.parse_alter_assembly(),
            // PAR: `ALTER DATABASE SCOPED CONFIGURATION [FOR SECONDARY] SET|CLEAR ...` (SSMS envia ao criar banco): aceito e ignorado.
            // ponytail: sys.database_scoped_configurations segue vazio; persistir quando o otimizador usar MAXDOP etc.
            Token::Database
                if matches!(self.peek_at(1), Token::Ident(s) if s.eq_ignore_ascii_case("scoped"))
                    && matches!(self.peek_at(2), Token::Ident(s) if s.eq_ignore_ascii_case("configuration")) =>
            {
                self.skip_to_statement_end();
                Ok(Statement::Block(Vec::new()))
            }
            Token::Database => {
                self.advance();
                let name = self.expect_ident()?;
                let mut parts = Vec::new();
                let mut query_store = None;
                let mut option_start = false;
                let mut depth = 0usize;
                while !matches!(self.peek(), Token::Eof | Token::Semicolon | Token::Go) {
                    if option_start && self.is_query_store_option() {
                        self.advance();
                        if query_store.is_some() {
                            return Err(self.query_store_error(12417, "Only one Query Store option can be given in ALTER DATABASE statement."));
                        }
                        query_store = Some(self.parse_query_store()?);
                        // A vírgula que separava a opção sai junto com ela.
                        let first = parts.len() == 1;
                        if !first { parts.pop(); }
                        match self.peek() {
                            Token::Comma => {
                                self.advance();
                                if !first { parts.push(Self::token_to_display_str(Token::Comma)); }
                                continue;
                            }
                            Token::With | Token::Eof | Token::Semicolon | Token::Go => { option_start = false; continue; }
                            _ if self.is_statement_terminator() => break,
                            _ => return Err(self.error("opção do ALTER DATABASE")),
                        }
                    }
                    let token = self.advance();
                    option_start = matches!(token, Token::Set) && parts.is_empty()
                        || matches!(token, Token::Comma) && depth == 0 && parts.first().is_some_and(|part| part.eq_ignore_ascii_case("SET"));
                    match token {
                        Token::LParen => depth += 1,
                        Token::RParen => depth = depth.saturating_sub(1),
                        _ => {}
                    }
                    parts.push(Self::token_to_display_str(token));
                }
                Ok(Statement::AlterDatabase {
                    name,
                    action: parts.join(" "),
                    query_store,
                })
            }
            Token::Table => self.parse_alter_table(),
            Token::Index => self.parse_alter_index(),
            Token::View => {
                let Statement::CreateView {
                    name,
                    columns,
                    query,
                    ..
                } = self.parse_create_view(false)?
                else {
                    unreachable!()
                };
                Ok(Statement::AlterView {
                    name,
                    columns,
                    query,
                })
            }
            Token::Schema => {
                self.advance();
                let name = self.expect_ident()?;
                self.expect(&Token::Transfer)?;
                let mut is_type = false;
                if matches!(self.peek_at(1), Token::ColonColon) {
                    let class = Self::token_to_display_str(self.peek().clone());
                    is_type = class.eq_ignore_ascii_case("type");
                    if is_type || class.eq_ignore_ascii_case("object") {
                        self.advance();
                        self.advance();
                    }
                }
                let transfer = self.parse_object_name()?;
                Ok(Statement::AlterSchema { name, transfer, is_type })
            }
            Token::Procedure | Token::Proc => {
                let Statement::CreateProcedure {
                    name, params, body, external, ..
                } = self.parse_create_procedure(false)?
                else {
                    unreachable!()
                };
                Ok(Statement::AlterProcedure { name, params, body, external })
            }
            Token::Function => {
                let Statement::CreateFunction {
                    name,
                    params,
                    returns,
                    body,
                    external,
                    null_on_null_input,
                    uses_temp,
                    uses_sequence,
                    ..
                } = self.parse_create_function(false)?
                else {
                    unreachable!()
                };
                Ok(Statement::AlterFunction {
                    name,
                    params,
                    returns,
                    body,
                    external,
                    null_on_null_input,
                    uses_temp,
                    uses_sequence,
                })
            }
            Token::Trigger => {
                let (name, table, timing, events) = self.parse_trigger_header()?;
                let (body, external) = self.parse_routine_implementation()?;
                Ok(Statement::AlterTrigger {
                    name,
                    table,
                    timing,
                    events,
                    body,
                    external,
                })
            }
            Token::Login => self.parse_alter_login(),
            Token::User => self.parse_alter_user(),
            Token::Role => self.parse_alter_role(),
            // ALTER SERVER CONFIGURATION (SSMS Propriedades do Servidor > Processadores)
            Token::Ident(s)
                if s.eq_ignore_ascii_case("server")
                    && matches!(self.peek_at(1), Token::Ident(c) if c.eq_ignore_ascii_case("configuration")) =>
            {
                self.parse_alter_server_configuration()
            }
            // SEC: ALTER SERVER ROLE r ADD|DROP MEMBER l
            Token::Ident(s) if s.eq_ignore_ascii_case("server") && matches!(self.peek_at(1), Token::Role) => {
                self.advance();
                let Statement::AlterRole { name, action } = self.parse_alter_role()? else {
                    unreachable!()
                };
                Ok(Statement::AlterServerRole { name, action })
            }
            // SEC: ALTER MASTER KEY / CERTIFICATE / SYMMETRIC KEY
            Token::Ident(s) if Self::is_crypto_kind_word(s) => self.parse_crypto_ddl("ALTER"),
            Token::Sequence => self.parse_alter_sequence(),
            // Só o banco e o schema têm dono trocado: nas outras classes o comando é aceito, e quem executa avisa que não teve efeito.
            Token::Authorization => {
                self.advance();
                if matches!(self.peek(), Token::On) && self.is_availability_word(1, "availability") {
                    return self.reject_availability_command();
                }
                let on_schema = match (self.peek(), self.peek_at(1), self.peek_at(2)) {
                    (Token::On, Token::Database, Token::ColonColon) => false,
                    (Token::On, Token::Schema, Token::ColonColon) => true,
                    _ => {
                        self.skip_to_statement_end();
                        return Ok(Statement::AlterAuthorization { database: None, schema: None, owner: String::new() });
                    }
                };
                self.advance();
                self.advance();
                self.advance();
                let securable = self.expect_ident_any()?;
                self.expect(&Token::To)?;
                let mut owner = self.expect_ident_any()?;
                if owner.eq_ignore_ascii_case("schema") && matches!(self.peek(), Token::Ident(s) if s.eq_ignore_ascii_case("owner")) {
                    self.advance();
                    owner.push_str(" OWNER");
                }
                let (database, schema) = if on_schema { (None, Some(securable)) } else { (Some(securable), None) };
                Ok(Statement::AlterAuthorization { database, schema, owner })
            }
            other => Err(self.error(format!("unsupported ALTER target: {:?}", other))),
        }
    }

    /// `ALTER SERVER CONFIGURATION SET PROCESS AFFINITY CPU = AUTO | a [TO b][, ...] | NUMANODE = ...`.
    /// Outras opções, como DIAGNOSTICS LOG e BUFFER POOL EXTENSION, são aceitas e ignoradas.
    fn parse_alter_server_configuration(&mut self) -> CasResult<Statement> {
        self.advance(); // SERVER
        self.advance(); // CONFIGURATION
        if matches!(self.peek(), Token::Set) && self.is_availability_word(1, "hadr") {
            return self.reject_availability_command();
        }
        let word = |t: &Token, w: &str| matches!(t, Token::Ident(s) if s.eq_ignore_ascii_case(w));
        let is_affinity = matches!(self.peek(), Token::Set)
            && word(self.peek_at(1), "process")
            && word(self.peek_at(2), "affinity");
        if !is_affinity {
            self.skip_to_statement_end();
            return Ok(Statement::Block(Vec::new()));
        }
        self.advance();
        self.advance();
        self.advance();
        let numa = word(self.peek(), "numanode");
        if !numa && !word(self.peek(), "cpu") {
            return Err(self.error("expected CPU or NUMANODE after PROCESS AFFINITY"));
        }
        self.advance();
        self.expect(&Token::Eq)?;
        if matches!(self.peek(), Token::Auto) || word(self.peek(), "auto") {
            self.advance();
            return Ok(Statement::AlterServerAffinity { cpus: None });
        }
        let mut ids = Vec::new();
        let paren = matches!(self.peek(), Token::LParen);
        if paren {
            self.advance();
        }
        loop {
            let from = self.expect_signed_i64()?;
            let to = if matches!(self.peek(), Token::To) {
                self.advance();
                self.expect_signed_i64()?
            } else {
                from
            };
            if from < 0 || to < from || to > 1023 {
                return Err(self.error("invalid CPU range in PROCESS AFFINITY"));
            }
            ids.extend(from as u32..=to as u32);
            if matches!(self.peek(), Token::Comma) {
                self.advance();
            } else {
                break;
            }
        }
        if paren {
            self.expect(&Token::RParen)?;
        }
        // ponytail: um unico no NUMA (0) com todas as CPUs; NUMANODE = 0 equivale a AUTO.
        if numa {
            return Ok(Statement::AlterServerAffinity { cpus: None });
        }
        Ok(Statement::AlterServerAffinity { cpus: Some(ids) })
    }

    fn parse_alter_table(&mut self) -> CasResult<Statement> {
        self.expect(&Token::Table)?;
        let name = self.parse_object_name()?;
        let mut actions = Vec::new();

        // W1: `WITH CHECK | WITH NOCHECK` prefix before ADD / CHECK / NOCHECK
        let with_check = if matches!(self.peek(), Token::With)
            && (matches!(self.peek_at(1), Token::Check)
                || matches!(self.peek_at(1), Token::Ident(s) if s.eq_ignore_ascii_case("nocheck")))
        {
            self.advance();
            Some(matches!(self.advance(), Token::Check))
        } else {
            None
        };

        // W1: `[NO]CHECK CONSTRAINT x | ALL`, `ENABLE|DISABLE TRIGGER x | ALL`, `REBUILD [WITH (...)]`
        let check_kind = match self.peek() {
            Token::Check => Some(true),
            Token::Ident(s) if s.eq_ignore_ascii_case("nocheck") => Some(false),
            _ => None,
        };
        if let Some(enable) = check_kind {
            self.advance();
            self.expect(&Token::Constraint)?;
            let mut names = Vec::new();
            if matches!(self.peek(), Token::All) {
                self.advance();
            } else {
                loop {
                    names.push(self.expect_ident()?);
                    if matches!(self.peek(), Token::Comma) {
                        self.advance();
                    } else {
                        break;
                    }
                }
            }
            actions.push(AlterTableAction::CheckConstraint { names, enable, validate: enable && with_check == Some(true) });
            return Ok(Statement::AlterTable { name, actions });
        }
        if matches!(self.peek(), Token::Enable | Token::Disable)
            && matches!(self.peek_at(1), Token::Trigger)
        {
            let enable = matches!(self.advance(), Token::Enable);
            self.advance();
            let mut names = Vec::new();
            if matches!(self.peek(), Token::All) {
                self.advance();
            } else {
                loop {
                    names.push(self.expect_ident()?);
                    if matches!(self.peek(), Token::Comma) {
                        self.advance();
                    } else {
                        break;
                    }
                }
            }
            actions.push(AlterTableAction::EnableTrigger { names, enable });
            return Ok(Statement::AlterTable { name, actions });
        }
        if matches!(self.peek(), Token::Ident(s) if s.eq_ignore_ascii_case("rebuild")) {
            self.advance();
            self.skip_storage_options()?;
            actions.push(AlterTableAction::Rebuild);
            return Ok(Statement::AlterTable { name, actions });
        }
        // PAR: `SET (LOCK_ESCALATION = ..., SYSTEM_VERSIONING = ...)` e `SWITCH [PARTITION n] TO t ...`:
        // aceitos como no-op (sem partições / tabelas temporais no motor). ponytail: SWITCH não move linhas.
        if self.broker_eat("switch") {
            while !matches!(self.peek(), Token::To | Token::Semicolon | Token::Go | Token::Eof) { self.advance(); }
            self.expect(&Token::To)?;
            actions.push(AlterTableAction::Switch(self.parse_object_name()?));
            self.skip_to_statement_end();
            return Ok(Statement::AlterTable { name, actions });
        }
        if matches!(self.peek(), Token::Set) {
            self.advance();
            let start = self.pos;
            self.skip_to_statement_end();
            actions.push(if self.sets_ledger(start) {
                AlterTableAction::SetLedger
            } else if self.toks[start..self.pos].iter().any(|token| matches!(&token.token, Token::Ident(value) if value.eq_ignore_ascii_case("system_versioning"))) {
                AlterTableAction::SetSystemVersioning
            } else { AlterTableAction::SetOptions });
            return Ok(Statement::AlterTable { name, actions });
        }

        // PAR: `ADD PERIOD FOR SYSTEM_TIME (a, b)` / `DROP PERIOD FOR SYSTEM_TIME` (tabela temporal)
        if matches!(self.peek(), Token::Add | Token::Drop)
            && matches!(self.peek_at(1), Token::Ident(s) if s.eq_ignore_ascii_case("period"))
        {
            self.advance();
            self.advance();
            self.advance(); // FOR
            self.advance(); // SYSTEM_TIME
            if matches!(self.peek(), Token::LParen) {
                self.skip_balanced_parens()?;
            }
            return Ok(Self::temporal_unsupported(&format!("ALTER TABLE '{}' PERIOD FOR SYSTEM_TIME", name.full_name())));
        }

        match self.peek() {
            Token::Add => {
                self.advance();
                loop {
                    if self.is_table_constraint_start()
                        || matches!(self.peek(), Token::Default)
                    {
                        actions.push(AlterTableAction::AddConstraint {
                            constraint: self.parse_table_constraint()?,
                            validate: with_check.unwrap_or(true),
                        });
                    } else {
                        self.consume_if(&Token::Column);
                        let column = self.parse_column_def()?;
                        let with_values = matches!(self.peek(), Token::With) && matches!(self.peek_at(1), Token::Values);
                        let has_default = column.constraints.iter().any(|c| match c {
                            ColumnConstraint::Named { constraint, .. } => matches!(**constraint, ColumnConstraint::Default(_)),
                            other => matches!(other, ColumnConstraint::Default(_)),
                        });
                        if with_values && !has_default { return Err(self.error("WITH VALUES requires a DEFAULT")); }
                        if with_values { self.advance(); self.advance(); }
                        actions.push(AlterTableAction::AddColumn { column, with_values });
                    }
                    if matches!(self.peek(), Token::Comma) {
                        self.advance();
                    } else {
                        break;
                    }
                }
            }
            Token::Alter => {
                self.advance();
                self.expect(&Token::Column)?;
                let col_name = self.expect_ident()?;
                let data_type = self.parse_data_type()?;
                let collation = if matches!(self.peek(), Token::Collate) {
                    self.advance();
                    Some(self.expect_ident()?)
                } else {
                    None
                };
                let nullable = if matches!(self.peek(), Token::Not)
                    && matches!(self.peek_at(1), Token::Null)
                {
                    self.advance();
                    self.advance();
                    Some(false)
                } else if matches!(self.peek(), Token::Null) {
                    self.advance();
                    Some(true)
                } else {
                    None
                };
                actions.push(AlterTableAction::AlterColumn {
                    name: col_name,
                    data_type,
                    collation,
                    nullable,
                });
            }
            Token::Drop => {
                self.advance();
                if matches!(self.peek(), Token::Column) {
                    self.advance();
                    let if_exists = self.parse_if_exists()?;
                    let mut cols = Vec::new();
                    loop {
                        cols.push(self.expect_ident()?);
                        if matches!(self.peek(), Token::Comma) {
                            self.advance();
                        } else {
                            break;
                        }
                    }
                    actions.push(if if_exists {
                        AlterTableAction::DropColumnIfExists(cols)
                    } else {
                        AlterTableAction::DropColumn(cols)
                    });
                } else if matches!(self.peek(), Token::Constraint) {
                    self.advance();
                    let if_exists = self.parse_if_exists()?;
                    let mut cons = Vec::new();
                    loop {
                        cons.push(self.expect_ident()?);
                        if matches!(self.peek(), Token::Comma) {
                            self.advance();
                        } else {
                            break;
                        }
                    }
                    actions.push(if if_exists {
                        AlterTableAction::DropConstraintIfExists(cons)
                    } else {
                        AlterTableAction::DropConstraint(cons)
                    });
                } else {
                    return Err(self.error("expected COLUMN or CONSTRAINT after ALTER TABLE DROP"));
                }
            }
            other => {
                return Err(self.error(format!(
                    "expected ADD, ALTER, or DROP in ALTER TABLE, got {:?}",
                    other
                )))
            }
        }

        Ok(Statement::AlterTable { name, actions })
    }

    // --- DROP ---

    fn parse_if_exists(&mut self) -> CasResult<bool> {
        if matches!(self.peek(), Token::If) && matches!(self.peek_at(1), Token::Exists) {
            self.advance();
            self.advance();
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn parse_object_name_list(&mut self) -> CasResult<Vec<ObjectName>> {
        let mut names = Vec::new();
        loop {
            names.push(self.parse_object_name()?);
            if matches!(self.peek(), Token::Comma) {
                self.advance();
            } else {
                break;
            }
        }
        Ok(names)
    }

    fn parse_drop(&mut self) -> CasResult<Statement> {
        match self.peek() {
            Token::Ident(_) if self.is_availability_word(0, "availability") => self.parse_drop_availability_group(),
            Token::Ident(_) if self.is_broker_ddl() => self.parse_broker_ddl("DROP"),
            Token::Ident(_) if self.broker_is("assembly") => self.parse_drop_assembly(),
            Token::Ident(_) if self.broker_is("aggregate") => self.parse_drop_aggregate(),
            Token::Database => {
                self.advance();
                let if_exists = self.parse_if_exists()?;
                let mut names = Vec::new();
                loop {
                    names.push(self.expect_ident()?);
                    if matches!(self.peek(), Token::Comma) {
                        self.advance();
                    } else {
                        break;
                    }
                }
                Ok(Statement::DropDatabase { if_exists, names })
            }
            Token::Table => {
                self.advance();
                let if_exists = self.parse_if_exists()?;
                let names = self.parse_object_name_list()?;
                Ok(Statement::DropTable { if_exists, names })
            }
            Token::Index => {
                self.advance();
                let if_exists = self.parse_if_exists()?;
                let first = self.parse_object_name()?;
                if matches!(self.peek(), Token::On) {
                    self.advance();
                    let table = self.parse_object_name()?;
                    // PAR: `DROP INDEX ix ON t WITH (ONLINE = OFF)` (opções ignoradas)
                    if matches!(self.peek(), Token::With) && matches!(self.peek_at(1), Token::LParen) {
                        self.advance();
                        self.skip_balanced_parens()?;
                    }
                    Ok(Statement::DropIndex {
                        if_exists,
                        name: first.full_name(),
                        table: Some(table),
                    })
                } else if first.parts.len() >= 2 {
                    let idx_name = first.parts.last().unwrap().clone();
                    let table = ObjectName::from_parts(first.parts[..first.parts.len() - 1].to_vec());
                    Ok(Statement::DropIndex {
                        if_exists,
                        name: idx_name,
                        table: Some(table),
                    })
                } else {
                    Ok(Statement::DropIndex {
                        if_exists,
                        name: first.full_name(),
                        table: None,
                    })
                }
            }
            Token::View => {
                self.advance();
                let if_exists = self.parse_if_exists()?;
                let names = self.parse_object_name_list()?;
                Ok(Statement::DropView { if_exists, names })
            }
            Token::Schema => {
                self.advance();
                let if_exists = self.parse_if_exists()?;
                let name = self.expect_ident()?;
                Ok(Statement::DropSchema { if_exists, name })
            }
            Token::Procedure | Token::Proc => {
                self.advance();
                let if_exists = self.parse_if_exists()?;
                let names = self.parse_object_name_list()?;
                Ok(Statement::DropProcedure { if_exists, names })
            }
            Token::Function => {
                self.advance();
                let if_exists = self.parse_if_exists()?;
                let names = self.parse_object_name_list()?;
                Ok(Statement::DropFunction { if_exists, names })
            }
            Token::Trigger => {
                self.advance();
                let if_exists = self.parse_if_exists()?;
                let names = self.parse_object_name_list()?;
                Ok(Statement::DropTrigger { if_exists, names })
            }
            Token::Sequence => {
                self.advance();
                let if_exists = self.parse_if_exists()?;
                let names = self.parse_object_name_list()?;
                Ok(Statement::DropSequence { if_exists, names })
            }
            Token::Synonym => {
                self.advance();
                let if_exists = self.parse_if_exists()?;
                let name = self.parse_object_name()?;
                Ok(Statement::DropSynonym { if_exists, name })
            }
            Token::Login => {
                self.advance();
                let name = self.expect_ident()?;
                Ok(Statement::DropLogin { name })
            }
            Token::User => {
                self.advance();
                let if_exists = self.parse_if_exists()?;
                let name = self.expect_ident()?;
                Ok(Statement::DropUser { if_exists, name })
            }
            Token::Role => {
                self.advance();
                let if_exists = self.parse_if_exists()?;
                let name = self.expect_ident()?;
                Ok(Statement::DropRole { if_exists, name })
            }
            // SEC: DROP SERVER ROLE r
            Token::Ident(s)
                if s.eq_ignore_ascii_case("server") && matches!(self.peek_at(1), Token::Role) =>
            {
                self.advance();
                self.expect(&Token::Role)?;
                let name = self.expect_ident()?;
                Ok(Statement::DropServerRole { name })
            }
            // SEC: DROP MASTER KEY / CERTIFICATE / SYMMETRIC KEY
            Token::Ident(s) if Self::is_crypto_kind_word(s) => self.parse_crypto_ddl("DROP"),
            // PAR: DROP TYPE [IF EXISTS] s.t
            Token::Ident(s) if s.eq_ignore_ascii_case("type") => {
                self.advance();
                let if_exists = self.parse_if_exists()?;
                let names = self.parse_object_name_list()?;
                Ok(Statement::DropType { if_exists, names })
            }
            // PAR: DROP STATISTICS t.st [, ...]: como o UPDATE STATISTICS
            Token::Ident(s) if s.eq_ignore_ascii_case("statistics") => {
                self.advance();
                let mut names = self.parse_object_name_list()?;
                names.iter_mut().for_each(|n| n.parts.truncate(n.parts.len().saturating_sub(1).max(1)));
                Ok(Statement::Block(names.into_iter().map(Self::statistics).collect()))
            }
            // PAR: DROP DEFAULT / RULE: sem defaults/rules no motor; aceitos e ignorados
            Token::Ident(s) if s.eq_ignore_ascii_case("rule") => {
                self.advance();
                self.skip_to_statement_end();
                Ok(Statement::Block(Vec::new()))
            }
            Token::Default => {
                self.advance();
                self.skip_to_statement_end();
                Ok(Statement::Block(Vec::new()))
            }
            other => Err(self.error(format!("unsupported DROP target: {:?}", other))),
        }
    }

    // ========================================================================
    // Procedural / Control Flow / Transactions
    // ========================================================================

    fn parse_declare(&mut self) -> CasResult<Statement> {
        self.expect(&Token::Declare)?;
        // W1: `DECLARE c [INSENSITIVE|SCROLL] CURSOR ... FOR select`
        if matches!(self.peek(), Token::Ident(s) if !s.starts_with('@'))
            && matches!(self.peek_at(1), Token::Ident(s) if s.eq_ignore_ascii_case("cursor"))
            || matches!(self.peek(), Token::Ident(s) if !s.starts_with('@'))
                && matches!(self.peek_at(1), Token::Ident(s) if s.eq_ignore_ascii_case("insensitive") || s.eq_ignore_ascii_case("scroll"))
        {
            return self.parse_declare_cursor();
        }
        let mut items = Vec::new();
        loop {
            let name = self.expect_var_name()?;
            self.consume_if(&Token::As); // optional AS in DECLARE @x AS INT
            if matches!(self.peek(), Token::Table) {
                self.advance();
                let (columns, constraints) = self.parse_table_elements()?;
                items.push(DeclareItem::TableVar {
                    name,
                    columns,
                    constraints,
                });
            } else {
                let data_type = self.parse_data_type()?;
                let default = if matches!(self.peek(), Token::Eq) {
                    self.advance();
                    Some(self.parse_expr()?)
                } else {
                    None
                };
                items.push(DeclareItem::Var {
                    name,
                    data_type,
                    default,
                });
            }
            if matches!(self.peek(), Token::Comma) {
                self.advance();
            } else {
                break;
            }
        }
        Ok(Statement::Declare { items })
    }

    fn parse_set(&mut self) -> CasResult<Statement> {
        self.expect(&Token::Set)?;

        // SET @var = expr (or +=, -=, etc.)
        if matches!(self.peek(), Token::Ident(s) if s.starts_with('@')) {
            let name = self.expect_var_name()?;
            if self.consume_if(&Token::Dot) {
                let member = self.expect_ident_any()?;
                let receiver = Expr::Variable(name.clone());
                let value = if matches!(self.peek(), Token::LParen) {
                    expr::udt_member_expr("mutate", member, receiver, self.parse_paren_expr_list()?)
                } else {
                    self.expect(&Token::Eq)?;
                    expr::udt_member_expr("set", member, receiver, vec![self.parse_expr()?])
                };
                return Ok(Statement::SetVariable { name, op: AssignOp::Eq, value });
            }
            let op = self.parse_assign_op().ok_or_else(|| {
                self.error(format!("expected assignment operator after {}", name))
            })?;
            // PAR: `SET @c = CURSOR [opções] FOR select` => DeclareCursor com nome `@c`
            // (execução: o dono dos cursores deve tratar nome começando com '@' como variável cursor)
            if matches!(op, AssignOp::Eq)
                && matches!(self.peek(), Token::Ident(s) if s.eq_ignore_ascii_case("cursor"))
                && !matches!(self.peek_at(1), Token::Dot | Token::LParen)
            {
                self.advance();
                return self.parse_cursor_rest(name);
            }
            let value = self.parse_expr()?;
            return Ok(Statement::SetVariable { name, op, value });
        }

        // SET IDENTITY_INSERT [schema.]table ON|OFF
        if matches!(self.peek(), Token::IdentityInsert) {
            self.advance();
            let table = self.parse_object_name()?;
            let on = self.parse_on_off()?;
            return Ok(Statement::SetOption(SetOption::IdentityInsert { table, on }));
        }

        // SET TRANSACTION ISOLATION LEVEL ...
        if matches!(self.peek(), Token::Transaction | Token::Tran) {
            self.advance();
            self.expect(&Token::Isolation)?;
            self.expect(&Token::Level)?;
            let level = match self.peek() {
                Token::Read => {
                    self.advance();
                    if matches!(self.peek(), Token::Uncommitted) {
                        self.advance();
                        IsolationLevelAst::ReadUncommitted
                    } else if matches!(self.peek(), Token::Committed) {
                        self.advance();
                        IsolationLevelAst::ReadCommitted
                    } else {
                        return Err(self.error("expected UNCOMMITTED or COMMITTED after READ"));
                    }
                }
                Token::Repeatable => {
                    self.advance();
                    self.expect(&Token::Read)?;
                    IsolationLevelAst::RepeatableRead
                }
                Token::Serializable => {
                    self.advance();
                    IsolationLevelAst::Serializable
                }
                Token::Snapshot => {
                    self.advance();
                    IsolationLevelAst::Snapshot
                }
                other => {
                    return Err(self.error(format!(
                        "expected isolation level, got {:?}",
                        other
                    )))
                }
            };
            return Ok(Statement::SetOption(SetOption::TransactionIsolationLevel(
                level,
            )));
        }

        // SET <option> ON|OFF or SET <option> <val>
        let option = self.expect_ident_any()?;

        // W1: `SET STATISTICS IO, TIME ON` => one OnOff per sub-option named `STATISTICS <x>`
        if option.eq_ignore_ascii_case("statistics") {
            let mut names = vec![self.expect_ident_any()?];
            while matches!(self.peek(), Token::Comma) {
                self.advance();
                names.push(self.expect_ident_any()?);
            }
            let on = self.parse_on_off()?;
            let mut stmts: Vec<Statement> = names
                .into_iter()
                .map(|n| {
                    Statement::SetOption(SetOption::OnOff {
                        option: format!("STATISTICS {}", n.to_ascii_uppercase()),
                        on,
                    })
                })
                .collect();
            return Ok(if stmts.len() == 1 { stmts.remove(0) } else { Statement::Block(stmts) });
        }

        // W1: `SET ANSI_NULLS, QUOTED_IDENTIFIER ON` (option list)
        if matches!(self.peek(), Token::Comma) {
            let mut names = vec![option];
            while matches!(self.peek(), Token::Comma) {
                self.advance();
                names.push(self.expect_ident_any()?);
            }
            let on = self.parse_on_off()?;
            return Ok(Statement::Block(
                names
                    .into_iter()
                    .map(|option| Statement::SetOption(SetOption::OnOff { option, on }))
                    .collect(),
            ));
        }

        // Só número inteiro, como no SQL Server: variável, nome ou ON dá erro, e não um prazo ignorado.
        if option.eq_ignore_ascii_case("lock_timeout") {
            let at = usize::from(matches!(self.peek(), Token::Minus));
            if !matches!(self.peek_at(at), Token::Number(n) if n.parse::<i32>().is_ok()) {
                return Err(self.error("expected integer after LOCK_TIMEOUT"));
            }
        }

        if matches!(self.peek(), Token::On | Token::Off) {
            let on = self.parse_on_off()?;
            Ok(Statement::SetOption(SetOption::OnOff { option, on }))
        } else {
            // PAR: valor numérico negativo (`SET DEADLOCK_PRIORITY -5`)
            let neg = if matches!(self.peek(), Token::Minus) {
                self.advance();
                "-"
            } else {
                ""
            };
            let value = format!("{}{}", neg, Self::token_to_display_str(self.advance()));
            Ok(Statement::SetOption(SetOption::Other { option, value }))
        }
    }

    fn parse_on_off(&mut self) -> CasResult<bool> {
        match self.peek() {
            Token::On => {
                self.advance();
                Ok(true)
            }
            Token::Off => {
                self.advance();
                Ok(false)
            }
            other => Err(self.error(format!("expected ON or OFF, got {:?}", other))),
        }
    }

    fn parse_if(&mut self) -> CasResult<Statement> {
        self.expect(&Token::If)?;
        let condition = self.parse_expr()?;
        let then_branch = Box::new(self.parse_one()?);
        while matches!(self.peek(), Token::Semicolon) {
            self.advance();
        }
        let else_branch = if matches!(self.peek(), Token::Else) {
            self.advance();
            Some(Box::new(self.parse_one()?))
        } else {
            None
        };
        Ok(Statement::If {
            condition,
            then_branch,
            else_branch,
        })
    }

    fn parse_while(&mut self) -> CasResult<Statement> {
        self.expect(&Token::While)?;
        let condition = self.parse_expr()?;
        let body = Box::new(self.parse_one()?);
        Ok(Statement::While { condition, body })
    }

    fn parse_begin(&mut self) -> CasResult<Statement> {
        self.expect(&Token::Begin)?;

        // BEGIN TRAN[SACTION] [name]
        if matches!(self.peek(), Token::Tran | Token::Transaction) {
            self.advance();
            let name = self.parse_optional_tran_name();
            // PAR: `WITH MARK ['descr']`
            if matches!(self.peek(), Token::With) && matches!(self.peek_at(1), Token::Ident(s) if s.eq_ignore_ascii_case("mark")) {
                self.advance();
                self.advance();
                if matches!(self.peek(), Token::StringLit(_) | Token::NStringLit(_)) {
                    self.advance();
                }
            }
            return Ok(Statement::BeginTran { name });
        }
        // PAR: `BEGIN DISTRIBUTED TRAN[SACTION] [name]` (sem coordenador distribuído: transação local)
        if matches!(self.peek(), Token::Ident(s) if s.eq_ignore_ascii_case("distributed"))
            && matches!(self.peek_at(1), Token::Tran | Token::Transaction)
        {
            self.advance();
            self.advance();
            let name = self.parse_optional_tran_name();
            return Ok(Statement::BeginTran { name });
        }

        if self.is_broker_begin(0) {
            return self.parse_broker_begin();
        }

        // BEGIN TRY ... END TRY BEGIN CATCH ... END CATCH
        if matches!(self.peek(), Token::Try) {
            self.advance();
            let mut try_body = Vec::new();
            while !self.at_block_end() {
                while matches!(self.peek(), Token::Semicolon) {
                    self.advance();
                }
                if self.at_block_end() {
                    break;
                }
                self.line_marker(&mut try_body); // RT:
                try_body.push(self.parse_one()?);
                while matches!(self.peek(), Token::Semicolon) {
                    self.advance();
                }
            }
            self.expect(&Token::End)?;
            self.expect(&Token::Try)?;
            while matches!(self.peek(), Token::Semicolon) {
                self.advance();
            }
            self.expect(&Token::Begin)?;
            self.expect(&Token::Catch)?;
            let mut catch_body = Vec::new();
            while !self.at_block_end() {
                while matches!(self.peek(), Token::Semicolon) {
                    self.advance();
                }
                if self.at_block_end() {
                    break;
                }
                self.line_marker(&mut catch_body); // RT:
                catch_body.push(self.parse_one()?);
                while matches!(self.peek(), Token::Semicolon) {
                    self.advance();
                }
            }
            self.expect(&Token::End)?;
            self.expect(&Token::Catch)?;
            return Ok(Statement::TryCatch {
                try_body,
                catch_body,
            });
        }

        // BEGIN ... END block
        let mut stmts = Vec::new();
        while !self.at_block_end() {
            while matches!(self.peek(), Token::Semicolon) {
                self.advance();
            }
            if self.at_block_end() {
                break;
            }
            self.line_marker(&mut stmts); // RT:
            stmts.push(self.parse_one()?);
            while matches!(self.peek(), Token::Semicolon) {
                self.advance();
            }
        }
        self.expect(&Token::End)?;
        Ok(Statement::Block(stmts))
    }

    fn parse_optional_tran_name(&mut self) -> Option<String> {
        match self.peek().clone() {
            Token::Ident(s) | Token::QuotedIdent(s) => {
                // Make sure this isn't a label (`lbl:`)
                if matches!(self.peek_at(1), Token::Colon) {
                    None
                } else {
                    self.advance();
                    Some(s)
                }
            }
            _ => None,
        }
    }

    fn parse_commit(&mut self) -> CasResult<Statement> {
        self.expect(&Token::Commit)?;
        let had_tran = self.consume_if(&Token::Tran)
            || self.consume_if(&Token::Transaction)
            || self.consume_if(&Token::Work);
        let name = if had_tran {
            self.parse_optional_tran_name()
        } else {
            None
        };
        // PAR: `WITH (DELAYED_DURABILITY = ON|OFF)` aceito e ignorado
        if matches!(self.peek(), Token::With) && matches!(self.peek_at(1), Token::LParen) {
            self.advance();
            self.skip_balanced_parens()?;
        }
        Ok(Statement::Commit { name })
    }

    fn parse_rollback(&mut self) -> CasResult<Statement> {
        self.expect(&Token::Rollback)?;
        let had_tran = self.consume_if(&Token::Tran)
            || self.consume_if(&Token::Transaction)
            || self.consume_if(&Token::Work);
        let name = if had_tran {
            self.parse_optional_tran_name()
        } else {
            None
        };
        Ok(Statement::Rollback { name })
    }

    fn parse_save_tran(&mut self) -> CasResult<Statement> {
        self.expect(&Token::Save)?;
        if matches!(self.peek(), Token::Tran | Token::Transaction) {
            self.advance();
        }
        let name = self.expect_ident()?;
        Ok(Statement::SaveTran { name })
    }

    fn parse_throw(&mut self) -> CasResult<Statement> {
        self.expect(&Token::Throw)?;
        if self.is_statement_terminator() {
            return Ok(Statement::Throw {
                error_number: None,
                message: None,
                state: None,
            });
        }
        let error_number = self.parse_expr()?;
        self.expect(&Token::Comma)?;
        let message = self.parse_expr()?;
        self.expect(&Token::Comma)?;
        let state = self.parse_expr()?;
        Ok(Statement::Throw {
            error_number: Some(error_number),
            message: Some(message),
            state: Some(state),
        })
    }

    fn parse_raiserror(&mut self) -> CasResult<Statement> {
        self.expect(&Token::Raiserror)?;
        // PAR: forma antiga sem parênteses (`RAISERROR @msg, 16, 1`, `RAISERROR 50001 'x'`) não é aceita
        // pelo SQL Server 2012+; o erro 102 aponta o token depois de RAISERROR.
        self.expect(&Token::LParen)?;
        let message = self.parse_expr()?;
        self.expect(&Token::Comma)?;
        let severity = self.parse_expr()?;
        self.expect(&Token::Comma)?;
        let state = self.parse_expr()?;
        let mut args = Vec::new();
        while matches!(self.peek(), Token::Comma) {
            self.advance();
            args.push(self.parse_expr()?);
        }
        self.expect(&Token::RParen)?;
        let mut options = Vec::new();
        if matches!(self.peek(), Token::With) {
            self.advance();
            loop {
                options.push(self.expect_ident_any()?);
                if matches!(self.peek(), Token::Comma) {
                    self.advance();
                } else {
                    break;
                }
            }
        }
        Ok(Statement::Raiserror {
            message,
            severity,
            state,
            args,
            options,
        })
    }

    fn parse_return(&mut self) -> CasResult<Statement> {
        self.expect(&Token::Return)?;
        if self.is_statement_terminator() {
            Ok(Statement::Return(None))
        } else {
            Ok(Statement::Return(Some(self.parse_expr()?)))
        }
    }

    /// Corpo de função de tabela inline: `RETURN [ ( ] select_stmt [ ) ]`. Só aqui `RETURN SELECT ...` sem parênteses é
    /// um valor (a mesma `Expr::Subquery` de `RETURN (SELECT ...)`); em procedure, trigger e lote, `RETURN` sem valor
    /// seguido de `SELECT`/`WITH` na linha seguinte são duas instruções (`IF @x = 1 RETURN` + `SELECT ...`).
    fn parse_inline_tvf_return(&mut self) -> CasResult<Statement> {
        if matches!(self.peek(), Token::Return) && matches!(self.peek_at(1), Token::Select | Token::With) {
            self.advance(); // RETURN
            return Ok(Statement::Return(Some(Expr::Subquery(std::sync::Arc::new(self.parse_subquery()?)))));
        }
        self.parse_return()
    }

    fn parse_exec(&mut self) -> CasResult<ExecStmt> {
        self.advance(); // EXEC or EXECUTE

        // Dynamic SQL: EXEC ('SELECT 1') or EXEC (@sql)
        if matches!(self.peek(), Token::LParen) {
            self.advance();
            let expr = self.parse_expr()?;
            self.expect(&Token::RParen)?;
            return Ok(ExecStmt {
                return_var: None,
                target: ExecTarget::DynamicSql(expr),
                args: Vec::new(),
            });
        }

        self.parse_exec_body()
    }

    fn parse_exec_body(&mut self) -> CasResult<ExecStmt> {
        let mut return_var = None;
        if let Token::Ident(ref s) = self.peek().clone() {
            if s.starts_with('@') && matches!(self.peek_at(1), Token::Eq) {
                return_var = Some(s.clone());
                self.advance();
                self.advance();
            }
        }

        let proc_name = self.parse_object_name()?;
        let mut args = Vec::new();

        let is_label_next = matches!(self.peek(), Token::Ident(_) | Token::QuotedIdent(_))
            && matches!(self.peek_at(1), Token::Colon);
        // PAR: `EXEC p WITH RECOMPILE|RESULT SETS (...)` sem argumentos: opção ignorada
        let with_only = matches!(self.peek(), Token::With);

        if !self.is_statement_terminator() && !is_label_next && !with_only {
            loop {
                let (name, value) =
                    if let Token::Ident(ref s) = self.peek().clone() {
                        if s.starts_with('@') && matches!(self.peek_at(1), Token::Eq) {
                            let param = s.clone();
                            self.advance();
                            self.advance();
                            (Some(param), self.parse_expr()?)
                        } else {
                            (None, self.parse_expr()?)
                        }
                    } else {
                        (None, self.parse_expr()?)
                    };
                let output = self.consume_if(&Token::Output) || self.consume_if(&Token::Out);
                args.push(ExecArg {
                    name,
                    value,
                    output,
                });
                if matches!(self.peek(), Token::Comma) {
                    self.advance();
                } else {
                    break;
                }
            }
        }
        // PAR: `WITH RECOMPILE` / `WITH RESULT SETS (...)` / `WITH EXECUTE AS` depois dos argumentos (ignorados)
        if matches!(self.peek(), Token::With)
            && matches!(self.peek_at(1), Token::Ident(_) | Token::Execute | Token::Exec)
        {
            self.advance();
            loop {
                match self.peek() {
                    Token::LParen => self.skip_balanced_parens()?,
                    Token::Semicolon | Token::Eof | Token::Go => break,
                    t if self.is_statement_terminator_core() && !matches!(t, Token::Exec | Token::Execute) => break,
                    _ => {
                        self.advance();
                    }
                }
            }
        }

        Ok(ExecStmt {
            return_var,
            target: ExecTarget::Procedure(proc_name),
            args,
        })
    }

    fn parse_dbcc(&mut self) -> CasResult<Statement> {
        self.expect(&Token::Dbcc)?;
        let command = self.expect_ident_any()?;
        let mut args = Vec::new();
        if matches!(self.peek(), Token::LParen) {
            self.advance();
            if !matches!(self.peek(), Token::RParen) {
                loop {
                    args.push(self.parse_expr()?);
                    if matches!(self.peek(), Token::Comma) {
                        self.advance();
                    } else {
                        break;
                    }
                }
            }
            self.expect(&Token::RParen)?;
        }
        let mut options = Vec::new();
        if matches!(self.peek(), Token::With) {
            self.advance();
            loop {
                options.push(self.expect_ident_any()?);
                if matches!(self.peek(), Token::Comma) {
                    self.advance();
                } else {
                    break;
                }
            }
        }
        Ok(Statement::Dbcc {
            command,
            args,
            options,
        })
    }

    // ========================================================================
    // Security: LOGIN, USER, ROLE, GRANT / DENY / REVOKE
    // ========================================================================

    fn parse_create_login(&mut self) -> CasResult<Statement> {
        self.expect(&Token::Login)?;
        let name = self.expect_ident()?;
        let mut password = None;
        let mut options = Vec::new();
        let mut external = false;

        if matches!(self.peek(), Token::From) {
            self.advance();
            let source = self.expect_ident_any()?;
            external = source.eq_ignore_ascii_case("EXTERNAL");
            if external {
                let provider = self.expect_ident_any()?;
                if !provider.eq_ignore_ascii_case("PROVIDER") {
                    return Err(self.error("expected PROVIDER after EXTERNAL"));
                }
            }
            options.push(("FROM".into(), source));
        }
        if matches!(self.peek(), Token::With) {
            self.advance();
            loop {
                if matches!(self.peek(), Token::Password) {
                    self.advance();
                    self.expect(&Token::Eq)?;
                    password = Some(self.expect_string_lit()?);
                } else {
                    let k = self.expect_ident_any()?;
                    if k.eq_ignore_ascii_case("FROM") {
                        return Err(self.error("FROM is not a WITH option"));
                    }
                    let external_id = external && (k.eq_ignore_ascii_case("TENANT_ID") || k.eq_ignore_ascii_case("OBJECT_ID"));
                    let v = if external_id {
                        self.expect(&Token::Eq)?;
                        self.expect_string_lit()?
                    } else if matches!(self.peek(), Token::Eq) {
                        self.advance();
                        Self::token_to_display_str(self.advance())
                    } else {
                        String::new()
                    };
                    options.push((k, v));
                }
                // PAR: flag solta depois da senha: `PASSWORD = 'x' MUST_CHANGE, CHECK_EXPIRATION = ON`
                if matches!(self.peek(), Token::Ident(s) if s.eq_ignore_ascii_case("must_change")) {
                    self.advance();
                    options.push(("MUST_CHANGE".to_string(), "ON".to_string()));
                }
                if matches!(self.peek(), Token::Comma) {
                    self.advance();
                } else {
                    break;
                }
            }
        }
        Ok(Statement::CreateLogin {
            name,
            password,
            options,
        })
    }

    fn parse_alter_login(&mut self) -> CasResult<Statement> {
        self.expect(&Token::Login)?;
        let name = self.expect_ident()?;
        let mut password = None;
        let mut enable = None;
        let mut unlock = false;
        let mut options = Vec::new();

        match self.peek() {
            Token::Enable => {
                self.advance();
                enable = Some(true);
            }
            Token::Disable => {
                self.advance();
                enable = Some(false);
            }
            Token::With => {
                self.advance();
                loop {
                    if matches!(self.peek(), Token::Password) {
                        self.advance();
                        self.expect(&Token::Eq)?;
                        password = Some(self.expect_string_lit()?);
                        // SEC: modificadores da senha, sem virgula: UNLOCK, MUST_CHANGE, OLD_PASSWORD = 'x'
                        loop {
                            if matches!(self.peek(), Token::Unlock) {
                                self.advance();
                                unlock = true;
                            } else if matches!(self.peek(), Token::Ident(w) if w.eq_ignore_ascii_case("must_change")) {
                                self.advance();
                                options.push(("MUST_CHANGE".to_string(), "ON".to_string()));
                            } else if matches!(self.peek(), Token::Ident(w) if w.eq_ignore_ascii_case("old_password")) {
                                self.advance();
                                self.expect(&Token::Eq)?;
                                options.push(("OLD_PASSWORD".to_string(), self.expect_string_lit()?));
                            } else {
                                break;
                            }
                        }
                    } else if matches!(self.peek(), Token::Unlock) {
                        self.advance();
                        unlock = true;
                    } else {
                        let k = self.expect_ident_any()?;
                        let v = if matches!(self.peek(), Token::Eq) {
                            self.advance();
                            Self::token_to_display_str(self.advance())
                        } else {
                            String::new()
                        };
                        options.push((k, v));
                    }
                    if matches!(self.peek(), Token::Comma) {
                        self.advance();
                    } else {
                        break;
                    }
                }
            }
            _ => {}
        }

        Ok(Statement::AlterLogin {
            name,
            password,
            enable,
            unlock,
            options,
        })
    }

    fn parse_create_user(&mut self) -> CasResult<Statement> {
        self.expect(&Token::User)?;
        let name = self.expect_ident()?;
        let mut for_login = None;
        let mut default_schema = None;
        let mut without_login = false;

        if matches!(self.peek(), Token::For | Token::From) {
            self.advance();
            self.expect(&Token::Login)?;
            for_login = Some(self.expect_ident()?);
        } else if matches!(self.peek(), Token::Without) {
            self.advance();
            self.expect(&Token::Login)?;
            without_login = true;
        }

        if matches!(self.peek(), Token::With) {
            self.advance();
            loop {
                let key = self.expect_ident_any()?;
                self.expect(&Token::Eq)?;
                let val = self.expect_ident_any()?;
                if key.eq_ignore_ascii_case("default_schema") {
                    default_schema = Some(val);
                }
                if matches!(self.peek(), Token::Comma) {
                    self.advance();
                } else {
                    break;
                }
            }
        }

        Ok(Statement::CreateUser {
            name,
            for_login,
            default_schema,
            without_login,
        })
    }

    fn parse_alter_user(&mut self) -> CasResult<Statement> {
        self.expect(&Token::User)?;
        let name = self.expect_ident()?;
        let mut default_schema = None;
        let mut new_name = None;
        let mut login = None;

        if matches!(self.peek(), Token::With) {
            self.advance();
            loop {
                let key = self.expect_ident_any()?;
                self.expect(&Token::Eq)?;
                let val = self.expect_ident_any()?;
                if key.eq_ignore_ascii_case("default_schema") {
                    default_schema = Some(val);
                } else if key.eq_ignore_ascii_case("name") {
                    new_name = Some(val);
                } else if key.eq_ignore_ascii_case("login") {
                    login = Some(val);
                }
                if matches!(self.peek(), Token::Comma) {
                    self.advance();
                } else {
                    break;
                }
            }
        }

        Ok(Statement::AlterUser {
            name,
            default_schema,
            new_name,
            login,
        })
    }

    fn parse_create_role(&mut self) -> CasResult<Statement> {
        self.expect(&Token::Role)?;
        let name = self.expect_ident()?;
        let authorization = if matches!(self.peek(), Token::Authorization) {
            self.advance();
            Some(self.expect_ident()?)
        } else {
            None
        };
        Ok(Statement::CreateRole {
            name,
            authorization,
        })
    }

    /// SEC: `master`, `certificate`, `symmetric`, `asymmetric` (inicio de DDL de criptografia).
    fn is_crypto_kind_word(s: &str) -> bool {
        matches!(
            s.to_ascii_lowercase().as_str(),
            "master" | "certificate" | "symmetric" | "asymmetric"
        )
    }

    /// SEC: `<verb> MASTER KEY ...` / `CERTIFICATE n ...` / `SYMMETRIC KEY n ...` / `ASYMMETRIC KEY n ...`.
    /// Os tokens restantes viram `words` (strings sem aspas, palavras em maiusculas quando nao literais).
    fn parse_crypto_ddl(&mut self, verb: &str) -> CasResult<Statement> {
        let first = Self::token_to_display_str(self.advance()).to_ascii_uppercase();
        let (kind, name) = if first == "CERTIFICATE" {
            ("CERTIFICATE".to_string(), self.expect_ident()?)
        } else {
            self.expect(&Token::Key)?;
            if first == "MASTER" {
                ("MASTER KEY".to_string(), String::new())
            } else {
                (format!("{} KEY", first), self.expect_ident()?)
            }
        };
        let mut words = Vec::new();
        // `WITH`, `OPEN` etc. fazem parte da sintaxe de chaves (WITH SUBJECT = .., WITH ALGORITHM = ..): so para em `;`/GO/EOF
        // ou no inicio de outro comando (CREATE/ALTER/DROP/SELECT/EXEC/...). `ENCRYPTION BY`, `DECRYPTION BY` sao palavras comuns.
        while !matches!(self.peek(), Token::Eof | Token::Semicolon | Token::Go)
            && (matches!(self.peek(), Token::With) || !self.is_statement_terminator())
        {
            match self.advance() {
                Token::StringLit(s) | Token::NStringLit(s) => words.push(format!("'{}", s)),
                Token::Ident(s) | Token::QuotedIdent(s) => words.push(s),
                Token::Number(n) => words.push(n),
                Token::Comma | Token::Eq | Token::LParen | Token::RParen => {}
                other => words.push(Self::token_to_display_str(other)),
            }
        }
        Ok(Statement::CryptoDdl {
            verb: verb.to_string(),
            kind,
            name,
            words,
        })
    }

    fn parse_alter_role(&mut self) -> CasResult<Statement> {
        self.expect(&Token::Role)?;
        let name = self.expect_ident()?;
        let action = match self.peek() {
            Token::Add => {
                self.advance();
                self.expect(&Token::Member)?;
                AlterRoleAction::AddMember(self.expect_ident()?)
            }
            Token::Drop => {
                self.advance();
                self.expect(&Token::Member)?;
                AlterRoleAction::DropMember(self.expect_ident()?)
            }
            Token::With => {
                self.advance();
                self.expect(&Token::Name)?;
                self.expect(&Token::Eq)?;
                AlterRoleAction::NewName(self.expect_ident()?)
            }
            other => {
                return Err(self.error(format!(
                    "expected ADD MEMBER, DROP MEMBER, or WITH NAME in ALTER ROLE, got {:?}",
                    other
                )))
            }
        };
        Ok(Statement::AlterRole { name, action })
    }

    fn parse_permission(&mut self, action: PermissionAction) -> CasResult<Statement> {
        self.advance(); // GRANT, DENY, or REVOKE

        // SEC: `REVOKE GRANT OPTION FOR perm ...`
        let mut grant_option_for = false;
        if matches!(self.peek(), Token::Grant) && matches!(self.peek_at(1), Token::Option) {
            self.advance();
            self.advance();
            if matches!(self.peek(), Token::For) {
                self.advance();
            }
            grant_option_for = true;
        }

        // Parse comma-separated permission names (supporting multi-word permissions like CREATE TABLE, VIEW DEFINITION, BACKUP DATABASE, ALL PRIVILEGES)
        let mut permissions = Vec::new();
        // SEC: colunas de `SELECT (a, b) ON t` (aplicam a todas as permissoes da lista, como no SQL Server).
        let mut columns: Vec<String> = Vec::new();
        loop {
            let mut perm_words = vec![self.expect_ident_any()?];
            while !matches!(
                self.peek(),
                Token::Comma | Token::On | Token::To | Token::From | Token::Semicolon | Token::Eof
            ) {
                if matches!(self.peek(), Token::LParen) {
                    self.advance();
                    loop {
                        columns.push(self.expect_ident_any()?);
                        if matches!(self.peek(), Token::Comma) {
                            self.advance();
                        } else {
                            break;
                        }
                    }
                    self.expect(&Token::RParen)?;
                    continue;
                }
                perm_words.push(self.expect_ident_any()?);
            }
            permissions.push(perm_words.join(" ").to_ascii_uppercase());
            if matches!(self.peek(), Token::Comma) {
                self.advance();
            } else {
                break;
            }
        }

        let mut class: Option<String> = None;
        let on_object = if matches!(self.peek(), Token::On) {
            self.advance();
            // Optional securable class prefix like OBJECT::dbo.t or SCHEMA::dbo
            if Self::token_to_display_str(self.peek().clone()).eq_ignore_ascii_case("MESSAGE")
                && Self::token_to_display_str(self.peek_at(1).clone()).eq_ignore_ascii_case("TYPE")
                && matches!(self.peek_at(2), Token::ColonColon) {
                self.advance();
                self.advance();
                self.advance();
                class = Some("MESSAGE TYPE".into());
            } else if matches!(self.peek_at(1), Token::ColonColon) {
                class = Some(Self::token_to_display_str(self.advance()).to_ascii_uppercase());
                self.advance();
            }
            Some(self.parse_object_name()?)
        } else {
            None
        };

        // TO (GRANT/DENY) or FROM (REVOKE)
        if matches!(self.peek(), Token::To | Token::From) {
            self.advance();
        } else {
            return Err(self.error(format!(
                "expected TO or FROM in {:?} statement, got {:?}",
                action,
                self.peek()
            )));
        }

        let mut principals = Vec::new();
        loop {
            principals.push(self.expect_ident_any()?);
            if matches!(self.peek(), Token::Comma) {
                self.advance();
            } else {
                break;
            }
        }

        let mut with_grant_option = false;
        let mut cascade = false;

        if matches!(self.peek(), Token::With) {
            self.advance();
            if matches!(self.peek(), Token::Grant) {
                self.advance();
                self.expect(&Token::Option)?;
                with_grant_option = true;
            }
        }
        if matches!(self.peek(), Token::Cascade) {
            self.advance();
            cascade = true;
        }
        // SEC: `AS grantor`
        let mut as_principal = None;
        if matches!(self.peek(), Token::As) {
            self.advance();
            as_principal = Some(self.expect_ident_any()?);
        }

        Ok(Statement::Permission {
            action,
            permissions,
            on_object,
            principals,
            with_grant_option,
            cascade,
            columns,
            class,
            as_principal,
            grant_option_for,
        })
    }

    // ========================================================================
    // Backup / Restore
    // ========================================================================

    fn parse_backup(&mut self) -> CasResult<Statement> {
        self.expect(&Token::Backup)?;
        let kind = match self.peek() {
            Token::Database => {
                self.advance();
                BackupKind::Database
            }
            Token::Log => {
                self.advance();
                BackupKind::Log
            }
            other => {
                return Err(self.error(format!(
                    "expected DATABASE or LOG after BACKUP, got {:?}",
                    other
                )))
            }
        };
        let database = self.expect_ident()?;
        let mut options = Vec::new();
        // W1: `FILE = 'x'` / `FILEGROUP = 'x'` (partial backup), comma separated
        while matches!(self.peek(), Token::File)
            || matches!(self.peek(), Token::Ident(s) if s.eq_ignore_ascii_case("filegroup") || s.eq_ignore_ascii_case("readonly_filegroups"))
        {
            let k = Self::token_to_display_str(self.advance()).to_ascii_uppercase();
            self.expect(&Token::Eq)?;
            let v = self.expect_string_or_var()?;
            options.push(BackupOption::FileSpec(k, v));
            if matches!(self.peek(), Token::Comma) {
                self.advance();
            }
        }
        self.expect(&Token::To)?;
        // BAK: `TO <logical device>` (sp_addumpdevice) => "\u{2}dev:<name>", resolved by the executor
        let to_disk = if matches!(self.peek(), Token::Ident(s) if !s.starts_with('@'))
            || matches!(self.peek(), Token::QuotedIdent(_))
        {
            format!("\u{2}dev:{}", self.expect_ident()?)
        } else {
            self.expect(&Token::Disk)?;
            self.expect(&Token::Eq)?;
            self.expect_string_or_var()?
        };
        // W1: striped set `TO DISK=a, DISK=b` and `MIRROR TO DISK=c`
        while matches!(self.peek(), Token::Comma) && matches!(self.peek_at(1), Token::Disk) {
            self.advance();
            self.advance();
            self.expect(&Token::Eq)?;
            options.push(BackupOption::Disk(self.expect_string_or_var()?));
        }
        while matches!(self.peek(), Token::Ident(s) if s.eq_ignore_ascii_case("mirror")) {
            self.advance();
            self.expect(&Token::To)?;
            self.expect(&Token::Disk)?;
            self.expect(&Token::Eq)?;
            options.push(BackupOption::MirrorDisk(self.expect_string_or_var()?));
            while matches!(self.peek(), Token::Comma) && matches!(self.peek_at(1), Token::Disk) {
                self.advance();
                self.advance();
                self.expect(&Token::Eq)?;
                options.push(BackupOption::MirrorDisk(self.expect_string_or_var()?));
            }
        }

        if matches!(self.peek(), Token::With) {
            self.advance();
            loop {
                let opt = match self.peek() {
                    Token::Differential => {
                        self.advance();
                        BackupOption::Differential
                    }
                    Token::CopyOnly => {
                        self.advance();
                        BackupOption::CopyOnly
                    }
                    Token::Compression => {
                        self.advance();
                        BackupOption::Compression
                    }
                    Token::NoCompression => {
                        self.advance();
                        BackupOption::NoCompression
                    }
                    Token::Init => {
                        self.advance();
                        BackupOption::Init
                    }
                    Token::NoInit => {
                        self.advance();
                        BackupOption::NoInit
                    }
                    Token::Format => {
                        self.advance();
                        BackupOption::Format
                    }
                    Token::NoFormat => {
                        self.advance();
                        BackupOption::NoFormat
                    }
                    Token::Checksum => {
                        self.advance();
                        BackupOption::Checksum
                    }
                    Token::NoRecovery => {
                        self.advance();
                        BackupOption::NoRecovery
                    }
                    Token::Stats => {
                        self.advance();
                        let pct = if matches!(self.peek(), Token::Eq) {
                            self.advance();
                            Some(self.expect_usize()? as u32)
                        } else {
                            None
                        };
                        BackupOption::Stats(pct)
                    }
                    Token::Name => {
                        self.advance();
                        self.expect(&Token::Eq)?;
                        BackupOption::Name(self.expect_string_lit()?)
                    }
                    Token::Description => {
                        self.advance();
                        self.expect(&Token::Eq)?;
                        BackupOption::Description(self.expect_string_lit()?)
                    }
                    _ => {
                        let k = self.expect_ident_any()?;
                        let v = if matches!(self.peek(), Token::Eq) {
                            self.advance();
                            Some(Self::token_to_display_str(self.advance()))
                        } else if matches!(self.peek(), Token::LParen) {
                            // BAK: `ENCRYPTION (ALGORITHM = AES_256, SERVER CERTIFICATE = name)` => Some(<name>)
                            self.advance();
                            let mut depth = 1usize;
                            let mut words: Vec<String> = Vec::new();
                            while depth > 0 {
                                match self.advance() {
                                    Token::LParen => depth += 1,
                                    Token::RParen => depth -= 1,
                                    Token::Eof => return Err(self.error("unterminated '('")),
                                    t => words.push(Self::token_to_display_str(t)),
                                }
                            }
                            words
                                .iter()
                                .position(|w| w.eq_ignore_ascii_case("certificate"))
                                .and_then(|i| words.get(i + 2).cloned())
                                .or(Some(String::new()))
                        } else {
                            None
                        };
                        BackupOption::Custom(k, v)
                    }
                };
                options.push(opt);
                if matches!(self.peek(), Token::Comma) {
                    self.advance();
                } else {
                    break;
                }
            }
        }

        Ok(Statement::Backup {
            kind,
            database,
            to_disk,
            options,
        })
    }

    fn parse_restore(&mut self) -> CasResult<Statement> {
        self.expect(&Token::Restore)?;
        let (kind, database) = match self.peek() {
            Token::Database => {
                self.advance();
                (RestoreKind::Database, Some(self.expect_ident()?))
            }
            Token::Log => {
                self.advance();
                (RestoreKind::Log, Some(self.expect_ident()?))
            }
            Token::HeaderOnly => {
                self.advance();
                (RestoreKind::HeaderOnly, None)
            }
            Token::FileListOnly => {
                self.advance();
                (RestoreKind::FileListOnly, None)
            }
            Token::VerifyOnly => {
                self.advance();
                (RestoreKind::VerifyOnly, None)
            }
            Token::LabelOnly => {
                self.advance();
                (RestoreKind::LabelOnly, None)
            }
            other => {
                return Err(self.error(format!(
                    "expected DATABASE, LOG, HEADERONLY, FILELISTONLY, VERIFYONLY, or LABELONLY after RESTORE, got {:?}",
                    other
                )))
            }
        };

        let mut options = Vec::new();
        // W1: `RESTORE DATABASE x [WITH RECOVERY]` without FROM => empty `from_disk`
        let from_disk = if matches!(self.peek(), Token::From) {
            self.advance();
            // BAK: `FROM <logical device>` => "\u{2}dev:<name>"
            let first = if matches!(self.peek(), Token::Ident(s) if !s.starts_with('@'))
                || matches!(self.peek(), Token::QuotedIdent(_))
            {
                format!("\u{2}dev:{}", self.expect_ident()?)
            } else {
                self.expect(&Token::Disk)?;
                self.expect(&Token::Eq)?;
                self.expect_string_or_var()?
            };
            while matches!(self.peek(), Token::Comma) && matches!(self.peek_at(1), Token::Disk) {
                self.advance();
                self.advance();
                self.expect(&Token::Eq)?;
                options.push(RestoreOption::Disk(self.expect_string_or_var()?));
            }
            first
        } else if matches!(kind, RestoreKind::Database | RestoreKind::Log)
            && matches!(self.peek(), Token::With | Token::Eof | Token::Semicolon | Token::Go)
        {
            String::new()
        } else {
            self.expect(&Token::From)?;
            String::new()
        };

        if matches!(self.peek(), Token::With) {
            self.advance();
            loop {
                let opt = match self.peek() {
                    Token::Move => {
                        self.advance();
                        let logical_name = self.expect_string_lit()?;
                        self.expect(&Token::To)?;
                        let physical_path = self.expect_string_lit()?;
                        RestoreOption::Move {
                            logical_name,
                            physical_path,
                        }
                    }
                    Token::Replace => {
                        self.advance();
                        RestoreOption::Replace
                    }
                    Token::Recovery => {
                        self.advance();
                        RestoreOption::Recovery
                    }
                    Token::NoRecovery => {
                        self.advance();
                        RestoreOption::NoRecovery
                    }
                    Token::Standby => {
                        self.advance();
                        self.expect(&Token::Eq)?;
                        RestoreOption::Standby(self.expect_string_lit()?)
                    }
                    Token::File => {
                        self.advance();
                        self.expect(&Token::Eq)?;
                        RestoreOption::File(self.expect_usize()? as u32)
                    }
                    Token::Stats => {
                        self.advance();
                        let pct = if matches!(self.peek(), Token::Eq) {
                            self.advance();
                            Some(self.expect_usize()? as u32)
                        } else {
                            None
                        };
                        RestoreOption::Stats(pct)
                    }
                    Token::Checksum => {
                        self.advance();
                        RestoreOption::Checksum
                    }
                    Token::StopAt => {
                        self.advance();
                        self.expect(&Token::Eq)?;
                        RestoreOption::StopAt(self.expect_string_lit()?)
                    }
                    _ => {
                        let k = self.expect_ident_any()?;
                        let v = if matches!(self.peek(), Token::Eq) {
                            self.advance();
                            Some(Self::token_to_display_str(self.advance()))
                        } else {
                            None
                        };
                        RestoreOption::Custom(k, v)
                    }
                };
                options.push(opt);
                if matches!(self.peek(), Token::Comma) {
                    self.advance();
                } else {
                    break;
                }
            }
        }

        Ok(Statement::Restore {
            kind,
            database,
            from_disk,
            options,
        })
    }

    // ========================================================================
    // Helpers
    // ========================================================================

    fn skip_balanced_parens(&mut self) -> CasResult<()> {
        self.expect(&Token::LParen)?;
        let mut depth = 1usize;
        while depth > 0 {
            match self.advance() {
                Token::LParen => depth += 1,
                Token::RParen => depth -= 1,
                Token::Eof => return Err(self.error("unterminated '('")),
                _ => {}
            }
        }
        Ok(())
    }

    /// W1: string literal, or an `@variable` (returned with its `@`; the executor resolves it).
    fn expect_string_or_var(&mut self) -> CasResult<String> {
        match self.peek().clone() {
            Token::Ident(s) if s.starts_with('@') => {
                self.advance();
                Ok(s)
            }
            _ => self.expect_string_lit(),
        }
    }

    /// W1: accept and ignore index/constraint storage options: `WITH (...)`, `ON [filegroup]`,
    /// `ON ps(col)`, `TEXTIMAGE_ON x`, `FILESTREAM_ON x`.
    fn skip_storage_options(&mut self) -> CasResult<()> {
        self.storage_options().map(|_| ())
    }

    fn storage_options(&mut self) -> CasResult<bool> {
        let mut drop_existing = false;
        loop {
            match self.peek().clone() {
                Token::With if matches!(self.peek_at(1), Token::Ident(s) if s.eq_ignore_ascii_case("ledger"))
                    && matches!(self.peek_at(2), Token::Eq) && matches!(self.peek_at(3), Token::On | Token::Off) => {
                    self.advance();
                    self.ledger = self.parse_ledger_option()?;
                }
                Token::With if matches!(self.peek_at(1), Token::LParen) => {
                    self.advance();
                    let start = self.pos;
                    self.skip_balanced_parens()?;
                    let end = self.pos;
                    let mut depth = 0;
                    for (offset, token) in self.toks[start..end].iter().enumerate() {
                        match &token.token {
                            Token::LParen => depth += 1,
                            Token::RParen => depth -= 1,
                            Token::Ident(name) if depth == 1 && name.eq_ignore_ascii_case("drop_existing") => {
                                let pos = start + offset;
                                if self.toks.get(pos + 1).is_some_and(|token| matches!(token.token, Token::Eq)) {
                                    drop_existing = self.toks.get(pos + 2).is_some_and(|token| matches!(token.token, Token::On));
                                }
                            }
                            _ => {}
                        }
                    }
                    self.note_system_versioning(start, end); // PAR
                    self.scan_table_ledger(start, end)?;
                }
                // PAR: opção legada sem parênteses: `WITH IGNORE_DUP_KEY`, `WITH PAD_INDEX, FILLFACTOR = 80`
                // (não confundir com CTE `WITH nome AS (...)` / `WITH nome (cols) AS`).
                Token::With
                    if matches!(self.peek_at(1), Token::Ident(s) if matches!(s.to_ascii_lowercase().as_str(),
                        "ignore_dup_key" | "pad_index" | "fillfactor" | "drop_existing" | "sort_in_tempdb"
                        | "statistics_norecompute" | "allow_row_locks" | "allow_page_locks" | "online")) =>
                {
                    self.advance();
                    loop {
                        let option = self.advance();
                        let replace = matches!(option, Token::Ident(name) if name.eq_ignore_ascii_case("drop_existing"));
                        if matches!(self.peek(), Token::Eq) {
                            self.advance();
                            let value = self.advance();
                            if replace { drop_existing = matches!(value, Token::On); }
                        } else if replace {
                            drop_existing = true;
                        }
                        if matches!(self.peek(), Token::Comma) {
                            self.advance();
                        } else {
                            break;
                        }
                    }
                }
                Token::On => {
                    self.advance();
                    if matches!(self.peek(), Token::Eof) {
                        break;
                    }
                    self.advance();
                    if matches!(self.peek(), Token::LParen) {
                        self.skip_balanced_parens()?;
                    }
                }
                Token::Ident(s)
                    if s.eq_ignore_ascii_case("textimage_on")
                        || s.eq_ignore_ascii_case("filestream_on") =>
                {
                    self.advance();
                    self.advance();
                }
                _ => break,
            }
        }
        Ok(drop_existing)
    }

    /// Lê a opção de entrada NULL da função; as outras opções continuam aceitas e ignoradas.
    fn parse_routine_with_options(&mut self, function: bool) -> CasResult<bool> {
        if !self.consume_if(&Token::With) {
            return Ok(false);
        }
        let mut null_on_null_input = false;
        let mut prev_exec = false;
        let mut option_start = true;
        loop {
            match self.peek() {
                Token::Eof => break,
                Token::As if !prev_exec => break,
                Token::Order if function => break,
                _ if function && option_start && (self.broker_is("returns") || self.broker_is("called")) => {
                    null_on_null_input = self.consume_if(&Token::Returns);
                    if null_on_null_input {
                        self.expect(&Token::Null)?;
                    } else {
                        self.broker_expect("called")?;
                    }
                    self.expect(&Token::On)?;
                    self.expect(&Token::Null)?;
                    self.broker_expect("input")?;
                    option_start = false;
                    prev_exec = false;
                }
                t => {
                    prev_exec = matches!(t, Token::Exec | Token::Execute);
                    option_start = matches!(t, Token::Comma);
                    self.advance();
                }
            }
        }
        Ok(null_on_null_input)
    }

    fn parse_cursor_name(&mut self) -> CasResult<String> {
        if matches!(self.peek(), Token::Ident(s) if s.eq_ignore_ascii_case("global"))
            && matches!(self.peek_at(1), Token::Ident(_) | Token::QuotedIdent(_))
        {
            self.advance();
        }
        match self.peek().clone() {
            Token::Ident(s) | Token::QuotedIdent(s) => {
                self.advance();
                Ok(s)
            }
            other => Err(self.error(format!("expected cursor name, got {:?}", other))),
        }
    }

    fn parse_declare_cursor(&mut self) -> CasResult<Statement> {
        let name = self.expect_ident()?;
        self.parse_cursor_rest(name)
    }

    /// Resto de `DECLARE c [opções] CURSOR [opções] FOR select ...` e de `SET @c = CURSOR [opções] FOR select`
    /// (PAR: compartilhado; `name` do SET vem com `@`).
    fn parse_cursor_rest(&mut self, name: String) -> CasResult<Statement> {
        let mut options = Vec::new();
        while !matches!(self.peek(), Token::For | Token::Eof) {
            let w = Self::token_to_display_str(self.advance()).to_ascii_uppercase();
            if w != "CURSOR" {
                options.push(w);
            }
        }
        self.expect(&Token::For)?;
        let query = Box::new(self.parse_query()?);
        let mut update_columns = Vec::new();
        if matches!(self.peek(), Token::For) {
            self.advance();
            if matches!(self.peek(), Token::Update) {
                self.advance();
                options.push("FOR_UPDATE".to_string());
                if matches!(self.peek(), Token::Of) {
                    self.advance();
                    loop {
                        update_columns.push(self.expect_ident()?);
                        if matches!(self.peek(), Token::Comma) {
                            self.advance();
                        } else {
                            break;
                        }
                    }
                }
            } else if matches!(self.peek(), Token::Read) {
                self.advance();
                self.expect(&Token::Only)?;
                options.push("READ_ONLY".to_string());
            } else {
                return Err(self.error("expected UPDATE or READ ONLY after FOR in DECLARE CURSOR"));
            }
        }
        Ok(Statement::DeclareCursor {
            name,
            options,
            query,
            update_columns,
        })
    }

    fn parse_fetch(&mut self) -> CasResult<Statement> {
        self.expect(&Token::Fetch)?;
        let direction = match self.peek().clone() {
            Token::Next => {
                self.advance();
                CursorFetchDirection::Next
            }
            Token::First => {
                self.advance();
                CursorFetchDirection::First
            }
            Token::Ident(s) if s.eq_ignore_ascii_case("prior") && !matches!(self.peek_at(1), Token::Into) => {
                self.advance();
                CursorFetchDirection::Prior
            }
            Token::Ident(s) if s.eq_ignore_ascii_case("last") && !matches!(self.peek_at(1), Token::Into) => {
                self.advance();
                CursorFetchDirection::Last
            }
            Token::Ident(s) if s.eq_ignore_ascii_case("absolute") => {
                self.advance();
                CursorFetchDirection::Absolute(self.parse_expr()?)
            }
            Token::Ident(s) if s.eq_ignore_ascii_case("relative") => {
                self.advance();
                CursorFetchDirection::Relative(self.parse_expr()?)
            }
            _ => CursorFetchDirection::Next,
        };
        self.consume_if(&Token::From);
        let name = self.parse_cursor_name()?;
        let mut into = Vec::new();
        if matches!(self.peek(), Token::Into) {
            self.advance();
            loop {
                into.push(self.expect_var_name()?);
                if matches!(self.peek(), Token::Comma) {
                    self.advance();
                } else {
                    break;
                }
            }
        }
        Ok(Statement::FetchCursor {
            direction,
            name,
            into,
        })
    }

    fn parse_execute_as(&mut self) -> CasResult<Statement> {
        self.advance(); // EXEC / EXECUTE
        self.expect(&Token::As)?;
        let kind = match self.peek().clone() {
            Token::User => {
                self.advance();
                ExecuteAsKind::User
            }
            Token::Login => {
                self.advance();
                ExecuteAsKind::Login
            }
            Token::Ident(s) if s.eq_ignore_ascii_case("caller") => {
                self.advance();
                ExecuteAsKind::Caller
            }
            Token::Ident(s) if s.eq_ignore_ascii_case("owner") => {
                self.advance();
                ExecuteAsKind::Owner
            }
            Token::Ident(s) if s.eq_ignore_ascii_case("self") => {
                self.advance();
                ExecuteAsKind::SelfPrincipal
            }
            other => {
                return Err(self.error(format!(
                    "expected USER, LOGIN, CALLER, OWNER or SELF after EXECUTE AS, got {:?}",
                    other
                )))
            }
        };
        let principal = if matches!(kind, ExecuteAsKind::User | ExecuteAsKind::Login) {
            self.expect(&Token::Eq)?;
            Some(self.expect_string_or_var()?)
        } else {
            None
        };
        // optional `WITH NO REVERT` / `WITH COOKIE INTO @c`
        let mut no_revert = false;
        if matches!(self.peek(), Token::With) {
            if matches!(self.peek_at(1), Token::No) {
                self.advance();
                self.advance();
                self.advance();
                no_revert = true;
            } else if matches!(self.peek_at(1), Token::Ident(c) if c.eq_ignore_ascii_case("cookie")) {
                self.advance();
                self.advance();
                self.expect(&Token::Into)?;
                self.expect_var_name()?;
            }
        }
        Ok(Statement::ExecuteAs { kind, principal, no_revert })
    }

    fn parse_enable_disable_trigger(&mut self) -> CasResult<Statement> {
        let enable = matches!(self.advance(), Token::Enable);
        self.expect(&Token::Trigger)?;
        let names = if matches!(self.peek(), Token::All) {
            self.advance();
            Vec::new()
        } else {
            self.parse_object_name_list()?
        };
        self.expect(&Token::On)?;
        let on = if matches!(self.peek(), Token::Database) {
            self.advance();
            None
        } else if matches!(self.peek(), Token::All) {
            self.advance();
            self.advance(); // SERVER
            None
        } else {
            Some(self.parse_object_name()?)
        };
        Ok(Statement::EnableDisableTrigger { enable, names, on })
    }

    /// ponytail: o comando de estatística vira um ALTER INDEX sem efeito, que pede a mesma permissão (ALTER na tabela); precisa de
    /// comando próprio quando houver estatísticas.
    fn statistics(table: ObjectName) -> Statement {
        Statement::AlterIndex { name: None, table, action: "STATISTICS".into() }
    }

    fn parse_alter_index(&mut self) -> CasResult<Statement> {
        self.expect(&Token::Index)?;
        let name = if matches!(self.peek(), Token::All) {
            self.advance();
            None
        } else {
            Some(self.expect_ident()?)
        };
        self.expect(&Token::On)?;
        let table = self.parse_object_name()?;
        let action = Self::token_to_display_str(self.advance()).to_ascii_uppercase();
        loop {
            match self.peek() {
                Token::Eof | Token::Semicolon | Token::Go => break,
                Token::With | Token::LParen => {
                    if matches!(self.peek(), Token::With) {
                        self.advance();
                    }
                    if matches!(self.peek(), Token::LParen) {
                        self.skip_balanced_parens()?;
                    }
                }
                _ if self.is_statement_terminator() => break,
                _ => {
                    self.advance();
                }
            }
        }
        Ok(Statement::AlterIndex {
            name,
            table,
            action,
        })
    }

    /// W1: `SELECT @v = MAX(x), @n = COUNT(*) FROM t [WHERE ...]` => every aggregate item becomes its own
    /// scalar subquery (`SELECT @v = (SELECT MAX(x) FROM t WHERE ...)`), because the executor evaluates
    /// `SELECT @var = ...` per row without aggregation.
    fn desugar_var_assign_aggregates(mut q: Query) -> Statement {
        let SetExpr::Select(sel) = &mut q.body else {
            return Statement::Query(Box::new(q));
        };
        let has_agg = !sel.projection.is_empty()
            && sel
                .projection
                .iter()
                .all(|p| matches!(p, SelectItem::VarAssign { .. }))
            && sel.projection.iter().any(|p| match p {
                SelectItem::VarAssign { expr, .. } => expr_has_aggregate(expr),
                _ => false,
            });
        if !has_agg
            || sel.distinct
            || sel.top.is_some()
            || sel.having.is_some()
            || !sel.group_by.is_empty()
            || sel.into.is_some()
        {
            return Statement::Query(Box::new(q));
        }
        let from = std::mem::take(&mut sel.from);
        let where_clause = sel.where_clause.take();
        let ctes = std::mem::take(&mut q.ctes);
        for item in sel.projection.iter_mut() {
            if let SelectItem::VarAssign { expr, .. } = item {
                if expr_has_aggregate(expr) {
                    let inner = std::mem::replace(expr, Expr::Literal(Literal::Null));
                    let sub = Query {
                        ctes: ctes.clone(),
                        body: SetExpr::Select(Box::new(Select {
                            distinct: false,
                            top: None,
                            projection: vec![SelectItem::Expr {
                                expr: inner,
                                alias: None,
                            }],
                            into: None,
                            from: from.clone(),
                            where_clause: where_clause.clone(),
                            group_by: Vec::new(),
                            having: None,
                        })),
                        order_by: Vec::new(),
                        offset_fetch: None,
                        for_clause: None,
                        max_recursion: None,
                    };
                    *expr = Expr::Subquery(std::sync::Arc::new(sub));
                }
            }
        }
        // ponytail: non-aggregate items now see no FROM (constants/variables only), matching SQL Server
        // where mixing bare columns with aggregates is an error anyway.
        Statement::Query(Box::new(q))
    }

    /// W1: `src PIVOT (agg(col) FOR pivot_col IN ([a],[b])) alias` and `src UNPIVOT (val FOR name IN (c1,c2)) alias`,
    /// rewritten to an equivalent derived table (GROUP BY + CASE, resp. UNION ALL).
    /// ponytail: the source must be a derived table with an explicit column list (the other columns are the
    /// grouping columns); add catalog-aware expansion when plain tables are needed.
    fn maybe_pivot(&mut self, source: TableFactor) -> CasResult<TableFactor> {
        let is_pivot = matches!(self.peek(), Token::Ident(s) if s.eq_ignore_ascii_case("pivot"))
            && matches!(self.peek_at(1), Token::LParen);
        let is_unpivot = matches!(self.peek(), Token::Ident(s) if s.eq_ignore_ascii_case("unpivot"))
            && matches!(self.peek_at(1), Token::LParen);
        if !is_pivot && !is_unpivot {
            return Ok(source);
        }
        self.advance();
        self.expect(&Token::LParen)?;

        let src_cols: Option<Vec<String>> = match &source {
            TableFactor::Derived { subquery, .. } => match &subquery.body {
                SetExpr::Select(s) => {
                    let mut cols = Vec::new();
                    let mut ok = true;
                    for it in &s.projection {
                        match it {
                            SelectItem::Expr { alias: Some(a), .. } => cols.push(a.clone()),
                            SelectItem::Expr {
                                expr: Expr::Identifier(n),
                                ..
                            } => cols.push(n.clone()),
                            SelectItem::Expr {
                                expr: Expr::CompoundIdentifier(p),
                                ..
                            } => cols.push(p.last().cloned().unwrap_or_default()),
                            _ => ok = false,
                        }
                    }
                    if ok {
                        Some(cols)
                    } else {
                        None
                    }
                }
                _ => None,
            },
            _ => None,
        };
        let Some(src_cols) = src_cols else {
            return Err(self.error(
                "PIVOT/UNPIVOT source must be a derived table with an explicit column list",
            ));
        };
        let src_alias = match &source {
            TableFactor::Derived { alias, .. } => alias.clone(),
            _ => None,
        };

        let from_src = |src: TableFactor| {
            vec![TableWithJoins {
                relation: src,
                joins: Vec::new(),
            }]
        };
        let mk_query = |body: SetExpr| Query {
            ctes: Vec::new(),
            body,
            order_by: Vec::new(),
            offset_fetch: None,
            for_clause: None,
            max_recursion: None,
        };
        let name_of = |this: &mut Self| -> CasResult<String> {
            match this.peek().clone() {
                Token::Number(n) => {
                    this.advance();
                    Ok(n)
                }
                _ => this.expect_ident_any(),
            }
        };

        let derived_query = if is_pivot {
            let agg = self.parse_expr()?;
            self.expect(&Token::For)?;
            let for_col = self.expect_ident_any()?;
            self.expect(&Token::In)?;
            self.expect(&Token::LParen)?;
            let mut values = Vec::new();
            loop {
                values.push(name_of(self)?);
                if matches!(self.peek(), Token::Comma) {
                    self.advance();
                } else {
                    break;
                }
            }
            self.expect(&Token::RParen)?;
            self.expect(&Token::RParen)?;
            let Expr::Function {
                name: agg_name,
                distinct,
                args,
                ..
            } = agg
            else {
                return Err(self.error("PIVOT requires an aggregate function"));
            };
            let arg_expr = match args.first() {
                Some(FunctionArg::Expr(e)) => e.clone(),
                _ => Expr::Literal(Literal::Int(1)),
            };
            let mut used: Vec<String> = vec![for_col.to_ascii_lowercase()];
            if let Expr::Identifier(n) = &arg_expr {
                used.push(n.to_ascii_lowercase());
            }
            if let Expr::CompoundIdentifier(p) = &arg_expr {
                used.push(p.last().cloned().unwrap_or_default().to_ascii_lowercase());
            }
            let group_cols: Vec<String> = src_cols
                .iter()
                .filter(|c| !used.contains(&c.to_ascii_lowercase()))
                .cloned()
                .collect();
            let mut projection: Vec<SelectItem> = group_cols
                .iter()
                .map(|c| SelectItem::Expr {
                    expr: Expr::Identifier(c.clone()),
                    alias: None,
                })
                .collect();
            for v in &values {
                let case = Expr::Case {
                    operand: None,
                    when_clauses: vec![(
                        Expr::Binary {
                            left: Box::new(Expr::Identifier(for_col.clone())),
                            op: BinOp::Eq,
                            right: Box::new(Expr::Literal(Literal::String(v.clone()))),
                        },
                        arg_expr.clone(),
                    )],
                    else_result: None,
                };
                projection.push(SelectItem::Expr {
                    expr: Expr::Function {
                        name: agg_name.clone(),
                        distinct,
                        args: vec![FunctionArg::Expr(case)],
                        over: None,
                        within_group: Vec::new(),
                    },
                    alias: Some(v.clone()),
                });
            }
            mk_query(SetExpr::Select(Box::new(Select {
                distinct: false,
                top: None,
                projection,
                into: None,
                from: from_src(source),
                where_clause: None,
                group_by: group_cols
                    .iter()
                    .map(|c| GroupByExpr::Expr(Expr::Identifier(c.clone())))
                    .collect(),
                having: None,
            })))
        } else {
            let value_col = self.expect_ident_any()?;
            self.expect(&Token::For)?;
            let name_col = self.expect_ident_any()?;
            self.expect(&Token::In)?;
            self.expect(&Token::LParen)?;
            let mut cols = Vec::new();
            loop {
                cols.push(name_of(self)?);
                if matches!(self.peek(), Token::Comma) {
                    self.advance();
                } else {
                    break;
                }
            }
            self.expect(&Token::RParen)?;
            self.expect(&Token::RParen)?;
            let keep: Vec<String> = src_cols
                .iter()
                .filter(|c| !cols.iter().any(|u| u.eq_ignore_ascii_case(c)))
                .cloned()
                .collect();
            let mut body: Option<SetExpr> = None;
            for c in &cols {
                let mut projection: Vec<SelectItem> = keep
                    .iter()
                    .map(|k| SelectItem::Expr {
                        expr: Expr::Identifier(k.clone()),
                        alias: None,
                    })
                    .collect();
                projection.push(SelectItem::Expr {
                    expr: Expr::Literal(Literal::String(c.clone())),
                    alias: Some(name_col.clone()),
                });
                projection.push(SelectItem::Expr {
                    expr: Expr::Identifier(c.clone()),
                    alias: Some(value_col.clone()),
                });
                let sel = SetExpr::Select(Box::new(Select {
                    distinct: false,
                    top: None,
                    projection,
                    into: None,
                    from: from_src(source.clone()),
                    where_clause: Some(Expr::IsNull {
                        expr: Box::new(Expr::Identifier(c.clone())),
                        negated: true,
                    }),
                    group_by: Vec::new(),
                    having: None,
                }));
                body = Some(match body {
                    None => sel,
                    Some(prev) => SetExpr::SetOperation {
                        op: SetOperator::UnionAll,
                        left: Box::new(prev),
                        right: Box::new(sel),
                    },
                });
            }
            mk_query(body.ok_or_else(|| self.error("UNPIVOT needs at least one column"))?)
        };
        let _ = src_alias;
        let alias = self.parse_optional_table_alias()?;
        Ok(TableFactor::Derived {
            subquery: Box::new(derived_query),
            alias,
        })
    }

    fn token_to_display_str(tok: Token) -> String {
        match tok {
            Token::Ident(s)
            | Token::QuotedIdent(s)
            | Token::StringLit(s)
            | Token::NStringLit(s)
            | Token::Number(s) => s,
            Token::HexLit(h) => format!("0x{}", h),
            other => other
                .keyword_str()
                .map(|s| s.to_string())
                .unwrap_or_else(|| format!("{:?}", other)),
        }
    }
}

fn is_aggregate_name(n: &str) -> bool {
    matches!(
        n.to_ascii_uppercase().as_str(),
        "COUNT"
            | "COUNT_BIG"
            | "SUM"
            | "AVG"
            | "MIN"
            | "MAX"
            | "STDEV"
            | "STDEVP"
            | "VAR"
            | "VARP"
            | "STRING_AGG"
            | "CHECKSUM_AGG"
            | "PRODUCT"
            | "JSON_OBJECTAGG"
            | "JSON_ARRAYAGG"
    )
}

/// True when the expression contains an aggregate call (outside subqueries and window functions).
fn expr_has_aggregate(e: &Expr) -> bool {
    match e {
        Expr::Function {
            name, args, over, ..
        } => {
            if over.is_none() && name.parts.len() == 1 && is_aggregate_name(name.name()) {
                return true;
            }
            args.iter().any(|a| match a {
                FunctionArg::Expr(x) => expr_has_aggregate(x),
                FunctionArg::Star => false,
            })
        }
        Expr::Unary { expr, .. } | Expr::Collate { expr, .. } | Expr::IsNull { expr, .. } => {
            expr_has_aggregate(expr)
        }
        Expr::Cast { expr, .. } | Expr::Convert { expr, .. } => expr_has_aggregate(expr),
        Expr::Binary { left, right, .. } => expr_has_aggregate(left) || expr_has_aggregate(right),
        Expr::Case {
            operand,
            when_clauses,
            else_result,
        } => {
            operand.as_deref().is_some_and(expr_has_aggregate)
                || when_clauses
                    .iter()
                    .any(|(c, r)| expr_has_aggregate(c) || expr_has_aggregate(r))
                || else_result.as_deref().is_some_and(expr_has_aggregate)
        }
        _ => false,
    }
}

/// Parse a T-SQL input string into a list of AST statements.
pub fn parse_sql(input: &str) -> CasResult<Vec<Statement>> {
    parse_sql_impl(input, None)
}

/// Recupera o texto da instrução que realmente executou, mesmo dentro de um lote ou bloco.
pub fn query_store_statement_text(input: &str, tokens: Vec<SpannedToken>, target: &Statement) -> Option<String> {
    let mut parser = Parser::new_spanned(tokens);
    parser.src = input.chars().collect();
    parser.query_store_spans = Some(Vec::new());
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| parser.parse_all())).ok()?.ok()?;
    let (_, range) = parser.query_store_spans?.into_iter().find(|(statement, _)| statement == target)?;
    Some(parser.src.get(range)?.iter().collect())
}

/// RT: como `parse_sql`, mas com marcadores de linha (`Statement::Label` com `LINE_MARKER_PREFIX`) antes de cada
/// instrucao, inclusive as aninhadas em BEGIN/TRY/CATCH. `base` soma-se a linha (1-based) de cada marcador.
pub fn parse_sql_lined(input: &str, base: usize) -> CasResult<Vec<Statement>> {
    parse_sql_impl(input, Some(base))
}

fn parse_sql_impl(input: &str, emit_lines: Option<usize>) -> CasResult<Vec<Statement>> {
    let toks = tokenize_spanned(input)?;
    let mut parser = Parser::new_spanned(toks);
    parser.src = input.chars().collect();
    parser.emit_lines = emit_lines;
    // PAR: qualquer panic do parser vira erro SQL (o lote falha, o servidor continua)
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| parser.parse_all())) {
        Ok(r) => r,
        Err(_) => Err(CasError::Sql {
            number: 102,
            message: "Incorrect syntax: internal parser error.".into(),
        }),
    }
}

/// RT: como `parse_batches`, com marcadores de linha relativos ao inicio de cada lote ORIGINAL.
pub fn parse_batches_lined(input: &str) -> CasResult<Vec<Vec<Statement>>> {
    let batches = split_batches_with_lines(input);
    let mut out = Vec::with_capacity(batches.len());
    cassql_sql_lexer::reset_error_line();
    for (skipped, batch) in batches {
        cassql_sql_lexer::set_line_base(skipped);
        let r = parse_sql_impl(&batch, Some(skipped));
        cassql_sql_lexer::set_line_base(0);
        out.push(r?);
    }
    Ok(out)
}

/// Split a T-SQL script by `GO` batch separators and parse each batch independently.
pub fn parse_batches(input: &str) -> CasResult<Vec<Vec<Statement>>> {
    let batches = split_batches_with_lines(input);
    let mut out = Vec::with_capacity(batches.len());
    cassql_sql_lexer::reset_error_line();
    // PAR: o SQL Server analisa TODOS os lotes antes de executar; o primeiro erro de sintaxe
    // aborta o script inteiro, com a linha relativa ao lote.
    for (skipped, batch) in batches {
        cassql_sql_lexer::set_line_base(skipped);
        let r = parse_sql(&batch);
        cassql_sql_lexer::set_line_base(0);
        out.push(r?);
    }
    Ok(out)
}

#[cfg(test)]
mod par_tests; // PAR

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_one_stmt(sql: &str) -> Statement {
        let stmts = parse_sql(sql).unwrap_or_else(|e| panic!("failed to parse `{}`: {}", sql, e));
        assert_eq!(stmts.len(), 1, "expected 1 stmt for `{}`, got {}", sql, stmts.len());
        stmts.into_iter().next().unwrap()
    }

    fn extract_select(stmt: Statement) -> Select {
        match stmt {
            Statement::Query(q) => match q.body {
                SetExpr::Select(s) => *s,
                other => panic!("expected Select body, got {:?}", other),
            },
            other => panic!("expected Query, got {:?}", other),
        }
    }

    #[test]
    fn test_sql2025_concat_pipes_and_aggregates() {
        let first = |sql: &str| match extract_select(parse_one_stmt(sql)).projection.remove(0) {
            SelectItem::Expr { expr, .. } => expr,
            other => panic!("{:?}", other),
        };
        let op_of = |e: &Expr| match e {
            Expr::Binary { op, .. } => *op,
            other => panic!("{:?}", other),
        };
        assert_eq!(op_of(&first("SELECT a | b")), BinOp::BitOr);
        assert_eq!(op_of(&first("SELECT 1 | 2")), BinOp::BitOr);
        assert_eq!(op_of(&first("SELECT a || b")), BinOp::Concat);
        assert_eq!(op_of(&first("SELECT 'x' || NULL")), BinOp::Concat);
        // esquerda para a direita: (a || b) || c
        match first("SELECT a || b || c") {
            Expr::Binary { left, op: BinOp::Concat, .. } => assert_eq!(op_of(&left), BinOp::Concat),
            other => panic!("{:?}", other),
        }
        // mesmo nível do `+`: 'total=' || 1 + 2 = ('total=' || 1) + 2
        match first("SELECT 'total=' || 1 + 2") {
            Expr::Binary { left, op: BinOp::Add, .. } => assert_eq!(op_of(&left), BinOp::Concat),
            other => panic!("{:?}", other),
        }
        let sel = extract_select(parse_one_stmt("SELECT 'a' || 'b' WHERE 1 | 0 = 1"));
        assert!(matches!(&sel.projection[0], SelectItem::Expr { expr: Expr::Binary { op: BinOp::Concat, .. }, .. }));
        match sel.where_clause.unwrap() {
            Expr::Binary { left, op: BinOp::Eq, .. } => assert_eq!(op_of(&left), BinOp::BitOr),
            other => panic!("{:?}", other),
        }
        let d = format!("{:?}", first("SELECT CURRENT_DATE"));
        assert!(d.contains("Identifier(\"CURRENT_DATE\")"), "{d}");

        // PRODUCT / JSON_OBJECTAGG / JSON_ARRAYAGG
        let d = format!("{:?}", first("SELECT PRODUCT(DISTINCT x)"));
        assert!(d.contains("distinct: true"), "{d}");
        ok("SELECT PRODUCT(1 + r) OVER (PARTITION BY f) FROM t");
        let d = format!("{:?}", first("SELECT JSON_OBJECTAGG('key':NULL)"));
        assert!(d.contains("JSON_OBJECTAGG") && !d.contains("ON NULL"), "{d}");
        let d = format!("{:?}", first("SELECT JSON_OBJECTAGG(c1:c2 ABSENT ON NULL RETURNING JSON)"));
        assert!(d.contains("ABSENT ON NULL"), "{d}");
        let d = format!("{:?}", first("SELECT JSON_ARRAYAGG(c1 ORDER BY c1 DESC NULL ON NULL)"));
        assert!(d.contains("NULL ON NULL") && d.contains("asc: Some(false)"), "{d}");
        ok("SELECT JSON_ARRAYAGG(1 RETURNING JSON)");
        let sel = extract_select(parse_one_stmt("SELECT id FROM t GROUP BY id HAVING PRODUCT(v) > 1"));
        assert!(sel.having.is_some());

        // `||=` (a página documenta só `variable ||= expression`) e `|=` continua BitOrEq
        let d = format!("{:?}", ok("SET @v1 ||= 'b'; SET @i |= 2"));
        assert!(d.contains("ConcatEq") && d.contains("BitOrEq"), "{d}");
    }

    /// R15-I: `+ - & ^ |` e `||` no mesmo nível, da esquerda para a direita (Learn: Operator precedence, nível 3).
    #[test]
    fn r15i_precedencia_bitwise_com_concat() {
        let topo = |sql: &str| match extract_select(parse_one_stmt(sql)).projection.remove(0) {
            SelectItem::Expr { expr: Expr::Binary { left, op, .. }, .. } => (op, match *left { Expr::Binary { op, .. } => Some(op), _ => None }),
            other => panic!("{:?}", other),
        };
        assert_eq!(topo("SELECT 4 | 1 || '0'"), (BinOp::Concat, Some(BinOp::BitOr)));
        assert_eq!(topo("SELECT 2 ^ 3 || '1'"), (BinOp::Concat, Some(BinOp::BitXor)));
        assert_eq!(topo("SELECT 6 & 3 + 1"), (BinOp::Add, Some(BinOp::BitAnd)));
        assert_eq!(topo("SELECT 1 + 2 | 4"), (BinOp::BitOr, Some(BinOp::Add)));
    }

    /// R15-I: DISTINCT com OVER é o erro 10759 (o DISTINCT era ignorado).
    #[test]
    fn r15i_distinct_com_over_e_10759() {
        for sql in ["SELECT PRODUCT(DISTINCT x) OVER () FROM t", "SELECT SUM(DISTINCT x) OVER (PARTITION BY y) FROM t"] {
            assert!(matches!(parse_sql(sql), Err(CasError::Sql { number: 10759, .. })), "{sql}");
        }
        assert!(parse_sql("SELECT PRODUCT(ALL x) OVER () FROM t").is_ok());
        assert!(parse_sql("SELECT COUNT(DISTINCT x) FROM t").is_ok());
    }

    /// R15-I: só a OPÇÃO `COMPATIBILITY_LEVEL` é recusada no CREATE DATABASE, não um nome lógico de arquivo.
    #[test]
    fn r15i_create_database_nome_compatibility_level() {
        assert!(parse_sql("CREATE DATABASE d ON PRIMARY (NAME = compatibility_level, FILENAME = 'x.mdf')").is_ok());
        assert!(matches!(parse_sql("CREATE DATABASE d WITH COMPATIBILITY_LEVEL = 150"), Err(CasError::Sql { number: 102, .. })));
    }

    /// R15-I P0: 60 mil `COLLATE` (ou `|`, `&`, `^`) em cadeia montavam uma árvore sem teto e a pilha do servidor estourava,
    /// derrubando o processo. Agora dão 8631, como o `+`. Pilha de 16 MiB, a mesma dos workers do servidor.
    #[test]
    fn r15i_cadeia_longa_de_sufixo_e_bitwise_da_8631() {
        std::thread::Builder::new()
            .stack_size(16 * 1024 * 1024)
            .spawn(|| {
                for (rotulo, sql) in [
                    ("collate", format!("SELECT 'a'{}", " COLLATE Latin1_General_CI_AS".repeat(60_000))),
                    ("pipe", format!("SELECT 1{}", "|1".repeat(60_000))),
                    ("amp", format!("SELECT 1{}", "&1".repeat(60_000))),
                    ("caret", format!("SELECT 1{}", "^1".repeat(60_000))),
                ] {
                    assert!(matches!(parse_sql(&sql), Err(CasError::Sql { number: 8631, .. })), "{rotulo}");
                }
                assert!(parse_sql(&format!("SELECT 'a'{}", " COLLATE Latin1_General_CI_AS".repeat(3))).is_ok());
            })
            .unwrap()
            .join()
            .unwrap();
    }

    /// SQL Server 2025: o SMO do SSMS 21/22 envia `[vector](3)` e gera `[vector](3, float32)`.
    #[test]
    fn test_sql2025_vector_type_forms() {
        // tipo da coluna `v` de `CREATE TABLE t (v <tipo>)`
        let tipo = |t: &str| -> CasResult<String> {
            match parse_sql(&format!("CREATE TABLE t (v {t})"))?.remove(0) {
                Statement::CreateTable { mut columns, .. } => Ok(format!("{:?}", columns.remove(0).data_type)),
                other => panic!("{:?}", other),
            }
        };
        for t in ["vector(3)", "[vector](3)", "VECTOR ( 3 )", "vector(3, float32)", "[vector](3, FLOAT32)"] {
            let d = tipo(t).unwrap_or_else(|e| panic!("{t}: {e}"));
            assert!(d.contains("vector(3)"), "{t}: {d}");
        }
        assert!(tipo("[vector](1536, float32)").unwrap().contains("vector(1536)"));
        // `float16` é preview no SQL Server 2025 e fica de fora; base desconhecida e dimensão ausente são erro de sintaxe.
        for t in ["vector(3, float16)", "vector(3, int)", "vector(3,)", "vector()", "[vector](x)"] {
            assert!(tipo(t).is_err(), "{t} deveria falhar");
        }
        // Dimensão fora de 1..1998 é o erro 42203 (e 1 e 1998 passam).
        for t in ["vector(0)", "[vector](1999)", "vector(99999)", "vector(0, float32)"] {
            let e = tipo(t).unwrap_err();
            assert!(matches!(&e, CasError::Sql { number: 42203, .. }), "{t}: {e:?}");
        }
        assert!(tipo("vector(1)").is_ok() && tipo("[vector](1998, float32)").is_ok());
        // Os outros tipos entre colchetes e os tipos de usuário seguem como antes.
        assert!(tipo("[nvarchar](10)").is_ok());
        assert!(tipo("[dbo].[meu_tipo]").unwrap().contains("Custom"));
        ok("DECLARE @v [vector](3)");
        ok("SELECT CAST(x AS [vector](3, float32))");
    }

    #[test]
    fn test_operator_precedence_and_vs_or() {
        // a = 1 OR b = 2 AND c = 3  ==>  (a = 1) OR ((b = 2) AND (c = 3))
        let sel = extract_select(parse_one_stmt(
            "SELECT * FROM t WHERE a = 1 OR b = 2 AND c = 3",
        ));
        let wc = sel.where_clause.unwrap();
        match wc {
            Expr::Binary {
                op: BinOp::Or,
                left,
                right,
            } => {
                assert!(matches!(*left, Expr::Binary { op: BinOp::Eq, .. }));
                assert!(matches!(*right, Expr::Binary { op: BinOp::And, .. }));
            }
            other => panic!("expected OR at top, got {:?}", other),
        }
    }

    #[test]
    fn test_operator_precedence_arithmetic_and_le_ge() {
        // 1+2*3 <= 10 AND 4 >= 2
        let sel = extract_select(parse_one_stmt(
            "SELECT 1+2*3 WHERE 1+2*3 <= 10 AND 4 >= 2",
        ));
        // Check 1 + (2 * 3)
        match &sel.projection[0] {
            SelectItem::Expr {
                expr:
                    Expr::Binary {
                        op: BinOp::Add,
                        left,
                        right,
                    },
                ..
            } => {
                assert_eq!(**left, Expr::Literal(Literal::Int(1)));
                assert!(matches!(
                    **right,
                    Expr::Binary {
                        op: BinOp::Mul,
                        ..
                    }
                ));
            }
            other => panic!("unexpected projection: {:?}", other),
        }
        // Check real BinOp::Le and BinOp::Ge
        match sel.where_clause.unwrap() {
            Expr::Binary {
                op: BinOp::And,
                left,
                right,
            } => {
                assert!(matches!(*left, Expr::Binary { op: BinOp::Le, .. }));
                assert!(matches!(*right, Expr::Binary { op: BinOp::Ge, .. }));
            }
            other => panic!("unexpected where: {:?}", other),
        }
    }

    #[test]
    fn test_all_predicates_and_expressions() {
        let sql = "SELECT \
            CASE WHEN x IS NOT NULL AND y NOT IN (1, 2, 3) THEN CAST(x AS DECIMAL(10, 2)) \
                 WHEN z BETWEEN 1+1 AND 2*5 AND name LIKE N'A%' ESCAPE '\\' THEN TRY_CONVERT(NVARCHAR(MAX), z, 120) \
                 ELSE COALESCE(a.b.c, 0xCAFE, ~1 | 2 ^ 3 & 4) END AS res, \
            LEFT(name, 3) AS prefix, \
            (SELECT TOP 1 id FROM other WHERE other.id = t.id) AS sub \
            FROM dbo.items t \
            WHERE EXISTS (SELECT 1 FROM flags f WHERE f.item_id = t.id) \
              AND score >= ALL (SELECT min_score FROM thresholds) \
              AND id IN (SELECT id FROM active_ids)";
        let stmt = parse_one_stmt(sql);
        let sel = extract_select(stmt);
        assert_eq!(sel.projection.len(), 3);
        assert!(sel.where_clause.is_some());
    }

    #[test]
    fn test_cte_joins_window_functions_group_offset_for_json() {
        let sql = "\
            WITH sales_cte (dept_id, total) AS (
                SELECT dept_id, SUM(amount)
                FROM dbo.orders
                GROUP BY dept_id
            )
            SELECT DISTINCT TOP (10) PERCENT WITH TIES
                d.name,
                c.total,
                ROW_NUMBER() OVER (PARTITION BY d.region ORDER BY c.total DESC) AS rn,
                SUM(c.total) OVER (ORDER BY d.id ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW) AS running_sum
            FROM dbo.departments d WITH (NOLOCK)
            INNER JOIN sales_cte c ON d.id = c.dept_id
            LEFT OUTER JOIN dbo.managers m ON d.mgr_id = m.id
            RIGHT JOIN dbo.regions r ON d.region_id = r.id
            FULL OUTER JOIN dbo.budgets b ON d.id = b.dept_id
            CROSS JOIN dbo.settings s
            CROSS APPLY dbo.get_metrics(d.id) gm
            OUTER APPLY (SELECT COUNT(*) AS cnt FROM dbo.emp e WHERE e.dept_id = d.id) ec
            WHERE d.active = 1
            GROUP BY ROLLUP (d.region, d.name), CUBE (r.code), GROUPING SETS ((d.id), ())
            HAVING COUNT(DISTINCT d.id) > 0
            ORDER BY c.total DESC, d.name ASC
            OFFSET 5 ROWS FETCH NEXT 20 ROWS ONLY
            FOR JSON PATH";
        let stmt = parse_one_stmt(sql);
        match stmt {
            Statement::Query(q) => {
                assert_eq!(q.ctes.len(), 1);
                assert_eq!(q.ctes[0].name, "sales_cte");
                assert_eq!(q.ctes[0].columns, vec!["dept_id", "total"]);
                assert_eq!(q.order_by.len(), 2);
                assert!(q.offset_fetch.is_some());
                assert!(matches!(
                    q.for_clause,
                    Some(ForClause::Json {
                        mode: ForJsonMode::Path,
                        ..
                    })
                ));
                if let SetExpr::Select(sel) = q.body {
                    assert!(sel.distinct);
                    let top = sel.top.unwrap();
                    assert!(top.percent);
                    assert!(top.with_ties);
                    assert_eq!(sel.from[0].joins.len(), 7);
                    assert_eq!(sel.group_by.len(), 3);
                } else {
                    panic!("expected Select");
                }
            }
            other => panic!("expected Query, got {:?}", other),
        }
    }

    #[test]
    fn test_set_operations_and_for_xml() {
        let sql = "SELECT a FROM t1 UNION ALL SELECT a FROM t2 INTERSECT SELECT a FROM t3 EXCEPT SELECT a FROM t4 ORDER BY a FOR XML PATH('row')";
        let stmt = parse_one_stmt(sql);
        match stmt {
            Statement::Query(q) => {
                assert!(matches!(
                    q.body,
                    SetExpr::SetOperation {
                        op: SetOperator::Except,
                        ..
                    }
                ));
                assert!(matches!(
                    q.for_clause,
                    Some(ForClause::Xml {
                        mode: ForXmlMode::Path,
                        element_name: Some(ref n),
                        ..
                    }) if n == "row"
                ));
            }
            other => panic!("expected Query, got {:?}", other),
        }
    }

    #[test]
    fn test_dml_insert_update_delete_merge_truncate() {
        let ins = parse_one_stmt(
            "INSERT INTO dbo.users (name, age) OUTPUT INSERTED.id INTO @ids VALUES (N'Alice', 30), (N'Bob', 25)",
        );
        assert!(matches!(ins, Statement::Insert { output: Some(_), source: InsertSource::Values(ref r), .. } if r.len() == 2));

        let ins_sel = parse_one_stmt("INSERT dbo.archive SELECT * FROM dbo.users WHERE active = 0");
        assert!(matches!(ins_sel, Statement::Insert { source: InsertSource::Query(_), .. }));

        let upd = parse_one_stmt(
            "UPDATE u SET u.salary += 500, u.updated = 1 OUTPUT INSERTED.id FROM dbo.emp u JOIN dbo.dept d ON u.dept_id = d.id WHERE d.name = 'Eng'",
        );
        assert!(matches!(upd, Statement::Update { assignments, output: Some(_), from, where_clause: Some(_), .. } if assignments.len() == 2 && from.len() == 1));

        let del = parse_one_stmt(
            "DELETE u OUTPUT DELETED.id FROM dbo.emp u JOIN dbo.old o ON u.id = o.id WHERE o.expired = 1",
        );
        assert!(matches!(del, Statement::Delete { output: Some(_), from, where_clause: Some(_), .. } if from.len() == 1));

        let merge = parse_one_stmt(
            "MERGE INTO dbo.target AS t USING dbo.source AS s ON t.id = s.id \
             WHEN MATCHED AND s.deleted = 1 THEN DELETE \
             WHEN MATCHED THEN UPDATE SET t.val = s.val \
             WHEN NOT MATCHED BY TARGET THEN INSERT (id, val) VALUES (s.id, s.val) \
             WHEN NOT MATCHED BY SOURCE THEN DELETE;",
        );
        assert!(matches!(merge, Statement::Merge { clauses, .. } if clauses.len() == 4));

        let trunc = parse_one_stmt("TRUNCATE TABLE dbo.staging");
        assert!(matches!(trunc, Statement::TruncateTable { .. }));
    }

    #[test]
    fn test_ddl_full_suite() {
        let sql = "\
            CREATE DATABASE SalesDB;
            USE SalesDB;
            CREATE SCHEMA sales AUTHORIZATION dbo;
            CREATE TABLE sales.Orders (
                OrderId BIGINT IDENTITY(1, 1) NOT NULL PRIMARY KEY CLUSTERED,
                CustomerId INT NOT NULL REFERENCES dbo.Customers(Id) ON DELETE CASCADE,
                OrderCode NVARCHAR(50) UNIQUE DEFAULT N'ORD',
                Amount DECIMAL(18, 2) NOT NULL CHECK (Amount >= 0),
                Tax AS (Amount * 0.1) PERSISTED,
                RawPayload VARBINARY(MAX) NULL,
                CreatedAt DATETIME2(7) NOT NULL DEFAULT GETDATE(),
                RowVer ROWVERSION,
                CONSTRAINT UQ_Orders_Code UNIQUE NONCLUSTERED (OrderCode DESC)
            );
            ALTER TABLE sales.Orders ADD Notes NVARCHAR(200) NULL;
            ALTER TABLE sales.Orders ALTER COLUMN Notes NVARCHAR(500) NOT NULL;
            ALTER TABLE sales.Orders DROP COLUMN Notes;
            CREATE UNIQUE NONCLUSTERED INDEX IX_Orders_Cust ON sales.Orders (CustomerId ASC, CreatedAt DESC) INCLUDE (Amount) WHERE Amount > 0;
            DROP INDEX IF EXISTS IX_Orders_Cust ON sales.Orders;
            CREATE OR ALTER VIEW sales.vActiveOrders (OrderId, Amount) AS SELECT OrderId, Amount FROM sales.Orders;
            ALTER VIEW sales.vActiveOrders AS SELECT OrderId FROM sales.Orders;
            DROP VIEW IF EXISTS sales.vActiveOrders;
            CREATE SEQUENCE sales.OrderSeq AS BIGINT START WITH 100 INCREMENT BY 5 MINVALUE 1 MAXVALUE 10000 NO CYCLE CACHE 10;
            DROP SEQUENCE IF EXISTS sales.OrderSeq;
            CREATE SYNONYM dbo.Ord FOR sales.Orders;
            DROP SYNONYM IF EXISTS dbo.Ord;
            ALTER SCHEMA dbo TRANSFER sales.Orders;
            DROP TABLE IF EXISTS dbo.Orders;
            DROP SCHEMA IF EXISTS sales;
            ALTER DATABASE SalesDB SET RECOVERY FULL;
            DROP DATABASE IF EXISTS SalesDB;
        ";
        let stmts = parse_sql(sql).unwrap();
        assert_eq!(stmts.len(), 21);
        assert!(matches!(stmts[0], Statement::CreateDatabase { .. }));
        assert!(matches!(stmts[1], Statement::Use { .. }));
        assert!(matches!(stmts[2], Statement::CreateSchema { .. }));
        if let Statement::CreateTable {
            columns,
            constraints,
            ..
        } = &stmts[3]
        {
            assert_eq!(columns.len(), 8);
            assert!(columns[4].computed.as_ref().unwrap().persisted);
            assert_eq!(constraints.len(), 1);
        } else {
            panic!("expected CreateTable");
        }
        assert!(matches!(stmts[7], Statement::CreateIndex { unique: true, clustered: Some(false), ref include, where_clause: Some(_), .. } if include.len() == 1));
    }

    #[test]
    fn test_procedural_try_catch_if_while_proc_func_trigger() {
        let proc_sql = "\
            CREATE OR ALTER PROCEDURE dbo.ProcessOrders
                @MinAmount DECIMAL(18, 2) = 0,
                @Processed INT OUTPUT
            AS
            BEGIN
                SET NOCOUNT ON;
                SET XACT_ABORT ON;
                SET TRANSACTION ISOLATION LEVEL READ COMMITTED;
                SET IDENTITY_INSERT dbo.Orders ON;
                DECLARE @i INT = 0, @msg NVARCHAR(100);
                SET @Processed = 0;

                BEGIN TRY
                    BEGIN TRANSACTION T1;
                    SAVE TRAN S1;
                    WHILE @i < 10
                    BEGIN
                        SET @i += 1;
                        IF @i = 3
                            CONTINUE;
                        IF @i = 8
                            BREAK;
                        SET @Processed += 1;
                    END
                    IF @Processed = 0
                        THROW 50001, 'Nothing processed', 1;
                    ELSE
                        PRINT N'Success';
                    COMMIT TRANSACTION T1;
                END TRY
                BEGIN CATCH
                    ROLLBACK TRAN S1;
                    RAISERROR('Failed: %s', 16, 1, @msg) WITH NOWAIT;
                    THROW;
                END CATCH

                GOTO Done;
                Done:
                EXEC @i = dbo.LogAudit @Count = @Processed OUTPUT;
                DBCC CHECKDB (SalesDB);
                RETURN @Processed;
            END
        ";
        let stmt = parse_one_stmt(proc_sql);
        if let Statement::CreateProcedure {
            or_alter,
            params,
            body,
            ..
        } = stmt
        {
            assert!(or_alter);
            assert_eq!(params.len(), 2);
            assert!(params[1].output);
            assert!(body.iter().any(|s| matches!(s, Statement::TryCatch { .. })));
            assert!(body.iter().any(|s| matches!(s, Statement::Goto(_))));
            assert!(body.iter().any(|s| matches!(s, Statement::Label(_))));
            assert!(body.iter().any(|s| matches!(s, Statement::Dbcc { .. })));
        } else {
            panic!("expected CreateProcedure");
        }

        let func_sql = "CREATE FUNCTION dbo.AddTwo(@a INT, @b INT) RETURNS INT AS BEGIN RETURN @a + @b; END";
        assert!(matches!(parse_one_stmt(func_sql), Statement::CreateFunction { .. }));

        let trig_sql = "CREATE TRIGGER dbo.trgOrders ON dbo.Orders AFTER INSERT, UPDATE AS BEGIN SET NOCOUNT ON; END";
        assert!(matches!(parse_one_stmt(trig_sql), Statement::CreateTrigger { timing: TriggerTiming::After, ref events, .. } if events.len() == 2));
    }

    #[test]
    fn test_security_statements() {
        let sql = "\
            CREATE LOGIN [alice] WITH PASSWORD = 'StrongPassword123!', CHECK_POLICY = ON;
            ALTER LOGIN [alice] WITH PASSWORD = 'NewPassword456!' UNLOCK;
            ALTER LOGIN [alice] DISABLE;
            CREATE USER [alice] FOR LOGIN [alice] WITH DEFAULT_SCHEMA = dbo;
            ALTER USER [alice] WITH DEFAULT_SCHEMA = sales;
            CREATE ROLE [app_reader] AUTHORIZATION dbo;
            ALTER ROLE [app_reader] ADD MEMBER [alice];
            GRANT SELECT, INSERT ON dbo.Orders TO [app_reader] WITH GRANT OPTION;
            DENY DELETE ON OBJECT::dbo.Orders TO [alice];
            REVOKE SELECT ON dbo.Orders FROM [alice] CASCADE;
            DROP ROLE IF EXISTS [app_reader];
            DROP USER IF EXISTS [alice];
            DROP LOGIN [alice];
        ";
        let stmts = parse_sql(sql).unwrap();
        assert_eq!(stmts.len(), 13);
        assert!(matches!(stmts[0], Statement::CreateLogin { password: Some(_), .. }));
        assert!(matches!(stmts[1], Statement::AlterLogin { unlock: true, .. }));
        assert!(matches!(stmts[2], Statement::AlterLogin { enable: Some(false), .. }));
        assert!(matches!(stmts[7], Statement::Permission { action: PermissionAction::Grant, with_grant_option: true, .. }));
        assert!(matches!(stmts[8], Statement::Permission { action: PermissionAction::Deny, .. }));
        assert!(matches!(stmts[9], Statement::Permission { action: PermissionAction::Revoke, cascade: true, .. }));
        assert!(matches!(parse_one_stmt("CREATE LOGIN [DOMINIO\\usuario] FROM WINDOWS WITH DEFAULT_DATABASE=master"),
            Statement::CreateLogin { password: None, options, .. } if options.iter().any(|(key, value)| key == "FROM" && value.eq_ignore_ascii_case("WINDOWS"))));
        assert!(matches!(parse_one_stmt("CREATE LOGIN [conta] FROM EXTERNAL PROVIDER"),
            Statement::CreateLogin { password: None, options, .. } if options.iter().any(|(key, value)| key == "FROM" && value.eq_ignore_ascii_case("EXTERNAL"))));
    }

    #[test]
    fn test_backup_and_restore_statements() {
        let sql = "\
            BACKUP DATABASE SalesDB TO DISK = '/backups/sales.bak' WITH DIFFERENTIAL, COMPRESSION, INIT, CHECKSUM, STATS = 10, NAME = 'Sales Diff';
            BACKUP LOG SalesDB TO DISK = '/backups/sales.trn' WITH NORECOVERY;
            RESTORE DATABASE SalesDB FROM DISK = '/backups/sales.bak' WITH MOVE 'SalesDB' TO '/data/sales.mdf', MOVE 'SalesDB_log' TO '/data/sales.ldf', REPLACE, NORECOVERY, FILE = 1, STATS = 5, CHECKSUM;
            RESTORE LOG SalesDB FROM DISK = '/backups/sales.trn' WITH STANDBY = '/data/undo.dat', STOPAT = '2026-06-01T12:00:00';
            RESTORE HEADERONLY FROM DISK = '/backups/sales.bak';
            RESTORE FILELISTONLY FROM DISK = '/backups/sales.bak';
            RESTORE VERIFYONLY FROM DISK = '/backups/sales.bak' WITH CHECKSUM;
            RESTORE LABELONLY FROM DISK = '/backups/sales.bak';
        ";
        let stmts = parse_sql(sql).unwrap();
        assert_eq!(stmts.len(), 8);
        assert!(matches!(stmts[0], Statement::Backup { kind: BackupKind::Database, ref options, .. } if options.len() == 6));
        assert!(matches!(stmts[1], Statement::Backup { kind: BackupKind::Log, .. }));
        if let Statement::Restore {
            kind,
            database,
            options,
            ..
        } = &stmts[2]
        {
            assert_eq!(*kind, RestoreKind::Database);
            assert_eq!(database.as_deref(), Some("SalesDB"));
            assert_eq!(options.len(), 7);
            assert!(matches!(options[0], RestoreOption::Move { .. }));
        } else {
            panic!("expected Restore Database");
        }
        assert!(matches!(stmts[4], Statement::Restore { kind: RestoreKind::HeaderOnly, database: None, .. }));
        assert!(matches!(stmts[5], Statement::Restore { kind: RestoreKind::FileListOnly, database: None, .. }));
        assert!(matches!(stmts[6], Statement::Restore { kind: RestoreKind::VerifyOnly, database: None, .. }));
        assert!(matches!(stmts[7], Statement::Restore { kind: RestoreKind::LabelOnly, database: None, .. }));
    }

    #[test]
    fn test_go_batch_splitting_and_parsing() {
        let script = "SELECT 1\nGO 2\nSELECT 2\nGO\n";
        let batches = parse_batches(script).unwrap();
        assert_eq!(batches.len(), 3); // first batch repeated twice by GO 2 + second batch
        // Also parse_sql directly skips GO [count] cleanly
        let flat = parse_sql(script).unwrap();
        assert_eq!(flat.len(), 2);
    }

    #[test]
    fn test_all_sql_server_data_types() {
        let sql = "\
            CREATE TABLE dbo.AllTypes (
                c1 TINYINT,
                c2 SMALLINT,
                c3 INT,
                c4 BIGINT,
                c5 BIT,
                c6 DECIMAL(18, 4),
                c7 NUMERIC(10),
                c8 MONEY,
                c9 SMALLMONEY,
                c10 FLOAT(53),
                c11 REAL,
                c12 CHAR(10),
                c13 VARCHAR(MAX),
                c14 NCHAR(5),
                c15 NVARCHAR(100),
                c16 BINARY(16),
                c17 VARBINARY(MAX),
                c18 TEXT,
                c19 NTEXT,
                c20 IMAGE,
                c21 DATE,
                c22 TIME(3),
                c23 DATETIME,
                c24 DATETIME2(7),
                c25 SMALLDATETIME,
                c26 DATETIMEOFFSET(7),
                c27 UNIQUEIDENTIFIER,
                c28 XML,
                c29 SQL_VARIANT,
                c30 ROWVERSION,
                c31 TIMESTAMP
            )";
        if let Statement::CreateTable { columns, .. } = parse_one_stmt(sql) {
            assert_eq!(columns.len(), 31);
            assert_eq!(columns[0].data_type, Some(DataType::TinyInt));
            assert_eq!(columns[5].data_type, Some(DataType::Decimal(Some(18), Some(4))));
            assert_eq!(columns[12].data_type, Some(DataType::Varchar(Some(MaxOrLen::Max))));
            assert_eq!(columns[16].data_type, Some(DataType::VarBinary(Some(MaxOrLen::Max))));
            assert_eq!(columns[23].data_type, Some(DataType::DateTime2(Some(7))));
            assert_eq!(columns[30].data_type, Some(DataType::Timestamp));
        } else {
            panic!("expected CreateTable");
        }
    }

    #[test]
    fn test_select_without_from_var_assign_and_into() {
        let sel1 = extract_select(parse_one_stmt(
            "SELECT 1 + 2 AS sum_val, @@VERSION AS ver, @x = 10, @y += 5",
        ));
        assert!(sel1.from.is_empty());
        assert_eq!(sel1.projection.len(), 4);
        assert!(matches!(
            sel1.projection[2],
            SelectItem::VarAssign {
                op: AssignOp::Eq,
                ..
            }
        ));
        assert!(matches!(
            sel1.projection[3],
            SelectItem::VarAssign {
                op: AssignOp::PlusEq,
                ..
            }
        ));

        let sel2 = extract_select(parse_one_stmt("SELECT a, b INTO #temp FROM dbo.src"));
        assert_eq!(sel2.into.unwrap().full_name(), "#temp");
    }

    #[test]
    fn test_precedence_unary_bitwise_not_between_like_quantifiers() {
        // NOT a = 1 AND b = 2 => (NOT (a = 1)) AND (b = 2)
        let sel = extract_select(parse_one_stmt(
            "SELECT -1 + 2, ~0 & 255 FROM t \
             WHERE NOT a = 1 AND b NOT BETWEEN 1 + 1 AND 2 * 5 \
               AND c NOT LIKE '%test%' ESCAPE '!' \
               AND NOT EXISTS (SELECT 1 FROM u) \
               AND d > ANY (SELECT x FROM u) \
               AND e = SOME (SELECT x FROM u)",
        ));
        // Verify -1 + 2 parses as (-1) + 2
        match &sel.projection[0] {
            SelectItem::Expr {
                expr:
                    Expr::Binary {
                        op: BinOp::Add,
                        left,
                        ..
                    },
                ..
            } => assert!(matches!(
                **left,
                Expr::Unary {
                    op: UnaryOp::Minus,
                    ..
                }
            )),
            other => panic!("unexpected expr: {:?}", other),
        }
        // Verify ~0 & 255 parses as (~0) & 255
        match &sel.projection[1] {
            SelectItem::Expr {
                expr:
                    Expr::Binary {
                        op: BinOp::BitAnd,
                        left,
                        ..
                    },
                ..
            } => assert!(matches!(
                **left,
                Expr::Unary {
                    op: UnaryOp::BitNot,
                    ..
                }
            )),
            other => panic!("unexpected expr: {:?}", other),
        }
    }

    #[test]
    fn test_table_functions_tvf_exec_sp_executesql_and_alter_constraints() {
        let sql = "\
            CREATE FUNCTION dbo.GetItems(@cat INT) RETURNS TABLE AS RETURN (SELECT * FROM dbo.Items WHERE CatId = @cat);
            CREATE FUNCTION dbo.BuildList(@n INT) RETURNS @res TABLE (Id INT PRIMARY KEY) AS BEGIN INSERT INTO @res VALUES (@n); RETURN; END;
            ALTER TABLE dbo.Orders ADD CONSTRAINT FK_Orders_Users FOREIGN KEY (UserId) REFERENCES dbo.Users(Id) ON DELETE SET NULL ON UPDATE CASCADE;
            ALTER TABLE dbo.Orders ADD CONSTRAINT DF_Orders_Amt DEFAULT 0 FOR Amount;
            ALTER TABLE dbo.Orders DROP CONSTRAINT FK_Orders_Users, DF_Orders_Amt;
            DECLARE @tbl TABLE (Id INT IDENTITY(1,1) PRIMARY KEY, Name NVARCHAR(50));
            EXEC sp_executesql N'SELECT @x', N'@x INT', @x = 42;
            EXEC ('SELECT 1');
            ALTER TRIGGER dbo.trgOrders ON dbo.Orders INSTEAD OF INSERT, DELETE AS BEGIN SET NOCOUNT ON; END;
            DROP TRIGGER IF EXISTS dbo.trgOrders;
            DROP FUNCTION IF EXISTS dbo.GetItems, dbo.BuildList;
            DROP PROCEDURE IF EXISTS dbo.ProcessOrders;
        ";
        let stmts = parse_sql(sql).unwrap();
        assert_eq!(stmts.len(), 12);
        assert!(matches!(stmts[0], Statement::CreateFunction { returns: FunctionReturn::Table, .. }));
        assert!(matches!(stmts[1], Statement::CreateFunction { returns: FunctionReturn::TableVar { .. }, .. }));
        assert!(matches!(stmts[6], Statement::Exec(ExecStmt { target: ExecTarget::Procedure(_), ref args, .. }) if args.len() == 3));
        assert!(matches!(stmts[7], Statement::Exec(ExecStmt { target: ExecTarget::DynamicSql(_), .. })));
        assert!(matches!(stmts[8], Statement::AlterTrigger { timing: TriggerTiming::InsteadOf, ref events, .. } if events.len() == 2));
    }

    #[test]
    fn test_cte_with_dml_and_simple_case() {
        let sql = "\
            WITH old_rows AS (SELECT id FROM dbo.logs WHERE created < '2025-01-01')
            DELETE FROM old_rows;
            SELECT CASE status WHEN 1 THEN 'open' WHEN 2 THEN 'closed' ELSE 'unknown' END FROM dbo.tickets;
        ";
        let stmts = parse_sql(sql).unwrap();
        assert_eq!(stmts.len(), 2);
        assert!(matches!(stmts[0], Statement::Delete { ref ctes, .. } if ctes.len() == 1));
        let sel = extract_select(stmts[1].clone());
        match &sel.projection[0] {
            SelectItem::Expr {
                expr:
                    Expr::Case {
                        operand: Some(_),
                        when_clauses,
                        else_result: Some(_),
                    },
                ..
            } => assert_eq!(when_clauses.len(), 2),
            other => panic!("expected simple CASE, got {:?}", other),
        }
    }

    #[test]
    fn test_string_literal_column_alias_without_as() {
        let sel = extract_select(parse_one_stmt(
            "SELECT name 'TABLE_SCHEM', NULL 'TABLE_CATALOG', 1 + 2 N'TOTAL' FROM sys.schemas",
        ));
        assert_eq!(sel.projection.len(), 3);
        assert_eq!(
            sel.projection[0],
            SelectItem::Expr {
                expr: Expr::Identifier("name".to_string()),
                alias: Some("TABLE_SCHEM".to_string()),
            }
        );
        assert_eq!(
            sel.projection[1],
            SelectItem::Expr {
                expr: Expr::Literal(Literal::Null),
                alias: Some("TABLE_CATALOG".to_string()),
            }
        );
        assert!(matches!(
            sel.projection[2],
            SelectItem::Expr {
                alias: Some(ref a),
                ..
            } if a == "TOTAL"
        ));
    }

    #[test]
    fn test_bare_stored_procedure_exec() {
        // mssql-jdbc DatabaseMetaData.getTypeInfo()
        let stmt1 = parse_one_stmt("sp_datatype_info_100 @ODBCVer=3");
        assert_eq!(
            stmt1,
            Statement::Exec(ExecStmt {
                return_var: None,
                target: ExecTarget::Procedure(ObjectName::single("sp_datatype_info_100")),
                args: vec![ExecArg {
                    name: Some("@ODBCVer".to_string()),
                    value: Expr::Literal(Literal::Int(3)),
                    output: false,
                }],
            })
        );

        // Zero-arg bare proc call
        let stmt2 = parse_one_stmt("sp_who");
        assert_eq!(
            stmt2,
            Statement::Exec(ExecStmt {
                return_var: None,
                target: ExecTarget::Procedure(ObjectName::single("sp_who")),
                args: vec![],
            })
        );

        // Schema-qualified and bracketed bare proc calls + following statement + label disambiguation
        let stmts = parse_sql(
            "dbo.my_proc 1, @name = N'abc', @out OUTPUT\n[sp_who]\nDone:\nSELECT 1",
        )
        .unwrap();
        assert_eq!(stmts.len(), 4);
        assert!(matches!(
            &stmts[0],
            Statement::Exec(ExecStmt {
                target: ExecTarget::Procedure(name),
                args,
                ..
            }) if name.full_name() == "dbo.my_proc" && args.len() == 3 && args[2].output
        ));
        assert!(matches!(
            &stmts[1],
            Statement::Exec(ExecStmt {
                target: ExecTarget::Procedure(name),
                args,
                ..
            }) if name.full_name() == "sp_who" && args.is_empty()
        ));
        assert_eq!(stmts[2], Statement::Label("Done".to_string()));
        assert!(matches!(stmts[3], Statement::Query(_)));
    }

    #[test]
    fn test_error_cases() {
        assert!(parse_sql("SELECT FROM").is_err());
        assert!(parse_sql("SELECT (1 + 2").is_err());
        assert!(parse_sql("CREATE TABLE t (a INT").is_err());
        assert!(parse_sql("SELECT CASE END").is_err());
        assert!(parse_sql("INSERT INTO t").is_err());
        assert!(parse_sql("BEGIN TRY SELECT 1 END TRY").is_err());
        assert!(parse_sql("RESTORE BOGUS FROM DISK = 'x'").is_err());
        assert!(parse_sql("SELECT * FROM t WHERE a BETWEEN 1").is_err());
        assert!(parse_sql("CREATE INVALID x").is_err());
    }

    // ------------------------------------------------------------------
    // W1 tests
    // ------------------------------------------------------------------

    fn ok(sql: &str) -> Vec<Statement> {
        parse_sql(sql).unwrap_or_else(|e| panic!("failed to parse `{}`: {}", sql, e))
    }

    #[test]
    fn w1_bracketed_types_with_params() {
        match parse_one_stmt("CREATE TABLE [dbo].[t] ([a] [nvarchar](50) NOT NULL, [b] [decimal](10,2), [c] [varchar](max), [d] [int])") {
            Statement::CreateTable { columns, .. } => {
                assert_eq!(columns[0].data_type, Some(DataType::NVarchar(Some(MaxOrLen::Len(50)))));
                assert_eq!(columns[1].data_type, Some(DataType::Decimal(Some(10), Some(2))));
                assert_eq!(columns[2].data_type, Some(DataType::Varchar(Some(MaxOrLen::Max))));
                assert_eq!(columns[3].data_type, Some(DataType::Int));
            }
            other => panic!("{:?}", other),
        }
        ok("SELECT CAST(1 AS [decimal](10,2)), CONVERT([nvarchar](20), 5)");
        ok("DECLARE @x [varchar](max), @y [dbo].[mytype]");
    }

    #[test]
    fn w1_storage_options_ignored() {
        ok("CREATE TABLE [dbo].[t] ([id] [int] IDENTITY(1,1) NOT NULL, [n] [nvarchar](10) NULL, \
            CONSTRAINT [PK_t] PRIMARY KEY CLUSTERED ([id] ASC) WITH (PAD_INDEX = OFF, STATISTICS_NORECOMPUTE = OFF, IGNORE_DUP_KEY = OFF, ALLOW_ROW_LOCKS = ON, ALLOW_PAGE_LOCKS = ON) ON [PRIMARY]\
            ) ON [PRIMARY] TEXTIMAGE_ON [PRIMARY]");
        ok("CREATE TABLE t (a int, b uniqueidentifier ROWGUIDCOL DEFAULT NEWID(), c int SPARSE NULL)");
        ok("CREATE UNIQUE NONCLUSTERED INDEX ix ON t (a) WITH (FILLFACTOR = 80, PAD_INDEX = ON) ON [PRIMARY]");
        ok("CREATE INDEX ix ON t (a) INCLUDE (b) WITH (ONLINE = OFF)");
    }

    #[test]
    fn w1_set_option_list() {
        match parse_one_stmt("SET ANSI_NULLS, QUOTED_IDENTIFIER ON") {
            Statement::Block(v) => assert_eq!(v.len(), 2),
            other => panic!("{:?}", other),
        }
        assert!(matches!(
            parse_one_stmt("SET STATISTICS IO ON"),
            Statement::SetOption(SetOption::OnOff { on: true, .. })
        ));
        match parse_one_stmt("SET STATISTICS IO, TIME OFF") {
            Statement::Block(v) => assert_eq!(v.len(), 2),
            other => panic!("{:?}", other),
        }
    }

    #[test]
    fn w1_alter_table_variants() {
        let first = |sql: &str| match parse_one_stmt(sql) {
            Statement::AlterTable { mut actions, .. } => actions.remove(0),
            other => panic!("{:?}", other),
        };
        assert!(matches!(
            first("ALTER TABLE t WITH CHECK ADD CONSTRAINT fk FOREIGN KEY (a) REFERENCES p (id)"),
            AlterTableAction::AddConstraint { constraint: TableConstraint::ForeignKey { .. }, validate: true }
        ));
        assert!(matches!(
            first("ALTER TABLE t WITH NOCHECK ADD CONSTRAINT ck CHECK (a > 0)"),
            AlterTableAction::AddConstraint { constraint: TableConstraint::Check { .. }, validate: false }
        ));
        assert!(matches!(
            first("ALTER TABLE t CHECK CONSTRAINT fk"),
            AlterTableAction::CheckConstraint { enable: true, validate: false, .. }
        ));
        assert!(matches!(
            first("ALTER TABLE t WITH CHECK CHECK CONSTRAINT fk"),
            AlterTableAction::CheckConstraint { enable: true, validate: true, .. }
        ));
        assert!(matches!(
            first("ALTER TABLE t NOCHECK CONSTRAINT ALL"),
            AlterTableAction::CheckConstraint { enable: false, validate: false, ref names } if names.is_empty()
        ));
        assert!(matches!(
            first("ALTER TABLE t DROP CONSTRAINT IF EXISTS x"),
            AlterTableAction::DropConstraintIfExists(_)
        ));
        assert!(matches!(
            first("ALTER TABLE t DROP COLUMN IF EXISTS x"),
            AlterTableAction::DropColumnIfExists(_)
        ));
        assert!(matches!(
            first("ALTER TABLE t DISABLE TRIGGER ALL"),
            AlterTableAction::EnableTrigger { enable: false, .. }
        ));
        assert!(matches!(first("ALTER TABLE t REBUILD"), AlterTableAction::Rebuild));
        assert!(matches!(
            parse_one_stmt("ALTER INDEX ix ON dbo.t REBUILD WITH (FILLFACTOR = 90)"),
            Statement::AlterIndex { ref action, .. } if action == "REBUILD"
        ));
        assert!(matches!(
            parse_one_stmt("ALTER INDEX ALL ON t REORGANIZE"),
            Statement::AlterIndex { name: None, .. }
        ));
        assert!(matches!(
            parse_one_stmt("DISABLE TRIGGER trg ON dbo.t"),
            Statement::EnableDisableTrigger { enable: false, .. }
        ));
        assert!(matches!(
            parse_one_stmt("ENABLE TRIGGER ALL ON DATABASE"),
            Statement::EnableDisableTrigger { enable: true, on: None, .. }
        ));
    }

    #[test]
    fn w1_select_var_assign_aggregates() {
        // aggregates are desugared into scalar subqueries
        let stmt = parse_one_stmt("SELECT @v = MAX(id), @s = 'abc' FROM t WHERE id > 1");
        let sel = extract_select(stmt);
        match &sel.projection[0] {
            SelectItem::VarAssign { expr: Expr::Subquery(_), .. } => {}
            other => panic!("{:?}", other),
        }
        assert!(sel.from.is_empty());
        let sel = extract_select(parse_one_stmt("SELECT @n = COUNT(*) FROM t"));
        assert!(matches!(&sel.projection[0], SelectItem::VarAssign { expr: Expr::Subquery(_), .. }));
        // plain column assignment is untouched
        let sel = extract_select(parse_one_stmt("SELECT @x = id FROM t"));
        assert!(matches!(&sel.projection[0], SelectItem::VarAssign { expr: Expr::Identifier(_), .. }));
        assert_eq!(sel.from.len(), 1);
        // UPDATE SET @v = col
        match parse_one_stmt("UPDATE t SET @x = q WHERE id = 1") {
            Statement::Update { assignments, .. } => assert_eq!(assignments[0].target.name(), "@x"),
            other => panic!("{:?}", other),
        }
    }

    // SEC: DDL de criptografia, ALTER SERVER ROLE, GRANT por coluna, EXECUTE AS ... WITH NO REVERT
    #[test]
    fn sec_crypto_and_security_syntax() {
        match parse_one_stmt("CREATE CERTIFICATE c1 WITH SUBJECT = 'teste sec'") {
            Statement::CryptoDdl { verb, kind, name, words } => {
                assert_eq!((verb.as_str(), kind.as_str(), name.as_str()), ("CREATE", "CERTIFICATE", "c1"));
                assert!(words.iter().any(|w| w == "'teste sec"), "{words:?}");
            }
            other => panic!("{:?}", other),
        }
        match parse_one_stmt("CREATE SYMMETRIC KEY k1 WITH ALGORITHM = AES_256 ENCRYPTION BY CERTIFICATE c1") {
            Statement::CryptoDdl { kind, name, .. } => assert_eq!((kind.as_str(), name.as_str()), ("SYMMETRIC KEY", "k1")),
            other => panic!("{:?}", other),
        }
        match parse_one_stmt("CREATE MASTER KEY ENCRYPTION BY PASSWORD = 'abc12345'") {
            Statement::CryptoDdl { kind, words, .. } => {
                assert_eq!(kind, "MASTER KEY");
                assert!(words.iter().any(|w| w == "'abc12345"), "{words:?}");
            }
            other => panic!("{:?}", other),
        }
        assert!(matches!(parse_one_stmt("OPEN SYMMETRIC KEY k1 DECRYPTION BY CERTIFICATE c1"), Statement::CryptoDdl { .. }));
        assert!(matches!(parse_one_stmt("CLOSE SYMMETRIC KEY k1"), Statement::CryptoDdl { .. }));
        assert!(matches!(parse_one_stmt("ALTER SERVER ROLE dbcreator ADD MEMBER l1"), Statement::AlterServerRole { .. }));
        match parse_one_stmt("GRANT SELECT (a, b) ON dbo.t TO u") {
            Statement::Permission { columns, .. } => assert_eq!(columns, vec!["a", "b"]),
            other => panic!("{:?}", other),
        }
        match parse_one_stmt("GRANT SELECT ON SCHEMA::dbo TO u AS r") {
            Statement::Permission { class, as_principal, .. } => {
                assert_eq!(class.as_deref(), Some("SCHEMA"));
                assert_eq!(as_principal.as_deref(), Some("r"));
            }
            other => panic!("{:?}", other),
        }
        match parse_one_stmt("EXECUTE AS USER = 'u' WITH NO REVERT") {
            Statement::ExecuteAs { no_revert, .. } => assert!(no_revert),
            other => panic!("{:?}", other),
        }
        match parse_one_stmt("ALTER LOGIN l1 WITH PASSWORD = 'n' MUST_CHANGE, CHECK_EXPIRATION = ON") {
            Statement::AlterLogin { options, .. } => {
                assert!(options.iter().any(|(k, _)| k == "MUST_CHANGE"), "{options:?}");
                assert!(options.iter().any(|(k, v)| k.eq_ignore_ascii_case("CHECK_EXPIRATION") && v.eq_ignore_ascii_case("ON")), "{options:?}");
            }
            other => panic!("{:?}", other),
        }
    }

    #[test]
    fn w1_select_misc() {
        let sel = extract_select(parse_one_stmt("SELECT x = id, y = 'a' FROM t"));
        assert!(matches!(&sel.projection[0], SelectItem::Expr { alias: Some(a), .. } if a == "x"));
        assert!(matches!(&sel.projection[1], SelectItem::Expr { alias: Some(a), .. } if a == "y"));
        let sel = extract_select(parse_one_stmt("SELECT TOP (SELECT 3) id FROM t"));
        assert!(matches!(*sel.top.unwrap().count, Expr::Subquery(_)));
        let sel = extract_select(parse_one_stmt(
            "SELECT STRING_AGG(CAST(id AS VARCHAR(5)), '-') WITHIN GROUP (ORDER BY id DESC) FROM t",
        ));
        match &sel.projection[0] {
            SelectItem::Expr { expr: Expr::Function { within_group, .. }, .. } => {
                assert_eq!(within_group.len(), 1);
                assert_eq!(within_group[0].asc, Some(false));
            }
            other => panic!("{:?}", other),
        }
        match parse_one_stmt("WITH c AS (SELECT 1 AS i UNION ALL SELECT i+1 FROM c WHERE i<10) SELECT i FROM c OPTION (MAXRECURSION 0)") {
            Statement::Query(q) => assert_eq!(q.max_recursion, Some(0)),
            other => panic!("{:?}", other),
        }
        match parse_one_stmt("SELECT 1 OPTION (MAXRECURSION 500)") {
            Statement::Query(q) => assert_eq!(q.max_recursion, Some(500)),
            other => panic!("{:?}", other),
        }
    }

    #[test]
    fn w1_pivot_unpivot() {
        let sel = extract_select(parse_one_stmt(
            "SELECT * FROM (SELECT status, total FROM pedidos) s PIVOT (SUM(total) FOR status IN ([ABERTO],[PAGO])) p",
        ));
        match &sel.from[0].relation {
            TableFactor::Derived { alias: Some(a), subquery } => {
                assert_eq!(a.name, "p");
                match &subquery.body {
                    SetExpr::Select(s) => assert_eq!(s.projection.len(), 2),
                    other => panic!("{:?}", other),
                }
            }
            other => panic!("{:?}", other),
        }
        let sel = extract_select(parse_one_stmt(
            "SELECT * FROM (SELECT id, p1, p2 FROM t) s UNPIVOT (val FOR col IN (p1, p2)) u",
        ));
        match &sel.from[0].relation {
            TableFactor::Derived { subquery, .. } => {
                assert!(matches!(subquery.body, SetExpr::SetOperation { op: SetOperator::UnionAll, .. }))
            }
            other => panic!("{:?}", other),
        }
    }

    #[test]
    fn w1_merge_output_action() {
        let q = "MERGE t AS tg USING s ON tg.id = s.id WHEN MATCHED THEN UPDATE SET v = s.v \
                 WHEN NOT MATCHED THEN INSERT (id, v) VALUES (s.id, s.v) OUTPUT $action, inserted.id;";
        match parse_one_stmt(q) {
            Statement::Merge { output: Some(o), .. } => {
                assert!(matches!(&o.items[0], SelectItem::Expr { expr: Expr::Identifier(n), .. } if n == "$action"));
            }
            other => panic!("{:?}", other),
        }
    }

    #[test]
    fn w1_cursor_statements() {
        let stmts = ok("DECLARE c CURSOR LOCAL FAST_FORWARD FOR SELECT id, nome FROM t ORDER BY id; \
                        OPEN c; \
                        FETCH NEXT FROM c INTO @a, @b; \
                        WHILE @@FETCH_STATUS = 0 BEGIN FETCH NEXT FROM c INTO @a, @b END; \
                        CLOSE c; DEALLOCATE c");
        assert_eq!(stmts.len(), 6);
        match &stmts[0] {
            Statement::DeclareCursor { name, options, .. } => {
                assert_eq!(name, "c");
                assert_eq!(options, &vec!["LOCAL".to_string(), "FAST_FORWARD".to_string()]);
            }
            other => panic!("{:?}", other),
        }
        assert!(matches!(&stmts[1], Statement::OpenCursor { name } if name == "c"));
        match &stmts[2] {
            Statement::FetchCursor { direction: CursorFetchDirection::Next, name, into } => {
                assert_eq!(name, "c");
                assert_eq!(into, &vec!["@a".to_string(), "@b".to_string()]);
            }
            other => panic!("{:?}", other),
        }
        assert!(matches!(&stmts[4], Statement::CloseCursor { .. }));
        assert!(matches!(&stmts[5], Statement::DeallocateCursor { .. }));
        // FOR UPDATE OF / SCROLL / FETCH variants / no-semicolon scripts
        let stmts = ok("DECLARE cur SCROLL CURSOR FOR SELECT id FROM t FOR UPDATE OF id\n\
                        OPEN cur\n FETCH LAST FROM cur INTO @x\n FETCH ABSOLUTE 3 FROM cur INTO @x\n FETCH FROM cur\n CLOSE cur\n DEALLOCATE cur");
        assert_eq!(stmts.len(), 7);
        assert!(matches!(&stmts[2], Statement::FetchCursor { direction: CursorFetchDirection::Last, .. }));
        assert!(matches!(&stmts[3], Statement::FetchCursor { direction: CursorFetchDirection::Absolute(_), .. }));
        assert!(matches!(&stmts[4], Statement::FetchCursor { direction: CursorFetchDirection::Next, into, .. } if into.is_empty()));
        // table named "open"/"close" aliases still work
        let sel = extract_select(parse_one_stmt("SELECT 1 FROM t open"));
        assert_eq!(sel.from.len(), 1);
    }

    #[test]
    fn w1_waitfor_kill_reconfigure_execute_as() {
        assert!(matches!(
            parse_one_stmt("WAITFOR DELAY '00:00:01'"),
            Statement::WaitFor { kind: WaitForKind::Delay, .. }
        ));
        assert!(matches!(
            parse_one_stmt("WAITFOR TIME '23:59:00'"),
            Statement::WaitFor { kind: WaitForKind::Time, .. }
        ));
        let stmts = ok("PRINT 1\nWAITFOR DELAY '00:00:00'\nPRINT 2");
        assert_eq!(stmts.len(), 3);
        assert!(matches!(parse_one_stmt("KILL 55"), Statement::Kill { .. }));
        assert!(matches!(parse_one_stmt("KILL @spid"), Statement::Kill { .. }));
        assert!(matches!(
            parse_one_stmt("RECONFIGURE"),
            Statement::Reconfigure { with_override: false }
        ));
        assert!(matches!(
            parse_one_stmt("RECONFIGURE WITH OVERRIDE"),
            Statement::Reconfigure { with_override: true }
        ));
        match parse_one_stmt("EXECUTE AS USER = 'tsec_a'") {
            Statement::ExecuteAs { kind: ExecuteAsKind::User, principal: Some(p), .. } => assert_eq!(p, "tsec_a"),
            other => panic!("{:?}", other),
        }
        assert!(matches!(
            parse_one_stmt("EXEC AS LOGIN = N'lg'"),
            Statement::ExecuteAs { kind: ExecuteAsKind::Login, .. }
        ));
        assert!(matches!(parse_one_stmt("REVERT"), Statement::Revert));
        let stmts = ok("EXECUTE AS USER='u'; SELECT USER_NAME(); REVERT");
        assert_eq!(stmts.len(), 3);
        // EXEC proc still works
        assert!(matches!(parse_one_stmt("EXEC sp_who"), Statement::Exec(_)));
    }

    #[test]
    fn w1_if_update_in_trigger() {
        let stmts = ok("CREATE TRIGGER trg ON t AFTER UPDATE AS BEGIN IF UPDATE(a) PRINT 'a changed'; END");
        match &stmts[0] {
            Statement::CreateTrigger { body, .. } => assert!(matches!(body[0], Statement::If { .. })),
            other => panic!("{:?}", other),
        }
    }

    #[test]
    fn w1_backup_restore_extended() {
        match parse_one_stmt("BACKUP DATABASE d TO DISK = @p WITH INIT") {
            Statement::Backup { to_disk, .. } => assert_eq!(to_disk, "@p"),
            other => panic!("{:?}", other),
        }
        match parse_one_stmt("BACKUP DATABASE d TO DISK = 'a', DISK = 'b' MIRROR TO DISK = 'c', DISK = 'd' WITH FORMAT, STATS = 10") {
            Statement::Backup { to_disk, options, .. } => {
                assert_eq!(to_disk, "a");
                assert!(options.contains(&BackupOption::Disk("b".into())));
                assert!(options.contains(&BackupOption::MirrorDisk("c".into())));
                assert!(options.contains(&BackupOption::MirrorDisk("d".into())));
                assert!(options.contains(&BackupOption::Stats(Some(10))));
            }
            other => panic!("{:?}", other),
        }
        match parse_one_stmt("BACKUP DATABASE d FILE = 'f1', FILEGROUP = 'PRIMARY' TO DISK = 'x'") {
            Statement::Backup { options, .. } => assert_eq!(options.len(), 2),
            other => panic!("{:?}", other),
        }
        match parse_one_stmt("RESTORE DATABASE d WITH RECOVERY") {
            Statement::Restore { from_disk, options, .. } => {
                assert!(from_disk.is_empty());
                assert_eq!(options, vec![RestoreOption::Recovery]);
            }
            other => panic!("{:?}", other),
        }
        match parse_one_stmt("RESTORE HEADERONLY FROM DISK = @p") {
            Statement::Restore { from_disk, .. } => assert_eq!(from_disk, "@p"),
            other => panic!("{:?}", other),
        }
        match parse_one_stmt("RESTORE DATABASE d FROM DISK = 'a', DISK = 'b' WITH FILE = 2, STATS") {
            Statement::Restore { options, .. } => {
                assert!(options.contains(&RestoreOption::Disk("b".into())));
                assert!(options.contains(&RestoreOption::File(2)));
            }
            other => panic!("{:?}", other),
        }
    }

    #[test]
    fn w1_routine_with_options() {
        let s = ok("CREATE PROCEDURE p @a int WITH ENCRYPTION, EXECUTE AS OWNER AS DECLARE @x INT = 1; SELECT @x");
        assert!(matches!(s[0], Statement::CreateProcedure { .. }));
        let s = ok("CREATE FUNCTION f() RETURNS INT WITH SCHEMABINDING AS BEGIN RETURN 1 END");
        assert!(matches!(s[0], Statement::CreateFunction { .. }));
    }

    #[test]
    fn w1_with_cte_mid_batch_and_dbcc_args() {
        let stmts = ok("DECLARE @n INT = 1; WITH c AS (SELECT 1 AS x) SELECT x FROM c; SELECT 2");
        assert_eq!(stmts.len(), 3);
        let stmts = ok("DECLARE @n INT\nWITH c AS (SELECT 1 AS x) SELECT x FROM c");
        assert_eq!(stmts.len(), 2);
        match parse_one_stmt("DBCC CHECKIDENT (t, RESEED, 10)") {
            Statement::Dbcc { command, args, .. } => {
                assert_eq!(command, "CHECKIDENT");
                assert_eq!(args.len(), 3);
            }
            other => panic!("{:?}", other),
        }
        ok("DBCC CHECKIDENT ('dbo.t', RESEED, 0) WITH NO_INFOMSGS");
        ok("DBCC CHECKDB (mydb) WITH NO_INFOMSGS, ALL_ERRORMSGS");
    }

    #[test]
    fn test_section14_close_all_checkpoint_server_role_and_is_distinct_from() {
        // 1. CLOSE ALL SYMMETRIC KEYS (#271)
        match parse_one_stmt("CLOSE ALL SYMMETRIC KEYS") {
            Statement::CryptoDdl {
                verb,
                kind,
                name,
                words,
            } => {
                assert_eq!(verb, "CLOSE");
                assert_eq!(kind, "ALL SYMMETRIC KEYS");
                assert!(name.is_empty());
                assert!(words.is_empty());
            }
            other => panic!("unexpected: {:?}", other),
        }
        let stmts = ok("OPEN SYMMETRIC KEY k1 DECRYPTION BY PASSWORD = 'pw' CLOSE ALL SYMMETRIC KEYS");
        assert_eq!(stmts.len(), 2);

        // 2. CHECKPOINT [duration] (#238)
        assert_eq!(
            parse_one_stmt("CHECKPOINT"),
            Statement::Checkpoint { duration: None }
        );
        assert_eq!(
            parse_one_stmt("CHECKPOINT 15"),
            Statement::Checkpoint { duration: Some(15) }
        );
        let stmts = ok("SELECT 1 CHECKPOINT 5");
        assert_eq!(stmts.len(), 2);
        assert_eq!(stmts[1], Statement::Checkpoint { duration: Some(5) });

        // 3. CREATE SERVER ROLE / DROP SERVER ROLE (#72 / #74)
        assert_eq!(
            parse_one_stmt("CREATE SERVER ROLE app_admins"),
            Statement::CreateServerRole {
                name: "app_admins".into(),
                authorization: None,
            }
        );
        assert_eq!(
            parse_one_stmt("CREATE SERVER ROLE [app_admins] AUTHORIZATION sa"),
            Statement::CreateServerRole {
                name: "app_admins".into(),
                authorization: Some("sa".into()),
            }
        );
        assert_eq!(
            parse_one_stmt("DROP SERVER ROLE app_admins"),
            Statement::DropServerRole {
                name: "app_admins".into(),
            }
        );
        assert_eq!(
            parse_one_stmt("ALTER SERVER ROLE app_admins WITH NAME = app_ops"),
            Statement::AlterServerRole {
                name: "app_admins".into(),
                action: AlterRoleAction::NewName("app_ops".into()),
            }
        );

        // 4. IS [NOT] DISTINCT FROM (#415 / #416)
        let q1 = parse_one_stmt("SELECT 1 WHERE a IS DISTINCT FROM b");
        let dump1 = format!("{:?}", q1);
        assert!(
            dump1.contains("IsDistinctFrom") && dump1.contains("negated: false"),
            "{dump1}"
        );
        let q2 = parse_one_stmt("SELECT 1 WHERE a IS NOT DISTINCT FROM NULL");
        let dump2 = format!("{:?}", q2);
        assert!(
            dump2.contains("IsDistinctFrom") && dump2.contains("negated: true"),
            "{dump2}"
        );
        ok("SELECT CASE WHEN x + 1 IS DISTINCT FROM y THEN 1 ELSE 0 END FROM t");
    }
}
