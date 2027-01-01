use std::io;
use std::future::Future;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use cassql_core::{CasError, CasResult, ServerConfig};
use cassql_core::config::{EntraConfig, EntraIdentity};
use cassql_crypto::TlsConfigBuilder;
use cassql_diag::{ConnectionInfo, SessionInfo};
use cassql_exec::{Engine, ExecEvent, ExecResult, PreparedStmt, SessionState};
use cassql_exec::procedural::ScalarRpcArg;
use cassql_tds::login::{decode_entra_access_token, encode_fedauth_info, parse_fedauth_feature, parse_fedauth_packet,
    validate_login7_feature_ext, FedAuthFeature, FedAuthInfo, Login7Request, FEATURE_FEDAUTH, LOGIN7_INTEGRATED_SECURITY, LOGIN7_MAX_LEN};
#[cfg(windows)]
use cassql_tds::login::{encode_sspi_token, windows_auth};
use cassql_tds::packet::encode_prelogin_with_fedauth;
use cassql_tds::{
    encode_attention_ack, encode_colmetadata, encode_done_with_status, encode_doneinproc,
    encode_doneproc, encode_envchange_begin_tran, encode_envchange_collation,
    encode_envchange_commit_tran, encode_envchange_database, encode_envchange_packet_size,
    encode_envchange_rollback_tran, encode_envchange_routing, encode_error_full, encode_info_full,
    encode_login_ack_full, encode_returnstatus,
    encode_returnvalue_typed, encode_row, encode_typed_colmetadata, encode_typed_row,
    infer_sql_type, negotiate_tds_version, parse_attention, parse_login7,
    encode_feature_ext_ack, parse_login7_feature_ext, parse_prelogin, FEATURE_JSONSUPPORT,
    FEATURE_VECTORSUPPORT,
    parse_rpc, parse_sql_batch, parse_sql_batch_full, parse_transaction_manager,
    read_packet_async, write_packet_with_options_async, ColumnSpec, EncryptionMode, Packet,
    PacketType, PreLoginVersion, TmRequestType, DEFAULT_COLLATION, DEFAULT_PACKET_SIZE,
    DONE_COUNT, DONE_ERROR, DONE_FINAL, DONE_INXACT, DONE_MORE, PACKET_HEADER_SIZE, STATUS_EOM,
    TDS_7_1, TDS_7_1_REV1, TDS_7_2, TDS_7_3A, TDS_7_3B, TDS_7_4, TDS_8_0,
};
use cassql_types::{SqlType, SqlValue};
#[cfg(test)]
use cassql_tds::encode_prelogin_response_full;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, watch, OwnedRwLockReadGuard, OwnedRwLockWriteGuard, RwLock, Semaphore};
use tokio::task::JoinSet;
use tokio_rustls::TlsAcceptor;
use tracing::{debug, info, warn};
use uuid::Uuid;

use crate::local_ips;

const SERVER_NAME: &str = "casSQL";
const MIN_NEGOTIATED_PACKET_SIZE: usize = 512;
const MAX_NEGOTIATED_PACKET_SIZE: usize = 32767;
const SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);
/// Default maximum duration allowed for TCP peek, TLS negotiation, PreLogin, and Login7 completion.
pub const DEFAULT_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);
/// Default idle read timeout for authenticated connections waiting for the next client packet.
pub const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(600);
pub const CLUSTER_MAX_SQL_BYTES: usize = 64 * 1024;
pub const CLUSTER_MAX_ASSEMBLY_SQL_BYTES: usize = 15 * 1024 * 1024;
const CLUSTER_MAX_ALL_HEADERS: usize = 4096;
const CLUSTER_MAX_PREPARED: usize = 64;
pub const CLUSTER_MAX_RPC_ARGS: usize = 2098;
// SQL ASCII de 64 KiB ocupa 128 KiB em UTF-16LE, além de ALL_HEADERS.
const CLUSTER_MAX_MESSAGE: usize = 2 * CLUSTER_MAX_SQL_BYTES + CLUSTER_MAX_ALL_HEADERS;

/// Configuration for the asynchronous MS-TDS 7.4/8.0 network server.
#[derive(Debug, Clone)]
pub struct TdsServerConfig {
    pub listen_addr: String,
    pub listen_local_ips: bool,
    pub port: u16,
    pub max_connections: usize,
    pub tls_cert_path: Option<PathBuf>,
    pub tls_key_path: Option<PathBuf>,
    pub require_auth: bool,
    pub handshake_timeout: Duration,
    pub idle_timeout: Option<Duration>,
    pub entra: Option<EntraConfig>,
}

impl Default for TdsServerConfig {
    fn default() -> Self {
        Self {
            listen_addr: "127.0.0.1".to_string(),
            listen_local_ips: false,
            port: 1433,
            max_connections: 100,
            tls_cert_path: None,
            tls_key_path: None,
            require_auth: true,
            handshake_timeout: DEFAULT_HANDSHAKE_TIMEOUT,
            idle_timeout: Some(DEFAULT_IDLE_TIMEOUT),
            entra: None,
        }
    }
}

impl TdsServerConfig {
    /// Builds a `TdsServerConfig` from a core `ServerConfig` with authentication enabled by default.
    pub fn from_server_config(cfg: &ServerConfig) -> Self {
        Self {
            listen_addr: cfg.listen_addr.clone(),
            listen_local_ips: cfg.listen_local_ips,
            port: cfg.port,
            max_connections: cfg.max_connections,
            tls_cert_path: None,
            tls_key_path: None,
            require_auth: true,
            handshake_timeout: DEFAULT_HANDSHAKE_TIMEOUT,
            idle_timeout: Some(DEFAULT_IDLE_TIMEOUT),
            entra: cfg.entra.clone(),
        }
    }
}

/// Per-connection metadata passed into `handle_connection`.
#[derive(Debug, Clone)]
pub struct ConnectionContext {
    pub peer_addr: String,
    pub client_socket: Option<SocketAddr>,
    pub local_socket: Option<SocketAddr>,
    pub require_auth: bool,
    pub tls_enabled: bool,
    pub tls_supported: bool,
    pub handshake_timeout: Duration,
    pub idle_timeout: Option<Duration>,
    pub entra: Option<EntraConfig>,
    /// Versão (major, minor) do driver, do PRELOGIN lido antes do TLS.
    pub client_driver: Option<(u8, u8)>,
    #[cfg(windows)]
    pub tls_leaf_certificate: Option<Arc<[u8]>>,
}

impl Default for ConnectionContext {
    fn default() -> Self {
        Self {
            peer_addr: "127.0.0.1:0".to_string(),
            client_socket: None,
            local_socket: None,
            require_auth: true,
            tls_enabled: false,
            tls_supported: false,
            handshake_timeout: DEFAULT_HANDSHAKE_TIMEOUT,
            idle_timeout: Some(DEFAULT_IDLE_TIMEOUT),
            entra: None,
            client_driver: None,
            #[cfg(windows)]
            tls_leaf_certificate: None,
        }
    }
}

/// ALPN protocol ID the client offers on a TDS 8.0 strict connection.
pub const TDS8_ALPN: &[u8] = b"tds/8.0";

#[derive(Clone)]
struct TlsAcceptors {
    strict: TlsAcceptor,
    prelogin: TlsAcceptor,
    #[cfg(windows)]
    leaf: Arc<[u8]>,
}

/// P3: how a connection starts, from its first byte (TLS record type 22 = handshake vs TDS PRELOGIN).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WireStart {
    TlsStrict,
    Tds,
}

fn classify_first_byte(b: u8) -> WireStart {
    if b == 0x16 {
        WireStart::TlsStrict
    } else {
        WireStart::Tds
    }
}

/// Asynchronous MS-TDS 7.4 / 8.0 network server supporting concurrent client sessions,
/// optional TLS encryption, connection limiting, and graceful shutdown.
pub struct TdsServer {
    engine: Option<Arc<Engine>>,
    config: TdsServerConfig,
    listener: TcpListener,
    local_ips: Option<local_ips::Source>,
    local_addr: SocketAddr,
    tls_acceptor: Option<TlsAcceptors>,
    conn_semaphore: Arc<Semaphore>,
    shutdown_tx: watch::Sender<bool>,
    cluster: Option<ClusterTds>,
}

/// Listener reservado e TLS carregado, ainda sem motor nem tarefas de aceite.
pub struct PreparedTdsListener {
    config: TdsServerConfig,
    listener: TcpListener,
    local_addr: SocketAddr,
    tls_acceptor: Option<TlsAcceptors>,
}

/// Admissão compartilhada pelos listeners rw/ro. Cada conexão pertence a uma única geração.
pub struct ClusterConnections {
    generation: Mutex<Option<watch::Sender<bool>>>,
    live: Arc<RwLock<()>>,
}

type ManagedEngine<'a> = (&'a ClusterConnections, &'a (dyn Fn() -> CasResult<Arc<Engine>> + Send + Sync));

impl ClusterConnections {
    pub fn new() -> Arc<Self> {
        Arc::new(Self { generation: Mutex::new(Some(watch::channel(false).0)), live: Arc::default() })
    }

    fn admit(&self) -> Option<(OwnedRwLockReadGuard<()>, watch::Receiver<bool>)> {
        let generation = self.generation.lock().ok()?;
        Some((self.live.clone().try_read_owned().ok()?, generation.as_ref()?.subscribe()))
    }

    fn close_current(&self) {
        if let Ok(mut generation) = self.generation.lock() {
            if let Some(generation) = generation.take() { generation.send_replace(true); }
        }
    }

    pub async fn pause(self: &Arc<Self>) -> CasResult<PausedClusterConnections> {
        let previous = self.generation.lock().map_err(|_| CasError::Storage("Geração TDS indisponível.".into()))?
            .take().ok_or_else(|| CasError::Storage("Geração TDS já está pausada.".into()))?;
        let mut pause = PausedClusterConnections { connections: self.clone(), resume: true, drained: None };
        previous.send_replace(true);
        pause.drained = Some(self.live.clone().write_owned().await);
        Ok(pause)
    }
}

pub struct PausedClusterConnections {
    connections: Arc<ClusterConnections>,
    resume: bool,
    drained: Option<OwnedRwLockWriteGuard<()>>,
}

impl PausedClusterConnections {
    pub fn fail_closed(&mut self) { self.resume = false; }
    pub fn resume_on_drop(&mut self) { self.resume = true; }
}

impl Drop for PausedClusterConnections {
    fn drop(&mut self) {
        drop(self.drained.take());
        if self.resume {
            if let Ok(mut generation) = self.connections.generation.lock() {
                *generation = Some(watch::channel(false).0);
            }
        }
    }
}

pub type ClusterBatch<'a> = Pin<Box<dyn Future<Output = CasResult<ExecResult>> + Send + 'a>>;
pub type ClusterReset<'a> = Pin<Box<dyn Future<Output = CasResult<()>> + Send + 'a>>;
pub type ClusterLogin<'a> = Pin<Box<dyn Future<Output = CasResult<cassql_auth::AuthSession>> + Send + 'a>>;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ClusterResetMode {
    Rollback,
    PreserveTransaction,
}

pub struct ClusterRpc {
    pub sql: String,
    pub declarations: String,
    pub args: Vec<ScalarRpcArg>,
}

pub struct ClusterCall {
    pub name: String,
    pub params: Vec<(Option<String>, SqlValue, bool)>,
    pub types: Vec<SqlType>,
}

/// Destino selecionado pela política do listener, nunca por dados fornecidos no LOGIN7.
/// O coordenador deve garantir destino autorizado, TLS válido e ausência de ciclos entre listeners.
pub struct ClusterRoutingTarget {
    pub server: String,
    pub port: u16,
}

/// Decisão do grupo de disponibilidade sobre uma conexão com `ApplicationIntent=ReadOnly`.
pub enum ReadRoute {
    /// O grupo não se aplica aqui: vale a política do listener.
    Unmanaged,
    /// Fica neste nó, que decide ao abrir o banco. A rota fixa não vale.
    Here,
    To(ClusterRoutingTarget),
}

/// Recebe apenas o login autenticado e a instrução decodificada do TDS.
pub trait ClusterSql: Send + Sync + 'static {
    fn batch<'a>(&'a self, connection: &'a Arc<Uuid>, session: &'a mut SessionState, sql: String, read_only: bool) -> ClusterBatch<'a>;
    fn cancelable_batch(&self, _sql: &str) -> bool { false }
    fn batch_with_cancel<'a>(&'a self, connection: &'a Arc<Uuid>, session: &'a mut SessionState, sql: String, read_only: bool,
        _cancel: watch::Receiver<bool>) -> ClusterBatch<'a> { self.batch(connection, session, sql, read_only) }
    fn rpc<'a>(&'a self, connection: &'a Arc<Uuid>, session: &'a mut SessionState, rpc: ClusterRpc, read_only: bool) -> ClusterBatch<'a>;
    fn prepare(&self, sql: &str, declarations: &str, read_only: bool) -> CasResult<()>;

    /// O destino executa T-SQL completo na sessão da conexão. Vale para todos os limites e formas de RPC do TDS comum.
    fn full_sql(&self) -> bool { false }

    /// RPC com o nome e os tipos recebidos; só é chamado com `full_sql`.
    fn call<'a>(&'a self, _connection: &'a Arc<Uuid>, _session: &'a mut SessionState, _call: ClusterCall) -> ClusterBatch<'a> {
        Box::pin(async { Err(cluster_rpc_invalid()) })
    }

    /// Opt-in por listener para clientes cuja compatibilidade com Routing seja conhecida.
    /// O implementador deve excluir o próprio listener e todos os ciclos da topologia,
    /// validar destino e certificado TLS, e confirmar liderança/quórum quando necessários.
    /// Não fazer I/O bloqueante neste método; falhas devem retornar erro, não um destino antigo.
    /// `read_only` identifica o listener, não autoriza operações nem garante capacidade do cliente.
    fn routing_target(&self, _read_only: bool) -> CasResult<Option<ClusterRoutingTarget>> { Ok(None) }

    fn routing_target_verified<'a>(
        &'a self,
        read_only: bool,
    ) -> Pin<Box<dyn Future<Output = CasResult<Option<ClusterRoutingTarget>>> + Send + 'a>> {
        Box::pin(async move { self.routing_target(read_only) })
    }

    fn read_intent_target<'a>(&'a self, _database: &'a str) -> Pin<Box<dyn Future<Output = CasResult<ReadRoute>> + Send + 'a>> {
        Box::pin(async { Ok(ReadRoute::Unmanaged) })
    }

    fn login<'a>(&'a self, _name: &'a str, _password: &'a str) -> ClusterLogin<'a> {
        Box::pin(async { Err(CasError::Sql { number: 18456, message: "Logon Raft indisponível.".into() }) })
    }

    fn authorize_session<'a>(&'a self, _session: &'a SessionState, _read_only: bool) -> ClusterReset<'a> {
        Box::pin(async { Ok(()) })
    }

    fn open_database<'a>(&'a self, _session: &'a mut SessionState, _database: &'a str) -> ClusterReset<'a> {
        Box::pin(async { Err(cluster_rpc_invalid()) })
    }

    /// Confirma o reset no motor antes de alterar o estado TDS. Em PT-02, o rollback
    /// de transação ativa deve ser ordenado no Raft antes de confirmar o reset.
    fn reset<'a>(&'a self, _connection: Uuid, session: &'a SessionState, txn_descriptor: [u8; 8], mode: ClusterResetMode) -> ClusterReset<'a> {
        Box::pin(async move {
            if mode == ClusterResetMode::Rollback && (txn_descriptor != [0; 8] || session.current_txn.is_some()) {
                return Err(CasError::Storage("reset Raft sem confirmação de rollback".into()));
            }
            Ok(())
        })
    }

    fn disconnect(&self, _connection: Uuid, _login: String) -> ClusterReset<'_> {
        Box::pin(async { Ok(()) })
    }
}

#[derive(Clone)]
pub struct ClusterTds {
    pub sql: Arc<dyn ClusterSql>,
    pub read_only: bool,
}

impl TdsServer {
    /// Binds a new `TdsServer` to `config.listen_addr:config.port` (supports port `0` for ephemeral test binding).
    pub async fn bind(engine: Arc<Engine>, config: TdsServerConfig) -> CasResult<(Self, SocketAddr)> {
        let (mut server, addr) = PreparedTdsListener::bind(config).await?.activate(Some(engine), None);
        if server.config.listen_local_ips {
            let default_sa = server.engine().auth.is_using_default_sa_password();
            match local_ips::refusal(addr.ip(), server.config.require_auth, default_sa) {
                None => server.local_ips = Some(local_ips::Source::machine()),
                Some(reason) => warn!(%addr, reason, "listen_local_ips ignorado"),
            }
        } else if cfg!(windows) && addr.ip().is_loopback() {
            info!("Escuta só em {addr}. Nos drivers do Windows, use 127.0.0.1,{} em vez de localhost", addr.port());
        }
        Ok((server, addr))
    }

    pub async fn bind_cluster(
        engine: Arc<Engine>, config: TdsServerConfig, cluster: ClusterTds,
    ) -> CasResult<(Self, SocketAddr)> {
        Ok(Self::prepare_cluster(config).await?.activate(Some(engine), Some(cluster)))
    }

    pub async fn prepare_cluster(config: TdsServerConfig) -> CasResult<PreparedTdsListener> {
        if !config.require_auth {
            return Err(CasError::Invalid("TDS Raft exige autenticação".into()));
        }
        if config.entra.is_some() {
            return Err(CasError::Invalid("FEDAUTH Microsoft Entra está disponível somente no modo standalone.".into()));
        }
        PreparedTdsListener::bind(config).await
    }
}

impl PreparedTdsListener {
    async fn bind(config: TdsServerConfig) -> CasResult<Self> {
        let tls_acceptor = match (&config.tls_cert_path, &config.tls_key_path) {
            (Some(cert), Some(key)) => {
                // P3: TDS 8.0 strict = TLS direto com ALPN "tds/8.0" (MS-TDS 2.1/3.3.5.1);
                // TDS 7.x = TLS 1.2 dentro do PRELOGIN.
                let certs = cassql_crypto::load_certs_from_file(cert)?;
                let key = cassql_crypto::load_private_key_from_file(key)?;
                let strict = TlsConfigBuilder::from_der(certs.clone(), key.clone_key())?
                    .with_alpn_protocols(vec![TDS8_ALPN.to_vec()])
                    .build_acceptor()?;
                #[cfg(windows)]
                let leaf = Arc::from(certs[0].as_ref());
                let prelogin = TlsConfigBuilder::from_der(certs, key)?.with_tls12_only().build_acceptor()?;
                Some(TlsAcceptors {
                    strict,
                    prelogin,
                    #[cfg(windows)]
                    leaf,
                })
            }
            (None, None) => None,
            _ => {
                return Err(CasError::Invalid(
                    "both tls_cert_path and tls_key_path must be specified to enable TLS".into(),
                ));
            }
        };

        if let Some(entra) = &config.entra {
            entra.validate()?;
            if !config.require_auth || tls_acceptor.is_none() || !entra.helper.is_file() {
                return Err(CasError::Invalid("Microsoft Entra exige TLS, autenticação ativa e auxiliar local.".into()));
            }
        }
        let listener = TcpListener::bind((config.listen_addr.as_str(), config.port))
            .await
            .map_err(CasError::Io)?;
        let local_addr = listener.local_addr().map_err(CasError::Io)?;
        Ok(Self { config, listener, local_addr, tls_acceptor })
    }

    pub fn start_cluster(self, engine: Arc<Engine>, cluster: ClusterTds) -> TdsServer {
        self.activate(Some(engine), Some(cluster)).0
    }

    pub async fn run_cluster(
        self, cluster: ClusterTds, connections: Arc<ClusterConnections>,
        engine: impl Fn() -> CasResult<Arc<Engine>> + Send + Sync, shutdown: watch::Receiver<bool>,
    ) -> CasResult<()> {
        self.activate(None, Some(cluster)).0.run_listener(shutdown, Some((&connections, &engine))).await
    }

    fn activate(self, engine: Option<Arc<Engine>>, cluster: Option<ClusterTds>) -> (TdsServer, SocketAddr) {
        let Self { config, listener, local_addr, tls_acceptor } = self;
        let conn_semaphore = Arc::new(Semaphore::new(config.max_connections.max(1)));
        let (shutdown_tx, _rx) = watch::channel(false);

        info!(
            addr = %local_addr,
            max_connections = config.max_connections,
            tls = tls_acceptor.is_some(),
            require_auth = config.require_auth,
            "casSQL TDS server bound"
        );

        (
            TdsServer {
                engine,
                config,
                listener,
                local_ips: None,
                local_addr,
                tls_acceptor,
                conn_semaphore,
                shutdown_tx,
                cluster,
            },
            local_addr,
        )
    }
}

impl TdsServer {
    /// Returns the actual bound socket address (useful when binding on port `0`).
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Returns the server configuration.
    pub fn config(&self) -> &TdsServerConfig {
        &self.config
    }

    /// Returns a shared reference to the underlying `Engine`.
    pub fn engine(&self) -> &Arc<Engine> {
        self.engine.as_ref().expect("motor fixo do servidor TDS")
    }

    /// Returns a clone of the internal shutdown watch sender.
    pub fn shutdown_sender(&self) -> watch::Sender<bool> {
        self.shutdown_tx.clone()
    }

    /// Triggers graceful shutdown on this server instance.
    pub fn trigger_shutdown(&self) {
        let _ = self.shutdown_tx.send(true);
    }

    /// Runs the accept loop until either `shutdown_rx` signals `true` (or closes) or internal
    /// `trigger_shutdown()` is called. Drains active connections cleanly before returning.
    pub async fn run_until_shutdown(
        self,
        shutdown_rx: watch::Receiver<bool>,
    ) -> CasResult<()> {
        self.run_listener(shutdown_rx, None).await
    }

    async fn run_listener(
        mut self, mut shutdown_rx: watch::Receiver<bool>,
        managed: Option<ManagedEngine<'_>>,
    ) -> CasResult<()> {
        let mut internal_rx = self.shutdown_tx.subscribe();
        let mut tasks = JoinSet::new();
        let (local_tx, mut local_rx) = mpsc::channel(1);
        let local_ips = self.local_ips.take()
            .map(|source| tokio::spawn(local_ips::serve(source, self.local_addr.port(), local_tx, self.shutdown_tx.subscribe())));

        loop {
            while tasks.try_join_next().is_some() {}

            if *shutdown_rx.borrow() || *internal_rx.borrow() {
                break;
            }

            tokio::select! {
                _ = wait_for_shutdown_watch(&mut shutdown_rx) => {
                    info!(addr = %self.local_addr, "TDS server received external shutdown signal");
                    break;
                }
                _ = wait_for_shutdown_watch(&mut internal_rx) => {
                    info!(addr = %self.local_addr, "TDS server received internal shutdown signal");
                    break;
                }
                accept_res = async {
                    tokio::select! {
                        accepted = self.listener.accept() => accepted,
                        Some(approved) = local_rx.recv() => Ok(approved),
                    }
                } => {
                    match accept_res {
                        Ok((stream, peer_addr)) => {
                            let permit = match self.conn_semaphore.clone().try_acquire_owned() {
                                Ok(p) => p,
                                Err(_) => {
                                    warn!(
                                        peer = %peer_addr,
                                        max_connections = self.config.max_connections,
                                        "Max connections reached; rejecting TCP connection"
                                    );
                                    drop(stream);
                                    continue;
                                }
                            };
                            let _ = stream.set_nodelay(true);
                            let (engine, generation) = if let Some((connections, engine)) = managed {
                                let Some((live, closed)) = connections.admit() else { continue; };
                                let Ok(engine) = engine() else {
                                    // ponytail: o motor está em troca (snapshot) ou indisponível; uma mensagem TDS exigiria concluir
                                    // PRELOGIN/TLS antes de recusar. Fazer isso se clientes reais precisarem distinguir o motivo.
                                    warn!(peer = %peer_addr, "Conexão TDS Raft recusada: motor SQL em troca ou indisponível neste nó");
                                    continue;
                                };
                                (engine, Some((live, closed)))
                            } else {
                                (self.engine().clone(), None)
                            };
                            let cluster = self.cluster.clone();
                            let tls_acceptor = self.tls_acceptor.clone();
                            let conn_ctx = ConnectionContext {
                                peer_addr: peer_addr.to_string(),
                                client_socket: Some(peer_addr),
                                local_socket: stream.local_addr().ok(),
                                require_auth: self.config.require_auth,
                                tls_enabled: false,
                                tls_supported: tls_acceptor.is_some(),
                                handshake_timeout: self.config.handshake_timeout,
                                idle_timeout: self.config.idle_timeout,
                                entra: self.config.entra.clone(),
                                client_driver: None,
                                #[cfg(windows)]
                                tls_leaf_certificate: tls_acceptor.as_ref().map(|tls| tls.leaf.clone()),
                            };
                            let conn_shutdown = self.shutdown_tx.subscribe();

                            tasks.spawn(async move {
                                let _permit = permit;
                                let (_generation, conn_shutdown) = match generation {
                                    Some((live, closed)) => (Some(live), closed),
                                    None => (None, conn_shutdown),
                                };
                                debug!(peer = %peer_addr, "Accepted TDS client connection");
                                if let Err(e) = handle_tcp_connection(
                                    stream,
                                    conn_ctx,
                                    engine,
                                    tls_acceptor,
                                    conn_shutdown,
                                    cluster,
                                ).await {
                                    debug!(peer = %peer_addr, error = %e, "TDS client connection ended");
                                }
                            });
                        }
                        Err(e) => {
                            warn!(error = %e, "TCP accept error");
                            tokio::time::sleep(Duration::from_millis(10)).await;
                        }
                    }
                }
            }
        }

        // Notify all live connections to terminate cleanly.
        let _ = self.shutdown_tx.send(true);
        if let Some((connections, _)) = managed { connections.close_current(); }
        drop(local_rx);
        if let Some(task) = local_ips { let _ = task.await; }

        if !tasks.is_empty() {
            let drain = async {
                while tasks.join_next().await.is_some() {}
            };
            if tokio::time::timeout(SHUTDOWN_DRAIN_TIMEOUT, drain).await.is_err() {
                warn!(
                    remaining = tasks.len(),
                    "Timed out draining active TDS connections; aborting remaining tasks"
                );
                tasks.abort_all();
                while tasks.join_next().await.is_some() {}
            }
        }

        info!(addr = %self.local_addr, "TDS server stopped cleanly");
        Ok(())
    }

    /// Runs the server until `trigger_shutdown()` is called on its shutdown handle.
    pub async fn run(self) -> CasResult<()> {
        let rx = self.shutdown_tx.subscribe();
        self.run_until_shutdown(rx).await
    }
}

async fn wait_for_shutdown_watch(rx: &mut watch::Receiver<bool>) {
    loop {
        if *rx.borrow() {
            return;
        }
        if rx.changed().await.is_err() {
            return;
        }
    }
}

fn handshake_timeout_err(peer: &str, stage: &str) -> CasError {
    warn!(peer = %peer, stage, "TDS client timed out during handshake");
    CasError::Io(io::Error::new(
        io::ErrorKind::TimedOut,
        format!("TDS handshake timed out during {}", stage),
    ))
}

/// Handles a raw TCP connection, performing optional TDS 8.0 direct TLS or TDS 7.4 PreLogin TLS upgrade
/// before handing the stream to the generic `handle_connection` TDS state machine.
async fn handle_tcp_connection(
    mut stream: TcpStream,
    mut ctx: ConnectionContext,
    engine: Arc<Engine>,
    tls_acceptor: Option<TlsAcceptors>,
    mut shutdown_rx: watch::Receiver<bool>,
    cluster: Option<ClusterTds>,
) -> CasResult<()> {
    let deadline = tokio::time::Instant::now() + ctx.handshake_timeout;

    // Peek the first wire byte to distinguish:
    // - 0x16: TDS 8.0 strict TLS ClientHello (TLS before PreLogin)
    // - 0x12: TDS 7.4 plaintext PreLogin (optionally followed by TLS upgrade)
    let mut first = [0u8; 1];
    let peeked = tokio::select! {
        _ = wait_for_shutdown_watch(&mut shutdown_rx) => return Ok(()),
        res = tokio::time::timeout_at(deadline, stream.peek(&mut first)) => match res {
            Ok(Ok(n)) => n,
            Ok(Err(e)) => return Err(CasError::Io(e)),
            Err(_) => return Err(handshake_timeout_err(&ctx.peer_addr, "initial peek")),
        },
    };
    if peeked == 0 {
        return Ok(());
    }
    let start = classify_first_byte(first[0]);

    let Some(acceptors) = tls_acceptor else {
        if start == WireStart::TlsStrict {
            // P3: sem TLS antes do PRELOGIN nao ha canal para um token ERROR; so log claro e fecha.
            warn!(peer = %ctx.peer_addr, "TDS 8.0 strict (Encrypt=Strict) connection rejected: no TLS certificate configured (--tls-cert/--tls-key)");
            return Err(CasError::Protocol(
                "TDS 8.0 strict encryption requested but the server has no TLS certificate configured".into(),
            ));
        }
        ctx.tls_enabled = false;
        ctx.tls_supported = false;
        return handle_connection_inner(
            &mut stream,
            engine,
            ctx,
            shutdown_rx,
            None,
            false,
            (Some(deadline), cluster, false),
        )
        .await;
    };
    let acceptor = acceptors.prelogin;
    ctx.tls_supported = true;

    if start == WireStart::TlsStrict {
        let mut tls_stream = tokio::select! {
            _ = wait_for_shutdown_watch(&mut shutdown_rx) => return Ok(()),
            res = tokio::time::timeout_at(deadline, acceptors.strict.accept(stream)) => match res {
                Ok(Ok(s)) => s,
                Ok(Err(e)) => return Err(CasError::Protocol(format!("TDS 8.0 TLS handshake failed: {}", e))),
                Err(_) => return Err(handshake_timeout_err(&ctx.peer_addr, "TDS 8.0 TLS accept")),
            },
        };
        if let Some(p) = tls_stream.get_ref().1.alpn_protocol() {
            debug!(peer = %ctx.peer_addr, alpn = %String::from_utf8_lossy(p), "TDS 8.0 strict TLS established");
        }
        ctx.tls_enabled = true;
        return handle_connection_inner(
            &mut tls_stream,
            engine,
            ctx,
            shutdown_rx,
            None,
            false,
            (Some(deadline), cluster, false),
        )
        .await;
    }

    // Read first TDS packet on plaintext stream.
    let first_pkt = tokio::select! {
        _ = wait_for_shutdown_watch(&mut shutdown_rx) => return Ok(()),
        res = tokio::time::timeout_at(deadline, cassql_tds::read_packet_with_limit_async(&mut stream, LOGIN7_MAX_LEN)) => match res {
            Ok(Ok(p)) => p,
            Ok(Err(CasError::Io(e))) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(()),
            Ok(Err(e)) => return Err(e),
            Err(_) => return Err(handshake_timeout_err(&ctx.peer_addr, "PreLogin read")),
        },
    };

    if first_pkt.ptype == PacketType::PreLogin as u8 {
        let req = parse_prelogin(&first_pkt.data)?;
        ctx.client_driver = req.version.map(|v| (v.major, v.minor));
        // TYP: com certificado configurado o servidor se comporta como "Force Encryption": ENCRYPT_OFF do
        // cliente (Encrypt=False/Optional) vira ON; so NOT_SUP continua em texto claro.
        let enc_mode = match req.encryption {
            EncryptionMode::On | EncryptionMode::Req => EncryptionMode::On,
            // ENCRYPT_REQ: o cliente passa a cifrar a sessao inteira (nao so o login).
            EncryptionMode::Off => EncryptionMode::Req,
            EncryptionMode::NotSup if cluster.is_some() => return Err(CasError::Protocol("TDS Raft exige TLS neste listener".into())),
            EncryptionMode::NotSup => EncryptionMode::NotSup,
        };
        let fedauth = req.fed_auth_required == Some(1) && ctx.entra.is_some()
            && matches!(enc_mode, EncryptionMode::On | EncryptionMode::Req);
        let resp = encode_prelogin_with_fedauth(
            PreLoginVersion::SQL_SERVER_2025,
            enc_mode,
            "",
            0,
            false,
            fedauth.then_some(true),
        );
        tokio::time::timeout_at(
            deadline,
            write_packet_with_options_async(
                &mut stream,
                PacketType::TabularResult as u8,
                &resp,
                0,
                DEFAULT_PACKET_SIZE,
            ),
        )
        .await
        .map_err(|_| handshake_timeout_err(&ctx.peer_addr, "PreLogin response write"))??;

        if matches!(enc_mode, EncryptionMode::On | EncryptionMode::Req) {
            let mut next_byte = [0u8; 1];
            let n = tokio::select! {
                _ = wait_for_shutdown_watch(&mut shutdown_rx) => return Ok(()),
                res = tokio::time::timeout_at(deadline, stream.peek(&mut next_byte)) => match res {
                    Ok(Ok(n)) => n,
                    Ok(Err(e)) => return Err(CasError::Io(e)),
                    Err(_) => return Err(handshake_timeout_err(&ctx.peer_addr, "post-PreLogin peek")),
                },
            };
            if n == 0 {
                return Ok(());
            }

            if next_byte[0] == 0x16 {
                // Direct TLS upgrade after PreLogin
                let mut tls_stream = tokio::select! {
                    _ = wait_for_shutdown_watch(&mut shutdown_rx) => return Ok(()),
                    res = tokio::time::timeout_at(deadline, acceptor.accept(stream)) => match res {
                        Ok(Ok(s)) => s,
                        Ok(Err(e)) => return Err(CasError::Protocol(format!("TLS handshake after PreLogin failed: {}", e))),
                        Err(_) => return Err(handshake_timeout_err(&ctx.peer_addr, "post-PreLogin TLS accept")),
                    },
                };
                ctx.tls_enabled = true;
                return handle_connection_inner(
                    &mut tls_stream,
                    engine,
                    ctx,
                    shutdown_rx,
                    None,
                    true,
                    (Some(deadline), cluster, fedauth),
                )
                .await;
            } else {
                // Standard MS-TDS 7.4 TLS handshake encapsulated in PreLogin (0x12) packets
                let wrapper = TdsPreloginTlsStream::new(stream);
                let mut tls_stream = tokio::select! {
                    _ = wait_for_shutdown_watch(&mut shutdown_rx) => return Ok(()),
                    res = tokio::time::timeout_at(deadline, acceptor.accept(wrapper).into_fallible()) => match res {
                        Ok(Ok(s)) => s,
                        Ok(Err((e, mut wrapper))) => {
                            // O alerta que explica a recusa ao cliente é escrito sem `flush`.
                            let _ = tokio::time::timeout_at(deadline, tokio::io::AsyncWriteExt::flush(&mut wrapper)).await;
                            return Err(CasError::Protocol(format!("TDS 7.4 PreLogin TLS handshake failed: {}", e)));
                        }
                        Err(_) => return Err(handshake_timeout_err(&ctx.peer_addr, "TDS 7.4 PreLogin TLS accept")),
                    },
                };
                tls_stream.get_mut().0.enable_passthrough();
                ctx.tls_enabled = true;
                return handle_connection_inner(
                    &mut tls_stream,
                    engine,
                    ctx,
                    shutdown_rx,
                    None,
                    true,
                    (Some(deadline), cluster, fedauth),
                )
                .await;
            }
        }

        ctx.tls_enabled = false;
        return handle_connection_inner(
            &mut stream,
            engine,
            ctx,
            shutdown_rx,
            None,
            true,
            (Some(deadline), cluster, false),
        )
        .await;
    }

    if cluster.is_some() && ctx.tls_supported {
        return Err(CasError::Protocol("TDS Raft exige negociação TLS antes do LOGIN7".into()));
    }
    ctx.tls_enabled = false;
    handle_connection_inner(
        &mut stream,
        engine,
        ctx,
        shutdown_rx,
        Some(first_pkt),
        false,
        (Some(deadline), cluster, false),
    )
    .await
}

/// Complete per-connection async MS-TDS 7.4 / 8.0 handler over any `AsyncRead + AsyncWrite + Unpin` stream.
pub async fn handle_connection<S>(
    stream: &mut S,
    engine: Arc<Engine>,
    ctx: ConnectionContext,
    shutdown_rx: watch::Receiver<bool>,
) -> CasResult<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    handle_connection_inner(stream, engine, ctx, shutdown_rx, None, false, (None, None, false)).await
}

/// Tipos nativos do SQL Server 2025 que o cliente negociou no LOGIN7 (FeatureExt).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct WireCaps {
    json: bool,
    vector: bool,
}

/// Tipo anunciado ao cliente: `json`/`vector` nativos (0xF4/0xF5) so para quem negociou o recurso; os demais
/// recebem nvarchar(max), o fallback do SQL Server para clientes sem UTF8_SUPPORT.
fn wire_type(t: &cassql_types::SqlType, caps: WireCaps) -> cassql_types::SqlType {
    use cassql_types::SqlType;
    match t {
        SqlType::Json if !caps.json => SqlType::NVarChar { max: None },
        SqlType::Vector { .. } if !caps.vector => SqlType::NVarChar { max: None },
        other => other.clone(),
    }
}

/// FeatureExt do LOGIN7 -> entradas do FEATUREEXTACK, na ordem pedida. So `json` (0x0D) e `vector` (0x0E)
/// sao confirmados, sempre na versao 1; confirmar o que nao foi pedido ou uma versao maior derruba o cliente.
/// ponytail: vector versao 2 (float16) so quando o motor guardar float16.
fn negotiate_features(requested: &[(u8, Vec<u8>)]) -> (WireCaps, Vec<(u8, Vec<u8>)>) {
    let mut caps = WireCaps::default();
    let mut ack = Vec::new();
    for (id, data) in requested {
        let asked = matches!(data.as_slice(), [v] if *v >= 1);
        match *id {
            FEATURE_JSONSUPPORT if asked && !caps.json => caps.json = true,
            FEATURE_VECTORSUPPORT if asked && !caps.vector => caps.vector = true,
            _ => continue,
        }
        ack.push((*id, vec![1]));
    }
    (caps, ack)
}

struct ConnState {
    session: Option<SessionState>,
    authenticated: bool,
    wire: WireCaps,
    negotiated_tds_version: u32,
    packet_size: usize,
    txn_descriptor: [u8; 8],
    next_txn_seq: u64,
    prelogin_done: bool,
    client_driver: Option<(u8, u8)>,
    fedauth_echo: bool,
    entra_session: Option<(String, i32, i64)>,
    cluster: Option<ClusterTds>,
    reset_tokens: Vec<u8>,
    initial_db: String,
    cluster_connection: Arc<Uuid>,
    cluster_indeterminate: bool,
    execution_panicked: bool,
}

