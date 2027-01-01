use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::future::Future;
use std::io::{Read, Seek, Write};
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use cassql_catalog::TablePartitionMap;
use cassql_cluster::{Applier, ClusterNode, ClusterOptions, LeaderEpoch, NodeReplacement, PeerAddr, PeerTls, PreparedSnapshot, RecoveryProof, ReplacementOperator, ReplacementStatus, ShardDecision, ShardPeerId, ShardRecord, ShardTransition, ShardTransport, ShutdownCut, SnapshotCapture, SnapshotPreparation, SnapshotRecovery};
use cassql_core::det::{self, DetSeed};
use cassql_core::{CasError, CasResult, ServerConfig, TxnId};
use cassql_exec::procedural::{bind_scalar_rpc, execute_scalar_rpc, raft_agent_call, raft_agent_result, scalar_rpc_declarations, validate_raft_dml, ScalarRpcArg};
use cassql_agent::{JobRunStatus, RaftJobWork};
use cassql_exec::{Engine, ExecEvent, ExecResult, SessionState};
use cassql_net::{ClusterBatch, ClusterLogin, ClusterReset, ClusterResetMode, ClusterRpc, ClusterSql, ClusterTds, Gateway, GatewayKind, GatewayTargets, TdsServer};
use cassql_net::gateway::{routing_tls_config, verify_routing_tls, RoutingTlsConfig};
use cassql_net::server::{ClusterConnections, ClusterRoutingTarget, PausedClusterConnections};
use cassql_platform::ShutdownSignal;
use cassql_sql_lexer::Token;
use cassql_sql_parser::{BinOp, ColumnConstraint, DataType, DeclareItem, Expr, FunctionArg, GroupByExpr, InsertSource, Literal, ObjectName, Query, SelectItem, SetExpr, SetOption, Statement, TableFactor, TableWithJoins, UnaryOp, WindowFrameBound};
use cassql_types::SqlValue;
use serde::{Deserialize, Serialize};
use tokio::sync::{oneshot, watch, OwnedRwLockWriteGuard, OwnedSemaphorePermit, RwLock};
use tokio::task::JoinSet;
use uuid::Uuid;

use super::{DataDirectory, DIRECTORY_LOCK};

#[path = "cluster_resources.rs"]
mod cluster_resources;
use cluster_resources::{LedgerProcedure, VersionedCommand};
mod sql_v4;
mod leader;
mod availability;
#[path = "cluster_clr.rs"]
mod cluster_clr;
#[cfg(test)]
#[path = "cluster_resources_tests.rs"]
mod cluster_resources_tests;
#[cfg(test)]
#[path = "cluster_tables_tests.rs"]
mod cluster_tables_tests;

pub(crate) const MODE_MARKER: &str = "cluster-v1";
const CONVERSION_PENDING: &str = "conversion.pending.raft";
const CONVERSION_STAGE: &str = "conversion.stage";
const PROPOSE_TIMEOUT: Duration = Duration::from_secs(8);
const REPLACEMENT_WAIT: Duration = Duration::from_secs(20);
const SHUTDOWN_TRANSACTION_WAIT: Duration = Duration::from_secs(10);
const MAX_BATCH_BYTES: usize = cassql_net::server::CLUSTER_MAX_SQL_BYTES;
// Folga de 64 KiB para o envelope JSON do comando.
const _: () = assert!(cassql_net::server::CLUSTER_MAX_ASSEMBLY_SQL_BYTES + 64 * 1024 <= cassql_cluster::MAX_SQL_PAYLOAD_BYTES);
const MAX_SHARD_PLAN_BYTES: usize = 32 * 1024;
const MAX_SHARD_PARTICIPANTS: usize = 16;
const MAX_BUFFERED_WRITES: usize = 64;

#[derive(Deserialize, Serialize)]
struct Command {
    id: Uuid,
    login: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    principal_id: Option<i32>,
    sql: String,
    seed: DetSeed,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rpc: Option<RpcParameters>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    txn: Option<TransactionRequest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    agent: Option<AgentRequest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    shard: Option<ShardCommand>,
}

#[derive(Deserialize, Serialize)]
struct AgentRequest {
    epoch: LeaderEpoch,
    work: RaftJobWork,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
struct TransactionRequest {
    connection: Uuid,
    epoch: LeaderEpoch,
    action: TransactionAction,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
enum TransactionAction {
    Begin,
    Continue,
    Preserve,
    Disconnect,
    Drain,
}

struct AppliedTransaction {
    login: String,
    principal_id: Option<i32>,
    id: TxnId,
    count: usize,
    name: Option<String>,
}

#[derive(Clone, PartialEq, Deserialize, Serialize)]
struct RpcParameters {
    declarations: String,
    args: Vec<ScalarRpcArg>,
}

#[derive(Clone, Copy)]
enum RpcValidation<'a> {
    Prepare(&'a str),
    Execute(&'a RpcParameters),
}

type Outcome = (CasResult<ExecResult>, Option<(TxnId, usize)>);
type Pending = Mutex<HashMap<Uuid, oneshot::Sender<(u64, Outcome, SessionChanges)>>>;

#[derive(Default)]
struct SessionChanges {
    scope_identity: Option<SqlValue>,
    last_identity: Option<SqlValue>,
    rowcount: Option<i64>,
}

#[derive(Default)]
struct AppliedSessions {
    epoch: Option<LeaderEpoch>,
    transactions: BTreeMap<Uuid, AppliedTransaction>,
}

struct Machine {
    ha_status_source: OnceLock<cassql_exec::HaStatusSource>,
    data_dir: PathBuf,
    buffer_pool_pages: usize,
    snapshots: bool,
    capture_space_warned: std::sync::atomic::AtomicBool,
    clr: Option<(Option<cassql_core::config::ClrConfig>, PathBuf)>,
    broker_schedule: Mutex<cluster_resources::BrokerSchedule>,
    engine: Arc<Mutex<Option<Arc<Engine>>>>,
    generations: Arc<GenerationCleanup>,
    tds: Arc<ClusterConnections>,
    tds_admission: Arc<RwLock<()>>,
    connections: Arc<Mutex<HashMap<Uuid, ConnectionTransaction>>>,
    gate: Arc<Mutex<AppliedSessions>>,
    pending: Pending,
    shard_group: Option<u64>,
    seed_v4: bool,
    v4_leader: Arc<leader::Leader>,
    v4_capture_limit: usize,
}

struct PendingReply<'a> {
    pending: &'a Pending,
    id: Uuid,
}

impl Drop for PendingReply<'_> {
    fn drop(&mut self) {
        self.pending.lock().unwrap_or_else(|err| err.into_inner()).remove(&self.id);
    }
}

impl Machine {
    fn apply_shard_command(&self, command: &ShardCommand, seed: DetSeed) -> CasResult<ExecResult> {
        let group = self.shard_group.ok_or_else(unsupported)?;
        let engine = self.engine().expect("motor indisponível durante aplicação de shard");
        let result = (|| match command {
            ShardCommand::Map(request) => {
                if participant_busy(&engine)? { return Err(shard_busy()); }
                if !identifier(&request.table) { return Err(unsupported()); }
                let mut catalog = engine.catalog.lock().map_err(|_| unclean())?;
                let table = catalog.get_table_in_db("master", "dbo", &request.table).ok_or_else(unsupported)?;
                let id = table.object_id;
                if let Some(previous) = table.partition_map.as_deref() {
                    if previous.version == request.map.version && previous.ranges == request.map.ranges
                        && previous.key_column.eq_ignore_ascii_case(&request.map.key_column)
                    { return Ok(ExecResult::default()); }
                    return Err(CasError::Invalid("Troca de mapa exige migração coordenada, indisponível neste recorte".into()));
                }
                if !catalog.storage_ref().scan_rows(&table.storage_key)?.is_empty() {
                    return Err(CasError::Invalid("A tabela precisa estar vazia para publicar o primeiro mapa".into()));
                }
                catalog.set_partition_map_in_db("master", "dbo", &request.table, id, request.map.clone())
                    .map(|()| ExecResult::default())
            }
            ShardCommand::CreateTable(sql) => {
                if participant_busy(&engine)? { return Err(shard_busy()); }
                apply_shard_ddl(&engine, sql, seed)
            }
            ShardCommand::Participant { transaction, action } => {
                self.apply_participant(&engine, group, *transaction, action).map(|()| ExecResult::default())
            }
        })();
        if matches!(result, Err(CasError::Io(_) | CasError::Storage(_) | CasError::Serde(_))) {
            panic!("falha de durabilidade ao aplicar comando de shard");
        }
        result
    }

    fn check_shard_sql(&self, request: &ShardSqlRequest) -> CasResult<bool> {
        let engine = self.engine()?;
        {
            let catalog = engine.catalog.lock().map_err(|_| unclean())?;
            let table = catalog.get_table_in_db("master", "dbo", &request.table).ok_or_else(unsupported)?;
            let map = table.partition_map.as_deref().ok_or_else(unsupported)?;
            let same_map = map.version == request.map.version && map.ranges == request.map.ranges
                && map.key_column.eq_ignore_ascii_case(&request.map.key_column);
            let same_columns = table.columns.len() == request.columns.len()
                && table.columns.iter().zip(&request.columns).all(|(local, expected)| {
                    if local == expected { return true; }
                    if !local.name.eq_ignore_ascii_case(&expected.name) { return false; }
                    let mut local = local.clone();
                    local.name.clone_from(&expected.name);
                    &local == expected
                });
            if !same_map || !same_columns { return Err(unsupported()); }
        }
        shard_sql_route(&engine, request)
    }

    fn apply_participant(&self, engine: &Engine, group: u64, id: Uuid, action: &ParticipantAction) -> CasResult<()> {
        if id.is_nil() { return Err(unsupported()); }
        let mut records = participant_records(engine)?;
        match action {
            ParticipantAction::Prepare(plan) => {
                if let Some(record) = records.get(&id) {
                    return if record.decision.is_none() && record.plan.as_ref() == Some(plan) { Ok(()) } else { Err(unsupported()) };
                }
                if records.values().any(|record| !record.released) { return Err(shard_busy()); }
                if records.len() >= MAX_PARTICIPANT_RECORDS || plan.writes.is_empty() || serde_json::to_vec(plan)?.len() > MAX_SHARD_PLAN_BYTES
                    || plan.writes.iter().any(|request| request.group != group)
                { return Err(unsupported()); }
                self.execute_participant(plan, ShardDecision::Abort)?;
                records.insert(id, ParticipantRecord { plan: Some(plan.clone()), decision: None, released: false });
            }
            ParticipantAction::Finish(decision) => {
                if records.len() >= MAX_PARTICIPANT_RECORDS && !records.contains_key(&id) { return Err(shard_busy()); }
                if *decision == ShardDecision::Abort && !records.contains_key(&id) {
                    // A lápide também impede um PREPARE tardio se o ABORT chegou primeiro.
                    records.insert(id, ParticipantRecord { plan: None, decision: Some(*decision), released: false });
                    return save_participant_records(engine, &records);
                }
                let record = records.get_mut(&id).ok_or_else(unclean)?;
                if record.decision == Some(*decision) { return Ok(()); }
                if record.decision.is_some() || record.released { return Err(unsupported()); }
                if *decision == ShardDecision::Commit {
                    let plan = record.plan.as_ref().ok_or_else(unclean)?;
                    self.execute_participant(plan, *decision).map_err(|_| unclean())?;
                }
                record.decision = Some(*decision);
                record.plan = None;
            }
            ParticipantAction::Release(decision) => {
                let record = records.get_mut(&id).filter(|record| record.decision == Some(*decision)).ok_or_else(unsupported)?;
                if record.released { return Ok(()); }
                record.released = true;
            }
        }
        save_participant_records(engine, &records)
    }

    fn execute_participant(&self, plan: &ShardPlan, finish: ShardDecision) -> CasResult<()> {
        let first = plan.writes.first().ok_or_else(unsupported)?;
        let mut session = SessionState { login_name: first.login.clone(), cluster_principal_id: Some(first.principal_id), ..Default::default() };
        det::scope(plan.seed, || {
            self.execute(&mut session, "BEGIN TRANSACTION", None, ExecutionMode::Begin(&mut None))?;
            let work = (|| {
                for request in &plan.writes {
                    if request.login != first.login || request.principal_id != first.principal_id || self.check_shard_sql(request)? {
                        return Err(unsupported());
                    }
                    self.execute(&mut session, &request.sql, request.rpc.as_ref(), ExecutionMode::Continue(None))?;
                }
                Ok(())
            })();
            if work.is_ok() && finish == ShardDecision::Commit {
                self.execute(&mut session, "COMMIT TRANSACTION", None, ExecutionMode::Continue(None))?;
            } else {
                self.execute(&mut session, "ROLLBACK TRANSACTION", None, ExecutionMode::Continue(None)).map_err(|_| unclean())?;
            }
            work
        })
    }

    fn new(data_dir: PathBuf, buffer_pool_pages: usize) -> Self {
        Self { ha_status_source: OnceLock::new(), data_dir, buffer_pool_pages, snapshots: false, capture_space_warned: Default::default(), clr: None, broker_schedule: Mutex::default(), engine: Arc::default(), generations: Arc::default(), tds: ClusterConnections::new(),
            tds_admission: Arc::default(), connections: Arc::default(), gate: Arc::default(), pending: Mutex::default(), shard_group: None,
            seed_v4: false, v4_leader: Default::default(), v4_capture_limit: cassql_cluster::MAX_SQL_V4_ENTRY_BYTES }
    }

    fn for_raft(data_dir: PathBuf, buffer_pool_pages: usize) -> Self {
        Self { snapshots: true, ..Self::new(data_dir, buffer_pool_pages) }
    }

    fn engine(&self) -> CasResult<Arc<Engine>> {
        let mut engine = self.engine.lock().map_err(|_| unclean())?;
        if engine.is_none() {
            let path = active_engine_dir(&self.data_dir)?;
            let mut opened = open_raft_engine(path, self.buffer_pool_pages)?;
            self.configure_clr(&mut opened);
            *engine = Some(Arc::new(opened));
        }
        let engine = engine.as_ref().unwrap();
        if let Some(source) = self.ha_status_source.get() { engine.attach_ha_status(source); }
        Ok(engine.clone())
    }

    fn connection_engine(&self) -> CasResult<Arc<Engine>> {
        // A inicialização normal ocorre antes de iniciar os listeners. Evita I/O no accept.
        let engine = self.engine.try_lock().ok().and_then(|engine| engine.clone()).ok_or_else(not_leader)?;
        if let Some(source) = self.ha_status_source.get() { engine.attach_ha_status(source); }
        Ok(engine)
    }

    fn configure_clr(&self, engine: &mut Engine) {
        if let Some((config, logs)) = &self.clr { engine.configure_clr(config.clone(), logs.clone()); }
    }

    fn execute(&self, session: &mut SessionState, sql: &str, rpc: Option<&RpcParameters>, mode: ExecutionMode<'_>) -> CasResult<ExecResult> {
        let read_only = matches!(&mode, ExecutionMode::Read);
        let engine = match self.engine() {
            Ok(engine) => engine,
            Err(error) if read_only => return Err(error),
            Err(_) => panic!("motor indisponível durante aplicação Raft"),
        };
        let engine = engine.as_ref();
        let effective = cassql_exec::eval::preprocess_sql_with_catalog(engine, session, sql);
        if effective != sql {
            assert!(read_only || det::is_raft_sql_v2(), "reescrita inesperada de instrução Raft");
            return Err(unsupported());
        }
        let resources = det::is_raft_sql_v2() || read_only;
        let mut stmt = match validate_versioned_batch(&effective, rpc.map(RpcValidation::Execute), read_only, session, true, resources, det::is_raft_sql_v3()) {
            Ok(stmt) => stmt,
            Err(error) => {
                assert!(read_only, "interpretação divergente de instrução Raft");
                return Err(error);
            }
        };
        if (security_statement(&stmt) || matches!(stmt, Statement::Exec(_))) && session.current_txn.is_some() { return Err(unsupported()); }
        if session.current_txn.is_some() && matches!(stmt, Statement::CreateTable { .. } | Statement::CreateDatabase { .. } | Statement::DropTable { .. }) {
            return Err(unsupported());
        }
        let begin = matches!(&mode, ExecutionMode::Begin(_));
        if (matches!(stmt, Statement::BeginTran { .. }) && session.current_txn.is_none()) != begin
        {
            return Err(stale_transaction());
        }
        match (&mut stmt, mode) {
            (Statement::BeginTran { name }, ExecutionMode::Begin(target)) => *target = name.take(),
            (Statement::Rollback { name }, ExecutionMode::Continue(Some(outer)))
                if name.as_ref().is_some_and(|name| name.eq_ignore_ascii_case(outer)) => *name = None,
            _ => {}
        }
        let mut execute = || {
            if det::is_raft_sql_v2() || session.current_txn.is_some() || matches!(stmt, Statement::Update { .. } | Statement::Delete { .. })
                || matches!(stmt, Statement::Insert { .. }) && engine.catalog.lock().unwrap().storage_ref().raft_sql_v3_enabled() {
                cassql_exec::procedural::validate_raft_dml_in_database(engine, &stmt, &session.current_db)?;
            }
            if let Some((name, params)) = raft_agent_call(&stmt) {
                let id = authenticated_id(session)?;
                authorize_agent(engine, &session.login_name, id)?;
                let mut agent = engine.agent.lock().map_err(|_| CasError::Storage("Agent indisponível".into()))?;
                let mut call = || agent.call_raft_proc(&name, &params, &session.login_name, id, |sql| validated_agent_step(engine, sql).map(|_| ()));
                let out = if read_only { det::scope(DetSeed::fresh(), call) } else { call() }?;
                if let Some(job) = out.start_job {
                    let (owner, principal) = agent.raft_job_owner(job).ok_or_else(unsupported)?;
                    authorize_agent(engine, owner, principal)?;
                    agent.start_raft_job(job, det::uuid_v4(), None, det::now_utc(), true)?;
                }
                Ok(raft_agent_result(out))
            } else if security_statement(&stmt) {
                if session.cluster_principal_id.is_none() || begin || session.current_txn.is_some() { return Err(unsupported()); }
                let mut result = ExecResult::default();
                cassql_exec::sec::exec_security(engine, session, &stmt, &mut result).map_err(redact_security_error)?;
                Ok(result)
            } else if det::is_raft_sql_v2() || cluster_resources::ledger_procedure(&stmt).is_some() || rpc.is_some() || begin || session.current_txn.is_some() || transaction_statement(&stmt)
                || matches!(stmt, Statement::Update { .. } | Statement::Delete { .. })
            {
                cassql_exec::procedural::execute_raft_statement(engine, session, &stmt, resources.then_some(sql))
            } else {
                engine.execute_in_session(session, sql)
            }
        };
        let result = if read_only {
            det::read_only_scope(execute)
        } else {
            execute()
        };
        if !read_only {
            // Falha de durabilidade mantém o marcador PT-02 de aplicação incerta.
            if let Err(error @ (CasError::Io(_) | CasError::Storage(_) | CasError::Serde(_))) = &result {
                panic!("falha de execução durante aplicação Raft: {error}");
            }
            let ready = engine.wal.lock().unwrap().ensure_ready();
            if let Err(error) = ready.and_then(|()| flush_entry(engine)) {
                panic!("falha de durabilidade durante aplicação Raft: {error}");
            }
        }
        let result = result?;
        if !read_only {
            if let Some(error) = result.events.iter().find_map(|event| match event {
                ExecEvent::Error(error) => Some(error),
                _ => None,
            }) {
                return Err(CasError::Sql { number: error.number, message: error.message.clone() });
            }
        }
        Ok(result)
    }

    fn rollback(&self, txn: AppliedTransaction) {
        let engine = self.engine().expect("motor indisponível durante rollback Raft");
        let engine = engine.as_ref();
        let seed = DetSeed { now_utc_micros: 0, utc_offset_secs: 0, seed: [0; 32] };
        let run = || det::scope(seed, || {
            let mut session = SessionState { login_name: txn.login, current_txn: Some(txn.id), trancount: txn.count, ..Default::default() };
            let statement = Statement::Rollback { name: None };
            if let Err(error) = execute_scalar_rpc(engine, &mut session, &statement) {
                panic!("falha no rollback Raft: {error:?}");
            }
            assert!(session.current_txn.is_none() && flush_entry(engine).is_ok(), "falha de durabilidade do rollback Raft");
        });
        // A transação nasceu em V2; DISCONNECT, DRAIN e troca de época chegam fora desse escopo.
        if self.sql_v2_enabled() { det::raft_sql_v2_scope(0, run) } else { run() }
    }

    fn ordered(&self, state: &mut AppliedSessions, command: &Command, versioned: Option<&VersionedCommand>, session_changes: &mut SessionChanges) -> Outcome {
        if let Some(shard) = &command.shard {
            return (self.apply_shard_command(shard, command.seed), None);
        }
        if self.shard_group.is_some() && !matches!(command.txn.map(|request| request.action), Some(TransactionAction::Drain)) {
            return (Err(unsupported()), None);
        }
        if let Some(agent) = &command.agent {
            if state.epoch != Some(agent.epoch) {
                return (Err(stale_transaction()), None);
            }
            assert!(command.txn.is_none() && command.rpc.is_none() && command.sql.is_empty() && command.login.is_empty(),
                "entrada interna do Agent Raft inválida");
            let result = det::scope(command.seed, || self.apply_agent_work(command.id, agent.work));
            assert!(result.is_ok(), "falha de durabilidade do Agent Raft");
            return (Ok(ExecResult::default()), None);
        }
        let mut session = SessionState { login_name: command.login.clone(), cluster_principal_id: command.principal_id, ..Default::default() };
        if let Some(versioned) = versioned { session.current_db.clone_from(&versioned.database); }
        let mut name = None;
        if let Some(request) = command.txn {
            if state.epoch != Some(request.epoch) {
                return (Err(stale_transaction()), None);
            }
            match request.action {
                TransactionAction::Drain => {
                    for (_, txn) in std::mem::take(&mut state.transactions) { self.rollback(txn); }
                    return (Ok(ExecResult::default()), None);
                }
                TransactionAction::Disconnect => {
                    if let Some(txn) = state.transactions.get(&request.connection) {
                        if txn.login != command.login { return (Err(stale_transaction()), None); }
                    }
                    if let Some(txn) = state.transactions.remove(&request.connection) { self.rollback(txn); }
                    return (Ok(ExecResult::default()), None);
                }
                TransactionAction::Begin if state.transactions.contains_key(&request.connection) => {
                    return (Err(stale_transaction()), None);
                }
                TransactionAction::Continue | TransactionAction::Preserve => {
                    let Some(txn) = state.transactions.get(&request.connection).filter(|txn| txn.login == command.login && txn.principal_id == command.principal_id) else {
                        return (Err(stale_transaction()), None);
                    };
                    session.current_txn = Some(txn.id);
                    session.trancount = txn.count;
                    name = txn.name.clone();
                }
                TransactionAction::Begin => {}
            }
        }
        let engine = self.engine().expect("motor indisponível na autorização Raft");
        if let Err(error) = engine.auth.authorize_cluster_login(&command.login, command.principal_id) {
            if !matches!(error, CasError::Sql { .. }) { panic!("falha de armazenamento na autorização Raft"); }
            if let Some(txn) = command.txn.and_then(|request| state.transactions.remove(&request.connection)) {
                self.rollback(txn);
            }
            return (Err(error), None);
        }
        if command.txn.is_some_and(|request| matches!(request.action, TransactionAction::Preserve)) {
            return (Ok(ExecResult::default()), session.current_txn.map(|id| (id, session.trancount)));
        }
        let begin = command.txn.is_some_and(|request| matches!(request.action, TransactionAction::Begin));
        let mode = if begin { ExecutionMode::Begin(&mut name) } else { ExecutionMode::Continue(name.as_deref()) };
        let result = det::scope(command.seed, || {
            if let Some(clr) = versioned.and_then(|versioned| versioned.clr.as_ref()) {
                let result = clr.invocation.as_ref().map_or(Ok(()), |call| call.verify(&engine, &session))
                    .and_then(|()| cassql_exec::clr_raft::apply_result(&engine, &mut session, &clr.result, clr.target.as_ref()));
                assert!(!matches!(result, Err(CasError::Io(_) | CasError::Storage(_) | CasError::Serde(_)))
                    && flush_entry(&engine).is_ok(), "falha ao persistir resultado CLR Raft");
                result
            } else {
                if det::is_raft_sql_v3() {
                    let validation = validate_versioned_batch(&command.sql, command.rpc.as_ref().map(RpcValidation::Execute), false,
                        &mut SessionState::default(), true, true, true);
                    let stmt = match validation {
                        Ok(stmt) => stmt,
                        Err(error) => return Err(error),
                    };
                    let target = match &stmt {
                        Statement::DropDatabase { names, .. } => names.first(),
                        Statement::AlterDatabase { name, .. } => Some(name),
                        _ => None,
                    };
                    if let Some(database) = target {
                        if let Err(error) = cassql_exec::procedural::authorize_raft_database_ddl(&engine, &session, &stmt) {
                            assert!(!matches!(error, CasError::Io(_) | CasError::Storage(_) | CasError::Serde(_)), "falha de armazenamento na autorização de DDL Raft");
                            return Err(error);
                        }
                        // Entradas legadas permitiam DML em três partes em alguns recursos. Uma transação de outro
                        // banco também pode ter alterações pendentes aqui; a barreira cobre ambos os casos.
                        if !state.transactions.is_empty() {
                            return Err(CasError::Sql { number: 3702, message: format!("O banco '{database}' não pode mudar enquanto houver transação Raft aberta.") });
                        }
                    }
                    if cluster_resources::table_ddl_v3(&stmt) && !state.transactions.is_empty() {
                        return Err(CasError::Sql { number: 1222, message: "DDL de tabela Raft conflita com transação aberta.".into() });
                    }
                    if target.is_none() && !matches!(stmt, Statement::Commit { .. } | Statement::Rollback { .. } | Statement::SaveTran { .. }) {
                        if let Err(error) = cassql_exec::procedural::authorize_raft_database(&engine, &session, &session.current_db) {
                            assert!(!matches!(error, CasError::Io(_) | CasError::Storage(_) | CasError::Serde(_)), "falha de armazenamento na autorização do banco Raft");
                            return Err(error);
                        }
                    }
                }
                self.execute(&mut session, &command.sql, command.rpc.as_ref(), mode)
            }
        });
        let current = session.current_txn.map(|id| (id, session.trancount));
        session_changes.scope_identity = session.scope_identity.take();
        session_changes.last_identity = session.last_identity.take();
        session_changes.rowcount = result.as_ref().ok().map(|result| session.last_rowcount.max(result.rows_affected as i64));
        if let Some(request) = command.txn {
            if let Some((id, count)) = current {
                state.transactions.insert(request.connection, AppliedTransaction { login: command.login.clone(), principal_id: command.principal_id, id, count, name });
            } else {
                state.transactions.remove(&request.connection);
            }
        } else {
            assert!(current.is_none(), "transação Raft sem identificação");
        }
        if result.is_ok() && command.txn.is_none() && !state.transactions.is_empty() {
            let revoked: Vec<_> = state.transactions.iter().filter_map(|(&connection, txn)| {
                match engine.auth.authorize_cluster_login(&txn.login, txn.principal_id) {
                    Ok(()) => None,
                    Err(CasError::Sql { .. }) => Some(connection),
                    Err(_) => panic!("falha de armazenamento na autorização Raft"),
                }
            }).collect();
            for connection in revoked {
                self.rollback(state.transactions.remove(&connection).expect("transação Raft registrada"));
            }
        }
        (result, current)
    }

    fn apply_agent_work(&self, id: Uuid, work: RaftJobWork) -> CasResult<()> {
        let engine = self.engine()?;
        let engine = engine.as_ref();
        let now = det::now_utc();
        let lock_agent = || engine.agent.lock().map_err(|_| CasError::Storage("Agent indisponível".into()));
        match work {
            RaftJobWork::Start { job, schedule, due } => {
                let mut agent = lock_agent()?;
                if agent.next_raft_work(now) != Some(work) { return Ok(()); }
                let (owner, principal) = agent.raft_job_owner(job).ok_or_else(|| CasError::Storage("Proprietário de job Raft ausente.".into()))?;
                let authorized = match authorize_agent(engine, owner, principal) {
                    Ok(()) => true,
                    Err(CasError::Sql { .. }) => false,
                    Err(error) => return Err(error),
                };
                agent.start_raft_job(job, id, Some((schedule, due)), now, authorized)
            }
            RaftJobWork::Step { job, run, step } => {
                let Some(work) = lock_agent()?.raft_job_step(job, run, step)? else { return Ok(()); };
                let result = authorize_agent(engine, &work.owner, work.principal_id).and_then(|()| {
                    let stmt = validated_agent_step(engine, &work.command)?;
                    let mut session = SessionState { login_name: work.owner, cluster_principal_id: Some(work.principal_id), ..Default::default() };
                    let result = execute_scalar_rpc(engine, &mut session, &stmt)?;
                    if session.current_txn.is_some() || result.events.iter().any(|event| matches!(event, ExecEvent::Error(_))) {
                        return Err(CasError::Storage("Passo Raft terminou com efeito incerto.".into()));
                    }
                    Ok(())
                });
                let status = match result {
                    Ok(()) => JobRunStatus::Succeeded,
                    Err(CasError::Sql { .. } | CasError::Invalid(_) | CasError::Permission(_) | CasError::NotFound(_)) => JobRunStatus::Failed,
                    Err(error) => return Err(error),
                };
                flush_entry(engine)?;
                lock_agent()?.finish_raft_step(job, run, step, status, now)
            }
        }
    }
}

fn open_raft_engine(path: PathBuf, pages: usize) -> CasResult<Engine> {
    let engine = Engine::open_with_raft_recovery(path.clone(), pages)?;
    validate_raft_admin(&engine)?;
    *engine.agent.lock().unwrap() = cassql_agent::AgentManager::open_for_raft(path)?;
    Ok(engine)
}

fn validate_raft_admin(engine: &Engine) -> CasResult<()> {
    if engine.auth.get_login("sa").is_none() || engine.auth.is_using_default_sa_password() {
        return Err(CasError::Storage("Identidade administrativa ausente ou inválida no Raft.".into()));
    }
    Ok(())
}

fn authorize_agent(engine: &Engine, login: &str, id: i32) -> CasResult<()> {
    engine.auth.authorize_cluster_login(login, Some(id))?;
    if engine.auth.is_sysadmin_caller(&cassql_auth::Caller::login(login)) { return Ok(()); }
    Err(CasError::Sql { number: 15247, message: "Agent Raft exige sysadmin.".into() })
}

fn agent_step(sql: &str) -> CasResult<Statement> {
    let mut session = SessionState::default();
    let stmt = validate_batch(sql, Some(RpcValidation::Prepare("")), false, &mut session)?;
    if matches!(stmt, Statement::Query(_) | Statement::Insert { .. } | Statement::Update { .. } | Statement::Delete { .. })
        && cassql_exec::eval::preprocess_sql(sql) == sql
    {
        Ok(stmt)
    } else {
        Err(unsupported())
    }
}

fn validated_agent_step(engine: &Engine, sql: &str) -> CasResult<Statement> {
    let stmt = agent_step(sql)?;
    if let Statement::Query(query) = &stmt {
        if let SetExpr::Select(select) = &query.body {
            let cat = engine.catalog.lock().map_err(|_| CasError::Storage("Catálogo indisponível para o Agent Raft.".into()))?;
            for from in &select.from {
                let TableFactor::Table { name, .. } = &from.relation else { return Err(unsupported()); };
                if cat.get_table_in_db("master", "dbo", name.name()).is_none() { return Err(unsupported()); }
            }
        }
    } else {
        validate_raft_dml(engine, &stmt)?;
    }
    if cassql_exec::eval::preprocess_sql_with_catalog(engine, &SessionState::default(), sql) != sql {
        return Err(unsupported());
    }
    Ok(stmt)
}

enum ExecutionMode<'a> {
    Read,
    Begin(&'a mut Option<String>),
    Continue(Option<&'a str>),
}

enum SqlFormat { Legacy, V2, V3 }

fn flush_entry(engine: &Engine) -> CasResult<()> {
    engine.wal.lock().unwrap().flush()?;
    let mut catalog = engine.catalog.lock().unwrap();
    catalog.flush_pending()?;
    // O marcador indexes.dirty permite reconstruir os índices a partir do heap.
    // Imagens, recuperação e parada limpa fazem o checkpoint completo na fronteira.
    catalog.storage().commit_flush()
}

const SHARD_PARTICIPANTS_FILE: &str = "shard-participants.json";
const MAX_PARTICIPANT_RECORDS: usize = 2048;
const MAX_PARTICIPANT_FILE_BYTES: usize = 512 * 1024;

fn shard_busy() -> CasError {
    CasError::Sql { number: 1222, message: "Shard reservado até a finalização da transação distribuída".into() }
}

fn end_shard_session(session: &mut SessionState) {
    session.current_txn = None;
    session.cluster_txn_index = None;
    session.trancount = 0;
}

fn participant_records(engine: &Engine) -> CasResult<ParticipantRecords> {
    let Some(file) = checkpoint_file(&engine.data_dir, SHARD_PARTICIPANTS_FILE, false)? else {
        return Ok(BTreeMap::new());
    };
    if file.metadata()?.len() > MAX_PARTICIPANT_FILE_BYTES as u64 { return Err(unclean()); }
    let records: ParticipantRecords = serde_json::from_reader(std::io::BufReader::new(file))?;
    if records.len() > MAX_PARTICIPANT_RECORDS || records.iter().any(|(id, record)| id.is_nil()
        || (record.decision.is_none() && record.plan.is_none()) || (record.released && record.decision.is_none())
        || (record.decision.is_some() && record.plan.is_some()))
    { return Err(unclean()); }
    Ok(records)
}

fn participant_busy(engine: &Engine) -> CasResult<bool> {
    Ok(participant_records(engine)?.values().any(|record| !record.released))
}

fn save_participant_records(engine: &Engine, records: &ParticipantRecords) -> CasResult<()> {
    let target = engine.data_dir.join(SHARD_PARTICIPANTS_FILE);
    let path = target.with_extension("tmp");
    let bytes = serde_json::to_vec(records)?;
    if bytes.len() > MAX_PARTICIPANT_FILE_BYTES { return Err(unclean()); }
    let mut file = File::create(&path)?;
    file.write_all(&bytes)?;
    file.sync_all()?;
    drop(file);
    cassql_catalog::move_restore_file(&path, &target, true)?;
    cassql_catalog::sync_restore_dir(&engine.data_dir)
}

impl Applier for Machine {
    fn shard_group(&self) -> Option<u64> { self.shard_group }
    fn authorize_replacement(&self, operator: &ReplacementOperator) -> bool {
        self.engine().is_ok_and(|engine| {
            engine.auth.authorize_cluster_login(&operator.login, Some(operator.principal_id)).is_ok()
                && engine.auth.has_server_permission(&cassql_auth::Caller::login(&operator.login), cassql_auth::Permission::ControlServer)
        })
    }

    fn snapshots_enabled(&self) -> bool { self.snapshots }

    fn supports_sql_v2(&self) -> bool { self.snapshots && self.shard_group.is_none() }

    fn sql_v2_enabled(&self) -> bool {
        self.engine().is_ok_and(|engine| engine.catalog.lock().unwrap().storage_ref().is_new_format())
    }

    fn apply_sql_v2(&self, index: u64, epoch: LeaderEpoch, payload: &[u8]) {
        assert!(self.supports_sql_v2(), "SQL V2 fora do grupo Raft compatível");
        let mut command: VersionedCommand = serde_json::from_slice(payload).expect("entrada SQL Raft V2 inválida");
        cassql_exec::clr_raft::with_inspections(std::mem::take(&mut command.inspections), || {
            self.apply_command(index, epoch, Some((&command.command, Some(&command))));
        });
    }

    fn supports_sql_v3(&self) -> bool { self.supports_sql_v2() }

    fn supports_sql_v4(&self) -> bool { self.supports_sql_v2() }
    fn seed_sql_v4(&self) -> bool { self.seed_v4 }
    fn validate_sql_v4(&self, entry: &cassql_cluster::SqlV4) -> CasResult<()> {
        self.decode_sql_v4(entry)?;
        if !self.gate.lock().map_err(|_| unclean())?.transactions.is_empty() { return Err(sql_v4::legacy_transaction()); }
        Ok(())
    }
    fn apply_sql_v4(&self, index: u64, entry: &cassql_cluster::SqlV4, policy_index: u64) -> std::io::Result<()> {
        self.apply_v4_body(index, entry, policy_index)
    }

    fn sql_v3_enabled(&self) -> bool {
        self.engine().is_ok_and(|engine| engine.catalog.lock().unwrap().storage_ref().raft_sql_v3_enabled())
    }

    fn apply_sql_v3(&self, index: u64, epoch: LeaderEpoch, payload: &[u8]) {
        assert!(self.supports_sql_v3(), "SQL V3 fora do grupo Raft compatível");
        let command: VersionedCommand = serde_json::from_slice(payload).expect("entrada SQL Raft V3 inválida");
        assert!(command.broker.is_none() && command.inspections.is_empty() && command.clr.is_none(), "entrada SQL Raft V3 inválida");
        det::raft_sql_v3_scope(index, || self.apply_command(index, epoch, Some((&command.command, Some(&command)))));
    }

    fn prepare_recovery(&self, input: File, epoch: LeaderEpoch) -> std::io::Result<Box<dyn SnapshotRecovery>> {
        Ok(Box::new(self.stage_recovery(input, epoch)?))
    }

    fn resume_recovery(&self, proof: &RecoveryProof, index: u64, epoch: LeaderEpoch) -> std::io::Result<bool> {
        let path = self.data_dir.join(format!("engine-{}", proof.generation));
        let metadata = match path.symlink_metadata() {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error),
        };
        if !metadata.is_dir() || !is_plain_entry(&metadata) { return Err(std::io::Error::other("Geração de recuperação SQL inválida")); }
        // Queda depois de refazer os índices e antes de gravá-los: o snapshot dá uma geração nova, já sem o marcador.
        if path.join("indexes.dirty").try_exists()? { return Ok(false); }
        if recovery_files(&path).map_err(std::io::Error::other)? != proof.files { return Ok(false); }
        verify_checkpoint_wal(&path).map_err(std::io::Error::other)?;
        let mut engine = Engine::open_verified_raft_checkpoint(path, self.buffer_pool_pages).map_err(std::io::Error::other)?;
        self.configure_clr(&mut engine);
        validate_raft_admin(&engine).map_err(std::io::Error::other)?;
        let mut state = self.gate.lock().map_err(|_| std::io::Error::other("Aplicador Raft indisponível"))?;
        let mut active = self.engine.lock().map_err(|_| std::io::Error::other("Motor Raft indisponível"))?;
        require_idle_engine(&active)?;
        let selected = engine_selector(&self.data_dir).map_err(std::io::Error::other)?;
        if !selected.is_some_and(|selector| {
            selector.generation == proof.generation && selector.index == index && selector.term == epoch.term && selector.leader == epoch.node_id
        }) {
            select_engine(&self.data_dir, proof.generation, index, epoch)?;
        }
        cassql_catalog::sync_restore_dir(&self.data_dir).map_err(std::io::Error::other)?;
        state.epoch = Some(epoch);
        *active = Some(Arc::new(engine));
        drop((active, state));
        // A única prova de state.raft é a que acabou de selecionar o motor.
        self.generations.mark(&self.data_dir, Some(proof.generation), Some(proof.generation));
        Ok(true)
    }

    fn verify_snapshot_startup(&self, boundary: Option<(u64, LeaderEpoch)>) -> std::io::Result<()> {
        if let Some(active) = engine_selector(&self.data_dir).map_err(std::io::Error::other)? {
            if !boundary.is_some_and(|(index, epoch)| index >= active.index
                && (epoch.term, epoch.node_id) >= (active.term, active.leader)
                && (index != active.index || (epoch.term, epoch.node_id) == (active.term, active.leader)))
            { return Err(std::io::Error::other("Geração SQL não corresponde ao progresso Raft.")); }
        }
        if let Some((format, _)) = cassql_core::version::open_catalog_json(&active_engine_dir(&self.data_dir).map_err(std::io::Error::other)?)
            .map_err(std::io::Error::other)? {
            if format == cassql_core::version::RAFT_SQL_V3_CATALOG_FORMAT && !self.supports_sql_v3() {
                return Err(std::io::Error::other("A geração SQL requer suporte a Raft V3"));
            }
        }
        Ok(())
    }

    fn mark_generations_on_open(&self, recovery_generation: Option<Uuid>) {
        self.generations.mark(&self.data_dir, None, recovery_generation);
    }

    fn apply(&self, index: u64, payload: &[u8]) {
        self.apply_committed(index, LeaderEpoch { term: 0, node_id: 0 }, Some(payload));
    }

    fn apply_committed(&self, index: u64, epoch: LeaderEpoch, payload: Option<&[u8]>) {
        let command = payload.map(|payload| serde_json::from_slice::<Command>(payload).expect("entrada SQL Raft inválida"));
        self.apply_command(index, epoch, command.as_ref().map(|command| (command, None)));
    }

    fn capture_snapshot(&self, output: &mut dyn Write) -> std::io::Result<bool> {
        let SnapshotCapture::Background(write) = self.begin_snapshot()? else { return Ok(false); };
        write(output)?;
        Ok(true)
    }

    fn begin_snapshot(&self) -> std::io::Result<SnapshotCapture> {
        static DEFERRED: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let state = match self.gate.try_lock() {
            Ok(state) => state,
            Err(std::sync::TryLockError::WouldBlock) => return Ok(SnapshotCapture::Deferred),
            Err(std::sync::TryLockError::Poisoned(_)) => return Err(std::io::Error::other("motor Raft indisponível")),
        };
        let Some(_leader) = self.v4_leader.snapshot_guard()? else { return Ok(SnapshotCapture::Deferred); };
        if !state.transactions.is_empty() {
            // Sem snapshot o log não é compactado; avisa antes que o limite de admissão recuse escritas.
            let deferred = DEFERRED.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
            if deferred.is_power_of_two() && deferred >= 8 {
                tracing::warn!(deferred, open = state.transactions.len(),
                    "Snapshot Raft adiado por transações abertas; o log continua crescendo até o limite de admissão");
            }
            return Ok(SnapshotCapture::Deferred);
        }
        DEFERRED.store(0, std::sync::atomic::Ordering::Relaxed);
        let engine = self.engine().map_err(std::io::Error::other)?;
        if !flush_snapshot_boundary(&engine).map_err(std::io::Error::other)? { return Ok(SnapshotCapture::Deferred); }
        let catalog = engine.catalog.lock().map_err(|_| std::io::Error::other("catálogo Raft indisponível"))?;
        let v2 = self.shard_group.is_none() && catalog.storage_ref().is_new_format();
        let group = self.shard_group;
        let wal = cassql_wal::checkpoint_image().map_err(std::io::Error::other)?;
        let mut total = 1024 * 1024 + wal.len() as u64;
        let mut files = Vec::new();
        for &(name, required) in engine_checkpoint_files(group, v2).filter(|&&(name, _)| name != "caswal.log") {
            if let Some(meta) = checkpoint_metadata(&engine.data_dir, name, required).map_err(std::io::Error::other)? {
                total = total.checked_add(meta.len()).ok_or_else(|| std::io::Error::other("Tamanho da captura Raft inválido."))?;
                if name != "casdata.db" { files.push(name); }
            }
        }
        // Imagem completa, pior caso de páginas preservadas e cópia dos metadados sem hard link.
        let needed = total.checked_mul(2).ok_or_else(|| std::io::Error::other("Tamanho da captura Raft inválido."))?;
        use std::sync::atomic::Ordering::Relaxed;
        if let Err(error) = cassql_cluster::check_disk_space(&engine.data_dir, needed) {
            if !self.capture_space_warned.swap(true, Relaxed) {
                tracing::warn!(%error, "Captura de snapshot Raft adiada: espaço livre insuficiente ou indisponível");
            }
            return Ok(SnapshotCapture::Deferred);
        }
        self.capture_space_warned.store(false, Relaxed);
        let metadata = CaptureMetadata::create(&engine.data_dir, &files)?;
        let heap = catalog.storage_ref().begin_heap_snapshot()?;
        let sources = (heap, metadata, self.generations.captures.clone());
        Ok(SnapshotCapture::Background(Box::new(move |output| {
            let (heap, captured, pin) = sources;
            let _pin = pin;
            let metadata = captured;
            let mut heap = Some(heap);
            if let Some(group) = group {
                output.write_all(SHARD_IMAGE_HEADER)?;
                output.write_all(&group.to_le_bytes())?;
            } else {
                output.write_all(if v2 { ENGINE_IMAGE_HEADER_V2 } else { ENGINE_IMAGE_HEADER })?;
            }
            for &(name, required) in engine_checkpoint_files(group, v2) {
                match name {
                    "casdata.db" => {
                        let heap = heap.take().expect("heap único na imagem Raft");
                        output.write_all(&heap.len_bytes().to_le_bytes())?;
                        heap.write_to(output)?;
                    }
                    "caswal.log" => {
                        output.write_all(&(wal.len() as u64).to_le_bytes())?;
                        output.write_all(&wal)?;
                    }
                    _ => {
                        let Some(mut file) = checkpoint_file(&metadata.0, name, required).map_err(std::io::Error::other)? else {
                            output.write_all(&u64::MAX.to_le_bytes())?;
                            continue;
                        };
                        let len = file.metadata()?.len();
                        output.write_all(&len.to_le_bytes())?;
                        if std::io::copy(&mut (&mut file).take(len), output)? != len || file.read(&mut [0])? != 0 {
                            return Err(std::io::Error::other("arquivo mudou durante captura de checkpoint Raft"));
                        }
                    }
                }
            }
            Ok(())
        })))
    }

    fn snapshot_install_bytes(&self, len: u64) -> std::io::Result<u64> {
        check_engine_generation_namespace(&self.data_dir)?;
        snapshot_generation_bytes(len)
    }

    fn prepare_snapshot(&self, input: File, slot: Arc<OwnedSemaphorePermit>, deadline: tokio::time::Instant) -> SnapshotPreparation<'_> {
        let group = self.shard_group;
        let clr = self.clr.clone();
        self.prepare_sql_snapshot(input, slot, deadline, move |root, pages, input| {
            let mut candidate = stage_checkpoint(root, pages, input, group)?;
            if let Some((config, logs)) = clr {
                Arc::get_mut(candidate.engine.as_mut().expect("checkpoint validado")).expect("motor ainda privado").configure_clr(config, logs);
            }
            Ok(candidate)
        })
    }
}

impl Machine {
    fn apply_command(&self, index: u64, epoch: LeaderEpoch, entry: Option<(&Command, Option<&VersionedCommand>)>) {
        if self.v4_leader.tracks_epoch() {
            let engine = self.engine().expect("motor Raft indisponível na troca de época");
            self.v4_leader.clear_counter_epoch(&engine, Some(epoch)).expect("contadores SQL Raft V4 indisponíveis");
        }
        self.v4_leader.observe_epoch(epoch).expect("fim de época SQL Raft V4 indisponível");
        let _legacy = entry.map(|_| self.v4_leader.before_legacy().expect("drenagem da execução SQL Raft V4 indisponível"));
        let mut state = self.gate.lock().expect("aplicação Raft interrompida");
        if state.epoch != Some(epoch) {
            for (_, txn) in std::mem::take(&mut state.transactions) { self.rollback(txn); }
            state.epoch = Some(epoch);
        }
        let Some((command, versioned)) = entry else { return; };
        let mut session_changes = SessionChanges::default();
        let mut apply = || {
            if let Some(versioned) = versioned {
                det::scope(command.seed, || {
                    let engine = self.engine()?;
                    if det::is_raft_sql_v3() { engine.catalog.lock().unwrap().storage().enable_raft_sql_v3() }
                    else { engine.ensure_new_format() }
                }).expect("falha ao persistir formato SQL Raft");
                if let Some(work) = &versioned.broker {
                    let result = if state.transactions.is_empty() {
                        let engine = self.engine().expect("motor indisponível para manutenção do Broker Raft");
                        let result = det::scope(command.seed, || cassql_exec::broker_raft::apply_work(&engine,
                            &mut SessionState { lock_timeout: 0, ..Default::default() }, work, cluster_resources::activation_body));
                        assert!(!matches!(result, Err(CasError::Io(_) | CasError::Storage(_) | CasError::Serde(_)))
                            && flush_entry(&engine).is_ok(), "falha ao persistir manutenção do Broker Raft");
                        result
                    } else {
                        Err(CasError::Sql { number: 1222, message: "Manutenção do Broker Raft adiada por transação aberta.".into() })
                    };
                    return (result.map(|()| ExecResult::default()), None);
                }
            }
            self.ordered(&mut state, command, versioned, &mut session_changes)
        };
        let result = if versioned.is_some() && !det::is_raft_sql_v3() { det::raft_sql_v2_scope(index, apply) } else { apply() };
        if let Some(reply) = self.pending.lock().unwrap().remove(&command.id) {
            let _ = reply.send((index, result, session_changes));
        }
    }

    fn stage_recovery(&self, input: File, epoch: LeaderEpoch) -> std::io::Result<SqlRecovery> {
        // A abertura já marcou as órfãs com o progresso autenticado, sem atingir a prova existente.
        self.generations.retry(&self.data_dir, self.clr.as_ref().map(|(_, logs)| logs.as_path()));
        cassql_cluster::check_disk_space(&self.data_dir, snapshot_generation_bytes(input.metadata()?.len())?)?;
        let mut candidate = stage_checkpoint(&self.data_dir, self.buffer_pool_pages, input, self.shard_group)?;
        self.configure_clr(Arc::get_mut(candidate.engine.as_mut().expect("checkpoint validado")).expect("motor ainda privado"));
        let replay = Machine { shard_group: self.shard_group, ..Machine::for_raft(candidate.path.clone(), self.buffer_pool_pages) };
        *replay.engine.lock().unwrap() = candidate.engine.take();
        replay.gate.lock().unwrap().epoch = Some(epoch);
        Ok(SqlRecovery { replay, candidate, root: self.data_dir.clone(), engine: self.engine.clone(), gate: self.gate.clone(),
            generations: self.generations.clone() })
    }

    fn prepare_sql_snapshot(
        &self, input: File, slot: Arc<OwnedSemaphorePermit>, deadline: tokio::time::Instant,
        stage: impl FnOnce(&Path, usize, File) -> std::io::Result<EngineCandidate> + Send + 'static,
    ) -> SnapshotPreparation<'_> {
        Box::pin(async move {
            let root = self.data_dir.clone();
            let pages = self.buffer_pool_pages;
            // No cancelamento, o resultado do worker é descartado antes de liberar a vaga.
            let (candidate, _slot) = tokio::task::spawn_blocking(move || (stage(&root, pages, input), slot))
                .await.map_err(std::io::Error::other)?;
            let candidate = candidate?;
            if tokio::time::Instant::now() >= deadline {
                return Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "Preparação de snapshot SQL Raft expirada."));
            }
            let (connections, admission) = tokio::time::timeout(SHUTDOWN_TRANSACTION_WAIT, async {
                let connections = self.tds.pause().await.map_err(std::io::Error::other)?;
                let admission = self.tds_admission.clone().write_owned().await;
                Ok::<_, std::io::Error>((connections, admission))
            }).await.map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "Drenagem TDS para snapshot expirada."))??;
            Ok(Some(Box::new(SqlSnapshot { candidate, root: self.data_dir.clone(), engine: self.engine.clone(),
                gate: self.gate.clone(), generations: self.generations.clone(),
                transactions: self.connections.clone(), v4_leader: self.v4_leader.clone(), connections, _admission: admission }) as Box<dyn PreparedSnapshot>))
        })
    }
}

struct Backend {
    node: Arc<ClusterNode>,
    machine: Arc<Machine>,
    routing: Option<Arc<Routing>>,
    sharding: Option<Arc<Sharding>>,
}

struct Sharding {
    group: u64,
    coordinator: u64,
    nodes: BTreeMap<u64, Vec<ShardPeerId>>,
    transport: ShardTransport,
    sessions: tokio::sync::Mutex<HashMap<Uuid, BufferedShardTransaction>>,
    coordinator_gate: tokio::sync::Mutex<()>,
}

struct BufferedShardTransaction {
    id: Uuid,
    epoch: LeaderEpoch,
    writes: Vec<ShardSqlRequest>,
    bytes: usize,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ShardSqlRequest {
    id: Uuid,
    group: u64,
    table: String,
    map: TablePartitionMap,
    columns: Vec<cassql_catalog::ColumnMeta>,
    key: i32,
    login: String,
    principal_id: i32,
    sql: String,
    rpc: Option<RpcParameters>,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ShardPlan {
    writes: Vec<ShardSqlRequest>,
    seed: DetSeed,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
enum ParticipantAction {
    Prepare(ShardPlan),
    Finish(ShardDecision),
    Release(ShardDecision),
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ParticipantRecord {
    plan: Option<ShardPlan>,
    decision: Option<ShardDecision>,
    released: bool,
}

type ParticipantRecords = BTreeMap<Uuid, ParticipantRecord>;

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ShardMapRequest {
    table: String,
    map: TablePartitionMap,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
enum ShardCommand {
    Map(ShardMapRequest),
    CreateTable(String),
    Participant { transaction: Uuid, action: ParticipantAction },
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
enum ShardRequest {
    Sql(ShardSqlRequest),
    SetMap(ShardMapRequest),
    CreateTable(String),
    Participant { transaction: Uuid, action: ParticipantAction },
    Decision { transaction: Uuid },
    Leader,
    Snapshot,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
enum ShardResponse {
    Follower,
    Rows(Vec<cassql_exec::ResultSet>),
    Ack,
    Decision { decision: Option<ShardDecision>, finalization_confirmed: bool },
    Leader(u64),
    Error(i32, String),
}

impl ShardResponse {
    fn error(error: &CasError) -> Self {
        let (number, _, _, message) = cassql_exec::classify_error(error);
        Self::Error(number, message)
    }

    fn outcome(self) -> CasResult<ExecResult> {
        match self {
            Self::Rows(sets) => {
                let mut result = ExecResult::default();
                for set in sets { result.push_result_set(set); }
                Ok(result)
            }
            Self::Ack => Ok(ExecResult::default()),
            Self::Decision { .. } | Self::Leader(_) => Err(unsupported()),
            Self::Error(number, message) => Err(CasError::Sql { number, message }),
            Self::Follower => Err(not_leader()),
        }
    }
}

fn explicit_shard_key(stmt: &Statement, values: &HashMap<String, SqlValue>, key_column: &str) -> CasResult<i32> {
    fn variable(name: &str, values: &HashMap<String, SqlValue>) -> Option<i32> {
        match values.get(&name.to_ascii_lowercase())? {
            SqlValue::I32(integer) => Some(*integer),
            _ => None,
        }
    }

    fn value(expr: &Expr, values: &HashMap<String, SqlValue>) -> Option<i32> {
        match expr {
            Expr::Literal(Literal::Int(integer)) => i32::try_from(*integer).ok(),
            Expr::Variable(name) => variable(name, values),
            Expr::Unary { op, expr } if matches!(op, UnaryOp::Plus | UnaryOp::Minus) => {
                let integer = match expr.as_ref() {
                    Expr::Literal(Literal::Int(integer)) => *integer,
                    Expr::Variable(name) => i64::from(variable(name, values)?),
                    _ => return None,
                };
                i32::try_from(if *op == UnaryOp::Minus { integer.checked_neg()? } else { integer }).ok()
            }
            _ => None,
        }
    }

    match stmt {
        Statement::Insert { columns, source: InsertSource::Values(rows), .. } => {
            let mut keys = columns.iter().enumerate().filter(|(_, name)| name.eq_ignore_ascii_case(key_column));
            let (index, _) = keys.next().ok_or_else(unsupported)?;
            if keys.next().is_some() || rows.is_empty() { return Err(unsupported()); }
            let mut rows = rows.iter().map(|row| {
                if row.len() != columns.len() { return None; }
                value(&row[index], values)
            });
            let key = rows.next().flatten().ok_or_else(unsupported)?;
            if rows.any(|row| row != Some(key)) { return Err(unsupported()); }
            Ok(key)
        }
        Statement::Query(query) => {
            let SetExpr::Select(select) = &query.body else { return Err(unsupported()); };
            let [from] = select.from.as_slice() else { return Err(unsupported()); };
            let TableFactor::Table { alias: None, .. } = &from.relation else { return Err(unsupported()); };
            if !from.joins.is_empty() { return Err(unsupported()); }
            let Some(Expr::Binary { left, op: BinOp::Eq, right }) = select.where_clause.as_ref() else { return Err(unsupported()); };
            let is_key = |expr: &Expr| matches!(expr, Expr::Identifier(name) if name.eq_ignore_ascii_case(key_column));
            if is_key(left) { value(right, values).ok_or_else(unsupported) }
            else if is_key(right) { value(left, values).ok_or_else(unsupported) }
            else { Err(unsupported()) }
        }
        _ => Err(unsupported()),
    }
}

fn shard_statement_table(stmt: &Statement) -> CasResult<&ObjectName> {
    match stmt {
        Statement::Insert { table, .. } => Ok(table),
        Statement::Query(query) => {
            let SetExpr::Select(select) = &query.body else { return Err(unsupported()); };
            let [from] = select.from.as_slice() else { return Err(unsupported()); };
            let TableFactor::Table { name, .. } = &from.relation else { return Err(unsupported()); };
            Ok(name)
        }
        _ => Err(unsupported()),
    }
}

fn apply_shard_ddl(engine: &Engine, sql: &str, seed: DetSeed) -> CasResult<ExecResult> {
    if sql.len() > MAX_BATCH_BYTES || cassql_exec::eval::preprocess_sql(sql) != sql { return Err(unsupported()); }
    let tokens = cassql_sql_lexer::tokenize(sql).map_err(|_| unsupported())?;
    if tokens.contains(&Token::Go) { return Err(unsupported()); }
    let statements = cassql_sql_parser::parse_sql(sql).map_err(|_| unsupported())?;
    let [Statement::CreateTable { name, columns, constraints, ledger: None }] = statements.as_slice() else { return Err(unsupported()); };
    use cassql_sql_parser::TableConstraint;
    if !table(name) || columns.is_empty() || !columns.iter().all(|column| {
        identifier(&column.name) && matches!(column.data_type, Some(DataType::Int)) && column.computed.is_none() && column.generated.is_none()
            && column.constraints.iter().all(|item| matches!(item, ColumnConstraint::Null | ColumnConstraint::NotNull | ColumnConstraint::PrimaryKey { .. }))
    }) || !constraints.iter().all(|item| matches!(item, TableConstraint::PrimaryKey { .. })) {
        return Err(unsupported());
    }
    let mut column_names = HashSet::new();
    let mut primary_keys = Vec::new();
    let mut expected_columns = Vec::with_capacity(columns.len());
    for column in columns {
        if !column_names.insert(column.name.to_ascii_lowercase()) { return Err(unsupported()); }
        let mut nullable = true;
        for item in &column.constraints {
            nullable = matches!(item, ColumnConstraint::Null);
            if let ColumnConstraint::PrimaryKey { clustered } = item {
                primary_keys.push((column.name.as_str(), None, clustered.unwrap_or(true)));
            }
        }
        expected_columns.push((column.name.as_str(), nullable));
    }
    for constraint in constraints {
        let TableConstraint::PrimaryKey { name: pk_name, clustered, columns } = constraint else { unreachable!() };
        let [column] = columns.as_slice() else { return Err(unsupported()); };
        let Expr::Identifier(key) = &column.expr else { return Err(unsupported()); };
        if !column_names.contains(&key.to_ascii_lowercase()) { return Err(unsupported()); }
        primary_keys.push((key.as_str(), pk_name.as_deref(), clustered.unwrap_or(true)));
    }
    let [(key, pk_name, clustered)] = primary_keys.as_slice() else { return Err(unsupported()); };
    let catalog = engine.catalog.lock().map_err(|_| unclean())?;
    if let Some(existing) = catalog.get_table_in_db("master", "dbo", name.name()) {
        let generated_name = format!("PK_{}", name.name());
        let expected_pk = pk_name.unwrap_or(&generated_name);
        let same_columns = existing.columns.len() == expected_columns.len()
            && existing.columns.iter().zip(expected_columns).all(|(actual, (name, nullable))| {
                let is_pk = name.eq_ignore_ascii_case(key);
                actual.name.eq_ignore_ascii_case(name) && actual.type_name.eq_ignore_ascii_case("int")
                    && actual.is_pk == is_pk && actual.nullable == (nullable && !is_pk)
                    && !actual.is_identity && actual.default_expr.is_none() && actual.computed_expr.is_none() && actual.user_type.is_none()
            });
        let same_key = matches!(existing.constraints.as_slice(), [pk] if !pk.is_disabled
            && pk.name.eq_ignore_ascii_case(expected_pk)
            && matches!(&pk.kind, cassql_catalog::ConstraintKind::PrimaryKey { columns, is_clustered }
                if is_clustered == clustered && matches!(columns.as_slice(), [column] if column.eq_ignore_ascii_case(key))));
        if same_columns && same_key { return Ok(ExecResult::default()); }
        return Err(CasError::Sql { number: 2714, message: "A tabela já existe com definição diferente no shard".into() });
    }
    drop(catalog);
    let mut session = SessionState::default();
    let result = det::scope(seed, || engine.execute_in_session_strict(&mut session, sql))?;
    flush_entry(engine)?;
    Ok(result)
}

fn shard_sql_route(engine: &Engine, request: &ShardSqlRequest) -> CasResult<bool> {
    if request.id.is_nil() || cassql_exec::eval::preprocess_sql(&request.sql) != request.sql {
        return Err(unsupported());
    }
    let mut session = SessionState { login_name: request.login.clone(), cluster_principal_id: Some(request.principal_id), ..Default::default() };
    let stmt = validate_batch_inner(&request.sql, request.rpc.as_ref().map(RpcValidation::Execute), false, &mut session, false, false)?;
    let name = shard_statement_table(&stmt)?;
    if !name.name().eq_ignore_ascii_case(&request.table) { return Err(unsupported()); }
    let map = &request.map;
    let key = explicit_shard_key(&stmt, &session.variables, &map.key_column)?;
    if key != request.key || map.group_for_key(map.version, key) != Some(request.group) { return Err(unsupported()); }
    engine.auth.authorize_cluster_login(&request.login, Some(request.principal_id))?;
    Ok(matches!(stmt, Statement::Query(_)))
}

struct Routing {
    write: Targets,
    read: Targets,
    names: BTreeMap<u64, String>,
    tls: RoutingTlsConfig,
    /// Destino verificado por (modo, líder): evita DNS e TLS a cada logon redirecionado.
    verified: Mutex<HashMap<(bool, u64), (u64, std::time::Instant)>>,
}

#[derive(Clone)]
struct ConnectionTransaction {
    epoch: LeaderEpoch,
    login: String,
    life: std::sync::Weak<Uuid>,
}

impl ClusterSql for Backend {
    fn routing_target_verified<'a>(&'a self, read_only: bool) -> Pin<Box<dyn Future<Output = CasResult<Option<ClusterRoutingTarget>>> + Send + 'a>> {
        Box::pin(async move {
            let Some(routing) = &self.routing else { return Ok(None); };
            self.node.authorize_read(PROPOSE_TIMEOUT).await?;
            let leader = self.node.current_leader().ok_or_else(not_leader)?;
            let nodes = if read_only { routing.read.nodes(&self.node) } else { routing.write.nodes(&self.node) };
            let preferred = nodes.keys().copied().filter(|id| read_only && *id != leader);
            const VERIFIED_FOR: Duration = Duration::from_secs(30);
            let cached = routing.verified.lock().unwrap_or_else(|error| error.into_inner()).get(&(read_only, leader))
                .filter(|(_, at)| at.elapsed() < VERIFIED_FOR).map(|(id, _)| *id);
            if let Some(id) = cached {
                if let Some((address, name)) = nodes.get(&id).zip(routing.names.get(&id)) {
                    if self.node.current_leader() == Some(leader) && self.node.is_voter(id) {
                        return Ok(Some(ClusterRoutingTarget { server: name.clone(), port: address.port() }));
                    }
                }
                routing.verified.lock().unwrap_or_else(|error| error.into_inner()).remove(&(read_only, leader));
            }
            for id in preferred.take(2).chain([leader]) {
                let Some((address, name)) = nodes.get(&id).zip(routing.names.get(&id)) else { continue; };
                let resolved = tokio::time::timeout(Duration::from_secs(2), tokio::net::lookup_host((name.as_str(), address.port()))).await;
                let Ok(Ok(mut resolved)) = resolved else { continue; };
                let ip = address.ip().to_canonical();
                if resolved.next().is_none_or(|entry| entry.ip().to_canonical() != ip)
                    || !resolved.all(|entry| entry.ip().to_canonical() == ip)
                { continue; }
                if verify_routing_tls(*address, name, routing.tls.clone()).await.is_ok() {
                    self.node.authorize_read(PROPOSE_TIMEOUT).await?;
                    if self.node.current_leader() != Some(leader) || !self.node.is_voter(id) { return Err(not_leader()); }
                    let mut verified = routing.verified.lock().unwrap_or_else(|error| error.into_inner());
                    verified.retain(|(_, cached_leader), _| *cached_leader == leader);
                    verified.insert((read_only, leader), (id, std::time::Instant::now()));
                    return Ok(Some(ClusterRoutingTarget { server: name.clone(), port: address.port() }));
                }
            }
            Err(CasError::Protocol("Nenhum destino de Routing autenticado e disponível".into()))
        })
    }

    fn read_intent_target<'a>(&'a self, database: &'a str) -> Pin<Box<dyn Future<Output = CasResult<cassql_net::server::ReadRoute>> + Send + 'a>> {
        Box::pin(self.group_read_target(database))
    }

    fn login<'a>(&'a self, name: &'a str, password: &'a str) -> ClusterLogin<'a> {
        Box::pin(async move {
            let (name, password) = (name.to_owned(), password.to_owned());
            self.read_on_machine(move |machine| {
                let _gate = machine.gate.lock().map_err(|_| CasError::Storage("autorização Raft indisponível".into()))?;
                machine.engine()?.auth.authenticate_cluster(&name, &password)
            }).await
        })
    }

    fn authorize_session<'a>(&'a self, session: &'a SessionState, _read_only: bool) -> ClusterReset<'a> {
        Box::pin(async move {
            let id = authenticated_id(session)?;
            let (mut session, node) = (session.clone(), self.node.clone());
            self.read_on_machine(move |machine| {
                let _gate = machine.gate.lock().map_err(|_| CasError::Storage("autorização Raft indisponível".into()))?;
                let engine = machine.engine()?;
                session.user_databases_refused = availability::refusal(&engine, &node, session.read_intent)?;
                engine.auth.authorize_cluster_login(&session.login_name, Some(id))?;
                cassql_exec::procedural::authorize_raft_database(&engine, &session, &session.current_db)
            }).await
        })
    }

    fn open_database<'a>(&'a self, session: &'a mut SessionState, database: &'a str) -> ClusterReset<'a> {
        Box::pin(async move {
            let id = authenticated_id(session)?;
            let mut caller = session.clone();
            let (database, node) = (database.to_owned(), self.node.clone());
            session.current_db = self.read_on_machine(move |machine| {
                let _gate = machine.gate.lock().map_err(|_| unclean())?;
                let engine = machine.engine()?;
                caller.user_databases_refused = availability::refusal(&engine, &node, caller.read_intent)?;
                engine.auth.authorize_cluster_login(&caller.login_name, Some(id))?;
                cassql_exec::procedural::use_raft_database(&engine, &mut caller, &database)
            }).await?;
            Ok(())
        })
    }

    fn batch<'a>(&'a self, connection: &'a Arc<Uuid>, session: &'a mut SessionState, sql: String, read_only: bool) -> ClusterBatch<'a> {
        if self.sharding.is_some() {
            return Box::pin(async move { self.submit_shard_sql(connection, session, sql, None, read_only).await });
        }
        if let Some(json) = sql.trim().strip_prefix("EXEC cassql_replace_raft_node ") {
            let json = json.to_owned();
            return Box::pin(async move { self.replace_raft_node(session, &json, read_only).await });
        }
        if let Some(json) = sql.trim().strip_prefix("EXEC cassql_rotate_raft_leaf ") {
            let json = json.to_owned();
            return Box::pin(async move {
                if read_only || session.current_txn.is_some() || !self.node.is_leader() || json.len() > 2048 {
                    return Err(unsupported());
                }
                let intent: cassql_cluster::LeafRotation = serde_json::from_str(&json)
                    .map_err(|_| CasError::Invalid("Pedido de rotação de folha Raft inválido".into()))?;
                let operator = ReplacementOperator { login: session.login_name.clone(), principal_id: authenticated_id(session)? };
                let checked = operator.clone();
                self.read_on_machine(move |machine| {
                    let _gate = machine.gate.lock().map_err(|_| unclean())?;
                    if machine.authorize_replacement(&checked) { Ok(()) }
                    else { Err(CasError::Permission("Rotação Raft exige CONTROL SERVER efetivo".into())) }
                }).await?;
                self.node.rotate_leaf(intent, operator, REPLACEMENT_WAIT).await?;
                Ok(ExecResult { info_messages: vec!["Rotação de folha Raft confirmada.".into()], ..Default::default() })
            });
        }
        if enables_v4(&sql) { return Box::pin(async move { self.enable_raft_v4(session, read_only).await }); }
        self.dispatch(connection, session, sql, read_only, None)
    }

    fn full_sql(&self) -> bool { self.sharding.is_none() && self.node.sql_v4_enabled() }

    fn cancelable_batch(&self, sql: &str) -> bool {
        if admin_command(sql) { return false; }
        if self.full_sql() { return true; }
        // A chamada C# também precisa que o TDS leia o ATTENTION e o KILL enquanto roda.
        self.sharding.is_none() && (local_batch(sql).is_some() || sql.as_bytes().windows(7).any(|w| w.eq_ignore_ascii_case(b"WAITFOR")) || sql.len() <= MAX_BATCH_BYTES
            && cassql_sql_parser::parse_sql(sql).is_ok_and(|stmts| matches!(stmts.as_slice(),
                [stmt] if matches!(cluster_clr::classify(stmt), Some(Ok(cluster_clr::ClrRequest::Call { .. }))))))
    }

    fn batch_with_cancel<'a>(&'a self, connection: &'a Arc<Uuid>, session: &'a mut SessionState, sql: String, read_only: bool,
        cancel: watch::Receiver<bool>) -> ClusterBatch<'a> {
        self.dispatch(connection, session, sql, read_only, Some(cancel))
    }

    fn rpc<'a>(&'a self, connection: &'a Arc<Uuid>, session: &'a mut SessionState, rpc: ClusterRpc, read_only: bool) -> ClusterBatch<'a> {
        if self.sharding.is_some() {
            return Box::pin(async move { self.submit_shard_sql(connection, session, rpc.sql,
                Some(RpcParameters { declarations: rpc.declarations, args: rpc.args }), read_only).await });
        }
        self.submit(connection, session, rpc.sql, Some(RpcParameters { declarations: rpc.declarations, args: rpc.args }), read_only, None)
    }

    fn call<'a>(&'a self, connection: &'a Arc<Uuid>, session: &'a mut SessionState, call: cassql_net::server::ClusterCall) -> ClusterBatch<'a> {
        Box::pin(async move {
            self.request_v4(connection, session, leader::Request::Rpc { name: call.name, params: call.params, types: call.types }).await
        })
    }

    fn prepare(&self, sql: &str, declarations: &str, read_only: bool) -> CasResult<()> {
        if self.sharding.is_none() {
            if let Some((insert, _)) = insert_identity_batch(sql) { return self.prepare(&insert, declarations, read_only); }
        }
        if self.sharding.is_none() && local_batch(sql).is_some_and(|batch| batch.iter().all(|stmt| matches!(stmt, Statement::Query(_) | Statement::Declare { .. } | Statement::SetVariable { .. }))) {
            read_rpc_declarations(declarations)?;
            return Ok(());
        }
        let rpc = Some(RpcValidation::Prepare(declarations));
        let mut session = SessionState::default();
        validate_batch(sql, rpc, read_only, &mut session).or_else(|error| {
            if self.sharding.is_some() { Err(error) }
            else { validate_versioned_batch(sql, rpc, read_only, &mut session, false, true, true) }
        })?;
        if cassql_exec::eval::preprocess_sql(sql) != sql {
            return Err(unsupported());
        }
        Ok(())
    }

    fn reset<'a>(&'a self, connection: Uuid, session: &'a SessionState, _descriptor: [u8; 8], mode: ClusterResetMode) -> ClusterReset<'a> {
        Box::pin(async move {
            if let Some(sharding) = &self.sharding {
                match mode {
                    ClusterResetMode::Rollback => { sharding.sessions.lock().await.remove(&connection); }
                    ClusterResetMode::PreserveTransaction if session.current_txn.is_some() => return Err(unsupported()),
                    ClusterResetMode::PreserveTransaction => {}
                }
                return Ok(());
            }
            if self.uses_v4(&connection, false) {
                let engine = self.machine.engine()?;
                if engine.auth.has_exec_context(session.session_id) {
                    return Err(CasError::Sql { number: 18059, message: "A conexão foi encerrada: o reset não pode rodar sob EXECUTE AS.".into() });
                }
                if mode == ClusterResetMode::Rollback {
                    let machine = self.machine.clone();
                    let released = tokio::task::spawn_blocking(move || machine.v4_leader.release(connection)).await.map_err(|_| unclean())??;
                    if !released { return Err(indeterminate()); }
                } else if let Some(tid) = session.current_txn {
                    if !self.machine.v4_leader.holds(connection, self.node.leader_epoch())? { return Err(stale_transaction()); }
                    let txn = engine.txn.lock().map_err(|_| unclean())?;
                    txn.set_xact_abort(tid, false)?;
                    txn.set_deadlock_priority(tid, 0)?;
                }
                engine.clear_session_resources(session.session_id);
                return Ok(());
            }
            if session.current_txn.is_none() { return Ok(()); }
            let epoch = self.connection_epoch(connection)?;
            match mode {
                ClusterResetMode::Rollback => {
                    self.clear_transaction(connection, session.login_name.clone(), epoch, TransactionAction::Disconnect).await?;
                    self.machine.connections.lock().unwrap().remove(&connection);
                }
                ClusterResetMode::PreserveTransaction => {
                    let command = Command { id: Uuid::new_v4(), login: session.login_name.clone(), principal_id: Some(authenticated_id(session)?), sql: String::new(),
                         seed: DetSeed::fresh(), rpc: None, txn: Some(TransactionRequest { connection, epoch, action: TransactionAction::Preserve }), agent: None, shard: None };
                    let (result, _) = self.propose(command).await?;
                    result?;
                }
            }
            Ok(())
        })
    }

    fn disconnect(&self, connection: Uuid, login: String) -> ClusterReset<'_> {
        Box::pin(async move {
            if let Some(sharding) = &self.sharding {
                sharding.sessions.lock().await.remove(&connection);
                return Ok(());
            }
            let machine = self.machine.clone();
            // Com o COMMIT já enviado, o log a encerra sem a conexão.
            tokio::task::spawn_blocking(move || machine.v4_leader.release(connection)).await.map_err(|_| unclean())??;
            let epoch = self.machine.connections.lock().unwrap().get(&connection).map(|txn| txn.epoch);
            if let Some(epoch) = epoch {
                if self.node.leader_epoch() == Some(epoch) {
                    self.clear_transaction(connection, login, epoch, TransactionAction::Disconnect).await?;
                    self.machine.connections.lock().unwrap().remove(&connection);
                }
            }
            Ok(())
        })
    }
}

fn enables_v4(sql: &str) -> bool {
    sql.trim().trim_end_matches(';').trim_end().eq_ignore_ascii_case(cassql_cluster::ENABLE_SQL_V4_COMMAND)
}

/// Administração do próprio grupo Raft: não passa pelo motor nem pode ser interrompida no meio.
fn admin_command(sql: &str) -> bool {
    enables_v4(sql) || availability::command(sql).is_some() || ["EXEC cassql_replace_raft_node ", "EXEC cassql_rotate_raft_leaf "].iter().any(|command| sql.trim().starts_with(command))
}

impl Backend {
    /// A transação legada aberta antes da ativação termina pelo caminho antigo.
    fn uses_v4(&self, connection: &Uuid, read_only: bool) -> bool {
        !read_only && self.full_sql() && !self.machine.connections.lock().unwrap().contains_key(connection)
    }

    fn dispatch<'a>(&'a self, connection: &'a Arc<Uuid>, session: &'a mut SessionState, sql: String, read_only: bool,
        cancel: Option<watch::Receiver<bool>>) -> ClusterBatch<'a> {
        if let Some((name, action)) = availability::command(&sql) {
            return Box::pin(async move { self.availability_group(session, name, action).await });
        }
        if !self.uses_v4(connection, read_only) { return self.submit(connection, session, sql, None, read_only, cancel); }
        if sql.split_whitespace().next().is_some_and(|word| word.eq_ignore_ascii_case("KILL")) {
            if session.current_txn.is_some() {
                return Box::pin(async { Err(CasError::Sql { number: 6115, message: "KILL não pode ser usado dentro de uma transação.".into() }) });
            }
            return self.submit(connection, session, sql, None, read_only, cancel);
        }
        // Em seguidor, SET e USE seguem locais, e o resto dá 976: é por ele que clientes e gateway acham o líder.
        if session.current_txn.is_none() && !self.node.is_leader() && local_batch(&sql).is_some() {
            return self.submit(connection, session, sql, None, read_only, cancel);
        }
        Box::pin(async move { self.execute_v4(connection, session, sql).await })
    }

    async fn propose_shard(&self, command: ShardCommand, id: Uuid) -> CasResult<ExecResult> {
        let command = Command { id, login: String::new(), principal_id: None, sql: String::new(), seed: DetSeed::fresh(),
            rpc: None, txn: None, agent: None, shard: Some(command) };
        let _admission = self.machine.tds_admission.clone().try_read_owned().map_err(|_| not_leader())?;
        self.propose(command).await?.0
    }

    async fn handle_shard(&self, source: ShardPeerId, request: ShardRequest) -> CasResult<ShardResponse> {
        let sharding = self.sharding.as_ref().ok_or_else(unsupported)?;
        if let ShardRequest::Decision { transaction } = request {
            if sharding.group != sharding.coordinator { return Err(unsupported()); }
            let Some(epoch) = self.node.leader_epoch() else { return Ok(ShardResponse::Follower); };
            self.check_shard_epoch(epoch).await?;
            let record = self.node.shard_record(transaction)?.ok_or_else(indeterminate)?;
            if !record.participants.contains(&source.group) { return Err(unsupported()); }
            self.check_shard_epoch(epoch).await?;
            return Ok(ShardResponse::Decision { decision: record.decision, finalization_confirmed: record.finalized == record.participants });
        }
        if source.group != sharding.coordinator { return Err(CasError::Permission("Canal de shard exige o grupo coordenador".into())); }
        if matches!(request, ShardRequest::Snapshot) {
            self.node.authorize_read(PROPOSE_TIMEOUT).await?;
            self.node.request_snapshot().await?;
            return Ok(ShardResponse::Ack);
        }
        if !self.node.is_leader() { return Ok(ShardResponse::Follower); }
        match request {
            ShardRequest::Leader => Ok(ShardResponse::Leader(self.node.node_id())),
            ShardRequest::CreateTable(sql) => {
                self.propose_shard(ShardCommand::CreateTable(sql), Uuid::new_v4()).await?;
                Ok(ShardResponse::Ack)
            }
            ShardRequest::SetMap(map) => {
                if map.map.ranges.iter().any(|range| !sharding.nodes.contains_key(&range.group_id)) { return Err(unsupported()); }
                self.propose_shard(ShardCommand::Map(map), Uuid::new_v4()).await?;
                Ok(ShardResponse::Ack)
            }
            ShardRequest::Sql(request) => {
                if request.group != sharding.group { return Err(unsupported()); }
                let result = self.read_on_machine(move |machine| {
                    let _gate = machine.gate.lock().map_err(|_| unclean())?;
                    if participant_busy(machine.engine()?.as_ref())? { return Err(shard_busy()); }
                    if !machine.check_shard_sql(&request)? { return Err(unsupported()); }
                    let mut session = SessionState { login_name: request.login, cluster_principal_id: Some(request.principal_id), ..Default::default() };
                    machine.execute(&mut session, &request.sql, request.rpc.as_ref(), ExecutionMode::Read)
                }).await?;
                Ok(ShardResponse::Rows(result.result_sets))
            }
            ShardRequest::Participant { transaction, action } => {
                if let ParticipantAction::Finish(decision) | ParticipantAction::Release(decision) = &action {
                    let response = self.request_shard(sharding.coordinator, ShardRequest::Decision { transaction }).await?;
                    let release = matches!(&action, ParticipantAction::Release(_));
                    if !matches!(response, ShardResponse::Decision { decision: Some(confirmed), finalization_confirmed } if confirmed == *decision && (!release || finalization_confirmed)) {
                        return Err(indeterminate());
                    }
                }
                self.propose_shard(ShardCommand::Participant { transaction, action }, Uuid::new_v4()).await?;
                Ok(ShardResponse::Ack)
            }
            ShardRequest::Decision { .. } | ShardRequest::Snapshot => unreachable!("pedido tratado antes do despacho"),
        }
    }

    async fn request_shard(&self, group: u64, request: ShardRequest) -> CasResult<ShardResponse> {
        let sharding = self.sharding.as_ref().ok_or_else(unsupported)?;
        if group == sharding.group {
            return Box::pin(self.handle_shard(ShardPeerId { group, node: self.node.node_id() }, request)).await;
        }
        let bytes = serde_json::to_vec(&request)?;
        for &peer in sharding.nodes.get(&group).ok_or_else(unsupported)? {
            let Some(frame) = sharding.transport.request(peer, &bytes).await.map_err(|_| indeterminate())? else { continue; };
            let response: ShardResponse = serde_json::from_slice(&frame)?;
            if !matches!(response, ShardResponse::Follower) { return Ok(response); }
        }
        Err(not_leader())
    }

    async fn submit_shard_sql(&self, connection: &Arc<Uuid>, session: &mut SessionState, sql: String, rpc: Option<RpcParameters>, read_only: bool) -> CasResult<ExecResult> {
        let sharding = self.sharding.as_ref().ok_or_else(unsupported)?;
        if sharding.group != sharding.coordinator { return Err(not_leader()); }
        let epoch = self.node.leader_epoch().ok_or_else(not_leader)?;
        let principal_id = authenticated_id(session)?;
        if sql.len() > MAX_BATCH_BYTES || cassql_exec::eval::preprocess_sql(&sql) != sql { return Err(unsupported()); }
        self.node.authorize_read(PROPOSE_TIMEOUT).await?;
        if let Some(group) = sql.trim().strip_prefix("EXEC cassql_shard_leader ") {
            if rpc.is_some() || session.current_txn.is_some() { return Err(unsupported()); }
            let engine = self.machine.engine()?;
            engine.auth.authorize_cluster_login(&session.login_name, Some(principal_id))?;
            if !engine.auth.has_server_permission(&cassql_auth::Caller::login(&session.login_name), cassql_auth::Permission::ControlServer) {
                return Err(CasError::Permission("Descoberta do líder de shard exige CONTROL SERVER".into()));
            }
            let group = group.parse::<u64>().map_err(|_| unsupported())?;
            let ShardResponse::Leader(id) = self.request_shard(group, ShardRequest::Leader).await? else { return Err(not_leader()); };
            self.check_shard_epoch(epoch).await?;
            let mut result = ExecResult::default();
            result.push_result_set(cassql_exec::ResultSet {
                columns: vec![cassql_exec::TypedColumn { name: "node_id".into(), sql_type: cassql_types::SqlType::BigInt, nullable: false }],
                rows: vec![vec![SqlValue::I64(i64::try_from(id).map_err(|_| unsupported())?)]],
            });
            return Ok(result);
        }
        if let Some(group) = sql.trim().strip_prefix("EXEC cassql_shard_snapshot ") {
            if rpc.is_some() || read_only || session.current_txn.is_some() { return Err(unsupported()); }
            let engine = self.machine.engine()?;
            engine.auth.authorize_cluster_login(&session.login_name, Some(principal_id))?;
            if !engine.auth.has_server_permission(&cassql_auth::Caller::login(&session.login_name), cassql_auth::Permission::ControlServer) {
                return Err(CasError::Permission("Snapshot distribuído exige CONTROL SERVER".into()));
            }
            let group = group.parse().map_err(|_| unsupported())?;
            let frame = serde_json::to_vec(&ShardRequest::Snapshot)?;
            for &peer in sharding.nodes.get(&group).ok_or_else(unsupported)? {
                let response = if group == sharding.group && peer.node == self.node.node_id() {
                    self.handle_shard(peer, ShardRequest::Snapshot).await?
                } else {
                    let bytes = sharding.transport.request(peer, &frame).await.map_err(|_| indeterminate())?.ok_or_else(not_leader)?;
                    serde_json::from_slice(&bytes)?
                };
                response.outcome()?;
            }
            return Ok(ExecResult::default());
        }
        if let Some(id) = sql.trim().strip_prefix("EXEC cassql_shard_transaction ") {
            if rpc.is_some() || session.current_txn.is_some() { return Err(unsupported()); }
            let engine = self.machine.engine()?;
            engine.auth.authorize_cluster_login(&session.login_name, Some(principal_id))?;
            if !engine.auth.has_server_permission(&cassql_auth::Caller::login(&session.login_name), cassql_auth::Permission::ControlServer) {
                return Err(CasError::Permission("Estado de transações distribuídas exige CONTROL SERVER".into()));
            }
            let id = Uuid::parse_str(id).map_err(|_| unsupported())?;
            let mut result = ExecResult::default();
            let state = match self.node.shard_record(id)? {
                Some(record) => match (record.decision, record.released) {
                    (None, _) => "preparing",
                    (Some(ShardDecision::Commit), false) => "committing",
                    (Some(ShardDecision::Abort), false) => "aborting",
                    (Some(ShardDecision::Commit), true) => "committed",
                    (Some(ShardDecision::Abort), true) => "aborted",
                },
                None => "unknown",
            };
            self.check_shard_epoch(epoch).await?;
            result.push_result_set(cassql_exec::ResultSet {
                columns: vec![cassql_exec::TypedColumn { name: "state".into(), sql_type: cassql_types::SqlType::NVarChar { max: Some(16) }, nullable: false }],
                rows: vec![vec![SqlValue::String(state.into())]],
            });
            return Ok(result);
        }
        if rpc.is_none() && sql.trim().starts_with("EXEC cassql_partition_table ") {
            if read_only || session.current_txn.is_some() { return Err(unsupported()); }
            let engine = self.machine.engine()?;
            engine.auth.authorize_cluster_login(&session.login_name, Some(principal_id))?;
            if !engine.auth.has_server_permission(&cassql_auth::Caller::login(&session.login_name), cassql_auth::Permission::ControlServer) {
                return Err(CasError::Permission("Publicação do mapa exige CONTROL SERVER".into()));
            }
            let request: ShardMapRequest = serde_json::from_str(sql.trim().strip_prefix("EXEC cassql_partition_table ").unwrap())
                .map_err(|_| unsupported())?;
            let _guard = sharding.coordinator_gate.lock().await;
            self.check_shard_epoch(epoch).await?;
            if !self.node.unreleased_shard_records()?.is_empty() { return Err(shard_busy()); }
            let bytes = serde_json::to_vec(&request)?;
            for group in sharding.nodes.keys().copied().filter(|group| *group != sharding.coordinator).chain([sharding.coordinator]) {
                self.request_shard(group, ShardRequest::SetMap(serde_json::from_slice(&bytes)?)).await?.outcome()?;
            }
            return Ok(ExecResult::default());
        }
        if rpc.is_none() && matches!(cassql_sql_parser::parse_sql(&sql).as_deref(), Ok([Statement::CreateTable { .. }])) {
            if read_only || session.current_txn.is_some() { return Err(unsupported()); }
            let engine = self.machine.engine()?;
            engine.auth.authorize_cluster_login(&session.login_name, Some(principal_id))?;
            if !engine.auth.has_server_permission(&cassql_auth::Caller::login(&session.login_name), cassql_auth::Permission::ControlServer) {
                return Err(CasError::Permission("Criação de tabela particionável exige CONTROL SERVER".into()));
            }
            let _guard = sharding.coordinator_gate.lock().await;
            self.check_shard_epoch(epoch).await?;
            if !self.node.unreleased_shard_records()?.is_empty() { return Err(shard_busy()); }
            for group in sharding.nodes.keys().copied().filter(|group| *group != sharding.coordinator).chain([sharding.coordinator]) {
                self.request_shard(group, ShardRequest::CreateTable(sql.clone())).await?.outcome()?;
            }
            return Ok(ExecResult::default());
        }
        let mut bound = SessionState::default();
        let stmt = validate_batch_inner(&sql, rpc.as_ref().map(RpcValidation::Execute), read_only, &mut bound, false, false)?;
        if transaction_statement(&stmt) {
            return self.shard_session_transaction(**connection, session, &stmt).await;
        }
        let table = shard_statement_table(&stmt)?.name().to_owned();
        let (map, columns) = {
            let engine = self.machine.engine()?;
            let catalog = engine.catalog.lock().map_err(|_| unclean())?;
            let table = catalog.get_table_in_db("master", "dbo", &table).ok_or_else(unsupported)?;
            (*table.partition_map.clone().ok_or_else(unsupported)?, table.columns.clone())
        };
        let key = explicit_shard_key(&stmt, &bound.variables, &map.key_column)?;
        let group = map.group_for_key(map.version, key).ok_or_else(unsupported)?;
        let request = ShardSqlRequest { id: Uuid::new_v4(), group, table, map, columns, key,
            login: session.login_name.clone(), principal_id, sql, rpc };
        if session.current_txn.is_some() {
            if !matches!(stmt, Statement::Insert { .. }) { return Err(unsupported()); }
            let mut transactions = sharding.sessions.lock().await;
            let transaction = transactions.get_mut(connection.as_ref()).filter(|transaction| self.node.leader_epoch() == Some(transaction.epoch))
                .ok_or_else(stale_transaction)?;
            let bytes = serde_json::to_vec(&request)?.len();
            if transaction.writes.len() >= MAX_BUFFERED_WRITES || transaction.bytes + bytes > MAX_SHARD_PLAN_BYTES / 2 {
                return Err(unsupported());
            }
            transaction.bytes += bytes;
            transaction.writes.push(request);
            return Ok(ExecResult { message: "Escrita reservada para o COMMIT distribuído".into(), ..Default::default() });
        }
        if let Statement::Insert { source: InsertSource::Values(rows), .. } = &stmt {
            let epoch = self.node.leader_epoch().ok_or_else(not_leader)?;
            self.commit_shard_transaction(request.id, epoch, vec![request]).await?;
            let mut result = ExecResult { rows_affected: rows.len(), ..Default::default() };
            result.push_count(session, rows.len());
            Ok(result)
        } else {
            if !self.node.unreleased_shard_records()?.is_empty() { return Err(shard_busy()); }
            let _guard = sharding.coordinator_gate.lock().await;
            self.check_shard_epoch(epoch).await?;
            if !self.node.unreleased_shard_records()?.is_empty() { return Err(shard_busy()); }
            let response = self.request_shard(group, ShardRequest::Sql(request)).await?;
            self.check_shard_epoch(epoch).await?;
            response.outcome()
        }
    }

    async fn check_shard_epoch(&self, epoch: LeaderEpoch) -> CasResult<()> {
        self.node.authorize_read(PROPOSE_TIMEOUT).await?;
        if self.node.leader_epoch() != Some(epoch) { return Err(not_leader()); }
        Ok(())
    }

    async fn shard_session_transaction(&self, connection: Uuid, session: &mut SessionState, stmt: &Statement) -> CasResult<ExecResult> {
        let sharding = self.sharding.as_ref().ok_or_else(unsupported)?;
        let epoch = self.node.leader_epoch().ok_or_else(not_leader)?;
        let mut sessions = sharding.sessions.lock().await;
        match stmt {
            Statement::BeginTran { name: None } if session.current_txn.is_none() => {
                let id = Uuid::new_v4();
                let descriptor = (id.as_u128() as u64).max(1);
                sessions.insert(connection, BufferedShardTransaction { id, epoch, writes: Vec::new(), bytes: 0 });
                session.current_txn = Some(TxnId(descriptor));
                session.cluster_txn_index = Some(descriptor);
                session.trancount = 1;
                let mut result = ExecResult::default();
                result.push_info(format!("Transação distribuída {id}"));
                Ok(result)
            }
            Statement::Rollback { name: None } => {
                sessions.remove(&connection);
                end_shard_session(session);
                Ok(ExecResult { message: "rollback".into(), ..Default::default() })
            }
            Statement::Commit { .. } if session.current_txn.is_some() => {
                let transaction = sessions.remove(&connection);
                drop(sessions);
                end_shard_session(session);
                let transaction = transaction.ok_or_else(stale_transaction)?;
                if transaction.epoch != epoch { return Err(stale_transaction()); }
                if transaction.writes.is_empty() { return Ok(ExecResult::default()); }
                self.commit_shard_transaction(transaction.id, transaction.epoch, transaction.writes).await
            }
            _ => Err(unsupported()),
        }
    }

    async fn commit_shard_transaction(&self, id: Uuid, epoch: LeaderEpoch, writes: Vec<ShardSqlRequest>) -> CasResult<ExecResult> {
        let sharding = self.sharding.as_ref().ok_or_else(unsupported)?;
        let _guard = sharding.coordinator_gate.lock().await;
        self.node.authorize_read(PROPOSE_TIMEOUT).await?;
        if self.node.leader_epoch() != Some(epoch) { return Err(stale_transaction()); }
        if !self.node.unreleased_shard_records()?.is_empty() { return Err(shard_busy()); }
        let groups: std::collections::BTreeSet<_> = writes.iter().map(|request| request.group).collect();
        if groups.len() > MAX_SHARD_PARTICIPANTS { return Err(unsupported()); }
        let plan = ShardPlan { writes, seed: DetSeed::fresh() };
        let serialized = serde_json::to_string(&plan)?;
        if serialized.len() > MAX_SHARD_PLAN_BYTES { return Err(unsupported()); }
        let mut record = ShardRecord { coordinator: sharding.group, participants: groups, prepared: Default::default(),
            finalized: Default::default(), decision: None, released: false, plan: Some(serialized) };
        self.update_shard_record(id, None, record.clone(), epoch).await?;
        let mut failure = None;
        for group in record.participants.clone() {
            let local = ShardPlan { writes: plan.writes.iter().filter(|request| request.group == group).cloned().collect(), seed: plan.seed };
            match self.request_shard(group, ShardRequest::Participant { transaction: id, action: ParticipantAction::Prepare(local) }).await
                .and_then(ShardResponse::outcome)
            {
                Ok(_) => {
                    let previous = record.clone();
                    record.prepared.insert(group);
                    self.update_shard_record(id, Some(previous), record.clone(), epoch).await.map_err(|_| indeterminate())?;
                }
                Err(error) => { failure = Some(error); break; }
            }
        }
        let previous = record.clone();
        record.decision = Some(if failure.is_none() { ShardDecision::Commit } else { ShardDecision::Abort });
        self.update_shard_record(id, Some(previous), record.clone(), epoch).await.map_err(|_| indeterminate())?;
        self.finish_shard_transaction(id, record, epoch).await.map_err(|_| indeterminate())?;
        match failure { Some(error) => Err(error), None => Ok(ExecResult::default()) }
    }

    async fn update_shard_record(&self, id: Uuid, expected: Option<ShardRecord>, next: ShardRecord, epoch: LeaderEpoch) -> CasResult<()> {
        let change = ShardTransition { shard_transaction: id, expected, next: next.clone() };
        let saved = tokio::time::timeout(PROPOSE_TIMEOUT, self.node.propose_shard_transition(change, epoch)).await
            .map_err(|_| indeterminate())??;
        if saved.as_ref() != Some(&next) { return Err(indeterminate()); }
        Ok(())
    }

    async fn finish_shard_transaction(&self, id: Uuid, mut record: ShardRecord, epoch: LeaderEpoch) -> CasResult<()> {
        let decision = record.decision.ok_or_else(indeterminate)?;
        for group in record.participants.clone() {
            if record.finalized.contains(&group) { continue; }
            self.request_shard(group, ShardRequest::Participant { transaction: id, action: ParticipantAction::Finish(decision) })
                .await?.outcome()?;
            let previous = record.clone();
            record.finalized.insert(group);
            self.update_shard_record(id, Some(previous), record.clone(), epoch).await?;
        }
        for &group in &record.participants {
            self.request_shard(group, ShardRequest::Participant { transaction: id, action: ParticipantAction::Release(decision) })
                .await?.outcome()?;
        }
        let previous = record.clone();
        record.released = true;
        record.plan = None;
        self.update_shard_record(id, Some(previous), record, epoch).await
    }

    async fn recover_shard_transactions(&self) -> CasResult<()> {
        let Some(sharding) = &self.sharding else { return Ok(()); };
        if sharding.group != sharding.coordinator { return Ok(()); }
        if !self.node.is_leader() {
            sharding.sessions.lock().await.clear();
            return Ok(());
        }
        let Ok(_guard) = sharding.coordinator_gate.try_lock() else { return Ok(()); };
        let epoch = self.node.leader_epoch().ok_or_else(not_leader)?;
        self.check_shard_epoch(epoch).await?;
        sharding.sessions.lock().await.retain(|_, transaction| transaction.epoch == epoch);
        for (id, mut record) in self.node.unreleased_shard_records()? {
            if record.coordinator != sharding.group { return Err(unclean()); }
            if record.decision.is_none() {
                let previous = record.clone();
                // Sem commit persistido, o coordenador registra abort por consenso.
                // Participantes nunca inferem uma decisão por timeout.
                record.decision = Some(ShardDecision::Abort);
                self.update_shard_record(id, Some(previous), record.clone(), epoch).await?;
            }
            self.finish_shard_transaction(id, record, epoch).await?;
        }
        Ok(())
    }

    async fn replace_raft_node(&self, session: &SessionState, json: &str, read_only: bool) -> CasResult<ExecResult> {
        if read_only || session.current_txn.is_some() || !self.node.is_leader() || json.len() > 2048 {
            return Err(unsupported());
        }
        let principal = authenticated_id(session)?;
        let login = session.login_name.clone();
        let intent: NodeReplacement = serde_json::from_str(json)
            .map_err(|_| CasError::Invalid("Pedido de substituição Raft inválido".into()))?;
        if !self.node.uses_peer_tls() {
            return Err(unsupported());
        }
        read_only_address(intent.tds_addr)?;
        self.read_on_machine(move |machine| {
            let _gate = machine.gate.lock().map_err(|_| unclean())?;
            if !machine.authorize_replacement(&ReplacementOperator { login, principal_id: principal }) {
                return Err(CasError::Permission("Substituição Raft exige CONTROL SERVER efetivo".into()));
            }
            Ok(())
        }).await?;
        tracing::info!(request = %intent.request, principal, retired = intent.retired_id, replacement = intent.new_id, "Solicitação administrativa de substituição Raft");
        let operator = ReplacementOperator { login: session.login_name.clone(), principal_id: principal };
        let status = self.node.replace_node(intent, operator, REPLACEMENT_WAIT).await?;
        let message = match status {
            ReplacementStatus::Promoted => "Substituição Raft confirmada.",
            ReplacementStatus::Waiting => "Resultado pendente. Consulte repetindo o mesmo pedido e ID.",
        };
        Ok(ExecResult { info_messages: vec![message.into()], ..Default::default() })
    }

    async fn read_on_machine<T: Send + 'static>(&self, read: impl FnOnce(&Machine) -> CasResult<T> + Send + 'static) -> CasResult<T> {
        // A instalação de um snapshot segura a admissão por pouco tempo: a leitura espera em vez de falhar.
        let admission = tokio::time::timeout(PROPOSE_TIMEOUT, self.machine.tds_admission.clone().read_owned()).await.map_err(|_| CasError::Sql {
            number: 976, message: "Leituras e autenticação Raft pausadas para encerramento.".into(),
        })?;
        self.node.authorize_read(PROPOSE_TIMEOUT).await?;
        if self.node.sql_v4_enabled() { self.node.require_sql_v4_image()?; }
        if self.node.uses_peer_tls() && !self.node.is_voter(self.node.node_id()) {
            return Err(CasError::Sql { number: 976, message: "Nó Raft não faz parte dos votantes confirmados".into() });
        }
        let machine = self.machine.clone();
        tokio::task::spawn_blocking(move || {
            // A Machine é solta antes da guarda, mesmo se o chamador TDS for cancelado.
            let _admission = admission;
            let machine = machine;
            read(&machine)
        }).await.map_err(|_| CasError::Storage("Leitura ou autenticação Raft interrompida".into()))?
    }

    fn connection_epoch(&self, connection: Uuid) -> CasResult<LeaderEpoch> {
        let epoch = self.machine.connections.lock().unwrap().get(&connection).map(|txn| txn.epoch);
        epoch.filter(|epoch| self.node.leader_epoch() == Some(*epoch)).ok_or_else(stale_transaction)
    }

    async fn clear_transaction(&self, connection: Uuid, login: String, epoch: LeaderEpoch, action: TransactionAction) -> CasResult<()> {
        let command = Command { id: Uuid::new_v4(), login, principal_id: None, sql: String::new(), seed: DetSeed::fresh(), rpc: None,
             txn: Some(TransactionRequest { connection, epoch, action }), agent: None, shard: None };
        let (result, _) = self.propose(command).await?;
        result?;
        Ok(())
    }

    fn submit<'a>(&'a self, life: &'a Arc<Uuid>, session: &'a mut SessionState, sql: String, rpc: Option<RpcParameters>, read_only: bool,
        cancel: Option<watch::Receiver<bool>>) -> ClusterBatch<'a> {
        Box::pin(async move {
            let connection = **life;
            if self.node.sql_v4_enabled() { self.node.require_sql_v4_image()?; }
            let principal_id = authenticated_id(session)?;
            if self.node.uses_peer_tls() && !self.node.is_voter(self.node.node_id()) {
                return Err(CasError::Sql { number: 976, message: "Nó Raft não faz parte dos votantes confirmados".into() });
            }
            if let Some((insert, column)) = insert_identity_batch(&sql) {
                let previous_scope = session.scope_identity.take();
                let result = self.submit(life, session, insert, rpc, read_only, cancel.clone()).await;
                let identity = session.scope_identity.clone();
                if session.scope_identity.is_none() { session.scope_identity = previous_scope; }
                let mut inserted = result?;
                // A projeção depende só da resposta confirmada. Não há nova consulta, nova prova de quórum ou novo erro após gravar.
                inserted.push_result_set(cassql_exec::ResultSet {
                    columns: vec![cassql_exec::TypedColumn { name: column, sql_type: cassql_types::SqlType::Numeric { precision: 38, scale: 0 }, nullable: true }],
                    rows: vec![vec![identity.unwrap_or(SqlValue::Null)]],
                });
                session.last_rowcount = 1;
                return Ok(inserted);
            }
            if let Some(batch) = local_batch(&sql) {
                if cassql_exec::eval::preprocess_sql(&sql) != sql { return Err(unsupported()); }
                // Fora da porta de leitura, consulta em seguidor dá 976: é por ele que clientes e gateway acham o líder.
                if !read_only && !self.node.is_leader() && batch.iter().any(|stmt| matches!(stmt, Statement::Query(_) | Statement::Exec(_))) {
                    return Err(not_leader());
                }
                let kill = matches!(batch.as_slice(), [Statement::Kill { .. }]);
                if kill && read_only { det::read_only_scope(det::ensure_writable)?; }
                if rpc.is_some() && !batch.iter().all(|stmt| matches!(stmt, Statement::Query(_) | Statement::Declare { .. } | Statement::SetVariable { .. })) {
                    return Err(unsupported());
                }
                let epoch = session.current_txn.map(|_| self.connection_epoch(connection)).transpose()?;
                session.partial_out = None;
                let mut reader = SessionState {
                    session_id: session.session_id, login_name: session.login_name.clone(), cluster_principal_id: Some(principal_id),
                    read_intent: session.read_intent, auth_scheme: session.auth_scheme.clone(), host_name: session.host_name.clone(), app_name: session.app_name.clone(),
                    server_version: session.server_version,
                    current_db: session.current_db.clone(), current_txn: session.current_txn, trancount: session.trancount,
                    isolation_level: session.isolation_level, nocount: session.nocount, xact_abort: session.xact_abort,
                    implicit_transactions: session.implicit_transactions, date_format: session.date_format.clone(), date_first: session.date_first,
                    row_limit: session.row_limit, textsize: session.textsize, lock_timeout: session.lock_timeout,
                    scope_identity: session.scope_identity.clone(), last_identity: session.last_identity.clone(),
                    last_error: session.last_error, last_rowcount: session.last_rowcount,
                    variables: session.variables.iter().filter(|(name, _)| name.starts_with("set:")).map(|(name, value)| (name.clone(), value.clone())).collect(),
                    ..Default::default()
                };
                if let Some(params) = rpc {
                    bind_scalar_rpc(&read_rpc_declarations(&params.declarations)?, &params.args, &mut reader)?;
                }
                let authorization_node = self.node.clone();
                let (reader, result) = self.read_on_machine(move |machine| {
                    let run = |mut reader: SessionState| {
                        let engine = machine.engine()?;
                        reader.user_databases_refused = availability::refusal(&engine, &authorization_node, reader.read_intent)?;
                        let authorize = |reader: &SessionState| {
                            engine.auth.authorize_cluster_login(&reader.login_name, Some(principal_id))?;
                            if let Some(epoch) = epoch {
                                let state = machine.gate.lock().map_err(|_| unclean())?;
                                if authorization_node.leader_epoch() != Some(epoch) || state.epoch != Some(epoch) || !state.transactions.get(&connection)
                                    .is_some_and(|txn| Some(txn.id) == reader.current_txn && txn.principal_id == Some(principal_id)) {
                                    return Err(stale_transaction());
                                }
                            }
                            Ok(())
                        };
                        authorize(&reader)?;
                        let result = if matches!(batch.as_slice(), [stmt] if raft_agent_call(stmt).is_some()) {
                            cassql_exec::procedural::authorize_raft_database(&engine, &reader, &reader.current_db)?;
                            machine.execute(&mut reader, &sql, None, ExecutionMode::Read)
                        } else {
                            let admission = machine.tds_admission.clone();
                            let writer_waiting = std::cell::Cell::new(None);
                            det::local_query_scope(move || {
                                let now = std::time::Instant::now();
                                let (last, since) = writer_waiting.get().unwrap_or((now - Duration::from_millis(25), None));
                                if now.duration_since(last) < Duration::from_millis(25) { return false; }
                                let since = admission.try_read().is_err().then(|| since.unwrap_or(now));
                                writer_waiting.set(Some((now, since)));
                                since.is_some_and(|since| now.duration_since(since) >= Duration::from_secs(2))
                            }, || cassql_exec::procedural::execute_raft_read(&engine, &mut reader, &batch))
                        };
                        authorize(&reader)?;
                        reader.variables.retain(|name, _| name.starts_with("set:"));
                        Ok((reader, result))
                    };
                    run(reader)
                }).await?;
                session.current_db = reader.current_db;
                session.nocount = reader.nocount;
                session.xact_abort = reader.xact_abort;
                session.implicit_transactions = reader.implicit_transactions;
                session.date_format = reader.date_format;
                session.date_first = reader.date_first;
                session.row_limit = reader.row_limit;
                session.textsize = reader.textsize;
                session.lock_timeout = reader.lock_timeout;
                session.last_error = reader.last_error;
                session.last_rowcount = reader.last_rowcount;
                session.partial_out = reader.partial_out;
                session.variables = reader.variables;
                return result;
            }
            // A mesma SQL pré-processada é conferida antes de propor e antes de executar.
            let validation = rpc.as_ref().map(RpcValidation::Execute);
            let (stmt, v3) = match validate_submission(&sql, validation, read_only)
                .or_else(|_| validate_batch_inner(&sql, validation, read_only, &mut SessionState::default(), false, true)) {
                Ok(stmt) => (stmt, false),
                Err(_) => (validate_versioned_batch(&sql, validation, read_only, &mut SessionState::default(), false, true, true)?, true),
            };
            let ledger_procedure = cluster_resources::ledger_procedure(&stmt);
            if ledger_procedure != Some(LedgerProcedure::Verify) && !transaction_statement(&stmt)
                && (session.xact_abort || session.implicit_transactions || session.row_limit != 0
                    || !matches!(session.date_format.as_str(), "" | "mdy") || session.date_first != 7 || session.identity_insert_table.is_some()) {
                return Err(CasError::Sql { number: 40510, message: "Opção SET atual incompatível com gravação Raft.".into() });
            }
            if matches!(stmt, Statement::Query(_)) && cluster_clr::classify(&stmt).is_none() {
                return Err(unsupported());
            }
            if let Some(clr) = cluster_clr::classify(&stmt) {
                if read_only || session.current_txn.is_some() || rpc.is_some() { return Err(unsupported()); }
                if cassql_exec::eval::preprocess_sql(&sql) != sql { return Err(unsupported()); }
                let epoch = self.node.leader_epoch().ok_or_else(not_leader)?;
                let (inspections, clr) = self.prepare_clr(epoch, session, stmt, clr?, cancel).await?;
                let command = Command { id: Uuid::new_v4(), login: session.login_name.clone(), principal_id: Some(principal_id),
                    sql: if clr.is_some() { String::new() } else { sql }, seed: DetSeed::fresh(), rpc: None, txn: None, agent: None, shard: None };
                let command = VersionedCommand { command, database: session.current_db.clone(), broker: None, inspections, clr };
                let payload = serde_json::to_vec(&command).map_err(|_| unsupported())?;
                if command.clr.is_some() && payload.len() > cassql_cluster::MAX_SQL_PAYLOAD_BYTES {
                    return Err(CasError::Sql { number: 40510, message: format!(
                        "O resultado do C# passou do limite de {} bytes da entrada Raft; nada foi proposto.", cassql_cluster::MAX_SQL_PAYLOAD_BYTES) });
                }
                let (_, (result, _)) = self.propose_payload(command.command.id, payload, Some(epoch), true).await
                    .map_err(|error| if command.clr.is_some() && matches!(error, CasError::Sql { number: 976, .. }) { indeterminate() } else { error })?;
                return result;
            }
            let versioned = !session.current_db.eq_ignore_ascii_case("master") || cluster_resources::ledger_write(&stmt)
                || cluster_resources::broker_write(&stmt) || cluster_resources::resource_permission(&stmt)
                // Segurança só muda de formato com o novo já ligado: antes disso a volta para a 0.2.3 continua possível.
                || security_statement(&stmt) && self.machine.sql_v2_enabled();
            if let Some((_, params)) = raft_agent_call(&stmt) {
                let engine = self.machine.engine()?;
                if !read_only { authorize_agent(&engine, &session.login_name, principal_id)?; }
                for (name, value, _) in params {
                    if let (Some("command"), cassql_types::SqlValue::String(sql)) = (name.as_deref(), value) {
                        validated_agent_step(&engine, &sql)?;
                    }
                }
            }
            if cassql_exec::eval::preprocess_sql(&sql) != sql {
                return Err(unsupported());
            }
            if ledger_procedure == Some(LedgerProcedure::Verify) {
                if session.current_txn.is_some() { return Err(unsupported()); }
                let mut reader = SessionState { login_name: session.login_name.clone(), cluster_principal_id: Some(principal_id),
                    current_db: session.current_db.clone(), read_intent: session.read_intent, ..Default::default() };
                let node = self.node.clone();
                return self.read_on_machine(move |machine| {
                    let gate = machine.gate.lock().map_err(|_| unclean())?;
                    let engine = machine.engine()?;
                    reader.user_databases_refused = availability::refusal(&engine, &node, reader.read_intent)?;
                    engine.auth.authorize_cluster_login(&reader.login_name, Some(principal_id))?;
                    cassql_exec::procedural::authorize_raft_database(&engine, &reader, &reader.current_db)?;
                    let verification = det::read_only_scope(|| cassql_exec::ledger_verify::Verification::copy(&engine, &mut reader, &stmt))?;
                    drop(gate);
                    verification.verify(&engine, &reader)
                }).await;
            }
            let begin = matches!(stmt, Statement::BeginTran { .. });
            if session.current_txn.is_some() && (cluster_resources::table_ddl_v3(&stmt) || cluster_resources::database_v3(&stmt, &sql)) {
                return Err(unsupported());
            }
            let broker_wait = cluster_resources::broker_wait(&stmt);
            if broker_wait.is_some() { return self.wait_for_broker(life, session, &stmt, sql, broker_wait.flatten(), cancel).await; }
            let _admission = if begin && session.current_txn.is_none() {
                Some(self.machine.tds_admission.try_read().map_err(|_| CasError::Sql {
                    number: 40510, message: "Novas transações Raft pausadas para encerramento.".into(),
                })?)
            } else {
                None
            };
            let txn = if session.current_txn.is_some() {
                let epoch = self.connection_epoch(connection)?;
                if security_statement(&stmt) || matches!(stmt, Statement::CreateTable { .. } | Statement::CreateDatabase { .. }
                    | Statement::DropTable { .. } | Statement::Exec(_)) || cluster_resources::broker_ddl(&stmt) { return Err(unsupported()); }
                Some(TransactionRequest { connection, epoch, action: TransactionAction::Continue })
            } else if begin {
                let epoch = self.node.leader_epoch().ok_or_else(not_leader)?;
                self.machine.connections.lock().unwrap().insert(connection, ConnectionTransaction {
                    epoch, login: session.login_name.clone(), life: Arc::downgrade(life),
                });
                Some(TransactionRequest { connection, epoch, action: TransactionAction::Begin })
            } else {
                if !self.node.is_leader() { return Err(not_leader()); }
                None
            };
            let command = Command { id: Uuid::new_v4(), login: session.login_name.clone(), principal_id: Some(principal_id), sql, seed: DetSeed::fresh(), rpc, txn, agent: None, shard: None };
            let v3 = v3 || cluster_resources::login_v3(&stmt)
                || self.machine.sql_v3_enabled() && matches!(stmt, Statement::Insert { .. } | Statement::Update { .. }
                    | Statement::Delete { .. } | Statement::DropTable { .. } | Statement::CreateTable { ledger: None, .. } | Statement::Permission { .. }
                    | Statement::CreateUser { .. } | Statement::DropUser { .. } | Statement::AlterUser { .. } | Statement::CreateRole { .. }
                    | Statement::DropRole { .. } | Statement::AlterRole { .. } | Statement::BeginTran { .. });
            let id = command.id;
            let format = if v3 { SqlFormat::V3 } else if versioned { SqlFormat::V2 } else { SqlFormat::Legacy };
            let payload = if versioned || v3 {
                serde_json::to_vec(&VersionedCommand { command, database: session.current_db.clone(), broker: None,
                    inspections: Vec::new(), clr: None })
            } else { serde_json::to_vec(&command) }.map_err(|_| unsupported())?;
            let outcome = self.propose_payload_format(id, payload, txn.map(|txn| txn.epoch), format).await;
            if begin && matches!(outcome, Err(CasError::Sql { number: 976 | 40510, .. })) && session.current_txn.is_none() {
                self.machine.connections.lock().unwrap().remove(&connection);
            }
            let (index, (result, current), changes) = outcome?;
            if !matches!(result, Err(CasError::Sql { number: 40512, .. })) {
                if current.is_none() {
                    session.cluster_txn_index = None;
                } else if session.current_txn.is_none() {
                    session.cluster_txn_index = Some(index);
                }
                session.current_txn = current.map(|(id, _)| id);
                session.trancount = current.map_or(0, |(_, count)| count);
                if current.is_none() { self.machine.connections.lock().unwrap().remove(&connection); }
            }
            session.last_error = result.as_ref().err().map_or(0, |error| cassql_exec::classify_error(error).0);
            if let Some(identity) = changes.scope_identity { session.scope_identity = Some(identity); }
            if let Some(identity) = changes.last_identity { session.last_identity = Some(identity); }
            session.last_rowcount = changes.rowcount.unwrap_or(0);
            result.map(|mut result| {
                if let Some(database) = &result.db_changed_to { session.current_db.clone_from(database); }
                if session.nocount {
                    result.events.retain(|event| !matches!(event, ExecEvent::Count(_)));
                    result.rows_affected = 0;
                }
                result
            })
        })
    }

    async fn propose(&self, command: Command) -> CasResult<Outcome> {
        self.propose_indexed(command, None).await.map(|(_, outcome)| outcome)
    }

    async fn propose_indexed(&self, command: Command, database: Option<&str>) -> CasResult<(u64, Outcome)> {
        let id = command.id;
        let epoch = command.txn.map(|txn| txn.epoch).or(command.agent.as_ref().map(|agent| agent.epoch));
        let payload = match database {
            Some(database) => serde_json::to_vec(&VersionedCommand { command, database: database.to_owned(), broker: None, inspections: Vec::new(), clr: None }),
            None => serde_json::to_vec(&command),
        }.map_err(|_| unsupported())?;
        self.propose_payload(id, payload, epoch, database.is_some()).await
    }

    async fn propose_payload(&self, id: Uuid, payload: Vec<u8>, epoch: Option<LeaderEpoch>, versioned: bool) -> CasResult<(u64, Outcome)> {
        self.propose_payload_format(id, payload, epoch, if versioned { SqlFormat::V2 } else { SqlFormat::Legacy }).await
            .map(|(index, outcome, _)| (index, outcome))
    }

    async fn propose_payload_format(&self, id: Uuid, payload: Vec<u8>, epoch: Option<LeaderEpoch>, format: SqlFormat) -> CasResult<(u64, Outcome, SessionChanges)> {
        if payload.len() > cassql_cluster::MAX_SQL_PAYLOAD_BYTES { return Err(unsupported()); }
        let (send, recv) = oneshot::channel();
        self.machine.pending.lock().unwrap().insert(id, send);
        let _pending = PendingReply { pending: &self.machine.pending, id };
        let write = async {
            let leader = || epoch.or_else(|| self.node.leader_epoch()).ok_or_else(not_leader);
            match (format, epoch) {
                (SqlFormat::V3, _) => self.node.propose_sql_v3(payload, leader()?).await,
                (SqlFormat::V2, _) => self.node.propose_sql_v2(payload, leader()?).await,
                (SqlFormat::Legacy, Some(epoch)) => self.node.propose_in_epoch(payload, epoch).await,
                (SqlFormat::Legacy, None) => self.node.propose(payload).await,
            }
        };
        let index = match tokio::time::timeout(PROPOSE_TIMEOUT, write).await {
            Ok(Ok(index)) => index,
            Ok(Err(error @ CasError::Sql { number: 976 | 40510, .. })) => return Err(error),
            _ => return Err(indeterminate()),
        };
        match recv.await {
            Ok((applied, result, session_changes)) if applied == index => Ok((index, result, session_changes)),
            _ => Err(indeterminate()),
        }
    }

    async fn cancel_abandoned(&self) {
        let Some(epoch) = self.node.leader_epoch() else { return; };
        let abandoned: Vec<_> = {
            let mut connections = self.machine.connections.lock().unwrap();
            connections.retain(|_, txn| txn.epoch == epoch || txn.life.strong_count() != 0);
            connections.iter().filter(|(_, txn)| txn.life.strong_count() == 0)
                .map(|(&id, txn)| (id, txn.login.clone())).collect()
        };
        for (id, login) in abandoned {
            if self.clear_transaction(id, login, epoch, TransactionAction::Disconnect).await.is_ok() {
                self.machine.connections.lock().unwrap().remove(&id);
            }
        }
    }

    /// Sem o corte (`None`), o nó ficou sem maioria e sem nada aberto: para sem selo e reabre pela recuperação, como depois de uma queda.
    async fn prepare_shutdown(&self, limit: Duration) -> CasResult<(OwnedRwLockWriteGuard<()>, Option<ShutdownCut>)> {
        let grace = tokio::time::Instant::now() + limit / 2;
        tokio::time::timeout(limit, async {
            // Drena BEGIN local e trabalho bloqueante antes de cortar o tráfego Raft.
            let admission = self.machine.tds_admission.clone().write_owned().await;
            let drained = async { loop {
                let ready = if self.node.sql_v4_enabled() {
                    self.node.authorize_read(PROPOSE_TIMEOUT).await
                } else if let Some(epoch) = self.node.leader_epoch() {
                    // Ordena atrás de BEGINs enviados antes da pausa, inclusive os indeterminados.
                    self.clear_transaction(Uuid::nil(), String::new(), epoch, TransactionAction::Drain).await
                } else {
                    self.node.authorize_read(PROPOSE_TIMEOUT).await
                };
                // Metade do prazo é para o cliente terminar. Depois, a transação esquecida aberta é desfeita; COMMIT já enviado, não.
                // Sem quórum a parada será recusada: nada é desfeito.
                if ready.is_ok() && self.node.sql_v4_enabled() && tokio::time::Instant::now() >= grace { self.release_open_v4().await?; }
                if ready.is_ok() && self.transactions_drained()? && !self.machine.v4_leader.busy()? {
                    if let Some(cut) = self.cut_drained_transactions().await? { return Ok::<ShutdownCut, CasError>(cut); }
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            } };
            // A leitura pode demorar com o cluster saudável: a falta de maioria é observada à parte.
            let cut = tokio::select! {
                biased;
                cut = drained => Some(cut?),
                () = self.wait_alone(grace, limit / 4) => None,
            };
            Ok((admission, cut))
        }).await.map_err(|_| CasError::Storage("janela de drenagem Raft esgotada".into()))?
    }

    /// Termina quando o nó está isolado sem interrupção e nada nele depende dos outros. Uma eleição normal acaba antes da tolerância.
    async fn wait_alone(&self, from: tokio::time::Instant, tolerance: Duration) {
        let mut since = None;
        loop {
            let (status, now) = (self.node.status(), tokio::time::Instant::now());
            since = isolated_since(since, &status, now);
            // Como líder, `Some(false)` já são segundos sem a resposta da maioria; `None` é a maioria que ainda não respondeu a este
            // mandato, e espera a tolerância.
            let lost = since.is_some_and(|(leader, start)| leader.is_some() && status.quorum_recent == Some(false) || now - start >= tolerance);
            // Sem conseguir conferir, não há parada sem selo: quem decide é a drenagem.
            if lost && now >= from && self.can_stop_unsealed(&status).unwrap_or(false) { return; }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// Sem maioria não há corte, e esperar por ela prenderia o último nó de uma parada conjunta. A recuperação exige a imagem local.
    /// Só no V4: no formato antigo a gravação avulsa não passa pela admissão que a parada fecha.
    fn can_stop_unsealed(&self, status: &cassql_cluster::ClusterStatus) -> CasResult<bool> {
        Ok(self.node.sql_v4_enabled() && self.sharding.is_none() && self.node.snapshot_index().is_some()
            && status.applied >= status.committed && self.machine.pending.lock().map_err(|_| unclean())?.is_empty()
            && self.transactions_drained()? && !self.machine.v4_leader.busy()?)
    }

    fn transactions_drained(&self) -> CasResult<bool> {
        match self.machine.gate.try_lock() {
            Ok(state) => Ok(state.transactions.is_empty()),
            Err(std::sync::TryLockError::Poisoned(_)) => Err(unclean()),
            Err(std::sync::TryLockError::WouldBlock) => Ok(false),
        }
    }

    async fn cut_drained_transactions(&self) -> CasResult<Option<ShutdownCut>> {
        let cut = self.node.try_shutdown_cut().await?;
        if cut.is_some() && self.transactions_drained()? && !self.machine.v4_leader.busy()? { Ok(cut) } else { Ok(None) }
    }

    async fn run_agent_tick(&self) -> CasResult<()> {
        let Some(epoch) = self.node.leader_epoch() else { return Ok(()); };
        let seed = DetSeed::fresh();
        let work = {
            let Ok(_gate) = self.machine.gate.try_lock() else { return Ok(()); };
            let engine = self.machine.engine()?;
            let agent = engine.agent.lock().map_err(|_| CasError::Storage("Agent indisponível".into()))?;
            agent.next_raft_work(chrono::DateTime::from_timestamp_micros(seed.now_utc_micros).expect("relógio UTC fora da faixa"))
        };
        let Some(work) = work else { return Ok(()); };
        if self.node.sql_v4_enabled() {
            return match self.agent_work_v4(epoch, work, seed).await {
                // Nada foi concluído ou só o log sabe: o próximo tick consulta o cursor confirmado.
                Err(error @ (CasError::Sql { .. } | CasError::RaftV4PolicyChanged)) => {
                    tracing::warn!(%error, "Trabalho do Agent Raft adiado");
                    Ok(())
                }
                result => result,
            };
        }
        let command = Command { id: Uuid::new_v4(), login: String::new(), principal_id: None, sql: String::new(), seed,
             rpc: None, txn: None, agent: Some(AgentRequest { epoch, work }), shard: None };
        match self.propose(command).await {
            Ok((Err(CasError::Sql { number: 40512, .. }), _)) => Ok(()),
            Ok((result, _)) => result.map(|_| ()),
            // O próximo tick consulta o cursor confirmado; não reenvia a proposta.
            Err(CasError::Sql { number: 976 | 40511, .. }) => Ok(()),
            Err(error) => Err(error),
        }
    }
}

type Isolation = Option<(Option<u64>, tokio::time::Instant)>;

/// Desde quando o nó está sem líder, ou é um líder sem resposta recente da maioria. Outro líder, ou assumir a liderança, recomeça a contagem.
fn isolated_since(since: Isolation, status: &cassql_cluster::ClusterStatus, now: tokio::time::Instant) -> Isolation {
    let alone = status.leader.is_none() || status.leader == Some(status.node_id) && status.quorum_recent != Some(true);
    alone.then(|| since.filter(|(leader, _)| *leader == status.leader).unwrap_or((status.leader, now)))
}

fn authenticated_id(session: &SessionState) -> CasResult<i32> {
    session.cluster_principal_id.ok_or_else(|| CasError::Sql { number: 18456, message: "Identidade SQL Raft ausente.".into() })
}

fn redact_security_error(error: CasError) -> CasError {
    match error {
        CasError::Sql { number, .. } => CasError::Sql { number, message: "Operação de segurança recusada.".into() },
        CasError::Storage(_) | CasError::Io(_) | CasError::Serde(_) => CasError::Storage("Falha ao persistir a política Raft.".into()),
        _ => CasError::Sql { number: 15247, message: "Operação de segurança recusada.".into() },
    }
}

fn stale_transaction() -> CasError {
    CasError::Sql { number: 40512, message: "Transação Raft indisponível nesta liderança; reconecte.".into() }
}

fn not_leader() -> CasError {
    CasError::Sql { number: 976, message: "Este nó não é o líder Raft; reconecte pelo gateway rw.".into() }
}

fn indeterminate() -> CasError {
    CasError::Sql { number: 40511, message: "Resultado Raft indeterminado; confira o estado antes de reenviar a instrução.".into() }
}

fn unsupported() -> CasError {
    CasError::Sql { number: 40510, message: "Instrução fora do subconjunto SQL permitido no modo Raft.".into() }
}

fn identifier(name: &str) -> bool {
    name.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
        && name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
}

fn table(name: &ObjectName) -> bool {
    (1..=2).contains(&name.parts.len()) && name.schema().is_none_or(|s| s.eq_ignore_ascii_case("dbo"))
        && identifier(name.name()) && !name.name().to_ascii_lowercase().starts_with("sys")
        && !name.name().eq_ignore_ascii_case("spt_values")
}

fn expr(expr: &Expr, depth: u8, variables: &HashSet<&str>) -> bool {
    if depth > 32 {
        return false;
    }
    let child = |value: &Expr| self::expr(value, depth + 1, variables);
    match expr {
        Expr::Literal(_) => true,
        Expr::Variable(name) => bound_variable(name, variables),
        Expr::Identifier(name) => identifier(name),
        Expr::CompoundIdentifier(parts) => parts.iter().all(|p| identifier(p)),
        Expr::Unary { expr, .. } | Expr::IsNull { expr, .. } => child(expr),
        Expr::Binary { left, right, .. } => child(left) && child(right),
        Expr::Function { name, args, distinct: false, over: None, within_group }
            if name.parts.len() == 1 && within_group.is_empty() =>
        {
            match name.name().to_ascii_uppercase().as_str() {
                "COUNT" => matches!(args.as_slice(), [FunctionArg::Star]),
                "NEWID" | "GETDATE" | "GETUTCDATE" | "SYSDATETIME" | "SYSUTCDATETIME" | "SYSDATETIMEOFFSET" => args.is_empty(),
                _ => false,
            }
        }
        _ => false,
    }
}

fn bound_variable(name: &str, variables: &HashSet<&str>) -> bool {
    name.starts_with('@') && !name.starts_with("@@") && variables.contains(name.to_ascii_lowercase().as_str())
}

fn constant(expr: &Expr, variables: &HashSet<&str>) -> bool {
    match expr {
        Expr::Literal(_) => true,
        Expr::Variable(name) => bound_variable(name, variables),
        Expr::Unary { expr, .. } => match expr.as_ref() {
            Expr::Literal(_) => true,
            Expr::Variable(name) => bound_variable(name, variables),
            _ => false,
        },
        Expr::Function { args, .. } => args.is_empty() && self::expr(expr, 0, variables),
        _ => false,
    }
}

fn rpc_has_discarded_clause(tokens: &[Token], stmt: &Statement) -> bool {
    let insert = matches!(stmt, Statement::Insert { .. });
    let dml = insert || matches!(stmt, Statement::Update { .. } | Statement::Delete { .. });
    if insert && tokens.windows(2).any(|pair| matches!(pair, [Token::Insert, Token::Top])) {
        return true;
    }

    tokens.iter().enumerate().any(|(i, token)| {
        // AS e ponto não distinguem cláusulas de identificadores. Delimite nomes ambíguos.
        let tail = &tokens[i..];
        match token {
            Token::Option => matches!(tail, [_, Token::LParen, ..]),
            Token::With if dml => matches!(tail, [_, Token::LParen, ..]),
            Token::For if !insert => matches!(tail, [_, Token::Ident(name), ..] if name.eq_ignore_ascii_case("system_time")),
            Token::Ident(name) if !insert && name.eq_ignore_ascii_case("tablesample") => {
                matches!(tail, [_, Token::LParen, ..])
                    || matches!(tail, [_, Token::Ident(mode), Token::LParen, ..] if mode.eq_ignore_ascii_case("system"))
            }
            Token::Ident(name) if !insert && name.eq_ignore_ascii_case("window") => {
                matches!(tail, [_, Token::Ident(_), Token::As, Token::LParen, ..])
            }
            _ => false,
        }
    })
}

fn transaction_statement(stmt: &Statement) -> bool {
    matches!(stmt, Statement::BeginTran { .. } | Statement::Commit { .. } | Statement::Rollback { .. } | Statement::SaveTran { .. })
}

fn security_statement(stmt: &Statement) -> bool {
    matches!(stmt, Statement::CreateLogin { .. } | Statement::AlterLogin { .. } | Statement::DropLogin { .. }
        | Statement::CreateUser { .. } | Statement::AlterUser { .. } | Statement::DropUser { .. }
        | Statement::CreateRole { .. } | Statement::AlterRole { .. } | Statement::DropRole { .. }
        | Statement::CreateServerRole { .. } | Statement::AlterServerRole { .. } | Statement::DropServerRole { .. }
        | Statement::Permission { .. })
}

fn security_option(token: &Token) -> Option<&str> {
    match token {
        Token::Ident(name) | Token::QuotedIdent(name) => Some(name),
        other => other.keyword_str(),
    }
}

fn login_options(options: &[(String, String)], v3: bool) -> bool {
    let mut seen = HashSet::new();
    options.iter().all(|(key, value)| {
        let key = key.to_ascii_uppercase();
        let valid = match key.as_str() {
            "CHECK_POLICY" | "CHECK_EXPIRATION" => value.eq_ignore_ascii_case("OFF"),
            "DEFAULT_DATABASE" => value.eq_ignore_ascii_case("master") || v3 && identifier(value),
            "NAME" => identifier(value),
            "OLD_PASSWORD" => !value.is_empty(),
            _ => false,
        };
        valid && seen.insert(key)
    })
}

fn user_options(mut tokens: &[Token], allowed: &[&str]) -> bool {
    let Some(offset) = tokens.iter().position(|token| *token == Token::With) else { return true; };
    tokens = &tokens[offset + 1..];
    let mut seen = HashSet::new();
    loop {
        let [key, Token::Eq, value, rest @ ..] = tokens else { return false; };
        let Some(key) = security_option(key).map(str::to_ascii_lowercase) else { return false; };
        if !allowed.contains(&key.as_str()) || !seen.insert(key) || !security_option(value).is_some_and(identifier) {
            return false;
        }
        match rest {
            [] => return true,
            [Token::Comma, tail @ ..] => tokens = tail,
            _ => return false,
        }
    }
}

fn allow_security(stmt: &Statement, tokens: &[Token], resources: bool, v3: bool) -> bool {
    use cassql_sql_parser::{AlterRoleAction, PermissionAction};
    let mut end = tokens.len();
    while end > 0 && matches!(tokens[end - 1], Token::Eof | Token::Semicolon) { end -= 1; }
    let tokens = &tokens[..end];
    if tokens.iter().any(|token| matches!(token, Token::Go | Token::Semicolon)) { return false; }
    let password_count = tokens.windows(2).filter(|pair| matches!(pair, [Token::Password, Token::Eq])).count();
    let member = |action: &AlterRoleAction| match action {
        AlterRoleAction::AddMember(name) | AlterRoleAction::DropMember(name) | AlterRoleAction::NewName(name) => identifier(name),
    };
    match stmt {
        Statement::CreateLogin { name, password: Some(password), options } => {
            identifier(name) && !password.is_empty() && password_count == 1 && login_options(options, v3)
                && options.iter().all(|(key, _)| !key.eq_ignore_ascii_case("NAME") && !key.eq_ignore_ascii_case("OLD_PASSWORD"))
        }
        Statement::AlterLogin { name, password, enable, unlock, options } => {
            identifier(name) && !*unlock && password.as_ref().is_none_or(|password| !password.is_empty())
                && password_count == usize::from(password.is_some()) && login_options(options, v3)
                && (password.is_some() || enable.is_some() || !options.is_empty())
                && (password.is_some() || options.iter().all(|(key, _)| !key.eq_ignore_ascii_case("OLD_PASSWORD")))
        }
        Statement::DropLogin { name } | Statement::DropServerRole { name }
        | Statement::DropUser { name, .. } | Statement::DropRole { name, .. } => identifier(name),
        Statement::CreateUser { name, for_login, default_schema, .. } => {
            identifier(name) && for_login.as_deref().is_none_or(identifier) && default_schema.as_deref().is_none_or(identifier)
                && user_options(tokens, &["default_schema"])
        }
        Statement::AlterUser { name, new_name, login, default_schema } => {
            identifier(name) && [new_name, login, default_schema].iter().all(|name| name.as_deref().is_none_or(identifier))
                && (new_name.is_some() || login.is_some() || default_schema.is_some())
                && user_options(tokens, &["name", "login", "default_schema"])
        }
        Statement::CreateRole { name, authorization: None } => identifier(name),
        Statement::CreateServerRole { name, authorization } => identifier(name) && authorization.as_deref().is_none_or(identifier),
        Statement::AlterRole { name, action } | Statement::AlterServerRole { name, action } => identifier(name) && member(action),
        Statement::Permission { action, permissions, principals, on_object, class, columns, as_principal,
            grant_option_for: false, with_grant_option, cascade } => {
            let connector = if *action == PermissionAction::Revoke { Token::From } else { Token::To };
            let Some(pos) = tokens.iter().position(|token| *token == connector) else { return false; };
            let suffix_ok = matches!((&tokens[pos + 1..], action), ([_], _)
                | ([_, Token::With, Token::Grant, Token::Option], PermissionAction::Grant)
                | ([_, Token::Cascade], PermissionAction::Revoke));
            suffix_ok && as_principal.is_none() && (!*with_grant_option || *action == PermissionAction::Grant)
                && (!*cascade || *action == PermissionAction::Revoke) && principals.len() == 1 && identifier(&principals[0])
                && permissions.len() == 1 && permissions[0] != "CREATE AGGREGATE"
                && (resources || !cluster_resources::resource_permission(stmt))
                && permissions[0].parse::<cassql_auth::Permission>().is_ok_and(|perm| {
                    if perm.is_server_level() {
                        on_object.is_none() && class.is_none() && columns.is_empty() && !*with_grant_option && !*cascade
                    } else {
                        match (class.as_deref(), on_object) {
                            (None, None) => columns.is_empty(),
                     (None | Some("OBJECT"), Some(object)) => table(object) && columns.iter().all(|col| identifier(col)),
                             (Some("SCHEMA"), Some(object)) => object.parts.len() == 1 && identifier(object.name()) && columns.is_empty(),
                             (Some("SERVICE" | "CONTRACT" | "MESSAGE TYPE" | "ASSEMBLY"), Some(object)) if resources =>
                                 object.parts.len() == 1 && !object.name().is_empty() && object.name().encode_utf16().count() <= 256 && columns.is_empty(),
                            _ => false,
                        }
                    }
                })
        }
        _ => false,
    }
}

fn validate_submission(sql: &str, rpc: Option<RpcValidation<'_>>, read_only: bool) -> CasResult<Statement> {
    validate_batch_inner(sql, rpc, read_only, &mut SessionState::default(), false, false)
}

fn validate_batch(sql: &str, rpc: Option<RpcValidation<'_>>, read_only: bool, session: &mut SessionState) -> CasResult<Statement> {
    // Entradas já aceitas mantêm a validação anterior durante a aplicação.
    validate_batch_inner(sql, rpc, read_only, session, true, false)
}

fn local_batch(sql: &str) -> Option<Vec<Statement>> {
    if sql.len() > MAX_BATCH_BYTES || cassql_sql_lexer::tokenize(sql).ok()?.contains(&Token::Go) { return None; }
    let mut batches = cassql_sql_parser::parse_batches(sql).ok()?;
    let batch = batches.pop()?;
    // O parser representa SET com várias opções como um bloco de SETs, sem comandos de controle.
    let mut expanded = Vec::with_capacity(batch.len());
    for stmt in batch {
        match stmt {
            Statement::Block(stmts) if !stmts.is_empty() && stmts.iter().all(|stmt| matches!(stmt, Statement::SetOption(_))) => expanded.extend(stmts),
            stmt => expanded.push(stmt),
        }
    }
    (batches.is_empty() && !expanded.is_empty() && (expanded.iter().all(local_statement)
        || matches!(expanded.as_slice(), [Statement::Kill { spid: Expr::Literal(Literal::Int(_)) }])
        || matches!(expanded.as_slice(), [stmt] if raft_agent_call(stmt).is_some_and(|(name, _)| name == "sp_help_jobhistory")))).then_some(expanded)
}

fn insert_identity_batch(sql: &str) -> Option<(String, String)> {
    if sql.len() > MAX_BATCH_BYTES { return None; }
    let tokens = cassql_sql_lexer::tokenize_spanned(sql).ok()?;
    if tokens.iter().any(|token| token.token == Token::Go) { return None; }
    let statements: [Statement; 2] = cassql_sql_parser::parse_sql(sql).ok()?.try_into().ok()?;
    let [insert @ Statement::Insert { source: InsertSource::Values(_) | InsertSource::DefaultValues, .. }, Statement::Query(query)] = statements else { return None; };
    let SetExpr::Select(body) = &query.body else { return None; };
    if !query.ctes.is_empty() || !query.order_by.is_empty() || query.offset_fetch.is_some() || query.for_clause.is_some()
        || query.max_recursion.is_some() || body.top.is_some() || body.distinct || body.into.is_some() || !body.from.is_empty()
        || body.where_clause.is_some() || body.having.is_some() || !body.group_by.is_empty() { return None; }
    let [SelectItem::Expr { expr: Expr::Function { name, args, distinct: false, over: None, within_group }, alias }] = body.projection.as_slice() else { return None; };
    if name.parts.len() != 1 || !name.name().eq_ignore_ascii_case("SCOPE_IDENTITY") || !args.is_empty() || !within_group.is_empty() { return None; }
    let insert = cassql_sql_parser::query_store_statement_text(sql, tokens, &insert)?;
    Some((insert, alias.clone().unwrap_or_default()))
}

fn read_rpc_declarations(declarations: &str) -> CasResult<Vec<(String, cassql_types::SqlType)>> {
    if declarations.len() > MAX_BATCH_BYTES { return Err(unsupported()); }
    let decls = scalar_rpc_declarations(declarations)?;
    if decls.len() > cassql_net::server::CLUSTER_MAX_RPC_ARGS { return Err(unsupported()); }
    Ok(decls)
}

fn local_statement(stmt: &Statement) -> bool {
    match stmt {
        Statement::Query(query) => read_query(query),
        Statement::Use { database } => identifier(database),
        Statement::Print(expr) | Statement::SetVariable { value: expr, .. } => read_expr(expr),
        Statement::Declare { items } => items.iter().all(|item| matches!(item,
            DeclareItem::Var { data_type, default, .. } if read_type(data_type) && default.as_ref().is_none_or(read_expr))),
        Statement::If { condition, then_branch, else_branch } => {
            let branch = |stmt: &Statement| matches!(stmt, Statement::Query(_) | Statement::Exec(_)) && local_statement(stmt);
            read_expr(condition) && branch(then_branch) && else_branch.as_deref().is_none_or(branch)
        }
        Statement::Exec(call) if call.args.is_empty() && call.return_var.is_none() => {
            use cassql_sql_parser::ExecTarget;
            let ExecTarget::DynamicSql(Expr::Literal(Literal::String(sql) | Literal::NString(sql))) = &call.target else { return false; };
            // Só uma projeção constante. O caminho dinâmico não pode reler tabelas, executar outra rotina nem abrir transação.
            !cassql_sql_lexer::tokenize(sql).is_ok_and(|tokens| tokens.contains(&Token::Go))
                && cassql_sql_parser::parse_sql(sql).is_ok_and(|batch| matches!(batch.as_slice(), [Statement::Query(query)]
                if query.ctes.is_empty() && query.order_by.is_empty() && query.offset_fetch.is_none() && query.for_clause.is_none()
                    && matches!(&query.body, SetExpr::Select(select) if select.from.is_empty() && select.into.is_none()
                        && select.having.is_none() && select.group_by.is_empty() && select.where_clause.is_none() && select.top.is_none()
                        && select.projection.iter().all(|item| matches!(item, SelectItem::Expr { expr, .. } if read_connection_expr(expr))))))
        }
        Statement::SetOption(SetOption::OnOff { option, .. }) => matches!(option.to_ascii_uppercase().as_str(),
            "NOCOUNT" | "ANSI_NULLS" | "ANSI_WARNINGS" | "ANSI_PADDING" | "QUOTED_IDENTIFIER" | "ANSI_NULL_DFLT_ON"
            | "ANSI_NULL_DFLT_OFF" | "ANSI_DEFAULTS" | "ARITHABORT" | "ARITHIGNORE" | "CONCAT_NULL_YIELDS_NULL" | "NUMERIC_ROUNDABORT"
            | "XACT_ABORT" | "IMPLICIT_TRANSACTIONS"),
        Statement::SetOption(SetOption::Other { option, .. }) => matches!(option.to_ascii_uppercase().as_str(),
            "DATEFORMAT" | "DATEFIRST" | "LANGUAGE" | "ROWCOUNT" | "TEXTSIZE" | "LOCK_TIMEOUT"),
        Statement::SetOption(SetOption::TransactionIsolationLevel(cassql_sql_parser::IsolationLevelAst::ReadCommitted)) => true,
        _ => false,
    }
}

fn read_query(query: &Query) -> bool {
    fn body(set: &SetExpr) -> bool {
        match set {
            SetExpr::Select(select) => select.into.is_none()
                && select.top.as_ref().is_none_or(|top| read_expr(&top.count))
                && select.projection.iter().all(|item| match item {
                    SelectItem::Wildcard | SelectItem::QualifiedWildcard(_) => true,
                    SelectItem::Expr { expr, .. } | SelectItem::VarAssign { expr, .. } => read_expr(expr),
                })
                && select.from.iter().all(read_join)
                && select.where_clause.as_ref().is_none_or(read_expr)
                && select.having.as_ref().is_none_or(read_expr)
                && select.group_by.iter().all(|group| match group {
                    GroupByExpr::Expr(expr) => read_expr(expr),
                    GroupByExpr::Rollup(exprs) | GroupByExpr::Cube(exprs) => exprs.iter().all(read_expr),
                    GroupByExpr::GroupingSets(sets) => sets.iter().flatten().all(read_expr),
                }),
            SetExpr::Query(query) => read_query(query),
            SetExpr::SetOperation { left, right, .. } => body(left) && body(right),
            SetExpr::Values(rows) => rows.iter().flatten().all(read_expr),
        }
    }
    query.ctes.iter().all(|cte| read_query(&cte.query)) && body(&query.body)
        && query.order_by.iter().all(|item| read_expr(&item.expr))
        && query.offset_fetch.as_ref().is_none_or(|offset| read_expr(&offset.offset) && offset.fetch.as_ref().is_none_or(read_expr))
}

fn read_join(from: &TableWithJoins) -> bool {
    fn factor(source: &TableFactor) -> bool {
        match source {
            TableFactor::Table { name, hints, .. } => (1..=3).contains(&name.parts.len()) && !name.name().starts_with(['#', '@'])
                && hints.iter().all(|hint| matches!(hint.to_ascii_uppercase().as_str(), "NOLOCK" | "READUNCOMMITTED" | "READCOMMITTED")),
            TableFactor::Derived { subquery, .. } => read_query(subquery),
            TableFactor::NestedJoin(from) => read_join(from),
            TableFactor::TableFunction { name, args, .. } => {
                ((name.parts.len() == 1 && matches!(name.name().to_ascii_uppercase().as_str(),
                    "GENERATE_SERIES" | "STRING_SPLIT" | "OPENJSON" | "REGEXP_MATCHES" | "REGEXP_SPLIT_TO_TABLE"))
                    || (name.parts.len() <= 2 && name.schema().is_none_or(|s| s.eq_ignore_ascii_case("sys"))
                        && name.name().eq_ignore_ascii_case("fn_my_permissions"))) && args.iter().all(read_expr)
            }
        }
    }
    factor(&from.relation) && from.joins.iter().all(|join| factor(&join.relation) && join.on.as_ref().is_none_or(read_expr))
}

fn read_expr(expr: &Expr) -> bool {
    let optional = |expr: &Option<Box<Expr>>| expr.as_deref().is_none_or(read_expr);
    match expr {
        Expr::Literal(_) | Expr::Identifier(_) | Expr::CompoundIdentifier(_) | Expr::Variable(_) | Expr::Star | Expr::QualifiedStar(_) => true,
        Expr::Unary { expr, .. } | Expr::IsNull { expr, .. } | Expr::Collate { expr, .. } => read_expr(expr),
        Expr::Cast { expr, data_type, .. } => read_type(data_type) && read_expr(expr),
        Expr::Convert { expr, data_type, style, .. } => read_type(data_type) && read_expr(expr) && optional(style),
        Expr::Binary { left, right, .. } | Expr::IsDistinctFrom { left, right, .. } => read_expr(left) && read_expr(right),
        Expr::InList { expr, list, .. } => read_expr(expr) && list.iter().all(read_expr),
        Expr::InSubquery { expr, subquery, .. } | Expr::QuantifiedCompare { left: expr, subquery, .. } => read_expr(expr) && read_query(subquery),
        Expr::Between { expr, low, high, .. } => read_expr(expr) && read_expr(low) && read_expr(high),
        Expr::Like { expr, pattern, escape, .. } => read_expr(expr) && read_expr(pattern) && optional(escape),
        Expr::Exists { subquery, .. } => read_query(subquery),
        Expr::Subquery(subquery) => read_query(subquery),
        Expr::Case { operand, when_clauses, else_result } => optional(operand) && optional(else_result)
            && when_clauses.iter().all(|(condition, result)| read_expr(condition) && read_expr(result)),
        Expr::Function { name, args, over, within_group, .. } => name.parts.len() == 1
            && matches!(name.name().to_ascii_uppercase().as_str(),
                "ABS" | "AVG" | "CAST" | "CEILING" | "CHAR" | "CHARINDEX" | "CHOOSE" | "COALESCE" | "CONCAT" | "CONCAT_WS" | "CONNECTIONPROPERTY"
                | "COUNT" | "COUNT_BIG" | "DATALENGTH" | "DATEADD" | "DATEFROMPARTS" | "DATEDIFF" | "DATEDIFF_BIG" | "DATENAME" | "DATEPART"
                | "DAY" | "DB_ID" | "DB_NAME" | "DATABASEPROPERTYEX" | "DENSE_RANK" | "EOMONTH" | "FIRST_VALUE" | "FLOOR" | "FORMAT"
                | "GETDATE" | "GETUTCDATE" | "HAS_DBACCESS" | "HAS_PERMS_BY_NAME" | "HOST_NAME" | "IIF" | "ISNULL" | "ISNUMERIC" | "JSON_QUERY"
                | "JSON_VALUE" | "LAG" | "LAST_VALUE" | "LEAD" | "LEFT" | "LEN" | "LOWER" | "LTRIM" | "MAX" | "MIN" | "MONTH" | "NEWID" | "NTILE"
                | "NULLIF" | "OBJECT_ID" | "OBJECT_NAME" | "OBJECT_SCHEMA_NAME" | "OBJECTPROPERTY" | "OBJECTPROPERTYEX" | "ORIGINAL_LOGIN"
                | "PARSENAME" | "QUOTENAME" | "RAND" | "RANK" | "REPLACE" | "RIGHT" | "ROUND" | "ROW_NUMBER" | "RTRIM" | "SCHEMA_ID"
                | "SCHEMA_NAME" | "SCOPE_IDENTITY" | "SERVERPROPERTY" | "SESSION_CONTEXT" | "SESSION_USER" | "SPACE" | "STRING_AGG" | "SUBSTRING"
                | "SUM" | "SUSER_ID" | "SUSER_NAME" | "SUSER_SNAME" | "SYSDATETIME" | "SYSDATETIMEOFFSET" | "SYSUTCDATETIME" | "TRIM" | "TYPE_ID"
                | "UPPER" | "USER_ID" | "USER_NAME" | "XACT_STATE" | "YEAR" | "APP_NAME" | "COL_LENGTH" | "COL_NAME" | "IS_SRVROLEMEMBER" | "IS_ROLEMEMBER"
                | "REPLICATE" | "STUFF" | "REVERSE" | "PATINDEX" | "ASCII" | "UNICODE" | "NCHAR" | "STR" | "TRANSLATE"
                | "POWER" | "SQRT" | "SQUARE" | "SIGN" | "EXP" | "LOG" | "LOG10" | "PI" | "SIN" | "COS" | "TAN" | "ASIN" | "ACOS" | "ATAN" | "ATN2" | "RADIANS" | "DEGREES"
                | "GREATEST" | "LEAST" | "ISDATE" | "ISJSON" | "JSON_MODIFY" | "JSON_ARRAY" | "JSON_OBJECT" | "TIMEFROMPARTS" | "DATE_BUCKET"
                | "DATETIMEFROMPARTS" | "DATETIME2FROMPARTS" | "DATETIMEOFFSETFROMPARTS" | "SMALLDATETIMEFROMPARTS" | "SWITCHOFFSET" | "TODATETIMEOFFSET" | "DATETRUNC"
                | "HASHBYTES" | "CHECKSUM" | "BINARY_CHECKSUM" | "STDEV" | "STDEVP" | "VAR" | "VARP" | "GROUPING" | "PERCENT_RANK" | "CUME_DIST"
                | "REGEXP_LIKE" | "REGEXP_REPLACE" | "REGEXP_SUBSTR" | "REGEXP_INSTR" | "REGEXP_COUNT" | "INDEXPROPERTY" | "COLUMNPROPERTY" | "INDEX_COL" | "OBJECT_DEFINITION"
                | "IDENT_CURRENT" | "IDENT_SEED" | "IDENT_INCR" | "DATABASE_PRINCIPAL_ID" | "TYPE_NAME"
                | "CURRENT_TIMESTAMP" | "CURRENT_DATE" | "CURRENT_USER")
            && args.iter().all(|arg| match arg { FunctionArg::Star => true, FunctionArg::Expr(expr) => read_expr(expr) })
            && within_group.iter().all(|item| read_expr(&item.expr))
            && over.as_ref().is_none_or(|spec| {
                let bound = |bound: &WindowFrameBound| match bound {
                    WindowFrameBound::Preceding(expr) | WindowFrameBound::Following(expr) => read_expr(expr),
                    WindowFrameBound::UnboundedPreceding | WindowFrameBound::CurrentRow | WindowFrameBound::UnboundedFollowing => true,
                };
                spec.partition_by.iter().all(read_expr) && spec.order_by.iter().all(|item| read_expr(&item.expr))
                    && spec.frame.as_ref().is_none_or(|frame| bound(&frame.start) && frame.end.as_ref().is_none_or(bound))
            }),
        Expr::Default => false,
    }
}

fn read_connection_expr(expr: &Expr) -> bool {
    match expr {
        Expr::Cast { expr, data_type, .. } | Expr::Convert { expr, data_type, style: None, .. } => read_type(data_type) && read_connection_expr(expr),
        Expr::Function { name, args, distinct: false, over: None, within_group } => name.parts.len() == 1 && within_group.is_empty()
            && name.name().eq_ignore_ascii_case("CONNECTIONPROPERTY")
            && matches!(args.as_slice(), [FunctionArg::Expr(Expr::Literal(Literal::String(value) | Literal::NString(value)))] if value.eq_ignore_ascii_case("net_transport")),
        _ => false,
    }
}

fn read_type(ty: &DataType) -> bool {
    !matches!(ty, DataType::Custom(name) if name.parts.len() != 1 || !name.name().eq_ignore_ascii_case("sysname"))
}

fn validate_batch_inner(
    sql: &str, rpc: Option<RpcValidation<'_>>, read_only: bool, session: &mut SessionState,
    allow_legacy_delegation: bool, resources: bool,
) -> CasResult<Statement> {
    validate_versioned_batch(sql, rpc, read_only, session, allow_legacy_delegation, resources, false)
}

fn validate_versioned_batch(
    sql: &str, rpc: Option<RpcValidation<'_>>, read_only: bool, session: &mut SessionState,
    allow_legacy_delegation: bool, resources: bool, v3: bool,
) -> CasResult<Statement> {
    // Só CREATE/ALTER ASSEMBLY passa do limite comum, porque traz o binário no texto.
    let oversized = sql.len() > MAX_BATCH_BYTES;
    if oversized {
        let mut words = sql.split_whitespace();
        if !(resources && rpc.is_none() && sql.len() <= cassql_net::server::CLUSTER_MAX_ASSEMBLY_SQL_BYTES
            && words.next().is_some_and(|word| word.eq_ignore_ascii_case("CREATE") || word.eq_ignore_ascii_case("ALTER"))
            && words.next().is_some_and(|word| word.eq_ignore_ascii_case("ASSEMBLY")))
        {
            return Err(unsupported());
        }
    }
    // Bloqueie GO antes que o divisor de scripts expanda repetições.
    let rpc_tokens = if rpc.is_some() || resources {
        let tokens = cassql_sql_lexer::tokenize(sql).map_err(|_| unsupported())?;
        if tokens.contains(&Token::Go) {
            return Err(unsupported());
        }
        rpc.is_some().then_some(tokens)
    } else {
        None
    };
    if rpc.is_none() && sql.lines().any(|line| {
        let code = line.split_once("--").map_or(line, |(code, _)| code);
        code.split_whitespace().next().is_some_and(|word| word.eq_ignore_ascii_case("GO"))
    }) {
        return Err(unsupported());
    }
    let mut batches = cassql_sql_parser::parse_batches(sql).map_err(|_| unsupported())?;
    let Some(mut batch) = batches.pop() else { return Err(unsupported()) };
    if !batches.is_empty() { return Err(unsupported()); }
    if oversized && !matches!(batch.as_slice(), [Statement::Clr(cassql_sql_parser::ClrStmt::CreateAssembly { .. }
        | cassql_sql_parser::ClrStmt::AlterAssembly { .. })])
    {
        return Err(unsupported());
    }
    if batch.len() != 1 {
        if resources && rpc.is_none() && (cluster_resources::ledger_verify_batch(&batch)
            || !read_only && cluster_resources::broker_batch(&batch)) {
            return Ok(Statement::Block(batch));
        }
        return Err(unsupported());
    }
    let stmt = batch.pop().ok_or_else(unsupported)?;
    if v3 && matches!(stmt, Statement::DropDatabase { .. } | Statement::AlterDatabase { .. }) {
        if rpc.is_none() && cluster_resources::database_v3(&stmt, sql) {
            if read_only { det::read_only_scope(det::ensure_writable)?; }
            return Ok(stmt);
        }
        return Err(CasError::Sql { number: 40510, message: "Opção de banco fora do subconjunto determinístico Raft.".into() });
    }
    if v3 && resources && cluster_resources::table_ddl_v3(&stmt)
        && !matches!(stmt, Statement::CreateTable { ledger: Some(_), .. } | Statement::DropTable { .. }) {
        if rpc.is_none() && cluster_resources::table_v3(&stmt, sql) {
            if read_only { det::read_only_scope(det::ensure_writable)?; }
            return Ok(stmt);
        }
        return Err(CasError::Sql { number: 40510, message: "Definição de tabela ou índice fora do subconjunto determinístico Raft.".into() });
    }
    if let Some(allowed) = resources.then(|| cluster_resources::ledger_statement(&stmt, sql, rpc.is_some(), read_only)).flatten() {
        return allowed.map(|()| stmt);
    }
    if resources && cluster_resources::broker_write(&stmt) {
        if read_only { det::read_only_scope(det::ensure_writable)?; }
        if rpc.is_none() && cluster_resources::broker_statement(&stmt) { return Ok(stmt); }
        return Err(unsupported());
    }
    if let Some(clr) = resources.then(|| cluster_clr::classify(&stmt)).flatten() {
        if read_only { det::read_only_scope(det::ensure_writable)?; }
        if rpc.is_some() { return Err(unsupported()); }
        return clr.map(|_| stmt);
    }
    if matches!(stmt, Statement::Clr(_)) || stmt.external_name().is_some() {
        return Err(unsupported());
    }
    if matches!(stmt, Statement::Exec(_)) {
        let (name, _) = raft_agent_call(&stmt).ok_or_else(unsupported)?;
        let tokens = cassql_sql_lexer::tokenize(sql).map_err(|_| unsupported())?;
        if rpc.is_some() || tokens.iter().any(|token| matches!(token, Token::With | Token::Go)) {
            return Err(unsupported());
        }
        if read_only && name != "sp_help_jobhistory" { det::read_only_scope(det::ensure_writable)?; }
        return Ok(stmt);
    }
    if security_statement(&stmt) {
        let tokens = cassql_sql_lexer::tokenize(sql).map_err(|_| unsupported())?;
        if rpc.is_some() || !allow_security(&stmt, &tokens, resources, v3) { return Err(unsupported()); }
        if !allow_legacy_delegation && matches!(stmt, Statement::Permission { with_grant_option: true, .. }
            | Statement::Permission { cascade: true, .. })
        {
            return Err(unsupported());
        }
        if read_only { return det::read_only_scope(det::ensure_writable).map(|()| stmt); }
        return Ok(stmt);
    }
    let guarded = transaction_statement(&stmt) || matches!(stmt, Statement::Update { .. } | Statement::Delete { .. });
    let rpc_tokens = if guarded && rpc_tokens.is_none() {
        Some(cassql_sql_lexer::tokenize(sql).map_err(|_| unsupported())?)
    } else {
        rpc_tokens
    };
    let mut decls = Vec::new();
    if let Some(rpc) = rpc {
        let declarations = match rpc {
            RpcValidation::Prepare(text) => text,
            RpcValidation::Execute(params) => &params.declarations,
        };
        if declarations.len() > MAX_BATCH_BYTES {
            return Err(unsupported());
        }
        decls = scalar_rpc_declarations(declarations)?;
        if decls.len() > cassql_net::server::CLUSTER_MAX_RPC_ARGS {
            return Err(unsupported());
        }
        if let RpcValidation::Execute(params) = rpc {
            bind_scalar_rpc(&decls, &params.args, session)?;
        }
    }
    let variables = &decls.iter().map(|(name, _)| name.as_str()).collect();
    let versioned_table = |name: &ObjectName| table(name) || resources && cluster_resources::qualified_table(name);
    let allowed = match &stmt {
        Statement::Query(q) => match &q.body {
            SetExpr::Select(s) => {
                if read_only && s.into.is_some() {
                    det::read_only_scope(det::ensure_writable)?;
                }
                q.ctes.is_empty() && q.for_clause.is_none() && q.offset_fetch.is_none() && q.max_recursion.is_none()
                    && q.order_by.iter().all(|item| expr(&item.expr, 0, variables))
                    && s.into.is_none() && s.top.is_none() && !s.distinct && s.group_by.is_empty() && s.having.is_none()
                    && s.from.len() <= 1 && s.from.iter().all(|from| {
                        from.joins.is_empty() && matches!(&from.relation, TableFactor::Table { name, hints, .. } if versioned_table(name) && hints.is_empty())
                    })
                    && s.where_clause.as_ref().is_none_or(|item| expr(item, 0, variables))
                    && s.projection.iter().all(|item| match item {
                        SelectItem::Wildcard => true,
                        SelectItem::Expr { expr: value, .. } => expr(value, 0, variables),
                        _ => false,
                    })
            }
            _ => false,
        },
        _ if read_only => {
            det::read_only_scope(det::ensure_writable)?;
            false
        }
        Statement::CreateTable { name, columns, constraints, ledger: None } => rpc.is_none() && table(name) && constraints.is_empty()
            && columns.iter().all(|column| {
                identifier(&column.name) && column.computed.is_none() && column.generated.is_none()
                    && matches!(column.data_type, Some(DataType::Int | DataType::BigInt | DataType::Bit
                        | DataType::UniqueIdentifier | DataType::DateTime | DataType::DateTime2(_) | DataType::DateTimeOffset(_)))
                    && column.constraints.iter().all(|item| match item {
                        ColumnConstraint::Null | ColumnConstraint::NotNull => true,
                        ColumnConstraint::Default(value) => constant(value, variables),
                        _ => false,
                    })
            }),
        Statement::Insert { ctes, table: name, columns, output, source } => {
            ctes.is_empty() && table(name) && output.is_none() && columns.iter().all(|name| identifier(name))
                && match source {
                    InsertSource::DefaultValues => true,
                    InsertSource::Values(rows) => rows.iter().flatten().all(|value| constant(value, variables)),
                    _ => false,
                }
        }
        Statement::Update { ctes, top, target, assignments, output, from, where_clause } => {
            ctes.is_empty() && top.is_none() && table(target) && output.is_none() && from.is_empty()
                && assignments.iter().all(|item| item.target.parts.len() == 1 && identifier(item.target.name())
                    && expr(&item.value, 0, variables))
                && where_clause.as_ref().is_none_or(|value| expr(value, 0, variables))
        }
        Statement::Delete { ctes, top, target, output, from, where_clause } => {
            ctes.is_empty() && top.is_none() && table(target) && output.is_none() && from.is_empty()
                && where_clause.as_ref().is_none_or(|value| expr(value, 0, variables))
        }
        Statement::BeginTran { name } | Statement::Commit { name } | Statement::Rollback { name } => {
            rpc.is_none() && name.as_ref().is_none_or(|name| identifier(name) && name.len() <= 32)
        }
        Statement::SaveTran { name } => rpc.is_none() && identifier(name) && name.len() <= 32,
        _ => false,
    };
    if allowed && !rpc_tokens.is_some_and(|tokens| {
        rpc_has_discarded_clause(&tokens, &stmt)
            || (transaction_statement(&stmt) && tokens.iter().any(|token| {
                matches!(token, Token::With | Token::Go)
                    || matches!(token, Token::Ident(name) if name.eq_ignore_ascii_case("distributed"))
            }))
    }) {
        Ok(stmt)
    } else {
        Err(unsupported())
    }
}

struct Targets {
    node: Arc<OnceLock<std::sync::Weak<ClusterNode>>>,
    initial: BTreeMap<u64, SocketAddr>,
    read_only: bool,
}

impl GatewayTargets for Targets {
    fn rw_target(&self) -> Option<String> {
        let node = self.node.get()?.upgrade()?;
        let leader = node.current_leader()?;
        self.nodes(&node).get(&leader).map(ToString::to_string)
    }

    fn ro_targets(&self) -> Vec<String> {
        let Some(node) = self.node.get().and_then(std::sync::Weak::upgrade) else { return Vec::new() };
        let Some(leader) = node.current_leader() else { return Vec::new() };
        self.nodes(&node).into_iter().filter(|(id, _)| *id != leader).map(|(_, addr)| addr.to_string()).collect()
    }
}

impl Targets {
    fn nodes(&self, node: &ClusterNode) -> BTreeMap<u64, SocketAddr> {
        if !node.uses_peer_tls() { return self.initial.clone(); }
        let Ok(replacements) = node.replacements() else { return BTreeMap::new() };
        let mut nodes = self.initial.clone();
        for intent in replacements {
            let address = if self.read_only { read_only_address(intent.tds_addr) } else { Ok(intent.tds_addr) };
            if let Ok(address) = address { nodes.insert(intent.new_id, address); }
        }
        nodes.retain(|id, _| node.is_voter(*id));
        nodes
    }
}

fn ha_status_source(node: &ClusterNode, initial: BTreeMap<u64, SocketAddr>) -> cassql_exec::HaStatusSource {
    use cassql_catalog::system_views::{HaReplica, HaStatus};

    let read_status = node.status_reader();
    Arc::new(move || {
        let (status, replacements) = read_status()?;
        let replicas = status.members.into_iter().map(|member| {
            let tds = initial.get(&member.id).copied().or_else(|| {
                replacements.iter().find(|intent| intent.new_id == member.id).map(|intent| intent.tds_addr)
            });
            HaReplica { id: member.id, server_name: tds.map(|addr| addr.to_string()), raft_addr: member.raft_addr,
                voter: member.voter, connected: member.connected, replicated: member.replicated, entries_behind: member.entries_behind,
                log_lost: member.log_lost }
        }).collect();
        Some(HaStatus { group_id: status.group_id, node_id: status.node_id, leader: status.leader, term: status.term,
            committed: status.committed, quorum_committed: status.quorum_committed, applied: status.applied,
            quorum_recent: status.quorum_recent, replicas })
    })
}

fn address(value: &str, field: &str) -> CasResult<SocketAddr> {
    value.parse::<SocketAddr>().ok().filter(|addr| addr.port() > 0).ok_or_else(|| {
        CasError::Invalid(format!("{field} exige IP:porta não zero (IPv6 entre colchetes)"))
    })
}

fn read_only_address(rw: SocketAddr) -> CasResult<SocketAddr> {
    let port = rw.port().checked_add(1).ok_or_else(|| CasError::Invalid("porta TDS Raft não comporta listener ro".into()))?;
    Ok(SocketAddr::new(rw.ip(), port))
}

fn validate_tls_topology(
    local: IpAddr, gateways: [Option<SocketAddr>; 2], backends: &BTreeMap<u64, SocketAddr>, tls: bool,
) -> CasResult<()> {
    let external_gateway = gateways.into_iter().flatten().any(|addr| !addr.ip().to_canonical().is_loopback());
    let external_backend = backends.values().any(|addr| !addr.ip().to_canonical().is_loopback());
    if external_gateway && !external_backend {
        return Err(CasError::Invalid("gateway Raft fora do loopback exige backend TDS anunciado fora do loopback".into()));
    }
    if !tls && (!local.to_canonical().is_loopback() || external_backend) {
        return Err(CasError::Invalid("TDS Raft fora do loopback exige --tls-cert e --tls-key".into()));
    }
    Ok(())
}

#[derive(PartialEq, Eq, Deserialize, Serialize)]
struct Identity {
    node_id: u64,
    peers: BTreeMap<u64, (SocketAddr, SocketAddr)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    shards: Option<ShardDirectoryIdentity>,
}

#[derive(PartialEq, Eq, Deserialize, Serialize)]
struct ShardDirectoryIdentity {
    group: u64,
    coordinator: u64,
    endpoints: BTreeMap<u64, BTreeMap<u64, SocketAddr>>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Marker {
    identity: Identity,
    clean: Option<BTreeMap<String, Vec<u8>>>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    peer_tls_required: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    bootstrap_v4: bool,
}

struct NodeDirectory<'a> {
    path: &'a Path,
    marker: Marker,
    startup: Startup,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Startup { Bootstrap, Clean, Recover, Learner }

impl<'a> NodeDirectory<'a> {
    fn open(directory: &'a DataDirectory, identity: Identity, bootstrap_password: Option<&str>, bootstrap: bool) -> CasResult<Self> {
        Self::open_member(directory, identity, bootstrap_password, bootstrap, false)
    }

    fn open_member(directory: &'a DataDirectory, identity: Identity, bootstrap_password: Option<&str>, bootstrap: bool, learner: bool) -> CasResult<Self> {
        let path = directory.path.as_path();
        refuse_partial_conversion(path)?;
        let marker_path = path.join(MODE_MARKER);

        let (marker, startup) = match fs::read(&marker_path) {
            Ok(bytes) => {
                let marker: Marker = serde_json::from_slice(&bytes).map_err(|_| unclean())?;
                if marker.identity != identity {
                    return Err(CasError::Invalid("identidade ou topologia diferente da gravada neste diretório Raft".into()));
                }
                let startup = if let Some(seal) = &marker.clean {
                    if *seal != seal_files(path)? { return Err(unclean()); }
                    Startup::Clean
                } else { Startup::Recover };
                (marker, startup)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound && empty_node_dir(path)? => {
                if learner { return Ok(Self { path, marker: Marker { identity, clean: None, peer_tls_required: true, bootstrap_v4: false }, startup: Startup::Learner }); }
                if !bootstrap {
                    return Err(CasError::Invalid("Diretório Raft vazio: use --bootstrap-raft somente para grupo novo ou configure um aprendiz de reposição com ID novo.".into()));
                }
                let password = bootstrap_password.unwrap_or_default();
                if password.len() < 16 || cassql_auth::PasswordPolicy::default().validate(password).is_err() {
                    return Err(CasError::Invalid("configure CASSQL_SA_PASSWORD forte com pelo menos 16 caracteres para o bootstrap Raft".into()));
                }
                let bootstrap_v4 = identity.shards.is_none();
                (Marker { identity, clean: None, peer_tls_required: false, bootstrap_v4 }, Startup::Bootstrap)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Err(unclean()),
            Err(error) => return Err(error.into()),
        };
        Ok(Self { path, marker, startup })
    }

    fn activate(&mut self, bootstrap_password: Option<&str>) -> CasResult<()> {
        if self.startup == Startup::Recover { return Ok(()); }
        self.marker.clean = None;
        write_marker(self.path, &self.marker)?;
        if self.startup == Startup::Bootstrap {
            cassql_auth::AuthManager::open_with_sa_password(self.path, bootstrap_password)?;
        }
        Ok(())
    }

    fn require_peer_tls(&mut self, configured: bool) -> CasResult<()> {
        if self.marker.peer_tls_required && !configured {
            return Err(CasError::Invalid("Este diretório Raft exige transporte TLS por nó".into()));
        }
        if configured && !self.marker.peer_tls_required {
            self.marker.peer_tls_required = true;
            if self.startup == Startup::Recover { write_marker(self.path, &self.marker)?; }
        }
        Ok(())
    }

    fn mark_clean(mut self) -> CasResult<()> {
        self.marker.clean = Some(seal_files(self.path)?);
        write_marker(self.path, &self.marker)
    }
}

fn unclean() -> CasError {
    CasError::Storage("diretório Raft sem prova de encerramento limpo ou de recuperação; preserve os arquivos do nó".into())
}

pub(super) fn refuse_partial_conversion(path: &Path) -> CasResult<()> {
    for name in [CONVERSION_PENDING, CONVERSION_STAGE] {
        match path.join(name).symlink_metadata() {
            Ok(_) => return Err(CasError::Storage("Conversão Raft incompleta. Preserve o destino e repita em outra pasta vazia.".into())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

pub(super) fn check_conversion_paths(source: &Path, destination: &Path) -> CasResult<()> {
    let source = fs::canonicalize(source)?;
    let destination = std::path::absolute(destination)?;
    let target = match destination.symlink_metadata() {
        Ok(meta) if meta.is_dir() && is_plain_entry(&meta) => destination.canonicalize()?,
        Ok(_) => return Err(CasError::Invalid("O destino deve ser uma pasta comum.".into())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let parent = destination.parent().ok_or_else(unclean)?.canonicalize()
                .map_err(|_| CasError::Invalid("A pasta pai do destino deve existir.".into()))?;
            parent.join(destination.file_name().ok_or_else(unclean)?)
        }
        Err(error) => return Err(error.into()),
    };
    if target.starts_with(&source) || source.starts_with(&target) {
        return Err(CasError::Invalid("As pastas de origem e destino devem ser separadas.".into()));
    }
    if destination.try_exists()? && fs::read_dir(&destination)?.next().transpose()?.is_some() {
        return Err(CasError::Invalid("O destino da conversão deve estar vazio.".into()));
    }
    Ok(())
}

struct ConversionSource {
    path: PathBuf,
    _lock: File,
    files: Vec<(PathBuf, u64)>,
    bytes: u64,
    issues: Vec<String>,
}

impl ConversionSource {
    fn open(path: &Path) -> CasResult<Self> {
        let path = fs::canonicalize(path)?;
        let lock = checkpoint_file(&path, DIRECTORY_LOCK, true)
            .and_then(|file| file.ok_or_else(unclean))
            .map_err(|error| match error {
                CasError::Io(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                    CasError::Invalid("Trava da pasta de origem inacessível. Pare o servidor e confira o acesso à pasta.".into())
                }
                _ => CasError::Invalid("Arquivo de trava da origem ausente ou inválido. Inicie e pare o servidor antes de converter.".into()),
            })?;
        lock.try_lock().map_err(|_| CasError::Invalid("A pasta de origem está em uso; pare o servidor.".into()))?;
        for name in [MODE_MARKER, "raft", ENGINE_SELECTOR, CONVERSION_PENDING, CONVERSION_STAGE] {
            if path.join(name).symlink_metadata().is_ok() {
                return Err(CasError::Invalid("A pasta de origem já é de cluster ou contém uma conversão interrompida.".into()));
            }
        }
        cassql_core::version::refuse_newer_format(&path)?;
        let mut source = Self { path, _lock: lock, files: Vec::new(), bytes: 0, issues: Vec::new() };
        for &(name, required) in engine_checkpoint_files(None, true).chain([&("indexes.dirty", false), &("keystore.json", false)]) {
            source.add_file(Path::new(name), required)?;
        }
        if source.path.join(cassql_catalog::PENDING_RESTORE).symlink_metadata().is_ok() {
            source.issues.push("Restauração pendente: restore.pending.json".into());
        }
        source.add_file(Path::new(SHARD_PARTICIPANTS_FILE), false)?;
        for entry in fs::read_dir(&source.path)? {
            let entry = entry?;
            let name = entry.file_name();
            if name.to_str().is_some_and(|name| name.starts_with("restore_state_") && name.ends_with(".json")) {
                source.add_file(Path::new(&name), true)?;
            }
        }
        let query_store = source.path.join("query_store");
        match query_store.symlink_metadata() {
            Ok(meta) if meta.is_dir() && is_plain_entry(&meta) => {
                for entry in fs::read_dir(query_store)? {
                    let entry = entry?;
                    if entry.path().extension().is_some_and(|ext| ext == "json") {
                        source.add_file(&Path::new("query_store").join(entry.file_name()), true)?;
                    }
                }
            }
            Ok(_) => source.issues.push("Repositório de Consultas: diretório inválido".into()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        Ok(source)
    }

    fn add_file(&mut self, name: &Path, required: bool) -> CasResult<()> {
        let file = name.to_str().ok_or_else(unclean)?;
        match checkpoint_file(&self.path, file, required) {
            Ok(Some(input)) => {
                let len = input.metadata()?.len();
                self.bytes = self.bytes.checked_add(len).ok_or_else(unclean)?;
                self.files.push((name.to_owned(), len));
            }
            Ok(None) => {}
            Err(_) => self.issues.push(format!("Arquivo ausente ou inválido: {}", name.display())),
        }
        Ok(())
    }

    fn copy(&self, destination: &Path) -> CasResult<()> {
        for (name, len) in &self.files {
            let name_str = name.to_str().ok_or_else(unclean)?;
            let mut input = checkpoint_file(&self.path, name_str, true)?.ok_or_else(unclean)?;
            let path = destination.join(name);
            fs::create_dir_all(path.parent().ok_or_else(unclean)?)?;
            let mut output = cassql_core::private_fs::create_secret(&path)?;
            if std::io::copy(&mut input, &mut output)? != *len {
                return Err(CasError::Storage("O tamanho da origem mudou durante a conferência.".into()));
            }
            output.sync_all()?;
        }
        Ok(())
    }
}

struct ConversionProbe(PathBuf);

impl ConversionProbe {
    fn remove(mut self) -> std::io::Result<()> {
        fs::remove_dir_all(&self.0)?;
        self.0.clear();
        Ok(())
    }
}

impl Drop for ConversionProbe {
    fn drop(&mut self) {
        if self.0.as_os_str().is_empty() { return; }
        if let Err(error) = fs::remove_dir_all(&self.0) {
            eprintln!("Cópia temporária da conferência retida em {}: {error}", self.0.display());
        }
    }
}

pub(super) fn check_standalone(source: &Path, pages: usize) -> CasResult<()> {
    let mut source = ConversionSource::open(source)?;
    let temporary = std::env::temp_dir().canonicalize()?;
    if temporary.starts_with(&source.path) {
        return Err(CasError::Invalid("O diretório temporário não pode estar dentro da origem.".into()));
    }
    let needed = conversion_space(source.bytes, 2)?;
    println!("Conferência usa uma cópia temporária; reserve {needed} bytes em {}.", temporary.display());
    cassql_cluster::check_disk_space(&temporary, needed)?;
    let probe = temporary.join(format!("cassql-conferencia-{}", Uuid::new_v4()));
    create_conversion_dir(&probe)?;
    let probe = ConversionProbe(probe);
    source.copy(&probe.0)?;
    let engine = inspect_conversion_copy(&probe.0, pages, &mut source.issues)?;
    report_conversion_issues(source.issues)?;
    drop(engine);
    println!("Conferência concluída: nenhum impedimento encontrado.");
    Ok(())
}

fn conversion_space(bytes: u64, copies: u64) -> CasResult<u64> {
    bytes.checked_mul(copies).and_then(|bytes| bytes.checked_add(1024 * 1024)).ok_or_else(unclean)
}

fn create_conversion_dir(path: &Path) -> CasResult<()> {
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut fs::DirBuilder::new(), 0o700).create(path)?;
    #[cfg(not(unix))]
    fs::create_dir(path)?;
    if let Err(error) = cassql_core::private_fs::try_protect(path) {
        let _ = fs::remove_dir(path);
        return Err(error.into());
    }
    Ok(())
}

fn report_conversion_issues(mut issues: Vec<String>) -> CasResult<()> {
    if issues.is_empty() { return Ok(()); }
    issues.sort_unstable();
    issues.dedup();
    for issue in &issues { eprintln!("Impedimento: {issue}"); }
    Err(CasError::Invalid(format!("Conversão recusada: {} impedimento(s).", issues.len())))
}

fn convert_standalone(source: &Path, destination: &DataDirectory, pages: usize, identity: Identity,
    options: ClusterOptions, peer_tls_required: bool,
) -> CasResult<()> {
    let root = &destination.path;
    let mut source = ConversionSource::open(source)?;
    if root.starts_with(&source.path) || source.path.starts_with(root) || !empty_node_dir(root)? {
        return Err(CasError::Invalid("O destino da conversão deve estar vazio e separado da origem.".into()));
    }
    if identity.peers.keys().next() != Some(&identity.node_id) {
        return Err(CasError::Invalid("Converta no nó de menor ID. Os outros nós começam vazios e recebem a imagem.".into()));
    }
    cassql_cluster::check_disk_space(root, conversion_space(source.bytes, 3)?)?;
    let pending = root.join(CONVERSION_PENDING);
    let work = root.join(CONVERSION_STAGE);
    create_conversion_dir(&work)?;
    let work = ConversionProbe(work);
    source.copy(&work.0)?;
    let engine = inspect_conversion_copy(&work.0, pages, &mut source.issues)?;
    report_conversion_issues(source.issues)?;
    let engine = engine.ok_or_else(unclean)?;
    {
        let mut agent = engine.agent.lock().map_err(|_| unclean())?;
        let owners: BTreeMap<_, _> = agent.list_jobs().into_iter().filter_map(|job| {
            engine.auth.get_login(&job.owner).map(|login| (job.job_id, login.principal_id))
        }).collect();
        if !owners.is_empty() { agent.bind_converted_raft_jobs(owners)?; }
    }
    {
        let mut catalog = engine.catalog.lock().map_err(|_| unclean())?;
        catalog.storage().enable_raft_sql_v3()?;
        catalog.flush_catalog_before_wal_cut()?;
    }
    if !checkpoint_snapshot(&engine)? { return Err(unclean()); }
    drop(engine);
    // Só depois da conferência publicamos arquivos na raiz do destino. Uma queda mantém o bloqueio.
    let marker = work.0.join(CONVERSION_PENDING);
    File::create_new(&marker)?.sync_all()?;
    cassql_catalog::move_restore_file(&marker, &pending, false)?;
    cassql_catalog::sync_restore_dir(root)?;
    cassql_core::private_fs::try_protect(root)?;
    for &(name, required) in engine_checkpoint_files(None, true) {
        if checkpoint_file(&work.0, name, required)?.is_none() { continue; }
        cassql_catalog::move_restore_file(&work.0.join(name), &root.join(name), false)?;
    }
    cassql_catalog::sync_restore_dir(root)?;
    let machine = Machine { seed_v4: true, ..Machine::for_raft(root.to_owned(), pages) };
    *machine.engine.lock().map_err(|_| unclean())? = Some(Arc::new(Engine::open_verified_raft_checkpoint(root.to_owned(), pages)?));
    ClusterNode::seed(options, &machine)?;
    checkpoint_clean(&machine)?;
    drop(machine);
    work.remove()?;
    NodeDirectory { path: root, marker: Marker { identity, clean: None, peer_tls_required, bootstrap_v4: true }, startup: Startup::Clean }.mark_clean()?;
    fs::remove_file(pending)?;
    cassql_catalog::sync_restore_dir(root)?;
    println!("Conversão concluída. Inicie o primeiro nó sem --bootstrap-raft; os outros começam vazios com --bootstrap-raft.");
    Ok(())
}

fn conversion_json(path: &Path) -> CasResult<serde_json::Value> {
    Ok(serde_json::from_reader(std::io::BufReader::new(File::open(path)?))?)
}

fn inspect_conversion_copy(path: &Path, pages: usize, issues: &mut Vec<String>) -> CasResult<Option<Engine>> {
    // Detectar antes da abertura, que recupera as transações e regrava o WAL da cópia.
    if path.join("caswal.log").try_exists()? {
        let result = cassql_wal::WalManager::open(path.join("caswal.log")).and_then(|wal| wal.read_all_with_stats());
        match result {
            Ok(scan) => {
                if scan.corrupted_tail_count != 0 { issues.push("WAL incompleto: caswal.log".into()); }
                for transaction in cassql_wal::RecoveryEngine::analyze_and_plan(&scan.records).uncommitted_txns {
                    issues.push(format!("Transação ativa ou preparada no WAL: {transaction}"));
                }
            }
            Err(_) => issues.push("WAL inválido: caswal.log".into()),
        }
    }
    let participants = path.join(SHARD_PARTICIPANTS_FILE);
    if participants.try_exists()? {
        let file = File::open(&participants)?;
        let records = (file.metadata()?.len() <= MAX_PARTICIPANT_FILE_BYTES as u64)
            .then(|| serde_json::from_reader::<_, ParticipantRecords>(std::io::BufReader::new(file)).ok()).flatten();
        match records {
            Some(records) => issues.extend(records.into_keys().map(|id| format!("Estado de transação distribuída ativa ou preparada: {id}"))),
            None => issues.push("Estado de transação distribuída inválido: shard-participants.json".into()),
        }
    }
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        let name = entry.file_name();
        if let Some(db) = name.to_str().and_then(|name| name.strip_prefix("restore_state_")?.strip_suffix(".json")) {
            if !conversion_json(&entry.path()).is_ok_and(|state| state["state"] == "ONLINE") {
                issues.push(format!("Restauração pendente ou inválida: banco {db}"));
            }
        }
    }
    let mut options = BTreeMap::new();
    let stores = path.join("query_store");
    if stores.try_exists()? {
        for entry in fs::read_dir(stores)? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(id) = name.to_str().and_then(|name| name.strip_suffix(".json")?.parse::<i32>().ok()) else {
                issues.push(format!("Arquivo do Repositório de Consultas desconhecido: {}", name.to_string_lossy()));
                continue;
            };
            // O repositório local já limita o arquivo a 32 MiB; um arquivo maior está fora do formato suportado.
            let enabled = (entry.metadata()?.len() <= 32 * 1024 * 1024).then(|| conversion_json(&entry.path()).ok()).flatten().and_then(|value| {
                (value["version"] == 1).then_some((value["created_at_ms"].as_i64()?, value["options"]["enabled"].as_bool()?))
            });
            options.insert(id, enabled);
        }
    }
    let security = path.join("keystore.json");
    if security.try_exists()? {
        match conversion_json(&security) {
            Ok(keys) if keys["databases"].is_object() => {
                for (database, store) in keys["databases"].as_object().unwrap() {
                    if !store["dmk"].is_null() || ["symmetric_keys", "certificates"].iter().any(|kind| {
                        store[kind].as_object().is_some_and(|keys| !keys.is_empty())
                    }) {
                        issues.push(format!("Banco {database}: chaves ou certificados locais"));
                    }
                }
            }
            _ => issues.push("Arquivo de chaves inválido: keystore.json".into()),
        }
    }
    #[derive(Deserialize)]
    struct ServerFeatures { #[serde(default)] server_features: Vec<String> }
    if let Ok(file) = File::open(path.join("catalog_meta.json")) {
        if let Ok(catalog) = serde_json::from_reader::<_, ServerFeatures>(std::io::BufReader::new(file)) {
                    issues.extend(catalog.server_features.into_iter().map(|feature| format!("Recurso de servidor fora do subconjunto: {feature}")));
        }
    }
    let settings = path.join("server_config.json");
    if settings.try_exists()? {
        let defaults = cassql_admin::AdminManager::in_memory();
        let config = File::open(settings).map(std::io::BufReader::new)?;
        match serde_json::from_reader::<_, Vec<cassql_admin::ConfigOption>>(config) {
            Ok(options) => {
                for option in options {
                    if defaults.get_option(&option.name).is_none_or(|default| {
                        option.config_value != default.config_value || option.run_value != default.run_value
                    }) {
                        issues.push(format!("Opção de servidor fora do subconjunto Raft: {}", option.name));
                    }
                }
            }
            Err(_) => issues.push("Opções de servidor inválidas: server_config.json".into()),
        }
    }
    let engine = match Engine::open_with_raft_recovery(path.to_owned(), pages) {
        Ok(engine) => engine,
        Err(_) => {
            issues.push("O motor não conseguiu abrir a cópia privada para conferir os objetos.".into());
            return Ok(None);
        }
    };
    if conversion_issues(&engine, &options, issues).is_err() {
        issues.push("A conferência do catálogo ou do armazenamento da cópia não pôde ser concluída.".into());
    }
    if !engine.txn.lock().map_err(|_| unclean())?.active_txns().is_empty() {
        issues.push("O motor ainda tem transações ativas na cópia.".into());
    }
    Ok(Some(engine))
}

fn conversion_issues(engine: &Engine, query_store: &BTreeMap<i32, Option<(i64, bool)>>, issues: &mut Vec<String>) -> CasResult<()> {
    if validate_raft_admin(engine).is_err() { issues.push("Login sa ausente ou com senha padrão.".into()); }
    if engine.auth.get_login("sa").is_some() && engine.auth.authorize_cluster_login("sa", None).is_err() {
        issues.push("Login sa indisponível para administrar o cluster.".into());
    }
    for login in engine.auth.list_logins() {
        let reason = if login.windows_login || login.entra_login { "autenticação Windows ou Microsoft Entra" }
            else if login.check_policy || login.check_expiration || login.must_change { "CHECK_POLICY, CHECK_EXPIRATION ou MUST_CHANGE" }
            else if login.failed_attempts != 0 || login.locked_until.is_some() { "bloqueio ou falhas pendentes" }
            else if !identifier(&login.name) { "nome fora do subconjunto Raft" }
            else { continue; };
        issues.push(format!("Login {}: {reason}", login.name));
    }
    for (database, _) in engine.auth.encrypted_databases() { issues.push(format!("Banco {database}: criptografia TDE")); }
    {
        let agent = engine.agent.lock().map_err(|_| unclean())?;
        for job in agent.list_jobs() {
            if authorize_agent(engine, &job.owner, engine.auth.get_login(&job.owner).map_or(0, |login| login.principal_id)).is_err()
                || job.notify_operator.is_some() || job.delete_level != 0 || job.notify_level_email != 0 || job.notify_level_netsend != 0
                || job.notify_level_page != 0 || job.notify_email_operator.is_some() || job.notify_netsend_operator.is_some()
                || job.notify_page_operator.is_some() || job.server_attached
                || job.steps.first().is_some_and(|first| i32::try_from(first.step_id).ok() != Some(job.start_step_id))
            { issues.push(format!("Trabalho do Agent {}: proprietário ou opções fora do subconjunto Raft", job.name)); }
            for schedule in &job.schedules {
                if schedule.kind != cassql_agent::ScheduleKind::SpecUtc {
                    issues.push(format!("Trabalho do Agent {}, agenda {}: calendário local; Raft exige UTC", job.name, schedule.name));
                }
            }
            let mut names = HashSet::new();
            for step in &job.steps {
                if !step.subsystem.eq_ignore_ascii_case("TSQL") || !step.database.eq_ignore_ascii_case("master") || step.retry_attempts != 0
                    || step.retry_interval_secs != 0 || step.output_file_name.is_some() || step.database_user_name.is_some() || step.flags != 0
                    || step.cmdexec_success_code != 0 || step.os_run_priority != 0 || step.server.is_some() || step.additional_parameters.is_some()
                    || !matches!(step.on_success, cassql_agent::StepAction::QuitWithSuccess | cassql_agent::StepAction::GoToNextStep)
                    || step.on_fail != cassql_agent::StepAction::QuitWithFailure || !names.insert(step.step_name.to_ascii_lowercase())
                    || det::raft_sql_v2_scope(0, || validated_agent_step(engine, &step.command)).is_err()
                {
                    issues.push(format!("Trabalho do Agent {}, passo {}: fora do subconjunto Raft", job.name, step.step_name));
                }
            }
        }
        issues.extend(agent.conversion_incompatible_schedules().map(|schedule| format!("Agenda do Agent {}: calendário local; Raft exige UTC", schedule.name)));
        issues.extend(agent.conversion_running_jobs().map(|id| {
            let name = agent.get_job(id).map_or_else(|| id.to_string(), |job| job.name.clone());
            format!("Trabalho do Agent {name}: execução pendente")
        }));
        issues.extend(agent.list_alerts().into_iter().map(|alert| format!("Alerta do Agent {}", alert.name)));
        issues.extend(agent.list_operators().into_iter().map(|operator| format!("Operador do Agent {}", operator.name)));
    }
    if !engine.admin.lock().map_err(|_| unclean())?.trusted_assemblies().is_empty() {
        issues.push("Lista de assemblies confiáveis do CLR (trusted_assemblies.json)".into());
    }
    let catalog = engine.catalog.lock().map_err(|_| unclean())?;
    let storage = catalog.storage_ref();
    let mut known_tables = HashSet::new();
    let mut known_indexes = HashSet::new();
    let mut owned_pages = HashSet::new();
    for database in catalog.list_databases() {
        let db = &database.name;
        if !identifier(db) || !matches!(database.state, cassql_catalog::DatabaseState::Online | cassql_catalog::DatabaseState::Offline)
            || !database.user_access.eq_ignore_ascii_case("MULTI_USER")
        {
            issues.push(format!("Banco {db}: nome, estado ou opção de acesso fora do subconjunto Raft"));
        }
        if !database.collation_name.eq_ignore_ascii_case(cassql_catalog::DEFAULT_COLLATION) {
            issues.push(format!("Banco {db}: COLLATE fora do subconjunto Raft"));
        }
        for schema in catalog.list_schemas_in_db(db) {
            if !database.builtin_schema(&schema) && !identifier(&schema.name) {
                issues.push(format!("Esquema {db}.{}: nome fora do subconjunto Raft", schema.name));
            }
        }
        issues.extend(database.dropped_builtin_schemas().map(|schema| format!("Esquema {db}.{schema}: esquema de sistema removido")));
        for property in catalog.list_extended_properties(db) {
            issues.push(format!("Propriedade estendida {db}.{} (classe {}, objeto {}, coluna {}): fora do subconjunto Raft",
                property.name, property.class, property.major_id, property.minor_id));
        }
        match query_store.get(&database.database_id) {
            Some(Some((created, true))) if *created == database.created_at_ms => issues.push(format!("Repositório de Consultas ligado: banco {db}")),
            Some(None) => issues.push(format!("Repositório de Consultas ilegível: banco {db}")),
            _ => {}
        }
        let object = |kind: &str, schema: &str, name: &str| format!("{kind} {db}.{schema}.{name}");
        let module = |kind: &str, schema: &str, name: &str, external: bool, body: Option<&str>| {
            let reason = if external { Some("módulo em C#".into()) } else { cassql_exec::change_set::module_issue(&catalog, db, body?) };
            reason.map(|reason| format!("{}: {reason}", object(kind, schema, name)))
        };
        issues.extend(catalog.list_procedures_in_db(db, None).iter().filter_map(|item|
            module("Procedure", &item.schema, &item.name, item.external.is_some(), Some(&item.body_sql))));
        issues.extend(catalog.list_triggers_in_db(db, None).iter().filter_map(|item|
            module("Gatilho", &item.schema, &item.name, item.external.is_some(), Some(&item.body_sql))));
        // Função em linha e view são só uma consulta.
        issues.extend(catalog.list_functions_in_db(db, None).iter().filter_map(|item| module("Função", &item.schema, &item.name, item.external.is_some(),
            (item.kind != cassql_catalog::FunctionKind::InlineTable).then_some(item.body_sql.as_str()))));
        issues.extend(catalog.list_sequences_in_db(db, None).iter().filter(|item| !self::table(&ObjectName { parts: vec![item.schema.clone(), item.name.clone()] }))
            .map(|item| format!("{}: nome ou esquema fora do subconjunto Raft", object("Sequência", &item.schema, &item.name))));
        issues.extend(catalog.list_user_types_in_db(db).iter().filter(|item| item.clr.is_some()).map(|item| object("Tipo CLR", &item.schema, &item.name)));
        issues.extend(database.assemblies.iter().map(|assembly| format!("Assembly CLR {db}.{}", assembly.name)));
        issues.extend(database.clr_aggregates.iter().map(|item| object("Agregado CLR", &item.schema, &item.name)));
        if database.ledger.is_some() { issues.push(format!("Banco {db}: Ledger standalone")); }
        if let Some(broker) = &database.broker {
            issues.extend(broker.message_types.iter().map(|item| format!("Tipo de mensagem {db}.{}", item.name)));
            issues.extend(broker.contracts.iter().map(|item| format!("Contrato do Broker {db}.{}", item.name)));
            issues.extend(broker.services.iter().map(|item| format!("Serviço do Broker {db}.{}", item.name)));
            issues.extend(broker.routes.iter().flatten().filter(|item| **item != cassql_catalog::BrokerRouteMeta::default())
                .map(|item| format!("Rota do Broker {db}.{}", item.name)));
            issues.extend(broker.remote_bindings.iter().map(|item| format!("Associação remota do Broker {db}.{}", item.name)));
            if let Some(endpoint) = &broker.endpoint { issues.push(format!("Endpoint do Broker {db}.{}", endpoint.name)); }
            if !broker.enabled { issues.push(format!("Banco {db}: Service Broker desabilitado na origem")); }
        }
        let mut tables: Vec<_> = catalog.all_tables_in_db(db).collect();
        tables.sort_unstable_by_key(|table| table.object_id);
        for table in tables {
            known_tables.insert(table.storage_key.clone());
            let label = object("Tabela", &table.schema, &table.name);
            conversion_table_issues(&catalog, &database, table, &label, issues);
            let indexes = storage.list_table_indexes(&table.storage_key);
            let mut long_rows = 0u64;
            let mut long_keys = 0u64;
            let mut malformed = false;
            if storage.table_pages(&table.storage_key).is_ok_and(|pages| {
                let mut overlap = false;
                for page in pages { overlap |= !owned_pages.insert(page); }
                overlap
            }) {
                issues.push(format!("{label}: página atribuída a mais de uma tabela"));
            }
            if storage.for_each_row(&table.storage_key, |_, row| {
                long_rows += u64::from(row.len() > cassql_exec::MAX_RAFT_ROW_BYTES);
                match serde_json::from_slice::<Vec<SqlValue>>(row) {
                    Ok(values) if values.len() == table.columns.len() => {
                        long_keys += u64::from(indexes.iter().any(|index| cassql_exec::check_raft_key_size(&index.column_indices, &values).is_err()));
                    }
                    _ => malformed = true,
                }
                Ok(())
            }).is_err() || malformed {
                issues.push(format!("{label}: linhas ilegíveis ou com quantidade de colunas divergente"));
            }
            if long_rows != 0 { issues.push(format!("{label}: {long_rows} linha(s) serializada(s) acima de 1 MiB")); }
            if long_keys != 0 { issues.push(format!("{label}: {long_keys} linha(s) com chave de índice acima de 1700 bytes")); }
            for index in &table.indexes {
                if let Some(expected) = table.storage_index(index) {
                    known_indexes.insert(expected.name);
                }
            }
            if table.indexes.iter().all(|index| index.filter_expr.is_none()) && validate_checkpoint_indexes(storage, table).is_err() {
                issues.push(format!("{label}: armazenamento de índices ausente ou divergente"));
            }
        }
    }
    issues.extend(storage.list_tables().into_iter().filter(|key| !known_tables.contains(key)).map(|key| format!("Tabela física sem catálogo: {key}")));
    issues.extend(storage.list_indexes().into_iter().filter(|index| !known_indexes.contains(&index.name)).map(|index| format!("Índice físico sem catálogo: {}", index.name)));
    if !storage.verify_all_pages()?.is_ok() { issues.push("Heap inválido: casdata.db".into()); }
    Ok(())
}

fn conversion_table_issues(catalog: &cassql_catalog::CatalogManager, database: &cassql_catalog::DatabaseMeta,
    table: &cassql_catalog::TableMeta, label: &str, issues: &mut Vec<String>,
) {
    use cassql_catalog::ConstraintKind;
    use cassql_sql_parser::{ColumnDef, OrderByExpr, ReferentialAction, TableConstraint};
    if !self::table(&ObjectName { parts: vec![table.schema.clone(), table.name.clone()] })
        || table.internal || table.ledger.is_some() || table.queue.is_some() || table.partition_map.is_some()
        || matches!(table.database.as_str(), "tempdb" | "model" | "msdb")
    {
        issues.push(format!("{label}: nome, objeto interno, Ledger, fila, partição ou banco de sistema fora do subconjunto Raft"));
    }
    let expression = |sql: &str| {
        let mut batch = cassql_sql_parser::parse_sql(&format!("SELECT ({sql})")).ok()?;
        if batch.len() != 1 { return None; }
        let Statement::Query(query) = batch.pop()? else { return None; };
        let SetExpr::Select(mut select) = query.body else { return None; };
        if !select.from.is_empty() || select.where_clause.is_some() || !query.order_by.is_empty() || select.projection.len() != 1 { return None; }
        match select.projection.pop()? { SelectItem::Expr { expr, alias: None } => Some(expr), _ => None }
    };
    for column in &table.columns {
        let data_type = cassql_sql_parser::parse_sql(&format!("CREATE TABLE t(c {})", column.type_name)).ok()
            .and_then(|mut statements| match statements.pop() {
                Some(Statement::CreateTable { mut columns, .. }) if statements.is_empty() && columns.len() == 1 => columns.pop()?.data_type,
                _ => None,
            });
        let mut constraints = Vec::new();
        let foreign_collation = !column.collation.is_empty() && !column.collation.eq_ignore_ascii_case(&database.collation_name);
        if foreign_collation { constraints.push(ColumnConstraint::Collate(column.collation.clone())); }
        let default = column.default_expr.as_deref().and_then(expression);
        let bad_default = column.default_expr.is_some() && default.is_none();
        constraints.extend(default.map(ColumnConstraint::Default));
        let definition = ColumnDef { name: column.name.clone(), data_type, computed: None, constraints, generated: None };
        if column.has_user_type() || column.computed_expr.is_some() || bad_default
            || !cluster_resources::column_v3(&definition)
        {
            let reason = if foreign_collation { "COLLATE diferente do padrão do banco" } else { "definição fora do subconjunto Raft" };
            issues.push(format!("{label}, coluna {}: {reason}", column.name));
        }
    }
    let object = (table.database.as_str(), table.schema.as_str(), table.name.as_str());
    let check_definition = |constraints| cassql_exec::check_raft_definition(catalog, object, &table.columns, constraints);
    // Confere as regras globais e nomeia cada restrição incompatível em separado.
    if let Err(error) = check_definition(&[]) { issues.push(format!("{label}: {error}")); }
    let orders = |names: &[String]| names.iter().map(|name| OrderByExpr { expr: Expr::Identifier(name.clone()), asc: None }).collect();
    let action = |action| match action {
        cassql_catalog::ReferentialAction::NoAction => ReferentialAction::NoAction,
        cassql_catalog::ReferentialAction::Cascade => ReferentialAction::Cascade,
        cassql_catalog::ReferentialAction::SetNull => ReferentialAction::SetNull,
        cassql_catalog::ReferentialAction::SetDefault => ReferentialAction::SetDefault,
    };
    for constraint in &table.constraints {
        let name = (!constraint.is_system_named).then(|| constraint.name.clone());
        let definition = match &constraint.kind {
            ConstraintKind::PrimaryKey { columns, is_clustered } => Some(TableConstraint::PrimaryKey { name, columns: orders(columns), clustered: Some(*is_clustered) }),
            ConstraintKind::Unique { columns, is_clustered } => Some(TableConstraint::Unique { name, columns: orders(columns), clustered: Some(*is_clustered) }),
            ConstraintKind::ForeignKey { columns, ref_schema, ref_table, ref_columns, on_update, on_delete } => Some(TableConstraint::ForeignKey {
                name, columns: columns.clone(), ref_table: ObjectName { parts: vec![ref_schema.clone(), ref_table.clone()] },
                ref_columns: ref_columns.clone(), on_update: Some(action(*on_update)), on_delete: Some(action(*on_delete)),
            }),
            ConstraintKind::Check { expr_sql } => expression(expr_sql).map(|expr| TableConstraint::Check { name, expr }),
            ConstraintKind::Default { column, expr_sql } => expression(expr_sql).map(|expr| TableConstraint::Default { name, expr, for_column: column.clone() }),
        };
        if !definition.as_ref().is_some_and(cluster_resources::constraint_v3) || constraint.is_disabled || constraint.is_not_trusted {
            issues.push(format!("{label}, restrição {}: opção fora do subconjunto Raft", constraint.name));
        } else if let Err(error) = check_definition(std::slice::from_ref(constraint)) {
            issues.push(format!("{label}, restrição {}: {error}", constraint.name));
        }
    }
    let primary: Vec<_> = table.constraints.iter().filter(|constraint| matches!(constraint.kind, ConstraintKind::PrimaryKey { .. })).cloned().collect();
    if primary.len() > 1 && check_definition(&primary).is_err() {
        issues.push(format!("{label}: mais de uma chave primária"));
    }
    if let Err(error) = cassql_exec::check_raft_clustered_count(table.indexes.iter().filter(|index| index.is_clustered).count()) {
        issues.push(format!("{label}: {error}"));
    }
    for index in &table.indexes {
        let keys = || index.columns.iter().map(|key| key.name.as_str());
        if index.is_disabled || index.filter_expr.is_some()
            || !cluster_resources::index_v3(&index.name, index.columns.len(), keys().map(Some), &index.include_columns)
        {
            issues.push(format!("{label}, índice {}: opção fora do subconjunto Raft", index.name));
        } else if let Err(error) = cassql_exec::check_raft_index_columns(&table.columns, keys(), &index.include_columns) {
            issues.push(format!("{label}, índice {}: {error}", index.name));
        }
    }
}

fn empty_node_dir(path: &Path) -> CasResult<bool> {
    for entry in fs::read_dir(path)? {
        if entry?.file_name() != DIRECTORY_LOCK {
            return Ok(false);
        }
    }
    Ok(true)
}

fn write_marker(path: &Path, marker: &Marker) -> CasResult<()> {
    let tmp = path.join(format!("{MODE_MARKER}.{}.tmp", Uuid::new_v4()));
    let mut file = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
    file.write_all(&serde_json::to_vec(marker)?)?;
    file.sync_all()?;
    drop(file);
    cassql_catalog::move_restore_file(&tmp, &path.join(MODE_MARKER), true)?;
    cassql_catalog::sync_restore_dir(path)
}

const ENGINE_CHECKPOINT_FILES: &[(&str, bool)] = &[
    (cassql_catalog::RESTORE_FILES[0], true), (cassql_catalog::RESTORE_FILES[1], true),
    (cassql_catalog::RESTORE_FILES[2], false), (cassql_catalog::RESTORE_FILES[3], true),
    ("caswal.log", true), ("security.json", true), ("server_config.json", false), ("msdb_agent.json", false),
];
const SHARD_CHECKPOINT_FILE: (&str, bool) = (SHARD_PARTICIPANTS_FILE, false);
// Só a imagem V2 a leva: as demais mantêm o formato que a 0.2.3 lê.
const TRUSTED_CHECKPOINT_FILE: (&str, bool) = ("trusted_assemblies.json", false);

fn engine_checkpoint_files(shard_group: Option<u64>, v2: bool) -> impl Iterator<Item = &'static (&'static str, bool)> {
    ENGINE_CHECKPOINT_FILES.iter().chain(shard_group.map(|_| &SHARD_CHECKPOINT_FILE))
        .chain(v2.then_some(&TRUSTED_CHECKPOINT_FILE))
}
const ENGINE_SELECTOR: &str = "engine-current.raft";
const ENGINE_IMAGE_HEADER: &[u8] = b"CASSQL-CHECKPOINT-1\0";
const ENGINE_IMAGE_HEADER_V2: &[u8; ENGINE_IMAGE_HEADER.len()] = b"CASSQL-CHECKPOINT-2\0";
const SHARD_IMAGE_HEADER: &[u8; ENGINE_IMAGE_HEADER.len()] = b"CASSQL-SHARDIMG-001\0";
const RETIRED_ENGINE_PREFIX: &str = "retired-engine-";
const RETIRED_AUDIT_PREFIX: &str = "retired-audit-";
const RETAINED_AUDIT_FILES: [&str; 2] = ["security_audit.log", "security.json"];
const ABANDONED_AUDIT_LIMIT: usize = 16;
const ABANDONED_AUDIT_PREFIX: &str = "recovery-audit-";

fn is_plain_entry(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 { return false; }
    }
    !metadata.file_type().is_symlink()
}

fn canonical_generation(name: &str) -> Option<Uuid> {
    Uuid::parse_str(name).ok().filter(|id| id.to_string() == name)
}

/// A imagem já foi publicada: desistir para o nó. A folga cobre o trabalho do Agent e do Broker, que solta o motor em até `PROPOSE_TIMEOUT`.
const ENGINE_IDLE_WAIT: Duration = Duration::from_secs(if cfg!(test) { 5 } else { 60 });

fn require_idle_engine(active: &Option<Arc<Engine>>) -> std::io::Result<()> {
    if active.as_ref().is_some_and(|engine| Arc::strong_count(engine) != 1) {
        return Err(std::io::Error::other("Geração TDS anterior ainda em uso."));
    }
    Ok(())
}

#[derive(Default)]
struct GenerationCleanup {
    pending: Mutex<HashSet<Uuid>>,
    abandoned_selectors: Mutex<HashSet<Uuid>>,
    warnings: Mutex<HashSet<(Uuid, String)>>,
    ready: tokio::sync::Notify,
    captures: Arc<()>,
}

impl GenerationCleanup {
    fn warn_once(&self, generation: Uuid, error: CasError) {
        let reason = error.to_string();
        if self.warnings.lock().unwrap_or_else(|error| error.into_inner()).insert((generation, reason)) {
            tracing::warn!(%error, %generation, "Remoção de geração SQL Raft adiada");
        }
    }

    // A varredura é síncrona: na publicação, o Raft ainda detém a única vaga de staging.
    fn mark(&self, root: &Path, expected: Option<Uuid>, proof: Option<Uuid>) {
        let result = (|| -> CasResult<()> {
            let active = cleanup_selector(root)?;
            if expected.is_some() && expected != active { return Err(unclean()); }
            let mut found = Vec::new();
            let mut abandoned = Vec::new();
            for entry in fs::read_dir(root)? {
                let name = entry?.file_name();
                let Some(name) = name.to_str() else { continue; };
                if expected.is_none() {
                    // Só na abertura: não existe publicação viva usando um seletor temporário.
                    let id = name.strip_prefix("engine-selector-").and_then(|id| id.strip_suffix(".tmp")).and_then(canonical_generation);
                    if let Some(id) = id.filter(|&id| Some(id) != active && Some(id) != proof) { abandoned.push(id); }
                }
                let id = name.strip_prefix("engine-").and_then(canonical_generation);
                if let Some(id) = id.filter(|&id| Some(id) != active && Some(id) != proof) { found.push(id); }
            }
            {
                let mut selectors = self.abandoned_selectors.lock().map_err(|_| unclean())?;
                if let Some(proof) = proof { selectors.remove(&proof); }
                selectors.extend(abandoned);
            }
            let mut pending = self.pending.lock().map_err(|_| unclean())?;
            if let Some(proof) = proof { pending.remove(&proof); }
            pending.extend(found);
            if !pending.is_empty() { self.ready.notify_one(); }
            Ok(())
        })();
        if let Err(error) = result { tracing::warn!(%error, "Marcação das gerações SQL Raft adiada"); }
    }

    fn retry(&self, root: &Path, logs: Option<&Path>) {
        let result = (|| -> CasResult<()> {
            let pending = self.pending.lock().map_err(|_| unclean())?.clone();
            let abandoned = self.abandoned_selectors.lock().map_err(|_| unclean())?.clone();
            let active = cleanup_selector(root)?;
            let logs_in_root = logs.and_then(|logs| logs.strip_prefix(root).ok());
            let root = root.canonicalize()?;
            let logs = logs.map(Path::canonicalize).transpose()?;
            let holds_logs = |path: &Path| logs.as_ref().is_some_and(|logs| logs.starts_with(path))
                || logs_in_root.is_some_and(|logs| logs.starts_with(path.file_name().unwrap()));
            let mut retired = Vec::new();
            for entry in fs::read_dir(&root)? {
                let name = entry?.file_name();
                let Some(name) = name.to_str() else { continue; };
                if let Some(id) = name.strip_prefix(RETIRED_ENGINE_PREFIX).and_then(canonical_generation) {
                    retired.push(id);
                }
            }
            let unreferenced = |id| active != Some(id) && matches!(
                root.join(format!("engine-selector-{id}.tmp")).symlink_metadata(),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound
            );
            let mut removed_selectors = Vec::new();
            for id in abandoned.into_iter().filter(|&id| active != Some(id)) {
                let path = root.join(format!("engine-selector-{id}.tmp"));
                let result = match path.symlink_metadata() {
                    Ok(metadata) if metadata.is_file() && is_plain_entry(&metadata) => fs::remove_file(path).map_err(Into::into),
                    Ok(_) => Err(CasError::Storage("Seletor temporário de geração SQL Raft não é um arquivo comum".into())),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                    Err(error) => Err(error.into()),
                };
                match result {
                    Ok(()) => removed_selectors.push(id),
                    Err(error) => self.warn_once(id, error),
                }
            }
            if !removed_selectors.is_empty() {
                cassql_catalog::sync_restore_dir(&root)?;
                let mut abandoned = self.abandoned_selectors.lock().map_err(|_| unclean())?;
                for id in removed_selectors { abandoned.remove(&id); }
            }
            let mut completed = HashSet::new();
            for id in retired.into_iter().filter(|&id| unreferenced(id)) {
                let original = root.join(format!("engine-{id}"));
                let path = root.join(format!("{RETIRED_ENGINE_PREFIX}{id}"));
                if !holds_logs(&path) && matches!(original.symlink_metadata(), Err(error) if error.kind() == std::io::ErrorKind::NotFound) {
                    if let Err(error) = finish_retired_generation(&root, id) { self.warn_once(id, error); }
                    completed.insert(id);
                }
            }
            if Arc::strong_count(&self.captures) == 1 {
                for id in pending {
                    let path = root.join(format!("engine-{id}"));
                    if completed.contains(&id) || !unreferenced(id) || holds_logs(&path) { continue; }
                    match retire_generation(&root, id) {
                        Ok(moved) => {
                            if moved {
                                if let Err(error) = finish_retired_generation(&root, id) { self.warn_once(id, error); }
                            }
                            completed.insert(id);
                        }
                        Err(error) => self.warn_once(id, error),
                    }
                }
            }
            let mut pending = self.pending.lock().map_err(|_| unclean())?;
            for id in completed { pending.remove(&id); }
            Ok(())
        })();
        if let Err(error) = result { tracing::warn!(%error, "Limpeza das gerações SQL Raft adiada"); }
    }
}

fn cleanup_selector(root: &Path) -> CasResult<Option<Uuid>> {
    let metadata = root.symlink_metadata()?;
    if !metadata.is_dir() || !is_plain_entry(&metadata) { return Err(unclean()); }
    let active = engine_selector(root)?.map(|selector| selector.generation);
    if let Some(id) = active {
        let metadata = root.join(format!("engine-{id}")).symlink_metadata()?;
        if !metadata.is_dir() || !is_plain_entry(&metadata) { return Err(unclean()); }
    }
    Ok(active)
}

fn retained_generation_audit(name: &str) -> bool {
    // AuthManager grava o estado novo, inclusive pendências, antes de substituir security.json.
    RETAINED_AUDIT_FILES.contains(&name) || name == "security.json.tmp" || name.strip_prefix("security.json.tmp.")
        .and_then(|suffix| suffix.split_once('.')).is_some_and(|(pid, id)| {
            pid.parse::<u32>().is_ok_and(|pid_number| pid_number.to_string() == pid)
                && id.len() == 16 && id.bytes().all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
        })
}

/// Temporário que o Agent ou a lista de confiança do C# deixa se o processo cair antes da troca do arquivo.
fn interrupted_write(name: &str) -> bool {
    name.strip_prefix("msdb_agent.json.tmp.").and_then(canonical_generation).is_some()
        || name.strip_prefix("trusted_assemblies.json.tmp.").and_then(|suffix| suffix.split_once('.')).is_some_and(|(pid, id)|
            pid.parse::<u32>().is_ok_and(|number| number.to_string() == pid) && Uuid::parse_str(id).is_ok_and(|uuid| uuid.simple().to_string() == id))
}

// A pasta só pode conter arquivos conhecidos e comuns. Logs, backups, restaurações
// pendentes e qualquer entrada não reconhecida fazem a geração inteira ficar no lugar.
fn retired_generation_files(path: &Path) -> CasResult<Vec<PathBuf>> {
    let metadata = path.symlink_metadata()?;
    if !metadata.is_dir() || !is_plain_entry(&metadata) {
        return Err(CasError::Storage("Pasta de geração SQL Raft não é um diretório comum".into()));
    }
    let mut files = Vec::new();
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_str().ok_or_else(|| CasError::Storage("Nome de arquivo inválido na geração SQL Raft".into()))?;
        let audit = retained_generation_audit(name);
        let base = name.strip_suffix(".tmp").unwrap_or(name);
        if !audit && base != "indexes.dirty" && !interrupted_write(name) && !engine_checkpoint_files(Some(0), true).any(|&(file, _)| file == base) {
            return Err(CasError::Storage("Conteúdo desconhecido na geração SQL Raft".into()));
        }
        let path = entry.path();
        let meta = path.symlink_metadata()?;
        if !meta.is_file() || !is_plain_entry(&meta) {
            return Err(CasError::Storage("Entrada na geração SQL Raft não é um arquivo comum".into()));
        }
        if !audit { files.push(path); }
    }
    Ok(files)
}

fn retire_generation(root: &Path, id: Uuid) -> CasResult<bool> {
    let path = root.join(format!("engine-{id}"));
    let retired = root.join(format!("{RETIRED_ENGINE_PREFIX}{id}"));
    match path.symlink_metadata() {
        Ok(_) => {},
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    }
    retired_generation_files(&path)?;
    match retired.symlink_metadata() {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {},
        Err(error) => return Err(error.into()),
        Ok(_) => return Err(CasError::Storage("Destino de retirada da geração SQL Raft já existe".into())),
    }
    cassql_catalog::move_restore_file(&path, &retired, false)?;
    Ok(true)
}

fn finish_retired_generation(root: &Path, id: Uuid) -> CasResult<()> {
    let retired = root.join(format!("{RETIRED_ENGINE_PREFIX}{id}"));
    let files = retired_generation_files(&retired)?;
    // security.json pode ter vindo direto de uma imagem interrompida.
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        fs::set_permissions(&retired, fs::Permissions::from_mode(0o700))?;
        for entry in fs::read_dir(&retired)? {
            let entry = entry?;
            if entry.file_name().to_str().is_some_and(retained_generation_audit) {
                let path = entry.path();
                let metadata = path.symlink_metadata()?;
                if metadata.mode() & 0o077 != 0 {
                    if metadata.nlink() != 1 { return Err(unclean()); }
                    let file = File::open(path)?;
                    file.set_permissions(fs::Permissions::from_mode(0o600))?;
                    file.sync_all()?;
                }
            }
        }
    }
    #[cfg(windows)]
    {
        cassql_core::private_fs::try_protect(&retired)?;
        for entry in fs::read_dir(&retired)? {
            let entry = entry?;
            if entry.file_name().to_str().is_some_and(retained_generation_audit) {
                let path = entry.path();
                cassql_core::private_fs::try_protect(&path)?;
                if cassql_core::private_fs::open_to_users(&path, false) {
                    return Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "Acesso amplo à auditoria da geração SQL Raft").into());
                }
            }
        }
    }
    // A troca de nome deve sobreviver a uma queda antes de perder o primeiro arquivo.
    cassql_catalog::sync_restore_dir(root)?;
    for file in files { fs::remove_file(file)?; }
    cassql_catalog::sync_restore_dir(&retired)?;
    if fs::read_dir(&retired)?.next().transpose()?.is_some() {
        let archive = root.join(format!("{RETIRED_AUDIT_PREFIX}{id}"));
        match archive.symlink_metadata() {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {},
            Err(error) => return Err(error.into()),
            Ok(_) => return Err(CasError::Storage("Destino de auditoria da geração SQL Raft já existe".into())),
        }
        cassql_catalog::move_restore_file(&retired, &archive, false)?;
    } else {
        fs::remove_dir(retired)?;
    }
    cassql_catalog::sync_restore_dir(root)
}

const CAPTURE_METADATA_PREFIX: &str = "snapshot-meta-";

struct CaptureMetadata(PathBuf);

impl CaptureMetadata {
    fn create(engine: &Path, files: &[&str]) -> std::io::Result<Self> {
        let path = engine.join(format!("{CAPTURE_METADATA_PREFIX}{}", Uuid::new_v4()));
        create_conversion_dir(&path).map_err(std::io::Error::other)?;
        let captured = Self(path);
        for name in files {
            let source = engine.join(name);
            let target = captured.0.join(name);
            // Os metadados desta lista são trocados por inteiro. No Windows, um handle no nome
            // original impede MoveFileExW de substituí-lo, mesmo com FILE_SHARE_DELETE.
            // O heap muda no lugar e usa cópia sob escrita; o WAL da imagem é independente.
            if fs::hard_link(&source, &target).is_err() {
                let mut output = cassql_core::private_fs::create_secret(&target)?;
                let mut input = File::open(source)?;
                let len = input.metadata()?.len();
                if std::io::copy(&mut input, &mut output)? != len {
                    return Err(std::io::Error::other("Metadados mudaram na fronteira da captura Raft."));
                }
            }
        }
        Ok(captured)
    }
}

impl Drop for CaptureMetadata {
    fn drop(&mut self) {
        if let Err(error) = remove_capture_metadata(&self.0) {
            tracing::warn!(%error, "Metadados temporários da captura Raft ainda retidos");
        }
    }
}

fn remove_capture_metadata(path: &Path) -> std::io::Result<()> {
    let allowed = engine_checkpoint_files(Some(0), true).filter(|&&(name, _)| !matches!(name, "casdata.db" | "caswal.log"));
    for &(name, _) in allowed {
        let file = path.join(name);
        match file.symlink_metadata() {
            Ok(meta) if meta.is_file() && is_plain_entry(&meta) => fs::remove_file(file)?,
            Ok(_) => return Err(std::io::Error::other("Entrada inválida nos metadados temporários da captura Raft.")),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    fs::remove_dir(path)
}

fn clean_capture_sources(path: &Path) -> std::io::Result<()> {
    let canonical_uuid = |text: &str| Uuid::parse_str(text).is_ok_and(|uuid| uuid.to_string() == text);
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue; };
        let metadata = name.strip_prefix(CAPTURE_METADATA_PREFIX).is_some_and(canonical_uuid);
        let pages = name.strip_prefix("snapshot-pages-").and_then(|name| name.strip_suffix(".tmp")).is_some_and(canonical_uuid);
        if !metadata && !pages { continue; }
        let path = entry.path();
        let meta = path.symlink_metadata()?;
        let result = if is_plain_entry(&meta) && metadata && meta.is_dir() {
            remove_capture_metadata(&path)
        } else if is_plain_entry(&meta) && pages && meta.is_file() {
            fs::remove_file(path)
        } else { continue; };
        if let Err(error) = result { tracing::warn!(%error, "Resto de captura Raft ainda retido"); }
    }
    Ok(())
}

fn clean_node_capture_sources(root: &Path) -> CasResult<()> {
    clean_capture_sources(root)?;
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let name = entry.file_name();
        let generation = name.to_str().and_then(|name| name.strip_prefix("engine-"))
            .is_some_and(|name| Uuid::parse_str(name).is_ok_and(|uuid| uuid.to_string() == name));
        if generation {
            let path = entry.path();
            let metadata = path.symlink_metadata()?;
            if metadata.is_dir() && is_plain_entry(&metadata) { clean_capture_sources(&path)?; }
        }
    }
    Ok(())
}

fn check_engine_generation_namespace(root: &Path) -> std::io::Result<()> {
    let mut audits = 0;
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if let Some(suffix) = name.strip_prefix(ABANDONED_AUDIT_PREFIX) {
            let metadata = entry.path().symlink_metadata()?;
            if !metadata.is_file() || !is_plain_entry(&metadata) || suffix.strip_suffix(".log").and_then(canonical_generation).is_none() {
                return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "Arquivo de auditoria de staging Raft inválido"));
            }
            audits += 1;
            continue;
        }
        let Some(suffix) = name.strip_prefix("engine-") else { continue; };
        let metadata = match entry.path().symlink_metadata() {
            Ok(metadata) => metadata,
            // A retentativa pode ter renomeado uma geração depois do read_dir.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        let selector = name == ENGINE_SELECTOR || suffix.strip_prefix("selector-")
            .and_then(|id| id.strip_suffix(".tmp")).and_then(canonical_generation).is_some();
        let valid_type = if selector { metadata.is_file() } else { metadata.is_dir() && canonical_generation(suffix).is_some() };
        if !is_plain_entry(&metadata) || !valid_type {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "Entrada inválida no espaço de gerações SQL Raft."));
        }
    }
    if audits >= ABANDONED_AUDIT_LIMIT {
        return Err(std::io::Error::other("Limite de auditorias de staging Raft atingido; arquivamento offline necessário"));
    }
    Ok(())
}

fn snapshot_generation_bytes(len: u64) -> std::io::Result<u64> {
    // A abertura pode salvar novamente o maior arquivo de metadados (índices) antes de trocar o destino.
    len.checked_mul(2).and_then(|bytes| bytes.checked_add(1024 * 1024))
        .ok_or_else(|| std::io::Error::other("Tamanho de instalação do snapshot SQL Raft inválido."))
}

pub(crate) fn active_engine_dir(root: &Path) -> CasResult<PathBuf> {
    let Some(generation) = engine_selector(root)? else { return Ok(root.to_path_buf()); };
    let path = root.join(format!("engine-{}", generation.generation));
    let metadata = path.symlink_metadata()?;
    if !metadata.is_dir() || !is_plain_entry(&metadata) { return Err(unclean()); }
    Ok(path)
}

fn engine_selector(root: &Path) -> CasResult<Option<EngineSelector>> {
    let Some(file) = checkpoint_file(root, ENGINE_SELECTOR, false)? else { return Ok(None); };
    if file.metadata()?.len() > 128 { return Err(unclean()); }
    Ok(Some(serde_json::from_reader(file)?))
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct EngineSelector {
    generation: Uuid,
    index: u64,
    term: u64,
    leader: u64,
}

struct EngineCandidate {
    generation: Uuid,
    path: PathBuf,
    engine: Option<Arc<Engine>>,
    published: bool,
}

impl EngineCandidate {
    fn select(&mut self, root: &Path, index: u64, epoch: LeaderEpoch) -> std::io::Result<()> {
        let staged = stage_engine_selector(root, self.generation, index, epoch)?;
        // A substituição pode ficar visível mesmo se a operação retornar erro.
        self.published = true;
        replace_engine_selector(root, &staged)
    }
}

fn select_engine(root: &Path, generation: Uuid, index: u64, epoch: LeaderEpoch) -> std::io::Result<()> {
    let staged = stage_engine_selector(root, generation, index, epoch)?;
    replace_engine_selector(root, &staged)
}

fn stage_engine_selector(root: &Path, generation: Uuid, index: u64, epoch: LeaderEpoch) -> std::io::Result<PathBuf> {
    let staged = root.join(format!("engine-selector-{generation}.tmp"));
    let mut selector = match staged.symlink_metadata() {
        Ok(meta) if meta.is_file() && is_plain_entry(&meta) => OpenOptions::new().write(true).truncate(true).open(&staged)?,
        Ok(_) => return Err(std::io::Error::other("Seletor temporário de geração SQL inválido")),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => File::create_new(&staged)?,
        Err(error) => return Err(error),
    };
    serde_json::to_writer(&mut selector, &EngineSelector { generation, index, term: epoch.term, leader: epoch.node_id })?;
    selector.sync_all()?;
    drop(selector);
    Ok(staged)
}

fn replace_engine_selector(root: &Path, staged: &Path) -> std::io::Result<()> {
    cassql_catalog::move_restore_file(staged, &root.join(ENGINE_SELECTOR), true).map_err(std::io::Error::other)?;
    cassql_catalog::sync_restore_dir(root).map_err(std::io::Error::other)
}

struct SqlRecovery {
    replay: Machine,
    candidate: EngineCandidate,
    root: PathBuf,
    engine: Arc<Mutex<Option<Arc<Engine>>>>,
    gate: Arc<Mutex<AppliedSessions>>,
    generations: Arc<GenerationCleanup>,
}

impl SnapshotRecovery for SqlRecovery {
    fn apply(&mut self, index: u64, epoch: LeaderEpoch, payload: Option<&[u8]>) {
        self.replay.apply_committed(index, epoch, payload);
    }

    fn apply_sql_v2(&mut self, index: u64, epoch: LeaderEpoch, payload: &[u8]) -> std::io::Result<()> {
        if !self.replay.supports_sql_v2() { return Err(std::io::Error::other("SQL V2 indisponível no shard")); }
        self.replay.apply_sql_v2(index, epoch, payload);
        Ok(())
    }

    fn apply_sql_v3(&mut self, index: u64, epoch: LeaderEpoch, payload: &[u8]) -> std::io::Result<()> {
        if !self.replay.supports_sql_v3() { return Err(std::io::Error::other("SQL V3 indisponível no shard")); }
        self.replay.apply_sql_v3(index, epoch, payload);
        Ok(())
    }

    fn apply_sql_v4(&mut self, index: u64, entry: &cassql_cluster::SqlV4, policy_index: u64) -> std::io::Result<()> {
        self.replay.apply_v4_body(index, entry, policy_index)
    }

    fn authorize_replacement(&self, operator: &ReplacementOperator) -> bool {
        self.replay.authorize_replacement(operator)
    }

    fn checkpoint(&mut self) -> std::io::Result<Option<RecoveryProof>> {
        let sessions = self.replay.gate.lock().map_err(|_| std::io::Error::other("Estado SQL de recuperação indisponível"))?;
        let engine = self.replay.engine().map_err(std::io::Error::other)?;
        let active_txns = engine.txn.lock().map_err(|_| std::io::Error::other("Transações SQL indisponíveis"))?
            .active_txns().into_iter().collect::<HashSet<_>>();
        if active_txns != sessions.transactions.values().map(|txn| txn.id).collect() {
            return Err(std::io::Error::other("Sufixo deixou transações SQL sem vínculo Raft"));
        }
        if !checkpoint_snapshot(&engine).map_err(std::io::Error::other)? {
            // O líder da mesma época ainda pode confirmar a transação. Preserva só
            // o undo reconstruído pelo log, sem restaurar conexões ou sessões TDS.
            flush_entry(&engine).map_err(std::io::Error::other)?;
            return Ok(None);
        }
        cassql_catalog::sync_restore_dir(&self.candidate.path).map_err(std::io::Error::other)?;
        let files = recovery_files(&self.candidate.path).map_err(std::io::Error::other)?;
        Ok(Some(RecoveryProof { generation: self.candidate.generation, files }))
    }

    fn preserve_checkpoint(&mut self) { self.candidate.published = true; }

    fn publish(mut self: Box<Self>, index: u64, epoch: LeaderEpoch) -> std::io::Result<()> {
        let mut sessions = self.replay.gate.lock().map_err(|_| std::io::Error::other("Estado SQL de recuperação indisponível"))?;
        let engine = self.replay.engine().map_err(std::io::Error::other)?;
        let mut state = self.gate.lock().map_err(|_| std::io::Error::other("Aplicador Raft indisponível"))?;
        let mut active = self.engine.lock().map_err(|_| std::io::Error::other("Motor Raft indisponível"))?;
        require_idle_engine(&active)?;
        self.candidate.select(&self.root, index, epoch)?;
        *active = Some(engine);
        *state = std::mem::take(&mut *sessions);
        drop((active, state));
        // Raft substituiu a prova antiga antes de publicar o replay.
        self.generations.mark(&self.root, Some(self.candidate.generation), Some(self.candidate.generation));
        Ok(())
    }
}

impl Drop for EngineCandidate {
    fn drop(&mut self) {
        drop(self.engine.take());
        if !self.published {
            let files = match retired_generation_files(&self.path) {
                Ok(files) => files,
                Err(error) => {
                    tracing::warn!(%error, generation = %self.generation, "Staging SQL Raft ainda retido");
                    return;
                }
            };
            // Arquivo gerado apenas neste staging privado; nenhuma auditoria de uma
            // geração selecionada passa por esta limpeza.
            let audit = self.path.join("security_audit.log");
            match audit.symlink_metadata() {
                Ok(meta) if meta.is_file() && is_plain_entry(&meta) => {
                    let archived = self.path.with_file_name(format!("{ABANDONED_AUDIT_PREFIX}{}.log", self.generation));
                    if let Err(error) = cassql_catalog::move_restore_file(&audit, &archived, false)
                        .and_then(|()| cassql_catalog::sync_restore_dir(self.path.parent().unwrap()))
                        .and_then(|()| cassql_catalog::sync_restore_dir(&self.path))
                    {
                        tracing::warn!(%error, "Auditoria do staging Raft preservada; limpeza suspensa");
                        return;
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                _ => return,
            }
            // Somente arquivos do diretório exclusivo desta tentativa.
            for file in files {
                if let Err(error) = fs::remove_file(file) {
                    tracing::warn!(%error, generation = %self.generation, "Staging SQL Raft ainda retido");
                    return;
                }
            }
            // O arquivo de segurança da imagem de entrada é dispensável no staging privado.
            // Temporários da autenticação podem conter pendências locais; não são apagados.
            let result = (|| -> std::io::Result<()> {
                for entry in fs::read_dir(&self.path)? {
                    if entry?.file_name() != "security.json" { return Ok(()); }
                }
                match fs::remove_file(self.path.join("security.json")) {
                    Ok(()) => {},
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {},
                    Err(error) => return Err(error),
                }
                fs::remove_dir(&self.path)
            })();
            if let Err(error) = result { tracing::warn!(%error, generation = %self.generation, "Staging SQL Raft ainda retido"); }
            let staged = self.path.with_file_name(format!("engine-selector-{}.tmp", self.generation));
            if staged.symlink_metadata().is_ok_and(|meta| meta.is_file() && is_plain_entry(&meta)) {
                let _ = fs::remove_file(staged);
            }
        }
    }
}

fn stage_checkpoint(root: &Path, pages: usize, mut image: File, shard_group: Option<u64>) -> std::io::Result<EngineCandidate> {
    let image_len = image.metadata()?.len();
    if image_len > cassql_cluster::MAX_SNAPSHOT_BYTES { return Err(std::io::Error::other("Imagem SQL Raft excede o limite.")); }
    image.rewind()?;
    let mut header = [0; ENGINE_IMAGE_HEADER.len()];
    image.read_exact(&mut header)?;
    match shard_group {
        Some(group) if header == *SHARD_IMAGE_HEADER => {
            let mut image_group = [0; 8];
            image.read_exact(&mut image_group)?;
            if u64::from_le_bytes(image_group) != group {
                return Err(std::io::Error::other("Imagem SQL pertence a outro shard."));
            }
        }
        None if header == ENGINE_IMAGE_HEADER || header == *ENGINE_IMAGE_HEADER_V2 => {}
        _ => return Err(std::io::Error::other("Versão de imagem SQL Raft inválida.")),
    }
    // A vaga de instalação permanece ocupada durante a validação e o staging.
    check_engine_generation_namespace(root)?;
    let generation = Uuid::new_v4();
    let path = root.join(format!("engine-{generation}"));
    create_conversion_dir(&path).map_err(std::io::Error::other)?;
    let mut candidate = EngineCandidate { generation, path, engine: None, published: false };
    for &(name, required) in engine_checkpoint_files(shard_group, header == *ENGINE_IMAGE_HEADER_V2) {
        let mut len = [0; 8];
        image.read_exact(&mut len)?;
        let len = u64::from_le_bytes(len);
        if !required && len == u64::MAX { continue; }
        if len > image_len.saturating_sub(image.stream_position()?) {
            return Err(std::io::Error::other("Arquivo ausente ou truncado na imagem SQL Raft."));
        }
        let target = candidate.path.join(name);
        let mut output = if name == "security.json" {
            cassql_core::private_fs::create_secret(&target)?
        } else { File::create_new(target)? };
        if std::io::copy(&mut (&mut image).take(len), &mut output)? != len {
            return Err(std::io::Error::other("Imagem SQL Raft incompleta."));
        }
        output.sync_all()?;
    }
    if image.read(&mut [0])? != 0 { return Err(std::io::Error::other("Dados excedentes na imagem SQL Raft.")); }
    let validate = || -> CasResult<Engine> {
        verify_checkpoint_wal(&candidate.path)?;
        // Os leitores legados de catálogos admitem fallback para um catálogo vazio.
        let (format, heap) = cassql_core::version::open_catalog_json(&candidate.path)?.ok_or_else(unclean)?;
        let heap: serde_json::Value = serde_json::from_reader(heap)?;
        if (format != 0) != (header == *ENGINE_IMAGE_HEADER_V2) || !heap["tables"].is_object() { return Err(unclean()); }
        let meta = checkpoint_json(&candidate.path, "catalog_meta.json", "tables")?;
        let persisted_indexes = if candidate.path.join("indexes.json").try_exists()? {
            let indexes = checkpoint_json(&candidate.path, "indexes.json", "indexes")?;
            // Imagens legadas de SQL sem shard não têm índices.
            if format == 0 && !indexes["indexes"].as_object().unwrap().is_empty() && shard_group.is_none() { return Err(unclean()); }
            indexes["indexes"].as_object().unwrap().len()
        } else { 0 };
        if meta["catalog_version"].as_u64() != Some(1) { return Err(unclean()); }
        let engine = if format == cassql_core::version::RAFT_SQL_V3_CATALOG_FORMAT {
            // O WAL já foi validado como checkpoint. Examine o índice recebido, antes que uma recuperação o substitua.
            let engine = Engine::open_verified_raft_checkpoint(candidate.path.clone(), pages)?;
            validate_raft_admin(&engine)?;
            engine
        } else { open_raft_engine(candidate.path.clone(), pages)? };
        if shard_group.is_some() { participant_records(&engine)?; }
        let catalog = engine.catalog.lock().unwrap();
        let storage = catalog.storage_ref();
        let v3 = format == cassql_core::version::RAFT_SQL_V3_CATALOG_FORMAT;
        if v3 && storage.list_indexes().len() != persisted_indexes {
            return Err(unclean());
        }
        let databases = catalog.list_databases();
        let tables: Vec<_> = databases.iter().flat_map(|database| catalog.all_tables_in_db(&database.name)).collect();
        let heap_bytes = fs::metadata(candidate.path.join("casdata.db"))?.len();
        let page_size = cassql_storage::PAGE_SIZE as u64;
        if !heap_bytes.is_multiple_of(page_size) || !storage.verify_all_pages()?.is_ok() || tables.len() != meta["tables"].as_object().unwrap().len()
            || tables.len() != heap["tables"].as_object().unwrap().len() || tables.len() != storage.list_tables().len()
        { return Err(unclean()); }
        let mut occupied = HashSet::new();
        let mut checked_indexes = 0;
        for table in tables {
            if storage.table_pages(&table.storage_key)?.into_iter().any(|page| page >= heap_bytes / page_size || !occupied.insert(page)) {
                return Err(unclean());
            }
            storage.for_each_row(&table.storage_key, |_, row| {
                let values: Vec<cassql_types::SqlValue> = serde_json::from_slice(row)?;
                // O Service Broker acrescenta até três opções ao fim da linha de conversa.
                let extras = if table.internal && table.name == cassql_catalog::BROKER_ENDPOINTS_TABLE { 3 } else { 0 };
                if !(table.columns.len()..=table.columns.len() + extras).contains(&values.len()) { return Err(unclean()); }
                Ok(())
            })?;
            if v3 {
                checked_indexes += validate_checkpoint_indexes(storage, table)?;
            }
        }
        if v3 && checked_indexes != persisted_indexes { return Err(unclean()); }
        drop(catalog);
        if !checkpoint_snapshot(&engine)? { return Err(unclean()); }
        cassql_catalog::sync_restore_dir(&candidate.path)?;
        cassql_catalog::sync_restore_dir(root)?;
        Ok(engine)
    };
    candidate.engine = Some(Arc::new(validate().map_err(|_| std::io::Error::other("Checkpoint SQL Raft inválido ou indisponível."))?));
    Ok(candidate)
}

fn validate_checkpoint_indexes(storage: &cassql_storage::StorageManager, table: &cassql_catalog::TableMeta) -> CasResult<usize> {
    let indexes: Vec<_> = table.indexes.iter().filter(|index| !index.is_disabled).map(|index| {
        let expected = table.storage_index(index).ok_or_else(unclean)?;
        let actual = storage.get_index(&expected.name).ok_or_else(unclean)?;
        if !actual.meta.same_definition(&expected) || index.columns.len() != expected.column_indices.len() { return Err(unclean()); }
        Ok(actual)
    }).collect::<CasResult<_>>()?;
    if indexes.is_empty() { return Ok(0); }
    let mut count = 0;
    storage.for_each_row(&table.storage_key, |_, _| { count += 1; Ok(()) })?;
    let pages: HashSet<_> = storage.table_pages(&table.storage_key)?.into_iter().collect();
    for index in &indexes {
        let mut seen = HashMap::<u64, Vec<u64>>::new();
        let mut previous_key = Vec::new();
        let mut entries = 0;
        index.try_for_each(|key, id| {
            if !pages.contains(&id.page_id) || index.meta.is_unique() && entries != 0 && previous_key == key { return Err(unclean()); }
            let values: Vec<SqlValue> = serde_json::from_slice(&storage.get_row(id)?.ok_or_else(unclean)?)?;
            let slot = usize::from(id.slot_id);
            let bits = seen.entry(id.page_id).or_default();
            let word = slot / 64;
            if bits.len() <= word { bits.resize(word + 1, 0); }
            let bit = 1 << (slot % 64);
            if bits[word] & bit != 0 { return Err(unclean()); }
            let expected: Vec<_> = index.meta.column_indices.iter().map(|&pos| values.get(pos).cloned().unwrap_or(SqlValue::Null)).collect();
            if cassql_storage::encode_key(&expected) != key { return Err(unclean()); }
            if index.meta.is_unique() { previous_key.clear(); previous_key.extend_from_slice(key); }
            bits[word] |= bit;
            entries += 1;
            Ok(())
        })?;
        if index.len() != count || entries != count { return Err(unclean()); }
    }
    Ok(indexes.len())
}

fn checkpoint_json(path: &Path, name: &str, field: &str) -> CasResult<serde_json::Value> {
    let value: serde_json::Value = serde_json::from_reader(std::io::BufReader::new(File::open(path.join(name))?))?;
    if !value[field].is_object() { return Err(unclean()); }
    Ok(value)
}

struct SqlSnapshot {
    candidate: EngineCandidate,
    root: PathBuf,
    engine: Arc<Mutex<Option<Arc<Engine>>>>,
    gate: Arc<Mutex<AppliedSessions>>,
    generations: Arc<GenerationCleanup>,
    transactions: Arc<Mutex<HashMap<Uuid, ConnectionTransaction>>>,
    v4_leader: Arc<leader::Leader>,
    connections: PausedClusterConnections,
    _admission: OwnedRwLockWriteGuard<()>,
}

impl PreparedSnapshot for SqlSnapshot {
    fn begin_publication(&mut self) { self.connections.fail_closed(); }

    fn install(&mut self, index: u64, epoch: LeaderEpoch) -> std::io::Result<()> {
        // Tarefas internas consultam o motor por instantes. Espere sem as travas, de que elas podem precisar; com elas, ninguém o pega de novo.
        let deadline = std::time::Instant::now() + ENGINE_IDLE_WAIT;
        let (mut state, mut engine, mut transactions) = loop {
            self.v4_leader.sweep(None).map_err(std::io::Error::other)?;
            let state = self.gate.lock().map_err(|_| std::io::Error::other("Aplicação Raft indisponível."))?;
            let engine = self.engine.lock().map_err(|_| std::io::Error::other("Motor Raft indisponível."))?;
            let transactions = self.transactions.lock().map_err(|_| std::io::Error::other("Sessões Raft indisponíveis."))?;
            let idle = require_idle_engine(&engine);
            if idle.is_ok() { break (state, engine, transactions); }
            drop((state, engine, transactions));
            if std::time::Instant::now() >= deadline { return idle; }
            std::thread::sleep(Duration::from_millis(10));
        };
        if self.candidate.engine.is_none() { return Err(std::io::Error::other("Candidato SQL já consumido.")); }
        self.candidate.select(&self.root, index, epoch)?;
        *engine = self.candidate.engine.take();
        *state = AppliedSessions { epoch: Some(epoch), ..Default::default() };
        transactions.clear();
        Ok(())
    }

    fn complete(&mut self) {
        // Raft já persistiu a imagem, o progresso e a remoção da prova anterior.
        self.generations.mark(&self.root, Some(self.candidate.generation), None);
        self.connections.resume_on_drop();
    }
}

fn checkpoint_file(path: &Path, name: &str, required: bool) -> CasResult<Option<File>> {
    checkpoint_metadata(path, name, required)?.map(|_| File::open(path.join(name)).map_err(Into::into)).transpose()
}

fn checkpoint_metadata(path: &Path, name: &str, required: bool) -> CasResult<Option<fs::Metadata>> {
    match path.join(name).symlink_metadata() {
        Ok(metadata) if metadata.is_file() && is_plain_entry(&metadata) => Ok(Some(metadata)),
        Ok(_) => Err(unclean()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound && !required => Ok(None),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Err(unclean()),
        Err(error) => Err(error.into()),
    }
}

fn seal_files(path: &Path) -> CasResult<BTreeMap<String, Vec<u8>>> {
    if path.join(cassql_catalog::PENDING_RESTORE).try_exists()? {
        return Err(unclean());
    }
    // O selo vincula motor e consenso; nomes de arquivos isolados não provam continuidade.
    let raft_files = [
        ("raft/bootstrap.raft", true), ("raft/hard.raft", true), ("raft/log.raft", true), ("raft/state.raft", true),
        ("raft/log-alt.raft", false), (ENGINE_SELECTOR, false),
    ];
    let active = active_engine_dir(path)?;
    let files = engine_files(&active)?;
    sealed_files(files.chain(raft_files.iter().map(|entry| (path, entry))))
}

fn engine_files(path: &Path) -> CasResult<impl Iterator<Item = (&Path, &(&'static str, bool))>> {
    if path.join(cassql_catalog::PENDING_RESTORE).try_exists()? || path.join("indexes.dirty").try_exists()? {
        return Err(unclean());
    }
    Ok(ENGINE_CHECKPOINT_FILES.iter().chain([&SHARD_CHECKPOINT_FILE, &TRUSTED_CHECKPOINT_FILE]).map(move |entry| (path, entry)))
}

fn recovery_files(path: &Path) -> CasResult<BTreeMap<String, Vec<u8>>> {
    sealed_files(engine_files(path)?.chain(std::iter::once((path, &("security_audit.log", false)))))
}

fn sealed_files<'a>(files: impl Iterator<Item = (&'a Path, &'a (&'static str, bool))>) -> CasResult<BTreeMap<String, Vec<u8>>> {
    let ctx = cassql_funcs::FuncContext::default();
    let mut input = vec![0; 32 + 64 * 1024];
    let mut seal = BTreeMap::new();
    for (dir, &(name, required)) in files {
        let Some(mut file) = checkpoint_file(dir, name, required)? else { continue; };
        // Encadeia SHA-256 por bloco sem carregar o heap ou log inteiro na memória.
        input[..32].fill(0);
        let mut remaining = file.metadata()?.len();
        loop {
            let len = remaining.min(64 * 1024) as usize;
            file.read_exact(&mut input[32..32 + len])?;
            let args = [cassql_types::SqlValue::String("SHA2_256".into()), cassql_types::SqlValue::Bytes(input[..32 + len].to_vec())];
            let cassql_types::SqlValue::Bytes(hash) = cassql_funcs::eval_function("HASHBYTES", &args, &ctx)? else {
                return Err(unclean());
            };
            remaining -= len as u64;
            if remaining == 0 {
                seal.insert(name.to_owned(), hash);
                break;
            }
            input[..32].copy_from_slice(&hash);
        }
        if file.read(&mut [0])? != 0 {
            return Err(unclean());
        }
    }
    // state.raft é autenticado separadamente; a abertura Raft valida também a
    // imagem selecionada pelo manifesto antes de iniciar os listeners.
    Ok(seal)
}

fn checkpoint_clean(machine: &Machine) -> CasResult<()> {
    let gate = machine.gate.try_lock().map_err(|_| unclean())?;
    if !gate.transactions.is_empty() { return Err(unclean()); }
    let engine = machine.engine()?;
    if Arc::strong_count(&engine) != 2 || !machine.pending.lock().unwrap().is_empty() || !checkpoint_snapshot(&engine)? {
        return Err(unclean());
    }
    Ok(())
}

fn checkpoint_snapshot(engine: &Engine) -> CasResult<bool> {
    if !flush_snapshot_boundary(engine)? { return Ok(false); }
    validate_checkpoint_wal(&engine.wal.lock().unwrap())?;
    Ok(true)
}

fn flush_snapshot_boundary(engine: &Engine) -> CasResult<bool> {
    if !engine.txn.lock().map_err(|_| unclean())?.active_txns().is_empty() {
        return Ok(false);
    }
    if engine.catalog.lock().map_err(|_| unclean())?.storage_ref().has_raft_delete_reservations()
        || engine.data_dir.join(cassql_catalog::PENDING_RESTORE).try_exists()?
    {
        return Err(unclean());
    }
    super::flush_engine_checkpoint(engine, true)?;
    Ok(true)
}

fn verify_checkpoint_wal(path: &Path) -> CasResult<()> {
    let wal = cassql_wal::WalManager::open(path.join("caswal.log"))?;
    validate_checkpoint_wal(&wal)
}

fn validate_checkpoint_wal(wal: &cassql_wal::WalManager) -> CasResult<()> {
    let scan = wal.read_all_with_stats()?;
    if scan.corrupted_tail_count != 0 || scan.valid_bytes_len != wal.len_bytes()
        || !scan.records.last().is_some_and(|rec| rec.txn_id == 0 && matches!(rec.rtype, cassql_wal::WalRecordType::Checkpoint))
        || !cassql_wal::RecoveryEngine::analyze_and_plan(&scan.records).uncommitted_txns.is_empty()
    {
        return Err(unclean());
    }
    Ok(())
}

pub(super) async fn run(cli: &super::Cli, cfg: &ServerConfig, data_dir: &DataDirectory) -> CasResult<()> {
    let password = std::env::var(cassql_auth::ENV_SA_PASSWORD).ok();
    run_until_shutdown(cli, cfg, data_dir, password.as_deref(), || async {
        Ok(cassql_platform::wait_for_shutdown_signal().await?)
    }).await
}

pub(super) fn ensure_sharding_available(cluster: &cassql_core::ClusterConfig) -> CasResult<()> {
    if let Some(config) = &cluster.sharding {
        cluster.validate()?;
        if config.transport.is_none() || config.groups.is_empty() || cluster.replacement_transport.is_none() || cluster.replacement_learner
            || cluster.routing.is_some() || cluster.gateway_rw_listen.is_some() || cluster.gateway_ro_listen.is_some()
        {
            return Err(CasError::Invalid("Sharding ainda indisponível para esta configuração: use dois grupos, transporte mTLS e entrada direta no coordenador".into()));
        }
    }
    Ok(())
}

fn prepare_sharding(cfg: &cassql_core::ClusterConfig) -> CasResult<Option<(Arc<Sharding>, SocketAddr)>> {
    let Some(sharding) = &cfg.sharding else { return Ok(None); };
    let transport = sharding.transport.as_ref().ok_or_else(unsupported)?;
    let mut groups = BTreeMap::<u64, Vec<ShardPeerId>>::new();
    let mut peers = BTreeMap::new();
    let mut listen = None;
    let local = ShardPeerId { group: sharding.group_id, node: cfg.node_id };
    for peer in &transport.peers {
        let id = ShardPeerId { group: peer.group_id, node: peer.node_id };
        groups.entry(id.group).or_default().push(id);
        peers.insert(id, (peer.address, peer.server_name.clone(), peer.cert_file.clone()));
        if id == local { listen = Some(peer.address); }
    }
    let listen = listen.ok_or_else(unsupported)?;
    let channel = ShardTransport::from_files(local, &transport.ca_file, &transport.cert_file, &transport.key_file, peers)?;
    Ok(Some((Arc::new(Sharding { group: local.group, coordinator: transport.coordinator_group, nodes: groups,
        transport: channel, sessions: Default::default(), coordinator_gate: Default::default() }), listen)))
}

async fn run_until_shutdown<F: Future<Output = CasResult<ShutdownSignal>>>(
    cli: &super::Cli, cfg: &ServerConfig, data_dir: &DataDirectory,
    bootstrap_password: Option<&str>, mut stop_requested: impl FnMut() -> F,
) -> CasResult<()> {
    let cluster = &cfg.cluster;
    ensure_sharding_available(cluster)?;
    cluster.validate()?;
    let sharding = prepare_sharding(cluster)?;
    let shard_group = sharding.as_ref().map(|(shards, _)| shards.group);
    if cli.bootstrap_raft && cluster.replacement_learner {
        return Err(CasError::Invalid("Aprendiz de reposição não pode usar --bootstrap-raft".into()));
    }
    if cli.no_auth || cli.sa_password.is_some() {
        return Err(CasError::Invalid("Raft não aceita --no-auth nem --sa-password; configure CASSQL_SA_PASSWORD no bootstrap".into()));
    }
    if !(1..=16_000).contains(&cfg.max_connections) {
        return Err(CasError::Invalid("Raft exige de 1 a 16000 conexões por listener TDS".into()));
    }
    let ip = cfg.listen_addr.trim_matches(['[', ']']).parse::<IpAddr>()
        .map_err(|_| CasError::Invalid("listen_addr Raft deve ser um endereço IP".into()))?;
    let local = SocketAddr::new(ip, cfg.port);
    let listen = address(&cluster.raft_listen, "cluster.raft_listen")?;
    if cluster.replacement_learner && (listen.ip().is_unspecified() || local.ip().is_unspecified()) {
        return Err(CasError::Invalid("Aprendiz exige endereços Raft e TDS concretos".into()));
    }
    let mut addresses = HashSet::new();
    let mut rw = BTreeMap::new();
    let mut ro = BTreeMap::new();
    let mut peers = Vec::new();
    let mut topology = BTreeMap::new();
    for peer in &cluster.peers {
        let raft = address(&peer.raft_addr, "cluster.peers.raft_addr")?;
        let tds = address(&peer.tds_addr, "cluster.peers.tds_addr")?;
        let tds_ro = read_only_address(tds)?;
        if peer.id == cluster.node_id && (listen.port() != raft.port() || listen.is_ipv4() != raft.is_ipv4()
            || (!listen.ip().is_unspecified() && listen.ip() != raft.ip()))
        {
            return Err(CasError::Invalid("raft_listen deve corresponder ao raft_addr anunciado pelo nó".into()));
        }
        if [raft, tds, tds_ro].into_iter().any(|addr| addr.ip().to_canonical().is_unspecified() || !addresses.insert(addr)) {
            return Err(CasError::Invalid("endereços anunciados Raft/TDS/ro devem ser concretos e distintos".into()));
        }
        peers.push(PeerAddr { id: peer.id, raft_addr: raft.to_string() });
        topology.insert(peer.id, (raft, tds));
        rw.insert(peer.id, tds);
        ro.insert(peer.id, tds_ro);
    }
    let gw_rw = cluster.gateway_rw_listen.as_deref().map(|s| address(s, "cluster.gateway_rw_listen")).transpose()?;
    let gw_ro = cluster.gateway_ro_listen.as_deref().map(|s| address(s, "cluster.gateway_ro_listen")).transpose()?;
    let (routing_rw, routing_ro) = if let Some(routing) = &cluster.routing {
        if cli.tls_cert.is_none() || cli.tls_key.is_none() {
            return Err(CasError::Invalid("Listeners de Routing exigem certificado e chave TLS".into()));
        }
        if cluster.replacement_learner && !routing.server_names.contains_key(&cluster.node_id) {
            return Err(CasError::Invalid("Routing exige nome DNS do destino local após promoção".into()));
        }
        (routing.rw_listen.as_deref().map(|s| address(s, "cluster.routing.rw_listen")).transpose()?,
            routing.ro_listen.as_deref().map(|s| address(s, "cluster.routing.ro_listen")).transpose()?)
    } else { (None, None) };
    if cli.tls_cert.is_some() != cli.tls_key.is_some() {
        return Err(CasError::Invalid("TLS Raft exige --tls-cert e --tls-key juntos".into()));
    }
    if sharding.is_some() && cli.tls_cert.is_none() {
        return Err(CasError::Invalid("Sharding exige certificado TLS no listener SQL".into()));
    }
    validate_tls_topology(ip, [gw_rw, gw_ro], &rw, cli.tls_cert.is_some())?;
    if rw.get(&cluster.node_id).is_some_and(|announced| local.port() != announced.port()
        || (!local.ip().is_unspecified() && local.ip() != announced.ip())
        || local.is_ipv4() != announced.is_ipv4())
    {
        return Err(CasError::Invalid("listen_addr/port devem corresponder ao tds_addr anunciado pelo nó".into()));
    }
    if cluster.replacement_learner && [listen, local, read_only_address(local)?].into_iter().any(|addr| !addresses.insert(addr)) {
        return Err(CasError::Invalid("Listeners do aprendiz devem ser distintos e não podem reutilizar os endpoints iniciais".into()));
    }
    if [routing_rw, routing_ro].into_iter().flatten().any(|addr| addresses.iter().any(|other| other.port() == addr.port())) {
        return Err(CasError::Invalid("Portas de Routing não podem coincidir com os endpoints diretos".into()));
    }
    if [gw_rw, gw_ro, routing_rw, routing_ro].into_iter().flatten().any(|addr| !addresses.insert(addr))
    {
        return Err(CasError::Invalid("portas do gateway devem ser distintas dos endereços anunciados".into()));
    }
    let secret = if let Some(path) = &cluster.secret_file {
        std::fs::read(path)?
    } else {
        std::env::var("CASSQL_CLUSTER_SECRET").unwrap_or_default().into_bytes()
    };
    if secret.len() < 32 || secret.iter().all(u8::is_ascii_whitespace) {
        return Err(CasError::Invalid("configure segredo Raft aleatório com pelo menos 32 bytes".into()));
    }
    let peer_tls = cluster.replacement_transport.as_ref().map(|tls| PeerTls::from_files(
        &tls.ca_file, &tls.cert_file, &tls.key_file,
        tls.peers.iter().map(|(&id, peer)| (id, (peer.server_name.clone(), peer.cert_file.clone()))).collect(),
    ).map(|tls| tls.with_replacement_voters(cluster.replacement_voters.clone()))).transpose()?;
    let shards = cluster.sharding.as_ref().and_then(|cfg| cfg.transport.as_ref().map(|channel| {
        let mut endpoints: BTreeMap<u64, BTreeMap<u64, SocketAddr>> = BTreeMap::new();
        for peer in &channel.peers {
            endpoints.entry(peer.group_id).or_default().insert(peer.node_id, peer.address);
        }
        ShardDirectoryIdentity { group: cfg.group_id, coordinator: channel.coordinator_group, endpoints }
    }));
    let identity = Identity { node_id: cluster.node_id, peers: topology, shards };
    if let Some(source) = &cli.convert_from {
        if sharding.is_some() || cluster.replacement_learner {
            return Err(CasError::Invalid("--convert-from não vale para sharding nem para aprendiz de reposição.".into()));
        }
        let options = ClusterOptions { node_id: cluster.node_id, listen: listen.to_string(), peers, dir: data_dir.path.join("raft"), secret,
            heartbeat_ms: 150, election_min_ms: 650, election_max_ms: 1300 };
        return convert_standalone(source, data_dir, cfg.buffer_pool_pages, identity, options, peer_tls.is_some());
    }
    let mut directory = if cluster.replacement_learner {
        NodeDirectory::open_member(data_dir, identity, bootstrap_password, false, true)?
    } else {
        NodeDirectory::open(data_dir, identity, bootstrap_password, cli.bootstrap_raft)?
    };
    let raft_dir = directory.path.join("raft");
    let tds = cassql_net::TdsServerConfig { listen_addr: ip.to_string(), ..super::build_tds_config(cli, cfg) };
    let write = TdsServer::prepare_cluster(tds.clone()).await?;
    let read = TdsServer::prepare_cluster(cassql_net::TdsServerConfig { port: read_only_address(local)?.port(), ..tds.clone() }).await?;
    let route_node = Arc::new(OnceLock::new());
    let mut routing_listeners = Vec::new();
    for (address, read_only) in [(routing_rw, false), (routing_ro, true)] {
        if let Some(address) = address {
            let config = cassql_net::TdsServerConfig { listen_addr: address.ip().to_string(), port: address.port(), ..tds.clone() };
            routing_listeners.push((TdsServer::prepare_cluster(config).await?, read_only));
        }
    }
    let routing = if let Some(config) = &cluster.routing {
        Some(Arc::new(Routing {
            write: Targets { node: route_node.clone(), initial: rw.clone(), read_only: false },
            read: Targets { node: route_node.clone(), initial: ro.clone(), read_only: true },
            names: config.server_names.clone(),
            tls: routing_tls_config(&config.ca_file)?,
            verified: Mutex::default(),
        }))
    } else { None };
    let ha_endpoints = rw.clone();
    let listener_targets = Arc::new(Targets { node: route_node.clone(), initial: rw.clone(), read_only: false });
    let mut gateways = Vec::new();
    for (listen, kind, nodes) in [(gw_rw, GatewayKind::ReadWrite, rw), (gw_ro, GatewayKind::ReadOnly, ro)] {
        if let Some(listen) = listen {
            let targets = Arc::new(Targets { node: route_node.clone(), initial: nodes, read_only: kind == GatewayKind::ReadOnly });
            let (gateway, _) = Gateway::bind(&listen.to_string(), kind, targets, cfg.max_connections).await?;
            gateways.push(gateway);
        }
    }
    if matches!(directory.startup, Startup::Clean | Startup::Recover) && !cluster.replacement_learner {
        ClusterNode::verify_group_reopen(raft_dir.clone(), cluster.node_id, secret.clone(), shard_group).await?;
    }
    super::init_logging(&cfg.log_dir)?;
    if cfg.listen_local_ips {
        tracing::warn!("listen_local_ips ignorado: só existe no servidor comum, sem cluster");
    }
    let raft_listener = tokio::net::TcpListener::bind(listen).await?;
    let shard_listener = if let Some((_, address)) = &sharding {
        Some(tokio::net::TcpListener::bind(address).await?)
    } else { None };
    directory.require_peer_tls(peer_tls.is_some())?;
    clean_node_capture_sources(directory.path)?;
    directory.activate(bootstrap_password)?;
    // O PT-02 valida log, voto e marcador de aplicação antes de chamar o aplicador.
    let machine = Arc::new(Machine { shard_group, clr: Some((cfg.clr.clone(), cfg.log_dir.clone())),
        ..Machine::for_raft(directory.path.to_path_buf(), cfg.buffer_pool_pages) });
    let options = ClusterOptions {
        node_id: cluster.node_id, listen: listen.to_string(), peers, dir: raft_dir, secret,
        heartbeat_ms: 150, election_min_ms: 650, election_max_ms: 1300,
    };
    let node = Arc::new(if let Some(tls) = peer_tls {
        ClusterNode::start_with_peer_tls(options, machine.clone(), raft_listener, tls, directory.startup == Startup::Recover, cluster.replacement_learner).await?
    } else if directory.startup == Startup::Recover {
        ClusterNode::recover_with_listener(options, machine.clone(), raft_listener).await?
    } else {
        ClusterNode::start_with_listener(options, machine.clone(), raft_listener).await?
    });
    let _ = route_node.set(Arc::downgrade(&node));
    machine.ha_status_source.get_or_init(|| ha_status_source(&node, ha_endpoints));

    let (stop, rx) = watch::channel(false);
    let mut tasks = JoinSet::new();
    // O primeiro tick roda na abertura, sem atrasar o TDS ou esperar quórum.
    let generation_cleanup = machine.clone();
    let mut generations_stop = rx.clone();
    tasks.spawn(async move {
        let mut generations = tokio::time::interval(Duration::from_secs(30));
        generations.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = async { let _ = generations_stop.wait_for(|stop| *stop).await; } => return Ok(()),
                _ = generations.tick() => {},
                _ = generation_cleanup.generations.ready.notified() => {},
            }
            let machine = generation_cleanup.clone();
            if let Err(error) = tokio::task::spawn_blocking(move || {
                machine.generations.retry(&machine.data_dir, machine.clr.as_ref().map(|(_, logs)| logs.as_path()));
            }).await {
                tracing::warn!(%error, "Limpeza das gerações SQL Raft interrompida");
            }
        }
    });
    let backend = Arc::new(Backend { node: node.clone(), machine: machine.clone(), routing: None,
        sharding: sharding.as_ref().map(|(shards, _)| shards.clone()) });
    if backend.sharding.is_none() { backend.serve_group_requests(); }
    let result = async {
        let mut raft_lifetime = node.leader_watch();
        if directory.startup == Startup::Recover || cluster.replacement_transport.is_some() || directory.marker.bootstrap_v4 {
            loop {
                tokio::select! {
                    stopped = stop_requested() => {
                        stopped?;
                        return Err(CasError::Storage("Recuperação interrompida antes da confirmação de quórum".into()));
                    }
                    _ = async { while raft_lifetime.changed().await.is_ok() {} } => return Err(unclean()),
                    ready = async {
                        node.wait_for_recovery(Duration::from_secs(20)).await?;
                        if !node.is_voter(cluster.node_id) {
                            tokio::time::sleep(Duration::from_secs(1)).await;
                            return Err(CasError::Storage("Raft aguarda a promoção do aprendiz".into()));
                        }
                        if directory.marker.bootstrap_v4 && !node.sql_v4_enabled() {
                            if node.is_leader() { node.bootstrap_sql_v4(PROPOSE_TIMEOUT).await?; }
                            if !node.sql_v4_enabled() {
                                tokio::time::sleep(Duration::from_millis(200)).await;
                                return Err(CasError::Storage("Raft aguarda o formato inicial SQL V4".into()));
                            }
                        }
                        if node.sql_v4_enabled() {
                            if let Err(error) = node.require_sql_v4_image() {
                                tokio::time::sleep(Duration::from_millis(200)).await;
                                return Err(error);
                            }
                        }
                        Ok(())
                    } => {
                        match ready {
                            Ok(()) => break,
                            Err(error) => tracing::warn!(%error, "Raft ainda aguarda quórum para liberar o TDS"),
                        }
                    }
                }
            }
        }
        if cluster.replacement_learner {
            let replacement = node.replacements()?.into_iter().find(|intent| intent.new_id == cluster.node_id)
                .ok_or_else(|| CasError::Storage("Promoção sem pedido de substituição aplicado".into()))?;
            if replacement.raft_addr != listen || replacement.tds_addr != local {
                return Err(CasError::Invalid("Listeners divergem do pedido de substituição confirmado".into()));
            }
        }
        machine.engine()?;
        if let Some(listener) = shard_listener {
            let transport = backend.sharding.as_ref().unwrap().transport.clone();
            let handler = backend.clone();
            let stop = rx.clone();
            tasks.spawn(async move {
                transport.serve(listener, stop, move |source, frame| {
                    let handler = handler.clone();
                    async move {
                        let request = serde_json::from_slice(&frame).map_err(std::io::Error::other)?;
                        let response = handler.handle_shard(source, request).await.unwrap_or_else(|error| ShardResponse::error(&error));
                        serde_json::to_vec(&response).map_err(std::io::Error::other)
                    }
                }).await?;
                Ok(())
            });
        }
        for gateway in gateways {
            tasks.spawn(gateway.run_until_shutdown(rx.clone()));
        }
        if backend.sharding.is_none() {
            tasks.spawn(availability::serve_listener(machine.clone(), listener_targets, cfg.max_connections, rx.clone()));
        }
        for (listener, read_only) in [(write, false), (read, true)] {
            let engine = machine.clone();
            let connections = machine.tds.clone();
            let tds = ClusterTds { sql: backend.clone(), read_only };
            let stop = rx.clone();
            tasks.spawn(listener.run_cluster(tds, connections, move || engine.connection_engine(), stop));
        }
        if let Some(routing) = routing {
            let router = Arc::new(Backend { node: node.clone(), machine: machine.clone(), routing: Some(routing), sharding: None });
            for (listener, read_only) in routing_listeners {
                let engine = machine.clone();
                let connections = machine.tds.clone();
                let tds = ClusterTds { sql: router.clone(), read_only };
                let stop = rx.clone();
                tasks.spawn(listener.run_cluster(tds, connections, move || engine.connection_engine(), stop));
            }
        }
        let cleanup = backend.clone();
        let mut cleanup_stop = rx.clone();
        tasks.spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_millis(200));
            let mut last_cleanup = tokio::time::Instant::now() - Duration::from_secs(1);
            loop {
                tokio::select! {
                    _ = async { let _ = cleanup_stop.wait_for(|stop| *stop).await; } => return Ok(()),
                    _ = interval.tick() => {
                        if cleanup.node.sql_v4_enabled() && cleanup.machine.v4_leader.image_window_ready() {
                            let _ = cleanup.node.request_snapshot().await;
                        }
                        if last_cleanup.elapsed() < Duration::from_secs(1) { continue; }
                        last_cleanup = tokio::time::Instant::now();
                        cleanup.cancel_abandoned().await;
                        let machine = cleanup.machine.clone();
                        let epoch = cleanup.node.leader_epoch();
                        tokio::task::spawn_blocking(move || machine.v4_leader.sweep(epoch)).await.map_err(|_| unclean())??;
                        if let Err(error) = cleanup.recover_shard_transactions().await {
                            tracing::debug!(%error, "Transação distribuída aguarda retomada");
                        }
                    },
                }
            }
        });
        let agent = backend.clone();
        let mut agent_stop = rx.clone();
        tasks.spawn(async move {
            let mut interval = tokio::time::interval(super::AGENT_TICK_INTERVAL);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    _ = async { let _ = agent_stop.wait_for(|stop| *stop).await; } => return Ok(()),
                    _ = interval.tick() => {
                        if agent.sharding.is_none() {
                            agent.run_agent_tick().await?;
                        }
                    },
                }
            }
        });
        if backend.sharding.is_none() {
            let broker = backend.clone();
            let mut broker_stop = rx;
            tasks.spawn(async move {
                let mut interval = tokio::time::interval(Duration::from_secs(1));
                interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                loop {
                    let mut wake = broker.machine.engine().ok().map(|engine| cassql_exec::broker::subscribe_activation(&engine));
                    let count = Backend::broker_round_result(broker.run_broker_tick().await);
                    if *broker_stop.borrow() { return Ok(()); }
                    if count == 32 { tokio::task::yield_now().await; continue; }
                    tokio::select! {
                        _ = broker_stop.wait_for(|stop| *stop) => return Ok(()),
                        _ = interval.tick() => {},
                        _ = async { if let Some(wake) = &mut wake { let _ = wake.changed().await; } else { std::future::pending().await } } => {},
                    }
                }
            });
        }
        tracing::info!(node_id = cluster.node_id, address = %local, "casSQL Raft pronto para aceitar conexões TDS");
        cassql_platform::notify_service_ready();
        loop {
            let signal = tokio::select! {
                biased;
                _ = async { while raft_lifetime.changed().await.is_ok() {} } => {
                    return Err(CasError::Storage("Raft encerrou antes do pedido de shutdown".into()));
                },
                signal = stop_requested() => signal?,
                task = tasks.join_next() => return match task {
                    Some(Ok(Err(err))) => Err(err),
                    _ => Err(CasError::Storage("listener Raft encerrou antes do shutdown".into())),
                },
            };
            match backend.prepare_shutdown(SHUTDOWN_TRANSACTION_WAIT).await {
                Ok(admission) => break Ok(admission),
                Err(error) if cfg!(windows) && signal == ShutdownSignal::Terminate => {
                    // O SCM já confirmou STOP_PENDING; a API atual não permite recusar o STOP.
                    break Err(error);
                }
                Err(error) => tracing::warn!(%error, "Parada Raft recusada: drenagem não confirmada; nó continua operacional"),
            }
        }
    }.await;
    stop.send_replace(true);
    let mut drained = Ok(());
    while let Some(task) = tasks.join_next().await {
        match task {
            Ok(Ok(())) => {},
            Ok(Err(error)) => drained = Err(error),
            Err(_) => drained = Err(unclean()),
        }
    }
    let sealed = !matches!(&result, Ok((_, None)));
    let (result, guards) = match result {
        Ok(guards) => (Ok(()), Some(guards)),
        Err(error) => (Err(error), None),
    };
    drop(backend);
    let node = Arc::try_unwrap(node).map_err(|_| CasError::Storage("nó Raft ainda em uso no shutdown".into()))?;
    let shutdown = node.shutdown().await;
    drop(guards);
    result.and(drained).and(shutdown)?;
    if !sealed {
        tracing::warn!("Nó Raft parado sem a maioria e sem selo; a próxima abertura fará a recuperação, como depois de uma queda");
        return Ok(());
    }
    let machine = Arc::try_unwrap(machine).map_err(|_| unclean())?;
    checkpoint_clean(&machine)?;
    drop(machine);
    directory.mark_clean()
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) fn conversion_fixture(root: &Path, password: &str, statements: &[&str]) {
        let directory = DataDirectory::lock(root).unwrap();
        cassql_auth::AuthManager::open_with_sa_password(root, Some(password)).unwrap();
        let engine = Engine::open(root.to_owned()).unwrap();
        let mut session = engine.new_session();
        // Sem o comando na mensagem: ele pode trazer senha.
        for (position, sql) in statements.iter().enumerate() {
            if let Err(error) = engine.execute_in_session_strict(&mut session, sql) { panic!("Falha ao preparar a origem, comando {position}: {error}"); }
        }
        super::super::flush_engine_on_shutdown(&engine).unwrap();
        drop((engine, directory));
    }

    fn conversion_hash(root: &Path) -> BTreeMap<PathBuf, [u8; 32]> {
        let mut pending = vec![root.to_owned()];
        let mut files = BTreeMap::new();
        while let Some(path) = pending.pop() {
            for entry in fs::read_dir(path).unwrap() {
                let entry = entry.unwrap();
                let path = entry.path();
                // A trava aberta não pode ser lida no Windows, e não faz parte dos dados.
                if entry.file_name() == DIRECTORY_LOCK { continue; }
                if entry.file_type().unwrap().is_dir() { pending.push(path); }
                else { files.insert(path.strip_prefix(root).unwrap().to_owned(), cassql_core::sha256(&fs::read(path).unwrap())); }
            }
        }
        files
    }

    #[test]
    fn conferencia_lista_impedimentos_sem_alterar_a_origem() {
        let root = std::env::temp_dir().join(format!("cassql_check_convert_{}", Uuid::new_v4()));
        let password = cassql_auth::generate_random_sa_password();
        let policy = format!("CREATE LOGIN politica WITH PASSWORD = '{password}', CHECK_POLICY = ON");
        conversion_fixture(&root, &password, &[
            "CREATE TABLE t (id INT, calculada AS id + 1)", "CREATE VIEW vw AS SELECT id FROM t",
            "CREATE PROCEDURE p AS CREATE TABLE dentro (id INT)", "CREATE PROCEDURE livre AS INSERT t(id) VALUES (1)",
            "CREATE PROCEDURE montada @sql NVARCHAR(100) AS EXEC(@sql)", "CREATE TRIGGER tg ON t AFTER INSERT AS SELECT 1",
            "CREATE TYPE lista AS TABLE (id INT)", "CREATE SEQUENCE seq AS INT START WITH 1",
            "CREATE DATABASE loja", "ALTER DATABASE loja SET QUERY_STORE = ON", "CREATE SCHEMA local",
            "EXEC sys.sp_addextendedproperty @name=N'propriedade_local', @value=N'não imprimir'",
            &policy,
        ]);
        let before = conversion_hash(&root);
        let mut source = ConversionSource::open(&root).unwrap();
        let probe = ConversionProbe(root.with_extension("conferencia"));
        create_conversion_dir(&probe.0).unwrap();
        source.copy(&probe.0).unwrap();
        let engine = inspect_conversion_copy(&probe.0, 16, &mut source.issues).unwrap();
        assert!(engine.is_some());
        let listed = source.issues.join("\n");
        for name in ["calculada", "Procedure master.dbo.p: definição permanente", "Procedure master.dbo.montada: SQL dinâmico", "Repositório de Consultas ligado",
            "Login politica", "Propriedade estendida master.propriedade_local"] {
            assert!(listed.contains(name), "{name}: {listed}");
        }
        for name in ["master.dbo.vw", "master.dbo.livre", "master.dbo.tg", "master.dbo.lista", "master.dbo.seq", "master.local"] {
            assert!(!listed.contains(name), "{name} já é aceito: {listed}");
        }
        assert!(!listed.contains(&password));
        assert!(!listed.contains("não imprimir"));
        assert_eq!(conversion_hash(&root), before);
        let error = check_standalone(&root, 16).unwrap_err();
        assert!(error.to_string().contains("em uso"));
        drop((engine, probe, source));
        assert!(check_standalone(&root, 16).unwrap_err().to_string().contains("impedimento"));
        assert_eq!(conversion_hash(&root), before);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn conversao_interrompida_bloqueia_abertura() {
        let root = std::env::temp_dir().join(format!("cassql_convert_pending_{}", Uuid::new_v4()));
        let directory = DataDirectory::lock(&root).unwrap();
        let identity = || Identity { node_id: 1, peers: BTreeMap::new(), shards: None };
        File::create_new(root.join(CONVERSION_PENDING)).unwrap().sync_all().unwrap();
        write_marker(&root, &Marker { identity: identity(), clean: Some(BTreeMap::new()), peer_tls_required: false, bootstrap_v4: false }).unwrap();
        let reopened = NodeDirectory::open(&directory, identity(), None, true);
        assert!(matches!(reopened, Err(error) if error.to_string().contains("Conversão Raft incompleta")));
        fs::remove_file(root.join(CONVERSION_PENDING)).unwrap();
        fs::create_dir(root.join(CONVERSION_STAGE)).unwrap();
        assert!(refuse_partial_conversion(&root).is_err());
        drop(directory);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn conferencia_detecta_wal_ativo_e_restauracao_pendente() {
        let root = std::env::temp_dir().join(format!("cassql_convert_wal_{}", Uuid::new_v4()));
        conversion_fixture(&root, &cassql_auth::generate_random_sa_password(), &["CREATE TABLE t(id INT NOT NULL)"]);
        {
            let mut wal = cassql_wal::WalManager::open(root.join("caswal.log")).unwrap();
            wal.append(42, cassql_wal::WalRecordType::Begin).unwrap();
            wal.flush().unwrap();
        }
        fs::write(root.join(cassql_catalog::PENDING_RESTORE), b"{}").unwrap();
        let before = conversion_hash(&root);
        let mut source = ConversionSource::open(&root).unwrap();
        let probe = ConversionProbe(root.with_extension("conferencia"));
        create_conversion_dir(&probe.0).unwrap();
        source.copy(&probe.0).unwrap();
        let engine = inspect_conversion_copy(&probe.0, 16, &mut source.issues).unwrap();
        assert!(source.issues.iter().any(|issue| issue.contains("restore.pending.json")));
        assert!(source.issues.iter().any(|issue| issue.contains("transação") || issue.contains("Transação")));
        assert_eq!(conversion_hash(&root), before);
        drop((engine, source, probe));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn conferencia_conta_linhas_e_chaves_acima_dos_limites_v3() {
        let root = std::env::temp_dir().join(format!("cassql_convert_sizes_{}", Uuid::new_v4()));
        conversion_fixture(&root, &cassql_auth::generate_random_sa_password(), &[
            "CREATE TABLE grandes (texto VARCHAR(MAX) NOT NULL)",
            "CREATE TABLE chaves (v VARCHAR(8000) NOT NULL UNIQUE)",
        ]);
        let engine = Engine::open(root.clone()).unwrap();
        let mut session = engine.new_session();
        for text in ["a".repeat(1800), "b".repeat(1801)] {
            engine.execute_in_session_strict(&mut session, &format!("INSERT chaves VALUES('{text}')")).unwrap();
        }
        let mut catalog = engine.catalog.lock().unwrap();
        let key = catalog.get_table_in_db("master", "dbo", "grandes").unwrap().storage_key.clone();
        let row = serde_json::to_vec(&[SqlValue::String("a".repeat(cassql_exec::MAX_RAFT_ROW_BYTES))]).unwrap();
        catalog.storage().insert_row(&key, row.clone()).unwrap();
        catalog.storage().insert_row(&key, row).unwrap();
        drop(catalog);
        {
            let mut catalog = engine.catalog.lock().unwrap();
            let mut nomes = catalog.create_table_in_db("master", "dbo", "nomes", vec![cassql_catalog::ColumnMeta::new("n", "nvarchar(128)", true, false)]).unwrap();
            for (tipo, aceito) in [("sys.sysname", true), ("apelido", false)] {
                nomes.columns[0].user_type = Some(tipo.into());
                let mut found = Vec::new();
                conversion_table_issues(&catalog, catalog.get_database("master").unwrap(), &nomes, "nomes", &mut found);
                assert_eq!(found.is_empty(), aceito, "{tipo}: {found:?}");
            }
        }
        let mut issues = Vec::new();
        conversion_issues(&engine, &BTreeMap::new(), &mut issues).unwrap();
        assert!(issues.iter().any(|issue| issue.contains("master.dbo.grandes: 2 linha(s) serializada(s) acima de 1 MiB")));
        assert!(issues.iter().any(|issue| issue.contains("master.dbo.chaves: 2 linha(s) com chave de índice acima de 1700 bytes")));
        drop(engine);
        fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn conversao_preserva_origem_e_semeia_os_tres_nos() {
        conversion_cluster(1).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "Exige cerca de 30 GiB livres e vários minutos para três nós, origem e gerações SQL."]
    async fn conversao_de_cinco_gib_em_tres_nos() {
        // As linhas são de 512 KiB, com JSON e LOBs no armazenamento; a imagem ultrapassa 5 GiB.
        conversion_cluster(10240).await;
    }

    async fn conversion_cluster(rows: usize) {
        let root = std::env::temp_dir().join(format!("cassql_convert_group_{}", Uuid::new_v4()));
        let source = root.join("origem");
        let password = cassql_auth::generate_random_sa_password();
        let reader_password = cassql_auth::generate_random_sa_password();
        let login = format!("CREATE LOGIN leitor WITH PASSWORD = '{reader_password}', CHECK_POLICY = OFF");
        conversion_fixture(&source, &password, &["CREATE TABLE lote (id INT NOT NULL, carga VARCHAR(MAX) NOT NULL)",
            &login, "CREATE USER leitor FOR LOGIN leitor", "GRANT SELECT ON dbo.lote TO leitor",
            "CREATE DATABASE vendas", "USE vendas", "CREATE TABLE cliente(id INT NOT NULL PRIMARY KEY)",
            "INSERT cliente VALUES(1)",
            "CREATE TABLE pedido(id DECIMAL(12,0) IDENTITY(10,1) PRIMARY KEY, cliente INT NOT NULL REFERENCES cliente(id), \
                codigo VARCHAR(30) NOT NULL UNIQUE, valor DECIMAL(12,2) NOT NULL DEFAULT ((0)), \
                taxa FLOAT NOT NULL, fator REAL NULL, criado DATE NOT NULL, entregue DATETIME2(3) NULL, \
                CONSTRAINT ck_valor CHECK (([valor]>=(0))))",
            "CREATE INDEX ix_data ON pedido(criado DESC) INCLUDE (valor, taxa)",
            "INSERT pedido(cliente,codigo,valor,taxa,criado) VALUES(1,'origem',15.00,1.25,'2026-01-01')",
            "CREATE TABLE diario(id INT NOT NULL PRIMARY KEY, texto VARCHAR(40) NOT NULL)", "CREATE TABLE auditoria(id INT NOT NULL, dobro INT NOT NULL)",
            "CREATE SEQUENCE numero AS INT START WITH 7", "CREATE SCHEMA apoio", "CREATE TYPE lista AS TABLE (id INT NOT NULL)",
            "CREATE SYNONYM registro FOR dbo.diario", "CREATE VIEW resumo AS SELECT id, texto FROM diario",
            "CREATE FUNCTION dobro(@n INT) RETURNS INT AS BEGIN RETURN @n * 2 END",
            "CREATE TRIGGER copia ON diario AFTER INSERT AS INSERT auditoria SELECT id, dbo.dobro(id) FROM inserted",
            "CREATE PROCEDURE apoio.gravar @texto VARCHAR(40) AS BEGIN INSERT registro VALUES(NEXT VALUE FOR dbo.numero, @texto); SELECT id FROM resumo ORDER BY id END",
            "EXEC apoio.gravar 'origem'"]);
        let engine = Engine::open(source.clone()).unwrap();
        {
            let mut catalog = engine.catalog.lock().unwrap();
            let key = catalog.get_table_in_db("master", "dbo", "lote").unwrap().storage_key.clone();
            let payload = SqlValue::String("a".repeat(if rows == 1 { 40 } else { 512 * 1024 }));
            for id in 0..i32::try_from(rows).unwrap() {
                let row = serde_json::to_vec(&[&SqlValue::I32(id), &payload]).unwrap();
                catalog.storage().insert_row(&key, row).unwrap();
            }
        }
        super::super::flush_engine_on_shutdown(&engine).unwrap();
        drop(engine);
        let before = (rows == 1).then(|| conversion_hash(&source));
        let (port, listeners) = (17600..=17645u16).find_map(|port| {
            let listeners = (port..port + 3).map(|n| std::net::TcpListener::bind(("127.0.0.1", n))).collect::<Result<Vec<_>, _>>().ok()?;
            Some((port, listeners))
        }).expect("três portas 176xx livres");
        let topology: BTreeMap<_, _> = (1..=3u16).map(|id| (u64::from(id), (SocketAddr::from(([127, 0, 0, 1], port + id - 1)),
            SocketAddr::from(([127, 0, 0, 1], 17700 + id * 3))))).collect();
        let peers: Vec<_> = topology.iter().map(|(&id, (raft, _))| PeerAddr { id, raft_addr: raft.to_string() }).collect();
        let secret = DetSeed::fresh().seed.to_vec();
        let options = |id| ClusterOptions { node_id: id, listen: topology[&id].0.to_string(), peers: peers.clone(),
            dir: root.join(id.to_string()).join("raft"), secret: secret.clone(), heartbeat_ms: 150, election_min_ms: 650, election_max_ms: 1300 };
        let first = root.join("1");
        check_conversion_paths(&source, &first).unwrap();
        let lock = DataDirectory::lock(&first).unwrap();
        let identity = || Identity { node_id: 1, peers: topology.clone(), shards: None };
        convert_standalone(&source, &lock, 16, identity(), options(1), false).unwrap();
        assert!(matches!(NodeDirectory::open(&lock, identity(), None, false).unwrap().startup, Startup::Clean));
        if let Some(before) = before { assert_eq!(conversion_hash(&source), before); }
        let mut running = Vec::new();
        for (i, listener) in listeners.into_iter().enumerate() {
            let id = i as u64 + 1;
            let opts = options(id);
            let path = opts.dir.parent().unwrap().to_owned();
            if i > 0 {
                cassql_auth::AuthManager::open_with_sa_password(&path, Some(&cassql_auth::generate_random_sa_password())).unwrap();
            }
            let machine = Arc::new(Machine::for_raft(path, 16));
            listener.set_nonblocking(true).unwrap();
            let node = ClusterNode::start_with_listener(opts, machine.clone(), tokio::net::TcpListener::from_std(listener).unwrap()).await.unwrap();
            running.push(Some(Backend { node: Arc::new(node), machine, routing: None, sharding: None }));
        }
        let limit = Duration::from_secs(if rows == 1 { 60 } else { 3600 });
        for backend in running.iter().flatten() {
            backend.node.wait_for_recovery(limit).await.unwrap();
            assert!(backend.machine.sql_v3_enabled());
            let engine = backend.machine.engine().unwrap();
            assert!(engine.auth.authenticate_cluster("sa", &password).is_ok());
            assert!(engine.auth.authenticate_cluster("leitor", &reader_password).is_ok());
            assert!(engine.auth.check_permission("leitor", "master", Some("dbo.lote"), cassql_auth::Permission::Select).is_ok());
            assert!(engine.auth.check_permission("leitor", "master", Some("dbo.lote"), cassql_auth::Permission::Insert).is_err());
            let catalog = engine.catalog.lock().unwrap();
            let table = catalog.get_table_in_db("master", "dbo", "lote").unwrap();
            let mut count = 0;
            catalog.storage_ref().for_each_row(&table.storage_key, |_, row| {
                let values: Vec<SqlValue> = serde_json::from_slice(row)?;
                assert!(matches!(&values[1], SqlValue::String(payload) if payload.len() == if rows == 1 { 40 } else { 512 * 1024 }));
                count += 1;
                Ok(())
            }).unwrap();
            assert_eq!(count, rows);
        }
        if rows == 1 {
            use super::cluster_resources_tests::{leader, run, session};
            let elected = leader(&running).await;
            let writer = running[elected].as_ref().unwrap();
            let life = Arc::new(Uuid::new_v4());
            let mut client = session(writer, "vendas");
            run(writer, &life, &mut client, "INSERT pedido(cliente,codigo,taxa,criado) VALUES(1,'novo',1.5,'2026-02-01')").await;
            assert_eq!(run(writer, &life, &mut client, "SELECT SCOPE_IDENTITY()").await.typed_rows[0][0].to_i64().unwrap(), 11);
            run(writer, &life, &mut client, "UPDATE pedido SET valor=12.50 WHERE codigo='novo'").await;
            run(writer, &life, &mut client, "DELETE FROM pedido WHERE codigo='origem'").await;
            let failure = writer.batch(&life, &mut client, "INSERT pedido(cliente,codigo,taxa,criado) VALUES(99,'fk',1.0,'2026-02-01')".into(), false).await;
            assert!(matches!(failure, Err(CasError::Sql { number: 547, .. })));
            super::cluster_tables_tests::compare_v4(&running, elected, "vendas").await;
            let engine = writer.machine.engine().unwrap();
            assert_eq!(engine.catalog.lock().unwrap().get_table_in_db("vendas", "dbo", "pedido").unwrap().indexes.len(), 3);
            assert_eq!(run(writer, &life, &mut client, "SELECT codigo FROM pedido").await.typed_rows, vec![vec![SqlValue::String("novo".into())]]);
            assert!(writer.node.sql_v4_enabled());
            let recorded = writer.execute_v4(&life, &mut client, "EXEC apoio.gravar 'convertido'".into()).await.unwrap();
            assert_eq!(recorded.typed_rows, vec![vec![SqlValue::I32(7)], vec![SqlValue::I32(8)]]);
            let audited = writer.execute_v4(&life, &mut client, "SELECT dobro FROM auditoria ORDER BY id".into()).await.unwrap();
            assert_eq!(audited.typed_rows, vec![vec![SqlValue::I32(14)], vec![SqlValue::I32(16)]]);
            super::cluster_tables_tests::compare_v4(&running, elected, "vendas").await;
        }
        for backend in running.into_iter().flatten() { super::cluster_resources_tests::stop(backend).await; }
        drop(lock);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn grava_durante_captura_e_imagem_conserva_a_fronteira() {
        let root = std::env::temp_dir().join(format!("cassql_snapshot_cow_{}", Uuid::new_v4()));
        let source = root.join("origem");
        let target = root.join("seguidor");
        fs::create_dir_all(&target).unwrap();
        cassql_auth::AuthManager::open_with_sa_password(&source, Some(&cassql_auth::generate_random_sa_password())).unwrap();
        let machine = Machine::for_raft(source, 16);
        let engine = machine.engine().unwrap();
        let principal = engine.auth.get_login("sa").unwrap().principal_id;
        let apply = |index, sql: &str| {
            assert!(machine.gate.try_lock().is_ok(), "gravação não deve aguardar a captura");
            let command = Command { id: Uuid::new_v4(), login: "sa".into(), principal_id: Some(principal), sql: sql.into(),
                seed: DetSeed::fresh(), rpc: None, txn: None, agent: None, shard: None };
            machine.apply_command(index, LeaderEpoch { term: 1, node_id: 1 }, Some((&command, None)));
        };
        apply(1, "CREATE TABLE amostra (id INT NOT NULL)");
        apply(2, "INSERT amostra VALUES (1)");
        let SnapshotCapture::Background(write) = machine.begin_snapshot().unwrap() else { panic!("imagem da fronteira indisponível"); };
        let image_path = root.join("imagem");
        struct DuringCapture<'a> { image: File, apply: Option<Box<dyn FnOnce() + 'a>> }
        impl Write for DuringCapture<'_> {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                if let Some(apply) = self.apply.take() { apply(); }
                self.image.write(bytes)
            }
            fn flush(&mut self) -> std::io::Result<()> { self.image.flush() }
        }
        write(&mut DuringCapture { image: File::create(&image_path).unwrap(), apply: Some(Box::new(|| {
            apply(3, "CREATE TABLE posterior (id INT NOT NULL)");
            let password = cassql_auth::generate_random_sa_password();
            apply(4, &format!("CREATE LOGIN posterior WITH PASSWORD = '{password}', CHECK_POLICY = OFF"));
            apply(5, "INSERT amostra VALUES (2)");
            apply(6, "INSERT posterior VALUES (3)");
        })) }).unwrap();
        let staged = stage_checkpoint(&target, 16, File::open(image_path).unwrap(), None).unwrap();
        let recovered = staged.engine.as_ref().unwrap();
        let run = |engine: &Engine, sql| engine.execute_in_session_strict(&mut SessionState::default(), sql).unwrap().typed_rows;
        let rows = run(recovered, "SELECT id FROM amostra ORDER BY id");
        assert_eq!(rows, vec![vec![SqlValue::I32(1)]]);
        assert!(recovered.auth.get_login("posterior").is_none());
        assert!(recovered.catalog.lock().unwrap().get_table_in_db("master", "dbo", "posterior").is_none());
        assert!(engine.auth.get_login("posterior").is_some());
        assert_eq!(run(&engine, "SELECT id FROM amostra ORDER BY id"), vec![vec![SqlValue::I32(1)], vec![SqlValue::I32(2)]]);
        assert_eq!(run(&engine, "SELECT id FROM posterior"), vec![vec![SqlValue::I32(3)]]);
        drop((staged, engine, machine));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn abertura_limpa_apenas_restos_de_captura_com_nome_exato() {
        let root = std::env::temp_dir().join(format!("cassql_snapshot_leftovers_{}", Uuid::new_v4()));
        let generation = root.join(format!("engine-{}", Uuid::new_v4()));
        let capture = generation.join(format!("{CAPTURE_METADATA_PREFIX}{}", Uuid::new_v4()));
        fs::create_dir_all(&capture).unwrap();
        let original = generation.join("catalog.json");
        fs::write(&original, b"catalogo original").unwrap();
        fs::copy(&original, capture.join("catalog.json")).unwrap();
        let pages = generation.join(format!("snapshot-pages-{}.tmp", Uuid::new_v4()));
        File::create(&pages).unwrap();
        let unrelated = generation.join("snapshot-pages-preservar.tmp");
        File::create(&unrelated).unwrap();
        clean_node_capture_sources(&root).unwrap();
        assert!(!capture.exists());
        assert!(!pages.exists());
        assert!(unrelated.exists());
        assert_eq!(fs::read(original).unwrap(), b"catalogo original");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn participante_nao_repete_escrita_confirmada_e_reserva_ate_release() {
        let root = std::env::temp_dir().join(format!("cassql_participante_{}", Uuid::new_v4()));
        let password = cassql_auth::generate_random_sa_password();
        cassql_auth::AuthManager::open_with_sa_password(&root, Some(&password)).unwrap();
        let machine = Machine { shard_group: Some(2), ..Machine::for_raft(root.clone(), 16) };
        let seed = DetSeed::fresh();
        machine.apply_shard_command(&ShardCommand::CreateTable("CREATE TABLE t(id INT PRIMARY KEY, v INT NOT NULL)".into()), seed).unwrap();
        machine.apply_shard_command(&ShardCommand::Map(ShardMapRequest { table: "t".into(), map: TablePartitionMap {
            version: 1, key_column: "id".into(), ranges: vec![cassql_catalog::PartitionRange {
                start: i32::MIN.into(), end: i64::from(i32::MAX) + 1, group_id: 2,
            }],
        } }), seed).unwrap();
        let engine = machine.engine().unwrap();
        let id = Uuid::new_v4();
        let (mut map, mut columns) = {
            let catalog = engine.catalog.lock().unwrap();
            let table = catalog.get_table_in_db("master", "dbo", "t").unwrap();
            (*table.partition_map.clone().unwrap(), table.columns.clone())
        };
        map.key_column.make_ascii_uppercase();
        columns[0].name.make_ascii_uppercase();
        let request = ShardSqlRequest { id: Uuid::new_v4(), group: 2, table: "t".into(), map, columns, key: 9,
            login: "sa".into(), principal_id: engine.auth.get_login("sa").unwrap().principal_id,
            sql: "INSERT t(id,v) VALUES(9,42)".into(), rpc: None };
        let prepare = ParticipantAction::Prepare(ShardPlan { writes: vec![request], seed });
        let apply = |action| machine.apply_shard_command(&ShardCommand::Participant { transaction: id, action }, seed);
        apply(prepare.clone()).unwrap();
        apply(prepare.clone()).unwrap();
        assert!(participant_busy(&engine).unwrap());
        let fetch = || engine.execute_in_session_strict(&mut SessionState::default(), "SELECT v FROM t WHERE id=9").unwrap().typed_rows;
        assert!(fetch().is_empty());
        for _ in 0..2 { apply(ParticipantAction::Finish(ShardDecision::Commit)).unwrap(); }
        assert!(participant_busy(&engine).unwrap());
        assert!(apply(ParticipantAction::Finish(ShardDecision::Abort)).is_err());
        for _ in 0..2 { apply(ParticipantAction::Release(ShardDecision::Commit)).unwrap(); }
        assert!(apply(prepare).is_err());
        assert!(!participant_busy(&engine).unwrap());
        assert_eq!(fetch(), vec![vec![SqlValue::I32(42)]]);
        drop(engine);
        drop(machine);
        let reopened = Machine { shard_group: Some(2), ..Machine::for_raft(root, 16) };
        reopened.apply_shard_command(&ShardCommand::Participant { transaction: id, action: ParticipantAction::Finish(ShardDecision::Commit) }, seed).unwrap();
        assert_eq!(reopened.engine().unwrap()
            .execute_in_session_strict(&mut SessionState::default(), "SELECT v FROM t WHERE id=9").unwrap().typed_rows,
            vec![vec![SqlValue::I32(42)]]);
    }

    /// Geração deixada pela 0.2.0, com índices no formato 2: a retomada os refaz. Se o nó cai antes de gravá-los, o marcador
    /// fica; a partida seguinte volta ao snapshot uma única vez, e a geração nova é retomada sem gastar outra vaga.
    #[test]
    fn indices_refeitos_na_retomada_gastam_uma_geracao_so() {
        let root = std::env::temp_dir().join(format!("cassql_indices_retomada_{}", Uuid::new_v4()));
        let password = cassql_auth::generate_random_sa_password();
        cassql_auth::AuthManager::open_with_sa_password(&root, Some(&password)).unwrap();
        let abrir = || Machine { shard_group: Some(2), ..Machine::for_raft(root.clone(), 16) };
        let imagem = root.join("imagem.fixture");
        {
            let machine = abrir();
            machine.apply_shard_command(&ShardCommand::CreateTable("CREATE TABLE t(id INT PRIMARY KEY, v INT NOT NULL)".into()), DetSeed::fresh()).unwrap();
            machine.engine().unwrap().execute_in_session_strict(&mut SessionState::default(), "INSERT t(id,v) VALUES(9,42)").unwrap();
            assert!(machine.capture_snapshot(&mut File::create_new(&imagem).unwrap()).unwrap());
        }
        // O número do formato tem o mesmo tamanho: os comprimentos gravados na imagem continuam certos.
        let formato = |path: &Path, de: &[u8], para: &[u8]| {
            let mut bytes = fs::read(path).unwrap();
            let at = bytes.windows(de.len()).position(|w| w == de).expect("formato dos índices");
            bytes[at..at + de.len()].copy_from_slice(para);
            fs::write(path, bytes).unwrap();
        };
        let (atual, antigo) = (br#""format":3,"#, br#""format":2,"#);
        formato(&imagem, atual, antigo);
        let epoch = LeaderEpoch { term: 1, node_id: 1 };
        let recuperar = |machine: &Machine| {
            let mut candidate = machine.prepare_recovery(File::open(&imagem).unwrap(), epoch).unwrap();
            let proof = candidate.checkpoint().unwrap().unwrap();
            let dir = root.join(format!("engine-{}", proof.generation));
            // A prova vale para os índices já refeitos, sem marcador.
            assert!(!dir.join("indexes.dirty").exists());
            assert!(fs::read_to_string(dir.join("indexes.json")).unwrap().contains(r#""format":3,"#));
            assert_eq!(recovery_files(&dir).unwrap(), proof.files);
            candidate.preserve_checkpoint();
            candidate.publish(7, epoch).unwrap();
            (proof, dir)
        };
        let geracoes = || fs::read_dir(&root).unwrap().flatten().filter(|entry| {
            entry.file_name().to_str().and_then(|name| name.strip_prefix("engine-")).is_some_and(|id| Uuid::parse_str(id).is_ok())
        }).count();
        let confere = |machine: &Machine| assert_eq!(machine.engine().unwrap()
            .execute_in_session_strict(&mut SessionState::default(), "SELECT v FROM t WHERE id=9").unwrap().typed_rows, vec![vec![SqlValue::I32(42)]]);

        let machine = abrir();
        let (mut proof, dir) = recuperar(&machine);
        confere(&machine);
        drop(machine);

        formato(&dir.join("indexes.json"), atual, antigo);
        proof.files = recovery_files(&dir).unwrap();
        let machine = abrir();
        assert!(machine.resume_recovery(&proof, 7, epoch).unwrap());
        machine.generations.retry(&root, None);
        confere(&machine);
        assert!(dir.join("indexes.dirty").exists(), "o marcador precisa estar no disco enquanto os índices refeitos não estão");
        drop(machine);

        // O disco de uma queda logo depois da retomada: os índices antigos e o marcador.
        formato(&dir.join("indexes.json"), atual, antigo);
        File::create(dir.join("indexes.dirty")).unwrap();
        let machine = abrir();
        assert!(!machine.resume_recovery(&proof, 7, epoch).unwrap());
        let (proof, dir) = recuperar(&machine);
        confere(&machine);
        machine.generations.retry(&root, None);
        drop(machine);
        assert_eq!(geracoes(), 1);
        for _ in 0..4 {
            let machine = abrir();
            assert!(machine.resume_recovery(&proof, 7, epoch).unwrap());
            confere(&machine);
            assert!(!dir.join("indexes.dirty").exists());
            drop(machine);
            assert_eq!(geracoes(), 1);
        }
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn extrai_chave_int_sem_coagir_parametro_ou_consulta_ambigua() {
        let route = |sql| {
            let params = RpcParameters { declarations: "@chave int".into(), args: vec![(
                "@chave".into(), cassql_types::SqlType::Int, SqlValue::I32(7),
            )] };
            let mut session = SessionState::default();
            let stmt = validate_batch_inner(sql, Some(RpcValidation::Execute(&params)), false, &mut session, false, false)?;
            explicit_shard_key(&stmt, &session.variables, "Id")
        };
        assert_eq!(route("SELECT v FROM t WHERE id = -2147483648").unwrap(), i32::MIN);
        assert_eq!(route("SELECT v FROM t WHERE @chave = Id").unwrap(), 7);
        assert_eq!(route("INSERT t(id,v) VALUES(@chave,2)").unwrap(), 7);
        assert!(route("INSERT t(id,v) VALUES(@chave,2),(8,3)").is_err());
        assert!(route("SELECT v FROM t WHERE Id = @chave OR Id = 8").is_err());
        assert!(route("SELECT v FROM t WHERE Id = 2147483648").is_err());
    }
    use clap::Parser;
    use tokio::net::TcpStream;

    #[test]
    fn recovery_child_fixture() {
        let Some(root) = std::env::var_os("CASSQL_TEST_RECOVERY_ROOT") else { return; };
        let root = PathBuf::from(root);
        assert!(root.starts_with(std::env::temp_dir()));
        if std::env::var_os("CASSQL_TEST_REOPEN_RECOVERY").is_some() {
            let address: SocketAddr = serde_json::from_reader(File::open(root.join("address.fixture")).unwrap()).unwrap();
            let options = ClusterOptions { node_id: 1, listen: address.to_string(), peers: vec![PeerAddr { id: 1, raft_addr: address.to_string() }],
                dir: root.join("raft"), secret: vec![42; 32], heartbeat_ms: 150, election_min_ms: 650, election_max_ms: 1300 };
            let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            runtime.block_on(async {
                let machine = Arc::new(Machine::for_raft(root.clone(), 16));
                let listener = rebind(address).await;
                let _node = ClusterNode::recover_with_listener(options, machine.clone(), listener).await.unwrap();
                assert!(machine.engine.lock().unwrap().is_some());
                File::create_new(root.join("reopened.fixture")).unwrap().sync_all().unwrap();
                // Não devolver controle ao runtime antes de o pai interromper a abertura.
                std::thread::park();
            });
            return;
        }
        let open_transaction: bool = serde_json::from_reader(File::open(root.join("fixture.json")).unwrap()).unwrap();
        struct Interrupted { machine: Arc<Machine>, source: PathBuf }
        impl Applier for Interrupted {
            fn snapshots_enabled(&self) -> bool { true }
            fn capture_snapshot(&self, out: &mut dyn Write) -> std::io::Result<bool> { self.machine.capture_snapshot(out) }
            fn apply(&self, index: u64, payload: &[u8]) { self.machine.apply(index, payload); }
            fn apply_committed(&self, index: u64, epoch: LeaderEpoch, payload: Option<&[u8]>) {
                self.machine.apply_committed(index, epoch, payload);
                if payload.is_some_and(|bytes| serde_json::from_slice::<Command>(bytes).unwrap().sql == "INSERT t VALUES(42)") {
                    File::create_new(self.source.join("applied.fixture")).unwrap().sync_all().unwrap();
                    std::thread::park();
                }
            }
        }
        let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
        runtime.block_on(async move {
            let ports = if open_transaction { 17694..=17696 } else { 17697..=17699 };
            let mut listener = None;
            for port in ports {
                if let Ok(socket) = tokio::net::TcpListener::bind(("127.0.0.1", port)).await { listener = Some(socket); break; }
            }
            let listener = listener.expect("porta 176xx da fixture");
            let address = listener.local_addr().unwrap();
            serde_json::to_writer(File::create_new(root.join("address.fixture")).unwrap(), &address).unwrap();
            let opts = ClusterOptions { node_id: 1, listen: address.to_string(), peers: vec![PeerAddr { id: 1, raft_addr: address.to_string() }],
                dir: root.join("raft"), secret: vec![42; 32], heartbeat_ms: 150, election_min_ms: 650, election_max_ms: 1300 };
            let raft_dir = root.join("raft");
            let machine = Arc::new(Machine::for_raft(root.clone(), 16));
            let principal = machine.engine().unwrap().auth.get_login("sa").unwrap().principal_id;
            let node = ClusterNode::start_with_listener(opts, Arc::new(Interrupted { machine: machine.clone(), source: root }), listener).await.unwrap();
            tokio::time::timeout(Duration::from_secs(15), async {
                while node.authorize_read(Duration::from_millis(500)).await.is_err() {
                    tokio::time::sleep(Duration::from_millis(30)).await;
                }
            }).await.unwrap();
            let command = |sql: &str| serde_json::to_vec(&Command { id: Uuid::new_v4(), login: "sa".into(),
                 principal_id: Some(principal), sql: sql.into(), seed: DetSeed::fresh(), rpc: None, txn: None, agent: None, shard: None }).unwrap();
            node.propose(command("CREATE TABLE t(v int)")).await.unwrap();
            node.propose(command("CREATE TABLE aberto(v int)")).await.unwrap();
            node.propose(command("CREATE ROLE leitores")).await.unwrap();
            node.request_snapshot().await.unwrap();
            tokio::time::timeout(Duration::from_secs(15), async {
                while !fs::read_dir(&raft_dir).unwrap().flatten().any(|entry| {
                    entry.file_name().to_str().is_some_and(|name| name.starts_with("snapshot-") && name.ends_with(".raft"))
                }) { tokio::time::sleep(Duration::from_millis(30)).await; }
            }).await.unwrap();
            tokio::time::timeout(Duration::from_secs(15), async {
                while !raft_dir.join("log-alt.raft").is_file() {
                    node.request_snapshot().await.unwrap();
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            }).await.unwrap();
            for sql in ["GRANT SELECT ON dbo.t TO leitores", "EXEC msdb.dbo.sp_add_job @job_name=N'carga'",
                "EXEC msdb.dbo.sp_add_jobstep @job_name=N'carga', @step_name=N'um', @command=N'INSERT t VALUES(7)', @on_success_action=3",
                "EXEC msdb.dbo.sp_add_jobstep @job_name=N'carga', @step_name=N'dois', @command=N'INSERT t VALUES(9)'",
                "EXEC msdb.dbo.sp_start_job @job_name=N'carga'"]
            { node.propose(command(sql)).await.unwrap(); }
            let seed = DetSeed::fresh();
            let now = chrono::DateTime::from_timestamp_micros(seed.now_utc_micros).unwrap();
            let engine = machine.engine().unwrap();
            let work = engine.agent.lock().unwrap().next_raft_work(now).unwrap();
            drop(engine);
            let epoch = node.leader_epoch().unwrap();
            node.propose_in_epoch(serde_json::to_vec(&Command { id: Uuid::new_v4(), login: String::new(), principal_id: None,
                 sql: String::new(), seed, rpc: None, txn: None, agent: Some(AgentRequest { epoch, work }), shard: None }).unwrap(), epoch).await.unwrap();
            if open_transaction {
                let connection = Uuid::new_v4();
                for (sql, action) in [("BEGIN TRANSACTION", TransactionAction::Begin), ("INSERT aberto VALUES(99)", TransactionAction::Continue)] {
                    let mut entry: Command = serde_json::from_slice(&command(sql)).unwrap();
                    entry.txn = Some(TransactionRequest { connection, epoch, action });
                    node.propose_in_epoch(serde_json::to_vec(&entry).unwrap(), epoch).await.unwrap();
                }
            }
            node.propose(command("INSERT t VALUES(42)")).await.unwrap();
        });
    }

    fn install_options(addresses: &[SocketAddr], root: &Path, i: usize) -> ClusterOptions {
        ClusterOptions { node_id: i as u64 + 1, listen: addresses[i].to_string(),
            peers: addresses.iter().zip(1..).map(|(address, id)| PeerAddr { id, raft_addr: address.to_string() }).collect(),
            dir: root.join(i.to_string()).join("raft"), secret: vec![42; 32], heartbeat_ms: 250, election_min_ms: 1500, election_max_ms: 3000 }
    }

    /// Nó 3 num processo próprio, para morrer no meio da instalação de um snapshot. Só roda quando o teste abaixo o chama.
    #[test]
    fn install_child_fixture() {
        struct Stop { machine: Arc<Machine>, reached: PathBuf, point: String }
        struct StopSnapshot { inner: Box<dyn PreparedSnapshot>, reached: PathBuf, point: String }
        impl StopSnapshot {
            fn stop_at(&self, point: &str) {
                if self.point != point { return; }
                File::create_new(&self.reached).unwrap().sync_all().unwrap();
                loop { std::thread::park(); }
            }
        }
        impl PreparedSnapshot for StopSnapshot {
            fn begin_publication(&mut self) { self.inner.begin_publication(); }
            fn install(&mut self, index: u64, epoch: LeaderEpoch) -> std::io::Result<()> {
                self.stop_at("antes do seletor");
                self.inner.install(index, epoch)?;
                self.stop_at("depois do seletor");
                Ok(())
            }
            fn complete(&mut self) {
                self.stop_at("estado publicado");
                self.inner.complete();
            }
        }
        impl Applier for Stop {
            fn snapshots_enabled(&self) -> bool { true }
            fn capture_snapshot(&self, out: &mut dyn Write) -> std::io::Result<bool> { self.machine.capture_snapshot(out) }
            fn apply(&self, index: u64, payload: &[u8]) { self.machine.apply(index, payload); }
            fn apply_committed(&self, index: u64, epoch: LeaderEpoch, payload: Option<&[u8]>) { self.machine.apply_committed(index, epoch, payload); }
            fn verify_snapshot_startup(&self, boundary: Option<(u64, LeaderEpoch)>) -> std::io::Result<()> { self.machine.verify_snapshot_startup(boundary) }
            fn prepare_recovery(&self, input: File, epoch: LeaderEpoch) -> std::io::Result<Box<dyn SnapshotRecovery>> { self.machine.prepare_recovery(input, epoch) }
            fn resume_recovery(&self, proof: &RecoveryProof, index: u64, epoch: LeaderEpoch) -> std::io::Result<bool> { self.machine.resume_recovery(proof, index, epoch) }
            fn prepare_snapshot(&self, input: File, slot: Arc<OwnedSemaphorePermit>, deadline: tokio::time::Instant) -> SnapshotPreparation<'_> {
                Box::pin(async move {
                    let prepared = self.machine.prepare_snapshot(input, slot, deadline).await?;
                    Ok(prepared.map(|inner| Box::new(StopSnapshot { inner, reached: self.reached.clone(), point: self.point.clone() }) as Box<dyn PreparedSnapshot>))
                })
            }
        }

        let Some(root) = std::env::var_os("CASSQL_TEST_INSTALL_ROOT") else { return; };
        let root = PathBuf::from(root);
        assert!(root.starts_with(std::env::temp_dir()));
        let point = std::env::var("CASSQL_TEST_INSTALL_POINT").unwrap();
        let addresses: Vec<SocketAddr> = serde_json::from_reader(File::open(root.join("peers.json")).unwrap()).unwrap();
        let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
        runtime.block_on(async {
            let applier = Arc::new(Stop { machine: Arc::new(Machine::for_raft(root.join("2"), 16)), reached: root.join("parado.fixture"), point });
            let listener = tokio::net::TcpListener::bind(addresses[2]).await.unwrap();
            let _node = ClusterNode::start_with_listener(install_options(&addresses, &root, 2), applier, listener).await.unwrap();
            std::future::pending::<()>().await;
        });
    }

    /// O processo do nó morre em cada ponto da instalação de um snapshot, ou com o log escrito e não confirmado. Ele volta, alcança
    /// o grupo e fica igual aos outros, sem aplicar nada duas vezes. Um grupo novo por ponto: cada nó só guarda três gerações.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn no_morto_durante_a_instalacao_do_snapshot_volta_igual_ao_grupo() {
        const WAIT: Duration = Duration::from_secs(60);
        const AFTER: &str = "depois do seletor";
        const MARKED: &str = "depois do seletor, marca da versão anterior";
        const TAIL: &str = "log escrito sem confirmação";
        async fn caught_up(backend: &Backend) {
            tokio::time::timeout(WAIT, async {
                while backend.node.authorize_read(Duration::from_millis(500)).await.is_err() { tokio::time::sleep(Duration::from_millis(40)).await; }
            }).await.expect("o nó não alcançou o grupo");
        }
        async fn write(nodes: &[Arc<Backend>], sql: &str) {
            let leader = tokio::time::timeout(WAIT, async {
                loop {
                    for backend in nodes { if backend.node.is_leader() && backend.node.authorize_read(Duration::from_millis(500)).await.is_ok() { return backend; } }
                    tokio::time::sleep(Duration::from_millis(30)).await;
                }
            }).await.expect("líder do grupo");
            let principal = leader.machine.engine().unwrap().auth.get_login("sa").unwrap().principal_id;
            let mut session = SessionState { cluster_principal_id: Some(principal), ..Default::default() };
            leader.batch(&Arc::new(Uuid::new_v4()), &mut session, sql.into(), false).await.unwrap_or_else(|error| panic!("{sql}: {error}"));
        }
        /// Linhas de cada tabela, sem a posição física. Aqui o cluster não aceita índice nem contador.
        fn content(engine: &Engine) -> BTreeMap<String, Vec<Vec<u8>>> {
            let catalog = engine.catalog.lock().unwrap();
            catalog.list_tables_in_db("master", None).into_iter().map(|table| {
                let mut rows = catalog.storage_ref().scan_rows(&table.storage_key).unwrap();
                rows.sort();
                (table.name, rows)
            }).collect()
        }
        async fn same(nodes: &[Arc<Backend>], rows: usize, label: &str) {
            let mut states = Vec::new();
            for backend in nodes {
                caught_up(backend).await;
                states.push(content(&backend.machine.engine().unwrap()));
            }
            assert!(states.iter().all(|state| *state == states[0]), "{label}: nós diferentes");
            assert_eq!(states[0].values().map(Vec::len).max(), Some(rows), "{label}");
        }
        async fn stop(backend: Arc<Backend>) {
            let backend = Arc::try_unwrap(backend).ok().expect("nó ainda em uso");
            Arc::try_unwrap(backend.node).ok().expect("consenso ainda em uso").shutdown().await.unwrap();
        }
        fn backend(node: ClusterNode, machine: Arc<Machine>) -> Arc<Backend> {
            Arc::new(Backend { node: Arc::new(node), machine, routing: None, sharding: None })
        }
        async fn run(point: &'static str) -> Result<(), String> {
            let root = std::env::temp_dir().join(format!("cassql_install_kill_{}", Uuid::new_v4()));
            fs::create_dir_all(&root).unwrap();
            let (base, listeners) = (17810..=17890u16).find_map(|base| {
                let listeners = (base..base + 3).map(|port| std::net::TcpListener::bind(("127.0.0.1", port))).collect::<Result<Vec<_>, _>>().ok()?;
                Some((base, listeners))
            }).expect("portas 176xx disponíveis");
            let addresses: Vec<SocketAddr> = (0..3).map(|i| SocketAddr::from(([127, 0, 0, 1], base + i))).collect();
            serde_json::to_writer(File::create_new(root.join("peers.json")).unwrap(), &addresses).unwrap();
            let password = cassql_auth::generate_random_sa_password();
            let mut nodes = Vec::new();
            for (i, listener) in listeners.into_iter().enumerate() {
                let path = root.join(i.to_string());
                cassql_auth::AuthManager::open_with_sa_password(&path, Some(&password)).unwrap();
                let machine = Arc::new(Machine::for_raft(path, 16));
                machine.engine().unwrap();
                listener.set_nonblocking(true).unwrap();
                let listener = tokio::net::TcpListener::from_std(listener).unwrap();
                nodes.push(backend(ClusterNode::start_with_listener(install_options(&addresses, &root, i), machine.clone(), listener).await.unwrap(), machine));
            }
            write(&nodes, "CREATE TABLE t(id int NOT NULL, v int NOT NULL)").await;
            for id in 0..3 { write(&nodes, &format!("INSERT t VALUES ({id}, 0)")).await; }
            same(&nodes, 3, "início").await;

            // O nó 3 publica a própria imagem e sai. Só assim ele tem de onde se refazer.
            let (dir, reached) = (root.join("2"), root.join("parado.fixture"));
            let raft_dir = dir.join("raft");
            tokio::time::timeout(WAIT, async {
                while !fs::read_dir(&raft_dir).unwrap().flatten().any(|entry| {
                    entry.file_name().to_str().is_some_and(|name| name.starts_with("snapshot-") && name.ends_with(".raft"))
                }) {
                    nodes[2].node.request_snapshot().await.unwrap();
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            }).await.expect("imagem do nó 3");
            stop(nodes.pop().unwrap()).await;

            for id in 100..112 { write(&nodes, &format!("INSERT t VALUES ({id}, 0)")).await; }
            write(&nodes, "UPDATE t SET v = v + 1").await;
            write(&nodes, "DELETE t WHERE id = 100").await;
            let log_len = |i: usize| ["log.raft", "log-alt.raft"].iter()
                .filter_map(|name| fs::metadata(root.join(i.to_string()).join("raft").join(name)).ok()).map(|meta| meta.len()).sum::<u64>();
            if point != TAIL {
                // Sem o começo do log nos dois, o nó 3 só volta por snapshot.
                for (i, backend) in nodes.iter().enumerate() {
                    caught_up(backend).await;
                    tokio::time::timeout(WAIT, async {
                        while log_len(i) > 1000 {
                            backend.node.request_snapshot().await.unwrap();
                            tokio::time::sleep(Duration::from_millis(100)).await;
                        }
                    }).await.unwrap_or_else(|_| panic!("o log do nó {} não foi compactado: {} bytes", i + 1, log_len(i)));
                }
            }

            let mut child = tokio::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "cluster::tests::install_child_fixture", "--nocapture"])
                .env("CASSQL_TEST_INSTALL_ROOT", &root).env("CASSQL_TEST_INSTALL_POINT", if point == MARKED { AFTER } else { point })
                .kill_on_drop(true).spawn().unwrap();
            let (block, start, mut rows) = (raft_dir.join("hard.tmp"), log_len(2), 14);
            let mut before = start;
            if point == TAIL {
                // Com o nó em dia e parado, uma pasta no lugar do temporário impede a troca de hard.raft: o registro seguinte chega ao
                // log, e nada dele é confirmado.
                tokio::time::timeout(WAIT, async {
                    let mut quiet = 0;
                    while quiet < 40 {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        let len = log_len(2);
                        quiet = if len > start && len == before { quiet + 1 } else { 0 };
                        before = len;
                    }
                }).await.expect("o nó 3 não ficou em dia");
                fs::create_dir(&block).unwrap();
                write(&nodes, "INSERT t VALUES (500, 0)").await;
                rows += 1;
            }
            tokio::time::timeout(WAIT, async {
                while !(reached.exists() || point == TAIL && log_len(2) > before) {
                    assert!(child.try_wait().unwrap().is_none(), "o nó 3 saiu antes do ponto");
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            }).await.expect("o nó 3 não chegou ao ponto");
            child.kill().await.unwrap();
            if point == TAIL { fs::remove_dir(&block).unwrap(); }

            // Sem imagem própria, o aprendiz abre pelo caminho normal: só o seletor já trocado o impede.
            let learner = Machine::for_raft(dir.clone(), 16).verify_snapshot_startup(None);
            assert_eq!(learner.is_err(), !matches!(point, "antes do seletor" | TAIL), "aprendiz: {learner:?}");
            if point == AFTER {
                // A abertura de quem parou limpo não aceita o motor adiante do estado.
                let listener = tokio::net::TcpListener::bind(addresses[2]).await.unwrap();
                let opened = ClusterNode::start_with_listener(install_options(&addresses, &root, 2), Arc::new(Machine::for_raft(dir.clone(), 16)), listener).await;
                println!("ponto: {point}: abertura normal: {}", opened.as_ref().err().map_or("ACEITA".into(), ToString::to_string));
                assert!(opened.is_err(), "abertura normal aceita");
            }
            if point == MARKED {
                // Chave derivada do segredo fixo de `install_options`, para gravar no estado a marca que a versão anterior deixava.
                let cipher = cassql_crypto::Aes256GcmCipher::new([158, 62, 238, 161, 211, 120, 140, 172, 48, 133, 218, 136, 165, 21, 86, 90,
                    46, 10, 30, 121, 217, 235, 37, 70, 66, 158, 39, 180, 214, 236, 57, 21]);
                let (path, aad) = (raft_dir.join("state.raft"), Some(&b"casSQL raft applied state v1"[..]));
                let mut state: serde_json::Value = serde_json::from_slice(&cipher.decrypt(&fs::read(&path).unwrap(), aad).unwrap()).unwrap();
                let mark = serde_json::Value::from(engine_selector(&dir).unwrap().unwrap().index);
                assert!(state["applying"].is_null() || state["applying"] == mark, "marca {} no lugar de {mark}", state["applying"]);
                println!("ponto: {point}: aplicada {}, marca {mark}", state["last_applied"]["index"]);
                state["applying"] = mark;
                fs::write(&path, cipher.encrypt(&serde_json::to_vec(&state).unwrap(), aad).unwrap()).unwrap();
            }

            let machine = Arc::new(Machine::for_raft(dir.clone(), 16));
            let listener = tokio::net::TcpListener::bind(addresses[2]).await.unwrap();
            let node = match ClusterNode::recover_with_listener(install_options(&addresses, &root, 2), machine.clone(), listener).await {
                Ok(node) => node,
                Err(error) => {
                    for backend in nodes { stop(backend).await; }
                    return Err(format!("não voltou: {error}; dados em {}", root.display()));
                }
            };
            nodes.push(backend(node, machine));
            same(&nodes, rows, "volta").await;
            write(&nodes, "INSERT t VALUES (1000, 0)").await;
            write(&nodes, "UPDATE t SET v = v + 1").await;
            same(&nodes, rows + 1, "gravação seguinte").await;
            for backend in nodes { stop(backend).await; }
            let _ = fs::remove_dir_all(root);
            Ok(())
        }

        let mut failures = Vec::new();
        for point in ["antes do seletor", AFTER, MARKED, "estado publicado", TAIL] {
            let result = tokio::spawn(run(point)).await.unwrap_or_else(|error| Err(error.to_string()));
            println!("ponto: {point}: {}", result.as_ref().err().map_or("ok, três nós iguais", String::as_str));
            if result.is_err() { failures.push(point); }
        }
        assert!(failures.is_empty(), "o nó não voltou: {failures:?}");
    }

    #[test]
    fn disco_vazio_nao_reusa_identidade_sem_bootstrap_explicito() {
        let root = std::env::temp_dir().join(format!("cassql_missing_disk_{}", Uuid::new_v4()));
        let directory = DataDirectory::lock(&root).unwrap();
        let password = cassql_auth::generate_random_sa_password();
        let identity = Identity { node_id: 2, peers: BTreeMap::new(), shards: None };
        assert!(matches!(NodeDirectory::open(&directory, identity, Some(&password), false), Err(CasError::Invalid(_))));
        assert!(empty_node_dir(&directory.path).unwrap());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn recupera_mesmo_disco_depois_de_matar_apply() {
        recover_after_crash(true).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn retoma_publicacao_de_recuperacao_sem_gastar_geracoes() {
        recover_after_crash(false).await;
    }

    async fn rebind(address: SocketAddr) -> tokio::net::TcpListener {
        let start = std::time::Instant::now();
        loop {
            match tokio::net::TcpListener::bind(address).await {
                Ok(listener) => break listener,
                Err(error) if error.kind() == std::io::ErrorKind::AddrInUse && start.elapsed() < Duration::from_secs(10) => tokio::time::sleep(Duration::from_millis(50)).await,
                Err(error) => panic!("porta {address} não reabriu: {error}"),
            }
        }
    }

    async fn recover_after_crash(open_transaction: bool) {
        let root = std::env::temp_dir().join(format!("cassql_restart_apply_{}", Uuid::new_v4()));
        let password = cassql_auth::generate_random_sa_password();
        cassql_auth::AuthManager::open_with_sa_password(&root, Some(&password)).unwrap();
        serde_json::to_writer(File::create_new(root.join("fixture.json")).unwrap(), &open_transaction).unwrap();
        let mut child = tokio::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "cluster::tests::recovery_child_fixture"])
            .env("CASSQL_TEST_RECOVERY_ROOT", &root).kill_on_drop(true).spawn().unwrap();
        tokio::time::timeout(Duration::from_secs(35), async {
            while !root.join("applied.fixture").is_file() {
                assert!(child.try_wait().unwrap().is_none(), "fixture saiu antes da interrupção");
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
        }).await.unwrap();
        child.kill().await.unwrap();
        let address: SocketAddr = serde_json::from_reader(File::open(root.join("address.fixture")).unwrap()).unwrap();

        let legacy_dirty = root.join("indexes.dirty");
        File::create(&legacy_dirty).unwrap();
        assert_eq!(active_engine_dir(&root).unwrap(), root);
        assert!(matches!(seal_files(&root), Err(CasError::Storage(_))));
        let original_heap = fs::read(root.join("casdata.db")).unwrap();
        let options = ClusterOptions { node_id: 1, listen: address.to_string(), peers: vec![PeerAddr { id: 1, raft_addr: address.to_string() }],
            dir: root.join("raft"), secret: vec![42; 32], heartbeat_ms: 150, election_min_ms: 650, election_max_ms: 1300 };
        if !open_transaction {
            struct RefuseSelection(Machine);
            impl Applier for RefuseSelection {
                fn snapshots_enabled(&self) -> bool { true }
                fn apply(&self, index: u64, payload: &[u8]) { self.0.apply(index, payload); }
                fn prepare_recovery(&self, input: File, epoch: LeaderEpoch) -> std::io::Result<Box<dyn SnapshotRecovery>> {
                    let candidate = self.0.prepare_recovery(input, epoch)?;
                    // O candidato já foi criado; impede a troca depois de gravar a prova.
                    fs::create_dir(self.0.data_dir.join(ENGINE_SELECTOR))?;
                    Ok(candidate)
                }
                fn resume_recovery(&self, proof: &RecoveryProof, index: u64, epoch: LeaderEpoch) -> std::io::Result<bool> {
                    self.0.resume_recovery(proof, index, epoch)
                }
            }
            for _ in 0..4 {
                let machine = Arc::new(RefuseSelection(Machine::for_raft(root.clone(), 16)));
                let listener = rebind(address).await;
                assert!(ClusterNode::recover_with_listener(options.clone(), machine, listener).await.is_err());
                assert_eq!(fs::read_dir(&root).unwrap().flatten().filter(|entry| {
                    entry.file_type().unwrap().is_dir() && entry.file_name().to_str().is_some_and(|name| {
                        name.strip_prefix("engine-").is_some_and(|id| Uuid::parse_str(id).is_ok())
                    })
                }).count(), 1);
            }
            fs::rename(root.join(ENGINE_SELECTOR), root.join("selector-block.fixture")).unwrap();
            let generation = fs::read_dir(&root).unwrap().flatten().find(|entry| {
                entry.file_name().to_str().and_then(|name| name.strip_prefix("engine-")).is_some_and(|id| Uuid::parse_str(id).is_ok())
            }).unwrap().path();
            let before = recovery_files(&generation).unwrap();
            let mut restarted = tokio::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "cluster::tests::recovery_child_fixture"])
                .env("CASSQL_TEST_RECOVERY_ROOT", &root).env("CASSQL_TEST_REOPEN_RECOVERY", "1")
                .kill_on_drop(true).spawn().unwrap();
            tokio::time::timeout(Duration::from_secs(15), async {
                while !root.join("reopened.fixture").is_file() {
                    assert!(restarted.try_wait().unwrap().is_none(), "fixture saiu antes de abrir o motor retomado");
                    tokio::time::sleep(Duration::from_millis(30)).await;
                }
            }).await.unwrap();
            restarted.kill().await.unwrap();
            assert_eq!(active_engine_dir(&root).unwrap(), generation);
            assert_eq!(recovery_files(&generation).unwrap(), before);
        } else {
            struct RefuseTemporarySelector(Machine);
            impl Applier for RefuseTemporarySelector {
                fn snapshots_enabled(&self) -> bool { true }
                fn apply(&self, index: u64, payload: &[u8]) { self.0.apply(index, payload); }
                fn prepare_recovery(&self, input: File, epoch: LeaderEpoch) -> std::io::Result<Box<dyn SnapshotRecovery>> {
                    let recovery = self.0.stage_recovery(input, epoch)?;
                    // O diretório bloqueia a abertura do seletor temporário sem tocar no ativo.
                    fs::create_dir(self.0.data_dir.join(format!("engine-selector-{}.tmp", recovery.candidate.generation)))?;
                    Ok(Box::new(recovery))
                }
            }
            for attempt in 1..=4 {
                let machine = Arc::new(RefuseTemporarySelector(Machine::for_raft(root.clone(), 16)));
                let listener = rebind(address).await;
                let result = ClusterNode::recover_with_listener(options.clone(), machine, listener).await;
                assert!(matches!(result, Err(error) if error.to_string().contains("Seletor temporário de geração SQL inválido")));
                assert!(!root.join(ENGINE_SELECTOR).exists());
                let mut audits = 0;
                for entry in fs::read_dir(&root).unwrap() {
                    let entry = entry.unwrap();
                    let name = entry.file_name();
                    let name = name.to_str().unwrap();
                    if let Some(id) = name.strip_prefix("engine-selector-").and_then(|name| name.strip_suffix(".tmp")) {
                        fs::rename(entry.path(), root.join(format!("selector-block-{id}.fixture"))).unwrap();
                    }
                    assert!(!name.strip_prefix("engine-").is_some_and(|id| Uuid::parse_str(id).is_ok()));
                    if name.starts_with(ABANDONED_AUDIT_PREFIX) {
                        assert!(entry.metadata().unwrap().len() > 0);
                        audits += 1;
                    }
                }
                assert_eq!(audits, attempt);
            }
        }
        let machine = Arc::new(Machine::for_raft(root.clone(), 16));
        let listener = tokio::net::TcpListener::bind(address).await.unwrap();
        let node = ClusterNode::recover_with_listener(options.clone(), machine.clone(), listener).await.unwrap();
        machine.generations.retry(&root, None);
        if !open_transaction {
            assert!(root.join(ENGINE_SELECTOR).is_file());
            assert_eq!(fs::read_dir(&root).unwrap().flatten().filter(|entry| {
                entry.file_name().to_str().and_then(|name| name.strip_prefix("engine-")).is_some_and(|id| Uuid::parse_str(id).is_ok())
            }).count(), 1);
        }
        node.wait_for_recovery(Duration::from_secs(15)).await.unwrap();
        let rows = machine.execute(&mut SessionState::default(), "SELECT v FROM t ORDER BY v", None, ExecutionMode::Read).unwrap().typed_rows;
        assert_eq!(rows, vec![vec![cassql_types::SqlValue::I32(7)], vec![cassql_types::SqlValue::I32(42)]]);
        assert!(machine.execute(&mut SessionState::default(), "SELECT v FROM aberto", None, ExecutionMode::Read).unwrap().typed_rows.is_empty());
        assert!(machine.gate.lock().unwrap().transactions.is_empty());
        let engine = machine.engine().unwrap();
        let permissions = engine.auth.database_permission_rows("master");
        assert_eq!(permissions.iter().filter(|row| row.permission == cassql_auth::Permission::Select
            && row.object.as_deref() == Some("dbo.t")).count(), 1);
        assert!(matches!(engine.agent.lock().unwrap().next_raft_work(chrono::Utc::now()), Some(RaftJobWork::Step { step: 2, .. })));
        drop(engine);
        assert_eq!(fs::read(root.join("casdata.db")).unwrap(), original_heap);
        let active = active_engine_dir(&root).unwrap();
        assert_ne!(active, root);
        node.shutdown().await.unwrap();
        checkpoint_clean(&machine).unwrap();
        drop(machine);

        let dirty = active.join("indexes.dirty");
        assert!(legacy_dirty.is_file());
        assert!(!dirty.exists());
        seal_files(&root).expect("o marcador da geração antiga não impede o selo");
        for marker in [dirty, root.join(cassql_catalog::PENDING_RESTORE)] {
            File::create_new(&marker).unwrap();
            assert!(matches!(seal_files(&root), Err(CasError::Storage(_))));
            fs::remove_file(marker).unwrap();
        }

        let generations = || fs::read_dir(&root).unwrap().map(Result::unwrap).filter(|entry| {
            entry.file_name().to_str().and_then(|name| name.strip_prefix("engine-")).is_some_and(|id| Uuid::parse_str(id).is_ok())
        }).count();
        let before = generations();
        let identity = || Identity { node_id: 1, peers: BTreeMap::from([(1, (address, address))]), shards: None };
        let directory = DataDirectory::lock(&root).unwrap();
        NodeDirectory { path: &root, marker: Marker { identity: identity(), clean: None, peer_tls_required: false, bootstrap_v4: false }, startup: Startup::Recover }
            .mark_clean().unwrap();
        let reopened = NodeDirectory::open(&directory, identity(), None, false).unwrap();
        assert!(matches!(reopened.startup, Startup::Clean));
        let machine = Arc::new(Machine::for_raft(root.clone(), 16));
        let node = ClusterNode::start(options, machine.clone()).await.unwrap();
        node.wait_for_recovery(Duration::from_secs(15)).await.unwrap();
        assert_eq!(machine.engine().unwrap().data_dir, active);
        assert_eq!(generations(), before);
        assert!(legacy_dirty.is_file());
        node.shutdown().await.unwrap();
    }

    async fn connect_as(address: SocketAddr, login: &str, password: &str) -> (TcpStream, u16) {
        use tokio::io::AsyncReadExt;

        tokio::time::timeout(Duration::from_secs(60), async {
            loop {
                if let Ok(mut stream) = TcpStream::connect(address).await {
                    let login = cassql_tds::Login7Request {
                        username: login.into(), password: password.into(), ..Default::default()
                    };
                    cassql_tds::write_packet_async(&mut stream, cassql_tds::PacketType::Login7 as u8,
                        &cassql_tds::encode_login7(&login)).await.unwrap();
                    let mut header = [0; cassql_tds::PACKET_HEADER_SIZE];
                    if stream.read_exact(&mut header).await.is_ok() {
                        let spid = cassql_tds::PacketHeader::parse(&header).unwrap().spid;
                        let mut packet = AsyncReadExt::chain(std::io::Cursor::new(header), &mut stream);
                        if cassql_tds::read_packet_async(&mut packet).await
                            .is_ok_and(|reply| reply.data.first() != Some(&cassql_tds::TOKEN_ERROR))
                        {
                            return (stream, spid);
                        }
                    }
                }
                tokio::time::sleep(Duration::from_millis(80)).await;
            }
        }).await.expect("login TDS Raft")
    }

    async fn batch_with_status(stream: &mut TcpStream, sql: &str, descriptor: [u8; 8], status: u8) -> Vec<u8> {
        let mut payload = cassql_tds::encode_all_headers(descriptor, 1);
        payload.extend(sql.encode_utf16().flat_map(u16::to_le_bytes));
        let packet = cassql_tds::PacketHeader {
            ptype: cassql_tds::PacketType::SqlBatch as u8, status: cassql_tds::STATUS_EOM | status,
            length: (payload.len() + cassql_tds::PACKET_HEADER_SIZE).try_into().unwrap(),
            spid: 0, packet_id: 1, window: 0,
        };
        tokio::io::AsyncWriteExt::write_all(stream, &packet.encode()).await.unwrap();
        tokio::io::AsyncWriteExt::write_all(stream, &payload).await.unwrap();
        cassql_tds::read_packet_async(stream).await.unwrap().data
    }

    async fn batch_with_descriptor(stream: &mut TcpStream, sql: &str, descriptor: [u8; 8]) -> Vec<u8> {
        batch_with_status(stream, sql, descriptor, 0).await
    }

    #[test]
    fn tls_exige_topologia_segura_para_gateway_externo() {
        let local: SocketAddr = "127.0.0.1:17651".parse().unwrap();
        let external: SocketAddr = "192.0.2.10:17655".parse().unwrap();
        let mapped: SocketAddr = "[::ffff:127.0.0.1]:17652".parse().unwrap();
        let mut backends = BTreeMap::from([(1, local), (2, mapped)]);
        for gateways in [[Some(external), None], [None, Some(external)]] {
            assert!(validate_tls_topology(local.ip(), gateways, &backends, true).is_err());
        }
        assert!(validate_tls_topology(local.ip(), [Some(local), None], &backends, false).is_ok());
        backends.insert(2, external);
        assert!(validate_tls_topology(local.ip(), [None, None], &backends, false).is_err());
        assert!(validate_tls_topology(local.ip(), [Some(external), None], &backends, true).is_ok());
    }

    #[test]
    fn nomes_de_geracoes_recusam_entrada_invalida_sem_afetar_outro_no() {
        let root = std::env::temp_dir().join(format!("cassql_engine_capacity_{}", Uuid::new_v4()));
        let first = root.join("first");
        let second = root.join("second");
        fs::create_dir_all(&first).unwrap();
        fs::create_dir(&second).unwrap();
        let generation = Uuid::new_v4();
        File::create_new(first.join(format!("engine-{generation}"))).unwrap();
        assert_eq!(check_engine_generation_namespace(&first).unwrap_err().kind(), std::io::ErrorKind::InvalidData);
        assert!(check_engine_generation_namespace(&second).is_ok());

        // Um seletor de publicação abandonado é arquivo, nunca uma geração extra.
        File::create_new(second.join(format!("engine-selector-{generation}.tmp"))).unwrap();
        for _ in 0..4 {
            fs::create_dir(second.join(format!("engine-{}", Uuid::new_v4()))).unwrap();
        }
        assert!(check_engine_generation_namespace(&second).is_ok());
    }

    #[test]
    fn staging_recusado_preserva_auditoria_sem_gastar_vaga_de_motor() {
        let root = std::env::temp_dir().join(format!("cassql_abandoned_audit_{}", Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        for _ in 0..ABANDONED_AUDIT_LIMIT {
            check_engine_generation_namespace(&root).unwrap();
            let generation = Uuid::new_v4();
            let path = root.join(format!("engine-{generation}"));
            fs::create_dir(&path).unwrap();
            fs::write(path.join("security_audit.log"), b"audit fixture\n").unwrap();
            drop(EngineCandidate { generation, path: path.clone(), engine: None, published: false });
            assert!(!path.exists());
            let archived = root.join(format!("{ABANDONED_AUDIT_PREFIX}{generation}.log"));
            assert_eq!(fs::read(archived).unwrap(), b"audit fixture\n");
        }
        assert!(check_engine_generation_namespace(&root).unwrap_err().to_string().contains("Limite de auditorias"));
    }

    fn cleanup_fixture() -> (PathBuf, Machine, PathBuf) {
        let root = std::env::temp_dir().join(format!("cassql_generation_cleanup_{}", Uuid::new_v4()));
        let password = cassql_auth::generate_random_sa_password();
        cassql_auth::AuthManager::open_with_sa_password(&root, Some(&password)).unwrap();
        let machine = Machine::for_raft(root.clone(), 16);
        let image = root.join("image.fixture");
        machine.execute(&mut SessionState::default(), "SELECT 1", None, ExecutionMode::Read).unwrap();
        assert!(machine.capture_snapshot(&mut File::create_new(&image).unwrap()).unwrap());
        (root, machine, image)
    }

    async fn prepare_cleanup_snapshot(machine: &Machine, image: &Path) -> Box<dyn PreparedSnapshot> {
        let slot = Arc::new(Arc::new(tokio::sync::Semaphore::new(1)).try_acquire_owned().unwrap());
        machine.prepare_snapshot(File::open(image).unwrap(), slot, tokio::time::Instant::now() + Duration::from_secs(30))
            .await.unwrap().unwrap()
    }

    #[tokio::test]
    async fn instalacoes_sql_recolhem_geracoes_e_preservam_auditoria() {
        let (root, machine, image) = cleanup_fixture();
        let epoch = LeaderEpoch { term: 1, node_id: 1 };
        let original_audit = fs::read(root.join("security_audit.log")).unwrap();
        let mut previous: Option<(PathBuf, Uuid, [Vec<u8>; 2])> = None;
        for index in 1..=5 {
            machine.snapshot_install_bytes(fs::metadata(&image).unwrap().len()).unwrap();
            let mut prepared = prepare_cleanup_snapshot(&machine, &image).await;
            prepared.begin_publication();
            prepared.install(index, epoch).unwrap();
            prepared.complete();
            if let Some((old, _, _)) = &previous {
                assert!(old.is_dir(), "complete só marca; não remove arquivos");
            }
            drop(prepared);
            let next_staging = stage_checkpoint(&root, 16, File::open(&image).unwrap(), None).unwrap();
            machine.generations.retry(&root, None);
            assert!(next_staging.path.is_dir(), "staging iniciado depois da marcação não é elegível");
            drop(next_staging);
            if let Some((old, id, file_bytes)) = &previous {
                assert!(!old.exists());
                let archive = root.join(format!("{RETIRED_AUDIT_PREFIX}{id}"));
                for (name, bytes) in RETAINED_AUDIT_FILES.into_iter().zip(file_bytes) {
                    assert_eq!(&fs::read(archive.join(name)).unwrap(), bytes);
                }
            }
            let active = active_engine_dir(&root).unwrap();
            assert_eq!(machine.engine().unwrap().data_dir, active);
            // Logon real: o JSONL antigo não faz parte da imagem e precisa ficar disponível localmente.
            assert!(machine.engine().unwrap().auth.authenticate_cluster("sa", "senha rejeitada").is_err());
            let file_bytes = RETAINED_AUDIT_FILES.map(|name| fs::read(active.join(name)).unwrap());
            previous = Some((active, engine_selector(&root).unwrap().unwrap().generation, file_bytes));
        }
        let active = active_engine_dir(&root).unwrap();
        assert_eq!(fs::read(root.join("security_audit.log")).unwrap(), original_audit);
        let mut blocked = prepare_cleanup_snapshot(&machine, &image).await;
        let reader = machine.engine().unwrap();
        assert!(blocked.install(6, epoch).unwrap_err().to_string().contains("ainda em uso"));
        assert_eq!(active_engine_dir(&root).unwrap(), active);
        let release = std::thread::spawn(move || { std::thread::sleep(Duration::from_millis(200)); drop(reader); });
        blocked.install(6, epoch).unwrap();
        release.join().unwrap();
        assert_ne!(active_engine_dir(&root).unwrap(), active, "a consulta que termina no prazo não impede a instalação");
        let active = active_engine_dir(&root).unwrap();
        drop(blocked);
        drop(machine);
        assert_eq!(Machine::for_raft(root.clone(), 16).engine().unwrap().data_dir, active);
        fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn limpeza_sql_preserva_seletores_provas_e_capturas() {
        let (root, machine, image) = cleanup_fixture();
        let epoch = LeaderEpoch { term: 1, node_id: 1 };
        let mut first = prepare_cleanup_snapshot(&machine, &image).await;
        first.install(1, epoch).unwrap();
        first.complete();
        drop(first);
        let active = active_engine_dir(&root).unwrap();
        let mut replay = machine.prepare_recovery(File::open(&image).unwrap(), epoch).unwrap();
        let proof = replay.checkpoint().unwrap().unwrap();
        replay.preserve_checkpoint();
        drop(replay);
        let proven = root.join(format!("engine-{}", proof.generation));
        // Abertura normal e retentativa não sabem qual UUID a prova persistida indica.
        machine.generations.retry(&root, None);
        assert_eq!(recovery_files(&proven).unwrap(), proof.files);
        assert!(active.is_dir());
        let staged = Uuid::new_v4();
        let staged_path = root.join(format!("engine-{staged}"));
        fs::create_dir(&staged_path).unwrap();
        let temp_selector = stage_engine_selector(&root, staged, 3, epoch).unwrap();
        let SnapshotCapture::Background(write) = machine.begin_snapshot().unwrap() else { panic!("captura esperada"); };
        let mut next = prepare_cleanup_snapshot(&machine, &image).await;
        next.install(2, epoch).unwrap();
        assert!(proven.is_dir(), "prova anterior ainda não liberada por complete");
        next.complete();
        drop(next);
        machine.generations.retry(&root, None);
        assert!(active.is_dir(), "heap ainda aberto pelo escritor em background");
        assert!(staged_path.is_dir());
        write(&mut std::io::sink()).unwrap();
        machine.generations.retry(&root, None);
        assert!(!active.exists());
        assert!(!proven.exists());
        assert!(staged_path.is_dir());
        fs::remove_file(temp_selector).unwrap();
        machine.generations.retry(&root, None);
        assert!(!staged_path.exists());
        assert!(active_engine_dir(&root).unwrap().is_dir());
        drop(machine);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn limpeza_sql_reabre_em_cada_fronteira_de_queda() {
        let (root, machine, image) = cleanup_fixture();
        let epoch = LeaderEpoch { term: 1, node_id: 1 };
        let mut current = stage_checkpoint(&root, 16, File::open(&image).unwrap(), None).unwrap();
        current.select(&root, 2, epoch).unwrap();
        let selected = current.generation;
        drop((machine, current));
        for step in 0..=4 {
            let mut old = stage_checkpoint(&root, 16, File::open(&image).unwrap(), None).unwrap();
            old.published = true;
            let id = old.generation;
            let original = old.path.clone();
            let retired = root.join(format!("{RETIRED_ENGINE_PREFIX}{id}"));
            let archive = root.join(format!("{RETIRED_AUDIT_PREFIX}{id}"));
            let security = fs::read(original.join("security.json")).unwrap();
            drop(old);
            if step >= 1 { assert!(retire_generation(&root, id).unwrap()); }
            if step >= 2 { cassql_catalog::sync_restore_dir(&root).unwrap(); }
            if step >= 3 { fs::remove_file(retired.join("casdata.db")).unwrap(); }
            if step == 4 {
                finish_retired_generation(&root, id).unwrap();
                assert!(!retired.exists());
            }
            let reopened = Machine::for_raft(root.clone(), 16);
            reopened.generations.retry(&root, None);
            reopened.verify_snapshot_startup(Some((2, epoch))).unwrap();
            assert_eq!(reopened.engine().unwrap().data_dir, root.join(format!("engine-{selected}")));
            if step == 0 {
                assert!(original.join("casdata.db").is_file(), "a abertura não leu a prova");
                reopened.generations.mark(&root, Some(selected), None);
                reopened.generations.retry(&root, None);
            }
            assert!(!original.exists() && !retired.exists());
            assert_eq!(fs::read(archive.join("security.json")).unwrap(), security);
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn limpeza_sql_tenta_de_novo_sem_interromper_escrita() {
        let (root, machine, image) = cleanup_fixture();
        let epoch = LeaderEpoch { term: 1, node_id: 1 };
        let mut old = stage_checkpoint(&root, 16, File::open(&image).unwrap(), None).unwrap();
        old.published = true;
        let (id, original) = (old.generation, old.path.clone());
        drop(old);
        assert!(retire_generation(&root, id).unwrap());
        let retired = root.join(format!("{RETIRED_ENGINE_PREFIX}{id}"));
        let archive = root.join(format!("{RETIRED_AUDIT_PREFIX}{id}"));
        #[cfg(windows)]
        let locked = {
            use std::os::windows::fs::OpenOptionsExt;
            OpenOptions::new().read(true).share_mode(1).open(retired.join("casdata.db")).unwrap()
        };
        // Fora do Windows, o diretório no destino força falha no segundo rename.
        fs::create_dir(&archive).unwrap();
        let mut next = prepare_cleanup_snapshot(&machine, &image).await;
        next.install(2, epoch).unwrap();
        next.complete();
        drop(next);
        machine.generations.retry(&root, None);
        assert!(retired.join("security.json").is_file());
        assert!(!original.exists());
        let sql = "CREATE TABLE limpeza (id INT NOT NULL)";
        let engine = machine.engine().unwrap();
        engine.execute_in_session_strict(&mut SessionState::default(), sql).unwrap();
        flush_entry(&engine).unwrap();
        assert!(engine.catalog.lock().unwrap().get_table_in_db("master", "dbo", "limpeza").is_some());
        #[cfg(windows)]
        {
            assert!(retired.join("casdata.db").is_file());
            drop(locked);
        }
        fs::remove_dir(&archive).unwrap();
        machine.generations.retry(&root, None);
        assert!(!retired.exists());
        assert!(archive.join("security.json").is_file());
        drop((engine, machine));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn limpeza_sql_nao_segue_links() {
        let (root, machine, image) = cleanup_fixture();
        let outside = root.with_extension("outside");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("casdata.db"), b"arquivo externo").unwrap();
        let link = root.join(format!("engine-{}", Uuid::new_v4()));
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        #[cfg(windows)]
        {
            let quote = |path: &Path| format!("\"{}\"", path.display());
            let command = format!("mklink /J {} {}", quote(&link), quote(&outside));
            use std::os::windows::process::CommandExt;
            assert!(std::process::Command::new("cmd").args(["/d", "/c"]).raw_arg(command).output().unwrap().status.success());
        }
        // Uma instalação nova recusa um nome inválido; use a seleção já validada para exercitar a coleta.
        fs::rename(&link, root.join("link.fixture")).unwrap();
        let mut candidate = stage_checkpoint(&root, 16, File::open(image).unwrap(), None).unwrap();
        candidate.select(&root, 1, LeaderEpoch { term: 1, node_id: 1 }).unwrap();
        fs::rename(root.join("link.fixture"), &link).unwrap();
        let nested = root.join(format!("engine-{}", Uuid::new_v4()));
        fs::create_dir(&nested).unwrap();
        fs::rename(&link, nested.join("casdata.db")).unwrap();
        machine.generations.mark(&root, Some(candidate.generation), None);
        machine.generations.retry(&root, None);
        assert!(nested.join("casdata.db").symlink_metadata().is_ok());
        fs::rename(nested.join("casdata.db"), &link).unwrap();
        machine.generations.mark(&root, Some(candidate.generation), None);
        machine.generations.retry(&root, None);
        assert!(link.symlink_metadata().is_ok());
        assert!(!nested.exists(), "diretório comum e não referenciado é recolhido");
        assert_eq!(fs::read(outside.join("casdata.db")).unwrap(), b"arquivo externo");
        drop((candidate, machine));
        #[cfg(unix)]
        fs::remove_file(link).unwrap();
        #[cfg(windows)]
        fs::remove_dir(link).unwrap();
        fs::remove_dir_all(root).unwrap();
        fs::remove_dir_all(outside).unwrap();
    }

    #[test]
    fn abertura_sql_preserva_prova_e_recolhe_staging_de_queda() {
        let (root, machine, image) = cleanup_fixture();
        let epoch = LeaderEpoch { term: 1, node_id: 1 };
        let mut active = stage_checkpoint(&root, 16, File::open(&image).unwrap(), None).unwrap();
        active.select(&root, 2, epoch).unwrap();
        let mut proof = machine.prepare_recovery(File::open(&image).unwrap(), epoch).unwrap();
        let generation = proof.checkpoint().unwrap().unwrap();
        proof.preserve_checkpoint();
        drop(proof);
        let abandoned_id = Uuid::new_v4();
        let abandoned = root.join(format!("engine-{abandoned_id}"));
        fs::create_dir(&abandoned).unwrap();
        fs::write(abandoned.join("casdata.db"), b"imagem parcial").unwrap();
        let staged = stage_engine_selector(&root, abandoned_id, 3, epoch).unwrap();
        let proof_selector = stage_engine_selector(&root, generation.generation, 3, epoch).unwrap();
        let active_path = active.path.clone();
        drop((active, machine));
        let reopened = Machine::for_raft(root.clone(), 16);
        reopened.verify_snapshot_startup(Some((2, epoch))).unwrap();
        reopened.mark_generations_on_open(Some(generation.generation));
        assert!(abandoned.is_dir(), "a abertura do estado apenas marca");
        reopened.generations.retry(&root, None);
        assert!(!abandoned.exists());
        assert!(!staged.exists());
        assert!(proof_selector.is_file());
        assert!(active_path.is_dir());
        assert_eq!(recovery_files(&root.join(format!("engine-{}", generation.generation))).unwrap(), generation.files);
        drop(reopened);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn limpeza_sql_descarta_temporarios_conhecidos_e_preserva_auditoria() {
        let (root, machine, image) = cleanup_fixture();
        let mut old = stage_checkpoint(&root, 16, File::open(&image).unwrap(), None).unwrap();
        old.published = true;
        let id = old.generation;
        let path = old.path.clone();
        drop(old);
        assert!(!interrupted_write("msdb_agent.json.tmp.outro") && !interrupted_write("trusted_assemblies.json.tmp.123.outro"));
        let (agent, trusted) = (format!("msdb_agent.json.tmp.{}", Uuid::new_v4()), format!("trusted_assemblies.json.tmp.123.{}", Uuid::new_v4().simple()));
        for name in ["catalog.json.tmp", "catalog_meta.json.tmp", "indexes.json.tmp", "outro.tmp", &agent, &trusted] {
            fs::write(path.join(name), b"gravacao interrompida").unwrap();
        }
        let security = fs::read(path.join("security.json")).unwrap();
        let auth_temps = ["security.json.tmp", "security.json.tmp.123.0123456789abcdef"];
        for name in auth_temps { fs::write(path.join(name), &security).unwrap(); }
        assert!(retire_generation(&root, id).is_err());
        assert!(path.join("outro.tmp").is_file());
        fs::remove_file(path.join("outro.tmp")).unwrap();
        assert!(retire_generation(&root, id).unwrap());
        finish_retired_generation(&root, id).unwrap();
        let archive = root.join(format!("{RETIRED_AUDIT_PREFIX}{id}"));
        for name in auth_temps.into_iter().chain(["security.json"]) {
            let file = archive.join(name);
            assert_eq!(fs::read(&file).unwrap(), security);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                assert_eq!(file.metadata().unwrap().permissions().mode() & 0o077, 0);
            }
            #[cfg(windows)]
            assert!(!cassql_core::private_fs::open_to_users(&file, false));
        }
        assert_eq!(fs::read_dir(&archive).unwrap().count(), 3);
        drop(machine);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn limpeza_sql_avisa_uma_vez_por_geracao_e_motivo() {
        struct Log(Arc<Mutex<Vec<u8>>>);
        impl Write for Log {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> { self.0.lock().unwrap().write(bytes) }
            fn flush(&mut self) -> std::io::Result<()> { Ok(()) }
        }
        let root = std::env::temp_dir().join(format!("cassql_generation_warning_{}", Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        let machine = Machine::for_raft(root.clone(), 16);
        let id = Uuid::new_v4();
        let other = Uuid::new_v4();
        let live = root.join(format!("engine-{id}"));
        let retired = root.join(format!("{RETIRED_ENGINE_PREFIX}{other}"));
        for path in [&live, &retired] {
            fs::create_dir(path).unwrap();
            fs::write(path.join("outro.tmp"), b"preservar").unwrap();
        }
        machine.mark_generations_on_open(None);
        let output = Arc::new(Mutex::new(Vec::new()));
        let writer = output.clone();
        let subscriber = tracing_subscriber::fmt().with_ansi(false).without_time().with_writer(move || Log(writer.clone())).finish();
        tracing::subscriber::with_default(subscriber, || {
            for _ in 0..3 { machine.generations.retry(&root, None); }
            fs::remove_file(retired.join("outro.tmp")).unwrap();
            fs::create_dir(retired.join("casdata.db")).unwrap();
            for _ in 0..3 { machine.generations.retry(&root, None); }
            fs::remove_dir(retired.join("casdata.db")).unwrap();
            machine.generations.retry(&root, None);
        });
        let output = output.lock().unwrap();
        let output = std::str::from_utf8(&output).unwrap();
        assert_eq!(output.matches("Remoção de geração SQL Raft adiada").count(), 3);
        assert_eq!(output.matches("Conteúdo desconhecido").count(), 2);
        assert_eq!(output.matches("não é um arquivo comum").count(), 1);
        assert!(!retired.exists() && live.is_dir());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn staging_sql_repetido_descarta_temporarios_de_motor() {
        let (root, machine, image) = cleanup_fixture();
        for _ in 0..5 {
            let candidate = stage_checkpoint(&root, 16, File::open(&image).unwrap(), None).unwrap();
            let path = candidate.path.clone();
            File::create_new(path.join("catalog_meta.json.tmp")).unwrap();
            drop(candidate);
            assert!(!path.exists());
        }
        drop(machine);
        fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn staging_sql_expirado_retem_vaga_ate_descartar_candidato() {
        let root = std::env::temp_dir().join(format!("cassql_staging_timeout_{}", Uuid::new_v4()));
        let password = cassql_auth::generate_random_sa_password();
        cassql_auth::AuthManager::open_with_sa_password(&root, Some(&password)).unwrap();
        let machine = Machine::new(root.clone(), 16);
        let original = machine.engine().unwrap();
        let path = root.join("input.fixture");
        assert!(machine.capture_snapshot(&mut File::create_new(&path).unwrap()).unwrap());
        let slots = Arc::new(tokio::sync::Semaphore::new(1));
        let session_slot = Arc::new(slots.clone().try_acquire_owned().unwrap());
        let (started, ready) = oneshot::channel();
        let (release, wait_release) = oneshot::channel();
        let expired_path = {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
            let mut prepare = std::pin::pin!(machine.prepare_sql_snapshot(File::open(&path).unwrap(), session_slot.clone(), deadline,
                move |root, pages, input| {
                     let candidate = stage_checkpoint(root, pages, input, None)?;
                    started.send(candidate.path.clone()).unwrap();
                    wait_release.blocking_recv().unwrap();
                    Ok(candidate)
                }));
            let candidate_path = tokio::select! {
                path = tokio::time::timeout(Duration::from_secs(10), ready) => path.unwrap().unwrap(),
                _ = &mut prepare => panic!("staging terminou antes da barreira"),
            };
            assert!(tokio::time::timeout(Duration::from_millis(20), &mut prepare).await.is_err());
            assert!(candidate_path.is_dir());
            // Descarta o futuro como o timeout da sessão RPC, sem cancelar o worker.
            candidate_path
        };
        drop(session_slot);
        assert!(slots.clone().try_acquire_owned().is_err());
        assert!(machine.tds_admission.try_read().is_ok());
        release.send(()).unwrap();

        let next = Arc::new(tokio::time::timeout(Duration::from_secs(10), slots.clone().acquire_owned()).await.unwrap().unwrap());
        assert!(!expired_path.exists());
        assert!(!root.join(ENGINE_SELECTOR).exists());
        assert!(Arc::ptr_eq(&original, &machine.engine().unwrap()));
        // A próxima preparação usa a vaga e pode ser recusada sem afetar o motor anterior.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        let prepared = machine.prepare_snapshot(File::open(&path).unwrap(), next.clone(), deadline).await.unwrap().unwrap();
        drop(prepared);
        assert!(slots.clone().try_acquire_owned().is_err());
        drop(next);
        assert!(slots.try_acquire_owned().is_ok());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn snapshot_sql_troca_motor_sessao_e_aplica_sufixo() {
        use cassql_types::SqlValue;

        let root = std::env::temp_dir().join(format!("cassql_sql_snapshot_{}", Uuid::new_v4()));
        let (base, mut listeners) = (17600..=17619).find_map(|base| {
            let listeners = (base..base + 9).map(|port| std::net::TcpListener::bind(("127.0.0.1", port)))
                .collect::<Result<Vec<_>, _>>().ok()?;
            Some((base, listeners.into_iter().map(Some).collect::<Vec<_>>()))
        }).expect("portas 176xx disponíveis");
        let addr = |offset: usize| SocketAddr::from(([127, 0, 0, 1], base + offset as u16));
        let peers: Vec<_> = (0..3).map(|i| PeerAddr { id: i as u64 + 1, raft_addr: addr(i * 3).to_string() }).collect();
        let bootstrap = cassql_auth::generate_random_sa_password();
        let password = cassql_auth::generate_random_sa_password();
        let secret = DetSeed::fresh().seed.to_vec();
        let (stop, stopped) = watch::channel(false);
        let start = |i: usize, listener: std::net::TcpListener| {
            let options = ClusterOptions { node_id: peers[i].id, listen: peers[i].raft_addr.clone(), peers: peers.clone(),
                dir: root.join(i.to_string()).join("raft"), secret: secret.clone(), heartbeat_ms: 250,
                election_min_ms: 1500, election_max_ms: 3000 };
            let path = root.join(i.to_string());
            let bootstrap = bootstrap.clone();
            async move {
                cassql_auth::AuthManager::open_with_sa_password(&path, Some(&bootstrap)).unwrap();
                let machine = Arc::new(Machine::for_raft(path, 16));
                listener.set_nonblocking(true).unwrap();
                let node = ClusterNode::start_with_listener(options, machine.clone(), tokio::net::TcpListener::from_std(listener).unwrap()).await.unwrap();
                 Arc::new(Backend { node: Arc::new(node), machine, routing: None, sharding: None })
            }
        };
        let (first, second) = tokio::join!(start(0, listeners[0].take().unwrap()), start(1, listeners[3].take().unwrap()));
        let wait = Duration::from_secs(35);
        let writer = tokio::time::timeout(wait, async {
            loop {
                for backend in [&first, &second] {
                    if backend.node.is_leader() && backend.node.authorize_read(Duration::from_millis(400)).await.is_ok() { return backend; }
                }
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
        }).await.unwrap();
        let life = Arc::new(Uuid::new_v4());
        let principal = writer.machine.engine().unwrap().auth.get_login("sa").unwrap().principal_id;
        let mut session = SessionState { cluster_principal_id: Some(principal), ..Default::default() };
        for sql in ["CREATE TABLE t(v int)".to_owned(), "INSERT t VALUES(1)".into(),
            format!("CREATE LOGIN reader WITH PASSWORD='{}'", password.replace('\'', "''")),
            "CREATE USER reader FOR LOGIN reader".into(), "GRANT SELECT ON dbo.t TO reader".into(),
            "EXEC msdb.dbo.sp_add_job @job_name=N'carga'".into(),
            "EXEC msdb.dbo.sp_add_jobstep @job_name=N'carga', @step_name=N'um', @command=N'INSERT t VALUES(7)', @on_success_action=3".into(),
            "EXEC msdb.dbo.sp_add_jobstep @job_name=N'carga', @step_name=N'dois', @command=N'INSERT t VALUES(9)'".into(),
            "EXEC msdb.dbo.sp_start_job @job_name=N'carga'".into()]
        { writer.batch(&life, &mut session, sql, false).await.unwrap(); }
        writer.run_agent_tick().await.unwrap();
        let now = chrono::Utc::now();
        let cursor = writer.machine.engine().unwrap().agent.lock().unwrap().next_raft_work(now).unwrap();
        writer.node.request_snapshot().await.unwrap();
        tokio::time::timeout(wait, async {
            while !fs::read_dir(writer.machine.data_dir.join("raft")).unwrap().flatten().any(|entry| {
                let name = entry.file_name();
                name.to_str().is_some_and(|name| name.starts_with("snapshot-") && name.ends_with(".raft"))
            }) { tokio::time::sleep(Duration::from_millis(40)).await; }
        }).await.unwrap();
        tokio::time::timeout(wait, async {
            while !writer.machine.data_dir.join("raft/log-alt.raft").is_file() {
                writer.node.request_snapshot().await.unwrap();
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }).await.unwrap();
        writer.batch(&life, &mut session, "INSERT t VALUES(2)".into(), false).await.unwrap();

        let follower_path = root.join("2");
        cassql_auth::AuthManager::open_with_sa_password(&follower_path, Some(&bootstrap)).unwrap();
        let follower_machine = Arc::new(Machine::for_raft(follower_path.clone(), 16));
        let old = Arc::downgrade(&follower_machine.engine().unwrap());
        // A sessão entra no heap anterior antes de iniciar o consenso do seguidor.
        let tds = TdsServer::prepare_cluster(cassql_net::server::TdsServerConfig { listen_addr: "127.0.0.1".into(),
            port: addr(8).port(), require_auth: true, ..Default::default() });
        drop(listeners[8].take());
        let tds = tds.await.unwrap();
        // A fixture usa a mesma admissão do listener normal; só o logon inicial dispensa ReadIndex.
        struct FixtureSql { machine: Arc<Machine>, backend: OnceLock<Arc<Backend>> }
        impl ClusterSql for FixtureSql {
            fn batch<'a>(&'a self, life: &'a Arc<Uuid>, session: &'a mut SessionState, sql: String, ro: bool) -> ClusterBatch<'a> {
                self.backend.get().unwrap().batch(life, session, sql, ro)
            }
            fn rpc<'a>(&'a self, life: &'a Arc<Uuid>, session: &'a mut SessionState, rpc: ClusterRpc, ro: bool) -> ClusterBatch<'a> {
                self.backend.get().unwrap().rpc(life, session, rpc, ro)
            }
            fn prepare(&self, sql: &str, declarations: &str, ro: bool) -> CasResult<()> {
                self.backend.get().unwrap().prepare(sql, declarations, ro)
            }
            fn login<'a>(&'a self, name: &'a str, password: &'a str) -> ClusterLogin<'a> {
                if let Some(backend) = self.backend.get() { return backend.login(name, password); }
                Box::pin(async move {
                    self.machine.engine()?.auth.authenticate_cluster(name, password)
                })
            }
        }
        let net_machine = follower_machine.clone();
        let admissions = follower_machine.tds.clone();
        let sql = Arc::new(FixtureSql { machine: follower_machine.clone(), backend: OnceLock::new() });
        let serving = tokio::spawn(tds.run_cluster(ClusterTds { sql: sql.clone(), read_only: true }, admissions,
            move || net_machine.connection_engine(), stopped.clone()));
        let (mut stale, _) = connect_as(addr(8), "sa", &bootstrap).await;

        let listener = listeners[6].take().unwrap();
        listener.set_nonblocking(true).unwrap();
        let options = ClusterOptions { node_id: 3, listen: peers[2].raft_addr.clone(), peers: peers.clone(), dir: follower_path.join("raft"),
            secret, heartbeat_ms: 250, election_min_ms: 1500, election_max_ms: 3000 };
        let reopen_options = options.clone();
        let node = ClusterNode::start_with_listener(options, follower_machine.clone(), tokio::net::TcpListener::from_std(listener).unwrap()).await.unwrap();
        tokio::time::timeout(wait, async {
            while !follower_path.join(ENGINE_SELECTOR).is_file() { tokio::time::sleep(Duration::from_millis(40)).await; }
        }).await.unwrap();
         let backend = Arc::new(Backend { node: Arc::new(node), machine: follower_machine.clone(), routing: None, sharding: None });
        assert!(sql.backend.set(backend.clone()).is_ok());
        backend.node.authorize_read(wait).await.unwrap();
        assert!(old.upgrade().is_none());
        assert!(tokio::time::timeout(wait, cassql_tds::read_packet_async(&mut stale)).await.unwrap().is_err());
        let engine = follower_machine.engine().unwrap();
        assert!(engine.agent.lock().unwrap().next_raft_work(now) == Some(cursor));
        let login = backend.login("reader", &password).await.unwrap();
        let mut reader = SessionState { login_name: login.login_name, cluster_principal_id: Some(login.principal_id), ..Default::default() };
        let rows = backend.batch(&life, &mut reader, "SELECT v FROM t ORDER BY v".into(), true).await.unwrap().typed_rows;
        assert_eq!(rows, vec![vec![SqlValue::I32(1)], vec![SqlValue::I32(2)], vec![SqlValue::I32(7)]]);
        drop(engine);
        let (mut client, _) = connect_as(addr(8), "reader", &password).await;
        assert_eq!(batch_with_descriptor(&mut client, "SELECT v FROM t", [0; 8]).await[0], cassql_tds::TOKEN_COLMETADATA);
        assert_eq!(batch_with_descriptor(&mut client, "SELECT v FROM t WHERE v = 2", [0; 8]).await[0], cassql_tds::TOKEN_COLMETADATA);

        let selector_before = fs::read(follower_path.join(ENGINE_SELECTOR)).unwrap();
        let legacy_audit = follower_path.join("security_audit.log");
        let audit_size = fs::metadata(&legacy_audit).unwrap().len();
        let active_audit = follower_machine.engine().unwrap().auth.audit_log_path().to_path_buf();
        assert_eq!(active_audit, active_engine_dir(&follower_path).unwrap().join("security_audit.log"));
        writer.batch(&life, &mut session, "CREATE ROLE relatorios".into(), false).await.unwrap();
        backend.node.authorize_read(wait).await.unwrap();
        let active_audit_size = fs::metadata(&active_audit).unwrap().len();
        assert!(active_audit_size > 0);
        for _ in 0..3 { fs::create_dir(follower_path.join(format!("engine-{}", Uuid::new_v4()))).unwrap(); }
        follower_machine.generations.retry(&follower_path, None);
        assert_eq!(fs::read(follower_path.join(ENGINE_SELECTOR)).unwrap(), selector_before);
        assert_eq!(fs::metadata(legacy_audit).unwrap().len(), audit_size);
        assert_eq!(fs::metadata(active_audit).unwrap().len(), active_audit_size);
        assert_eq!(batch_with_descriptor(&mut client, "SELECT v FROM t", [0; 8]).await[0], cassql_tds::TOKEN_COLMETADATA);
        backend.node.request_snapshot().await.unwrap();
        tokio::time::timeout(wait, async {
            loop {
                backend.node.request_snapshot().await.unwrap();
                if fs::metadata(follower_path.join("raft/log-alt.raft")).unwrap().len() == 0 { break; }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }).await.expect("purga local com gerações SQL ainda retidas");

        stop.send_replace(true);
        serving.await.unwrap().unwrap();
        drop(sql);
        let backend = Arc::try_unwrap(backend).ok().unwrap();
        Arc::try_unwrap(backend.node).ok().unwrap().shutdown().await.unwrap();
        checkpoint_clean(&follower_machine).unwrap();
        drop((follower_machine, backend.machine));
        let identity = || Identity { node_id: 3, peers: (0..3).map(|i| (i as u64 + 1, (addr(i * 3), addr(i * 3 + 1)))).collect(), shards: None };
        let directory = DataDirectory::lock(&follower_path).unwrap();
        NodeDirectory { path: &follower_path, marker: Marker { identity: identity(), clean: None, peer_tls_required: false, bootstrap_v4: false }, startup: Startup::Clean }.mark_clean().unwrap();
        assert!(NodeDirectory::open(&directory, identity(), None, false).is_ok());
        let reopened = Arc::new(Machine::for_raft(follower_path, 16));
        let restarted = ClusterNode::start(reopen_options, reopened.clone()).await.unwrap();
        tokio::time::timeout(wait, async {
            while restarted.authorize_read(Duration::from_millis(500)).await.is_err() {
                tokio::time::sleep(Duration::from_millis(40)).await;
            }
        }).await.unwrap();
        assert!(reopened.engine().unwrap().auth.authenticate_cluster("reader", &password).is_ok());
        assert!(reopened.engine().unwrap().agent.lock().unwrap().next_raft_work(now) == Some(cursor));
        restarted.shutdown().await.unwrap();
        for backend in [first, second] {
            let backend = Arc::try_unwrap(backend).ok().unwrap();
            Arc::try_unwrap(backend.node).ok().unwrap().shutdown().await.unwrap();
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn corte_do_seguidor_confere_begin_remoto_antes_de_parar() {
        let (base, listeners) = (17645..=17692).find_map(|base| {
            let sockets = (base..base + 3).map(|port| std::net::TcpListener::bind(("127.0.0.1", port)))
                .collect::<Result<Vec<_>, _>>().ok()?;
            Some((base, sockets))
        }).expect("portas 176xx disponíveis");
        let peers: Vec<_> = (1..=3).map(|id| PeerAddr { id, raft_addr: format!("127.0.0.1:{}", base + id as u16 - 1) }).collect();
        let root = std::env::temp_dir().join(format!("cassql_follower_cut_{}", Uuid::new_v4()));
        let password = cassql_auth::generate_random_sa_password();
        let secret = DetSeed::fresh().seed.to_vec();
        let mut nodes = Vec::new();
        for (peer, listener) in peers.iter().zip(listeners) {
            let path = root.join(peer.id.to_string());
            cassql_auth::AuthManager::open_with_sa_password(&path, Some(&password)).unwrap();
            let machine = Arc::new(Machine::new(path.clone(), 16));
            listener.set_nonblocking(true).unwrap();
            let node = ClusterNode::start_with_listener(ClusterOptions {
                node_id: peer.id, listen: peer.raft_addr.clone(), peers: peers.clone(),
                dir: path.join("raft"), secret: secret.clone(), heartbeat_ms: 150,
                election_min_ms: 650, election_max_ms: 1300,
            }, machine.clone(), tokio::net::TcpListener::from_std(listener).unwrap()).await.unwrap();
             nodes.push(Backend { node: Arc::new(node), machine, routing: None, sharding: None });
        }
        let limit = Duration::from_secs(10);
        let leader = tokio::time::timeout(limit, async {
            loop {
                for (index, backend) in nodes.iter().enumerate() {
                    if backend.node.leader_epoch().is_some()
                        && backend.node.authorize_read(Duration::from_millis(300)).await.is_ok()
                    {
                        return index;
                    }
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        }).await.unwrap();
        let follower = (leader + 1) % nodes.len();
        let writer = &nodes[leader];
        let reader = &nodes[follower];
        let life = Arc::new(Uuid::new_v4());
        let id = writer.machine.engine().unwrap().auth.get_login("sa").unwrap().principal_id;
        let mut session = SessionState { cluster_principal_id: Some(id), ..Default::default() };

        reader.node.authorize_read(limit).await.unwrap();
        assert!(reader.transactions_drained().unwrap());
        // O BEGIN remoto entra depois da primeira conferência e antes do corte.
        writer.batch(&life, &mut session, "BEGIN TRANSACTION".into(), false).await.unwrap();
        reader.node.authorize_read(limit).await.unwrap();
        assert!(tokio::time::timeout(limit, reader.cut_drained_transactions()).await.unwrap().unwrap().is_none());
        writer.batch(&life, &mut session, "ROLLBACK".into(), false).await.unwrap();
        reader.node.authorize_read(limit).await.unwrap();
        assert!(reader.transactions_drained().unwrap());

        let (started, running) = oneshot::channel();
        let (release, wait_release) = oneshot::channel();
        let worker = reader.read_on_machine(move |machine| {
            started.send(()).unwrap();
            wait_release.blocking_recv().map_err(|_| unclean())?;
            machine.engine()?;
            Ok(())
        });
        {
            let mut worker = std::pin::pin!(worker);
            tokio::select! {
                started = tokio::time::timeout(limit, running) => started.unwrap().unwrap(),
                result = &mut worker => panic!("worker encerrou antes do cancelamento: {result:?}"),
            }
            // Sai do escopo com a tarefa bloqueante em execução, como no cancelamento TDS.
        }
        assert!(reader.prepare_shutdown(Duration::from_millis(50)).await.is_err());

        let mut read_session = SessionState { cluster_principal_id: Some(id), ..Default::default() };
        let result = reader.batch(&life, &mut read_session, "SELECT 1".into(), true).await.unwrap();
        assert_eq!(result.typed_rows, vec![vec![cassql_types::SqlValue::I32(1)]]);
        release.send(()).unwrap();

        let guards = reader.prepare_shutdown(limit).await.unwrap();
        assert!(matches!(reader.authorize_session(&read_session, true).await, Err(CasError::Sql { number: 976, .. })));
        // Os outros dois nós ainda podem confirmar; o nó em corte não admite esse BEGIN.
        writer.batch(&life, &mut session, "BEGIN TRANSACTION".into(), false).await.unwrap();
        assert!(reader.transactions_drained().unwrap());
        let Backend { node, machine, .. } = nodes.remove(follower);
        Arc::try_unwrap(node).ok().unwrap().shutdown().await.unwrap();
        drop(guards);
        let machine = Arc::try_unwrap(machine).ok().unwrap();
        checkpoint_clean(&machine).unwrap();

        let writer = &nodes[if follower < leader { leader - 1 } else { leader }];
        writer.batch(&life, &mut session, "ROLLBACK".into(), false).await.unwrap();
        for Backend { node, .. } in nodes {
            Arc::try_unwrap(node).ok().unwrap().shutdown().await.unwrap();
        }
    }

    #[test]
    fn isolamento_recomeca_quando_o_lider_muda() {
        let start = tokio::time::Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);
        let status = |leader, quorum_recent| cassql_cluster::ClusterStatus { group_id: [0; 16], node_id: 2, leader, term: 1, committed: None,
            quorum_committed: None, applied: None, quorum_recent, members: Vec::new() };
        let alone = isolated_since(None, &status(None, None), at(0));
        assert_eq!(alone, Some((None, at(0))));
        assert_eq!(isolated_since(alone, &status(None, None), at(2)), Some((None, at(0))), "o mandato sobe a cada tentativa, e a contagem segue");
        assert_eq!(isolated_since(alone, &status(Some(1), None), at(2)), None, "outro líder responde");
        assert_eq!(isolated_since(alone, &status(Some(2), Some(true)), at(2)), None, "este nó lidera com a maioria");
        assert_eq!(isolated_since(alone, &status(Some(2), Some(false)), at(3)), Some((Some(2), at(3))), "assumir exigiu a maioria");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn seguidor_para_com_transacao_aberta_no_lider_e_lider_sem_quorum_recusa() {
        let root = std::env::temp_dir().join(format!("cassql_follower_stop_{}", Uuid::new_v4()));
        let (base, sockets) = (17630..=17644).find_map(|base| {
            let sockets = (base..base + 6).map(|port| std::net::TcpListener::bind(("127.0.0.1", port)))
                .collect::<Result<Vec<_>, _>>().ok()?;
            Some((base, sockets))
        }).expect("portas 176xx disponíveis");
        let addr = |offset| SocketAddr::from(([127, 0, 0, 1], base + offset));
        let peers: Vec<_> = (0..2).map(|i| cassql_core::ClusterPeer {
            id: i + 1, raft_addr: addr(i as u16 * 3).to_string(), tds_addr: addr(i as u16 * 3 + 1).to_string(),
        }).collect();
        fs::create_dir_all(&root).unwrap();
        let secret = root.join("secret");
        fs::write(&secret, DetSeed::fresh().seed).unwrap();
        let password = cassql_auth::generate_random_sa_password();
        let mut nodes = Vec::new();
        drop(sockets);

        for peer in &peers {
            let offset = (peer.id as u16 - 1) * 3;
            let cfg = ServerConfig {
                data_dir: root.join(peer.id.to_string()), log_dir: root.join("logs"), port: addr(offset + 1).port(),
                cluster: cassql_core::ClusterConfig {
                    mode: cassql_core::ClusterMode::Raft, node_id: peer.id, raft_listen: peer.raft_addr.clone(),
                    peers: peers.clone(), secret_file: Some(secret.clone()), ..Default::default()
                },
                ..Default::default()
            };
            let (stop, stopped) = watch::channel(0);
            let (armed, rearmed) = watch::channel(0);
            let bootstrap = password.clone();
            let handle = tokio::spawn(async move {
                let directory = DataDirectory::lock(&cfg.data_dir).unwrap();
                let cli = super::super::Cli::parse_from(["cassql", "--bootstrap-raft"]);
                let mut request = 0;
                run_until_shutdown(&cli, &cfg, &directory, Some(&bootstrap), || {
                    request += 1;
                    armed.send_replace(request);
                    let mut stopped = stopped.clone();
                    async move {
                        stopped.wait_for(|count| *count >= request).await.map_err(|_| unclean())?;
                        Ok(ShutdownSignal::CtrlC)
                    }
                }).await
            });
            nodes.push((stop, rearmed, handle));
        }

        let (mut first, _) = connect_as(addr(1), "sa", &password).await;
        let (mut second, _) = connect_as(addr(4), "sa", &password).await;
        let begin = batch_with_descriptor(&mut first, "BEGIN TRANSACTION", [0; 8]).await;
        let (leader, follower, begin) = if begin[0] == cassql_tds::TOKEN_ERROR {
            let begin = batch_with_descriptor(&mut second, "BEGIN TRANSACTION", [0; 8]).await;
            (1, 0, begin)
        } else {
            (0, 1, begin)
        };
        assert_eq!(begin[..5], [cassql_tds::TOKEN_ENVCHANGE, 11, 0, 8, 8]);
        assert_ne!(begin[5..13], [0; 8]);
        // A transação aberta é só do líder: o seguidor para e grava o selo.
        let (stop, rearmed, handle) = nodes.remove(follower);
        let request = *rearmed.borrow();
        stop.send(request).unwrap();
        tokio::time::timeout(Duration::from_secs(20), handle).await.unwrap().unwrap().unwrap();
        let marker: Marker = serde_json::from_reader(File::open(root.join((follower + 1).to_string()).join(MODE_MARKER)).unwrap()).unwrap();
        assert!(marker.clean.is_some());

        // O líder de dois nós perdeu o quórum: com a transação aberta, recusa a parada e aceita um novo pedido.
        let (stop, mut rearmed, handle) = nodes.pop().unwrap();
        let request = *rearmed.borrow();
        stop.send(request).unwrap();
        tokio::time::timeout(Duration::from_secs(20), rearmed.wait_for(|count| *count > request)).await.unwrap().unwrap();
        // Sem a transação, para mesmo sem quórum, e sem selo: a próxima abertura é a recuperação.
        drop((first, second));
        stop.send(request + 1).unwrap();
        tokio::time::timeout(Duration::from_secs(20), handle).await.unwrap().unwrap().unwrap();
        let marker: Marker = serde_json::from_reader(File::open(root.join((leader + 1).to_string()).join(MODE_MARKER)).unwrap()).unwrap();
        assert!(marker.clean.is_none());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn reinicio_limpo_e_fallback_somente_leitura() {
        let root = std::env::temp_dir().join(format!("cassql_restart_{}", Uuid::new_v4()));
        let (base, sockets) = (17650..=17695).find_map(|base| {
            let sockets = (base..base + 5).map(|port| std::net::TcpListener::bind(("127.0.0.1", port)))
                .collect::<Result<Vec<_>, _>>().ok()?;
            Some((base, sockets))
        }).expect("portas 176xx disponíveis");
        let addr = |offset: u16| SocketAddr::from(([127, 0, 0, 1], base + offset));
        let data = root.join("data");
        let secret = root.join("secret");
        let wrong_secret = root.join("wrong-secret");
        fs::create_dir_all(&root).unwrap();
        let password = cassql_auth::generate_random_sa_password();
        fs::write(&secret, DetSeed::fresh().seed).unwrap();
        fs::write(&wrong_secret, DetSeed::fresh().seed).unwrap();
        let invalid_cert = root.join("invalid-cert.pem");
        fs::write(&invalid_cert, "conteúdo sem bloco PEM").unwrap();
        let cfg = ServerConfig {
            data_dir: data.clone(), log_dir: root.join("logs"), port: addr(1).port(),
            cluster: cassql_core::ClusterConfig {
                mode: cassql_core::ClusterMode::Raft, node_id: 1, raft_listen: addr(0).to_string(),
                peers: vec![cassql_core::ClusterPeer { id: 1, raft_addr: addr(0).to_string(), tds_addr: addr(1).to_string() }],
                secret_file: Some(secret), gateway_rw_listen: Some(addr(3).to_string()), gateway_ro_listen: Some(addr(4).to_string()),
                ..Default::default()
            },
            ..Default::default()
        };
        drop(sockets);

        async fn batch(stream: &mut TcpStream, sql: &str) -> Vec<u8> {
            batch_with_descriptor(stream, sql, [0; 8]).await
        }

        let mut previous_spid = 0;
        for restart in [false, true] {
            let cli = super::super::Cli::parse_from(["cassql"]);
            if restart {
                let directory = DataDirectory::lock(&data).unwrap();
                let marker = || fs::read(data.join(MODE_MARKER)).unwrap();
                let clean = marker();
                let stop = std::future::pending::<CasResult<ShutdownSignal>>;
                let mut wrong_cfg = cfg.clone();
                wrong_cfg.cluster.secret_file = Some(wrong_secret.clone());
                assert!(matches!(run_until_shutdown(&cli, &wrong_cfg, &directory, None, stop).await, Err(CasError::Storage(_))));
                assert_eq!(marker(), clean);

                let invalid_tls = super::super::Cli {
                    tls_cert: Some(invalid_cert.clone()), tls_key: Some(root.join("absent-key.pem")),
                    ..super::super::Cli::parse_from(["cassql"])
                };
                assert!(matches!(run_until_shutdown(&invalid_tls, &cfg, &directory, None, stop).await, Err(CasError::Invalid(message)) if message.contains("PEM")));
                assert_eq!(marker(), clean);

                for port in [0, 1, 2, 3, 4] {
                    let busy = std::net::TcpListener::bind(addr(port)).unwrap();
                    assert!(matches!(run_until_shutdown(&cli, &cfg, &directory, None, stop).await, Err(CasError::Io(_))));
                    assert_eq!(marker(), clean);
                    drop(busy);
                }
            }
            let (stop, stopped) = watch::channel(false);
            let server_cfg = cfg.clone();
            let bootstrap = (!restart).then(|| password.clone());
            let directory = DataDirectory::lock(&data).unwrap();
            let standalone = ServerConfig { cluster: Default::default(), ..cfg.clone() };
            assert!(matches!(super::super::run_server(&cli, &standalone), Err(CasError::Storage(message)) if message.contains("em uso")));
            let server = tokio::spawn(async move {
                let server_cli = super::super::Cli::parse_from(["cassql", "--bootstrap-raft"]);
                run_until_shutdown(&server_cli, &server_cfg, &directory, bootstrap.as_deref(), || {
                    let mut stopped = stopped.clone();
                    async move {
                        stopped.wait_for(|value| *value).await.map_err(|_| unclean())?;
                        Ok(ShutdownSignal::CtrlC)
                    }
                }).await
            });
            let (mut rw, spid) = connect_as(addr(3), "sa", &password).await;
            let (mut ro, _) = connect_as(addr(4), "sa", &password).await;
            assert!(matches!(super::super::run_server(&cli, &standalone), Err(CasError::Storage(message)) if message.contains("em uso")));
            if !restart {
                assert_ne!(batch(&mut rw, "CREATE TABLE t(v int)").await[0], cassql_tds::TOKEN_ERROR);
                assert_ne!(batch(&mut rw, "INSERT t VALUES(177)").await[0], cassql_tds::TOKEN_ERROR);
                let begin = batch(&mut rw, "BEGIN TRANSACTION").await;
                assert_eq!(begin[..5], [cassql_tds::TOKEN_ENVCHANGE, 11, 0, 8, 8]);
                let descriptor: [u8; 8] = begin[5..13].try_into().unwrap();
                let (mut other, _) = connect_as(addr(3), "sa", &password).await;
                let other_begin = batch(&mut other, "BEGIN TRANSACTION").await;
                assert_eq!(other_begin[..5], begin[..5]);
                let other_descriptor: [u8; 8] = other_begin[5..13].try_into().unwrap();
                assert_ne!(descriptor, other_descriptor);
                let wrong_connection = batch_with_descriptor(&mut other, "SELECT 1", descriptor).await;
                assert_eq!(&wrong_connection[3..7], &40510i32.to_le_bytes());
                let skipped = batch_with_status(&mut other, "SELECT 1", other_descriptor,
                    cassql_tds::STATUS_RESET_CONNECTION_SKIP_TRAN).await;
                assert_eq!(skipped[..6], [cassql_tds::TOKEN_ENVCHANGE, 3, 0, 18, 0, 0]);
                assert_eq!(skipped[6], cassql_tds::TOKEN_COLMETADATA);
                let other_commit = batch_with_descriptor(&mut other, "COMMIT", other_descriptor).await;
                assert_eq!(other_commit[6..14], other_descriptor);
                let ended = batch_with_descriptor(&mut other, "SELECT 1", other_descriptor).await;
                assert_eq!(&ended[3..7], &40510i32.to_le_bytes());
                let update = "UPDATE t SET v = 178";
                let rejected = batch(&mut rw, update).await;
                assert_eq!(&rejected[3..7], &40510i32.to_le_bytes());
                let updated = batch_with_descriptor(&mut rw, update, descriptor).await;
                assert_ne!(updated[0], cassql_tds::TOKEN_ERROR);
                let visible = batch(&mut ro, "SELECT v FROM t").await;
                assert!(visible.windows(4).any(|window| window == 177i32.to_le_bytes()));

                // O reset comum deve desfazer a alteração e continuar o lote sem descritor.
                let reset = batch_with_status(&mut rw, "SELECT v FROM t", [0; 8], cassql_tds::STATUS_RESET_CONNECTION).await;
                assert_eq!(reset[..5], [cassql_tds::TOKEN_ENVCHANGE, 11, 0, 10, 0]);
                assert_eq!(reset[6..14], descriptor);
                assert_eq!(reset[14..20], [cassql_tds::TOKEN_ENVCHANGE, 3, 0, 18, 0, 0]);
                assert!(reset[20..].windows(4).any(|window| window == 177i32.to_le_bytes()));
                let after_reset = batch_with_descriptor(&mut rw, "SELECT 1", descriptor).await;
                assert_eq!(&after_reset[3..7], &40510i32.to_le_bytes());
                previous_spid = spid;

                let app_password = cassql_auth::generate_random_sa_password();
                let create = format!("CREATE LOGIN app_reader WITH PASSWORD = '{}'", app_password.replace('\'', "''"));
                for sql in [create.as_str(), "CREATE USER app_reader FOR LOGIN app_reader", "CREATE ROLE readers",
                    "ALTER ROLE readers ADD MEMBER app_reader", "GRANT SELECT ON dbo.t TO readers",
                    "ALTER LOGIN app_reader WITH CHECK_POLICY = OFF"] {
                    assert_ne!(batch(&mut rw, sql).await[0], cassql_tds::TOKEN_ERROR);
                }
                let (mut app, _) = connect_as(addr(4), "app_reader", &app_password).await;
                assert_eq!(batch(&mut app, "SELECT v FROM t").await[0], cassql_tds::TOKEN_COLMETADATA);
                let (mut app_rw, _) = connect_as(addr(3), "app_reader", &app_password).await;
                let denied = batch(&mut app_rw, "EXEC msdb.dbo.sp_add_job @job_name = N'carga'").await;
                assert_eq!(&denied[3..7], &15247i32.to_le_bytes());
                let new_password = cassql_auth::generate_random_sa_password();
                let alter = format!("ALTER LOGIN app_reader WITH PASSWORD = '{}', NAME = sa", new_password.replace('\'', "''"));
                let rejected = batch(&mut rw, &alter).await;
                assert_eq!(&rejected[3..7], &15025i32.to_le_bytes());
                let password_wire: Vec<_> = new_password.encode_utf16().flat_map(u16::to_le_bytes).collect();
                assert!(!rejected.windows(password_wire.len()).any(|bytes| bytes == password_wire));
                let (mut app_again, _) = connect_as(addr(4), "app_reader", &app_password).await;
                assert_eq!(batch(&mut app_again, "SELECT v FROM t").await[0], cassql_tds::TOKEN_COLMETADATA);
                assert_ne!(batch(&mut rw, "REVOKE SELECT ON dbo.t FROM readers").await[0], cassql_tds::TOKEN_ERROR);
                assert_eq!(&batch(&mut app, "SELECT v FROM t").await[3..7], &229i32.to_le_bytes());
                assert_ne!(batch(&mut rw, "DENY CONNECT SQL TO app_reader").await[0], cassql_tds::TOKEN_ERROR);
                assert_eq!(&batch(&mut app, "SELECT v FROM t").await[3..7], &18456i32.to_le_bytes());
                assert_ne!(batch(&mut rw, "DROP LOGIN app_reader").await[0], cassql_tds::TOKEN_ERROR);
                assert_ne!(batch(&mut rw, &create).await[0], cassql_tds::TOKEN_ERROR);
                let (mut recreated, _) = connect_as(addr(4), "app_reader", &app_password).await;
                assert_ne!(batch(&mut rw, "GRANT SELECT ON dbo.t TO readers").await[0], cassql_tds::TOKEN_ERROR);
                assert_eq!(&batch(&mut recreated, "SELECT v FROM t").await[3..7], &229i32.to_le_bytes());
                assert_eq!(&batch(&mut app, "SELECT v FROM t").await[3..7], &18456i32.to_le_bytes());
            }
            let rows = batch(&mut ro, "SELECT v FROM t ORDER BY v").await;
            assert_eq!(rows[0], cassql_tds::TOKEN_COLMETADATA);
            assert!(rows.windows(4).any(|window| window == 177i32.to_le_bytes()));
            let rejected = batch(&mut ro, "INSERT t VALUES(178)").await;
            assert_eq!(rejected[0], cassql_tds::TOKEN_ERROR);
            assert_eq!(&rejected[3..7], &3906i32.to_le_bytes());
            assert_eq!(batch(&mut rw, "SELECT v FROM t ORDER BY v").await, rows);
            if restart {
                assert_ne!(batch(&mut rw, "INSERT t VALUES(179)").await[0], cassql_tds::TOKEN_ERROR);
                let rows = batch(&mut ro, "SELECT v FROM t ORDER BY v").await;
                assert!(rows.windows(4).any(|window| window == 179i32.to_le_bytes()));
                let begin = batch(&mut rw, "BEGIN TRANSACTION").await;
                assert_eq!(begin[..5], [cassql_tds::TOKEN_ENVCHANGE, 11, 0, 8, 8]);
                assert_ne!(spid, 0);
                assert_eq!(spid, previous_spid);
                // A sessão fica aberta: a parada do líder precisa desfazer a transação dela.
            }
            stop.send(true).unwrap();
            tokio::time::timeout(Duration::from_secs(30), server).await.unwrap().unwrap().unwrap();
            drop((rw, ro));
            let marker: Marker = serde_json::from_reader(File::open(data.join(MODE_MARKER)).unwrap()).unwrap();
            assert!(marker.clean.is_some());
        }

        let directory = DataDirectory::lock(&data).unwrap();
        assert!(matches!(directory.validate_standalone(), Err(CasError::Invalid(_))));
        let wrong = Identity { node_id: 2, peers: BTreeMap::from([(1, (addr(0), addr(1)))]), shards: None };
        assert!(matches!(NodeDirectory::open(&directory, wrong, None, false), Err(CasError::Invalid(_))));
        let wrong = Identity { node_id: 1, peers: BTreeMap::from([(1, (addr(0), addr(2)))]), shards: None };
        assert!(matches!(NodeDirectory::open(&directory, wrong, None, false), Err(CasError::Invalid(_))));
        // Uma troca ou perda de metadados não pode ser tratada como bootstrap.
        fs::rename(data.join("raft/hard.raft"), data.join("hard.raft.original")).unwrap();
        let identity = Identity { node_id: 1, peers: BTreeMap::from([(1, (addr(0), addr(1)))]), shards: None };
        assert!(matches!(NodeDirectory::open(&directory, identity, None, false), Err(CasError::Storage(_))));
        drop(directory);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn rpc_raft_preserva_tipos_e_le_comando_legado() {
        use cassql_types::{SqlType, SqlValue};

        let id = Uuid::new_v4();
        let seed = DetSeed::fresh();
        let bytes = serde_json::to_vec(&serde_json::json!({ "id": id, "login": "sa", "sql": "SELECT 1", "seed": seed })).unwrap();
        let legacy: Command = serde_json::from_slice(&bytes).unwrap();
        assert!(legacy.rpc.is_none());

        let path = std::env::temp_dir().join(format!("cassql_legacy_replay_{id}"));
        let password = cassql_auth::generate_random_sa_password();
        cassql_auth::AuthManager::open_with_sa_password(&path, Some(&password)).unwrap();
        let machine = Machine::new(path.clone(), 32);
        let (reply, mut received) = oneshot::channel();
        machine.pending.lock().unwrap().insert(id, reply);
        machine.apply(1, &bytes);
        let (index, (result, transaction), _) = received.try_recv().unwrap();
        assert!(transaction.is_none());
        drop(machine);
        fs::remove_dir_all(path).unwrap();
        assert_eq!(index, 1);
        assert_eq!(result.unwrap().typed_rows, vec![vec![SqlValue::I32(1)]]);

        let value = SqlValue::Decimal { value: 12_345_678_901_234_567_890_123_456_789_012_345_678i128, scale: 2 };
        let rpc = RpcParameters {
            declarations: "@amount decimal(38,2), @flag float".into(),
            args: vec![
                ("".into(), SqlType::Decimal { precision: 38, scale: 2 }, value.clone()),
                ("@FLAG".into(), SqlType::Float { n: 53 }, SqlValue::F64(-0.0)),
            ],
        };
        let cmd = Command { rpc: Some(rpc), sql: "SELECT @amount, @flag".into(), ..legacy };
        let cmd: Command = serde_json::from_slice(&serde_json::to_vec(&cmd).unwrap()).unwrap();
        let mut session = SessionState::default();
        let validation = cmd.rpc.as_ref().map(RpcValidation::Execute);
        validate_batch(&cmd.sql, validation, false, &mut session).unwrap();
        assert_eq!(session.variables["@amount"], value);
        assert!(matches!(session.variables["@flag"], SqlValue::F64(x) if x.to_bits() == (-0.0f64).to_bits()));
        for sql in ["SELECT @@SPID", "SELECT @undeclared", "CREATE TABLE t(id int)"] {
            assert!(matches!(validate_batch(sql, validation, false, &mut SessionState::default()),
                Err(CasError::Sql { number: 40510, .. })));
        }
        assert!(matches!(validate_batch("INSERT dbo.t VALUES (@amount)", validation, true, &mut SessionState::default()),
            Err(CasError::Sql { number: 3906, .. })));
    }

    #[test]
    fn rpc_raft_rejeita_clausulas_que_nao_sobrevivem_ao_parser() {
        use cassql_types::{SqlType, SqlValue};

        let rpc = RpcParameters {
            declarations: "@value int".into(),
            args: vec![("@value".into(), SqlType::Int, SqlValue::I32(1))],
        };
        let validate = |sql, ro| validate_batch(sql, Some(RpcValidation::Execute(&rpc)), ro, &mut SessionState::default());
        for sql in [
            "/* comentário */ ; INSERT TOP (1) dbo.t VALUES (@value)",
            "INSERT dbo.t WITH (TABLOCK) VALUES (@value)",
            "INSERT dbo.t VALUES (@value) OPTION (RECOMPILE)",
            "SELECT @value FROM dbo.t FOR SYSTEM_TIME ALL",
            "SELECT @value FROM dbo.t TABLESAMPLE SYSTEM (1 ROWS)",
            "SELECT @value OPTION (RECOMPILE)",
            "SELECT @value FROM dbo.t WINDOW w AS (ORDER BY id)",
        ] {
            let tokens = cassql_sql_lexer::tokenize(sql).unwrap();
            let stmts = cassql_sql_parser::parse_sql(sql).unwrap();
            assert!(rpc_has_discarded_clause(&tokens, &stmts[0]), "{sql}");
            assert!(matches!(validate(sql, false), Err(CasError::Sql { number: 40510, .. })), "{sql}");
        }
        assert!(matches!(validate("INSERT dbo.t WITH (TABLOCK) VALUES (@value)", true),
            Err(CasError::Sql { number: 3906, .. })));
        for sql in [
            "SELECT @value AS [OPTION], [TOP], [TABLESAMPLE], [WINDOW] FROM [WITH]",
            "SELECT N'FOR SYSTEM_TIME ALL; OPTION (RECOMPILE)\nGO 2', @value",
            "SELECT @value /* INSERT TOP (1)\nGO 2\nWITH (TABLOCK) */",
            "INSERT dbo.[with] ([TOP]) VALUES (@value)",
        ] {
            assert!(validate(sql, false).is_ok(), "{sql}");
        }
    }

    #[test]
    fn rpc_raft_prepara_sem_vincular_valores() {
        let prepare = |sql, declarations, read_only| validate_batch(
            sql, Some(RpcValidation::Prepare(declarations)), read_only, &mut SessionState::default(),
        );
        let mut session = SessionState::default();
        validate_batch("SELECT @value", Some(RpcValidation::Prepare("@value int")), true, &mut session).unwrap();
        assert!(session.variables.is_empty());
        assert!(prepare("SELECT 1", "", true).is_ok());
        assert!(prepare("SELECT @other", "@value int", false).is_err());
        assert!(prepare("SELECT @value", "@value int OUTPUT", false).is_err());
        assert!(prepare("SELECT @value OPTION (RECOMPILE)", "@value int", false).is_err());
        assert!(matches!(prepare("INSERT t VALUES (@value)", "@value int", true), Err(CasError::Sql { number: 3906, .. })));
    }

    #[test]
    fn raft_transacoes_aplicam_savepoint_isolamento_e_troca_de_epoca() {
        use cassql_types::{SqlType, SqlValue};

        let dir = std::env::temp_dir().join(format!("cassql_txn_{}", Uuid::new_v4()));
        let password = cassql_auth::generate_random_sa_password();
        cassql_auth::AuthManager::open_with_sa_password(&dir, Some(&password)).unwrap();
        let machine = Machine::new(dir.clone(), 32);
        let epoch = LeaderEpoch { term: 1, node_id: 1 };
        let promoted = LeaderEpoch { term: 2, node_id: 2 };
        let connection = Uuid::new_v4();
        let txn = |action| Some(TransactionRequest { connection, epoch, action });
        let call = |sql: &str, rpc, txn, applied_epoch| {
            let id = Uuid::new_v4();
            let (send, mut recv) = oneshot::channel();
            machine.pending.lock().unwrap().insert(id, send);
            let bytes = serde_json::to_vec(&Command { id, login: "sa".into(), principal_id: None, sql: sql.into(), seed: DetSeed::fresh(), rpc, txn, agent: None, shard: None }).unwrap();
            machine.apply_committed(1, applied_epoch, Some(&bytes));
            recv.try_recv().unwrap().1
        };
        let rw = |sql, action| call(sql, None, txn(action), epoch);
        let read = || {
            let _gate = machine.gate.lock().unwrap();
            let mut session = SessionState::default();
            machine.execute(&mut session, "SELECT v FROM t ORDER BY v", None, ExecutionMode::Read).unwrap().typed_rows
        };

        call("CREATE TABLE t(v int)", None, None, epoch).0.unwrap();
        call("INSERT t VALUES (1),(2)", None, None, epoch).0.unwrap();
        let original = vec![vec![SqlValue::I32(1)], vec![SqlValue::I32(2)]];
        assert!(rw("BEGIN TRANSACTION", TransactionAction::Begin).1.is_some());
        let parameters = RpcParameters { declarations: "@next int".into(), args: vec![("@next".into(), SqlType::Int, SqlValue::I32(40))] };
        call("UPDATE t SET v = @next WHERE v = 1", Some(parameters), txn(TransactionAction::Continue), epoch).0.unwrap();
        rw("SAVE TRANSACTION here", TransactionAction::Continue).0.unwrap();
        rw("DELETE t WHERE v = 2", TransactionAction::Continue).0.unwrap();
        assert_eq!(read(), original);
        assert!(matches!(call("UPDATE t SET v = 5", None, None, epoch).0, Err(CasError::Sql { number: 1222, .. })));
        rw("ROLLBACK TRANSACTION here", TransactionAction::Continue).0.unwrap();
        let own = rw("SELECT v FROM t ORDER BY v", TransactionAction::Continue).0.unwrap().typed_rows;
        assert_eq!(own, vec![vec![SqlValue::I32(2)], vec![SqlValue::I32(40)]]);
        assert!(rw("COMMIT", TransactionAction::Continue).1.is_none());
        assert_eq!(read(), own);

        rw("BEGIN TRANSACTION named", TransactionAction::Begin).0.unwrap();
        rw("DELETE t WHERE v = 2", TransactionAction::Continue).0.unwrap();
        assert!(rw("ROLLBACK TRANSACTION named", TransactionAction::Continue).1.is_none());
        assert_eq!(read(), own);

        rw("BEGIN TRANSACTION", TransactionAction::Begin).0.unwrap();
        rw("DELETE t", TransactionAction::Continue).0.unwrap();
        machine.apply_committed(2, promoted, None);
        assert_eq!(read(), own);
        assert!(matches!(call("COMMIT", None, txn(TransactionAction::Continue), promoted).0,
            Err(CasError::Sql { number: 40512, .. })));
        assert!(machine.gate.lock().unwrap().transactions.is_empty());
        checkpoint_clean(&machine).unwrap();
        drop(machine);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn raft_undo_delete_preserva_slot_em_pagina_cheia_ate_fim_da_transacao() {
        use cassql_storage::{page::{PAGE_HEADER_SIZE, SLOT_SIZE}, PAGE_SIZE};
        use cassql_types::SqlValue;

        let dir = std::env::temp_dir().join(format!("cassql_raft_delete_{}", Uuid::new_v4()));
        let password = cassql_auth::generate_random_sa_password();
        cassql_auth::AuthManager::open_with_sa_password(&dir, Some(&password)).unwrap();
        let machine = Machine::new(dir, 16);
        let epoch = LeaderEpoch { term: 1, node_id: 1 };
        let after_election = LeaderEpoch { term: 2, node_id: 2 };
        let connection = Uuid::new_v4();
        let mut index = 0;
        let mut apply = |sql: &str, action: Option<TransactionAction>, epoch| {
            index += 1;
            let id = Uuid::new_v4();
            let (send, mut recv) = oneshot::channel();
            machine.pending.lock().unwrap().insert(id, send);
            // Sem principal_id/rpc: também exercita a leitura do comando legado.
            let command = Command { id, login: "sa".into(), principal_id: None, sql: sql.into(), seed: DetSeed::fresh(),
                 rpc: None, txn: action.map(|action| TransactionRequest { connection, epoch, action }), agent: None, shard: None };
            machine.apply_committed(index, epoch, Some(&serde_json::to_vec(&command).unwrap()));
            recv.try_recv().unwrap().1.0.unwrap()
        };
        apply("CREATE TABLE t(v bigint)", None, epoch);
        let row = |v| serde_json::to_vec(&[SqlValue::I64(v)]).unwrap();
        let slots = (PAGE_SIZE - PAGE_HEADER_SIZE) / (row(1).len() + SLOT_SIZE);
        let values = ["(1)", "(2)"].into_iter().chain(std::iter::repeat_n("(3)", slots - 2)).collect::<Vec<_>>().join(",");
        apply(&format!("INSERT t VALUES {values}"), None, epoch);

        let engine = machine.engine().unwrap();
        let table = engine.catalog.lock().unwrap().storage_key_for("master", "dbo", "t").unwrap();
        let rows = || engine.catalog.lock().unwrap().storage_ref().scan_rows_with_ids(&table).unwrap();
        let reserved = || engine.catalog.lock().unwrap().storage_ref().has_raft_delete_reservations();
        let original = rows();
        assert_eq!(original.len(), slots);
        assert!(original.iter().all(|(rid, _)| rid.page_id == original[0].0.page_id));
        let read = || {
            let _gate = machine.gate.lock().unwrap();
            machine.execute(&mut SessionState::default(), "SELECT v FROM t WHERE v < 3 ORDER BY v", None, ExecutionMode::Read)
                .unwrap().typed_rows
        };

        let begin = Some(TransactionAction::Begin);
        let step = Some(TransactionAction::Continue);
        apply("BEGIN TRANSACTION", begin, epoch);
        apply("DELETE t WHERE v = 1", step, epoch);
        apply("SAVE TRANSACTION point", step, epoch);
        apply("DELETE t WHERE v = 2", step, epoch);
        apply("INSERT t VALUES (4)", step, epoch);
        assert!(rows().iter().any(|(rid, _)| rid.page_id != original[0].0.page_id));
        assert_eq!(read(), vec![vec![SqlValue::I64(1)], vec![SqlValue::I64(2)]]);
        apply("ROLLBACK TRANSACTION point", step, epoch);
        assert!(reserved());
        assert_eq!(rows(), original[1..]);
        apply("ROLLBACK", step, epoch);
        assert!(!reserved());
        assert_eq!(rows(), original);

        apply("BEGIN TRANSACTION", begin, epoch);
        apply("DELETE t WHERE v < 3", step, epoch);
        assert!(reserved());
        apply("SELECT v FROM t WHERE v = 1", None, after_election);
        assert!(!reserved());
        assert_eq!(rows(), original);
        apply("BEGIN TRANSACTION", begin, after_election);
        apply("BEGIN TRANSACTION", step, after_election);
        apply("DELETE t WHERE v < 3", step, after_election);
        apply("COMMIT", step, after_election);
        assert!(reserved());
        apply("COMMIT", step, after_election);
        assert!(!reserved());
        assert_eq!(rows(), original[2..]);
        drop(engine);
        checkpoint_clean(&machine).unwrap();
    }

    #[test]
    fn agent_raft_reabre_cursor_e_nao_repete_passo_confirmado() {
        use cassql_types::SqlValue;

        let data = std::env::temp_dir().join(format!("cassql_agent_raft_{}", Uuid::new_v4()));
        let password = cassql_auth::generate_random_sa_password();
        cassql_auth::AuthManager::open_with_sa_password(&data, Some(&password)).unwrap();
        let open = || Machine::new(data.clone(), 32);
        let apply = |machine: &Machine, command: &Command, epoch| {
            let (send, mut recv) = oneshot::channel();
            machine.pending.lock().unwrap().insert(command.id, send);
            machine.apply_committed(1, epoch, Some(&serde_json::to_vec(command).unwrap()));
            recv.try_recv().unwrap().1.0
        };
        let first = LeaderEpoch { term: 1, node_id: 1 };
        let next = LeaderEpoch { term: 2, node_id: 2 };
        let machine = open();
        let principal = machine.engine().unwrap().auth.get_login("sa").unwrap().principal_id;
        let sql = |sql: &str, seed| Command { id: Uuid::new_v4(), login: "sa".into(), principal_id: Some(principal),
             sql: sql.into(), seed, rpc: None, txn: None, agent: None, shard: None };
        let work = |work, epoch, seed| Command { id: Uuid::new_v4(), login: String::new(), principal_id: None,
             sql: String::new(), seed, rpc: None, txn: None, agent: Some(AgentRequest { work, epoch }), shard: None };
        let current = |machine: &Machine, now| machine.engine().unwrap().agent.lock().unwrap().next_raft_work(now).unwrap();

        for command in ["CREATE TABLE t(v int)", "EXEC msdb.dbo.sp_add_job @job_name=N'carga'",
            "EXEC msdb.dbo.sp_add_jobstep @job_name=N'carga', @step_name=N'primeiro', @command=N'INSERT t VALUES(7)', @on_success_action=3",
            "EXEC msdb.dbo.sp_add_jobstep @job_name=N'carga', @step_name=N'segundo', @command=N'INSERT t VALUES(9)'"] {
            apply(&machine, &sql(command, DetSeed::fresh()), first).unwrap();
        }
        let invalid = sql("EXEC msdb.dbo.sp_update_jobstep @job_name=N'carga', @step_id=1, @command=N'SET NOCOUNT ON'", DetSeed::fresh());
        assert!(matches!(apply(&machine, &invalid, first), Err(CasError::Sql { number: 40510, .. })));
        apply(&machine, &sql("EXEC msdb.dbo.sp_start_job @job_name=N'carga'", DetSeed::fresh()), first).unwrap();
        let begin = DetSeed::fresh();
        let now = chrono::DateTime::from_timestamp_micros(begin.now_utc_micros).unwrap();
        let first_step = current(&machine, now);
        apply(&machine, &work(first_step, first, begin), first).unwrap();
        let app_password = cassql_auth::AuthManager::generate_random_sa_password();
        for command in [format!("CREATE LOGIN reader WITH PASSWORD='{}'", app_password.replace('\'', "''")),
            "CREATE USER reader FOR LOGIN reader".into(), "GRANT SELECT ON dbo.t TO reader".into()] {
            apply(&machine, &sql(&command, DetSeed::fresh()), first).unwrap();
        }
        let mut image = Vec::new();
        assert!(machine.capture_snapshot(&mut image).unwrap());
        let bad_path = data.with_extension("incomplete-image.fixture");
        fs::write(&bad_path, &image[..image.len() - 1]).unwrap();
         assert!(stage_checkpoint(&data, 32, File::open(bad_path).unwrap(), None).is_err());
        assert!(!data.join(ENGINE_SELECTOR).exists());
        let mut image = image.strip_prefix(ENGINE_IMAGE_HEADER).unwrap();
        let staged = data.with_extension("checkpoint-fixture");
        fs::create_dir(&staged).unwrap();
        for &(name, required) in ENGINE_CHECKPOINT_FILES {
            let mut len = [0; 8];
            image.read_exact(&mut len).unwrap();
            let len = u64::from_le_bytes(len);
            if len == u64::MAX {
                assert!(!required);
            } else {
                let (contents, tail) = image.split_at(usize::try_from(len).unwrap());
                fs::write(staged.join(name), contents).unwrap();
                image = tail;
            }
        }
        assert!(image.is_empty());
        let copy = Machine::new(staged, 32);
        assert!(current(&copy, now) == current(&machine, now));
        let auth = &copy.engine().unwrap().auth;
        let reader = auth.authenticate_cluster("reader", &app_password).unwrap();
        let mut reader = SessionState { login_name: reader.login_name, ..Default::default() };
        assert_eq!(copy.execute(&mut reader, "SELECT v FROM t ORDER BY v", None, ExecutionMode::Read).unwrap().typed_rows,
            vec![vec![SqlValue::I32(7)]]);
        checkpoint_clean(&machine).unwrap();
        drop(machine);

        let reopened = open();
        let seed = DetSeed::fresh();
        let second_step = current(&reopened, now);
        assert!(first_step != second_step);
        apply(&reopened, &work(first_step, next, seed), next).unwrap();
        apply(&reopened, &work(second_step, next, DetSeed::fresh()), next).unwrap();
        apply(&reopened, &work(second_step, next, DetSeed::fresh()), next).unwrap();
        assert_eq!(apply(&reopened, &sql("SELECT v FROM t ORDER BY v", DetSeed::fresh()), next).unwrap().typed_rows,
            vec![vec![SqlValue::I32(7)], vec![SqlValue::I32(9)]]);
        let history = reopened.engine().unwrap().agent.lock().unwrap().get_history(None);
        let mut steps: Vec<_> = history.iter().map(|entry| entry.step_id).collect();
        steps.sort_unstable();
        assert_eq!(steps, vec![0, 1, 2]);
        assert!(history.iter().all(|entry| entry.status == JobRunStatus::Succeeded && entry.run_id == history[0].run_id));
        assert!(reopened.engine().unwrap().agent.lock().unwrap().next_raft_work(now).is_none());

        let scheduled = DetSeed::fresh();
        let after = DetSeed { now_utc_micros: scheduled.now_utc_micros + 60_000_000, ..scheduled };
        apply(&reopened, &sql("EXEC msdb.dbo.sp_add_jobschedule @job_name=N'carga', @name=N'utc', @freq_type=4, @freq_interval=1, @freq_subday_type=2, @freq_subday_interval=1", scheduled), next).unwrap();
        let after_time = chrono::DateTime::from_timestamp_micros(after.now_utc_micros).unwrap();
        let occurrence = current(&reopened, after_time);
        assert!(matches!(occurrence, RaftJobWork::Start { .. }));
        assert!(matches!(apply(&reopened, &work(occurrence, first, after), next), Err(CasError::Sql { number: 40512, .. })));
        assert!(current(&reopened, after_time) == occurrence);
        apply(&reopened, &work(occurrence, next, after), next).unwrap();
        let scheduled_step = current(&reopened, after_time);
        apply(&reopened, &work(occurrence, next, after), next).unwrap();
        assert!(current(&reopened, after_time) == scheduled_step);
        apply(&reopened, &work(scheduled_step, next, after), next).unwrap();
        apply(&reopened, &work(current(&reopened, after_time), next, after), next).unwrap();
        assert!(reopened.engine().unwrap().agent.lock().unwrap().next_raft_work(after_time).is_none());
        assert_eq!(apply(&reopened, &sql("SELECT v FROM t ORDER BY v", DetSeed::fresh()), next).unwrap().typed_rows,
            vec![vec![SqlValue::I32(7)], vec![SqlValue::I32(7)], vec![SqlValue::I32(9)], vec![SqlValue::I32(9)]]);
    }

    #[test]
    fn rpc_raft_filtro_de_tokens_recusa_ambiguidade() {
        let select = &cassql_sql_parser::parse_sql("SELECT 1").unwrap()[0];
        let insert = &cassql_sql_parser::parse_sql("INSERT dbo.t VALUES (1)").unwrap()[0];
        for prefix in [Token::As, Token::Dot] {
            for (stmt, clause) in [
                (select, vec![Token::Option, Token::LParen]),
                (select, vec![Token::For, Token::Ident("SYSTEM_TIME".into())]),
                (select, vec![Token::Ident("TABLESAMPLE".into()), Token::LParen]),
                (select, vec![Token::Ident("WINDOW".into()), Token::Ident("w".into()), Token::As, Token::LParen]),
                (insert, vec![Token::With, Token::LParen]),
            ] {
                let mut tokens = vec![prefix.clone()];
                tokens.extend(clause);
                assert!(rpc_has_discarded_clause(&tokens, stmt));
            }
            assert!(!rpc_has_discarded_clause(&[prefix, Token::QuotedIdent("OPTION".into()), Token::LParen], select));
        }
        assert!(rpc_has_discarded_clause(&[Token::Semicolon, Token::Insert, Token::Top], insert));
        assert!(!rpc_has_discarded_clause(&[Token::Insert, Token::QuotedIdent("TOP".into())], insert));
    }

    #[test]
    fn seguranca_raft_recusa_opcoes_fora_do_contrato() {
        for sql in ["CREATE LOGIN app FROM WINDOWS", "ALTER LOGIN app WITH CHECK_POLICY = ON",
            "CREATE USER app FOR LOGIN app WITH DEFAULT_LANGUAGE = English",
            "CREATE ROLE app AUTHORIZATION dbo", "GRANT SELECT ON dbo.t TO reader, writer",
            "REVOKE GRANT OPTION FOR SELECT ON dbo.t FROM reader"] {
            assert!(matches!(validate_batch(sql, None, false, &mut SessionState::default()),
                Err(CasError::Sql { number: 40510, .. })));
        }
        assert!(matches!(validate_batch("DENY CONNECT SQL TO app", None, true, &mut SessionState::default()),
            Err(CasError::Sql { number: 3906, .. })));
    }

    #[test]
    fn raft_recusa_connectionproperty_em_default() {
        assert!(matches!(validate_submission("CREATE TABLE t(ip varchar(48) DEFAULT (CONNECTIONPROPERTY('client_net_address')))", None, false),
            Err(CasError::Sql { number: 40510, .. })));
    }

    #[test]
    fn raft_recusa_delegacao_nova_e_aceita_entradas_legadas() {
        for sql in ["GRANT SELECT ON dbo.t TO reader WITH GRANT OPTION", "REVOKE SELECT ON dbo.t FROM reader CASCADE"] {
            assert!(matches!(validate_submission(sql, None, false), Err(CasError::Sql { number: 40510, .. })));
            assert!(validate_batch(sql, None, false, &mut SessionState::default()).is_ok());
        }
        for sql in ["GRANT SELECT ON dbo.t TO reader", "DENY SELECT ON dbo.t TO reader", "REVOKE SELECT ON dbo.t FROM reader"] {
            assert!(validate_submission(sql, None, false).is_ok());
            assert!(matches!(validate_submission(sql, None, true), Err(CasError::Sql { number: 3906, .. })));
        }
    }
}
