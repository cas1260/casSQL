use anyhow::{anyhow, bail, Context, Result};
use cassql_admin::AdminManager;
use cassql_backup::{
    backup_database, inspect_backup, restore_database_full, restore_filelistonly,
    restore_headeronly, restore_verifyonly, BackupOptions, RecoveryMode, RestoreOptions,
};
use cassql_catalog::CatalogManager;
use cassql_platform::{
    generate_launchd_plist, generate_systemd_unit, generate_windows_service_spec,
    launchd_install_helper, PlatformInfo,
};
use cassql_tds::{
    encode_all_headers, encode_login7, encode_prelogin_response_full, parse_prelogin,
    read_packet_async, write_packet_async, EncryptionMode, Login7Request, PacketType,
    PreLoginVersion, DONE_ERROR, DONE_MORE, TDS_7_4, TOKEN_COLMETADATA, TOKEN_DONE,
    TOKEN_DONEINPROC, TOKEN_DONEPROC, TOKEN_ENVCHANGE, TOKEN_ERROR, TOKEN_INFO, TOKEN_LOGINACK,
    TOKEN_RETURNSTATUS, TOKEN_ROW, TYPE_BIGBINARY, TYPE_BIGCHAR, TYPE_BIGVARBIN, TYPE_BIGVARCHAR,
    TYPE_BIT, TYPE_BITN, TYPE_DATE, TYPE_DATETIME, TYPE_DATETIME2, TYPE_DATETIMEOFFSET,
    TYPE_DATETIM4, TYPE_DATETIMN, TYPE_DECIMALN, TYPE_FLT4, TYPE_FLT8, TYPE_FLTN, TYPE_GUID,
    TYPE_INT1, TYPE_INT2, TYPE_INT4, TYPE_INT8, TYPE_INTN, TYPE_MONEY, TYPE_MONEY4, TYPE_MONEYN,
    TYPE_NCHAR, TYPE_NULL, TYPE_NUMERICN, TYPE_NVARCHAR, TYPE_TIME,
};
use clap::{Parser, Subcommand, ValueEnum};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, SignatureScheme};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;

const TDS8_ALPN: &[u8] = b"tds/8.0";

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum ServiceTargetOs {
    Macos,
    Windows,
    Linux,
}

#[derive(Debug, Parser)]
#[command(
    name = "cassql-cli",
    version,
    about = "Administrative & TDS query CLI for casSQL"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Inspect an MTF 1.0 / .bak backup file and print metadata JSON.
    InspectBackup {
        /// Path to the .bak file.
        path: PathBuf,
    },
    /// Run RESTORE VERIFYONLY on a backup file.
    VerifyBackup {
        /// Path to the .bak file.
        path: PathBuf,
        /// Optional decryption key (prefix with `0x` for hex bytes, or plain UTF-8 passphrase).
        #[arg(long)]
        key: Option<String>,
        /// 1-based backup set index (`WITH FILE = n`).
        #[arg(long, default_value_t = 1)]
        file: usize,
    },
    /// Run RESTORE HEADERONLY on a backup file.
    HeaderOnly {
        /// Path to the .bak file.
        path: PathBuf,
    },
    /// Run RESTORE FILELISTONLY on a backup file.
    FileList {
        /// Path to the .bak file.
        path: PathBuf,
        /// 1-based backup set index (`WITH FILE = n`).
        #[arg(long, default_value_t = 1)]
        file: usize,
    },
    /// Restore a database from a .bak file into a target data directory.
    Restore {
        /// Path to the .bak file.
        backup_path: PathBuf,
        /// Target data directory.
        #[arg(long)]
        target_dir: PathBuf,
        /// Optional target database name override.
        #[arg(long)]
        db: Option<String>,
        /// Overwrite existing database (`WITH REPLACE`).
        #[arg(long)]
        replace: bool,
        /// Leave database in RESTORING state (`WITH NORECOVERY`).
        #[arg(long)]
        norecovery: bool,
        /// 1-based backup set index (`WITH FILE = n`).
        #[arg(long, default_value_t = 1)]
        file: usize,
        /// Optional decryption key (prefix with `0x` for hex bytes, or plain UTF-8 passphrase).
        #[arg(long)]
        key: Option<String>,
    },
    /// Back up a local casSQL database to a native MTF 1.0 .bak file.
    Backup {
        /// Source data directory containing catalog and storage files.
        #[arg(long)]
        data_dir: PathBuf,
        /// Database name to back up.
        #[arg(long)]
        db: String,
        /// Destination .bak file path.
        #[arg(long)]
        output: PathBuf,
        /// Enable gzip compression (`WITH COMPRESSION`).
        #[arg(long)]
        compress: bool,
        /// Append as a new backup set instead of overwriting (`WITH NOINIT`).
        #[arg(long)]
        noinit: bool,
        /// Optional encryption key (prefix with `0x` for hex bytes, or plain UTF-8 passphrase).
        #[arg(long)]
        key: Option<String>,
    },
    /// Run DBCC CHECKDB storage & catalog integrity verification on a data directory.
    Checkdb {
        /// Data directory containing `catalog_meta.json` and `casdata.db`.
        #[arg(long)]
        data_dir: PathBuf,
        /// Optional logical database label for the report.
        #[arg(long, default_value = "master")]
        db: String,
    },
    /// Generate native macOS launchd plist, Linux systemd unit, or Windows Service configuration.
    ServiceConfig {
        /// Path to the `cassql` binary.
        #[arg(long)]
        binary: PathBuf,
        /// Path to the casSQL data directory.
        #[arg(long)]
        data_dir: PathBuf,
        /// Path to the casSQL log directory.
        #[arg(long)]
        log_dir: PathBuf,
        /// TCP port for TDS listener.
        #[arg(long, default_value_t = 1433)]
        port: u16,
        /// Target operating system (`macos`, `windows`, or `linux`). Defaults to current OS.
        #[arg(long, value_enum)]
        os: Option<ServiceTargetOs>,
        /// For macOS, generate a system-wide LaunchDaemon instead of user LaunchAgent.
        #[arg(long)]
        system_daemon: bool,
    },
    /// Connect to a casSQL / SQL Server instance over MS-TDS 7.4/8.0 and execute a SQL batch.
    Query {
        /// Server hostname or IP address.
        #[arg(long, default_value = "127.0.0.1")]
        host: String,
        /// Server TDS port.
        #[arg(long, default_value_t = 1433)]
        port: u16,
        /// Login username.
        #[arg(long, default_value = "sa")]
        user: String,
        /// Login password (falls back to the CASSQL_PASSWORD environment variable if omitted).
        #[arg(long)]
        password: Option<String>,
        /// Initial database context.
        #[arg(long, default_value = "master")]
        database: String,
        /// T-SQL batch to execute (mutually exclusive with --file).
        #[arg(long)]
        sql: Option<String>,
        /// Path to a .sql script file to execute (mutually exclusive with --sql).
        #[arg(long)]
        file: Option<PathBuf>,
        /// Wrap TCP connection in TDS 8.0 strict TLS (ALPN tds/8.0) before PreLogin.
        #[arg(long, default_value_t = false)]
        tls: bool,
        /// Skip server certificate verification when --tls is enabled (insecure; dev/self-signed only).
        #[arg(long, default_value_t = false)]
        trust_server_cert: bool,
        /// Path to a PEM-encoded CA or server certificate file used to verify the server when --tls is enabled.
        #[arg(long)]
        ca_cert: Option<PathBuf>,
    },
}

#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    match execute_command(cli.command).await {
        Ok(output) => {
            if !output.is_empty() {
                println!("{}", output);
            }
        }
        Err(err) => {
            eprintln!("error: {:#}", err);
            std::process::exit(1);
        }
    }
}

async fn execute_command(cmd: Commands) -> Result<String> {
    match cmd {
        Commands::InspectBackup { path } => run_inspect_backup(&path),
        Commands::VerifyBackup { path, key, file } => run_verify_backup(&path, key.as_deref(), file),
        Commands::HeaderOnly { path } => run_header_only(&path),
        Commands::FileList { path, file } => run_file_list(&path, file),
        Commands::Restore {
            backup_path,
            target_dir,
            db,
            replace,
            norecovery,
            file,
            key,
        } => run_restore(
            &backup_path,
            &target_dir,
            db,
            replace,
            norecovery,
            file,
            key.as_deref(),
        ),
        Commands::Backup {
            data_dir,
            db,
            output,
            compress,
            noinit,
            key,
        } => run_backup(&data_dir, &db, &output, compress, noinit, key.as_deref()),
        Commands::Checkdb { data_dir, db } => run_checkdb(&data_dir, &db),
        Commands::ServiceConfig {
            binary,
            data_dir,
            log_dir,
            port,
            os,
            system_daemon,
        } => run_service_config(&binary, &data_dir, &log_dir, port, os, system_daemon),
        Commands::Query {
            host,
            port,
            user,
            password,
            database,
            sql,
            file,
            tls,
            trust_server_cert,
            ca_cert,
        } => {
            run_query(QueryOptions {
                host,
                port,
                user,
                password,
                database,
                sql,
                file,
                tls,
                trust_server_cert,
                ca_cert,
            })
            .await
        }
    }
}

