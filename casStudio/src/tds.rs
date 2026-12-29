//! Conexao TDS (PreLogin, Login7, TLS 8.0, pacotes). A execucao de lotes fica em `exec.rs`.

use crate::tdsdata::{next_token, Column, Env, PErr, Tok};
use anyhow::{anyhow, bail, Result};
use cassql_tds::*;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, SignatureScheme};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;

pub const LOST_MSG: &str = "A conexão foi encerrada pelo servidor.";
const TDS8_ALPN: &[u8] = b"tds/8.0";

/// Erro de transporte: a conexao nao e mais utilizavel.
#[derive(Debug)]
pub struct IoLost(pub String);
impl std::fmt::Display for IoLost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for IoLost {}

pub trait Io: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> Io for T {}
type Rh = tokio::io::ReadHalf<Box<dyn Io>>;
type Wh = tokio::io::WriteHalf<Box<dyn Io>>;

#[derive(Clone)]
pub struct Creds {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub password: String,
    pub database: String,
    pub encrypt: String,
    pub trust_cert: bool,
    pub ca_cert: String,
    pub app_name: String,
    pub timeout_s: u64,
    pub auth_method: String,
}

/// Métodos exibidos pelo casStudio. A enumeração fica no cliente para que o contrato JSON
/// permaneça estável e o LOGIN7 continue compatível com o fluxo SQL existente.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthMethod {
    Sql,
    Windows,
    EntraInteractive,
    EntraPassword,
    EntraIntegrated,
    EntraServicePrincipal,
    EntraManagedIdentity,
    EntraDefault,
}

impl AuthMethod {
    pub fn parse(value: &str) -> Result<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "sql" => Ok(Self::Sql),
            "windows" => Ok(Self::Windows),
            "entra_interactive" => Ok(Self::EntraInteractive),
            "entra_password" => Ok(Self::EntraPassword),
            "entra_integrated" => Ok(Self::EntraIntegrated),
            "entra_service_principal" => Ok(Self::EntraServicePrincipal),
            "entra_managed_identity" => Ok(Self::EntraManagedIdentity),
            "entra_default" => Ok(Self::EntraDefault),
            _ => bail!("Método de autenticação não reconhecido."),
        }
    }

    pub fn is_entra(self) -> bool {
        !matches!(self, Self::Sql | Self::Windows)
    }

    pub fn entra_available(self) -> bool {
        self.is_entra() && self.check_entra_policy().is_ok() && entra_settings(self).is_ok()
    }

    fn check_entra_policy(self) -> Result<()> {
        if self == Self::EntraIntegrated && !cfg!(windows) {
            bail!("O Microsoft Entra Integrado exige Windows.");
        }
        if self == Self::EntraPassword && std::env::var("CASSQL_ENTRA_ALLOW_ROPC").as_deref() != Ok("1") {
            bail!("A autenticação legada Microsoft Entra por senha está desabilitada.");
        }
        Ok(())
    }
}

struct EntraSettings {
    helper: PathBuf,
    tenant: String,
    resource: String,
    client_id: Option<String>,
}

fn entra_settings(method: AuthMethod) -> Result<EntraSettings> {
    let helper = std::env::var_os("CASSQL_ENTRA_HELPER").map(PathBuf::from)
        .filter(|path| path.is_absolute() && path.is_file())
        .ok_or_else(|| anyhow!("Configure o caminho absoluto do auxiliar CASSQL_ENTRA_HELPER."))?;
    let tenant = std::env::var("CASSQL_ENTRA_TENANT_ID").map_err(|_| anyhow!("Configure CASSQL_ENTRA_TENANT_ID."))?;
    let resource = std::env::var("CASSQL_ENTRA_RESOURCE").ok()
        .filter(|resource| cassql_core::config::valid_entra_resource(resource))
        .ok_or_else(|| anyhow!("Configure a URI do recurso em CASSQL_ENTRA_RESOURCE."))?;
    let public_client = matches!(method, AuthMethod::EntraInteractive | AuthMethod::EntraPassword | AuthMethod::EntraIntegrated);
    let client_id = public_client.then(|| std::env::var("CASSQL_ENTRA_CLIENT_ID")
        .map_err(|_| anyhow!("Configure CASSQL_ENTRA_CLIENT_ID para o cliente público."))).transpose()?;
    Ok(EntraSettings { helper, tenant, resource, client_id })
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct EntraToken {
    token: String,
    expires_at: i64,
    cacheable: bool,
}

/// Renova o token Entra quando restar menos que isto; o servidor encerra a sessão na expiração.
pub const ENTRA_RENEW_BEFORE: Duration = Duration::from_secs(120);

fn unix_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(u64::MAX, |now| now.as_secs())
}

