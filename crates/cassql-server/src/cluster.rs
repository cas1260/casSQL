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
use cassql_cluster::{Applier, ClusterNode, ClusterOptions, LeaderEpoch, NodeReplacement, PeerAddr, PeerTls, PreparedSnapshot, RecoveryProof, ReplacementOperator, ReplacementStatus, ShardDecision, ShardPeerId, ShardRecord, ShardTransition, ShardTransport, ShutdownCut, SnapshotPreparation, SnapshotRecovery};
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
use cassql_sql_parser::{BinOp, ColumnConstraint, DataType, Expr, FunctionArg, InsertSource, Literal, ObjectName, SelectItem, SetExpr, Statement, TableFactor, UnaryOp};
use cassql_types::SqlValue;
use serde::{Deserialize, Serialize};
use tokio::sync::{oneshot, watch, OwnedRwLockWriteGuard, OwnedSemaphorePermit, RwLock};
use tokio::task::JoinSet;
use uuid::Uuid;

use super::{DataDirectory, DIRECTORY_LOCK};

#[path = "cluster_resources.rs"]
mod cluster_resources;
use cluster_resources::{LedgerProcedure, VersionedCommand};
#[path = "cluster_clr.rs"]
mod cluster_clr;
#[cfg(test)]
#[path = "cluster_resources_tests.rs"]
mod cluster_resources_tests;

pub(crate) const MODE_MARKER: &str = "cluster-v1";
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
type Pending = Mutex<HashMap<Uuid, oneshot::Sender<(u64, Outcome)>>>;

#[derive(Default)]
struct AppliedSessions {
    epoch: Option<LeaderEpoch>,
    transactions: BTreeMap<Uuid, AppliedTransaction>,
}

struct Machine {
    data_dir: PathBuf,
    buffer_pool_pages: usize,
    snapshots: bool,
    clr: Option<(Option<cassql_core::config::ClrConfig>, PathBuf)>,
    broker_schedule: Mutex<cluster_resources::BrokerSchedule>,
    engine: Arc<Mutex<Option<Arc<Engine>>>>,
    tds: Arc<ClusterConnections>,
    tds_admission: Arc<RwLock<()>>,
    connections: Arc<Mutex<HashMap<Uuid, ConnectionTransaction>>>,
    gate: Arc<Mutex<AppliedSessions>>,
    pending: Pending,
    shard_group: Option<u64>,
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
        Self { data_dir, buffer_pool_pages, snapshots: false, clr: None, broker_schedule: Mutex::default(), engine: Arc::default(), tds: ClusterConnections::new(),
            tds_admission: Arc::default(), connections: Arc::default(), gate: Arc::default(), pending: Mutex::default(), shard_group: None }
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
        Ok(engine.as_ref().unwrap().clone())
    }

    fn connection_engine(&self) -> CasResult<Arc<Engine>> {
        // A inicialização normal ocorre antes de iniciar os listeners. Evita I/O no accept.
        self.engine.try_lock().ok().and_then(|engine| engine.clone()).ok_or_else(not_leader)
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
        let mut stmt = match validate_batch_inner(&effective, rpc.map(RpcValidation::Execute), read_only, session, true, resources) {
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
            if det::is_raft_sql_v2() || session.current_txn.is_some() || matches!(stmt, Statement::Update { .. } | Statement::Delete { .. }) {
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
            if matches!(result, Err(CasError::Io(_) | CasError::Storage(_) | CasError::Serde(_)))
                || result.as_ref().is_ok_and(|out| out.events.iter().any(|event| matches!(event, ExecEvent::Error(_))))
                || flush_entry(engine).is_err()
            {
                panic!("falha de execução ou durabilidade durante aplicação Raft");
            }
        }
        result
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

    fn ordered(&self, state: &mut AppliedSessions, command: &Command, versioned: Option<&VersionedCommand>) -> Outcome {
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
                self.execute(&mut session, &command.sql, command.rpc.as_ref(), mode)
            }
        });
        let current = session.current_txn.map(|id| (id, session.trancount));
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

