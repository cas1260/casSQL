use std::fs::{File, OpenOptions, TryLockError};
use std::io::Write;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use cassql_core::error_log::{self, ErrorLog};
use cassql_core::{CasError, CasResult, ServerConfig};
use cassql_exec::Engine;
use cassql_net::{TdsServer, TdsServerConfig};
use cassql_platform::{wait_for_shutdown_signal, PlatformInfo};
use cassql_wal::WalRecordType;
use chrono::Utc;
use clap::Parser;
use tokio::sync::watch;
use tracing::level_filters::LevelFilter;
use tracing::{debug, error, info, warn};

mod cluster;
mod broker_network;

const AGENT_TICK_INTERVAL: Duration = Duration::from_secs(5);
/// Da parada pedida até o KILL dos comandos em execução, e até desistir do flush. O Windows dá 5 s ao desligar.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(1);
const SHUTDOWN_LIMIT: Duration = Duration::from_secs(3);
const SHUTDOWN_EXPIRED: &str = "Parada sem flush: um comando não terminou no prazo. A próxima abertura recupera pelo WAL o que foi confirmado e desfaz o resto.";
const DIRECTORY_LOCK: &str = "cluster-server.lock";

struct DataDirectory {
    path: PathBuf,
    _lock: File,
}

impl DataDirectory {
    fn lock(path: &Path) -> CasResult<Self> {
        cassql_core::private_fs::create_private_dir(path)?;
        let path = std::fs::canonicalize(path)?;
        let lock = OpenOptions::new().create(true).truncate(false).read(true).write(true)
            .open(path.join(DIRECTORY_LOCK))?;
        lock.try_lock().map_err(|error| match error {
            TryLockError::WouldBlock => CasError::Storage("diretório de dados já está em uso por outro servidor".into()),
            TryLockError::Error(error) => CasError::Io(error),
        })?;
        Ok(Self { path, _lock: lock })
    }

    fn validate_standalone(&self) -> CasResult<()> {
        match self.path.join(cluster::MODE_MARKER).symlink_metadata() {
            Ok(_) => Err(CasError::Invalid("diretório Raft não pode ser aberto em modo standalone".into())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
        }
    }
}

#[derive(Debug, Parser)]
#[command(
    name = "cassql",
    version,
    about = "casSQL — SQL Server-compatible relational database server (MS-TDS 7.4/8.0)"
)]
struct Cli {
    /// Path to JSON server configuration file.
    #[arg(long)]
    config: Option<PathBuf>,

    /// Data directory for catalog, storage, WAL, and security files.
    #[arg(long)]
    data_dir: Option<PathBuf>,

    /// Directory for server log files.
    #[arg(long)]
    log_dir: Option<PathBuf>,

    /// Network interface address to listen on.
    #[arg(long)]
    listen: Option<String>,

    /// Also accept `localhost` from Windows drivers: opens the port on this machine's private IPs and refuses other computers.
    #[arg(long)]
    listen_local_ips: bool,

    /// TCP port for MS-TDS connections.
    #[arg(long)]
    port: Option<u16>,

    /// Maximum concurrent client connections.
    #[arg(long)]
    max_connections: Option<usize>,

    /// Path to PEM-encoded TLS certificate chain file.
    #[arg(long)]
    tls_cert: Option<PathBuf>,

    /// Path to PEM-encoded TLS private key file.
    #[arg(long)]
    tls_key: Option<PathBuf>,

    /// Password to set for the built-in `sa` login on startup.
    #[arg(long)]
    sa_password: Option<String>,

    /// Disable LOGIN7 authentication (development/testing only; authentication is enabled by default).
    #[arg(long, default_value_t = false)]
    no_auth: bool,

    /// Autoriza usar um diretório vazio na criação inicial de um cluster Raft.
    #[arg(long)]
    bootstrap_raft: bool,

    /// Confere uma pasta standalone parada em cópia temporária. Não altera a origem nem cria um nó.
    #[arg(long, value_name = "PASTA", conflicts_with_all = ["convert_from", "bootstrap_raft"])]
    check_convert_from: Option<PathBuf>,

    /// Converte uma pasta standalone parada para um destino novo, no nó de menor ID.
    #[arg(long, value_name = "PASTA", conflicts_with = "bootstrap_raft")]
    convert_from: Option<PathBuf>,
}

fn level_rank(level: LevelFilter) -> u8 {
    match level {
        LevelFilter::OFF => 0,
        LevelFilter::ERROR => 1,
        LevelFilter::WARN => 2,
        LevelFilter::INFO => 3,
        LevelFilter::DEBUG => 4,
        LevelFilter::TRACE => 5,
    }
}

fn parse_single_level(token: &str) -> Option<LevelFilter> {
    let value = token.rsplit('=').next().unwrap_or(token).trim();
    if value.eq_ignore_ascii_case("off") {
        Some(LevelFilter::OFF)
    } else if value.eq_ignore_ascii_case("error") {
        Some(LevelFilter::ERROR)
    } else if value.eq_ignore_ascii_case("warn") || value.eq_ignore_ascii_case("warning") {
        Some(LevelFilter::WARN)
    } else if value.eq_ignore_ascii_case("info") {
        Some(LevelFilter::INFO)
    } else if value.eq_ignore_ascii_case("debug") {
        Some(LevelFilter::DEBUG)
    } else if value.eq_ignore_ascii_case("trace") {
        Some(LevelFilter::TRACE)
    } else {
        None
    }
}

fn parse_rust_log_level(raw: Option<&str>) -> LevelFilter {
    let Some(spec) = raw else {
        return LevelFilter::INFO;
    };
    let mut chosen: Option<LevelFilter> = None;
    for part in spec.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        if let Some(level) = parse_single_level(part) {
            chosen = Some(match chosen {
                Some(cur) if level_rank(cur) >= level_rank(level) => cur,
                _ => level,
            });
        }
    }
    chosen.unwrap_or(LevelFilter::INFO)
}