/// `expires_at` = 0 indica conexão sem token Entra.
pub fn entra_renewal_due(expires_at: u64, now: u64) -> bool {
    expires_at != 0 && expires_at <= now.saturating_add(ENTRA_RENEW_BEFORE.as_secs())
}

impl EntraToken {
    fn usable_for(&self, margin: u64) -> bool {
        u64::try_from(self.expires_at).is_ok_and(|expiry| expiry > unix_now().saturating_add(margin))
            && !self.token.is_empty() && self.token.len() <= 32 * 1024
    }

    fn usable(&self) -> bool {
        self.usable_for(15)
    }
}

impl Drop for EntraToken {
    fn drop(&mut self) {
        std::mem::take(&mut self.token).into_bytes().fill(0);
    }
}

#[derive(PartialEq, Eq, Hash)]
struct EntraTokenKey {
    host: String,
    port: u16,
    tenant: String,
    resource: String,
    client_id: Option<String>,
    user: String,
}

// Reuso em memória para reabertura interativa com a mesma conta informada.
async fn acquire_entra_token(c: &Creds, auth: AuthMethod, limit: Duration) -> Result<Arc<EntraToken>> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<HashMap<EntraTokenKey, Arc<EntraToken>>>> = std::sync::OnceLock::new();
    auth.check_entra_policy()?;
    let EntraSettings { helper, tenant, resource, client_id } = entra_settings(auth)?;
    let needs_secret = matches!(auth, AuthMethod::EntraPassword | AuthMethod::EntraServicePrincipal);
    if needs_secret && (c.user.is_empty() || c.password.is_empty()) {
        bail!("Informe o logon e a credencial do Microsoft Entra.");
    }
    let method = c.auth_method.trim().to_ascii_lowercase();
    let key = (auth == AuthMethod::EntraInteractive && !c.user.is_empty()).then(|| EntraTokenKey { host: c.host.clone(), port: c.port,
        tenant: tenant.clone(), resource: resource.clone(), client_id: client_id.clone(), user: c.user.clone() });
    let cache = CACHE.get_or_init(|| std::sync::Mutex::new(HashMap::new()));
    if let Some(key) = &key {
        let mut entries = cache.lock().unwrap_or_else(|error| error.into_inner());
        // Um token perto da renovação não é reaproveitado.
        let margin = ENTRA_RENEW_BEFORE.as_secs() + 30;
        entries.retain(|_, token| token.usable_for(margin));
        if let Some(token) = entries.get(key) {
            return Ok(token.clone());
        }
    }
    #[derive(serde::Serialize)]
    struct Acquisition<'a> {
        operation: &'static str,
        method: String,
        tenant: String,
        resource: String,
        client_id: Option<String>,
        user: &'a str,
        secret: Option<&'a str>,
    }
    let request = Acquisition { operation: "acquire", method,
        tenant, resource, client_id, user: &c.user, secret: needs_secret.then_some(c.password.as_str()) };
    let token: EntraToken = cassql_platform::entra_helper(&helper, &request, limit).await?;
    if !token.usable() { bail!("O Microsoft Entra não retornou um access token válido para envio."); }
    let token = Arc::new(token);
    if let Some(key) = key.filter(|_| token.cacheable) {
        let mut entries = cache.lock().unwrap_or_else(|error| error.into_inner());
        entries.retain(|_, token| token.usable());
        if entries.len() < 32 {
            entries.insert(key, token.clone());
        }
    }
    Ok(token)
}

