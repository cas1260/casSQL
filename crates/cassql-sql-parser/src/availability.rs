use super::{Parser, Statement};
use cassql_core::{CasError, CasResult};
use cassql_sql_lexer::Token;

#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    Create { options: Vec<OptionValue>, databases: Vec<String>, replicas: Vec<Replica>, listener: Option<Listener> },
    Set(Vec<OptionValue>),
    Databases { add: bool, names: Vec<String> },
    Replicas { add: bool, replicas: Vec<Replica> },
    RemoveReplicas(Vec<String>),
    AddListener(Listener),
    ListenerPort(String, u16),
    ListenerAddIp(String, Address),
    RemoveListener(String),
    RestartListener(String),
    Join(Vec<OptionValue>),
    GrantCreateDatabase { grant: bool },
    Failover,
    ForcedFailover,
    Offline,
    Drop,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Word(String),
    Text(String),
    Number(i64),
    Options(Vec<OptionValue>),
    Routes(Vec<Vec<String>>),
}

pub type OptionValue = (String, Value);
pub type Address = (String, Option<String>);

#[derive(Debug, Clone, PartialEq)]
pub struct Replica {
    pub name: String,
    pub options: Vec<OptionValue>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Listener {
    pub name: String,
    pub addresses: Vec<Address>,
    pub dhcp: bool,
    pub port: Option<u16>,
}

impl Parser {
    pub(super) fn is_availability_word(&self, offset: usize, word: &str) -> bool {
        match self.peek_at(offset) {
            Token::Ident(name) => name.eq_ignore_ascii_case(word),
            token => token.keyword_str().is_some_and(|name| name.eq_ignore_ascii_case(word)),
        }
    }

    fn take_ag_word(&mut self, word: &str) -> bool {
        if !self.is_availability_word(0, word) { return false; }
        self.advance();
        true
    }

    fn expect_ag_word(&mut self, word: &str) -> CasResult<()> {
        if self.take_ag_word(word) { Ok(()) } else { Err(self.error(format!("expected {word}"))) }
    }

    pub(super) fn reject_availability_command<T>(&self) -> CasResult<T> {
        Self::availability_unavailable(self.availability_line())
    }

    fn availability_unavailable<T>(line: usize) -> CasResult<T> {
        cassql_sql_lexer::set_error_line(line);
        Err(CasError::Sql { number: 40510, message: "O casSQL não aceita este comando de grupos de disponibilidade: o grupo segue o cluster Raft.".into() })
    }

    pub(super) fn parse_create_availability_group(&mut self) -> CasResult<Statement> {
        let command = self.availability_create()?;
        self.finish_availability_command(command)
    }

    pub(super) fn parse_alter_availability_group(&mut self) -> CasResult<Statement> {
        let command = self.availability_alter()?;
        self.finish_availability_command(command)
    }

    pub(super) fn parse_drop_availability_group(&mut self) -> CasResult<Statement> {
        let command = (self.availability_name()?, Action::Drop);
        self.finish_availability_command(command)
    }

    fn availability_line(&self) -> usize {
        self.toks.get(self.pos).map_or(1, |token| token.span.line.max(1))
    }

    fn finish_availability_command(&self, (name, action): (String, Action)) -> CasResult<Statement> {
        if !self.is_statement_terminator() { return Err(self.error("fim do comando de grupo de disponibilidade")); }
        Ok(Statement::AvailabilityGroup { name, action: Box::new(action) })
    }

    fn availability_name(&mut self) -> CasResult<String> {
        self.expect_ag_word("availability")?;
        self.expect(&Token::Group)?;
        self.expect_ident()
    }

    fn availability_create(&mut self) -> CasResult<(String, Action)> {
        let name = self.availability_name()?;
        let options = if self.consume_if(&Token::With) { self.availability_options(true)? } else { Vec::new() };
        self.expect(&Token::For)?;
        let databases = if self.consume_if(&Token::Database) { self.availability_list(Self::expect_ident)? } else { Vec::new() };
        self.expect_ag_word("replica")?;
        self.expect(&Token::On)?;
        let replicas = self.availability_list(Self::availability_replica)?;
        let listener = if self.take_ag_word("listener") { Some(self.availability_listener()?) } else { None };
        Ok((name, Action::Create { options, databases, replicas, listener }))
    }

