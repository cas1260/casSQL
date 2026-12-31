use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;
use std::time::Duration;

use cassql_crypto::Aes256GcmCipher;
use openraft::async_runtime::WatchReceiver;
use openraft::errors::{RPCError, ReplicationClosed, StreamingError, Timeout, Unreachable};
use openraft::network::RPCOption;
use openraft::raft::{AppendEntriesRequest, AppendError, AppendResult, ConflictHint, SnapshotResponse, TransferLeaderRequest, TransferLeaderResponse, VoteRequest, VoteResponse};
use openraft::metrics::RaftMetrics;
use openraft::type_config::alias::{SnapshotOf, WatchReceiverOf};
use openraft::vote::RaftLeaderId;
use openraft::{BasicNode, RaftNetworkFactory, RaftNetworkV2, RPCTypes, Snapshot};
use rustls::pki_types::{CertificateDer, ServerName};
use rustls::{ClientConfig, ServerConfig};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncSeekExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{watch, RwLock, Semaphore};
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::timeout;
use tokio_rustls::{TlsAcceptor, TlsConnector};
use uuid::Uuid;

use crate::disk::{decode, decrypt, encode, encrypt, invalid};
use crate::state::{SnapshotFile, SnapshotManifest, LEGACY_SNAPSHOT_BYTES, SNAPSHOT_CHUNK};
use crate::{Applier, ClusterRaft, LogId, Types, Vote, AEAD_OVERHEAD, MAX_FRAME};

mod admission;
pub(crate) mod rotation;

const MAX_CONNECTIONS: usize = 256;
const HANDSHAKE_LIMIT: Duration = Duration::from_secs(5);
/// Uma pergunta ao líder. Quem lê repete até o próprio prazo, com conexão nova.
const READ_INDEX_LIMIT: Duration = Duration::from_secs(3);
const IDLE_LIMIT: Duration = Duration::from_secs(30);
const SNAPSHOT_LIMIT: Duration = Duration::from_secs(300);
const SNAPSHOT_MIN_RATE: u64 = 2 * 1024 * 1024;
/// A réplica só responde a um envio com entradas depois de ler o lote e do fsync do log dela. No prazo do heartbeat, de cerca de
/// 110 ms, um lote grande ou o disco ocupado estouraria sempre, e as mesmas entradas seriam reenviadas sem fim.
const APPEND_LIMIT: Duration = Duration::from_secs(2);
/// Vazão mínima esperada, em bytes por segundo, para o prazo acompanhar o tamanho do envio.
const APPEND_MIN_RATE: u64 = 2 * 1024 * 1024;
const SNAPSHOT_MANIFEST_LIMIT: usize = 1024 * 1024;
const REQUEST: u8 = 0;
const RESPONSE: u8 = 1;
const CLIENT_PROOF: u8 = 2;
const SERVER_PROOF: u8 = 3;
const SHARD_ALPN: &[u8] = b"cassql-shard/1";
const SHARD_FRAME_LIMIT: usize = 1024 * 1024;
const BROKER_ALPN: &[u8] = b"cassql-broker/1";

fn snapshot_prepare_limit(len: u64) -> Duration {
    SNAPSHOT_LIMIT + Duration::from_secs(len / SNAPSHOT_MIN_RATE)
}

pub fn check_disk_space(path: &Path, needed: u64) -> io::Result<()> {
    require_disk_space(needed, available_disk_bytes(path)?)
}

fn require_disk_space(needed: u64, available: u64) -> io::Result<()> {
    if needed > available {
        return Err(io::Error::new(io::ErrorKind::StorageFull,
            format!("Espaço em disco insuficiente: necessários {needed} bytes, disponíveis {available} bytes.")));
    }
    Ok(())
}

#[cfg(windows)]
fn available_disk_bytes(path: &Path) -> io::Result<u64> {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetDiskFreeSpaceExW(path: *const u16, available: *mut u64, total: *mut u64, free: *mut u64) -> i32;
    }
    let path = path.canonicalize()?;
    let path: Vec<_> = path.as_os_str().encode_wide().chain([0]).collect();
    let mut available = 0;
    // SAFETY: caminho UTF-16 terminado em zero e saída válida durante a chamada.
    if unsafe { GetDiskFreeSpaceExW(path.as_ptr(), &mut available, std::ptr::null_mut(), std::ptr::null_mut()) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(available)
}

#[cfg(unix)]
fn available_disk_bytes(path: &Path) -> io::Result<u64> {
    let result = std::process::Command::new("df").args(["-kP", "."]).env("LC_ALL", "C").current_dir(path).output()?;
    if result.status.success() {
        let text = String::from_utf8_lossy(&result.stdout);
        if let Some(bytes) = text.lines().nth(1).and_then(|line| {
            let fields: Vec<_> = line.split_ascii_whitespace().collect();
            let capacity = fields.iter().position(|field| field.strip_suffix('%').is_some_and(|n| n.parse::<u64>().is_ok()))?;
            let blocks = fields.get(capacity.checked_sub(1)?)?.parse::<i64>().ok()?;
            (blocks.max(0) as u64).checked_mul(1024)
        }) { return Ok(bytes); }
    }
    Err(io::Error::other("Não foi possível medir o espaço livre com df -kP."))
}

#[cfg(not(any(windows, unix)))]
fn available_disk_bytes(_path: &Path) -> io::Result<u64> {
    Err(io::Error::new(io::ErrorKind::Unsupported, "Medição de espaço livre indisponível neste sistema."))
}

struct SnapshotReceiver {
    dir: PathBuf,
    applier: Arc<dyn Applier>,
    slots: Arc<Semaphore>,
}

const EMPTY_LOG_PROBE_INTERVAL: Duration = Duration::from_secs(1);

/// Configuração TLS e identidade de transporte por ID Raft.
#[derive(Clone)]
pub struct PeerTls {
    client: Arc<ClientConfig>,
    server: Arc<ServerConfig>,
    peers: Arc<BTreeMap<u64, (ServerName<'static>, CertificateDer<'static>)>>,
    voters: Arc<BTreeMap<u64, SocketAddr>>,
    local_leaf: Option<[u8; 32]>,
}

impl PeerTls {
    /// O cliente deve validar CA/nome e enviar certificado; o servidor deve exigir e validar o certificado cliente.
    /// Cada ID deve ter uma folha DER exclusiva, usada pelo nó nos dois papéis TLS.
    pub fn new(
        client: Arc<ClientConfig>,
        server: Arc<ServerConfig>,
        peers: BTreeMap<u64, (ServerName<'static>, CertificateDer<'static>)>,
    ) -> io::Result<Self> {
        let mut leaves = BTreeSet::new();
        if peers.values().any(|(_, leaf)| leaf.is_empty() || !leaves.insert(leaf.as_ref())) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "folha TLS Raft ausente ou repetida"));
        }
        Ok(Self { client, server, peers: Arc::new(peers), voters: Arc::default(), local_leaf: None })
    }

    /// Carrega CAs e certificados PEM. O primeiro certificado de cada peer é a folha esperada.
    /// O certificado local e sua cadeia são usados nos dois papéis TLS.
    pub fn from_files(
        ca_file: &Path,
        cert_file: &Path,
        key_file: &Path,
        peers: BTreeMap<u64, (String, PathBuf)>,
    ) -> io::Result<Self> {
        let (client, server, local_leaf) = mutual_tls_identity(ca_file, cert_file, key_file)?;
        let peers = peers.into_iter().map(|(id, (name, path))| {
            Ok((id, tls_peer(name, &path)?))
        }).collect::<io::Result<_>>()?;
        let mut tls = Self::new(Arc::new(client), Arc::new(server), peers)?;
        tls.local_leaf = Some(local_leaf);
        Ok(tls)
    }

    fn peer(&self, id: u64) -> io::Result<&(ServerName<'static>, CertificateDer<'static>)> {
        self.peers.get(&id).ok_or_else(auth_error)
    }

    pub(crate) fn has_identity(&self, id: u64) -> bool {
        self.peers.contains_key(&id)
    }

    pub fn with_replacement_voters(mut self, voters: BTreeMap<u64, SocketAddr>) -> Self {
        self.voters = Arc::new(voters);
        self
    }
}

fn load_chain(path: &Path) -> io::Result<Vec<CertificateDer<'static>>> {
    cassql_crypto::load_certs_from_pem(&std::fs::read_to_string(path)?)
        .map_err(|_| invalid("certificados PEM inválidos"))
}

fn tls_peer(name: String, path: &Path) -> io::Result<(ServerName<'static>, CertificateDer<'static>)> {
    let name = ServerName::try_from(name).map_err(|_| invalid("nome TLS de peer inválido"))?;
    let leaf = load_chain(path)?.into_iter().next().ok_or_else(|| invalid("folha TLS de peer ausente"))?;
    Ok((name, leaf))
}

fn mutual_tls(ca_file: &Path, cert_file: &Path, key_file: &Path) -> io::Result<(ClientConfig, ServerConfig)> {
    mutual_tls_identity(ca_file, cert_file, key_file).map(|(client, server, _)| (client, server))
}

fn mutual_tls_identity(ca_file: &Path, cert_file: &Path, key_file: &Path) -> io::Result<(ClientConfig, ServerConfig, [u8; 32])> {
    let mut roots = rustls::RootCertStore::empty();
    for ca in load_chain(ca_file)? {
        roots.add(ca).map_err(|_| invalid("CA TLS inválida"))?;
    }
    let chain = load_chain(cert_file)?;
    let leaf = Sha256::digest(chain.first().ok_or_else(auth_error)?.as_ref()).into();
    let key = cassql_crypto::load_private_key_from_pem(&std::fs::read_to_string(key_file)?)
        .map_err(|_| invalid("chave PEM inválida"))?;
    let verifier = rustls::server::WebPkiClientVerifier::builder(Arc::new(roots.clone())).build()
        .map_err(|_| invalid("verificador de certificados inválido"))?;
    let client = ClientConfig::builder().with_root_certificates(roots)
        .with_client_auth_cert(chain.clone(), key.clone_key())
        .map_err(|_| invalid("identidade TLS cliente inválida"))?;
    let server = ServerConfig::builder().with_client_cert_verifier(verifier)
        .with_single_cert(chain, key)
        .map_err(|_| invalid("identidade TLS servidora inválida"))?;
    Ok((client, server, leaf))
}

/// Transporte do Broker: reutiliza a validação de CA, nome e folha, com ALPN separado do Raft.
#[derive(Clone)]
pub struct BrokerTransport {
    client: TlsConnector,
    server: TlsAcceptor,
    peers: Arc<BTreeMap<Uuid, ShardEndpoint>>,
}

impl BrokerTransport {
    pub fn open(config: &cassql_core::config::BrokerTransportConfig) -> io::Result<Self> {
        if config.identity.is_empty() || config.peers.len() > 256 || config.peers.iter().any(|(id, peer)| {
            id.is_nil() || peer.address.port() == 0 || peer.address.ip().is_unspecified()
        }) { return Err(invalid("configuração TLS do Broker inválida")); }
        let (mut client, mut server) = mutual_tls(&config.ca_file, &config.cert_file, &config.key_file)?;
        client.alpn_protocols = vec![BROKER_ALPN.to_vec()];
        client.enable_early_data = false;
        server.alpn_protocols = vec![BROKER_ALPN.to_vec()];
        server.max_early_data_size = 0;
        let peers = config.peers.iter().map(|(&id, peer)| {
            let (name, leaf) = tls_peer(peer.server_name.clone(), &peer.cert_file)?;
            Ok((id, ShardEndpoint { address: peer.address, name, leaf }))
        }).collect::<io::Result<_>>()?;
        Ok(Self { client: TlsConnector::from(Arc::new(client)), server: TlsAcceptor::from(Arc::new(server)), peers: Arc::new(peers) })
    }

    pub async fn request(&self, from: Uuid, to: Uuid, address: SocketAddr, frame: &[u8]) -> io::Result<Vec<u8>> {
        let peer = self.peers.get(&to).filter(|peer| peer.address == address).ok_or_else(auth_error)?;
        let mut stream = timeout(HANDSHAKE_LIMIT, async {
            let tcp = TcpStream::connect(peer.address).await?;
            let tls = self.client.connect(peer.name.clone(), tcp).await?;
            verify_tls_leaf(&peer.leaf, tls.get_ref().1.peer_certificates())?;
            if tls.get_ref().1.alpn_protocol() != Some(BROKER_ALPN) { return Err(auth_error()); }
            Ok::<_, io::Error>(tls)
        }).await??;
        timeout(IDLE_LIMIT, async {
            stream.write_all(from.as_bytes()).await?;
            stream.write_all(to.as_bytes()).await?;
            write_shard_frame(&mut stream, frame).await?;
            read_shard_frame(&mut stream).await
        }).await?
    }