/// Parses a `--key` argument: `0x...` (or `hex:...`) decodes hex bytes; otherwise UTF-8 bytes.
fn parse_key_arg(raw: &str) -> Result<Vec<u8>> {
    if raw.is_empty() {
        bail!("encryption/decryption key cannot be empty");
    }
    let hex_part = raw
        .strip_prefix("0x")
        .or_else(|| raw.strip_prefix("0X"))
        .or_else(|| raw.strip_prefix("hex:"));
    if let Some(hex_str) = hex_part {
        if hex_str.is_empty() || !hex_str.len().is_multiple_of(2) {
            bail!("hex key must contain a non-empty even number of hex digits");
        }
        let mut out = Vec::with_capacity(hex_str.len() / 2);
        let bytes = hex_str.as_bytes();
        for chunk in bytes.as_chunks::<2>().0 {
            let hi = hex_nibble(chunk[0])
                .ok_or_else(|| anyhow!("invalid hex character in key"))?;
            let lo = hex_nibble(chunk[1])
                .ok_or_else(|| anyhow!("invalid hex character in key"))?;
            out.push((hi << 4) | lo);
        }
        Ok(out)
    } else {
        Ok(raw.as_bytes().to_vec())
    }
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn run_inspect_backup(path: &Path) -> Result<String> {
    let info = inspect_backup(path)
        .with_context(|| format!("failed to inspect backup '{}'", path.display()))?;
    Ok(serde_json::to_string_pretty(&info)?)
}

fn run_verify_backup(path: &Path, key: Option<&str>, file: usize) -> Result<String> {
    let parsed_key = match key {
        Some(k) => Some(parse_key_arg(k)?),
        None => None,
    };
    let result = restore_verifyonly(path, file.max(1))
        .with_context(|| format!("backup verification failed for '{}'", path.display()))?;
    let mut val = serde_json::to_value(&result)?;
    if let Some(obj) = val.as_object_mut() {
        if parsed_key.is_some() {
            obj.insert("key_supplied".to_string(), serde_json::Value::Bool(true));
        }
    }
    Ok(serde_json::to_string_pretty(&val)?)
}

fn run_header_only(path: &Path) -> Result<String> {
    let headers = restore_headeronly(path)
        .with_context(|| format!("failed to read backup headers from '{}'", path.display()))?;
    Ok(serde_json::to_string_pretty(&headers)?)
}

fn run_file_list(path: &Path, file: usize) -> Result<String> {
    let files = restore_filelistonly(path, file.max(1))
        .with_context(|| format!("failed to list files in backup '{}'", path.display()))?;
    Ok(serde_json::to_string_pretty(&files)?)
}

/// Um banco novo não pode herdar as chaves e os usuários que sobraram no nome dele. Só o servidor sabe tirá-los do caminho.
fn check_restore_name(backup_path: &Path, target_dir: &Path, db: Option<&str>, file: usize) -> Result<()> {
    let name = match db {
        Some(db) => db.to_string(),
        None => match restore_headeronly(backup_path)?.into_iter().find(|h| h.position == file) {
            Some(header) => header.database_name,
            None => return Ok(()),
        },
    };
    let listed = |file_name: &str| -> Result<bool> {
        let path = target_dir.join(file_name);
        if !path.try_exists()? {
            return Ok(false);
        }
        let unreadable = || format!("{file_name} ilegível. Nada foi alterado; restaure o arquivo de uma cópia da pasta de dados");
        let content: serde_json::Value = serde_json::from_slice(&std::fs::read(&path)?).with_context(unreadable)?;
        Ok(content["databases"].as_object().with_context(unreadable)?.contains_key(&name.trim().to_ascii_lowercase()))
    };
    // Com um RESTORE interrompido na pasta, o catálogo ainda pode voltar atrás: não prova que o banco existe.
    if !target_dir.join(cassql_catalog::PENDING_RESTORE).try_exists()? && listed("catalog_meta.json")? {
        return Ok(());
    }
    let mut left = Vec::new();
    if cassql_crypto::KeyHierarchy::has_database_keys(target_dir, &[&name])? {
        left.push("chaves ou certificados (keystore.json)");
    }
    if listed("security.json")? {
        left.push("usuários e permissões (security.json)");
    }
    if !left.is_empty() {
        bail!(
            "O banco '{name}' não existe nesta pasta, mas o nome ainda guarda {} de outro banco, e o restaurado os herdaria. Nada foi \
             alterado. Use RESTORE DATABASE pelo servidor, que separa o que era do banco antigo.",
            left.join(" e ")
        );
    }
    Ok(())
}

fn run_restore(
    backup_path: &Path,
    target_dir: &Path,
    db: Option<String>,
    replace: bool,
    norecovery: bool,
    file: usize,
    key: Option<&str>,
) -> Result<String> {
    let decryption_key = match key {
        Some(k) => Some(parse_key_arg(k)?),
        None => None,
    };
    let opts = RestoreOptions {
        target_db_name: db,
        replace,
        recovery_mode: if norecovery {
            RecoveryMode::NoRecovery
        } else {
            RecoveryMode::Recovery
        },
        file_number: file.max(1),
        decryption_key,
        ..RestoreOptions::default()
    };
    check_restore_name(backup_path, target_dir, opts.target_db_name.as_deref(), opts.file_number)?;
    let report = restore_database_full(backup_path, target_dir, &opts)
        .with_context(|| format!("restore failed from '{}'", backup_path.display()))?;
    Ok(serde_json::to_string_pretty(&report)?)
}

fn run_backup(
    data_dir: &Path,
    db: &str,
    output: &Path,
    compress: bool,
    noinit: bool,
    key: Option<&str>,
) -> Result<String> {
    let encryption_key = match key {
        Some(k) => Some(parse_key_arg(k)?),
        None => None,
    };
    let catalog = CatalogManager::open(data_dir.to_path_buf())
        .with_context(|| format!("failed to open catalog at '{}'", data_dir.display()))?;
    let opts = BackupOptions {
        compression: compress,
        checksum: true,
        encryption_key,
        init: !noinit,
        ..BackupOptions::default()
    };
    let header = backup_database(&catalog, db, output, &opts)
        .with_context(|| format!("backup failed for database '{}'", db))?;
    Ok(serde_json::to_string_pretty(&header)?)
}

fn run_checkdb(data_dir: &Path, db: &str) -> Result<String> {
    let mut catalog = CatalogManager::open(data_dir.to_path_buf())
        .with_context(|| format!("failed to open catalog at '{}'", data_dir.display()))?;
    if catalog.database_exists(db) {
        catalog
            .set_current_database(db)
            .with_context(|| format!("failed to select database '{}'", db))?;
    }
    let admin = AdminManager::open(data_dir.to_path_buf())
        .with_context(|| format!("failed to open admin manager at '{}'", data_dir.display()))?
        .with_database_name(db);
    let report = admin
        .check_db_at(&catalog, Some(data_dir))
        .with_context(|| format!("DBCC CHECKDB failed for '{}'", data_dir.display()))?;
    let json = serde_json::to_string_pretty(&report)?;
    if !report.is_clean {
        bail!("DBCC CHECKDB detected errors:\n{}", json);
    }
    Ok(json)
}

fn default_service_target_os(os_name: &str) -> ServiceTargetOs {
    match os_name {
        "windows" => ServiceTargetOs::Windows,
        "macos" => ServiceTargetOs::Macos,
        "linux" => ServiceTargetOs::Linux,
        _ => ServiceTargetOs::Linux,
    }
}

fn run_service_config(
    binary: &Path,
    data_dir: &Path,
    log_dir: &Path,
    port: u16,
    os: Option<ServiceTargetOs>,
    system_daemon: bool,
) -> Result<String> {
    let target = os.unwrap_or_else(|| default_service_target_os(&PlatformInfo::current().os));

    match target {
        ServiceTargetOs::Macos => {
            let plist = generate_launchd_plist(binary, data_dir, log_dir, port);
            let plan = launchd_install_helper(binary, data_dir, log_dir, port, system_daemon);
            let payload = serde_json::json!({
                "os": "macos",
                "label": plan.label,
                "plist_path": plan.plist_path,
                "plist": plist,
                "install_commands": plan.install_commands,
                "uninstall_commands": plan.uninstall_commands,
            });
            Ok(serde_json::to_string_pretty(&payload)?)
        }
        ServiceTargetOs::Windows => {
            let spec = generate_windows_service_spec(binary, data_dir, log_dir, port);
            Ok(serde_json::to_string_pretty(&spec)?)
        }
        ServiceTargetOs::Linux => {
            let spec = generate_systemd_unit(binary, data_dir, log_dir, port);
            let payload = serde_json::json!({
                "os": "linux",
                "service_name": spec.service_name,
                "unit_path": spec.unit_path,
                "unit_content": spec.unit_content,
                "install_commands": spec.install_commands,
                "uninstall_commands": spec.uninstall_commands,
            });
            Ok(serde_json::to_string_pretty(&payload)?)
        }
    }
}

// ---------------------------------------------------------------------------
// MS-TDS 7.4 / 8.0 Client (`query` subcommand)
// ---------------------------------------------------------------------------

struct QueryOptions {
    host: String,
    port: u16,
    user: String,
    password: Option<String>,
    database: String,
    sql: Option<String>,
    file: Option<PathBuf>,
    tls: bool,
    trust_server_cert: bool,
    ca_cert: Option<PathBuf>,
}

fn resolve_password(cli_password: Option<&str>) -> Result<String> {
    let env_password = std::env::var("CASSQL_PASSWORD").ok();
    resolve_password_from(cli_password, env_password.as_deref())
}

fn resolve_password_from(cli_password: Option<&str>, env_password: Option<&str>) -> Result<String> {
    if let Some(pw) = cli_password {
        if !pw.is_empty() {
            return Ok(pw.to_string());
        }
    }
    if let Some(pw) = env_password {
        if !pw.is_empty() {
            return Ok(pw.to_string());
        }
    }
    bail!(
        "missing login password: pass --password <PASSWORD> or set the CASSQL_PASSWORD environment variable"
    )
}

fn resolve_sql(sql: Option<&str>, file: Option<&Path>) -> Result<String> {
    match (sql, file) {
        (Some(_), Some(_)) => {
            bail!("provide either --sql <QUERY> or --file <PATH>, not both")
        }
        (Some(query), None) => Ok(query.to_string()),
        (None, Some(path)) => {
            let raw = std::fs::read_to_string(path)
                .with_context(|| format!("failed to read SQL script file '{}'", path.display()))?;
            Ok(raw.strip_prefix('\u{FEFF}').unwrap_or(&raw).to_string())
        }
        (None, None) => {
            bail!("missing SQL input: provide either --sql <QUERY> or --file <PATH>")
        }
    }
}

#[derive(Debug)]
struct TrustServerCertVerifier {
    provider: Arc<rustls::crypto::CryptoProvider>,
}

impl ServerCertVerifier for TrustServerCertVerifier {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

fn tls_server_name(host: &str) -> Result<ServerName<'static>> {
    let trimmed = host.trim().trim_start_matches('[').trim_end_matches(']');
    ServerName::try_from(trimmed.to_string())
        .map_err(|_| anyhow!("invalid TLS server name or IP address '{}'", host))
}

fn build_tls_client_config(
    trust_server_cert: bool,
    ca_cert: Option<&Path>,
) -> Result<Arc<rustls::ClientConfig>> {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let builder = rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .map_err(|e| anyhow!("TLS protocol configuration error: {}", e))?;

    let mut config = if trust_server_cert {
        builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(TrustServerCertVerifier { provider }))
            .with_no_client_auth()
    } else {
        let mut roots = rustls::RootCertStore::empty();
        if let Some(path) = ca_cert {
            let certs = cassql_crypto::load_certs_from_file(path).with_context(|| {
                format!("failed to load CA certificate PEM from '{}'", path.display())
            })?;
            for cert in certs {
                roots.add(cert).with_context(|| {
                    format!("invalid X.509 certificate in CA file '{}'", path.display())
                })?;
            }
        } else {
            let mut loaded = 0usize;
            for candidate in [
                "/etc/ssl/certs/ca-certificates.crt",
                "/etc/pki/tls/certs/ca-bundle.crt",
                "/etc/ssl/cert.pem",
            ] {
                let p = Path::new(candidate);
                if p.is_file() {
                    if let Ok(certs) = cassql_crypto::load_certs_from_file(p) {
                        let (added, _) = roots.add_parsable_certificates(certs);
                        loaded += added;
                        if loaded > 0 {
                            break;
                        }
                    }
                }
            }
            if loaded == 0 {
                bail!(
                    "TLS certificate verification requires --ca-cert <PATH> (no system PEM CA bundle found; or pass --trust-server-cert for self-signed certificates)"
                );
            }
        }
        builder.with_root_certificates(roots).with_no_client_auth()
    };

    config.alpn_protocols = vec![TDS8_ALPN.to_vec()];
    Ok(Arc::new(config))
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TdsResultSet {
    columns: Vec<String>,
    rows: Vec<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TdsErrorMessage {
    number: i32,
    state: u8,
    severity: u8,
    message: String,
    server: String,
    proc_name: String,
    line: i32,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct TdsQueryResponse {
    result_sets: Vec<TdsResultSet>,
    info_messages: Vec<String>,
    errors: Vec<TdsErrorMessage>,
    row_counts: Vec<u64>,
    return_status: Option<i32>,
}

async fn run_query(opts: QueryOptions) -> Result<String> {
    let password = resolve_password(opts.password.as_deref())?;
    let sql = resolve_sql(opts.sql.as_deref(), opts.file.as_deref())?;

    let stream = TcpStream::connect((opts.host.as_str(), opts.port))
        .await
        .with_context(|| {
            format!(
                "failed to connect to TDS server at {}:{}",
                opts.host, opts.port
            )
        })?;

    let resp = if opts.tls {
        let tls_cfg = build_tls_client_config(opts.trust_server_cert, opts.ca_cert.as_deref())?;
        let server_name = tls_server_name(&opts.host)?;
        let connector = TlsConnector::from(tls_cfg);
        let mut tls_stream = connector
            .connect(server_name, stream)
            .await
            .with_context(|| {
                format!(
                    "TDS 8.0 strict TLS handshake failed with {}:{}",
                    opts.host, opts.port
                )
            })?;
        execute_tds_query_stream(
            &mut tls_stream,
            &opts.host,
            &opts.user,
            &password,
            &opts.database,
            &sql,
        )
        .await?
    } else {
        let mut tcp_stream = stream;
        execute_tds_query_stream(
            &mut tcp_stream,
            &opts.host,
            &opts.user,
            &password,
            &opts.database,
            &sql,
        )
        .await?
    };

    format_tds_response(&resp)
}

async fn execute_tds_query_stream<S>(
    stream: &mut S,
    server_name: &str,
    user: &str,
    password: &str,
    database: &str,
    sql: &str,
) -> Result<TdsQueryResponse>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    // 1. PreLogin
    let prelogin_req = encode_prelogin_response_full(
        PreLoginVersion::SQL_SERVER_2025,
        EncryptionMode::NotSup,
        "",
        std::process::id(),
        false,
    );
    write_packet_async(stream, PacketType::PreLogin as u8, &prelogin_req)
        .await
        .context("failed to send TDS PreLogin packet")?;
    let prelogin_reply = read_packet_async(stream)
        .await
        .context("failed to read TDS PreLogin response")?;
    let _parsed_prelogin = parse_prelogin(&prelogin_reply.data)
        .context("failed to parse TDS PreLogin response")?;

    // 2. Login7
    let platform = PlatformInfo::current();
    let login_req = Login7Request {
        tds_version: TDS_7_4,
        packet_size: 4096,
        client_pid: std::process::id(),
        host_name: platform.hostname,
        username: user.to_string(),
        password: password.to_string(),
        app_name: "cassql-cli".to_string(),
        server_name: server_name.to_string(),
        clt_int_name: "cassql-cli".to_string(),
        language: "us_english".to_string(),
        database: database.to_string(),
        ..Login7Request::default()
    };
    let login_bytes = encode_login7(&login_req);
    write_packet_async(stream, PacketType::Login7 as u8, &login_bytes)
        .await
        .context("failed to send TDS Login7 packet")?;

    let login_reply = read_packet_async(stream)
        .await
        .context("failed to read TDS Login7 response")?;
    let login_parsed = parse_tds_token_stream(&login_reply.data)
        .context("failed to parse TDS Login7 response tokens")?;
    if !login_parsed.response.errors.is_empty() {
        let msgs: Vec<String> = login_parsed
            .response
            .errors
            .iter()
            .map(|e| format!("Msg {}, Level {}, State {}: {}", e.number, e.severity, e.state, e.message))
            .collect();
        bail!("TDS login failed: {}", msgs.join("; "));
    }
    if !login_parsed.saw_login_ack {
        bail!("TDS login failed: server did not send LOGINACK token");
    }

    // 3. SQL Batch (ALL_HEADERS + UTF-16LE SQL text)
    let mut batch_payload = encode_all_headers([0u8; 8], 1);
    for unit in sql.encode_utf16() {
        batch_payload.extend_from_slice(&unit.to_le_bytes());
    }
    write_packet_async(stream, PacketType::SqlBatch as u8, &batch_payload)
        .await
        .context("failed to send TDS SQL Batch packet")?;

    // 4. Read TabularResult response packet(s) until final DONE without DONE_MORE
    let mut combined = TdsQueryResponse::default();
    let mut active_cols: Vec<ParsedColumn> = Vec::new();
    loop {
        let reply = read_packet_async(stream)
            .await
            .context("failed to read TDS query response")?;
        let parsed = parse_tds_token_stream_with_cols(&reply.data, &mut active_cols)
            .context("failed to decode TDS response tokens")?;
        combined.result_sets.extend(parsed.response.result_sets);
        combined.info_messages.extend(parsed.response.info_messages);
        combined.errors.extend(parsed.response.errors);
        combined.row_counts.extend(parsed.response.row_counts);
        if parsed.response.return_status.is_some() {
            combined.return_status = parsed.response.return_status;
        }
        if parsed.saw_final_done || reply.is_eom() {
            break;
        }
    }

    Ok(combined)
}

#[derive(Debug, Clone)]
struct ParsedColumn {
    name: String,
    type_id: u8,
    max_len: u16,
    scale: u8,
}

struct ParsedTokenStream {
    response: TdsQueryResponse,
    saw_login_ack: bool,
    saw_final_done: bool,
}

struct ByteCursor<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> ByteCursor<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn remaining(&self) -> usize {
        self.data.len().saturating_sub(self.pos)
    }

    fn read_u8(&mut self) -> Result<u8> {
        let b = *self
            .data
            .get(self.pos)
            .ok_or_else(|| anyhow!("unexpected EOF reading u8 at offset {}", self.pos))?;
        self.pos += 1;
        Ok(b)
    }

    fn read_u16_le(&mut self) -> Result<u16> {
        let bytes = self.read_bytes(2)?;
        Ok(u16::from_le_bytes([bytes[0], bytes[1]]))
    }

    fn read_i16_le(&mut self) -> Result<i16> {
        let bytes = self.read_bytes(2)?;
        Ok(i16::from_le_bytes([bytes[0], bytes[1]]))
    }

    fn read_u32_le(&mut self) -> Result<u32> {
        let bytes = self.read_bytes(4)?;
        Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }

    fn read_i32_le(&mut self) -> Result<i32> {
        let bytes = self.read_bytes(4)?;
        Ok(i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }

    fn read_u64_le(&mut self) -> Result<u64> {
        let bytes = self.read_bytes(8)?;
        Ok(u64::from_le_bytes([
            bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
        ]))
    }

    fn read_i64_le(&mut self) -> Result<i64> {
        let bytes = self.read_bytes(8)?;
        Ok(i64::from_le_bytes([
            bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
        ]))
    }

    fn read_bytes(&mut self, len: usize) -> Result<&'a [u8]> {
        let end = self
            .pos
            .checked_add(len)
            .ok_or_else(|| anyhow!("length overflow at offset {}", self.pos))?;
        if end > self.data.len() {
            bail!(
                "unexpected EOF reading {} bytes at offset {} (len={})",
                len,
                self.pos,
                self.data.len()
            );
        }
        let slice = &self.data[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    fn read_b_varchar(&mut self) -> Result<String> {
        let char_count = self.read_u8()? as usize;
        let bytes = self.read_bytes(char_count * 2)?;
        Ok(decode_utf16le(bytes))
    }

    fn read_us_varchar(&mut self) -> Result<String> {
        let char_count = self.read_u16_le()? as usize;
        let bytes = self.read_bytes(char_count * 2)?;
        Ok(decode_utf16le(bytes))
    }
}

fn decode_utf16le(bytes: &[u8]) -> String {
    let units: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&c| u16::from_le_bytes(c))
        .collect();
    String::from_utf16_lossy(&units)
}

fn parse_tds_token_stream(data: &[u8]) -> Result<ParsedTokenStream> {
    let mut cols = Vec::new();
    parse_tds_token_stream_with_cols(data, &mut cols)
}

fn parse_tds_token_stream_with_cols(
    data: &[u8],
    active_cols: &mut Vec<ParsedColumn>,
) -> Result<ParsedTokenStream> {
    let mut cur = ByteCursor::new(data);
    let mut response = TdsQueryResponse::default();
    let mut saw_login_ack = false;
    let mut saw_final_done = false;
    let mut current_rs: Option<TdsResultSet> = None;

    while cur.remaining() > 0 {
        let token = cur.read_u8()?;
        match token {
            TOKEN_ENVCHANGE | TOKEN_LOGINACK => {
                let len = cur.read_u16_le()? as usize;
                let _payload = cur.read_bytes(len)?;
                if token == TOKEN_LOGINACK {
                    saw_login_ack = true;
                }
            }
            TOKEN_ERROR | TOKEN_INFO => {
                let len = cur.read_u16_le()? as usize;
                let payload = cur.read_bytes(len)?;
                let mut sub = ByteCursor::new(payload);
                let number = sub.read_i32_le()?;
                let state = sub.read_u8()?;
                let severity = sub.read_u8()?;
                let message = sub.read_us_varchar()?;
                let server = sub.read_b_varchar()?;
                let proc_name = sub.read_b_varchar()?;
                let line = if sub.remaining() >= 4 {
                    sub.read_i32_le()?
                } else {
                    0
                };
                if token == TOKEN_ERROR {
                    response.errors.push(TdsErrorMessage {
                        number,
                        state,
                        severity,
                        message,
                        server,
                        proc_name,
                        line,
                    });
                } else {
                    response.info_messages.push(message);
                }
            }
            TOKEN_RETURNSTATUS => {
                let status = cur.read_i32_le()?;
                response.return_status = Some(status);
            }
            TOKEN_COLMETADATA => {
                if let Some(rs) = current_rs.take() {
                    response.result_sets.push(rs);
                }
                let count = cur.read_u16_le()?;
                active_cols.clear();
                if count != 0xFFFF {
                    for _ in 0..count {
                        let _user_type = cur.read_u32_le()?;
                        let _flags = cur.read_u16_le()?;
                        let col = parse_column_type_info(&mut cur)?;
                        active_cols.push(col);
                    }
                    current_rs = Some(TdsResultSet {
                        columns: active_cols.iter().map(|c| c.name.clone()).collect(),
                        rows: Vec::new(),
                    });
                }
            }
            TOKEN_ROW => {
                let mut row = Vec::with_capacity(active_cols.len());
                for col in active_cols.iter() {
                    row.push(parse_column_value(&mut cur, col)?);
                }
                if let Some(rs) = current_rs.as_mut() {
                    rs.rows.push(row);
                } else {
                    response.result_sets.push(TdsResultSet {
                        columns: active_cols.iter().map(|c| c.name.clone()).collect(),
                        rows: vec![row],
                    });
                }
            }
            TOKEN_DONE | TOKEN_DONEPROC | TOKEN_DONEINPROC => {
                if let Some(rs) = current_rs.take() {
                    response.result_sets.push(rs);
                }
                let status = cur.read_u16_le()?;
                let _cur_cmd = cur.read_u16_le()?;
                let rowcount = cur.read_u64_le()?;
                if status & cassql_tds::DONE_COUNT != 0 {
                    response.row_counts.push(rowcount);
                }
                if token == TOKEN_DONE && (status & DONE_MORE == 0) {
                    saw_final_done = true;
                }
                if status & (DONE_ERROR | cassql_tds::DONE_SRVERROR) != 0 && response.errors.is_empty() {
                    response.errors.push(TdsErrorMessage {
                        number: 0,
                        state: 1,
                        severity: 16,
                        message: if status & DONE_ERROR != 0 {
                            "Server signaled DONE_ERROR"
                        } else {
                            "Server signaled DONE_SRVERROR"
                        }.to_string(),
                        server: String::new(),
                        proc_name: String::new(),
                        line: 0,
                    });
                }
            }
            other => {
                bail!("unsupported TDS response token 0x{:02X} at offset {}", other, cur.pos - 1);
            }
        }
    }

    if let Some(rs) = current_rs.take() {
        response.result_sets.push(rs);
    }

    Ok(ParsedTokenStream {
        response,
        saw_login_ack,
        saw_final_done,
    })
}

fn parse_column_type_info(cur: &mut ByteCursor<'_>) -> Result<ParsedColumn> {
    let type_id = cur.read_u8()?;
    let mut max_len: u16 = 0;
    let mut scale: u8 = 0;

    match type_id {
        TYPE_NULL | TYPE_INT1 | TYPE_BIT | TYPE_INT2 | TYPE_INT4 | TYPE_INT8 | TYPE_FLT4
        | TYPE_FLT8 | TYPE_MONEY | TYPE_MONEY4 | TYPE_DATETIME | TYPE_DATETIM4 | TYPE_DATE => {}
        TYPE_INTN | TYPE_BITN | TYPE_FLTN | TYPE_MONEYN | TYPE_DATETIMN | TYPE_GUID => {
            max_len = cur.read_u8()? as u16;
        }
        TYPE_TIME | TYPE_DATETIME2 | TYPE_DATETIMEOFFSET => {
            scale = cur.read_u8()?;
        }
        TYPE_DECIMALN | TYPE_NUMERICN => {
            max_len = cur.read_u8()? as u16;
            let _precision = cur.read_u8()?;
            scale = cur.read_u8()?;
        }
        TYPE_BIGVARCHAR | TYPE_BIGCHAR | TYPE_NVARCHAR | TYPE_NCHAR => {
            max_len = cur.read_u16_le()?;
            let _collation = cur.read_bytes(5)?;
        }
        TYPE_BIGVARBIN | TYPE_BIGBINARY => {
            max_len = cur.read_u16_le()?;
        }
        other => bail!("unsupported TDS column type 0x{:02X}", other),
    }

    let name = cur.read_b_varchar()?;
    Ok(ParsedColumn {
        name,
        type_id,
        max_len,
        scale,
    })
}

fn read_plp_bytes(cur: &mut ByteCursor<'_>) -> Result<Option<Vec<u8>>> {
    let total_len = cur.read_u64_le()?;
    if total_len == u64::MAX {
        return Ok(None);
    }
    let mut out = Vec::new();
    loop {
        let chunk_len = cur.read_u32_le()? as usize;
        if chunk_len == 0 {
            break;
        }
        let chunk = cur.read_bytes(chunk_len)?;
        out.extend_from_slice(chunk);
    }
    Ok(Some(out))
}

fn parse_column_value(cur: &mut ByteCursor<'_>, col: &ParsedColumn) -> Result<String> {
    match col.type_id {
        TYPE_NULL => Ok("NULL".to_string()),
        TYPE_BIT => Ok(if cur.read_u8()? != 0 { "1" } else { "0" }.to_string()),
        TYPE_INT1 => Ok(cur.read_u8()?.to_string()),
        TYPE_INT2 => Ok(cur.read_i16_le()?.to_string()),
        TYPE_INT4 => Ok(cur.read_i32_le()?.to_string()),
        TYPE_INT8 => Ok(cur.read_i64_le()?.to_string()),
        TYPE_FLT4 => {
            let b = cur.read_bytes(4)?;
            Ok(f32::from_le_bytes([b[0], b[1], b[2], b[3]]).to_string())
        }
        TYPE_FLT8 => {
            let b = cur.read_bytes(8)?;
            Ok(f64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]).to_string())
        }
        TYPE_BITN => {
            let len = cur.read_u8()?;
            if len == 0 {
                Ok("NULL".to_string())
            } else {
                let v = cur.read_u8()?;
                Ok(if v != 0 { "1" } else { "0" }.to_string())
            }
        }
        TYPE_INTN => {
            let len = cur.read_u8()?;
            match len {
                0 => Ok("NULL".to_string()),
                1 => Ok(cur.read_u8()?.to_string()),
                2 => Ok(cur.read_i16_le()?.to_string()),
                4 => Ok(cur.read_i32_le()?.to_string()),
                8 => Ok(cur.read_i64_le()?.to_string()),
                other => bail!("unexpected INTN byte length {}", other),
            }
        }
        TYPE_FLTN => {
            let len = cur.read_u8()?;
            match len {
                0 => Ok("NULL".to_string()),
                4 => {
                    let b = cur.read_bytes(4)?;
                    Ok(f32::from_le_bytes([b[0], b[1], b[2], b[3]]).to_string())
                }
                8 => {
                    let b = cur.read_bytes(8)?;
                    Ok(f64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]])
                        .to_string())
                }
                other => bail!("unexpected FLTN byte length {}", other),
            }
        }
        TYPE_DECIMALN | TYPE_NUMERICN => {
            let len = cur.read_u8()? as usize;
            if len == 0 {
                return Ok("NULL".to_string());
            }
            let bytes = cur.read_bytes(len)?;
            let positive = bytes[0] != 0;
            let mut mag: u128 = 0;
            for (i, &b) in bytes[1..].iter().enumerate() {
                if i < 16 {
                    mag |= (b as u128) << (i * 8);
                }
            }
            Ok(format_decimal(positive, mag, col.scale))
        }
        TYPE_MONEYN => {
            let len = cur.read_u8()?;
            match len {
                0 => Ok("NULL".to_string()),
                4 => {
                    let raw = cur.read_i32_le()? as i128;
                    Ok(format_decimal(raw >= 0, raw.unsigned_abs(), 4))
                }
                8 => {
                    let hi = cur.read_i32_le()? as i64;
                    let lo = cur.read_u32_le()? as i64;
                    let raw = ((hi << 32) | lo) as i128;
                    Ok(format_decimal(raw >= 0, raw.unsigned_abs(), 4))
                }
                other => bail!("unexpected MONEYN byte length {}", other),
            }
        }
        TYPE_NVARCHAR | TYPE_NCHAR => {
            if col.max_len == 0xFFFF {
                match read_plp_bytes(cur)? {
                    None => Ok("NULL".to_string()),
                    Some(bytes) => Ok(decode_utf16le(&bytes)),
                }
            } else {
                let len = cur.read_u16_le()?;
                if len == 0xFFFF {
                    Ok("NULL".to_string())
                } else {
                    let bytes = cur.read_bytes(len as usize)?;
                    Ok(decode_utf16le(bytes))
                }
            }
        }
        TYPE_BIGVARCHAR | TYPE_BIGCHAR => {
            if col.max_len == 0xFFFF {
                match read_plp_bytes(cur)? {
                    None => Ok("NULL".to_string()),
                    Some(bytes) => Ok(String::from_utf8_lossy(&bytes).to_string()),
                }
            } else {
                let len = cur.read_u16_le()?;
                if len == 0xFFFF {
                    Ok("NULL".to_string())
                } else {
                    let bytes = cur.read_bytes(len as usize)?;
                    Ok(String::from_utf8_lossy(bytes).to_string())
                }
            }
        }
        TYPE_BIGVARBIN | TYPE_BIGBINARY => {
            if col.max_len == 0xFFFF {
                match read_plp_bytes(cur)? {
                    None => Ok("NULL".to_string()),
                    Some(bytes) => Ok(format_hex_bytes(&bytes)),
                }
            } else {
                let len = cur.read_u16_le()?;
                if len == 0xFFFF {
                    Ok("NULL".to_string())
                } else {
                    let bytes = cur.read_bytes(len as usize)?;
                    Ok(format_hex_bytes(bytes))
                }
            }
        }
        TYPE_GUID => {
            let len = cur.read_u8()?;
            if len == 0 {
                Ok("NULL".to_string())
            } else {
                let bytes = cur.read_bytes(len as usize)?;
                Ok(format_hex_bytes(bytes))
            }
        }
        TYPE_DATE | TYPE_TIME | TYPE_DATETIME2 | TYPE_DATETIMEOFFSET | TYPE_DATETIMN => {
            let len = cur.read_u8()?;
            if len == 0 {
                Ok("NULL".to_string())
            } else {
                let bytes = cur.read_bytes(len as usize)?;
                Ok(format_hex_bytes(bytes))
            }
        }
        other => bail!("unsupported TDS row value type 0x{:02X}", other),
    }
}

