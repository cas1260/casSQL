use cassql_core::CasResult;
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::path::{Path, PathBuf};

pub mod clr_host;

/// Executa somente o binário local configurado, com dados do pedido pelos pipes.
pub async fn entra_helper<T: serde::de::DeserializeOwned>(
    executable: &Path, request: &impl Serialize, limit: std::time::Duration,
) -> CasResult<T> {
    use std::process::Stdio;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const MAX_MESSAGE: usize = 128 * 1024;
    struct Message(Vec<u8>);
    impl Drop for Message {
        fn drop(&mut self) { self.0.fill(0); }
    }
    let failure = || cassql_core::CasError::Protocol("Auxiliar Microsoft Entra indisponível ou resposta inválida.".into());
    if !executable.is_absolute() || !executable.is_file() {
        return Err(failure());
    }
    let request = Message(serde_json::to_vec(request).map_err(|_| failure())?);
    if request.0.len() > MAX_MESSAGE {
        return Err(failure());
    }
    let mut command = tokio::process::Command::new(executable);
    command.kill_on_drop(true).env_remove("CASSQL_SA_PASSWORD")
        .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
    let mut child = command.spawn().map_err(|_| failure())?;
    let mut input = child.stdin.take().ok_or_else(failure)?;
    let mut output = child.stdout.take().ok_or_else(failure)?.take((MAX_MESSAGE + 1) as u64);
    let mut response = Message(Vec::new());
    let result = tokio::time::timeout(limit, async {
        let write = async move {
            let written = input.write_all(&request.0).await;
            drop(input);
            written
        };
        tokio::try_join!(write, output.read_to_end(&mut response.0)).map_err(|_| failure())?;
        if response.0.len() > MAX_MESSAGE {
            return Err(failure());
        }
        let status = child.wait().await.map_err(|_| failure())?;
        if !status.success() {
            #[derive(Deserialize)]
            struct Rejection { error: String }
            let reason = serde_json::from_slice::<Rejection>(&response.0).map_err(|_| failure())?;
            let message = match reason.error.as_str() {
                "cancelled" => "Autenticação Microsoft Entra cancelada ou expirada.",
                "interaction_required" => "O Microsoft Entra exige interação. Selecione o método interativo.",
                "unavailable" => "Método Microsoft Entra indisponível neste ambiente.",
                "rejected" => "Autenticação recusada pelo Microsoft Entra.",
                _ => return Err(failure()),
            };
            return Err(cassql_core::CasError::Protocol(message.into()));
        }
        serde_json::from_slice(&response.0).map_err(|_| failure())
    }).await;
    result.map_err(|_| cassql_core::CasError::Protocol("Tempo limite na integração Microsoft Entra.".into()))?
}

/// Resolved default directory paths for a target platform.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DefaultPaths {
    pub data_dir: PathBuf,
    pub log_dir: PathBuf,
    pub config_dir: PathBuf,
}

/// Host platform runtime and path information.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlatformInfo {
    pub os: String,
    pub arch: String,
    pub family: String,
    pub hostname: String,
    pub cpu_count: usize,
    pub default_data_dir: PathBuf,
    pub default_log_dir: PathBuf,
    pub default_config_dir: PathBuf,
}

impl PlatformInfo {
    /// Collects live platform information for the current machine.
    pub fn current() -> Self {
        let paths = default_paths_current();
        Self {
            os: std::env::consts::OS.to_string(),
            arch: std::env::consts::ARCH.to_string(),
            family: std::env::consts::FAMILY.to_string(),
            hostname: detect_hostname(),
            cpu_count: std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(1),
            default_data_dir: paths.data_dir,
            default_log_dir: paths.log_dir,
            default_config_dir: paths.config_dir,
        }
    }