    fn availability_alter(&mut self) -> CasResult<(String, Action)> {
        let name = self.availability_name()?;
        let action = match self.expect_ident_any()?.to_ascii_uppercase().as_str() {
            "SET" => Action::Set(self.availability_options(true)?),
            "JOIN" => {
                if self.is_availability_word(0, "availability") { return self.reject_availability_command(); }
                Action::Join(if self.consume_if(&Token::With) { self.availability_options(true)? } else { Vec::new() })
            }
            operation @ ("GRANT" | "DENY") => {
                self.expect(&Token::Create)?;
                self.expect_ag_word("any")?;
                self.expect(&Token::Database)?;
                Action::GrantCreateDatabase { grant: operation == "GRANT" }
            }
            "FAILOVER" => Action::Failover,
            "FORCE_FAILOVER_ALLOW_DATA_LOSS" => Action::ForcedFailover,
            "OFFLINE" => Action::Offline,
            "RESTART" => {
                self.expect_ag_word("listener")?;
                Action::RestartListener(self.expect_string_lit()?)
            }
            operation @ ("ADD" | "MODIFY" | "REMOVE") => self.availability_change(operation)?,
            _ => return Err(self.error("ação do grupo de disponibilidade")),
        };
        Ok((name, action))
    }

    fn availability_change(&mut self, operation: &str) -> CasResult<Action> {
        let add = operation == "ADD";
        let remove = operation == "REMOVE";
        if (add || remove) && self.consume_if(&Token::Database) {
            return Ok(Action::Databases { add, names: self.availability_list(Self::expect_ident)? });
        }
        if self.take_ag_word("listener") {
            if add { return Ok(Action::AddListener(self.availability_listener()?)); }
            let name = self.expect_string_lit()?;
            if remove { return Ok(Action::RemoveListener(name)); }
            self.expect(&Token::LParen)?;
            let action = if self.take_ag_word("add") {
                self.expect_ag_word("ip")?;
                Action::ListenerAddIp(name, self.availability_address()?)
            } else {
                Action::ListenerPort(name, self.availability_port()?)
            };
            self.expect(&Token::RParen)?;
            return Ok(action);
        }
        self.expect_ag_word("replica")?;
        self.expect(&Token::On)?;
        if remove { return Ok(Action::RemoveReplicas(self.availability_list(Self::expect_string_lit)?)); }
        Ok(Action::Replicas { add, replicas: self.availability_list(Self::availability_replica)? })
    }

    fn availability_list<T>(&mut self, parse: fn(&mut Self) -> CasResult<T>) -> CasResult<Vec<T>> {
        let mut values = vec![parse(self)?];
        while self.consume_if(&Token::Comma) { values.push(parse(self)?); }
        Ok(values)
    }

    fn availability_replica(&mut self) -> CasResult<Replica> {
        let name = self.expect_string_lit()?;
        self.expect(&Token::With)?;
        Ok(Replica { name, options: self.availability_options(true)? })
    }

    fn availability_options(&mut self, allow_role: bool) -> CasResult<Vec<OptionValue>> {
        self.expect(&Token::LParen)?;
        let mut options = Vec::new();
        loop {
            let name = self.expect_ident_any()?.to_ascii_uppercase();
            let value = if allow_role && matches!(name.as_str(), "PRIMARY_ROLE" | "SECONDARY_ROLE") {
                Value::Options(self.availability_options(false)?)
            } else {
                self.expect(&Token::Eq)?;
                match self.peek() {
                    Token::StringLit(_) | Token::NStringLit(_) => Value::Text(self.expect_string_lit()?),
                    Token::Number(_) | Token::Minus | Token::Plus => Value::Number(self.expect_signed_i64()?),
                    Token::LParen if name == "READ_ONLY_ROUTING_LIST" => {
                        self.advance();
                        let routes = self.availability_list(Self::availability_route)?;
                        self.expect(&Token::RParen)?;
                        Value::Routes(routes)
                    }
                    _ => Value::Word(self.expect_ident_any()?),
                }
            };
            options.push((name, value));
            if !self.consume_if(&Token::Comma) { break; }
        }
        self.expect(&Token::RParen)?;
        Ok(options)
    }

