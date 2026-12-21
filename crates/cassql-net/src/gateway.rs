use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use cassql_core::{CasError, CasResult};
use tokio::io::copy_bidirectional;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{watch, Semaphore};
use tokio::task::JoinSet;
use tokio::time::timeout;
use tokio_rustls::TlsConnector;
use tracing::{debug, warn};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

pub type RoutingTlsConfig = Arc<rustls::ClientConfig>;

pub fn routing_tls_config(ca_file: &std::path::Path) -> CasResult<RoutingTlsConfig> {
    let mut roots = rustls::RootCertStore::empty();
    for certificate in cassql_crypto::load_certs_from_file(ca_file)? {
        roots.add(certificate).map_err(|_| CasError::Invalid("CA de Routing inválida".into()))?;
    }
    if roots.is_empty() { return Err(CasError::Invalid("CA de Routing ausente".into())); }
    Ok(Arc::new(rustls::ClientConfig::builder().with_root_certificates(roots).with_no_client_auth()))
}

/// Confere o destino antes de anunciá-lo como rota TDS 8.0 Strict.
/// rustls valida a cadeia e a identidade do servidor conforme as raízes e o nome em `config`.
pub async fn verify_routing_tls(
    target: SocketAddr,
    server_name: &str,
    config: Arc<rustls::ClientConfig>,
) -> CasResult<()> {
    let server_name = rustls::pki_types::ServerName::try_from(server_name.to_owned())
        .map_err(|error| CasError::Invalid(format!("Nome TLS do destino inválido: {error}")))?;
    let mut config = config.as_ref().clone();
    config.alpn_protocols = vec![crate::server::TDS8_ALPN.to_vec()];

    timeout(CONNECT_TIMEOUT, async move {
        let stream = TcpStream::connect(target).await.map_err(CasError::Io)?;
        let tls = TlsConnector::from(Arc::new(config))
            .connect(server_name, stream)
            .await
            .map_err(|error| CasError::Protocol(format!("Validação TLS do destino de Routing falhou: {error}")))?;
        if tls.get_ref().1.alpn_protocol() != Some(crate::server::TDS8_ALPN) {
            return Err(CasError::Protocol("Destino TLS não negociou ALPN tds/8.0".into()));
        }
        Ok(())
    })
    .await
    .map_err(|_| CasError::Io(std::io::Error::new(
        std::io::ErrorKind::TimedOut,
        "Tempo limite TLS do destino de Routing excedido (3 s)",
    )))?
}

pub trait GatewayTargets: Send + Sync + 'static {
    /// Endereço TDS ("host:porta") do líder atual, se conhecido.
    fn rw_target(&self) -> Option<String>;

    /// Endereços TDS das réplicas (sem o líder), na ordem de preferência.
    fn ro_targets(&self) -> Vec<String>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GatewayKind {
    ReadWrite,
    ReadOnly,
}

/// Proxy TCP do cluster, sem terminação de TLS ou interpretação de TDS.
pub struct Gateway {
    listener: TcpListener,
    local_addr: SocketAddr,
    kind: GatewayKind,
    targets: Arc<dyn GatewayTargets>,
    next_replica: AtomicUsize,
    conn_semaphore: Arc<Semaphore>,
    max_connections: usize,
}

