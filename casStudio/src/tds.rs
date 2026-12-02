//! Conexao TDS (PreLogin, Login7, TLS 8.0, pacotes). A execucao de lotes fica em `exec.rs`.

use crate::tdsdata::{next_token, Column, Env, PErr, Tok};
use anyhow::{anyhow, bail, Result};
use cassql_tds::*;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, SignatureScheme};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
use std::sync::Arc;
use std::time::{Duration, Instant};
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

#[derive(Debug, Clone)]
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
    format!("Msg {}, Nível {}, Estado {}: {}", m.number, m.severity, m.state, m.text)
}

struct Handshake {
    reader: Reader,
    writer: Writer,
    db: String,
    in_txn: bool,
    packet_size: usize,
}

/// TCP + (TLS) + PreLogin + Login7.
async fn handshake(c: &Creds, counters: Arc<Counters>) -> Result<Handshake> {
    let limit = Duration::from_secs(if c.timeout_s == 0 { 15 } else { c.timeout_s });
    let strict = c.encrypt.eq_ignore_ascii_case("strict");
    let addr = format!("{}:{}", c.host, c.port);
    let tcp = tokio::time::timeout(limit, TcpStream::connect((c.host.as_str(), c.port)))
        .await
        .map_err(|_| anyhow!("Tempo limite ao conectar a {addr}. Verifique o nome do servidor e a porta."))?
        .map_err(|e| anyhow!("Não foi possível conectar a {addr}: {e}"))?;
    let _ = tcp.set_nodelay(true);
    let stream: Box<dyn Io> = if strict {
        let cfg = tls_config(c.trust_cert, &c.ca_cert)?;
        let name = ServerName::try_from(c.host.trim().trim_start_matches('[').trim_end_matches(']').to_string()).map_err(|_| anyhow!("nome de servidor inválido para TLS: '{}'", c.host))?;
        let tls = tokio::time::timeout(limit, TlsConnector::from(cfg).connect(name, tcp))
            .await
            .map_err(|_| anyhow!("Tempo limite no handshake TLS com {addr}."))?
            .map_err(|e| anyhow!("Falha no handshake TLS (TDS 8.0) com {addr}: {e}"))?;
        Box::new(tls)
    } else {
        Box::new(tcp)
    };
    let (r, w) = tokio::io::split(stream);
    let mut writer = Writer { w, packet_size: DEFAULT_PACKET_SIZE, spid: 0, counters: counters.clone() };
    let mut reader = Reader { r, buf: Vec::new(), pos: 0, eom: false, counters, timeout: Some(limit) };

    let pre = encode_prelogin_response_full(PreLoginVersion::SQL_SERVER_2022, if strict { EncryptionMode::Req } else { EncryptionMode::NotSup }, "", std::process::id(), false);
    writer.send(PacketType::PreLogin as u8, &pre).await?;
    reader.begin();
    // a resposta do PreLogin nao e uma sequencia de tokens: leia a mensagem inteira e descarte
    while !reader.eom {
        reader.packet().await?;
    }
    let reply = reader.take_pending();
    let _ = parse_prelogin(&reply).map_err(|e| anyhow!("resposta PreLogin inválida: {e}"))?;

    let req = Login7Request {
        tds_version: if strict { TDS_8_0 } else { TDS_7_4 },
        packet_size: 4096,
        client_pid: std::process::id(),
        host_name: cassql_platform::PlatformInfo::current().hostname,
        username: c.user.clone(),
        password: c.password.clone(),
        app_name: c.app_name.clone(),
        server_name: c.host.clone(),
        clt_int_name: "cas Management Studio".into(),
        language: String::new(),
        database: c.database.clone(),
        ..Login7Request::default()
    };
    writer.send(PacketType::Login7 as u8, &encode_login7(&req)).await?;
    reader.begin();
    let (mut errors, mut ack, mut db, mut ps, mut in_txn) = (Vec::new(), false, "master".to_string(), DEFAULT_PACKET_SIZE, false);
    while let Some(t) = reader.next(&[]).await? {
        match t {
            Tok::Error(m) => errors.push(fmt_server_error(&m)),
            Tok::LoginAck { .. } => ack = true,
            Tok::Env(Env::Database(d)) => db = d,
            Tok::Env(Env::PacketSize(n)) => ps = (n as usize).clamp(512, 32767),
            Tok::Env(Env::BeginTran(_)) => in_txn = true,
            _ => {}
        }
    }
    if !errors.is_empty() {
        bail!("{}", errors.join("\n"));
    }
    if !ack {
        bail!("O servidor não confirmou o logon (LOGINACK ausente).");
    }
    writer.packet_size = ps;
    reader.timeout = None;
    Ok(Handshake { reader, writer, db, in_txn, packet_size: ps })
}

/// Abre uma conexao e a registra com o id dado.
pub async fn open(c: &Creds, id: u64) -> Result<Arc<Conn>> {
    let counters = Arc::new(Counters::default());
    let Handshake { reader, writer, db, in_txn, packet_size } = handshake(c, counters.clone()).await?;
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
    }))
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
    let hs = match handshake(&cr, conn.counters.clone()).await {
        Ok(h) => h,
        Err(_) if cr.database != conn.creds.database => handshake(&conn.creds, conn.counters.clone()).await?,
        Err(e) => return Err(e),
    };
    let Handshake { mut reader, mut writer, mut db, packet_size, .. } = hs;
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

    async fn pair() -> (Reader, TcpStream) {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let (c, s) = tokio::join!(TcpStream::connect(addr), l.accept());
        let (r, _w) = tokio::io::split(Box::new(c.unwrap()) as Box<dyn Io>);
        (Reader { r, buf: Vec::new(), pos: 0, eom: false, counters: Arc::new(Counters::default()), timeout: None }, s.unwrap().0)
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