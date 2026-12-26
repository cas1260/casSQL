//! Escuta nos IPv4 desta máquina, só para programas dela mesma (`listen_local_ips`).
//!
//! Com `localhost`, os drivers nativos do Windows vão aos IPs da rede, e não a 127.0.0.1. Aqui a porta abre nesses IPs, e a conexão
//! cuja origem não seja o próprio IP da escuta é fechada antes de qualquer leitura. O `accept` fica privado neste módulo: quem está
//! fora só recebe conexões aprovadas. Na dúvida (rede pública, consulta que falha), a porta não abre.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use tokio::net::{TcpListener, TcpStream};
use tokio::process::Command;
use tokio::sync::{mpsc, watch};
use tokio::task::{AbortHandle, JoinSet};
use tokio::time::Instant;
use tracing::{info, warn};

const LIST_INTERVAL: Duration = Duration::from_secs(10);
const CATEGORY_INTERVAL: Duration = Duration::from_secs(60);
const CATEGORY_TIMEOUT: Duration = Duration::from_secs(10);
const REFUSAL_LOG_INTERVAL: Duration = Duration::from_secs(60);
/// Uma linha por IP: `192.168.0.10 Private`.
const CATEGORY_QUERY: &str = "Get-NetConnectionProfile | % { $c = $_.NetworkCategory; Get-NetIPAddress -InterfaceIndex $_.InterfaceIndex \
    -AddressFamily IPv4 -EA SilentlyContinue | % { $_.IPAddress + [char]32 + $c } }";

pub(crate) type Approved = (TcpStream, SocketAddr);

/// Por que a opção não vale para este servidor.
pub(crate) fn refusal(listen: IpAddr, require_auth: bool, default_sa: bool) -> Option<&'static str> {
    if !cfg!(windows) {
        Some("só existe no Windows")
    } else if !listen.is_loopback() {
        Some("só vale com listen_addr em loopback")
    } else if !require_auth {
        Some("não vale com --no-auth")
    } else if default_sa {
        Some("não vale enquanto o sa usar a senha padrão; troque a senha e reinicie")
    } else {
        None
    }
}

/// Endereço público fica de fora: a porta apareceria na internet. 0.0.0.0, loopback e 100.64/10 (Tailscale e CGNAT) também.
fn eligible(ip: Ipv4Addr) -> bool {
    ip.is_private() || ip.is_link_local()
}

/// Compara com o IP em que a escuta abriu, e não com o que o socket informa: se um erro abrisse 0.0.0.0, tudo seria recusado.
fn same_machine(peer: SocketAddr, listen: Ipv4Addr) -> bool {
    peer.ip() == IpAddr::V4(listen)
}

struct LocalListener {
    listener: TcpListener,
    ip: Ipv4Addr,
}

impl LocalListener {
    async fn bind(ip: Ipv4Addr, port: u16) -> io::Result<Self> {
        Ok(Self { listener: TcpListener::bind((ip, port)).await?, ip })
    }

    async fn run(self, out: mpsc::Sender<Approved>) {
        let (mut refused, mut logged) = (0u64, None::<Instant>);
        loop {
            let (stream, peer) = match self.listener.accept().await {
                Ok(accepted) => accepted,
                Err(error) => {
                    warn!(ip = %self.ip, %error, "TCP accept error");
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    continue;
                }
            };
            if same_machine(peer, self.ip) {
                if out.send((stream, peer)).await.is_err() {
                    return;
                }
                continue;
            }
            // RST: sem dado e sem TIME_WAIT
            let _ = stream.set_zero_linger();
            drop(stream);
            refused += 1;
            if logged.is_none_or(|at| at.elapsed() >= REFUSAL_LOG_INTERVAL) {
                warn!(ip = %self.ip, %peer, refused, "Conexão de outro computador recusada (listen_local_ips)");
                (refused, logged) = (0, Some(Instant::now()));
            }
        }
    }
}

/// De onde vem a lista de IPs.
pub(crate) enum Source {
    Machine(Scan),
    #[cfg(all(test, windows))]
    Fixed(Vec<Ipv4Addr>),
    /// Consulta que nunca responde.
    #[cfg(all(test, windows))]
    Stuck,
}

impl Source {
    pub(crate) fn machine() -> Self {
        Self::Machine(Scan { host: cassql_platform::PlatformInfo::current().hostname, seen: BTreeSet::new(), trusted: None, changed: None, checked: None })
    }

    async fn ips(&mut self) -> BTreeSet<Ipv4Addr> {
        match self {
            Self::Machine(scan) => scan.ips().await,
            #[cfg(all(test, windows))]
            Self::Fixed(ips) => ips.iter().copied().collect(),
            #[cfg(all(test, windows))]
            Self::Stuck => std::future::pending().await,
        }
    }
}

pub(crate) struct Scan {
    host: String,
    seen: BTreeSet<Ipv4Addr>,
    /// IPs em rede Privada ou de Domínio; None quando a consulta falha.
    trusted: Option<BTreeSet<Ipv4Addr>>,
    changed: Option<Instant>,
    checked: Option<Instant>,
}