    pub async fn receive<F, Fut>(&self, tcp: TcpStream, handle: F) -> io::Result<()>
    where F: FnOnce(Uuid, Uuid, Vec<u8>) -> Fut, Fut: Future<Output = io::Result<Vec<u8>>> {
        let (mut stream, from, to) = timeout(HANDSHAKE_LIMIT, async {
            let mut tls = self.server.accept(tcp).await?;
            if tls.get_ref().1.alpn_protocol() != Some(BROKER_ALPN) { return Err(auth_error()); }
            let mut ids = [0; 32];
            tls.read_exact(&mut ids).await?;
            let from = Uuid::from_slice(&ids[..16]).map_err(|_| auth_error())?;
            let to = Uuid::from_slice(&ids[16..]).map_err(|_| auth_error())?;
            verify_tls_leaf(&self.peers.get(&from).ok_or_else(auth_error)?.leaf, tls.get_ref().1.peer_certificates())?;
            Ok::<_, io::Error>((tls, from, to))
        }).await??;
        timeout(IDLE_LIMIT, async {
            let frame = read_shard_frame(&mut stream).await?;
            let response = handle(from, to, frame).await?;
            write_shard_frame(&mut stream, &response).await
        }).await?
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct ShardPeerId {
    pub group: u64,
    pub node: u64,
}

struct ShardEndpoint {
    address: SocketAddr,
    name: ServerName<'static>,
    leaf: CertificateDer<'static>,
}

/// Canal interno autenticado distinto dos listeners SQL e do consenso Raft.
#[derive(Clone)]
pub struct ShardTransport {
    local: ShardPeerId,
    client: TlsConnector,
    server: TlsAcceptor,
    endpoints: Arc<BTreeMap<ShardPeerId, ShardEndpoint>>,
}

impl ShardTransport {
    pub fn from_files(
        local: ShardPeerId,
        ca_file: &Path,
        cert_file: &Path,
        key_file: &Path,
        peers: BTreeMap<ShardPeerId, (SocketAddr, String, PathBuf)>,
    ) -> io::Result<Self> {
        let (mut client, mut server) = mutual_tls(ca_file, cert_file, key_file)?;
        client.alpn_protocols = vec![SHARD_ALPN.to_vec()];
        client.enable_early_data = false;
        server.alpn_protocols = vec![SHARD_ALPN.to_vec()];
        server.max_early_data_size = 0;
        let endpoints: BTreeMap<_, _> = peers.into_iter().map(|(id, (address, name, path))| {
            if id.group == 0 || id.node == 0 || address.port() == 0 || address.ip().to_canonical().is_unspecified() {
                return Err(invalid("identidade ou endereço de shard inválido"));
            }
            let (name, leaf) = tls_peer(name, &path)?;
            Ok((id, ShardEndpoint { address, name, leaf }))
        }).collect::<io::Result<_>>()?;
        let mut leaves = BTreeSet::new();
        let mut addresses = BTreeSet::new();
        if endpoints.values().any(|peer| {
            !leaves.insert(peer.leaf.as_ref()) || !addresses.insert((peer.address.ip().to_canonical(), peer.address.port()))
        }) {
            return Err(invalid("endereços e folhas TLS devem ser exclusivos por peer de shard"));
        }
        let own = endpoints.get(&local).ok_or_else(auth_error)?;
        verify_tls_leaf(&own.leaf, Some(load_chain(cert_file)?.as_slice()))?;
        Ok(Self { local, client: TlsConnector::from(Arc::new(client)), server: TlsAcceptor::from(Arc::new(server)), endpoints: Arc::new(endpoints) })
    }

    /// `None` indica que o canal não foi estabelecido e nenhum pedido foi enviado.
    /// Um erro após o handshake deixa o resultado do pedido indeterminado.
    pub async fn request(&self, target: ShardPeerId, frame: &[u8]) -> io::Result<Option<Vec<u8>>> {
        let peer = self.endpoints.get(&target).ok_or_else(auth_error)?;
        let Ok(Ok(tcp)) = timeout(HANDSHAKE_LIMIT, TcpStream::connect(peer.address)).await else { return Ok(None); };
        let handshake = timeout(HANDSHAKE_LIMIT, async {
            let tls = self.client.connect(peer.name.clone(), tcp).await?;
            verify_tls_leaf(&peer.leaf, tls.get_ref().1.peer_certificates())?;
            if tls.get_ref().1.alpn_protocol() != Some(SHARD_ALPN) { return Err(auth_error()); }
            Ok::<_, io::Error>(tls)
        }).await;
        let mut stream = match handshake {
            Ok(Ok(stream)) => stream,
            Ok(Err(error)) => { warn_auth(&error); return Ok(None); }
            Err(_) => return Ok(None),
        };
        timeout(IDLE_LIMIT, async {
            for value in [self.local.group, self.local.node, target.group, target.node] {
                stream.write_u64_le(value).await?;
            }
            write_shard_frame(&mut stream, frame).await?;
            read_shard_frame(&mut stream).await
        }).await?.map(Some)
    }

    pub async fn serve<F, Fut>(&self, listener: TcpListener, mut stop: watch::Receiver<bool>, handle: F) -> io::Result<()>
    where
        F: Fn(ShardPeerId, Vec<u8>) -> Fut + Clone + Send + Sync + 'static,
        Fut: Future<Output = io::Result<Vec<u8>>> + Send + 'static,
    {
        let mut tasks = JoinSet::new();
        loop {
            tokio::select! {
                _ = stop.wait_for(|stop| *stop) => break,
                _ = tasks.join_next(), if !tasks.is_empty() => {},
                incoming = listener.accept(), if tasks.len() < MAX_CONNECTIONS => {
                    let (tcp, _) = incoming?;
                    let transport = self.clone();
                    let handle = handle.clone();
                    tasks.spawn(async move {
                        let result = transport.receive_shard(tcp, handle).await;
                        if let Err(error) = result { warn_auth(&error); }
                    });
                }
            }
        }
        tasks.shutdown().await;
        Ok(())
    }

    async fn receive_shard<F, Fut>(&self, tcp: TcpStream, handle: F) -> io::Result<()>
    where
        F: FnOnce(ShardPeerId, Vec<u8>) -> Fut,
        Fut: Future<Output = io::Result<Vec<u8>>>,
    {
        let (mut stream, source) = timeout(HANDSHAKE_LIMIT, async {
            let mut tls = self.server.accept(tcp).await?;
            if tls.get_ref().1.alpn_protocol() != Some(SHARD_ALPN) { return Err(auth_error()); }
            let source = ShardPeerId { group: tls.read_u64_le().await?, node: tls.read_u64_le().await? };
            let target = ShardPeerId { group: tls.read_u64_le().await?, node: tls.read_u64_le().await? };
            if target != self.local { return Err(auth_error()); }
            let peer = self.endpoints.get(&source).ok_or_else(auth_error)?;
            verify_tls_leaf(&peer.leaf, tls.get_ref().1.peer_certificates())?;
            Ok::<_, io::Error>((tls, source))
        }).await??;
        timeout(IDLE_LIMIT, async {
            let frame = read_shard_frame(&mut stream).await?;
            let response = handle(source, frame).await?;
            write_shard_frame(&mut stream, &response).await
        }).await?
    }
}

async fn read_shard_frame(stream: &mut (impl AsyncRead + Unpin)) -> io::Result<Vec<u8>> {
    let size = stream.read_u32_le().await? as usize;
    if !(1..=SHARD_FRAME_LIMIT).contains(&size) { return Err(invalid("tamanho de frame de shard inválido")); }
    let mut frame = vec![0; size];
    stream.read_exact(&mut frame).await?;
    Ok(frame)
}

async fn write_shard_frame(stream: &mut (impl AsyncWrite + Unpin), frame: &[u8]) -> io::Result<()> {
    if !(1..=SHARD_FRAME_LIMIT).contains(&frame.len()) { return Err(invalid("tamanho de frame de shard inválido")); }
    stream.write_u32_le(frame.len() as u32).await?;
    stream.write_all(frame).await?;
    stream.flush().await
}

impl std::fmt::Debug for PeerTls {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PeerTls").field("peer_count", &self.peers.len()).finish_non_exhaustive()
    }
}

#[derive(Clone)]
pub(crate) struct Network {
    id: u64,
    cipher: Arc<Aes256GcmCipher>,
    tls: Option<PeerTls>,
    learner: bool,
    original: Arc<BTreeMap<u64, BasicNode>>,
    rotation: Arc<rotation::IdentityPolicy>,
    pub(crate) sql_v2: bool,
    pub(crate) sql_v3: bool,
    pub(crate) sql_v4: bool,
    pub(crate) metrics: Arc<OnceLock<WatchReceiverOf<Types, RaftMetrics<Types>>>>,
    pub(crate) empty_logs: Arc<Mutex<EmptyLogs>>,
    pub(crate) handler: Arc<OnceLock<crate::PeerHandler>>,
}

#[derive(Default)]
pub(crate) struct EmptyLogs {
    // Prova recebida enquanto este processo ainda estava vazio; não aceite prefixo com a identidade antiga.
    local: Option<Vote>,
    remote: BTreeMap<u64, (Vote, Instant)>,
}

impl EmptyLogs {
    pub(crate) fn observed(&self, local: bool, id: u64, vote: Vote, leader: bool) -> Option<bool> {
        if local { return self.local.map(|_| true); }
        self.remote.get(&id).filter(|(epoch, at)| leader && *epoch == vote && at.elapsed() < crate::MEMBER_CONTACT_LIMIT).map(|_| true)
    }
}

const EMPTY_LOG_GUIDANCE: &str = "O nó voltou vazio com o mesmo ID; reponha com identidade nova, TLS mútuo e replacement_learner.";

impl Network {
    pub(crate) fn new(id: u64, cipher: Arc<Aes256GcmCipher>) -> Self {
        Self { id, cipher, tls: None, learner: false, sql_v2: false, sql_v3: false, sql_v4: false,
            original: Arc::default(), rotation: Arc::default(), metrics: Arc::default(), empty_logs: Arc::default(), handler: Arc::default() }
    }

    pub(crate) fn with_peer_tls(mut self, tls: PeerTls) -> Self {
        self.tls = Some(tls);
        self
    }

    pub(crate) fn with_replacement_learner(mut self) -> Self {
        self.learner = true;
        self
    }

    pub(crate) fn with_original_members(mut self, members: BTreeMap<u64, BasicNode>) -> Self {
        self.original = Arc::new(members);
        self
    }

    pub(crate) fn has_peer_identity(&self, id: u64) -> bool {
        self.tls.as_ref().is_some_and(|tls| tls.has_identity(id))
    }

    pub(crate) fn peer_leaf(&self, id: u64) -> Option<&[u8]> {
        self.tls.as_ref()?.peers.get(&id).map(|(_, leaf)| leaf.as_ref())
    }

    fn empty_log_local(&self) -> bool {
        self.empty_logs.lock().unwrap_or_else(|error| error.into_inner()).local.is_some()
    }

    async fn inspect_peer_log(&self, target: u64, addr: &str, vote: Vote, matched: Option<LogId>) -> io::Result<Option<(Option<u64>, bool)>> {
        timeout(HANDSHAKE_LIMIT, async {
            let mut session = Session::connect(addr, self, target, Rpc::PeerLog).await?;
            session.write(&self.cipher, REQUEST, &encode(&(vote, matched))?).await?;
            decode(&session.read(&self.cipher, RESPONSE).await?)
        }).await?
    }

    pub(crate) async fn replacement_applied(&self, target: u64, addr: &str, request: Uuid, boundary: LogId) -> io::Result<bool> {
        timeout(HANDSHAKE_LIMIT, async {
            let mut session = Session::connect(addr, self, target, Rpc::ReplacementApplied).await?;
            session.write(&self.cipher, REQUEST, &encode(&(request, boundary))?).await?;
            decode(&session.read(&self.cipher, RESPONSE).await?)
        }).await?
    }

    pub(crate) async fn read_index(&self, leader: u64, addr: &str) -> io::Result<LogId> {
        timeout(READ_INDEX_LIMIT, async {
            let mut session = Session::connect(addr, self, leader, Rpc::ReadIndex).await?;
            session.write(&self.cipher, REQUEST, &[]).await?;
            let bytes = session.read(&self.cipher, RESPONSE).await?;
            decode::<Result<LogId, String>>(&bytes)?.map_err(|_| invalid("líder não confirmou a leitura Raft"))
        }).await?
    }