fn flush_entry(engine: &Engine) -> CasResult<()> {
    engine.wal.lock().unwrap().flush()?;
    let mut catalog = engine.catalog.lock().unwrap();
    catalog.flush_pending()?;
    catalog.storage().checkpoint()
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
        let selected = engine_selector(&self.data_dir).map_err(std::io::Error::other)?;
        if !selected.is_some_and(|selector| {
            selector.generation == proof.generation && selector.index == index && selector.term == epoch.term && selector.leader == epoch.node_id
        }) {
            select_engine(&self.data_dir, proof.generation, index, epoch)?;
        }
        cassql_catalog::sync_restore_dir(&self.data_dir).map_err(std::io::Error::other)?;
        self.gate.lock().map_err(|_| std::io::Error::other("Aplicador Raft indisponível"))?.epoch = Some(epoch);
        *self.engine.lock().map_err(|_| std::io::Error::other("Motor Raft indisponível"))? = Some(Arc::new(engine));
        Ok(true)
    }

    fn verify_snapshot_startup(&self, boundary: Option<(u64, LeaderEpoch)>) -> std::io::Result<()> {
        if let Some(active) = engine_selector(&self.data_dir).map_err(std::io::Error::other)? {
            if !boundary.is_some_and(|(index, epoch)| index >= active.index
                && (epoch.term, epoch.node_id) >= (active.term, active.leader)
                && (index != active.index || (epoch.term, epoch.node_id) == (active.term, active.leader)))
            { return Err(std::io::Error::other("Geração SQL não corresponde ao progresso Raft.")); }
        }
        Ok(())
    }

    fn apply(&self, index: u64, payload: &[u8]) {
        self.apply_committed(index, LeaderEpoch { term: 0, node_id: 0 }, Some(payload));
    }

    fn apply_committed(&self, index: u64, epoch: LeaderEpoch, payload: Option<&[u8]>) {
        let command = payload.map(|payload| serde_json::from_slice::<Command>(payload).expect("entrada SQL Raft inválida"));
        self.apply_command(index, epoch, command.as_ref().map(|command| (command, None)));
    }

    fn capture_snapshot(&self, output: &mut dyn Write) -> std::io::Result<bool> {
        static DEFERRED: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let state = self.gate.lock().map_err(|_| std::io::Error::other("motor Raft indisponível"))?;
        if !state.transactions.is_empty() {
            // Sem snapshot o log não é compactado; avisa antes que o limite de admissão recuse escritas.
            let deferred = DEFERRED.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
            if deferred.is_power_of_two() && deferred >= 8 {
                tracing::warn!(deferred, open = state.transactions.len(),
                    "Snapshot Raft adiado por transações abertas; o log continua crescendo até o limite de admissão");
            }
            return Ok(false);
        }
        DEFERRED.store(0, std::sync::atomic::Ordering::Relaxed);
        let engine = self.engine().map_err(std::io::Error::other)?;
        if !checkpoint_snapshot(&engine).map_err(std::io::Error::other)? { return Ok(false); }
        let catalog = engine.catalog.lock().map_err(|_| std::io::Error::other("catálogo Raft indisponível"))?;
        if !catalog.storage_ref().verify_all_pages().map_err(std::io::Error::other)?.is_ok() {
            return Err(std::io::Error::other("heap Raft inválido para snapshot"));
        }
        let v2 = self.shard_group.is_none() && catalog.storage_ref().is_new_format();
        if let Some(group) = self.shard_group {
            output.write_all(SHARD_IMAGE_HEADER)?;
            output.write_all(&group.to_le_bytes())?;
        } else if v2 {
            output.write_all(ENGINE_IMAGE_HEADER_V2)?;
        } else {
            output.write_all(ENGINE_IMAGE_HEADER)?;
        }
        for &(name, required) in engine_checkpoint_files(self.shard_group, v2) {
            let mut file = match checkpoint_file(&engine.data_dir, name, required).map_err(std::io::Error::other)? {
                Some(file) => file,
                None => {
                    output.write_all(&u64::MAX.to_le_bytes())?;
                    continue;
                }
            };
            let len = file.metadata()?.len();
            output.write_all(&len.to_le_bytes())?;
            if std::io::copy(&mut (&mut file).take(len), output)? != len || file.read(&mut [0])? != 0 {
                return Err(std::io::Error::other("arquivo mudou durante captura de checkpoint Raft"));
            }
        }
        Ok(true)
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
        let mut state = self.gate.lock().expect("aplicação Raft interrompida");
        if state.epoch != Some(epoch) {
            for (_, txn) in std::mem::take(&mut state.transactions) { self.rollback(txn); }
            state.epoch = Some(epoch);
        }
        let Some((command, versioned)) = entry else { return; };
        let mut apply = || {
            if let Some(versioned) = versioned {
                det::scope(command.seed, || self.engine()?.ensure_new_format())
                    .expect("falha ao persistir formato SQL Raft V2");
                if let Some(work) = &versioned.broker {
                    let result = if state.transactions.is_empty() {
                        let engine = self.engine().expect("motor indisponível para manutenção do Broker Raft");
                        let result = det::scope(command.seed, || cassql_exec::broker_raft::apply_work(&engine, work, cluster_resources::activation_body));
                        assert!(!matches!(result, Err(CasError::Io(_) | CasError::Storage(_) | CasError::Serde(_)))
                            && flush_entry(&engine).is_ok(), "falha ao persistir manutenção do Broker Raft");
                        result
                    } else {
                        Err(CasError::Sql { number: 1222, message: "Manutenção do Broker Raft adiada por transação aberta.".into() })
                    };
                    return (result.map(|()| ExecResult::default()), None);
                }
            }
            self.ordered(&mut state, command, versioned)
        };
        let result = if versioned.is_some() { det::raft_sql_v2_scope(index, apply) } else { apply() };
        if let Some(reply) = self.pending.lock().unwrap().remove(&command.id) {
            let _ = reply.send((index, result));
        }
    }

    fn stage_recovery(&self, input: File, epoch: LeaderEpoch) -> std::io::Result<SqlRecovery> {
        let mut candidate = stage_checkpoint(&self.data_dir, self.buffer_pool_pages, input, self.shard_group)?;
        self.configure_clr(Arc::get_mut(candidate.engine.as_mut().expect("checkpoint validado")).expect("motor ainda privado"));
        let replay = Machine { shard_group: self.shard_group, ..Machine::for_raft(candidate.path.clone(), self.buffer_pool_pages) };
        *replay.engine.lock().unwrap() = candidate.engine.take();
        replay.gate.lock().unwrap().epoch = Some(epoch);
        Ok(SqlRecovery { replay, candidate, root: self.data_dir.clone(), engine: self.engine.clone(), gate: self.gate.clone() })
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
                gate: self.gate.clone(), transactions: self.connections.clone(), connections, _admission: admission }) as Box<dyn PreparedSnapshot>))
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
            let login = session.login_name.clone();
            self.read_on_machine(move |machine| {
                let _gate = machine.gate.lock().map_err(|_| CasError::Storage("autorização Raft indisponível".into()))?;
                machine.engine()?.auth.authorize_cluster_login(&login, Some(id))
            }).await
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
        self.submit(connection, session, sql, None, read_only, None)
    }

    fn cancelable_batch(&self, sql: &str) -> bool {
        // A chamada C# também precisa que o TDS leia o ATTENTION e o KILL enquanto roda.
        self.sharding.is_none() && (sql.as_bytes().windows(7).any(|w| w.eq_ignore_ascii_case(b"WAITFOR")) || sql.len() <= MAX_BATCH_BYTES
            && cassql_sql_parser::parse_sql(sql).is_ok_and(|stmts| matches!(stmts.as_slice(),
                [stmt] if matches!(cluster_clr::classify(stmt), Some(Ok(cluster_clr::ClrRequest::Call { .. }))))))
    }

    fn batch_with_cancel<'a>(&'a self, connection: &'a Arc<Uuid>, session: &'a mut SessionState, sql: String, read_only: bool,
        cancel: watch::Receiver<bool>) -> ClusterBatch<'a> {
        self.submit(connection, session, sql, None, read_only, Some(cancel))
    }

    fn rpc<'a>(&'a self, connection: &'a Arc<Uuid>, session: &'a mut SessionState, rpc: ClusterRpc, read_only: bool) -> ClusterBatch<'a> {
        if self.sharding.is_some() {
            return Box::pin(async move { self.submit_shard_sql(connection, session, rpc.sql,
                Some(RpcParameters { declarations: rpc.declarations, args: rpc.args }), read_only).await });
        }
        self.submit(connection, session, rpc.sql, Some(RpcParameters { declarations: rpc.declarations, args: rpc.args }), read_only, None)
    }

    fn prepare(&self, sql: &str, declarations: &str, read_only: bool) -> CasResult<()> {
        validate_batch(sql, Some(RpcValidation::Prepare(declarations)), read_only, &mut SessionState::default())?;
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

impl Backend {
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
            let principal_id = authenticated_id(session)?;
            if self.node.uses_peer_tls() && !self.node.is_voter(self.node.node_id()) {
                return Err(CasError::Sql { number: 976, message: "Nó Raft não faz parte dos votantes confirmados".into() });
            }
            // A mesma SQL pré-processada é conferida antes de propor e antes de executar.
            let validation = rpc.as_ref().map(RpcValidation::Execute);
            let stmt = validate_submission(&sql, validation, read_only)
                .or_else(|_| validate_batch_inner(&sql, validation, read_only, &mut SessionState::default(), false, true))?;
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
            let ledger_procedure = cluster_resources::ledger_procedure(&stmt);
            let versioned = !session.current_db.eq_ignore_ascii_case("master") || cluster_resources::ledger_write(&stmt)
                || cluster_resources::broker_write(&stmt) || cluster_resources::resource_permission(&stmt)
                // Segurança só muda de formato com o novo já ligado: antes disso a volta para a 0.2.3 continua possível.
                || security_statement(&stmt) && self.machine.sql_v2_enabled();
            if let Statement::Use { database } = &stmt {
                if session.current_txn.is_some() { return Err(unsupported()); }
                let mut reader = SessionState { login_name: session.login_name.clone(), cluster_principal_id: Some(principal_id),
                    current_db: session.current_db.clone(), ..Default::default() };
                let database = database.clone();
                let canonical = self.read_on_machine(move |machine| {
                    let _gate = machine.gate.lock().map_err(|_| unclean())?;
                    let engine = machine.engine()?;
                    engine.auth.authorize_cluster_login(&reader.login_name, Some(principal_id))?;
                    cassql_exec::procedural::use_raft_database(&engine, &mut reader, &database)
                }).await?;
                session.current_db = canonical.clone();
                return Ok(ExecResult { db_changed_to: Some(canonical), ..Default::default() });
            }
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
            if read_only || ledger_procedure == Some(LedgerProcedure::Verify) {
                if session.current_txn.is_some() { return Err(unsupported()); }
                let mut reader = SessionState { login_name: session.login_name.clone(), cluster_principal_id: Some(principal_id),
                    current_db: session.current_db.clone(), ..Default::default() };
                return self.read_on_machine(move |machine| {
                    let gate = machine.gate.lock().map_err(|_| unclean())?;
                    let engine = machine.engine()?;
                    engine.auth.authorize_cluster_login(&reader.login_name, Some(principal_id))?;
                    if ledger_procedure == Some(LedgerProcedure::Verify) {
                        let verification = det::read_only_scope(|| cassql_exec::ledger_verify::Verification::copy(&engine, &mut reader, &stmt))?;
                        drop(gate);
                        return verification.verify(&engine, &reader);
                    }
                    machine.execute(&mut reader, &sql, rpc.as_ref(), ExecutionMode::Read)
                }).await;
            }
            let begin = matches!(stmt, Statement::BeginTran { .. });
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
            let command = || Command { id: Uuid::new_v4(), login: session.login_name.clone(), principal_id: Some(principal_id), sql: sql.clone(), seed: DetSeed::fresh(), rpc: rpc.clone(), txn, agent: None, shard: None };
            let outcome = self.propose_indexed(command(), versioned.then_some(session.current_db.as_str())).await;
            if begin && matches!(outcome, Err(CasError::Sql { number: 976 | 40510, .. })) && session.current_txn.is_none() {
                self.machine.connections.lock().unwrap().remove(&connection);
            }
            let (index, (result, current)) = outcome?;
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
            result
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
        if versioned && payload.len() > cassql_cluster::MAX_SQL_PAYLOAD_BYTES { return Err(unsupported()); }
        let (send, recv) = oneshot::channel();
        self.machine.pending.lock().unwrap().insert(id, send);
        let _pending = PendingReply { pending: &self.machine.pending, id };
        let write = async {
            if versioned {
                return self.node.propose_sql_v2(payload, epoch.or_else(|| self.node.leader_epoch()).ok_or_else(not_leader)?).await;
            }
            match epoch {
                Some(epoch) => self.node.propose_in_epoch(payload, epoch).await,
                None => self.node.propose(payload).await,
            }
        };
        let index = match tokio::time::timeout(PROPOSE_TIMEOUT, write).await {
            Ok(Ok(index)) => index,
            Ok(Err(error @ CasError::Sql { number: 976 | 40510, .. })) => return Err(error),
            _ => return Err(indeterminate()),
        };
        match recv.await {
            Ok((applied, result)) if applied == index => Ok((index, result)),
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

    async fn prepare_shutdown(&self, limit: Duration) -> CasResult<(OwnedRwLockWriteGuard<()>, ShutdownCut)> {
        tokio::time::timeout(limit, async {
            // Drena BEGIN local e trabalho bloqueante antes de cortar o tráfego Raft.
            let admission = self.machine.tds_admission.clone().write_owned().await;
            loop {
                let ready = if let Some(epoch) = self.node.leader_epoch() {
                    // Ordena atrás de BEGINs enviados antes da pausa, inclusive os indeterminados.
                    self.clear_transaction(Uuid::nil(), String::new(), epoch, TransactionAction::Drain).await
                } else {
                    self.node.authorize_read(PROPOSE_TIMEOUT).await
                };
                if ready.is_ok() && self.transactions_drained()? {
                    if let Some(cut) = self.cut_drained_transactions().await? {
                        return Ok((admission, cut));
                    }
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }).await.map_err(|_| CasError::Storage("janela de drenagem Raft esgotada".into()))?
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
        if cut.is_some() && self.transactions_drained()? { Ok(cut) } else { Ok(None) }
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

fn login_options(options: &[(String, String)]) -> bool {
    let mut seen = HashSet::new();
    options.iter().all(|(key, value)| {
        let key = key.to_ascii_uppercase();
        let valid = match key.as_str() {
            "CHECK_POLICY" | "CHECK_EXPIRATION" => value.eq_ignore_ascii_case("OFF"),
            "DEFAULT_DATABASE" => value.eq_ignore_ascii_case("master"),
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

fn allow_security(stmt: &Statement, tokens: &[Token], resources: bool) -> bool {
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
            identifier(name) && !password.is_empty() && password_count == 1 && login_options(options)
                && options.iter().all(|(key, _)| !key.eq_ignore_ascii_case("NAME") && !key.eq_ignore_ascii_case("OLD_PASSWORD"))
        }
        Statement::AlterLogin { name, password, enable, unlock, options } => {
            identifier(name) && !*unlock && password.as_ref().is_none_or(|password| !password.is_empty())
                && password_count == usize::from(password.is_some()) && login_options(options)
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

fn validate_batch_inner(
    sql: &str, rpc: Option<RpcValidation<'_>>, read_only: bool, session: &mut SessionState,
    allow_legacy_delegation: bool, resources: bool,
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
        if rpc.is_some() || !allow_security(&stmt, &tokens, resources) { return Err(unsupported()); }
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
                if learner { return Ok(Self { path, marker: Marker { identity, clean: None, peer_tls_required: true }, startup: Startup::Learner }); }
                if !bootstrap {
                    return Err(CasError::Invalid("Diretório Raft vazio: use --bootstrap-raft somente para grupo novo ou configure um aprendiz de reposição com ID novo.".into()));
                }
                let password = bootstrap_password.unwrap_or_default();
                if password.len() < 16 || cassql_auth::PasswordPolicy::default().validate(password).is_err() {
                    return Err(CasError::Invalid("configure CASSQL_SA_PASSWORD forte com pelo menos 16 caracteres para o bootstrap Raft".into()));
                }
                (Marker { identity, clean: None, peer_tls_required: false }, Startup::Bootstrap)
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
const ENGINE_IMAGE_LIMIT: u64 = 1024 * 1024 * 1024;
const ENGINE_GENERATION_LIMIT: usize = 3;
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

fn check_engine_generation_capacity(root: &Path) -> std::io::Result<()> {
    let canonical_uuid = |name: &str| Uuid::parse_str(name).is_ok_and(|id| id.to_string() == name);
    let mut count = 0;
    let mut audits = 0;
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if let Some(suffix) = name.strip_prefix(ABANDONED_AUDIT_PREFIX) {
            let metadata = entry.path().symlink_metadata()?;
            if !metadata.is_file() || !is_plain_entry(&metadata) || !suffix.strip_suffix(".log").is_some_and(canonical_uuid) {
                return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "Arquivo de auditoria de staging Raft inválido"));
            }
            audits += 1;
            continue;
        }
        let Some(suffix) = name.strip_prefix("engine-") else { continue; };
        let metadata = entry.path().symlink_metadata()?;
        let selector = name == ENGINE_SELECTOR || suffix.strip_prefix("selector-")
            .and_then(|id| id.strip_suffix(".tmp")).is_some_and(canonical_uuid);
        let valid_type = if selector { metadata.is_file() } else { metadata.is_dir() && canonical_uuid(suffix) };
        if !is_plain_entry(&metadata) || !valid_type {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "Entrada inválida no espaço de gerações SQL Raft."));
        }
        if !selector { count += 1; }
    }
    if count >= ENGINE_GENERATION_LIMIT {
        tracing::warn!(generations = count, limit = ENGINE_GENERATION_LIMIT, "Instalação de snapshot SQL Raft recusada: limite de gerações atingido");
        return Err(std::io::Error::other("Limite de gerações SQL Raft atingido; motor atual preservado."));
    }
    if audits >= ABANDONED_AUDIT_LIMIT {
        return Err(std::io::Error::other("Limite de auditorias de staging Raft atingido; arquivamento offline necessário"));
    }
    Ok(())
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
        let mut active = self.engine.lock().map_err(|_| std::io::Error::other("Motor Raft indisponível"))?;
        let mut state = self.gate.lock().map_err(|_| std::io::Error::other("Aplicador Raft indisponível"))?;
        self.candidate.select(&self.root, index, epoch)?;
        *active = Some(engine);
        *state = std::mem::take(&mut *sessions);
        Ok(())
    }
}

impl Drop for EngineCandidate {
    fn drop(&mut self) {
        drop(self.engine.take());
        if !self.published {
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
            for &(name, _) in engine_checkpoint_files(Some(0), true) { let _ = fs::remove_file(self.path.join(name)); }
            let _ = fs::remove_dir(&self.path);
            let staged = self.path.with_file_name(format!("engine-selector-{}.tmp", self.generation));
            if staged.symlink_metadata().is_ok_and(|meta| meta.is_file() && is_plain_entry(&meta)) {
                let _ = fs::remove_file(staged);
            }
        }
    }
}

fn stage_checkpoint(root: &Path, pages: usize, mut image: File, shard_group: Option<u64>) -> std::io::Result<EngineCandidate> {
    let image_len = image.metadata()?.len();
    if image_len > ENGINE_IMAGE_LIMIT { return Err(std::io::Error::other("Imagem SQL Raft excede o limite.")); }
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
    // A vaga de instalação permanece ocupada durante esta contagem e o staging.
    check_engine_generation_capacity(root)?;
    let generation = Uuid::new_v4();
    let path = root.join(format!("engine-{generation}"));
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut fs::DirBuilder::new(), 0o700).create(&path)?;
    #[cfg(not(unix))]
    fs::create_dir(&path)?;
    let mut candidate = EngineCandidate { generation, path, engine: None, published: false };
    for &(name, required) in engine_checkpoint_files(shard_group, header == *ENGINE_IMAGE_HEADER_V2) {
        let mut len = [0; 8];
        image.read_exact(&mut len)?;
        let len = u64::from_le_bytes(len);
        if !required && len == u64::MAX { continue; }
        if len > image_len.saturating_sub(image.stream_position()?) {
            return Err(std::io::Error::other("Arquivo ausente ou truncado na imagem SQL Raft."));
        }
        let mut output = File::create_new(candidate.path.join(name))?;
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
        if candidate.path.join("indexes.json").try_exists()? {
            let indexes = checkpoint_json(&candidate.path, "indexes.json", "indexes")?;
            // O subconjunto Raft não cria índices SQL. Recuse uma imagem de outro modo,
            // inclusive JSON válido que o leitor legado poderia trocar por um índice vazio.
            if format == 0 && !indexes["indexes"].as_object().unwrap().is_empty() && shard_group.is_none() { return Err(unclean()); }
        }
        if meta["catalog_version"].as_u64() != Some(1) { return Err(unclean()); }
        let engine = open_raft_engine(candidate.path.clone(), pages)?;
        if shard_group.is_some() { participant_records(&engine)?; }
        let catalog = engine.catalog.lock().unwrap();
        let storage = catalog.storage_ref();
        let databases = catalog.list_databases();
        let tables: Vec<_> = databases.iter().flat_map(|database| catalog.all_tables_in_db(&database.name)).collect();
        let heap_bytes = fs::metadata(candidate.path.join("casdata.db"))?.len();
        let page_size = cassql_storage::PAGE_SIZE as u64;
        if !heap_bytes.is_multiple_of(page_size) || !storage.verify_all_pages()?.is_ok() || tables.len() != meta["tables"].as_object().unwrap().len()
            || tables.len() != heap["tables"].as_object().unwrap().len() || tables.len() != storage.list_tables().len()
        { return Err(unclean()); }
        let mut occupied = HashSet::new();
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
        }
        drop(catalog);
        if !checkpoint_snapshot(&engine)? { return Err(unclean()); }
        cassql_catalog::sync_restore_dir(&candidate.path)?;
        cassql_catalog::sync_restore_dir(root)?;
        Ok(engine)
    };
    candidate.engine = Some(Arc::new(validate().map_err(|_| std::io::Error::other("Checkpoint SQL Raft inválido ou indisponível."))?));
    Ok(candidate)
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
    transactions: Arc<Mutex<HashMap<Uuid, ConnectionTransaction>>>,
    connections: PausedClusterConnections,
    _admission: OwnedRwLockWriteGuard<()>,
}

impl PreparedSnapshot for SqlSnapshot {
    fn begin_publication(&mut self) { self.connections.fail_closed(); }

    fn install(&mut self, index: u64, epoch: LeaderEpoch) -> std::io::Result<()> {
        let mut state = self.gate.lock().map_err(|_| std::io::Error::other("Aplicação Raft indisponível."))?;
        let mut engine = self.engine.lock().map_err(|_| std::io::Error::other("Motor Raft indisponível."))?;
        let mut transactions = self.transactions.lock().map_err(|_| std::io::Error::other("Sessões Raft indisponíveis."))?;
        if engine.as_ref().is_some_and(|engine| Arc::strong_count(engine) != 1) {
            return Err(std::io::Error::other("Geração TDS anterior ainda em uso."));
        }
        if self.candidate.engine.is_none() { return Err(std::io::Error::other("Candidato SQL já consumido.")); }
        self.candidate.select(&self.root, index, epoch)?;
        *engine = self.candidate.engine.take();
        *state = AppliedSessions { epoch: Some(epoch), ..Default::default() };
        transactions.clear();
        Ok(())
    }

    fn complete(&mut self) { self.connections.resume_on_drop(); }
}

fn checkpoint_file(path: &Path, name: &str, required: bool) -> CasResult<Option<File>> {
    let path = path.join(name);
    match path.symlink_metadata() {
        Ok(metadata) if metadata.is_file() && is_plain_entry(&metadata) => Ok(Some(File::open(path)?)),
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
    if !engine.txn.lock().map_err(|_| unclean())?.active_txns().is_empty() {
        return Ok(false);
    }
    if engine.catalog.lock().map_err(|_| unclean())?.storage_ref().has_raft_delete_reservations()
        || engine.data_dir.join(cassql_catalog::PENDING_RESTORE).try_exists()?
    {
        return Err(unclean());
    }
    super::flush_engine_checkpoint(engine, true)?;
        validate_checkpoint_wal(&engine.wal.lock().unwrap())?;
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
    )).transpose()?;
    let shards = cluster.sharding.as_ref().and_then(|cfg| cfg.transport.as_ref().map(|channel| {
        let mut endpoints: BTreeMap<u64, BTreeMap<u64, SocketAddr>> = BTreeMap::new();
        for peer in &channel.peers {
            endpoints.entry(peer.group_id).or_default().insert(peer.node_id, peer.address);
        }
        ShardDirectoryIdentity { group: cfg.group_id, coordinator: channel.coordinator_group, endpoints }
    }));
    let identity = Identity { node_id: cluster.node_id, peers: topology, shards };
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

    let (stop, rx) = watch::channel(false);
    let mut tasks = JoinSet::new();
    let backend = Arc::new(Backend { node: node.clone(), machine: machine.clone(), routing: None,
        sharding: sharding.as_ref().map(|(shards, _)| shards.clone()) });
    let result = async {
        let mut raft_lifetime = node.leader_watch();
        if directory.startup == Startup::Recover || cluster.replacement_transport.is_some() {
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
            let mut interval = tokio::time::interval(Duration::from_secs(1));
            loop {
                tokio::select! {
                    _ = async { let _ = cleanup_stop.wait_for(|stop| *stop).await; } => return Ok(()),
                    _ = interval.tick() => {
                        cleanup.cancel_abandoned().await;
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
    let (result, guards) = match result {
        Ok(guards) => (Ok(()), Some(guards)),
        Err(error) => (Err(error), None),
    };
    drop(backend);
    let node = Arc::try_unwrap(node).map_err(|_| CasError::Storage("nó Raft ainda em uso no shutdown".into()))?;
    let shutdown = node.shutdown().await;
    drop(guards);
    result.and(drained).and(shutdown)?;
    let machine = Arc::try_unwrap(machine).map_err(|_| unclean())?;
    checkpoint_clean(&machine)?;
    drop(machine);
    directory.mark_clean()
}

#[cfg(test)]
mod tests {
    use super::*;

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
        drop(machine);
        assert_eq!(geracoes(), 2);
        for _ in 0..ENGINE_GENERATION_LIMIT + 1 {
            let machine = abrir();
            assert!(machine.resume_recovery(&proof, 7, epoch).unwrap());
            confere(&machine);
            assert!(!dir.join("indexes.dirty").exists());
            drop(machine);
            assert_eq!(geracoes(), 2);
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
                let listener = tokio::net::TcpListener::bind(address).await.unwrap();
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
                let listener = tokio::net::TcpListener::bind(address).await.unwrap();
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
                let listener = tokio::net::TcpListener::bind(address).await.unwrap();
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
        NodeDirectory { path: &root, marker: Marker { identity: identity(), clean: None, peer_tls_required: false }, startup: Startup::Recover }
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
    fn capacidade_de_geracoes_recusa_entrada_invalida_sem_afetar_outro_no() {
        let root = std::env::temp_dir().join(format!("cassql_engine_capacity_{}", Uuid::new_v4()));
        let first = root.join("first");
        let second = root.join("second");
        fs::create_dir_all(&first).unwrap();
        fs::create_dir(&second).unwrap();
        let generation = Uuid::new_v4();
        File::create_new(first.join(format!("engine-{generation}"))).unwrap();
        assert_eq!(check_engine_generation_capacity(&first).unwrap_err().kind(), std::io::ErrorKind::InvalidData);
        assert!(check_engine_generation_capacity(&second).is_ok());

        // Um seletor de publicação abandonado é arquivo, nunca uma geração extra.
        File::create_new(second.join(format!("engine-selector-{generation}.tmp"))).unwrap();
        for _ in 0..ENGINE_GENERATION_LIMIT {
            assert!(check_engine_generation_capacity(&second).is_ok());
            fs::create_dir(second.join(format!("engine-{}", Uuid::new_v4()))).unwrap();
        }
        assert_eq!(check_engine_generation_capacity(&second).unwrap_err().kind(), std::io::ErrorKind::Other);
    }

    #[test]
    fn staging_recusado_preserva_auditoria_sem_gastar_vaga_de_motor() {
        let root = std::env::temp_dir().join(format!("cassql_abandoned_audit_{}", Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        for _ in 0..ABANDONED_AUDIT_LIMIT {
            check_engine_generation_capacity(&root).unwrap();
            let generation = Uuid::new_v4();
            let path = root.join(format!("engine-{generation}"));
            fs::create_dir(&path).unwrap();
            fs::write(path.join("security_audit.log"), b"audit fixture\n").unwrap();
            drop(EngineCandidate { generation, path: path.clone(), engine: None, published: false });
            assert!(!path.exists());
            let archived = root.join(format!("{ABANDONED_AUDIT_PREFIX}{generation}.log"));
            assert_eq!(fs::read(archived).unwrap(), b"audit fixture\n");
        }
        assert!(check_engine_generation_capacity(&root).unwrap_err().to_string().contains("Limite de auditorias"));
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
        for _ in 1..ENGINE_GENERATION_LIMIT {
            assert!(check_engine_generation_capacity(&follower_path).is_ok());
            fs::create_dir(follower_path.join(format!("engine-{}", Uuid::new_v4()))).unwrap();
        }
        let image = root.join("retention.fixture");
        assert!(follower_machine.capture_snapshot(&mut File::create_new(&image).unwrap()).unwrap());
        let slots = Arc::new(tokio::sync::Semaphore::new(1));
        let slot = Arc::new(slots.try_acquire_owned().unwrap());
        let before = fs::read_dir(&follower_path).unwrap().count();
        let refusal = follower_machine.prepare_snapshot(File::open(image).unwrap(), slot,
            tokio::time::Instant::now() + wait).await;
        assert!(matches!(refusal, Err(error) if error.to_string().contains("Limite de gerações SQL Raft")));
        assert_eq!(fs::read_dir(&follower_path).unwrap().count(), before);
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
        }).await.expect("purga local com retenção SQL saturada");

        stop.send_replace(true);
        serving.await.unwrap().unwrap();
        drop(sql);
        let backend = Arc::try_unwrap(backend).ok().unwrap();
        Arc::try_unwrap(backend.node).ok().unwrap().shutdown().await.unwrap();
        checkpoint_clean(&follower_machine).unwrap();
        drop((follower_machine, backend.machine));
        let identity = || Identity { node_id: 3, peers: (0..3).map(|i| (i as u64 + 1, (addr(i * 3), addr(i * 3 + 1)))).collect(), shards: None };
        let directory = DataDirectory::lock(&follower_path).unwrap();
        NodeDirectory { path: &follower_path, marker: Marker { identity: identity(), clean: None, peer_tls_required: false }, startup: Startup::Clean }.mark_clean().unwrap();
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

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn seguidor_recusa_parada_com_transacao_ativa_e_aceita_novo_pedido() {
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
        let (leader, follower, rw, begin) = if begin[0] == cassql_tds::TOKEN_ERROR {
            let begin = batch_with_descriptor(&mut second, "BEGIN TRANSACTION", [0; 8]).await;
            (1, 0, &mut second, begin)
        } else {
            (0, 1, &mut first, begin)
        };
        assert_eq!(begin[..5], [cassql_tds::TOKEN_ENVCHANGE, 11, 0, 8, 8]);
        let descriptor = begin[5..13].try_into().unwrap();
        let (mut ro, _) = connect_as(addr(follower as u16 * 3 + 2), "sa", &password).await;
        let (follower_stop, rearmed, _) = &mut nodes[follower];
        follower_stop.send(1).unwrap();
        tokio::time::timeout(Duration::from_secs(20), rearmed.wait_for(|count| *count >= 2)).await.unwrap().unwrap();
        assert_eq!(batch_with_descriptor(&mut ro, "SELECT 1", [0; 8]).await[0], cassql_tds::TOKEN_COLMETADATA);
        let done = batch_with_descriptor(rw, "COMMIT", descriptor).await;
        assert_eq!(done[..6], [cassql_tds::TOKEN_ENVCHANGE, 11, 0, 9, 0, 8]);

        let (stop, _, handle) = nodes.swap_remove(follower);
        stop.send(2).unwrap();
        tokio::time::timeout(Duration::from_secs(20), handle).await.unwrap().unwrap().unwrap();
        let marker: Marker = serde_json::from_reader(File::open(root.join((follower + 1).to_string()).join(MODE_MARKER)).unwrap()).unwrap();
        assert!(marker.clean.is_some());

        // O líder de dois nós perde o quórum. A fixture precisa apenas encerrá-lo sem selo.
        let (stop, _, handle) = nodes.pop().unwrap();
        drop(stop);
        assert!(tokio::time::timeout(Duration::from_secs(20), handle).await.unwrap().unwrap().is_err());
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

        let mut previous_descriptor = [0; 8];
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
                previous_descriptor = descriptor;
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
                assert_ne!(begin[5..13], previous_descriptor);
                // A sessão fica aberta para que a parada do líder ordene o Drain.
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
        let (index, (result, transaction)) = received.try_recv().unwrap();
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
