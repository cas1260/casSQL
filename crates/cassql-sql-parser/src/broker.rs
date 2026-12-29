//! Service Broker: CREATE, ALTER e DROP de MESSAGE TYPE, CONTRACT, QUEUE e SERVICE, e os
//! comandos de conversa (BEGIN DIALOG, SEND, RECEIVE, END CONVERSATION etc.).
//! As palavras novas não são reservadas: seguem valendo como nome de tabela, coluna e alias.

use super::*;

impl Parser {
    /// Depois de CREATE, ALTER ou DROP: o alvo é um objeto do Service Broker?
    pub(crate) fn is_broker_ddl(&self) -> bool {
        let is = |n: usize, w: &str| matches!(self.peek_at(n), Token::Ident(s) if s.eq_ignore_ascii_case(w));
        is(0, "queue") || is(0, "service") || is(0, "contract") || is(0, "route") || is(0, "endpoint")
            || (is(0, "message") && is(1, "type"))
            || (is(0, "remote") && is(1, "service") && is(2, "binding"))
            || (is(0, "event") && is(1, "notification"))
            || (is(0, "broker") && is(1, "priority"))
    }

    pub(crate) fn parse_broker_ddl(&mut self, verb: &str) -> CasResult<Statement> {
        let kind = Self::token_to_display_str(self.advance()).to_ascii_uppercase();
        let stmt = match (verb, kind.as_str()) {
            (_, "ROUTE") => self.parse_route(verb)?,
            (_, "ENDPOINT") => return self.parse_broker_endpoint(verb),
            (_, "REMOTE") => self.parse_remote_binding(verb)?,
            (_, "EVENT") => return Ok(self.broker_unsupported(&format!("{verb} EVENT NOTIFICATION"))),
            (_, "BROKER") => return Ok(self.broker_unsupported(&format!("{verb} BROKER PRIORITY"))),
            (_, "MESSAGE") => {
                self.advance(); // TYPE
                let name = self.expect_ident()?;
                if verb == "DROP" {
                    BrokerStmt::DropMessageType { name }
                } else {
                    let authorization = if verb == "CREATE" { self.parse_broker_authorization()? } else { None };
                    let mut validation = MessageValidation::NotValidated;
                    // No ALTER a cláusula é obrigatória.
                    if verb == "ALTER" || self.broker_is("validation") {
                        self.broker_expect("validation")?;
                        self.expect(&Token::Eq)?;
                        validation = if self.broker_eat("none") {
                            MessageValidation::NotValidated
                        } else if self.broker_eat("empty") {
                            MessageValidation::Empty
                        } else if self.broker_eat("well_formed_xml") {
                            MessageValidation::WellFormedXml
                        } else if self.broker_eat("valid_xml") {
                            return Ok(self.broker_unsupported("VALIDATION = VALID_XML WITH SCHEMA COLLECTION"));
                        } else {
                            return Err(self.error("expected NONE, EMPTY or WELL_FORMED_XML"));
                        };
                    }
                    if verb == "CREATE" {
                        BrokerStmt::CreateMessageType { name, authorization, validation }
                    } else {
                        BrokerStmt::AlterMessageType { name, validation }
                    }
                }
            }
            ("CREATE", "CONTRACT") => {
                let name = self.expect_ident()?;
                let authorization = self.parse_broker_authorization()?;
                self.expect(&Token::LParen)?;
                let mut messages = Vec::new();
                loop {
                    let message_type = self.expect_ident()?;
                    self.broker_expect("sent")?;
                    self.broker_expect("by")?;
                    let sent_by = if self.broker_eat("initiator") {
                        SentBy::Initiator
                    } else if self.broker_eat("target") {
                        SentBy::Target
                    } else {
                        self.broker_expect("any")?;
                        SentBy::Any
                    };
                    messages.push((message_type, sent_by));
                    if !self.consume_if(&Token::Comma) {
                        break;
                    }
                }
                self.expect(&Token::RParen)?;
                BrokerStmt::CreateContract { name, authorization, messages }
            }
            ("DROP", "CONTRACT") => BrokerStmt::DropContract { name: self.expect_ident()? },
            ("DROP", "QUEUE") => BrokerStmt::DropQueue { name: self.parse_object_name()? },
            (_, "QUEUE") => {
                let name = self.parse_object_name()?;
                if verb == "ALTER" {
                    for word in ["rebuild", "reorganize", "move"] {
                        if self.broker_is(word) {
                            return Ok(self.broker_unsupported(&format!("ALTER QUEUE {}", word.to_ascii_uppercase())));
                        }
                    }
                }
                let options = self.parse_queue_options(verb == "ALTER")?;
                if verb == "CREATE" {
                    BrokerStmt::CreateQueue { name, options }
                } else {
                    BrokerStmt::AlterQueue { name, options }
                }
            }
            ("CREATE", "SERVICE") => {
                let name = self.expect_ident()?;
                let authorization = self.parse_broker_authorization()?;
                self.expect(&Token::On)?;
                self.broker_expect("queue")?;
                let queue = self.parse_object_name()?;
                let mut contracts = Vec::new();
                if self.consume_if(&Token::LParen) {
                    loop {
                        contracts.push(self.expect_ident()?);
                        if !self.consume_if(&Token::Comma) {
                            break;
                        }
                    }
                    self.expect(&Token::RParen)?;
                }
                BrokerStmt::CreateService { name, authorization, queue, contracts }
            }
            ("ALTER", "SERVICE") => {
                let name = self.expect_ident()?;
                let queue = if self.consume_if(&Token::On) {
                    self.broker_expect("queue")?;
                    Some(self.parse_object_name()?)
                } else {
                    None
                };
                let mut changes = Vec::new();
                if self.consume_if(&Token::LParen) {
                    loop {
                        let add = self.broker_eat("add");
                        if !add {
                            self.broker_expect("drop")?;
                        }
                        self.broker_expect("contract")?;
                        let contract = self.expect_ident()?;
                        changes.push(if add {
                            ServiceContractChange::Add(contract)
                        } else {
                            ServiceContractChange::Drop(contract)
                        });
                        if !self.consume_if(&Token::Comma) {
                            break;
                        }
                    }
                    self.expect(&Token::RParen)?;
                }
                if queue.is_none() && changes.is_empty() {
                    return Err(self.error("expected ON QUEUE or (ADD | DROP CONTRACT)"));
                }
                BrokerStmt::AlterService { name, queue, changes }
            }
            ("DROP", "SERVICE") => BrokerStmt::DropService { name: self.expect_ident()? },
            _ => return Err(self.error(format!("unsupported {verb} target: {kind}"))),
        };
        Ok(Statement::Broker(stmt))
    }

