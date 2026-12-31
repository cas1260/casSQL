use super::*;
use cassql_cluster::{SqlV4, SqlV4Body};
use cassql_exec::change_set::ChangeSet;

pub(super) enum Body {
    Command(Box<VersionedCommand>),
    Finish(ChangeSet, Box<Effects>),
}

/// Avanço do Agent que entra no log junto com as linhas do passo.
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) enum AgentEffect {
    Start { id: Uuid, work: RaftJobWork, seed: DetSeed },
    Step { job: Uuid, run: Uuid, step: u32, status: JobRunStatus, seed: DetSeed },
}

/// O que segue na entrada além de linhas e contadores.
#[derive(Default)]
pub(super) struct Effects {
    pub(super) agent: Option<AgentEffect>,
    /// Filas lidas: o COMMIT zera as voltas seguidas, e o consumo de uma transação desfeita soma uma.
    pub(super) queues: Vec<String>,
    pub(super) availability: Option<availability::GroupChange>,
}

const AGENT: &str = "agent";
const QUEUES: &str = "queues";
const AVAILABILITY: &str = "availability";

impl Effects {
    pub(super) fn is_empty(&self) -> bool { self.agent.is_none() && self.queues.is_empty() && self.availability.is_none() }

    pub(super) fn resources(&self) -> CasResult<BTreeMap<String, String>> {
        let mut resources = BTreeMap::new();
        if let Some(effect) = &self.agent { resources.insert(AGENT.into(), serde_json::to_string(effect)?); }
        if !self.queues.is_empty() { resources.insert(QUEUES.into(), serde_json::to_string(&self.queues)?); }
        if let Some(change) = &self.availability { resources.insert(AVAILABILITY.into(), serde_json::to_string(change)?); }
        Ok(resources)
    }

    fn decode(resources: &BTreeMap<String, String>) -> CasResult<Self> {
        let mut effects = Self::default();
        for (name, json) in resources {
            match name.as_str() {
                AGENT => effects.agent = Some(serde_json::from_str(json).map_err(|_| unsupported())?),
                QUEUES => effects.queues = serde_json::from_str(json).map_err(|_| unsupported())?,
                AVAILABILITY => effects.availability = Some(serde_json::from_str(json).map_err(|_| unsupported())?),
                _ => return Err(unsupported()),
            }
        }
        if matches!(effects.agent, Some(AgentEffect::Start { work: RaftJobWork::Step { .. }, .. })) { return Err(unsupported()); }
        Ok(effects)
    }
}

pub(super) fn legacy_transaction() -> CasError {
    CasError::Sql { number: 40510, message: "SQL Raft V4 aguarda o fim das transações legadas. Encerre-as e repita a instrução.".into() }
}

fn command_statement(command: &VersionedCommand) -> CasResult<Statement> {
    let sql = &command.command.sql;
    if sql.len() <= MAX_BATCH_BYTES && command.command.rpc.is_none() {
        let mut statements = cassql_sql_parser::parse_sql(&cassql_exec::eval::preprocess_sql(sql))?;
        if statements.len() == 1 && leader::catalog_command(&statements[0]) { return Ok(statements.remove(0)); }
    }
    validate_versioned_batch(sql, command.command.rpc.as_ref().map(RpcValidation::Execute),
        false, &mut SessionState::default(), false, true, true)
}