fn format_decimal(positive: bool, mag: u128, scale: u8) -> String {
    let sign = if !positive && mag != 0 { "-" } else { "" };
    if scale == 0 {
        return format!("{}{}", sign, mag);
    }
    let digits = mag.to_string();
    let s = scale as usize;
    if digits.len() <= s {
        let zeros = "0".repeat(s - digits.len());
        format!("{}0.{}{}", sign, zeros, digits)
    } else {
        let split = digits.len() - s;
        format!("{}{}.{}", sign, &digits[..split], &digits[split..])
    }
}

fn format_hex_bytes(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(2 + bytes.len() * 2);
    s.push_str("0x");
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut s, "{:02x}", b);
    }
    s
}

fn format_tds_response(resp: &TdsQueryResponse) -> Result<String> {
    let mut out = String::new();
    for (idx, rs) in resp.result_sets.iter().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        out.push_str(&format_ascii_table(&rs.columns, &rs.rows));
    }
    for info in &resp.info_messages {
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(info);
    }
    for err in &resp.errors {
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(&format!(
            "Msg {}, Level {}, State {}, Line {}: {}",
            err.number, err.severity, err.state, err.line, err.message
        ));
    }
    for count in &resp.row_counts {
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(&format!("({} row(s) affected)", count));
    }
    if !resp.errors.is_empty() {
        bail!("{}", out);
    }
    Ok(out)
}