/// Grava no `stderr` e no log de erros, que o `sp_cycle_errorlog` pode trocar durante a execução.
#[derive(Clone, Copy)]
struct TeeWriter(&'static ErrorLog);

impl Write for TeeWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let _ = std::io::stderr().write_all(buf);
        self.0.append(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        let _ = std::io::stderr().flush();
        self.0.flush();
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for TeeWriter {
    type Writer = Self;

    fn make_writer(&'a self) -> Self::Writer { *self }
}

fn init_logging(log_dir: &Path) -> CasResult<PathBuf> {
    cassql_core::private_fs::create_private_dir(log_dir)?;
    let log_path = error_log::SERVER.open(log_dir)?;
    let agent = error_log::AGENT.open(log_dir);
    let max_level = parse_rust_log_level(std::env::var("RUST_LOG").ok().as_deref());
    let _ = tracing_subscriber::fmt()
        .with_max_level(max_level)
        .with_target(true)
        .with_ansi(false)
        .with_writer(TeeWriter(&error_log::SERVER))
        .compact()
        .try_init();
    match agent {
        Ok(path) => error_log::AGENT.write(error_log::Level::Info, &format!("Mensagens do SQL Server Agent gravadas em '{}'.", path.display())),
        Err(error) => warn!(%error, "O log do SQL Server Agent não abriu; os trabalhos rodam sem ele"),
    }
    Ok(log_path)
}

fn is_loopback_addr(addr: &str) -> bool {
    let trimmed = addr.trim().trim_start_matches('[').trim_end_matches(']');
    if trimmed.eq_ignore_ascii_case("localhost") {
        return true;
    }
    trimmed.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

fn validate_default_sa_startup(
    listen_addr: &str,
    using_default_sa: bool,
) -> CasResult<bool> {
    if !using_default_sa {
        return Ok(false);
    }
    if !is_loopback_addr(listen_addr) {
        return Err(CasError::Permission(format!(
            "Refusing to start on non-loopback address '{}' with the default bootstrap `sa` password. \
             Change the persisted password with ALTER LOGIN sa before enabling remote access.",
            listen_addr
        )));
    }
    Ok(true)
}

fn resolve_server_config(cli: &Cli) -> CasResult<ServerConfig> {
    let mut cfg = match &cli.config {
        Some(path) if path.exists() => ServerConfig::load(path)?,
        Some(path) => ServerConfig::load_or_default(path),
        None => ServerConfig::default(),
    };
    if let Some(ref data_dir) = cli.data_dir {
        cfg.data_dir = data_dir.clone();
    }
    if let Some(ref log_dir) = cli.log_dir {
        cfg.log_dir = log_dir.clone();
    }
    if let Some(ref listen) = cli.listen {
        cfg.listen_addr = listen.clone();
    }
    cfg.listen_local_ips |= cli.listen_local_ips;
    if let Some(port) = cli.port {
        cfg.port = port;
    }
    if let Some(max_conn) = cli.max_connections {
        cfg.max_connections = max_conn.max(1);
    }
    Ok(cfg)
}

fn build_tds_config(cli: &Cli, server_cfg: &ServerConfig) -> TdsServerConfig {
    TdsServerConfig {
        listen_addr: server_cfg.listen_addr.clone(),
        listen_local_ips: server_cfg.listen_local_ips,
        port: server_cfg.port,
        max_connections: server_cfg.max_connections,
        tls_cert_path: cli.tls_cert.clone(),
        tls_key_path: cli.tls_key.clone(),
        require_auth: !cli.no_auth,
        entra: server_cfg.entra.clone(),
        ..TdsServerConfig::default()
    }
}

async fn run_agent_scheduler(engine: Arc<Engine>, mut shutdown_rx: watch::Receiver<bool>) {
    let mut interval = tokio::time::interval(AGENT_TICK_INTERVAL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // Skip the immediate first tick so startup finishes before first background sweep.
    interval.tick().await;

    info!(
        interval_secs = AGENT_TICK_INTERVAL.as_secs(),
        "SQL Agent background scheduler started"
    );

    loop {
        tokio::select! {
            _ = async {
                loop {
                    if *shutdown_rx.borrow() {
                        break;
                    }
                    if shutdown_rx.changed().await.is_err() {
                        break;
                    }
                }
            } => {
                info!("SQL Agent background scheduler stopping");
                break;
            }
            _ = interval.tick() => {
                let now = Utc::now();
                let due = {
                    match engine.agent.lock() {
                        Ok(agent) => agent.due_jobs(now),
                        Err(_) => {
                            warn!("AgentManager lock poisoned; skipping scheduler tick");
                            continue;
                        }
                    }
                };
                if due.is_empty() {
                    continue;
                }

                let eng = engine.clone();
                let handle = tokio::runtime::Handle::current();
                let stop = shutdown_rx.clone();
                let tick_res = tokio::task::spawn_blocking(move || {
                    let mut count = 0;
                    for job in due {
                        if *stop.borrow() {
                            break;
                        }
                        if eng.agent.lock().map_err(|_| CasError::Storage("agent lock poisoned".into()))?
                            .get_job(job.job_id) != Some(&job) {
                            continue;
                        }
                        cassql_agent::log_job_start(&job.name, "agendamento");
                        // Na parada, o passo seguinte não começa e a pausa entre tentativas acaba.
                        let steps = cassql_agent::AgentManager::execute_steps(&job, |db, cmd| {
                            // Em variável: dentro da expressão, o empréstimo duraria o passo inteiro e prenderia o aviso de parada.
                            let stopped = *stop.borrow();
                            let step = (!stopped).then(|| {
                                cassql_exec::sec::check_agent_owner(&eng, &job.owner).and_then(|()| run_agent_step(&eng, &db, &cmd))
                            });
                            async { match step { Some(result) => result, None => std::future::pending().await } }
                        });
                        let mut stopping = stop.clone();
                        let entries = handle.block_on(async {
                            tokio::select! {
                                entries = steps => entries,
                                _ = stopping.wait_for(|stop| *stop) => vec![cassql_agent::JobHistoryEntry {
                                    run_id: uuid::Uuid::new_v4(), job_id: job.job_id, step_id: 0, status: cassql_agent::JobRunStatus::Canceled,
                                    message: "Trabalho cancelado pela parada do servidor.".into(), started_at: now,
                                    duration_ms: (Utc::now() - now).num_milliseconds().max(0) as u64,
                                }],
                            }
                        });
                        count += entries.len();
                        cassql_agent::log_job_end(&job.name, &entries);
                        eng.agent.lock().map_err(|_| CasError::Storage("agent lock poisoned".into()))?
                            .finish_scheduled_job(&job, now, entries)?;
                    }
                    Ok::<_, CasError>(count)
                })
                .await;

                match tick_res {
                    Ok(Ok(count)) if count > 0 => {
                        debug!(history_entries = count, "SQL Agent executed due jobs");
                    }
                    Ok(Ok(_)) => {}
                    Ok(Err(e)) => {
                        warn!(error = %e, "SQL Agent scheduler tick failed");
                    }
                    Err(e) => {
                        warn!(error = %e, "SQL Agent scheduler task panicked");
                    }
                }
            }
        }
    }
}

async fn run_broker_scheduler(engine: std::sync::Weak<Engine>, mut shutdown: watch::Receiver<bool>) {
    let mut interval = tokio::time::interval(Duration::from_secs(1));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let Some(started) = engine.upgrade() else { return };
    let mut wake = cassql_exec::broker::subscribe_activation(&started);
    drop(started);
    loop {
        let maintenance = tokio::select! {
            biased;
            _ = shutdown.changed() => break,
            _ = interval.tick() => true,
            result = wake.changed() => { if result.is_err() { break; } false },
        };
        let Some(engine) = engine.upgrade() else { break };
        let stop = shutdown.clone();
        if let Err(error) = tokio::task::spawn_blocking(move || {
            if maintenance { cassql_exec::broker::tick_until(&engine, || *stop.borrow()); }
            cassql_exec::broker::schedule_activation(&engine, &stop);
        }).await {
            warn!(%error, "Falha na tarefa do Service Broker");
        }
    }
}

fn run_agent_step(engine: &Engine, db: &str, cmd: &str) -> Result<String, String> {
    let mut sess = engine.new_session();
    sess.login_name = "sa".to_string();
    sess.app_name = "casSQL Agent".to_string();
    let result = (|| {
        if !db.is_empty() && !sess.current_db.eq_ignore_ascii_case(db) {
            let sql = format!("USE [{}]", db.replace(']', "]]"));
            engine.execute_in_session_strict(&mut sess, &sql)?;
        }
        engine.execute_in_session(&mut sess, cmd).map(|r| r.message)
    })();
    engine.close_session(&mut sess);
    result.map_err(|e| e.to_string())
}

/// Espera o motor não ter outro dono: comando, conexão, login e Agent têm, cada um, uma cópia. Depois disso ninguém mais grava.
async fn take_engine(mut engine: Arc<Engine>) -> Result<Engine, Arc<Engine>> {
    let start = std::time::Instant::now();
    loop {
        engine = match Arc::try_unwrap(engine) {
            Ok(engine) => return Ok(engine),
            Err(shared) => shared,
        };
        if start.elapsed() >= SHUTDOWN_LIMIT {
            return Err(engine);
        }
        if start.elapsed() >= SHUTDOWN_GRACE {
            // A cada volta: o Agent abre uma sessão por passo. A 51 é a do próprio motor e não executa nada aqui.
            for session in engine.diag.list_sessions().into_iter().filter(|session| session.session_id != 51) {
                engine.diag.kill_session(session.session_id);
                cassql_types::cancel::request(session.session_id as u16);
            }
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn flush_engine_on_shutdown(engine: &Engine) -> CasResult<()> {
    flush_engine_checkpoint(engine, false)
}

fn flush_engine_checkpoint(engine: &Engine, raft: bool) -> CasResult<()> {
    if !raft { engine.shutdown_clr(); }
    info!("Flushing storage checkpoint and WAL before exit");
    let mut cat = engine.catalog.lock().map_err(|_| CasError::Storage("catalog lock poisoned".into()))?;
    let txn = engine.txn.lock().map_err(|_| CasError::Storage("txn lock poisoned".into()))?;
    let mut wal = engine.wal.lock().map_err(|_| CasError::Storage("WAL lock poisoned".into()))?;
    wal.flush()?;
    drop(wal);
    cat.flush_identity_exact()?;
    cat.storage().checkpoint()?;
    let reusable = cat.reusable_table_keys();
    if !raft && cat.storage_ref().is_new_format() && txn.active_txns().is_empty() && !cassql_core::det::is_active() {
        cat.flush_catalog_before_wal_cut()?;
        let mut wal = engine.wal.lock().map_err(|_| CasError::Storage("WAL lock poisoned".into()))?;
        wal.resolve_aborts()?;
        wal.truncate()?;
        drop(wal);
        cat.storage().collect_free_pages(&reusable, &std::collections::BTreeSet::new())?;
        cat.clear_new_format_after_full_cut()?;
        return Ok(());
    }
    engine.wal.lock().map_err(|_| CasError::Storage("WAL lock poisoned".into()))?.resolve_aborts()?;
    if txn.active_txns().is_empty() {
        let mut wal = engine.wal.lock().map_err(|_| CasError::Storage("WAL lock poisoned".into()))?;
        wal.append(0, WalRecordType::Checkpoint)?;
        wal.flush()?;
    }
    Ok(())
}

// PAR: o motor (parser/binder/executor) é recursivo; a pilha padrão de 2 MB dos workers pode estourar em
// consultas profundas. Runtime com pilha de 16 MB (combinado aos limites de recursão do executor).
fn main() -> CasResult<()> {
    // Iniciado pelo SCM (`sc.exe start`): roda como servico nativo. Console e WinSW seguem direto.
    #[cfg(windows)]
    if cassql_platform::run_as_windows_service(|| service_exit_code(run()))? {
        return Ok(());
    }
    run()
}

/// Prazo vencido numa parada que o Windows pediu não é falha do serviço: o motivo já está no log. No console continua sendo erro.
#[cfg(windows)]
fn service_exit_code(result: CasResult<()>) -> u32 {
    match result {
        Ok(()) => 0,
        Err(CasError::Storage(message)) if message == SHUTDOWN_EXPIRED => 0,
        Err(e) => {
            error!(error = %e, "casSQL service terminated with error");
            1
        }
    }
}

fn run() -> CasResult<()> {
    let cli = Cli::parse();
    let server_cfg = resolve_server_config(&cli)?;
    if server_cfg.cluster.mode == cassql_core::ClusterMode::Raft {
        install_raft_panic_hook();
    }
    run_server(&cli, &server_cfg)
}

fn install_raft_panic_hook() {
    let report = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        report(info);
        error!("Falha irrecuperável no nó Raft; processo encerrado para recuperação pelo PT-02.");
        std::process::abort();
    }));
}

fn run_server(cli: &Cli, server_cfg: &ServerConfig) -> CasResult<()> {
    if let Some(source) = &cli.check_convert_from {
        return cluster::check_standalone(source, server_cfg.buffer_pool_pages);
    }
    if cli.convert_from.is_some() && server_cfg.cluster.mode != cassql_core::ClusterMode::Raft {
        return Err(CasError::Invalid("--convert-from exige a configuração do destino em modo Raft.".into()));
    }
    if cli.bootstrap_raft && server_cfg.cluster.mode != cassql_core::ClusterMode::Raft {
        return Err(CasError::Invalid("--bootstrap-raft exige modo Raft".into()));
    }
    if let Some(clr) = &server_cfg.clr {
        clr.validate()?;
    }
    if let Some(entra) = &server_cfg.entra {
        entra.validate()?;
        if server_cfg.cluster.mode != cassql_core::ClusterMode::Standalone || cli.no_auth
            || cli.tls_cert.is_none() || cli.tls_key.is_none() || !entra.helper.is_file()
        {
            return Err(CasError::Invalid("Microsoft Entra exige modo standalone, TLS, autenticação ativa e auxiliar local.".into()));
        }
    }
    cluster::ensure_sharding_available(&server_cfg.cluster)?;
    // Antes da trava, que criaria um arquivo na pasta. No Raft o motor em uso pode estar na pasta de uma geração.
    let data_dir = &server_cfg.data_dir;
    if let Some(source) = &cli.convert_from {
        cluster::check_conversion_paths(source, data_dir)?;
    } else {
        cluster::refuse_partial_conversion(data_dir)?;
    }
    let newer = cassql_core::version::refuse_newer_format(data_dir)
        .and_then(|()| cluster::active_engine_dir(data_dir).map_or(Ok(()), |dir| cassql_core::version::refuse_newer_format(&dir)));
    if let Err(error) = newer {
        init_logging(&server_cfg.log_dir)?;
        error!(data_dir = %data_dir.display(), %error, "Pasta de dados recusada");
        return Err(error);
    }
    // A trava sobrevive ao runtime, inclusive a tarefas bloqueantes ainda em execução.
    let directory = DataDirectory::lock(&server_cfg.data_dir)?;
    if cli.convert_from.is_none() { cluster::refuse_partial_conversion(&directory.path)?; }
    let rt = server_runtime(server_cfg)?;
    let result = rt.block_on(async_main(cli, server_cfg, &directory));
    if result.is_err() && server_cfg.cluster.mode == cassql_core::ClusterMode::Standalone {
        // Um comando que venceu o prazo da parada ainda usa a pasta: não esperar por ele, e só soltar a trava no fim do processo.
        rt.shutdown_background();
        std::mem::forget(directory);
    }
    result
}

fn server_runtime(config: &ServerConfig) -> std::io::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_stack_size(16 * 1024 * 1024)
        .max_blocking_threads(config.max_connections.saturating_add(64).max(512)
            .saturating_add(cassql_exec::broker::MAX_ACTIVATION_READERS))
        .build()
}

async fn async_main(cli: &Cli, server_cfg: &ServerConfig, directory: &DataDirectory) -> CasResult<()> {
    if server_cfg.cluster.mode == cassql_core::ClusterMode::Raft {
        if server_cfg.broker_transport.is_some() {
            return Err(CasError::Sql { number: 40510, message: "Transporte do Service Broker indisponível em Raft.".into() });
        }
        return cluster::run(cli, server_cfg, directory).await;
    }
    run_standalone(cli, server_cfg, directory, wait_for_shutdown_signal()).await
}

async fn run_standalone(
    cli: &Cli,
    server_cfg: &ServerConfig,
    directory: &DataDirectory,
    shutdown_signal: impl std::future::Future<Output = std::io::Result<cassql_platform::ShutdownSignal>>,
) -> CasResult<()> {
    directory.validate_standalone()?;

    let log_file_path = init_logging(&server_cfg.log_dir)?;

    let platform = PlatformInfo::current();
    info!(
        version = env!("CARGO_PKG_VERSION"),
        os = %platform.os,
        arch = %platform.arch,
        hostname = %platform.hostname,
        cpus = platform.cpu_count,
        data_dir = %server_cfg.data_dir.display(),
        log_dir = %server_cfg.log_dir.display(),
        log_file = %log_file_path.display(),
        buffer_pool_pages = server_cfg.buffer_pool_pages,
        "Starting casSQL Server"
    );
    if cassql_core::private_fs::open_to_users(&server_cfg.data_dir, false) {
        warn!(
            data_dir = %server_cfg.data_dir.display(),
            "SECURITY WARNING: usuários comuns têm acesso à pasta de dados. Restrinja-a a SYSTEM, Administradores e à conta do serviço."
        );
    }

    // Opening Engine initializes catalog, storage, auth, agent, admin, diag and runs WAL crash recovery.
    let mut engine = Engine::open_with_buffer_pool(
        server_cfg.data_dir.clone(),
        server_cfg.buffer_pool_pages,
    )?;
    engine.configure_clr(server_cfg.clr.clone(), server_cfg.log_dir.clone());
    let engine = Arc::new(engine);

    if let Some(ref sa_pw) = cli.sa_password {
        if sa_pw.is_empty() {
            return Err(CasError::Invalid("--sa-password cannot be empty".into()));
        }
        engine.auth.alter_login_password("sa", sa_pw)?;
        info!("Configured `sa` login password from CLI flag");
    }

    if !cli.no_auth {
        let using_default = engine.auth.is_using_default_sa_password();
        match validate_default_sa_startup(
            &server_cfg.listen_addr,
            using_default,
        ) {
            Ok(true) => {
                warn!(
                    listen_addr = %server_cfg.listen_addr,
                    "SECURITY WARNING: Built-in `sa` login is using the default bootstrap password. \
                     Set {} before first bootstrap or run `ALTER LOGIN sa WITH PASSWORD = '<strong-password>'`.",
                    cassql_auth::ENV_SA_PASSWORD
                );
            }
            Ok(false) => {}
            Err(e) => {
                error!(
                    listen_addr = %server_cfg.listen_addr,
                    error = %e,
                    "Refusing to start with default bootstrap `sa` password on non-loopback interface"
                );
                return Err(e);
            }
        }
    }

    if cli.no_auth {
        warn!("Authentication disabled via --no-auth (for development/testing only)");
    }

    let broker_transport = server_cfg.broker_transport.clone().filter(|_| !cli.no_auth).map(|config| {
        let transport = cassql_cluster::BrokerTransport::open(&config)
            .map_err(|_| CasError::Invalid("Não foi possível carregar a configuração de TLS mútuo do Broker.".into()))?;
        Ok::<_, CasError>((config, transport))
    }).transpose()?;

    let tds_cfg = build_tds_config(cli, server_cfg);
    let tls_enabled = tds_cfg.tls_cert_path.is_some() && tds_cfg.tls_key_path.is_some();
    let (server, bound_addr) = TdsServer::bind(engine.clone(), tds_cfg).await?;

    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    let agent_engine = engine.clone();
    let agent_shutdown = shutdown_rx.clone();
    let agent_handle = tokio::spawn(async move {
        run_agent_scheduler(agent_engine, agent_shutdown).await;
    });
    let broker_handle = tokio::spawn(run_broker_scheduler(Arc::downgrade(&engine), shutdown_rx.clone()));
    let broker_network_handle = broker_transport.map(|(config, transport)|
        tokio::spawn(broker_network::run(Arc::downgrade(&engine), config, transport, shutdown_rx.clone())));

    let server_shutdown = shutdown_rx.clone();
    let server_handle = tokio::spawn(async move { server.run_until_shutdown(server_shutdown).await });

    info!(
        listen_addr = %bound_addr,
        max_connections = server_cfg.max_connections,
        auth_required = !cli.no_auth,
        tls = tls_enabled,
        "casSQL Server is ready to accept MS-TDS 7.4/8.0 connections"
    );
    cassql_platform::notify_service_ready();

    let requested = match shutdown_signal.await {
        Ok(sig) => {
            info!(signal = ?sig, "Shutdown signal received; initiating graceful shutdown");
            true
        }
        Err(e) => {
            error!(error = %e, "Failed while waiting for shutdown signal; shutting down");
            false
        }
    };

    engine.shutdown_clr();
    let _ = shutdown_tx.send(true);
    cassql_exec::broker::stop_activation(&engine);

    let engine = match take_engine(engine).await {
        Ok(engine) => engine,
        Err(engine) => {
            warn!(limit_secs = SHUTDOWN_LIMIT.as_secs(), "{SHUTDOWN_EXPIRED}");
            // Fechar o motor também gravaria.
            std::mem::forget(engine);
            return Err(CasError::Storage(if requested { SHUTDOWN_EXPIRED.into() } else { format!("Espera pelo sinal de parada falhou. {SHUTDOWN_EXPIRED}") }));
        }
    };
    match server_handle.await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => warn!(error = %e, "TDS server exited with error"),
        Err(e) => warn!(error = %e, "TDS server task join error"),
    }
    if let Err(e) = agent_handle.await {
        warn!(error = %e, "Agent scheduler task join error");
    }
    if let Err(error) = broker_handle.await {
        warn!(%error, "Falha ao encerrar a tarefa do Service Broker");
    }
    if let Some(handle) = broker_network_handle {
        if let Err(error) = handle.await { warn!(%error, "Falha ao encerrar o transporte do Service Broker"); }
    }

    flush_engine_on_shutdown(&engine).inspect_err(|e| error!(error = %e, "Falha no flush da parada"))?;
    // Fechar pode gravar (com tabela ilegível sempre grava): só depois a parada é limpa.
    drop(engine);
    info!("casSQL Server shut down cleanly");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn panico_raft_encerra_so_o_subprocesso() {
        const CHILD: &str = "CASSQL_TEST_RAFT_PANIC_HOOK";
        if std::env::var_os(CHILD).is_some() {
            install_raft_panic_hook();
            let _ = std::thread::spawn(|| panic!("pânico Raft em outra thread")).join();
            return;
        }
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "tests::panico_raft_encerra_so_o_subprocesso", "--nocapture"])
            .env(CHILD, "1").output().unwrap();
        assert!(!result.status.success());
        assert!(String::from_utf8_lossy(&result.stderr).contains("pânico Raft em outra thread"));
    }
    use uuid::Uuid;

    #[test]
    fn shard_sem_despacho_e_recusado_antes_de_criar_diretorio() {
        let path = std::env::temp_dir().join(format!("cassql_shard_unavailable_{}", Uuid::new_v4()));
        let cfg = ServerConfig {
            data_dir: path.join("data"),
            log_dir: path.join("logs"),
            cluster: serde_json::from_value(serde_json::json!({
                "mode": "raft", "node_id": 1, "raft_listen": "127.0.0.1:17600",
                "peers": [{"id": 1, "raft_addr": "127.0.0.1:17600", "tds_addr": "127.0.0.1:17601"}],
                "sharding": {"group_id": 1}
            })).unwrap(),
            ..Default::default()
        };
        let cli = Cli::parse_from(["cassql"]);
        assert!(matches!(run_server(&cli, &cfg), Err(CasError::Invalid(message)) if message.contains("Sharding ainda indisponível")));
        assert!(!path.exists());
    }

    /// Depois de uma falha no log, a parada devolve o erro e não grava página.
    #[test]
    #[cfg(windows)]
    fn parada_depois_de_falha_no_log_nao_grava() {
        let dir = std::env::temp_dir().join(format!("cassql_srv_log_{}", Uuid::new_v4()));
        let engine = Engine::open(dir.clone()).unwrap();
        let run = |sql: &str| engine.execute_in_session_strict(&mut engine.new_session(), sql);
        run("CREATE TABLE t(v int); INSERT t VALUES (42); CHECKPOINT").unwrap();
        let dados = || std::fs::read(dir.join("casdata.db")).unwrap();
        let antes = dados();
        let preso = std::fs::OpenOptions::new().write(true).open(dir.join("caswal.log")).unwrap();
        preso.try_lock().unwrap();
        assert!(run("INSERT t VALUES (43)").is_err());
        drop(preso);
        assert!(flush_engine_on_shutdown(&engine).is_err());
        drop(engine);
        assert!(dados() == antes, "a parada gravou página");
        let mut engine = Engine::open(dir.clone()).unwrap();
        assert_eq!(engine.execute("SELECT v FROM t").unwrap().typed_rows, vec![vec![cassql_types::SqlValue::I32(42)]]);
        drop(engine);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// COR-67: a parada grava o Abort do ROLLBACK que ficou pendente, e a reabertura não desfaz nada de novo.
    #[test]
    #[cfg(windows)]
    fn parada_grava_o_abort_pendente() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = std::env::temp_dir().join(format!("cassql_srv_abort_{}", Uuid::new_v4()));
        let engine = Engine::open(dir.clone()).unwrap();
        let mut s = engine.new_session();
        engine.execute_in_session_strict(&mut s, "CREATE TABLE t(v int); INSERT t VALUES (42); CHECKPOINT; BEGIN TRAN; DROP TABLE t").unwrap();
        let preso = std::fs::OpenOptions::new().read(true).share_mode(1).open(dir.join("catalog_meta.json")).unwrap();
        engine.execute_in_session_strict(&mut s, "ROLLBACK").unwrap();
        drop(preso);
        let abortadas = || engine.wal.lock().unwrap().read_all().unwrap().iter().filter(|r| r.rtype == cassql_wal::WalRecordType::Abort).count();
        assert_eq!(abortadas(), 0);
        flush_engine_on_shutdown(&engine).unwrap();
        assert_eq!(abortadas(), 1);
        drop(engine);
        let mut engine = Engine::open(dir.clone()).unwrap();
        assert_eq!(engine.execute("SELECT v FROM t").unwrap().typed_rows, vec![vec![cassql_types::SqlValue::I32(42)]]);
        assert_eq!(engine.execute("DBCC CHECKDB").unwrap().rows.last().and_then(|r| r.last()).map(String::as_str), Some("OK"));
        drop(engine);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn trava_impede_raft_concorrente_e_preserva_dados_standalone_legados() {
        let dir = std::env::temp_dir().join(format!("cassql_srv_lock_{}", Uuid::new_v4()));
        let data_dir = dir.join("data");
        // Cria dados pelo motor, sem o arquivo de trava das versões novas do servidor.
        let mut engine = Engine::open(data_dir.clone()).unwrap();
        engine.execute("CREATE TABLE t(v int); INSERT t VALUES (42)").unwrap();
        drop(engine);
        assert!(!data_dir.join(DIRECTORY_LOCK).exists());

        let cfg = ServerConfig { data_dir, log_dir: dir.join("logs"), port: 0, ..Default::default() };
        let cli = Cli::parse_from(["cassql"]);
        let mut raft = cfg.clone();
        raft.cluster.mode = cassql_core::ClusterMode::Raft;
        let directory = DataDirectory::lock(&cfg.data_dir).unwrap();
        run_standalone(&cli, &cfg, &directory, async {
            let error = run_server(&cli, &raft).unwrap_err();
            assert!(matches!(error, CasError::Storage(message) if message.contains("em uso")));
            assert!(!cfg.data_dir.join(cluster::MODE_MARKER).exists());
            Ok(cassql_platform::ShutdownSignal::CtrlC)
        }).await.unwrap();
        drop(directory);

        let directory = DataDirectory::lock(&cfg.data_dir).unwrap();
        run_standalone(&cli, &cfg, &directory, std::future::ready(Ok(cassql_platform::ShutdownSignal::CtrlC)))
            .await.unwrap();
        let mut engine = Engine::open(cfg.data_dir.clone()).unwrap();
        assert_eq!(engine.execute("SELECT v FROM t").unwrap().typed_rows, vec![vec![cassql_types::SqlValue::I32(42)]]);
        drop(engine);
        drop(directory);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Só há flush e aviso de parada limpa quando ninguém mais tem o motor: o comando longo cai pelo KILL; quem não solta vence o prazo.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn parada_toma_a_posse_do_motor_ou_vence_o_prazo() {
        let dir = std::env::temp_dir().join(format!("cassql_srv_parada_{}", Uuid::new_v4()));
        let engine = Arc::new(Engine::open(dir.clone()).unwrap());
        // O cancelamento vale para o processo inteiro, pelo spid: aqui só os que nenhum outro teste alcança, inclusive na preparação.
        for _ in 0..1000 { engine.close_session(&mut engine.new_session()); }
        engine.execute_in_session_strict(&mut engine.new_session(), "CREATE TABLE t(v int); INSERT t VALUES (0)").unwrap();
        let em_uso = engine.clone();
        let comando = tokio::task::spawn_blocking(move || {
            let mut sess = em_uso.new_session();
            let fim = em_uso.execute_in_session_strict(&mut sess, "WHILE 1 = 1 UPDATE t SET v = v + 1").map(|_| ());
            em_uso.close_session(&mut sess);
            fim
        });
        let inicio = std::time::Instant::now();
        let engine = take_engine(engine).await.unwrap_or_else(|_| panic!("o comando não parou no prazo"));
        assert!((SHUTDOWN_GRACE..SHUTDOWN_LIMIT).contains(&inicio.elapsed()), "{:?}", inicio.elapsed());
        assert!(matches!(comando.await.unwrap(), Err(CasError::Sql { number: 596, .. })));

        let engine = Arc::new(engine);
        let preso = engine.clone();
        let inicio = std::time::Instant::now();
        let Err(engine) = take_engine(engine).await else { panic!("tomou a posse com o motor em uso") };
        assert!(inicio.elapsed() >= SHUTDOWN_LIMIT);
        drop((engine, preso));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn commit_e_parada_com_sessoes_na_fila() {
        async fn enviar(stream: &mut tokio::io::DuplexStream, sql: &str) {
            let mut payload = 4u32.to_le_bytes().to_vec();
            payload.extend(sql.encode_utf16().flat_map(u16::to_le_bytes));
            cassql_tds::write_packet_async(stream, cassql_tds::PacketType::SqlBatch as u8, &payload).await.unwrap();
        }

        for (sessoes, parar) in [(600, false), (8, true)] {
            let cfg = ServerConfig { max_connections: sessoes, ..Default::default() };
            let dir = std::env::temp_dir().join(format!("cassql_srv_fila_{}", Uuid::new_v4()));
            let rt = server_runtime(&cfg).unwrap();
            rt.block_on(async {
                let engine = Arc::new(Engine::open(dir.clone()).unwrap());
                // O cancelamento vale para o processo inteiro, pelo spid: aqui, spids que nenhum outro teste alcança.
                for _ in 0..4000 { engine.close_session(&mut engine.new_session()); }
                let mut setup = engine.new_session();
                engine.execute_in_session_strict(&mut setup, "CREATE TABLE t(id int PRIMARY KEY, v int); INSERT t VALUES(1,0)").unwrap();
                engine.close_session(&mut setup);
                let (stop, shutdown) = watch::channel(false);
                let mut clientes = Vec::new();
                let mut servidores = Vec::new();
                for _ in 0..sessoes {
                    let (cliente, mut servidor) = tokio::io::duplex(4096);
                    let (engine, shutdown) = (engine.clone(), shutdown.clone());
                    servidores.push(tokio::spawn(async move {
                        let ctx = cassql_net::ConnectionContext { require_auth: false, ..Default::default() };
                        cassql_net::handle_connection(&mut servidor, engine, ctx, shutdown).await
                    }));
                    clientes.push(cliente);
                }
                if parar {
                    enviar(&mut clientes[0], "BEGIN TRAN; UPDATE t SET v = 1 WHERE id = 1; WAITFOR DELAY '00:00:30'").await;
                    let lm = engine.txn.lock().unwrap().lock_manager().clone();
                    tokio::time::timeout(Duration::from_secs(5), async {
                        while !lm.active_locks().iter().any(|lock| lock.mode == cassql_txn::LockMode::Exclusive) {
                            tokio::time::sleep(Duration::from_millis(5)).await;
                        }
                    }).await.expect("a sessão dona não travou a linha");
                } else {
                    enviar(&mut clientes[0], "BEGIN TRAN; UPDATE t SET v = 1 WHERE id = 1").await;
                    cassql_tds::read_packet_async(&mut clientes[0]).await.unwrap();
                }
                for cliente in &mut clientes[1..] {
                    enviar(cliente, if parar { "BEGIN TRAN; UPDATE t SET v = 2 WHERE id = 1" } else {
                        "BEGIN TRAN; SELECT v FROM t WITH (REPEATABLEREAD) WHERE id = 1; COMMIT"
                    }).await;
                }
                let lm = engine.txn.lock().unwrap().lock_manager().clone();
                let na_fila = tokio::time::timeout(Duration::from_secs(45), async {
                    while lm.active_locks().iter().filter(|lock| lock.status != cassql_txn::LockStatus::Grant).count() != sessoes - 1 {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                }).await;
                assert!(na_fila.is_ok(), "fila esperada: {}; fila real: {}; sessões: {}", sessoes - 1,
                    lm.active_locks().iter().filter(|lock| lock.status != cassql_txn::LockStatus::Grant).count(),
                    engine.diag.list_sessions().len());

                let mut engine = if parar {
                    stop.send_replace(true);
                    let inicio = std::time::Instant::now();
                    let engine = take_engine(engine).await.unwrap_or_else(|_| panic!("esperas impediram a parada"));
                    assert!(inicio.elapsed() < SHUTDOWN_LIMIT);
                    engine
                } else {
                    enviar(&mut clientes[0], "COMMIT").await;
                    tokio::time::timeout(Duration::from_secs(45), async {
                        for cliente in &mut clientes {
                            let resposta = cassql_tds::read_packet_async(cliente).await.unwrap();
                            let done = &resposta.data[resposta.data.len() - 13..];
                            assert_eq!(done[0], cassql_tds::TOKEN_DONE);
                            assert_eq!(u16::from_le_bytes([done[1], done[2]]) & cassql_tds::DONE_ERROR, 0);
                        }
                    }).await.expect("COMMIT não liberou a fila");
                    stop.send_replace(true);
                    take_engine(engine).await.unwrap_or_else(|_| panic!("sessões não encerraram"))
                };
                for servidor in servidores { servidor.await.unwrap().unwrap(); }
                flush_engine_on_shutdown(&engine).unwrap();
                assert_eq!(engine.execute("SELECT v FROM t").unwrap().rows, [[if parar { "0" } else { "1" }]]);
                assert_eq!(engine.execute("DBCC CHECKDB").unwrap().rows.last().and_then(|r| r.last()).map(String::as_str), Some("OK"));
            });
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn parada_interrompe_a_pausa_do_agent_e_avanca_a_agenda() {
        use cassql_agent::{JobRunStatus, JobSchedule, JobStep};

        let dir = std::env::temp_dir().join(format!("cassql_srv_pausa_{}", Uuid::new_v4()));
        let engine = Arc::new(Engine::open(dir.clone()).unwrap());
        let sql = |sql: &str| engine.execute_in_session_strict(&mut engine.new_session(), sql).unwrap().typed_rows;
        sql("CREATE TABLE t(v int)");
        let job = {
            let mut agent = engine.agent.lock().unwrap();
            let job = agent.create_job("carga", "", "sa").unwrap().job_id;
            let mut step = JobStep::new(1, "um", "master", "INSERT t VALUES (1); THROW 50000, 'falha', 1");
            (step.retry_attempts, step.retry_interval_secs) = (5, 600);
            agent.add_step(job, step).unwrap();
            agent.add_schedule(job, JobSchedule::interval("hora", 3600, Utc::now()).unwrap()).unwrap();
            job
        };
        let (stop, stopped) = watch::channel(false);
        let agenda = tokio::spawn(run_agent_scheduler(engine.clone(), stopped));
        tokio::time::timeout(Duration::from_secs(30), async {
            while sql("SELECT v FROM t").is_empty() { tokio::time::sleep(Duration::from_millis(50)).await; }
        }).await.unwrap();
        stop.send_replace(true);
        tokio::time::timeout(Duration::from_secs(1), agenda).await.expect("a pausa segurou a parada").unwrap();
        let agent = engine.agent.lock().unwrap();
        assert_eq!(agent.get_history(Some(job)).iter().map(|h| (h.step_id, h.status)).collect::<Vec<_>>(), [(0, JobRunStatus::Canceled)]);
        assert!(agent.due_jobs(Utc::now()).is_empty());
        drop(agent);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// O passo do Agent em execução não segura o aviso de parada: cai pelo KILL, dentro do prazo.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn parada_nao_espera_o_passo_do_agent() {
        use cassql_agent::{JobSchedule, JobStep};

        let dir = std::env::temp_dir().join(format!("cassql_srv_passo_{}", Uuid::new_v4()));
        let engine = Arc::new(Engine::open(dir.clone()).unwrap());
        // Spids que os outros testes não alcançam, como no teste do prazo.
        for _ in 0..2000 { engine.close_session(&mut engine.new_session()); }
        engine.execute_in_session_strict(&mut engine.new_session(), "CREATE TABLE t(v int)").unwrap();
        {
            let mut agent = engine.agent.lock().unwrap();
            let job = agent.create_job("longo", "", "sa").unwrap().job_id;
            agent.add_step(job, JobStep::new(1, "um", "master", "INSERT t VALUES (1); WAITFOR DELAY '00:00:10'; INSERT t VALUES (2)")).unwrap();
            agent.add_schedule(job, JobSchedule::interval("hora", 3600, Utc::now()).unwrap()).unwrap();
        }
        let (stop, stopped) = watch::channel(false);
        let agenda = tokio::spawn(run_agent_scheduler(engine.clone(), stopped));
        let linhas = |engine: &Engine| engine.execute_in_session_strict(&mut engine.new_session(), "SELECT v FROM t").unwrap().typed_rows.len();
        tokio::time::timeout(Duration::from_secs(30), async {
            while linhas(&engine) == 0 { tokio::time::sleep(Duration::from_millis(50)).await; }
        }).await.unwrap();
        let inicio = std::time::Instant::now();
        stop.send_replace(true);
        assert!(inicio.elapsed() < Duration::from_secs(1), "o passo segurou o aviso por {:?}", inicio.elapsed());
        let engine = take_engine(engine).await.unwrap_or_else(|_| panic!("o passo não parou no prazo"));
        assert!(inicio.elapsed() < SHUTDOWN_LIMIT, "{:?}", inicio.elapsed());
        agenda.await.unwrap();
        assert_eq!(linhas(&engine), 1);
        drop(engine);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(windows)]
    #[test]
    fn servico_so_informa_sucesso_na_parada_limpa_ou_com_prazo_vencido() {
        assert_eq!(service_exit_code(Ok(())), 0);
        assert_eq!(service_exit_code(Err(CasError::Storage(SHUTDOWN_EXPIRED.into()))), 0);
        for erro in [CasError::Storage("WAL lock poisoned".into()), CasError::Storage(format!("Espera pelo sinal de parada falhou. {SHUTDOWN_EXPIRED}")),
            CasError::Io(std::io::Error::other("disco cheio"))]
        {
            assert_eq!(service_exit_code(Err(erro)), 1);
        }
    }

    #[test]
    fn test_cli_flags_and_config_resolution() {
        let cli = Cli::try_parse_from([
            "cassql",
            "--data-dir",
            "/tmp/cassql-data",
            "--log-dir",
            "/tmp/cassql-logs",
            "--listen",
            "127.0.0.1",
            "--listen-local-ips",
            "--port",
            "14330",
            "--max-connections",
            "64",
            "--sa-password",
            "Secret!123",
            "--no-auth",
        ])
        .unwrap();

        let srv = resolve_server_config(&cli).unwrap();
        assert_eq!(srv.data_dir, PathBuf::from("/tmp/cassql-data"));
        assert_eq!(srv.log_dir, PathBuf::from("/tmp/cassql-logs"));
        assert_eq!(srv.listen_addr, "127.0.0.1");
        assert_eq!(srv.port, 14330);
        assert_eq!(srv.max_connections, 64);

        let tds = build_tds_config(&cli, &srv);
        assert_eq!(tds.listen_addr, "127.0.0.1");
        assert!(tds.listen_local_ips);
        assert_eq!(tds.port, 14330);
        assert_eq!(tds.max_connections, 64);
        assert!(!tds.require_auth);
    }

    #[test]
    fn test_cli_auth_enabled_and_loopback_by_default() {
        let cli = Cli::try_parse_from(["cassql"]).unwrap();
        let srv = resolve_server_config(&cli).unwrap();
        let tds = build_tds_config(&cli, &srv);
        assert!(tds.require_auth);
        assert_eq!(srv.cluster.mode, cassql_core::ClusterMode::Standalone);
        assert_eq!(srv.listen_addr, "127.0.0.1");
        assert_eq!(tds.listen_addr, "127.0.0.1");
        assert!(!tds.listen_local_ips);
        assert_eq!(tds.port, 1433);
        assert_eq!(srv.buffer_pool_pages, 1024);
    }

    #[test]
    fn test_config_file_valid_and_malformed_json_errors() {
        let dir = std::env::temp_dir().join(format!("cassql_srv_cfg_{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg_path = dir.join("server_config.json");

        let custom = ServerConfig {
            listen_addr: "127.0.0.1".to_string(),
            port: 15433,
            buffer_pool_pages: 512,
            ..ServerConfig::default()
        };
        custom.save(&cfg_path).unwrap();

        let cli_ok = Cli::try_parse_from([
            "cassql",
            "--config",
            cfg_path.to_str().unwrap(),
        ])
        .unwrap();
        let resolved = resolve_server_config(&cli_ok).unwrap();
        assert_eq!(resolved.port, 15433);
        assert_eq!(resolved.buffer_pool_pages, 512);

        // Broken JSON must fail fast with CasError::Invalid instead of silently falling back.
        std::fs::write(&cfg_path, "{ broken json ").unwrap();
        let err = resolve_server_config(&cli_ok).unwrap_err();
        assert!(matches!(err, CasError::Invalid(_)));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_is_loopback_addr() {
        assert!(is_loopback_addr("127.0.0.1"));
        assert!(is_loopback_addr("127.0.1.1"));
        assert!(is_loopback_addr("::1"));
        assert!(is_loopback_addr("[::1]"));
        assert!(is_loopback_addr("localhost"));
        assert!(is_loopback_addr("LOCALHOST"));
        assert!(is_loopback_addr(" 127.0.0.1 "));

        assert!(!is_loopback_addr("0.0.0.0"));
        assert!(!is_loopback_addr("::"));
        assert!(!is_loopback_addr("192.168.1.10"));
        assert!(!is_loopback_addr("10.0.0.5"));
        assert!(!is_loopback_addr("db.example.com"));
        assert!(!is_loopback_addr(""));
    }

    #[test]
    fn test_parse_rust_log_level() {
        assert_eq!(parse_rust_log_level(None), LevelFilter::INFO);
        assert_eq!(parse_rust_log_level(Some("")), LevelFilter::INFO);
        assert_eq!(parse_rust_log_level(Some("off")), LevelFilter::OFF);
        assert_eq!(parse_rust_log_level(Some("error")), LevelFilter::ERROR);
        assert_eq!(parse_rust_log_level(Some("WARN")), LevelFilter::WARN);
        assert_eq!(parse_rust_log_level(Some("warning")), LevelFilter::WARN);
        assert_eq!(parse_rust_log_level(Some("info")), LevelFilter::INFO);
        assert_eq!(parse_rust_log_level(Some("debug")), LevelFilter::DEBUG);
        assert_eq!(parse_rust_log_level(Some("trace")), LevelFilter::TRACE);
        assert_eq!(parse_rust_log_level(Some("cassql_net=debug")), LevelFilter::DEBUG);
        assert_eq!(
            parse_rust_log_level(Some("warn,cassql_server=trace")),
            LevelFilter::TRACE
        );
        assert_eq!(parse_rust_log_level(Some("unrecognized")), LevelFilter::INFO);
    }

    #[test]
    fn test_agent_db_e_historico() {
        let dir = std::env::temp_dir().join(format!("cassql_srv_agent_{}", Uuid::new_v4()));
        let engine = Engine::open(dir).unwrap();
        let sessions = engine.diag.list_sessions().len();
        let sql = "SELECT COUNT(*) FROM msdb.dbo.sysjobs";
        assert!(run_agent_step(&engine, &Uuid::new_v4().to_string(), sql).is_err());
        run_agent_step(&engine, "msdb", sql).unwrap();
        assert_eq!(engine.diag.list_sessions().len(), sessions);
    }

    #[test]
    fn test_validate_default_sa_startup_policy() {
        let err = validate_default_sa_startup("0.0.0.0", true).unwrap_err();
        assert!(matches!(err, CasError::Permission(_)));

        // Loopback + default password => allowed with loud warning (Ok(true)).
        assert!(validate_default_sa_startup("127.0.0.1", true).unwrap());
        assert!(validate_default_sa_startup("localhost", true).unwrap());
        assert!(validate_default_sa_startup("::1", true).unwrap());
        assert!(!validate_default_sa_startup("0.0.0.0", false).unwrap());
    }

    #[test]
    fn test_tee_writer_writes_to_log_file() {
        let dir = std::env::temp_dir().join(format!("cassql_srv_log_{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        static LOG: ErrorLog = ErrorLog::new("cassql.log");
        let log_path = LOG.open(&dir).unwrap();
        let maker = TeeWriter(&LOG);
        {
            use tracing_subscriber::fmt::MakeWriter;
            let mut w = maker.make_writer();
            w.write_all(b"cassql-test-log-line\n").unwrap();
            w.flush().unwrap();
        }
        let content = std::fs::read_to_string(&log_path).unwrap();
        assert!(content.contains("cassql-test-log-line"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