impl ConnState {
    fn new(prelogin_done: bool) -> Self {
        Self {
            session: None,
            authenticated: false,
            wire: WireCaps::default(),
            negotiated_tds_version: TDS_7_4,
            packet_size: DEFAULT_PACKET_SIZE,
            txn_descriptor: [0u8; 8],
            next_txn_seq: 1,
            prelogin_done,
            client_driver: None,
            fedauth_echo: false,
            entra_session: None,
            cluster: None,
            reset_tokens: Vec::new(),
            initial_db: "master".into(),
            cluster_connection: Arc::new(Uuid::nil()),
            cluster_indeterminate: false,
            execution_panicked: false,
        }
    }

    fn spid(&self) -> u16 {
        self.session.as_ref().map(|s| s.session_id).unwrap_or(0)
    }
}

async fn handle_connection_inner<S>(
    stream: &mut S,
    engine: Arc<Engine>,
    ctx: ConnectionContext,
    mut shutdown_rx: watch::Receiver<bool>,
    mut pending_packet: Option<Packet>,
    prelogin_done: bool,
    (handshake_deadline, cluster, fedauth_echo): (Option<tokio::time::Instant>, Option<ClusterTds>, bool),
) -> CasResult<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut state = ConnState::new(prelogin_done);
    state.cluster = cluster;
    state.fedauth_echo = fedauth_echo;
    state.client_driver = ctx.client_driver;
    if state.cluster.is_some() {
        state.cluster_connection = Arc::new(Uuid::new_v4());
    }
    let deadline =
        handshake_deadline.unwrap_or_else(|| tokio::time::Instant::now() + ctx.handshake_timeout);
    let mut interrupted = shutdown_rx.clone();
    let in_waitfor = std::sync::atomic::AtomicBool::new(false);
    let clustered = state.cluster.is_some();
    let work = run_packet_loop(
        stream,
        &engine,
        &ctx,
        &mut shutdown_rx,
        &mut state,
        &mut pending_packet,
        (deadline, &in_waitfor),
    );
    let outcome = if clustered {
        // Cancela também um LOGIN ou lote em voo; a limpeza abaixo ainda roda.
        tokio::pin!(work);
        tokio::select! {
            biased;
            _ = wait_for_shutdown_watch(&mut interrupted) => {
                if in_waitfor.load(std::sync::atomic::Ordering::Relaxed) { work.await } else { Ok(()) }
            },
            result = &mut work => result,
        }
    } else { work.await };

    // Guaranteed session & transaction cleanup on disconnect or error.
    if let Some(mut sess) = state.session.take() {
        if let Some(cluster) = &state.cluster {
            if !cluster.read_only && (sess.current_txn.is_some() || state.cluster_indeterminate) {
                let _ = cluster.sql.disconnect(*state.cluster_connection, sess.login_name.clone()).await;
            }
            sess.current_txn = None;
        }
        debug!(
            spid = sess.session_id,
            peer = %ctx.peer_addr,
            "Closing TDS session and rolling back any uncommitted transaction"
        );
        engine.close_session(&mut sess);
    }

    outcome
}

/// Conexão ociosa cuja sessão foi encerrada por KILL ou `ROLLBACK IMMEDIATE`: termina aqui e a limpeza faz o rollback.
async fn wait_for_kill(engine: &Engine, state: &ConnState, kills: &mut watch::Receiver<u64>) {
    let Some(sid) = state.session.as_ref().map(|session| session.session_id as i32) else {
        return std::future::pending().await;
    };
    session_killed(engine, sid, kills).await
}

async fn session_killed(engine: &Engine, sid: i32, kills: &mut watch::Receiver<u64>) {
    loop {
        if !engine.diag.has_session(sid) { return; }
        if kills.changed().await.is_err() { return std::future::pending().await; }
    }
}

/// A porta de leitura continua no subconjunto anterior.
fn full_cluster_sql(state: &ConnState) -> bool {
    state.cluster.as_ref().is_some_and(|cluster| !cluster.read_only && cluster.sql.full_sql())
}

async fn read_authenticated_packet<S: AsyncRead + Unpin>(stream: &mut S, cluster: bool) -> CasResult<Packet> {
    if cluster {
        cassql_tds::read_packet_with_type_limit_async(stream, |ptype| if ptype == PacketType::SqlBatch as u8 {
            2 * CLUSTER_MAX_ASSEMBLY_SQL_BYTES + CLUSTER_MAX_ALL_HEADERS
        } else {
            CLUSTER_MAX_MESSAGE
        }).await
    } else {
        read_packet_async(stream).await
    }
}

async fn run_packet_loop<S>(
    stream: &mut S,
    engine: &Arc<Engine>,
    ctx: &ConnectionContext,
    shutdown_rx: &mut watch::Receiver<bool>,
    state: &mut ConnState,
    pending_packet: &mut Option<Packet>,
    (handshake_deadline, in_waitfor): (tokio::time::Instant, &std::sync::atomic::AtomicBool),
) -> CasResult<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut kills = engine.diag.subscribe_kills();
    loop {
        let pkt = if let Some(first) = pending_packet.take() {
            first
        } else {
            let read_res = if !state.authenticated {
                tokio::select! {
                    _ = wait_for_shutdown_watch(shutdown_rx) => {
                        debug!(peer = %ctx.peer_addr, "Closing unauthenticated TDS connection due to server shutdown");
                        return Ok(());
                    }
                    res = tokio::time::timeout_at(handshake_deadline, cassql_tds::read_packet_with_limit_async(stream, LOGIN7_MAX_LEN)) => match res {
                        Ok(r) => r,
                        Err(_) => return Err(handshake_timeout_err(&ctx.peer_addr, "PreLogin/Login7 read")),
                    },
                }
            } else if let Some(idle) = ctx.idle_timeout {
                tokio::select! {
                    biased; // Depois do aviso de parada, um lote que já chegou não começa.
                    _ = wait_for_shutdown_watch(shutdown_rx) => {
                        debug!(peer = %ctx.peer_addr, "Closing idle TDS connection due to server shutdown");
                        return Ok(());
                    }
                    _ = wait_for_kill(engine, state, &mut kills) => return Ok(()),
                    res = tokio::time::timeout(idle, read_authenticated_packet(stream, state.cluster.is_some() && !full_cluster_sql(state))) => match res {
                        Ok(r) => r,
                        Err(_) => {
                            debug!(
                                peer = %ctx.peer_addr,
                                idle_secs = idle.as_secs(),
                                "Closing idle TDS connection after read timeout"
                            );
                            return Ok(());
                        }
                    },
                }
            } else {
                tokio::select! {
                    biased;
                    _ = wait_for_shutdown_watch(shutdown_rx) => {
                        debug!(peer = %ctx.peer_addr, "Closing idle TDS connection due to server shutdown");
                        return Ok(());
                    }
                    _ = wait_for_kill(engine, state, &mut kills) => return Ok(()),
                    res = read_authenticated_packet(stream, state.cluster.is_some() && !full_cluster_sql(state)) => res,
                }
            };
            match read_res {
                Ok(p) => p,
                Err(CasError::Io(e))
                    if matches!(
                        e.kind(),
                        io::ErrorKind::UnexpectedEof
                            | io::ErrorKind::ConnectionReset
                            | io::ErrorKind::BrokenPipe
                    ) =>
                {
                    return Ok(());
                }
                Err(e) => return Err(e),
            }
        };

        if let Some((login_name, principal_id, expiry)) = &state.entra_session {
            let valid = entra_unexpired(*expiry) && engine.auth.authorize_entra_session(login_name, *principal_id, None).is_ok();
            if !valid || matches!(pkt.packet_type(), Some(PacketType::Login7 | PacketType::PreLogin | PacketType::FedAuth)) {
                let mut tokens = encode_error_full(18456, 1, 14, "Sessão Microsoft Entra encerrada. Reconecte.", SERVER_NAME, "", 0);
                tokens.extend_from_slice(&encode_done_with_status(DONE_ERROR, 0, 0));
                write_tabular_response(stream, engine, state, &tokens).await?;
                return Ok(());
            }
        }

        if let Some(sess) = &state.session {
            // KILL <spid> remove a sessÃ£o do registro de diagnÃ³stico; aqui o socket Ã© fechado.
            let sid = sess.session_id as i32;
            if !engine.diag.list_sessions().iter().any(|s| s.session_id == sid) {
                let mut tokens = encode_error_full(
                    596,
                    1,
                    21,
                    "Cannot continue the execution because the session is in the kill state.",
                    SERVER_NAME,
                    "",
                    1,
                );
                tokens.extend_from_slice(&encode_done_with_status(DONE_ERROR, 0, 0));
                let _ = write_tabular_response(stream, engine, state, &tokens).await;
                return Ok(());
            }
            engine.diag.record_connection_io(sid, 1, 0);
        }

        if PacketType::is_transaction_manager(pkt.ptype) && !ensure_authenticated(stream, engine, ctx, state).await? {
            return Ok(());
        }

        // Reset do pool: um lugar só para lote, RPC e Transaction Manager, antes de o pedido rodar.
        let rpc = pkt.ptype == PacketType::Rpc as u8;
        let request = rpc || pkt.ptype == PacketType::SqlBatch as u8 || PacketType::is_transaction_manager(pkt.ptype);
        if (pkt.reset_connection() || pkt.reset_connection_skip_tran()) && (request || state.cluster.is_some()) {
            if !request
                || (pkt.reset_connection() && pkt.reset_connection_skip_tran()) // o MS-TDS proíbe os dois juntos
                || (state.cluster.is_some() && pkt.is_ignore())
            {
                let message = if state.cluster.is_some() { "Flags de reset incompatíveis no modo Raft." } else { "Flags de reset incompatíveis." };
                reject_cluster_packet(stream, engine, state, message, rpc).await?;
                return Ok(());
            }
            if !ensure_authenticated(stream, engine, ctx, state).await? {
                return Ok(());
            }
            let mode = if pkt.reset_connection_skip_tran() {
                ClusterResetMode::PreserveTransaction
            } else {
                ClusterResetMode::Rollback
            };
            let result = if state.cluster.is_some() {
                reset_cluster_session(state, mode).await
            } else {
                let session = state.session.as_mut().expect("session checked");
                let previous_db = session.current_db.clone();
                engine.reset_session(session, pkt.reset_connection_skip_tran(), &state.initial_db).map(|()| {
                    if session.current_txn.is_none() && state.txn_descriptor != [0; 8] {
                        state.reset_tokens.extend_from_slice(&encode_envchange_rollback_tran(std::mem::take(&mut state.txn_descriptor)));
                    }
                    if session.current_db != previous_db {
                        state.reset_tokens.extend_from_slice(&encode_envchange_database(&session.current_db, &previous_db));
                    }
                    state.reset_tokens.extend_from_slice(&ENVCHANGE_RESET_ACK);
                })
            };
            if let Err(error) = result {
                let (number, error_state, severity, message) = map_cas_error_to_sql(&error);
                let mut tokens = encode_error_full(number, error_state, severity, &message, SERVER_NAME, "", 1);
                if rpc {
                    tokens.extend_from_slice(&encode_doneproc(DONE_ERROR, 0x00E0, 0));
                } else {
                    tokens.extend_from_slice(&encode_done_with_status(DONE_ERROR, 0, 0));
                }
                write_tabular_response(stream, engine, state, &tokens).await?;
                return Ok(());
            }
        }

        if pkt.is_ignore() {
            if request && !ensure_authenticated(stream, engine, ctx, state).await? {
                return Ok(());
            }
            let inxact = if state.session.as_ref().is_some_and(|sess| sess.current_txn.is_some()) {
                DONE_INXACT
            } else {
                0
            };
            let done = encode_done_with_status(DONE_ERROR | inxact, 0, 0);
            write_tabular_response(stream, engine, state, &done).await?;
            state.reset_tokens.clear();
            continue;
        }

        match pkt.ptype {
            x if PacketType::is_transaction_manager(x) && state.cluster.is_none() => {
                handle_transaction_manager_packet(stream, engine, state, &pkt).await?;
            }
            x if PacketType::is_transaction_manager(x) => {
                handle_cluster_tm(stream, engine, state, &pkt).await?;
            }
            x if x == PacketType::PreLogin as u8 => {
                handle_prelogin_packet(stream, ctx, state, &pkt).await?;
            }
            x if x == PacketType::Login7 as u8 => {
                let deadline = if state.authenticated {
                    tokio::time::Instant::now() + ctx.handshake_timeout
                } else {
                    handshake_deadline
                };
                let keep_open = tokio::select! {
                    _ = wait_for_shutdown_watch(shutdown_rx) => return Ok(()),
                    result = tokio::time::timeout_at(deadline, handle_login7_packet(stream, engine, ctx, state, &pkt)) =>
                        result.map_err(|_| handshake_timeout_err(&ctx.peer_addr, "LOGIN7 authentication"))??,
                };
                if !keep_open {
                    return Ok(());
                }
            }
            x if x == PacketType::SqlBatch as u8 => {
                if !ensure_authenticated(stream, engine, ctx, state).await? {
                    return Ok(());
                }
                handle_sql_batch_packet(stream, engine, state, &pkt, shutdown_rx, in_waitfor).await?;
            }
            x if x == PacketType::Rpc as u8 => {
                if !ensure_authenticated(stream, engine, ctx, state).await? {
                    return Ok(());
                }
                handle_rpc_packet(stream, engine, state, &pkt, (shutdown_rx, in_waitfor)).await?;
            }
            x if x == PacketType::Attention as u8 => {
                let _attn = parse_attention(&pkt)?;
                let ack = encode_attention_ack();
                write_tabular_response(stream, engine, state, &ack).await?;
            }
            other => {
                warn!(
                    peer = %ctx.peer_addr,
                    ptype = format_args!("0x{:02X}", other),
                    "Unsupported TDS packet type"
                );
                let mut tokens = encode_error_full(
                    17832,
                    1,
                    16,
                    &format!("Unsupported TDS packet type 0x{:02X}.", other),
                    SERVER_NAME,
                    "",
                    0,
                );
                tokens.extend_from_slice(&encode_done_with_status(DONE_ERROR, 0, 0));
                write_tabular_response(stream, engine, state, &tokens).await?;
            }
        }
        state.reset_tokens.clear();
        if state.cluster_indeterminate || state.execution_panicked {
            return Ok(());
        }
    }
}

async fn reject_cluster_packet<S: AsyncWrite + Unpin>(
    stream: &mut S, engine: &Arc<Engine>, state: &ConnState, message: &str, rpc: bool,
) -> CasResult<()> {
    let mut tokens = encode_error_full(40510, 1, 16, message, SERVER_NAME, "", 1);
    if rpc {
        tokens.extend_from_slice(&encode_doneproc(DONE_ERROR, 0x00E0, 0));
    } else {
        tokens.extend_from_slice(&encode_done_with_status(DONE_ERROR, 0, 0));
    }
    write_tabular_response(stream, engine, state, &tokens).await
}

async fn write_tabular_response<S>(
    stream: &mut S,
    engine: &Arc<Engine>,
    state: &ConnState,
    tokens: &[u8],
) -> CasResult<()>
where
    S: AsyncWrite + Unpin,
{
    let response;
    let tokens = if state.reset_tokens.is_empty() {
        tokens
    } else {
        response = [state.reset_tokens.as_slice(), tokens].concat();
        &response
    };
    let mut kills = engine.diag.subscribe_kills();
    tokio::select! {
        written = write_packet_with_options_async(
            stream,
            PacketType::TabularResult as u8,
            tokens,
            state.spid(),
            state.packet_size,
        ) => written?,
        // Cliente que não lê a resposta não pode segurar a sessão encerrada (nem o rollback dela).
        _ = async {
            wait_for_kill(engine, state, &mut kills).await;
            tokio::time::sleep(Duration::from_secs(1)).await;
        } => return Err(CasError::Io(io::ErrorKind::ConnectionAborted.into())),
    }
    if let Some(sess) = &state.session {
        engine
            .diag
            .record_connection_io(sess.session_id as i32, 0, 1);
    }
    Ok(())
}

async fn ensure_authenticated<S>(
    stream: &mut S,
    engine: &Arc<Engine>,
    ctx: &ConnectionContext,
    state: &mut ConnState,
) -> CasResult<bool>
where
    S: AsyncWrite + Unpin,
{
    if state.authenticated && state.session.is_some() {
        return Ok(true);
    }
    if !ctx.require_auth {
        let mut sess = engine.new_session();
        sess.auth_disabled = true;
        let now = engine.diag.health_snapshot().captured_at;
        engine.diag.register_connection(ConnectionInfo {
            session_id: sess.session_id as i32,
            client_net_address: ctx.client_socket.map_or_else(String::new, |a| a.ip().to_canonical().to_string()),
            client_tcp_port: ctx.client_socket.map(|a| a.port()),
            local_net_address: ctx.local_socket.map(|a| a.ip().to_canonical().to_string()),
            local_tcp_port: ctx.local_socket.map_or(0, |a| a.port()),
            protocol_version: format_tds_version(state.negotiated_tds_version),
            encrypt_option: ctx.tls_enabled,
            connect_time: now,
            num_reads: 1,
            num_writes: 0,
            auth_scheme: "SQL".into(),
        });
        state.session = Some(sess);
        state.authenticated = true;
        return Ok(true);
    }

    let mut tokens = encode_error_full(
        18456,
        1,
        14,
        "Login failed. Client must authenticate before executing requests.",
        SERVER_NAME,
        "",
        0,
    );
    tokens.extend_from_slice(&encode_done_with_status(DONE_ERROR, 0, 0));
    write_tabular_response(stream, engine, state, &tokens).await?;
    Ok(false)
}

async fn handle_prelogin_packet<S>(
    stream: &mut S,
    ctx: &ConnectionContext,
    state: &mut ConnState,
    pkt: &Packet,
) -> CasResult<()>
where
    S: AsyncWrite + Unpin,
{
    let req = parse_prelogin(&pkt.data)?;
    state.client_driver = req.version.map(|v| (v.major, v.minor));
    let enc_mode = if !ctx.tls_supported {
        EncryptionMode::NotSup
    } else if ctx.tls_enabled {
        EncryptionMode::On
    } else {
        match req.encryption {
            EncryptionMode::On | EncryptionMode::Req => EncryptionMode::On,
            EncryptionMode::Off => EncryptionMode::Off,
            EncryptionMode::NotSup => EncryptionMode::NotSup,
        }
    };

    let fedauth = !state.authenticated && ctx.tls_enabled && ctx.entra.is_some() && req.fed_auth_required == Some(1);
    let resp = encode_prelogin_with_fedauth(
        PreLoginVersion::SQL_SERVER_2025,
        enc_mode,
        "",
        0,
        false,
        fedauth.then_some(true),
    );
    write_packet_with_options_async(
        stream,
        PacketType::TabularResult as u8,
        &resp,
        state.spid(),
        state.packet_size,
    )
    .await?;
    state.prelogin_done = true;
    state.fedauth_echo = fedauth;
    Ok(())
}

#[cfg(windows)]
async fn authenticate_windows<S>(
    stream: &mut S,
    engine: &Arc<Engine>,
    ctx: &ConnectionContext,
    state: &ConnState,
    login: &Login7Request,
) -> CasResult<(cassql_auth::AuthSession, Vec<u8>, String)>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let failed = || CasError::Protocol("Não foi possível autenticar a conta do Windows.".into());
    let leaf = ctx.tls_leaf_certificate.clone().filter(|_| ctx.tls_enabled).ok_or_else(failed)?;
    if login.sspi.is_empty() || login.sspi.len() > u16::MAX as usize || !login.username.is_empty() || !login.password.is_empty() {
        return Err(failed());
    }
    // A vaga permanece ocupada até o trabalho nativo terminar, mesmo após timeout da conexão.
    static CAPACITY: std::sync::OnceLock<Arc<Semaphore>> = std::sync::OnceLock::new();
    // ponytail: recusa imediata quando as 32 vagas estão ocupadas; fila com espera só se aparecer carga real de logons Windows.
    let permit = Arc::new(CAPACITY.get_or_init(|| Arc::new(Semaphore::new(32))).clone()
        .try_acquire_owned().map_err(|_| {
            warn!(peer = %ctx.peer_addr, "Logon Windows recusado: 32 negociações SSPI simultâneas em andamento");
            failed()
        })?);
    let mut context = None;
    let mut input = login.sspi.clone();
    for _ in 0..8 {
        let (task_permit, leaf, auth_engine) = (permit.clone(), leaf.clone(), engine.clone());
        let (next, output, session) = tokio::task::spawn_blocking(move || {
            let _permit = task_permit;
            let mut context = match context {
                Some(context) => context,
                None => windows_auth::Context::new(&leaf, None)?,
            };
            let output = context.step(Some(&input))?;
            let session = if context.complete() {
                Some((auth_engine.auth.authenticate_windows_sid(&context.peer_sid()?)?, context.package()))
            } else {
                None
            };
            Ok::<_, CasError>((context, output, session))
        }).await.map_err(|_| failed())??;
        context = Some(next);
        if let Some((session, scheme)) = session {
            let final_token = if output.is_empty() { Vec::new() } else { encode_sspi_token(&output)? };
            return Ok((session, final_token, scheme));
        }
        write_tabular_response(stream, engine, state, &encode_sspi_token(&output)?).await?;
        let packet = cassql_tds::read_packet_with_limit_async(stream, u16::MAX as usize).await?;
        if packet.ptype != PacketType::Sspi as u8 || packet.status != STATUS_EOM || packet.data.is_empty() {
            return Err(failed());
        }
        input = packet.data;
    }
    Err(failed())
}

fn entra_unexpired(expiry: i64) -> bool {
    u64::try_from(expiry).is_ok_and(|expiry| {
        SystemTime::now().duration_since(UNIX_EPOCH).is_ok_and(|now| expiry > now.as_secs())
    })
}

async fn authenticate_entra<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S, engine: &Arc<Engine>, ctx: &ConnectionContext, state: &ConnState,
    login: &Login7Request, feature: &[u8],
) -> CasResult<(cassql_auth::AuthSession, i64)> {
    let rejected = || CasError::Sql { number: 18456, message: "Falha no logon Microsoft Entra.".into() };
    let config = ctx.entra.as_ref().filter(|_| ctx.require_auth && ctx.tls_enabled && state.prelogin_done && !state.authenticated)
        .ok_or_else(rejected)?;
    if !matches!(login.tds_version, TDS_7_4 | TDS_8_0) || !login.username.is_empty() || !login.password.is_empty()
        || !login.change_password.is_empty() || login.option_flags3 & 1 != 0 || !login.attach_db_file.is_empty()
    {
        return Err(rejected());
    }
    let access_token = match parse_fedauth_feature(feature).map_err(|_| rejected())? {
        FedAuthFeature::SecurityToken { echo, token, nonce: None } if echo == state.fedauth_echo =>
            decode_entra_access_token(token).map_err(|_| rejected())?,
        FedAuthFeature::Adal { echo: true, workflow: 1..=3 } if state.fedauth_echo => {
            let info = FedAuthInfo { sts_url: config.authority(), spn: config.resource.clone() };
            write_tabular_response(stream, engine, state, &encode_fedauth_info(&info)?).await?;
            let packet = cassql_tds::read_packet_with_limit_async(stream, LOGIN7_MAX_LEN).await?;
            if packet.ptype != PacketType::FedAuth as u8 || packet.status != STATUS_EOM {
                return Err(rejected());
            }
            let (token, nonce) = parse_fedauth_packet(&packet.data).map_err(|_| rejected())?;
            if nonce.is_some() { return Err(rejected()); }
            decode_entra_access_token(token).map_err(|_| rejected())?
        }
        _ => return Err(rejected()),
    };

    #[derive(serde::Serialize)]
    struct Validation<'a> { operation: &'static str, tenant: Uuid, audience: Uuid, token: &'a str, cache_dir: &'a std::path::Path }
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Validated { tenant_id: Uuid, object_id: Uuid, expires_at: i64 }
    static CAPACITY: Semaphore = Semaphore::const_new(16);
    let _permit = CAPACITY.try_acquire().map_err(|_| rejected())?;
    // Metadata OIDC (emissor e chaves públicas) guardado pelo auxiliar entre logons.
    let cache_dir = std::path::absolute(engine.data_dir.join("entra-oidc-cache")).map_err(|_| rejected())?;
    let result = cassql_platform::entra_helper::<Validated>(
        &config.helper,
        &Validation { operation: "validate", tenant: config.tenant_id, audience: config.audience, token: &access_token, cache_dir: &cache_dir },
        ctx.handshake_timeout,
    ).await;
    access_token.into_bytes().fill(0);
    let result = result.map_err(|_| rejected())?;
    if result.tenant_id != config.tenant_id || result.object_id.is_nil() || !entra_unexpired(result.expires_at) {
        return Err(rejected());
    }
    let identity = EntraIdentity { tenant_id: result.tenant_id, object_id: result.object_id };
    let session = engine.auth.authenticate_entra(identity).map_err(|_| rejected())?;
    Ok((session, result.expires_at))
}

async fn handle_login7_packet<S>(
    stream: &mut S,
    engine: &Arc<Engine>,
    ctx: &ConnectionContext,
    state: &mut ConnState,
    pkt: &Packet,
) -> CasResult<bool>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let login = match parse_login7(&pkt.data).and_then(|login| {
        validate_login7_feature_ext(&pkt.data, &login)?;
        Ok(login)
    }) {
        Ok(req) => req,
        Err(e) => {
            let mut tokens = encode_error_full(
                17832,
                1,
                20,
                &format!("Invalid LOGIN7 packet: {}", e),
                SERVER_NAME,
                "",
                0,
            );
            tokens.extend_from_slice(&encode_done_with_status(DONE_ERROR, 0, 0));
            write_tabular_response(stream, engine, state, &tokens).await?;
            return Ok(false);
        }
    };

    // FEDAUTH só é confirmado depois da validação do token e da autorização local.
    let features = parse_login7_feature_ext(&pkt.data, &login.extension);
    let integrated = login.option_flags2 & LOGIN7_INTEGRATED_SECURITY != 0;
    let federated = features.iter().find_map(|(id, data)| (*id == FEATURE_FEDAUTH).then_some(data.as_slice()));
    if state.cluster.is_some() && (state.authenticated || integrated || federated.is_some()
        || !login.change_password.is_empty() || login.option_flags3 & 1 != 0)
    {
        reject_cluster_packet(stream, engine, state, "Raft aceita somente um LOGIN7 SQL sem troca de senha.", false).await?;
        return Ok(false);
    }
    let windows_available = cfg!(windows) && ctx.require_auth && ctx.tls_enabled;
    if (federated.is_some() && (integrated || !ctx.require_auth || !ctx.tls_enabled || ctx.entra.is_none()))
        || (integrated && !windows_available) || (!integrated && !login.sspi.is_empty())
    {
        let message = if federated.is_some() {
            "Autenticação Microsoft Entra não está configurada neste servidor."
        } else {
            "Autenticação Windows exige SSPI e uma conexão TLS em um servidor casSQL no Windows."
        };
        let mut tokens = encode_error_full(18456, 1, 14, message, SERVER_NAME, "", 0);
        tokens.extend_from_slice(&encode_done_with_status(DONE_ERROR, 0, 0));
        write_tabular_response(stream, engine, state, &tokens).await?;
        return Ok(false);
    }
    let (wire_caps, mut feature_ack) = negotiate_features(&features);
    if !features.is_empty() {
        let ids: Vec<String> = features.iter().map(|(id, _)| format!("0x{:02X}", id)).collect();
        debug!(peer = %ctx.peer_addr, features = %ids.join(","), json = wire_caps.json, vector = wire_caps.vector, "LOGIN7 FeatureExt");
    }
    let negotiated_ver = negotiate_tds_version(login.tds_version).unwrap_or(TDS_7_4);
    let server_version = cassql_core::version::ServerVersion::for_client(&login.app_name, state.client_driver);
    let requested_pkt_size = if login.packet_size == 0 {
        DEFAULT_PACKET_SIZE
    } else {
        (login.packet_size as usize).clamp(MIN_NEGOTIATED_PACKET_SIZE, MAX_NEGOTIATED_PACKET_SIZE)
    };

    // Cada método usa apenas seu próprio verificador de identidade.
    let (auth_login_name, auth_default_db, final_sspi, auth_scheme, cluster_principal_id) = if ctx.require_auth {
        let sql_auth = || async {
            let auth = if let Some(cluster) = &state.cluster {
                // PBKDF2 por tentativa: limita o custo de CPU de logons simultâneos no nó.
                static CLUSTER_LOGINS: Semaphore = Semaphore::const_new(32);
                let _permit = CLUSTER_LOGINS.try_acquire().map_err(|_| CasError::Sql {
                    number: 18456, message: "Falha no logon SQL do cluster.".into(),
                })?;
                cluster.sql.login(&login.username, &login.password).await
            } else {
                engine.auth.authenticate(&login.username, &login.password)
            }?;
            Ok((auth, Vec::new(), "SQL".to_string()))
        };
        let authenticated = if let Some(feature) = federated {
            let validated = authenticate_entra(stream, engine, ctx, state, &login, feature).await;
            validated.map(|(session, expiry)| {
                state.entra_session = Some((session.login_name.clone(), session.principal_id, expiry));
                feature_ack.push((FEATURE_FEDAUTH, Vec::new()));
                (session, Vec::new(), "FEDAUTH".into())
            })
        } else {
            #[cfg(windows)]
            let result = if integrated {
                authenticate_windows(stream, engine, ctx, state, &login).await.map_err(|_| CasError::Sql {
                    number: 18456, message: "Falha na autenticação da conta do Windows.".into(),
                })
            } else {
                sql_auth().await
            };
            #[cfg(not(windows))]
            let result = sql_auth().await;
            result
        };
        match authenticated {
            Ok((auth_sess, final_sspi, scheme)) => (auth_sess.login_name, auth_sess.default_database, final_sspi, scheme,
                state.cluster.as_ref().map(|_| auth_sess.principal_id)),
            Err(err) => {
                let (err_num, err_state, err_sev, err_msg) = match &err {
                    // SEC: 18456 state 8 (senha errada), 18470 disabled, 18486 locked, 18488 must change...
                    CasError::Sql { number, message } => (*number, cassql_auth::login_error_state(*number), 14, message.clone()),
                    other => (18456, 1, 14, other.to_string()),
                };
                warn!(
                    peer = %ctx.peer_addr,
                    login = %(if federated.is_some() { "Microsoft Entra" } else { login.username.as_str() }),
                    error_number = err_num,
                    "TDS login authentication failed"
                );
                let mut tokens = encode_error_full(
                    err_num,
                    err_state,
                    err_sev,
                    &err_msg,
                    SERVER_NAME,
                    "",
                    0,
                );
                tokens.extend_from_slice(&encode_done_with_status(DONE_ERROR, 0, 0));
                write_tabular_response(stream, engine, state, &tokens).await?;
                return Ok(false);
            }
        }
    } else {
        let name = if login.username.trim().is_empty() {
            "sa".to_string()
        } else {
            login.username.clone()
        };
        (name, "master".to_string(), Vec::new(), "SQL".to_string(), None)
    };

    let target_db = if !login.database.trim().is_empty() {
        login.database.trim().to_string()
    } else if !auth_default_db.trim().is_empty() {
        auth_default_db
    } else {
        "master".to_string()
    };

    // Routing não cria sessão local; a política é opt-in. Do cliente, só a intenção de leitura conta, e só no grupo de disponibilidade.
    if ctx.require_auth && ctx.tls_enabled && matches!(login.tds_version, TDS_7_4 | TDS_8_0)
        && matches!(negotiate_tds_version(login.tds_version), Ok(TDS_7_4 | TDS_8_0)) {
        if let Some(cluster) = &state.cluster {
            // A lista de leitura do grupo vem antes: pela rota fixa, o cliente faria dois redirecionamentos, e nem todo driver aceita.
            let declared = if login.read_only_intent() { cluster.sql.read_intent_target(&target_db).await } else { Ok(ReadRoute::Unmanaged) };
            let target = match declared {
                Ok(ReadRoute::To(target)) => Ok(Some(target)),
                Ok(ReadRoute::Here) => Ok(None),
                Ok(ReadRoute::Unmanaged) => cluster.sql.routing_target_verified(cluster.read_only).await,
                Err(error) => Err(error),
            };
            let target = match target {
                Ok(target) => target,
                Err(_) => {
                    reject_cluster_packet(stream, engine, state, "Política de redirecionamento indisponível.", false).await?;
                    return Ok(false);
                }
            };
            if let Some(target) = target {
                let valid_name = !target.server.is_empty() && target.server.len() <= 253
                    && target.server.split('.').all(|label| !label.is_empty() && label.len() <= 63
                        && label.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                        && !label.starts_with('-') && !label.ends_with('-'));
                let routing = if valid_name { encode_envchange_routing(&target.server, target.port) } else {
                    Err(CasError::Invalid("Destino de redirecionamento inválido.".into()))
                };
                let Ok(routing) = routing else {
                    reject_cluster_packet(stream, engine, state, "Destino de redirecionamento inválido.", false).await?;
                    return Ok(false);
                };
                let authorization = SessionState { login_name: auth_login_name.clone(), cluster_principal_id, ..Default::default() };
                if cluster.sql.authorize_session(&authorization, cluster.read_only).await.is_err() {
                    reject_cluster_packet(stream, engine, state, "Autorização de redirecionamento indisponível.", false).await?;
                    return Ok(false);
                }
                let mut tokens = encode_login_ack_full(negotiated_ver, SERVER_NAME, server_version.major, server_version.minor, server_version.build);
                tokens.extend_from_slice(&routing);
                if !feature_ack.is_empty() { tokens.extend_from_slice(&encode_feature_ext_ack(&feature_ack)); }
                tokens.extend_from_slice(&encode_done_with_status(DONE_FINAL, 0, 0));
                write_tabular_response(stream, engine, state, &tokens).await?;
                return Ok(false);
            }
        }
    }

    // Close any prior session if client re-issued LOGIN7 on same connection.
    if let Some(mut old_sess) = state.session.take() {
        engine.close_session(&mut old_sess);
    }

    if let Some((_, principal_id, expires_at)) = &state.entra_session {
        if !entra_unexpired(*expires_at)
            || engine.auth.authorize_entra_session(&auth_login_name, *principal_id, Some(&target_db)).is_err()
        {
            let mut tokens = encode_error_full(18456, 38, 14, "Login Microsoft Entra sem acesso ao banco inicial.", SERVER_NAME, "", 0);
            tokens.extend_from_slice(&encode_done_with_status(DONE_ERROR, 0, 0));
            write_tabular_response(stream, engine, state, &tokens).await?;
            return Ok(false);
        }
    }

    let mut session = engine.new_session();
    session.login_name = auth_login_name;
    session.cluster_principal_id = cluster_principal_id;
    session.read_intent = login.read_only_intent();
    session.auth_disabled = !ctx.require_auth;
    session.auth_scheme = auth_scheme;
    if !login.host_name.is_empty() {
        session.host_name = login.host_name.clone();
    }
    if !login.app_name.is_empty() {
        session.app_name = login.app_name.clone();
    }
    session.server_version = server_version;
    if !target_db.eq_ignore_ascii_case("master") {
        let opened = if let Some(cluster) = &state.cluster {
            cluster.sql.open_database(&mut session, &target_db).await
        } else {
            let use_sql = format!("USE [{}]", escape_bracket_ident(&target_db));
            engine.execute_in_session_strict(&mut session, &use_sql).map(|_| ())
        };
        if let Err(e) = opened {
            warn!(
                peer = %ctx.peer_addr,
                login = %session.login_name,
                database = %target_db,
                error = %e,
                "Failed to open initial database requested in LOGIN7"
            );
            engine.close_session(&mut session);
            let (login_num, login_state, login_sev, login_msg) = match &e {
                CasError::Sql { number: 18456, message } => (18456, 38, 14, message.clone()),
                CasError::Sql { number: n @ (976 | 978 | 979), message } if state.cluster.is_some() => (*n, 1, 14, message.clone()),
                CasError::Sql { number: n @ (924 | 926 | 927 | 942), message } => (*n, 1, 14, message.clone()), // SEC: 916 (sem acesso) cai em 4060 abaixo
                _ => (
                    4060,
                    1,
                    11,
                    format!(
                        "Cannot open database \"{}\" requested by the login. The login failed.",
                        target_db
                    ),
                ),
            };
            let mut tokens = encode_error_full(
                login_num,
                login_state,
                login_sev,
                &login_msg,
                SERVER_NAME,
                "",
                0,
            );
            tokens.extend_from_slice(&encode_done_with_status(DONE_ERROR, 0, 0));
            write_tabular_response(stream, engine, state, &tokens).await?;
            return Ok(false);
        }
    }

    let now = engine.diag.health_snapshot().captured_at;
    engine.diag.register_session(SessionInfo {
        session_id: session.session_id as i32,
        login_name: session.login_name.clone(),
        host_name: session.host_name.clone(),
        program_name: session.app_name.clone(),
        database_name: session.current_db.clone(),
        status: "sleeping".to_string(),
        login_time: now,
        last_request_start: now,
        reads: 0,
        writes: 0,
        cpu_time_ms: 0,
        client_addr: ctx.client_socket.map_or_else(String::new, |a| a.ip().to_canonical().to_string()),
    });
    engine.diag.register_connection(ConnectionInfo {
        session_id: session.session_id as i32,
        client_net_address: ctx.client_socket.map_or_else(String::new, |a| a.ip().to_canonical().to_string()),
        client_tcp_port: ctx.client_socket.map(|a| a.port()),
        local_net_address: ctx.local_socket.map(|a| a.ip().to_canonical().to_string()),
        local_tcp_port: ctx.local_socket.map_or(0, |a| a.port()),
        protocol_version: format_tds_version(negotiated_ver),
        encrypt_option: ctx.tls_enabled,
        connect_time: now,
        num_reads: 1,
        num_writes: 0,
        auth_scheme: session.auth_scheme.clone(),
    });

    let old_pkt_size = state.packet_size;
    let mut tokens = Vec::new();
    tokens.extend_from_slice(&final_sspi);
    tokens.extend_from_slice(&encode_envchange_database(&session.current_db, "master"));
    tokens.extend_from_slice(&encode_info_full(
        5701,
        2,
        0,
        &format!("Changed database context to '{}'.", session.current_db),
        SERVER_NAME,
        "",
        0,
    ));
    tokens.extend_from_slice(&encode_envchange_collation(&DEFAULT_COLLATION));
    tokens.extend_from_slice(&encode_envchange_packet_size(
        requested_pkt_size as u32,
        old_pkt_size as u32,
    ));
    tokens.extend_from_slice(&encode_login_ack_full(
        negotiated_ver,
        SERVER_NAME,
        server_version.major,
        server_version.minor,
        server_version.build,
    ));
    // FEATUREEXTACK vem depois do LOGINACK e antes do DONE; sem recurso confirmado o token nao e enviado.
    if !feature_ack.is_empty() {
        tokens.extend_from_slice(&encode_feature_ext_ack(&feature_ack));
    }
    state.wire = wire_caps;
    tokens.extend_from_slice(&encode_done_with_status(DONE_FINAL, 0, 0));

    state.negotiated_tds_version = negotiated_ver;
    state.authenticated = true;
    state.initial_db = session.current_db.clone();
    state.session = Some(session);

    // Send LOGIN7 reply using the pre-negotiation packet size, then switch to negotiated size.
    write_tabular_response(stream, engine, state, &tokens).await?;
    state.packet_size = requested_pkt_size;

    if let Some(sess) = &state.session {
        info!(
            spid = sess.session_id,
            login = %sess.login_name,
            database = %sess.current_db,
            peer = %ctx.peer_addr,
            tds_version = %format_tds_version(negotiated_ver),
            tls = ctx.tls_enabled,
            "TDS client authenticated"
        );
    }

    Ok(true)
}