impl Scan {
    /// O nome da máquina resolve os mesmos IPs que os drivers tentam.
    async fn ips(&mut self) -> BTreeSet<Ipv4Addr> {
        let found: BTreeSet<_> = match tokio::net::lookup_host((self.host.as_str(), 0)).await {
            Ok(found) => found.filter_map(|addr| match addr.ip() { IpAddr::V4(ip) if eligible(ip) => Some(ip), _ => None }).collect(),
            Err(_) => BTreeSet::new(),
        };
        if found != self.seen || self.changed.is_none() {
            self.changed = Some(Instant::now());
            self.seen = found;
        }
        // O Windows leva alguns segundos para classificar a rede que acabou de entrar: no primeiro minuto, consulta a cada volta.
        let recent = self.changed.is_some_and(|at| at.elapsed() < CATEGORY_INTERVAL);
        if !self.seen.is_empty() && (recent || self.checked.is_none_or(|at| at.elapsed() >= CATEGORY_INTERVAL)) {
            let answer = match category_command() {
                Some(command) => trusted_ips(command, CATEGORY_TIMEOUT).await,
                None => None,
            };
            if answer.is_none() && (self.trusted.is_some() || self.checked.is_none()) {
                warn!("Não foi possível saber se a rede é Privada: listen_local_ips não abre a porta");
            }
            self.trusted = answer;
            self.checked = Some(Instant::now());
        }
        self.trusted.as_ref().map(|trusted| self.seen.intersection(trusted).copied().collect()).unwrap_or_default()
    }
}

fn category_command() -> Option<Command> {
    // caminho completo: o PATH e a pasta atual não escolhem o programa
    let root = PathBuf::from(std::env::var_os("SystemRoot")?);
    if !root.is_absolute() {
        return None;
    }
    let mut command = Command::new(root.join("System32").join("WindowsPowerShell").join("v1.0").join("powershell.exe"));
    command.args(["-NoProfile", "-NonInteractive", "-Command", CATEGORY_QUERY]);
    #[cfg(windows)]
    command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    Some(command)
}

async fn trusted_ips(mut command: Command, limit: Duration) -> Option<BTreeSet<Ipv4Addr>> {
    command.env_remove("CASSQL_SA_PASSWORD").kill_on_drop(true).stdin(Stdio::null()).stderr(Stdio::null());
    let output = tokio::time::timeout(limit, command.output()).await.ok()?.ok()?;
    output.status.success().then(|| parse_trusted(&String::from_utf8_lossy(&output.stdout)))
}

fn parse_trusted(text: &str) -> BTreeSet<Ipv4Addr> {
    text.lines()
        .filter_map(|line| line.trim().split_once(' '))
        .filter(|(_, category)| matches!(*category, "Private" | "DomainAuthenticated"))
        .filter_map(|(ip, _)| ip.parse().ok())
        .collect()
}

