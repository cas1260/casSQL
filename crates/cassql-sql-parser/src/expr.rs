use crate::ast::*;
use crate::Parser;
use cassql_core::CasResult;
use cassql_sql_lexer::Token;

pub(crate) fn udt_member_expr(kind: &str, member: String, target: Expr, args: Vec<Expr>) -> Expr {
    Expr::Function { name: ObjectName::from_parts(vec![format!("\u{1}udt:{kind}"), member]), distinct: false,
        args: std::iter::once(target).chain(args).map(FunctionArg::Expr).collect(), over: None, within_group: Vec::new() }
}

impl Parser {
    /// Parse a full T-SQL expression following SQL Server operator precedence.
    pub fn parse_expr(&mut self) -> CasResult<Expr> {
        // PAR: guarda de profundidade (parênteses/argumentos/subconsultas aninhados)
        self.enter()?;
        let r = self.parse_or();
        self.leave();
        r
    }

    fn parse_or(&mut self) -> CasResult<Expr> {
        let mut left = self.parse_and()?;
        let mut n = 0usize;
        while matches!(self.peek(), Token::Or) {
            n += 1;
            self.chain_step(n)?;
            self.advance();
            let right = self.parse_and()?;
            left = Expr::Binary {
                left: Box::new(left),
                op: BinOp::Or,
                right: Box::new(right),
            };
        }
        Ok(left)
    }

    fn parse_and(&mut self) -> CasResult<Expr> {
        let mut left = self.parse_not()?;
        let mut n = 0usize;
        while matches!(self.peek(), Token::And) {
            n += 1;
            self.chain_step(n)?;
            self.advance();
            let right = self.parse_not()?;
            left = Expr::Binary {
                left: Box::new(left),
                op: BinOp::And,
                right: Box::new(right),
            };
        }
        Ok(left)
    }

    fn parse_not(&mut self) -> CasResult<Expr> {
        if matches!(self.peek(), Token::Not) {
            self.advance();
            if matches!(self.peek(), Token::Exists) {
                self.advance();
                self.expect(&Token::LParen)?;
                let subquery = self.parse_subquery()?;
                self.expect(&Token::RParen)?;
                return Ok(Expr::Exists {
                    subquery: Box::new(subquery),
                    negated: true,
                });
            }
            self.enter()?;
            let expr = self.parse_not();
            self.leave();
            let expr = expr?;
            return Ok(Expr::Unary {
                op: UnaryOp::Not,
                expr: Box::new(expr),
            });
        }
        self.parse_comparison()
    }

    fn parse_comparison(&mut self) -> CasResult<Expr> {
        let mut expr = self.parse_bitwise_or()?;

        loop {
            match self.peek() {
                // IS [NOT] NULL / IS [NOT] DISTINCT FROM
                Token::Is => {
                    self.advance();
                    let negated = if matches!(self.peek(), Token::Not) {
                        self.advance();
                        true
                    } else {
                        false
                    };
                    if matches!(self.peek(), Token::Distinct) {
                        self.advance();
                        self.expect(&Token::From)?;
                        let right = self.parse_bitwise_or()?;
                        expr = Expr::IsDistinctFrom {
                            left: Box::new(expr),
                            right: Box::new(right),
                            negated,
                        };
                    } else {
                        self.expect(&Token::Null)?;
                        expr = Expr::IsNull {
                            expr: Box::new(expr),
                            negated,
                        };
                    }
                }
                // NOT IN / NOT BETWEEN / NOT LIKE
                Token::Not
                    if matches!(
                        self.peek_at(1),
                        Token::In | Token::Between | Token::Like
                    ) =>
                {
                    self.advance(); // consume NOT
                    expr = self.parse_predicate_tail(expr, true)?;
                }
                // IN / BETWEEN / LIKE
                Token::In | Token::Between | Token::Like => {
                    expr = self.parse_predicate_tail(expr, false)?;
                }
                // Standard comparison operators (=, !=, <>, <, >, <=, >=)
                Token::Eq | Token::Ne | Token::Lt | Token::Gt | Token::Le | Token::Ge => {
                    let op = match self.advance() {
                        Token::Eq => BinOp::Eq,
                        Token::Ne => BinOp::Ne,
                        Token::Lt => BinOp::Lt,
                        Token::Gt => BinOp::Gt,
                        Token::Le => BinOp::Le,
                        Token::Ge => BinOp::Ge,
                        _ => unreachable!(),
                    };

                    // Quantified comparison: op ANY|ALL|SOME (subquery)
                    if matches!(self.peek(), Token::Any | Token::All | Token::Some) {
                        let quantifier = match self.advance() {
                            Token::Any => Quantifier::Any,
                            Token::All => Quantifier::All,
                            Token::Some => Quantifier::Some,
                            _ => unreachable!(),
                        };
                        self.expect(&Token::LParen)?;
                        let subquery = self.parse_subquery()?;
                        self.expect(&Token::RParen)?;
                        expr = Expr::QuantifiedCompare {
                            left: Box::new(expr),
                            op,
                            quantifier,
                            subquery: Box::new(subquery),
                        };
                    } else {
                        let right = self.parse_bitwise_or()?;
                        expr = Expr::Binary {
                            left: Box::new(expr),
                            op,
                            right: Box::new(right),
                        };
                    }
                }
                _ => break,
            }
        }

        Ok(expr)
    }

