//! Consenso Raft para cargas opacas do casSQL.

mod disk;
mod network;
mod state;
mod sql_v2;

use std::collections::BTreeMap;
use std::fmt;
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use cassql_core::{CasError, CasResult};
use cassql_crypto::Aes256GcmCipher;
use openraft::async_runtime::WatchReceiver;
use openraft::errors::{ClientWriteError, Fatal, InitializeError, RaftError};
use openraft::metrics::{Metric, RaftMetrics};
use openraft::type_config::alias::{EntryOf, LogIdOf, VoteOf};
use openraft::{BasicNode, ChangeMembers, Config, Instant as _, Precondition, Raft, ReadPolicy, ServerState, SnapshotPolicy};
use openraft::raft::linearizable_read::Linearizer;
use serde::{Deserialize, Serialize};
use sha2::Digest;
use tokio::net::TcpListener;
use tokio::sync::{oneshot, watch, OwnedRwLockWriteGuard, OwnedSemaphorePermit, RwLock, RwLockReadGuard};

use crate::disk::{DirectoryLock, LogStore};
use crate::network::{Network, Server};
use crate::state::StateMachine;
use crate::sql_v4::SqlV4Record;
mod failover;
pub use failover::PeerHandler;
mod sql_v4;
pub use sql_v4::{SqlV4, SqlV4Body, ENABLE_SQL_V4_COMMAND, MAX_SQL_V4_ENTRY_BYTES};
pub use crate::network::{BrokerTransport, PeerTls, ShardPeerId, ShardTransport};
pub use crate::network::rotation::LeafRotation;
pub use crate::network::check_disk_space;
pub use crate::state::{ShardDecision, ShardRecord, ShardTransition};
pub use crate::state::MAX_SNAPSHOT_BYTES;

const AEAD_OVERHEAD: usize = 28;
const MAX_FRAME: usize = 64 * 1024 * 1024;
const MAX_ENTRY_FRAME: usize = MAX_FRAME - 1024;
pub const MAX_SQL_PAYLOAD_BYTES: usize = (MAX_ENTRY_FRAME - 256) / 4;
const SHUTDOWN_APPLY_WAIT: Duration = Duration::from_secs(2);
const SNAPSHOT_LOG_THRESHOLD: u64 = 1024;
const SNAPSHOT_RETAINED_LOGS: u64 = 64;
const SNAPSHOT_MAX_UNPURGED_BYTES: u64 = 4 * 1024 * 1024 * 1024;
const SNAPSHOT_PRESSURE_RETRY: Duration = Duration::from_secs(1);
const MEMBER_CONTACT_LIMIT: Duration = Duration::from_secs(3);

// OpenRaft exige Display. Os bytes não aparecem em logs ou erros.
#[derive(Clone, Serialize, Deserialize)]
#[serde(untagged)]
enum Payload {
    Sql(Vec<u8>),
    SqlV2 { sql_v2: Vec<u8> },
    SqlV3 { sql_v3: Vec<u8> },
    ReplaceNode(RecordedReplacement),
    RotateLeaf(network::rotation::RecordedRotation),
    Shard(ShardTransition),
    SqlV4(SqlV4Record),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplacementOperator {
    pub login: String,
    pub principal_id: i32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct RecordedReplacement {
    replacement: NodeReplacement,
    operator: ReplacementOperator,
    leaf_sha256: [u8; 32],
}

/// Pedido durável de substituição. Os endereços pertencem à identidade nova.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NodeReplacement {
    pub request: uuid::Uuid,
    pub retired_id: u64,
    pub new_id: u64,
    pub raft_addr: std::net::SocketAddr,
    pub tds_addr: std::net::SocketAddr,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplacementStatus { Waiting, Promoted }

impl fmt::Debug for Payload {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl fmt::Display for Payload {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Sql(bytes) | Self::SqlV2 { sql_v2: bytes } | Self::SqlV3 { sql_v3: bytes } => write!(f, "{} bytes SQL", bytes.len()),
            Self::ReplaceNode(record) => write!(f, "Substituição Raft {}", record.replacement.request),
            Self::RotateLeaf(record) => write!(f, "Rotação de folha Raft {}", record.rotation.request),
            Self::Shard(change) => write!(f, "Transição de shard {}", change.shard_transaction),
            Self::SqlV4(record) => write!(f, "SQL V4 {}", record.sql_v4.id()),
        }
    }
}

openraft::declare_raft_types!(Types: D = Payload, R = ());
type Entry = EntryOf<Types>;
type LogId = LogIdOf<Types>;
type Vote = VoteOf<Types>;
type ClusterRaft = Raft<Types, StateMachine>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeaderEpoch {
    pub term: u64,
    pub node_id: u64,
}

pub trait Applier: Send + Sync + 'static {
    /// Confere autoridade no mesmo ponto de ordenação em que a intenção Raft é aplicada.
    fn authorize_replacement(&self, _operator: &ReplacementOperator) -> bool { false }
    fn shard_group(&self) -> Option<u64> { None }
    fn supports_sql_v2(&self) -> bool { false }
    fn sql_v2_enabled(&self) -> bool { false }
    fn apply_sql_v2(&self, _index: u64, _epoch: LeaderEpoch, _payload: &[u8]) {
        panic!("aplicador Raft não suporta SQL V2");
    }
    fn supports_sql_v3(&self) -> bool { false }
    fn sql_v3_enabled(&self) -> bool { false }
    fn apply_sql_v3(&self, _index: u64, _epoch: LeaderEpoch, _payload: &[u8]) {
        panic!("aplicador Raft não suporta SQL V3");
    }
    fn supports_sql_v4(&self) -> bool { false }
    /// Só para a imagem inicial da conversão, antes de haver log SQL.
    fn seed_sql_v4(&self) -> bool { false }
    fn validate_sql_v4(&self, _entry: &SqlV4) -> CasResult<()> {
        Err(CasError::Sql { number: 40510, message: "Desfecho SQL Raft V4 não habilitado neste servidor.".into() })
    }
    fn apply_sql_v4(&self, _index: u64, _entry: &SqlV4, _policy_index: u64) -> io::Result<()> {
        Err(disk::invalid("aplicador Raft não suporta desfecho SQL V4"))
    }
    /// Aplica uma entrada confirmada em ordem de índice, fora do runtime assíncrono.
    /// Deve ser determinística e tornar seus efeitos duráveis antes de retornar.
    /// Após reinício, entradas já aplicadas não são reaplicadas.
    fn apply(&self, index: u64, payload: &[u8]);

    /// Processa a época confirmada inclusive nas entradas internas de liderança.
    fn apply_committed(&self, index: u64, _epoch: LeaderEpoch, payload: Option<&[u8]>) {
        if let Some(payload) = payload {
            self.apply(index, payload);
        }
    }

    fn snapshots_enabled(&self) -> bool { false }

    /// Executado em uma fronteira aplicada, sem aplicação concorrente. `false` adia a captura.
    fn capture_snapshot(&self, _output: &mut dyn Write) -> io::Result<bool> { Ok(false) }

    /// Fixa a fronteira aplicada antes de liberar a escrita; o trabalho pesado roda no builder.
    fn begin_snapshot(&self) -> io::Result<SnapshotCapture> { Ok(SnapshotCapture::Inline) }

    /// Espaço adicional no volume da recepção para materializar a imagem.
    fn snapshot_install_bytes(&self, _len: u64) -> io::Result<u64> { Ok(0) }

    /// Validação e drenagem recusáveis, antes de entregar a instalação ao consenso.
    /// Trabalho que sobreviva ao cancelamento deve reter `slot` até concluir e descartar o resultado.
    /// `deadline` também deve ser conferido antes de pausar a admissão do motor.
    fn prepare_snapshot(
        &self, _input: std::fs::File, _slot: Arc<OwnedSemaphorePermit>, _deadline: tokio::time::Instant,
    ) -> SnapshotPreparation<'_> {
        Box::pin(async { Ok(None) })
    }

    /// Confere a geração ativa antes de reabrir a máquina de estados persistida.
    fn verify_snapshot_startup(&self, _boundary: Option<(u64, LeaderEpoch)>) -> io::Result<()> { Ok(()) }

    /// Anota materializações descartáveis após validar o progresso, antes de aceitar instalações.
    fn mark_generations_on_open(&self, _recovery_generation: Option<uuid::Uuid>) {}

    /// Abre uma materialização isolada para reaplicar apenas o sufixo confirmado.
    fn prepare_recovery(&self, _input: std::fs::File, _epoch: LeaderEpoch) -> io::Result<Box<dyn SnapshotRecovery>> {
        Err(state::snapshot_unsupported())
    }

    /// Confere os arquivos, abre a geração sem regravar o checkpoint e conclui a seleção.
    fn resume_recovery(&self, _proof: &RecoveryProof, _index: u64, _epoch: LeaderEpoch) -> io::Result<bool> { Ok(false) }

    /// Valida a imagem antes de trocar o estado. Deve publicar a nova materialização duravelmente
    /// e retirar handles anteriores antes de retornar sucesso. Erros interrompem a aplicação.
    fn restore_snapshot(&self, _index: u64, _epoch: LeaderEpoch, _input: &mut dyn Read) -> io::Result<()> {
        Err(state::snapshot_unsupported())
    }
}