    /// Computes canonical default data/log/config paths for a given OS name
    /// (`"macos"`, `"windows"`, or unix fallback). Useful both at runtime and for
    /// cross-platform configuration generation.
    pub fn default_paths_for_os(
        target_os: &str,
        home_dir: Option<&Path>,
        system_wide: bool,
    ) -> DefaultPaths {
        match target_os {
            "macos" => {
                if !system_wide {
                    if let Some(home) = home_dir {
                        let base = home.join("Library").join("Application Support").join("casSQL");
                        return DefaultPaths {
                            data_dir: base.join("data"),
                            log_dir: home.join("Library").join("Logs").join("casSQL"),
                            config_dir: base.join("config"),
                        };
                    }
                }
                let base = PathBuf::from("/Library/Application Support/casSQL");
                DefaultPaths {
                    data_dir: base.join("data"),
                    log_dir: PathBuf::from("/Library/Logs/casSQL"),
                    config_dir: base.join("config"),
                }
            }
            "windows" => {
                let base = PathBuf::from(r"C:\ProgramData\casSQL");
                DefaultPaths {
                    data_dir: base.join("data"),
                    log_dir: base.join("logs"),
                    config_dir: base.join("config"),
                }
            }
            _ => {
                if !system_wide {
                    if let Some(home) = home_dir {
                        let base = home.join(".local").join("share").join("cassql");
                        return DefaultPaths {
                            data_dir: base.join("data"),
                            log_dir: base.join("logs"),
                            config_dir: home.join(".config").join("cassql"),
                        };
                    }
                }
                DefaultPaths {
                    data_dir: PathBuf::from("/var/lib/cassql"),
                    log_dir: PathBuf::from("/var/log/cassql"),
                    config_dir: PathBuf::from("/etc/cassql"),
                }
            }
        }
    }
}

fn default_paths_current() -> DefaultPaths {
    #[cfg(target_os = "macos")]
    {
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let is_root = std::env::var("USER").map(|u| u == "root").unwrap_or(false);
        PlatformInfo::default_paths_for_os("macos", home.as_deref(), is_root)
    }
    #[cfg(target_os = "windows")]
    {
        let base = std::env::var_os("PROGRAMDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"))
            .join("casSQL");
        DefaultPaths {
            data_dir: base.join("data"),
            log_dir: base.join("logs"),
            config_dir: base.join("config"),
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let is_root = std::env::var("USER").map(|u| u == "root").unwrap_or(false);
        PlatformInfo::default_paths_for_os(std::env::consts::OS, home.as_deref(), is_root)
    }
}

fn detect_hostname() -> String {
    #[cfg(target_os = "windows")]
    {
        if let Ok(name) = std::env::var("COMPUTERNAME") {
            let trimmed = name.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        if let Ok(name) = std::env::var("HOSTNAME") {
            let trimmed = name.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
    }

    if let Ok(output) = std::process::Command::new("hostname").output() {
        if output.status.success() {
            let s = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if !s.is_empty() {
                return s;
            }
        }
    }

    "localhost".to_string()
}

/// Durably flushes file data and metadata to persistent storage on all platforms.
pub fn durable_sync(file: &File) -> std::io::Result<()> {
    file.sync_all()
}

/// Durably syncs a directory entry on Unix; no-op on non-Unix platforms.
pub fn durable_sync_dir(dir: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        let f = File::open(dir)?;
        f.sync_all()
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
        Ok(())
    }
}

/// Generates a native macOS `launchd` property list (`.plist`) XML document for running casSQL.
pub fn generate_launchd_plist(
    binary_path: &Path,
    data_dir: &Path,
    log_dir: &Path,
    port: u16,
) -> String {
    let bin = xml_escape(&binary_path.to_string_lossy());
    let data = xml_escape(&data_dir.to_string_lossy());
    let stdout_log = xml_escape(&log_dir.join("cassql.out.log").to_string_lossy());
    let stderr_log = xml_escape(&log_dir.join("cassql.err.log").to_string_lossy());

    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>com.cassql.server</string>
    <key>ProgramArguments</key>
    <array>
        <string>{bin}</string>
        <string>--data-dir</string>
        <string>{data}</string>
        <string>--port</string>
        <string>{port}</string>
    </array>
    <key>WorkingDirectory</key>
    <string>{data}</string>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <dict>
        <key>SuccessfulExit</key>
        <false/>
    </dict>
    <key>StandardOutPath</key>
    <string>{stdout_log}</string>
    <key>StandardErrorPath</key>
    <string>{stderr_log}</string>
    <key>SoftResourceLimits</key>
    <dict>
        <key>NumberOfFiles</key>
        <integer>16384</integer>
    </dict>
</dict>
</plist>
"#,
        bin = bin,
        data = data,
        port = port,
        stdout_log = stdout_log,
        stderr_log = stderr_log
    )
}