    fn parse_predicate_tail(&mut self, expr: Expr, negated: bool) -> CasResult<Expr> {
        match self.advance() {
            Token::In => {
                self.expect(&Token::LParen)?;
                if matches!(self.peek(), Token::Select | Token::With) {
                    let subquery = self.parse_subquery()?;
                    self.expect(&Token::RParen)?;
                    Ok(Expr::InSubquery {
                        expr: Box::new(expr),
                        subquery: Box::new(subquery),
                        negated,
                    })
                } else {
                    let mut list = Vec::new();
                    if !matches!(self.peek(), Token::RParen) {
                        loop {
                            list.push(self.parse_expr()?);
                            if matches!(self.peek(), Token::Comma) {
                                self.advance();
                            } else {
                                break;
                            }
                        }
                    }
                    self.expect(&Token::RParen)?;
                    Ok(Expr::InList {
                        expr: Box::new(expr),
                        list,
                        negated,
                    })
                }
            }
            Token::Between => {
                // Parse low and high above logical AND so `BETWEEN a AND b AND c = 1` works cleanly
                let low = self.parse_bitwise_or()?;
                self.expect(&Token::And)?;
                let high = self.parse_bitwise_or()?;
                Ok(Expr::Between {
                    expr: Box::new(expr),
                    low: Box::new(low),
                    high: Box::new(high),
                    negated,
                })
            }
            Token::Like => {
                let pattern = self.parse_bitwise_or()?;
                let escape = if matches!(self.peek(), Token::Escape) {
                    self.advance();
                    Some(Box::new(self.parse_bitwise_or()?))
                } else {
                    None
                };
                Ok(Expr::Like {
                    expr: Box::new(expr),
                    pattern: Box::new(pattern),
                    escape,
                    negated,
                })
            }
            other => Err(self.error(format!("unexpected predicate token {:?}", other))),
        }
    }

    /// Operandos de comparação: `& ^ |` estão no mesmo nível do `+` (ver `parse_additive`).
    pub(crate) fn parse_bitwise_or(&mut self) -> CasResult<Expr> {
        self.parse_additive()
    }

    fn parse_additive(&mut self) -> CasResult<Expr> {
        let mut left = self.parse_multiplicative()?;
        let mut n = 0usize;
        loop {
            let op = match self.peek() {
                Token::Plus => BinOp::Add,
                Token::Minus => BinOp::Sub,
                // PAR: `||` (SQL Server 2025) tem a mesma precedência do `+`, avaliado da esquerda para a direita
                Token::Concat => BinOp::Concat,
                // `&`, `^` e `|` ficam no mesmo nível do `+` e do `||` (Learn: Operator precedence, nível 3; ScriptDOM TSql170.g
                // `expressionBinaryPri2`); abaixo dele, `4 | 1 || '0'` virava `4 | (1 || '0')` = 14 (SQL Server: '50'), e uma
                // cadeia de 60 mil `|` (laço sem teto) derrubava o servidor por estouro de pilha.
                Token::Ampersand => BinOp::BitAnd,
                Token::Caret => BinOp::BitXor,
                Token::Pipe => BinOp::BitOr,
                _ => break,
            };
            n += 1;
            self.chain_step(n)?;
            self.advance();
            let right = self.parse_multiplicative()?;
            left = Expr::Binary {
                left: Box::new(left),
                op,
                right: Box::new(right),
            };
        }
        Ok(left)
    }

    fn parse_multiplicative(&mut self) -> CasResult<Expr> {
        let mut left = self.parse_unary()?;
        let mut n = 0usize;
        loop {
            let op = match self.peek() {
                Token::Star => BinOp::Mul,
                Token::Slash => BinOp::Div,
                Token::PercentOp => BinOp::Mod,
                _ => break,
            };
            n += 1;
            self.chain_step(n)?;
            self.advance();
            let right = self.parse_unary()?;
            left = Expr::Binary {
                left: Box::new(left),
                op,
                right: Box::new(right),
            };
        }
        Ok(left)
    }

    pub(crate) fn parse_unary(&mut self) -> CasResult<Expr> {
        // PAR: guarda de profundidade para `- - - x`, `~~~x`
        self.enter()?;
        let r = self.parse_unary_inner();
        self.leave();
        r
    }

    fn parse_unary_inner(&mut self) -> CasResult<Expr> {
        match self.peek() {
            Token::Plus => {
                self.advance();
                let expr = self.parse_unary()?;
                Ok(Expr::Unary {
                    op: UnaryOp::Plus,
                    expr: Box::new(expr),
                })
            }
            Token::Minus => {
                self.advance();
                let expr = self.parse_unary()?;
                Ok(Expr::Unary {
                    op: UnaryOp::Minus,
                    expr: Box::new(expr),
                })
            }
            Token::Tilde => {
                self.advance();
                let expr = self.parse_unary()?;
                Ok(Expr::Unary {
                    op: UnaryOp::BitNot,
                    expr: Box::new(expr),
                })
            }
            _ => self.parse_postfix(),
        }
    }

