use super::{ClrConfig, Frame, POLL, Paths, failure, lock, protocol};
use cassql_core::{CasError, CasResult};
use std::io::{self, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, mpsc};

#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows::Child;
#[cfg(not(windows))]
use std::process::Child;
#[cfg(target_os = "macos")]
mod macos;

#[cfg(not(windows))]
fn wait_for_exit(child: &mut Child) -> io::Result<Option<std::process::ExitStatus>> {
    use std::time::{Duration, Instant};

    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        let status = child.try_wait()?;
        let remaining = deadline.saturating_duration_since(Instant::now());
        if status.is_some() || remaining.is_zero() { return Ok(status); }
        std::thread::sleep(POLL.min(remaining));
    }
}

#[derive(Default)]
pub(super) struct Process {
    state: Mutex<ProcessState>,
    #[cfg(target_os = "macos")]
    changed: std::sync::Condvar,
}
#[derive(Default)]
struct ProcessState {
    child: Option<Child>,
    stopped: bool,
    #[cfg(target_os = "macos")]
    idle: bool,
    #[cfg(target_os = "macos")]
    violation: Option<(i32, String)>,
}

impl Process {
    pub fn stop(&self) {
        let mut state = lock(&self.state);
        state.stopped = true;
        if let Some(mut child) = state.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        #[cfg(target_os = "macos")]
        self.changed.notify_one();
    }

    pub fn running(&self) -> bool {
        let mut state = lock(&self.state);
        !state.stopped && state.child.as_mut().is_some_and(|child| matches!(child.try_wait(), Ok(None)))
    }

    fn exited(&self) -> CasError {
        let mut state = lock(&self.state);
        #[cfg(target_os = "macos")]
        if let Some((number, message)) = &state.violation {
            return CasError::Sql { number: *number, message: message.clone() };
        }
        #[cfg(windows)]
        let status = state.child.as_mut().and_then(|child| child.wait_for_exit().ok().flatten());
        #[cfg(windows)]
        if status.and_then(|status| status.code()).is_some_and(|code| matches!(code as u32, 0xc0000017 | 0xc000012d | 0xc000009a)) {
            return CasError::Sql { number: 6532, message: "O auxiliar CLR excedeu o limite de memória.".into() };
        }
        #[cfg(not(windows))]
        let status = state.child.as_mut().and_then(|child| wait_for_exit(child).ok().flatten());
        failure(match status {
            Some(status) => format!("O processo auxiliar CLR terminou ({status})."),
            None => "O processo auxiliar CLR foi encerrado ou fechou o pipe.".into(),
        })
    }
}

type FrameResult = io::Result<(Frame, Vec<u8>)>;
type WriteRequest = (Frame, Vec<u8>);
pub(super) struct Worker {
    pub process: Arc<Process>,
    pub bundle: Vec<Vec<u8>>,
    read: mpsc::Receiver<FrameResult>,
    write: mpsc::SyncSender<WriteRequest>,
    written: mpsc::Receiver<io::Result<()>>,
    #[cfg(windows)]
    pub probe: Option<std::net::TcpListener>,
}