impl Machine {
    pub(super) fn decode_sql_v4(&self, entry: &SqlV4) -> CasResult<Body> {
        match entry.body() {
            SqlV4Body::Command { command_json } => {
                let command: VersionedCommand = serde_json::from_str(command_json).map_err(|_| unsupported())?;
                if let Some(work) = &command.broker {
                    use cassql_exec::broker_raft::Work;
                    let inner = &command.command;
                    let valid = inner.id == entry.id() && inner.principal_id.is_none() && inner.login.is_empty() && inner.sql.is_empty()
                        && inner.rpc.is_none() && inner.txn.is_none() && inner.agent.is_none() && inner.shard.is_none()
                        && command.clr.is_none() && command.inspections.is_empty() && matches!(work, Work::DisablePoison { .. } | Work::ReclaimPages);
                    return if valid { Ok(Body::Command(Box::new(command))) } else { Err(unsupported()) };
                }
                if command.command.id != entry.id() || command.command.principal_id.is_none()
                    || command.command.txn.is_some() || command.command.agent.is_some() || command.command.shard.is_some()
                    || command.broker.is_some() || command.clr.is_some() {
                    return Err(unsupported());
                }
                let statement = command_statement(&command)?;
                if transaction_statement(&statement) || matches!(statement, Statement::Query(_) | Statement::Block(_))
                    || matches!(statement, Statement::Exec(_) | Statement::Broker(_) | Statement::Clr(_))
                        && !leader::exec_command(&statement) && !leader::catalog_command(&statement)
                    || !command.inspections.is_empty() && !cluster_clr::definition(&statement) { return Err(unsupported()); }
                Ok(Body::Command(Box::new(command)))
            }
            SqlV4Body::Finish { committed, changes_json, resources, .. } => {
                let changes: ChangeSet = serde_json::from_str(changes_json).map_err(|_| unsupported())?;
                changes.validate_shape()?;
                if !committed && changes.has_rows() { return Err(unsupported()); }
                Ok(Body::Finish(changes, Box::new(Effects::decode(resources)?)))
            }
            SqlV4Body::Enable { .. } | SqlV4Body::Bootstrap => Err(unsupported()),
        }
    }

    fn agent_effect_current(&self, engine: &Engine, effect: Option<&AgentEffect>) -> CasResult<bool> {
        let Some(&AgentEffect::Step { job, run, step, .. }) = effect else { return Ok(true); };
        Ok(engine.agent.lock().map_err(|_| unclean())?.raft_job_step(job, run, step)?.is_some())
    }

    fn apply_agent_effect(&self, engine: &Engine, effect: AgentEffect) -> CasResult<()> {
        match effect {
            AgentEffect::Start { id, work, seed } => det::scope(seed, || self.apply_agent_work(id, work)),
            AgentEffect::Step { job, run, step, status, seed } => det::scope(seed, || {
                engine.agent.lock().map_err(|_| unclean())?.finish_raft_step(job, run, step, status, det::now_utc())
            }),
        }
    }