    fn parse_postfix(&mut self) -> CasResult<Expr> {
        let mut expr = self.parse_primary()?;
        // cada sufixo (COLLATE, AT TIME ZONE, método xml) aninha a árvore um nível: sem o teto, 60 mil `COLLATE` em cadeia
        // montavam uma árvore de 60 mil níveis e a pilha do servidor estourava (o processo inteiro caía)
        let mut n = 0usize;
        loop {
            if matches!(self.peek(), Token::Collate) {
                self.advance();
                let collation = self.expect_ident()?;
                expr = Expr::Collate {
                    expr: Box::new(expr),
                    collation,
                };
            } else if matches!(self.peek(), Token::Ident(s) if s.eq_ignore_ascii_case("at"))
                && matches!(self.peek_at(1), Token::Time)
                && matches!(self.peek_at(2), Token::Ident(s) if s.eq_ignore_ascii_case("zone"))
            {
                // PAR: `expr AT TIME ZONE tz` (encadeável) => AT_TIME_ZONE(expr, tz); execução em cassql-funcs
                self.advance();
                self.advance();
                self.advance();
                let tz = self.parse_primary()?;
                expr = Expr::Function {
                    name: ObjectName::single("AT_TIME_ZONE"),
                    distinct: false,
                    args: vec![FunctionArg::Expr(expr), FunctionArg::Expr(tz)],
                    over: None,
                    within_group: Vec::new(),
                };
            } else if matches!(self.peek(), Token::Dot) && self.xml_method_at(1).is_some() {
                // PAR: `expr.value('..','int')`, `.query`, `.exist`, `.modify` (métodos do tipo xml)
                self.advance();
                let name = self.xml_method_at(0).unwrap();
                self.advance();
                expr = self.finish_xml_method(expr, &name)?;
            } else if self.consume_if(&Token::Dot) {
                let member = self.expect_ident_any()?;
                let (kind, args) = if matches!(self.peek(), Token::LParen) {
                    ("call", self.parse_paren_expr_list()?)
                } else { ("get", Vec::new()) };
                expr = udt_member_expr(kind, member, expr, args);
            } else {
                break;
            }
            n += 1;
            self.chain_step(n)?;
        }
        Ok(expr)
    }

    /// PAR: nome (minúsculo) do método xml na posição `off` se for `value|query|exist|nodes|modify` seguido de `(`.
    fn xml_method_at(&self, off: usize) -> Option<String> {
        let name = match self.peek_at(off) {
            Token::Ident(s) => s.to_ascii_lowercase(),
            t => t.keyword_str()?.to_ascii_lowercase(),
        };
        if matches!(name.as_str(), "value" | "query" | "exist" | "nodes" | "modify")
            && matches!(self.peek_at(off + 1), Token::LParen)
        {
            Some(name)
        } else {
            None
        }
    }

    /// PAR: lê `(args)` de um método xml e reescreve para as funções internas
    /// `XML_VALUE(x, xpath)` (+ CAST ao tipo pedido), `XML_EXIST`, `XML_QUERY`, `XML_MODIFY`.
    fn finish_xml_method(&mut self, target: Expr, name: &str) -> CasResult<Expr> {
        let args = self.parse_paren_expr_list()?;
        let fname = |n: &str| ObjectName::single(n);
        let mk = |n: &str, mut a: Vec<Expr>, target: Expr| {
            let mut v = vec![FunctionArg::Expr(target)];
            v.extend(a.drain(..).map(FunctionArg::Expr));
            Expr::Function { name: fname(n), distinct: false, args: v, over: None, within_group: Vec::new() }
        };
        match name {
            "value" => {
                let ty = match args.get(1) {
                    Some(Expr::Literal(Literal::String(s) | Literal::NString(s))) => s.clone(),
                    _ => return Err(self.error("xml value() requires a type literal")),
                };
                let data_type = self.parse_type_from_str(&ty)?;
                // `(/a/b)[1]` => `/a/b` (o avaliador de XPath só entende caminhos simples; [1] é implícito em value())
                let args: Vec<Expr> = args
                    .into_iter()
                    .take(1)
                    .map(|a| match a {
                        Expr::Literal(Literal::String(s) | Literal::NString(s))
                            if s.starts_with('(') && s.ends_with(")[1]") =>
                        {
                            Expr::Literal(Literal::String(s[1..s.len() - 4].to_string()))
                        }
                        other => other,
                    })
                    .collect();
                let call = mk("XML_VALUE", args, target);
                Ok(Expr::Cast { expr: Box::new(call), data_type, try_cast: false })
            }
            "exist" => Ok(mk("XML_EXIST", args, target)),
            "query" => Ok(mk("XML_QUERY", args, target)),
            "modify" => Ok(mk("XML_MODIFY", args, target)),
            _ => Ok(mk("XML_NODES", args, target)),
        }
    }

    /// PAR: interpreta um nome de tipo vindo de string literal (`'int'`, `'nvarchar(20)'`).
    fn parse_type_from_str(&self, s: &str) -> CasResult<DataType> {
        let toks = cassql_sql_lexer::tokenize_spanned(s)?;
        let mut p = Parser::new_spanned(toks);
        p.parse_data_type()
    }

    /// PAR: `NEXT VALUE FOR [db.][sch.]seq [OVER (ORDER BY ..)]` => `NEXT_VALUE_FOR('seq')`.
    fn is_next_value_for(&self) -> bool {
        let next = matches!(self.peek(), Token::Next)
            || matches!(self.peek(), Token::Ident(s) if s.eq_ignore_ascii_case("next"));
        next && matches!(self.peek_at(1), Token::Ident(s) if s.eq_ignore_ascii_case("value"))
            && matches!(self.peek_at(2), Token::For)
    }