    pub(crate) async fn group_request(&self, leader: u64, addr: &str, frame: &[u8]) -> io::Result<Vec<u8>> {
        let mut session = timeout(HANDSHAKE_LIMIT, Session::connect(addr, self, leader, Rpc::GroupRequest)).await??;
        session.write(&self.cipher, REQUEST, frame).await?;
        session.read(&self.cipher, RESPONSE).await
    }

    pub(crate) async fn supports_sql_v2(&self, target: u64, addr: &str) -> bool {
        self.supports_sql(target, addr, Rpc::SqlV2).await
    }

    pub(crate) async fn supports_sql_v3(&self, target: u64, addr: &str) -> bool {
        self.supports_sql(target, addr, Rpc::SqlV3).await
    }

    pub(crate) async fn supports_sql_v4(&self, target: u64, addr: &str) -> bool {
        self.supports_sql(target, addr, Rpc::SqlV4).await
    }

    async fn supports_sql(&self, target: u64, addr: &str, rpc: Rpc) -> bool {
        timeout(HANDSHAKE_LIMIT, async {
            let mut session = Session::connect(addr, self, target, rpc).await?;
            session.write(&self.cipher, REQUEST, &[]).await?;
            decode::<bool>(&session.read(&self.cipher, RESPONSE).await?)
        }).await.is_ok_and(|result| matches!(result, Ok(true)))
    }

    pub(crate) fn serve(self, listener: TcpListener, raft: ClusterRaft, peers: BTreeMap<u64, BasicNode>, admission: Arc<RwLock<()>>, snapshots: Option<(PathBuf, Arc<dyn Applier>)>) -> Server {
        let peers = Arc::new(peers);
        let snapshots = snapshots.map(|(dir, applier)| Arc::new(SnapshotReceiver { dir, applier, slots: Arc::new(Semaphore::new(1)) }));
        Server(tokio::spawn(async move {
            let mut sessions = JoinSet::new();
            loop {
                tokio::select! {
                    _ = sessions.join_next(), if !sessions.is_empty() => {}
                    accepted = listener.accept(), if sessions.len() < MAX_CONNECTIONS => {
                        match accepted {
                            Ok((stream, _)) => {
                                let (network, raft, peers, admission) = (self.clone(), raft.clone(), peers.clone(), admission.clone());
                                let snapshots = snapshots.clone();
                                sessions.spawn(async move {
                                    if let Err(error) = network.receive(stream, raft, peers, admission, snapshots).await {
                                        warn_auth(&error);
                                    }
                                });
                            }
                            Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
                        }
                    }
                }
            }
        }))
    }

    async fn receive(&self, stream: TcpStream, raft: ClusterRaft, peers: Arc<BTreeMap<u64, BasicNode>>, admission: Arc<RwLock<()>>, snapshots: Option<Arc<SnapshotReceiver>>) -> io::Result<()> {
        let mut session = timeout(HANDSHAKE_LIMIT, Session::accept(stream, self, &peers)).await??;
        if session.rpc.is_snapshot() {
            self.authorize_peer(&raft, &peers, &session)?;
            if self.empty_log_local() { return Err(invalid(EMPTY_LOG_GUIDANCE)); }
            let receiver = snapshots.as_deref().ok_or_else(crate::state::snapshot_unsupported)?;
            let slot = Arc::new(receiver.slots.clone().try_acquire_owned().map_err(|_| io::Error::other("recepção de snapshot Raft ocupada"))?);
            let (vote, manifest, mut snapshot) = self.receive_snapshot(&mut session, &receiver.dir, &peers, receiver.applier.as_ref(), slot.clone()).await?;
            self.authorize_peer(&raft, &peers, &session)?;
            let last = manifest.validate()?;
            let should_prepare = raft.with_raft_state(move |state| {
                state.server_state != openraft::ServerState::Leader
                    && state.local_committed().is_none_or(|id| last.index > id.index)
            }).await.map_err(io::Error::other)?;
            if should_prepare {
                let deadline = tokio::time::Instant::now() + snapshot_prepare_limit(manifest.len);
                snapshot.prepared = tokio::time::timeout_at(deadline,
                    receiver.applier.prepare_snapshot(snapshot.file.try_clone()?, slot.clone(), deadline)).await??;
                if tokio::time::Instant::now() >= deadline {
                    return Err(io::Error::new(io::ErrorKind::TimedOut, "preparação de snapshot Raft expirada"));
                }
            }
            // A transferência pode expirar; uma instalação entregue ao core não é cancelável.
            // Mantém a guarda até a resposta, inclusive se o remetente desligar o socket.
            self.authorize_peer(&raft, &peers, &session)?;
            let permit = admission.try_write().map_err(|_| io::Error::other("instalação de snapshot Raft em pausa"))?;
            if self.uses_admission_proof() && raft.metrics().borrow_watched().snapshot.is_none() {
                self.confirm_learner_leader(session.from, Some((&vote, &manifest))).await?;
            }
            let valid = raft.with_raft_state(move |state| match state.local_committed() {
                Some(committed) if last <= *committed => true,
                Some(committed) if last.index <= committed.index => false,
                _ => should_prepare && state.server_state != openraft::ServerState::Leader,
            }).await.map_err(io::Error::other)?;
            if !valid || self.empty_log_local() { return Err(invalid("snapshot Raft incompatível com estado local")); }
            snapshot.discard_on_drop();
            snapshot.receipt_slot = Some(slot.clone());
            let result = raft.install_full_snapshot(vote, Snapshot { meta: manifest.meta, snapshot }).await;
            drop(permit);
            return timeout(IDLE_LIMIT, session.write(&self.cipher, RESPONSE, &reply(result)?)).await?;
        }
        loop {
            timeout(IDLE_LIMIT, async {
                self.authorize_peer(&raft, &peers, &session)?;
                let bytes = session.read(&self.cipher, REQUEST).await?;
                let exclusive = (session.rpc == Rpc::PeerLog).then(|| admission.try_write()).transpose()
                    .map_err(|_| io::Error::other("sondagem de log Raft ocupada"))?;
                // A sondagem de formato não altera o nó: não concorre com `PeerLog`, que faria o nó parecer sem suporte.
                let shared = !matches!(session.rpc, Rpc::PeerLog | Rpc::GroupRequest) && !session.rpc.is_sql_probe();
                let permit = shared.then(|| admission.try_read()).transpose()
                    .map_err(|_| io::Error::other("recepção Raft pausada para encerramento"))?;
                self.authorize_peer(&raft, &peers, &session)?;
                let response = match session.rpc {
                    Rpc::Append => {
                        let rpc: AppendEntriesRequest<Types> = decode(&bytes)?;
                        session.verify_sender(&rpc.vote)?;
                        if self.empty_log_local() {
                            // Sinal autenticado para renovar a prova ou avisar um novo líder.
                            reply(Ok::<_, io::Error>(Err::<Option<LogId>, _>(AppendRejection::EmptyLog)))
                        } else {
                            if self.learner && raft.metrics().borrow_watched().snapshot.is_none() && rpc.prev_log_id.is_none() {
                                // O aprendiz não aplica um prefixo vazio antes da imagem autorizada.
                                return Err(invalid("aprendiz Raft aguarda snapshot confirmado"));
                            }
                            reply(raft.append_entries(rpc).await.map(|result| result.map_err(AppendRejection::from)))
                        }
                    }
                    Rpc::Vote => {
                        let rpc: VoteRequest<Types> = decode(&bytes)?;
                        session.verify_sender(&rpc.vote)?;
                        if self.empty_log_local() { return Err(invalid(EMPTY_LOG_GUIDANCE)); }
                        reply(raft.vote(rpc).await)
                    }
                    Rpc::PreVote => {
                        let rpc: VoteRequest<Types> = decode(&bytes)?;
                        session.verify_sender(&rpc.vote)?;
                        if self.empty_log_local() { return Err(invalid(EMPTY_LOG_GUIDANCE)); }
                        reply(raft.pre_vote(rpc).await)
                    }
                    Rpc::TransferLeader => {
                        let rpc: TransferLeaderRequest<Types> = decode(&bytes)?;
                        session.verify_sender(rpc.from_leader())?;
                        if self.empty_log_local() { return Err(invalid(EMPTY_LOG_GUIDANCE)); }
                        reply(raft.handle_transfer_leader(rpc).await)
                    }
                    // O tratador faz as próprias propostas: não retém a admissão enquanto espera.
                    Rpc::GroupRequest => Ok(self.handler.get().ok_or_else(auth_error)?(session.from, bytes).await),
                    Rpc::Snapshot | Rpc::SnapshotResume => unreachable!("snapshot tem sessão própria"),
                    Rpc::ReadIndex if bytes.is_empty() => reply(crate::read_index(&raft).await),
                    Rpc::ReadIndex => return Err(invalid("solicitação de leitura Raft inválida")),
                    rpc if rpc.is_sql_probe() && bytes.is_empty() => {
                        if self.uses_admission_proof() && raft.metrics().borrow_watched().snapshot.is_none() {
                            self.confirm_learner_leader(session.from, None).await?;
                        }
                        let supported = match rpc {
                            Rpc::SqlV2 => self.sql_v2,
                            Rpc::SqlV3 => self.sql_v3,
                            _ => self.sql_v4,
                        };
                        encode(&supported)
                    }
                    Rpc::SqlV2 | Rpc::SqlV3 | Rpc::SqlV4 => return Err(invalid("sondagem do formato SQL Raft inválida")),
                    Rpc::PeerLog => {
                        let (vote, matched): (Vote, Option<LogId>) = decode(&bytes)?;
                        session.verify_sender(&vote)?;
                        if !vote.is_committed() || self.learner { return Err(auth_error()); }
                        // Durante a cópia inicial, vazio ainda não prova perda. A vaga fica retida até concluir a prova.
                        let _receipt = snapshots.as_ref().map(|receiver| receiver.slots.try_acquire()).transpose()
                            .map_err(|_| io::Error::other("recepção de snapshot Raft em andamento"))?;
                        let fenced = self.empty_log_local();
                        let state = raft.with_raft_state(move |state| {
                            (state.vote_ref() == &vote || fenced && vote.leader_id().term >= state.vote_ref().leader_id().term).then(|| {
                                let last = state.log_ids.last().map(|id| id.index);
                                let snapshot = state.snapshot_meta.last_log_id.is_some();
                                (last, snapshot)
                            })
                        }).await.map_err(io::Error::other)?;
                        let result = state.map(|(last, snapshot)| {
                            let mut logs = self.empty_logs.lock().unwrap_or_else(|error| error.into_inner());
                            if last.is_none() && !snapshot && (matched.is_some() || logs.local.is_some()) {
                                if logs.local != Some(vote) {
                                    tracing::warn!(node_id = self.id, leader_id = session.from, "{EMPTY_LOG_GUIDANCE}");
                                    logs.local = Some(vote);
                                    raft.runtime_config().elect(false);
                                }
                                (last, true)
                            } else {
                                (last, false)
                            }
                        });
                        encode(&result)
                    }
                    Rpc::ReplacementApplied => {
                        let (request, boundary): (Uuid, LogId) = decode(&bytes)?;
                        let Some(receiver) = snapshots.as_ref() else { return Err(auth_error()); };
                        let (directory, cipher) = (receiver.dir.clone(), self.cipher.clone());
                        let recorded = tokio::task::spawn_blocking(move || crate::state::StateMachine::replacements(&directory, &cipher))
                            .await.map_err(io::Error::other)??;
                        let metrics = raft.metrics();
                        let metrics = metrics.borrow_watched();
                        encode(&(metrics.current_leader == Some(session.from)
                            && crate::disk::covers(metrics.snapshot, boundary)
                            && crate::disk::covers(metrics.last_applied, boundary)
                            && recorded.iter().any(|record| record.replacement.request == request && record.replacement.new_id == self.id)))
                    }
                    Rpc::LearnerProof => {
                        let receiver = snapshots.as_ref().ok_or_else(auth_error)?;
                        self.witness(&raft, &session, &receiver.dir, decode(&bytes)?).await
                    }
                    Rpc::LeafRotation if bytes.is_empty() => {
                        encode(&self.tls.as_ref().and_then(|tls| tls.local_leaf).ok_or_else(auth_error)?)
                    }
                    Rpc::LeafRotation => {
                        let intent: rotation::LeafRotation = decode(&bytes)?;
                        encode(&self.rotation.applied(&intent)?)
                    }
                }?;
                drop(permit);
                drop(exclusive);
                session.write(&self.cipher, RESPONSE, &response).await?;
                session.advance()
            }).await??;
        }
    }