    fn parse_route(&mut self, verb: &str) -> CasResult<BrokerStmt> {
        let name = self.expect_ident()?;
        let change = if verb == "DROP" { BrokerDdl::Drop } else {
            let authorization = if verb == "CREATE" { self.parse_broker_authorization()? } else { None };
            self.expect(&Token::With)?;
            let mut options = BrokerRouteOptions::default();
            loop {
                let option = self.expect_ident()?.to_ascii_uppercase();
                self.expect(&Token::Eq)?;
                match option.as_str() {
                    "SERVICE_NAME" if options.service_name.is_none() => options.service_name = Some(self.expect_string_lit()?),
                    "BROKER_INSTANCE" if options.broker_instance.is_none() => options.broker_instance = Some(self.expect_string_lit()?),
                    "ADDRESS" if options.address.is_none() => options.address = Some(self.expect_string_lit()?),
                    "MIRROR_ADDRESS" if options.mirror_address.is_none() => options.mirror_address = Some(self.expect_string_lit()?),
                    "LIFETIME" if options.lifetime.is_none() => options.lifetime = Some(self.expect_signed_i64()?),
                    _ => return Err(self.error(format!("invalid or repeated ROUTE option: {option}"))),
                }
                if !self.consume_if(&Token::Comma) { break; }
            }
            if verb == "CREATE" {
                if options.address.is_none() { return Err(self.error("CREATE ROUTE requires ADDRESS")); }
                BrokerDdl::Create { authorization, options }
            } else { BrokerDdl::Alter(options) }
        };
        Ok(BrokerStmt::Route { name, change })
    }