    fn parse_next_value_for(&mut self) -> CasResult<Expr> {
        self.check_next_value_for_subquery()?;
        self.advance();
        self.advance();
        self.advance();
        let seq = self.parse_name_parts()?;
        // ponytail: `OVER (ORDER BY ..)` é lido e descartado (a sequência é consumida na ordem de avaliação
        // das linhas); implementar a ordenação quando o executor tiver função de janela com efeito colateral.
        if matches!(self.peek(), Token::Over) {
            self.advance();
            self.parse_window_spec()?;
        }
        Ok(Expr::Function {
            name: ObjectName::single("NEXT_VALUE_FOR"),
            distinct: false,
            args: vec![FunctionArg::Expr(Expr::Literal(Literal::String(seq.full_name())))],
            over: None,
            within_group: Vec::new(),
        })
    }

    fn check_next_value_for_subquery(&mut self) -> CasResult<()> {
        self.sequence_seen = true;
        if self.in_subquery {
            return Err(cassql_core::CasError::Sql { number: 11719, message:
                "NEXT VALUE FOR não é permitido em subconsultas, CTEs ou tabelas derivadas.".into() });
        }
        Ok(())
    }

    pub(crate) fn parse_primary(&mut self) -> CasResult<Expr> {
        if self.is_next_value_for() {
            return self.parse_next_value_for();
        }
        // PAR: `WHERE CURRENT OF [GLOBAL] c` => função CURRENT_OF('c') (o executor de UPDATE/DELETE por
        // cursor deve reconhecê-la; sem isso o predicado é avaliado como função desconhecida)
        if matches!(self.peek(), Token::Current) && matches!(self.peek_at(1), Token::Of) {
            self.advance();
            self.advance();
            if matches!(self.peek(), Token::Ident(s) if s.eq_ignore_ascii_case("global"))
                && matches!(self.peek_at(1), Token::Ident(_) | Token::QuotedIdent(_))
            {
                self.advance();
            }
            let name = match self.advance() {
                Token::Ident(s) | Token::QuotedIdent(s) => s,
                _ => return Err(self.error("expected cursor name after CURRENT OF")),
            };
            return Ok(Expr::Function {
                name: ObjectName::single("CURRENT_OF"),
                distinct: false,
                args: vec![FunctionArg::Expr(Expr::Literal(Literal::String(name)))],
                over: None,
                within_group: Vec::new(),
            });
        }
        match self.peek().clone() {
            Token::Null => {
                self.advance();
                Ok(Expr::Literal(Literal::Null))
            }
            Token::Default => {
                self.advance();
                Ok(Expr::Default)
            }
            Token::Star => {
                self.advance();
                Ok(Expr::Star)
            }
            Token::StringLit(s) => {
                self.advance();
                Ok(Expr::Literal(Literal::String(s)))
            }
            Token::NStringLit(s) => {
                self.advance();
                Ok(Expr::Literal(Literal::NString(s)))
            }
            Token::HexLit(h) => {
                self.advance();
                let bytes = decode_hex_literal(&h)?;
                Ok(Expr::Literal(Literal::Hex(bytes)))
            }
            Token::Number(s) => {
                self.advance();
                if s.contains('e') || s.contains('E') {
                    let v = s.parse::<f64>().map_err(|_| {
                        self.error(format!("invalid float literal '{}'", s))
                    })?;
                    Ok(Expr::Literal(Literal::Float(v)))
                } else if s.contains('.') {
                    Ok(Expr::Literal(Literal::Decimal(s)))
                } else if let Ok(v) = s.parse::<i64>() {
                    Ok(Expr::Literal(Literal::Int(v)))
                } else {
                    Ok(Expr::Literal(Literal::Decimal(s)))
                }
            }
            Token::Exists => {
                self.advance();
                self.expect(&Token::LParen)?;
                let subquery = self.parse_subquery()?;
                self.expect(&Token::RParen)?;
                Ok(Expr::Exists {
                    subquery: Box::new(subquery),
                    negated: false,
                })
            }
            Token::Case => self.parse_case(),
            Token::Cast => self.parse_cast(false),
            Token::TryCast => self.parse_cast(true),
            Token::Convert => self.parse_convert(false),
            Token::TryConvert => self.parse_convert(true),
            Token::LParen => {
                self.advance();
                if matches!(self.peek(), Token::Select | Token::With) {
                    let subquery = self.parse_subquery()?;
                    self.expect(&Token::RParen)?;
                    Ok(Expr::Subquery(std::sync::Arc::new(subquery)))
                } else {
                    let e = self.parse_expr()?;
                    self.expect(&Token::RParen)?;
                    Ok(e)
                }
            }
            // Built-in functions whose names are also reserved keywords (LEFT(...), RIGHT(...))
            Token::Left | Token::Right if matches!(self.peek_at(1), Token::LParen) => {
                let name = self.advance().keyword_str().unwrap().to_string();
                self.parse_function_call(ObjectName::single(name))
            }
            // W1: `IF UPDATE(col)` inside triggers => function call named UPDATE
            Token::Update if matches!(self.peek_at(1), Token::LParen) => {
                self.advance();
                self.parse_function_call(ObjectName::single("UPDATE"))
            }
            // Variables (@var / @@sysvar)
            Token::Ident(ref s) if s.starts_with('@') => {
                let name = s.clone();
                self.advance();
                Ok(Expr::Variable(name))
            }
            // Identifiers, qualified names (a.b.c, a.b.*), and function calls
            Token::Ident(_) | Token::QuotedIdent(_) => self.parse_ident_or_call(),
            // Non-reserved keywords used as column names or function names (e.g. COUNT, SUM, DATE, NAME, REPLACE, CHAR, LOG, FORMAT)
            ref t if t.keyword_str().is_some() && !t.is_reserved_clause_keyword() => {
                self.parse_ident_or_call()
            }
            other => Err(self.error(format!("unexpected token in expression: {:?}", other))),
        }
    }