/// Contadores acumulados da conexao (o delta por requisicao vira `Stats`).
#[derive(Default)]
pub struct Counters {
    pub pk_sent: AtomicU64,
    pub pk_recv: AtomicU64,
    pub b_sent: AtomicU64,
    pub b_recv: AtomicU64,
    pub wait_ns: AtomicU64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Snapshot {
    pub pk_sent: u64,
    pub pk_recv: u64,
    pub b_sent: u64,
    pub b_recv: u64,
    pub wait_ns: u64,
}

impl Counters {
    pub fn snap(&self) -> Snapshot {
        Snapshot { pk_sent: self.pk_sent.load(SeqCst), pk_recv: self.pk_recv.load(SeqCst), b_sent: self.b_sent.load(SeqCst), b_recv: self.b_recv.load(SeqCst), wait_ns: self.wait_ns.load(SeqCst) }
    }
}

pub struct Writer {
    w: Wh,
    pub packet_size: usize,
    spid: u16,
    counters: Arc<Counters>,
}

impl Writer {
    pub async fn send(&mut self, ptype: u8, data: &[u8]) -> Result<()> {
        let max = self.packet_size - PACKET_HEADER_SIZE;
        let n = if data.is_empty() { 1 } else { data.len().div_ceil(max) } as u64;
        write_packet_with_options_async(&mut self.w, ptype, data, self.spid, self.packet_size)
            .await
            .map_err(|e| anyhow::Error::new(IoLost(format!("{LOST_MSG} ({e})"))))?;
        self.counters.pk_sent.fetch_add(n, SeqCst);
        self.counters.b_sent.fetch_add(data.len() as u64 + n * PACKET_HEADER_SIZE as u64, SeqCst);
        Ok(())
    }
}

/// Leitor incremental de mensagens TDS: acumula os pacotes e entrega token a token.
pub struct Reader {
    r: Rh,
    buf: Vec<u8>,
    pos: usize,
    eom: bool,
    counters: Arc<Counters>,
    timeout: Option<Duration>,
}

impl Reader {
    /// Inicia a leitura de uma nova mensagem de resposta.
    pub fn begin(&mut self) {
        self.buf.clear();
        self.pos = 0;
        self.eom = false;
    }

    async fn packet(&mut self) -> Result<()> {
        let t0 = Instant::now();
        let lost = |e: String| anyhow::Error::new(IoLost(format!("{LOST_MSG} ({e})")));
        let mut h = [0u8; PACKET_HEADER_SIZE];
        let fut = async {
            self.r.read_exact(&mut h).await?;
            let len = u16::from_be_bytes([h[2], h[3]]) as usize;
            if len < PACKET_HEADER_SIZE {
                return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, format!("pacote TDS com tamanho invalido {len}")));
            }
            let start = self.buf.len();
            self.buf.resize(start + len - PACKET_HEADER_SIZE, 0);
            self.r.read_exact(&mut self.buf[start..]).await?;
            Ok(len)
        };
        let res = match self.timeout {
            Some(t) => tokio::time::timeout(t, fut).await.map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "tempo esgotado aguardando o servidor"))?,
            None => fut.await,
        };
        self.counters.wait_ns.fetch_add(t0.elapsed().as_nanos() as u64, SeqCst);
        let len = res.map_err(|e| lost(e.to_string()))?;
        self.counters.pk_recv.fetch_add(1, SeqCst);
        self.counters.b_recv.fetch_add(len as u64, SeqCst);
        if h[1] & STATUS_EOM != 0 {
            self.eom = true;
        }
        Ok(())
    }

    /// Proximo token; `None` quando a mensagem acabou e todos os bytes foram consumidos.
    pub async fn next(&mut self, cols: &[Column]) -> Result<Option<Tok>> {
        loop {
            if self.pos >= self.buf.len() && self.eom {
                return Ok(None);
            }
            if self.pos < self.buf.len() {
                match next_token(&self.buf[self.pos..], cols) {
                    Ok((tok, used)) => {
                        self.pos += used;
                        if self.pos > (1 << 20) && self.pos * 2 > self.buf.len() {
                            self.buf.drain(..self.pos);
                            self.pos = 0;
                        }
                        return Ok(Some(tok));
                    }
                    Err(PErr::Bad(m)) => return Err(anyhow::Error::new(IoLost(format!("Resposta TDS inválida: {m}")))),
                    Err(PErr::Incomplete) => {
                        if self.eom {
                            return Err(anyhow::Error::new(IoLost("Resposta TDS truncada pelo servidor.".into())));
                        }
                    }
                }
            }
            self.packet().await?;
        }
    }

    /// Sondagem sem bloqueio: o servidor fechou (FIN/RST) uma conexao ociosa? Qualquer byte recebido sem requisicao
    /// pendente tambem inutiliza a conexao (resposta fora de sincronia).
    pub async fn is_closed(&mut self) -> bool {
        let mut b = [0u8; 1];
        tokio::time::timeout(Duration::ZERO, self.r.read(&mut b)).await.is_ok()
    }

    pub fn take_pending(&mut self) -> Vec<u8> {
        let v = self.buf[self.pos..].to_vec();
        self.begin();
        v
    }
}