    fn parse_remote_binding(&mut self, verb: &str) -> CasResult<BrokerStmt> {
        self.broker_expect("service")?;
        self.broker_expect("binding")?;
        let name = self.expect_ident()?;
        let change = if verb == "DROP" { BrokerDdl::Drop } else {
            let mut options = BrokerBindingOptions::default();
            let authorization = if verb == "CREATE" {
                let owner = self.parse_broker_authorization()?;
                self.expect(&Token::To)?;
                self.broker_expect("service")?;
                options.service_name = Some(self.expect_string_lit()?);
                owner
            } else { None };
            self.expect(&Token::With)?;
            loop {
                if options.user.is_none() && self.broker_eat("user") {
                    self.expect(&Token::Eq)?;
                    options.user = Some(self.expect_ident()?);
                } else if options.anonymous.is_none() && self.broker_eat("anonymous") {
                    options.anonymous = Some(self.parse_broker_on_off()?);
                } else { return Err(self.error("expected USER or ANONYMOUS")); }
                if !self.consume_if(&Token::Comma) { break; }
            }
            if verb == "CREATE" {
                if options.user.is_none() { return Err(self.error("CREATE REMOTE SERVICE BINDING requires USER")); }
                BrokerDdl::Create { authorization, options }
            } else { BrokerDdl::Alter(options) }
        };
        Ok(BrokerStmt::RemoteBinding { name, change })
    }

    fn parse_broker_endpoint(&mut self, verb: &str) -> CasResult<Statement> {
        let name = self.expect_ident()?;
        if verb == "DROP" { return Ok(Statement::Broker(BrokerStmt::Endpoint { name, change: BrokerDdl::Drop })); }
        let authorization = if verb == "CREATE" { self.parse_broker_authorization()? } else { None };
        let mut options = BrokerEndpointOptions::default();
        if self.broker_eat("state") {
            self.expect(&Token::Eq)?;
            options.state = Some(if self.broker_eat("started") { BrokerEndpointState::Started }
                else if self.broker_eat("stopped") { BrokerEndpointState::Stopped }
                else { self.broker_expect("disabled")?; BrokerEndpointState::Disabled });
        }
        if self.consume_if(&Token::As) {
            self.broker_expect("tcp")?;
            self.expect(&Token::LParen)?;
            self.broker_expect("listener_port")?;
            self.expect(&Token::Eq)?;
            options.port = Some(u16::try_from(self.expect_signed_i64()?).ok().filter(|port| *port != 0)
                .ok_or_else(|| self.error("LISTENER_PORT fora de 1–65535"))?);
            if self.consume_if(&Token::Comma) {
                self.broker_expect("listener_ip")?;
                self.expect(&Token::Eq)?;
                self.expect(&Token::LParen)?;
                options.ip = Some(self.expect_string_lit()?);
                self.expect(&Token::RParen)?;
            }
            self.expect(&Token::RParen)?;
        }
        if self.consume_if(&Token::For) {
            if !self.broker_eat("service_broker") { return Ok(self.broker_unsupported("ENDPOINT fora de SERVICE_BROKER")); }
            self.expect(&Token::LParen)?;
            self.broker_expect("authentication")?;
            self.expect(&Token::Eq)?;
            if !self.broker_eat("certificate") { return Ok(self.broker_unsupported("ENDPOINT requer autenticação CERTIFICATE")); }
            options.certificate = Some(self.expect_ident()?);
            self.expect(&Token::Comma)?;
            self.broker_expect("encryption")?;
            self.expect(&Token::Eq)?;
            if !self.broker_eat("required") { return Ok(self.broker_unsupported("ENDPOINT exige ENCRYPTION = REQUIRED")); }
            if self.broker_eat("algorithm") { self.broker_expect("aes")?; }
            if self.consume_if(&Token::Comma) {
                self.broker_expect("message_forwarding")?;
                self.expect(&Token::Eq)?;
                if !self.broker_eat("disabled") { return Ok(self.broker_unsupported("MESSAGE_FORWARDING = ENABLED")); }
            }
            self.expect(&Token::RParen)?;
        }
        let change = if verb == "CREATE" {
            if options.port.is_none() || options.certificate.is_none() { return Ok(self.broker_unsupported("ENDPOINT requer TCP, SERVICE_BROKER e certificado")); }
            BrokerDdl::Create { authorization, options }
        } else { BrokerDdl::Alter(options) };
        Ok(Statement::Broker(BrokerStmt::Endpoint { name, change }))
    }