    fn parse_case(&mut self) -> CasResult<Expr> {
        self.expect(&Token::Case)?;
        let operand = if !matches!(self.peek(), Token::When) {
            Some(Box::new(self.parse_expr()?))
        } else {
            None
        };

        let mut when_clauses = Vec::new();
        while matches!(self.peek(), Token::When) {
            self.advance();
            let cond = self.parse_expr()?;
            self.expect(&Token::Then)?;
            let result = self.parse_expr()?;
            when_clauses.push((cond, result));
        }

        if when_clauses.is_empty() {
            return Err(self.error("CASE expression must have at least one WHEN clause"));
        }

        let else_result = if matches!(self.peek(), Token::Else) {
            self.advance();
            Some(Box::new(self.parse_expr()?))
        } else {
            None
        };

        self.expect(&Token::End)?;
        Ok(Expr::Case {
            operand,
            when_clauses,
            else_result,
        })
    }

    fn parse_cast(&mut self, try_cast: bool) -> CasResult<Expr> {
        self.advance(); // CAST or TRY_CAST
        self.expect(&Token::LParen)?;
        let expr = self.parse_expr()?;
        self.expect(&Token::As)?;
        let data_type = self.parse_data_type()?;
        self.expect(&Token::RParen)?;
        Ok(Expr::Cast {
            expr: Box::new(expr),
            data_type,
            try_cast,
        })
    }

    fn parse_convert(&mut self, try_convert: bool) -> CasResult<Expr> {
        self.advance(); // CONVERT or TRY_CONVERT
        self.expect(&Token::LParen)?;
        let data_type = self.parse_data_type()?;
        self.expect(&Token::Comma)?;
        let expr = self.parse_expr()?;
        let style = if matches!(self.peek(), Token::Comma) {
            self.advance();
            Some(Box::new(self.parse_expr()?))
        } else {
            None
        };
        self.expect(&Token::RParen)?;
        Ok(Expr::Convert {
            data_type,
            expr: Box::new(expr),
            style,
            try_convert,
        })
    }

    fn parse_ident_or_call(&mut self) -> CasResult<Expr> {
        let first = self.expect_ident()?;
        let mut parts = vec![first];

        loop {
            if matches!(self.peek(), Token::Dot) {
                self.advance();
                if matches!(self.peek(), Token::Star) {
                    self.advance();
                    return Ok(Expr::QualifiedStar(parts));
                }
                parts.push(self.expect_ident_any()?);
            } else if matches!(self.peek(), Token::ColonColon) {
                self.advance();
                let member = self.expect_ident_any()?;
                let args = self.parse_paren_expr_list()?;
                let target = if parts.len() == 1 { Expr::Identifier(parts.remove(0)) } else { Expr::CompoundIdentifier(parts) };
                return Ok(udt_member_expr("static", member, target, args));
            } else {
                break;
            }
        }

        // PAR: `t.col.value(...)`, `x.exist(...)`: método xml sobre coluna/variável
        if parts.len() >= 2 {
            let last = parts.last().unwrap().to_ascii_lowercase();
            if matches!(self.peek(), Token::LParen)
                && matches!(last.as_str(), "value" | "query" | "exist" | "nodes" | "modify")
            {
                parts.pop();
                let target = if parts.len() == 1 {
                    Expr::Identifier(parts.pop().unwrap())
                } else {
                    Expr::CompoundIdentifier(parts)
                };
                return self.finish_xml_method(target, &last);
            }
        }

        if matches!(self.peek(), Token::LParen) {
            return self.parse_function_call(ObjectName::from_parts(parts));
        }

        if parts.len() == 1 {
            Ok(Expr::Identifier(parts.into_iter().next().unwrap()))
        } else {
            Ok(Expr::CompoundIdentifier(parts))
        }
    }

    /// PAR: argumentos de JSON_OBJECT(k:v, ...) / JSON_ARRAY(...) com `[NULL|ABSENT] ON NULL` final.
    /// Chaves e valores saem achatados `k1, v1, k2, v2`; `ABSENT ON NULL` vira um último literal de texto
    /// (convenção do executor). ponytail: `NULL ON NULL` é o padrão do executor e é descartado.
    fn parse_json_ctor_args(&mut self, is_object: bool) -> CasResult<Vec<FunctionArg>> {
        let mut args = Vec::new();
        let is_on_null = |p: &Parser| {
            matches!(p.peek(), Token::Null | Token::Ident(_))
                && matches!(p.peek_at(1), Token::On)
                && matches!(p.peek_at(2), Token::Null)
        };
        while !matches!(self.peek(), Token::RParen) {
            if is_on_null(self) {
                let absent = matches!(self.peek(), Token::Ident(s) if s.eq_ignore_ascii_case("absent"));
                self.advance();
                self.advance();
                self.advance();
                if absent {
                    args.push(FunctionArg::Expr(Expr::Literal(Literal::String("ABSENT ON NULL".into()))));
                }
                break;
            }
            args.push(FunctionArg::Expr(self.parse_expr()?));
            if is_object && matches!(self.peek(), Token::Colon) {
                self.advance();
                args.push(FunctionArg::Expr(self.parse_expr()?));
            }
            if matches!(self.peek(), Token::Comma) {
                self.advance();
            } else if !is_on_null(self) {
                break;
            }
        }
        Ok(args)
    }