/// Estado de uma sessao: so uma requisicao por vez (guardado por Mutex em `Conn`).
pub struct Session {
    pub reader: Reader,
    pub database: String,
    pub in_txn: bool,
    pub txn_desc: [u8; 8],
    pub nocount: bool,
}

#[derive(Debug, Clone, Default)]
pub struct Info {
    pub spid: i64,
    pub server: String,
    pub version: String,
    pub product_version: String,
    pub edition: String,
    pub engine_edition: i64,
    pub login: String,
    pub packet_size: usize,
}

pub struct Conn {
    pub id: u64,
    pub creds: Creds,
    pub info: std::sync::RwLock<Info>,
    pub session: tokio::sync::Mutex<Session>,
    pub writer: Arc<tokio::sync::Mutex<Writer>>,
    pub counters: Arc<Counters>,
    /// Serializa cancel e o inicio/fim de cada requisicao (nenhum ATTENTION fica sem resposta lida).
    pub gate: tokio::sync::Mutex<()>,
    /// Ha uma requisicao em andamento (ja obteve a sessao).
    pub active: AtomicBool,
    /// O lote ja foi escrito no socket.
    pub sent: AtomicBool,
    pub cancel_req: AtomicBool,
    pub attn_sent: AtomicBool,
    pub timed_out: AtomicBool,
    pub dead: AtomicBool,
    /// Fim da ultima requisicao (keepalive de conexoes ociosas).
    pub idle_since: std::sync::Mutex<Instant>,
    /// Expiração (Unix, s) do token Entra da sessão atual; 0 sem Entra.
    pub entra_expires: AtomicU64,
}

impl Conn {
    pub async fn send_attention(&self) -> Result<()> {
        if self.attn_sent.swap(true, SeqCst) {
            return Ok(());
        }
        self.writer.lock().await.send(PacketType::Attention as u8, &[]).await
    }

    pub fn touch(&self) {
        *self.idle_since.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
    }

    pub fn idle_for(&self) -> Duration {
        self.idle_since.lock().unwrap_or_else(|e| e.into_inner()).elapsed()
    }

    pub fn entra_renewal_due(&self) -> bool {
        entra_renewal_due(self.entra_expires.load(SeqCst), unix_now())
    }

    /// Botao Cancelar. Devolve se havia algo em andamento.
    pub async fn cancel(&self) -> bool {
        let _g = self.gate.lock().await;
        if !self.active.load(SeqCst) {
            return false;
        }
        self.cancel_req.store(true, SeqCst);
        if self.sent.load(SeqCst) {
            let _ = self.send_attention().await;
        }
        true
    }
}
// ------------------------------------------------------------------ TLS

#[derive(Debug)]
struct TrustAll(Arc<rustls::crypto::CryptoProvider>);