fn format_ascii_table(columns: &[String], rows: &[Vec<String>]) -> String {
    if columns.is_empty() {
        return String::new();
    }
    let mut widths: Vec<usize> = columns.iter().map(|c| c.len()).collect();
    for row in rows {
        for (i, cell) in row.iter().enumerate() {
            if let Some(w) = widths.get_mut(i) {
                if cell.len() > *w {
                    *w = cell.len();
                }
            }
        }
    }
    let mut lines = Vec::with_capacity(rows.len() + 2);
    let header: Vec<String> = columns
        .iter()
        .enumerate()
        .map(|(i, c)| format!("{:<width$}", c, width = widths[i]))
        .collect();
    lines.push(header.join(" | "));
    let sep: Vec<String> = widths.iter().map(|&w| "-".repeat(w.max(1))).collect();
    lines.push(sep.join("-+-"));
    for row in rows {
        let cells: Vec<String> = (0..columns.len())
            .map(|i| {
                let val = row.get(i).map(|s| s.as_str()).unwrap_or("NULL");
                format!("{:<width$}", val, width = widths[i])
            })
            .collect();
        lines.push(cells.join(" | "));
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use cassql_catalog::ColumnMeta;
    use cassql_tds::{
        encode_colmetadata, encode_done, encode_envchange_database, encode_info, encode_login_ack,
        encode_row, parse_login7, parse_sql_batch, prelogin_response,
    };
    use std::sync::atomic::{AtomicU64, Ordering};
    use tokio::io::duplex;

    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(tag: &str) -> PathBuf {
        let n = TEST_SEQ.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "cassql_cli_test_{}_{}_{}",
            tag,
            std::process::id(),
            n
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn make_col(name: &str, type_name: &str, nullable: bool, is_pk: bool) -> ColumnMeta {
        serde_json::from_value(serde_json::json!({
            "name": name,
            "type_name": type_name,
            "nullable": nullable,
            "is_pk": is_pk,
        }))
        .unwrap()
    }

    #[test]
    fn test_cli_argument_parsing_all_subcommands() {
        let c1 = Cli::try_parse_from(["cassql-cli", "inspect-backup", "a.bak"]).unwrap();
        assert!(matches!(c1.command, Commands::InspectBackup { .. }));

        let c2 = Cli::try_parse_from([
            "cassql-cli",
            "verify-backup",
            "a.bak",
            "--key",
            "0xdeadbeef",
            "--file",
            "2",
        ])
        .unwrap();
        assert!(matches!(
            c2.command,
            Commands::VerifyBackup {
                file: 2,
                key: Some(_),
                ..
            }
        ));

        let c3 = Cli::try_parse_from(["cassql-cli", "header-only", "a.bak"]).unwrap();
        assert!(matches!(c3.command, Commands::HeaderOnly { .. }));

        let c4 =
            Cli::try_parse_from(["cassql-cli", "file-list", "a.bak", "--file", "1"]).unwrap();
        assert!(matches!(c4.command, Commands::FileList { file: 1, .. }));

        let c5 = Cli::try_parse_from([
            "cassql-cli",
            "restore",
            "a.bak",
            "--target-dir",
            "/tmp/out",
            "--db",
            "Sales",
            "--replace",
            "--norecovery",
            "--file",
            "2",
        ])
        .unwrap();
        assert!(matches!(
            c5.command,
            Commands::Restore {
                replace: true,
                norecovery: true,
                file: 2,
                ..
            }
        ));

        let c6 = Cli::try_parse_from([
            "cassql-cli",
            "backup",
            "--data-dir",
            "/tmp/data",
            "--db",
            "AppDB",
            "--output",
            "/tmp/app.bak",
            "--compress",
        ])
        .unwrap();
        assert!(matches!(
            c6.command,
            Commands::Backup {
                compress: true,
                ..
            }
        ));

        let c7 =
            Cli::try_parse_from(["cassql-cli", "checkdb", "--data-dir", "/tmp/data"]).unwrap();
        assert!(matches!(c7.command, Commands::Checkdb { .. }));

        let c8 = Cli::try_parse_from([
            "cassql-cli",
            "service-config",
            "--binary",
            "/usr/local/bin/cassql-server",
            "--data-dir",
            "/var/lib/cassql",
            "--log-dir",
            "/var/log/cassql",
            "--port",
            "1433",
            "--os",
            "windows",
        ])
        .unwrap();
        assert!(matches!(
            c8.command,
            Commands::ServiceConfig {
                port: 1433,
                os: Some(ServiceTargetOs::Windows),
                ..
            }
        ));

        let c9 = Cli::try_parse_from([
            "cassql-cli",
            "query",
            "--host",
            "127.0.0.1",
            "--port",
            "1433",
            "--user",
            "sa",
            "--password",
            "Secret!123",
            "--sql",
            "SELECT 1",
        ])
        .unwrap();
        assert!(matches!(c9.command, Commands::Query { port: 1433, .. }));
    }

    #[test]
    fn test_backup_inspect_verify_header_filelist_restore_and_checkdb_end_to_end() {
        let src_dir = temp_dir("src");
        let bak_dir = temp_dir("bak");
        let dst_dir = temp_dir("dst");
        let bak_path = bak_dir.join("cli_test.bak");

        {
            let mut cat = CatalogManager::open(src_dir.clone()).unwrap();
            cat.create_database("CliDB").unwrap();
            cat.set_current_database("CliDB").unwrap();
            cat.create_table(
                "dbo",
                "Items",
                vec![
                    make_col("Id", "INT", false, true),
                    make_col("Name", "NVARCHAR(100)", false, false),
                ],
            )
            .unwrap();
            let sk = cat.storage_key_for("CliDB", "dbo", "Items").unwrap();
            cat.storage().insert_row(&sk, b"1|Widget".to_vec()).unwrap();
            cat.storage().insert_row(&sk, b"2|Gadget".to_vec()).unwrap();
            cat.storage().checkpoint().unwrap();
        }

        // 1. backup
        let bak_json =
            run_backup(&src_dir, "CliDB", &bak_path, true, false, None).unwrap();
        let bak_val: serde_json::Value = serde_json::from_str(&bak_json).unwrap();
        assert_eq!(bak_val["database_name"], "CliDB");
        assert_eq!(bak_val["is_compressed"], true);

        // 2. inspect-backup
        let insp_json = run_inspect_backup(&bak_path).unwrap();
        let insp_val: serde_json::Value = serde_json::from_str(&insp_json).unwrap();
        assert_eq!(insp_val["is_mtf_like"], true);
        assert_eq!(insp_val["backup_set_count"], 1);

        // 3. header-only & file-list
        let hdr_json = run_header_only(&bak_path).unwrap();
        let hdrs: serde_json::Value = serde_json::from_str(&hdr_json).unwrap();
        assert_eq!(hdrs.as_array().unwrap().len(), 1);

        let fl_json = run_file_list(&bak_path, 1).unwrap();
        let fls: serde_json::Value = serde_json::from_str(&fl_json).unwrap();
        assert!(fls.as_array().unwrap().len() >= 2);

        // 4. verify-backup
        let ver_json = run_verify_backup(&bak_path, None, 1).unwrap();
        let ver_val: serde_json::Value = serde_json::from_str(&ver_json).unwrap();
        assert_eq!(ver_val["valid"], true);
        assert_eq!(ver_val["checksum_verified"], true);

        // 5. restore
        let rest_json = run_restore(&bak_path, &dst_dir, None, false, false, 1, None).unwrap();
        let rest_val: serde_json::Value = serde_json::from_str(&rest_json).unwrap();
        assert_eq!(rest_val["db_name"], "CliDB");
        assert_eq!(rest_val["rows_restored"], 2);
        let restored: serde_json::Value = serde_json::from_str(&run_checkdb(&dst_dir, "CliDB").unwrap()).unwrap();
        assert_eq!(restored["issues"], serde_json::json!([]));
        assert_eq!(restored["is_clean"], true);

        // 6. checkdb on a master data_dir (clean + corrupted detection)
        let chk_dir = temp_dir("chk");
        {
            let mut cat = CatalogManager::open(chk_dir.clone()).unwrap();
            cat.create_table(
                "dbo",
                "Accounts",
                vec![
                    make_col("Id", "INT", false, true),
                    make_col("Name", "NVARCHAR(100)", false, false),
                ],
            )
            .unwrap();
            let sk = cat.storage_key_for("master", "dbo", "Accounts").unwrap();
            cat.storage()
                .insert_row(&sk, b"1|Alice".to_vec())
                .unwrap();
            cat.storage()
                .insert_row(&sk, b"2|Bob".to_vec())
                .unwrap();
            cat.storage().checkpoint().unwrap();
        }
        let chk_json = run_checkdb(&chk_dir, "master").unwrap();
        let chk_val: serde_json::Value = serde_json::from_str(&chk_json).unwrap();
        // Só com avisos o comando termina bem.
        assert_eq!(chk_val["is_clean"], true);
        assert_eq!(chk_val["consistency_errors"], 0);
        // O catálogo tem a PRIMARY KEY, e o índice dela ainda não foi construído: só o servidor faz isso, ao abrir.
        assert_eq!(chk_val["issues"].as_array().unwrap().len(), 1);
        assert_eq!(chk_val["issues"][0]["severity"], "WARNING");
        assert!(chk_val["issues"][0]["message"].as_str().unwrap().contains("próxima abertura do servidor"));
        assert_eq!(chk_val["tables_checked"], 1);
        assert_eq!(chk_val["rows_verified"], 2);
        assert!(chk_val["pages_checked"].as_u64().unwrap() >= 1);

        let _ = std::fs::remove_dir_all(&src_dir);
        let _ = std::fs::remove_dir_all(&bak_dir);
        let _ = std::fs::remove_dir_all(&dst_dir);
        let _ = std::fs::remove_dir_all(&chk_dir);
    }

    /// Chaves e usuários que sobraram num nome são de um banco que não existe mais: o restaurado não pode herdá-los.
    #[test]
    fn restore_offline_nao_herda_chaves_nem_usuarios_que_sobraram_no_nome() {
        let (src, dst) = (temp_dir("sobra_src"), temp_dir("sobra_dst"));
        let bak = src.join("o.bak");
        {
            let mut cat = CatalogManager::open(src.clone()).unwrap();
            cat.create_database("ComChave").unwrap();
            cat.storage().checkpoint().unwrap();
        }
        run_backup(&src, "ComChave", &bak, false, false, None).unwrap();
        {
            let mut cat = CatalogManager::open(dst.clone()).unwrap();
            cat.create_database("existe").unwrap();
            cat.storage().checkpoint().unwrap();
            let keys = cassql_crypto::KeyHierarchy::open(&dst, None).unwrap();
            for db in ["comchave", "existe"] {
                keys.create_certificate(db, "c", "CN=c", b"pub", b"priv", 30).unwrap();
            }
        }
        std::fs::write(dst.join("security.json"), r#"{"databases":{"master":{},"comusuario":{},"existe":{}}}"#).unwrap();
        let files = || -> std::collections::BTreeMap<_, _> {
            std::fs::read_dir(&dst).unwrap().map(|e| e.unwrap().path()).map(|p| (p.clone(), std::fs::read(&p).unwrap_or_default())).collect()
        };
        let restore = |db: Option<&str>, replace| run_restore(&bak, &dst, db.map(String::from), replace, false, 1, None);
        let refused = |db: Option<&str>, named: &str| {
            let before = files();
            let error = format!("{:#}", restore(db, true).expect_err(named));
            assert!(error.contains(named), "{db:?}: {error}");
            assert!(files() == before, "{db:?}: a recusa alterou a pasta");
        };
        // Sem --db, o nome vem do arquivo de backup.
        refused(None, "keystore.json");
        refused(Some(" COMCHAVE "), "keystore.json");
        refused(Some("ComUsuario"), "security.json");

        // Ilegível não quer dizer sem chaves nem usuários.
        for name in ["keystore.json", "security.json"] {
            let whole = std::fs::read(dst.join(name)).unwrap();
            for bad in ["", "{", r#"{"version":1}"#] {
                std::fs::write(dst.join(name), bad).unwrap();
                refused(Some("livre"), name);
                // Por cima de banco existente continua como antes.
                restore(Some("existe"), true).unwrap();
            }
            std::fs::write(dst.join(name), whole).unwrap();
        }
        restore(Some("existe"), true).unwrap();
        restore(Some("livre"), false).unwrap();
        for dir in [src, dst] { let _ = std::fs::remove_dir_all(dir); }
    }

    #[test]
    fn test_service_config_macos_and_windows() {
        let mac_json = run_service_config(
            Path::new("/usr/local/bin/cassql-server"),
            Path::new("/Library/Application Support/casSQL/data"),
            Path::new("/Library/Logs/casSQL"),
            1433,
            Some(ServiceTargetOs::Macos),
            true,
        )
        .unwrap();
        let mac_val: serde_json::Value = serde_json::from_str(&mac_json).unwrap();
        assert_eq!(mac_val["os"], "macos");
        assert!(mac_val["plist"]
            .as_str()
            .unwrap()
            .contains("com.cassql.server"));

        let win_json = run_service_config(
            Path::new(r"C:\Program Files\casSQL\cassql-server.exe"),
            Path::new(r"C:\ProgramData\casSQL\data"),
            Path::new(r"C:\ProgramData\casSQL\logs"),
            1433,
            Some(ServiceTargetOs::Windows),
            false,
        )
        .unwrap();
        let win_val: serde_json::Value = serde_json::from_str(&win_json).unwrap();
        assert_eq!(win_val["service_name"], "casSQL");
        assert!(win_val["sc_create_command"]
            .as_str()
            .unwrap()
            .contains("sc.exe create casSQL"));
    }

    #[test]
    fn test_parse_key_arg_hex_and_utf8() {
        assert_eq!(parse_key_arg("0x01abFF").unwrap(), vec![0x01, 0xAB, 0xFF]);
        assert_eq!(parse_key_arg("my-secret").unwrap(), b"my-secret".to_vec());
        assert!(parse_key_arg("").is_err());
        assert!(parse_key_arg("0x123").is_err());
    }

    #[tokio::test]
    async fn test_tds_query_client_roundtrip_over_duplex() {
        let (mut client, mut server) = duplex(64 * 1024);

        let server_task = tokio::spawn(async move {
            // 1. Receive PreLogin
            let p1 = read_packet_async(&mut server).await.unwrap();
            assert_eq!(p1.ptype, PacketType::PreLogin as u8);
            let pre_resp = prelogin_response();
            write_packet_async(&mut server, PacketType::TabularResult as u8, &pre_resp)
                .await
                .unwrap();

            // 2. Receive Login7
            let p2 = read_packet_async(&mut server).await.unwrap();
            assert_eq!(p2.ptype, PacketType::Login7 as u8);
            let login = parse_login7(&p2.data).unwrap();
            assert_eq!(login.username, "sa");
            assert_eq!(login.password, "Pass@123");
            assert_eq!(login.database, "master");

            let mut login_resp = Vec::new();
            login_resp.extend(encode_envchange_database("master", "master"));
            login_resp.extend(encode_info("Changed database context to 'master'."));
            login_resp.extend(encode_login_ack());
            login_resp.extend(encode_done(0));
            write_packet_async(&mut server, PacketType::TabularResult as u8, &login_resp)
                .await
                .unwrap();

            // 3. Receive SQL Batch
            let p3 = read_packet_async(&mut server).await.unwrap();
            assert_eq!(p3.ptype, PacketType::SqlBatch as u8);
            let sql = parse_sql_batch(&p3.data);
            assert_eq!(sql, "SELECT id, name, balance FROM dbo.Users");

            // 4. Send COLMETADATA + ROW + DONE
            let cols = vec!["id".to_string(), "name".to_string()];
            let mut query_resp = Vec::new();
            query_resp.extend(encode_colmetadata(&cols));
            query_resp.extend(encode_row(&["42".to_string(), "Alice".to_string()]));
            query_resp.extend(encode_done(1));
            write_packet_async(&mut server, PacketType::TabularResult as u8, &query_resp)
                .await
                .unwrap();
        });

        let resp = execute_tds_query_stream(
            &mut client,
            "127.0.0.1",
            "sa",
            "Pass@123",
            "master",
            "SELECT id, name, balance FROM dbo.Users",
        )
        .await
        .unwrap();
        server_task.await.unwrap();

        assert_eq!(resp.result_sets.len(), 1);
        assert_eq!(resp.result_sets[0].columns, vec!["id", "name"]);
        assert_eq!(resp.result_sets[0].rows, vec![vec!["42", "Alice"]]);
        assert_eq!(resp.row_counts, vec![1]);

        let rendered = format_tds_response(&resp).unwrap();
        assert!(rendered.contains("Alice"));
        assert!(rendered.contains("(1 row(s) affected)"));
    }

    #[test]
    fn test_tds_query_erro_sql() {
        let mut tokens = cassql_tds::encode_error(8134, "Divide by zero error encountered.");
        tokens.extend(encode_done(0));
        let resp = parse_tds_token_stream(&tokens).unwrap().response;
        let err = format_tds_response(&resp).unwrap_err().to_string();
        assert!(err.contains("Msg 8134") && err.contains("Divide by zero"));
        for status in [DONE_ERROR, cassql_tds::DONE_SRVERROR] {
            let tokens = cassql_tds::encode_done_with_status(status, 0, 0);
            let resp = parse_tds_token_stream(&tokens).unwrap().response;
            assert!(format_tds_response(&resp).is_err());
        }
    }

    #[tokio::test]
    async fn test_tds_query_login_error_reported_cleanly() {
        let (mut client, mut server) = duplex(16 * 1024);

        let server_task = tokio::spawn(async move {
            let _ = read_packet_async(&mut server).await.unwrap();
            write_packet_async(&mut server, PacketType::TabularResult as u8, &prelogin_response())
                .await
                .unwrap();
            let _ = read_packet_async(&mut server).await.unwrap();
            let mut err_resp = Vec::new();
            err_resp.extend(cassql_tds::encode_error(18456, "Login failed for user 'bad'."));
            err_resp.extend(encode_done(0));
            write_packet_async(&mut server, PacketType::TabularResult as u8, &err_resp)
                .await
                .unwrap();
        });

        let err = execute_tds_query_stream(
            &mut client,
            "127.0.0.1",
            "bad",
            "wrong",
            "master",
            "SELECT 1",
        )
        .await
        .unwrap_err();
        server_task.await.unwrap();
        assert!(err.to_string().contains("18456"));
    }

    #[test]
    fn test_service_config_linux_and_default_os() {
        let parsed = Cli::try_parse_from([
            "cassql-cli",
            "service-config",
            "--binary",
            "/usr/local/bin/cassql",
            "--data-dir",
            "/var/lib/cassql",
            "--log-dir",
            "/var/log/cassql",
            "--port",
            "1433",
            "--os",
            "linux",
        ])
        .unwrap();
        assert!(matches!(
            parsed.command,
            Commands::ServiceConfig {
                port: 1433,
                os: Some(ServiceTargetOs::Linux),
                ..
            }
        ));

        let linux_json = run_service_config(
            Path::new("/usr/local/bin/cassql"),
            Path::new("/var/lib/cassql"),
            Path::new("/var/log/cassql"),
            1433,
            Some(ServiceTargetOs::Linux),
            false,
        )
        .unwrap();
        let val: serde_json::Value = serde_json::from_str(&linux_json).unwrap();
        assert_eq!(val["os"], "linux");
        assert_eq!(val["service_name"], "cassql.service");
        assert_eq!(val["unit_path"], "/etc/systemd/system/cassql.service");
        let unit = val["unit_content"].as_str().unwrap();
        assert!(unit.contains("[Unit]"));
        assert!(unit.contains("[Service]"));
        assert!(unit.contains("[Install]"));
        assert!(unit.contains("User=cassql"));
        assert!(unit.contains("Restart=on-failure"));
        assert!(unit.contains("LimitNOFILE=16384"));
        assert!(unit.contains("EnvironmentFile=-/etc/cassql/cassql.env"));
        assert!(val["install_commands"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v.as_str().unwrap().contains("systemctl enable --now")));
        assert!(val["uninstall_commands"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v.as_str().unwrap().contains("systemctl disable --now")));

        assert_eq!(default_service_target_os("linux"), ServiceTargetOs::Linux);
        assert_eq!(default_service_target_os("macos"), ServiceTargetOs::Macos);
        assert_eq!(
            default_service_target_os("windows"),
            ServiceTargetOs::Windows
        );
    }

    #[test]
    fn test_query_password_resolution_and_env_fallback() {
        // Pure resolution precedence checks
        assert_eq!(
            resolve_password_from(Some("CliPass!1"), Some("EnvPass!2")).unwrap(),
            "CliPass!1"
        );
        assert_eq!(
            resolve_password_from(None, Some("EnvPass!2")).unwrap(),
            "EnvPass!2"
        );
        let err = resolve_password_from(None, None).unwrap_err();
        assert!(err.to_string().contains("CASSQL_PASSWORD"));
        assert!(err.to_string().contains("--password"));
        assert!(resolve_password_from(Some(""), Some("")).is_err());

        // Real CASSQL_PASSWORD environment variable fallback
        let prev = std::env::var_os("CASSQL_PASSWORD");
        std::env::set_var("CASSQL_PASSWORD", "FromEnv#2026");
        let from_env = resolve_password(None).unwrap();
        assert_eq!(from_env, "FromEnv#2026");
        let from_cli = resolve_password(Some("FromCli#2026")).unwrap();
        assert_eq!(from_cli, "FromCli#2026");
        std::env::remove_var("CASSQL_PASSWORD");
        assert!(resolve_password(None).is_err());
        if let Some(orig) = prev {
            std::env::set_var("CASSQL_PASSWORD", orig);
        }
    }

    #[test]
    fn test_query_sql_and_file_loading() {
        let dir = temp_dir("sql_file");
        let script_path = dir.join("script.sql");
        std::fs::write(&script_path, "\u{FEFF}SELECT 1 AS a;\nSELECT 2 AS b;").unwrap();

        let loaded = resolve_sql(None, Some(&script_path)).unwrap();
        assert_eq!(loaded, "SELECT 1 AS a;\nSELECT 2 AS b;");

        let direct = resolve_sql(Some("SELECT 42"), None).unwrap();
        assert_eq!(direct, "SELECT 42");

        // Neither --sql nor --file must fail clearly
        let err_none = resolve_sql(None, None).unwrap_err();
        assert!(err_none.to_string().contains("--sql"));
        assert!(err_none.to_string().contains("--file"));

        // Both --sql and --file must fail clearly
        let err_both = resolve_sql(Some("SELECT 1"), Some(&script_path)).unwrap_err();
        assert!(err_both.to_string().contains("not both"));

        // Non-existent file must fail clearly
        assert!(resolve_sql(None, Some(&dir.join("missing.sql"))).is_err());

        // CLI flag parsing without --password and with --file
        let parsed = Cli::try_parse_from([
            "cassql-cli",
            "query",
            "--file",
            script_path.to_str().unwrap(),
        ])
        .unwrap();
        assert!(matches!(
            parsed.command,
            Commands::Query {
                password: None,
                sql: None,
                file: Some(_),
                tls: false,
                trust_server_cert: false,
                ca_cert: None,
                ..
            }
        ));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn test_query_tls_flag_parsing_config_and_tds8_handshake() {
        let parsed = Cli::try_parse_from([
            "cassql-cli",
            "query",
            "--host",
            "localhost",
            "--port",
            "1433",
            "--sql",
            "SELECT 1",
            "--tls",
            "--trust-server-cert",
            "--ca-cert",
            "/etc/cassql/ca.pem",
        ])
        .unwrap();
        assert!(matches!(
            parsed.command,
            Commands::Query {
                tls: true,
                trust_server_cert: true,
                ca_cert: Some(_),
                ..
            }
        ));

        let cfg = build_tls_client_config(true, None).unwrap();
        assert_eq!(cfg.alpn_protocols, vec![b"tds/8.0".to_vec()]);
        assert!(tls_server_name("localhost").is_ok());
        assert!(tls_server_name("127.0.0.1").is_ok());
        assert!(tls_server_name("[::1]").is_ok());
        assert!(build_tls_client_config(false, Some(Path::new("/nonexistent/ca.pem"))).is_err());

        // Real TDS 8.0 strict TLS roundtrip over duplex when openssl is available
        let dir = temp_dir("tls_roundtrip");
        let ca_cert_path = dir.join("ca.crt");
        let ca_key_path = dir.join("ca.key");
        let csr_path = dir.join("server.csr");
        let ext_path = dir.join("server.ext");
        let cert_path = dir.join("server.crt");
        let key_path = dir.join("server.key");

        let ca_res = std::process::Command::new("openssl")
            .args([
                "req",
                "-x509",
                "-newkey",
                "ec",
                "-pkeyopt",
                "ec_paramgen_curve:prime256v1",
                "-keyout",
                ca_key_path.to_str().unwrap(),
                "-out",
                ca_cert_path.to_str().unwrap(),
                "-days",
                "1",
                "-nodes",
                "-subj",
                "/CN=casSQL-Test-CA",
                "-addext",
                "basicConstraints=critical,CA:TRUE",
                "-addext",
                "keyUsage=critical,keyCertSign,cRLSign",
            ])
            .output();

        let openssl_ok = match ca_res {
            Ok(out) if out.status.success() => {
                std::fs::write(
                    &ext_path,
                    "basicConstraints=critical,CA:FALSE\nkeyUsage=critical,digitalSignature,keyEncipherment\nextendedKeyUsage=serverAuth\nsubjectAltName=DNS:localhost,IP:127.0.0.1\n",
                )
                .unwrap();
                let csr_ok = std::process::Command::new("openssl")
                    .args([
                        "req",
                        "-new",
                        "-newkey",
                        "ec",
                        "-pkeyopt",
                        "ec_paramgen_curve:prime256v1",
                        "-keyout",
                        key_path.to_str().unwrap(),
                        "-out",
                        csr_path.to_str().unwrap(),
                        "-nodes",
                        "-subj",
                        "/CN=localhost",
                    ])
                    .output()
                    .map(|o| o.status.success())
                    .unwrap_or(false);
                csr_ok
                    && std::process::Command::new("openssl")
                        .args([
                            "x509",
                            "-req",
                            "-in",
                            csr_path.to_str().unwrap(),
                            "-CA",
                            ca_cert_path.to_str().unwrap(),
                            "-CAkey",
                            ca_key_path.to_str().unwrap(),
                            "-CAcreateserial",
                            "-out",
                            cert_path.to_str().unwrap(),
                            "-days",
                            "1",
                            "-extfile",
                            ext_path.to_str().unwrap(),
                        ])
                        .output()
                        .map(|o| o.status.success())
                        .unwrap_or(false)
            }
            _ => false,
        };

        if openssl_ok {
            {
                for (trust_cert, ca_path) in [(true, None), (false, Some(ca_cert_path.as_path()))] {
                    let acceptor = cassql_crypto::TlsConfigBuilder::from_files(&cert_path, &key_path)
                        .unwrap()
                        .with_alpn_protocols(vec![TDS8_ALPN.to_vec()])
                        .build_acceptor()
                        .unwrap();
                    let client_cfg = build_tls_client_config(trust_cert, ca_path).unwrap();
                    let connector = TlsConnector::from(client_cfg);
                    let (client_io, server_io) = duplex(64 * 1024);

                    let server_task = tokio::spawn(async move {
                        let mut tls_server = acceptor.accept(server_io).await.unwrap();
                        assert_eq!(tls_server.get_ref().1.alpn_protocol(), Some(TDS8_ALPN));

                        let p1 = read_packet_async(&mut tls_server).await.unwrap();
                        assert_eq!(p1.ptype, PacketType::PreLogin as u8);
                        write_packet_async(
                            &mut tls_server,
                            PacketType::TabularResult as u8,
                            &prelogin_response(),
                        )
                        .await
                        .unwrap();

                        let p2 = read_packet_async(&mut tls_server).await.unwrap();
                        assert_eq!(p2.ptype, PacketType::Login7 as u8);
                        let mut login_resp = Vec::new();
                        login_resp.extend(encode_login_ack());
                        login_resp.extend(encode_done(0));
                        write_packet_async(
                            &mut tls_server,
                            PacketType::TabularResult as u8,
                            &login_resp,
                        )
                        .await
                        .unwrap();

                        let p3 = read_packet_async(&mut tls_server).await.unwrap();
                        assert_eq!(p3.ptype, PacketType::SqlBatch as u8);
                        let mut q_resp = Vec::new();
                        q_resp.extend(encode_colmetadata(&["ok".to_string()]));
                        q_resp.extend(encode_row(&["1".to_string()]));
                        q_resp.extend(encode_done(1));
                        write_packet_async(
                            &mut tls_server,
                            PacketType::TabularResult as u8,
                            &q_resp,
                        )
                        .await
                        .unwrap();
                    });

                    let mut tls_client = connector
                        .connect(tls_server_name("localhost").unwrap(), client_io)
                        .await
                        .unwrap();
                    let resp = execute_tds_query_stream(
                        &mut tls_client,
                        "localhost",
                        "sa",
                        "Pass@123",
                        "master",
                        "SELECT 1 AS ok",
                    )
                    .await
                    .unwrap();
                    server_task.await.unwrap();
                    assert_eq!(resp.result_sets[0].rows, vec![vec!["1"]]);
                }
            }
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}
