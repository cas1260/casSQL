use cassql_sql_parser::{AssignOp, BrokerStmt, ConversationEnd, DeclareItem, ExecTarget, QueueActivation, ReceiveFilter, RelatedConversation, TableConstraint};

use super::*;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct VersionedCommand {
    pub(super) command: Command,
    pub(super) database: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) broker: Option<cassql_exec::broker_raft::Work>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) inspections: Vec<cassql_exec::clr_raft::Inspection>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) clr: Option<super::cluster_clr::Materialized>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum LedgerProcedure { Digest, Verify }

pub(super) fn ledger_procedure(stmt: &Statement) -> Option<LedgerProcedure> {
    if let Statement::Block(batch) = stmt { return batch.last().and_then(ledger_procedure); }
    let Statement::Exec(call) = stmt else { return None; };
    let ExecTarget::Procedure(name) = &call.target else { return None; };
    if name.parts.len() > 2 || name.schema().is_some_and(|s| !s.eq_ignore_ascii_case("sys")) { return None; }
    match name.name().to_ascii_lowercase().as_str() {
        "sp_generate_database_ledger_digest" => Some(LedgerProcedure::Digest),
        "sp_verify_database_ledger" => Some(LedgerProcedure::Verify),
        _ => None,
    }
}

pub(super) fn qualified_table(name: &ObjectName) -> bool {
    let [database, schema, object] = name.parts.as_slice() else { return false; };
    identifier(database) && table(&ObjectName { parts: vec![schema.clone(), object.clone()] })
}

fn qualified_query(stmt: &Statement) -> bool {
    match stmt {
        Statement::Query(query) => matches!(&query.body, SetExpr::Select(select) if select.from.iter().any(|from|
            matches!(&from.relation, TableFactor::Table { name, .. } if qualified_table(name)))),
        _ => false,
    }
}

pub(super) fn ledger_write(stmt: &Statement) -> bool {
    matches!(stmt, Statement::CreateDatabase { .. } | Statement::CreateTable { ledger: Some(_), .. } | Statement::DropTable { .. })
        || ledger_procedure(stmt) == Some(LedgerProcedure::Digest) || qualified_query(stmt)
}


pub(super) fn resource_permission(stmt: &Statement) -> bool {
    matches!(stmt, Statement::Permission { permissions, class, .. } if
        matches!(class.as_deref(), Some("SERVICE" | "CONTRACT" | "MESSAGE TYPE" | "ASSEMBLY"))
        || permissions.iter().any(|permission| permission.parse::<cassql_auth::Permission>().is_ok_and(cassql_auth::Permission::is_new_in_024)))
}

pub(super) fn ledger_statement(stmt: &Statement, sql: &str, rpc: bool, read_only: bool) -> Option<CasResult<()>> {
    let valid = match stmt {
        Statement::Use { database } => return Some((!rpc && identifier(database)).then_some(()).ok_or_else(unsupported)),
        Statement::CreateDatabase { name, options, ledger, .. } => identifier(name) && if *ledger {
            cassql_sql_lexer::tokenize(sql).is_ok_and(|mut tokens| {
                while matches!(tokens.last(), Some(Token::Eof | Token::Semicolon)) { tokens.pop(); }
                matches!(tokens.as_slice(), [Token::Create, Token::Database, _, Token::With, option, Token::Eq, Token::On]
                    if security_option(option).is_some_and(|s| s.eq_ignore_ascii_case("ledger")))
            })
        } else { options.is_empty() },
        Statement::CreateTable { name, columns, constraints, ledger: Some(options) } => {
            table(name) && !options.disabled
                && options.history_table.as_ref().is_none_or(table)
                && options.view.as_ref().is_none_or(|view| table(&view.name))
                && columns.iter().all(|column| identifier(&column.name) && column.computed.is_none()
                    && column.data_type.as_ref().is_some_and(ledger_type)
                    && column.constraints.iter().all(|constraint| match constraint {
                        ColumnConstraint::Null | ColumnConstraint::NotNull | ColumnConstraint::PrimaryKey { .. } | ColumnConstraint::Unique { .. } => true,
                        ColumnConstraint::Default(value) => constant(value, &HashSet::new()),
                        _ => false,
                    }))
                && constraints.iter().all(|constraint| match constraint {
                    TableConstraint::PrimaryKey { name, columns, .. } | TableConstraint::Unique { name, columns, .. } =>
                        name.as_deref().is_none_or(identifier) && columns.iter().all(|column| matches!(&column.expr, Expr::Identifier(name) if identifier(name))),
                    _ => false,
                })
        }
        Statement::DropTable { names, .. } => matches!(names.as_slice(), [name] if table(name)),
        Statement::Exec(call) if ledger_procedure(stmt).is_some() => {
            let verify = ledger_procedure(stmt) == Some(LedgerProcedure::Verify);
            let valid = call.return_var.is_none() && if verify {
                (1..=2).contains(&call.args.len()) && call.args.iter().all(|arg| !arg.output && matches!(arg.value, Expr::Literal(_)))
            } else { call.args.is_empty() };
            if verify { return Some((!rpc && valid).then_some(()).ok_or_else(unsupported)); }
            valid
        }
        _ => return None,
    };
    Some(if !valid || rpc { Err(unsupported()) }
        else if read_only { det::read_only_scope(det::ensure_writable) }
        else { Ok(()) })
}