/// Structured macOS `launchd` installation/uninstallation helper plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaunchdInstallPlan {
    pub label: String,
    pub plist_path: PathBuf,
    pub plist_content: String,
    pub install_commands: Vec<String>,
    pub uninstall_commands: Vec<String>,
}

impl LaunchdInstallPlan {
    /// Writes the generated `.plist` to `destination` (creating parent directories if needed).
    pub fn write_to(&self, destination: &Path) -> CasResult<()> {
        if let Some(parent) = destination.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(destination, self.plist_content.as_bytes())?;
        Ok(())
    }
}

/// Builds a macOS `launchd` install/uninstall plan (LaunchAgent for user or LaunchDaemon for system).
pub fn launchd_install_helper(
    binary_path: &Path,
    data_dir: &Path,
    log_dir: &Path,
    port: u16,
    system_daemon: bool,
) -> LaunchdInstallPlan {
    let label = "com.cassql.server".to_string();
    let plist_path = if system_daemon {
        PathBuf::from("/Library/LaunchDaemons/com.cassql.server.plist")
    } else {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("~"));
        home.join("Library")
            .join("LaunchAgents")
            .join("com.cassql.server.plist")
    };
    let plist_content = generate_launchd_plist(binary_path, data_dir, log_dir, port);
    let plist_str = plist_path.to_string_lossy().to_string();

    let (install_commands, uninstall_commands) = if system_daemon {
        (
            vec![
                format!("sudo mkdir -p \"{}\"", data_dir.to_string_lossy()),
                format!("sudo mkdir -p \"{}\"", log_dir.to_string_lossy()),
                format!("sudo launchctl bootstrap system \"{}\"", plist_str),
                format!("sudo launchctl enable system/{}", label),
            ],
            vec![
                format!("sudo launchctl bootout system/{}", label),
                format!("sudo rm -f \"{}\"", plist_str),
            ],
        )
    } else {
        (
            vec![
                format!("mkdir -p \"{}\"", data_dir.to_string_lossy()),
                format!("mkdir -p \"{}\"", log_dir.to_string_lossy()),
                format!("launchctl bootstrap gui/$(id -u) \"{}\"", plist_str),
                format!("launchctl enable gui/$(id -u)/{}", label),
            ],
            vec![
                format!("launchctl bootout gui/$(id -u)/{}", label),
                format!("rm -f \"{}\"", plist_str),
            ],
        )
    };

    LaunchdInstallPlan {
        label,
        plist_path,
        plist_content,
        install_commands,
        uninstall_commands,
    }
}

/// Native Linux `systemd` service specification (`.service` unit + `systemctl` commands).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SystemdServiceSpec {
    pub service_name: String,
    pub unit_path: PathBuf,
    pub unit_content: String,
    pub install_commands: Vec<String>,
    pub uninstall_commands: Vec<String>,
}

impl SystemdServiceSpec {
    /// Writes the generated `.service` unit file to `destination` (creating parent directories if needed).
    pub fn write_to(&self, destination: &Path) -> CasResult<()> {
        if let Some(parent) = destination.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(destination, self.unit_content.as_bytes())?;
        Ok(())
    }
}

/// Generates a native Linux `systemd` unit file and `systemctl` install/uninstall commands for casSQL.
pub fn generate_systemd_unit(
    binary_path: &Path,
    data_dir: &Path,
    log_dir: &Path,
    port: u16,
) -> SystemdServiceSpec {
    generate_systemd_unit_in(binary_path, data_dir, log_dir, port, None)
}

