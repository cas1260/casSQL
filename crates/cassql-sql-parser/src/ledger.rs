//! Tabelas Ledger (SQL Server 2022): só a sintaxe.

use super::*;

impl Parser {
    /// Procura `LEDGER` e `SYSTEM_VERSIONING` no primeiro nível do `WITH (...)` em [start, end).
    pub(crate) fn scan_table_ledger(&mut self, start: usize, end: usize) -> CasResult<()> {
        let mut depth = 0usize;
        let mut versioning = None;
        let mut history_table = None;
        for i in start..end {
            match &self.toks[i].token {
                Token::LParen => depth += 1,
                Token::RParen => depth = depth.saturating_sub(1),
                Token::Ident(s) if depth == 1 && s.eq_ignore_ascii_case("ledger") => {
                    self.pos = i;
                    self.ledger = self.parse_ledger_option()?;
                }
                Token::Ident(s) if depth == 1 && s.eq_ignore_ascii_case("system_versioning") => {
                    self.pos = i + 1;
                    if self.consume_if(&Token::Eq) {
                        let on = self.parse_on_off()?;
                        versioning = Some(on);
                        if on && self.consume_if(&Token::LParen) && self.broker_eat("history_table") {
                            self.expect(&Token::Eq)?;
                            history_table = Some(self.parse_object_name()?);
                        }
                    }
                }
                _ => {}
            }
        }
        self.pos = end;
        if let Some(ledger) = &mut self.ledger {
            ledger.system_versioning = versioning;
            ledger.history_table = history_table;
        }
        Ok(())
    }

    /// `LEDGER = ON [(...)] | OFF`, a partir da palavra `LEDGER`.
    pub(crate) fn parse_ledger_option(&mut self) -> CasResult<Option<LedgerOptions>> {
        self.broker_expect("ledger")?;
        self.expect(&Token::Eq)?;
        if !self.parse_on_off()? {
            return Ok(Some(LedgerOptions { disabled: true, ..Default::default() }));
        }
        let mut options = LedgerOptions::default();
        if self.consume_if(&Token::LParen) {
            loop {
                if self.broker_eat("append_only") {
                    self.expect(&Token::Eq)?;
                    options.append_only = self.parse_on_off()?;
                } else {
                    self.broker_expect("ledger_view")?;
                    self.expect(&Token::Eq)?;
                    options.view = Some(self.parse_ledger_view()?);
                }
                if !self.consume_if(&Token::Comma) {
                    break;
                }
            }
            self.expect(&Token::RParen)?;
        }
        Ok(Some(options))
    }

    /// O que vem depois de `GENERATED ALWAYS AS` numa coluna de tabela ledger.
    pub(crate) fn parse_ledger_generated(&mut self) -> CasResult<LedgerGenerated> {
        let kind = if self.broker_eat("transaction_id") {
            LedgerGeneratedKind::TransactionId
        } else {
            self.broker_expect("sequence_number")?;
            LedgerGeneratedKind::SequenceNumber
        };
        let end = self.broker_eat("end");
        if !end {
            self.broker_expect("start")?;
        }
        Ok(LedgerGenerated { kind, end, hidden: self.broker_eat("hidden") })
    }

    /// Há `LEDGER =` entre `start` e a posição atual?
    pub(crate) fn sets_ledger(&self, start: usize) -> bool {
        self.toks[start..self.pos].windows(2).any(|pair| {
            matches!(&pair[0].token, Token::Ident(s) if s.eq_ignore_ascii_case("ledger")) && matches!(pair[1].token, Token::Eq)
        })
    }

    fn parse_ledger_view(&mut self) -> CasResult<LedgerView> {
        let mut view = LedgerView {
            name: self.parse_object_name()?,
            transaction_id_column: None,
            sequence_number_column: None,
            operation_type_column: None,
            operation_type_desc_column: None,
        };
        if self.consume_if(&Token::LParen) {
            loop {
                let slot = if self.broker_eat("transaction_id_column_name") {
                    &mut view.transaction_id_column
                } else if self.broker_eat("sequence_number_column_name") {
                    &mut view.sequence_number_column
                } else if self.broker_eat("operation_type_column_name") {
                    &mut view.operation_type_column
                } else {
                    self.broker_expect("operation_type_desc_column_name")?;
                    &mut view.operation_type_desc_column
                };
                self.expect(&Token::Eq)?;
                *slot = Some(self.expect_ident()?);
                if !self.consume_if(&Token::Comma) {
                    break;
                }
            }
            self.expect(&Token::RParen)?;
        }
        Ok(view)
    }
}