    /// PAR: `TRIM([LEADING|TRAILING|BOTH] [chars] FROM s)`. Devolve None (sem consumir) se for o TRIM(s) comum.
    fn try_parse_trim_from(&mut self) -> CasResult<Option<Expr>> {
        let save = self.pos;
        let mode = match self.peek() {
            Token::Ident(s)
                if (s.eq_ignore_ascii_case("leading")
                    || s.eq_ignore_ascii_case("trailing")
                    || s.eq_ignore_ascii_case("both"))
                    && !matches!(self.peek_at(1), Token::Comma | Token::RParen | Token::Dot) =>
            {
                let m = s.to_ascii_lowercase();
                self.advance();
                Some(m)
            }
            _ => None,
        };
        let chars = if matches!(self.peek(), Token::From) { None } else { Some(self.parse_expr()?) };
        if !matches!(self.peek(), Token::From) {
            self.pos = save;
            return Ok(None);
        }
        self.advance();
        let s = self.parse_expr()?;
        self.expect(&Token::RParen)?;
        let (fname, mut a) = match (mode.as_deref(), chars) {
            (Some("leading"), c) => ("LTRIM", std::iter::once(s).chain(c).collect::<Vec<_>>()),
            (Some("trailing"), c) => ("RTRIM", std::iter::once(s).chain(c).collect::<Vec<_>>()),
            (_, Some(c)) => ("TRIM", vec![c, s]),
            (_, None) => ("TRIM", vec![s]),
        };
        Ok(Some(Expr::Function {
            name: ObjectName::single(fname),
            distinct: false,
            args: a.drain(..).map(FunctionArg::Expr).collect(),
            over: None,
            within_group: Vec::new(),
        }))
    }

    fn format_parse_data_type(dt: &DataType) -> String {
        match dt {
            DataType::TinyInt => "tinyint".into(),
            DataType::SmallInt => "smallint".into(),
            DataType::Int => "int".into(),
            DataType::BigInt => "bigint".into(),
            DataType::Bit => "bit".into(),
            DataType::Decimal(p, s) => format!("decimal({},{})", p.unwrap_or(18), s.unwrap_or(0)),
            DataType::Numeric(p, s) => format!("numeric({},{})", p.unwrap_or(18), s.unwrap_or(0)),
            DataType::Money => "money".into(),
            DataType::SmallMoney => "smallmoney".into(),
            DataType::Float(n) => format!("float({})", n.unwrap_or(53)),
            DataType::Real => "real".into(),
            DataType::Char(n) => format!("char({})", n.unwrap_or(1)),
            DataType::NChar(n) => format!("nchar({})", n.unwrap_or(1)),
            DataType::Varchar(Some(MaxOrLen::Len(n))) => format!("varchar({})", n),
            DataType::Varchar(_) => "varchar(max)".into(),
            DataType::NVarchar(Some(MaxOrLen::Len(n))) => format!("nvarchar({})", n),
            DataType::NVarchar(_) => "nvarchar(max)".into(),
            DataType::Binary(n) => format!("binary({})", n.unwrap_or(1)),
            DataType::VarBinary(Some(MaxOrLen::Len(n))) => format!("varbinary({})", n),
            DataType::VarBinary(_) => "varbinary(max)".into(),
            DataType::Text => "text".into(),
            DataType::NText => "ntext".into(),
            DataType::Image => "image".into(),
            DataType::Date => "date".into(),
            DataType::Time(s) => format!("time({})", s.unwrap_or(7)),
            DataType::DateTime => "datetime".into(),
            DataType::DateTime2(s) => format!("datetime2({})", s.unwrap_or(7)),
            DataType::SmallDateTime => "smalldatetime".into(),
            DataType::DateTimeOffset(s) => format!("datetimeoffset({})", s.unwrap_or(7)),
            DataType::UniqueIdentifier => "uniqueidentifier".into(),
            DataType::Xml => "xml".into(),
            DataType::SqlVariant => "sql_variant".into(),
            DataType::RowVersion | DataType::Timestamp => "rowversion".into(),
            DataType::Custom(o) => o.name().to_string(),
        }
    }