    fn availability_route(&mut self) -> CasResult<Vec<String>> {
        if !self.consume_if(&Token::LParen) { return Ok(vec![self.expect_string_lit()?]); }
        let names = self.availability_list(Self::expect_string_lit)?;
        self.expect(&Token::RParen)?;
        Ok(names)
    }

    fn availability_address(&mut self) -> CasResult<Address> {
        self.expect(&Token::LParen)?;
        let ip = self.expect_string_lit()?;
        let mask = self.consume_if(&Token::Comma).then(|| self.expect_string_lit()).transpose()?;
        self.expect(&Token::RParen)?;
        Ok((ip, mask))
    }

    fn availability_port(&mut self) -> CasResult<u16> {
        self.expect_ag_word("port")?;
        self.expect(&Token::Eq)?;
        u16::try_from(self.expect_signed_i64()?).ok().filter(|&port| port != 0)
            .ok_or_else(|| self.error("porta do listener deve estar entre 1 e 65535"))
    }

    fn availability_listener(&mut self) -> CasResult<Listener> {
        let name = self.expect_string_lit()?;
        self.expect(&Token::LParen)?;
        self.expect(&Token::With)?;
        let dhcp = self.take_ag_word("dhcp");
        let addresses = if dhcp {
            if self.take_ag_word("on") { vec![self.availability_address()?] } else { Vec::new() }
        } else {
            self.expect_ag_word("ip")?;
            self.expect(&Token::LParen)?;
            let addresses = self.availability_list(Self::availability_address)?;
            self.expect(&Token::RParen)?;
            addresses
        };
        let port = self.consume_if(&Token::Comma).then(|| self.availability_port()).transpose()?;
        self.expect(&Token::RParen)?;
        Ok(Listener { name, addresses, dhcp, port })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn availability_ast_separa_replicas_rotas_e_ips() {
        let input = "AVAILABILITY GROUP [meu ag] WITH (CLUSTER_TYPE = EXTERNAL) FOR DATABASE [loja] REPLICA ON \
            N'no''1' WITH (PRIMARY_ROLE (READ_ONLY_ROUTING_LIST = ((N'no2', N'no3'), N'no4'))) \
            LISTENER N'ag' (WITH IP ((N'10.0.0.1', N'255.255.255.0'), (N'::1')), PORT = 1435); SELECT 1";
        let mut parser = Parser::new(cassql_sql_lexer::tokenize(input).unwrap());
        let (name, Action::Create { options, databases, replicas, listener }) = parser.availability_create().unwrap() else { panic!("CREATE esperado"); };
        assert_eq!(name, "meu ag");
        assert_eq!(options, [("CLUSTER_TYPE".into(), Value::Word("EXTERNAL".into()))]);
        assert_eq!(databases, ["loja"]);
        assert_eq!(replicas, [Replica { name: "no'1".into(), options: vec![("PRIMARY_ROLE".into(), Value::Options(vec![
            ("READ_ONLY_ROUTING_LIST".into(), Value::Routes(vec![vec!["no2".into(), "no3".into()], vec!["no4".into()]])),
        ]))] }]);
        assert_eq!(listener, Some(Listener { name: "ag".into(), addresses: vec![
            ("10.0.0.1".into(), Some("255.255.255.0".into())), ("::1".into(), None),
        ], dhcp: false, port: Some(1435) }));
        assert!(matches!(parser.peek(), Token::Semicolon));
    }

    #[test]
    fn availability_devolve_ast_e_recusa_so_o_que_nao_existe() {
        for sql in [
            "CREATE AVAILABILITY GROUP ag FOR REPLICA ON N'no1' WITH (AVAILABILITY_MODE = SYNCHRONOUS_COMMIT)",
            "ALTER AVAILABILITY GROUP ag SET (HEALTH_CHECK_TIMEOUT = 30000)",
            "ALTER AVAILABILITY GROUP ag ADD DATABASE a, b",
            "ALTER AVAILABILITY GROUP ag REMOVE DATABASE b",
            "ALTER AVAILABILITY GROUP ag ADD REPLICA ON 'no' WITH (FAILOVER_MODE = AUTOMATIC)",
            "ALTER AVAILABILITY GROUP ag MODIFY REPLICA ON 'no' WITH (SECONDARY_ROLE (ALLOW_CONNECTIONS = READ_ONLY))",
            "ALTER AVAILABILITY GROUP ag REMOVE REPLICA ON 'no'",
            "ALTER AVAILABILITY GROUP ag ADD LISTENER 'l' (WITH DHCP ON ('10.0.0.0','255.255.255.0'), PORT=1500)",
            "ALTER AVAILABILITY GROUP ag MODIFY LISTENER 'l' (ADD IP ('::1'))",
            "ALTER AVAILABILITY GROUP ag MODIFY LISTENER 'l' (PORT = 1500)",
            "ALTER AVAILABILITY GROUP ag RESTART LISTENER 'l'",
            "ALTER AVAILABILITY GROUP ag REMOVE LISTENER 'l'",
            "ALTER AVAILABILITY GROUP ag JOIN",
            "ALTER AVAILABILITY GROUP ag JOIN WITH (CLUSTER_TYPE = EXTERNAL)",
            "ALTER AVAILABILITY GROUP ag FAILOVER",
            "ALTER AVAILABILITY GROUP ag FORCE_FAILOVER_ALLOW_DATA_LOSS",
            "ALTER AVAILABILITY GROUP ag OFFLINE",
            "ALTER AVAILABILITY GROUP ag GRANT CREATE ANY DATABASE",
            "DROP AVAILABILITY GROUP [ag]",
        ] {
            let batch = super::super::parse_sql(&format!("SELECT 1;\n{sql};\nSELECT 2")).unwrap();
            assert!(matches!(batch.as_slice(), [_, Statement::AvailabilityGroup { name, .. }, _] if name == "ag"), "{sql}: {batch:?}");
        }
        for sql in [
            "ALTER AVAILABILITY GROUP ag JOIN AVAILABILITY GROUP ON 'dist' WITH (LISTENER_URL = 'l')",
            "ALTER AUTHORIZATION ON AVAILABILITY GROUP::ag TO sa",
            "ALTER SERVER CONFIGURATION SET HADR CLUSTER CONTEXT = LOCAL",
            "ALTER DATABASE [loja] SET HADR AVAILABILITY GROUP = [ag]",
        ] {
            let batch = format!("SELECT 1;\n{sql};\nSELECT 2");
            assert!(matches!(super::super::parse_sql(&batch), Err(CasError::Sql { number: 40510, message })
                if message.contains("grupos de disponibilidade")), "{sql}");
        }
    }

    #[test]
    fn availability_sintaxe_invalida_nao_vira_recusa_de_capacidade() {
        for sql in [
            "CREATE AVAILABILITY GROUP ag",
            "ALTER AVAILABILITY GROUP ag",
            "ALTER AVAILABILITY GROUP ag ADD LISTENER 'l' (WITH IP (('::1')), PORT=0)",
            "ALTER AVAILABILITY GROUP ag MODIFY LISTENER 'l' (PORT=65536)",
            "ALTER AVAILABILITY GROUP ag MODIFY DATABASE d",
            "ALTER AVAILABILITY GROUP ag SET (PRIMARY_ROLE (SECONDARY_ROLE (X=1)))",
            "ALTER AVAILABILITY GROUP ag JOIN WITH ()",
            "DROP AVAILABILITY GROUP ag lixo",
            "DROP AVAILABILITY GROUP",
        ] {
            assert!(matches!(super::super::parse_sql(sql), Err(CasError::Sql { number: 102 | 156, .. })), "{sql}");
        }
    }
}