pub(super) fn ledger_verify_batch(batch: &[Statement]) -> bool {
    let [Statement::Declare { items }, stmt @ Statement::Exec(call)] = batch else { return false; };
    let [DeclareItem::Var { name, data_type: DataType::NVarchar(_), default: Some(Expr::Literal(Literal::String(_) | Literal::NString(_))) }] = items.as_slice() else { return false; };
    ledger_procedure(stmt) == Some(LedgerProcedure::Verify) && call.return_var.is_none() && (1..=2).contains(&call.args.len())
        && call.args.iter().all(|arg| !arg.output && match &arg.value {
            Expr::Variable(arg_name) => arg_name.eq_ignore_ascii_case(name),
            Expr::Literal(_) => true,
            _ => false,
        })
}

fn ledger_type(ty: &DataType) -> bool {
    matches!(ty, DataType::Int | DataType::BigInt | DataType::Bit | DataType::UniqueIdentifier
        | DataType::DateTime | DataType::DateTime2(_) | DataType::DateTimeOffset(_)
        | DataType::NVarchar(_) | DataType::Varchar(_) | DataType::VarBinary(_) | DataType::Decimal(_, _))
}

pub(super) fn broker_write(stmt: &Statement) -> bool {
    matches!(stmt, Statement::Broker(_) | Statement::Block(_) | Statement::CreateProcedure { external: None, .. })
        || matches!(stmt, Statement::AlterDatabase { action, query_store: None, .. } if broker_db_option(action))
}

pub(super) fn broker_ddl(stmt: &Statement) -> bool {
    match stmt {
        Statement::Broker(command) => broker_command_ddl(command),
        Statement::AlterDatabase { .. } | Statement::CreateProcedure { .. } => true,
        _ => false,
    }
}

fn broker_db_option(action: &str) -> bool {
    let words: Vec<_> = action.split_whitespace().map(str::to_ascii_uppercase).collect();
    matches!(words.as_slice(), [set, option] if set == "SET" && matches!(option.as_str(), "ENABLE_BROKER" | "DISABLE_BROKER"))
}

pub(super) fn broker_statement(stmt: &Statement) -> bool {
    match stmt {
        Statement::AlterDatabase { name, action, query_store: None } => identifier(name) && broker_db_option(action),
        Statement::CreateProcedure { name, params, body, external: None, .. } => table(name) && params.is_empty() && activation_body(body),
        Statement::Broker(command) => broker_data(command, &HashSet::new()) || broker_command_ddl(command),
        _ => false,
    }
}

pub(super) fn activation_body(body: &[Statement]) -> bool {
    let body = match body { [Statement::Block(body)] => body, other => other };
    let [Statement::Broker(receive @ BrokerStmt::Receive { .. }), effects @ ..] = body else { return false; };
    body.len() <= 16 && broker_data(receive, &HashSet::new()) && effects.iter().all(|stmt| {
        matches!(stmt, Statement::Insert { ctes, table: name, columns, output: None, source: InsertSource::Values(rows) }
            if ctes.is_empty() && table(name) && columns.iter().all(|column| identifier(column))
                && rows.iter().flatten().all(|value| constant(value, &HashSet::new())))
    })
}

