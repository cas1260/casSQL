use super::*;

impl Parser {
    pub(super) fn is_query_store_option(&self) -> bool {
        matches!(self.peek(), Token::Ident(word) if word.eq_ignore_ascii_case("query_store"))
    }

    /// Depois de `QUERY_STORE`: `= ON [(opções)]`, `= OFF [(FORCED)]`, `(opções)` ou `CLEAR [ALL]`.
    pub(super) fn parse_query_store(&mut self) -> CasResult<QueryStoreChange> {
        let mut change = QueryStoreChange::default();
        if self.consume_if(&Token::Eq) {
            let on = self.query_store_word(&[("on", true), ("off", false)])?;
            change.enabled = Some(on);
            if matches!(self.peek(), Token::LParen) {
                if on { return self.parse_query_store_options(change); }
                self.advance();
                self.query_store_word(&[("forced", ())])?;
                self.expect(&Token::RParen)?;
            }
        } else if matches!(self.peek(), Token::LParen) {
            return self.parse_query_store_options(change);
        } else {
            self.query_store_word(&[("clear", ())])?;
            change.clear = true;
            self.consume_if(&Token::All);
            if self.consume_if(&Token::LParen) { return Err(self.query_store_syntax()); }
        }
        Ok(change)
    }

    fn parse_query_store_options(&mut self, mut change: QueryStoreChange) -> CasResult<QueryStoreChange> {
        self.expect(&Token::LParen)?;
        let mut seen = Vec::new();
        loop {
            let start = self.pos;
            // O segundo valor é o nome que a mensagem de opção repetida cita.
            let label = self.query_store_word(&[("operation_mode", "'DESIRED_STATE' or 'OPERATION_MODE'"),
                ("data_flush_interval_seconds", "'FLUSH_INTERVAL_SECONDS' or 'DATA_FLUSH_INTERVAL_SECONDS'"),
                ("interval_length_minutes", "'INTERVAL_LENGTH_MINUTES'"), ("max_storage_size_mb", "'MAX_STORAGE_SIZE_MB'"),
                ("max_plans_per_query", "'MAX_PLANS_PER_QUERY'"), ("query_capture_mode", "'QUERY_CAPTURE_MODE'"),
                ("size_based_cleanup_mode", "'SIZE_BASED_CLEANUP_MODE'"), ("wait_stats_capture_mode", "'WAIT_STATS_CAPTURE_MODE'"),
                ("cleanup_policy", "'QUERY_STORE CLEANUP_POLICY'"), ("query_capture_policy", "'query_capture_policy'")])?;
            self.query_store_once(&mut seen, label, "QUERY_STORE option")?;
            self.expect(&Token::Eq)?;
            match label {
                "'DESIRED_STATE' or 'OPERATION_MODE'" => {
                    let modes = [("read_only", true), ("read_write", false)];
                    // O SQL Server aponta o nome da opção, e não o valor desconhecido.
                    if matches!(self.peek(), Token::Ident(word) if !modes.iter().any(|(mode, _)| word.eq_ignore_ascii_case(mode))) { self.pos = start; }
                    change.read_only = Some(self.query_store_word(&modes)?);
                }
                "'FLUSH_INTERVAL_SECONDS' or 'DATA_FLUSH_INTERVAL_SECONDS'" => {
                    let seconds = self.query_store_number()?;
                    if seconds < 60 { return Err(self.query_store_error(153, "Invalid usage of the option flush_interval_seconds in the ALTER DATABASE statement.")); }
                    change.flush_interval_seconds = Some(seconds);
                }
                "'INTERVAL_LENGTH_MINUTES'" => {
                    let minutes = self.query_store_number()?;
                    if ![1, 5, 10, 15, 30, 60, 1440].contains(&minutes) {
                        return Err(self.query_store_error(153, "Invalid usage of the option interval_length_minutes in the ALTER DATABASE statement."));
                    }
                    change.interval_length_minutes = Some(minutes);
                }
                "'MAX_STORAGE_SIZE_MB'" => change.max_storage_size_mb = Some(self.query_store_number()?),
                "'MAX_PLANS_PER_QUERY'" => change.max_plans_per_query = Some(self.query_store_number()?),
                "'QUERY_CAPTURE_MODE'" => change.capture_mode = Some(self.query_store_word(&[("all", 1), ("auto", 2), ("none", 3), ("custom", 4)])?),
                "'SIZE_BASED_CLEANUP_MODE'" => change.size_based_cleanup = Some(self.query_store_word(&[("auto", true), ("off", false)])?),
                "'WAIT_STATS_CAPTURE_MODE'" => change.wait_stats = Some(self.query_store_word(&[("on", true), ("off", false)])?),
                "'QUERY_STORE CLEANUP_POLICY'" => {
                    self.expect(&Token::LParen)?;
                    let mut seen = Vec::new();
                    loop {
                        let name = self.query_store_word(&[("stale_query_threshold_days", "'STALE_QUERY_THRESHOLD_DAYS'")])?;
                        self.query_store_once(&mut seen, name, "QUERY_STORE CLEANUP_POLICY option")?;
                        self.expect(&Token::Eq)?;
                        change.stale_query_threshold_days = Some(self.query_store_number()?);
                        if !self.consume_if(&Token::Comma) { break; }
                    }
                    self.expect(&Token::RParen)?;
                }
                _ => self.parse_query_capture_policy(&mut change)?,
            }
            if !self.consume_if(&Token::Comma) { break; }
        }
        self.expect(&Token::RParen)?;
        Ok(change)
    }