pub fn generate_systemd_unit_in(
    binary_path: &Path,
    data_dir: &Path,
    log_dir: &Path,
    port: u16,
    output_dir: Option<&Path>,
) -> SystemdServiceSpec {
    let service_name = "cassql.service".to_string();
    let unit_path = PathBuf::from("/etc/systemd/system/cassql.service");
    let bin_raw = binary_path.to_string_lossy();
    let data_raw = data_dir.to_string_lossy();
    let log_raw = log_dir.to_string_lossy();

    let bin_arg = systemd_escape_arg(&bin_raw);
    let data_arg = systemd_escape_arg(&data_raw);
    let log_arg = systemd_escape_arg(&log_raw);

    let unit_content = format!(
        r#"[Unit]
Description=casSQL Database Engine
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
User=cassql
Group=cassql
WorkingDirectory={working_dir}
EnvironmentFile=-/etc/cassql/cassql.env
ExecStart={bin} --data-dir {data} --log-dir {log} --port {port}
Restart=on-failure
RestartSec=5
LimitNOFILE=16384
TimeoutStopSec=30
KillSignal=SIGTERM
NoNewPrivileges=true
OOMPolicy=continue

[Install]
WantedBy=multi-user.target
"#,
        working_dir = data_raw,
        bin = bin_arg,
        data = data_arg,
        log = log_arg,
        port = port,
    );

    let unit_path_str = unit_path.to_string_lossy().to_string();
    let mut install_commands = vec![
        "sudo id -u cassql >/dev/null 2>&1 || sudo useradd --system --no-create-home --shell /usr/sbin/nologin cassql".to_string(),
        format!("sudo mkdir -p \"{}\" \"{}\" /etc/cassql", data_raw, log_raw),
        format!("sudo chown -R cassql:cassql \"{}\" \"{}\"", data_raw, log_raw),
    ];
    if let Some(dir) = output_dir {
        for (source, dest, mode) in [
            (dir.join("cassql.env"), Path::new("/etc/cassql/cassql.env"), "0600"),
            (dir.join(&service_name), unit_path.as_path(), "0644"),
        ] {
            if source != dest {
                let quoted = source.to_string_lossy().replace('\'', "'\\''");
                install_commands.push(format!(
                    "sudo install -m {mode} -- '{quoted}' \"{}\"",
                    dest.display()
                ));
            }
        }
    } else {
        install_commands.push(format!("sudo install -m 0644 {} \"{}\"", service_name, unit_path_str));
    }
    install_commands.extend([
        "sudo systemctl daemon-reload".to_string(),
        format!("sudo systemctl enable --now {}", service_name),
    ]);
    let uninstall_commands = vec![
        format!("sudo systemctl disable --now {}", service_name),
        format!("sudo rm -f \"{}\"", unit_path_str),
        "sudo systemctl daemon-reload".to_string(),
    ];

    SystemdServiceSpec {
        service_name,
        unit_path,
        unit_content,
        install_commands,
        uninstall_commands,
    }
}

/// Windows Service installation specification (`sc.exe` + WinSW/NSSM XML + JSON).
///
/// `cassql.exe` implements the Windows Service Control Manager (SCM) protocol natively, so the
/// `sc_*` commands work without a wrapper. `xml_config` stays available for WinSW/NSSM setups.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowsServiceSpec {
    pub service_name: String,
    pub display_name: String,
    pub description: String,
    pub binary_path: String,
    pub data_dir: String,
    pub log_dir: String,
    pub port: u16,
    pub start_type: String,
    pub sc_create_command: String,
    pub sc_description_command: String,
    pub sc_failure_command: String,
    pub sc_start_command: String,
    pub sc_stop_command: String,
    pub sc_delete_command: String,
    pub xml_config: String,
    pub json_config: String,
    #[serde(default)]
    pub notes: String,
}