/// TYP: roda o lote fora do worker do tokio e continua lendo o socket; um ATTENTION (botao Cancelar do
/// SSMS / SqlCommand.Cancel) marca o spid em `cassql_types::cancel`, que WAITFOR e laÃ§os longos consultam.
/// Devolve a sessão, o resultado e os indicadores de ATTENTION e pânico. ponytail: a leitura do pacote pode ser descartada se o
/// lote terminar antes; so e seguro porque o cliente nao envia nada alem de ATTENTION durante a execucao.
async fn run_cancelable<S>(
    stream: &mut S,
    engine: &Arc<Engine>,
    mut sess: SessionState,
    job: impl FnOnce(&Engine, &mut SessionState) -> CasResult<ExecResult> + Send + 'static,
) -> CasResult<(SessionState, CasResult<ExecResult>, bool, bool)>
where
    S: AsyncRead + Unpin,
{
    let spid = sess.session_id;
    cassql_types::cancel::clear(spid);
    let eng = engine.clone();
    let mut handle = tokio::task::spawn_blocking(move || {
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| job(&eng, &mut sess)));
        (sess, r)
    });
    let (mut attn, mut killed) = (false, false);
    let mut kills = engine.diag.subscribe_kills();
    let joined = loop {
        tokio::select! {
            r = &mut handle => break r,
            // KILL: o motor confere a sessão entre instruções e linhas; o cancelamento alcança REGEXP_* e EDIT_DISTANCE.
            _ = session_killed(engine, spid as i32, &mut kills), if !killed => {
                killed = true;
                cassql_types::cancel::request(spid);
            }
            p = read_packet_async(stream), if !attn => {
                match p {
                    Ok(pk) if pk.ptype != PacketType::Attention as u8 => {}
                    _ => {
                        attn = true;
                        cassql_types::cancel::request(spid);
                    }
                }
            }
        }
    };
    cassql_types::cancel::clear(spid);
    let (sess, result) = joined.map_err(|e| CasError::Invalid(format!("execution task failed: {}", e)))?;
    let mut res = match result {
        Ok(res) => res,
        Err(_) => {
            if engine.catalog.is_poisoned() || engine.wal.is_poisoned() || engine.txn.is_poisoned() {
                tracing::error!(spid, "Pânico durante comando com estado global comprometido; encerrando o servidor para recuperar pelo log");
                std::process::abort();
            }
            tracing::error!(spid, "Pânico durante comando; encerrando a sessão");
            return Ok((sess, Err(CasError::Sql { number: 50000, message: "Falha interna na execução do comando.".into() }), false, true));
        }
    };
    if killed && res.is_err() {
        res = Err(CasError::Sql {
            number: 596, message: "Cannot continue the execution because the session is in the kill state.".into(),
        });
    }
    Ok((sess, res, attn, false))
}

/// Lote ou RPC cancelado pelo cliente: sem resultado nem erro, como o SQL Server. Só o aviso da transação que começou ou acabou e o
/// DONE com ATTN. O `@@ERROR` do comando seguinte é 0.
async fn write_attention_ack<S>(
    stream: &mut S,
    engine: &Arc<Engine>,
    state: &mut ConnState,
    prev_txn: Option<cassql_core::TxnId>,
    result: &CasResult<ExecResult>,
) -> CasResult<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let session = state.session.as_mut().expect("session checked");
    session.last_error = 0;
    let cur_txn = session.current_txn;
    let mut tokens = Vec::new();
    // O cancelamento pode chegar com o COMMIT já feito: o aviso diz o que aconteceu.
    let message = result.as_ref().map_or("rollback", |result| result.message.as_str());
    emit_txn_envchange_if_changed(state, prev_txn, cur_txn, message, &mut tokens);
    tokens.extend(encode_attention_ack());
    write_tabular_response(stream, engine, state, &tokens).await
}

async fn handle_sql_batch_packet<S>(
    stream: &mut S,
    engine: &Arc<Engine>,
    state: &mut ConnState,
    pkt: &Packet,
    shutdown_rx: &mut watch::Receiver<bool>,
    in_waitfor: &std::sync::atomic::AtomicBool,
) -> CasResult<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let sql = match parse_sql_batch_full(&pkt.data) {
        Ok(batch) if state.cluster.is_some() && batch.headers.total_length > CLUSTER_MAX_ALL_HEADERS => {
            return reject_cluster_packet(stream, engine, state, "ALL_HEADERS excede o limite do modo Raft.", false).await;
        }
        Ok(batch) if state.cluster.is_some() && !cluster_headers(&pkt.data[4..batch.headers.total_length], state.txn_descriptor) => {
            return reject_cluster_packet(stream, engine, state, "Descritor de transação ou cabeçalho inválido no modo Raft.", false).await;
        }
        Ok(batch) => batch.sql,
        Err(_) if state.cluster.is_some() => {
            return reject_cluster_packet(stream, engine, state, "Cabeçalho SQL Batch inválido para o modo Raft.", false).await;
        }
        Err(_) => parse_sql_batch(&pkt.data),
    };
    if state.cluster.is_none() {
        debug!(spid = state.spid(), chars = sql.len(), "Executing TDS SQL batch"); // sem o texto: pode ter senha
    }

    let (prev_db, prev_txn, exec_res, attn) = if let Some(cluster) = &state.cluster {
        let sess = state.session.as_mut().expect("session checked");
        let prev_db = sess.current_db.clone();
        let prev_txn = sess.current_txn;
        let (res, attention) = if cluster.sql.cancelable_batch(&sql) {
            in_waitfor.store(true, std::sync::atomic::Ordering::Relaxed);
            let spid = sess.session_id;
            cassql_types::cancel::clear(spid);
            let mut kills = engine.diag.subscribe_kills();
            let (cancel, cancelled) = watch::channel(false);
            let mut batch = cluster.sql.batch_with_cancel(&state.cluster_connection, sess, sql, cluster.read_only, cancelled);
            let outcome = tokio::select! {
                biased;
                _ = wait_for_shutdown_watch(shutdown_rx) => {
                    cancel.send_replace(true);
                    cassql_types::cancel::request(spid);
                    state.cluster_indeterminate = closes_cluster_connection(&batch.await);
                    cassql_types::cancel::clear(spid);
                    return Err(CasError::Protocol("Conexão TDS encerrada durante a execução.".into()));
                }
                packet = cassql_tds::read_packet_with_limit_async(stream, CLUSTER_MAX_MESSAGE) => {
                    cancel.send_replace(true);
                    cassql_types::cancel::request(spid);
                    let res = batch.await;
                    cassql_types::cancel::clear(spid);
                    state.cluster_indeterminate = closes_cluster_connection(&res);
                    let packet = packet?;
                    if packet.ptype != PacketType::Attention as u8 { return Err(CasError::Protocol("Apenas ATTENTION é aceito durante a execução Raft.".into())); }
                    // Todo ATTENTION é confirmado; o resultado indeterminado ainda vai ao cliente antes de fechar.
                    let attention = !closes_cluster_connection(&res);
                    (res, attention)
                }
                _ = session_killed(engine, i32::from(spid), &mut kills) => {
                    cancel.send_replace(true);
                    cassql_types::cancel::request(spid);
                    state.cluster_indeterminate = closes_cluster_connection(&batch.await);
                    cassql_types::cancel::clear(spid);
                    return Err(CasError::Sql { number: 596, message: "Sessão Raft encerrada por KILL.".into() });
                }
                res = &mut batch => (res, false),
            };
            in_waitfor.store(false, std::sync::atomic::Ordering::Relaxed);
            outcome
        } else {
            // O encerramento espera o resultado, até `SHUTDOWN_DRAIN_TIMEOUT`: a proposta já pode ter sido entregue aos outros nós.
            in_waitfor.store(true, std::sync::atomic::Ordering::Relaxed);
            let res = cluster.sql.batch(&state.cluster_connection, sess, sql, cluster.read_only).await;
            in_waitfor.store(false, std::sync::atomic::Ordering::Relaxed);
            (res, false)
        };
        state.cluster_indeterminate = closes_cluster_connection(&res);
        (prev_db, prev_txn, res, attention)
    } else {
        let sess = state.session.take().expect("session checked");
        let prev_db = sess.current_db.clone();
        let prev_txn = sess.current_txn;
        let (sess, res, attn, panicked) =
            run_cancelable(stream, engine, sess, move |e, s| e.execute_in_session(s, &sql)).await?;
        state.session = Some(sess);
        state.execution_panicked = panicked;
        (prev_db, prev_txn, res, attn)
    };

    if attn {
        return write_attention_ack(stream, engine, state, prev_txn, &exec_res).await;
    }

    let mut tokens = Vec::new();
    match exec_res {
        Ok(res) => {
            encode_batch_success_tokens(state, &prev_db, prev_txn, &res, &mut tokens);
        }
        Err(err) => {
            if state.cluster.is_none() {
                debug!(spid = state.spid(), number = cassql_exec::classify_error(&err).0, "TDS SQL batch failed"); // idem: o erro cita o lote
            }
            // Emit BeginTran (e.g. implicit txn) or RollbackTran (e.g. XACT_ABORT) if txn state changed.
            let cur_txn = state.session.as_ref().and_then(|s| s.current_txn);
            let in_txn = cur_txn.is_some();
            emit_txn_envchange_if_changed(state, prev_txn, cur_txn, "rollback", &mut tokens);
            // RT: o que o lote produziu antes do erro vai primeiro, depois o erro (e o 3621 quando couber).
            let mut partial = {
                let sess = state.session.as_mut().expect("session checked");
                cassql_exec::finalize_error(sess, &err)
            };
            // RT: USE executado antes do erro: o cliente precisa saber o banco corrente.
            let cur_db = state.session.as_ref().map(|s| s.current_db.clone()).unwrap_or_default();
            if !cur_db.eq_ignore_ascii_case(&prev_db) {
                partial.db_changed_to = Some(cur_db.clone());
                tokens.extend_from_slice(&encode_envchange_database(&cur_db, &prev_db));
                tokens.extend_from_slice(&encode_info_full(
                    5701,
                    2,
                    0,
                    &format!("Changed database context to '{}'.", cur_db),
                    SERVER_NAME,
                    "",
                    1,
                ));
            }
            let inxact = if in_txn { DONE_INXACT } else { 0 };
            encode_exec_events(&partial, false, inxact, None, state.wire, &mut tokens);
        }
    }

    write_tabular_response(stream, engine, state, &tokens).await
}

fn encode_batch_success_tokens(
    state: &mut ConnState,
    prev_db: &str,
    prev_txn: Option<cassql_core::TxnId>,
    res: &ExecResult,
    tokens: &mut Vec<u8>,
) {
    let (in_txn, nocount, cur_txn) = state
        .session
        .as_ref()
        .map(|s| (s.current_txn.is_some(), s.nocount, s.current_txn))
        .unwrap_or((false, false, None));
    let inxact_flag = if in_txn { DONE_INXACT } else { 0 };

    if let Some(ref new_db) = res.db_changed_to {
        tokens.extend_from_slice(&encode_envchange_database(new_db, prev_db));
        tokens.extend_from_slice(&encode_info_full(
            5701,
            2,
            0,
            &format!("Changed database context to '{}'.", new_db),
            SERVER_NAME,
            "",
            1,
        ));
    }

    emit_txn_envchange_if_changed(state, prev_txn, cur_txn, &res.message, tokens);

    // RT: lote em ordem real de eventos (result sets, contagens de DML inclusive 0, erros nao fatais, mensagens).
    // SET/USE/DDL nao geram evento => DONE final sem DONE_COUNT (sqlcmd/ODBC morre se vier).
    encode_exec_events(res, nocount, inxact_flag, None, state.wire, tokens);
}

/// BAK: BACKUP/RESTORE messages carry SQL Server's real message numbers (SMO fires `PercentComplete` on 3211
/// and `SqlVerify` succeeds on 3262; plain INFO messages have number 0).
fn bak_info_number(msg: &str) -> i32 {
    if let Some(p) = msg.strip_suffix(" percent processed.") {
        if !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) {
            return 3211;
        }
    }
    if msg.starts_with("The backup set on file ") && msg.ends_with(" is valid.") {
        return 3262;
    }
    if msg.starts_with("Processed ") && msg.contains(" pages for database ") {
        return 4035;
    }
    if msg.starts_with("BACKUP ") && msg.contains(" successfully processed ")
        || msg.starts_with("RESTORE ") && msg.contains(" successfully processed ")
    {
        return 3014;
    }
    0
}

/// RT: serializa os eventos de um `ExecResult` em tokens TDS. `proc_name` = Some => RPC (DONEINPROC por
/// segmento, sem DONEPROC final); None => lote SQL (DONE por segmento, o ultimo sem DONE_MORE).
fn encode_exec_events(
    res: &ExecResult,
    nocount: bool,
    inxact: u16,
    proc_name: Option<&str>,
    caps: WireCaps,
    tokens: &mut Vec<u8>,
) {
    struct Seg {
        body: Vec<u8>,
        status: u16,
        cmd: u16,
        count: u64,
    }
    let rpc = proc_name.is_some();
    let pname = proc_name.unwrap_or("");
    let mut cur: Vec<u8> = Vec::new();
    let mut segs: Vec<Seg> = Vec::new();

    let events: Vec<ExecEvent> = if res.events.is_empty() && !res.result_sets.is_empty() {
        (0..res.result_sets.len()).map(ExecEvent::ResultSet).collect()
    } else {
        res.events.clone()
    };

    // Mensagens que so existem em info_messages (nao passaram por push_info) saem antes dos eventos.
    let mut covered: std::collections::VecDeque<&String> = events
        .iter()
        .filter_map(|e| if let ExecEvent::Info(m) = e { Some(m) } else { None })
        .collect();
    for msg in &res.info_messages {
        if let Some(p) = covered.iter().position(|m| *m == msg) {
            covered.remove(p);
            continue;
        }
        cur.extend_from_slice(&encode_info_full(bak_info_number(msg), 1, 0, msg, SERVER_NAME, pname, 1));
    }

    let mut has_count = false;
    for (i, ev) in events.iter().enumerate() {
        match ev {
            ExecEvent::Info(m) => {
                cur.extend_from_slice(&encode_info_full(bak_info_number(m), 1, 0, m, SERVER_NAME, pname, 1))
            }
            ExecEvent::ResultSet(idx) => {
                if let Some(rs) = res.result_sets.get(*idx) {
                    let specs: Vec<ColumnSpec> = rs
                        .columns
                        .iter()
                        .map(|c| ColumnSpec::new(c.name.clone(), wire_type(&c.sql_type, caps), c.nullable))
                        .collect();
                    cur.extend_from_slice(&encode_typed_colmetadata(&specs));
                    for row in &rs.rows {
                        cur.extend_from_slice(&encode_typed_row(&specs, row));
                    }
                    segs.push(Seg {
                        body: std::mem::take(&mut cur),
                        status: DONE_COUNT,
                        cmd: 0x00C1,
                        count: rs.rows.len() as u64,
                    });
                }
            }
            ExecEvent::Count(n) => {
                has_count = true;
                segs.push(Seg {
                    body: std::mem::take(&mut cur),
                    status: DONE_COUNT,
                    cmd: if rpc { 0x00C3 } else { 0 },
                    count: *n as u64,
                });
            }
            ExecEvent::Error(e) => {
                if e.number == 3621 {
                    cur.extend_from_slice(&encode_info_full(
                        3621, e.state, 0, &e.message, SERVER_NAME, &e.procedure, e.line,
                    ));
                    segs.push(Seg {
                        body: std::mem::take(&mut cur),
                        status: DONE_ERROR,
                        cmd: 0,
                        count: 0,
                    });
                } else {
                    cur.extend_from_slice(&encode_error_full(
                        e.number, e.state, e.severity, &e.message, SERVER_NAME, &e.procedure, e.line,
                    ));
                    let next_is_3621 =
                        matches!(events.get(i + 1), Some(ExecEvent::Error(n)) if n.number == 3621);
                    if !next_is_3621 {
                        segs.push(Seg {
                            body: std::mem::take(&mut cur),
                            status: DONE_ERROR,
                            cmd: 0,
                            count: 0,
                        });
                    }
                }
            }
        }
    }

    if events.is_empty() && res.result_sets.is_empty() && !res.columns.is_empty() {
        // Legacy string columns/rows fallback
        cur.extend_from_slice(&encode_colmetadata(&res.columns));
        for row in &res.rows {
            cur.extend_from_slice(&encode_row(row));
        }
        segs.push(Seg {
            body: std::mem::take(&mut cur),
            status: DONE_COUNT,
            cmd: 0x00C1,
            count: res.rows.len() as u64,
        });
    } else if !has_count && !nocount && res.rows_affected > 0 && res.result_sets.is_empty()
        && !events.iter().any(|event| matches!(event, ExecEvent::Error(_)))
    {
        // Depois de um erro não há contagem de reserva: ela viria após o erro e o último DONE pareceria de sucesso.
        segs.push(Seg {
            body: std::mem::take(&mut cur),
            status: DONE_COUNT,
            cmd: if rpc { 0x00C3 } else { 0 },
            count: res.rows_affected as u64,
        });
    }

    let trailing = !cur.is_empty();
    let n = segs.len();
    for (i, s) in segs.into_iter().enumerate() {
        tokens.extend_from_slice(&s.body);
        let last = i + 1 == n && !trailing && !rpc;
        let mut status = s.status | inxact;
        if !last {
            status |= DONE_MORE;
        }
        if rpc {
            tokens.extend_from_slice(&encode_doneinproc(status, s.cmd, s.count));
        } else {
            tokens.extend_from_slice(&encode_done_with_status(status, s.cmd, s.count));
        }
    }
    if rpc {
        tokens.extend_from_slice(&cur);
    } else if n == 0 || trailing {
        tokens.extend_from_slice(&cur);
        tokens.extend_from_slice(&encode_done_with_status(DONE_FINAL | inxact, 0, 0));
    }
}

fn parse_cluster_rpc(data: &[u8], descriptor: [u8; 8]) -> CasResult<cassql_tds::RpcRequest> {
    let invalid = || CasError::Protocol("RPC Raft inválido".into());
    let (headers, body) = cassql_tds::parse_all_headers(data).map_err(|_| invalid())?;
    if headers.total_length > CLUSTER_MAX_ALL_HEADERS || !cluster_headers(&data[4..headers.total_length], descriptor) {
        return Err(invalid());
    }
    scan_cluster_rpc(body).ok_or_else(invalid)?;
    parse_rpc(data).map_err(|_| invalid())
}

fn cluster_headers(mut data: &[u8], descriptor: [u8; 8]) -> bool {
    let mut transaction = false;
    let mut activity = false;
    // parse_all_headers já conferiu os limites; não permita descritores duplicados.
    while !data.is_empty() {
        let len = u32::from_le_bytes([data[0], data[1], data[2], data[3]]) as usize;
        let kind = u16::from_le_bytes([data[4], data[5]]);
        match kind {
            cassql_tds::HEADER_TRANSACTION_DESCRIPTOR if !transaction && len == 18
                && data[6..14] == descriptor && data[14..18] == 1u32.to_le_bytes() => transaction = true,
            cassql_tds::HEADER_TRACE_ACTIVITY if !activity && len == 26 => activity = true,
            _ => return false,
        }
        data = &data[len..];
    }
    transaction || descriptor == [0; 8]
}

fn take_rpc_bytes<'a>(data: &mut &'a [u8], len: usize) -> Option<&'a [u8]> {
    let (part, rest) = data.split_at_checked(len)?;
    *data = rest;
    Some(part)
}

fn rpc_utf16_is_valid(bytes: &[u8]) -> bool {
    let (units, rest) = bytes.as_chunks::<2>();
    rest.is_empty() && char::decode_utf16(units.iter().copied().map(u16::from_le_bytes)).all(|ch| ch.is_ok())
}

// O decoder compartilhado é permissivo para standalone. Delimite integralmente o RPC Raft
// antes de decodificar, sem aceitar outro RPC nem tipos que o decoder possa perder ou confundir.
fn scan_cluster_rpc(mut body: &[u8]) -> Option<()> {
    use cassql_tds::SpecialProcId::*;
    use cassql_tds::tokens::*;
    let proc_len = u16::from_le_bytes(take_rpc_bytes(&mut body, 2)?.try_into().ok()?);
    let proc = if proc_len == u16::MAX {
        let id = u16::from_le_bytes(take_rpc_bytes(&mut body, 2)?.try_into().ok()?);
        cassql_tds::SpecialProcId::from_u16(id)?
    } else {
        let bytes = take_rpc_bytes(&mut body, usize::from(proc_len) * 2)?;
        let units: Vec<_> = bytes.as_chunks::<2>().0.iter().copied().map(u16::from_le_bytes).collect();
        let name = String::from_utf16(&units).ok()?;
        cluster_named_rpc(&name)?
    };
    if !matches!(proc, SpExecuteSql | SpPrepare | SpExecute | SpPrepExec | SpUnprepare) { return None; }
    let options = u16::from_le_bytes(take_rpc_bytes(&mut body, 2)?.try_into().ok()?);
    // O SqlClient pede NO_METADATA. Envie metadados completos: são necessários quando ainda não há descritor em cache.
    if options & !cassql_tds::RPC_OPT_NO_METADATA != 0 {
        return None;
    }
    let mut count = 0;
    while !body.is_empty() {
        count += 1;
        let limit = match proc {
            SpPrepare => 4,
            SpUnprepare => 1,
            SpPrepExec => CLUSTER_MAX_RPC_ARGS + 3,
            SpExecute => CLUSTER_MAX_RPC_ARGS + 1,
            _ => CLUSTER_MAX_RPC_ARGS + 2,
        };
        if count > limit { return None; }
        let len = usize::from(take_rpc_bytes(&mut body, 1)?[0]);
        // O decoder compartilhado reserva 0x80 como separador.
        if len >= 128 || !rpc_utf16_is_valid(take_rpc_bytes(&mut body, len * 2)?) {
            return None;
        }
        let output_handle = count == 1 && matches!(proc, SpPrepare | SpPrepExec);
        let expected = if output_handle { cassql_tds::PARAM_STATUS_BY_REF } else { 0 };
        if take_rpc_bytes(&mut body, 1)?[0] != expected {
            return None;
        }
        let ty = take_rpc_bytes(&mut body, 1)?[0];
        match ty {
            TYPE_NVARCHAR | TYPE_BIGVARCHAR => scan_rpc_text(&mut body, ty == TYPE_NVARCHAR)?,
            TYPE_BIT => { if take_rpc_bytes(&mut body, 1)?[0] > 1 { return None; } }
            TYPE_INT1 | TYPE_INT2 | TYPE_INT4 | TYPE_INT8 | TYPE_FLT4 | TYPE_FLT8 => {
                let width = match ty {
                    TYPE_INT1 => 1,
                    TYPE_INT2 => 2,
                    TYPE_INT4 | TYPE_FLT4 => 4,
                    _ => 8,
                };
                take_rpc_bytes(&mut body, width)?;
            }
            TYPE_INTN | TYPE_BITN | TYPE_FLTN | TYPE_GUID => {
                let width = usize::from(take_rpc_bytes(&mut body, 1)?[0]);
                let valid = match ty {
                    TYPE_INTN => matches!(width, 1 | 2 | 4 | 8),
                    TYPE_BITN => width == 1,
                    TYPE_FLTN => matches!(width, 4 | 8),
                    _ => width == 16,
                };
                if !valid { return None; }
                let value = scan_rpc_fixed(&mut body, width)?;
                if ty == TYPE_BITN && value.first().is_some_and(|&b| b > 1) { return None; }
            }
            TYPE_DECIMALN | TYPE_NUMERICN => {
                let &[width, precision, scale] = take_rpc_bytes(&mut body, 3)? else { return None };
                let expected = match precision { 1..=9 => 5, 10..=19 => 9, 20..=28 => 13, 29..=38 => 17, _ => return None };
                if scale > precision || width != expected { return None; }
                scan_rpc_fixed(&mut body, usize::from(width))?;
            }
            TYPE_DATETIME2 | TYPE_DATETIMEOFFSET => scan_rpc_datetime(&mut body, ty == TYPE_DATETIMEOFFSET)?,
            _ => return None,
        }
    }
    Some(())
}

fn cluster_named_rpc(name: &str) -> Option<cassql_tds::SpecialProcId> {
    use cassql_tds::SpecialProcId::*;
    let lower = name.to_ascii_lowercase();
    match lower.strip_prefix("sys.").unwrap_or(&lower) {
        "sp_executesql" => Some(SpExecuteSql),
        "sp_prepare" => Some(SpPrepare),
        "sp_execute" => Some(SpExecute),
        "sp_prepexec" => Some(SpPrepExec),
        "sp_unprepare" => Some(SpUnprepare),
        _ => None,
    }
}

fn scan_rpc_fixed<'a>(body: &mut &'a [u8], width: usize) -> Option<&'a [u8]> {
    let len = usize::from(take_rpc_bytes(body, 1)?[0]);
    if len != 0 && len != width { return None; }
    take_rpc_bytes(body, len)
}

fn scan_rpc_datetime(body: &mut &[u8], with_offset: bool) -> Option<()> {
    let scale = take_rpc_bytes(body, 1)?[0];
    let width = match scale { 0..=2 => 3, 3..=4 => 4, 5..=7 => 5, _ => return None };
    let value = scan_rpc_fixed(body, width + if with_offset { 5 } else { 3 })?;
    if value.is_empty() { return Some(()); }
    let mut time = [0; 8];
    time[..width].copy_from_slice(&value[..width]);
    let days = u32::from_le_bytes([value[width], value[width + 1], value[width + 2], 0]);
    if days > 3_652_058 || u64::from_le_bytes(time) >= 86_400 * 10u64.pow(u32::from(scale)) {
        return None;
    }
    Some(())
}

fn scan_rpc_text(body: &mut &[u8], unicode: bool) -> Option<()> {
    let max_len = u16::from_le_bytes(take_rpc_bytes(body, 2)?.try_into().ok()?);
    let collation = take_rpc_bytes(body, 5)?;
    // O decoder interpreta VARCHAR como CP1252; outras collations não têm esse contrato.
    if !unicode && collation != DEFAULT_COLLATION { return None; }
    if max_len != u16::MAX {
        let len = u16::from_le_bytes(take_rpc_bytes(body, 2)?.try_into().ok()?);
        if max_len == 0 || max_len > 8000 || (unicode && max_len % 2 != 0) { return None; }
        if len == u16::MAX { return Some(()); }
        if len > max_len { return None; }
        let bytes = take_rpc_bytes(body, usize::from(len))?;
        return (!unicode || rpc_utf16_is_valid(bytes)).then_some(());
    }
    let total = u64::from_le_bytes(take_rpc_bytes(body, 8)?.try_into().ok()?);
    if total == u64::MAX { return Some(()); }
    let mut len = 0;
    let mut text = Vec::new();
    loop {
        let chunk = u32::from_le_bytes(take_rpc_bytes(body, 4)?.try_into().ok()?) as usize;
        if chunk == 0 { break; }
        let bytes = take_rpc_bytes(body, chunk)?;
        len += chunk as u64;
        if unicode { text.extend_from_slice(bytes); }
    }
    ((total == u64::MAX - 1 || total == len) && (!unicode || rpc_utf16_is_valid(&text))).then_some(())
}

fn cluster_rpc_invalid() -> CasError {
    CasError::Sql { number: 40510, message: "RPC fora do subconjunto permitido no modo Raft.".into() }
}

fn cluster_rpc_arg(param: cassql_tds::RpcParam, names: &[&str]) -> CasResult<cassql_tds::RpcParam> {
    if !param.name.is_empty() && !names.iter().any(|name| param.name.eq_ignore_ascii_case(name)) {
        return Err(cluster_rpc_invalid());
    }
    Ok(param)
}

fn cluster_rpc_int(param: cassql_tds::RpcParam, name: &str) -> CasResult<i32> {
    let param = cluster_rpc_arg(param, &[name])?;
    match (param.sql_type, param.value) {
        (SqlType::Int, SqlValue::I32(value)) => Ok(value),
        _ => Err(cluster_rpc_invalid()),
    }
}

fn cluster_rpc_text(param: cassql_tds::RpcParam, names: &[&str], nullable: bool) -> CasResult<String> {
    let param = cluster_rpc_arg(param, names)?;
    match (param.sql_type, param.value) {
        (SqlType::NVarChar { .. }, SqlValue::String(text)) if text.len() <= CLUSTER_MAX_SQL_BYTES => Ok(text),
        (SqlType::NVarChar { .. }, SqlValue::Null) if nullable => Ok(String::new()),
        _ => Err(cluster_rpc_invalid()),
    }
}

fn missing_prepared(handle: i32) -> CasError {
    CasError::Sql { number: 8179, message: format!("Comando preparado {handle} não encontrado nesta conexão.") }
}

async fn execute_cluster_rpc(
    cluster: &ClusterTds, connection: &Arc<Uuid>, session: &mut SessionState, proc: cassql_tds::SpecialProcId, params: Vec<cassql_tds::RpcParam>,
) -> CasResult<ExecResult> {
    use cassql_tds::SpecialProcId::*;

    let mut params = params.into_iter();
    let mut next = || params.next().ok_or_else(cluster_rpc_invalid);
    let args = |params: std::vec::IntoIter<cassql_tds::RpcParam>| {
        params.map(|param| (param.name, param.sql_type, param.value)).collect()
    };
    match proc {
        SpExecuteSql => {
            let sql = cluster_rpc_text(next()?, &["@stmt", "@statement"], false)?;
            let declarations = params.next().map(|param| cluster_rpc_text(param, &["@params"], true)).transpose()?.unwrap_or_default();
            cluster.sql.rpc(connection, session, ClusterRpc { sql, declarations, args: args(params) }, cluster.read_only).await
        }
        SpExecute | SpUnprepare => {
            let handle = cluster_rpc_int(next()?, "@handle")?;
            if proc == SpUnprepare {
                if params.len() != 0 { return Err(cluster_rpc_invalid()); }
                cluster.sql.authorize_session(session, cluster.read_only).await?;
                session.prepared_stmts.remove(&handle).ok_or_else(|| missing_prepared(handle))?;
                return Ok(ExecResult::default());
            }
            let prep = session.prepared_stmts.get(&handle).ok_or_else(|| missing_prepared(handle))?;
            let rpc = ClusterRpc { sql: prep.sql.clone(), declarations: prep.params_decl.clone(), args: args(params) };
            cluster.sql.rpc(connection, session, rpc, cluster.read_only).await
        }
        SpPrepare | SpPrepExec => {
            let output = cluster_rpc_arg(next()?, &["@handle"])?;
            if output.sql_type != SqlType::Int || !matches!(output.value, SqlValue::Null | SqlValue::I32(0 | -1)) {
                return Err(cluster_rpc_invalid());
            }
            let declarations = cluster_rpc_text(next()?, &["@params"], true)?;
            let sql = cluster_rpc_text(next()?, &["@stmt", "@statement"], false)?;
            if proc == SpPrepare {
                let options = params.next().map(|param| cluster_rpc_int(param, "@options")).transpose()?;
                if options.unwrap_or(0) != 0 || params.len() != 0 {
                    return Err(cluster_rpc_invalid());
                }
            }
            if session.prepared_stmts.len() >= CLUSTER_MAX_PREPARED {
                return Err(CasError::Sql { number: 40510, message: "Limite de comandos preparados Raft nesta conexão.".into() });
            }
            let handle = session.next_prepared_handle;
            let next_handle = handle.checked_add(1).ok_or_else(cluster_rpc_invalid)?;
            cluster.sql.prepare(&sql, &declarations, cluster.read_only)?;
            let prep = PreparedStmt { handle, sql, params_decl: declarations };
            let mut result = if proc == SpPrepExec {
                let rpc = ClusterRpc { sql: prep.sql.clone(), declarations: prep.params_decl.clone(), args: args(params) };
                cluster.sql.rpc(connection, session, rpc, cluster.read_only).await?
            } else {
                cluster.sql.authorize_session(session, cluster.read_only).await?;
                ExecResult::default()
            };
            session.next_prepared_handle = next_handle;
            session.prepared_stmts.insert(handle, prep);
            result.output_params.push(("@handle".into(), SqlValue::I32(handle)));
            Ok(result)
        }
        _ => Err(cluster_rpc_invalid()),
    }
}