impl ServerCertVerifier for TrustAll {
    fn verify_server_cert(&self, _: &CertificateDer<'_>, _: &[CertificateDer<'_>], _: &ServerName<'_>, _: &[u8], _: UnixTime) -> std::result::Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }
    fn verify_tls12_signature(&self, m: &[u8], c: &CertificateDer<'_>, d: &DigitallySignedStruct) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(m, c, d, &self.0.signature_verification_algorithms)
    }
    fn verify_tls13_signature(&self, m: &[u8], c: &CertificateDer<'_>, d: &DigitallySignedStruct) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(m, c, d, &self.0.signature_verification_algorithms)
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

fn tls_config(trust: bool, ca: &str) -> Result<Arc<rustls::ClientConfig>> {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let b = rustls::ClientConfig::builder_with_provider(provider.clone()).with_safe_default_protocol_versions().map_err(|e| anyhow!("configuração TLS inválida: {e}"))?;
    let mut cfg = if trust {
        b.dangerous().with_custom_certificate_verifier(Arc::new(TrustAll(provider))).with_no_client_auth()
    } else {
        let mut roots = rustls::RootCertStore::empty();
        if !ca.trim().is_empty() {
            let certs = cassql_crypto::load_certs_from_file(Path::new(ca)).map_err(|e| anyhow!("não foi possível ler o certificado da CA '{ca}': {e}"))?;
            for c in certs {
                roots.add(c).map_err(|e| anyhow!("certificado inválido em '{ca}': {e}"))?;
            }
        } else {
            let mut loaded = 0;
            for p in ["/etc/ssl/certs/ca-certificates.crt", "/etc/pki/tls/certs/ca-bundle.crt", "/etc/ssl/cert.pem"] {
                if Path::new(p).is_file() {
                    if let Ok(certs) = cassql_crypto::load_certs_from_file(Path::new(p)) {
                        loaded += roots.add_parsable_certificates(certs).0;
                        if loaded > 0 {
                            break;
                        }
                    }
                }
            }
            if loaded == 0 {
                bail!("A verificação do certificado exige o certificado da CA (campo 'ca_cert') neste sistema; ou marque 'Confiar no certificado do servidor'.");
            }
        }
        b.with_root_certificates(roots).with_no_client_auth()
    };
    cfg.alpn_protocols = vec![TDS8_ALPN.to_vec()];
    Ok(Arc::new(cfg))
}

// ------------------------------------------------------------------ conexao

pub fn fmt_server_error(m: &crate::tdsdata::ServerMsg) -> String {
    crate::i18n::tr(&format!("Msg {}, Nível {}, Estado {}: {}", m.number, m.severity, m.state, m.text))
}

struct Handshake {
    reader: Reader,
    writer: Writer,
    db: String,
    in_txn: bool,
    packet_size: usize,
    entra_expires: u64,
}

/// TCP + (TLS) + PreLogin + Login7.
async fn handshake(c: &Creds, counters: Arc<Counters>) -> Result<Handshake> {
    let auth = AuthMethod::parse(&c.auth_method)?;
    let windows = auth == AuthMethod::Windows;
    let entra = auth.is_entra();
    if windows {
        if !cfg!(windows) {
            bail!("A autenticação do Windows exige o casStudio executado no Windows.");
        }
        if c.trust_cert {
            bail!("A autenticação do Windows exige validação do certificado TLS do servidor.");
        }
    }
    if entra && c.trust_cert {
        bail!("A autenticação Microsoft Entra exige validação do certificado TLS do servidor.");
    }
    let limit = Duration::from_secs(if c.timeout_s == 0 { 15 } else { c.timeout_s.min(600) });
    // O navegador pode esperar a interação antes que comece o prazo de LOGIN7 do servidor.
    let entra_token = if entra {
        let provider_limit = if auth == AuthMethod::EntraInteractive { limit.max(Duration::from_secs(120)) } else { limit };
        Some(acquire_entra_token(c, auth, provider_limit).await?)
    } else {
        None
    };
    let strict = windows || entra || c.encrypt.eq_ignore_ascii_case("strict");
    let addr = format!("{}:{}", c.host, c.port);
    let tcp = tokio::time::timeout(limit, TcpStream::connect((c.host.as_str(), c.port)))
        .await
        .map_err(|_| anyhow!("Tempo limite ao conectar a {addr}. Verifique o nome do servidor e a porta."))?
        .map_err(|e| anyhow!("Não foi possível conectar a {addr}: {e}"))?;
    let _ = tcp.set_nodelay(true);
    #[cfg(windows)]
    let mut sspi = None;
    let stream: Box<dyn Io> = if strict {
        let cfg = tls_config(c.trust_cert, &c.ca_cert)?;
        let name = ServerName::try_from(c.host.trim().trim_start_matches('[').trim_end_matches(']').to_string()).map_err(|_| anyhow!("nome de servidor inválido para TLS: '{}'", c.host))?;
        let tls = tokio::time::timeout(limit, TlsConnector::from(cfg).connect(name, tcp))
            .await
            .map_err(|_| anyhow!("Tempo limite no handshake TLS com {addr}."))?
            .map_err(|e| anyhow!("Falha no handshake TLS (TDS 8.0) com {addr}: {e}"))?;
        if entra && tls.get_ref().1.alpn_protocol() != Some(TDS8_ALPN) {
            bail!("O servidor não negociou TDS 8.0 para a autenticação Microsoft Entra.");
        }
        #[cfg(windows)]
        if windows {
            if tls.get_ref().1.alpn_protocol() != Some(TDS8_ALPN) {
                bail!("O servidor não negociou TDS 8.0 para a autenticação Windows.");
            }
            let cert = tls.get_ref().1.peer_certificates().and_then(|chain| chain.first())
                .ok_or_else(|| anyhow!("O servidor não apresentou o certificado TLS."))?;
            let host = c.host.trim().trim_start_matches('[').trim_end_matches(']');
            let spn = format!("MSSQLSvc/{host}:{}", c.port);
            sspi = Some(login::windows_auth::Context::new(cert.as_ref(), Some(&spn))?);
        }
        Box::new(tls)
    } else {
        Box::new(tcp)
    };
    let (r, w) = tokio::io::split(stream);
    let mut writer = Writer { w, packet_size: DEFAULT_PACKET_SIZE, spid: 0, counters: counters.clone() };
    let mut reader = Reader { r, buf: Vec::new(), pos: 0, eom: false, counters, timeout: Some(limit) };

    let pre = packet::encode_prelogin_with_fedauth(PreLoginVersion::SQL_SERVER_2025,
        if strict { EncryptionMode::Req } else { EncryptionMode::NotSup }, "", std::process::id(), false, entra.then_some(true));
    writer.send(PacketType::PreLogin as u8, &pre).await?;
    reader.begin();
    // a resposta do PreLogin nao e uma sequencia de tokens: leia a mensagem inteira e descarte
    while !reader.eom {
        reader.packet().await?;
        if reader.buf.len() > login::LOGIN7_MAX_LEN { bail!("Resposta PreLogin excede o limite TDS."); }
    }
    let reply = reader.take_pending();
    let reply = parse_prelogin(&reply).map_err(|e| anyhow!("resposta PreLogin inválida: {e}"))?;

    #[cfg(windows)]
    let initial_sspi = match &mut sspi {
        Some(context) => context.step(None)?,
        None => Vec::new(),
    };
    #[cfg(not(windows))]
    let initial_sspi = Vec::new();
    if windows && initial_sspi.is_empty() {
        bail!("O Windows não iniciou a autenticação integrada.");
    }
    let req = Login7Request {
        tds_version: if strict { TDS_8_0 } else { TDS_7_4 },
        packet_size: 4096,
        client_pid: std::process::id(),
        host_name: cassql_platform::PlatformInfo::current().hostname,
        option_flags2: if windows { login::LOGIN7_INTEGRATED_SECURITY } else { 0 },
        username: if auth == AuthMethod::Sql { c.user.clone() } else { String::new() },
        password: if auth == AuthMethod::Sql { c.password.clone() } else { String::new() },
        sspi: initial_sspi,
        app_name: c.app_name.clone(),
        server_name: c.host.clone(),
        clt_int_name: "cas Management Studio".into(),
        language: String::new(),
        database: c.database.clone(),
        ..Login7Request::default()
    };
    let entra_expires = entra_token.as_ref().map_or(0, |token| u64::try_from(token.expires_at).unwrap_or(0));
    if let Some(token) = entra_token {
        if !token.usable() { bail!("O access token Microsoft Entra expirou durante a conexão."); }
        let mut wire_token: Vec<u8> = token.token.encode_utf16().flat_map(u16::to_le_bytes).collect();
        let feature = login::FedAuthFeature::SecurityToken { echo: reply.fed_auth_required == Some(1), token: &wire_token, nonce: None };
        let packet = login::encode_login7_with_fedauth(&req, &feature);
        wire_token.fill(0);
        let mut packet = packet?;
        let sent = writer.send(PacketType::Login7 as u8, &packet).await;
        packet.fill(0);
        sent?;
    } else {
        writer.send(PacketType::Login7 as u8, &encode_login7(&req)).await?;
    }
    reader.begin();
    let (mut errors, mut ack, mut db, mut ps, mut in_txn) = (Vec::new(), false, "master".to_string(), DEFAULT_PACKET_SIZE, false);
    let mut fedauth_ack = false;
    // Só a continuação SSPI (Windows) repete o laço; nos demais sistemas ele executa uma vez.
    #[cfg_attr(not(windows), allow(clippy::never_loop))]
    for _ in 0..8 {
        #[cfg(windows)]
        let mut continuation = None;
        while let Some(t) = reader.next(&[]).await? {
            match t {
                Tok::Error(_) if entra => errors.push("O servidor recusou o logon Microsoft Entra.".into()),
                Tok::Error(m) => errors.push(fmt_server_error(&m)),
                Tok::LoginAck { tds_version, .. } => {
                    if (windows || entra) && tds_version != TDS_8_0 {
                        bail!("O servidor confirmou uma versão TDS incompatível com a autenticação selecionada.");
                    }
                    ack = true;
                }
                Tok::FedAuthAck => {
                    if !entra || fedauth_ack { bail!("Confirmação FEDAUTH inesperada."); }
                    fedauth_ack = true;
                }
                Tok::Env(Env::Database(d)) => db = d,
                Tok::Env(Env::PacketSize(n)) => ps = (n as usize).clamp(512, 32767),
                Tok::Env(Env::BeginTran(_)) => in_txn = true,
                #[cfg(windows)]
                Tok::Sspi(token) => {
                    let context = sspi.as_mut().ok_or_else(|| anyhow!("Resposta SSPI inesperada."))?;
                    if continuation.is_some() {
                        bail!("Mais de uma resposta SSPI na mesma mensagem.");
                    }
                    continuation = Some(context.step(Some(&token.0))?);
                }
                _ => {}
            }
        }
        if !errors.is_empty() {
            bail!("{}", errors.join("\n"));
        }
        #[cfg(windows)]
        if ack && sspi.as_ref().is_some_and(|context| !context.complete()) {
            bail!("O servidor enviou LOGINACK antes de concluir o SSPI.");
        }
        #[cfg(windows)]
        if let Some(token) = continuation.filter(|token| !token.is_empty()) {
            if ack {
                bail!("O servidor encerrou o logon antes da resposta SSPI do cliente.");
            }
            writer.send(PacketType::Sspi as u8, &token).await?;
            reader.begin();
            continue;
        }
        break;
    }
    if !ack {
        bail!("O servidor não confirmou o logon (LOGINACK ausente).");
    }
    if entra && !fedauth_ack {
        bail!("O servidor não confirmou a autenticação Microsoft Entra.");
    }
    writer.packet_size = ps;
    reader.timeout = None;
    Ok(Handshake { reader, writer, db, in_txn, packet_size: ps, entra_expires })
}

/// Abre uma conexao e a registra com o id dado.
pub async fn open(c: &Creds, id: u64) -> Result<Arc<Conn>> {
    let counters = Arc::new(Counters::default());
    let Handshake { reader, writer, db, in_txn, packet_size, entra_expires } = connect_with_deadline(c, counters.clone()).await?;
    Ok(Arc::new(Conn {
        id,
        creds: c.clone(),
        info: std::sync::RwLock::new(Info { packet_size, ..Default::default() }),
        session: tokio::sync::Mutex::new(Session { reader, database: db, in_txn, txn_desc: [0; 8], nocount: false }),
        writer: Arc::new(tokio::sync::Mutex::new(writer)),
        counters,
        gate: tokio::sync::Mutex::new(()),
        active: AtomicBool::new(false),
        sent: AtomicBool::new(false),
        cancel_req: AtomicBool::new(false),
        attn_sent: AtomicBool::new(false),
        timed_out: AtomicBool::new(false),
        dead: AtomicBool::new(false),
        idle_since: std::sync::Mutex::new(Instant::now()),
        entra_expires: AtomicU64::new(entra_expires),
    }))
}

async fn connect_with_deadline(c: &Creds, counters: Arc<Counters>) -> Result<Handshake> {
    let seconds = if c.timeout_s == 0 { 15 } else { c.timeout_s.min(600) };
    let total = if AuthMethod::parse(&c.auth_method)? == AuthMethod::EntraInteractive { seconds.max(120) + seconds } else { seconds };
    tokio::time::timeout(Duration::from_secs(total), handshake(c, counters))
        .await
        .map_err(|_| anyhow!("Tempo limite durante a autenticação."))?
}

struct QResult {
    rows: Vec<Vec<Option<String>>>,
    error: Option<String>,
}

/// Lote simples (so durante a reconexao, antes de a conexao voltar a ser compartilhada).
async fn simple_query(reader: &mut Reader, writer: &mut Writer, sql: &str, db: &mut String) -> Result<QResult> {
    let mut p = encode_all_headers([0; 8], 1);
    for u in sql.encode_utf16() {
        p.extend_from_slice(&u.to_le_bytes());
    }
    reader.timeout = Some(Duration::from_secs(15));
    let res = async {
        writer.send(PacketType::SqlBatch as u8, &p).await?;
        reader.begin();
        let (mut cols, mut out) = (Vec::new(), QResult { rows: Vec::new(), error: None });
        while let Some(t) = reader.next(&cols).await? {
            match t {
                Tok::ColMeta(c) => cols = c,
                Tok::Row(r) => out.rows.push(r),
                Tok::Error(m) => out.error = Some(m.text),
                Tok::Env(Env::Database(d)) => *db = d,
                _ => {}
            }
        }
        Ok(out)
    }
    .await;
    reader.timeout = None;
    res
}

pub struct Reconnected {
    pub spid: i64,
    /// `USE` do banco anterior falhou (ex.: banco removido): o texto do servidor.
    pub db_warning: Option<String>,
}

/// Reabre a conexao TDS com as credenciais guardadas, restaura o banco corrente e troca leitor/escritor no lugar:
/// o `id` da conexao (e quem a segura) nao muda. Em caso de erro nada e alterado.
pub async fn reconnect(conn: &Conn, sess: &mut Session) -> Result<Reconnected> {
    let prev_db = sess.database.clone();
    // loga ja no banco corrente; se ele sumiu, volta ao padrao do logon e avisa
    let mut cr = conn.creds.clone();
    if !prev_db.is_empty() {
        cr.database = prev_db.clone();
    }
    let hs = match connect_with_deadline(&cr, conn.counters.clone()).await {
        Ok(h) => h,
        Err(_) if cr.database != conn.creds.database => connect_with_deadline(&conn.creds, conn.counters.clone()).await?,
        Err(e) => return Err(e),
    };
    let Handshake { mut reader, mut writer, mut db, packet_size, entra_expires, .. } = hs;
    let mut db_warning = None;
    if !prev_db.is_empty() && !prev_db.eq_ignore_ascii_case(&db) {
        let r = simple_query(&mut reader, &mut writer, &format!("USE [{}]", prev_db.replace(']', "]]")), &mut db).await?;
        db_warning = r.error;
    }
    let r = simple_query(&mut reader, &mut writer, "SELECT CAST(@@SPID AS int)", &mut db).await?;
    let spid = r.rows.first().and_then(|row| row.first().cloned().flatten()).and_then(|s| s.parse::<i64>().ok()).unwrap_or(0);

    sess.reader = reader;
    *conn.writer.lock().await = writer;
    sess.database = db;
    sess.in_txn = false;
    sess.txn_desc = [0; 8];
    sess.nocount = false;
    conn.entra_expires.store(entra_expires, SeqCst);
    for f in [&conn.attn_sent, &conn.dead] {
        f.store(false, SeqCst);
    }
    if let Ok(mut i) = conn.info.write() {
        i.spid = spid;
        i.packet_size = packet_size;
    }
    Ok(Reconnected { spid, db_warning })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt;
    use tokio::net::TcpListener;

    #[test]
    fn renovacao_entra_antes_da_expiracao() {
        let now = 1_000_000;
        assert!(!entra_renewal_due(0, now), "sem Entra não renova");
        assert!(!entra_renewal_due(now + ENTRA_RENEW_BEFORE.as_secs() + 1, now));
        assert!(entra_renewal_due(now + ENTRA_RENEW_BEFORE.as_secs(), now));
        assert!(entra_renewal_due(now - 1, now));
    }

    async fn pair() -> (Reader, TcpStream) {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let (c, s) = tokio::join!(TcpStream::connect(addr), l.accept());
        let (r, _w) = tokio::io::split(Box::new(c.unwrap()) as Box<dyn Io>);
        (Reader { r, buf: Vec::new(), pos: 0, eom: false, counters: Arc::new(Counters::default()), timeout: None }, s.unwrap().0)
    }

    #[test]
    fn authentication_methods_are_explicit() {
        assert_eq!(AuthMethod::parse("sql").unwrap(), AuthMethod::Sql);
        assert_eq!(AuthMethod::parse("windows").unwrap(), AuthMethod::Windows);
        assert_eq!(AuthMethod::parse("entra_interactive").unwrap(), AuthMethod::EntraInteractive);
        assert!(AuthMethod::parse("unknown").is_err());
    }

    #[tokio::test]
    async fn sondagem_detecta_fechamento_sem_bloquear() {
        let (mut r, mut srv) = pair().await;
        let t = Instant::now();
        assert!(!r.is_closed().await, "ociosa e aberta");
        assert!(!r.is_closed().await);
        assert!(t.elapsed() < Duration::from_millis(500));
        srv.shutdown().await.unwrap();
        drop(srv);
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(r.is_closed().await, "FIN do servidor");
    }

    #[tokio::test]
    async fn byte_inesperado_inutiliza_a_conexao() {
        let (mut r, mut srv) = pair().await;
        srv.write_all(&[1]).await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(r.is_closed().await);
    }
}