fn broker_command_ddl(command: &BrokerStmt) -> bool {
    match command {
        BrokerStmt::CreateMessageType { .. } | BrokerStmt::AlterMessageType { .. } | BrokerStmt::DropMessageType { .. }
        | BrokerStmt::CreateContract { .. } | BrokerStmt::DropContract { .. } | BrokerStmt::DropService { .. } => true,
        BrokerStmt::CreateQueue { name, options } | BrokerStmt::AlterQueue { name, options } => table(name)
            && options.activation.as_ref().is_none_or(|activation| match activation {
                QueueActivation::Drop => true,
                QueueActivation::Set { procedure, max_queue_readers, .. } => procedure.as_ref().is_none_or(table)
                    && max_queue_readers.is_none_or(|count| count <= 1),
            }),
        BrokerStmt::DropQueue { name } | BrokerStmt::CreateService { queue: name, .. } => table(name),
        BrokerStmt::AlterService { queue, .. } => queue.as_ref().is_none_or(table),
        _ => false,
    }
}

fn broker_data(command: &BrokerStmt, vars: &HashSet<&str>) -> bool {
    let value = |expr: &Expr| constant(expr, vars);
    match command {
        BrokerStmt::BeginDialog { handle, to_service, broker_instance, related, lifetime, encryption, .. } => {
            bound_variable(handle, vars) && value(to_service) && *encryption != Some(true)
                && broker_instance.as_ref().is_none_or(|expr| matches!(expr, Expr::Literal(Literal::String(s) | Literal::NString(s)) if s.eq_ignore_ascii_case("CURRENT DATABASE")))
                && related.as_ref().is_none_or(|item| match item { RelatedConversation::Conversation(expr) | RelatedConversation::Group(expr) => value(expr) })
                && lifetime.as_ref().is_none_or(value)
        }
        BrokerStmt::BeginConversationTimer { handle, timeout } => value(handle) && value(timeout),
        BrokerStmt::Send { handles, body, .. } => !handles.is_empty() && handles.iter().all(value) && body.as_ref().is_none_or(value),
        BrokerStmt::EndConversation { handle, end } => value(handle) && match end {
            ConversationEnd::Normal | ConversationEnd::Cleanup => true,
            ConversationEnd::Error { code, description } => value(code) && value(description),
        },
        BrokerStmt::Receive { top, columns, queue, into: None, filter } => table(queue) && top.as_ref().is_none_or(value)
            && filter.as_ref().is_none_or(|filter| match filter { ReceiveFilter::Conversation(expr) | ReceiveFilter::Group(expr) => value(expr) })
            && columns.iter().all(|item| match item {
                SelectItem::Wildcard => true,
                SelectItem::Expr { expr: value, .. } => expr(value, 0, vars),
                SelectItem::VarAssign { variable, op: AssignOp::Eq, expr: value } => bound_variable(variable, vars) && expr(value, 0, vars),
                _ => false,
            }),
        BrokerStmt::GetConversationGroup { group, queue } => bound_variable(group, vars) && table(queue),
        BrokerStmt::WaitFor { statement, timeout } => matches!(statement.as_ref(), BrokerStmt::Receive { columns, .. }
            if columns.iter().all(|item| !matches!(item, SelectItem::VarAssign { .. })))
            && wait_duration(timeout.as_ref()).is_some() && broker_data(statement, vars),
        _ => false,
    }
}

pub(super) fn broker_batch(batch: &[Statement]) -> bool {
    if batch.len() > 32 || !batch.iter().any(|stmt| matches!(stmt, Statement::Broker(_))) { return false; }
    let mut names = HashSet::<String>::new();
    for (index, stmt) in batch.iter().enumerate() {
        let vars = names.iter().map(String::as_str).collect();
        match stmt {
            Statement::Declare { items } => {
                let mut new_names = Vec::new();
                for item in items {
                    let DeclareItem::Var { name, data_type, default } = item else { return false; };
                    if !name.strip_prefix('@').is_some_and(identifier) || !ledger_type(data_type)
                        || !default.as_ref().is_none_or(|value| constant(value, &vars)) { return false; }
                    new_names.push(name.to_ascii_lowercase());
                }
                if new_names.into_iter().any(|name| !names.insert(name)) { return false; }
            }
            Statement::SetVariable { name, op: AssignOp::Eq, value } if bound_variable(name, &vars) && constant(value, &vars) => {}
            Statement::Broker(command) if broker_data(command, &vars) => {
                if matches!(command, BrokerStmt::WaitFor { .. }) && (index + 1 != batch.len()
                    || batch[..index].iter().any(|stmt| !matches!(stmt, Statement::Declare { .. } | Statement::SetVariable { .. }))) { return false; }
            }
            Statement::Query(query) if matches!(&query.body, SetExpr::Select(select) if query.ctes.is_empty()
                && query.order_by.is_empty() && query.for_clause.is_none() && query.offset_fetch.is_none() && query.max_recursion.is_none()
                && select.from.is_empty() && select.into.is_none() && select.top.is_none() && select.where_clause.is_none()
                && select.group_by.is_empty() && select.having.is_none() && select.projection.iter().all(|item|
                    matches!(item, SelectItem::Expr { expr, .. } if constant(expr, &vars)))) => {}
            _ => return false,
        }
    }
    true
}