    pub(super) fn apply_v4_body(&self, index: u64, entry: &SqlV4, policy_index: u64) -> std::io::Result<()> {
        let decoded = self.decode_sql_v4(entry).map_err(std::io::Error::other)?;
        let active = self.engine().map_err(std::io::Error::other)?;
        self.v4_leader.clear_counter_epoch(&active, Some(entry.epoch())).map_err(std::io::Error::other)?;
        self.v4_leader.observe_epoch(entry.epoch()).map_err(std::io::Error::other)?;
        let mut gate = self.gate.lock().map_err(|_| std::io::Error::other("aplicador SQL Raft V4 indisponível"))?;
        if gate.epoch != Some(entry.epoch()) {
            for (_, txn) in std::mem::take(&mut gate.transactions) { self.rollback(txn); }
            gate.epoch = Some(entry.epoch());
        }
        let result = if !gate.transactions.is_empty() {
            self.v4_leader.resolve_local(entry, false).map_err(std::io::Error::other)?;
            Err(legacy_transaction())
        } else { match decoded {
            Body::Command(command) if command.broker.is_some() => {
                let engine = &*active;
                let work = command.broker.as_ref().expect("manutenção conferida");
                let mut session = SessionState { lock_timeout: 0, ..Default::default() };
                let result = det::raft_sql_v3_scope(index, || det::scope(command.command.seed, ||
                    cassql_exec::broker_raft::apply_work(engine, &mut session, work, cluster_resources::activation_body)));
                if matches!(result, Err(CasError::Storage(_) | CasError::Io(_) | CasError::Serde(_))) {
                    return Err(std::io::Error::other(result.unwrap_err()));
                }
                flush_entry(engine).map_err(std::io::Error::other)?;
                result.map(|()| ExecResult::default())
            }
            Body::Command(mut command) => {
                let engine = &*active;
                let parsed = command_statement(&command).map_err(std::io::Error::other)?;
                match leader::validate_command(engine, &command.database, &parsed, &command.command.sql) {
                    Ok(()) if leader::catalog_command(&parsed) => {
                        let mut session = SessionState { login_name: command.command.login.clone(), cluster_principal_id: command.command.principal_id,
                            current_db: command.database.clone(), ..Default::default() };
                        let inspections = std::mem::take(&mut command.inspections);
                        let result = cassql_exec::clr_raft::with_inspections(inspections, || det::raft_sql_v4_command_scope(||
                            det::raft_sql_v3_scope(index, || det::scope(command.command.seed, || {
                            engine.auth.authorize_cluster_login(&session.login_name, session.cluster_principal_id)?;
                            cassql_exec::procedural::authorize_raft_database(engine, &session, &session.current_db)?;
                            cassql_exec::procedural::execute_raft_statement(engine, &mut session, &parsed, Some(&command.command.sql))
                        }))));
                        if matches!(result, Err(CasError::Storage(_) | CasError::Io(_) | CasError::Serde(_))) {
                            return Err(std::io::Error::other(result.unwrap_err()));
                        }
                        flush_entry(engine).map_err(std::io::Error::other)?;
                        result
                    }
                    Ok(()) => {
                        drop(gate);
                        let bytes = serde_json::to_vec(&command).map_err(std::io::Error::other)?;
                        det::raft_sql_v4_command_scope(|| self.apply_sql_v3(index, entry.epoch(), &bytes));
                        self.v4_leader.command_applied(entry.id());
                        return Ok(());
                    }
                    Err(error @ CasError::Sql { .. }) => Err(error),
                    Err(error) => return Err(std::io::Error::other(error)),
                }
            }
            Body::Finish(mut changes, effects) => {
                let engine = &*active;
                let SqlV4Body::Finish { policy_index: seen, committed, .. } = entry.body() else { unreachable!(); };
                // O cursor do job já andou: as linhas deste passo já entraram por outra entrada.
                let current = self.agent_effect_current(engine, effects.agent.as_ref()).map_err(std::io::Error::other)?;
                let ledger = changes.ledger_commits().map_err(std::io::Error::other)?;
                let placed = cassql_exec::change_set::ledger_follows(engine, &ledger);
                if *committed && (*seen != policy_index || !current || !placed) {
                    self.v4_leader.resolve_local(entry, false).map_err(std::io::Error::other)?;
                    Err(if !current { stale_transaction() } else if *seen != policy_index { CasError::RaftV4PolicyChanged } else {
                        // O preparo é um por vez; chegar aqui é defeito. Recusar é igual em todos os nós e não grava nada.
                        tracing::error!(index, "Posição Ledger fora de ordem na entrada Raft; transação recusada");
                        CasError::Sql { number: 40510, message: "A posição no livro Ledger mudou antes da confirmação. Nada foi gravado; repita.".into() }
                    })
                } else {
                    {
                        let cat = engine.catalog.lock().unwrap();
                        if !*committed { changes.discard_extinct_counters(&cat); }
                        cat.validate_raft_counters(changes.counters()).map_err(std::io::Error::other)?;
                    }
                    // Antes das linhas: confirmar solta as travas, e a próxima inserção já precisa ver o contador novo.
                    cassql_exec::change_set::apply_counters(engine, changes.counters()).map_err(std::io::Error::other)?;
                    cassql_exec::change_set::confirm_ledger(engine, ledger);
                    if *committed && !self.v4_leader.resolve_local(entry, true).map_err(std::io::Error::other)? {
                        cassql_exec::change_set::apply_rows(engine, index, &changes).map_err(std::io::Error::other)?;
                    }
                    cassql_exec::change_set::settle_received(engine, &effects.queues, *committed).map_err(std::io::Error::other)?;
                    let changed = effects.availability.as_ref().map_or(Ok(()), |change| self.apply_group_change(engine, change));
                    if matches!(changed, Err(CasError::Storage(_) | CasError::Io(_) | CasError::Serde(_))) {
                        return Err(std::io::Error::other(changed.unwrap_err()));
                    }
                    flush_entry(engine).map_err(std::io::Error::other)?;
                    if let Some(effect) = effects.agent.filter(|_| current) { self.apply_agent_effect(engine, effect).map_err(std::io::Error::other)?; }
                    changed.map(|()| ExecResult::default())
                }
            }
        }};
        if matches!(entry.body(), SqlV4Body::Command { .. }) { self.v4_leader.command_applied(entry.id()); }
        if let Some(reply) = self.pending.lock().unwrap().remove(&entry.id()) {
            let _ = reply.send((index, (result, None), SessionChanges::default()));
        }
        Ok(())
    }
}