    fn authorize_peer(&self, raft: &ClusterRaft, peers: &BTreeMap<u64, BasicNode>, session: &Session) -> io::Result<()> {
        if self.tls.is_none() { return Ok(()); }
        if session.remote_leaf.is_none_or(|leaf| !self.permits_leaf(session.from, leaf)) { return Err(auth_error()); }
        let metrics = raft.metrics();
        let metrics = metrics.borrow_watched();
        let membership = &metrics.committed_membership_config;
        let allowed = match session.rpc {
            Rpc::LearnerProof => true, // Só consulta; witness confere filiação, época e admissão.
            Rpc::Snapshot | Rpc::SnapshotResume | Rpc::SqlV2 | Rpc::SqlV3 | Rpc::SqlV4 if self.uses_admission_proof() && metrics.snapshot.is_none() => {
                self.tls.as_ref().is_some_and(|tls| tls.voters.contains_key(&session.from))
            }
            Rpc::Append | Rpc::Vote | Rpc::PreVote | Rpc::PeerLog if self.uses_admission_proof() && metrics.snapshot.is_none() => false,
            Rpc::Append | Rpc::Snapshot | Rpc::SnapshotResume | Rpc::SqlV2 | Rpc::SqlV3 | Rpc::SqlV4 | Rpc::PeerLog if membership.log_id().is_none() => peers.contains_key(&session.from),
            rpc if rpc.is_sql_probe() && self.learner && metrics.snapshot.is_none() => peers.contains_key(&session.from),
            Rpc::Vote | Rpc::PreVote if membership.log_id().is_none() && !self.learner => peers.contains_key(&session.from),
            Rpc::Vote | Rpc::PreVote | Rpc::TransferLeader => membership.voter_ids().any(|id| id == self.id)
                && membership.voter_ids().any(|id| id == session.from),
            Rpc::ReadIndex => membership.membership().get_node(&session.from).is_some(),
            _ => membership.voter_ids().any(|id| id == session.from),
        };
        if !allowed { return Err(auth_error()); }
        Ok(())
    }

    async fn receive_snapshot(&self, session: &mut Session, dir: &Path, peers: &BTreeMap<u64, BasicNode>,
        applier: &dyn Applier, slot: Arc<tokio::sync::OwnedSemaphorePermit>,
    ) -> io::Result<(Vote, SnapshotManifest, SnapshotFile)> {
        let bytes = timeout(IDLE_LIMIT, session.read(&self.cipher, REQUEST)).await??;
        let (vote, manifest): (Vote, SnapshotManifest) = decode(&bytes)?;
        session.verify_sender(&vote)?;
        let last = manifest.validate()?;
        if !vote.is_committed() || last.committed_leader_id() > &vote.leader_id().to_committed() {
            return Err(invalid("fronteira de snapshot incompatível com voto Raft"));
        }
        let needs_proof = self.uses_admission_proof() && self.metrics.get().is_none_or(|metrics| metrics.borrow_watched().snapshot.is_none());
        if !manifest.rotations.is_empty() && self.learner
            && self.metrics.get().is_none_or(|metrics| metrics.borrow_watched().snapshot.is_none()) && !needs_proof {
            return Err(invalid("imagem com rotação exige prova de admissão do aprendiz"));
        }
        if needs_proof {
            self.confirm_learner_leader(session.from, Some((&vote, &manifest))).await?;
        }
        let members = manifest.meta.last_membership.membership();
        let config = members.get_joint_config();
        if let Some(tls) = &self.tls {
            self.snapshot_compatible(&manifest)?;
            if !members.nodes().all(|(&id, _)| tls.peers.contains_key(&id))
                || members.get_node(&self.id).is_none() || !members.voter_ids().any(|id| id == session.from)
                || (self.learner && (!manifest.replacements.iter().any(|record| record.replacement.new_id == self.id)
                    || !self.manifest_identity(self.id, &manifest)))
            {
                return Err(invalid("snapshot incompatível com as identidades Raft autorizadas"));
            }
        } else if config.len() != 1 || !config[0].iter().eq(peers.keys()) || !members.nodes().eq(peers.iter()) {
            return Err(invalid("snapshot Raft incompatível com os membros fixos"));
        }
        let resumable = session.rpc == Rpc::SnapshotResume;
        if !resumable && manifest.len > LEGACY_SNAPSHOT_BYTES { return Err(invalid("snapshot Raft antigo excede 1 GiB")); }
        if manifest.sql_v4() && !applier.supports_sql_v4() || manifest.sql_v3 && !applier.supports_sql_v3() {
            let error = if manifest.sql_v4() { v4_snapshot_unsupported() } else { v3_snapshot_unsupported() };
            if resumable {
                timeout(IDLE_LIMIT, session.write(&self.cipher, RESPONSE, &encode(&Err::<u64, _>(error.to_string()))?)).await??;
            }
            return Err(error);
        }
        let generation = applier.snapshot_install_bytes(manifest.len)?;
        let check_space = |offset| {
            let needed = manifest.len.checked_sub(offset).and_then(|remaining| remaining.checked_add(generation))
                .ok_or_else(|| invalid("tamanho de instalação de snapshot Raft inválido"))?;
            check_disk_space(dir, needed)
        };
        let receipt = if resumable {
            let identity = sha2::Sha256::digest(encode(&(session.from, self.peer_leaf(session.from), &manifest))?).into();
            SnapshotFile::resume(dir, identity, manifest.len, check_space)
        } else {
            check_space(0).and_then(|()| SnapshotFile::stage(dir).map(|snapshot| (snapshot, 0)))
        };
        if resumable {
            let response = receipt.as_ref().map(|(_, offset)| *offset).map_err(|error| error.to_string());
            timeout(IDLE_LIMIT, session.write(&self.cipher, RESPONSE, &encode(&response)?)).await??;
        }
        let (mut snapshot, offset) = receipt?;
        session.advance()?;

        let mut remaining = manifest.len - offset;
        let mut position = offset;
        while remaining != 0 {
            let bytes = timeout(IDLE_LIMIT, session.read(&self.cipher, REQUEST)).await??;
            if bytes.len() as u64 != remaining.min(SNAPSHOT_CHUNK as u64) {
                return Err(invalid("bloco de snapshot Raft inválido"));
            }
            let count = bytes.len() as u64;
            let mut file = snapshot.file.try_clone()?;
            let guard = slot.clone();
            // Se a sessão for cancelada, outra recepção só mede o arquivo após esta escrita terminar.
            timeout(IDLE_LIMIT, tokio::task::spawn_blocking(move || -> io::Result<()> {
                use std::io::{Seek, Write};
                let _guard = guard;
                file.seek(io::SeekFrom::Start(position))?;
                file.write_all(&bytes)
            })).await?.map_err(io::Error::other)??;
            remaining -= count;
            position += count;
            session.advance()?;
        }
        if resumable {
            // Depois do último bloco o próximo trabalho é leitura/validação local, não tráfego de imagem.
            timeout(IDLE_LIMIT, session.write(&self.cipher, RESPONSE, &[])).await??;
            session.advance()?;
        }
        let mut file = tokio::fs::File::from_std(snapshot.file.try_clone()?);
        if let Err(error) = verify_snapshot_staging(&mut file, &manifest, Some(slot)).await {
            drop(file);
            if error.kind() == io::ErrorKind::InvalidData { snapshot.discard_on_drop(); }
            return Err(error);
        }
        snapshot.manifest = Some(manifest.clone());
        Ok((vote, manifest, snapshot))
    }
}

async fn verify_snapshot_staging(file: &mut tokio::fs::File, manifest: &SnapshotManifest,
    slot: Option<Arc<tokio::sync::OwnedSemaphorePermit>>,
) -> io::Result<()> {
    // Tokio pode confirmar write_all enquanto a escrita bloqueante ainda está pendente.
    timeout(IDLE_LIMIT, file.flush()).await??;
    let sync_limit = IDLE_LIMIT + Duration::from_secs(manifest.len / SNAPSHOT_MIN_RATE);
    let synced = file.try_clone().await?.into_std().await;
    timeout(sync_limit, tokio::task::spawn_blocking(move || {
        // Um fsync bloqueado pode sobreviver ao timeout; retenha a vaga até ele terminar.
        let _slot = slot;
        synced.sync_all()
    })).await?.map_err(io::Error::other)??;
    if timeout(IDLE_LIMIT, file.metadata()).await??.len() != manifest.len {
        return Err(invalid("tamanho do snapshot Raft em staging diverge do manifesto"));
    }
    timeout(IDLE_LIMIT, file.rewind()).await??;
    let mut digest = sha2::Sha256::new();
    let mut buffer = vec![0; SNAPSHOT_CHUNK];
    let mut remaining = manifest.len;
    while remaining != 0 {
        let len = remaining.min(SNAPSHOT_CHUNK as u64) as usize;
        timeout(IDLE_LIMIT, file.read_exact(&mut buffer[..len])).await??;
        digest.update(&buffer[..len]);
        remaining -= len as u64;
    }
    if <[u8; 32]>::from(digest.finalize()) != manifest.digest {
        return Err(invalid("snapshot Raft em staging não confere com manifesto"));
    }
    Ok(())
}

fn reply(value: Result<impl Serialize, impl std::error::Error>) -> io::Result<Vec<u8>> {
    encode(&value.map_err(|_| "nó Raft remoto indisponível"))
}

// OpenRaft delega a serialização da rejeição de append ao transporte.
#[derive(Deserialize, Serialize)]
enum AppendRejection {
    Conflict { log_id: LogId, hint: Option<Vec<LogId>> },
    HigherVote(Vote),
    EmptyLog,
}

impl From<AppendError<Types>> for AppendRejection {
    fn from(error: AppendError<Types>) -> Self {
        match error {
            AppendError::Conflict { log_id, hint } => Self::Conflict { log_id, hint: hint.map(|hint| hint.log_ids) },
            AppendError::HigherVote(vote) => Self::HigherVote(vote),
        }
    }
}

pub(crate) struct Server(JoinHandle<()>);

impl Server {
    pub(crate) async fn stop(&mut self) {
        self.0.abort();
        let _ = (&mut self.0).await;
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Rpc {
    Append = 1,
    Vote = 2,
    PreVote = 3,
    Snapshot = 4,
    ReadIndex = 5,
    ReplacementApplied = 6,
    SqlV2 = 7,
    SqlV3 = 8,
    SnapshotResume = 16,
    PeerLog = 17,
    LearnerProof = 18,
    LeafRotation = 19,
    SqlV4 = 20,
    TransferLeader = 21,
    /// Pedido administrativo de um seguidor ao líder.
    GroupRequest = 22,
}

impl Rpc {
    fn parse(byte: u8) -> io::Result<Self> {
        match byte {
            1 => Ok(Self::Append),
            2 => Ok(Self::Vote),
            3 => Ok(Self::PreVote),
            4 => Ok(Self::Snapshot),
            5 => Ok(Self::ReadIndex),
            6 => Ok(Self::ReplacementApplied),
            7 => Ok(Self::SqlV2),
            8 => Ok(Self::SqlV3),
            16 => Ok(Self::SnapshotResume),
            17 => Ok(Self::PeerLog),
            18 => Ok(Self::LearnerProof),
            19 => Ok(Self::LeafRotation),
            20 => Ok(Self::SqlV4),
            21 => Ok(Self::TransferLeader),
            22 => Ok(Self::GroupRequest),
            _ => Err(invalid("tipo de RPC Raft inválido")),
        }
    }

    fn is_snapshot(self) -> bool { matches!(self, Self::Snapshot | Self::SnapshotResume) }
    fn is_sql_probe(self) -> bool { matches!(self, Self::SqlV2 | Self::SqlV3 | Self::SqlV4) }

    fn action(self) -> RPCTypes {
        match self {
            Self::Append => RPCTypes::AppendEntries,
            Self::Vote => RPCTypes::Vote,
            Self::PreVote => RPCTypes::PreVote,
            Self::Snapshot | Self::SnapshotResume => RPCTypes::InstallSnapshot,
            Self::TransferLeader => RPCTypes::TransferLeader,
            Self::GroupRequest | Self::ReadIndex | Self::ReplacementApplied | Self::SqlV2 | Self::SqlV3 | Self::SqlV4 | Self::PeerLog | Self::LearnerProof | Self::LeafRotation => unreachable!("RPC auxiliar não é enviado pelo RaftNetwork"),
        }
    }
}

trait SessionIo: AsyncRead + AsyncWrite + Unpin + Send + Sync {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send + Sync> SessionIo for T {}

struct Session {
    stream: Box<dyn SessionIo>,
    from: u64,
    to: u64,
    rpc: Rpc,
    challenges: [u8; 32],
    sequence: u64,
    remote_leaf: Option<[u8; 32]>,
}

impl Session {
    // Preâmbulo por conexão: id + tipo + desafio. Os frames autenticam preâmbulo e sequência.
    async fn connect(addr: &str, network: &Network, to: u64, rpc: Rpc) -> io::Result<Self> {
        let from = network.id;
        let stream = TcpStream::connect(addr).await?;
        stream.set_nodelay(true)?;
        let (mut stream, remote_leaf): (Box<dyn SessionIo>, _) = if let Some(tls) = &network.tls {
            let (name, _) = tls.peer(to)?;
            let stream = TlsConnector::from(tls.client.clone()).connect(name.clone(), stream).await.map_err(|_| auth_error())?;
            let leaf = peer_fingerprint(stream.get_ref().1.peer_certificates())?;
            if !network.permits_leaf(to, leaf) { return Err(auth_error()); }
            (Box::new(stream), Some(leaf))
        } else {
            (Box::new(stream), None)
        };
        let mut header = [0; 25];
        header[..8].copy_from_slice(&from.to_le_bytes());
        header[8] = rpc as u8;
        let mut challenges = [0; 32];
        challenges[..16].copy_from_slice(Uuid::new_v4().as_bytes());
        header[9..].copy_from_slice(&challenges[..16]);
        stream.write_all(&header).await?;
        stream.flush().await?;
        stream.read_exact(&mut challenges[16..]).await?;
        let mut session = Self { stream, from, to, rpc, challenges, sequence: 0, remote_leaf };
        session.read(&network.cipher, SERVER_PROOF).await?;
        session.write(&network.cipher, CLIENT_PROOF, &[]).await?;
        Ok(session)
    }

    async fn accept(mut stream: TcpStream, network: &Network, peers: &BTreeMap<u64, BasicNode>) -> io::Result<Self> {
        let to = network.id;
        stream.set_nodelay(true)?;
        let (mut stream, from, remote_leaf): (Box<dyn SessionIo>, _, _) = if let Some(tls) = &network.tls {
            let mut stream = TlsAcceptor::from(tls.server.clone()).accept(stream).await.map_err(|_| auth_error())?;
            let from = stream.read_u64_le().await?;
            let leaf = peer_fingerprint(stream.get_ref().1.peer_certificates())?;
            if !network.permits_leaf(from, leaf) { return Err(auth_error()); }
            (Box::new(stream), from, Some(leaf))
        } else {
            let from = stream.read_u64_le().await?;
            (Box::new(stream), from, None)
        };
        let rpc = Rpc::parse(stream.read_u8().await?)?;
        if from == to || (network.tls.is_none() && (!peers.contains_key(&from) || matches!(rpc, Rpc::ReplacementApplied | Rpc::LearnerProof | Rpc::LeafRotation))) {
            return Err(auth_error());
        }
        let mut challenges = [0; 32];
        stream.read_exact(&mut challenges[..16]).await?;
        challenges[16..].copy_from_slice(Uuid::new_v4().as_bytes());
        stream.write_all(&challenges[16..]).await?;
        let mut session = Self { stream, from, to, rpc, challenges, sequence: 0, remote_leaf };
        // Autentique antes de aceitar um frame de dados de até 64 MiB.
        session.write(&network.cipher, SERVER_PROOF, &[]).await?;
        session.read(&network.cipher, CLIENT_PROOF).await?;
        Ok(session)
    }

    fn verify_sender(&self, vote: &Vote) -> io::Result<()> {
        if *vote.leader_id().node_id() != self.from {
            return Err(auth_error());
        }
        Ok(())
    }

    fn aad(&self, kind: u8) -> [u8; 64] {
        let mut aad = [0; 64];
        aad[..6].copy_from_slice(b"RPC v1");
        let (from, to) = if matches!(kind, RESPONSE | SERVER_PROOF) {
            (self.to, self.from)
        } else {
            (self.from, self.to)
        };
        aad[6..14].copy_from_slice(&from.to_le_bytes());
        aad[14..22].copy_from_slice(&to.to_le_bytes());
        aad[22] = self.rpc as u8;
        aad[23] = kind;
        aad[24..56].copy_from_slice(&self.challenges);
        aad[56..].copy_from_slice(&self.sequence.to_le_bytes());
        aad
    }

    fn advance(&mut self) -> io::Result<()> {
        self.sequence = self.sequence.checked_add(1).ok_or_else(|| invalid("sequência RPC Raft esgotada"))?;
        Ok(())
    }

    async fn read(&mut self, cipher: &Aes256GcmCipher, kind: u8) -> io::Result<Vec<u8>> {
        let len = self.stream.read_u32_le().await? as usize;
        let max = match (self.rpc, kind) {
            (_, CLIENT_PROOF | SERVER_PROOF) | (Rpc::ReadIndex | Rpc::SqlV2 | Rpc::SqlV3 | Rpc::SqlV4, REQUEST) => AEAD_OVERHEAD,
            (Rpc::ReadIndex, RESPONSE) => AEAD_OVERHEAD + 256,
            (Rpc::ReplacementApplied | Rpc::SqlV2 | Rpc::SqlV3 | Rpc::SqlV4 | Rpc::PeerLog, _) => AEAD_OVERHEAD + 256,
            (Rpc::TransferLeader | Rpc::GroupRequest, _) => AEAD_OVERHEAD + 4096,
            (Rpc::LearnerProof, REQUEST) => AEAD_OVERHEAD + 16 * 1024,
            (Rpc::LearnerProof, RESPONSE) => AEAD_OVERHEAD + 256,
            (Rpc::LeafRotation, REQUEST) => AEAD_OVERHEAD + 2048,
            (Rpc::LeafRotation, RESPONSE) => AEAD_OVERHEAD + 256,
            (rpc, REQUEST) if rpc.is_snapshot() && self.sequence == 0 => AEAD_OVERHEAD + SNAPSHOT_MANIFEST_LIMIT,
            (rpc, REQUEST) if rpc.is_snapshot() => AEAD_OVERHEAD + SNAPSHOT_CHUNK,
            (rpc, RESPONSE) if rpc.is_snapshot() => AEAD_OVERHEAD + 1024,
            _ => MAX_FRAME,
        };
        if !(AEAD_OVERHEAD..=max).contains(&len) {
            return Err(invalid("tamanho de frame RPC Raft inválido"));
        }
        let mut bytes = Vec::new();
        (&mut self.stream).take(len as u64).read_to_end(&mut bytes).await?;
        if bytes.len() != len {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "frame RPC Raft incompleto"));
        }
        decrypt(cipher, &bytes, &self.aad(kind))
    }

    async fn write(&mut self, cipher: &Aes256GcmCipher, kind: u8, bytes: &[u8]) -> io::Result<()> {
        if bytes.len() > MAX_FRAME - AEAD_OVERHEAD {
            return Err(invalid("frame RPC Raft excede 64 MiB"));
        }
        let encrypted = encrypt(cipher, bytes, &self.aad(kind))?;
        self.stream.write_u32_le(encrypted.len() as u32).await?;
        self.stream.write_all(&encrypted).await?;
        self.stream.flush().await
    }
}

fn peer_fingerprint(chain: Option<&[CertificateDer<'_>]>) -> io::Result<[u8; 32]> {
    Ok(Sha256::digest(chain.and_then(|chain| chain.first()).ok_or_else(auth_error)?.as_ref()).into())
}

fn verify_tls_leaf(expected: &CertificateDer<'_>, chain: Option<&[CertificateDer<'_>]>) -> io::Result<()> {
    if chain.and_then(|chain| chain.first()).is_some_and(|leaf| leaf == expected) {
        Ok(())
    } else {
        Err(auth_error())
    }
}

fn auth_error() -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, "falha de autenticação do peer Raft")
}