    fn word_at(&self, offset: usize, word: &str) -> bool {
        matches!(self.peek_at(offset), Token::Ident(s) if s.eq_ignore_ascii_case(word))
    }

    fn var_at(&self, offset: usize) -> bool {
        matches!(self.peek_at(offset), Token::Ident(s) if s.starts_with('@'))
    }

    /// Fim de um bloco `BEGIN`, `TRY` ou `CATCH`: `END CONVERSATION` é comando, não fecha bloco.
    pub(crate) fn at_block_end(&self) -> bool {
        match self.peek() {
            Token::Eof => true,
            Token::End => !self.word_at(1, "conversation"),
            _ => false,
        }
    }

    /// O que vem depois do BEGIN (em `n`) é `DIALOG` ou `CONVERSATION TIMER`, e não o começo de um bloco?
    pub(crate) fn is_broker_begin(&self, n: usize) -> bool {
        (self.word_at(n, "dialog")
            && (self.var_at(n + 1) || (self.word_at(n + 1, "conversation") && self.var_at(n + 2))))
            || (self.word_at(n, "conversation")
                && self.word_at(n + 1, "timer")
                && matches!(self.peek_at(n + 2), Token::LParen))
    }

    pub(crate) fn is_waitfor_broker(&self) -> bool {
        self.word_at(0, "waitfor")
            && matches!(self.peek_at(1), Token::LParen)
            && (self.word_at(2, "receive") || self.word_at(2, "get"))
    }

    /// As palavras não são reservadas: só viram comando no começo da instrução e com a continuação certa.
    pub(crate) fn is_broker_command(&self) -> bool {
        match self.peek() {
            Token::End => self.word_at(1, "conversation"),
            Token::Move => self.word_at(1, "conversation"),
            Token::Ident(_) => {
                (self.word_at(0, "send") && matches!(self.peek_at(1), Token::On) && self.word_at(2, "conversation"))
                    || (self.word_at(0, "receive")
                        // Depois destes vem outro comando: `receive` é uma procedure chamada sem EXEC.
                        && !matches!(
                            self.peek_at(1),
                            Token::Eof | Token::Semicolon | Token::Go | Token::Dot | Token::End | Token::Else
                                | Token::Select | Token::Insert | Token::Update | Token::Delete | Token::Exec
                                | Token::Execute | Token::Declare | Token::Set | Token::If | Token::While
                                | Token::Begin | Token::Return | Token::Print
                        ))
                    || (self.word_at(0, "get")
                        && self.word_at(1, "conversation")
                        && matches!(self.peek_at(2), Token::Group))
                    || self.is_waitfor_broker()
            }
            _ => false,
        }
    }

    /// Só chamar com `is_broker_command()` verdadeiro.
    pub(crate) fn parse_broker_command(&mut self) -> CasResult<Statement> {
        let stmt = if self.consume_if(&Token::End) {
            self.parse_end_conversation()?
        } else if self.consume_if(&Token::Move) {
            self.broker_expect("conversation")?;
            let handle = self.parse_expr()?;
            self.expect(&Token::To)?;
            BrokerStmt::MoveConversation { handle, group: self.parse_expr()? }
        } else if self.broker_eat("send") {
            self.parse_send()?
        } else if self.broker_eat("waitfor") {
            self.expect(&Token::LParen)?;
            let statement = Box::new(self.parse_receive_or_get()?);
            self.expect(&Token::RParen)?;
            let timeout = if matches!(self.peek(), Token::Comma) && self.word_at(1, "timeout") {
                self.advance();
                self.advance();
                Some(self.parse_expr()?)
            } else {
                None
            };
            BrokerStmt::WaitFor { statement, timeout }
        } else {
            self.parse_receive_or_get()?
        };
        Ok(Statement::Broker(stmt))
    }