async fn handle_rpc_packet<S>(
    stream: &mut S,
    engine: &Arc<Engine>,
    state: &mut ConnState,
    pkt: &Packet,
    (shutdown_rx, in_waitfor): (&mut watch::Receiver<bool>, &std::sync::atomic::AtomicBool),
) -> CasResult<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let full = full_cluster_sql(state);
    if let Some(cluster) = state.cluster.as_ref().filter(|_| !full) {
        let Ok(rpc) = parse_cluster_rpc(&pkt.data, state.txn_descriptor) else {
            return reject_cluster_packet(stream, engine, state, "RPC fora do subconjunto permitido no modo Raft.", true).await;
        };
        let proc = match rpc.proc {
            cassql_tds::RpcProc::Special(proc) => Some(proc),
            cassql_tds::RpcProc::Named(name) => cluster_named_rpc(&name),
            _ => None,
        };
        let Some(proc) = proc else {
            return reject_cluster_packet(stream, engine, state, "RPC fora do subconjunto permitido no modo Raft.", true).await;
        };
        let sess = state.session.as_mut().expect("session checked");
        let spid = sess.session_id;
        let prev_txn = sess.current_txn;
        let mut kills = engine.diag.subscribe_kills();
        cassql_types::cancel::clear(spid);
        in_waitfor.store(true, std::sync::atomic::Ordering::Relaxed);
        let (result, attention) = {
            let work = execute_cluster_rpc(cluster, &state.cluster_connection, sess, proc, rpc.params);
            tokio::pin!(work);
            let event = tokio::select! {
                biased;
                _ = wait_for_shutdown_watch(shutdown_rx) => Err(CasError::Protocol("Conexão TDS encerrada durante o RPC.".into())),
                packet = cassql_tds::read_packet_with_limit_async(stream, CLUSTER_MAX_MESSAGE) => packet.and_then(|packet| {
                    if packet.ptype != PacketType::Attention as u8 { return Err(CasError::Protocol("Apenas ATTENTION é aceito durante o RPC Raft.".into())); }
                    Ok(None)
                }),
                _ = session_killed(engine, i32::from(spid), &mut kills) => Err(CasError::Sql { number: 596, message: "Sessão Raft encerrada por KILL.".into() }),
                res = &mut work => Ok(Some(res)),
            };
            match event {
                Ok(Some(res)) => (res, Ok(false)),
                event => {
                    cassql_types::cancel::request(spid);
                    (work.await, event.map(|_| true))
                }
            }
        };
        cassql_types::cancel::clear(spid);
        in_waitfor.store(false, std::sync::atomic::Ordering::Relaxed);
        let inxact = if sess.current_txn.is_some() { DONE_INXACT } else { 0 };
        state.cluster_indeterminate = closes_cluster_connection(&result);
        if attention? && !state.cluster_indeterminate {
            return write_attention_ack(stream, engine, state, prev_txn, &result).await;
        }
        let mut tokens = Vec::new();
        let status = match result {
            Ok(result) => {
                encode_exec_events(&result, false, inxact, Some(proc.name()), state.wire, &mut tokens);
                tokens.extend_from_slice(&encode_returnstatus(0));
                for (name, value) in &result.output_params {
                    tokens.extend_from_slice(&encode_returnvalue_typed(0, name, 0x01, &SqlType::Int, value));
                }
                DONE_FINAL
            }
            Err(error) => {
                let result = cassql_exec::finalize_error(sess, &error);
                encode_exec_events(&result, false, inxact, Some(proc.name()), state.wire, &mut tokens);
                DONE_ERROR
            }
        };
        tokens.extend_from_slice(&encode_doneproc(status | inxact, 0x00E0, 0));
        return write_tabular_response(stream, engine, state, &tokens).await;
    }
    if full {
        let valid = cassql_tds::parse_all_headers(&pkt.data).is_ok_and(|(headers, _)| headers.total_length <= CLUSTER_MAX_ALL_HEADERS
            && cluster_headers(&pkt.data[4..headers.total_length], state.txn_descriptor));
        if !valid {
            return reject_cluster_packet(stream, engine, state, "Descritor de transação ou cabeçalho inválido no modo Raft.", true).await;
        }
    }
    let parsed = if full { cassql_tds::rpc::parse_single_rpc(&pkt.data) } else { parse_rpc(&pkt.data) };
    let rpc = match parsed {
        Ok(r) => r,
        Err(e) => {
            let mut tokens = encode_error_full(
                17832,
                1,
                16,
                &format!("Failed to parse TDS RPC packet: {}", e),
                SERVER_NAME,
                "",
                1,
            );
            tokens.extend_from_slice(&encode_doneproc(DONE_ERROR, 0x00E0, 0));
            return write_tabular_response(stream, engine, state, &tokens).await;
        }
    };

    let proc_name = rpc.proc.display_name();
    let param_types: Vec<SqlType> = rpc.params.iter().map(|param| param.sql_type.clone()).collect();
    let exec_params: Vec<(Option<String>, SqlValue, bool)> = rpc
        .params
        .iter()
        .map(|p| {
            let name = if p.name.is_empty() {
                None
            } else {
                Some(p.name.clone())
            };
            (name, p.value.clone(), p.is_output())
        })
        .collect();
    debug!(
        spid = state.spid(),
        proc = %proc_name,
        "Executing TDS RPC"
    );

    let (prev_db, prev_txn, exec_res, attn) = if full {
        let cluster = state.cluster.clone().expect("cluster checked");
        let connection = state.cluster_connection.clone();
        let sess = state.session.as_mut().expect("session checked");
        let (prev_db, prev_txn, spid) = (sess.current_db.clone(), sess.current_txn, sess.session_id);
        let mut kills = engine.diag.subscribe_kills();
        cassql_types::cancel::clear(spid);
        in_waitfor.store(true, std::sync::atomic::Ordering::Relaxed);
        let mut work = cluster.sql.call(&connection, sess, ClusterCall { name: proc_name.clone(), params: exec_params, types: param_types });
        let event = tokio::select! {
            biased;
            _ = wait_for_shutdown_watch(shutdown_rx) => Err(CasError::Protocol("Conexão TDS encerrada durante o RPC.".into())),
            packet = cassql_tds::read_packet_with_limit_async(stream, CLUSTER_MAX_MESSAGE) => packet.and_then(|packet| {
                if packet.ptype != PacketType::Attention as u8 { return Err(CasError::Protocol("Apenas ATTENTION é aceito durante o RPC Raft.".into())); }
                Ok(None)
            }),
            _ = session_killed(engine, i32::from(spid), &mut kills) => Err(CasError::Sql { number: 596, message: "Sessão Raft encerrada por KILL.".into() }),
            res = &mut work => Ok(Some(res)),
        };
        let (res, attention) = match event {
            Ok(Some(res)) => (res, Ok(false)),
            event => {
                cassql_types::cancel::request(spid);
                (work.await, event.map(|_| true))
            }
        };
        cassql_types::cancel::clear(spid);
        in_waitfor.store(false, std::sync::atomic::Ordering::Relaxed);
        state.cluster_indeterminate = closes_cluster_connection(&res);
        // Todo ATTENTION é confirmado; o resultado indeterminado ainda vai ao cliente antes de fechar.
        (prev_db, prev_txn, res, attention? && !state.cluster_indeterminate)
    } else {
        let sess = state.session.take().expect("session checked");
        let prev_db = sess.current_db.clone();
        let prev_txn = sess.current_txn;
        let pn = proc_name.clone();
        let (sess, res, attn, panicked) =
            run_cancelable(stream, engine, sess, move |e, s| e.execute_typed_rpc(s, &pn, &exec_params, &param_types)).await?;
        state.session = Some(sess);
        state.execution_panicked = panicked;
        (prev_db, prev_txn, res, attn)
    };

    if attn {
        return write_attention_ack(stream, engine, state, prev_txn, &exec_res).await;
    }

    let (in_txn, nocount, cur_txn) = state
        .session
        .as_ref()
        .map(|s| (s.current_txn.is_some(), s.nocount, s.current_txn))
        .unwrap_or((false, false, None));
    let inxact_flag = if in_txn { DONE_INXACT } else { 0 };

    let mut tokens = Vec::new();
    match exec_res {
        Ok(res) => {
            if let Some(ref new_db) = res.db_changed_to {
                tokens.extend_from_slice(&encode_envchange_database(new_db, &prev_db));
                tokens.extend_from_slice(&encode_info_full(
                    5701,
                    2,
                    0,
                    &format!("Changed database context to '{}'.", new_db),
                    SERVER_NAME,
                    &proc_name,
                    1,
                ));
            }
            emit_txn_envchange_if_changed(state, prev_txn, cur_txn, &res.message, &mut tokens);

            encode_exec_events(&res, nocount, inxact_flag, Some(&proc_name), state.wire, &mut tokens);

            tokens.extend_from_slice(&encode_returnstatus(res.return_status.unwrap_or(0)));

            for (index, (out_name, out_val)) in res.output_params.iter().enumerate() {
                // O driver acha o parâmetro pela posição no pedido. A saída que ele não pediu não volta.
                let position = match res.output_positions.get(index) {
                    Some(None) => continue,
                    Some(&position) => position,
                    None => rpc.params.iter().position(|p| p.name.eq_ignore_ascii_case(out_name))
                        .or_else(|| rpc.params.iter().enumerate().filter(|(_, p)| p.is_output()).nth(index).map(|(position, _)| position)),
                };
                let param = position.and_then(|position| rpc.params.get(position));
                if param.is_some_and(|param| !param.is_output()) { continue; }
                // Sem nome, o tipo vem do valor; o NULL não tem tipo, e vale o do pedido.
                let declared_type = res.output_types.get(&out_name.to_ascii_lowercase()).cloned()
                    .or_else(|| param.filter(|p| !p.name.is_empty() || out_val.is_null()).map(|p| p.sql_type.clone()))
                    .unwrap_or_else(|| infer_sql_type(out_val));
                tokens.extend_from_slice(&encode_returnvalue_typed(
                    position.unwrap_or(index) as u16,
                    out_name,
                    0x01,
                    &wire_type(&declared_type, state.wire),
                    out_val,
                ));
            }

            tokens.extend_from_slice(&encode_doneproc(
                DONE_FINAL | inxact_flag,
                0x00E0,
                0,
            ));
        }
        Err(err) => {
            debug!(spid = state.spid(), proc = %proc_name, number = cassql_exec::classify_error(&err).0, "TDS RPC failed");
            emit_txn_envchange_if_changed(state, prev_txn, cur_txn, "rollback", &mut tokens);
            let partial = {
                let sess = state.session.as_mut().expect("session checked");
                cassql_exec::finalize_error(sess, &err)
            };
            encode_exec_events(&partial, false, inxact_flag, Some(&proc_name), state.wire, &mut tokens);
            tokens.extend_from_slice(&encode_doneproc(DONE_ERROR | inxact_flag, 0x00E0, 0));
        }
    }

    write_tabular_response(stream, engine, state, &tokens).await
}

fn closes_cluster_connection(result: &CasResult<ExecResult>) -> bool {
    matches!(result, Err(CasError::Sql { number: 40511 | 40512, .. }))
}

fn cluster_tm_sql(data: &[u8], descriptor: [u8; 8], full: bool) -> Option<(String, bool)> {
    let isolation_allowed = |isolation: u8| matches!(isolation, 0 | 2) || full && isolation <= 5;
    let (headers, body) = cassql_tds::parse_all_headers(data).ok()?;
    if headers.total_length > CLUSTER_MAX_ALL_HEADERS || !cluster_headers(&data[4..headers.total_length], descriptor) {
        return None;
    }
    let (op, body) = (body.first_chunk::<2>()?, body.get(2..)?);
    let kind = TmRequestType::from_u16(u16::from_le_bytes(*op))?;
    let (command, body) = match kind {
        TmRequestType::BeginXact => {
            let (&isolation, body) = body.split_first()?;
            if !isolation_allowed(isolation) { return None; } // fora do V4, só o padrão ou READ COMMITTED
            ("BEGIN TRANSACTION", body)
        }
        TmRequestType::CommitXact => ("COMMIT TRANSACTION", body),
        TmRequestType::RollbackXact => ("ROLLBACK TRANSACTION", body),
        TmRequestType::SaveXact => ("SAVE TRANSACTION", body),
        _ => return None,
    };
    let (&len, body) = body.split_first()?;
    let (name, flags) = body.split_at_checked(usize::from(len) * 2)?;
    let name = String::from_utf16(&name.as_chunks::<2>().0.iter().copied().map(u16::from_le_bytes).collect::<Vec<_>>()).ok()?;
    let chained = match (kind, flags) {
        (TmRequestType::CommitXact | TmRequestType::RollbackXact, [] | [0]) => false,
        // O ODBC mantém a sessão transacional após concluir a transação anterior.
        (TmRequestType::CommitXact | TmRequestType::RollbackXact, [1, isolation, 0]) if name.is_empty() && isolation_allowed(*isolation) => true,
        (TmRequestType::BeginXact | TmRequestType::SaveXact, []) => false,
        _ => return None,
    };
    if (kind == TmRequestType::SaveXact && name.is_empty())
        || name.len() > 32 || !name.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
    {
        return None;
    }
    Some((if name.is_empty() { command.to_owned() } else { format!("{command} [{name}]") }, chained))
}

async fn handle_cluster_tm<S: AsyncWrite + Unpin>(
    stream: &mut S, engine: &Arc<Engine>, state: &mut ConnState, pkt: &Packet,
) -> CasResult<()> {
    let full = full_cluster_sql(state);
    let Some((sql, chained)) = cluster_tm_sql(&pkt.data, state.txn_descriptor, full) else {
        return reject_cluster_packet(stream, engine, state, "Transaction Manager fora do subconjunto Raft.", false).await;
    };
    let cluster = state.cluster.clone().expect("cluster checked");
    let request = if full { parse_transaction_manager(&pkt.data).ok() } else { None };
    let session = state.session.as_mut().expect("session checked");
    if let Some(isolation) = request.as_ref().and_then(|request| request.isolation_level) { session.isolation_level = isolation; }
    let prev = session.current_txn;
    let result = cluster.sql.batch(&state.cluster_connection, session, sql, cluster.read_only).await;
    let current = session.current_txn;
    state.cluster_indeterminate = closes_cluster_connection(&result);
    let mut tokens = Vec::new();
    let status = match result {
        Ok(result) => {
            emit_txn_envchange_if_changed(state, prev, current, &result.message, &mut tokens);
            if chained && current.is_none() {
                let session = state.session.as_mut().expect("session checked");
                if let Some(isolation) = request.as_ref().and_then(|request| request.chained_begin_isolation) { session.isolation_level = isolation; }
                match cluster.sql.batch(&state.cluster_connection, session, "BEGIN TRANSACTION".into(), cluster.read_only).await {
                    Ok(result) => {
                        let current = session.current_txn;
                        emit_txn_envchange_if_changed(state, None, current, &result.message, &mut tokens);
                        DONE_FINAL
                    }
                    Err(_) => {
                        // O COMMIT/ROLLBACK já foi confirmado. Feche a conexão sem falsear seu resultado.
                        state.cluster_indeterminate = true;
                        DONE_FINAL
                    }
                }
            } else { DONE_FINAL }
        }
        Err(error) => {
            // O COMMIT recusado encerra a transação: o cliente precisa largar o descritor dela.
            emit_txn_envchange_if_changed(state, prev, current, "rollback", &mut tokens);
            let (number, state, severity, message) = map_cas_error_to_sql(&error);
            tokens.extend_from_slice(&encode_error_full(number, state, severity, &message, SERVER_NAME, "", 1));
            DONE_ERROR
        }
    };
    let inxact = if state.session.as_ref().is_some_and(|s| s.current_txn.is_some()) { DONE_INXACT } else { 0 };
    tokens.extend_from_slice(&encode_done_with_status(status | inxact, 0, 0));
    write_tabular_response(stream, engine, state, &tokens).await
}

async fn handle_transaction_manager_packet<S>(
    stream: &mut S,
    engine: &Arc<Engine>,
    state: &mut ConnState,
    pkt: &Packet,
) -> CasResult<()>
where
    S: AsyncWrite + Unpin,
{
    let tm = match parse_transaction_manager(&pkt.data) {
        Ok(req) => req,
        Err(e) => {
            let mut tokens = encode_error_full(
                17832,
                1,
                16,
                &format!("Invalid TransactionManager packet: {}", e),
                SERVER_NAME,
                "",
                1,
            );
            tokens.extend_from_slice(&encode_done_with_status(DONE_ERROR, 0, 0));
            return write_tabular_response(stream, engine, state, &tokens).await;
        }
    };

    let mut tokens = Vec::new();
    let tm_result = (|| -> CasResult<()> {
        let sess = state.session.as_mut().expect("session checked");
        match tm.request_type {
            TmRequestType::BeginXact => {
                engine.wal.lock().unwrap().ensure_writable()?;
                if let Some(iso) = tm.isolation_level {
                    sess.isolation_level = iso;
                }
                let prev_txn = sess.current_txn;
                let sql = match &tm.name {
                    Some(name) if !name.is_empty() => {
                        format!("BEGIN TRANSACTION [{}]", escape_bracket_ident(name))
                    }
                    _ => "BEGIN TRANSACTION".to_string(),
                };
                engine.execute_in_session_strict(sess, &sql)?;
                if prev_txn.is_none() {
                    let desc = allocate_txn_descriptor(sess.current_txn, &mut state.next_txn_seq);
                    state.txn_descriptor = desc;
                    tokens.extend_from_slice(&encode_envchange_begin_tran(desc));
                }
                Ok(())
            }
            TmRequestType::CommitXact => {
                let old_desc = if state.txn_descriptor != [0u8; 8] {
                    state.txn_descriptor
                } else {
                    tm.headers.transaction_descriptor
                };
                let sql = match &tm.name {
                    Some(name) if !name.is_empty() => {
                        format!("COMMIT TRANSACTION [{}]", escape_bracket_ident(name))
                    }
                    _ => "COMMIT TRANSACTION".to_string(),
                };
                engine.execute_in_session_strict(sess, &sql)?;
                if sess.current_txn.is_none() {
                    state.txn_descriptor = [0u8; 8];
                    tokens.extend_from_slice(&encode_envchange_commit_tran(old_desc));
                }
                // Chained begin flag (fBeginXact = 0x01)
                if (tm.flags & 0x01) != 0 {
                    if let Some(iso) = tm.chained_begin_isolation {
                        sess.isolation_level = iso;
                    }
                    engine.execute_in_session_strict(sess, "BEGIN TRANSACTION")?;
                    let new_desc =
                        allocate_txn_descriptor(sess.current_txn, &mut state.next_txn_seq);
                    state.txn_descriptor = new_desc;
                    tokens.extend_from_slice(&encode_envchange_begin_tran(new_desc));
                }
                Ok(())
            }
            TmRequestType::RollbackXact => {
                let old_desc = if state.txn_descriptor != [0u8; 8] {
                    state.txn_descriptor
                } else {
                    tm.headers.transaction_descriptor
                };
                let sql = match &tm.name {
                    Some(name) if !name.is_empty() => {
                        format!("ROLLBACK TRANSACTION [{}]", escape_bracket_ident(name))
                    }
                    _ => "ROLLBACK TRANSACTION".to_string(),
                };
                engine.execute_in_session_strict(sess, &sql)?;
                if sess.current_txn.is_none() {
                    state.txn_descriptor = [0u8; 8];
                    tokens.extend_from_slice(&encode_envchange_rollback_tran(old_desc));
                }
                if (tm.flags & 0x01) != 0 {
                    if let Some(iso) = tm.chained_begin_isolation {
                        sess.isolation_level = iso;
                    }
                    engine.execute_in_session_strict(sess, "BEGIN TRANSACTION")?;
                    let new_desc =
                        allocate_txn_descriptor(sess.current_txn, &mut state.next_txn_seq);
                    state.txn_descriptor = new_desc;
                    tokens.extend_from_slice(&encode_envchange_begin_tran(new_desc));
                }
                Ok(())
            }
            TmRequestType::SaveXact => {
                let sp_name = tm.name.as_deref().unwrap_or("").trim();
                if sp_name.is_empty() {
                    Err(CasError::Sql {
                        number: 102,
                        message: "SAVE TRANSACTION requires a savepoint name.".into(),
                    })
                } else {
                    let sql = format!("SAVE TRANSACTION [{}]", escape_bracket_ident(sp_name));
                    engine.execute_in_session_strict(sess, &sql)?;
                    Ok(())
                }
            }
            TmRequestType::GetDtcAddress
            | TmRequestType::PropagateXact
            | TmRequestType::PromoteXact => Ok(()),
        }
    })();

    let in_txn = state
        .session
        .as_ref()
        .map(|s| s.current_txn.is_some())
        .unwrap_or(false);
    let inxact_flag = if in_txn { DONE_INXACT } else { 0 };

    match tm_result {
        Ok(()) => {
            tokens.extend_from_slice(&encode_done_with_status(DONE_FINAL | inxact_flag, 0, 0));
        }
        Err(err) => {
            if !in_txn && state.txn_descriptor != [0; 8] {
                tokens.extend_from_slice(&encode_envchange_rollback_tran(std::mem::take(&mut state.txn_descriptor)));
            }
            let (number, err_state, severity, message) = map_cas_error_to_sql(&err);
            tokens.extend_from_slice(&encode_error_full(
                number,
                err_state,
                severity,
                &message,
                SERVER_NAME,
                "",
                1,
            ));
            tokens.extend_from_slice(&encode_done_with_status(DONE_ERROR | inxact_flag, 0, 0));
        }
    }

    write_tabular_response(stream, engine, state, &tokens).await
}

fn emit_txn_envchange_if_changed(
    state: &mut ConnState,
    prev_txn: Option<cassql_core::TxnId>,
    cur_txn: Option<cassql_core::TxnId>,
    message: &str,
    tokens: &mut Vec<u8>,
) {
    match (prev_txn, cur_txn) {
        // O mesmo pedido encerrou uma e deixou outra aberta.
        (Some(old), Some(new)) if old != new => {
            emit_txn_envchange_if_changed(state, prev_txn, None, message, tokens);
            emit_txn_envchange_if_changed(state, None, cur_txn, message, tokens);
        }
        (None, Some(tid)) => {
            let desc = if state.cluster.is_some() {
                state.session.as_ref().and_then(|s| s.cluster_txn_index)
                    .expect("BEGIN Raft sem índice confirmado").to_le_bytes()
            } else {
                allocate_txn_descriptor(Some(tid), &mut state.next_txn_seq)
            };
            state.txn_descriptor = desc;
            tokens.extend_from_slice(&encode_envchange_begin_tran(desc));
        }
        (Some(_), None) => {
            let old_desc = if state.txn_descriptor != [0u8; 8] {
                state.txn_descriptor
            } else {
                prev_txn.map(|t| t.0.to_le_bytes()).unwrap_or([0u8; 8])
            };
            state.txn_descriptor = [0u8; 8];
            // O que vem depois no lote muda a mensagem; ela só vale quando o motor não registrou o desfecho desta transação.
            let committed = state.session.as_ref().and_then(|session| session.ended_txn).filter(|(tid, _)| Some(*tid) == prev_txn)
                .map_or_else(|| !message.to_ascii_lowercase().contains("roll"), |(_, committed)| committed);
            if committed {
                tokens.extend_from_slice(&encode_envchange_commit_tran(old_desc));
            } else {
                tokens.extend_from_slice(&encode_envchange_rollback_tran(old_desc));
            }
        }
        _ => {}
    }
}

fn allocate_txn_descriptor(txn_id: Option<cassql_core::TxnId>, next_seq: &mut u64) -> [u8; 8] {
    if let Some(tid) = txn_id {
        if tid.0 != 0 {
            return tid.0.to_le_bytes();
        }
    }
    let val = *next_seq;
    *next_seq = next_seq.wrapping_add(1).max(1);
    val.to_le_bytes()
}

async fn reset_cluster_session(state: &mut ConnState, mode: ClusterResetMode) -> CasResult<()> {
    let cluster = state.cluster.as_ref().expect("cluster checked");
    let session = state.session.as_mut().expect("session checked");
    let descriptor = state.txn_descriptor;
    if cluster.read_only || session.current_txn.is_none() {
        cluster.sql.authorize_session(session, cluster.read_only).await?;
    }
    cluster.sql.reset(*state.cluster_connection, session, descriptor, mode).await?;

    let mut reset = SessionState::new(session.session_id);
    reset.login_name.clone_from(&session.login_name);
    reset.cluster_principal_id = session.cluster_principal_id;
    reset.read_intent = session.read_intent;
    reset.auth_scheme.clone_from(&session.auth_scheme);
    reset.app_name.clone_from(&session.app_name);
    reset.server_version = session.server_version;
    reset.host_name.clone_from(&session.host_name);
    reset.isolation_level = session.isolation_level;
    reset.next_prepared_handle = session.next_prepared_handle;
    if mode == ClusterResetMode::PreserveTransaction {
        reset.current_db.clone_from(&session.current_db);
        reset.current_txn = session.current_txn;
        reset.cluster_txn_index = session.cluster_txn_index;
        reset.trancount = session.trancount;
        reset.raft_identity_resets = std::mem::take(&mut session.raft_identity_resets);
        reset.raft_reset_savepoints = std::mem::take(&mut session.raft_reset_savepoints);
    } else {
        state.txn_descriptor = [0; 8];
        session.current_txn = None;
        session.cluster_txn_index = None;
        session.trancount = 0;
        if !state.initial_db.eq_ignore_ascii_case("master") {
            cluster.sql.open_database(&mut reset, &state.initial_db).await?;
        }
        if reset.current_db != session.current_db {
            state.reset_tokens.extend_from_slice(&encode_envchange_database(&reset.current_db, &session.current_db));
        }
        if descriptor != [0; 8] {
            state.reset_tokens.extend_from_slice(&encode_envchange_rollback_tran(descriptor));
        }
    }
    *session = reset;
    state.reset_tokens.extend_from_slice(&ENVCHANGE_RESET_ACK);
    Ok(())
}

/// MS-TDS ENVCHANGE 18: conclusão do reset, sem valores novo e anterior.
const ENVCHANGE_RESET_ACK: [u8; 6] = [cassql_tds::TOKEN_ENVCHANGE, 3, 0, 18, 0, 0];

fn escape_bracket_ident(ident: &str) -> String {
    ident.replace(']', "]]")
}

fn format_tds_version(ver: u32) -> String {
    match ver {
        TDS_8_0 => "8.0".to_string(),
        TDS_7_4 => "7.4".to_string(),
        TDS_7_3B => "7.3B".to_string(),
        TDS_7_3A => "7.3A".to_string(),
        TDS_7_2 => "7.2".to_string(),
        TDS_7_1_REV1 => "7.1.1".to_string(),
        TDS_7_1 => "7.1".to_string(),
        other => format!("0x{:08X}", other),
    }
}

fn map_cas_error_to_sql(err: &CasError) -> (i32, u8, u8, String) {
    // RT: mapeamento por codigo/categoria vive em cassql-exec (usado tambem por ERROR_NUMBER()).
    cassql_exec::classify_error(err)
}

/// Transport adapter for MS-TDS 7.4 TLS handshakes encapsulated inside PreLogin (`0x12`) packets.
/// Switches to zero-overhead raw passthrough once `enable_passthrough()` is called after handshake.
struct TdsPreloginTlsStream {
    inner: TcpStream,
    passthrough: bool,
    hdr_buf: [u8; PACKET_HEADER_SIZE],
    hdr_pos: usize,
    pkt_remaining: usize,
    /// Voo do handshake ainda sem envelope: só o `flush` diz que ele terminou.
    flight: Vec<u8>,
    write_buf: Vec<u8>,
    write_pos: usize,
}

impl TdsPreloginTlsStream {
    fn new(inner: TcpStream) -> Self {
        Self {
            inner,
            passthrough: false,
            hdr_buf: [0u8; PACKET_HEADER_SIZE],
            hdr_pos: 0,
            pkt_remaining: 0,
            flight: Vec::new(),
            write_buf: Vec::new(),
            write_pos: 0,
        }
    }

    fn enable_passthrough(&mut self) {
        // O `accept` só termina depois do último `flush`: um resto aqui nunca chegaria ao cliente.
        debug_assert!(self.flight.is_empty() && self.write_buf.is_empty(), "voo do handshake TLS sem envio");
        self.passthrough = true;
    }

    fn poll_drain_write_buf(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        while self.write_pos < self.write_buf.len() {
            match Pin::new(&mut self.inner).poll_write(cx, &self.write_buf[self.write_pos..]) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                Poll::Ready(Ok(0)) => {
                    return Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "failed to write TDS TLS handshake packet",
                    )));
                }
                Poll::Ready(Ok(n)) => {
                    self.write_pos += n;
                }
            }
        }
        self.write_buf.clear();
        self.write_pos = 0;
        Poll::Ready(Ok(()))
    }

    /// Envia o voo inteiro como uma mensagem TDS. Um registro TLS por mensagem faz o SqlClient recusar o handshake quando duas
    /// chegam juntas, o que é comum atrás do gateway: ele lê só a primeira.
    fn poll_send_flight(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        std::task::ready!(self.poll_drain_write_buf(cx))?;
        let flight = std::mem::take(&mut self.flight);
        let mut chunks = flight.chunks(DEFAULT_PACKET_SIZE - PACKET_HEADER_SIZE).peekable();
        while let Some(chunk) = chunks.next() {
            let status = if chunks.peek().is_none() { STATUS_EOM } else { 0 };
            let len = ((chunk.len() + PACKET_HEADER_SIZE) as u16).to_be_bytes();
            self.write_buf.extend_from_slice(&[PacketType::PreLogin as u8, status, len[0], len[1], 0, 0, 1, 0]);
            self.write_buf.extend_from_slice(chunk);
        }
        self.poll_drain_write_buf(cx)
    }
}

impl AsyncRead for TdsPreloginTlsStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if this.passthrough {
            return Pin::new(&mut this.inner).poll_read(cx, buf);
        }

        loop {
            if this.pkt_remaining > 0 {
                let to_read = buf.remaining().min(this.pkt_remaining);
                let mut slice_buf = buf.take(to_read);
                match Pin::new(&mut this.inner).poll_read(cx, &mut slice_buf) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                    Poll::Ready(Ok(())) => {
                        let filled = slice_buf.filled().len();
                        buf.advance(filled);
                        this.pkt_remaining -= filled;
                        return Poll::Ready(Ok(()));
                    }
                }
            }

            let hdr_pos = this.hdr_pos;
            let mut hdr_slice = ReadBuf::new(&mut this.hdr_buf[hdr_pos..]);
            match Pin::new(&mut this.inner).poll_read(cx, &mut hdr_slice) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                Poll::Ready(Ok(())) => {
                    let n = hdr_slice.filled().len();
                    if n == 0 {
                        return Poll::Ready(Ok(()));
                    }
                    this.hdr_pos += n;
                    if this.hdr_pos == PACKET_HEADER_SIZE {
                        let total_len =
                            u16::from_be_bytes([this.hdr_buf[2], this.hdr_buf[3]]) as usize;
                        this.hdr_pos = 0;
                        if total_len < PACKET_HEADER_SIZE {
                            return Poll::Ready(Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                "invalid TDS TLS handshake packet header length",
                            )));
                        }
                        this.pkt_remaining = total_len - PACKET_HEADER_SIZE;
                    }
                }
            }
        }
    }
}

