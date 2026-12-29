use super::*;

impl Parser {
    pub(crate) fn parse_external_name(&mut self) -> CasResult<Option<ExternalName>> {
        if !self.broker_is("external") || !matches!(self.peek_at(1), Token::Name) {
            return Ok(None);
        }
        let assembly = self.parse_clr_assembly_name()?;
        self.expect(&Token::Dot)?;
        let class = self.expect_ident_any()?;
        self.expect(&Token::Dot)?;
        let method = self.expect_ident_any()?;
        Ok(Some(ExternalName { assembly, class, method }))
    }

    pub(crate) fn parse_clr_table_return(&mut self) -> CasResult<FunctionReturn> {
        self.expect(&Token::LParen)?;
        let mut columns = Vec::new();
        loop {
            columns.push((self.expect_ident()?, self.parse_data_type()?));
            if !self.consume_if(&Token::Comma) {
                break;
            }
        }
        self.expect(&Token::RParen)?;
        Ok(FunctionReturn::ClrTable { columns })
    }

    pub(crate) fn parse_clr_table_order(&mut self) -> CasResult<()> {
        // ponytail: só valida a sintaxe do ORDER; guardar a ordenação quando a execução CLR usar a garantia.
        self.expect(&Token::LParen)?;
        loop {
            self.expect_ident()?;
            if matches!(self.peek(), Token::Asc | Token::Desc) {
                self.advance();
            }
            if !self.consume_if(&Token::Comma) {
                break;
            }
        }
        self.expect(&Token::RParen)
    }

    pub(crate) fn parse_create_assembly(&mut self) -> CasResult<Statement> {
        self.broker_expect("assembly")?;
        let name = self.expect_ident()?;
        let authorization = self.parse_broker_authorization()?;
        self.expect(&Token::From)?;
        let mut sources = vec![self.parse_assembly_source()?];
        while self.consume_if(&Token::Comma) {
            sources.push(self.parse_assembly_source()?);
        }
        let permission_set = if self.consume_if(&Token::With) {
            self.broker_expect("permission_set")?;
            Some(self.parse_assembly_permission_set()?)
        } else {
            None
        };
        Ok(Statement::Clr(ClrStmt::CreateAssembly { name, authorization, sources, permission_set }))
    }

    pub(crate) fn parse_alter_assembly(&mut self) -> CasResult<Statement> {
        self.broker_expect("assembly")?;
        let name = self.expect_ident()?;
        let source = if self.consume_if(&Token::From) {
            Some(self.parse_assembly_source()?)
        } else {
            None
        };
        let mut permission_set = None;
        let mut visibility = None;
        if self.consume_if(&Token::With) {
            loop {
                if self.broker_eat("unchecked") {
                    // `DATA` fica para o `broker_unsupported` consumir: o que vem depois pode ser outro comando.
                    if !self.broker_is("data") {
                        self.broker_expect("data")?;
                    }
                    return Ok(self.broker_unsupported("ALTER ASSEMBLY WITH UNCHECKED DATA"));
                } else if permission_set.is_none() && self.broker_eat("permission_set") {
                    permission_set = Some(self.parse_assembly_permission_set()?);
                } else if visibility.is_none() && self.broker_eat("visibility") {
                    self.expect(&Token::Eq)?;
                    visibility = Some(if self.consume_if(&Token::On) {
                        true
                    } else {
                        self.expect(&Token::Off)?;
                        false
                    });
                } else {
                    return Err(self.error("expected an ALTER ASSEMBLY option not already specified"));
                }
                if !self.consume_if(&Token::Comma) {
                    break;
                }
            }
        }
        if matches!(self.peek_at(1), Token::File) {
            match self.peek() {
                Token::Add => return Ok(self.broker_unsupported("ALTER ASSEMBLY ADD FILE")),
                Token::Drop => return Ok(self.broker_unsupported("ALTER ASSEMBLY DROP FILE")),
                _ => {}
            }
        }
        Ok(Statement::Clr(ClrStmt::AlterAssembly { name, source, permission_set, visibility }))
    }

    pub(crate) fn parse_drop_assembly(&mut self) -> CasResult<Statement> {
        self.broker_expect("assembly")?;
        let if_exists = self.parse_if_exists()?;
        let mut names = vec![self.expect_ident()?];
        while self.consume_if(&Token::Comma) {
            names.push(self.expect_ident()?);
        }
        let no_dependents = self.consume_if(&Token::With);
        if no_dependents {
            self.broker_expect("no")?;
            self.broker_expect("dependents")?;
        }
        Ok(Statement::Clr(ClrStmt::DropAssembly { if_exists, names, no_dependents }))
    }

    fn parse_assembly_source(&mut self) -> CasResult<Expr> {
        match self.peek() {
            Token::StringLit(_) | Token::NStringLit(_) | Token::HexLit(_) => self.parse_primary(),
            Token::Ident(name) if name.starts_with('@') => self.parse_primary(),
            _ => Err(self.error("expected a file name, binary literal, or variable after FROM")),
        }
    }

    fn parse_assembly_permission_set(&mut self) -> CasResult<AssemblyPermissionSet> {
        self.expect(&Token::Eq)?;
        if self.broker_eat("safe") {
            Ok(AssemblyPermissionSet::Safe)
        } else if self.broker_eat("external_access") {
            Ok(AssemblyPermissionSet::ExternalAccess)
        } else {
            self.broker_expect("unsafe")?;
            Ok(AssemblyPermissionSet::Unsafe)
        }
    }

    pub(crate) fn parse_create_aggregate(&mut self) -> CasResult<Statement> {
        self.broker_expect("aggregate")?;
        let name = self.parse_aggregate_name()?;
        self.expect(&Token::LParen)?;
        let mut params = Vec::new();
        loop {
            params.push((self.expect_var_name()?, self.parse_data_type()?));
            if !self.consume_if(&Token::Comma) {
                break;
            }
        }
        self.expect(&Token::RParen)?;
        self.expect(&Token::Returns)?;
        let returns = self.parse_data_type()?;
        let assembly = self.parse_clr_assembly_name()?;
        self.expect(&Token::Dot)?;
        let class = self.expect_ident_any()?;
        Ok(Statement::Clr(ClrStmt::CreateAggregate { name, params, returns, assembly, class }))
    }

    pub(crate) fn parse_drop_aggregate(&mut self) -> CasResult<Statement> {
        self.broker_expect("aggregate")?;
        let if_exists = self.parse_if_exists()?;
        let name = self.parse_aggregate_name()?;
        Ok(Statement::Clr(ClrStmt::DropAggregate { if_exists, name }))
    }

    pub(crate) fn parse_create_external_type(&mut self, name: ObjectName) -> CasResult<Statement> {
        let assembly = self.parse_clr_assembly_name()?;
        let class = if self.consume_if(&Token::Dot) { self.expect_ident_any()? } else { name.name().to_owned() };
        Ok(Statement::Clr(ClrStmt::CreateExternalType { name, assembly, class }))
    }

    fn parse_clr_assembly_name(&mut self) -> CasResult<String> {
        self.broker_expect("external")?;
        self.expect(&Token::Name)?;
        self.expect_ident()
    }

    fn parse_aggregate_name(&mut self) -> CasResult<ObjectName> {
        let name = self.parse_object_name()?;
        if name.parts.len() > 2 {
            return Err(self.error("expected [schema.]aggregate name"));
        }
        Ok(name)
    }
}