/// Generates Windows Service registration commands (`sc.exe create`) and WinSW/NSSM XML/JSON specs.
pub fn generate_windows_service_spec(
    binary_path: &Path,
    data_dir: &Path,
    log_dir: &Path,
    port: u16,
) -> WindowsServiceSpec {
    let service_name = "casSQL".to_string();
    let display_name = "casSQL Database Engine".to_string();
    let description =
        "casSQL SQL Server-compatible relational database engine service".to_string();
    let start_type = "auto".to_string();
    let notes = "cassql.exe is a native Windows service (it implements the Service Control Manager protocol): the sc.exe commands work without a wrapper. xml_config remains available for WinSW/NSSM setups that want wrapper-managed logs or environment variables such as CASSQL_SA_PASSWORD.".to_string();

    let bin_str = binary_path.to_string_lossy().to_string();
    let data_str = data_dir.to_string_lossy().to_string();
    let log_str = log_dir.to_string_lossy().to_string();

    let bin_path_arg = format!(
        "\\\"{}\\\" --data-dir \\\"{}\\\" --log-dir \\\"{}\\\" --port {}",
        bin_str, data_str, log_str, port
    );
    let sc_create_command = format!(
        "sc.exe create {} binPath= \"{}\" start= {} DisplayName= \"{}\"",
        service_name, bin_path_arg, start_type, display_name
    );
    let sc_description_command = format!(
        "sc.exe description {} \"{}\"",
        service_name, description
    );
    let sc_failure_command = format!(
        "sc.exe failure {} reset= 86400 actions= restart/5000/restart/10000/restart/30000",
        service_name
    );
    let sc_start_command = format!("sc.exe start {}", service_name);
    let sc_stop_command = format!("sc.exe stop {}", service_name);
    let sc_delete_command = format!("sc.exe delete {}", service_name);

    let xml_config = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!-- Optional WinSW/NSSM wrapper configuration. cassql.exe is also a native Windows service: sc.exe create/start work without a wrapper. -->
<service>
    <id>{id}</id>
    <name>{name}</name>
    <description>{desc}</description>
    <executable>{bin}</executable>
    <arguments>--data-dir "{data}" --log-dir "{log}" --port {port}</arguments>
    <startmode>Automatic</startmode>
    <logpath>{log}</logpath>
    <onfailure action="restart" delay="5 sec"/>
    <onfailure action="restart" delay="10 sec"/>
</service>
"#,
        id = xml_escape(&service_name),
        name = xml_escape(&display_name),
        desc = xml_escape(&description),
        bin = xml_escape(&bin_str),
        data = xml_escape(&data_str),
        log = xml_escape(&log_str),
        port = port,
    );

    let json_obj = serde_json::json!({
        "service_name": service_name,
        "display_name": display_name,
        "description": description,
        "binary_path": bin_str,
        "arguments": ["--data-dir", data_str, "--log-dir", log_str, "--port", port.to_string()],
        "start_type": start_type,
        "port": port,
        "recovery": {
            "reset_period_secs": 86400,
            "actions": ["restart/5000", "restart/10000", "restart/30000"]
        },
        "notes": notes
    });
    let json_config = serde_json::to_string_pretty(&json_obj).unwrap_or_default();

    WindowsServiceSpec {
        service_name,
        display_name,
        description,
        binary_path: bin_str,
        data_dir: data_str,
        log_dir: log_str,
        port,
        start_type,
        sc_create_command,
        sc_description_command,
        sc_failure_command,
        sc_start_command,
        sc_stop_command,
        sc_delete_command,
        xml_config,
        json_config,
        notes,
    }
}

/// Signal received by `wait_for_shutdown_signal`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShutdownSignal {
    CtrlC,
    Terminate,
}

/// Waits asynchronously for a graceful shutdown signal (`Ctrl+C` on all platforms, plus `SIGTERM` on Unix).
pub async fn wait_for_shutdown_signal() -> std::io::Result<ShutdownSignal> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut sigterm = signal(SignalKind::terminate())?;
        tokio::select! {
            res = tokio::signal::ctrl_c() => {
                res?;
                Ok(ShutdownSignal::CtrlC)
            }
            _ = sigterm.recv() => {
                Ok(ShutdownSignal::Terminate)
            }
        }
    }
    #[cfg(not(unix))]
    {
        tokio::select! {
            res = tokio::signal::ctrl_c() => {
                res?;
                Ok(ShutdownSignal::CtrlC)
            }
            _ = service_stop_requested() => {
                Ok(ShutdownSignal::Terminate)
            }
        }
    }
}

#[cfg(not(unix))]
async fn service_stop_requested() {
    #[cfg(windows)]
    winsvc::STOP.notified().await;
    #[cfg(not(windows))]
    std::future::pending::<()>().await;
}

/// Tells the Windows SCM the service is up (`SERVICE_RUNNING`). No-op outside a Windows service.
pub fn notify_service_ready() {
    #[cfg(windows)]
    winsvc::report(windows_sys::Win32::System::Services::SERVICE_RUNNING, 0);
}

#[cfg(windows)]
pub use winsvc::run_as_service as run_as_windows_service;