impl Gateway {
    pub async fn bind(
        listen: &str,
        kind: GatewayKind,
        targets: Arc<dyn GatewayTargets>,
        max_connections: usize,
    ) -> CasResult<(Self, SocketAddr)> {
        if max_connections > Semaphore::MAX_PERMITS {
            return Err(CasError::Invalid(
                "Limite de conexões do gateway excede a capacidade do semáforo".into(),
            ));
        }

        let listener = TcpListener::bind(listen).await.map_err(CasError::Io)?;
        let local_addr = listener.local_addr().map_err(CasError::Io)?;
        Ok((
            Self {
                listener,
                local_addr,
                kind,
                targets,
                next_replica: AtomicUsize::new(0),
                conn_semaphore: Arc::new(Semaphore::new(max_connections)),
                max_connections,
            },
            local_addr,
        ))
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Encerra ao receber `true` ou ao fechar o canal. Drena conexões por até 5 s.
    pub async fn run_until_shutdown(self, mut shutdown: watch::Receiver<bool>) -> CasResult<()> {
        let mut tasks = JoinSet::new();
        loop {
            tokio::select! {
                biased;
                _ = async { let _ = shutdown.wait_for(|stop| *stop).await; } => break,
                _ = tasks.join_next(), if !tasks.is_empty() => {},
                accepted = self.listener.accept() => {
                    let (stream, peer_addr) = match accepted {
                        Ok(connection) => connection,
                        Err(error) => {
                            warn!(error = %error, "Erro no aceite TCP do gateway");
                            tokio::time::sleep(Duration::from_millis(10)).await;
                            continue;
                        }
                    };
                    let permit = match self.conn_semaphore.clone().try_acquire_owned() {
                        Ok(permit) => permit,
                        Err(_) => {
                            warn!(
                                peer = %peer_addr,
                                max_connections = self.max_connections,
                                "Limite de conexões atingido; conexão TCP rejeitada"
                            );
                            drop(stream);
                            continue;
                        }
                    };
                    let kind = self.kind;
                    let candidates = self.candidates();
                    tasks.spawn(async move {
                        let _permit = permit;
                        proxy_connection(stream, peer_addr, kind, candidates).await;
                    });
                }
            }
        }

        drop(self.listener);
        let drain = async { while tasks.join_next().await.is_some() {} };
        if timeout(SHUTDOWN_DRAIN_TIMEOUT, drain).await.is_err() {
            warn!(
                remaining = tasks.len(),
                "Prazo de drenagem do gateway esgotado; abortando conexões restantes"
            );
            tasks.shutdown().await;
        }
        Ok(())
    }

    fn candidates(&self) -> Vec<String> {
        let mut candidates = match self.kind {
            GatewayKind::ReadWrite => Vec::new(),
            GatewayKind::ReadOnly => self.targets.ro_targets(),
        };
        let count = candidates.len();
        if count > 0 {
            let start = self.next_replica.fetch_add(1, Ordering::Relaxed) % count;
            candidates.rotate_left(start);
        }
        candidates.extend(self.targets.rw_target());
        candidates
    }
}

async fn proxy_connection(
    mut client: TcpStream,
    peer_addr: SocketAddr,
    kind: GatewayKind,
    candidates: Vec<String>,
) {
    let _ = client.set_nodelay(true);
    for target in candidates {
        let mut server = match timeout(CONNECT_TIMEOUT, TcpStream::connect(target.as_str())).await {
            Ok(Ok(stream)) => stream,
            Ok(Err(error)) => {
                debug!(peer = %peer_addr, %target, %error, "Falha ao conectar ao nó do cluster");
                continue;
            }
            Err(_) => {
                debug!(peer = %peer_addr, %target, "Prazo para conectar ao nó do cluster esgotado");
                continue;
            }
        };
        let _ = server.set_nodelay(true);
        if let Err(error) = copy_bidirectional(&mut client, &mut server).await {
            debug!(peer = %peer_addr, %target, %error, "Conexão TCP do gateway encerrada");
        }
        return;
    }

    warn!(peer = %peer_addr, ?kind, "Gateway sem nó acessível; encerrando conexão TCP");
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpSocket;
    use tokio::task::JoinHandle;

    use super::*;

    const LISTEN: &str = "127.0.0.1:0";
    const TEST_TIMEOUT: Duration = Duration::from_secs(10);

    #[derive(Default)]
    struct Targets {
        leader: Mutex<Option<String>>,
        replicas: Mutex<Vec<String>>,
    }

    impl GatewayTargets for Targets {
        fn rw_target(&self) -> Option<String> {
            self.leader.lock().unwrap().clone()
        }

        fn ro_targets(&self) -> Vec<String> {
            self.replicas.lock().unwrap().clone()
        }
    }

    async fn echo_server(tasks: &mut JoinSet<()>, id: u8) -> String {
        let listener = TcpListener::bind(LISTEN).await.unwrap();
        let addr = listener.local_addr().unwrap();
        tasks.spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                stream.write_u8(id).await.unwrap();
                let (mut reader, mut writer) = stream.split();
                let _ = tokio::io::copy(&mut reader, &mut writer).await;
            }
        });
        addr.to_string()
    }

    fn closed_port() -> TcpSocket {
        // Reserva uma porta sem escutá-la.
        let socket = TcpSocket::new_v4().unwrap();
        socket.bind(LISTEN.parse().unwrap()).unwrap();
        socket
    }

    async fn start_gateway(
        kind: GatewayKind,
        targets: Arc<Targets>,
        max_connections: usize,
    ) -> (SocketAddr, watch::Sender<bool>, JoinHandle<CasResult<()>>) {
        let (gateway, addr) = Gateway::bind(LISTEN, kind, targets, max_connections)
            .await
            .unwrap();
        assert_eq!(addr, gateway.local_addr());
        let (tx, rx) = watch::channel(false);
        (addr, tx, tokio::spawn(gateway.run_until_shutdown(rx)))
    }

    async fn stop_gateway(tx: watch::Sender<bool>, gateway: JoinHandle<CasResult<()>>) {
        tx.send(true).unwrap();
        timeout(TEST_TIMEOUT, gateway)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }

    async fn expect_target(addr: SocketAddr, id: u8) -> TcpStream {
        timeout(TEST_TIMEOUT, async {
            let mut stream = TcpStream::connect(addr).await.unwrap();
            assert_eq!(stream.read_u8().await.unwrap(), id);
            stream
        })
        .await
        .unwrap()
    }

    async fn expect_eof(stream: &mut TcpStream) {
        let mut byte = [0];
        assert_eq!(
            timeout(TEST_TIMEOUT, stream.read(&mut byte))
                .await
                .unwrap()
                .unwrap(),
            0
        );
    }

    #[tokio::test]
    async fn rw_segue_lider_apenas_para_conexoes_novas() {
        let mut servers = JoinSet::new();
        let a = echo_server(&mut servers, b'A').await;
        let b = echo_server(&mut servers, b'B').await;
        let targets = Arc::new(Targets {
            leader: Mutex::new(Some(a)),
            ..Targets::default()
        });
        let (addr, tx, gateway) = start_gateway(GatewayKind::ReadWrite, targets.clone(), 2).await;
        let mut first = expect_target(addr, b'A').await;

        *targets.leader.lock().unwrap() = Some(b);
        expect_target(addr, b'B').await;
        timeout(TEST_TIMEOUT, async {
            first.write_u8(b'A').await.unwrap();
            assert_eq!(first.read_u8().await.unwrap(), b'A');
        })
        .await
        .unwrap();
        drop(first);
        stop_gateway(tx, gateway).await;
    }

    #[tokio::test]
    async fn ro_faz_rodizio_e_usa_lider_sem_replicas() {
        let mut servers = JoinSet::new();
        let a = echo_server(&mut servers, b'A').await;
        let b = echo_server(&mut servers, b'B').await;
        let c = echo_server(&mut servers, b'C').await;
        let targets = Arc::new(Targets {
            leader: Mutex::new(Some(c)),
            replicas: Mutex::new(vec![a, b]),
        });
        let (addr, tx, gateway) = start_gateway(GatewayKind::ReadOnly, targets.clone(), 8).await;

        for id in *b"ABAB" {
            expect_target(addr, id).await;
        }
        targets.replicas.lock().unwrap().clear();
        expect_target(addr, b'C').await;
        stop_gateway(tx, gateway).await;
    }

    #[tokio::test]
    async fn ro_pula_replica_inacessivel_e_usa_lider_se_todas_falharem() {
        let mut servers = JoinSet::new();
        let a = echo_server(&mut servers, b'A').await;
        let c = echo_server(&mut servers, b'C').await;
        let dead = closed_port();
        let dead_addr = dead.local_addr().unwrap().to_string();
        let targets = Arc::new(Targets {
            leader: Mutex::new(Some(c)),
            replicas: Mutex::new(vec![dead_addr.clone(), a]),
        });
        let (addr, tx, gateway) = start_gateway(GatewayKind::ReadOnly, targets.clone(), 8).await;

        expect_target(addr, b'A').await;
        *targets.replicas.lock().unwrap() = vec![dead_addr];
        expect_target(addr, b'C').await;
        stop_gateway(tx, gateway).await;
    }

    #[tokio::test]
    async fn rw_sem_lider_acessivel_fecha_sem_tentar_replicas() {
        let mut servers = JoinSet::new();
        let a = echo_server(&mut servers, b'A').await;
        let dead = closed_port();
        let targets = Arc::new(Targets {
            leader: Mutex::new(None),
            replicas: Mutex::new(vec![a]),
        });
        let (addr, tx, gateway) = start_gateway(GatewayKind::ReadWrite, targets.clone(), 8).await;

        expect_eof(&mut TcpStream::connect(addr).await.unwrap()).await;
        *targets.leader.lock().unwrap() = Some(dead.local_addr().unwrap().to_string());
        expect_eof(&mut TcpStream::connect(addr).await.unwrap()).await;
        stop_gateway(tx, gateway).await;
    }

    #[tokio::test]
    async fn rejeita_conexao_acima_do_limite() {
        let mut servers = JoinSet::new();
        let a = echo_server(&mut servers, b'A').await;
        let targets = Arc::new(Targets {
            leader: Mutex::new(Some(a)),
            ..Targets::default()
        });
        let (addr, tx, gateway) = start_gateway(GatewayKind::ReadWrite, targets, 1).await;

        let first = expect_target(addr, b'A').await;
        expect_eof(&mut TcpStream::connect(addr).await.unwrap()).await;
        drop(first);
        stop_gateway(tx, gateway).await;
    }

    #[tokio::test]
    async fn proxy_preserva_um_mib_e_shutdown_encerra_conexao_ativa() {
        let mut servers = JoinSet::new();
        let a = echo_server(&mut servers, b'A').await;
        let targets = Arc::new(Targets {
            leader: Mutex::new(Some(a)),
            ..Targets::default()
        });
        let (addr, tx, gateway) = start_gateway(GatewayKind::ReadWrite, targets, 1).await;
        let mut stream = expect_target(addr, b'A').await;
        let payload: Vec<u8> = (0..=u8::MAX).cycle().take(1024 * 1024).collect();
        let mut echoed = vec![0; payload.len()];
        let (mut reader, mut writer) = stream.split();

        timeout(TEST_TIMEOUT, async {
            tokio::try_join!(writer.write_all(&payload), reader.read_exact(&mut echoed))
        })
        .await
        .unwrap()
        .unwrap();
        assert_eq!(echoed, payload);

        stop_gateway(tx, gateway).await;
        expect_eof(&mut stream).await;
    }
}