impl Backend {
    pub(super) async fn enable_raft_v4(&self, session: &SessionState, read_only: bool) -> CasResult<ExecResult> {
        if read_only || session.current_txn.is_some() || self.sharding.is_some() { return Err(unsupported()); }
        let operator = ReplacementOperator { login: session.login_name.clone(), principal_id: authenticated_id(session)? };
        self.node.enable_sql_v4(operator, PROPOSE_TIMEOUT).await?;
        Ok(ExecResult { message: "SQL Raft V4 ativo.".into(), ..Default::default() })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cluster::cluster_resources_tests::{leader, run, session, stop, Group};

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn v4_comando_exige_control_server() {
        let (group, listeners) = Group::new();
        let mut nodes = Vec::new();
        for (i, listener) in listeners.into_iter().enumerate() { nodes.push(Some(group.start(i, listener).await)); }
        let writer = nodes[leader(&nodes).await].as_ref().unwrap();
        let life = Arc::new(Uuid::new_v4());
        let mut admin = session(writer, "master");
        run(writer, &life, &mut admin, "CREATE TABLE antes(id INT)").await;
        let password = cassql_auth::generate_random_sa_password();
        run(writer, &life, &mut admin, &format!("CREATE LOGIN operador WITH PASSWORD = '{password}', CHECK_POLICY=OFF")).await;
        let mut reader = session(writer, "master");
        reader.login_name = "operador".into();
        reader.cluster_principal_id = writer.machine.engine().unwrap().auth.get_login("operador").map(|login| login.principal_id);
        assert!(matches!(writer.enable_raft_v4(&reader, false).await, Err(CasError::Sql { number: 229, .. })));
        assert!(!writer.node.sql_v4_enabled());
        writer.node.request_snapshot().await.unwrap();
        tokio::time::timeout(Duration::from_secs(15), async {
            while writer.node.snapshot_index().is_none() { tokio::time::sleep(Duration::from_millis(30)).await; }
        }).await.unwrap();
        assert!(!writer.full_sql());
        assert!(writer.batch(&life, &mut admin, cassql_cluster::ENABLE_SQL_V4_COMMAND.into(), true).await.is_err());
        for command in [cassql_cluster::ENABLE_SQL_V4_COMMAND.to_owned(), format!(" {}; ", cassql_cluster::ENABLE_SQL_V4_COMMAND.to_lowercase())] {
            writer.batch(&life, &mut admin, command, false).await.unwrap();
        }
        assert!(writer.node.sql_v4_enabled() && writer.full_sql());
        for node in nodes.into_iter().flatten() { stop(node).await; }
    }

    #[test]
    fn v4_snapshot_adia_sem_esperar_gate() {
        let (group, _listeners) = Group::new();
        let machine = group.machine(0);
        let _gate = machine.gate.lock().unwrap();
        assert!(matches!(machine.begin_snapshot().unwrap(), SnapshotCapture::Deferred));
    }

    #[test]
    fn v4_desfecho_com_politica_revogada_nao_publica() {
        let (group, _listeners) = Group::new();
        let machine = group.machine(0);
        let engine = machine.engine().unwrap();
        let mut session = SessionState::default();
        let run = |session: &mut SessionState, sql| engine.execute_in_session_strict(session, sql).unwrap();
        run(&mut session, "CREATE TABLE antes(id INT)");
        run(&mut session, "BEGIN TRANSACTION");
        run(&mut session, "INSERT antes VALUES (1)");
        let changes = cassql_exec::change_set::capture(&engine, session.current_txn.unwrap(), [], 4096).unwrap();
        run(&mut session, "ROLLBACK");
        let entry = SqlV4::new(Uuid::new_v4(), LeaderEpoch { term: 1, node_id: 1 }, SqlV4Body::Finish {
            committed: true, changes_json: serde_json::to_string(&changes).unwrap(), policy_index: 1, resources: BTreeMap::new(),
        }).unwrap();
        let (send, mut receive) = oneshot::channel();
        machine.pending.lock().unwrap().insert(entry.id(), send);
        machine.apply_v4_body(3, &entry, 2).unwrap();
        assert!(matches!(receive.try_recv().unwrap().1.0, Err(CasError::RaftV4PolicyChanged)));
        let read = run(&mut session, "SELECT COUNT(*) FROM antes");
        assert_eq!(read.typed_rows[0][0].to_i64().unwrap(), 0);
    }

    #[test]
    fn v4_desfecho_independe_da_hora_do_bootstrap_local() {
        let (group, _listeners) = Group::new();
        let open = |node, micros| det::scope(DetSeed { now_utc_micros: micros, ..DetSeed::fresh() }, || {
            let machine = group.machine(node);
            machine.engine().unwrap();
            machine
        });
        let origin = open(0, 0);
        let follower = open(1, 60_000_000);
        let from = origin.engine().unwrap();
        let to = follower.engine().unwrap();
        assert_ne!(from.auth.permission_versions(), to.auth.permission_versions());
        let mut session = SessionState::default();
        for engine in [&from, &to] { engine.execute_in_session_strict(&mut session, "CREATE TABLE t(id INT)").unwrap(); }
        from.execute_in_session_strict(&mut session, "BEGIN TRANSACTION; INSERT t VALUES(1)").unwrap();
        let changes = cassql_exec::change_set::capture(&from, session.current_txn.unwrap(), [], 4096).unwrap();
        from.execute_in_session_strict(&mut session, "ROLLBACK").unwrap();
        let entry = SqlV4::new(Uuid::new_v4(), LeaderEpoch { term: 1, node_id: 1 }, SqlV4Body::Finish {
            committed: true, changes_json: serde_json::to_string(&changes).unwrap(), policy_index: 7, resources: BTreeMap::new(),
        }).unwrap();
        for (machine, engine) in [(&origin, &from), (&follower, &to)] {
            machine.apply_v4_body(8, &entry, 7).unwrap();
            let result = engine.execute_in_session_strict(&mut session, "SELECT id FROM t").unwrap();
            assert_eq!(result.typed_rows, vec![vec![SqlValue::I32(1)]]);
        }
    }

    #[test]
    fn v4_consumo_avulso_de_contador_sobrevive_a_politica_nova() {
        let (group, _listeners) = Group::new();
        let machine = group.machine(0);
        let engine = machine.engine().unwrap();
        engine.execute_in_session_strict(&mut SessionState::default(), "CREATE SEQUENCE s AS INT START WITH 5").unwrap();
        let (_, counters) = det::raft_v4_counters(|| engine.catalog.lock().unwrap().next_sequence_value_in_db("master", "dbo", "s").unwrap());
        let entry = SqlV4::new(Uuid::new_v4(), LeaderEpoch { term: 1, node_id: 1 }, SqlV4Body::Finish {
            committed: false, changes_json: serde_json::to_string(&ChangeSet::counters_only(counters.clone())).unwrap(),
            policy_index: 1, resources: BTreeMap::new(),
        }).unwrap();
        machine.apply_v4_body(3, &entry, 2).unwrap();
        assert_eq!(engine.catalog.lock().unwrap().raft_counter_order(counters[0].key), counters[0].order);
    }

    #[test]
    fn v4_consumo_de_objeto_ja_apagado_nao_para_o_no() {
        let (group, _listeners) = Group::new();
        let machine = group.machine(0);
        let engine = machine.engine().unwrap();
        let mut session = SessionState::default();
        for sql in ["CREATE SEQUENCE s AS INT START WITH 5", "CREATE SEQUENCE viva AS INT START WITH 1"] {
            engine.execute_in_session_strict(&mut session, sql).unwrap();
        }
        let (_, counters) = det::raft_v4_counters(|| {
            let mut cat = engine.catalog.lock().unwrap();
            for name in ["s", "viva"] { cat.next_sequence_value_in_db("master", "dbo", name).unwrap(); }
        });
        engine.execute_in_session_strict(&mut session, "DROP SEQUENCE s").unwrap();
        let entry = |committed| SqlV4::new(Uuid::new_v4(), LeaderEpoch { term: 1, node_id: 1 }, SqlV4Body::Finish {
            committed, changes_json: serde_json::to_string(&ChangeSet::counters_only(counters.clone())).unwrap(),
            policy_index: 1, resources: BTreeMap::new(),
        }).unwrap();
        machine.apply_v4_body(3, &entry(false), 1).unwrap();
        let alive = counters.iter().max_by_key(|counter| counter.key.object_id).unwrap();
        assert_eq!(engine.catalog.lock().unwrap().raft_counter_order(alive.key), alive.order);
        assert!(machine.apply_v4_body(4, &entry(true), 1).is_err(), "um COMMIT de objeto ausente continua fatal");
    }

    #[test]
    fn v4_transacao_legada_recusa_sem_parar_aplicador() {
        let (group, _listeners) = Group::new();
        let machine = group.machine(0);
        let engine = machine.engine().unwrap();
        let epoch = LeaderEpoch { term: 1, node_id: 1 };
        let connection = Uuid::new_v4();
        let login = engine.auth.get_login("sa").unwrap();
        let begin = Command { id: Uuid::new_v4(), login: login.name, principal_id: Some(login.principal_id),
            sql: "BEGIN TRANSACTION".into(), seed: DetSeed::fresh(), rpc: None, agent: None, shard: None,
            txn: Some(TransactionRequest { connection, epoch, action: TransactionAction::Begin }) };
        machine.apply_command(0, epoch, Some((&begin, None)));
        assert!(machine.gate.lock().unwrap().transactions.contains_key(&connection));
        let entry = SqlV4::new(Uuid::new_v4(), epoch, SqlV4Body::Finish {
            committed: false, changes_json: serde_json::to_string(&ChangeSet::counters_only([])).unwrap(),
            policy_index: 0, resources: BTreeMap::new(),
        }).unwrap();
        assert!(matches!(machine.validate_sql_v4(&entry), Err(CasError::Sql { number: 40510, .. })));
        let (send, mut receive) = oneshot::channel();
        machine.pending.lock().unwrap().insert(entry.id(), send);
        machine.apply_v4_body(1, &entry, 0).unwrap();
        assert!(matches!(receive.try_recv().unwrap().1.0, Err(CasError::Sql { number: 40510, .. })));
        assert!(machine.gate.lock().unwrap().transactions.contains_key(&connection));
        machine.apply_command(2, LeaderEpoch { term: 2, node_id: 1 }, None);
        assert!(machine.gate.lock().unwrap().transactions.is_empty());
    }
}