    pub(crate) fn parse_function_call(&mut self, name: ObjectName) -> CasResult<Expr> {
        if name.parts.len() == 1 && name.name().eq_ignore_ascii_case("NEXT_VALUE_FOR") {
            self.check_next_value_for_subquery()?;
        }
        self.expect(&Token::LParen)?;
        if name.parts.len() == 1 {
            let up = name.name().to_ascii_uppercase();
            match up.as_str() {
                "TRIM" => {
                    if let Some(e) = self.try_parse_trim_from()? {
                        return Ok(e);
                    }
                }
                // PAR: PARSE/TRY_PARSE(s AS tipo [USING cultura]) => CAST(PARSE(s, tipo [, cultura]) AS tipo)
                "PARSE" | "TRY_PARSE" => {
                    let e = self.parse_expr()?;
                    self.expect(&Token::As)?;
                    let data_type = self.parse_data_type()?;
                    let culture = if matches!(self.peek(), Token::Using) {
                        self.advance();
                        Some(self.parse_expr()?)
                    } else {
                        None
                    };
                    self.expect(&Token::RParen)?;
                    let type_str = Self::format_parse_data_type(&data_type);
                    let mut fn_args = vec![
                        FunctionArg::Expr(e),
                        FunctionArg::Expr(Expr::Literal(Literal::String(type_str))),
                    ];
                    if let Some(c) = culture {
                        fn_args.push(FunctionArg::Expr(c));
                    }
                    let fn_expr = Expr::Function {
                        name: ObjectName::single(if up == "TRY_PARSE" {
                            "TRY_PARSE"
                        } else {
                            "PARSE"
                        }),
                        distinct: false,
                        args: fn_args,
                        over: None,
                        within_group: Vec::new(),
                    };
                    return Ok(Expr::Cast {
                        expr: Box::new(fn_expr),
                        data_type,
                        try_cast: up == "TRY_PARSE",
                    });
                }
                // PAR: SQL Server 2025 `JSON_OBJECTAGG(k : v [NULL|ABSENT ON NULL] [RETURNING JSON])` e
                // `JSON_ARRAYAGG(v [ORDER BY ...] [NULL|ABSENT ON NULL] [RETURNING JSON])`. Args: `k, v` / `v`, mais o
                // texto da cláusula de NULL quando escrita; o ORDER BY vai em `within_group`. RETURNING JSON é descartado.
                "JSON_OBJECTAGG" | "JSON_ARRAYAGG" => {
                    let mut args = vec![FunctionArg::Expr(self.parse_expr()?)];
                    if up == "JSON_OBJECTAGG" {
                        self.expect(&Token::Colon)?;
                        args.push(FunctionArg::Expr(self.parse_expr()?));
                    }
                    let mut within_group = Vec::new();
                    if up == "JSON_ARRAYAGG" && matches!(self.peek(), Token::Order) {
                        self.advance();
                        self.expect(&Token::By)?;
                        within_group = self.parse_order_by_list()?;
                    }
                    let absent = matches!(self.peek(), Token::Ident(s) if s.eq_ignore_ascii_case("absent"));
                    if (absent || matches!(self.peek(), Token::Null))
                        && matches!(self.peek_at(1), Token::On)
                        && matches!(self.peek_at(2), Token::Null)
                    {
                        self.advance();
                        self.advance();
                        self.advance();
                        let clause = if absent { "ABSENT ON NULL" } else { "NULL ON NULL" };
                        args.push(FunctionArg::Expr(Expr::Literal(Literal::String(clause.into()))));
                    }
                    if matches!(self.peek(), Token::Ident(s) if s.eq_ignore_ascii_case("returning")) {
                        self.advance();
                        self.expect(&Token::Json)?;
                    }
                    self.expect(&Token::RParen)?;
                    return Ok(Expr::Function {
                        name,
                        distinct: false,
                        args,
                        over: None,
                        within_group,
                    });
                }
                "JSON_OBJECT" | "JSON_ARRAY" => {
                    let args = self.parse_json_ctor_args(up == "JSON_OBJECT")?;
                    self.expect(&Token::RParen)?;
                    return Ok(Expr::Function {
                        name,
                        distinct: false,
                        args,
                        over: None,
                        within_group: Vec::new(),
                    });
                }
                _ => {}
            }
        }
        let mut distinct = false;
        let mut args = Vec::new();

        if !matches!(self.peek(), Token::RParen) {
            if matches!(self.peek(), Token::Distinct) {
                self.advance();
                distinct = true;
            } else if matches!(self.peek(), Token::All) && !matches!(self.peek_at(1), Token::RParen)
            {
                self.advance();
            }

            loop {
                if matches!(self.peek(), Token::Star) {
                    self.advance();
                    args.push(FunctionArg::Star);
                } else {
                    args.push(FunctionArg::Expr(self.parse_expr()?));
                }
                if matches!(self.peek(), Token::Comma) {
                    self.advance();
                } else {
                    break;
                }
            }
        }

        self.expect(&Token::RParen)?;

        // `WITHIN GROUP (ORDER BY ...)` (STRING_AGG, PERCENTILE_*)
        let mut within_group = Vec::new();
        if matches!(self.peek(), Token::Ident(s) if s.eq_ignore_ascii_case("within"))
            && matches!(self.peek_at(1), Token::Group)
        {
            self.advance();
            self.advance();
            self.expect(&Token::LParen)?;
            self.expect(&Token::Order)?;
            self.expect(&Token::By)?;
            within_group = self.parse_order_by_list()?;
            self.expect(&Token::RParen)?;
        }

        let over = if matches!(self.peek(), Token::Over) {
            self.advance();
            let w = self.parse_window_spec()?;
            // PAR: `NEXT_VALUE_FOR('seq') OVER (ORDER BY ..)` (preprocess_sql já reescreveu o NEXT VALUE FOR):
            // a janela é descartada, a função continua escalar.
            if name.parts.len() == 1 && name.name().eq_ignore_ascii_case("NEXT_VALUE_FOR") {
                None
            } else {
                Some(w)
            }
        } else {
            None
        };
        // "Use of DISTINCT is not allowed with the OVER clause." (erro 10759; a sintaxe analítica do PRODUCT só aceita ALL):
        // sem isto `PRODUCT(DISTINCT x) OVER ()` e `SUM(DISTINCT x) OVER ()` ignoravam o DISTINCT.
        if distinct && over.is_some() {
            return Err(cassql_core::CasError::Sql { number: 10759, message: "Use of DISTINCT is not allowed with the OVER clause.".into() });
        }

        Ok(Expr::Function {
            name,
            distinct,
            args,
            over,
            within_group,
        })
    }