fn v3_snapshot_unsupported() -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, "Imagem SQL Raft V3 exige atualizar o nó de destino para 0.2.6 ou posterior.")
}

fn v4_snapshot_unsupported() -> io::Error { invalid("snapshot exige suporte ao SQL Raft V4") }

fn warn_auth(error: &io::Error) {
    if error.kind() == io::ErrorKind::PermissionDenied {
        tracing::warn!("conexão Raft encerrada: falha de autenticação");
    } else if matches!(error.kind(), io::ErrorKind::StorageFull | io::ErrorKind::Unsupported) {
        tracing::warn!(%error, "conexão Raft encerrada");
    }
}

pub(crate) struct Client {
    network: Network,
    target: u64,
    addr: String,
    session: Option<Session>,
}

impl Client {
    fn matching(&self, vote: Vote) -> Option<LogId> {
        let metrics = self.network.metrics.get()?.borrow_watched();
        if metrics.vote != vote || metrics.state != openraft::ServerState::Leader
            || !metrics.committed_membership_config.voter_ids().any(|id| id == self.target) { return None; }
        metrics.replication.as_ref()?.get(&self.target).copied().flatten()
    }

    async fn confirm_empty_log(&self, vote: Vote, matched: Option<LogId>) {
        {
            let logs = self.network.empty_logs.lock().unwrap_or_else(|error| error.into_inner());
            if logs.remote.get(&self.target).is_some_and(|(epoch, at)| *epoch == vote && at.elapsed() < EMPTY_LOG_PROBE_INTERVAL) { return; }
        }
        let proof = self.network.inspect_peer_log(self.target, &self.addr, vote, matched).await;
        if let Ok(Some((last, fenced))) = proof {
            let lost = last.is_none() && fenced;
            let Some(metrics) = self.network.metrics.get() else { return; };
            let metrics = metrics.borrow_watched();
            if metrics.vote != vote || metrics.state != openraft::ServerState::Leader
                || !metrics.committed_membership_config.voter_ids().any(|id| id == self.target) { return; }
            let mut logs = self.network.empty_logs.lock().unwrap_or_else(|error| error.into_inner());
            if !lost { return; }
            if logs.remote.get(&self.target).is_none_or(|(epoch, _)| *epoch != vote) {
                tracing::warn!(node_id = self.target, leader_id = self.network.id, "{EMPTY_LOG_GUIDANCE}");
            }
            logs.remote.insert(self.target, (vote, Instant::now()));
        }
    }

    async fn snapshot_session(&self, len: u64, legacy_handshake_limit: Duration) -> io::Result<Session> {
        match timeout(HANDSHAKE_LIMIT, Session::connect(&self.addr, &self.network, self.target, Rpc::SnapshotResume)).await {
            Ok(Ok(session)) => Ok(session),
            Ok(Err(error)) if error.kind() == io::ErrorKind::PermissionDenied => Err(error),
            _ if len <= LEGACY_SNAPSHOT_BYTES => timeout(legacy_handshake_limit, Session::connect(
                &self.addr, &self.network, self.target, Rpc::Snapshot,
            )).await?,
            _ => Err(io::Error::new(io::ErrorKind::Unsupported, "Cópia acima de 1 GiB exige que o destino aceite retomada.")),
        }
    }

    async fn call<T: DeserializeOwned>(
        &mut self,
        rpc: Rpc,
        request: impl Serialize + Send,
        limit: Duration,
    ) -> Result<T, RPCError<Types>> {
        // Só devolve a conexão ao pool se a troca terminou; cancelamento descarta o frame parcial.
        let previous = self.session.take().filter(|s| s.rpc == rpc
            && s.remote_leaf.is_none_or(|leaf| self.network.permits_leaf(self.target, leaf)));
        let encoded = encode(&request);
        let size = encoded.as_ref().map_or(0, Vec::len) as f64;
        let budget = limit + if rpc == Rpc::Append { Duration::from_secs_f64(size / APPEND_MIN_RATE as f64) } else { Duration::ZERO };
        let result = timeout(budget, async {
            let bytes = encoded?;
            let mut session = match previous {
                Some(session) => session,
                None => Session::connect(&self.addr, &self.network, self.target, rpc).await?,
            };
            session.write(&self.network.cipher, REQUEST, &bytes).await?;
            let bytes = session.read(&self.network.cipher, RESPONSE).await?;
            session.advance()?;
            let result = decode::<Result<T, String>>(&bytes)?;
            self.session = Some(session);
            result.map_err(|_| io::Error::other("RPC rejeitado pelo nó Raft remoto"))
        }).await;
        match result {
            Ok(Ok(response)) => Ok(response),
            Ok(Err(error)) => {
                warn_auth(&error);
                Err(Unreachable::new(&error).into())
            }
            Err(_) => Err(Timeout {
                action: rpc.action(), id: self.network.id, target: self.target, timeout: budget,
            }.into()),
        }
    }
}

impl RaftNetworkFactory<Types> for Network {
    type Network = Client;

