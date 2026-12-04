use std::io;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use cassql_core::{CasError, CasResult, ServerConfig};
use cassql_crypto::TlsConfigBuilder;
use cassql_diag::{ConnectionInfo, SessionInfo};
use cassql_exec::{Engine, ExecEvent, ExecResult, SessionState};
use cassql_tds::{
    encode_attention_ack, encode_colmetadata, encode_done_with_status, encode_doneinproc,
    encode_doneproc, encode_envchange_begin_tran, encode_envchange_collation,
    encode_envchange_commit_tran, encode_envchange_database, encode_envchange_packet_size,
    encode_envchange_rollback_tran, encode_error_full, encode_info_full,
    encode_login_ack_full, encode_prelogin_response_full, encode_returnstatus,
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
use cassql_types::SqlValue;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{watch, Semaphore};
use tokio::task::JoinSet;
use tokio_rustls::TlsAcceptor;
use tracing::{debug, info, warn};

const SERVER_NAME: &str = "casSQL";
const SERVER_MAJOR: u8 = 16;
const SERVER_MINOR: u8 = 0;
const SERVER_BUILD: u16 = 1000;
const MIN_NEGOTIATED_PACKET_SIZE: usize = 512;
const MAX_NEGOTIATED_PACKET_SIZE: usize = 32767;
const SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);
/// Default maximum duration allowed for TCP peek, TLS negotiation, PreLogin, and Login7 completion.
pub const DEFAULT_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);
/// Default idle read timeout for authenticated connections waiting for the next client packet.
pub const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(600);

/// Configuration for the asynchronous MS-TDS 7.4/8.0 network server.
#[derive(Debug, Clone)]
pub struct TdsServerConfig {
    pub listen_addr: String,
    pub port: u16,
    pub max_connections: usize,
    pub tls_cert_path: Option<PathBuf>,
    pub tls_key_path: Option<PathBuf>,
    pub require_auth: bool,
    pub handshake_timeout: Duration,
    pub idle_timeout: Option<Duration>,
}

impl Default for TdsServerConfig {
    fn default() -> Self {
        Self {
            listen_addr: "127.0.0.1".to_string(),
            port: 1433,
            max_connections: 100,
            tls_cert_path: None,
            tls_key_path: None,
            require_auth: true,
            handshake_timeout: DEFAULT_HANDSHAKE_TIMEOUT,
            idle_timeout: Some(DEFAULT_IDLE_TIMEOUT),
        }
    }
}

impl TdsServerConfig {
    /// Builds a `TdsServerConfig` from a core `ServerConfig` with authentication enabled by default.
    pub fn from_server_config(cfg: &ServerConfig) -> Self {
        Self {
            listen_addr: cfg.listen_addr.clone(),
            port: cfg.port,
            max_connections: cfg.max_connections,
            tls_cert_path: None,
            tls_key_path: None,
            require_auth: true,
            handshake_timeout: DEFAULT_HANDSHAKE_TIMEOUT,
            idle_timeout: Some(DEFAULT_IDLE_TIMEOUT),
        }
    }
}

/// Per-connection metadata passed into `handle_connection`.
#[derive(Debug, Clone)]
pub struct ConnectionContext {
    pub peer_addr: String,
    pub local_port: u16,
    pub require_auth: bool,
    pub tls_enabled: bool,
    pub tls_supported: bool,
    pub handshake_timeout: Duration,
    pub idle_timeout: Option<Duration>,
}

impl Default for ConnectionContext {
    fn default() -> Self {
        Self {
            peer_addr: "127.0.0.1:0".to_string(),
            local_port: 1433,
            require_auth: true,
            tls_enabled: false,
            tls_supported: false,
            handshake_timeout: DEFAULT_HANDSHAKE_TIMEOUT,
            idle_timeout: Some(DEFAULT_IDLE_TIMEOUT),
        }
    }
}

/// ALPN protocol ID the client offers on a TDS 8.0 strict connection.
pub const TDS8_ALPN: &[u8] = b"tds/8.0";

#[derive(Clone)]
struct TlsAcceptors {
    strict: TlsAcceptor,
    prelogin: TlsAcceptor,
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
    engine: Arc<Engine>,
    config: TdsServerConfig,
    listener: TcpListener,
    local_addr: SocketAddr,
    tls_acceptor: Option<TlsAcceptors>,
    conn_semaphore: Arc<Semaphore>,
    shutdown_tx: watch::Sender<bool>,
}