pub enum SnapshotCapture {
    Inline,
    Deferred,
    Background(SnapshotWriter),
}

pub type SnapshotWriter = Box<dyn FnOnce(&mut dyn Write) -> io::Result<()> + Send + Sync>;

pub trait SnapshotRecovery {
    fn apply(&mut self, index: u64, epoch: LeaderEpoch, payload: Option<&[u8]>);
    fn apply_sql_v2(&mut self, _index: u64, _epoch: LeaderEpoch, _payload: &[u8]) -> io::Result<()> {
        Err(io::Error::other("recuperação Raft não suporta SQL V2"))
    }
    fn apply_sql_v3(&mut self, _index: u64, _epoch: LeaderEpoch, _payload: &[u8]) -> io::Result<()> {
        Err(io::Error::other("recuperação Raft não suporta SQL V3"))
    }
    fn apply_sql_v4(&mut self, _index: u64, _entry: &SqlV4, _policy_index: u64) -> io::Result<()> {
        Err(disk::invalid("recuperação Raft não suporta desfecho SQL V4"))
    }
    fn authorize_replacement(&self, _operator: &ReplacementOperator) -> bool { false }
    fn checkpoint(&mut self) -> io::Result<Option<RecoveryProof>>;
    fn preserve_checkpoint(&mut self);
    fn publish(self: Box<Self>, index: u64, epoch: LeaderEpoch) -> io::Result<()>;
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecoveryProof {
    pub generation: uuid::Uuid,
    pub files: BTreeMap<String, Vec<u8>>,
}

pub type SnapshotPreparation<'a> = std::pin::Pin<Box<dyn std::future::Future<Output = io::Result<Option<Box<dyn PreparedSnapshot>>>> + Send + 'a>>;

pub trait PreparedSnapshot: Send + Sync {
    /// Fecha a admissão definitivamente se a publicação não chegar a `complete`.
    fn begin_publication(&mut self);
    fn install(&mut self, index: u64, epoch: LeaderEpoch) -> io::Result<()>;
    fn complete(&mut self);
}

/// Retrato local do consenso. Só o líder conhece o progresso de replicação dos demais nós.
#[derive(Debug, Clone)]
pub struct ClusterStatus {
    /// Igual em todos os nós: vem da filiação inicial, que não muda.
    pub group_id: [u8; 16],
    pub node_id: u64,
    pub leader: Option<u64>,
    pub term: u64,
    pub committed: Option<u64>,
    pub quorum_committed: Option<u64>,
    pub applied: Option<u64>,
    pub quorum_recent: Option<bool>,
    pub members: Vec<MemberStatus>,
}

#[derive(Debug, Clone)]
pub struct MemberStatus {
    pub id: u64,
    pub raft_addr: String,
    pub voter: bool,
    /// `None`: este nó não tem como saber.
    pub connected: Option<bool>,
    /// Índice recebido pela réplica remota, não o índice aplicado por ela.
    pub replicated: Option<u64>,
    pub entries_behind: Option<u64>,
    pub log_lost: Option<bool>,
}

#[derive(Debug, Clone)]
pub struct PeerAddr {
    pub id: u64,
    pub raft_addr: String,
}

#[derive(Clone)]
pub struct ClusterOptions {
    pub node_id: u64,
    pub listen: String,
    pub peers: Vec<PeerAddr>,
    pub dir: PathBuf,
    pub secret: Vec<u8>,
    pub heartbeat_ms: u64,
    pub election_min_ms: u64,
    pub election_max_ms: u64,
}

impl fmt::Debug for ClusterOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClusterOptions")
            .field("node_id", &self.node_id)
            .field("listen", &self.listen)
            .field("peers", &self.peers)
            .field("dir", &self.dir)
            .field("heartbeat_ms", &self.heartbeat_ms)
            .field("election_min_ms", &self.election_min_ms)
            .field("election_max_ms", &self.election_max_ms)
            .finish_non_exhaustive()
    }
}

pub struct ClusterNode {
    node_id: u64,
    applier: Arc<dyn Applier>,
    raft: ClusterRaft,
    leader: watch::Receiver<Option<u64>>,
    server: Server,
    directory_released: oneshot::Receiver<()>,
    directory_path: PathBuf,
    cipher: Arc<Aes256GcmCipher>,
    network: Network,
    peers: BTreeMap<u64, BasicNode>,
    dynamic: bool,
    sql_v4: Arc<AtomicBool>,
    sql_policy_index: Arc<AtomicU64>,
    replacement: tokio::sync::Mutex<()>,
    admission: Arc<RwLock<()>>,
    snapshot_log_bytes: Option<Arc<AtomicU64>>,
    snapshot_byte_limit: u64,
    snapshot_tasks: tokio::task::JoinSet<()>,
}

/// Mantém o corte local até encerrar o Raft, ou retoma a admissão ao desistir.
#[must_use]
pub struct ShutdownCut {
    raft: ClusterRaft,
    elections_enabled: bool,
    _admission: OwnedRwLockWriteGuard<()>,
}

impl Drop for ShutdownCut {
    fn drop(&mut self) {
        self.raft.runtime_config().elect(self.elections_enabled);
    }
}

impl ClusterNode {
    /// Ordena metadados de transação no próprio grupo, sem executar SQL.
    pub async fn propose_shard_transition(&self, change: ShardTransition, epoch: LeaderEpoch) -> CasResult<Option<ShardRecord>> {
        let _permit = self.proposal_permit()?;
        let transaction = change.shard_transaction;
        let leader = openraft::impls::leader_id_adv::LeaderId { term: epoch.term, node_id: epoch.node_id };
        let (responder, response) = openraft::impls::ProgressResponder::complete_only();
        self.raft.write(Payload::Shard(change)).with_leader(leader).responder(responder).await.map_err(storage_error)?;
        response.await.map_err(storage_error)?.map_err(|error| client_write_error(RaftError::APIError(error)))?;
        self.shard_record(transaction)
    }

    /// O chamador deve usar a barreira de leitura do grupo antes de responder a outro nó.
    pub fn shard_record(&self, transaction: uuid::Uuid) -> CasResult<Option<ShardRecord>> {
        StateMachine::shard_record(&self.directory_path, &self.cipher, transaction).map_err(storage_error)
    }

    pub fn unreleased_shard_records(&self) -> CasResult<Vec<(uuid::Uuid, ShardRecord)>> {
        StateMachine::unreleased_shard_records(&self.directory_path, &self.cipher).map_err(storage_error)
    }

    /// Solicita captura e purga da cobertura existente sem aguardar a próxima proposta.
    /// O armazenamento só libera prefixo depois da publicação durável do snapshot.
    pub async fn request_snapshot(&self) -> CasResult<()> {
        let _permit = self.proposal_permit()?;
        if self.snapshot_log_bytes.is_none() { return Err(storage_error(state::snapshot_unsupported())); }
        let snapshot = self.raft.metrics().borrow_watched().snapshot;
        if let Some(snapshot) = snapshot {
            self.raft.trigger().purge_log(snapshot.index).await.map_err(storage_error)?;
        }
        self.raft.trigger().snapshot().await.map_err(storage_error)
    }