/// Mantém uma tarefa de aceite por IP até o aviso de parada, que fecha todas antes de voltar.
pub(crate) async fn serve(mut source: Source, port: u16, out: mpsc::Sender<Approved>, mut stop: watch::Receiver<bool>) {
    let mut tasks = JoinSet::new();
    let work = async {
        let mut open = BTreeMap::<Ipv4Addr, AbortHandle>::new();
        let mut last = None;
        while !out.is_closed() {
            while tasks.try_join_next().is_some() {}
            let wanted = source.ips().await;
            let changed = last.as_ref() != Some(&wanted);
            open.retain(|ip, task| {
                let keep = wanted.contains(ip);
                if !keep {
                    info!("Porta {port} fechada em {ip}: o endereço saiu desta máquina ou a rede deixou de ser Privada");
                    task.abort();
                }
                keep
            });
            for ip in wanted.iter().copied() {
                if open.contains_key(&ip) {
                    continue;
                }
                match LocalListener::bind(ip, port).await {
                    Ok(listener) => {
                        warn!("Porta {port} aberta também em {ip}, só para programas desta máquina (listen_local_ips). \
                            Outros computadores veem a porta, mas são recusados.");
                        open.insert(ip, tasks.spawn(listener.run(out.clone())));
                    }
                    Err(error) if changed => warn!(%error, "Porta {port} não abriu em {ip}; 'localhost' pode falhar. Use 127.0.0.1,{port}"),
                    Err(_) => {}
                }
            }
            if changed && wanted.is_empty() {
                warn!("listen_local_ips: nenhum IP desta máquina está em faixa privada e rede Privada ou de Domínio; use 127.0.0.1,{port}");
            }
            last = Some(wanted);
            tokio::time::sleep(LIST_INTERVAL).await;
        }
    };
    tokio::select! {
        _ = async { let _ = stop.wait_for(|stop| *stop).await; } => {}
        _ = work => {}
    }
    tasks.shutdown().await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn so_faixas_privadas_abrem() {
        for ip in ["10.0.0.5", "172.16.0.1", "172.31.255.1", "192.168.0.10", "169.254.1.1"] {
            assert!(eligible(ip.parse().unwrap()), "{ip}");
        }
        for ip in ["0.0.0.0", "127.0.0.1", "203.0.113.39", "8.8.8.8", "172.32.0.1", "100.64.0.1", "100.100.100.100", "224.0.0.1", "255.255.255.255"] {
            assert!(!eligible(ip.parse().unwrap()), "{ip}");
        }
    }

    #[test]
    fn origem_tem_de_ser_o_ip_da_escuta() {
        let listen = "192.168.0.10".parse().unwrap();
        assert!(same_machine("192.168.0.10:5000".parse().unwrap(), listen));
        for peer in ["192.168.0.11:5000", "127.0.0.1:5000", "[::1]:5000", "[::ffff:192.168.0.10]:5000"] {
            assert!(!same_machine(peer.parse().unwrap(), listen), "{peer}");
        }
        assert!(!same_machine("192.168.0.10:5000".parse().unwrap(), Ipv4Addr::UNSPECIFIED));
    }

    #[cfg(windows)]
    #[test]
    fn opcao_nao_vale_sem_loopback_autenticacao_ou_senha_propria() {
        let ip = |text: &str| text.parse::<IpAddr>().unwrap();
        assert_eq!(refusal(ip("127.0.0.1"), true, false), None);
        assert_eq!(refusal(ip("::1"), true, false), None);
        for (listen, auth, default_sa) in [("0.0.0.0", true, false), ("192.168.0.10", true, false), ("127.0.0.1", false, false), ("127.0.0.1", true, true)] {
            assert!(refusal(ip(listen), auth, default_sa).is_some(), "{listen} {auth} {default_sa}");
        }
    }

    #[test]
    fn so_rede_privada_ou_de_dominio() {
        let answer = "192.168.0.10 Private\r\n10.1.1.1 DomainAuthenticated\r\n172.16.0.9 Public\r\n10.9.9.9\r\nlixo Private\r\n10.8.8.8 private\r\n";
        assert_eq!(parse_trusted(answer), ["192.168.0.10", "10.1.1.1"].iter().map(|ip| ip.parse().unwrap()).collect());
        for text in ["", "\r\n", "erro qualquer"] {
            assert!(parse_trusted(text).is_empty(), "{text:?}");
        }
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn consulta_que_falha_ou_demora_nao_libera_ip() {
        let cmd = |line: &str| { let mut command = Command::new("cmd"); command.args(["/c", line]); command };
        let limit = Duration::from_secs(20);
        assert_eq!(trusted_ips(cmd("echo 10.0.0.1 Private"), limit).await.unwrap().len(), 1);
        assert_eq!(trusted_ips(cmd("echo 10.0.0.1 Private& exit 1"), limit).await, None);
        assert_eq!(trusted_ips(Command::new("cassql-programa-inexistente"), limit).await, None);
        assert_eq!(trusted_ips(cmd("ping -n 6 127.0.0.1"), Duration::from_millis(200)).await, None);
    }

    /// Só lê a categoria das redes; não abre porta. Depende da máquina: rodar à mão com `--ignored`.
    #[cfg(windows)]
    #[tokio::test]
    #[ignore]
    async fn consulta_real_responde() {
        let answer = trusted_ips(category_command().unwrap(), CATEGORY_TIMEOUT).await;
        println!("{answer:?}");
        assert!(answer.is_some());
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn outra_origem_cai_sem_receber_nada() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let ip = Ipv4Addr::new(127, 0, 0, 2);
        let listener = LocalListener::bind(ip, 0).await.unwrap();
        let address = listener.listener.local_addr().unwrap();
        let (out, mut approved) = mpsc::channel(1);
        let task = tokio::spawn(listener.run(out));
        let connect = |from: Ipv4Addr| async move {
            let socket = tokio::net::TcpSocket::new_v4().unwrap();
            socket.bind(SocketAddr::from((from, 0))).unwrap();
            socket.connect(address).await
        };

        for _ in 0..3 {
            // o RST pode chegar já no connect
            if let Ok(mut stranger) = connect(Ipv4Addr::LOCALHOST).await {
                let mut buf = [0u8; 16];
                let read = tokio::time::timeout(Duration::from_secs(5), stranger.read(&mut buf)).await.expect("a conexão ficou aberta");
                assert_eq!(read.unwrap_err().kind(), io::ErrorKind::ConnectionReset);
            }
        }
        assert!(approved.try_recv().is_err(), "conexão de outra origem foi aprovada");

        let mut own = connect(ip).await.unwrap();
        let (mut server, peer) = tokio::time::timeout(Duration::from_secs(5), approved.recv()).await.unwrap().unwrap();
        assert_eq!(peer, own.local_addr().unwrap());
        server.write_all(b"ok").await.unwrap();
        let mut buf = [0u8; 2];
        own.read_exact(&mut buf).await.unwrap();
        task.abort();
    }
}