/// Native Windows Service Control Manager (SCM) protocol: lets `sc.exe start` run `cassql.exe` directly.
#[cfg(windows)]
mod winsvc {
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicPtr, Ordering};
    use std::sync::OnceLock;
    use windows_sys::Win32::Foundation::{
        ERROR_CALL_NOT_IMPLEMENTED, ERROR_FAILED_SERVICE_CONTROLLER_CONNECT,
        ERROR_SERVICE_SPECIFIC_ERROR, NO_ERROR,
    };
    use windows_sys::Win32::System::Services::{
        RegisterServiceCtrlHandlerExW, SetServiceStatus, StartServiceCtrlDispatcherW,
        SERVICE_ACCEPT_SHUTDOWN, SERVICE_ACCEPT_STOP, SERVICE_CONTROL_INTERROGATE,
        SERVICE_CONTROL_SHUTDOWN, SERVICE_CONTROL_STOP, SERVICE_RUNNING, SERVICE_START_PENDING,
        SERVICE_STATUS, SERVICE_STOPPED, SERVICE_STOP_PENDING, SERVICE_TABLE_ENTRYW,
        SERVICE_WIN32_OWN_PROCESS,
    };

    pub(crate) static STOP: tokio::sync::Notify = tokio::sync::Notify::const_new();
    static HANDLE: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
    static BODY: OnceLock<fn() -> u32> = OnceLock::new();

    pub(crate) fn report(state: u32, exit_code: u32) {
        let handle = HANDLE.load(Ordering::SeqCst);
        if handle.is_null() {
            return;
        }
        let pending = state == SERVICE_START_PENDING || state == SERVICE_STOP_PENDING;
        let status = SERVICE_STATUS {
            dwServiceType: SERVICE_WIN32_OWN_PROCESS,
            dwCurrentState: state,
            dwControlsAccepted: if state == SERVICE_RUNNING {
                SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN
            } else {
                0
            },
            dwWin32ExitCode: if exit_code == 0 { NO_ERROR } else { ERROR_SERVICE_SPECIFIC_ERROR },
            dwServiceSpecificExitCode: exit_code,
            dwCheckPoint: pending as u32,
            // ponytail: dica fixa de 60 s; se o recovery do WAL passar disso, incrementar dwCheckPoint durante a abertura.
            dwWaitHint: if pending { 60_000 } else { 0 },
        };
        // SAFETY: `handle` veio de RegisterServiceCtrlHandlerExW e `status` vive ate o fim da chamada.
        unsafe { SetServiceStatus(handle, &status) };
    }

    unsafe extern "system" fn handler(control: u32, _: u32, _: *mut c_void, _: *mut c_void) -> u32 {
        match control {
            SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN => {
                report(SERVICE_STOP_PENDING, 0);
                STOP.notify_one();
                NO_ERROR
            }
            SERVICE_CONTROL_INTERROGATE => NO_ERROR,
            _ => ERROR_CALL_NOT_IMPLEMENTED,
        }
    }

    unsafe extern "system" fn service_main(argc: u32, argv: *mut *mut u16) {
        let empty = [0u16];
        // argv[0] e o nome do servico, fornecido pelo SCM.
        let name = if argc > 0 && !argv.is_null() { *argv as *const u16 } else { empty.as_ptr() };
        let handle = RegisterServiceCtrlHandlerExW(name, Some(handler), std::ptr::null());
        if handle.is_null() {
            return;
        }
        HANDLE.store(handle, Ordering::SeqCst);
        report(SERVICE_START_PENDING, 0);
        let code = BODY.get().map_or(1, |body| std::panic::catch_unwind(body).unwrap_or(1));
        report(SERVICE_STOPPED, code);
    }

    /// Runs `body` under the SCM and returns `Ok(true)` once the service stopped. Returns `Ok(false)`
    /// right away when the process was not started by the SCM (console, WinSW/NSSM): the caller
    /// then runs normally. `body` returns the service exit code (0 = success).
    pub fn run_as_service(body: fn() -> u32) -> std::io::Result<bool> {
        let _ = BODY.set(body);
        let mut name = [0u16];
        let table = [
            SERVICE_TABLE_ENTRYW { lpServiceName: name.as_mut_ptr(), lpServiceProc: Some(service_main) },
            SERVICE_TABLE_ENTRYW { lpServiceName: std::ptr::null_mut(), lpServiceProc: None },
        ];
        // SAFETY: `table` termina com entrada nula e vive ate o retorno do dispatcher.
        if unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) } != 0 {
            return Ok(true);
        }
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(ERROR_FAILED_SERVICE_CONTROLLER_CONNECT as i32) {
            Ok(false)
        } else {
            Err(err)
        }
    }
}