    async fn new_client(&mut self, target: u64, node: &BasicNode) -> Self::Network {
        Client { network: self.clone(), target, addr: node.addr.clone(), session: None }
    }
}

impl RaftNetworkV2<Types> for Client {
    type SnapshotData = SnapshotFile;

    async fn append_entries(&mut self, rpc: AppendEntriesRequest<Types>, option: RPCOption) -> Result<AppendResult<Types>, RPCError<Types>> {
        // Sem entradas é heartbeat: continua curto.
        let limit = if rpc.entries.is_empty() { option.soft_ttl() } else { option.soft_ttl().max(APPEND_LIMIT) };
        let vote = rpc.vote;
        let result: Result<Option<LogId>, AppendRejection> = self.call(Rpc::Append, rpc, limit).await?;
        match result {
            Ok(id) => Ok(Ok(id)),
            Err(AppendRejection::HigherVote(vote)) => Ok(Err(AppendError::HigherVote(vote))),
            Err(AppendRejection::EmptyLog) => {
                self.confirm_empty_log(vote, None).await;
                Err(Unreachable::new(&io::Error::other(EMPTY_LOG_GUIDANCE)).into())
            }
            Err(AppendRejection::Conflict { log_id, hint }) => {
                // Não entregue ACK ou conflito regressivo ao consenso sem conferir a perda de log.
                if hint.as_ref().is_some_and(Vec::is_empty) {
                    let matched = self.matching(vote).filter(|id| log_id.index <= id.index);
                    if matched.is_some() {
                        self.confirm_empty_log(vote, matched).await;
                        return Err(Unreachable::new(&io::Error::other("Peer Raft não confirmou o prefixo já reconhecido.")).into());
                    }
                }
                Ok(Err(AppendError::Conflict { log_id, hint: hint.map(ConflictHint::new) }))
            }
        }
    }

    async fn vote(&mut self, rpc: VoteRequest<Types>, option: RPCOption) -> Result<VoteResponse<Types>, RPCError<Types>> {
        self.call(Rpc::Vote, rpc, option.soft_ttl()).await
    }

    async fn pre_vote(&mut self, rpc: VoteRequest<Types>, option: RPCOption) -> Result<VoteResponse<Types>, RPCError<Types>> {
        self.call(Rpc::PreVote, rpc, option.soft_ttl()).await
    }

    async fn transfer_leader(&mut self, rpc: TransferLeaderRequest<Types>, option: RPCOption) -> Result<TransferLeaderResponse<Types>, RPCError<Types>> {
        self.call(Rpc::TransferLeader, rpc, option.soft_ttl().max(APPEND_LIMIT)).await
    }