    /// Aguarda confirmação de quórum e aplicação da fronteira antes de liberar o serviço SQL.
    pub async fn wait_for_recovery(&self, limit: Duration) -> CasResult<()> {
        tokio::time::timeout(limit, async {
            self.raft.wait_for_recovery(Some(limit)).await.map_err(storage_error)?;
            loop {
                if self.authorize_read(Duration::from_secs(2)).await.is_ok() { return Ok(()); }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }).await.map_err(|_| CasError::Storage("recuperação Raft sem confirmação de quórum no prazo".into()))?
    }


    pub async fn start(opts: ClusterOptions, applier: Arc<dyn Applier>) -> CasResult<Self> {
        let listener = TcpListener::bind(&opts.listen).await.map_err(storage_error)?;
        Self::start_with_listener(opts, applier, listener).await
    }

    /// Inicia o nó com um listener Raft já reservado pelo chamador, sem novo bind.
    /// O endereço local do listener prevalece sobre `opts.listen`.
    pub async fn start_with_listener(
        opts: ClusterOptions,
        applier: Arc<dyn Applier>,
        listener: TcpListener,
    ) -> CasResult<Self> {
        Self::start_node(opts, applier, listener, SNAPSHOT_MAX_UNPURGED_BYTES, false).await
    }

    /// Reabre exclusivamente uma identidade existente, reconstruindo o motor antes de iniciar o Raft.
    pub async fn recover_with_listener(opts: ClusterOptions, applier: Arc<dyn Applier>, listener: TcpListener) -> CasResult<Self> {
        Self::start_node(opts, applier, listener, SNAPSHOT_MAX_UNPURGED_BYTES, true).await
    }

    /// Transporte autenticado por nó; um aprendiz nunca inicializa um grupo.
    pub async fn start_with_peer_tls(
        opts: ClusterOptions, applier: Arc<dyn Applier>, listener: TcpListener, tls: PeerTls, recover: bool, learner: bool,
    ) -> CasResult<Self> {
        Self::start_node_with_transport(opts, applier, listener, SNAPSHOT_MAX_UNPURGED_BYTES, recover, Some(tls), learner).await
    }

    /// Semeia apenas um diretório novo, no menor ID. Os demais recebem o snapshot pelo Raft.
    pub fn seed(opts: ClusterOptions, applier: &dyn Applier) -> CasResult<()> {
        let mut members = BTreeMap::new();
        for peer in opts.peers {
            if peer.raft_addr.is_empty() || members.insert(peer.id, BasicNode::new(peer.raft_addr)).is_some() {
                return Err(CasError::Invalid("Peer Raft duplicado ou sem endereço.".into()));
            }
        }
        if members.keys().next() != Some(&opts.node_id) || opts.secret.is_empty() {
            return Err(CasError::Invalid("A semente Raft exige o menor ID, segredo e pasta nova de consenso.".into()));
        }
        std::fs::create_dir(&opts.dir)?;
        let (released, _) = oneshot::channel();
        let directory = Arc::new(DirectoryLock::open(&opts.dir, released)?);
        let cipher = Arc::new(group_cipher(&opts.secret, applier.shard_group()));
        directory.bootstrap(opts.node_id, &cipher)?;
        let vote = Vote::new_committed(1, opts.node_id);
        let boundary = StateMachine::seed(&directory, &cipher, applier, vote, members).map_err(storage_error)?;
        LogStore::seed(directory, cipher, vote, boundary).map_err(storage_error)
    }

    async fn start_node(
        opts: ClusterOptions, applier: Arc<dyn Applier>, listener: TcpListener, snapshot_byte_limit: u64, recover: bool,
    ) -> CasResult<Self> {
        Self::start_node_with_transport(opts, applier, listener, snapshot_byte_limit, recover, None, false).await
    }

    async fn start_node_with_transport(
        opts: ClusterOptions, applier: Arc<dyn Applier>, listener: TcpListener, snapshot_byte_limit: u64,
        recover: bool, tls: Option<PeerTls>, learner: bool,
    ) -> CasResult<Self> {
        let mut members = BTreeMap::new();
        for peer in opts.peers {
            if peer.raft_addr.is_empty() || members.insert(peer.id, BasicNode::new(peer.raft_addr)).is_some() {
                return Err(CasError::Invalid("peer Raft duplicado ou sem endereço".into()));
            }
        }
        if members.is_empty() || members.contains_key(&opts.node_id) == learner || opts.secret.is_empty() || (learner && tls.is_none()) {
            return Err(CasError::Invalid("Raft exige peers iniciais e segredo; aprendiz usa ID novo e TLS por nó".into()));
        }
        let snapshots = applier.snapshots_enabled();
        let first_snapshot = snapshots && applier.shard_group().is_none();
        let snapshot_applier = applier.clone();
        let config = Config {
            cluster_name: "casSQL".into(),
            heartbeat_interval: opts.heartbeat_ms,
            election_timeout_min: opts.election_min_ms,
            election_timeout_max: opts.election_max_ms,
            snapshot_policy: if snapshots { SnapshotPolicy::LogsSinceLast(SNAPSHOT_LOG_THRESHOLD) } else { SnapshotPolicy::Never },
            max_in_snapshot_log_to_keep: if snapshots { SNAPSHOT_RETAINED_LOGS } else { u64::MAX },
            ..Config::default()
        }
        .validate()
        .map_err(storage_error)?;

        let (released, directory_released) = oneshot::channel();
        let recovery_members = recover.then(|| members.clone());
        let dynamic = tls.is_some();
        let (cipher, directory_path, logs, mut machine, pristine) = tokio::task::spawn_blocking(move || {
            let directory = Arc::new(DirectoryLock::open(&opts.dir, released).map_err(storage_error)?);
            let directory_path = directory.path.clone();
            let cipher = Arc::new(group_cipher(&opts.secret, applier.shard_group()));
            if learner { directory.bootstrap(opts.node_id, &cipher).map_err(storage_error)?; }
            if recovery_members.is_some() { DirectoryLock::verify_reopen(&directory.path, opts.node_id, &cipher)?; }
            let awaiting_image = (learner || recovery_members.is_some())
                && StateMachine::awaiting_first_snapshot(&directory.path, &cipher).map_err(storage_error)?;
            let (machine, logs, pristine) = if let Some(members) = recovery_members.filter(|_| !awaiting_image) {
                let (machine, logs) = StateMachine::recover(directory, cipher.clone(), applier, &members, dynamic)?;
                (machine, logs, false)
            } else {
                directory.bootstrap(opts.node_id, &cipher).map_err(storage_error)?;
                let machine = StateMachine::open(directory.clone(), cipher.clone(), applier)?;
                if !dynamic && machine.requires_peer_tls() {
                    return Err(CasError::Invalid("Filiação reconfigurada exige manter transporte TLS por nó".into()));
                }
                let (logs, pristine) = LogStore::open(directory, cipher.clone(), machine.last_applied()).map_err(storage_error)?;
                (machine, logs, pristine && !recover)
            };
            Ok::<_, CasError>((cipher, directory_path, logs, machine, pristine))
        })
        .await
        .map_err(storage_error)??;
        let sql_v4 = machine.sql_v4_status();
        let sql_policy_index = machine.sql_policy_status();

        let mut network = Network::new(opts.node_id, cipher.clone()).with_original_members(members.clone());
        if let Some(tls) = tls {
            network = network.with_peer_tls(tls);
        }
        if learner { network = network.with_replacement_learner(); }
        network.validate_admission_config()?;
        if dynamic {
            let (membership, records, rotations) = StateMachine::peer_configuration(&directory_path, &cipher).map_err(storage_error)?;
            network.verify_peer_configuration(&membership, &records, &rotations)
                .map_err(|_| CasError::Invalid("Identidades TLS divergem do histórico de substituição Raft".into()))?;
            machine.set_identity_policy(network.identities());
        }
        let snapshot_log_bytes = snapshots.then(|| logs.synced_bytes());
        let raft = Raft::new(opts.node_id, Arc::new(config), network.clone(), logs, machine)
            .await
            .map_err(storage_error)?;
        let _ = network.metrics.set(raft.metrics());

        let bootstrap = !learner && pristine && members.first_key_value().map(|(&id, _)| id) == Some(opts.node_id);
        let admission = Arc::new(RwLock::new(()));
        network.sql_v2 = snapshot_applier.supports_sql_v2();
        network.sql_v3 = snapshot_applier.supports_sql_v3();
        network.sql_v4 = snapshot_applier.supports_sql_v4();
        let server = network.clone().serve(listener, raft.clone(), members.clone(), admission.clone(),
            snapshots.then(|| (directory_path.clone(), snapshot_applier.clone())));
        if bootstrap {
            match raft.initialize(members.clone()).await {
                Ok(()) | Err(RaftError::APIError(InitializeError::NotAllowed(_))) => {}
                Err(error) => {
                    drop(server);
                    let _ = raft.try_shutdown().await;
                    let _ = directory_released.await;
                    return Err(storage_error(error));
                }
            }
        }

        let mut metrics = raft.metrics();
        let (leader_tx, leader) = watch::channel(metrics.borrow_and_update().current_leader);
        tokio::spawn(async move {
            while metrics.changed().await.is_ok() {
                let current = metrics.borrow_and_update().current_leader;
                leader_tx.send_if_modified(|last| {
                    let changed = *last != current;
                    *last = current;
                    changed
                });
            }
            leader_tx.send_replace(None);
        });

        let mut snapshot_tasks = tokio::task::JoinSet::new();
        if let Some(bytes) = &snapshot_log_bytes {
            snapshot_tasks.spawn(snapshot_under_pressure(raft.clone(), admission.clone(), bytes.clone(), snapshot_byte_limit));
        }
        if first_snapshot {
            snapshot_tasks.spawn(publish_first_snapshot(raft.clone(), admission.clone()));
        }

        Ok(Self { node_id: opts.node_id, applier: snapshot_applier, raft, leader, server, directory_released, directory_path, cipher, network, peers: members,
             dynamic, sql_v4, sql_policy_index, replacement: tokio::sync::Mutex::new(()),
            admission, snapshot_log_bytes, snapshot_byte_limit, snapshot_tasks })
    }

    /// Autentica o bootstrap existente e confere a identidade antes de reabrir o nó.
    /// O chamador deve manter a trava dos dados até concluir a reabertura.
    pub async fn verify_reopen(dir: PathBuf, node_id: u64, secret: Vec<u8>) -> CasResult<()> {
        Self::verify_group_reopen(dir, node_id, secret, None).await
    }

    pub async fn verify_group_reopen(dir: PathBuf, node_id: u64, secret: Vec<u8>, group: Option<u64>) -> CasResult<()> {
        if secret.is_empty() {
            return Err(CasError::Invalid("a reabertura Raft exige um segredo".into()));
        }
        tokio::task::spawn_blocking(move || DirectoryLock::verify_reopen(&dir, node_id, &group_cipher(&secret, group)))
            .await.map_err(storage_error)?
    }

    /// Retorna o índice após confirmação e aplicação local no líder.
    pub async fn propose(&self, payload: Vec<u8>) -> CasResult<u64> {
        let _permit = self.proposal_permit()?;
        self.check_snapshot_space()?;
        // Uma sequência JSON pode gastar quatro bytes por byte da carga (dígitos e vírgula).
        if payload.len() > MAX_SQL_PAYLOAD_BYTES {
            return Err(CasError::Storage("carga Raft excede o tamanho máximo da entrada".into()));
        }
        self.raft.client_write(Payload::Sql(payload)).await
            .map(|response| response.log_id.index)
            .map_err(client_write_error)
    }

    /// Admite uma operação de sessão somente na época que criou a transação.
    pub async fn propose_in_epoch(&self, payload: Vec<u8>, epoch: LeaderEpoch) -> CasResult<u64> {
        self.write_in_epoch(Payload::Sql(payload), epoch).await
    }

    async fn write_in_epoch(&self, payload: Payload, epoch: LeaderEpoch) -> CasResult<u64> {
        let _permit = self.proposal_permit()?;
        if matches!(&payload, Payload::Sql(bytes) | Payload::SqlV2 { sql_v2: bytes } | Payload::SqlV3 { sql_v3: bytes } if bytes.len() > MAX_SQL_PAYLOAD_BYTES) {
            return Err(CasError::Storage("carga Raft excede o tamanho máximo da entrada".into()));
        }
        let leader = openraft::impls::leader_id_adv::LeaderId { term: epoch.term, node_id: epoch.node_id };
        let (responder, response) = openraft::impls::ProgressResponder::complete_only();
        self.raft.write(payload).with_leader(leader).responder(responder).await
            .map_err(storage_error)?;
        response.await.map_err(storage_error)?
            .map(|result| result.log_id.index)
            .map_err(|error| client_write_error(RaftError::APIError(error)))
    }

    pub fn node_id(&self) -> u64 {
        self.node_id
    }

    pub fn is_voter(&self, id: u64) -> bool {
        let metrics = self.raft.metrics();
        let metrics = metrics.borrow_watched();
        let voters = metrics.committed_membership_config.get_joint_config();
        !voters.is_empty() && voters.iter().all(|voters| voters.contains(&id))
    }

    pub fn uses_peer_tls(&self) -> bool {
        self.dynamic
    }

    pub fn replacements(&self) -> CasResult<Vec<NodeReplacement>> {
        if !self.dynamic { return Ok(Vec::new()); }
        read_replacements(&self.directory_path, &self.cipher)
    }

    /// Registra a intenção, sincroniza o aprendiz e usa o protocolo de membership do OpenRaft.
    /// O chamador deve verificar a autorização efetiva do operador antes de invocar.
    pub async fn replace_node(&self, intent: NodeReplacement, operator: ReplacementOperator, limit: Duration) -> CasResult<ReplacementStatus> {
        if !self.dynamic || !self.is_leader() || intent.request.is_nil() || intent.new_id == 0
            || operator.login.is_empty() || operator.login.len() > 512
            || intent.new_id == intent.retired_id || self.peers.contains_key(&intent.new_id)
            || !self.network.has_peer_identity(intent.new_id)
            || ![intent.raft_addr, intent.tds_addr].into_iter().all(|addr| !addr.ip().is_unspecified() && addr.port() != 0)
            || intent.tds_addr.port() == u16::MAX || intent.raft_addr == intent.tds_addr
        {
            return Err(CasError::Invalid("Pedido de substituição Raft inválido".into()));
        }
        let _operation = self.replacement.try_lock().map_err(|_| CasError::Invalid("Outra substituição Raft está em andamento".into()))?;
        let _permit = self.proposal_permit()?;
        let result = tokio::time::timeout(limit, self.replace_node_inner(intent, operator)).await;
        match result {
            Ok(result) => result,
            Err(_) => Ok(ReplacementStatus::Waiting),
        }
    }

    async fn replace_node_inner(&self, intent: NodeReplacement, operator: ReplacementOperator) -> CasResult<ReplacementStatus> {
        let epoch = self.leader_epoch().ok_or_else(not_leader)?;
        self.authorize_read(Duration::from_secs(3)).await?;
        let (_, recorded, rotations) = StateMachine::peer_configuration(&self.directory_path, &self.cipher).map_err(storage_error)?;
        let configured: [u8; 32] = sha2::Sha256::digest(self.network.peer_leaf(intent.new_id).ok_or_else(not_leader)?).into();
        let previous = recorded.iter().find(|record| record.replacement == intent);
        if previous.is_some_and(|record| rotations.get(&intent.new_id).map_or(record.leaf_sha256 != configured,
            |rotation| rotation.intent.new_leaf != configured && (rotation.intent.finalize || rotation.intent.old_leaf != configured))) {
            return Err(CasError::Invalid("Certificado do aprendiz diverge do pedido registrado".into()));
        }
        let committed = self.raft.metrics().borrow_watched().committed_membership_config.clone();
        if previous.is_some() && committed.get_joint_config().len() == 1
            && !committed.voter_ids().any(|id| id == intent.retired_id)
        {
            return Ok(ReplacementStatus::Promoted);
        }
        if intent.retired_id == self.node_id {
            return Err(CasError::Invalid("A substituição deve ser concluída por um líder que permaneça no grupo".into()));
        }
        if self.applier.sql_v2_enabled() && !self.network.supports_sql_v2(intent.new_id, &intent.raft_addr.to_string()).await {
            return Err(sql_v2::unavailable());
        }
        if self.applier.sql_v3_enabled() && !self.network.supports_sql_v3(intent.new_id, &intent.raft_addr.to_string()).await {
            return Err(sql_v2::unavailable_v3());
        }
        if self.sql_v4_enabled() && !self.network.supports_sql_v4(intent.new_id, &intent.raft_addr.to_string()).await {
            return Err(CasError::Sql { number: 40510, message: "Aprendiz não confirmou suporte ao SQL Raft V4.".into() });
        }
        if previous.is_none() {
            if self.peers.values().any(|peer| peer.addr == intent.raft_addr.to_string())
                || recorded.iter().any(|record| record.replacement.raft_addr == intent.raft_addr || record.replacement.tds_addr == intent.tds_addr)
            {
                return Err(CasError::Invalid("Endereço de substituição Raft já utilizado".into()));
            }
            let leader = openraft::impls::leader_id_adv::LeaderId { term: epoch.term, node_id: epoch.node_id };
            let (responder, response) = openraft::impls::ProgressResponder::complete_only();
            let record = RecordedReplacement { replacement: intent.clone(), operator, leaf_sha256: configured };
            self.raft.write(Payload::ReplaceNode(record)).with_leader(leader).responder(responder).await.map_err(storage_error)?;
            response.await.map_err(storage_error)?.map_err(|error| client_write_error(RaftError::APIError(error)))?;
            if !self.replacements()?.contains(&intent) {
                return Err(CasError::Invalid("Pedido Raft conflita com uma substituição ou identidade existente".into()));
            }
        }
        let mut membership = self.raft.metrics().borrow_watched().committed_membership_config.clone();
        let mut voters = membership.get_joint_config().last().cloned().ok_or_else(not_leader)?;
        let peer = BasicNode::new(intent.raft_addr);
        if membership.membership().get_node(&intent.new_id).is_none() {
            self.raft.change_membership_if(ChangeMembers::AddNodes(BTreeMap::from([(intent.new_id, peer.clone())])), true,
                membership_preconditions(epoch, *membership.log_id())).await.map_err(client_write_error)?;
            membership = self.raft.wait(Some(Duration::from_secs(3))).metrics(|metrics| {
                metrics.committed_membership_config.membership().get_node(&intent.new_id) == Some(&peer)
            }, "filiação do aprendiz confirmada").await.map_err(storage_error)?.committed_membership_config;
            voters = membership.get_joint_config().last().cloned().ok_or_else(not_leader)?;
        }
        if membership.membership().get_node(&intent.new_id) != Some(&peer) {
            return Err(CasError::Invalid("Endereço do aprendiz diverge da filiação confirmada".into()));
        }
        match membership.get_joint_config().as_slice() {
            [original] if original.contains(&intent.retired_id) && !original.contains(&intent.new_id) => {
                let membership_boundary = membership.log_id().ok_or_else(not_leader)?;
                self.raft.trigger().snapshot().await.map_err(storage_error)?;
                let metrics = self.raft.wait(Some(Duration::from_secs(10))).metrics(|metrics| {
                    disk::covers(metrics.snapshot, membership_boundary)
                }, "snapshot da admissão do aprendiz").await.map_err(storage_error)?;
                let boundary = metrics.snapshot.ok_or_else(not_leader)?;
                self.raft.trigger().purge_log(boundary.index).await.map_err(storage_error)?;
                loop {
                    if self.leader_epoch() != Some(epoch) { return Err(not_leader()); }
                    if self.network.replacement_applied(intent.new_id, &peer.addr, intent.request, boundary).await.unwrap_or(false) { break; }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                voters.remove(&intent.retired_id);
                voters.insert(intent.new_id);
            }
            [original, target] if original.contains(&intent.retired_id) && !original.contains(&intent.new_id) => {
                let mut expected = original.clone();
                expected.remove(&intent.retired_id);
                expected.insert(intent.new_id);
                if target != &expected {
                    return Err(CasError::Invalid("Filiação conjunta não corresponde ao pedido de substituição".into()));
                }
                // A promoção conjunta já passou pela barreira; finalize a mesma troca.
            }
            _ => return Err(CasError::Invalid("Filiação Raft incompatível com a substituição registrada".into())),
        }
        self.raft.change_membership_if(ChangeMembers::ReplaceAllVoters(voters), false,
            membership_preconditions(epoch, *membership.log_id())).await.map_err(client_write_error)?;
        Ok(ReplacementStatus::Promoted)
    }

    // O limite é de admissão dos lotes avulsos, não cota física: propostas em voo,
    // tráfego de consenso e operações ligadas a uma época ainda podem avançar.
    fn check_snapshot_space(&self) -> CasResult<()> {
        if self.snapshot_log_bytes.as_ref().is_some_and(|bytes| {
            bytes.load(Ordering::Relaxed) >= self.snapshot_byte_limit
        }) {
            return Err(CasError::Sql { number: 976, message: "Log Raft aguarda compactação para admitir novos lotes.".into() });
        }
        Ok(())
    }

    pub fn current_leader(&self) -> Option<u64> {
        self.raft.metrics().borrow_watched().current_leader
    }

    /// Confirma uma fronteira com quórum e aguarda sua aplicação, inclusive no seguidor.
    pub async fn authorize_read(&self, limit: Duration) -> CasResult<()> {
        let unavailable = || CasError::Sql { number: 976, message: "Política do cluster indisponível para leitura.".into() };
        // Etapa em curso, tentativas e última falha: o 976 não diz onde a leitura parou.
        let progress = std::sync::Mutex::new(("sem líder conhecido", 0_u32, String::new()));
        let step = |stage| progress.lock().unwrap_or_else(|error| error.into_inner()).0 = stage;
        let failed = |error: String| { progress.lock().unwrap_or_else(|error| error.into_inner()).2 = error; unavailable() };
        let attempt = || async {
            step("sem líder conhecido");
            progress.lock().unwrap_or_else(|error| error.into_inner()).1 += 1;
            let leader = self.current_leader().ok_or_else(unavailable)?;
            let boundary = if leader == self.node_id {
                step("confirmação da maioria no líder");
                read_index(&self.raft).await.map_err(|error| failed(error.to_string()))?
            } else {
                let peer = self.raft.metrics().borrow_watched().committed_membership_config.membership().get_node(&leader)
                    .or_else(|| self.peers.get(&leader)).cloned().ok_or_else(unavailable)?;
                step("pergunta ao líder");
                self.network.read_index(leader, &peer.addr).await.map_err(|error| failed(error.to_string()))?
            };
            if boundary.committed_leader_id().node_id != leader || self.current_leader() != Some(leader) {
                return Err(failed("o líder mudou".into()));
            }
            step("aplicação local");
            Linearizer::new(leader, boundary, None, None).await_ready(&self.raft).await.map_err(|error| failed(error.to_string()))?;
            if self.current_leader() != Some(leader) { return Err(failed("o líder mudou".into())); }
            Ok::<(), CasError>(())
        };
        // Sem líder conhecido ou com eleição em curso, a confirmação é repetida até o prazo. A tentativa presa ao mandato anterior é
        // refeita quando ele muda: a prova dele não serve mais, e o líder antigo pode nunca responder.
        let mut metrics = self.raft.metrics();
        tokio::time::timeout(limit, async {
            loop {
                let vote = metrics.borrow_watched().vote;
                let changed = async {
                    while metrics.changed().await.is_ok() {
                        if metrics.borrow_watched().vote != vote { return; }
                    }
                    std::future::pending().await
                };
                tokio::select! {
                    biased;
                    result = attempt() => if result.is_ok() { return; },
                    () = changed => {}
                }
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
        }).await.map_err(|_| {
            let (stage, attempts, error) = &*progress.lock().unwrap_or_else(|error| error.into_inner());
            let metrics = self.raft.metrics();
            let metrics = metrics.borrow_watched();
            tracing::warn!(node = self.node_id, stage, attempts, last_error = %error, limit_ms = limit.as_millis() as u64, vote = %metrics.vote,
                applied = ?metrics.last_applied, last_log = ?metrics.last_log_index, "leitura Raft recusada no prazo");
            unavailable()
        })
    }

    pub fn status(&self) -> ClusterStatus {
        let metrics = self.raft.metrics();
        let metrics = metrics.borrow_watched();
        let logs = self.network.empty_logs.lock().unwrap_or_else(|error| error.into_inner());
        Self::status_from_metrics(&metrics, self.node_id, self.status_group_id(), &logs)
    }

    /// Primeira imagem local que o consenso já reconhece como publicada.
    pub fn snapshot_index(&self) -> Option<u64> {
        self.raft.metrics().borrow_watched().snapshot.map(|id| id.index)
    }

    /// A consulta pode continuar após o cancelamento do TDS. Retém só o receptor e os dados de leitura.
    pub fn status_reader(&self) -> impl Fn() -> Option<(ClusterStatus, Vec<NodeReplacement>)> + Send + Sync + 'static {
        let metrics = self.raft.metrics();
        let (node_id, group_id) = (self.node_id, self.status_group_id());
        let empty_logs = self.network.empty_logs.clone();
        let replacements = self.dynamic.then(|| (self.directory_path.clone(), self.cipher.clone()));
        move || {
            let status = {
                let metrics = metrics.borrow_watched();
                metrics.running_state.as_ref().ok()?;
                let logs = empty_logs.lock().unwrap_or_else(|error| error.into_inner());
                Self::status_from_metrics(&metrics, node_id, group_id, &logs)
            };
            let replacements = replacements.as_ref().map_or_else(Vec::new, |(path, cipher)| {
                read_replacements(path, cipher).unwrap_or_default()
            });
            Some((status, replacements))
        }
    }

    fn status_group_id(&self) -> [u8; 16] {
        let mut identity = sha2::Sha256::new();
        for (id, peer) in &self.peers { identity.update(format!("{id}={};", peer.addr)); }
        let mut group_id = [0; 16];
        group_id.copy_from_slice(&identity.finalize()[..16]);
        group_id
    }

    fn status_from_metrics(metrics: &RaftMetrics<Types>, node_id: u64, group_id: [u8; 16], logs: &network::EmptyLogs) -> ClusterStatus {
        let leader = metrics.current_leader;
        let committed = metrics.local_committed.map(|id| id.index);
        let quorum_committed = metrics.cluster_committed.map(|id| id.index);
        let applied = metrics.last_applied.map(|id| id.index);
        let quorum_recent = metrics.last_quorum_acked.map(|at| at.elapsed() < MEMBER_CONTACT_LIMIT);
        let membership = &metrics.committed_membership_config;
        let voters: std::collections::BTreeSet<_> = membership.voter_ids().collect();
        let members = membership.nodes().map(|(&id, node)| {
            let (connected, replicated, progress) = if id == node_id {
                (Some(true), None, applied)
            } else if let Some(replication) = &metrics.replication {
                let connected = metrics.heartbeat.as_ref().and_then(|acks| acks.get(&id))
                    .map(|contact| contact.is_some_and(|at| at.elapsed() < MEMBER_CONTACT_LIMIT));
                let matched = replication.get(&id).copied().flatten().map(|id| id.index);
                (connected, matched, matched.filter(|_| connected == Some(true)))
            } else {
                let contact = metrics.last_leader_contact.filter(|_| leader == Some(id));
                (contact.map(|at| at.elapsed() < MEMBER_CONTACT_LIMIT), None, None)
            };
            let entries_behind = quorum_committed.zip(progress).map(|(end, index)| end.saturating_sub(index));
            let log_lost = logs.observed(id == node_id, id, metrics.vote, metrics.state == ServerState::Leader);
            MemberStatus { id, raft_addr: node.addr.clone(), voter: voters.contains(&id), connected, replicated, entries_behind, log_lost }
        }).collect();
        ClusterStatus { group_id, node_id, leader, term: metrics.current_term, committed, quorum_committed, applied, quorum_recent, members }
    }

    pub fn is_leader(&self) -> bool {
        let metrics = self.raft.metrics();
        let metrics = metrics.borrow_watched();
        metrics.state == ServerState::Leader && metrics.current_leader == Some(self.node_id)
    }

    /// Época local candidata para uma proposta; a aplicação confere a época do log.
    pub fn leader_epoch(&self) -> Option<LeaderEpoch> {
        let metrics = self.raft.metrics();
        let metrics = metrics.borrow_watched();
        let leader = metrics.vote.leader_id();
        (metrics.state == ServerState::Leader && metrics.current_leader == Some(self.node_id)
            && metrics.vote.is_committed() && leader.node_id == self.node_id)
            .then_some(LeaderEpoch { term: leader.term, node_id: leader.node_id })
    }

    pub fn leader_watch(&self) -> watch::Receiver<Option<u64>> {
        self.leader.clone()
    }

    fn proposal_permit(&self) -> CasResult<RwLockReadGuard<'_, ()>> {
        self.admission.try_read().map_err(|_| CasError::Sql {
            number: 976,
            message: "Propostas Raft pausadas para encerramento.".into(),
        })
    }

    /// Fecha novas entradas no core e aguarda aplicar todo o commit local aceito.
    /// `None` indica que o core ainda pode avançar sozinho; o nó permanece ativo.
    pub async fn try_shutdown_cut(&self) -> CasResult<Option<ShutdownCut>> {
        let admission = self.admission.clone().write_owned().await;
        let runtime = self.raft.runtime_config();
        let cut = ShutdownCut {
            raft: self.raft.clone(), elections_enabled: runtime.is_elect_enabled(), _admission: admission,
        };
        runtime.elect(false);

        // A consulta entra na mesma fila das propostas e dos Appends cujo chamador expirou.
        let node_id = self.node_id;
        let boundary = self.raft.with_raft_state(move |state| {
            let vote = state.vote_ref();
            let committed = state.local_committed();
            if !vote.is_committed() { return None; }
            if vote.leader_id().node_id == node_id {
                // ACKs de replicação ainda podem chegar a um líder. Sem sufixo, não há o que confirmar.
                if state.server_state != ServerState::Leader || state.log_ids.last() != committed {
                    return None;
                }
            } else if !matches!(state.server_state, ServerState::Follower | ServerState::Learner) {
                // Eleições automáticas estão pausadas, mas uma campanha anterior pode estar em voo.
                return None;
            }
            Some(committed.copied())
        }).await.map_err(storage_error)?;
        let Some(boundary) = boundary else { return Ok(None); };
        let progress = self.raft.wait(None).ge(Metric::Applied(boundary), "corte para encerramento Raft")
            .await.map_err(storage_error)?;
        Ok((progress.running_state.is_ok() && progress.local_committed == boundary
            && progress.last_applied == boundary).then_some(cut))
    }

    /// Encerra o nó e verifica em disco que o commit local foi aplicado sem pendências.
    /// Aguarda brevemente a aplicação antes de parar o core; depois espera o diretório
    /// ser liberado. Um aplicador bloqueado pode atrasar essa última espera.
    pub async fn shutdown(mut self) -> CasResult<()> {
        self.snapshot_tasks.shutdown().await;
        self.server.stop().await;
        let committed = self.raft.metrics().borrow_watched().local_committed.map(|log_id| log_id.index);
        if committed.is_some() {
            // A validação final usa o commit persistido, que pode avançar depois desta leitura.
            let _ = self.raft.wait(Some(SHUTDOWN_APPLY_WAIT))
                .applied_index_at_least(committed, "aplicação antes de encerrar Raft").await;
        }
        let joined = self.raft.try_shutdown().await;
        let released = self.directory_released.await;
        joined.map_err(storage_error)?;
        released.map_err(storage_error)?;

        {
            let metrics = self.raft.metrics();
            let metrics = metrics.borrow_watched();
            match (&metrics.running_state, metrics.state) {
                (Err(Fatal::Stopped), ServerState::Shutdown) => {}
                (Err(Fatal::Stopped) | Ok(()), _) => {
                    return Err(CasError::Storage("Raft não publicou o estado final de encerramento".into()));
                }
                (Err(error), _) => return Err(CasError::Storage(format!("falha no encerramento Raft: {error}"))),
            }
        }
        let (path, cipher) = (self.directory_path, self.cipher);
        tokio::task::spawn_blocking(move || DirectoryLock::verify_shutdown(&path, &cipher))
            .await.map_err(storage_error)?
    }
}

fn read_replacements(path: &std::path::Path, cipher: &Aes256GcmCipher) -> CasResult<Vec<NodeReplacement>> {
    StateMachine::replacements(path, cipher)
        .map(|records| records.into_iter().map(|record| record.replacement).collect())
        .map_err(storage_error)
}

async fn snapshot_under_pressure(raft: ClusterRaft, admission: Arc<RwLock<()>>, bytes: Arc<AtomicU64>, limit: u64) {
    let mut retries = tokio::time::interval(SNAPSHOT_PRESSURE_RETRY);
    retries.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let metrics = raft.metrics();
    loop {
        retries.tick().await;
        let (snapshot, purged) = {
            let current = metrics.borrow_watched();
            if current.running_state.is_err() { break; }
            (current.snapshot, current.purged)
        };
        if bytes.load(Ordering::Relaxed) < limit { continue; }
        let Ok(_permit) = admission.try_read() else { continue; };
        // Sob pressão, aproveitar toda a cobertura disponível, mesmo abaixo do lote
        // mínimo e da retenção padrão do OpenRaft. O storage ainda valida a imagem.
        let result = if let Some(snapshot) = snapshot.filter(|id| !disk::covers(purged, *id)) {
            raft.trigger().purge_log(snapshot.index).await
        } else {
            raft.trigger().snapshot().await
        };
        if result.is_err() { break; }
    }
}

async fn publish_first_snapshot(raft: ClusterRaft, admission: Arc<RwLock<()>>) {
    let mut metrics = raft.metrics();
    loop {
        let ready = {
            let current = metrics.borrow_and_update();
            if current.running_state.is_err() || current.snapshot.is_some() { return; }
            current.committed_membership_config.log_id().is_some_and(|id| disk::covers(current.last_applied, id))
        };
        if ready {
            if let Ok(_permit) = admission.try_read() {
                if raft.trigger().snapshot().await.is_err() { return; }
            }
            // A máquina pode adiar a captura; não reagir a cada aplicação ou heartbeat.
            tokio::time::sleep(SNAPSHOT_PRESSURE_RETRY).await;
        } else if metrics.changed().await.is_err() {
            return;
        }
    }
}

async fn read_index(raft: &ClusterRaft) -> CasResult<LogId> {
    let proof = raft.get_read_linearizer(ReadPolicy::ReadIndex).await.map_err(storage_error)?;
    Ok(*proof.read_log_id().log_id())
}

fn derive_cipher(secret: &[u8]) -> Aes256GcmCipher {
    let mut key = [0; 32];
    // PBKDF2-HMAC-SHA256; sal fixo da versão do protocolo. Cada cluster deve ter seu segredo.
    pbkdf2::pbkdf2_hmac::<sha2::Sha256>(secret, b"casSQL Raft v1", 600_000, &mut key);
    Aes256GcmCipher::new(key)
}

fn group_cipher(secret: &[u8], group: Option<u64>) -> Aes256GcmCipher {
    if let Some(group) = group {
        let mut input = b"casSQL Raft grupo v1\0".to_vec();
        input.extend_from_slice(&group.to_le_bytes());
        input.extend_from_slice(secret);
        derive_cipher(&input)
    } else {
        derive_cipher(secret)
    }
}

fn client_write_error(error: RaftError<Types, ClientWriteError<Types>>) -> CasError {
    match error {
        RaftError::APIError(ClientWriteError::ForwardToLeader(forward)) => {
            let leader = forward.leader_id.map_or_else(|| "desconhecido".into(), |id| id.to_string());
            CasError::Sql {
                number: 976,
                message: format!("este nó não é o líder do cluster (líder atual: {leader})"),
            }
        }
        RaftError::APIError(ClientWriteError::LogEntryDiscarded(_)) => {
            CasError::Storage("resultado Raft indeterminado após troca de líder".into())
        }
        error => storage_error(error),
    }
}

fn not_leader() -> CasError {
    CasError::Sql { number: 976, message: "Liderança Raft não confirmada para a substituição".into() }
}

fn membership_preconditions(epoch: LeaderEpoch, membership: Option<LogId>) -> [Precondition<Types>; 2] {
    [
        Precondition::CommittedLeaderId { committed_leader_id: openraft::impls::leader_id_adv::LeaderId {
            term: epoch.term, node_id: epoch.node_id,
        } },
        Precondition::LastMembershipLogId { last_membership_log_id: membership },
    ]
}

pub(crate) fn storage_error(error: impl fmt::Display) -> CasError {
    CasError::Storage(error.to_string())
}

#[cfg(test)]
mod tests {
    use openraft::errors::ForwardToLeader;

