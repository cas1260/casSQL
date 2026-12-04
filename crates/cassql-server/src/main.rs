use std::fs::OpenOptions;
use std::io::Write;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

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

const AGENT_TICK_INTERVAL: Duration = Duration::from_secs(5);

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

#[derive(Clone)]
struct TeeMakeWriter {
    log_file: Arc<Mutex<std::fs::File>>,
}

struct TeeWriter {
    log_file: Arc<Mutex<std::fs::File>>,
}

impl Write for TeeWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let _ = std::io::stderr().write_all(buf);
        if let Ok(mut f) = self.log_file.lock() {
            let _ = f.write_all(buf);
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        let _ = std::io::stderr().flush();
        if let Ok(mut f) = self.log_file.lock() {
            let _ = f.flush();
        }
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for TeeMakeWriter {
    type Writer = TeeWriter;

    fn make_writer(&'a self) -> Self::Writer {
        TeeWriter {
            log_file: Arc::clone(&self.log_file),
        }
    }
}

fn init_logging(log_dir: &Path) -> CasResult<PathBuf> {
    std::fs::create_dir_all(log_dir)?;
    let log_path = log_dir.join("cassql.log");
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)?;
    let max_level = parse_rust_log_level(std::env::var("RUST_LOG").ok().as_deref());
    let writer = TeeMakeWriter {
        log_file: Arc::new(Mutex::new(file)),
    };
    let _ = tracing_subscriber::fmt()
        .with_max_level(max_level)
        .with_target(true)
        .with_ansi(false)
        .with_writer(writer)
        .compact()
        .try_init();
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
    no_auth: bool,
    explicit_sa_pw: bool,
    using_default_sa: bool,
) -> CasResult<bool> {
    if no_auth || explicit_sa_pw || !using_default_sa {
        return Ok(false);
    }
    if !is_loopback_addr(listen_addr) {
        return Err(CasError::Permission(format!(
            "Refusing to start on non-loopback address '{}' with the default bootstrap `sa` password. \
             Set the {} environment variable, pass --sa-password, or change the password with ALTER LOGIN sa.",
            listen_addr,
            cassql_auth::ENV_SA_PASSWORD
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
        port: server_cfg.port,
        max_connections: server_cfg.max_connections,
        tls_cert_path: cli.tls_cert.clone(),
        tls_key_path: cli.tls_key.clone(),
        require_auth: !cli.no_auth,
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
                let has_due = {
                    match engine.agent.lock() {
                        Ok(agent) => !agent.due_jobs(now).is_empty(),
                        Err(_) => {
                            warn!("AgentManager lock poisoned; skipping scheduler tick");
                            false
                        }
                    }
                };
                if !has_due {
                    continue;
                }

                let eng = engine.clone();
                let handle = tokio::runtime::Handle::current();
                let tick_res = tokio::task::spawn_blocking(move || {
                    let mut agent = match eng.agent.lock() {
                        Ok(g) => g,
                        Err(_) => return Err(CasError::Storage("agent lock poisoned".into())),
                    };
                    let eng_exec = eng.clone();
                    handle.block_on(agent.execute_due_jobs(now, move |db, cmd| {
                        let eng_step = eng_exec.clone();
                        async move {
                            let mut sess = eng_step.new_session();
                            sess.login_name = "sa".to_string();
                            sess.app_name = "casSQL Agent".to_string();
                            if !db.is_empty() && !sess.current_db.eq_ignore_ascii_case(&db) {
                                let use_sql = format!("USE [{}]", db.replace(']', "]]"));
                                let _ = eng_step.execute_in_session(&mut sess, &use_sql);
                            }
                            let res = eng_step
                                .execute_in_session(&mut sess, &cmd)
                                .map(|r| r.message)
                                .map_err(|e| e.to_string());
                            eng_step.close_session(&mut sess);
                            res
                        }
                    }))
                })
                .await;

                match tick_res {
                    Ok(Ok(entries)) if !entries.is_empty() => {
                        debug!(history_entries = entries.len(), "SQL Agent executed due jobs");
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

fn flush_engine_on_shutdown(engine: &Engine) {
    info!("Flushing storage checkpoint and WAL before exit");
    match engine.catalog.lock() {
        Ok(mut cat) => {
            if let Err(e) = cat.storage().checkpoint() {
                warn!(error = %e, "Failed to checkpoint storage on shutdown");
            }
        }
        Err(_) => {
            warn!("Catalog lock poisoned during shutdown checkpoint");
        }
    }
    match engine.wal.lock() {
        Ok(mut wal) => {
            if let Err(e) = wal.append(0, WalRecordType::Checkpoint) {
                warn!(error = %e, "Failed to append WAL checkpoint record on shutdown");
            }
            if let Err(e) = wal.flush() {
                warn!(error = %e, "Failed to flush WAL on shutdown");
            }
        }
        Err(_) => {
            warn!("WAL lock poisoned during shutdown flush");
        }
    }
}

// PAR: o motor (parser/binder/executor) é recursivo; a pilha padrão de 2 MB dos workers pode estourar em
// consultas profundas. Runtime com pilha de 16 MB (combinado aos limites de recursão do executor).
fn main() -> CasResult<()> {
    // Iniciado pelo SCM (`sc.exe start`): roda como servico nativo. Console e WinSW seguem direto.
    #[cfg(windows)]
    if cassql_platform::run_as_windows_service(|| match run() {
        Ok(()) => 0,
        Err(e) => {
            error!(error = %e, "casSQL service terminated with error");
            1
        }
    })? {
        return Ok(());
    }
    run()
}

fn run() -> CasResult<()> {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_stack_size(16 * 1024 * 1024)
        .build()?;
    rt.block_on(async_main())
}

async fn async_main() -> CasResult<()> {
    let cli = Cli::parse();
    let server_cfg = resolve_server_config(&cli)?;

    std::fs::create_dir_all(&server_cfg.data_dir)?;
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

    // Opening Engine initializes catalog, storage, auth, agent, admin, diag and runs WAL crash recovery.
    let engine = Arc::new(Engine::open_with_buffer_pool(
        server_cfg.data_dir.clone(),
        server_cfg.buffer_pool_pages,
    )?);

    if let Some(ref sa_pw) = cli.sa_password {
        if sa_pw.is_empty() {
            return Err(CasError::Invalid("--sa-password cannot be empty".into()));
        }
        engine.auth.alter_login_password("sa", sa_pw)?;
        info!("Configured `sa` login password from CLI flag");
    }

    let env_sa_pw_set = std::env::var(cassql_auth::ENV_SA_PASSWORD)
        .ok()
        .is_some_and(|v| !v.is_empty());
    let explicit_sa_pw = cli.sa_password.is_some() || env_sa_pw_set;
    if !cli.no_auth && !explicit_sa_pw {
        let using_default = engine.auth.is_using_default_sa_password();
        match validate_default_sa_startup(
            &server_cfg.listen_addr,
            cli.no_auth,
            explicit_sa_pw,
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

    let tds_cfg = build_tds_config(&cli, &server_cfg);
    let tls_enabled = tds_cfg.tls_cert_path.is_some() && tds_cfg.tls_key_path.is_some();
    let (server, bound_addr) = TdsServer::bind(engine.clone(), tds_cfg).await?;

    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    let agent_engine = engine.clone();
    let agent_shutdown = shutdown_rx.clone();
    let agent_handle = tokio::spawn(async move {
        run_agent_scheduler(agent_engine, agent_shutdown).await;
    });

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

    match wait_for_shutdown_signal().await {
        Ok(sig) => {
            info!(signal = ?sig, "Shutdown signal received; initiating graceful shutdown");
        }
        Err(e) => {
            error!(error = %e, "Failed while waiting for shutdown signal; shutting down");
        }
    }

    let _ = shutdown_tx.send(true);

    match server_handle.await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => warn!(error = %e, "TDS server exited with error"),
        Err(e) => warn!(error = %e, "TDS server task join error"),
    }
    if let Err(e) = agent_handle.await {
        warn!(error = %e, "Agent scheduler task join error");
    }

    flush_engine_on_shutdown(&engine);
    info!("casSQL Server shut down cleanly");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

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
        assert_eq!(srv.listen_addr, "127.0.0.1");
        assert_eq!(tds.listen_addr, "127.0.0.1");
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
    fn test_validate_default_sa_startup_policy() {
        // Non-loopback + default password + no explicit password + auth enabled => REFUSE.
        let err = validate_default_sa_startup("0.0.0.0", false, false, true).unwrap_err();
        assert!(matches!(err, CasError::Permission(ref m) if m.contains("CASSQL_SA_PASSWORD")));

        // Loopback + default password => allowed with loud warning (Ok(true)).
        assert!(validate_default_sa_startup("127.0.0.1", false, false, true).unwrap());
        assert!(validate_default_sa_startup("localhost", false, false, true).unwrap());
        assert!(validate_default_sa_startup("::1", false, false, true).unwrap());

        // Non-loopback with --no-auth, explicit password, or custom password => allowed cleanly.
        assert!(!validate_default_sa_startup("0.0.0.0", true, false, true).unwrap());
        assert!(!validate_default_sa_startup("0.0.0.0", false, true, true).unwrap());
        assert!(!validate_default_sa_startup("0.0.0.0", false, false, false).unwrap());
    }

    #[test]
    fn test_tee_writer_writes_to_log_file() {
        let dir = std::env::temp_dir().join(format!("cassql_srv_log_{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let log_path = dir.join("cassql.log");
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)
            .unwrap();
        let maker = TeeMakeWriter {
            log_file: Arc::new(Mutex::new(file)),
        };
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