fn wait_duration(timeout: Option<&Expr>) -> Option<Option<Duration>> {
    match timeout {
        None => Some(None),
        Some(Expr::Unary { op: UnaryOp::Minus, expr }) if expr.as_ref() == &Expr::Literal(Literal::Int(1)) => Some(None),
        Some(Expr::Literal(Literal::Int(ms))) if (0..=i64::from(i32::MAX)).contains(ms) => Some(Some(Duration::from_millis(*ms as u64))),
        _ => None,
    }
}

pub(super) fn broker_wait(stmt: &Statement) -> Option<Option<Duration>> {
    match stmt {
        Statement::Broker(BrokerStmt::WaitFor { timeout, .. }) => wait_duration(timeout.as_ref()),
        Statement::Block(batch) => batch.last().and_then(broker_wait),
        _ => None,
    }
}

#[derive(Default)]
pub(super) struct BrokerSchedule {
    epoch: Option<LeaderEpoch>,
    cursor: Option<cassql_exec::broker_raft::Work>,
    failures: BTreeMap<cassql_exec::broker_raft::Work, (u32, tokio::time::Instant)>,
}

impl Backend {
    pub(super) fn broker_round_result(result: CasResult<usize>) -> usize {
        match result {
            Ok(count) => count,
            Err(error) => {
                tracing::warn!(number = cassql_exec::classify_error(&error).0, "Rodada de manutenção do Broker Raft interrompida");
                0
            }
        }
    }

    pub(super) async fn run_broker_tick(&self) -> CasResult<usize> {
        let mut completed = 0;
        while completed < 32 && self.run_broker_work().await? { completed += 1; }
        Ok(completed)
    }

    async fn run_broker_work(&self) -> CasResult<bool> {
        let Some(epoch) = self.node.leader_epoch() else { return Ok(false); };
        let seed = DetSeed::fresh();
        let work = {
            let Ok(gate) = self.machine.gate.try_lock() else { return Ok(false); };
            if !gate.transactions.is_empty() { return Ok(false); }
            let engine = self.machine.engine()?;
            if !engine.catalog.lock().unwrap().storage_ref().is_new_format() { return Ok(false); }
            let mut schedule = self.machine.broker_schedule.lock().unwrap();
            if schedule.epoch != Some(epoch) { *schedule = BrokerSchedule { epoch: Some(epoch), ..Default::default() }; }
            let now = tokio::time::Instant::now();
            let selected = cassql_exec::broker_raft::next_work(&engine, seed.now_utc_micros * 10, schedule.cursor.as_ref(),
                |work| schedule.failures.get(work).is_none_or(|(_, until)| *until <= now))?;
            if let Some(work) = &selected { schedule.cursor = Some(work.clone()); }
            selected
        };
        let Some(work) = work else { return Ok(false); };
        let command = Command { id: Uuid::new_v4(), login: String::new(), principal_id: None, sql: String::new(), seed,
            rpc: None, txn: None, agent: None, shard: None };
        let id = command.id;
        let payload = serde_json::to_vec(&VersionedCommand { command, database: String::new(), broker: Some(work.clone()), inspections: Vec::new(), clr: None })?;
        let result = self.propose_payload(id, payload, Some(epoch), true).await
            .and_then(|(_, (result, _))| result);
        let mut schedule = self.machine.broker_schedule.lock().unwrap();
        if result.is_ok() {
            schedule.failures.remove(&work);
        } else {
            let now = tokio::time::Instant::now();
            if schedule.failures.len() >= 1024 && !schedule.failures.contains_key(&work) { schedule.failures.retain(|_, (_, until)| *until > now); }
            if schedule.failures.len() < 1024 || schedule.failures.contains_key(&work) {
                let (count, until) = schedule.failures.entry(work).or_insert((0, now));
                *until = now + Duration::from_secs((1u64 << (*count).min(6)).min(60));
                *count = count.saturating_add(1);
            }
        }
        Ok(true)
    }