    /// Depois de BEGIN, com `is_broker_begin()` verdadeiro.
    pub(crate) fn parse_broker_begin(&mut self) -> CasResult<Statement> {
        if !self.broker_eat("dialog") {
            self.broker_expect("conversation")?;
            self.broker_expect("timer")?;
            self.expect(&Token::LParen)?;
            let handle = self.parse_expr()?;
            self.expect(&Token::RParen)?;
            self.broker_expect("timeout")?;
            self.expect(&Token::Eq)?;
            let timeout = self.parse_expr()?;
            return Ok(Statement::Broker(BrokerStmt::BeginConversationTimer { handle, timeout }));
        }
        self.broker_eat("conversation");
        let handle = self.expect_var_name()?;
        self.broker_expect("from")?;
        self.broker_expect("service")?;
        let from_service = self.expect_ident()?;
        self.broker_expect("to")?;
        self.broker_expect("service")?;
        let to_service = self.parse_expr()?;
        let broker_instance = if self.consume_if(&Token::Comma) { Some(self.parse_expr()?) } else { None };
        let contract = if self.consume_if(&Token::On) {
            self.broker_expect("contract")?;
            Some(self.expect_ident()?)
        } else {
            None
        };
        let (mut related, mut lifetime, mut encryption) = (None, None, None);
        if self.consume_if(&Token::With) {
            loop {
                if related.is_none() && self.broker_eat("related_conversation") {
                    self.expect(&Token::Eq)?;
                    related = Some(RelatedConversation::Conversation(self.parse_expr()?));
                } else if related.is_none() && self.broker_eat("related_conversation_group") {
                    self.expect(&Token::Eq)?;
                    related = Some(RelatedConversation::Group(self.parse_expr()?));
                } else if lifetime.is_none() && self.broker_eat("lifetime") {
                    self.expect(&Token::Eq)?;
                    lifetime = Some(self.parse_expr()?);
                } else if encryption.is_none() && self.broker_eat("encryption") {
                    encryption = Some(self.parse_broker_on_off()?);
                } else {
                    return Err(self.error("unsupported BEGIN DIALOG option"));
                }
                // A vírgula entre as opções é opcional.
                let comma = self.consume_if(&Token::Comma);
                let more = ["related_conversation", "related_conversation_group", "lifetime", "encryption"]
                    .iter()
                    .any(|w| self.broker_is(w));
                if !comma && !more {
                    break;
                }
            }
        }
        Ok(Statement::Broker(BrokerStmt::BeginDialog {
            handle,
            from_service,
            to_service,
            broker_instance,
            contract,
            related,
            lifetime,
            encryption,
        }))
    }

    fn parse_end_conversation(&mut self) -> CasResult<BrokerStmt> {
        self.broker_expect("conversation")?;
        let handle = self.parse_expr()?;
        let end = if !self.consume_if(&Token::With) {
            ConversationEnd::Normal
        } else if self.broker_eat("cleanup") {
            ConversationEnd::Cleanup
        } else {
            self.broker_expect("error")?;
            self.expect(&Token::Eq)?;
            let code = self.parse_expr()?;
            self.broker_expect("description")?;
            self.expect(&Token::Eq)?;
            ConversationEnd::Error { code, description: self.parse_expr()? }
        };
        Ok(BrokerStmt::EndConversation { handle, end })
    }