    async fn full_snapshot(
        &mut self,
        vote: Vote,
        snapshot: SnapshotOf<Types, SnapshotFile>,
        cancel: impl Future<Output = ReplicationClosed> + Send + 'static,
        option: RPCOption,
    ) -> Result<SnapshotResponse<Types>, StreamingError<Types>> {
        let transfer = async {
            let manifest = snapshot.snapshot.manifest.as_ref().ok_or_else(|| invalid("snapshot Raft sem manifesto"))?;
            manifest.validate()?;
            if manifest.meta != snapshot.meta { return Err(invalid("metadados divergentes do snapshot Raft")); }
            if manifest.sql_v4() && !self.network.supports_sql_v4(self.target, &self.addr).await {
                return Err(v4_snapshot_unsupported());
            }
            if manifest.sql_v3 && !self.network.supports_sql_v3(self.target, &self.addr).await {
                return Err(v3_snapshot_unsupported());
            }
            let mut session = self.snapshot_session(manifest.len, option.soft_ttl()).await?;
            let resumable = session.rpc == Rpc::SnapshotResume;
            timeout(IDLE_LIMIT, session.write(&self.network.cipher, REQUEST, &encode(&(vote, manifest))?)).await??;
            let offset = if resumable {
                decode::<Result<u64, String>>(&timeout(IDLE_LIMIT, session.read(&self.network.cipher, RESPONSE)).await??)?
                    .map_err(io::Error::other)?
            } else { 0 };
            session.advance()?;
            if offset > manifest.len || (offset != manifest.len && !offset.is_multiple_of(SNAPSHOT_CHUNK as u64)) {
                return Err(invalid("posição de retomada de snapshot Raft inválida"));
            }
            let mut file = tokio::fs::File::from_std(snapshot.snapshot.file.try_clone()?);
            timeout(IDLE_LIMIT, file.seek(io::SeekFrom::Start(offset))).await??;
            let mut remaining = manifest.len - offset;
            let mut buffer = vec![0; SNAPSHOT_CHUNK];
            while remaining != 0 {
                let len = remaining.min(SNAPSHOT_CHUNK as u64) as usize;
                timeout(IDLE_LIMIT, file.read_exact(&mut buffer[..len])).await??;
                timeout(IDLE_LIMIT, session.write(&self.network.cipher, REQUEST, &buffer[..len])).await??;
                session.advance()?;
                remaining -= len as u64;
            }
            if resumable {
                if !timeout(IDLE_LIMIT, session.read(&self.network.cipher, RESPONSE)).await??.is_empty() {
                    return Err(invalid("confirmação de recepção de snapshot Raft inválida"));
                }
                session.advance()?;
            }
            let bytes = timeout(snapshot_prepare_limit(manifest.len).saturating_mul(3), session.read(&self.network.cipher, RESPONSE)).await??;
            decode::<Result<SnapshotResponse<Types>, String>>(&bytes)?.map_err(|_| invalid("snapshot Raft não instalado"))
        };
        tokio::select! {
            closed = cancel => Err(closed.into()),
            result = transfer => match result {
                Ok(response) => Ok(response),
                Err(error) => {
                    warn_auth(&error);
                    Err(Unreachable::new(&error).into())
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use openraft::vote::RaftLeaderId;
    use openraft::{Membership, SnapshotMeta, StoredMembership};
    use rustls::server::WebPkiClientVerifier;
    use rustls::RootCertStore;

    use super::*;

    async fn troca_read_index(client: &Network, server: &Network) -> (io::Result<LogId>, io::Result<()>) {
        let listener = (17660..=17699).find_map(|port| std::net::TcpListener::bind(("127.0.0.1", port)).ok())
            .expect("porta 176xx disponível");
        listener.set_nonblocking(true).unwrap();
        let listener = TcpListener::from_std(listener).unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let peers = BTreeMap::from([(1, BasicNode::default()), (2, BasicNode::default())]);
        let receive = async {
            let (stream, _) = listener.accept().await?;
            let mut session = Session::accept(stream, server, &peers).await?;
            assert!(session.rpc == Rpc::ReadIndex);
            assert!(session.read(&server.cipher, REQUEST).await?.is_empty());
            let boundary = LogId::new(Vote::new_committed(1, 2).leader_id().to_committed(), 5);
            session.write(&server.cipher, RESPONSE, &reply(Ok::<_, io::Error>(boundary))?).await
        };
        timeout(HANDSHAKE_LIMIT, async { tokio::join!(client.read_index(2, &address), receive) }).await.unwrap()
    }

    /// Réplica que demora mais que um heartbeat para gravar: o envio com entradas espera por ela, e o heartbeat não.
    #[tokio::test]
    async fn envio_com_entradas_espera_o_fsync_lento_da_replica() {
        let listener = (17600..=17639).find_map(|port| std::net::TcpListener::bind(("127.0.0.1", port)).ok())
            .expect("porta 176xx disponível");
        listener.set_nonblocking(true).unwrap();
        let listener = TcpListener::from_std(listener).unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let peers = BTreeMap::from([(1, BasicNode::default()), (2, BasicNode::default())]);
        let cipher = Arc::new(Aes256GcmCipher::generate());
        let node = Network::new(2, cipher.clone());
        let vote = Vote::new_committed(1, 1);
        let id = LogId::new(vote.leader_id().to_committed(), 0);
        for (entries, waits) in [(vec![<crate::Entry as openraft::entry::RaftEntry>::new_blank(id)], true), (Vec::new(), false)] {
            let mut client = Client { network: Network::new(1, cipher.clone()), target: 2, addr: addr.clone(), session: None };
            let request = AppendEntriesRequest { vote, prev_log_id: None, entries, leader_commit: None };
            let replica = async {
                let (stream, _) = listener.accept().await.unwrap();
                let mut session = Session::accept(stream, &node, &peers).await.unwrap();
                session.read(&cipher, REQUEST).await.unwrap();
                tokio::time::sleep(Duration::from_millis(600)).await;
                let reply: Result<Result<Option<LogId>, AppendRejection>, String> = Ok(Ok(Some(id)));
                let _ = session.write(&cipher, RESPONSE, &encode(&reply).unwrap()).await;
            };
            let (sent, ()) = tokio::join!(client.append_entries(request, RPCOption::new(Duration::from_millis(150))), replica);
            assert_eq!(sent.is_ok(), waits, "{:?}", sent.err());
        }
    }

    #[tokio::test]
    #[ignore = "requer openssl no PATH para gerar certificados efêmeros"]
    async fn transporte_mtls_vincula_folhas_aos_ids_e_preserva_read_index() {
        struct Fixture(PathBuf);
        impl Drop for Fixture {
            fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); }
        }
        impl Fixture {
            fn openssl(&self, args: &[&str]) {
                let output = std::process::Command::new("openssl").current_dir(&self.0)
                    .args(args).output().expect("openssl disponível para a fixture mTLS");
                assert!(output.status.success(), "openssl falhou ao gerar a fixture mTLS: {}", output.status);
            }

            fn leaf(&self, name: &str, serial: &str) -> (CertificateDer<'static>, rustls::pki_types::PrivateKeyDer<'static>) {
                let (key, csr, cert) = (format!("{name}.key"), format!("{name}.csr"), format!("{name}.pem"));
                self.openssl(&["req", "-new", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-256",
                    "-nodes", "-keyout", &key, "-out", &csr, "-subj", &format!("/CN={name}"),
                    "-addext", &format!("subjectAltName=DNS:{name}"), "-addext", "extendedKeyUsage=serverAuth,clientAuth"]);
                self.openssl(&["x509", "-req", "-in", &csr, "-CA", "ca.pem", "-CAkey", "ca.key",
                    "-set_serial", serial, "-copy_extensions", "copy", "-out", &cert, "-days", "1"]);
                (cassql_crypto::load_certs_from_file(self.0.join(cert)).unwrap().remove(0),
                    cassql_crypto::load_private_key_from_file(self.0.join(key)).unwrap())
            }
        }

        let dir = std::env::temp_dir().join(format!("cassql_mtls_{}", Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let fixture = Fixture(dir);
        fixture.openssl(&["req", "-x509", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-256",
            "-nodes", "-keyout", "ca.key", "-out", "ca.pem", "-days", "1", "-subj", "/CN=Raft test CA",
            "-addext", "basicConstraints=critical,CA:TRUE", "-addext", "keyUsage=critical,keyCertSign"]);
        let (first, first_key) = fixture.leaf("first.test", "1");
        let (second, second_key) = fixture.leaf("second.test", "2");
        let mut roots = RootCertStore::empty();
        roots.add(cassql_crypto::load_certs_from_file(fixture.0.join("ca.pem")).unwrap().remove(0)).unwrap();
        let mandatory_client = WebPkiClientVerifier::builder(Arc::new(roots.clone())).build().unwrap();
        let client_config = |roots, auth: Option<(&CertificateDer<'static>, &rustls::pki_types::PrivateKeyDer<'static>)>| {
            let config = ClientConfig::builder().with_root_certificates(roots);
            Arc::new(match auth {
                Some((leaf, key)) => config.with_client_auth_cert(vec![leaf.clone()], key.clone_key()).unwrap(),
                None => config.with_no_client_auth(),
            })
        };
        let server_config = |leaf: &CertificateDer<'static>, key: &rustls::pki_types::PrivateKeyDer<'static>| {
            Arc::new(ServerConfig::builder().with_client_cert_verifier(mandatory_client.clone())
                .with_single_cert(vec![leaf.clone()], key.clone_key()).unwrap())
        };
        let first_tls = client_config(roots.clone(), Some((&first, &first_key)));
        let first_server = server_config(&first, &first_key);
        let first_name = ServerName::try_from("first.test").unwrap();
        let second_name = ServerName::try_from("second.test").unwrap();
        let peers = BTreeMap::from([(1, (first_name.clone(), first.clone())), (2, (second_name.clone(), second.clone()))]);
        let cipher = Arc::new(Aes256GcmCipher::generate());
        let legacy_client = Network::new(1, cipher.clone());
        let legacy_server = Network::new(2, cipher);
        let client = |config, peers| legacy_client.clone().with_peer_tls(PeerTls::new(config, first_server.clone(), peers).unwrap());
        let server = |peers| legacy_server.clone().with_peer_tls(PeerTls::new(
            client_config(roots.clone(), Some((&second, &second_key))), server_config(&second, &second_key), peers,
        ).unwrap());
        let configured_client = client(first_tls.clone(), peers.clone());
        let configured_server = server(peers.clone());
        for (client, server) in [(&configured_client, &configured_server), (&legacy_client, &legacy_server)] {
            let (client, server) = troca_read_index(client, server).await;
            assert_eq!(client.unwrap().index, 5);
            server.unwrap();
        }

        let wrong_name = client(first_tls.clone(), BTreeMap::from([(2, (first_name.clone(), second.clone()))]));
        let wrong_leaf = client(first_tls, BTreeMap::from([(2, (second_name, first.clone()))]));
        let untrusted_server = client(client_config(RootCertStore::empty(), Some((&first, &first_key))), peers.clone());
        for client in [&wrong_name, &wrong_leaf, &untrusted_server] {
            let (client, server) = troca_read_index(client, &configured_server).await;
            assert!(matches!(client, Err(error) if error.kind() == io::ErrorKind::PermissionDenied));
            assert!(server.is_err());
        }

        let wrong_client_leaf = server(BTreeMap::from([(1, (first_name, second.clone()))]));
        let no_client_leaf = client(client_config(roots.clone(), None), peers);
        for (client, server) in [(&configured_client, &wrong_client_leaf), (&no_client_leaf, &configured_server),
            (&legacy_client, &configured_server)] {
            let (client, server) = troca_read_index(client, server).await;
            assert!(client.is_err());
            assert!(matches!(server, Err(error) if error.kind() == io::ErrorKind::PermissionDenied));
        }

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let from = Uuid::new_v4();
        let to = Uuid::new_v4();
        let make = |name: &str, id, peer: &str| BrokerTransport::open(&cassql_core::config::BrokerTransportConfig {
            identity: name.into(), ca_file: fixture.0.join("ca.pem"), cert_file: fixture.0.join(format!("{name}.pem")),
            key_file: fixture.0.join(format!("{name}.key")), peers: BTreeMap::from([(id, cassql_core::config::BrokerTransportPeer {
                address, server_name: peer.into(), cert_file: fixture.0.join(format!("{peer}.pem")),
            })]),
        }).unwrap();
        let client = make("first.test", to, "second.test");
        let valid = make("second.test", from, "first.test");
        let wrong = make("second.test", from, "second.test");
        for (server, frame, accepted) in [(&valid, vec![7], true), (&wrong, vec![7], false),
            (&valid, vec![0; SHARD_FRAME_LIMIT + 1], false)] {
            let receive = async {
                let (tcp, _) = listener.accept().await.unwrap();
                server.receive(tcp, |source, target, bytes| async move {
                    assert!(accepted);
                    assert_eq!((source, target, bytes), (from, to, vec![7]));
                    Ok(vec![1])
                }).await
            };
            let (sent, received) = tokio::join!(client.request(from, to, address, &frame), receive);
            assert_eq!(sent.is_ok(), accepted);
            assert_eq!(received.is_ok(), accepted);
        }
        let (client, server) = troca_read_index(&configured_client, &legacy_server).await;
        assert!(matches!(client, Err(error) if error.kind() == io::ErrorKind::PermissionDenied));
        assert!(server.is_err());

        for (name, serial) in [("third.test", "3"), ("fourth.test", "4"), ("outside.test", "5")] {
            fixture.leaf(name, serial);
        }
        exercita_substituicao_com_snapshot(&fixture.0).await;
    }

    async fn exercita_substituicao_com_snapshot(root: &Path) {
        use std::sync::atomic::{AtomicU64, Ordering};
        use crate::{ClusterNode, ClusterOptions, NodeReplacement, PeerAddr, ReplacementOperator, ReplacementStatus};

        #[derive(Default)]
        struct Counter(AtomicU64);
        impl Applier for Counter {
            fn apply(&self, _: u64, _: &[u8]) { self.0.fetch_add(1, Ordering::Relaxed); }
            fn authorize_replacement(&self, operator: &ReplacementOperator) -> bool { operator.principal_id == 1 }
            fn supports_sql_v2(&self) -> bool { true }
            fn supports_sql_v3(&self) -> bool { true }
            fn supports_sql_v4(&self) -> bool { true }
            fn snapshots_enabled(&self) -> bool { true }
            fn capture_snapshot(&self, output: &mut dyn io::Write) -> io::Result<bool> {
                output.write_all(&self.0.load(Ordering::Relaxed).to_le_bytes())?;
                Ok(true)
            }
            fn restore_snapshot(&self, _: u64, _: crate::LeaderEpoch, input: &mut dyn io::Read) -> io::Result<()> {
                let mut bytes = [0; 8];
                input.read_exact(&mut bytes)?;
                self.0.store(u64::from_le_bytes(bytes), Ordering::Relaxed);
                Ok(())
            }
        }

        let mut listeners = Vec::new();
        for port in 17860..=17898 {
            if let Ok(listener) = TcpListener::bind(("127.0.0.1", port)).await { listeners.push(listener); }
            if listeners.len() == 4 { break; }
        }
        assert_eq!(listeners.len(), 4);
        let addresses: Vec<_> = listeners.iter().map(|listener| listener.local_addr().unwrap()).collect();
        let peers: Vec<_> = addresses[..3].iter().enumerate().map(|(i, addr)| PeerAddr {
            id: i as u64 + 1, raft_addr: addr.to_string(),
        }).collect();
        let names = ["first.test", "second.test", "third.test", "fourth.test", "outside.test"];
        let tls_peers: BTreeMap<_, _> = names.iter().enumerate().map(|(i, name)| {
            (i as u64 + 1, (name.to_string(), root.join(format!("{name}.pem"))))
        }).collect();
        let secret = cassql_core::det::DetSeed::fresh().seed.to_vec();
        let mut startup = JoinSet::new();
        for (i, listener) in listeners.into_iter().enumerate() {
            let name = names[i];
            let tls = PeerTls::from_files(&root.join("ca.pem"), &root.join(format!("{name}.pem")),
                &root.join(format!("{name}.key")), tls_peers.clone()).unwrap();
            let options = ClusterOptions { node_id: i as u64 + 1, listen: addresses[i].to_string(), peers: peers.clone(),
                dir: root.join(format!("raft-{i}")), secret: secret.clone(), heartbeat_ms: 150, election_min_ms: 650, election_max_ms: 1300 };
            let counter = Arc::new(Counter::default());
            startup.spawn(async move { (ClusterNode::start_with_peer_tls(options, counter.clone(), listener, tls, false, i == 3).await.unwrap(), counter) });
        }
        let mut nodes = Vec::new();
        while let Some(node) = startup.join_next().await { nodes.push(node.unwrap()); }
        let leader = timeout(Duration::from_secs(20), async {
            loop {
                if let Some((node, _)) = nodes.iter().find(|(node, _)| node.is_leader()) {
                    if node.authorize_read(Duration::from_secs(2)).await.is_ok() { break node.node_id(); }
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }).await.unwrap();
        let retired = nodes.iter().position(|(node, _)| node.node_id() != leader && node.node_id() != 4).unwrap();
        let (retired, _) = nodes.swap_remove(retired);
        let retired_id = retired.node_id();
        let retired_index = (retired_id - 1) as usize;
        retired.shutdown().await.unwrap();
        let primary = &nodes.iter().find(|(node, _)| node.node_id() == leader).unwrap().0;
        primary.propose(b"registro confirmado".to_vec()).await.unwrap();
        let (learner, counter) = nodes.iter().find(|(node, _)| node.node_id() == 4).unwrap();
        assert!(!learner.is_voter(4));
        assert!(learner.snapshot_index().is_none());
        let address = addresses[3].to_string();
        let outside = Network::new(5, primary.cipher.clone()).with_peer_tls(PeerTls::from_files(
            &root.join("ca.pem"), &root.join("outside.test.pem"), &root.join("outside.test.key"), tls_peers.clone(),
        ).unwrap());
        for (rpc, version) in [(Rpc::SqlV2, "V2"), (Rpc::SqlV3, "V3"), (Rpc::SqlV4, "V4")] {
            assert!(primary.network.supports_sql(4, &address, rpc).await, "sondagem {version} antes da admissão");
            let mut session = Session::connect(&address, &outside, 4, rpc).await.unwrap();
            let _ = session.write(&outside.cipher, REQUEST, &[]).await;
            assert!(timeout(HANDSHAKE_LIMIT, session.read(&outside.cipher, RESPONSE)).await.unwrap().is_err());
        }
        let intent = NodeReplacement {
            request: Uuid::new_v4(), retired_id, new_id: 4, raft_addr: addresses[3],
            tds_addr: "127.0.0.1:17899".parse().unwrap(),
        };
        let operator = ReplacementOperator { login: "fixture".into(), principal_id: 1 };
        let denied = ReplacementOperator { login: "fixture".into(), principal_id: 2 };
        assert!(primary.replace_node(intent.clone(), denied, Duration::from_secs(10)).await.is_err());
        assert!(primary.replacements().unwrap().is_empty());
        // Deixa a intenção e o aprendiz confirmados, mas impede a primeira promoção.
        let paused = learner.admission.write().await;
        for rpc in [Rpc::SqlV2, Rpc::SqlV3, Rpc::SqlV4] {
            assert!(primary.network.supports_sql(4, &address, rpc).await, "sondagem de formato com a admissão ocupada");
        }
        assert_eq!(primary.replace_node(intent.clone(), operator.clone(), Duration::from_secs(8)).await.unwrap(), ReplacementStatus::Waiting);
        assert_eq!(primary.replacements().unwrap(), vec![intent.clone()]);
        drop(paused);
        learner.wait_for_recovery(Duration::from_secs(15)).await.unwrap();
        let membership = primary.raft.metrics().borrow_watched().committed_membership_config.clone();
        let prior = membership.get_joint_config()[0].clone();
        let mut target = prior.clone();
        target.remove(&retired_id);
        target.insert(4);
        let joint = Membership::new(vec![prior, target], membership.membership().nodes()
            .map(|(&id, node)| (id, node.clone())).collect::<BTreeMap<_, _>>()).unwrap();
        primary.raft.append_membership(joint, openraft::EntryPayload::Blank,
            crate::membership_preconditions(primary.leader_epoch().unwrap(), *membership.log_id())).await.unwrap();
        // Simula o operador retomando depois que só a etapa conjunta foi confirmada.
        assert_eq!(primary.replace_node(intent.clone(), operator.clone(), Duration::from_secs(30)).await.unwrap(), ReplacementStatus::Promoted);
        assert_eq!(primary.replace_node(intent.clone(), operator.clone(), Duration::from_secs(10)).await.unwrap(), ReplacementStatus::Promoted);
        learner.wait_for_recovery(Duration::from_secs(10)).await.unwrap();
        assert!(learner.is_voter(4));
        assert!(!primary.is_voter(retired_id));
        assert_eq!(counter.0.load(Ordering::Relaxed), 1);

        // A folha válida de um aposentado ou de um seguidor não comprova liderança.
        let next_listener = (17860..=17898).filter(|port| addresses.iter().all(|address| address.port() != *port)).find_map(|port| std::net::TcpListener::bind(("127.0.0.1", port)).ok())
            .expect("porta Raft para o aprendiz seguinte");
        next_listener.set_nonblocking(true).unwrap();
        let next_addr = next_listener.local_addr().unwrap().to_string();
        let next_options = ClusterOptions { node_id: 5, listen: next_addr.clone(), peers: peers.clone(),
            dir: root.join("raft-next"), secret: secret.clone(), heartbeat_ms: 150, election_min_ms: 650, election_max_ms: 1300 };
        let voters = primary.raft.metrics().borrow_watched().committed_membership_config.membership().nodes()
            .map(|(&id, peer)| (id, peer.addr.parse().unwrap())).collect();
        let next_tls = PeerTls::from_files(&root.join("ca.pem"), &root.join("outside.test.pem"),
            &root.join("outside.test.key"), tls_peers.clone()).unwrap().with_replacement_voters(voters);
        let next = ClusterNode::start_with_peer_tls(next_options, Arc::new(Counter::default()),
            TcpListener::from_std(next_listener).unwrap(), next_tls, false, true).await.unwrap();
        assert!(primary.network.supports_sql_v2(5, &next_addr).await);
        assert!(!learner.network.supports_sql_v2(5, &next_addr).await);
        assert!(next.snapshot_index().is_none());

        let old_listener = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match TcpListener::bind(addresses[retired_index]).await {
                    Ok(listener) => break listener,
                    Err(error) if error.kind() == std::io::ErrorKind::AddrInUse => tokio::time::sleep(Duration::from_millis(50)).await,
                    Err(error) => panic!("Falha ao reabrir a porta do nó aposentado: {error}"),
                }
            }
        }).await.expect("A porta do nó aposentado não foi liberada");
        let old_name = names[retired_index];
        let old_tls = PeerTls::from_files(&root.join("ca.pem"), &root.join(format!("{old_name}.pem")),
            &root.join(format!("{old_name}.key")), tls_peers).unwrap();
        let old_options = ClusterOptions { node_id: retired_id, listen: addresses[retired_index].to_string(), peers,
            dir: root.join(format!("raft-{retired_index}")), secret, heartbeat_ms: 150, election_min_ms: 650, election_max_ms: 1300 };
        let old = ClusterNode::start_with_peer_tls(old_options, Arc::new(Counter::default()), old_listener, old_tls, false, false).await.unwrap();
        assert!(!old.network.supports_sql_v2(5, &next_addr).await);
        assert!(old.authorize_read(Duration::from_secs(3)).await.is_err());
        old.shutdown().await.unwrap();
        next.shutdown().await.unwrap();
        let leader_pos = nodes.iter().position(|(node, _)| node.node_id() == leader).unwrap();
        let (primary, _) = nodes.swap_remove(leader_pos);
        for (node, _) in nodes { node.shutdown().await.unwrap(); }
        assert_ne!(primary.replace_node(intent, operator, Duration::from_secs(3)).await.ok(), Some(ReplacementStatus::Promoted));
        assert_eq!(primary.replacements().unwrap().len(), 1);
        primary.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn staging_sincroniza_e_confere_os_bytes_gravados() {
        let dir = std::env::temp_dir().join(format!("cassql_snapshot_verify_{}", Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let snapshot = SnapshotFile::stage(&dir).unwrap();
        let mut file = tokio::fs::File::from_std(snapshot.file.try_clone().unwrap());
        let bytes = vec![b'a'; SNAPSHOT_CHUNK + 1];
        let manifest = SnapshotManifest {
            meta: SnapshotMeta::default(), len: bytes.len() as u64,
            digest: sha2::Sha256::digest(&bytes).into(), format: 1, sql_v3: false, replacements: Vec::new(), rotations: Default::default(), shard_records: Default::default(), sql_policy_index: None,
        };
        file.write_all(&bytes).await.unwrap();
        verify_snapshot_staging(&mut file, &manifest, None).await.unwrap();

        file.rewind().await.unwrap();
        file.write_all(b"b").await.unwrap();
        assert!(matches!(verify_snapshot_staging(&mut file, &manifest, None).await,
            Err(error) if error.kind() == io::ErrorKind::InvalidData));
        file.set_len(1).await.unwrap();
        assert!(matches!(verify_snapshot_staging(&mut file, &manifest, None).await,
            Err(error) if error.kind() == io::ErrorKind::InvalidData));
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn staging_propaga_falha_de_escrita_pendente() {
        let dir = std::env::temp_dir().join(format!("cassql_snapshot_write_{}", Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let snapshot = SnapshotFile::stage(&dir).unwrap();
        let mut file = tokio::fs::File::from_std(snapshot.file.try_clone().unwrap());
        let lock = std::fs::OpenOptions::new().write(true)
            .open(std::fs::read_dir(&dir).unwrap().next().unwrap().unwrap().path()).unwrap();
        lock.try_lock().unwrap();
        let bytes = b"checkpoint";
        let manifest = SnapshotManifest {
            meta: SnapshotMeta::default(), len: bytes.len() as u64,
            digest: sha2::Sha256::digest(bytes).into(), format: 1, sql_v3: false, replacements: Vec::new(), rotations: Default::default(), shard_records: Default::default(), sql_policy_index: None,
        };
        file.write_all(bytes).await.unwrap();
        let error = verify_snapshot_staging(&mut file, &manifest, None).await.unwrap_err();
        assert_eq!(error.raw_os_error(), Some(33));
        assert_eq!(snapshot.file.metadata().unwrap().len(), 0);
    }

    #[tokio::test]
    async fn transferencia_retoma_apos_queda_e_recusa_identidade_diferente() {
        struct Fixture;
        impl Applier for Fixture { fn apply(&self, _: u64, _: &[u8]) {} }
        let listener = (17660..=17699).find_map(|port| std::net::TcpListener::bind(("127.0.0.1", port)).ok())
            .expect("porta 176xx disponível");
        listener.set_nonblocking(true).unwrap();
        let listener = TcpListener::from_std(listener).unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let peers = BTreeMap::from([(1, BasicNode::default()), (2, BasicNode::default()), (3, BasicNode::default())]);
        let cipher = Arc::new(Aes256GcmCipher::generate());
        let root = std::env::temp_dir().join(format!("cassql_snapshot_receive_{}", Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let vote = Vote::new_committed(1, 1);
        let boundary = LogId::new(vote.leader_id().to_committed(), 0);
        let members = Membership::new(vec![peers.keys().copied().collect()], peers.clone()).unwrap();
        let data = vec![b'a'; SNAPSHOT_CHUNK + 1];
        let manifest = SnapshotManifest {
            meta: SnapshotMeta { last_log_id: Some(boundary), last_membership: StoredMembership::new(Some(boundary), members) },
            len: data.len() as u64, digest: sha2::Sha256::digest(&data).into(), format: 1, sql_v3: false, replacements: Vec::new(), rotations: Default::default(), shard_records: Default::default(), sql_policy_index: None,
        };
        let transfer = |manifest: SnapshotManifest, from, vote, end| {
            let (listener, address, peers, cipher, root, data) = (&listener, &address, &peers, &cipher, &root, &data);
            async move {
                let node = Network::new(2, cipher.clone()); // Nova instância, sem estado de recepção em memória.
                let sender = Network::new(from, cipher.clone());
                let receive = async {
                    let (stream, _) = listener.accept().await.unwrap();
                    let mut session = Session::accept(stream, &node, peers).await?;
                    let slot = Arc::new(Arc::new(Semaphore::new(1)).try_acquire_owned().unwrap());
                    node.receive_snapshot(&mut session, root, peers, &Fixture, slot).await
                };
                let send = async {
                    let mut session = Session::connect(address, &sender, 2, Rpc::SnapshotResume).await.ok()?;
                    session.write(cipher, REQUEST, &encode(&(vote, manifest)).unwrap()).await.ok()?;
                    let offset = decode::<Result<u64, String>>(&session.read(cipher, RESPONSE).await.ok()?).unwrap().ok()?;
                    session.advance().unwrap();
                    for chunk in data[offset as usize..end].chunks(SNAPSHOT_CHUNK) {
                        session.write(cipher, REQUEST, chunk).await.unwrap();
                        session.advance().unwrap();
                    }
                    if end == data.len() { assert!(session.read(cipher, RESPONSE).await.unwrap().is_empty()); }
                    Some(offset)
                };
                timeout(Duration::from_secs(10), async { tokio::join!(send, receive) }).await.unwrap()
            }
        };
        let (offset, result) = transfer(manifest.clone(), 1, vote, SNAPSHOT_CHUNK).await;
        assert_eq!(offset, Some(0));
        assert!(matches!(result, Err(error) if error.kind() == io::ErrorKind::UnexpectedEof));
        let (offset, result) = transfer(manifest.clone(), 4, Vote::new_committed(2, 4), 0).await;
        assert_eq!(offset, None);
        assert!(matches!(result, Err(error) if error.kind() == io::ErrorKind::PermissionDenied));
        let (offset, result) = transfer(manifest.clone(), 1, vote, data.len()).await;
        assert_eq!(offset, Some(SNAPSHOT_CHUNK as u64));
        drop(result.unwrap());

        let changed = SnapshotManifest { meta: SnapshotMeta { last_log_id: Some(LogId::new(vote.leader_id().to_committed(), 1)),
            ..manifest.meta.clone() }, ..manifest.clone() };
        let (offset, result) = transfer(changed.clone(), 1, vote, SNAPSHOT_CHUNK).await;
        assert_eq!(offset, Some(0), "mesmo conteúdo, outro manifesto");
        assert!(result.is_err());
        let (offset, result) = transfer(changed, 3, Vote::new_committed(2, 3), data.len()).await;
        assert_eq!(offset, Some(0), "mesmo manifesto, outro remetente autorizado");
        drop(result.unwrap());

        let changed = SnapshotManifest { digest: [0; 32], ..manifest };
        let (offset, result) = transfer(changed, 1, vote, data.len()).await;
        assert_eq!(offset, Some(0));
        assert!(matches!(result, Err(error) if error.kind() == io::ErrorKind::InvalidData));
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 0);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn espaco_insuficiente_recusa_antes_de_criar_parcial() {
        let root = std::env::temp_dir().join(format!("cassql_snapshot_space_{}", Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let len = 2 << 30;
        let denied = SnapshotFile::resume(&root, [1; 32], len, |offset| require_disk_space(len - offset + len, 3 << 30));
        assert!(matches!(denied, Err(error) if error.kind() == io::ErrorKind::StorageFull));
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 0);
        std::fs::remove_dir(root).unwrap();
    }

    #[tokio::test]
    async fn no_antigo_mantem_protocolo_ate_um_gib() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let cipher = Arc::new(Aes256GcmCipher::generate());
        let peer = Network::new(2, cipher.clone());
        let client = Client { network: Network::new(1, cipher), target: 2,
            addr: listener.local_addr().unwrap().to_string(), session: None };
        let reject_resume = || async {
            let (mut stream, _) = listener.accept().await.unwrap();
            assert_eq!(stream.read_u64_le().await.unwrap(), 1);
            assert_eq!(stream.read_u8().await.unwrap(), Rpc::SnapshotResume as u8);
            // O parser antigo recusa o RPC antes da prova do servidor.
        };
        let legacy = async {
            reject_resume().await;
            let (stream, _) = listener.accept().await.unwrap();
            assert!(matches!(Session::accept(stream, &peer, &BTreeMap::from([(1, BasicNode::default())])).await,
                Ok(session) if session.rpc == Rpc::Snapshot));
        };
        let (session, ()) = tokio::join!(client.snapshot_session(LEGACY_SNAPSHOT_BYTES, HANDSHAKE_LIMIT), legacy);
        assert!(matches!(session, Ok(session) if session.rpc == Rpc::Snapshot));
        let (session, ()) = tokio::join!(client.snapshot_session(LEGACY_SNAPSHOT_BYTES + 1, HANDSHAKE_LIMIT), reject_resume());
        assert!(matches!(session, Err(error) if error.kind() == io::ErrorKind::Unsupported));
    }

    #[tokio::test]
    async fn imagem_v3_recusada_antes_de_enviar_a_no_antigo() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let cipher = Arc::new(Aes256GcmCipher::generate());
        let mut client = Client { network: Network::new(1, cipher), target: 2,
            addr: listener.local_addr().unwrap().to_string(), session: None };
        let dir = std::env::temp_dir().join(format!("cassql_v3_snapshot_{}", Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let vote = Vote::new_committed(1, 1);
        let boundary = LogId::new(vote.leader_id().to_committed(), 0);
        let peers = BTreeMap::from([(1, BasicNode::default()), (2, BasicNode::default())]);
        let members = Membership::new(vec![peers.keys().copied().collect()], peers).unwrap();
        let meta = SnapshotMeta { last_log_id: Some(boundary), last_membership: StoredMembership::new(Some(boundary), members) };
        let mut snapshot = SnapshotFile::stage(&dir).unwrap();
        snapshot.manifest = Some(SnapshotManifest { meta: meta.clone(), len: 1, digest: [0; 32], format: 1, sql_v3: true, sql_policy_index: None,
            replacements: Vec::new(), rotations: Default::default(), shard_records: Default::default() });
        let old = async {
            let (mut stream, _) = listener.accept().await.unwrap();
            assert_eq!(stream.read_u64_le().await.unwrap(), 1);
            assert_eq!(stream.read_u8().await.unwrap(), Rpc::SqlV3 as u8);
            // O 0.2.5 fecha a conexão ao ver o tipo desconhecido, sem receber o manifesto.
        };
        let (result, ()) = tokio::join!(client.full_snapshot(vote, Snapshot { meta, snapshot }, std::future::pending(),
            RPCOption::new(HANDSHAKE_LIMIT)), old);
        assert!(result.unwrap_err().to_string().contains("exige atualizar o nó"));
        assert!(timeout(Duration::from_millis(50), listener.accept()).await.is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