    pub(super) async fn wait_for_broker(&self, life: &Arc<Uuid>, session: &mut SessionState, stmt: &Statement, sql: String,
        timeout: Option<Duration>, mut cancel: Option<watch::Receiver<bool>>) -> CasResult<ExecResult> {
        let epoch = self.node.leader_epoch().ok_or_else(not_leader)?;
        let deadline = timeout.map(|limit| tokio::time::Instant::now() + limit);
        self.node.require_sql_v2(epoch).await?;
        self.node.authorize_read(PROPOSE_TIMEOUT).await?;
        let cancelled = || CasError::Sql { number: 0, message: "WAITFOR cancelado antes da proposta Raft.".into() };
        let mut proposal = None;
        loop {
            if self.node.leader_epoch() != Some(epoch) { return Err(not_leader()); }
            if cancel.as_ref().is_some_and(|rx| *rx.borrow()) { return proposal.unwrap_or_else(|| Err(cancelled())); }
            let last = deadline.is_some_and(|end| tokio::time::Instant::now() >= end);
            let seed = DetSeed::fresh();
            let transaction = session.current_txn.map(|_| self.connection_epoch(**life).map(|epoch| TransactionRequest {
                connection: **life, epoch, action: TransactionAction::Continue,
            })).transpose()?;
            let (ready, empty, mut wake) = {
                let gate = self.machine.gate.lock().map_err(|_| unclean())?;
                if gate.epoch != Some(epoch) { return Err(not_leader()); }
                let engine = self.machine.engine()?;
                engine.auth.authorize_cluster_login(&session.login_name, session.cluster_principal_id)?;
                let mut probe = SessionState { login_name: session.login_name.clone(), current_db: session.current_db.clone(),
                    cluster_principal_id: session.cluster_principal_id, current_txn: session.current_txn, ..Default::default() };
                let wake = cassql_exec::broker::subscribe_activation(&engine);
                let (ready, empty) = det::scope(seed, || cassql_exec::broker_raft::probe_receive(&engine, &mut probe, stmt))?;
                (ready, empty, wake)
            };
            if ready {
                if cancel.as_ref().is_some_and(|rx| *rx.borrow()) { return proposal.unwrap_or_else(|| Err(cancelled())); }
                let command = Command { id: Uuid::new_v4(), login: session.login_name.clone(), principal_id: session.cluster_principal_id,
                    sql: sql.clone(), seed, rpc: None, txn: transaction, agent: None, shard: None };
                let command = VersionedCommand { command, database: session.current_db.clone(), broker: None, inspections: Vec::new(), clr: None };
                let payload = serde_json::to_vec(&command).map_err(|_| unsupported())?;
                let (_, (outcome, current)) = self.propose_payload(command.command.id, payload, Some(epoch), true).await?;
                if !matches!(outcome, Err(CasError::Sql { number: 40512, .. })) {
                    session.current_txn = current.map(|(id, _)| id);
                    session.trancount = current.map_or(0, |(_, count)| count);
                    if current.is_none() { session.cluster_txn_index = None; self.machine.connections.lock().unwrap().remove(life.as_ref()); }
                }
                if last || !outcome.as_ref().is_ok_and(|out| out.result_sets.last().is_some_and(|set| set.rows.is_empty())) { return outcome; }
                proposal = Some(outcome);
            } else if last {
                return Ok(empty);
            }
            let delay = deadline.map_or(Duration::from_millis(200), |end| end.saturating_duration_since(tokio::time::Instant::now()).min(Duration::from_millis(200)));
            tokio::select! {
                _ = tokio::time::sleep(delay) => {},
                _ = wake.changed() => {},
                _ = async { if let Some(rx) = &mut cancel { let _ = rx.wait_for(|cancel| *cancel).await; } else { std::future::pending().await } } => {},
            }
        }
    }
}