    /// PAR: `OVER w` (janela nomeada: o `WINDOW w AS (...)` da mesma consulta é resolvido aqui).
    fn resolve_named_window(&mut self, name: &str, inside_paren: bool) -> CasResult<WindowSpec> {
        let Some(lp) = self.find_window_def(name, inside_paren) else {
            return Err(self.error(format!("window '{}' is not defined", name)));
        };
        self.enter()?;
        let save = self.pos;
        self.pos = lp;
        let r = self.parse_window_spec_paren(None);
        self.pos = save;
        self.leave();
        r
    }

    fn parse_window_spec(&mut self) -> CasResult<WindowSpec> {
        if let Token::Ident(n) = self.peek().clone() {
            self.advance();
            return self.resolve_named_window(&n, false);
        }
        self.parse_window_spec_paren(None)
    }

    fn parse_window_spec_paren(&mut self, _unused: Option<()>) -> CasResult<WindowSpec> {
        self.expect(&Token::LParen)?;
        let mut partition_by = Vec::new();
        let mut order_by = Vec::new();
        let mut frame = None;
        // PAR: `OVER (w ORDER BY ...)`: janela-base nomeada
        let base = if let Token::Ident(n) = self.peek().clone() {
            self.advance();
            Some(self.resolve_named_window(&n, true)?)
        } else {
            None
        };
        if let Some(b) = base {
            partition_by = b.partition_by;
            order_by = b.order_by;
            frame = b.frame;
        }

        if matches!(self.peek(), Token::Partition) {
            self.advance();
            self.expect(&Token::By)?;
            loop {
                partition_by.push(self.parse_expr()?);
                if matches!(self.peek(), Token::Comma) {
                    self.advance();
                } else {
                    break;
                }
            }
        }

        if matches!(self.peek(), Token::Order) {
            self.advance();
            self.expect(&Token::By)?;
            order_by = self.parse_order_by_list()?;
        }

        if matches!(self.peek(), Token::Rows | Token::Range) {
            let units = match self.advance() {
                Token::Rows => WindowFrameUnits::Rows,
                Token::Range => WindowFrameUnits::Range,
                _ => unreachable!(),
            };
            if matches!(self.peek(), Token::Between) {
                self.advance();
                let start = self.parse_window_frame_bound()?;
                self.expect(&Token::And)?;
                let end = self.parse_window_frame_bound()?;
                frame = Some(WindowFrame {
                    units,
                    start,
                    end: Some(end),
                });
            } else {
                let start = self.parse_window_frame_bound()?;
                frame = Some(WindowFrame {
                    units,
                    start,
                    end: None,
                });
            }
        }

        self.expect(&Token::RParen)?;
        Ok(WindowSpec {
            partition_by,
            order_by,
            frame,
        })
    }

    fn parse_window_frame_bound(&mut self) -> CasResult<WindowFrameBound> {
        if matches!(self.peek(), Token::Unbounded) {
            self.advance();
            match self.peek() {
                Token::Preceding => {
                    self.advance();
                    Ok(WindowFrameBound::UnboundedPreceding)
                }
                Token::Following => {
                    self.advance();
                    Ok(WindowFrameBound::UnboundedFollowing)
                }
                other => Err(self.error(format!(
                    "expected PRECEDING or FOLLOWING after UNBOUNDED, got {:?}",
                    other
                ))),
            }
        } else if matches!(self.peek(), Token::Current) {
            self.advance();
            self.expect(&Token::Row)?;
            Ok(WindowFrameBound::CurrentRow)
        } else {
            let expr = self.parse_bitwise_or()?;
            match self.peek() {
                Token::Preceding => {
                    self.advance();
                    Ok(WindowFrameBound::Preceding(Box::new(expr)))
                }
                Token::Following => {
                    self.advance();
                    Ok(WindowFrameBound::Following(Box::new(expr)))
                }
                other => Err(self.error(format!(
                    "expected PRECEDING or FOLLOWING in window frame bound, got {:?}",
                    other
                ))),
            }
        }
    }
}

fn decode_hex_literal(hex: &str) -> CasResult<Vec<u8>> {
    if hex.is_empty() {
        return Ok(Vec::new());
    }
    let padded = if hex.len() % 2 == 1 {
        format!("0{}", hex)
    } else {
        hex.to_string()
    };
    let mut bytes = Vec::with_capacity(padded.len() / 2);
    let chars: Vec<u8> = padded.bytes().collect();
    for pair in chars.as_chunks::<2>().0 {
        let hi = hex_nibble(pair[0]).ok_or_else(|| {
            cassql_core::CasError::Invalid(format!("invalid hex literal '0x{}'", hex))
        })?;
        let lo = hex_nibble(pair[1]).ok_or_else(|| {
            cassql_core::CasError::Invalid(format!("invalid hex literal '0x{}'", hex))
        })?;
        bytes.push((hi << 4) | lo);
    }
    Ok(bytes)
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}