    fn parse_send(&mut self) -> CasResult<BrokerStmt> {
        self.expect(&Token::On)?;
        self.broker_expect("conversation")?;
        let parenthesized = self.consume_if(&Token::LParen);
        let mut handles = Vec::new();
        loop {
            // Sem parênteses, `@h (corpo)` não pode ser lido como uma expressão só.
            handles.push(if parenthesized { self.parse_expr()? } else { self.parse_primary()? });
            if !self.consume_if(&Token::Comma) {
                break;
            }
        }
        if parenthesized {
            self.expect(&Token::RParen)?;
        }
        let message_type = if self.broker_eat("message") {
            self.broker_expect("type")?;
            Some(self.expect_ident()?)
        } else {
            None
        };
        let body = if matches!(self.peek(), Token::LParen) { Some(self.parse_expr()?) } else { None };
        Ok(BrokerStmt::Send { handles, message_type, body })
    }

    fn parse_receive_or_get(&mut self) -> CasResult<BrokerStmt> {
        if self.broker_eat("get") {
            self.broker_expect("conversation")?;
            self.expect(&Token::Group)?;
            let group = self.expect_var_name()?;
            self.expect(&Token::From)?;
            return Ok(BrokerStmt::GetConversationGroup { group, queue: self.parse_object_name()? });
        }
        self.broker_expect("receive")?;
        let top = if self.consume_if(&Token::Top) {
            self.expect(&Token::LParen)?;
            let count = self.parse_expr()?;
            self.expect(&Token::RParen)?;
            Some(count)
        } else {
            None
        };
        let mut columns = Vec::new();
        loop {
            columns.push(self.parse_select_item()?);
            if !self.consume_if(&Token::Comma) {
                break;
            }
        }
        self.expect(&Token::From)?;
        let queue = self.parse_object_name()?;
        let into = if self.consume_if(&Token::Into) { Some(self.expect_var_name()?) } else { None };
        let filter = if self.consume_if(&Token::Where) {
            let group = self.broker_eat("conversation_group_id");
            if !group {
                self.broker_expect("conversation_handle")?;
            }
            self.expect(&Token::Eq)?;
            let value = self.parse_bitwise_or()?;
            if matches!(self.peek(), Token::And | Token::Or | Token::Eq | Token::Is | Token::In | Token::Between | Token::Like) {
                return Err(self.error("RECEIVE WHERE accepts a single conversation handle or group condition"));
            }
            Some(if group { ReceiveFilter::Group(value) } else { ReceiveFilter::Conversation(value) })
        } else {
            None
        };
        Ok(BrokerStmt::Receive { top, columns, queue, into, filter })
    }

    pub(crate) fn broker_unsupported(&mut self, what: &str) -> Statement {
        // O token atual é sempre da parte recusada, mesmo que também inicie comando (ADD, DROP).
        let (mut depth, mut first) = (0usize, true);
        loop {
            match self.peek() {
                Token::Eof | Token::Go => break,
                Token::Semicolon if depth == 0 => break,
                Token::LParen => depth += 1,
                Token::RParen => depth = depth.saturating_sub(1),
                // `WITH ...`, `FOR CONVERSATION SET (...)` e `DROP FILE` são cláusulas, não outro comando.
                Token::With => {}
                Token::Set if matches!(self.peek_at(1), Token::LParen) => {}
                Token::Drop if matches!(self.peek_at(1), Token::File) => {}
                _ if !first && depth == 0 && (self.is_statement_terminator() || self.is_broker_command()) => break,
                _ => {}
            }
            self.advance();
            first = false;
        }
        Statement::Throw {
            error_number: Some(Expr::Literal(Literal::Int(40517))),
            message: Some(Expr::Literal(Literal::String(format!("{what} is not supported by casSQL.")))),
            state: Some(Expr::Literal(Literal::Int(1))),
        }
    }

    /// Palavra sem colchetes nem aspas, reservada ou não.
    pub(crate) fn broker_is(&self, word: &str) -> bool {
        match self.peek() {
            Token::Ident(s) => s.eq_ignore_ascii_case(word),
            t => t.keyword_str().is_some_and(|k| k.eq_ignore_ascii_case(word)),
        }
    }

    pub(crate) fn broker_eat(&mut self, word: &str) -> bool {
        let found = self.broker_is(word);
        if found {
            self.advance();
        }
        found
    }