impl AsyncWrite for TdsPreloginTlsStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        if self.passthrough {
            return Pin::new(&mut self.inner).poll_write(cx, buf);
        }

        self.flight.extend_from_slice(buf);
        Poll::Ready(Ok(buf.len()))
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if !self.passthrough {
            std::task::ready!(self.poll_send_flight(cx))?;
        }
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if !self.passthrough {
            std::task::ready!(self.poll_send_flight(cx))?;
        }
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn panico_no_comando_solta_a_transacao() {
        let dir = TempDataDir::new("panico-comando");
        let engine = Arc::new(Engine::open(dir.0.clone()).unwrap());
        let mut sess = engine.new_session();
        engine.execute_in_session_strict(&mut sess, "CREATE TABLE r(id int PRIMARY KEY); BEGIN TRAN; INSERT r VALUES(1)").unwrap();
        let (mut servidor, _cliente) = tokio::io::duplex(128);
        let (mut sess, r, attn, panicked) = run_cancelable(&mut servidor, &engine, sess,
            |_, _| panic!("pânico de teste sem trava global")).await.unwrap();
        assert!(panicked && !attn && r.is_err());
        engine.close_session(&mut sess);
        let mut verifica = engine.new_session();
        let linhas = engine.execute_in_session_strict(&mut verifica, "SET LOCK_TIMEOUT 0; INSERT r VALUES(1); SELECT id FROM r").unwrap();
        assert_eq!(linhas.rows, [["1"]]);
        engine.close_session(&mut verifica);
    }

    #[cfg(debug_assertions)]
    #[test]
    fn panico_com_catalogo_preso_encerra_e_recupera() {
        const CHILD_DIR: &str = "CASSQL_TEST_PT10_PANIC_DIR";
        if let Some(dir) = std::env::var_os(CHILD_DIR) {
            tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
                let engine = Arc::new(Engine::open(PathBuf::from(dir)).unwrap());
                let mut sess = engine.new_session();
                engine.execute_in_session_strict(&mut sess, "CREATE TABLE r(id int PRIMARY KEY); INSERT r VALUES(1); BEGIN TRAN; INSERT r VALUES(2)").unwrap();
                let (mut servidor, _cliente) = tokio::io::duplex(128);
                let _ = run_cancelable(&mut servidor, &engine, sess, |engine, _| {
                    let _catalogo = engine.catalog.lock().unwrap();
                    eprintln!("pânico com catálogo adquirido");
                    panic!("pânico de teste com trava global");
                }).await;
            });
            return;
        }

        let dir = TempDataDir::new("panico-catalogo");
        let filho = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "server::tests::panico_com_catalogo_preso_encerra_e_recupera", "--nocapture"])
            .env(CHILD_DIR, &dir.0).output().unwrap();
        assert!(!filho.status.success());
        assert!(String::from_utf8_lossy(&filho.stderr).contains("pânico com catálogo adquirido"));
        let mut engine = Engine::open(dir.0.clone()).unwrap();
        assert_eq!(engine.execute("SELECT id FROM r").unwrap().rows, [["1"]]);
        assert_eq!(engine.execute("DBCC CHECKDB").unwrap().rows.last().and_then(|r| r.last()).map(String::as_str), Some("OK"));
    }

    /// ChangeCipherSpec e Finished são duas escritas do mesmo voo. Em dois pacotes TDS que chegam juntos, como atrás do gateway,
    /// o SqlClient lê só o primeiro e recusa o handshake.
    #[tokio::test]
    async fn voo_do_handshake_tls_segue_em_uma_so_mensagem_tds() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
        let mut server = TdsPreloginTlsStream::new(listener.accept().await.unwrap().0);
        server.write_all(&[1; 6]).await.unwrap();
        server.write_all(&[2; 45]).await.unwrap();
        server.flush().await.unwrap();
        // Um voo maior que um pacote continua sendo uma mensagem: só o último traz o fim dela.
        server.write_all(&vec![3; 5000]).await.unwrap();
        server.flush().await.unwrap();
        drop(server);
        let mut bytes = Vec::new();
        client.read_to_end(&mut bytes).await.unwrap();
        let (mut rest, mut packets) = (bytes.as_slice(), Vec::new());
        while !rest.is_empty() {
            let size = usize::from(u16::from_be_bytes([rest[2], rest[3]]));
            packets.push((rest[0], rest[1], size - PACKET_HEADER_SIZE));
            rest = &rest[size..];
        }
        let prelogin = PacketType::PreLogin as u8;
        let full = DEFAULT_PACKET_SIZE - PACKET_HEADER_SIZE;
        assert_eq!(packets, [(prelogin, STATUS_EOM, 51), (prelogin, 0, full), (prelogin, STATUS_EOM, 5000 - full)]);
    }

    /// Handshake recusado pelo servidor: o alerta chega numa mensagem TDS, a conexão fecha e a vaga volta.
    #[tokio::test]
    async fn recusa_do_handshake_tls_envia_o_alerta_e_libera_a_vaga() {
        use tokio::io::AsyncReadExt;
        #[derive(Debug)]
        struct NoCertificate;
        impl rustls::server::ResolvesServerCert for NoCertificate {
            fn resolve(&self, _: rustls::server::ClientHello<'_>) -> Option<Arc<rustls::sign::CertifiedKey>> { None }
        }
        let password = cassql_auth::AuthManager::generate_random_sa_password();
        let dir = TempDataDir::new("recusa-tls");
        let engine = Arc::new(Engine::open(dir.0.clone()).unwrap());
        engine.auth.alter_login_password("sa", &password).unwrap();
        let config = TdsServerConfig { port: 0, max_connections: 1, ..Default::default() };
        let (mut server, address) = TdsServer::bind(engine, config).await.unwrap();
        // A versão é recusada antes de o certificado ser pedido.
        let tls = rustls::ServerConfig::builder_with_provider(Arc::new(rustls::crypto::aws_lc_rs::default_provider()))
            .with_protocol_versions(&[&rustls::version::TLS12]).unwrap().with_no_client_auth().with_cert_resolver(Arc::new(NoCertificate));
        let acceptor = TlsAcceptor::from(Arc::new(tls));
        server.tls_acceptor = Some(TlsAcceptors { strict: acceptor.clone(), prelogin: acceptor, #[cfg(windows)] leaf: Arc::from([0u8].as_slice()) });
        let (shutdown, rx) = watch::channel(false);
        let handle = tokio::spawn(server.run_until_shutdown(rx));

        // Com uma só vaga, a volta seguinte só entra se a anterior a devolveu.
        let connect = || async {
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    let mut client = TcpStream::connect(address).await.unwrap();
                    let pre = encode_prelogin_response_full(PreLoginVersion::SQL_SERVER_2025, EncryptionMode::On, "", 0, false);
                    if write_packet_async(&mut client, PacketType::PreLogin as u8, &pre).await.is_ok() && read_packet_async(&mut client).await.is_ok() { return client; }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            }).await.expect("vaga devolvida")
        };
        // ClientHello de TLS 1.1; a única extensão é signature_algorithms, que o rustls confere antes da versão.
        let mut hello = vec![0x16, 3, 1, 0, 55, 1, 0, 0, 51, 3, 2];
        hello.extend_from_slice(&[7; 32]);
        hello.extend_from_slice(&[0, 0, 2, 0xC0, 0x13, 1, 0, 0, 8, 0, 13, 0, 4, 0, 2, 4, 3]);
        for _ in 0..3 {
            let mut client = connect().await;
            write_packet_async(&mut client, PacketType::PreLogin as u8, &hello).await.unwrap();
            let reply = tokio::time::timeout(Duration::from_secs(5), read_packet_async(&mut client)).await.expect("alerta no prazo").unwrap();
            assert_eq!((reply.ptype, reply.data[0], &reply.data[3..]), (PacketType::PreLogin as u8, 0x15, [0, 2, 2, 70].as_slice()), "alerta protocol_version");
            assert_eq!(tokio::time::timeout(Duration::from_secs(5), client.read(&mut [0; 8])).await.expect("conexão fechada").unwrap(), 0);
        }
        drop(connect().await);
        shutdown.send(true).unwrap();
        handle.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn pausa_tds_expirada_reabre_admissao_sem_reutilizar_sinal_antigo() {
        let connections = ClusterConnections::new();
        let (old, closed) = connections.admit().unwrap();
        assert!(tokio::time::timeout(Duration::from_millis(20), connections.pause()).await.is_err());
        assert!(*closed.borrow());
        let (new, open) = connections.admit().unwrap();
        assert!(!*open.borrow());
        drop((old, new));
        let pause = connections.pause().await.unwrap();
        assert!(*open.borrow());
        assert!(connections.admit().is_none());
        drop(pause);
        assert!(connections.admit().is_some());
    }
    #[test]
    fn raft_transacoes_valida_descritor_e_transaction_manager() {
        use cassql_tds::{encode_all_headers, encode_transaction_manager, AllHeaders, TransactionManagerRequest};

        let descriptor = 17u64.to_le_bytes();
        let mut request = TransactionManagerRequest {
            headers: AllHeaders { transaction_descriptor: descriptor, outstanding_request_count: 1, ..Default::default() },
            request_type: TmRequestType::SaveXact, isolation_level: None,
            name: Some("ponto".into()), flags: 0, chained_begin_isolation: None, chained_begin_name: None, payload: Vec::new(),
        };
        let wire = encode_transaction_manager(&request);
        assert_eq!(super::cluster_tm_sql(&wire, descriptor, false), Some(("SAVE TRANSACTION [ponto]".into(), false)));
        let mut chained = cassql_tds::encode_all_headers(descriptor, 1);
        chained.extend_from_slice(&[7, 0, 0, 1, 0, 0]);
        assert_eq!(super::cluster_tm_sql(&chained, descriptor, false), Some(("COMMIT TRANSACTION".into(), true)));
        assert!(super::cluster_tm_sql(&wire, [0; 8], false).is_none());
        request.headers.outstanding_request_count = 2;
        assert!(super::cluster_tm_sql(&encode_transaction_manager(&request), descriptor, false).is_none());
        request.headers.outstanding_request_count = 1;
        request.request_type = TmRequestType::PromoteXact;
        assert!(super::cluster_tm_sql(&encode_transaction_manager(&request), descriptor, false).is_none());
        let mut serializable = cassql_tds::encode_all_headers(descriptor, 1);
        serializable.extend_from_slice(&[5, 0, 4, 0]);
        assert!(super::cluster_tm_sql(&serializable, descriptor, false).is_none());
        assert_eq!(super::cluster_tm_sql(&serializable, descriptor, true), Some(("BEGIN TRANSACTION".into(), false)));
        assert!(!super::cluster_headers(&[], descriptor));
        assert!(super::cluster_headers(&encode_all_headers(descriptor, 1)[4..], descriptor));
    }

    #[tokio::test]
    async fn rpc_raft_preparados_e_reset_em_uma_conexao() {
        use cassql_tds::SpecialProcId::*;
        use cassql_tds::{encode_rpc_request, AllHeaders, RpcParam, RpcProc, RpcRequest, PARAM_STATUS_BY_REF};

        struct TestSql;
        impl ClusterSql for TestSql {
            fn batch<'a>(&'a self, _: &'a Arc<Uuid>, _: &'a mut SessionState, _: String, _: bool) -> ClusterBatch<'a> {
                unreachable!("teste de RPC")
            }

            fn rpc<'a>(&'a self, _: &'a Arc<Uuid>, session: &'a mut SessionState, rpc: ClusterRpc, read_only: bool) -> ClusterBatch<'a> {
                Box::pin(async move {
                    assert_eq!(session.login_name, "app");
                    self.prepare(&rpc.sql, &rpc.declarations, read_only)?;
                    let decls = cassql_exec::procedural::scalar_rpc_declarations(&rpc.declarations)?;
                    let mut session = SessionState::default();
                    cassql_exec::procedural::bind_scalar_rpc(&decls, &rpc.args, &mut session)?;
                    Ok(ExecResult::default())
                })
            }

            fn prepare(&self, _: &str, _: &str, _: bool) -> CasResult<()> { Ok(()) }

            fn open_database<'a>(&'a self, session: &'a mut SessionState, database: &'a str) -> super::ClusterReset<'a> {
                Box::pin(async move { session.current_db = database.to_owned(); Ok(()) })
            }
        }

        let int = |name: &str, value| RpcParam { name: name.into(), status_flags: 0, sql_type: SqlType::Int, value };
        let text = |name: &str, value: &str| RpcParam {
            name: name.into(), status_flags: 0, sql_type: SqlType::NVarChar { max: None }, value: SqlValue::String(value.into()),
        };
        let prepare = || vec![
            RpcParam { status_flags: PARAM_STATUS_BY_REF, ..int("@handle", SqlValue::Null) },
            text("@params", "@v int"), text("@stmt", "SELECT @v"),
        ];
        let execute = |handle| vec![int("", SqlValue::I32(handle)), int("@v", SqlValue::I32(7))];
        let decode = |proc, params| super::parse_cluster_rpc(&encode_rpc_request(&RpcRequest {
            headers: AllHeaders { outstanding_request_count: 1, ..Default::default() }, proc, option_flags: 0, params,
        }), [0; 8]);
        let cluster = ClusterTds { sql: Arc::new(TestSql), read_only: true };
        let connection = Arc::new(Uuid::new_v4());
        let mut state = ConnState::new(false);
        let mut session = SessionState { login_name: "app".into(), ..SessionState::new(70) };

        let rpc = decode(RpcProc::Named("sys.sp_prepare".into()), prepare()).unwrap();
        let first = super::execute_cluster_rpc(&cluster, &connection, &mut session, SpPrepare, rpc.params).await.unwrap();
        assert_eq!(first.output_params, vec![("@handle".into(), SqlValue::I32(1))]);
        let mut other = SessionState::new(71);
        assert!(matches!(super::execute_cluster_rpc(&cluster, &connection, &mut other, SpExecute, execute(1)).await,
            Err(CasError::Sql { number: 8179, .. })));
        let rpc = decode(RpcProc::Special(SpExecute), execute(1)).unwrap();
        assert!(super::execute_cluster_rpc(&cluster, &connection, &mut session, SpExecute, rpc.params).await.is_ok());

        let mut combined = prepare();
        combined.push(int("@v", SqlValue::I32(8)));
        let rpc = decode(RpcProc::Special(SpPrepExec), combined).unwrap();
        let second = super::execute_cluster_rpc(&cluster, &connection, &mut session, SpPrepExec, rpc.params).await.unwrap();
        assert_eq!(second.output_params, vec![("@handle".into(), SqlValue::I32(2))]);
        let mut sqlclient = prepare();
        sqlclient[0].value = SqlValue::I32(-1);
        sqlclient.push(int("@v", SqlValue::I32(8)));
        let wire = encode_rpc_request(&RpcRequest {
            headers: AllHeaders { outstanding_request_count: 1, ..Default::default() },
            proc: RpcProc::Special(SpPrepExec), option_flags: cassql_tds::RPC_OPT_NO_METADATA, params: sqlclient,
        });
        let rpc = super::parse_cluster_rpc(&wire, [0; 8]).unwrap();
        let third = super::execute_cluster_rpc(&cluster, &connection, &mut session, SpPrepExec, rpc.params).await.unwrap();
        assert_eq!(third.output_params, vec![("@handle".into(), SqlValue::I32(3))]);
        let mut extra = prepare();
        extra.push(int("@options", SqlValue::I32(1)));
        assert!(super::execute_cluster_rpc(&cluster, &connection, &mut session, SpPrepare, extra).await.is_err());
        let mut no_output = prepare();
        no_output[0].status_flags = 0;
        assert!(decode(RpcProc::Special(SpPrepare), no_output).is_err());
        let rpc = decode(RpcProc::Special(SpUnprepare), vec![int("", SqlValue::I32(2))]).unwrap();
        super::execute_cluster_rpc(&cluster, &connection, &mut session, SpUnprepare, rpc.params).await.unwrap();
        assert!(!session.prepared_stmts.contains_key(&2));

        session.variables.insert("@local".into(), SqlValue::I32(2));
        session.current_db = "tempdb".into();
        state.initial_db = "aplicacao".into();
        state.cluster = Some(cluster.clone());
        state.session = Some(session);
        super::reset_cluster_session(&mut state, ClusterResetMode::Rollback).await.unwrap();
        assert_eq!(state.reset_tokens, [super::encode_envchange_database("aplicacao", "tempdb"), super::ENVCHANGE_RESET_ACK.to_vec()].concat());
        let session = state.session.as_mut().unwrap();
        assert_eq!((session.session_id, session.login_name.as_str()), (70, "app"));
        assert_eq!(session.current_db, "aplicacao");
        assert!(session.variables.is_empty());
        assert!(matches!(super::execute_cluster_rpc(&cluster, &connection, session, SpExecute, execute(3)).await,
            Err(CasError::Sql { number: 8179, .. })));
        let third = super::execute_cluster_rpc(&cluster, &connection, session, SpPrepare, prepare()).await.unwrap();
        assert_eq!(third.output_params, vec![("@handle".into(), SqlValue::I32(4))]);

        session.current_txn = Some(cassql_core::TxnId(12));
        session.trancount = 1;
        state.txn_descriptor = 12u64.to_le_bytes();
        assert!(super::reset_cluster_session(&mut state, ClusterResetMode::Rollback).await.is_err());
        assert!(state.session.as_ref().unwrap().prepared_stmts.contains_key(&4));
        super::reset_cluster_session(&mut state, ClusterResetMode::PreserveTransaction).await.unwrap();
        let session = state.session.as_ref().unwrap();
        assert_eq!(session.current_txn, Some(cassql_core::TxnId(12)));
        assert_eq!(session.trancount, 1);
        assert_eq!(state.txn_descriptor, 12u64.to_le_bytes());
        assert!(session.prepared_stmts.is_empty());

        // O laço já teria enviado os avisos dos resets acima.
        state.reset_tokens.clear();
        let dir = TempDataDir::new("raft-ignore");
        let engine = Arc::new(Engine::open(dir.0.clone()).unwrap());
        let mut session = engine.new_session();
        session.current_txn = Some(cassql_core::TxnId(12));
        session.trancount = 1;
        state.authenticated = true;
        state.session = Some(session);
        let ctx = ConnectionContext::default();
        let (_shutdown_tx, mut shutdown_rx) = watch::channel(false);
        let (mut server, mut client) = tokio::io::duplex(4096);
        let mut pending = None;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let in_waitfor = std::sync::atomic::AtomicBool::new(false);
        let mut batch = lote("INSERT INTO r VALUES (1)");
        batch[..22].copy_from_slice(&encode_all_headers(state.txn_descriptor, 1));
        let (served, ()) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(
                run_packet_loop(&mut server, &engine, &ctx, &mut shutdown_rx, &mut state, &mut pending, (deadline, &in_waitfor)),
                async move {
                    let (batch_type, ignore) = (PacketType::SqlBatch, cassql_tds::STATUS_IGNORE);
                    enviar_dois_pacotes(&mut client, batch_type, 0, &batch, batch_type, ignore).await;
                    let reply = read_packet_async(&mut client).await.unwrap();
                    assert_eq!(reply.data, encode_done_with_status(DONE_ERROR | DONE_INXACT, 0, 0));

                    enviar_dois_pacotes(&mut client, batch_type, cassql_tds::STATUS_RESET_CONNECTION, &batch, batch_type, ignore).await;
                    let tokens = scan_tokens(&read_packet_async(&mut client).await.unwrap().data);
                    assert!(tokens.iter().any(|t| matches!(t, DecodedToken::Error { number: 40510, .. })), "{tokens:?}");
                }
            )
        }).await.unwrap();
        served.unwrap();
        assert_eq!(state.session.as_ref().unwrap().current_txn, Some(cassql_core::TxnId(12)));
    }

    #[test]
    fn contagem_calada_por_nocount_nao_aparece_depois_do_erro() {
        let encode = |res: &ExecResult, proc: Option<&str>| {
            let mut tokens = Vec::new();
            encode_exec_events(res, false, 0, proc, WireCaps::default(), &mut tokens);
            tokens
        };
        let done = ExecResult { rows_affected: 1, ..Default::default() };
        assert_eq!(encode(&done, None), encode_done_with_status(DONE_COUNT, 0, 1));
        let mut session = SessionState { nocount: true, partial_out: Some(done), ..Default::default() };
        let error = CasError::Sql { number: 40512, message: "transação encerrada".into() };
        let res = cassql_exec::finalize_error(&mut session, &error);
        assert!(session.partial_out.is_none());
        for (proc, last) in [(None, encode_done_with_status(DONE_ERROR, 0, 0)), (Some("p"), encode_doneinproc(DONE_ERROR | DONE_MORE, 0, 0))] {
            let tokens = encode(&res, proc);
            assert!(tokens.ends_with(&last), "{proc:?}: {:?}", scan_tokens(&tokens));
            assert!(!scan_tokens(&tokens).iter().any(|token| matches!(token, DecodedToken::Done { status, .. } if status & DONE_COUNT != 0)));
        }
    }

    #[test]
    fn aviso_de_fim_da_transacao_segue_o_desfecho_e_nao_a_ultima_mensagem() {
        let dir = TempDataDir::new("txn-desfecho");
        let engine = Engine::open(dir.0.clone()).unwrap();
        let mut state = ConnState::new(false);
        state.session = Some(engine.new_session());
        for (sql, committed) in [("ROLLBACK; SELECT 1", false), ("COMMIT; PRINT 'rollback'", true), ("COMMIT; SELECT 1/0", true),
            ("COMMIT; BEGIN TRANSACTION; ROLLBACK", true), ("ROLLBACK; BEGIN TRANSACTION; COMMIT", false), ("COMMIT", true), ("ROLLBACK", false)] {
            let session = state.session.as_mut().unwrap();
            engine.execute_in_session(session, "BEGIN TRANSACTION").unwrap();
            let before = session.current_txn;
            let result = engine.execute_in_session(session, sql);
            assert!(before.is_some() && session.current_txn.is_none(), "{sql}");
            state.txn_descriptor = [7; 8];
            let mut tokens = Vec::new();
            super::emit_txn_envchange_if_changed(&mut state, before, None, result.as_ref().map_or("rollback", |result| result.message.as_str()), &mut tokens);
            let expected = if committed { super::encode_envchange_commit_tran([7; 8]) } else { super::encode_envchange_rollback_tran([7; 8]) };
            assert_eq!(tokens, expected, "{sql}");
        }
        // Outra transação fica aberta: o cliente recebe o fim da antiga e o começo da nova. Aninhada, não muda nada.
        for (sql, committed) in [("COMMIT; BEGIN TRANSACTION", Some(true)), ("ROLLBACK; BEGIN TRANSACTION; SELECT 1/0", Some(false)),
            ("BEGIN TRANSACTION; COMMIT", None)] {
            let session = state.session.as_mut().unwrap();
            engine.execute_in_session(session, "BEGIN TRANSACTION").unwrap();
            let before = session.current_txn;
            let result = engine.execute_in_session(session, sql);
            let after = session.current_txn;
            assert!(before.is_some() && after.is_some(), "{sql}");
            state.txn_descriptor = [7; 8];
            let mut tokens = Vec::new();
            super::emit_txn_envchange_if_changed(&mut state, before, after, result.as_ref().map_or("rollback", |result| result.message.as_str()), &mut tokens);
            let new = after.unwrap().0.to_le_bytes();
            let end = committed.map(|committed| if committed { super::encode_envchange_commit_tran([7; 8]) } else { super::encode_envchange_rollback_tran([7; 8]) });
            assert_eq!(tokens, end.map_or_else(Vec::new, |end| [end, super::encode_envchange_begin_tran(new)].concat()), "{sql}");
            assert_eq!(state.txn_descriptor, if committed.is_some() { new } else { [7; 8] }, "{sql}");
            engine.execute_in_session(state.session.as_mut().unwrap(), "ROLLBACK").unwrap();
        }
    }

    #[tokio::test]
    async fn attention_no_cluster_e_sempre_confirmado_salvo_resultado_indeterminado() {
        /// O texto do lote escolhe o que sai depois do sinal de cancelamento; 0 é `Ok`.
        struct WaitSql;
        impl ClusterSql for WaitSql {
            fn batch<'a>(&'a self, _: &'a Arc<Uuid>, _: &'a mut SessionState, _: String, _: bool) -> ClusterBatch<'a> {
                unreachable!("todo lote é cancelável")
            }
            fn cancelable_batch(&self, _: &str) -> bool { true }
            fn batch_with_cancel<'a>(&'a self, _: &'a Arc<Uuid>, session: &'a mut SessionState, sql: String, _: bool,
                mut cancel: watch::Receiver<bool>) -> ClusterBatch<'a> {
                Box::pin(async move {
                    if sql == "seguinte" { return Ok(ExecResult::default()); }
                    if sql == "abre" {
                        (session.current_txn, session.cluster_txn_index) = (Some(cassql_core::TxnId(12)), Some(12));
                        return Ok(ExecResult::default());
                    }
                    cancel.wait_for(|cancelled| *cancelled).await.unwrap();
                    if sql == "confirma" {
                        (session.current_txn, session.cluster_txn_index) = (None, None);
                        return Ok(ExecResult::default());
                    }
                    match sql.parse().unwrap() {
                        -1 => Ok(ExecResult::default()),
                        number => Err(CasError::Sql { number, message: "teste".into() }),
                    }
                })
            }
            fn rpc<'a>(&'a self, _: &'a Arc<Uuid>, _: &'a mut SessionState, _: ClusterRpc, _: bool) -> ClusterBatch<'a> {
                unreachable!("teste de SQL Batch")
            }
            fn prepare(&self, _: &str, _: &str, _: bool) -> CasResult<()> { Ok(()) }
        }

        let dir = TempDataDir::new("raft-attention");
        let engine = Arc::new(Engine::open(dir.0.clone()).unwrap());
        let mut state = ConnState::new(false);
        state.cluster = Some(ClusterTds { sql: Arc::new(WaitSql), read_only: false });
        state.authenticated = true;
        state.session = Some(engine.new_session());
        let ctx = ConnectionContext::default();
        let (_shutdown_tx, mut shutdown_rx) = watch::channel(false);
        let (mut server, mut client) = tokio::io::duplex(4096);
        let mut pending = None;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let in_waitfor = std::sync::atomic::AtomicBool::new(false);
        let (_, ()) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(
                run_packet_loop(&mut server, &engine, &ctx, &mut shutdown_rx, &mut state, &mut pending, (deadline, &in_waitfor)),
                async move {
                    // Cancelado depois do COMMIT: o aviso é de transação confirmada, não desfeita.
                    let descriptor = 12u64.to_le_bytes();
                    cassql_tds::write_packet_async(&mut client, PacketType::SqlBatch as u8, &lote("abre")).await.unwrap();
                    read_packet_async(&mut client).await.unwrap();
                    let mut commit = lote("confirma");
                    commit[..22].copy_from_slice(&cassql_tds::encode_all_headers(descriptor, 1));
                    cassql_tds::write_packet_async(&mut client, PacketType::SqlBatch as u8, &commit).await.unwrap();
                    cassql_tds::write_packet_async(&mut client, PacketType::Attention as u8, &[]).await.unwrap();
                    let reply = read_packet_async(&mut client).await.unwrap();
                    assert_eq!(reply.data, [super::encode_envchange_commit_tran(descriptor), cassql_tds::encode_attention_ack()].concat());

                    for sql in ["-1", "0", "208", "40511"] {
                        cassql_tds::write_packet_async(&mut client, PacketType::SqlBatch as u8, &lote(sql)).await.unwrap();
                        cassql_tds::write_packet_async(&mut client, PacketType::Attention as u8, &[]).await.unwrap();
                        let reply = read_packet_async(&mut client).await.unwrap();
                        if sql == "40511" {
                            let tokens = scan_tokens(&reply.data);
                            assert!(tokens.iter().any(|t| matches!(t, DecodedToken::Error { number: 40511, .. })), "{tokens:?}");
                            break;
                        }
                        assert_eq!(reply.data, cassql_tds::encode_attention_ack(), "{sql}");
                        cassql_tds::write_packet_async(&mut client, PacketType::SqlBatch as u8, &lote("seguinte")).await.unwrap();
                        let reply = read_packet_async(&mut client).await.unwrap();
                        assert!(!scan_tokens(&reply.data).iter().any(|t| matches!(t, DecodedToken::Error { .. })));
                    }
                }
            )
        }).await.unwrap();
    }

    #[tokio::test]
    async fn encerramento_espera_o_comando_que_nao_aceita_cancelamento() {
        #[derive(Default)]
        struct SlowSql { started: tokio::sync::Notify, finish: tokio::sync::Notify }
        impl ClusterSql for SlowSql {
            fn batch<'a>(&'a self, _: &'a Arc<Uuid>, _: &'a mut SessionState, _: String, _: bool) -> ClusterBatch<'a> {
                Box::pin(async move {
                    self.started.notify_one();
                    self.finish.notified().await;
                    Ok(ExecResult::default())
                })
            }
            fn rpc<'a>(&'a self, _: &'a Arc<Uuid>, _: &'a mut SessionState, _: ClusterRpc, _: bool) -> ClusterBatch<'a> { unreachable!() }
            fn prepare(&self, _: &str, _: &str, _: bool) -> CasResult<()> { Ok(()) }
        }

        let dir = TempDataDir::new("raft-encerramento");
        let engine = Arc::new(Engine::open(dir.0.clone()).unwrap());
        let sql = Arc::new(SlowSql::default());
        let cluster = ClusterTds { sql: sql.clone(), read_only: false };
        let ctx = ConnectionContext { require_auth: false, ..Default::default() };
        let (shutdown, shutdown_rx) = watch::channel(false);
        let (mut server, mut client) = tokio::io::duplex(4096);
        let (served, ()) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(
                super::handle_connection_inner(&mut server, engine, ctx, shutdown_rx, None, true, (None, Some(cluster), false)),
                async move {
                    write_packet_async(&mut client, PacketType::SqlBatch as u8, &lote("ALTER AVAILABILITY GROUP ag FAILOVER")).await.unwrap();
                    sql.started.notified().await;
                    shutdown.send_replace(true);
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    sql.finish.notify_one();
                    let tokens = scan_tokens(&read_packet_async(&mut client).await.unwrap().data);
                    assert!(matches!(tokens.last(), Some(DecodedToken::Done { status, .. }) if status & DONE_ERROR == 0), "{tokens:?}");
                }
            )
        }).await.expect("o cliente ficou sem o resultado");
        served.unwrap();
    }

    #[tokio::test]
    async fn rpc_completo_no_cluster_leva_nome_saida_e_texto_grande() {
        use cassql_types::SqlValue;
        /// Guarda a chamada e devolve o que uma procedure devolveria.
        struct FullSql(std::sync::Mutex<Vec<super::ClusterCall>>);
        impl ClusterSql for FullSql {
            fn batch<'a>(&'a self, _: &'a Arc<Uuid>, _: &'a mut SessionState, _: String, _: bool) -> ClusterBatch<'a> { unreachable!() }
            fn rpc<'a>(&'a self, _: &'a Arc<Uuid>, _: &'a mut SessionState, _: ClusterRpc, _: bool) -> ClusterBatch<'a> { unreachable!("a rota antiga não roda") }
            fn prepare(&self, _: &str, _: &str, _: bool) -> CasResult<()> { Ok(()) }
            fn full_sql(&self) -> bool { true }
            fn call<'a>(&'a self, _: &'a Arc<Uuid>, _: &'a mut SessionState, call: super::ClusterCall) -> ClusterBatch<'a> {
                self.0.lock().unwrap().push(call);
                Box::pin(async { Ok(ExecResult { return_status: Some(9), output_params: vec![("@id".into(), SqlValue::I32(70))], ..Default::default() }) })
            }
        }

        let dir = TempDataDir::new("raft-rpc-completo");
        let engine = Arc::new(Engine::open(dir.0.clone()).unwrap());
        let sql = Arc::new(FullSql(Default::default()));
        let mut state = ConnState::new(false);
        state.cluster = Some(ClusterTds { sql: sql.clone(), read_only: false });
        state.authenticated = true;
        state.session = Some(engine.new_session());
        let ctx = ConnectionContext::default();
        let (_shutdown_tx, mut shutdown_rx) = watch::channel(false);
        let (mut server, mut client) = tokio::io::duplex(64 * 1024);
        let mut pending = None;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        let in_waitfor = std::sync::atomic::AtomicBool::new(false);
        let long = "x".repeat(900 * 1024);
        let request = encode_rpc_request(&RpcRequest {
            headers: AllHeaders { outstanding_request_count: 1, ..Default::default() }, proc: RpcProc::Named("dbo.grava".into()), option_flags: 0,
            params: vec![
                RpcParam { name: "@v".into(), status_flags: 0, sql_type: SqlType::NVarChar { max: None }, value: SqlValue::String(long.clone()) },
                RpcParam { name: "@id".into(), status_flags: PARAM_STATUS_BY_REF, sql_type: SqlType::Int, value: SqlValue::Null },
            ],
        });
        let mut two = request.clone();
        two.push(cassql_tds::rpc::RPC_BATCH_SEP_72);
        two.extend_from_slice(&[0xFF, 0xFF, 10, 0, 0, 0]);
        let (_, ()) = tokio::time::timeout(Duration::from_secs(20), async {
            tokio::join!(
                run_packet_loop(&mut server, &engine, &ctx, &mut shutdown_rx, &mut state, &mut pending, (deadline, &in_waitfor)),
                async move {
                    write_packet_async(&mut client, PacketType::Rpc as u8, &request).await.unwrap();
                    let tokens = scan_tokens(&read_packet_async(&mut client).await.unwrap().data);
                    assert!(tokens.iter().any(|t| matches!(t, DecodedToken::ReturnStatus(9))), "{tokens:?}");
                    assert!(tokens.iter().any(|t| matches!(t, DecodedToken::ReturnValue { ordinal: 1, name, int_val: Some(70) } if name == "@id")), "{tokens:?}");
                    // Duas chamadas na mesma mensagem: recusa, em vez de executar só a primeira.
                    write_packet_async(&mut client, PacketType::Rpc as u8, &two).await.unwrap();
                    let tokens = scan_tokens(&read_packet_async(&mut client).await.unwrap().data);
                    assert!(tokens.iter().any(|t| matches!(t, DecodedToken::Error { .. })), "{tokens:?}");
                }
            )
        }).await.unwrap();
        let calls = sql.0.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].name, "dbo.grava");
        assert_eq!(calls[0].params, [(Some("@v".into()), SqlValue::String(long), false), (Some("@id".into()), SqlValue::Null, true)]);
        assert_eq!(calls[0].types, [SqlType::NVarChar { max: None }, SqlType::Int]);
    }

    #[test]
    fn rpc_raft_decodifica_entrada_tipificada_e_exige_um_unico_pedido() {
        use cassql_tds::{encode_rpc_request, AllHeaders, RpcParam, RpcProc, RpcRequest, SpecialProcId};
        use cassql_types::{SqlType, SqlValue};

        let text = |value: &str| RpcParam {
            name: String::new(), status_flags: 0, sql_type: SqlType::NVarChar { max: None },
            value: SqlValue::String(value.into()),
        };
        let mut request = RpcRequest {
            headers: AllHeaders { outstanding_request_count: 1, ..Default::default() },
            proc: RpcProc::Special(SpecialProcId::SpExecuteSql), option_flags: 0,
            params: vec![text("SELECT @v"), text("@v int"), RpcParam {
                name: "@v".into(), status_flags: 0, sql_type: SqlType::Int, value: SqlValue::I32(7),
            }],
        };
        let decoded = super::parse_cluster_rpc(&encode_rpc_request(&request), [0; 8]).unwrap();
        assert_eq!(decoded.params[2], request.params[2]);
        request.headers.outstanding_request_count = 2;
        assert!(super::parse_cluster_rpc(&encode_rpc_request(&request), [0; 8]).is_err());
        request.headers.outstanding_request_count = 1;
        request.params[2].status_flags = 1;
        assert!(super::parse_cluster_rpc(&encode_rpc_request(&request), [0; 8]).is_err());
        request.params[2].status_flags = 0;
        let mut bytes = encode_rpc_request(&request);
        bytes.push(cassql_tds::rpc::RPC_BATCH_SEP_72);
        assert!(super::parse_cluster_rpc(&bytes, [0; 8]).is_err());
    }

    #[tokio::test]
    async fn cluster_limita_remontagem_sem_reduzir_sql_ascii() {
        let mut payload = cassql_tds::encode_all_headers([0; 8], 1);
        let headers_len = super::CLUSTER_MAX_ALL_HEADERS;
        let extra_len = headers_len - payload.len();
        payload[..4].copy_from_slice(&(headers_len as u32).to_le_bytes());
        payload.extend_from_slice(&(extra_len as u32).to_le_bytes());
        payload.extend_from_slice(&cassql_tds::HEADER_TRACE_ACTIVITY.to_le_bytes());
        payload.resize(headers_len, 0);
        payload.extend(" ".repeat(super::CLUSTER_MAX_SQL_BYTES).encode_utf16().flat_map(u16::to_le_bytes));
        assert_eq!(cassql_tds::parse_sql_batch_full(&payload).unwrap().sql.len(), super::CLUSTER_MAX_SQL_BYTES);
        for (size, cluster, accepted) in [
            (payload.len(), true, true),
            (2 * super::CLUSTER_MAX_ASSEMBLY_SQL_BYTES + super::CLUSTER_MAX_ALL_HEADERS + 1, true, false),
            (super::CLUSTER_MAX_MESSAGE + 1, false, true),
        ] {
            payload.resize(size, 0);
            let (mut writer, mut reader) = tokio::io::duplex(size + size / 256 + 1024);
            cassql_tds::write_packet_async(&mut writer, cassql_tds::PacketType::SqlBatch as u8, &payload).await.unwrap();
            let result = super::read_authenticated_packet(&mut reader, cluster).await;
            if accepted {
                assert_eq!(result.unwrap().data, payload);
            } else {
                assert!(matches!(result, Err(cassql_core::CasError::Protocol(message)) if message.contains("exceeds limit")));
            }
        }
        payload.resize(super::CLUSTER_MAX_MESSAGE + 1, 0);
        let (mut writer, mut reader) = tokio::io::duplex(2 * payload.len());
        cassql_tds::write_packet_async(&mut writer, cassql_tds::PacketType::Rpc as u8, &payload).await.unwrap();
        assert!(matches!(super::read_authenticated_packet(&mut reader, true).await,
            Err(cassql_core::CasError::Protocol(message)) if message.contains("exceeds limit")));
    }

    use super::*;
    use cassql_core::IsolationLevel;
    use cassql_tds::{
        encode_all_headers, encode_login7, encode_rpc_request, encode_transaction_manager,
        write_packet_async, AllHeaders, Login7Request, RpcParam, RpcProc, RpcRequest,
        SpecialProcId, TransactionManagerRequest, ENVCHANGE_BEGIN_TRAN, ENVCHANGE_COMMIT_TRAN,
        ENVCHANGE_DATABASE, ENVCHANGE_PACKET_SIZE, ENVCHANGE_ROLLBACK_TRAN,
        ENVCHANGE_SQL_COLLATION, PARAM_STATUS_BY_REF, TOKEN_COLMETADATA, TOKEN_DONE,
        TOKEN_DONEINPROC, TOKEN_DONEPROC, TOKEN_ENVCHANGE, TOKEN_ERROR, TOKEN_LOGINACK,
        TOKEN_RETURNSTATUS, TOKEN_RETURNVALUE, TOKEN_ROW, TYPE_INTN, TYPE_NVARCHAR,
    };
    use cassql_types::SqlType;
    use uuid::Uuid;

    struct TempDataDir(PathBuf);

    impl TempDataDir {
        fn new(tag: &str) -> Self {
            let p = std::env::temp_dir().join(format!("cassql_net_{}_{}", tag, Uuid::new_v4()));
            std::fs::create_dir_all(&p).unwrap();
            Self(p)
        }
    }

    impl Drop for TempDataDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// O próximo dono da conexão do pool não herda o SET LOCK_TIMEOUT do anterior.
    #[test]
    fn reset_do_pool_limpa_o_lock_timeout() {
        let dir = TempDataDir::new("reset-lock-timeout");
        let engine = Engine::open(dir.0.clone()).unwrap();
        for skip_tran in [false, true] {
            let mut session = engine.new_session();
            let mut shown = |sql: &str| engine.execute_in_session_strict(&mut session, sql).unwrap().rows;
            assert_eq!(shown("SET LOCK_TIMEOUT 0; SELECT @@LOCK_TIMEOUT"), [["0"]]);
            engine.reset_session(&mut session, skip_tran, "master").unwrap();
            assert_eq!(session.lock_timeout, -1, "skip_tran {skip_tran}");
        }
    }

    /// O reset do pool solta a trava de sessão e acorda quem espera. A de transação só sai sem o bit de pular a transação.
    #[test]
    fn reset_do_pool_solta_applock_de_sessao() {
        let dir = TempDataDir::new("reset-applock");
        let engine = Arc::new(Engine::open(dir.0.clone()).unwrap());
        // O cancelamento é por spid no processo inteiro: longe dos spids que os testes em paralelo usam.
        let _ocupados: Vec<_> = (0..2000).map(|_| engine.new_session()).collect();
        let codigo = |engine: &Engine, recurso: &str| {
            let sql = format!("DECLARE @r int; EXEC @r = sp_getapplock '{recurso}', 'Exclusive', 'Session', 0; SELECT @r");
            let mut s = engine.new_session();
            let n = engine.execute_in_session_strict(&mut s, &sql).unwrap().typed_rows[0][0].to_i64().unwrap();
            engine.close_session(&mut s);
            n
        };
        for skip_tran in [false, true] {
            let mut session = engine.new_session();
            engine.execute_in_session_strict(&mut session, "EXEC sp_getapplock 'pool', 'Exclusive', 'Session'").unwrap();
            engine.reset_session(&mut session, skip_tran, "master").unwrap();
            assert_eq!(codigo(&engine, "pool"), 0, "skip_tran {skip_tran}: a trava de sessão sobreviveu ao reset");
            engine.close_session(&mut session);
        }

        let mut session = engine.new_session();
        engine.execute_in_session_strict(&mut session, "EXEC sp_getapplock 'espera', 'Exclusive', 'Session'").unwrap();
        let espera = {
            let engine = engine.clone();
            std::thread::spawn(move || {
                let mut s = engine.new_session();
                let inicio = std::time::Instant::now();
                let codigo = engine.execute_in_session_strict(&mut s,
                    "DECLARE @r int; EXEC @r = sp_getapplock 'espera', 'Exclusive', 'Session', 30000; SELECT @r")
                    .unwrap().typed_rows[0][0].to_i64().unwrap();
                engine.close_session(&mut s);
                (codigo, inicio.elapsed())
            })
        };
        let na_fila = || engine.execute_in_session_strict(&mut SessionState::default(),
            "SELECT request_status FROM sys.dm_tran_locks WHERE request_status <> 'GRANT'").unwrap().typed_rows.len();
        let limite = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while na_fila() == 0 {
            assert!(!espera.is_finished() && std::time::Instant::now() < limite, "ninguém entrou na fila");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        engine.reset_session(&mut session, true, "master").unwrap();
        let (devolvido, durou) = espera.join().unwrap();
        assert_eq!(devolvido, 1);
        assert!(durou.as_secs() < 3, "o reset não acordou quem esperava: {durou:?}");

        let mut session = engine.new_session();
        engine.execute_in_session_strict(&mut session,
            "EXEC sp_getapplock 'junto', 'Exclusive', 'Session'; BEGIN TRAN; EXEC sp_getapplock 'tran', 'Exclusive', 'Transaction'").unwrap();
        engine.reset_session(&mut session, true, "master").unwrap();
        assert_eq!(codigo(&engine, "junto"), 0, "com transação mantida, a trava de sessão tem de sair");
        let sql = "DECLARE @r int; EXEC @r = sp_getapplock 'tran', 'Exclusive', 'Transaction', 0; SELECT @r";
        let mut outra = engine.new_session();
        let bloqueada = engine.execute_in_session_strict(&mut outra, sql).unwrap().typed_rows[0][0].to_i64().unwrap();
        engine.close_session(&mut outra);
        assert_eq!(bloqueada, -1, "skip_tran soltou a trava da transação");
        engine.reset_session(&mut session, false, "master").unwrap();
        let mut outra = engine.new_session();
        let livre = engine.execute_in_session_strict(&mut outra, sql).unwrap().typed_rows[0][0].to_i64().unwrap();
        engine.close_session(&mut outra);
        assert_eq!(livre, 0, "sem skip_tran a trava da transação tinha de sair no ROLLBACK");
    }

    /// Pedido de uma mensagem só, com os bits de status dados além do EOM.
    async fn pedir(stream: &mut TcpStream, ptype: PacketType, status: u8, data: &[u8]) -> Vec<DecodedToken> {
        use tokio::io::AsyncWriteExt;
        let mut wire = vec![ptype as u8, STATUS_EOM | status];
        wire.extend_from_slice(&((data.len() + 8) as u16).to_be_bytes());
        wire.extend_from_slice(&[0, 0, 1, 0]);
        wire.extend_from_slice(data);
        stream.write_all(&wire).await.unwrap();
        scan_tokens(&read_packet_async(stream).await.unwrap().data)
    }

    async fn enviar_dois_pacotes(
        stream: &mut (impl AsyncWrite + Unpin),
        primeiro_tipo: PacketType,
        primeiro_status: u8,
        data: &[u8],
        ultimo_tipo: PacketType,
        ultimo_status: u8,
    ) {
        use tokio::io::AsyncWriteExt;

        let mut wire = cassql_tds::PacketHeader {
            ptype: primeiro_tipo as u8, status: primeiro_status,
            length: u16::try_from(PACKET_HEADER_SIZE + data.len()).unwrap(),
            spid: 0, packet_id: 1, window: 0,
        }.encode().to_vec();
        wire.extend_from_slice(data);
        wire.extend_from_slice(&cassql_tds::PacketHeader {
            ptype: ultimo_tipo as u8, status: STATUS_EOM | ultimo_status,
            length: PACKET_HEADER_SIZE as u16, spid: 0, packet_id: 2, window: 0,
        }.encode());
        stream.write_all(&wire).await.unwrap();
    }

    fn lote(sql: &str) -> Vec<u8> {
        let mut data = encode_all_headers([0u8; 8], 1);
        data.extend(sql.encode_utf16().flat_map(u16::to_le_bytes));
        data
    }

    fn pedido_tm(request_type: TmRequestType) -> Vec<u8> {
        encode_transaction_manager(&TransactionManagerRequest {
            headers: AllHeaders { transaction_descriptor: [0u8; 8], outstanding_request_count: 1, total_length: 22 },
            request_type,
            isolation_level: None,
            name: None,
            flags: 0,
            chained_begin_isolation: None,
            chained_begin_name: None,
            payload: Vec::new(),
        })
    }

    fn avisos(tokens: &[DecodedToken]) -> Vec<u8> {
        tokens.iter().filter_map(|t| match t { DecodedToken::EnvChange { env_type, .. } => Some(*env_type), _ => None }).collect()
    }

    fn sem_erro(tokens: &[DecodedToken]) -> bool {
        !tokens.iter().any(|t| matches!(t, DecodedToken::Error { .. }))
    }

    /// Conexão com transação aberta (linha 1), trava de sessão e tabela temporária.
    async fn conexao_usada(addr: SocketAddr) -> TcpStream {
        let mut stream = TcpStream::connect(addr).await.unwrap();
        let _ = do_prelogin(&mut stream).await;
        let _ = do_login7(&mut stream, "sa", "PoolPass!123", "master").await;
        for sql in ["CREATE TABLE r (id INT PRIMARY KEY)", "CREATE TABLE #t (id INT)",
            "EXEC sp_getapplock 'pool', 'Exclusive', 'Session'", "BEGIN TRANSACTION; INSERT INTO r VALUES (1)"] {
            assert!(sem_erro(&scan_tokens(&send_sql_batch(&mut stream, sql).await.data)), "{sql}");
        }
        stream
    }

    fn trava_livre(engine: &Engine) -> bool {
        let mut s = engine.new_session();
        let codigo = engine.execute_in_session_strict(&mut s,
            "DECLARE @r int; EXEC @r = sp_getapplock 'pool', 'Exclusive', 'Session', 0; SELECT @r").unwrap().typed_rows[0][0].to_i64().unwrap();
        engine.close_session(&mut s);
        codigo == 0
    }

    fn linhas(engine: &Engine) -> Vec<SqlValue> {
        let mut s = engine.new_session();
        let res = engine.execute_in_session(&mut s, "SELECT id FROM r ORDER BY id").unwrap();
        engine.close_session(&mut s);
        res.result_sets[0].rows.iter().map(|r| r[0].clone()).collect()
    }

    #[tokio::test]
    async fn lote_cancelado_no_envio_nao_executa() {
        let senha = cassql_auth::AuthManager::generate_random_sa_password();
        let (_dir, engine, addr, shutdown_tx, handle) = spawn_test_server("lote-ignore", &senha).await;
        let mut sem_login = TcpStream::connect(addr).await.unwrap();
        do_prelogin(&mut sem_login).await;
        let batch = PacketType::SqlBatch;
        enviar_dois_pacotes(&mut sem_login, batch, 0, &lote("SELECT 1"), batch, cassql_tds::STATUS_IGNORE).await;
        let tokens = scan_tokens(&read_packet_async(&mut sem_login).await.unwrap().data);
        assert!(tokens.iter().any(|t| matches!(t, DecodedToken::Error { number: 18456, .. })), "{tokens:?}");

        let mut stream = TcpStream::connect(addr).await.unwrap();
        do_prelogin(&mut stream).await;
        do_login7(&mut stream, "sa", &senha, "master").await;
        let setup = send_sql_batch(&mut stream, "CREATE TABLE r (id INT PRIMARY KEY)").await;
        assert!(sem_erro(&scan_tokens(&setup.data)));
        let insert = "INSERT INTO r VALUES (1); ";
        let rpc = encode_rpc_request(&RpcRequest {
            headers: AllHeaders { outstanding_request_count: 1, ..Default::default() },
            proc: RpcProc::Special(SpecialProcId::SpExecuteSql),
            option_flags: 0,
            params: vec![RpcParam {
                name: String::new(), status_flags: 0, sql_type: SqlType::NVarChar { max: Some(4000) },
                value: SqlValue::String(insert.into()),
            }],
        });
        for (ptype, data) in [(PacketType::SqlBatch, lote(insert)), (PacketType::Rpc, rpc)] {
            enviar_dois_pacotes(&mut stream, ptype, 0, &data, ptype, cassql_tds::STATUS_IGNORE).await;
            let reply = read_packet_async(&mut stream).await.unwrap();
            assert_eq!(reply.data, encode_done_with_status(DONE_ERROR, 0, 0), "{ptype:?}: {:?}", scan_tokens(&reply.data));
            assert!(linhas(&engine).is_empty(), "{ptype:?}");
        }
        let tm = PacketType::TransactionManager;
        let begin = pedir(&mut stream, tm, 0, &pedido_tm(TmRequestType::BeginXact)).await;
        assert_eq!(avisos(&begin), [ENVCHANGE_BEGIN_TRAN]);
        let commit = pedido_tm(TmRequestType::CommitXact);
        enviar_dois_pacotes(&mut stream, tm, 0, &commit, tm, cassql_tds::STATUS_IGNORE).await;
        let reply = read_packet_async(&mut stream).await.unwrap();
        assert_eq!(reply.data, encode_done_with_status(DONE_ERROR | DONE_INXACT, 0, 0));
        let done = pedir(&mut stream, tm, 0, &commit).await;
        assert!(sem_erro(&done) && avisos(&done) == [ENVCHANGE_COMMIT_TRAN], "{done:?}");
        drop(stream);
        shutdown_tx.send(true).unwrap();
        handle.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn lote_cancelado_no_envio_ainda_faz_o_reset() {
        let (_dir, engine, addr, shutdown_tx, handle) = spawn_test_server("reset-ignore", "PoolPass!123").await;
        let mut stream = conexao_usada(addr).await;
        assert!(!trava_livre(&engine));
        let batch = PacketType::SqlBatch;
        enviar_dois_pacotes(&mut stream, batch, cassql_tds::STATUS_RESET_CONNECTION,
            &lote("INSERT INTO r VALUES (2); "), batch, cassql_tds::STATUS_IGNORE).await;
        let reply = read_packet_async(&mut stream).await.unwrap();
        let tokens = scan_tokens(&reply.data);
        assert_eq!(avisos(&tokens), [ENVCHANGE_ROLLBACK_TRAN, 18]);
        let done = encode_done_with_status(DONE_ERROR, 0, 0);
        assert!(reply.data.ends_with(&done) && sem_erro(&tokens), "{tokens:?}");
        assert!(trava_livre(&engine));
        assert!(linhas(&engine).is_empty());
        let next = send_sql_batch(&mut stream, "SELECT 1").await;
        let tokens = scan_tokens(&next.data);
        assert!(sem_erro(&tokens) && avisos(&tokens).is_empty(), "{tokens:?}");
        drop(stream);
        shutdown_tx.send(true).unwrap();
        handle.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn tipo_de_pacote_que_muda_no_meio_fecha_a_conexao() {
        let senha = cassql_auth::AuthManager::generate_random_sa_password();
        let (_dir, engine, addr, shutdown_tx, handle) = spawn_test_server("tipo-pacote", &senha).await;
        let mut stream = TcpStream::connect(addr).await.unwrap();
        do_prelogin(&mut stream).await;
        do_login7(&mut stream, "sa", &senha, "master").await;
        let setup = send_sql_batch(&mut stream, "CREATE TABLE r (id INT PRIMARY KEY)").await;
        assert!(sem_erro(&scan_tokens(&setup.data)));
        enviar_dois_pacotes(&mut stream, PacketType::SqlBatch, 0,
            &lote("INSERT INTO r VALUES (1); "), PacketType::Attention, 0).await;
        let reply = tokio::time::timeout(Duration::from_secs(5), read_packet_async(&mut stream)).await.unwrap();
        assert!(reply.is_err(), "{reply:?}");
        assert!(linhas(&engine).is_empty());
        shutdown_tx.send(true).unwrap();
        handle.await.unwrap().unwrap();
    }

    async fn temporaria_sumiu(stream: &mut TcpStream) -> bool {
        !sem_erro(&scan_tokens(&send_sql_batch(stream, "SELECT * FROM #t").await.data))
    }

    #[tokio::test]
    async fn reset_do_pool_volta_ao_estado_do_logon() {
        let senha = cassql_auth::AuthManager::generate_random_sa_password();
        let (_dir, engine, addr, shutdown_tx, handle) = spawn_test_server("reset-estado", &senha).await;
        // As chaves abertas são por spid no processo inteiro: longe dos spids que os testes em paralelo usam.
        let _ocupados: Vec<_> = (0..3000).map(|_| engine.new_session()).collect();
        let mut setup = engine.new_session();
        let chave = cassql_auth::AuthManager::generate_random_sa_password();
        for sql in ["CREATE DATABASE InicioPool", "CREATE DATABASE OutroPool", "USE OutroPool",
            "CREATE TABLE numerada (id INT IDENTITY PRIMARY KEY, v INT)"] {
            engine.execute_in_session_strict(&mut setup, sql).unwrap();
        }
        let senha_chave = chave.replace('\'', "''");
        engine.execute_in_session_strict(&mut setup, &format!(
            "CREATE MASTER KEY ENCRYPTION BY PASSWORD = '{senha_chave}'; \
            CREATE SYMMETRIC KEY k WITH ALGORITHM = AES_256 ENCRYPTION BY PASSWORD = '{senha_chave}'",
        )).unwrap();
        engine.close_session(&mut setup);

        let batch = PacketType::SqlBatch;
        let estado = "SELECT DB_NAME(), @@DATEFIRST, CONVERT(date, '01/02/2026'), \
            CURSOR_STATUS('global','cur_pool'), SCOPE_IDENTITY(), @@IDENTITY; DBCC USEROPTIONS";
        for bit in [cassql_tds::STATUS_RESET_CONNECTION, cassql_tds::STATUS_RESET_CONNECTION_SKIP_TRAN] {
            let mut stream = TcpStream::connect(addr).await.unwrap();
            do_prelogin(&mut stream).await;
            let login = do_login7(&mut stream, "sa", &senha, "iniciopool").await;
            assert!(scan_tokens(&login.data).iter().any(|t| matches!(t, DecodedToken::LoginAck)));
            let baseline = send_sql_batch(&mut stream, estado).await.data;
            assert!(sem_erro(&scan_tokens(&baseline)));
            let sujar = format!("USE OutroPool; INSERT INTO numerada (v) VALUES (1); \
                OPEN SYMMETRIC KEY k DECRYPTION BY PASSWORD = '{senha_chave}'; \
                DECLARE cur_pool CURSOR GLOBAL FOR SELECT id FROM numerada; OPEN cur_pool; \
                SET LANGUAGE british; SET DATEFORMAT dmy; SET DATEFIRST 2; SET NOCOUNT ON; \
                SET XACT_ABORT ON; SET ROWCOUNT 1; SET TEXTSIZE 8192; SET LOCK_TIMEOUT 5");
            for sql in [&sujar, "CREATE PROCEDURE #p AS SELECT 42",
                "DECLARE @h int; EXEC sp_prepare @h OUTPUT, NULL, N'SELECT 42'; IF @h <> 1 THROW 50000, 'handle inicial inválido', 1",
                "IF ENCRYPTBYKEY(KEY_GUID('k'), 'x') IS NULL THROW 50000, 'chave não abriu', 1; SET IMPLICIT_TRANSACTIONS ON"] {
                let response = send_sql_batch(&mut stream, sql).await;
                assert!(sem_erro(&scan_tokens(&response.data)), "falha ao preparar estado do pool");
            }
            let reset = pedir(&mut stream, batch, bit, &lote("SELECT 1")).await;
            assert!(sem_erro(&reset) && avisos(&reset).contains(&18), "{reset:?}");
            let current = send_sql_batch(&mut stream, estado).await.data;
            assert_eq!(current, baseline, "banco, identidade, cursor, data ou opções mudaram; bit {bit:#x}");
            let check = send_sql_batch(&mut stream, "USE OutroPool; IF ENCRYPTBYKEY(KEY_GUID('k'), 'x') IS NOT NULL THROW 50000, 'chave sobreviveu', 1").await;
            assert!(sem_erro(&scan_tokens(&check.data)));
            for (sql, numero) in [("EXEC #p", 2812), ("EXEC sp_execute 1", 8179)] {
                let response = send_sql_batch(&mut stream, sql).await;
                assert!(scan_tokens(&response.data).iter().any(|t| matches!(t, DecodedToken::Error { number, .. } if *number == numero)), "{sql}");
            }
            let prepared = send_sql_batch(&mut stream,
                "DECLARE @h int; EXEC sp_prepare @h OUTPUT, NULL, N'SELECT 43'; IF @h <> 2 THROW 50000, 'handle foi reutilizado', 1").await;
            assert!(sem_erro(&scan_tokens(&prepared.data)));
        }
        shutdown_tx.send(true).unwrap();
        handle.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn reset_do_pool_mantem_isolamento_e_transacao() {
        let (_dir, engine, addr, shutdown_tx, handle) = spawn_test_server("reset-isolamento", "PoolPass!123").await;
        let mut stream = conexao_usada(addr).await;
        let estado = "DBCC USEROPTIONS; SELECT @@TRANCOUNT";
        let isol = send_sql_batch(&mut stream, "SET TRANSACTION ISOLATION LEVEL SERIALIZABLE").await;
        assert!(sem_erro(&scan_tokens(&isol.data)));
        let baseline = send_sql_batch(&mut stream, estado).await;
        let sujo = send_sql_batch(&mut stream, "SET XACT_ABORT ON; SET NOCOUNT ON; SET DATEFIRST 1").await;
        assert!(sem_erro(&scan_tokens(&sujo.data)));
        let reset = pedir(&mut stream, PacketType::SqlBatch, cassql_tds::STATUS_RESET_CONNECTION_SKIP_TRAN, &lote("SELECT 1")).await;
        assert!(sem_erro(&reset) && avisos(&reset) == [18]);
        let atual = send_sql_batch(&mut stream, estado).await;
        assert_eq!(atual.data, baseline.data, "opções ou transação não voltaram ao estado esperado");
        let done = pedir(&mut stream, PacketType::TransactionManager, 0, &pedido_tm(TmRequestType::CommitXact)).await;
        assert!(sem_erro(&done) && avisos(&done) == [ENVCHANGE_COMMIT_TRAN], "{done:?}");
        assert_eq!(linhas(&engine), [SqlValue::I32(1)]);
        shutdown_tx.send(true).unwrap();
        handle.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn reset_do_pool_com_execute_as_fecha_a_conexao() {
        let (_dir, engine, addr, shutdown_tx, handle) = spawn_test_server("reset-execute-as", "PoolPass!123").await;
        let mut stream = conexao_usada(addr).await;
        let setup = send_sql_batch(&mut stream, "EXECUTE AS USER = 'dbo'").await;
        assert!(sem_erro(&scan_tokens(&setup.data)));
        let tokens = pedir(&mut stream, PacketType::SqlBatch, cassql_tds::STATUS_RESET_CONNECTION,
            &lote("INSERT INTO r VALUES (2)")).await;
        assert!(matches!(tokens.first(), Some(DecodedToken::Error { number: 18059, .. })), "{tokens:?}");
        assert!(avisos(&tokens).is_empty());
        assert!(read_packet_async(&mut stream).await.is_err());
        assert!(linhas(&engine).is_empty());
        shutdown_tx.send(true).unwrap();
        handle.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn reset_do_pool_com_banco_apagado_fecha_a_conexao() {
        let senha = cassql_auth::AuthManager::generate_random_sa_password();
        let (_dir, engine, addr, shutdown_tx, handle) = spawn_test_server("reset-banco-apagado", &senha).await;
        let mut admin = engine.new_session();
        engine.execute_in_session_strict(&mut admin, "CREATE DATABASE InicioPool").unwrap();
        let mut stream = TcpStream::connect(addr).await.unwrap();
        do_prelogin(&mut stream).await;
        let login = do_login7(&mut stream, "sa", &senha, "InicioPool").await;
        assert!(scan_tokens(&login.data).iter().any(|t| matches!(t, DecodedToken::LoginAck)));
        let mudou = send_sql_batch(&mut stream, "USE master; CREATE TABLE r (id INT PRIMARY KEY)").await;
        assert!(sem_erro(&scan_tokens(&mudou.data)));
        engine.execute_in_session_strict(&mut admin, "DROP DATABASE InicioPool").unwrap();
        let tokens = pedir(&mut stream, PacketType::SqlBatch, cassql_tds::STATUS_RESET_CONNECTION,
            &lote("INSERT INTO r VALUES (2)")).await;
        assert!(!sem_erro(&tokens) && avisos(&tokens).is_empty(), "{tokens:?}");
        assert!(read_packet_async(&mut stream).await.is_err());
        assert!(linhas(&engine).is_empty());
        engine.close_session(&mut admin);
        shutdown_tx.send(true).unwrap();
        handle.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn reset_do_pool_pelo_tds_skip_tran_em_lote_e_rpc() {
        let texto = |sql: &str| RpcParam {
            name: String::new(), status_flags: 0, sql_type: SqlType::NVarChar { max: Some(4000) }, value: SqlValue::String(sql.into()),
        };
        let rpc = encode_rpc_request(&RpcRequest {
            headers: AllHeaders { transaction_descriptor: [0u8; 8], outstanding_request_count: 1, total_length: 22 },
            proc: RpcProc::Special(SpecialProcId::SpExecuteSql),
            option_flags: 0,
            params: vec![texto("SELECT 1")],
        });
        for (ptype, data) in [(PacketType::SqlBatch, lote("SELECT 1")), (PacketType::Rpc, rpc)] {
            let (_dir, engine, addr, shutdown_tx, handle) = spawn_test_server("pool-skip", "PoolPass!123").await;
            let mut stream = conexao_usada(addr).await;
            let tokens = pedir(&mut stream, ptype, cassql_tds::STATUS_RESET_CONNECTION_SKIP_TRAN, &data).await;
            assert!(sem_erro(&tokens), "{tokens:?}");
            assert!(trava_livre(&engine), "a trava de sessão sobreviveu: {tokens:?}");
            assert!(temporaria_sumiu(&mut stream).await, "a tabela temporária sobreviveu");
            assert_eq!(avisos(&tokens), [18], "só o aviso de reset");
            let fim = scan_tokens(&send_sql_batch(&mut stream, "INSERT INTO r VALUES (2); COMMIT").await.data);
            assert!(sem_erro(&fim) && avisos(&fim) == [ENVCHANGE_COMMIT_TRAN], "{fim:?}");
            assert_eq!(linhas(&engine), [SqlValue::I32(1), SqlValue::I32(2)]);
            let _ = shutdown_tx.send(true);
            handle.await.unwrap().unwrap();
        }
    }

    #[tokio::test]
    async fn reset_do_pool_pelo_tds_no_begin_transaction() {
        let (_dir, engine, addr, shutdown_tx, handle) = spawn_test_server("pool-begin", "PoolPass!123").await;
        let mut stream = conexao_usada(addr).await;
        let tokens = pedir(&mut stream, PacketType::TransactionManager, cassql_tds::STATUS_RESET_CONNECTION,
            &pedido_tm(TmRequestType::BeginXact)).await;
        assert!(sem_erro(&tokens), "{tokens:?}");
        assert!(trava_livre(&engine), "a trava de sessão sobreviveu: {tokens:?}");
        assert!(temporaria_sumiu(&mut stream).await, "a tabela temporária sobreviveu");
        assert_eq!(avisos(&tokens), [ENVCHANGE_ROLLBACK_TRAN, 18, ENVCHANGE_BEGIN_TRAN]);
        assert!(sem_erro(&scan_tokens(&send_sql_batch(&mut stream, "INSERT INTO r VALUES (2)").await.data)));
        let fim = pedir(&mut stream, PacketType::TransactionManager, 0, &pedido_tm(TmRequestType::CommitXact)).await;
        assert!(sem_erro(&fim) && avisos(&fim) == [ENVCHANGE_COMMIT_TRAN], "{fim:?}");
        assert_eq!(linhas(&engine), [SqlValue::I32(2)], "a transação anterior tinha de ser desfeita e a nova valer");
        let _ = shutdown_tx.send(true);
        handle.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn reset_do_pool_pelo_tds_skip_tran_no_transaction_manager() {
        let (_dir, engine, addr, shutdown_tx, handle) = spawn_test_server("pool-tm-skip", "PoolPass!123").await;
        let mut stream = conexao_usada(addr).await;
        let tokens = pedir(&mut stream, PacketType::TransactionManager, cassql_tds::STATUS_RESET_CONNECTION_SKIP_TRAN,
            &pedido_tm(TmRequestType::CommitXact)).await;
        assert!(sem_erro(&tokens), "{tokens:?}");
        assert!(trava_livre(&engine), "a trava de sessão sobreviveu: {tokens:?}");
        assert!(temporaria_sumiu(&mut stream).await, "a tabela temporária sobreviveu");
        assert_eq!(avisos(&tokens), [18, ENVCHANGE_COMMIT_TRAN]);
        assert_eq!(linhas(&engine), [SqlValue::I32(1)], "a transação tinha de ser preservada até o COMMIT");
        let _ = shutdown_tx.send(true);
        handle.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn reset_do_pool_pelo_tds_sem_bit_nada_muda() {
        let (_dir, engine, addr, shutdown_tx, handle) = spawn_test_server("pool-sem-bit", "PoolPass!123").await;
        let mut stream = conexao_usada(addr).await;
        for (ptype, data) in [(PacketType::SqlBatch, lote("SELECT 1")), (PacketType::TransactionManager, pedido_tm(TmRequestType::BeginXact))] {
            let tokens = pedir(&mut stream, ptype, 0, &data).await;
            assert!(sem_erro(&tokens) && avisos(&tokens).is_empty(), "{tokens:?}");
        }
        assert!(!trava_livre(&engine));
        assert!(!temporaria_sumiu(&mut stream).await);
        let _ = shutdown_tx.send(true);
        handle.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn reset_do_pool_pelo_tds_recusa_os_dois_bits() {
        let (_dir, engine, addr, shutdown_tx, handle) = spawn_test_server("pool-dois", "PoolPass!123").await;
        let mut stream = conexao_usada(addr).await;
        let status = cassql_tds::STATUS_RESET_CONNECTION | cassql_tds::STATUS_RESET_CONNECTION_SKIP_TRAN;
        let tokens = pedir(&mut stream, PacketType::SqlBatch, status, &lote("INSERT INTO r VALUES (2); COMMIT")).await;
        assert!(tokens.iter().any(|t| matches!(t, DecodedToken::Error { number: 40510, .. })), "{tokens:?}");
        assert!(read_packet_async(&mut stream).await.is_err(), "a conexão tinha de fechar");
        let _ = shutdown_tx.send(true);
        handle.await.unwrap().unwrap();
        assert!(linhas(&engine).is_empty(), "o pedido recusado não pode rodar");
    }

    /// Com o log de transações suspenso não há como desfazer: a conexão fecha, e ninguém herda a transação.
    #[tokio::test]
    async fn erro_em_transaction_manager_tem_resposta() {
        let (_dir, _, addr, shutdown, handle) = spawn_test_server("tm-erro", "PoolPass!123").await;
        let mut stream = TcpStream::connect(addr).await.unwrap();
        do_prelogin(&mut stream).await;
        do_login7(&mut stream, "sa", "PoolPass!123", "master").await;
        for (tipo, codigo) in [(TmRequestType::CommitXact, 3902), (TmRequestType::SaveXact, 102)] {
            let resposta = pedir(&mut stream, PacketType::TransactionManager, 0, &pedido_tm(tipo)).await;
            assert!(resposta.iter().any(|t| matches!(t, DecodedToken::Error { number, .. } if *number == codigo)), "{resposta:?}");
            assert!(sem_erro(&scan_tokens(&send_sql_batch(&mut stream, "SELECT 1").await.data)));
        }
        shutdown.send_replace(true);
        handle.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn endereco_da_conexao_e_o_real() {
        for (escuta, cliente, ip) in [("0.0.0.0", "127.0.0.1", "127.0.0.1"), ("::", "::1", "::1")] {
            let dir = TempDataDir::new("endereco-tds");
            let engine = Arc::new(Engine::open(dir.0.clone()).unwrap());
            engine.auth.alter_login_password("sa", "PoolPass!123").unwrap();
            let (server, bound) = TdsServer::bind(engine.clone(), TdsServerConfig {
                listen_addr: escuta.into(), port: 0, ..Default::default()
            }).await.unwrap();
            let (stop, shutdown) = watch::channel(false);
            let handle = tokio::spawn(async move { server.run_until_shutdown(shutdown).await });
            let dst = SocketAddr::new(cliente.parse().unwrap(), bound.port());
            let mut stream = TcpStream::connect(dst).await.unwrap();
            let client_port = stream.local_addr().unwrap().port();
            do_prelogin(&mut stream).await;
            do_login7(&mut stream, "sa", "PoolPass!123", "master").await;
            let conns = engine.diag.list_connections();
            assert_eq!(conns.len(), 1);
            assert_eq!(conns[0].client_net_address, ip);
            assert_eq!(conns[0].local_net_address.as_deref(), Some(ip));
            assert_eq!(conns[0].client_tcp_port, Some(client_port));
            assert_eq!(conns[0].local_tcp_port, bound.port());
            let sql = format!("IF NOT EXISTS (SELECT 1 FROM sys.dm_exec_connections WHERE session_id=@@SPID \
                AND client_net_address='{ip}' AND local_net_address='{ip}' AND client_tcp_port={client_port} AND local_tcp_port={} \
                AND client_net_address=CONNECTIONPROPERTY('client_net_address') AND client_tcp_port=CONNECTIONPROPERTY('client_tcp_port') \
                AND local_net_address=CONNECTIONPROPERTY('local_net_address') AND local_tcp_port=CONNECTIONPROPERTY('local_tcp_port')) \
                THROW 50000, 'conexão divergente', 1; \
                IF NOT EXISTS (SELECT 1 FROM sys.sysprocesses WHERE spid=@@SPID AND net_address='{ip}') THROW 50000, 'endereço divergente', 1;", bound.port());
            let got = scan_tokens(&send_sql_batch(&mut stream, &sql).await.data);
            assert!(sem_erro(&got), "{got:?}");
            stop.send_replace(true);
            handle.await.unwrap().unwrap();
        }
    }

    #[tokio::test]
    #[cfg(windows)]
    async fn reset_do_pool_pelo_tds_com_log_suspenso_fecha_a_conexao() {
        let rpc = encode_rpc_request(&RpcRequest {
            headers: AllHeaders { transaction_descriptor: [0; 8], outstanding_request_count: 1, total_length: 22 },
            proc: RpcProc::Special(SpecialProcId::SpExecuteSql), option_flags: 0,
            params: vec![RpcParam { name: String::new(), status_flags: 0, sql_type: SqlType::NVarChar { max: Some(4000) },
                value: SqlValue::String("INSERT INTO r VALUES (2)".into()) }],
        });
        for (tipo, data) in [(PacketType::SqlBatch, lote("INSERT INTO r VALUES (2)")), (PacketType::Rpc, rpc),
            (PacketType::TransactionManager, pedido_tm(TmRequestType::BeginXact)),
            (PacketType::TransactionManager, pedido_tm(TmRequestType::CommitXact))]
        {
            for bit in [cassql_tds::STATUS_RESET_CONNECTION, cassql_tds::STATUS_RESET_CONNECTION_SKIP_TRAN] {
                let (dir, engine, addr, shutdown, handle) = spawn_test_server("pool-log", "PoolPass!123").await;
                let mut stream = conexao_usada(addr).await;
                let mut outra = engine.new_session();
                engine.execute_in_session_strict(&mut outra, "CREATE TABLE y (id INT)").unwrap();
                let preso = std::fs::OpenOptions::new().write(true).open(dir.0.join("caswal.log")).unwrap();
                preso.try_lock().unwrap();
                assert!(engine.execute_in_session_strict(&mut outra, "INSERT INTO y VALUES (1)").is_err());
                drop(preso);
                engine.close_session(&mut outra);

                let tokens = pedir(&mut stream, tipo, bit, &data).await;
                if bit == cassql_tds::STATUS_RESET_CONNECTION {
                    assert!(!sem_erro(&tokens) && avisos(&tokens).is_empty(), "{tipo:?}: {tokens:?}");
                    assert!(read_packet_async(&mut stream).await.is_err(), "{tipo:?}: a conexão deveria fechar");
                } else {
                    assert!(!sem_erro(&tokens) && avisos(&tokens) == [18], "{tipo:?}: {tokens:?}");
                    assert!(sem_erro(&scan_tokens(&send_sql_batch(&mut stream, "SELECT 1").await.data)));
                }
                assert!(linhas(&engine).is_empty(), "linha não confirmada ficou visível");
                shutdown.send_replace(true);
                handle.await.unwrap().unwrap();
            }
        }
    }

    async fn spawn_test_server(
        tag: &str,
        sa_pw: &str,
    ) -> (TempDataDir, Arc<Engine>, SocketAddr, watch::Sender<bool>, tokio::task::JoinHandle<CasResult<()>>) {
        let dir = TempDataDir::new(tag);
        let engine = Arc::new(Engine::open(dir.0.clone()).unwrap());
        engine.auth.alter_login_password("sa", sa_pw).unwrap();

        let cfg = TdsServerConfig {
            listen_addr: "127.0.0.1".to_string(),
            port: 0,
            max_connections: 16,
            tls_cert_path: None,
            tls_key_path: None,
            require_auth: true,
            ..TdsServerConfig::default()
        };
        let (server, addr) = TdsServer::bind(engine.clone(), cfg).await.unwrap();
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let handle = tokio::spawn(async move { server.run_until_shutdown(shutdown_rx).await });
        (dir, engine, addr, shutdown_tx, handle)
    }

    #[tokio::test]
    async fn loginack_segue_a_versao_do_ssms() {
        let (_dir, _engine, addr, shutdown, handle) = spawn_test_server("ssms-versao", "Senha#Teste1").await;
        for (program, major, minor, expected) in [
            ("Microsoft SQL Server Management Studio", 3, 13, 16u8),
            ("Microsoft SQL Server Management Studio - Consulta", 5, 15, 16),
            ("Microsoft SQL Server Management Studio", 6, 11, 17),
            ("Core Microsoft SqlClient Data Provider", 5, 15, 17),
        ] {
            let mut stream = TcpStream::connect(addr).await.unwrap();
            let version = PreLoginVersion { major, minor, build: 0, subbuild: 0 };
            let prelogin = encode_prelogin_response_full(version, EncryptionMode::NotSup, "", 1, false);
            write_packet_async(&mut stream, PacketType::PreLogin as u8, &prelogin).await.unwrap();
            read_packet_async(&mut stream).await.unwrap();
            let login = cassql_tds::encode_login7(&Login7Request {
                username: "sa".into(), password: "Senha#Teste1".into(), app_name: program.into(), ..Default::default()
            });
            write_packet_async(&mut stream, PacketType::Login7 as u8, &login).await.unwrap();
            let reply = read_packet_async(&mut stream).await.unwrap();
            let expected_ack = super::encode_login_ack_full(TDS_7_4, super::SERVER_NAME, expected, 0, 1000);
            assert!(reply.data.windows(expected_ack.len()).any(|w| w == expected_ack), "{program} {major}.{minor}");
        }
        shutdown.send_replace(true);
        handle.await.unwrap().unwrap();
    }

    async fn do_prelogin(stream: &mut TcpStream) -> cassql_tds::PreLoginRequest {
        let req = encode_prelogin_response_full(
            PreLoginVersion::SQL_SERVER_2025,
            EncryptionMode::NotSup,
            "",
            1234,
            false,
        );
        write_packet_async(stream, PacketType::PreLogin as u8, &req)
            .await
            .unwrap();
        let reply = read_packet_async(stream).await.unwrap();
        assert_eq!(reply.ptype, PacketType::TabularResult as u8);
        parse_prelogin(&reply.data).unwrap()
    }

    async fn do_login7(
        stream: &mut TcpStream,
        user: &str,
        password: &str,
        database: &str,
    ) -> Packet {
        let req = Login7Request {
            tds_version: TDS_7_4,
            packet_size: 4096,
            host_name: "test-client".to_string(),
            username: user.to_string(),
            password: password.to_string(),
            app_name: "cassql-net-tests".to_string(),
            server_name: "127.0.0.1".to_string(),
            database: database.to_string(),
            ..Login7Request::default()
        };
        let wire = encode_login7(&req);
        write_packet_async(stream, PacketType::Login7 as u8, &wire)
            .await
            .unwrap();
        read_packet_async(stream).await.unwrap()
    }

    #[tokio::test]
    async fn routing_login_usa_politica_opt_in_e_nao_cria_sessao() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{duplex, AsyncReadExt};

        struct RoutingSql {
            auth: Arc<Engine>,
            target: Option<(&'static str, u16)>,
            calls: AtomicUsize,
            reject_authorization: bool,
        }
        impl ClusterSql for RoutingSql {
            fn batch<'a>(&'a self, _: &'a Arc<Uuid>, _: &'a mut SessionState, _: String, _: bool) -> ClusterBatch<'a> { unreachable!() }
            fn rpc<'a>(&'a self, _: &'a Arc<Uuid>, _: &'a mut SessionState, _: ClusterRpc, _: bool) -> ClusterBatch<'a> { unreachable!() }
            fn prepare(&self, _: &str, _: &str, _: bool) -> CasResult<()> { unreachable!() }
            fn login<'a>(&'a self, name: &'a str, password: &'a str) -> ClusterLogin<'a> {
                Box::pin(async move { self.auth.auth.authenticate_cluster(name, password) })
            }
            fn routing_target(&self, _: bool) -> CasResult<Option<ClusterRoutingTarget>> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                Ok(self.target.map(|(server, port)| ClusterRoutingTarget { server: server.into(), port }))
            }
            fn read_intent_target<'a>(&'a self, database: &'a str) -> Pin<Box<dyn Future<Output = CasResult<super::ReadRoute>> + Send + 'a>> {
                Box::pin(async move { match database {
                    "master" => Ok(super::ReadRoute::To(ClusterRoutingTarget { server: "leitura.example".into(), port: 17401 })),
                    "fica" => Ok(super::ReadRoute::Here),
                    "erro" => Err(CasError::Storage("indisponível".into())),
                    _ => Ok(super::ReadRoute::Unmanaged),
                } })
            }
            fn authorize_session<'a>(&'a self, _: &'a SessionState, _: bool) -> ClusterReset<'a> {
                Box::pin(async move {
                    if self.reject_authorization { Err(CasError::Storage("indisponível".into())) } else { Ok(()) }
                })
            }
        }

        let path = std::env::temp_dir().join(format!("cassql_routing_{}", Uuid::new_v4()));
        let engine = Arc::new(Engine::open(path).unwrap());
        let password = cassql_auth::AuthManager::generate_random_sa_password();
        engine.auth.alter_login_password("sa", &password).unwrap();
        let mut request = Login7Request { tds_version: TDS_7_4, username: "sa".into(), password: password.clone(),
            database: "master".into(), ..Login7Request::default() };
        let backend = Arc::new(RoutingSql { auth: engine.clone(), target: Some(("node.example", 17400)), calls: AtomicUsize::new(0), reject_authorization: false });
        let mut ctx = ConnectionContext { tls_enabled: true, ..Default::default() };
        let packet = |request: &Login7Request| Packet { ptype: PacketType::Login7 as u8, status: STATUS_EOM, data: encode_login7(request) };

        for (tls, version, expected_redirect) in [(true, TDS_7_4, true), (true, TDS_8_0, true),
            (false, TDS_7_4, false), (true, TDS_7_3B, false), (true, 0xffff_ffff, false)] {
            ctx.tls_enabled = tls;
            request.tds_version = version;
            let mut state = ConnState::new(true);
            state.cluster = Some(ClusterTds { sql: backend.clone(), read_only: false });
            let (mut server, mut client) = duplex(8192);
            let prior_sessions: Vec<_> = engine.diag.list_sessions().into_iter().map(|s| s.session_id).collect();
            let result = handle_login7_packet(&mut server, &engine, &ctx, &mut state, &packet(&request)).await.unwrap();
            let reply = read_packet_async(&mut client).await.unwrap();
            let tokens = scan_tokens(&reply.data);
            let ack = tokens.iter().position(|token| matches!(token, DecodedToken::LoginAck)).unwrap();
            let route = tokens.iter().position(|token| matches!(token, DecodedToken::EnvChange { env_type: cassql_tds::ENVCHANGE_ROUTING, .. }));
            assert_eq!(route.is_some(), expected_redirect);
            if let Some(route) = route {
                assert!(ack < route);
                let expected = encode_envchange_routing("node.example", 17400).unwrap();
                assert!(reply.data.windows(expected.len()).any(|window| window == expected));
                assert!(matches!(tokens.last(), Some(DecodedToken::Done { status, .. }) if *status == DONE_FINAL));
                assert!(!result && state.session.is_none() && !state.authenticated);
                assert_eq!(engine.diag.list_sessions().into_iter().map(|s| s.session_id).collect::<Vec<_>>(), prior_sessions);
                drop(server);
                let mut byte = [0];
                assert_eq!(client.read(&mut byte).await.unwrap(), 0);
            } else {
                assert!(result && state.authenticated);
                engine.close_session(&mut state.session.take().unwrap());
            }
        }
        assert_eq!(backend.calls.load(Ordering::SeqCst), 2);

        ctx.tls_enabled = true;
        request.tds_version = TDS_7_4;
        request.password = "senha-incorreta".into();
        let mut state = ConnState::new(true);
        state.cluster = Some(ClusterTds { sql: backend.clone(), read_only: true });
        let (mut server, mut client) = duplex(8192);
        assert!(!handle_login7_packet(&mut server, &engine, &ctx, &mut state, &packet(&request)).await.unwrap());
        assert!(scan_tokens(&read_packet_async(&mut client).await.unwrap().data).iter().any(|t| matches!(t, DecodedToken::Error { .. })));
        assert_eq!(backend.calls.load(Ordering::SeqCst), 2);

        request.password = password;
        for (target, reject_authorization) in [(None, false), (Some(("", 17400)), false),
            (Some(("node.example", 0)), false), (Some(("node.example", 17400)), true)] {
            let backend = Arc::new(RoutingSql { auth: engine.clone(), target, calls: AtomicUsize::new(0), reject_authorization });
            let mut state = ConnState::new(true);
            state.cluster = Some(ClusterTds { sql: backend, read_only: false });
            let (mut server, mut client) = duplex(8192);
            let result = handle_login7_packet(&mut server, &engine, &ctx, &mut state, &packet(&request)).await.unwrap();
            let tokens = scan_tokens(&read_packet_async(&mut client).await.unwrap().data);
            assert!(!tokens.iter().any(|t| matches!(t, DecodedToken::EnvChange { env_type: cassql_tds::ENVCHANGE_ROUTING, .. })));
            assert_eq!(result, target.is_none());
            assert_eq!(state.authenticated, target.is_none());
            if target.is_some() {
                assert!(state.session.is_none());
                assert!(tokens.iter().any(|t| matches!(t, DecodedToken::Error { .. })));
                assert!(!tokens.iter().any(|t| matches!(t, DecodedToken::LoginAck)));
            }
            if let Some(mut session) = state.session.take() { engine.close_session(&mut session); }
        }
        // A lista de leitura do grupo vale antes da rota fixa do listener.
        for (fixed, intent, expected) in [(None, 0x20, Some(("leitura.example", 17401))), (None, 0, None), (Some(("node.example", 17400)), 0x20, Some(("leitura.example", 17401))),
            (Some(("node.example", 17400)), 0, Some(("node.example", 17400)))] {
            request.type_flags = intent;
            let mut state = ConnState::new(true);
            state.cluster = Some(ClusterTds { sql: Arc::new(RoutingSql { auth: engine.clone(), target: fixed, calls: AtomicUsize::new(0), reject_authorization: false }), read_only: false });
            let (mut server, mut client) = duplex(8192);
            let accepted = handle_login7_packet(&mut server, &engine, &ctx, &mut state, &packet(&request)).await.unwrap();
            assert_eq!(accepted, expected.is_none());
            let reply = read_packet_async(&mut client).await.unwrap();
            if let Some((name, port)) = expected {
                let route = encode_envchange_routing(name, port).unwrap();
                assert!(reply.data.windows(route.len()).any(|window| window == route));
            }
            if let Some(mut session) = state.session.take() { engine.close_session(&mut session); }
        }
        // Se o grupo decidiu ficar na primária, ou não pôde decidir, a rota fixa não assume.
        request.type_flags = 0x20;
        for (database, routed) in [("fica", false), ("erro", false), ("outro", true)] {
            request.database = database.into();
            let mut state = ConnState::new(true);
            state.cluster = Some(ClusterTds { sql: Arc::new(RoutingSql { auth: engine.clone(), target: Some(("node.example", 17400)), calls: AtomicUsize::new(0), reject_authorization: false }), read_only: false });
            let (mut server, mut client) = duplex(8192);
            handle_login7_packet(&mut server, &engine, &ctx, &mut state, &packet(&request)).await.unwrap();
            let tokens = scan_tokens(&read_packet_async(&mut client).await.unwrap().data);
            assert_eq!(tokens.iter().any(|t| matches!(t, DecodedToken::EnvChange { env_type: cassql_tds::ENVCHANGE_ROUTING, .. })), routed, "{database}");
            if let Some(mut session) = state.session.take() { engine.close_session(&mut session); }
        }
        request.database = "master".into();
        request.type_flags = 0;
        let mut standalone = ConnState::new(true);
        let (mut server, mut client) = duplex(8192);
        assert!(handle_login7_packet(&mut server, &engine, &ctx, &mut standalone, &packet(&request)).await.unwrap());
        let tokens = scan_tokens(&read_packet_async(&mut client).await.unwrap().data);
        assert!(!tokens.iter().any(|t| matches!(t, DecodedToken::EnvChange { env_type: cassql_tds::ENVCHANGE_ROUTING, .. })));
        engine.close_session(&mut standalone.session.take().unwrap());
    }

    async fn send_sql_batch(stream: &mut TcpStream, sql: &str) -> Packet {
        let mut payload = encode_all_headers([0u8; 8], 1);
        for u in sql.encode_utf16() {
            payload.extend_from_slice(&u.to_le_bytes());
        }
        write_packet_async(stream, PacketType::SqlBatch as u8, &payload)
            .await
            .unwrap();
        read_packet_async(stream).await.unwrap()
    }

    /// Minimal helper to inspect top-level tokens in a TDS token stream.
    #[derive(Debug)]
    enum DecodedToken {
        EnvChange { env_type: u8, new_val_len: u8 },
        LoginAck,
        FeatureExtAck(Vec<u8>),
        Error { number: i32, message: String },
        Info { number: i32, message: String },
        ColMeta { col_count: u16, first_type_id: Option<u8> },
        Row,
        ReturnStatus(i32),
        ReturnValue { ordinal: u16, name: String, int_val: Option<i32> },
        Done { token: u8, status: u16, rowcount: u64 },
    }

    fn decode_utf16le_slice(b: &[u8]) -> String {
        let units: Vec<u16> = b
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&c| u16::from_le_bytes(c))
            .collect();
        String::from_utf16_lossy(&units)
    }

    fn scan_tokens(data: &[u8]) -> Vec<DecodedToken> {
        let mut out = Vec::new();
        let mut pos = 0usize;
        let mut col_types: Vec<u8> = Vec::new();

        while pos < data.len() {
            let tok = data[pos];
            pos += 1;
            match tok {
                TOKEN_ENVCHANGE => {
                    let len = u16::from_le_bytes([data[pos], data[pos + 1]]) as usize;
                    pos += 2;
                    let env_type = data[pos];
                    let new_val_len = data.get(pos + 1).copied().unwrap_or(0);
                    pos += len;
                    out.push(DecodedToken::EnvChange {
                        env_type,
                        new_val_len,
                    });
                }
                TOKEN_LOGINACK => {
                    let len = u16::from_le_bytes([data[pos], data[pos + 1]]) as usize;
                    pos += 2 + len;
                    out.push(DecodedToken::LoginAck);
                }
                0xAE => {
                    // FEATUREEXTACK: (id u8, len u32, dados)* ate 0xFF
                    let start = pos;
                    while data[pos] != 0xFF {
                        let len = u32::from_le_bytes(data[pos + 1..pos + 5].try_into().unwrap()) as usize;
                        pos += 5 + len;
                    }
                    pos += 1;
                    out.push(DecodedToken::FeatureExtAck(data[start..pos].to_vec()));
                }
                TOKEN_ERROR | cassql_tds::TOKEN_INFO => {
                    let len = u16::from_le_bytes([data[pos], data[pos + 1]]) as usize;
                    pos += 2;
                    let sub = &data[pos..pos + len];
                    pos += len;
                    let number = i32::from_le_bytes([sub[0], sub[1], sub[2], sub[3]]);
                    let msg_chars = u16::from_le_bytes([sub[6], sub[7]]) as usize;
                    let message = decode_utf16le_slice(&sub[8..8 + msg_chars * 2]);
                    if tok == TOKEN_ERROR {
                        out.push(DecodedToken::Error { number, message });
                    } else {
                        out.push(DecodedToken::Info { number, message });
                    }
                }
                TOKEN_COLMETADATA => {
                    let col_count = u16::from_le_bytes([data[pos], data[pos + 1]]);
                    pos += 2;
                    col_types.clear();
                    if col_count != 0xFFFF {
                        for _ in 0..col_count {
                            pos += 6; // UserType(4) + Flags(2)
                            let tid = data[pos];
                            pos += 1;
                            col_types.push(tid);
                            match tid {
                                TYPE_INTN | cassql_tds::TYPE_BITN | cassql_tds::TYPE_FLTN
                                | cassql_tds::TYPE_MONEYN | cassql_tds::TYPE_DATETIMN
                                | cassql_tds::TYPE_GUID => {
                                    pos += 1;
                                }
                                cassql_tds::TYPE_DECIMALN | cassql_tds::TYPE_NUMERICN => {
                                    pos += 3;
                                }
                                TYPE_NVARCHAR | cassql_tds::TYPE_BIGVARCHAR => {
                                    pos += 2 + 5; // max_len + collation
                                }
                                cassql_tds::TYPE_BIGVARBIN => {
                                    pos += 2;
                                }
                                cassql_tds::TYPE_DATE => {}
                                cassql_tds::TYPE_TIME
                                | cassql_tds::TYPE_DATETIME2
                                | cassql_tds::TYPE_DATETIMEOFFSET => {
                                    pos += 1;
                                }
                                other => panic!("unexpected col type 0x{:02X} in test scanner", other),
                            }
                            let name_chars = data[pos] as usize;
                            pos += 1 + name_chars * 2;
                        }
                    }
                    out.push(DecodedToken::ColMeta {
                        col_count,
                        first_type_id: col_types.first().copied(),
                    });
                }
                TOKEN_ROW => {
                    for &tid in &col_types {
                        match tid {
                            TYPE_INTN | cassql_tds::TYPE_BITN | cassql_tds::TYPE_FLTN
                            | cassql_tds::TYPE_MONEYN | cassql_tds::TYPE_DATETIMN
                            | cassql_tds::TYPE_GUID | cassql_tds::TYPE_DECIMALN
                            | cassql_tds::TYPE_NUMERICN | cassql_tds::TYPE_DATE
                            | cassql_tds::TYPE_TIME | cassql_tds::TYPE_DATETIME2
                            | cassql_tds::TYPE_DATETIMEOFFSET => {
                                let len = data[pos] as usize;
                                pos += 1 + len;
                            }
                            TYPE_NVARCHAR | cassql_tds::TYPE_BIGVARCHAR
                            | cassql_tds::TYPE_BIGVARBIN => {
                                let len = u16::from_le_bytes([data[pos], data[pos + 1]]);
                                pos += 2;
                                if len != 0xFFFF {
                                    pos += len as usize;
                                }
                            }
                            other => panic!("unexpected row col type 0x{:02X}", other),
                        }
                    }
                    out.push(DecodedToken::Row);
                }
                TOKEN_RETURNSTATUS => {
                    let v = i32::from_le_bytes(data[pos..pos + 4].try_into().unwrap());
                    pos += 4;
                    out.push(DecodedToken::ReturnStatus(v));
                }
                TOKEN_RETURNVALUE => {
                    let ordinal = u16::from_le_bytes([data[pos], data[pos + 1]]);
                    pos += 2;
                    let name_chars = data[pos] as usize;
                    pos += 1;
                    let name = decode_utf16le_slice(&data[pos..pos + name_chars * 2]);
                    pos += name_chars * 2;
                    pos += 1 + 4 + 2; // status + user_type + flags
                    let tid = data[pos];
                    pos += 1;
                    let int_val = match tid {
                        TYPE_INTN => {
                            let _max = data[pos];
                            pos += 1;
                            let len = data[pos] as usize;
                            pos += 1;
                            let v = match len {
                                4 => Some(i32::from_le_bytes(data[pos..pos + 4].try_into().unwrap())),
                                8 => Some(i64::from_le_bytes(data[pos..pos + 8].try_into().unwrap()) as i32),
                                _ => None,
                            };
                            pos += len;
                            v
                        }
                        TYPE_NVARCHAR | cassql_tds::TYPE_BIGVARCHAR => {
                            pos += 2 + 5;
                            let len = u16::from_le_bytes([data[pos], data[pos + 1]]);
                            pos += 2;
                            if len != 0xFFFF {
                                pos += len as usize;
                            }
                            None
                        }
                        other => panic!("unexpected RETURNVALUE type 0x{:02X}", other),
                    };
                    out.push(DecodedToken::ReturnValue { ordinal, name, int_val });
                }
                TOKEN_DONE | TOKEN_DONEPROC | TOKEN_DONEINPROC => {
                    let status = u16::from_le_bytes([data[pos], data[pos + 1]]);
                    let rowcount = u64::from_le_bytes(data[pos + 4..pos + 12].try_into().unwrap());
                    pos += 12;
                    out.push(DecodedToken::Done {
                        token: tok,
                        status,
                        rowcount,
                    });
                }
                other => panic!("unexpected token 0x{:02X} at pos {}", other, pos - 1),
            }
        }
        out
    }

    /// P3: 1o byte decide o modo (0x16 TLS strict / 0x12 PRELOGIN); strict sem certificado fecha a conexao;
    #[test]
    fn test_negotiate_features_rules() {
        let f = |v: &[(u8, &[u8])]| -> Vec<(u8, Vec<u8>)> { v.iter().map(|(i, d)| (*i, d.to_vec())).collect() };
        // ordem do cliente preservada; versao nunca acima de 1; desconhecidos fora
        let (caps, ack) = negotiate_features(&f(&[(0x0E, &[2]), (0x04, &[3]), (0x0D, &[1])]));
        assert_eq!((caps.json, caps.vector), (true, true));
        assert_eq!(ack, vec![(0x0E, vec![1]), (0x0D, vec![1])]);
        // versao 0, dado vazio ou tamanho errado: nao confirma (confirmar derrubaria o cliente)
        let (caps, ack) = negotiate_features(&f(&[(0x0D, &[0]), (0x0E, &[]), (0x0E, &[1, 1])]));
        assert_eq!((caps, ack.len()), (WireCaps::default(), 0));
        // repetido: confirma uma vez
        assert_eq!(negotiate_features(&f(&[(0x0D, &[1]), (0x0D, &[1])])).1.len(), 1);
        // tipo anunciado: nativo so para quem negociou
        use cassql_types::SqlType;
        let none = WireCaps::default();
        assert_eq!(wire_type(&SqlType::Json, none), SqlType::NVarChar { max: None });
        assert_eq!(wire_type(&SqlType::Vector { dims: 3 }, none), SqlType::NVarChar { max: None });
        assert_eq!(wire_type(&SqlType::Vector { dims: 3 }, WireCaps { json: true, vector: false }), SqlType::NVarChar { max: None });
        assert_eq!(wire_type(&SqlType::Vector { dims: 3 }, WireCaps { json: false, vector: true }), SqlType::Vector { dims: 3 });
        assert_eq!(wire_type(&SqlType::Json, WireCaps { json: true, vector: false }), SqlType::Json);
        assert_eq!(wire_type(&SqlType::Int, none), SqlType::Int);
    }
    /// LOGIN7 com FeatureExt: json (0x0D) e vector (0x0E) sao confirmados na versao 1, na ordem pedida; o resto
    /// e ignorado. Sem esses dois, nenhum FEATUREEXTACK e enviado.
    #[tokio::test]
    async fn test_first_byte_strict_without_cert_and_feature_ext_ack() {
        assert_eq!(classify_first_byte(0x16), WireStart::TlsStrict);
        assert_eq!(classify_first_byte(PacketType::PreLogin as u8), WireStart::Tds);
        assert_eq!(TDS8_ALPN, b"tds/8.0");

        let (_dir, _engine, addr, shutdown_tx, handle) = spawn_test_server("p3fe", "StrongPass!123").await;

        // ClientHello-like record: no certificate configured -> server closes without answering.
        {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let mut s = TcpStream::connect(addr).await.unwrap();
            s.write_all(&[0x16, 0x03, 0x01, 0x00, 0x05, 0x01, 0, 0, 1, 0]).await.unwrap();
            let mut b = [0u8; 16];
            let n = tokio::time::timeout(Duration::from_secs(5), s.read(&mut b)).await.unwrap().unwrap_or(0);
            assert_eq!(n, 0);
        }

        // LOGIN7 with FeatureExt block (USERAGENT, JSONSUPPORT, VECTORSUPPORT, unknown 0x77).
        {
            let mut s = TcpStream::connect(addr).await.unwrap();
            do_prelogin(&mut s).await;
            let mut wire = encode_login7(&Login7Request {
                tds_version: TDS_7_4,
                username: "sa".into(),
                password: "StrongPass!123".into(),
                extension: vec![0; 4],
                ..Login7Request::default()
            });
            let off = wire.len() as u32;
            // vector pedido na versao 2 (padrao do SqlClient 8): a resposta fica na versao 1, como no SQL Server 2025.
            wire.extend_from_slice(&[0x10, 2, 0, 0, 0, b'x', 0, 0x0D, 1, 0, 0, 0, 1, 0x0E, 1, 0, 0, 0, 2, 0x77, 0, 0, 0, 0, 0xFF]);
            let ib = u16::from_le_bytes([wire[56], wire[57]]) as usize;
            wire[ib..ib + 4].copy_from_slice(&off.to_le_bytes());
            let total = wire.len() as u32;
            wire[0..4].copy_from_slice(&total.to_le_bytes());
            write_packet_async(&mut s, PacketType::Login7 as u8, &wire).await.unwrap();
            let reply = read_packet_async(&mut s).await.unwrap();
            let toks = scan_tokens(&reply.data);
            let ack_pos = toks.iter().position(|t| matches!(t, DecodedToken::LoginAck)).expect("LOGINACK");
            // bytes capturados de um SQL Server 2025 real para as entradas 0x0D e 0x0E
            let fe: Vec<&Vec<u8>> = toks.iter().filter_map(|t| if let DecodedToken::FeatureExtAck(b) = t { Some(b) } else { None }).collect();
            assert_eq!(fe, vec![&vec![0x0D, 1, 0, 0, 0, 1, 0x0E, 1, 0, 0, 0, 1, 0xFF]], "{:?}", toks);
            let fe_pos = toks.iter().position(|t| matches!(t, DecodedToken::FeatureExtAck(_))).unwrap();
            assert!(ack_pos < fe_pos && matches!(toks.last(), Some(DecodedToken::Done { .. })), "{:?}", toks);
        }

        // Cliente que nao pede json/vector: login sem FEATUREEXTACK (comportamento anterior).
        {
            let mut s = TcpStream::connect(addr).await.unwrap();
            do_prelogin(&mut s).await;
            let reply = do_login7(&mut s, "sa", "StrongPass!123", "master").await;
            let toks = scan_tokens(&reply.data);
            assert!(toks.iter().any(|t| matches!(t, DecodedToken::LoginAck)), "{:?}", toks);
            assert!(!toks.iter().any(|t| matches!(t, DecodedToken::FeatureExtAck(_))), "{:?}", toks);
        }

        let _ = shutdown_tx.send(true);
        let _ = handle.await;
    }

    #[tokio::test]
    async fn external_authentication_does_not_fall_back_to_sql() {
        let password = cassql_auth::AuthManager::generate_random_sa_password();
        let (_dir, _engine, addr, shutdown, handle) = spawn_test_server("external_auth", &password).await;
        for auth in [LOGIN7_INTEGRATED_SECURITY, FEATURE_FEDAUTH] {
            let mut client = TcpStream::connect(addr).await.unwrap();
            do_prelogin(&mut client).await;
            let federated = auth == FEATURE_FEDAUTH;
            let mut wire = encode_login7(&Login7Request {
                username: "sa".into(), password: password.clone(),
                option_flags2: if federated { 0 } else { auth },
                extension: if federated { vec![0; 4] } else { Vec::new() },
                ..Login7Request::default()
            });
            if federated {
                let offset = wire.len() as u32;
                let extension = u16::from_le_bytes([wire[56], wire[57]]) as usize;
                wire[extension..extension + 4].copy_from_slice(&offset.to_le_bytes());
                wire.extend_from_slice(&[FEATURE_FEDAUTH, 2, 0, 0, 0, 4, 1, 0xFF]);
                let length = wire.len() as u32;
                wire[..4].copy_from_slice(&length.to_le_bytes());
            }
            write_packet_async(&mut client, PacketType::Login7 as u8, &wire).await.unwrap();
            let reply = read_packet_async(&mut client).await.unwrap();
            let tokens = scan_tokens(&reply.data);
            assert!(tokens.iter().any(|t| matches!(t, DecodedToken::Error { number: 18456, .. })));
            assert!(!tokens.iter().any(|t| matches!(t, DecodedToken::LoginAck)));
        }
        let _ = shutdown.send(true);
        handle.await.unwrap().unwrap();
    }

    #[cfg(windows)]
    #[tokio::test]
    #[ignore = "requer certificados PEM de homologação: CASSQL_TEST_WINDOWS_CERT, CASSQL_TEST_WINDOWS_KEY e CASSQL_TEST_WINDOWS_CA"]
    async fn windows_sspi_roundtrip_with_tls() {
        let path = |key| PathBuf::from(std::env::var_os(key).expect(key));
        let cert = path("CASSQL_TEST_WINDOWS_CERT");
        let key = path("CASSQL_TEST_WINDOWS_KEY");
        let ca = path("CASSQL_TEST_WINDOWS_CA");
        let who = std::process::Command::new("whoami.exe").output().unwrap();
        assert!(who.status.success());
        let account = String::from_utf8_lossy(&who.stdout);
        let account = account.trim();
        let dir = TempDataDir::new("windows-tls");
        let engine = Arc::new(Engine::open(dir.0.clone()).unwrap());
        engine.auth.create_windows_login(account, None).unwrap();
        let config = TdsServerConfig { port: 0, tls_cert_path: Some(cert), tls_key_path: Some(key), ..Default::default() };
        let (server, address) = TdsServer::bind(engine.clone(), config).await.unwrap();
        let (shutdown, rx) = watch::channel(false);
        let handle = tokio::spawn(server.run_until_shutdown(rx));

        let mut roots = rustls::RootCertStore::empty();
        let ca_certs = cassql_crypto::load_certs_from_file(ca).unwrap();
        for cert in ca_certs.iter().cloned() {
            roots.add(cert).unwrap();
        }
        let mut config = rustls::ClientConfig::builder_with_provider(Arc::new(rustls::crypto::aws_lc_rs::default_provider()))
            .with_safe_default_protocol_versions().unwrap().with_root_certificates(roots).with_no_client_auth();
        config.alpn_protocols = vec![TDS8_ALPN.to_vec()];
        let connector = tokio_rustls::TlsConnector::from(Arc::new(config));
        for correct_binding in [true, false] {
            let tcp = TcpStream::connect(address).await.unwrap();
            let mut client = connector
                .connect(rustls::pki_types::ServerName::try_from("localhost").unwrap(), tcp).await.unwrap();
            let leaf = if correct_binding { &client.get_ref().1.peer_certificates().unwrap()[0] } else { &ca_certs[0] };
            let mut principal = windows_auth::Context::new(leaf.as_ref(), Some(&format!("MSSQLSvc/localhost:{}", address.port()))).unwrap();
            let pre = encode_prelogin_response_full(PreLoginVersion::SQL_SERVER_2025, EncryptionMode::Req, "", 0, false);
            write_packet_async(&mut client, PacketType::PreLogin as u8, &pre).await.unwrap();
            read_packet_async(&mut client).await.unwrap();
            let request = encode_login7(&Login7Request {
                tds_version: TDS_8_0, option_flags2: LOGIN7_INTEGRATED_SECURITY,
                sspi: principal.step(None).unwrap(), ..Default::default()
            });
            write_packet_async(&mut client, PacketType::Login7 as u8, &request).await.unwrap();
            let login = tokio::time::timeout(Duration::from_secs(20), async {
                loop {
                    let response = read_packet_async(&mut client).await.unwrap();
                    let mut tokens = response.data.as_slice();
                    if tokens.first() == Some(&cassql_tds::login::TOKEN_SSPI) {
                        let length = u16::from_le_bytes([tokens[1], tokens[2]]) as usize;
                        let answer = principal.step(Some(&tokens[3..3 + length])).unwrap();
                        tokens = &tokens[3 + length..];
                        if !answer.is_empty() {
                            assert!(tokens.is_empty());
                            write_packet_async(&mut client, PacketType::Sspi as u8, &answer).await.unwrap();
                            continue;
                        }
                    }
                    break scan_tokens(tokens);
                }
            }).await.unwrap();
            assert_eq!(login.iter().any(|t| matches!(t, DecodedToken::LoginAck)), correct_binding, "{login:?}");
            if correct_binding {
                assert!(principal.complete());
                assert!(engine.diag.list_sessions().iter().any(|s| s.login_name.eq_ignore_ascii_case(account)));
                assert!(engine.diag.list_connections().iter().any(|c| matches!(c.auth_scheme.as_str(), "NTLM" | "KERBEROS")));
            } else {
                assert!(login.iter().any(|t| matches!(t, DecodedToken::Error { number: 18456, .. })), "{login:?}");
            }
            assert!(!engine.auth.get_login(account).unwrap().server_roles.iter().any(|role| role == "sysadmin"));
        }
        shutdown.send(true).unwrap();
        handle.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn test_prelogin_login7_auth_success_and_18456_rejection() {
        let (_dir, engine, addr, shutdown_tx, handle) =
            spawn_test_server("auth", "StrongPass!123").await;

        // 1. Bad password must return SQL error 18456 + DONE_ERROR and close connection
        {
            let mut stream = TcpStream::connect(addr).await.unwrap();
            let pre = do_prelogin(&mut stream).await;
            assert_eq!(pre.encryption, EncryptionMode::NotSup);

            let reply = do_login7(&mut stream, "sa", "WrongPassword!", "master").await;
            let tokens = scan_tokens(&reply.data);
            assert!(
                tokens.iter().any(|t| matches!(
                    t,
                    DecodedToken::Error { number: 18456, message } if message.contains("Login failed")
                )),
                "expected SQL 18456 error, got {:?}",
                tokens
            );
            assert!(
                tokens.iter().any(|t| matches!(
                    t,
                    DecodedToken::Done { status, .. } if (*status & DONE_ERROR) != 0
                )),
                "expected DONE_ERROR token, got {:?}",
                tokens
            );
            // Server closes connection after failed login
            assert!(read_packet_async(&mut stream).await.is_err());
        }

        // 2. Valid credentials return ENVCHANGE(Database, Collation, PacketSize) + LOGINACK + DONE(0)
        {
            let mut stream = TcpStream::connect(addr).await.unwrap();
            let pre = do_prelogin(&mut stream).await;
            assert_eq!(pre.version, Some(PreLoginVersion::SQL_SERVER_2025));

            let reply = do_login7(&mut stream, "sa", "StrongPass!123", "master").await;
            let tokens = scan_tokens(&reply.data);

            assert!(tokens.iter().any(|t| matches!(
                t,
                DecodedToken::EnvChange { env_type, new_val_len }
                    if *env_type == ENVCHANGE_DATABASE && *new_val_len == 6
            )));
            assert!(tokens.iter().any(|t| matches!(
                t,
                DecodedToken::Info { number: 5701, message } if message.contains("master")
            )));
            assert!(tokens.iter().any(|t| matches!(
                t,
                DecodedToken::EnvChange { env_type, new_val_len }
                    if *env_type == ENVCHANGE_SQL_COLLATION && *new_val_len == 5
            )));
            assert!(tokens.iter().any(|t| matches!(
                t,
                DecodedToken::EnvChange { env_type, new_val_len }
                    if *env_type == ENVCHANGE_PACKET_SIZE && *new_val_len > 0
            )));
            assert!(tokens.iter().any(|t| matches!(t, DecodedToken::LoginAck)));
            assert!(tokens.iter().any(|t| matches!(
                t,
                DecodedToken::Done { token: TOKEN_DONE, status: 0, rowcount: 0 }
            )));

            // Verify connection & session registered in diagnostics
            assert!(!engine.diag.list_connections().is_empty());
            assert!(engine
                .diag
                .list_sessions()
                .iter()
                .any(|s| s.program_name == "cassql-net-tests"));
        }

        // Graceful shutdown
        let _ = shutdown_tx.send(true);
        handle.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn test_sql_batch_typed_result_sets_and_multi_result_and_errors() {
        let (_dir, _engine, addr, shutdown_tx, handle) =
            spawn_test_server("batch", "BatchPass!123").await;

        let mut stream = TcpStream::connect(addr).await.unwrap();
        let _ = do_prelogin(&mut stream).await;
        let _ = do_login7(&mut stream, "sa", "BatchPass!123", "master").await;

        // Create table & insert rows
        let create_reply = send_sql_batch(
            &mut stream,
            "CREATE TABLE items (id INT PRIMARY KEY, name NVARCHAR(50)); INSERT INTO items VALUES (1, N'Alpha'), (2, N'Beta');",
        )
        .await;
        let create_tokens = scan_tokens(&create_reply.data);
        assert!(
            !create_tokens.iter().any(|t| matches!(t, DecodedToken::Error { .. })),
            "unexpected error: {:?}",
            create_tokens
        );

        // Multi-result-set typed query: verify typed COLMETADATA (INTN), 2 rows + DONE_MORE, then second result set + final DONE
        let q_reply = send_sql_batch(
            &mut stream,
            "SELECT id, name FROM items ORDER BY id; SELECT COUNT(*) AS cnt FROM items;",
        )
        .await;
        let q_tokens = scan_tokens(&q_reply.data);

        let colmetas: Vec<_> = q_tokens
            .iter()
            .filter_map(|t| match t {
                DecodedToken::ColMeta { col_count, first_type_id } => Some((*col_count, *first_type_id)),
                _ => None,
            })
            .collect();
        assert_eq!(colmetas.len(), 2, "expected 2 result sets: {:?}", q_tokens);
        assert_eq!(colmetas[0].0, 2);
        assert_eq!(colmetas[0].1, Some(TYPE_INTN));
        assert_eq!(colmetas[1].0, 1);

        let rows_count = q_tokens.iter().filter(|t| matches!(t, DecodedToken::Row)).count();
        assert_eq!(rows_count, 3); // 2 rows from first SELECT + 1 row from COUNT(*)

        let dones: Vec<_> = q_tokens
            .iter()
            .filter_map(|t| match t {
                DecodedToken::Done { status, rowcount, .. } => Some((*status, *rowcount)),
                _ => None,
            })
            .collect();
        assert_eq!(dones.len(), 2);
        assert_ne!(dones[0].0 & DONE_MORE, 0, "first result set must have DONE_MORE");
        assert_eq!(dones[0].1, 2);
        assert_eq!(dones[1].0 & DONE_MORE, 0, "last result set must NOT have DONE_MORE");
        assert_eq!(dones[1].1, 1);

        // PK violation should emit real SQL Server error 2627 + DONE_ERROR
        let err_reply = send_sql_batch(&mut stream, "INSERT INTO items VALUES (1, N'Dup');").await;
        let err_tokens = scan_tokens(&err_reply.data);
        assert!(
            err_tokens.iter().any(|t| matches!(t, DecodedToken::Error { number: 2627, .. })),
            "expected SQL 2627 PK violation, got {:?}",
            err_tokens
        );
        assert!(err_tokens.iter().any(|t| matches!(
            t,
            DecodedToken::Done { status, .. } if (*status & DONE_ERROR) != 0
        )));

        // Attention packet should return DONE(DONE_ATTN)
        write_packet_async(&mut stream, PacketType::Attention as u8, &[])
            .await
            .unwrap();
        let attn_reply = read_packet_async(&mut stream).await.unwrap();
        let attn_tokens = scan_tokens(&attn_reply.data);
        assert!(attn_tokens.iter().any(|t| matches!(
            t,
            DecodedToken::Done { status, .. } if (*status & cassql_tds::DONE_ATTN) != 0
        )));

        let _ = shutdown_tx.send(true);
        handle.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn saida_de_rpc_leva_a_posicao_do_parametro_no_pedido() {
        let (_dir, engine, addr, shutdown_tx, handle) = spawn_test_server("rpc-posicao", "RpcPass!123").await;
        let mut session = engine.new_session();
        engine.execute_in_session_strict(&mut session, "CREATE PROCEDURE saidas @a int, @b int OUTPUT, @c int, @d int OUTPUT AS BEGIN SET @b = @a + 1; SET @d = @c + 1 END").unwrap();
        engine.execute_in_session_strict(&mut session, "CREATE PROCEDURE opcionais @a int = 1 OUTPUT, @b int = 2 OUTPUT AS BEGIN SET @a = 10; SET @b = 20 END").unwrap();
        engine.execute_in_session_strict(&mut session, "CREATE PROCEDURE nulo @x json OUTPUT AS SET @x = NULL").unwrap();
        engine.close_session(&mut session);
        let mut stream = TcpStream::connect(addr).await.unwrap();
        let _ = do_prelogin(&mut stream).await;
        let _ = do_login7(&mut stream, "sa", "RpcPass!123", "master").await;
        let int = |value: Option<i32>, output: bool| RpcParam { name: String::new(), status_flags: if output { PARAM_STATUS_BY_REF } else { 0 },
            sql_type: SqlType::Int, value: value.map_or(SqlValue::Null, SqlValue::I32) };
        let text = |value: &str| RpcParam { name: String::new(), status_flags: 0, sql_type: SqlType::NVarChar { max: Some(4000) }, value: SqlValue::String(value.into()) };
        let named = |name: &str, param: RpcParam| RpcParam { name: name.into(), ..param };
        let (sql, declared) = ("EXEC dbo.saidas @P0, @P1 OUT, @P2, @P3 OUT", "@P0 int, @P1 int OUTPUT, @P2 int, @P3 int OUTPUT");
        let values = || [int(Some(10), false), int(None, true), int(Some(20), false), int(None, true)];
        let special = RpcProc::Special;
        for (proc, params, expected) in [
            (special(SpecialProcId::SpExecuteSql), [text(sql), text(declared)].into_iter().chain(values()).collect::<Vec<_>>(), vec![(3, 11), (5, 21)]),
            (special(SpecialProcId::SpPrepExec), [int(None, true), text(declared), text(sql)].into_iter().chain(values()).collect(), vec![(0, 1), (4, 11), (6, 21)]),
            (special(SpecialProcId::SpExecute), [int(Some(1), false)].into_iter().chain(values()).collect(), vec![(2, 11), (4, 21)]),
            (RpcProc::Named("dbo.saidas".into()), values().into(), vec![(1, 11), (3, 21)]),
            // Só a segunda saída foi pedida, e os nomes vêm fora da ordem da declaração.
            (RpcProc::Named("dbo.saidas".into()), vec![named("@d", int(None, true)), named("@c", int(Some(20), false)), named("@b", int(None, false)),
                named("@a", int(Some(10), false))], vec![(0, 21)]),
            // A saída omitida não toma o lugar da pedida.
            (RpcProc::Named("dbo.opcionais".into()), vec![named("@b", int(None, true))], vec![(0, 20)]),
            // Parâmetros do texto com o nome dos argumentos da procedure de sistema.
            (special(SpecialProcId::SpPrepExec), vec![int(None, true), text("@statement int OUTPUT"), text("SET @statement = 7"), int(None, true)], vec![(0, 2), (3, 7)]),
            (special(SpecialProcId::SpExecute), vec![int(Some(2), false), int(None, true)], vec![(1, 7)]),
            (special(SpecialProcId::SpPrepExec), vec![int(None, true), text("@handle int OUTPUT"), text("SET @handle = 7"), int(None, true)], vec![(0, 3), (3, 7)]),
        ] {
            let request = encode_rpc_request(&RpcRequest { headers: AllHeaders { outstanding_request_count: 1, ..Default::default() }, proc, option_flags: 0, params });
            write_packet_async(&mut stream, PacketType::Rpc as u8, &request).await.unwrap();
            let tokens = scan_tokens(&read_packet_async(&mut stream).await.unwrap().data);
            let outputs: Vec<_> = tokens.iter().filter_map(|token| match token {
                DecodedToken::ReturnValue { ordinal, int_val, .. } => Some((*ordinal, int_val.unwrap())),
                _ => None,
            }).collect();
            assert_eq!(outputs, expected, "{tokens:?}");
        }
        // JSON nulo, sem o recurso negociado no login: volta como nvarchar.
        let json = RpcParam { name: String::new(), status_flags: PARAM_STATUS_BY_REF, sql_type: SqlType::Json, value: SqlValue::Null };
        let request = encode_rpc_request(&RpcRequest { headers: AllHeaders { outstanding_request_count: 1, ..Default::default() },
            proc: RpcProc::Named("dbo.nulo".into()), option_flags: 0, params: vec![json] });
        write_packet_async(&mut stream, PacketType::Rpc as u8, &request).await.unwrap();
        let reply = read_packet_async(&mut stream).await.unwrap().data;
        let token = [TOKEN_RETURNVALUE, 0, 0, 2, b'@', 0, b'x', 0, 1, 0, 0, 0, 0];
        let at = reply.windows(token.len()).position(|bytes| bytes == token).unwrap();
        assert_eq!(reply[at + token.len() + 2], TYPE_NVARCHAR, "{reply:?}");
        shutdown_tx.send(true).unwrap();
        handle.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn test_rpc_sp_executesql_with_result_and_output_param() {
        let (_dir, _engine, addr, shutdown_tx, handle) =
            spawn_test_server("rpc", "RpcPass!123").await;

        let mut stream = TcpStream::connect(addr).await.unwrap();
        let _ = do_prelogin(&mut stream).await;
        let _ = do_login7(&mut stream, "sa", "RpcPass!123", "master").await;

        let rpc_req = RpcRequest {
            headers: AllHeaders {
                transaction_descriptor: [0u8; 8],
                outstanding_request_count: 1,
                total_length: 22,
            },
            proc: RpcProc::Special(SpecialProcId::SpExecuteSql),
            option_flags: 0,
            params: vec![
                RpcParam {
                    name: String::new(),
                    status_flags: 0,
                    sql_type: SqlType::NVarChar { max: Some(4000) },
                    value: SqlValue::String(
                        "SET @out_val = @x * 10; SELECT @x + 5 AS computed;".into(),
                    ),
                },
                RpcParam {
                    name: String::new(),
                    status_flags: 0,
                    sql_type: SqlType::NVarChar { max: Some(4000) },
                    value: SqlValue::String("@x INT, @out_val INT OUTPUT".into()),
                },
                RpcParam {
                    name: "@x".into(),
                    status_flags: 0,
                    sql_type: SqlType::Int,
                    value: SqlValue::I32(7),
                },
                RpcParam {
                    name: "@out_val".into(),
                    status_flags: PARAM_STATUS_BY_REF,
                    sql_type: SqlType::Int,
                    value: SqlValue::Null,
                },
            ],
        };

        let wire = encode_rpc_request(&rpc_req);
        write_packet_async(&mut stream, PacketType::Rpc as u8, &wire)
            .await
            .unwrap();
        let reply = read_packet_async(&mut stream).await.unwrap();
        let tokens = scan_tokens(&reply.data);

        assert!(
            tokens.iter().any(|t| matches!(t, DecodedToken::ColMeta { col_count: 1, .. })),
            "expected result set metadata: {:?}",
            tokens
        );
        assert!(tokens.iter().any(|t| matches!(t, DecodedToken::Row)));
        assert!(tokens.iter().any(|t| matches!(t, DecodedToken::ReturnStatus(0))));
        assert!(
            tokens.iter().any(|t| matches!(
                t,
                DecodedToken::ReturnValue { ordinal: 3, name, int_val: Some(70) } if name == "@out_val"
            )),
            "expected RETURNVALUE @out_val = 70, got {:?}",
            tokens
        );
        assert!(
            tokens.iter().any(|t| matches!(t, DecodedToken::Done { token: TOKEN_DONEPROC, .. })),
            "expected DONEPROC token: {:?}",
            tokens
        );

        let _ = shutdown_tx.send(true);
        handle.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn test_transaction_manager_begin_commit_rollback_and_disconnect_cleanup() {
        let (_dir, engine, addr, shutdown_tx, handle) =
            spawn_test_server("tm", "TmPass!123").await;

        let mut stream = TcpStream::connect(addr).await.unwrap();
        let _ = do_prelogin(&mut stream).await;
        let _ = do_login7(&mut stream, "sa", "TmPass!123", "master").await;

        let _ = send_sql_batch(&mut stream, "CREATE TABLE accounts (id INT PRIMARY KEY, bal INT);").await;

        // 1. BEGIN via TransactionManager (0x0F) -> INSERT -> COMMIT via TransactionManager
        let begin_req = TransactionManagerRequest {
            headers: AllHeaders {
                transaction_descriptor: [0u8; 8],
                outstanding_request_count: 1,
                total_length: 22,
            },
            request_type: TmRequestType::BeginXact,
            isolation_level: Some(IsolationLevel::ReadCommitted),
            name: None,
            flags: 0,
            chained_begin_isolation: None,
            chained_begin_name: None,
            payload: Vec::new(),
        };
        write_packet_async(
            &mut stream,
            PacketType::TransactionManager as u8,
            &encode_transaction_manager(&begin_req),
        )
        .await
        .unwrap();
        let begin_reply = read_packet_async(&mut stream).await.unwrap();
        let begin_tokens = scan_tokens(&begin_reply.data);
        assert!(begin_tokens.iter().any(|t| matches!(
            t,
            DecodedToken::EnvChange { env_type, .. } if *env_type == ENVCHANGE_BEGIN_TRAN
        )));

        let _ = send_sql_batch(&mut stream, "INSERT INTO accounts VALUES (1, 100);").await;

        let commit_req = TransactionManagerRequest {
            headers: AllHeaders {
                transaction_descriptor: [0u8; 8],
                outstanding_request_count: 1,
                total_length: 22,
            },
            request_type: TmRequestType::CommitXact,
            isolation_level: None,
            name: None,
            flags: 0,
            chained_begin_isolation: None,
            chained_begin_name: None,
            payload: Vec::new(),
        };
        write_packet_async(
            &mut stream,
            PacketType::TransactionManager as u8,
            &encode_transaction_manager(&commit_req),
        )
        .await
        .unwrap();
        let commit_reply = read_packet_async(&mut stream).await.unwrap();
        let commit_tokens = scan_tokens(&commit_reply.data);
        assert!(commit_tokens.iter().any(|t| matches!(
            t,
            DecodedToken::EnvChange { env_type, .. } if *env_type == ENVCHANGE_COMMIT_TRAN
        )));

        // 2. BEGIN -> INSERT -> ROLLBACK via TransactionManager (0x0E MS-TDS spec type too!)
        write_packet_async(
            &mut stream,
            cassql_tds::PACKET_TYPE_TRANSACTION_MANAGER_SPEC,
            &encode_transaction_manager(&begin_req),
        )
        .await
        .unwrap();
        let _ = read_packet_async(&mut stream).await.unwrap();
        let _ = send_sql_batch(&mut stream, "INSERT INTO accounts VALUES (2, 200);").await;

        let rb_req = TransactionManagerRequest {
            headers: AllHeaders {
                transaction_descriptor: [0u8; 8],
                outstanding_request_count: 1,
                total_length: 22,
            },
            request_type: TmRequestType::RollbackXact,
            isolation_level: None,
            name: None,
            flags: 0,
            chained_begin_isolation: None,
            chained_begin_name: None,
            payload: Vec::new(),
        };
        write_packet_async(
            &mut stream,
            cassql_tds::PACKET_TYPE_TRANSACTION_MANAGER_SPEC,
            &encode_transaction_manager(&rb_req),
        )
        .await
        .unwrap();
        let rb_reply = read_packet_async(&mut stream).await.unwrap();
        let rb_tokens = scan_tokens(&rb_reply.data);
        assert!(rb_tokens.iter().any(|t| matches!(
            t,
            DecodedToken::EnvChange { env_type, .. } if *env_type == ENVCHANGE_ROLLBACK_TRAN
        )));

        // 3. Start uncommitted txn and abruptly drop socket -> server must rollback on disconnect!
        write_packet_async(
            &mut stream,
            PacketType::TransactionManager as u8,
            &encode_transaction_manager(&begin_req),
        )
        .await
        .unwrap();
        let _ = read_packet_async(&mut stream).await.unwrap();
        let _ = send_sql_batch(&mut stream, "INSERT INTO accounts VALUES (3, 300);").await;
        drop(stream);

        // Give server a moment to observe EOF and close session
        tokio::time::sleep(Duration::from_millis(100)).await;

        // Verify via fresh session that ONLY committed row (1, 100) exists
        let mut check_sess = engine.new_session();
        let res = engine
            .execute_in_session(&mut check_sess, "SELECT id, bal FROM accounts ORDER BY id")
            .unwrap();
        engine.close_session(&mut check_sess);
        assert_eq!(res.result_sets.len(), 1);
        assert_eq!(res.result_sets[0].rows.len(), 1);
        assert_eq!(res.result_sets[0].rows[0][0], SqlValue::I32(1));
        assert_eq!(res.result_sets[0].rows[0][1], SqlValue::I32(100));

        let _ = shutdown_tx.send(true);
        handle.await.unwrap().unwrap();
    }

    /// A vítima de deadlock recebe o aviso de fim da transação junto com o erro: 1205 fora de TRY, 3998 quando o CATCH não a desfaz.
    #[tokio::test]
    async fn vitima_de_deadlock_recebe_o_fim_da_transacao() {
        let (_dir, engine, addr, shutdown_tx, handle) = spawn_test_server("deadlock", "DeadPass!123").await;
        let mut streams = Vec::new();
        for _ in 0..2 {
            let mut stream = TcpStream::connect(addr).await.unwrap();
            let _ = do_prelogin(&mut stream).await;
            let _ = do_login7(&mut stream, "sa", "DeadPass!123", "master").await;
            streams.push(stream);
        }
        let (mut victim, mut other) = (streams.pop().unwrap(), streams.pop().unwrap());
        let _ = send_sql_batch(&mut victim, "CREATE TABLE p(id int NOT NULL PRIMARY KEY)").await;
        for (sql, number) in [("INSERT p VALUES (1)", 1205), ("BEGIN TRY INSERT p VALUES (1) END TRY BEGIN CATCH SELECT XACT_STATE() END CATCH", 3998)] {
            let _ = send_sql_batch(&mut victim, "DELETE p; BEGIN TRANSACTION; INSERT p VALUES (2)").await;
            // Mudou mais linhas: a vítima é sempre a outra conexão.
            let _ = send_sql_batch(&mut other, "BEGIN TRANSACTION; INSERT p VALUES (1), (10), (11)").await;
            let waiting = tokio::spawn(async move {
                let reply = send_sql_batch(&mut other, "INSERT p VALUES (2)").await;
                (other, reply)
            });
            tokio::time::timeout(Duration::from_secs(60), async {
                loop {
                    let locks = engine.txn.lock().unwrap().lock_manager().clone();
                    if locks.active_locks().iter().any(|lock| format!("{:?}", lock.status) != "Grant") { break; }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            }).await.expect("a outra conexão na fila");
            let tokens = scan_tokens(&send_sql_batch(&mut victim, sql).await.data);
            assert!(tokens.iter().any(|t| matches!(t, DecodedToken::EnvChange { env_type, .. } if *env_type == ENVCHANGE_ROLLBACK_TRAN)), "{sql}: {tokens:?}");
            assert!(tokens.iter().any(|t| matches!(t, DecodedToken::Error { number: n, .. } if *n == number)), "{sql}: {tokens:?}");
            // A outra anda com a conexão da vítima ainda aberta.
            let (stream, reply) = tokio::time::timeout(Duration::from_secs(2), waiting).await.expect("a outra conexão anda").unwrap();
            other = stream;
            assert!(!scan_tokens(&reply.data).iter().any(|t| matches!(t, DecodedToken::Error { .. })), "{sql}");
            let _ = send_sql_batch(&mut other, "COMMIT").await;
        }
        drop((victim, other));
        let _ = shutdown_tx.send(true);
        handle.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn test_use_database_print_and_savepoint_tm() {
        let (_dir, _engine, addr, shutdown_tx, handle) =
            spawn_test_server("use_sp", "SavePass!123").await;

        let mut stream = TcpStream::connect(addr).await.unwrap();
        let _ = do_prelogin(&mut stream).await;
        let _ = do_login7(&mut stream, "sa", "SavePass!123", "master").await;

        // CREATE DATABASE + USE emits ENVCHANGE(Database) and INFO(5701)
        let _ = send_sql_batch(&mut stream, "CREATE DATABASE appdb;").await;
        let use_reply = send_sql_batch(&mut stream, "USE appdb; PRINT N'hello from appdb';").await;
        let use_tokens = scan_tokens(&use_reply.data);
        assert!(use_tokens.iter().any(|t| matches!(
            t,
            DecodedToken::EnvChange { env_type, new_val_len }
                if *env_type == ENVCHANGE_DATABASE && *new_val_len == 5
        )));
        assert!(use_tokens.iter().any(|t| matches!(
            t,
            DecodedToken::Info { number: 5701, message } if message.contains("appdb")
        )));
        assert!(use_tokens.iter().any(|t| matches!(
            t,
            DecodedToken::Info { message, .. } if message == "hello from appdb"
        )));

        // Savepoint via TransactionManager: BEGIN -> INSERT 1 -> SAVE sp1 -> INSERT 2 -> ROLLBACK sp1 -> COMMIT
        let _ = send_sql_batch(&mut stream, "CREATE TABLE log_tbl (id INT PRIMARY KEY);").await;

        let hdr = AllHeaders {
            transaction_descriptor: [0u8; 8],
            outstanding_request_count: 1,
            total_length: 22,
        };
        let begin_tm = TransactionManagerRequest {
            headers: hdr.clone(),
            request_type: TmRequestType::BeginXact,
            isolation_level: None,
            name: None,
            flags: 0,
            chained_begin_isolation: None,
            chained_begin_name: None,
            payload: Vec::new(),
        };
        write_packet_async(
            &mut stream,
            PacketType::TransactionManager as u8,
            &encode_transaction_manager(&begin_tm),
        )
        .await
        .unwrap();
        let _ = read_packet_async(&mut stream).await.unwrap();

        let _ = send_sql_batch(&mut stream, "INSERT INTO log_tbl VALUES (1);").await;

        let save_tm = TransactionManagerRequest {
            headers: hdr.clone(),
            request_type: TmRequestType::SaveXact,
            isolation_level: None,
            name: Some("sp1".into()),
            flags: 0,
            chained_begin_isolation: None,
            chained_begin_name: None,
            payload: Vec::new(),
        };
        write_packet_async(
            &mut stream,
            PacketType::TransactionManager as u8,
            &encode_transaction_manager(&save_tm),
        )
        .await
        .unwrap();
        let save_reply = read_packet_async(&mut stream).await.unwrap();
        let save_tokens = scan_tokens(&save_reply.data);
        assert!(!save_tokens.iter().any(|t| matches!(t, DecodedToken::Error { .. })));

        let _ = send_sql_batch(&mut stream, "INSERT INTO log_tbl VALUES (2);").await;

        let rb_sp_tm = TransactionManagerRequest {
            headers: hdr.clone(),
            request_type: TmRequestType::RollbackXact,
            isolation_level: None,
            name: Some("sp1".into()),
            flags: 0,
            chained_begin_isolation: None,
            chained_begin_name: None,
            payload: Vec::new(),
        };
        write_packet_async(
            &mut stream,
            PacketType::TransactionManager as u8,
            &encode_transaction_manager(&rb_sp_tm),
        )
        .await
        .unwrap();
        let _ = read_packet_async(&mut stream).await.unwrap();

        let commit_tm = TransactionManagerRequest {
            headers: hdr,
            request_type: TmRequestType::CommitXact,
            isolation_level: None,
            name: None,
            flags: 0,
            chained_begin_isolation: None,
            chained_begin_name: None,
            payload: Vec::new(),
        };
        write_packet_async(
            &mut stream,
            PacketType::TransactionManager as u8,
            &encode_transaction_manager(&commit_tm),
        )
        .await
        .unwrap();
        let _ = read_packet_async(&mut stream).await.unwrap();

        // Only row (1) should remain!
        let sel_reply = send_sql_batch(&mut stream, "SELECT id FROM log_tbl ORDER BY id;").await;
        let sel_tokens = scan_tokens(&sel_reply.data);
        assert_eq!(
            sel_tokens.iter().filter(|t| matches!(t, DecodedToken::Row)).count(),
            1
        );

        let _ = shutdown_tx.send(true);
        handle.await.unwrap().unwrap();
    }

    /// Cancelar do cliente: ele recebe a transação que o lote abriu ou que o cancelamento desfez, e a conexão segue sem erro pendente.
    #[tokio::test]
    async fn cancelamento_avisa_a_mudanca_de_transacao() {
        let (_dir, engine, addr, shutdown_tx, handle) = spawn_test_server("cancelar", "CancelPass!123").await;
        // O cancelamento é por spid no processo inteiro: longe dos spids que os testes em paralelo usam.
        for _ in 0..1000 { engine.close_session(&mut engine.new_session()); }
        let mut stream = TcpStream::connect(addr).await.unwrap();
        let _ = do_prelogin(&mut stream).await;
        let _ = do_login7(&mut stream, "sa", "CancelPass!123", "master").await;
        const W: &str = "WAITFOR DELAY '00:00:20'";
        for (before, sql, rpc, env, commit_ok) in [
            ("SET XACT_ABORT ON; BEGIN TRANSACTION", W.to_string(), false, ENVCHANGE_ROLLBACK_TRAN, false),
            ("SET XACT_ABORT ON; BEGIN TRANSACTION", W.to_string(), true, ENVCHANGE_ROLLBACK_TRAN, false),
            ("SET XACT_ABORT OFF", format!("BEGIN TRANSACTION; {W}"), false, ENVCHANGE_BEGIN_TRAN, true),
        ] {
            let case = format!("{before} | {sql} | rpc {rpc}");
            let _ = send_sql_batch(&mut stream, before).await;
            let (ptype, payload) = if rpc {
                (PacketType::Rpc, encode_rpc_request(&RpcRequest {
                    headers: AllHeaders { transaction_descriptor: [0u8; 8], outstanding_request_count: 1, total_length: 22 },
                    proc: RpcProc::Special(SpecialProcId::SpExecuteSql),
                    option_flags: 0,
                    params: vec![RpcParam {
                        name: String::new(),
                        status_flags: 0,
                        sql_type: SqlType::NVarChar { max: Some(4000) },
                        value: SqlValue::String(sql.as_str().into()),
                    }],
                }))
            } else {
                let mut payload = encode_all_headers([0u8; 8], 1);
                payload.extend(sql.encode_utf16().flat_map(u16::to_le_bytes));
                (PacketType::SqlBatch, payload)
            };
            write_packet_async(&mut stream, ptype as u8, &payload).await.unwrap();
            tokio::time::sleep(Duration::from_millis(500)).await;
            write_packet_async(&mut stream, PacketType::Attention as u8, &[]).await.unwrap();
            let reply = tokio::time::timeout(Duration::from_secs(10), read_packet_async(&mut stream)).await.expect("cancelado").unwrap();
            let tokens = scan_tokens(&reply.data);
            assert!(matches!(tokens.last(), Some(DecodedToken::Done { status, .. }) if status & cassql_tds::DONE_ATTN != 0), "{case}: {tokens:?}");
            assert!(tokens.iter().any(|t| matches!(t, DecodedToken::EnvChange { env_type, .. } if *env_type == env)), "{case}: {tokens:?}");
            let tokens = scan_tokens(&send_sql_batch(&mut stream, "IF @@ERROR <> 0 RAISERROR('erro pendente', 16, 1)").await.data);
            assert!(!tokens.iter().any(|t| matches!(t, DecodedToken::Error { .. })), "{case}: {tokens:?}");
            let tokens = scan_tokens(&send_sql_batch(&mut stream, "COMMIT").await.data);
            assert_eq!(!tokens.iter().any(|t| matches!(t, DecodedToken::Error { .. })), commit_ok, "{case}: {tokens:?}");
        }
        drop(stream);
        let _ = shutdown_tx.send(true);
        handle.await.unwrap().unwrap();
    }

    /// Erro numa procedure por RPC com XACT_ABORT ON: o aviso de que a transação acabou vai junto, e a conexão segue.
    #[tokio::test]
    async fn erro_por_rpc_com_xact_abort_avisa_o_fim_da_transacao() {
        let (_dir, _engine, addr, shutdown_tx, handle) = spawn_test_server("xactrpc", "XactPass!123").await;
        let mut stream = TcpStream::connect(addr).await.unwrap();
        let _ = do_prelogin(&mut stream).await;
        let _ = do_login7(&mut stream, "sa", "XactPass!123", "master").await;
        for sql in ["CREATE TABLE u(id int NOT NULL PRIMARY KEY)", "INSERT u VALUES (1)", "CREATE PROCEDURE p AS INSERT u VALUES (2); INSERT u VALUES (1)"] {
            let _ = send_sql_batch(&mut stream, sql).await;
        }
        for (xact_abort, ended) in [("ON", true), ("OFF", false)] {
            let _ = send_sql_batch(&mut stream, &format!("SET XACT_ABORT {xact_abort}; BEGIN TRANSACTION")).await;
            let rpc = encode_rpc_request(&RpcRequest {
                headers: AllHeaders { transaction_descriptor: [0u8; 8], outstanding_request_count: 1, total_length: 22 },
                proc: RpcProc::Named("p".into()),
                option_flags: 0,
                params: Vec::new(),
            });
            write_packet_async(&mut stream, PacketType::Rpc as u8, &rpc).await.unwrap();
            let tokens = scan_tokens(&read_packet_async(&mut stream).await.unwrap().data);
            assert!(tokens.iter().any(|t| matches!(t, DecodedToken::Error { number: 2627, .. })), "{xact_abort}: {tokens:?}");
            let notices = tokens.iter().filter(|t| matches!(t, DecodedToken::EnvChange { env_type, .. } if *env_type == ENVCHANGE_ROLLBACK_TRAN)).count();
            assert_eq!(notices, usize::from(ended), "{xact_abort}: {tokens:?}");
            let tokens = scan_tokens(&send_sql_batch(&mut stream, "ROLLBACK").await.data);
            assert_eq!(tokens.iter().any(|t| matches!(t, DecodedToken::Error { number: 3903, .. })), ended, "{xact_abort}: {tokens:?}");
        }
        drop(stream);
        let _ = shutdown_tx.send(true);
        handle.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn test_max_connections_enforcement_and_generic_duplex_stream() {
        let dir = TempDataDir::new("maxconn");
        let engine = Arc::new(Engine::open(dir.0.clone()).unwrap());
        engine.auth.alter_login_password("sa", "MaxPass!123").unwrap();

        // 1. Verify generic handle_connection works over non-TCP tokio::io::duplex
        {
            let (mut client, mut server_side) = tokio::io::duplex(16 * 1024);
            let (tx, rx) = watch::channel(false);
            let eng = engine.clone();
            let srv_task = tokio::spawn(async move {
                handle_connection(&mut server_side, eng, ConnectionContext::default(), rx).await
            });

            let pre_req = encode_prelogin_response_full(
                PreLoginVersion::SQL_SERVER_2025,
                EncryptionMode::NotSup,
                "",
                0,
                false,
            );
            write_packet_async(&mut client, PacketType::PreLogin as u8, &pre_req)
                .await
                .unwrap();
            let pre_resp = read_packet_async(&mut client).await.unwrap();
            assert_eq!(parse_prelogin(&pre_resp.data).unwrap().encryption, EncryptionMode::NotSup);

            let _ = tx.send(true);
            drop(client);
            srv_task.await.unwrap().unwrap();
        }

        // 2. Verify max_connections=1 rejects a second concurrent TCP client until the first disconnects
        let cfg = TdsServerConfig {
            listen_addr: "127.0.0.1".to_string(),
            port: 0,
            max_connections: 1,
            tls_cert_path: None,
            tls_key_path: None,
            require_auth: true,
            ..TdsServerConfig::default()
        };
        let (server, addr) = TdsServer::bind(engine.clone(), cfg).await.unwrap();
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let handle = tokio::spawn(async move { server.run_until_shutdown(shutdown_rx).await });

        let mut c1 = TcpStream::connect(addr).await.unwrap();
        let _ = do_prelogin(&mut c1).await;
        let _ = do_login7(&mut c1, "sa", "MaxPass!123", "master").await;

        // Second client is accepted by OS backlog and immediately dropped by semaphore check
        let mut c2 = TcpStream::connect(addr).await.unwrap();
        let pre_req = encode_prelogin_response_full(
            PreLoginVersion::SQL_SERVER_2025,
            EncryptionMode::NotSup,
            "",
            0,
            false,
        );
        let _ = write_packet_async(&mut c2, PacketType::PreLogin as u8, &pre_req).await;
        assert!(read_packet_async(&mut c2).await.is_err());

        // Release c1 -> permit freed -> c3 succeeds
        drop(c1);
        tokio::time::sleep(Duration::from_millis(50)).await;

        let mut c3 = TcpStream::connect(addr).await.unwrap();
        let pre3 = do_prelogin(&mut c3).await;
        assert_eq!(pre3.encryption, EncryptionMode::NotSup);

        let _ = shutdown_tx.send(true);
        handle.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn test_rpc_dml_doneinproc_rowcount_and_txn_envchange() {
        let (_dir, _engine, addr, shutdown_tx, handle) =
            spawn_test_server("rpc_dml", "RpcDml!123").await;

        let mut stream = TcpStream::connect(addr).await.unwrap();
        let _ = do_prelogin(&mut stream).await;
        let _ = do_login7(&mut stream, "sa", "RpcDml!123", "master").await;

        let _ = send_sql_batch(
            &mut stream,
            "CREATE TABLE products (sku NVARCHAR(20) PRIMARY KEY, price INT); INSERT INTO products VALUES (N'SKU-1', 100);",
        )
        .await;

        let hdr = AllHeaders {
            transaction_descriptor: [0u8; 8],
            outstanding_request_count: 1,
            total_length: 22,
        };

        // 1. sp_prepexec UPDATE affecting 1 row must emit DONEINPROC(DONE_COUNT | DONE_MORE, rowcount=1)
        //    BEFORE RETURNSTATUS, RETURNVALUE(@handle), and DONEPROC(DONE_FINAL, 0)
        let prepexec_req = RpcRequest {
            headers: hdr.clone(),
            proc: RpcProc::Special(SpecialProcId::SpPrepExec),
            option_flags: 0,
            params: vec![
                RpcParam {
                    name: "@handle".into(),
                    status_flags: PARAM_STATUS_BY_REF,
                    sql_type: SqlType::Int,
                    value: SqlValue::Null,
                },
                RpcParam {
                    name: String::new(),
                    status_flags: 0,
                    sql_type: SqlType::NVarChar { max: Some(4000) },
                    value: SqlValue::String("@p0 INT, @p1 NVARCHAR(20)".into()),
                },
                RpcParam {
                    name: String::new(),
                    status_flags: 0,
                    sql_type: SqlType::NVarChar { max: Some(4000) },
                    value: SqlValue::String(
                        "UPDATE products SET price = @p0 WHERE sku = @p1".into(),
                    ),
                },
                RpcParam {
                    name: "@p0".into(),
                    status_flags: 0,
                    sql_type: SqlType::Int,
                    value: SqlValue::I32(250),
                },
                RpcParam {
                    name: "@p1".into(),
                    status_flags: 0,
                    sql_type: SqlType::NVarChar { max: Some(20) },
                    value: SqlValue::String("SKU-1".into()),
                },
            ],
        };
        write_packet_async(
            &mut stream,
            PacketType::Rpc as u8,
            &encode_rpc_request(&prepexec_req),
        )
        .await
        .unwrap();
        let reply1 = read_packet_async(&mut stream).await.unwrap();
        let tokens1 = scan_tokens(&reply1.data);

        let doneinproc_pos = tokens1
            .iter()
            .position(|t| {
                matches!(
                    t,
                    DecodedToken::Done {
                        token: TOKEN_DONEINPROC,
                        status,
                        rowcount: 1,
                    } if (*status & (DONE_COUNT | DONE_MORE)) == (DONE_COUNT | DONE_MORE)
                )
            })
            .unwrap_or_else(|| panic!("expected DONEINPROC(DONE_COUNT|DONE_MORE, 1), got {:?}", tokens1));
        let retstatus_pos = tokens1
            .iter()
            .position(|t| matches!(t, DecodedToken::ReturnStatus(0)))
            .expect("expected RETURNSTATUS(0)");
        let doneproc_pos = tokens1
            .iter()
            .position(|t| {
                matches!(
                    t,
                    DecodedToken::Done {
                        token: TOKEN_DONEPROC,
                        status,
                        rowcount: 0,
                    } if (*status & DONE_COUNT) == 0
                )
            })
            .unwrap_or_else(|| panic!("expected DONEPROC(DONE_FINAL, 0), got {:?}", tokens1));

        assert!(doneinproc_pos < retstatus_pos);
        assert!(retstatus_pos < doneproc_pos);

        // Extract prepared handle for sp_execute test
        let handle_id = tokens1
            .iter()
            .find_map(|t| match t {
                DecodedToken::ReturnValue { int_val: Some(v), .. } => Some(*v),
                _ => None,
            })
            .expect("expected prepared handle RETURNVALUE");

        // 2. sp_execute UPDATE matching 0 rows must still emit DONEINPROC(DONE_COUNT | DONE_MORE, rowcount=0)
        let exec_zero_req = RpcRequest {
            headers: hdr.clone(),
            proc: RpcProc::Special(SpecialProcId::SpExecute),
            option_flags: 0,
            params: vec![
                RpcParam {
                    name: String::new(),
                    status_flags: 0,
                    sql_type: SqlType::Int,
                    value: SqlValue::I32(handle_id),
                },
                RpcParam {
                    name: "@p0".into(),
                    status_flags: 0,
                    sql_type: SqlType::Int,
                    value: SqlValue::I32(999),
                },
                RpcParam {
                    name: "@p1".into(),
                    status_flags: 0,
                    sql_type: SqlType::NVarChar { max: Some(20) },
                    value: SqlValue::String("NO-SUCH-SKU".into()),
                },
            ],
        };
        write_packet_async(
            &mut stream,
            PacketType::Rpc as u8,
            &encode_rpc_request(&exec_zero_req),
        )
        .await
        .unwrap();
        let reply2 = read_packet_async(&mut stream).await.unwrap();
        let tokens2 = scan_tokens(&reply2.data);
        assert!(
            tokens2.iter().any(|t| matches!(
                t,
                DecodedToken::Done {
                    token: TOKEN_DONEINPROC,
                    status,
                    rowcount: 0,
                } if (*status & (DONE_COUNT | DONE_MORE)) == (DONE_COUNT | DONE_MORE)
            )),
            "expected DONEINPROC(DONE_COUNT|DONE_MORE, 0) for 0-row UPDATE, got {:?}",
            tokens2
        );

        // 3. RPC starting a transaction must emit ENVCHANGE(BeginTran) + DONE_INXACT
        let begin_rpc = RpcRequest {
            headers: hdr.clone(),
            proc: RpcProc::Special(SpecialProcId::SpExecuteSql),
            option_flags: 0,
            params: vec![RpcParam {
                name: String::new(),
                status_flags: 0,
                sql_type: SqlType::NVarChar { max: Some(4000) },
                value: SqlValue::String(
                    "BEGIN TRANSACTION; UPDATE products SET price = 300 WHERE sku = N'SKU-1';".into(),
                ),
            }],
        };
        write_packet_async(
            &mut stream,
            PacketType::Rpc as u8,
            &encode_rpc_request(&begin_rpc),
        )
        .await
        .unwrap();
        let reply3 = read_packet_async(&mut stream).await.unwrap();
        let tokens3 = scan_tokens(&reply3.data);
        assert!(
            tokens3.iter().any(|t| matches!(
                t,
                DecodedToken::EnvChange { env_type, new_val_len: 8 }
                    if *env_type == ENVCHANGE_BEGIN_TRAN
            )),
            "expected ENVCHANGE(BeginTran) on RPC transaction start, got {:?}",
            tokens3
        );
        assert!(
            tokens3.iter().any(|t| matches!(
                t,
                DecodedToken::Done {
                    token: TOKEN_DONEINPROC,
                    status,
                    rowcount: 1,
                } if (*status & (DONE_COUNT | DONE_MORE | DONE_INXACT))
                    == (DONE_COUNT | DONE_MORE | DONE_INXACT)
            )),
            "expected DONEINPROC with DONE_INXACT and rowcount=1, got {:?}",
            tokens3
        );

        // 4. With SET NOCOUNT ON, DML RPC does NOT emit DONEINPROC(DONE_COUNT)
        let _ = send_sql_batch(&mut stream, "COMMIT TRANSACTION; SET NOCOUNT ON;").await;
        let nocount_rpc = RpcRequest {
            headers: hdr,
            proc: RpcProc::Special(SpecialProcId::SpExecuteSql),
            option_flags: 0,
            params: vec![RpcParam {
                name: String::new(),
                status_flags: 0,
                sql_type: SqlType::NVarChar { max: Some(4000) },
                value: SqlValue::String("UPDATE products SET price = 350 WHERE sku = N'SKU-1'".into()),
            }],
        };
        write_packet_async(
            &mut stream,
            PacketType::Rpc as u8,
            &encode_rpc_request(&nocount_rpc),
        )
        .await
        .unwrap();
        let reply4 = read_packet_async(&mut stream).await.unwrap();
        let tokens4 = scan_tokens(&reply4.data);
        assert!(
            !tokens4.iter().any(|t| matches!(
                t,
                DecodedToken::Done { token: TOKEN_DONEINPROC, .. }
            )),
            "expected no DONEINPROC under SET NOCOUNT ON, got {:?}",
            tokens4
        );

        let _ = shutdown_tx.send(true);
        handle.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn test_slowloris_handshake_and_idle_timeout_release_permit() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let dir = TempDataDir::new("slowloris");
        let engine = Arc::new(Engine::open(dir.0.clone()).unwrap());
        engine.auth.alter_login_password("sa", "SlowPass!123").unwrap();

        let cfg = TdsServerConfig {
            listen_addr: "127.0.0.1".to_string(),
            port: 0,
            max_connections: 1,
            tls_cert_path: None,
            tls_key_path: None,
            require_auth: true,
            handshake_timeout: Duration::from_millis(150),
            idle_timeout: Some(Duration::from_millis(200)),
            ..TdsServerConfig::default()
        };
        let (server, addr) = TdsServer::bind(engine.clone(), cfg).await.unwrap();
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let handle = tokio::spawn(async move { server.run_until_shutdown(shutdown_rx).await });

        // 1. Silent TCP client (Slowloris before initial peek) times out and frees permit.
        let mut silent = TcpStream::connect(addr).await.unwrap();
        let mut buf = [0u8; 16];
        let n = tokio::time::timeout(Duration::from_secs(2), silent.read(&mut buf))
            .await
            .expect("silent client should be closed by handshake timeout")
            .unwrap_or(0);
        assert_eq!(n, 0, "server must close silent Slowloris socket");
        drop(silent);

        // Give the server task a brief moment to drop the semaphore permit.
        tokio::time::sleep(Duration::from_millis(30)).await;

        // 2. Partial TDS header trickle Slowloris times out during packet read and frees permit.
        let mut trickle = TcpStream::connect(addr).await.unwrap();
        trickle.write_all(&[PacketType::PreLogin as u8, 0x01, 0x00]).await.unwrap();
        let n2 = tokio::time::timeout(Duration::from_secs(2), trickle.read(&mut buf))
            .await
            .expect("trickle client should be closed by handshake timeout")
            .unwrap_or(0);
        assert_eq!(n2, 0, "server must close stalled partial-packet socket");
        drop(trickle);

        tokio::time::sleep(Duration::from_millis(30)).await;

        // 3. Permit was released: a normal client can connect, authenticate, and query,
        //    and then also gets cleanly closed after idle_timeout.
        let mut good = TcpStream::connect(addr).await.unwrap();
        let _ = do_prelogin(&mut good).await;
        let login_reply = do_login7(&mut good, "sa", "SlowPass!123", "master").await;
        assert!(scan_tokens(&login_reply.data)
            .iter()
            .any(|t| matches!(t, DecodedToken::LoginAck)));
        let q = send_sql_batch(&mut good, "SELECT 1 AS ok;").await;
        assert!(scan_tokens(&q.data)
            .iter()
            .any(|t| matches!(t, DecodedToken::Row)));

        // Sit idle past idle_timeout (200ms) -> server closes connection cleanly.
        let n3 = tokio::time::timeout(Duration::from_secs(2), good.read(&mut buf))
            .await
            .expect("idle authenticated client should be closed by idle_timeout")
            .unwrap_or(0);
        assert_eq!(n3, 0, "server must close idle authenticated socket");

        let _ = shutdown_tx.send(true);
        handle.await.unwrap().unwrap();
    }

    /// Servidor em 127.0.0.1 com a escuta extra em 127.0.0.2, na mesma porta. Nenhum IP da rede.
    #[cfg(windows)]
    async fn spawn_with_local_ip(engine: &Arc<Engine>, max_connections: usize) -> (SocketAddr, SocketAddr, watch::Sender<bool>, tokio::task::JoinHandle<CasResult<()>>) {
        let config = TdsServerConfig { port: 0, max_connections, ..TdsServerConfig::default() };
        let (mut server, addr) = TdsServer::bind(engine.clone(), config).await.unwrap();
        server.local_ips = Some(local_ips::Source::Fixed(vec![std::net::Ipv4Addr::new(127, 0, 0, 2)]));
        let (stop, rx) = watch::channel(false);
        let task = tokio::spawn(server.run_until_shutdown(rx));
        (addr, SocketAddr::from(([127, 0, 0, 2], addr.port())), stop, task)
    }

    /// Conecta com origem igual ao destino, como o Windows faz nos IPs da máquina. Espera a escuta extra abrir.
    #[cfg(windows)]
    async fn connect_as_self(to: SocketAddr) -> TcpStream {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        loop {
            let socket = tokio::net::TcpSocket::new_v4().unwrap();
            socket.bind(SocketAddr::new(to.ip(), 0)).unwrap();
            match socket.connect(to).await {
                Ok(stream) => return stream,
                Err(error) => assert!(tokio::time::Instant::now() < deadline, "{to}: {error}"),
            }
        }
    }

    #[cfg(windows)]
    async fn logs_in(stream: &mut TcpStream, user: &str, password: &str) -> bool {
        do_prelogin(stream).await;
        scan_tokens(&do_login7(stream, user, password, "master").await.data).iter().any(|t| matches!(t, DecodedToken::LoginAck))
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn local_ips_somam_limite_bloqueio_e_parada() {
        let dir = TempDataDir::new("local_ips");
        let engine = Arc::new(Engine::open(dir.0.clone()).unwrap());
        engine.auth.alter_login_password("sa", "LocalIp!123").unwrap();

        // o limite de uma conexão soma os dois endereços
        let (main, extra, stop, task) = spawn_with_local_ip(&engine, 1).await;
        for (first, second) in [(main, extra), (extra, main)] {
            let mut one = connect_as_self(first).await;
            assert!(logs_in(&mut one, "sa", "LocalIp!123").await, "{first}");
            let mut two = connect_as_self(second).await;
            let hello = encode_prelogin_response_full(PreLoginVersion::SQL_SERVER_2025, EncryptionMode::NotSup, "", 0, false);
            let _ = write_packet_async(&mut two, PacketType::PreLogin as u8, &hello).await;
            assert!(read_packet_async(&mut two).await.is_err(), "{second} passou do limite");
            drop(one);
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        // a parada derruba a sessão que entrou pelo endereço extra e solta as duas portas
        let mut open = connect_as_self(extra).await;
        assert!(logs_in(&mut open, "sa", "LocalIp!123").await);
        stop.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(10), task).await.expect("o servidor não parou").unwrap().unwrap();
        assert!(read_packet_async(&mut open).await.is_err());
        drop(open);
        for address in [main, extra] {
            std::net::TcpListener::bind(address).unwrap_or_else(|e| panic!("{address} continua preso: {e}"));
        }

        // o bloqueio por tentativas soma os dois endereços
        let (main, extra, stop, task) = spawn_with_local_ip(&engine, 16).await;
        let mut sa = connect_as_self(extra).await;
        assert!(logs_in(&mut sa, "sa", "LocalIp!123").await);
        send_sql_batch(&mut sa, "CREATE LOGIN bia WITH PASSWORD = 'Certa!12345', CHECK_POLICY = ON").await;
        assert!(logs_in(&mut connect_as_self(extra).await, "bia", "Certa!12345").await);
        for to in [main, extra, main, extra, main] {
            assert!(!logs_in(&mut connect_as_self(to).await, "bia", "errada").await);
        }
        for to in [main, extra] {
            assert!(!logs_in(&mut connect_as_self(to).await, "bia", "Certa!12345").await, "{to}: devia estar bloqueada");
        }
        stop.send(true).unwrap();
        task.await.unwrap().unwrap();
    }

    #[cfg(windows)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn enxurrada_recusada_nao_atrasa_o_loopback_nem_gasta_vaga() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        let dir = TempDataDir::new("local_ips_flood");
        let engine = Arc::new(Engine::open(dir.0.clone()).unwrap());
        engine.auth.alter_login_password("sa", "LocalIp!123").unwrap();
        let (main, extra, stop, task) = spawn_with_local_ip(&engine, 1).await;
        drop(connect_as_self(extra).await);
        tokio::time::sleep(Duration::from_millis(200)).await;

        let slowest_login = || async {
            let mut slowest = Duration::ZERO;
            for _ in 0..5 {
                let start = std::time::Instant::now();
                let mut client = connect_as_self(main).await;
                assert!(logs_in(&mut client, "sa", "LocalIp!123").await, "a enxurrada gastou a única vaga");
                slowest = slowest.max(start.elapsed());
                drop(client);
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            slowest
        };
        let calm = slowest_login().await;

        let (attacking, sent) = (Arc::new(AtomicBool::new(true)), Arc::new(AtomicUsize::new(0)));
        let mut strangers = JoinSet::new();
        for _ in 0..8 {
            let (attacking, sent) = (attacking.clone(), sent.clone());
            strangers.spawn(async move {
                while attacking.load(Ordering::Relaxed) {
                    let socket = tokio::net::TcpSocket::new_v4().unwrap();
                    if socket.bind(SocketAddr::from(([127, 0, 0, 1], 0))).is_err() { continue; }
                    // RST também do lado de cá: o teste não deixa portas em TIME_WAIT na máquina
                    if let Ok(stream) = socket.connect(extra).await { let _ = stream.set_zero_linger(); }
                    sent.fetch_add(1, Ordering::Relaxed);
                }
            });
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
        let before = sent.load(Ordering::Relaxed);
        let flooded = slowest_login().await;
        let during = sent.load(Ordering::Relaxed) - before;
        attacking.store(false, Ordering::Relaxed);
        while let Some(done) = strangers.join_next().await { done.unwrap(); }
        println!("logon mais lento em {main}: {calm:?} sem enxurrada, {flooded:?} com {during} conexões recusadas em {extra}");
        assert!(during > 100, "a enxurrada não aconteceu: {during}");
        assert!(flooded < Duration::from_secs(5), "{flooded:?}");
        assert!(logs_in(&mut connect_as_self(extra).await, "sa", "LocalIp!123").await);
        stop.send(true).unwrap();
        task.await.unwrap().unwrap();
    }

    #[cfg(windows)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn parada_fecha_as_escutas_sem_esperar_por_elas() {
        let dir = TempDataDir::new("local_ips_stop");
        let engine = Arc::new(Engine::open(dir.0.clone()).unwrap());
        engine.auth.alter_login_password("sa", "LocalIp!123").unwrap();

        // uma sessão ocupada segura a parada; nesse intervalo ninguém novo é atendido
        let (main, extra, stop, task) = spawn_with_local_ip(&engine, 16).await;
        let mut busy = connect_as_self(extra).await;
        assert!(logs_in(&mut busy, "sa", "LocalIp!123").await);
        let mut batch = encode_all_headers([0u8; 8], 1);
        batch.extend("WAITFOR DELAY '00:00:04'".encode_utf16().flat_map(u16::to_le_bytes));
        write_packet_async(&mut busy, PacketType::SqlBatch as u8, &batch).await.unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        stop.send(true).unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!task.is_finished(), "a sessão ocupada não segurou a parada");
        let attempt = |to: SocketAddr| async move {
            let socket = tokio::net::TcpSocket::new_v4().unwrap();
            socket.bind(SocketAddr::new(to.ip(), 0)).unwrap();
            let mut stream = socket.connect(to).await.ok()?;
            let hello = encode_prelogin_response_full(PreLoginVersion::SQL_SERVER_2025, EncryptionMode::NotSup, "", 0, false);
            write_packet_async(&mut stream, PacketType::PreLogin as u8, &hello).await.ok()?;
            Some(tokio::time::timeout(Duration::from_millis(700), read_packet_async(&mut stream)).await.is_ok_and(|reply| reply.is_ok()))
        };
        let (on_main, on_extra) = tokio::join!(attempt(main), attempt(extra));
        assert_ne!(on_main, Some(true), "{main} atendeu depois do aviso de parada");
        assert_eq!(on_extra, None, "{extra} continuou aberto depois do aviso de parada");
        tokio::time::timeout(Duration::from_secs(10), task).await.expect("o servidor não parou").unwrap().unwrap();
        drop(busy);

        // sem sessões, nem a escuta aberta nem uma consulta de rede travada atrasam o fim
        for source in [local_ips::Source::Fixed(vec![std::net::Ipv4Addr::new(127, 0, 0, 2)]), local_ips::Source::Stuck] {
            let config = TdsServerConfig { port: 0, ..TdsServerConfig::default() };
            let (mut server, _) = TdsServer::bind(engine.clone(), config).await.unwrap();
            server.local_ips = Some(source);
            let (stop, rx) = watch::channel(false);
            let task = tokio::spawn(server.run_until_shutdown(rx));
            tokio::time::sleep(Duration::from_millis(300)).await;
            stop.send(true).unwrap();
            tokio::time::timeout(Duration::from_secs(1), task).await.expect("a parada esperou pelas escutas").unwrap().unwrap();
        }
    }

    /// Só confere a decisão: o servidor não roda, então nenhum IP da rede é aberto.
    #[tokio::test]
    async fn listen_local_ips_respeita_as_travas() {
        let dir = TempDataDir::new("local_ips_gate");
        let engine = Arc::new(Engine::open(dir.0.clone()).unwrap());
        let armed = |listen_local_ips, require_auth| {
            let config = TdsServerConfig { port: 0, listen_local_ips, require_auth, ..TdsServerConfig::default() };
            let engine = engine.clone();
            async move { TdsServer::bind(engine, config).await.unwrap().0.local_ips.is_some() }
        };
        engine.auth.alter_login_password("sa", "CasSQL!Admin2025").unwrap();
        assert!(engine.auth.is_using_default_sa_password());
        assert!(!armed(true, true).await, "senha padrão do sa");
        engine.auth.alter_login_password("sa", "LocalIp!123").unwrap();
        assert!(!armed(false, true).await, "opção desligada");
        assert!(!armed(true, false).await, "--no-auth");
        assert_eq!(armed(true, true).await, cfg!(windows));
    }
}