    use super::*;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pressao_por_bytes_repete_captura_adiada_sem_nova_proposta() {
        use std::sync::atomic::AtomicBool;

        struct Applied {
            materialized: PathBuf,
            defer: AtomicBool,
            attempts: AtomicU64,
        }
        impl Applier for Applied {
            fn apply(&self, _index: u64, payload: &[u8]) {
                let mut file = std::fs::OpenOptions::new().append(true).open(&self.materialized).unwrap();
                file.write_all(payload).unwrap();
                file.sync_all().unwrap();
            }
            fn snapshots_enabled(&self) -> bool { true }
            fn capture_snapshot(&self, output: &mut dyn Write) -> io::Result<bool> {
                let defer = self.defer.load(Ordering::Acquire);
                self.attempts.fetch_add(1, Ordering::Release);
                if defer { return Ok(false); }
                io::copy(&mut std::fs::File::open(&self.materialized)?, output)?;
                Ok(true)
            }
        }

        let dir = std::env::temp_dir().join(format!("cassql_snapshot_pressure_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let materialized = dir.join("applied.fixture");
        std::fs::File::create_new(&materialized).unwrap();
        let applied = Arc::new(Applied { materialized, defer: AtomicBool::new(true), attempts: AtomicU64::new(0) });
        let mut listener = None;
        for port in 17660..=17699 {
            if let Ok(socket) = TcpListener::bind(("127.0.0.1", port)).await { listener = Some(socket); break; }
        }
        let listener = listener.expect("porta 176xx disponível");
        let address = listener.local_addr().unwrap().to_string();
        let opts = ClusterOptions { node_id: 1, listen: address.clone(), peers: vec![PeerAddr { id: 1, raft_addr: address }],
            dir, secret: cassql_core::det::DetSeed::fresh().seed.to_vec(), heartbeat_ms: 150,
            election_min_ms: 650, election_max_ms: 1300 };
        let node = ClusterNode::start_node(opts, applied.clone(), listener, 4096, false).await.unwrap();
        let wait = Duration::from_secs(15);
        node.raft.wait(Some(wait)).metrics(|m| m.state == ServerState::Leader, "eleição da fixture").await.unwrap();
        let index = tokio::time::timeout(wait, node.propose(vec![b'a'; 4096])).await.unwrap().unwrap();
        assert!(index < SNAPSHOT_LOG_THRESHOLD);
        assert!(matches!(node.propose(b"avulso".to_vec()).await, Err(CasError::Sql { number: 976, .. })));
        tokio::time::timeout(wait, async {
            while applied.attempts.load(Ordering::Acquire) < 2 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }).await.unwrap();
        assert!(node.raft.metrics().borrow_watched().snapshot.is_none());
        let epoch = node.leader_epoch().unwrap();
        let latest = tokio::time::timeout(wait, node.propose_in_epoch(b"fim".to_vec(), epoch)).await.unwrap().unwrap();
        applied.defer.store(false, Ordering::Release);
        node.raft.wait(Some(wait)).metrics(|m| m.purged.is_some_and(|id| id.index == latest), "purga por bytes").await.unwrap();
        assert!(node.propose(b"avulso".to_vec()).await.unwrap() > latest);
        tokio::time::timeout(wait, node.shutdown()).await.unwrap().unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn snapshot_recupera_seguidor_e_compacta_log_com_sufixo() {
        use openraft::entry::RaftEntry;
        use openraft::storage::RaftLogStorage;
        use openraft::RaftLogReader;

        struct Applied(PathBuf);
        impl Applier for Applied {
            fn apply(&self, _index: u64, payload: &[u8]) {
                let mut file = std::fs::OpenOptions::new().append(true).open(&self.0).unwrap();
                file.write_all(payload).unwrap();
                file.sync_all().unwrap();
            }

            fn snapshots_enabled(&self) -> bool { true }

            fn capture_snapshot(&self, output: &mut dyn Write) -> io::Result<bool> {
                io::copy(&mut std::fs::File::open(&self.0)?, output)?;
                Ok(true)
            }

            fn restore_snapshot(&self, _index: u64, _epoch: LeaderEpoch, input: &mut dyn Read) -> io::Result<()> {
                let stage = self.0.with_extension("stage");
                let mut file = std::fs::File::create_new(&stage)?;
                io::copy(input, &mut file)?;
                file.sync_all()?;
                drop(file);
                disk::replace_file(&stage, &self.0)
            }
        }

        let root = std::env::temp_dir().join(format!("cassql_snapshot_{}", uuid::Uuid::new_v4()));
        let mut listeners = Vec::new();
        for port in 17660..=17699 {
            if let Ok(listener) = TcpListener::bind(("127.0.0.1", port)).await { listeners.push(listener); }
            if listeners.len() == 3 { break; }
        }
        assert_eq!(listeners.len(), 3);
        let peers: Vec<_> = listeners.iter().enumerate().map(|(i, listener)| PeerAddr {
            id: i as u64 + 1, raft_addr: listener.local_addr().unwrap().to_string(),
        }).collect();
        let secret = cassql_core::det::DetSeed::fresh().seed.to_vec();
        let start = |i: usize, listener| {
            let opts = ClusterOptions {
                node_id: peers[i].id, listen: peers[i].raft_addr.clone(), peers: peers.clone(), dir: root.join(i.to_string()),
                secret: secret.clone(), heartbeat_ms: 300, election_min_ms: 1500, election_max_ms: 3000,
            };
            async move {
                std::fs::create_dir_all(&opts.dir).unwrap();
                let path = opts.dir.join("applied.fixture");
                std::fs::File::create_new(&path).unwrap();
                ClusterNode::start_with_listener(opts, Arc::new(Applied(path)), listener).await.unwrap()
            }
        };
        let offline = listeners.pop().unwrap();
        let second = listeners.pop().unwrap();
        let (first, second) = tokio::join!(start(0, listeners.pop().unwrap()), start(1, second));
        let wait = Duration::from_secs(20);
        let leader = tokio::time::timeout(wait, async {
            loop {
                for node in [&first, &second] {
                    if node.is_leader() && node.authorize_read(Duration::from_millis(400)).await.is_ok() {
                        return node;
                    }
                }
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
        }).await.unwrap();
        let chunk = vec![b'a'; 16 * 1024];
        let mut index = 0;
        for _ in 0..20 {
            index = tokio::time::timeout(wait, leader.propose(chunk.clone())).await.expect("commit do prefixo").unwrap();
        }
        let prefix = chunk.repeat(20);
        let boundary = leader.raft.with_raft_state(move |st| st.log_ids.get(index)).await.unwrap().unwrap();
        leader.raft.trigger().snapshot().await.unwrap();
        leader.raft.wait(Some(wait)).snapshot(boundary, "snapshot durável").await.unwrap();

        let suffix = b"sufixo";
        let suffix_index = tokio::time::timeout(wait, leader.propose(suffix.to_vec())).await.expect("commit do sufixo").unwrap();
        let log = leader.directory_path.join("log.raft");
        let before = std::fs::metadata(&log).unwrap().len();
        leader.raft.trigger().purge_log(index).await.unwrap();
        leader.raft.wait(Some(wait)).metrics(|m| m.purged == Some(boundary), "purga durável").await.unwrap();
        let after = std::fs::metadata(&log).unwrap().len() + std::fs::metadata(leader.directory_path.join("log-alt.raft")).unwrap().len();
        eprintln!("log Raft: {before} bytes antes, {after} bytes depois");
        assert!(after < before / 2, "{before} bytes antes, {after} depois");

        let follower = start(2, offline).await;
        follower.raft.wait(Some(wait)).applied_index_at_least(Some(suffix_index), "snapshot mais sufixo").await.unwrap();
        assert_eq!(std::fs::read(follower.directory_path.join("applied.fixture")).unwrap(), [prefix, suffix.to_vec()].concat());
        let reopened_dir = leader.directory_path.clone();
        let cipher = leader.cipher.clone();
        let applied = leader.raft.metrics().borrow_watched().last_applied;
        let vote = leader.raft.metrics().borrow_watched().vote;
        for node in [first, second, follower] {
            tokio::time::timeout(wait, node.shutdown()).await.expect("encerramento da fixture").unwrap();
        }

        let (release, _) = oneshot::channel();
        let directory = Arc::new(DirectoryLock::open(&reopened_dir, release).unwrap());
        let (mut disk, _) = LogStore::open(directory, cipher, applied).unwrap();
        assert_eq!(disk.read_vote().await.unwrap(), Some(vote));
        assert_eq!(disk.read_committed().await.unwrap().map(|id| id.index), Some(suffix_index));
        let retained = disk.try_get_log_entries(..).await.unwrap();
        assert_eq!(retained.len(), 1);
        assert_eq!(retained[0].index(), suffix_index);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn barreira_de_leitura_confirma_aplicacao_no_seguidor_e_recusa_sem_quorum() {
        use std::sync::atomic::{AtomicU64, Ordering};
        #[derive(Default)]
        struct Applied(AtomicU64);
        impl Applier for Applied {
            fn apply(&self, index: u64, _: &[u8]) { self.0.store(index, Ordering::Release); }
        }
        let data = std::env::temp_dir().join(format!("cassql_read_index_{}", uuid::Uuid::new_v4()));
        let mut listeners = Vec::new();
        for port in 17660..=17699 {
            if let Ok(listener) = TcpListener::bind(("127.0.0.1", port)).await { listeners.push(listener); }
            if listeners.len() == 3 { break; }
        }
        assert_eq!(listeners.len(), 3);
        let peers: Vec<_> = listeners.iter().enumerate().map(|(i, listener)| PeerAddr {
            id: i as u64 + 1, raft_addr: listener.local_addr().unwrap().to_string(),
        }).collect();
        let secret = cassql_core::det::DetSeed::fresh().seed.to_vec();
        let mut startup = tokio::task::JoinSet::new();
        let options = |i: usize| ClusterOptions {
                node_id: i as u64 + 1, listen: peers[i].raft_addr.clone(), peers: peers.clone(),
                dir: data.join(i.to_string()), secret: secret.clone(), heartbeat_ms: 150,
                election_min_ms: 650, election_max_ms: 1300,
        };
        for (i, listener) in listeners.into_iter().enumerate() {
            let applied = Arc::new(Applied::default());
            let opts = options(i);
            startup.spawn(async move { (ClusterNode::start_with_listener(opts, applied.clone(), listener).await.unwrap(), applied) });
        }
        let mut nodes = Vec::new();
        while let Some(node) = startup.join_next().await { nodes.push(node.unwrap()); }
        let leader = tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                if let Some(leader) = nodes.iter().position(|(node, _)| node.is_leader()) {
                    let id = nodes[leader].0.node_id();
                    if nodes.iter().all(|(node, _)| node.current_leader() == Some(id)) { break leader; }
                }
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
        }).await.unwrap();
        let (primary, _) = nodes.swap_remove(leader);
        let index = tokio::time::timeout(Duration::from_secs(8), primary.propose(b"SELECT 1".to_vec())).await.unwrap().unwrap();
        let (follower, applied) = nodes.pop().unwrap();
        follower.authorize_read(Duration::from_secs(8)).await.unwrap();
        assert!(applied.0.load(Ordering::Acquire) >= index);
        let observed = follower.status();
        assert_eq!(observed.leader, Some(primary.node_id()));
        assert_eq!(observed.group_id, primary.status().group_id);
        assert_eq!(observed.members.len(), 3);
        assert!(observed.members.iter().all(|member| member.voter));
        assert!(observed.members.iter().filter(|member| member.id != follower.node_id()).all(|member| member.entries_behind.is_none()));
        tokio::time::timeout(Duration::from_secs(8), async {
            loop {
                let leader_status = primary.status();
                let follower_status = follower.status();
                if leader_status.members.iter().all(|member| member.entries_behind == Some(0))
                    && follower_status.applied.is_some_and(|applied| applied >= index)
                    && follower_status.members.iter().any(|member| member.id == follower.node_id() && member.entries_behind == Some(0))
                { break; }
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
        }).await.expect("métricas de replicação alcançaram o índice confirmado");
        let primary_options = options(primary.node_id() as usize - 1);
        let primary = Arc::new(primary);
        let read_status = primary.status_reader();
        assert_eq!(read_status().unwrap().0.leader, Some(primary.node_id()));
        let primary = Arc::try_unwrap(primary).ok().expect("a fonte de status não retém o nó");
        primary.shutdown().await.unwrap();
        assert!(read_status().is_none());
        // O endereço do líder que caiu aceita a conexão e nunca responde: a leitura não pode ficar presa nele depois da eleição.
        let silent = std::net::TcpListener::bind(&primary_options.listen).unwrap();
        follower.authorize_read(Duration::from_secs(8)).await.expect("a leitura segue o novo líder");
        drop(silent);
        nodes.pop().unwrap().0.shutdown().await.unwrap();
        for _ in 0..3 {
            assert!(follower.wait_for_recovery(Duration::from_millis(200)).await.is_err());
        }
        assert!(matches!(follower.authorize_read(Duration::from_secs(3)).await, Err(CasError::Sql { number: 976, .. })));
        let restarted = ClusterNode::start(primary_options, Arc::new(Applied::default())).await.unwrap();
        follower.wait_for_recovery(Duration::from_secs(15)).await.unwrap();
        follower.shutdown().await.unwrap();
        restarted.shutdown().await.unwrap();
    }

    #[test]
    fn erro_976_indica_rejeicao_antes_da_gravacao() {
        let forward = ForwardToLeader::empty();
        let rejected = client_write_error(RaftError::APIError(ClientWriteError::ForwardToLeader(forward.clone())));
        assert!(matches!(rejected, CasError::Sql { number: 976, .. }));
        let discarded = client_write_error(RaftError::APIError(ClientWriteError::LogEntryDiscarded(forward)));
        assert!(matches!(discarded, CasError::Storage(message) if message.contains("indeterminado")));
    }
}