impl TdsServer {
    /// Binds a new `TdsServer` to `config.listen_addr:config.port` (supports port `0` for ephemeral test binding).
    pub async fn bind(engine: Arc<Engine>, config: TdsServerConfig) -> CasResult<(Self, SocketAddr)> {
        let tls_acceptor = match (&config.tls_cert_path, &config.tls_key_path) {
            (Some(cert), Some(key)) => {
                // P3: TDS 8.0 strict = TLS direto com ALPN "tds/8.0" (MS-TDS 2.1/3.3.5.1);
                // TDS 7.x = TLS 1.2 dentro do PRELOGIN.
                let strict = TlsConfigBuilder::from_files(cert, key)?
                    .with_alpn_protocols(vec![TDS8_ALPN.to_vec()])
                    .build_acceptor()?;
                let prelogin = TlsConfigBuilder::from_files(cert, key)?.with_tls12_only().build_acceptor()?;
                Some(TlsAcceptors { strict, prelogin })
            }
            (None, None) => None,
            _ => {
                return Err(CasError::Invalid(
                    "both tls_cert_path and tls_key_path must be specified to enable TLS".into(),
                ));
            }
        };

        let listener = TcpListener::bind((config.listen_addr.as_str(), config.port))
            .await
            .map_err(CasError::Io)?;
        let local_addr = listener.local_addr().map_err(CasError::Io)?;
        let conn_semaphore = Arc::new(Semaphore::new(config.max_connections.max(1)));
        let (shutdown_tx, _rx) = watch::channel(false);

        info!(
            addr = %local_addr,
            max_connections = config.max_connections,
            tls = tls_acceptor.is_some(),
            require_auth = config.require_auth,
            "casSQL TDS server bound"
        );

        Ok((
            Self {
                engine,
                config,
                listener,
                local_addr,
                tls_acceptor,
                conn_semaphore,
                shutdown_tx,
            },
            local_addr,
        ))
    }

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
        &self.engine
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
        mut shutdown_rx: watch::Receiver<bool>,
    ) -> CasResult<()> {
        let mut internal_rx = self.shutdown_tx.subscribe();
        let mut tasks = JoinSet::new();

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
                accept_res = self.listener.accept() => {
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
                            let engine = self.engine.clone();
                            let tls_acceptor = self.tls_acceptor.clone();
                            let conn_ctx = ConnectionContext {
                                peer_addr: peer_addr.to_string(),
                                local_port: self.local_addr.port(),
                                require_auth: self.config.require_auth,
                                tls_enabled: false,
                                tls_supported: tls_acceptor.is_some(),
                                handshake_timeout: self.config.handshake_timeout,
                                idle_timeout: self.config.idle_timeout,
                            };
                            let conn_shutdown = self.shutdown_tx.subscribe();

                            tasks.spawn(async move {
                                let _permit = permit;
                                debug!(peer = %peer_addr, "Accepted TDS client connection");
                                if let Err(e) = handle_tcp_connection(
                                    stream,
                                    conn_ctx,
                                    engine,
                                    tls_acceptor,
                                    conn_shutdown,
                                )
                                .await
                                {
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
            Some(deadline),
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
            Some(deadline),
        )
        .await;
    }

    // Read first TDS packet on plaintext stream.
    let first_pkt = tokio::select! {
        _ = wait_for_shutdown_watch(&mut shutdown_rx) => return Ok(()),
        res = tokio::time::timeout_at(deadline, read_packet_async(&mut stream)) => match res {
            Ok(Ok(p)) => p,
            Ok(Err(CasError::Io(e))) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(()),
            Ok(Err(e)) => return Err(e),
            Err(_) => return Err(handshake_timeout_err(&ctx.peer_addr, "PreLogin read")),
        },
    };

    if first_pkt.ptype == PacketType::PreLogin as u8 {
        let req = parse_prelogin(&first_pkt.data)?;
        // TYP: com certificado configurado o servidor se comporta como "Force Encryption": ENCRYPT_OFF do
        // cliente (Encrypt=False/Optional) vira ON; so NOT_SUP continua em texto claro.
        let enc_mode = match req.encryption {
            EncryptionMode::On | EncryptionMode::Req => EncryptionMode::On,
            // ENCRYPT_REQ: o cliente passa a cifrar a sessao inteira (nao so o login).
            EncryptionMode::Off => EncryptionMode::Req,
            EncryptionMode::NotSup => EncryptionMode::NotSup,
        };
        let resp = encode_prelogin_response_full(
            PreLoginVersion::SQL_SERVER_2022,
            enc_mode,
            "",
            0,
            false,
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
                    false,
                    Some(deadline),
                )
                .await;
            } else {
                // Standard MS-TDS 7.4 TLS handshake encapsulated in PreLogin (0x12) packets
                let wrapper = TdsPreloginTlsStream::new(stream);
                let mut tls_stream = tokio::select! {
                    _ = wait_for_shutdown_watch(&mut shutdown_rx) => return Ok(()),
                    res = tokio::time::timeout_at(deadline, acceptor.accept(wrapper)) => match res {
                        Ok(Ok(s)) => s,
                        Ok(Err(e)) => return Err(CasError::Protocol(format!("TDS 7.4 PreLogin TLS handshake failed: {}", e))),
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
                    false,
                    Some(deadline),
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
            Some(deadline),
        )
        .await;
    }

    ctx.tls_enabled = false;
    handle_connection_inner(
        &mut stream,
        engine,
        ctx,
        shutdown_rx,
        Some(first_pkt),
        false,
        Some(deadline),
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
    handle_connection_inner(stream, engine, ctx, shutdown_rx, None, false, None).await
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
/// NOTE: vector versao 2 (float16) so quando o motor guardar float16.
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
    handshake_deadline: Option<tokio::time::Instant>,
) -> CasResult<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut state = ConnState::new(prelogin_done);
    let deadline =
        handshake_deadline.unwrap_or_else(|| tokio::time::Instant::now() + ctx.handshake_timeout);
    let outcome = run_packet_loop(
        stream,
        &engine,
        &ctx,
        &mut shutdown_rx,
        &mut state,
        &mut pending_packet,
        deadline,
    )
    .await;

    // Guaranteed session & transaction cleanup on disconnect or error.
    if let Some(mut sess) = state.session.take() {
        debug!(
            spid = sess.session_id,
            peer = %ctx.peer_addr,
            "Closing TDS session and rolling back any uncommitted transaction"
        );
        engine.close_session(&mut sess);
    }

    outcome
}

async fn run_packet_loop<S>(
    stream: &mut S,
    engine: &Arc<Engine>,
    ctx: &ConnectionContext,
    shutdown_rx: &mut watch::Receiver<bool>,
    state: &mut ConnState,
    pending_packet: &mut Option<Packet>,
    handshake_deadline: tokio::time::Instant,
) -> CasResult<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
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
                    res = tokio::time::timeout_at(handshake_deadline, read_packet_async(stream)) => match res {
                        Ok(r) => r,
                        Err(_) => return Err(handshake_timeout_err(&ctx.peer_addr, "PreLogin/Login7 read")),
                    },
                }
            } else if let Some(idle) = ctx.idle_timeout {
                tokio::select! {
                    _ = wait_for_shutdown_watch(shutdown_rx) => {
                        debug!(peer = %ctx.peer_addr, "Closing idle TDS connection due to server shutdown");
                        return Ok(());
                    }
                    res = tokio::time::timeout(idle, read_packet_async(stream)) => match res {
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
                    _ = wait_for_shutdown_watch(shutdown_rx) => {
                        debug!(peer = %ctx.peer_addr, "Closing idle TDS connection due to server shutdown");
                        return Ok(());
                    }
                    res = read_packet_async(stream) => res,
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

        if PacketType::is_transaction_manager(pkt.ptype) {
            if !ensure_authenticated(stream, engine, ctx, state).await? {
                return Ok(());
            }
            handle_transaction_manager_packet(stream, engine, state, &pkt).await?;
            continue;
        }

        match pkt.ptype {
            x if x == PacketType::PreLogin as u8 => {
                handle_prelogin_packet(stream, ctx, state, &pkt).await?;
            }
            x if x == PacketType::Login7 as u8 => {
                let keep_open = handle_login7_packet(stream, engine, ctx, state, &pkt).await?;
                if !keep_open {
                    return Ok(());
                }
            }
            x if x == PacketType::SqlBatch as u8 => {
                if !ensure_authenticated(stream, engine, ctx, state).await? {
                    return Ok(());
                }
                handle_sql_batch_packet(stream, engine, state, &pkt).await?;
            }
            x if x == PacketType::Rpc as u8 => {
                if !ensure_authenticated(stream, engine, ctx, state).await? {
                    return Ok(());
                }
                handle_rpc_packet(stream, engine, state, &pkt).await?;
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
    }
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
    write_packet_with_options_async(
        stream,
        PacketType::TabularResult as u8,
        tokens,
        state.spid(),
        state.packet_size,
    )
    .await?;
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
        let sess = engine.new_session();
        let now = engine.diag.health_snapshot().captured_at;
        engine.diag.register_connection(ConnectionInfo {
            session_id: sess.session_id as i32,
            client_net_address: ctx.peer_addr.clone(),
            local_tcp_port: ctx.local_port,
            protocol_version: format_tds_version(state.negotiated_tds_version),
            encrypt_option: ctx.tls_enabled,
            connect_time: now,
            num_reads: 1,
            num_writes: 0,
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

    let resp = encode_prelogin_response_full(
        PreLoginVersion::SQL_SERVER_2022,
        enc_mode,
        "",
        0,
        false,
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
    Ok(())
}

async fn handle_login7_packet<S>(
    stream: &mut S,
    engine: &Arc<Engine>,
    ctx: &ConnectionContext,
    state: &mut ConnState,
    pkt: &Packet,
) -> CasResult<bool>
where
    S: AsyncWrite + Unpin,
{
    let login = match parse_login7(&pkt.data) {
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

    // FeatureExt (MS-TDS 2.2.6.4): JSONSUPPORT e VECTORSUPPORT sao confirmados; o resto e ignorado, o que a
    // especificacao permite (o cliente desliga o recurso).
    let features = parse_login7_feature_ext(&pkt.data, &login.extension);
    let (wire_caps, feature_ack) = negotiate_features(&features);
    if !features.is_empty() {
        let ids: Vec<String> = features.iter().map(|(id, _)| format!("0x{:02X}", id)).collect();
        debug!(peer = %ctx.peer_addr, features = %ids.join(","), json = wire_caps.json, vector = wire_caps.vector, "LOGIN7 FeatureExt");
    }
    let negotiated_ver = negotiate_tds_version(login.tds_version).unwrap_or(TDS_7_4);
    let requested_pkt_size = if login.packet_size == 0 {
        DEFAULT_PACKET_SIZE
    } else {
        (login.packet_size as usize).clamp(MIN_NEGOTIATED_PACKET_SIZE, MAX_NEGOTIATED_PACKET_SIZE)
    };

    // Authenticate against Engine's AuthManager when authentication is enabled.
    let (auth_login_name, auth_default_db) = if ctx.require_auth {
        match engine.auth.authenticate(&login.username, &login.password) {
            Ok(auth_sess) => (auth_sess.login_name, auth_sess.default_database),
            Err(err) => {
                let (err_num, err_state, err_sev, err_msg) = match &err {
                    // SEC: 18456 state 8 (senha errada), 18470 disabled, 18486 locked, 18488 must change...
                    CasError::Sql { number, message } => (*number, cassql_auth::login_error_state(*number), 14, message.clone()),
                    other => (18456, 1, 14, other.to_string()),
                };
                warn!(
                    peer = %ctx.peer_addr,
                    login = %login.username,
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
        (name, "master".to_string())
    };

    // Close any prior session if client re-issued LOGIN7 on same connection.
    if let Some(mut old_sess) = state.session.take() {
        engine.close_session(&mut old_sess);
    }

    let mut session = engine.new_session();
    session.login_name = auth_login_name;
    if !login.host_name.is_empty() {
        session.host_name = login.host_name.clone();
    }
    if !login.app_name.is_empty() {
        session.app_name = login.app_name.clone();
    }

    let target_db = if !login.database.trim().is_empty() {
        login.database.trim().to_string()
    } else if !auth_default_db.trim().is_empty() {
        auth_default_db
    } else {
        "master".to_string()
    };

    if !target_db.eq_ignore_ascii_case("master") {
        let use_sql = format!("USE [{}]", escape_bracket_ident(&target_db));
        if let Err(e) = engine.execute_in_session_strict(&mut session, &use_sql) {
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
        client_addr: ctx.peer_addr.clone(),
    });
    engine.diag.register_connection(ConnectionInfo {
        session_id: session.session_id as i32,
        client_net_address: ctx.peer_addr.clone(),
        local_tcp_port: ctx.local_port,
        protocol_version: format_tds_version(negotiated_ver),
        encrypt_option: ctx.tls_enabled,
        connect_time: now,
        num_reads: 1,
        num_writes: 0,
    });

    let old_pkt_size = state.packet_size;
    let mut tokens = Vec::new();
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
        SERVER_MAJOR,
        SERVER_MINOR,
        SERVER_BUILD,
    ));
    // FEATUREEXTACK vem depois do LOGINACK e antes do DONE; sem recurso confirmado o token nao e enviado.
    if !feature_ack.is_empty() {
        tokens.extend_from_slice(&encode_feature_ext_ack(&feature_ack));
    }
    state.wire = wire_caps;
    tokens.extend_from_slice(&encode_done_with_status(DONE_FINAL, 0, 0));

    state.negotiated_tds_version = negotiated_ver;
    state.authenticated = true;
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
/// Devolve a sessao, o resultado e se houve ATTENTION. NOTE: a leitura do pacote pode ser descartada se o
/// lote terminar antes; so e seguro porque o cliente nao envia nada alem de ATTENTION durante a execucao.
async fn run_cancelable<S>(
    stream: &mut S,
    engine: &Arc<Engine>,
    mut sess: SessionState,
    job: impl FnOnce(&Engine, &mut SessionState) -> CasResult<ExecResult> + Send + 'static,
) -> CasResult<(SessionState, CasResult<ExecResult>, bool)>
where
    S: AsyncRead + Unpin,
{
    let spid = sess.session_id;
    cassql_types::cancel::clear(spid);
    let eng = engine.clone();
    let mut handle = tokio::task::spawn_blocking(move || {
        let r = job(&eng, &mut sess);
        (sess, r)
    });
    let mut attn = false;
    let joined = loop {
        tokio::select! {
            r = &mut handle => break r,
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
    let (sess, res) = joined.map_err(|e| CasError::Invalid(format!("execution task failed: {}", e)))?;
    Ok((sess, res, attn))
}

async fn handle_sql_batch_packet<S>(
    stream: &mut S,
    engine: &Arc<Engine>,
    state: &mut ConnState,
    pkt: &Packet,
) -> CasResult<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let sql = match parse_sql_batch_full(&pkt.data) {
        Ok(batch) => batch.sql,
        Err(_) => parse_sql_batch(&pkt.data),
    };
    debug!(
        spid = state.spid(),
        sql = %sql,
        "Executing TDS SQL batch"
    );

    let (prev_db, prev_txn, exec_res, attn) = {
        let mut sess = state.session.take().expect("session checked");
        if pkt.reset_connection() {
            reset_session_for_pool(engine, &mut sess, pkt.reset_connection_skip_tran());
        }
        let prev_db = sess.current_db.clone();
        let prev_txn = sess.current_txn;
        let (sess, res, attn) =
            run_cancelable(stream, engine, sess, move |e, s| e.execute_in_session(s, &sql)).await?;
        state.session = Some(sess);
        (prev_db, prev_txn, res, attn)
    };

    if attn {
        // TYP: lote cancelado pelo cliente: so o DONE com ATTN (sem resultado nem erro), como o SQL Server.
        let tokens = encode_attention_ack();
        return write_tabular_response(stream, engine, state, &tokens).await;
    }

    let mut tokens = Vec::new();
    match exec_res {
        Ok(res) => {
            encode_batch_success_tokens(state, &prev_db, prev_txn, &res, &mut tokens);
        }
        Err(err) => {
            debug!(spid = state.spid(), error = %err, "TDS SQL batch failed");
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
    let mut covered: Vec<&String> = events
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
    } else if !has_count && !nocount && res.rows_affected > 0 && res.result_sets.is_empty() {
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

async fn handle_rpc_packet<S>(
    stream: &mut S,
    engine: &Arc<Engine>,
    state: &mut ConnState,
    pkt: &Packet,
) -> CasResult<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let rpc = match parse_rpc(&pkt.data) {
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
        sql = %exec_params.first().map(|p| p.1.to_string_repr()).unwrap_or_default(),
        "Executing TDS RPC"
    );

    let (prev_db, prev_txn, exec_res, attn) = {
        let mut sess = state.session.take().expect("session checked");
        if pkt.reset_connection() {
            reset_session_for_pool(engine, &mut sess, pkt.reset_connection_skip_tran());
        }
        let prev_db = sess.current_db.clone();
        let prev_txn = sess.current_txn;
        let pn = proc_name.clone();
        let (sess, res, attn) =
            run_cancelable(stream, engine, sess, move |e, s| e.execute_rpc(s, &pn, &exec_params)).await?;
        state.session = Some(sess);
        (prev_db, prev_txn, res, attn)
    };

    if attn {
        // TYP: RPC cancelado pelo cliente (SqlCommand.Cancel / botao Cancelar).
        let tokens = encode_attention_ack();
        return write_tabular_response(stream, engine, state, &tokens).await;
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

            for (ordinal, (out_name, out_val)) in res.output_params.iter().enumerate() {
                let declared_type = rpc
                    .params
                    .iter()
                    .find(|p| p.name.eq_ignore_ascii_case(out_name))
                    .map(|p| p.sql_type.clone())
                    .unwrap_or_else(|| wire_type(&infer_sql_type(out_val), state.wire));
                tokens.extend_from_slice(&encode_returnvalue_typed(
                    ordinal as u16,
                    out_name,
                    0x01,
                    &declared_type,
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
            debug!(spid = state.spid(), proc = %proc_name, error = %err, "TDS RPC failed");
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
    let tm_result: CasResult<()> = {
        let sess = state.session.as_mut().expect("session checked");
        match tm.request_type {
            TmRequestType::BeginXact => {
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
    };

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
        (None, Some(tid)) => {
            let desc = allocate_txn_descriptor(Some(tid), &mut state.next_txn_seq);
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
            if message.to_ascii_lowercase().contains("roll") {
                tokens.extend_from_slice(&encode_envchange_rollback_tran(old_desc));
            } else {
                tokens.extend_from_slice(&encode_envchange_commit_tran(old_desc));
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

fn reset_session_for_pool(engine: &Engine, sess: &mut SessionState, skip_tran: bool) {
    if !skip_tran && sess.current_txn.is_some() {
        let _ = engine.execute_in_session_strict(sess, "ROLLBACK TRANSACTION");
    }
    sess.variables.clear();
    sess.temp_tables.clear();
    sess.identity_insert_table = None;
    sess.last_rowcount = 0;
    sess.last_error = 0;
    sess.catch_error = None;
}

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
            write_buf: Vec::new(),
            write_pos: 0,
        }
    }

    fn enable_passthrough(&mut self) {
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

        match self.poll_drain_write_buf(cx) {
            Poll::Pending => return Poll::Pending,
            Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
            Poll::Ready(Ok(())) => {}
        }

        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }

        let chunk_len = buf.len().min(DEFAULT_PACKET_SIZE - PACKET_HEADER_SIZE);
        let pkt_len = (chunk_len + PACKET_HEADER_SIZE) as u16;
        let len_bytes = pkt_len.to_be_bytes();
        self.write_buf.clear();
        self.write_buf.reserve(pkt_len as usize);
        self.write_buf.extend_from_slice(&[
            PacketType::PreLogin as u8,
            STATUS_EOM,
            len_bytes[0],
            len_bytes[1],
            0,
            0,
            1,
            0,
        ]);
        self.write_buf.extend_from_slice(&buf[..chunk_len]);
        self.write_pos = 0;

        let _ = self.poll_drain_write_buf(cx)?;
        Poll::Ready(Ok(chunk_len))
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if !self.passthrough {
            match self.poll_drain_write_buf(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                Poll::Ready(Ok(())) => {}
            }
        }
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if !self.passthrough {
            match self.poll_drain_write_buf(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                Poll::Ready(Ok(())) => {}
            }
        }
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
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

    async fn do_prelogin(stream: &mut TcpStream) -> cassql_tds::PreLoginRequest {
        let req = encode_prelogin_response_full(
            PreLoginVersion::SQL_SERVER_2022,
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
        ReturnValue { name: String, int_val: Option<i32> },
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
                    pos += 2; // ordinal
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
                    out.push(DecodedToken::ReturnValue { name, int_val });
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
            assert_eq!(pre.version, Some(PreLoginVersion::SQL_SERVER_2022));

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
                DecodedToken::ReturnValue { name, int_val: Some(70) } if name == "@out_val"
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
                PreLoginVersion::SQL_SERVER_2022,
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
            PreLoginVersion::SQL_SERVER_2022,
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
}