impl Worker {
    pub fn start(process: Arc<Process>, config: &ClrConfig, paths: &Paths) -> CasResult<Self> {
        let dotnet = find_dotnet(config)?;
        let helper = std::env::current_exe()?.parent().ok_or_else(protocol)?.join("clr").join("cassql-clr.dll")
            .canonicalize().map_err(|error| failure(format!("Auxiliar CLR não instalado na pasta clr: {error}")))?;
        let data = paths.data.canonicalize().map_err(|error| failure(format!("Pasta de dados indisponível para prova do CLR: {error}")))?;
        let logs = paths.logs.canonicalize().map_err(|error| failure(format!("Pasta de logs indisponível para prova do CLR: {error}")))?;
        for root in [&data, &logs] {
            if [&dotnet, &helper].iter().any(|path| path.parent().is_none_or(|parent| root.starts_with(parent) || parent.starts_with(root))) {
                return Err(failure("As pastas do CLR e do .NET devem ser separadas de dados e logs."));
            }
        }
        let memory = u64::from(config.memory_mib) * 1024 * 1024;
        let heap = format!("{:x}", u64::from(config.heap_mib) * 1024 * 1024);
        if lock(&process.state).stopped { return Err(failure("Auxiliar CLR invalidado.")); }
        let (mut child, input, output, probe) = spawn(&dotnet, &helper, &data, &logs, memory, &heap)
            .map_err(|error| failure(format!("Não foi possível iniciar o CLR isolado: {error}")))?;
        let mut guard = lock(&process.state);
        if guard.stopped {
            let _ = child.kill();
            let _ = child.wait();
            return Err(failure("Auxiliar CLR invalidado."));
        }
        guard.child = Some(child);
        drop(guard);
        #[cfg(target_os = "macos")]
        process.start_monitor(memory)?;
        let (read_tx, read) = mpsc::sync_channel(0);
        let (write, write_rx) = mpsc::sync_channel::<WriteRequest>(0);
        let (written_tx, written) = mpsc::sync_channel(0);
        std::thread::Builder::new().name("cassql-clr-read".into()).spawn(move || {
            let mut output = BufReader::new(output);
            loop {
                let frame = Frame::read(&mut output);
                let fail = frame.is_err();
                if read_tx.send(frame).is_err() || fail { break; }
            }
        })?;
        std::thread::Builder::new().name("cassql-clr-write".into()).spawn(move || {
            let mut input = input;
            for (frame, data) in write_rx {
                let result = frame.write(&mut input, &data);
                let fail = result.is_err();
                if written_tx.send(result).is_err() || fail { break; }
            }
        })?;
        #[cfg(not(windows))]
        let () = probe;
        Ok(Self { process, bundle: Vec::new(), read, write, written, #[cfg(windows)] probe: Some(probe) })
    }

    pub fn send(&self, frame: Frame, data: Vec<u8>, check: impl Fn() -> CasResult<()>) -> CasResult<()> {
        let mut request = (frame, data);
        loop {
            check()?;
            match self.write.try_send(request) {
                Ok(()) => break,
                Err(mpsc::TrySendError::Disconnected(_)) => return Err(self.process.exited()),
                Err(mpsc::TrySendError::Full(value)) => {
                    request = value;
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
            }
        }
        loop {
            check()?;
            match self.written.recv_timeout(POLL) {
                Ok(Ok(())) => {
                    #[cfg(target_os = "macos")]
                    self.process.check_violation()?;
                    return Ok(());
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if !self.process.running() { return Err(self.process.exited()); }
                }
                _ => return Err(self.process.exited()),
            }
        }
    }

    pub fn recv(&self, check: impl Fn() -> CasResult<()>) -> CasResult<(Frame, Vec<u8>)> {
        loop {
            check()?;
            match self.read.recv_timeout(POLL) {
                Ok(Ok(frame)) => {
                    #[cfg(target_os = "macos")]
                    self.process.check_violation()?;
                    return Ok(frame);
                }
                Ok(Err(error)) if error.kind() == io::ErrorKind::InvalidData => return Err(protocol()),
                Err(mpsc::RecvTimeoutError::Timeout) => { if !self.process.running() { return Err(self.process.exited()); } }
                _ => return Err(self.process.exited()),
            }
        }
    }
}

fn find_dotnet(config: &ClrConfig) -> CasResult<PathBuf> {
    if let Some(dotnet) = &config.dotnet {
        return dotnet.canonicalize().and_then(|path| if path.is_file() { Ok(path) } else { Err(io::ErrorKind::NotFound.into()) })
            .map_err(|error| failure(format!("dotnet configurado indisponível: {error}")));
    }
    #[cfg(windows)]
    let candidates = [std::env::var_os("ProgramW6432"), std::env::var_os("ProgramFiles")].into_iter().flatten()
        .map(|path| PathBuf::from(path).join("dotnet").join("dotnet.exe"));
    #[cfg(target_os = "macos")]
    let candidates = [
        "/usr/local/share/dotnet/dotnet",
        "/usr/local/share/dotnet/x64/dotnet",
        "/opt/homebrew/opt/dotnet@10/libexec/dotnet",
        "/opt/homebrew/opt/dotnet/libexec/dotnet",
        "/usr/local/opt/dotnet@10/libexec/dotnet",
        "/usr/local/opt/dotnet/libexec/dotnet",
    ].into_iter().map(PathBuf::from);
    #[cfg(not(any(windows, target_os = "macos")))]
    let candidates = ["/usr/share/dotnet", "/usr/lib/dotnet", "/usr/local/share/dotnet"].into_iter().map(|path| Path::new(path).join("dotnet"));
    candidates.filter(|path| path.is_absolute() && path.is_file()).find_map(|path| path.canonicalize().ok())
        .ok_or_else(|| failure("Instale o .NET 10 Runtime (https://dotnet.microsoft.com/download/dotnet/10.0) ou configure clr.dotnet."))
}

#[cfg(windows)]
fn spawn(dotnet: &Path, helper: &Path, data: &Path, logs: &Path, memory: u64, heap: &str) -> io::Result<(Child, impl Write + Send + 'static, impl Read + Send + 'static, std::net::TcpListener)> {
    windows::spawn(dotnet, helper, data, logs, memory, heap)
}

#[cfg(target_os = "linux")]
fn spawn(dotnet: &Path, helper: &Path, data: &Path, logs: &Path, memory: u64, heap: &str) -> io::Result<(Child, impl Write + Send + 'static, impl Read + Send + 'static, ())> {
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};
    use std::ffi::{c_int, c_long, c_ulong};
    unsafe extern "C" {
        fn prctl(option: c_int, arg2: c_ulong, arg3: c_ulong, arg4: c_ulong, arg5: c_ulong) -> c_int;
        fn getppid() -> c_int;
        fn syscall(number: c_long, ...) -> c_long;
    }
    let pid = std::process::id();
    let mut command = Command::new(dotnet);
    command.arg(helper).arg("linux-init").arg(dotnet).arg(helper).arg(pid.to_string()).arg(data).arg(logs).arg(memory.to_string()).arg("0")
        .current_dir(helper.parent().ok_or(io::ErrorKind::InvalidInput)?)
        .env_clear().env("DOTNET_GCHeapHardLimit", heap).env("DOTNET_EnableDiagnostics", "0").env("DOTNET_EnableWriteXorExecute", "0")
        .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
    // SAFETY: somente operações async-signal-safe; não há alocação nem acesso ao estado do servidor depois de fork.
    unsafe { command.pre_exec(move || {
        if prctl(1, 9, 0, 0, 0) != 0 || syscall(436, 3u32, u32::MAX, 4u32) != 0 { return Err(io::Error::last_os_error()); }
        if getppid() != pid as c_int { return Err(io::Error::from_raw_os_error(3)); }
        Ok(())
    }); }
    let mut child = command.spawn()?;
    let input = child.stdin.take().ok_or(io::ErrorKind::BrokenPipe)?;
    let output = child.stdout.take().ok_or(io::ErrorKind::BrokenPipe)?;
    Ok((child, input, output, ()))
}

#[cfg(target_os = "macos")]
fn spawn(dotnet: &Path, helper: &Path, data: &Path, logs: &Path, memory: u64, heap: &str) -> io::Result<(Child, impl Write + Send + 'static, impl Read + Send + 'static, ())> {
    use std::process::{Command, Stdio};
    let runtime = dotnet.parent().ok_or(io::ErrorKind::InvalidInput)?;
    let helper_dir = helper.parent().ok_or(io::ErrorKind::InvalidInput)?;
    // O launcher precisa dos metadados dos ancestrais para resolver seu caminho real.
    let mut ancestors = Vec::new();
    let mut directories = String::new();
    for dir in runtime.ancestors().skip(1).chain(helper_dir.ancestors().skip(1)) {
        if dir == Path::new("/") || ancestors.contains(&dir) { continue; }
        directories.push_str(&format!(r#" (literal (param "ANCESTOR_{}"))"#, ancestors.len()));
        ancestors.push(dir);
    }
    let profile = r#"(version 1)
        (deny default)
        (allow process-exec (literal (param "DOTNET_EXE")))
        ; O carregador aborta na partida sem leitura do inode da raiz.
        (allow file-read-data file-read-metadata (literal "/"))
        (allow file-read-metadata (literal (param "DOTNET_DIR") (param "DOTNET_EXE")
            (param "DOTNET_HOST") (param "DOTNET_SHARED")))
        (allow file-read-data (literal (param "DOTNET_EXE")))
        (allow file-read* (subpath (param "DOTNET_FXR")) (subpath (param "DOTNET_RUNTIME")))
        (allow file-read-metadata (subpath (param "CLR_DIR")))
        (allow file-read-data (literal (param "CLR_DLL") (param "CLR_CONFIG") (param "CLR_DEPS") (param "CLR_SHIM")))
        ; O carregador precisa mapear as bibliotecas do runtime, mas não bibliotecas próprias.
        (deny file-map-executable (subpath (param "CLR_DIR")) (subpath (param "DOTNET_FXR")) (subpath (param "DOTNET_RUNTIME")))
        (allow file-map-executable (require-all (subpath (param "DOTNET_FXR")) (regex #"/libhostfxr\.dylib$")))
        (allow file-map-executable (require-all (subpath (param "DOTNET_RUNTIME"))
            (regex #"/lib(hostpolicy|coreclr|clrjit|clrgc|System\.(Native|Globalization\.Native|IO\.Compression\.Native|Net\.Security\.Native|Security\.Cryptography\.Native\.Apple))\.dylib$")))
        ; O ICU da Apple lê sua tabela de globalização em disco.
        (allow file-read* (regex #"^/usr/share/icu/icudt[0-9]+l\.dat$"))
        ; Tamanho de página para o PAL, memória e número de CPUs para o coletor do .NET.
        (allow sysctl-read (sysctl-name "hw.pagesize" "hw.pagesize_compat" "hw.memsize" "hw.ncpu"))
        (deny file-write*) (deny network*) (deny process-fork) (deny signal (target others))"#;
    let profile = format!("{profile}\n(allow file-read-metadata (literal \"/\"){directories})\n{}",
        r#"(deny file-read* file-map-executable (subpath (param "DATA_DIR")) (subpath (param "LOG_DIR")))"#);
    let mut command = Command::new("/usr/bin/sandbox-exec");
    let host = runtime.join("host");
    let fxr = host.join("fxr");
    let shared = runtime.join("shared");
    let core = shared.join("Microsoft.NETCore.App");
    let config = helper.with_extension("runtimeconfig.json");
    let deps = helper.with_extension("deps.json");
    let shim = helper_dir.join("shim/System.Data.dll");
    let named_paths = [("DOTNET_EXE", dotnet), ("DOTNET_DIR", runtime), ("DOTNET_HOST", &host),
        ("DOTNET_FXR", &fxr), ("DOTNET_SHARED", &shared), ("DOTNET_RUNTIME", &core),
        ("CLR_DIR", helper_dir), ("CLR_DLL", helper), ("CLR_CONFIG", &config), ("CLR_DEPS", &deps), ("CLR_SHIM", &shim),
        ("DATA_DIR", data), ("LOG_DIR", logs)];
    let named_ancestors = ancestors.into_iter().enumerate().map(|(index, path)| (format!("ANCESTOR_{index}"), path));
    for (name, value) in named_paths.into_iter().map(|(name, path)| (name.to_owned(), path)).chain(named_ancestors) {
        let mut definition = std::ffi::OsString::from(name);
        definition.push("=");
        definition.push(value);
        command.arg("-D").arg(definition);
    }
    let mut child = command.arg("-p").arg(profile).arg(dotnet).arg(helper).arg("macos").arg(dotnet).arg(helper)
        .arg(std::process::id().to_string()).arg(data).arg(logs).arg(memory.to_string()).arg("0")
        .current_dir(helper_dir)
        .env_clear().env("DOTNET_GCHeapHardLimit", heap).env("DOTNET_EnableDiagnostics", "0")
        .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn()?;
    let input = child.stdin.take().ok_or(io::ErrorKind::BrokenPipe)?;
    let output = child.stdout.take().ok_or(io::ErrorKind::BrokenPipe)?;
    Ok((child, input, output, ()))
}

#[cfg(all(not(windows), not(any(target_os = "linux", target_os = "macos"))))]
fn spawn(_dotnet: &Path, _helper: &Path, _data: &Path, _logs: &Path, _memory: u64, _heap: &str) -> io::Result<(Child, io::Sink, io::Empty, ())> {
    Err(io::Error::new(io::ErrorKind::Unsupported, "plataforma sem isolamento CLR"))
}