    fn parse_query_capture_policy(&mut self, change: &mut QueryStoreChange) -> CasResult<()> {
        self.expect(&Token::LParen)?;
        let mut seen = Vec::new();
        loop {
            let name = self.query_store_word(&["stale_capture_policy_threshold", "execution_count", "total_compile_cpu_time_ms", "total_execution_cpu_time_ms"]
                .map(|name| (name, name)))?;
            self.query_store_once(&mut seen, name, "query_capture_policy option")?;
            self.expect(&Token::Eq)?;
            let value = self.query_store_number()?;
            if name == "stale_capture_policy_threshold" {
                let hours = i64::from(value) * self.query_store_word(&[("hour", 1), ("hours", 1), ("day", 24), ("days", 24)])?;
                if !(1..=168).contains(&hours) {
                    return Err(self.query_store_error(12453, "Invalid value provided for query_capture_policy option stale_capture_policy_threshold. \
                        The value must be between 1 hour and 7 days."));
                }
                change.policy_stale_hours = Some(hours as i32);
            } else {
                if value == 0 {
                    return Err(self.query_store_error(12452, format!("The value 0 is not valid for query_capture_policy option {name}. \
                        The value must be between 1 and 2147483647.")));
                }
                match name {
                    "execution_count" => change.policy_execution_count = Some(value),
                    "total_compile_cpu_time_ms" => change.policy_compile_cpu_ms = Some(value),
                    _ => change.policy_execution_cpu_ms = Some(value),
                }
            }
            if !self.consume_if(&Token::Comma) { break; }
        }
        self.expect(&Token::RParen).map(|_| ())
    }

    fn query_store_once(&self, seen: &mut Vec<&'static str>, name: &'static str, kind: &str) -> CasResult<()> {
        if seen.contains(&name) {
            let name = if kind.starts_with("query_capture") { format!("'{name}'") } else { name.to_owned() };
            return Err(self.query_store_error(12401, format!("The {kind} {name} was specified more than once. Each option can be specified only once.")));
        }
        seen.push(name);
        Ok(())
    }

    fn query_store_word<T: Copy>(&mut self, words: &[(&str, T)]) -> CasResult<T> {
        let found = match self.peek() {
            Token::StringLit(_) | Token::NStringLit(_) | Token::QuotedIdent(_) => None,
            token => {
                let text = Self::token_to_display_str(token.clone());
                words.iter().find(|(word, _)| text.eq_ignore_ascii_case(word)).map(|(_, value)| *value)
            }
        };
        let value = found.ok_or_else(|| self.query_store_syntax())?;
        self.advance();
        Ok(value)
    }

    fn query_store_number(&mut self) -> CasResult<i32> {
        let value = match self.peek() { Token::Number(text) => text.parse().ok(), _ => None };
        let value = value.ok_or_else(|| self.query_store_syntax())?;
        self.advance();
        Ok(value)
    }

    fn query_store_syntax(&self) -> CasError {
        match self.error("opção do QUERY_STORE") {
            CasError::Sql { number: 102, message } if matches!(self.peek(), Token::On | Token::Off) =>
                CasError::Sql { number: 156, message: message.replacen("near '", "near the keyword '", 1) },
            error => error,
        }
    }

    pub(super) fn query_store_error(&self, number: i32, message: impl Into<String>) -> CasError {
        cassql_sql_lexer::set_error_line(self.toks.get(self.pos).map_or(1, |tok| tok.span.line.max(1)));
        CasError::Sql { number, message: message.into() }
    }
}