    pub(crate) fn broker_expect(&mut self, word: &str) -> CasResult<()> {
        if self.broker_eat(word) {
            Ok(())
        } else {
            Err(self.error(format!("expected {}, got {:?}", word.to_ascii_uppercase(), self.peek())))
        }
    }

    pub(crate) fn parse_broker_authorization(&mut self) -> CasResult<Option<String>> {
        if self.broker_eat("authorization") {
            Ok(Some(self.expect_ident()?))
        } else {
            Ok(None)
        }
    }

    fn parse_broker_on_off(&mut self) -> CasResult<bool> {
        self.expect(&Token::Eq)?;
        if self.broker_eat("on") {
            Ok(true)
        } else {
            self.broker_expect("off")?;
            Ok(false)
        }
    }

    fn parse_queue_options(&mut self, alter: bool) -> CasResult<QueueOptions> {
        let mut options = QueueOptions::default();
        if self.consume_if(&Token::With) {
            loop {
                if self.broker_eat("status") {
                    options.status = Some(self.parse_broker_on_off()?);
                } else if self.broker_eat("retention") {
                    options.retention = Some(self.parse_broker_on_off()?);
                } else if self.broker_eat("activation") {
                    options.activation = Some(self.parse_queue_activation(alter)?);
                } else if self.broker_eat("poison_message_handling") {
                    self.expect(&Token::LParen)?;
                    if self.broker_eat("status") {
                        options.poison_message_handling = Some(self.parse_broker_on_off()?);
                    }
                    self.expect(&Token::RParen)?;
                } else {
                    return Err(self.error(format!("unsupported queue option: {:?}", self.peek())));
                }
                // A vírgula entre as opções é opcional.
                let comma = self.consume_if(&Token::Comma);
                let more = ["status", "retention", "activation", "poison_message_handling"].iter().any(|w| self.broker_is(w));
                if !comma && !more {
                    break;
                }
            }
        } else if alter {
            return Err(self.error("expected WITH in ALTER QUEUE"));
        }
        // ponytail: o filegroup é aceito e ignorado; guardar quando a fila puder ficar em outro arquivo.
        if self.consume_if(&Token::On) {
            self.expect_ident_any()?;
        }
        Ok(options)
    }

    fn parse_queue_activation(&mut self, alter: bool) -> CasResult<QueueActivation> {
        self.expect(&Token::LParen)?;
        if alter && self.broker_eat("drop") {
            self.expect(&Token::RParen)?;
            return Ok(QueueActivation::Drop);
        }
        let (mut status, mut procedure, mut max_queue_readers, mut execute_as) = (None, None, None, None);
        loop {
            if self.broker_eat("status") {
                status = Some(self.parse_broker_on_off()?);
            } else if self.broker_eat("procedure_name") {
                self.expect(&Token::Eq)?;
                procedure = Some(self.parse_object_name()?);
            } else if self.broker_eat("max_queue_readers") {
                self.expect(&Token::Eq)?;
                let readers = self.expect_usize()?;
                if readers > 32767 {
                    return Err(self.error("MAX_QUEUE_READERS must be between 0 and 32767"));
                }
                max_queue_readers = Some(readers as u16);
            } else if self.broker_eat("execute") || self.broker_eat("exec") {
                self.expect(&Token::As)?;
                execute_as = Some(if self.broker_eat("self") {
                    QueueExecuteAs::SelfPrincipal
                } else if self.broker_eat("owner") {
                    QueueExecuteAs::Owner
                } else {
                    QueueExecuteAs::User(self.expect_string_lit()?)
                });
            } else {
                return Err(self.error(format!("unsupported ACTIVATION option: {:?}", self.peek())));
            }
            if !self.consume_if(&Token::Comma) {
                break;
            }
        }
        self.expect(&Token::RParen)?;
        if !alter && (procedure.is_none() || max_queue_readers.is_none() || execute_as.is_none()) {
            return Err(self.error("ACTIVATION requires PROCEDURE_NAME, MAX_QUEUE_READERS and EXECUTE AS"));
        }
        Ok(QueueActivation::Set { status, procedure, max_queue_readers, execute_as })
    }
}