fn systemd_escape_arg(input: &str) -> String {
    if input.chars().any(|c| c.is_whitespace() || c == '"' || c == '\\') {
        let mut out = String::with_capacity(input.len() + 2);
        out.push('"');
        for ch in input.chars() {
            match ch {
                '\\' | '"' => {
                    out.push('\\');
                    out.push(ch);
                }
                _ => out.push(ch),
            }
        }
        out.push('"');
        out
    } else {
        input.to_string()
    }
}

fn xml_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn test_platform_info_current_and_os_paths() {
        let info = PlatformInfo::current();
        assert!(!info.os.is_empty());
        assert!(!info.arch.is_empty());
        assert!(!info.hostname.is_empty());
        assert!(info.cpu_count >= 1);
        assert!(!info.default_data_dir.as_os_str().is_empty());
        assert!(!info.default_log_dir.as_os_str().is_empty());
        assert!(!info.default_config_dir.as_os_str().is_empty());

        let mac_sys = PlatformInfo::default_paths_for_os("macos", None, true);
        assert_eq!(
            mac_sys.data_dir,
            PathBuf::from("/Library/Application Support/casSQL/data")
        );

        let mac_user =
            PlatformInfo::default_paths_for_os("macos", Some(Path::new("/Users/alice")), false);
        assert_eq!(
            mac_user.data_dir,
            PathBuf::from("/Users/alice/Library/Application Support/casSQL/data")
        );
        assert_eq!(
            mac_user.log_dir,
            PathBuf::from("/Users/alice/Library/Logs/casSQL")
        );

        let win = PlatformInfo::default_paths_for_os("windows", None, true);
        assert!(win.data_dir.to_string_lossy().contains("ProgramData"));
        assert!(win.data_dir.to_string_lossy().contains("casSQL"));
    }

    #[test]
    fn test_durable_sync_and_dir_sync() {
        let dir = std::env::temp_dir().join(format!(
            "cassql_platform_sync_{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let file_path = dir.join("test.dat");
        {
            let mut f = File::create(&file_path).unwrap();
            f.write_all(b"cassql-durable-payload").unwrap();
            durable_sync(&f).unwrap();
        }
        durable_sync_dir(&dir).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_generate_launchd_plist_and_install_helper() {
        let plist = generate_launchd_plist(
            Path::new("/usr/local/bin/cassql-server"),
            Path::new("/Library/Application Support/casSQL/data"),
            Path::new("/Library/Logs/casSQL"),
            1433,
        );
        assert!(plist.starts_with("<?xml version=\"1.0\" encoding=\"UTF-8\"?>"));
        assert!(plist.contains("<string>com.cassql.server</string>"));
        assert!(plist.contains("<string>/usr/local/bin/cassql-server</string>"));
        assert!(plist.contains("<string>1433</string>"));
        assert!(plist.contains("cassql.out.log"));
        assert!(plist.contains("cassql.err.log"));

        let plan = launchd_install_helper(
            Path::new("/usr/local/bin/cassql-server"),
            Path::new("/Library/Application Support/casSQL/data"),
            Path::new("/Library/Logs/casSQL"),
            1433,
            true,
        );
        assert_eq!(plan.label, "com.cassql.server");
        assert!(plan
            .plist_path
            .to_string_lossy()
            .contains("/Library/LaunchDaemons/com.cassql.server.plist"));
        assert!(plan
            .install_commands
            .iter()
            .any(|c| c.contains("launchctl bootstrap system")));
        assert!(plan
            .uninstall_commands
            .iter()
            .any(|c| c.contains("launchctl bootout system")));
    }

    #[test]
    fn test_generate_windows_service_spec() {
        let spec = generate_windows_service_spec(
            Path::new(r"C:\Program Files\casSQL\cassql-server.exe"),
            Path::new(r"C:\ProgramData\casSQL\data"),
            Path::new(r"C:\ProgramData\casSQL\logs"),
            1433,
        );
        assert_eq!(spec.service_name, "casSQL");
        assert_eq!(spec.port, 1433);
        assert!(spec.sc_create_command.starts_with("sc.exe create casSQL"));
        assert!(spec.sc_create_command.contains("--port 1433"));
        assert!(spec.sc_delete_command.contains("sc.exe delete casSQL"));
        assert!(spec.xml_config.contains("<id>casSQL</id>"));
        assert!(spec.xml_config.contains("<startmode>Automatic</startmode>"));
        assert!(spec.notes.contains("native Windows service"));
        assert!(spec.notes.contains("WinSW"));

        let parsed: serde_json::Value = serde_json::from_str(&spec.json_config).unwrap();
        assert_eq!(parsed["service_name"], "casSQL");
        assert_eq!(parsed["port"], 1433);
        assert!(parsed["notes"].as_str().unwrap().contains("sc.exe"));
    }

    // Fora do SCM (console, cargo test) o dispatcher recusa a conexao e o servidor segue em modo console.
    #[cfg(windows)]
    #[test]
    fn test_run_as_windows_service_falls_back_outside_scm() {
        assert!(!run_as_windows_service(|| 0).unwrap());
        notify_service_ready();
    }

    #[test]
    fn test_generate_systemd_unit_and_write_to() {
        let spec = generate_systemd_unit(
            Path::new("/usr/local/bin/cassql"),
            Path::new("/var/lib/cassql"),
            Path::new("/var/log/cassql"),
            1433,
        );
        assert_eq!(spec.service_name, "cassql.service");
        assert_eq!(
            spec.unit_path,
            PathBuf::from("/etc/systemd/system/cassql.service")
        );
        assert!(spec.unit_content.contains("[Unit]"));
        assert!(spec.unit_content.contains("[Service]"));
        assert!(spec.unit_content.contains("[Install]"));
        assert!(spec.unit_content.contains("User=cassql"));
        assert!(spec.unit_content.contains("Restart=on-failure"));
        assert!(spec.unit_content.contains("LimitNOFILE=16384"));
        assert!(spec
            .unit_content
            .contains("EnvironmentFile=-/etc/cassql/cassql.env"));
        assert!(spec
            .unit_content
            .contains("ExecStart=/usr/local/bin/cassql --data-dir /var/lib/cassql --log-dir /var/log/cassql --port 1433"));
        assert!(spec
            .install_commands
            .iter()
            .any(|c| c.contains("systemctl daemon-reload")));
        assert!(spec
            .install_commands
            .iter()
            .any(|c| c.contains("systemctl enable --now cassql.service")));
        assert!(spec
            .uninstall_commands
            .iter()
            .any(|c| c.contains("systemctl disable --now cassql.service")));

        // Verify quoting for paths containing spaces
        let spaced = generate_systemd_unit(
            Path::new("/opt/cas SQL/cassql"),
            Path::new("/var/lib/cas SQL/data"),
            Path::new("/var/log/cas SQL"),
            1434,
        );
        assert!(spaced
            .unit_content
            .contains("ExecStart=\"/opt/cas SQL/cassql\" --data-dir \"/var/lib/cas SQL/data\" --log-dir \"/var/log/cas SQL\" --port 1434"));

        // Verify write_to and JSON serialization
        let serialized = serde_json::to_string(&spec).unwrap();
        let roundtrip: SystemdServiceSpec = serde_json::from_str(&serialized).unwrap();
        assert_eq!(roundtrip, spec);

        let out_dir = std::env::temp_dir().join(format!(
            "cassql_platform_systemd_{}",
            std::process::id()
        ));
        let dest = out_dir.join("cassql.service");
        spec.write_to(&dest).unwrap();
        let written = std::fs::read_to_string(&dest).unwrap();
        assert_eq!(written, spec.unit_content);
        let _ = std::fs::remove_dir_all(&out_dir);
    }

    #[test]
    fn test_launchd_user_agent_xml_escaping_and_write_to() {
        let plan = launchd_install_helper(
            Path::new("/opt/casSQL/bin/cassql-server"),
            Path::new("/Users/a&b/Library/Application Support/casSQL/data"),
            Path::new("/Users/a&b/Library/Logs/casSQL"),
            1434,
            false,
        );
        assert!(plan.plist_content.contains("a&amp;b"));
        assert!(plan
            .install_commands
            .iter()
            .any(|c| c.contains("launchctl bootstrap gui/$(id -u)")));

        let out_dir = std::env::temp_dir().join(format!(
            "cassql_platform_plist_{}",
            std::process::id()
        ));
        let dest = out_dir.join("com.cassql.server.plist");
        plan.write_to(&dest).unwrap();
        let written = std::fs::read_to_string(&dest).unwrap();
        assert_eq!(written, plan.plist_content);
        let _ = std::fs::remove_dir_all(&out_dir);
    }
}
