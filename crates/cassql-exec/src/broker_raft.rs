use super::*;

pub fn probe_receive(engine: &Engine, session: &mut SessionState, batch: &Statement) -> CasResult<(bool, ExecResult)> {
    let stmt = if let Statement::Block(batch) = batch {
        let (last, prefix) = batch.split_last().ok_or_else(|| error(40510, "WAITFOR inválido."))?;
        for stmt in prefix { procedural::execute_scalar_rpc(engine, session, stmt)?; }
        last
    } else { batch };
    let Statement::Broker(BrokerStmt::WaitFor { statement, .. }) = stmt else { return Err(error(40510, "WAITFOR inválido.")); };
    let BrokerStmt::Receive { top, columns, queue, filter, .. } = statement.as_ref() else { return Err(error(40510, "RECEIVE inválido.")); };
    let queue = ReceiveQueue::open(engine, session, queue)?;
    queue.check(engine, session)?;
    let filter = match filter {
        None => ReadyFilter::All,
        Some(ReceiveFilter::Conversation(value)) => ReadyFilter::Conversation(eval_guid(engine, session, value, 8418)?),
        Some(ReceiveFilter::Group(value)) => ReadyFilter::Group(eval_guid(engine, session, value, 8420)?),
    };
    let (typed, bindings) = queue_columns_for_result(&queue.queue);
    let (columns, _) = receive_projection(engine, session, &queue.queue, columns, &typed, &bindings)?;
    let mut empty = ExecResult::default();
    empty.push_result_set(ResultSet { columns, rows: Vec::new() });
    let state = match broker_database_metadata(engine, &queue.queue.database) {
        Ok(state) => Some(state),
        Err(CasError::Sql { number: 8442, .. }) => None,
        Err(error) => return Err(error),
    };
    let sides = state.as_ref().map(|state| endpoints(engine, session, &state.endpoints)).transpose()?.unwrap_or_default();
    filter.check(&queue.queue, state.as_ref(), &sides)?;
    let positive = top.as_ref().map(|expr| eval(engine, session, expr)?.to_i64()).transpose()?.is_none_or(|n| n > 0);
    let locks = engine.txn.lock().unwrap().lock_manager().clone();
    let ready = positive && confirmed(engine, session, &queue.queue.storage_key)?.iter().filter_map(|row| ReadyMessage::decode(row)).any(|message| {
        filter.select(message.group, message.handle) && (session.current_txn.is_some() || !locks.has_group_lock_activity(&queue.queue.database, message.group))
            && sides.iter().any(|side| side.handle == message.handle && side.group == message.group && selectable_endpoint(side))
    });
    Ok((ready, empty))
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
pub enum Work {
    Conversation { database: String, handle: Guid },
    Activate { database: String, queue: String, object_id: i32 },
    DisablePoison { queue: String },
    ReclaimPages,
}

fn databases(engine: &Engine) -> Vec<String> {
    engine.catalog.lock().unwrap().list_databases().into_iter()
        .filter(|db| db.state == DatabaseState::Online && !db.is_read_only && db.broker.as_ref().is_some_and(|broker| broker.enabled))
        .map(|db| db.name).collect()
}

fn eligible_activation(queue: &TableMeta) -> Option<&QueueActivationMeta> {
    let meta = queue.queue.as_ref().filter(|queue| queue.enabled)?.activation.as_ref()?;
    (meta.enabled && meta.max_queue_readers == 1 && meta.procedure_database.as_ref().is_none_or(|db| db.eq_ignore_ascii_case(&queue.database)))
        .then_some(meta)
}

pub fn next_work(engine: &Engine, now_ticks: i64, after: Option<&Work>, eligible: impl Fn(&Work) -> bool) -> CasResult<Option<Work>> {
    let mut first = None;
    let mut next = None;
    let mut consider = |work: Work| {
        if !eligible(&work) { return; }
        if after.is_none_or(|after| &work > after) && next.as_ref().is_none_or(|other| &work < other) { next = Some(work.clone()); }
        if first.as_ref().is_none_or(|other| &work < other) { first = Some(work); }
    };
    let mut session = SessionState { lock_timeout: 0, ..Default::default() };
    for database in databases(engine) {
        session.current_db.clone_from(&database);
        let mut queues = {
            let cat = engine.catalog.lock().unwrap();
            cat.all_tables_in_db(&database).filter(|table| table.queue.as_ref().is_some_and(|queue| queue.enabled)).cloned().collect::<Vec<_>>()
        };
        queues.sort_by_key(|queue| queue.object_id);
        let state = match broker_database_metadata(engine, &database) {
            Ok(state) => state,
            Err(CasError::Sql { number: 8442, .. }) => continue,
            Err(error) => return Err(error),
        };
        let mut sides = endpoints(engine, &session, &state.endpoints)?;
        sides.sort_by_key(|side| side.handle);
        let pending = confirmed(engine, &session, &state.transmission)?;
        for side in sides {
            let scheduled = side.active() && [ticks(&side.lifetime), ticks(&side.timer)].into_iter().flatten().any(|deadline| deadline <= now_ticks);
            let deliverable = pending.iter().any(|row| row.first().and_then(as_guid) == Some(side.handle)
                && row.get(6).and_then(|value| value.to_i64().ok()).is_some_and(|sequence| state.meta.services.iter().any(|service| {
                    (if sequence < 0 { service.id == side.service } else { service.name == side.remote_service })
                        && service_queue(engine, &database, service).is_ok_and(|queue| queue_enabled_for_delivery(&queue))
                })));
            if scheduled || deliverable { consider(Work::Conversation { database: database.clone(), handle: side.handle }); }
        }
        for queue in queues {
            if queue.queue.as_ref().is_some_and(|meta| meta.poison_message_handling && meta.raft_rollbacks.unwrap_or(0) >= 5) {
                consider(Work::DisablePoison { queue: queue.storage_key });
            } else if eligible_activation(&queue).is_some() && activated_queue(engine, &session, &queue)? {
                consider(Work::Activate { database: database.clone(), queue: queue.storage_key, object_id: queue.object_id });
            }
        }
    }
    if engine.catalog.lock().unwrap().storage_ref().emptied_pages() >= 1000 { consider(Work::ReclaimPages); }
    Ok(next.or(first))
}

pub fn apply_work(engine: &Engine, work: &Work, validate: impl Fn(&[Statement]) -> bool) -> CasResult<()> {
    let mut session = SessionState { lock_timeout: 0, ..Default::default() };
    match work {
        Work::ReclaimPages => {
            let mut cat = engine.catalog.lock().unwrap();
            let txn = engine.txn.lock().unwrap();
            if !txn.active_txns().is_empty() { return Err(error(1222, "Recolhimento de páginas adiado por transação aberta.")); }
            engine.wal.lock().unwrap().flush()?;
            cat.flush_pending()?;
            cat.storage().commit_catalog()?;
            cat.storage().checkpoint()?;
            cat.flush_catalog_before_wal_cut()?;
            {
                let mut wal = engine.wal.lock().unwrap();
                wal.resolve_aborts()?;
                wal.truncate()?;
            }
            let reusable = cat.reusable_table_keys();
            cat.storage().reclaim_pages(&reusable)?;
            Ok(())
        }
        Work::DisablePoison { queue: key } => {
            let result = with_dml_txn(engine, &mut session, |tid, _| {
                let mut cat = engine.catalog.lock().unwrap();
                let Some(mut table) = cat.find_table_by_storage_key(key).cloned() else { return Ok(()); };
                let Some(queue) = table.queue.as_mut().filter(|options| options.enabled && options.poison_message_handling) else { return Ok(()); };
                if queue.raft_rollbacks.unwrap_or(0) < 5 { return Ok(()); }
                queue.enabled = false;
                queue.raft_rollbacks = None;
                record_snapshot(engine, tid, cat.ddl_capture(&table.database, &table.schema, &table.name), None, &cat)?;
                cat.replace_table(table)
            });
            result
        }
        Work::Conversation { database, handle } => {
            if !databases(engine).contains(database) { return Ok(()); }
            session.current_db.clone_from(database);
            if maintain_endpoint(engine, &mut session, database, *handle)? {
                return Err(error(1222, "Entrega do Broker Raft ainda pendente."));
            }
            Ok(())
        }
        Work::Activate { database, queue, object_id } => {
            if !databases(engine).contains(database) { return Ok(()); }
            session.current_db.clone_from(database);
            let (table, meta, proc) = {
                let cat = engine.catalog.lock().unwrap();
                let Some(table) = cat.find_table_by_storage_key(queue).filter(|table| table.object_id == *object_id && table.database == *database) else { return Ok(()); };
                let Some(meta) = eligible_activation(table) else { return Ok(()); };
                let Some(proc) = cat.get_procedure_in_db(database, &meta.procedure_schema, &meta.procedure_name)
                    .filter(|proc| proc.external.is_none() && proc.params.is_empty()) else { return Ok(()); };
                (table.clone(), meta.clone(), proc.clone())
            };
            if !activated_queue(engine, &session, &table)? { return Ok(()); }
            let body = cassql_sql_parser::parse_sql(&proc.body_sql).map_err(|_| error(40510, "Procedure de ativação inválida."))?;
            if !validate(&body) { return Err(error(40510, "Procedure de ativação fora do subconjunto Raft.")); }
            let body = match body.as_slice() { [Statement::Block(body)] => body.as_slice(), body => body };
            let identity = ActivationIdentity { database: database.clone(), user: meta.execute_as, principal_id: meta.principal_id };
            engine.auth.authorize_object(&identity.caller(), database, &proc.schema, &proc.name, Permission::Execute, &[])?;
            sec::in_broker_activation(engine, &mut session, identity, |session| with_dml_txn(engine, session, |tid, session| {
                let mut result = ExecResult::default();
                let (receive, effects) = body.split_first().expect("corpo de ativação validado");
                let Statement::Broker(BrokerStmt::Receive { queue: name, .. }) = receive else { unreachable!() };
                if !name.name().eq_ignore_ascii_case(&table.name)
                    || !name.schema().unwrap_or("dbo").eq_ignore_ascii_case(&table.schema) { return Err(error(40510, "RECEIVE de ativação deve usar a própria fila.")); }
                procedural::exec_single_statement(engine, session, receive, None, &mut result)?;
                if !engine.broker_runtime.lock().unwrap().received.get(&tid).is_some_and(|keys| keys.contains(queue)) {
                    return Err(error(1222, "Nenhuma mensagem disponível para ativação."));
                }
                for statement in effects {
                    procedural::validate_raft_dml_in_database(engine, statement, database)?;
                    procedural::exec_single_statement(engine, session, statement, None, &mut result)?;
                }
                Ok(())
            }))
        }
    }
}
